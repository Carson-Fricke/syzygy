//! Workspace file operations, bounded line windows and checked changes.
//! The caller renders results. Every write passes through approval.
use std::{
    fmt::Write as _,
    fs, io,
    io::{BufRead, BufReader, Read as _},
    path::{Path, PathBuf},
};

use crate::{Approval, Approve, Workspace};

/// The most lines [`read`] returns when it is given no limit.
pub const LINE_LIMIT: usize = 2000;

/// The most characters [`read`] shows of a line; the rest is cut off.
pub const LINE_CHARS: usize = 2000;

/// How many bytes at the start of a file [`read`] looks through for a NUL,
/// the sign of a binary file.
const SNIFFED: usize = 8000;

/// The byte order mark of UTF-16LE text.
const UTF16_BOM: [u8; 2] = [0xFF, 0xFE];

/// The byte order mark of UTF-8 text.
const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// What [`read`] found in a file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Read {
    Text(TextPage),
    /// An image file, which Claude Code sends as an image block.
    Image {
        media_type: &'static str,
        data: Vec<u8>,
    },
    /// A PDF file, which Claude Code sends as a document block.
    Document {
        media_type: &'static str,
        data: Vec<u8>,
    },
}

/// A text window preserves line boundaries, including blank lines.
/// A known total of zero indicates an empty file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextPage {
    pub first: usize,
    pub lines: Vec<String>,
    pub total: Option<usize>,
}
impl TextPage {
    pub fn numbered(&self, separator: &str) -> String {
        let mut text = String::new();
        for (i, line) in self.lines.iter().enumerate() {
            if i > 0 {
                text.push('\n');
            }
            write!(text, "{}{separator}{line}", self.first + i).unwrap();
        }
        text
    }
}

/// A file [`write`] or [`edit`] changed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Written {
    /// The file, inside the workspace.
    pub path: PathBuf,
    /// The file's text before the change; `None` when the change created
    /// the file.
    pub before: Option<String>,
    /// The file's text after the change.
    pub after: String,
    /// Digest of the exact bytes committed, including any encoding markers.
    pub sha256: String,
}

/// A file [`edit`] changed, described as for [`write`].
pub type Edited = Written;

/// Claude Code's Read: the file at `file_path`. Text comes back as lines
/// from line `offset` (counted from 1, which `None` and 0 also mean) for
/// `limit` lines ([`LINE_LIMIT`] when `None` or 0), each cut to
/// [`LINE_CHARS`] characters; images and PDFs come back whole. UTF-16LE text
/// with its byte order mark is decoded; other bytes are read as UTF-8, and
/// a file with a NUL in its first bytes is refused as binary.
pub fn read(
    ws: &Workspace,
    file_path: &str,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<Read, String> {
    read_inner(ws, file_path, offset, limit, None::<fn(&[u8])>)
}

/// Observe exactly the bytes used to prepare a read, including those
/// outside the returned window. This binds an edit to the full file.
pub fn read_snapshot(
    ws: &Workspace,
    file_path: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    observe: impl FnOnce(&[u8]),
) -> Result<Read, String> {
    read_inner(ws, file_path, offset, limit, Some(observe))
}

fn read_inner(
    ws: &Workspace,
    file_path: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    observe: Option<impl FnOnce(&[u8])>,
) -> Result<Read, String> {
    let path = resolve(ws, file_path)?;
    let mut file = open(&path)?.ok_or_else(|| missing(ws))?;
    let mut bytes = Vec::with_capacity(SNIFFED);
    (&mut file)
        .take(SNIFFED as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    let image = named_image_type(&path, &bytes);
    let pdf = extension(&path).as_deref() == Some("pdf");
    let wide = bytes.starts_with(&UTF16_BOM);
    if image.is_none() && !pdf && !wide && bytes.contains(&0) {
        let kind = path
            .extension()
            .map(|extension| format!(".{} ", extension.to_string_lossy()))
            .unwrap_or_default();
        return Err(format!(
            "This tool cannot read binary files. The file appears to be a binary {kind}file."
        ));
    }
    let observe_full = observe.is_some() || image.is_some() || pdf || wide;
    if observe_full {
        file.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        if let Some(observe) = observe {
            observe(&bytes);
        }
        if let Some(media_type) = image {
            return Ok(Read::Image {
                media_type,
                data: bytes,
            });
        }
        if pdf {
            return Ok(Read::Document {
                media_type: "application/pdf",
                data: bytes,
            });
        }
        if wide {
            bytes = text_of(&bytes).into_bytes();
        }
    }
    let header = if wide {
        &bytes[..]
    } else {
        bytes.strip_prefix(&UTF8_BOM).unwrap_or(&bytes)
    };
    // A plain UTF-8 read only touches the header and the requested window.
    // For a snapshot the file has already been consumed: never append bytes
    // that could have been written after the observation.
    let result = if observe_full {
        numbered(header, offset, limit)
    } else {
        numbered(header.chain(BufReader::new(file)), offset, limit)
    };
    result.map(Read::Text).map_err(|e| e.to_string())
}

/// An existing file must match the version the caller actually read.
/// Check the same bytes used for the preview, before requesting approval.
#[derive(Default, Clone, Copy)]
pub enum Previous<'a> {
    #[default]
    Unchecked,
    Read {
        path: &'a Path,
        digest: Option<&'a str>,
    },
}

impl Previous<'_> {
    fn contents(self, path: &Path) -> Result<Option<Vec<u8>>, String> {
        let bytes = contents(path)?;
        if let Self::Read {
            path: expected,
            digest,
        } = self
            && (path != expected
                || bytes.as_ref().is_some_and(|data| {
                    digest.is_none_or(|d| d != runtime::storage::file_hash(data))
                }))
        {
            return Err(
                "Read the current version of this file before editing or overwriting it.".into(),
            );
        }
        Ok(bytes)
    }
}

/// Claude Code's Write: `content` as the whole of the file at `file_path`,
/// created with any missing directories above it if it does not exist. The
/// content is written as given, in UTF-8.
pub fn write(
    ws: &Workspace,
    file_path: &str,
    content: &str,
    approve: &dyn Approve,
) -> Result<Written, String> {
    write_checked(ws, file_path, content, approve, Previous::Unchecked)
}

pub fn write_checked(
    ws: &Workspace,
    file_path: &str,
    content: &str,
    approve: &dyn Approve,
    previous: Previous<'_>,
) -> Result<Written, String> {
    let path = resolve(ws, file_path)?;
    let original = previous.contents(&path)?;
    let before = original.as_deref().map(text_of);
    let change = Change {
        file_path,
        path,
        before,
        after: content.to_owned(),
        bytes: content.as_bytes().to_vec(),
    };
    change.save(ws, approve, original.as_deref())
}

/// Claude Code's Edit: the file at `file_path` with `old_string` replaced
/// by `new_string`, where it must occur exactly once unless `replace_all`.
///
/// The file is edited as Claude Code edits it: its CRLF line breaks are
/// read as LF (as are the strings'), and it is written back with CRLF if
/// most of its breaks were CRLF, in its own encoding. Replacing text with
/// nothing also removes the line break right after it, so a deleted line
/// leaves no blank one. An empty `old_string` creates a file that does not
/// exist, or fills one that holds only whitespace.
pub fn edit(
    ws: &Workspace,
    file_path: &str,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
    approve: &dyn Approve,
) -> Result<Edited, String> {
    edit_checked(
        ws,
        file_path,
        old_string,
        new_string,
        replace_all,
        approve,
        Previous::Unchecked,
    )
    .map_err(FileIssue::message)
}

pub fn edit_checked(
    ws: &Workspace,
    file_path: &str,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
    approve: &dyn Approve,
    previous: Previous<'_>,
) -> Result<Edited, FileIssue> {
    if old_string == new_string {
        return Err(refused(
            "No changes to make: old_string and new_string are exactly the same.",
        ));
    }
    let path = resolve(ws, file_path)?;
    let old = old_string.replace("\r\n", "\n");
    let new = new_string.replace("\r\n", "\n");

    let Some(bytes) = previous.contents(&path)? else {
        if !old.is_empty() {
            return Err(refused(&missing(ws)));
        }
        let change = Change {
            file_path,
            path,
            before: None,
            bytes: new.as_bytes().to_vec(),
            after: new,
        };
        return change.save(ws, approve, None).map_err(Into::into);
    };
    let stored = Stored::decode(&bytes).ok_or_else(|| {
        format!("{file_path} is not UTF-8 or UTF-16 text, so Edit cannot change it.")
    })?;
    let crlf = mostly_crlf(&stored.text);
    let body = stored.text.replace("\r\n", "\n");
    let changed = if old.is_empty() {
        if !body.trim().is_empty() {
            return Err(refused("Cannot create new file - file already exists."));
        }
        new
    } else {
        let found = body.matches(old.as_str()).count();
        if found == 0 {
            return Err(refused(&format!(
                "String to replace not found in file.\nString: {old_string}"
            )));
        }
        if found > 1 && !replace_all {
            return Err(refused(&format!(
                "Found {found} matches of the string to replace, but replace_all is false. To replace all occurrences, set replace_all to true. To replace only one occurrence, please provide more context to uniquely identify the instance.\nString: {old_string}"
            )));
        }
        replace(&body, &old, &new, replace_all)
    };
    let after = if crlf {
        changed.replace('\n', "\r\n")
    } else {
        changed
    };
    let change = Change {
        file_path,
        path,
        bytes: stored.encode(&after),
        before: Some(stored.text),
        after,
    };
    change.save(ws, approve, Some(&bytes)).map_err(Into::into)
}

/// A change to one file, ready to put to the host and write.
struct Change<'a> {
    /// The path as the model named it.
    file_path: &'a str,
    path: PathBuf,
    before: Option<String>,
    after: String,
    /// `after` as the file stores it.
    bytes: Vec<u8>,
}

impl Change<'_> {
    /// Asks the host to approve the change, then writes it, creating any
    /// missing directories.
    fn save(
        self,
        ws: &Workspace,
        approve: &dyn Approve,
        original: Option<&[u8]>,
    ) -> Result<Written, String> {
        let approval = Approval::Edit {
            path: &self.path,
            before: self.before.as_deref(),
            after: Some(&self.after),
        };
        match crate::approve::request(approve, approval) {
            Ok(true) => {}
            Ok(false) => {
                return Err(format!(
                    "The user declined this change, so {} was not written.",
                    self.file_path
                ));
            }
            Err(error) => {
                return Err(format!(
                    "This change to {} could not be put to the user ({error}), so it was not written.",
                    self.file_path
                ));
            }
        }
        let _writing = crate::approve::writing()?;
        if resolve(ws, self.file_path)? != self.path || contents(&self.path)?.as_deref() != original
        {
            return Err(format!(
                "{} changed during approval. Read it again.",
                self.file_path
            ));
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        fs::write(&self.path, &self.bytes).map_err(|error| error.to_string())?;
        Ok(Written {
            path: self.path,
            before: self.before,
            after: self.after,
            sha256: runtime::storage::file_hash(&self.bytes),
        })
    }
}

/// A text file's contents and how it stores them, so an edit can store its
/// text the same way.
struct Stored {
    /// The text, without a byte order mark.
    text: String,
    /// The text is UTF-16LE (with its byte order mark) rather than UTF-8.
    utf16: bool,
    /// The UTF-8 text begins with a byte order mark.
    bom: bool,
}

impl Stored {
    /// `bytes` as text: UTF-16LE after its byte order mark, otherwise
    /// UTF-8; `None` for bytes that are neither.
    fn decode(bytes: &[u8]) -> Option<Self> {
        if let Some(rest) = bytes.strip_prefix(&UTF16_BOM) {
            let (pairs, odd) = rest.as_chunks::<2>();
            if !odd.is_empty() {
                return None;
            }
            let units: Vec<u16> = pairs.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
            let text = String::from_utf16(&units).ok()?;
            return Some(Self {
                text,
                utf16: true,
                bom: false,
            });
        }
        let (bom, rest) = match bytes.strip_prefix(&UTF8_BOM) {
            Some(rest) => (true, rest),
            None => (false, bytes),
        };
        let text = String::from_utf8(rest.to_vec()).ok()?;
        Some(Self {
            text,
            utf16: false,
            bom,
        })
    }

    /// `text` stored as this file stores its text.
    fn encode(&self, text: &str) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(text.len() + 3);
        if self.utf16 {
            bytes.extend_from_slice(&UTF16_BOM);
            bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        } else {
            if self.bom {
                bytes.extend_from_slice(&UTF8_BOM);
            }
            bytes.extend_from_slice(text.as_bytes());
        }
        bytes
    }
}

/// `bytes` as text: decoded as [`Stored::decode`] does, or as UTF-8 with
/// each invalid sequence replaced.
fn text_of(bytes: &[u8]) -> String {
    match Stored::decode(bytes) {
        Some(stored) => stored.text,
        None => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// Whether more of `text`'s line breaks are CRLF than LF alone.
fn mostly_crlf(text: &str) -> bool {
    let crlf = text.matches("\r\n").count();
    crlf > text.matches('\n').count() - crlf
}

/// `body` with the first `old` (or, with `all`, every one) replaced by
/// `new`. Replacing with nothing also takes the line break right after each
/// replaced `old` that does not end in one.
fn replace(body: &str, old: &str, new: &str, all: bool) -> String {
    let take_break = new.is_empty() && !old.ends_with('\n');
    let mut replaced = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(at) = rest.find(old) {
        replaced.push_str(&rest[..at]);
        replaced.push_str(new);
        rest = &rest[at + old.len()..];
        if take_break {
            rest = rest.strip_prefix('\n').unwrap_or(rest);
        }
        if !all {
            break;
        }
    }
    replaced.push_str(rest);
    replaced
}

/// `text`'s lines from line `offset` for `limit` lines, numbered as Read
/// numbers them, or the reminder Read sends when they hold no text. A line
/// ends at LF, and a CR before the LF is dropped; text that ends in a line
/// break has an empty last line.
fn numbered(
    mut input: impl BufRead,
    offset: Option<usize>,
    limit: Option<usize>,
) -> io::Result<TextPage> {
    let first = offset.unwrap_or(1).max(1);
    if input.fill_buf()?.is_empty() {
        return Ok(TextPage {
            first,
            lines: vec![],
            total: Some(0),
        });
    }
    let limit = limit.filter(|n| *n > 0).unwrap_or(LINE_LIMIT);
    let mut lines = Vec::new();
    let mut line = Vec::new();
    let mut number = 1;
    let mut has_text = false;
    loop {
        let selected = (first..=first.saturating_add(limit - 1)).contains(&number);
        line.clear();
        let more = read_line(&mut input, &mut line, selected)?;
        if selected {
            let text = String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(&line));
            has_text |= number > first || !text.is_empty();
            lines.push(text.chars().take(LINE_CHARS).collect());
            if has_text && number - first + 1 == limit {
                break;
            }
        }
        if !more {
            break;
        }
        number += 1;
    }
    if !has_text {
        lines.clear();
    }
    let total = (lines.len() < limit).then_some(number);
    Ok(TextPage {
        first,
        lines,
        total,
    })
}

/// Consume one logical line. Retain at most four bytes per returned
/// Unicode scalar and report whether LF started another (possibly empty) line.
fn read_line(input: &mut impl BufRead, line: &mut Vec<u8>, selected: bool) -> io::Result<bool> {
    loop {
        let bytes = input.fill_buf()?;
        if bytes.is_empty() {
            return Ok(false);
        }
        let end = bytes.iter().position(|b| *b == b'\n');
        let n = end.unwrap_or(bytes.len());
        if selected {
            line.extend_from_slice(&bytes[..n.min(LINE_CHARS * 4 - line.len())]);
        }
        input.consume(n + usize::from(end.is_some()));
        if end.is_some() {
            return Ok(true);
        }
    }
}

/// The media type of an image file, judged by its extension and then by
/// its first bytes; `None` for a file that is not an image.
fn named_image_type(path: &Path, bytes: &[u8]) -> Option<&'static str> {
    let named = match extension(path)?.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => return None,
    };
    image_type(bytes).or(Some(named))
}

/// The image's media type, from its leading bytes.
pub fn image_type(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => Some("image/webp"),
        _ => None,
    }
}

/// Read an image within the workspace, regardless of its file extension.
pub fn read_image(workspace: &Workspace, path: &str) -> Result<(&'static str, Vec<u8>), String> {
    let resolved = workspace
        .resolve(path)
        .map_err(|error| format!("unable to locate image at `{path}`: {error}"))?;
    let resolved = runtime::workspace::plain(&resolved);
    let bytes = std::fs::read(&resolved).map_err(|error| {
        format!(
            "unable to locate image at `{}`: {error}",
            resolved.display()
        )
    })?;
    let media_type = image_type(&bytes).ok_or_else(|| {
        format!(
            "unable to process image at `{}`: unsupported image format",
            resolved.display()
        )
    })?;
    Ok((media_type, bytes))
}

/// `path`'s extension in lower case.
fn extension(path: &Path) -> Option<String> {
    Some(path.extension()?.to_string_lossy().to_lowercase())
}

/// The bytes of the file at `path`, or `None` when there is none. A
/// directory is an error, worded as Node words it.
fn contents(path: &Path) -> Result<Option<Vec<u8>>, String> {
    open(path)?
        .map(|mut file| {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
            Ok(bytes)
        })
        .transpose()
}

fn open(path: &Path) -> Result<Option<fs::File>, String> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => Err(format!(
            "EISDIR: illegal operation on a directory, read '{}'",
            shown(path)
        )),
        Ok(_) => fs::File::open(path)
            .map(Some)
            .map_err(|error| error.to_string()),
        Err(error) if absent(&error) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

/// Whether `error` says a path does not exist.
fn absent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// Claude Code's result for a file that does not exist.
fn missing(ws: &Workspace) -> String {
    format!("File does not exist. {}", cwd_note(ws))
}

/// The note Claude Code adds when a path does not exist: where relative
/// paths start.
pub(crate) fn cwd_note(ws: &Workspace) -> String {
    format!(
        "Note: your current working directory is {}.",
        shown(ws.root())
    )
}

#[derive(Debug)]
pub enum FileIssue {
    Refused(String),
    Failure(String),
}
impl From<String> for FileIssue {
    fn from(s: String) -> Self {
        Self::Failure(s)
    }
}
impl FileIssue {
    pub fn message(self) -> String {
        match self {
            Self::Refused(s) | Self::Failure(s) => s,
        }
    }
}
pub(crate) fn refused(message: &str) -> FileIssue {
    FileIssue::Refused(message.to_owned())
}

/// The path the model named, inside the workspace, or the error result
/// for one that is not.
pub(crate) fn resolve(ws: &Workspace, path: &str) -> Result<PathBuf, String> {
    ws.resolve(path).map_err(|error| match error.kind() {
        io::ErrorKind::PermissionDenied => format!(
            "{path} is outside the workspace {}, which is all these tools can reach.",
            shown(ws.root())
        ),
        io::ErrorKind::InvalidInput => "The path is empty.".to_owned(),
        _ => error.to_string(),
    })
}

/// `path` as the platform shows it to people: on Windows, without the
/// `\\?\` prefix of a canonical path.
pub(crate) fn shown(path: &Path) -> String {
    let text = path.display().to_string();
    if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{share}")
    } else if let Some(local) = text.strip_prefix(r"\\?\") {
        local.to_owned()
    } else {
        text
    }
}
