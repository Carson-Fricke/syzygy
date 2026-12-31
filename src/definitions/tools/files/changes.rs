//! Prepare the exact change for approval, then verify and write the approved bytes.
use super::{FileIssue, Stored, open, resolve, shown, text_of};
use crate::{Approval, Approve, Workspace};
use std::{
    fs,
    io::Read as _,
    path::{Path, PathBuf},
};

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
    fn contents(self, path: &Path) -> Result<Option<Vec<u8>>, FileIssue> {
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
            return Err(FileIssue::Stale);
        }
        Ok(bytes)
    }
}

/// Write `content` as the whole of the file at `file_path`,
/// created with any missing directories above it if it does not exist. The
/// content is written as given, in UTF-8.
pub fn write(
    ws: &Workspace,
    file_path: &str,
    content: &str,
    approve: &dyn Approve,
) -> Result<Written, String> {
    write_checked(ws, file_path, content, approve, Previous::Unchecked).map_err(FileIssue::message)
}

pub fn write_checked(
    ws: &Workspace,
    file_path: &str,
    content: &str,
    approve: &dyn Approve,
    previous: Previous<'_>,
) -> Result<Written, FileIssue> {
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

/// Edit the file at `file_path` with `old_string` replaced
/// by `new_string`, where it must occur exactly once unless `replace_all`.
///
/// CRLF line breaks are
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
        return Err(FileIssue::Unchanged);
    }
    let path = resolve(ws, file_path)?;
    let old = old_string.replace("\r\n", "\n");
    let new = new_string.replace("\r\n", "\n");

    let Some(bytes) = previous.contents(&path)? else {
        if !old.is_empty() {
            return Err(FileIssue::Missing(shown(ws.root())));
        }
        let change = Change {
            file_path,
            path,
            before: None,
            bytes: new.as_bytes().to_vec(),
            after: new,
        };
        return change.save(ws, approve, None);
    };
    let stored = Stored::decode(&bytes)
        .ok_or_else(|| format!("{file_path} is not UTF-8 or UTF-16LE text."))?;
    let crlf = mostly_crlf(&stored.text);
    let body = stored.text.replace("\r\n", "\n");
    let changed = if old.is_empty() {
        if !body.trim().is_empty() {
            return Err(FileIssue::Exists);
        }
        new
    } else {
        let found = body.matches(old.as_str()).count();
        if found == 0 {
            return Err(FileIssue::NoMatch(old_string.into()));
        }
        if found > 1 && !replace_all {
            return Err(FileIssue::Ambiguous {
                count: found,
                needle: old_string.into(),
            });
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
    change.save(ws, approve, Some(&bytes))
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
    ) -> Result<Written, FileIssue> {
        let approval = Approval::Edit {
            path: &self.path,
            before: self.before.as_deref(),
            after: Some(&self.after),
        };
        match crate::approve::request(approve, approval) {
            Ok(true) => {}
            Ok(false) => {
                return Err(format!("Change declined for {}.", self.file_path).into());
            }
            Err(error) => {
                return Err(format!("Approval failed for {} ({error}).", self.file_path).into());
            }
        }
        let _writing = crate::approve::writing()?;
        if resolve(ws, self.file_path)? != self.path || contents(&self.path)?.as_deref() != original
        {
            return Err(FileIssue::ChangedDuringApproval(self.file_path.to_owned()));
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
