//! Workspace glob and regular expression search. Results carry typed paths,
//! counts and lines. Callers choose how to present or paginate them.
use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    fs, io,
    path::{MAIN_SEPARATOR_STR, Path, PathBuf},
    time::SystemTime,
};

use grep_matcher::Matcher;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};
use ignore::{WalkBuilder, overrides::OverrideBuilder, types::TypesBuilder};
use serde::Deserialize;

use crate::{
    Workspace,
    files::{FileIssue, refused, resolve, shown},
};

/// The most files [`glob`] lists.
pub const GLOB_LIMIT: usize = 100;

/// The most entries [`grep`] shows when it is given no `head_limit`.
pub const HEAD_LIMIT: usize = 250;

/// The longest line, in bytes with its line break, that [`grep`] shows; a
/// longer one is replaced by a note, as ripgrep's `--max-columns` does.
pub const MAX_COLUMNS: usize = 500;

/// Version control directories [`grep`] never searches.
const VCS: [&str; 6] = [".git", ".svn", ".hg", ".bzr", ".jj", ".sl"];

/// A page records the limit only if more results existed.
#[derive(Debug)]
pub struct Page<T> {
    pub items: T,
    pub cut: Option<usize>,
}

pub type Matches = Vec<(Option<String>, Shown)>;
#[derive(Debug)]
pub enum Hits {
    Paths(Vec<String>),
    Counts(Vec<(Option<String>, u64)>),
    Lines(Matches),
}

/// Files matching a ripgrep glob, oldest first, relative to the workspace.
pub fn glob(
    ws: &Workspace,
    pattern: &str,
    path: Option<&str>,
) -> Result<Page<Vec<String>>, FileIssue> {
    let (dir, pattern) = if Path::new(pattern).is_absolute() {
        let (base, rest) = split_base(pattern);
        (resolve(ws, &base)?, rest)
    } else {
        let dir = match path {
            Some(path) => directory(ws, path)?,
            None => ws.root().to_path_buf(),
        };
        (dir, pattern.to_owned())
    };
    if !dir.is_dir() {
        return Ok(Page {
            items: Vec::new(),
            cut: None,
        });
    }
    let mut overrides = OverrideBuilder::new(&dir);
    overrides.add(&pattern).map_err(|error| error.to_string())?;
    let overrides = overrides.build().map_err(|error| error.to_string())?;
    let candidates = WalkBuilder::new(&dir)
        .standard_filters(false)
        .overrides(overrides)
        .build()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
        .map(|entry| (modified(entry.path()), entry.into_path()));
    let found = first_by_order(candidates, GLOB_LIMIT + 1);
    Ok(Page {
        cut: (found.len() > GLOB_LIMIT).then_some(GLOB_LIMIT),
        items: found
            .into_iter()
            .take(GLOB_LIMIT)
            .map(|(_, file)| relative(ws, &file))
            .collect(),
    })
}

/// What [`grep`] shows of what it finds.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum OutputMode {
    /// The matching lines, with any context lines around them.
    Content,
    /// The paths of the files with a match, most recently modified first.
    #[default]
    FilesWithMatches,
    /// How many lines matched in each file.
    Count,
}

/// Search parameters after the caller resolves flag names and defaults.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct GrepOptions {
    /// The regular expression, in the syntax ripgrep takes.
    pub pattern: String,
    /// The file or directory to search; the workspace root when `None`.
    pub path: Option<String>,
    /// Globs that pick the files to search, as ripgrep's `--glob` takes
    /// them. Whitespace separates several, and so do commas outside braces.
    pub glob: Option<String>,
    /// What to show of what is found: paths (the default), lines or
    /// counts.
    pub output_mode: OutputMode,
    /// Lines of context before each match, in content mode (`-B`).
    pub before: Option<usize>,
    /// Lines of context after each match, in content mode (`-A`).
    pub after: Option<usize>,
    /// Lines of context on both sides, in content mode (`-C`). `context`
    /// takes precedence over it, and either over `-A` and `-B`.
    pub context_lines: Option<usize>,
    /// Lines of context on both sides, in content mode.
    pub context: Option<usize>,
    /// Whether content mode numbers its lines (`-n`); it does when `None`.
    pub line_numbers: Option<bool>,
    /// Match letters in either case (`-i`).
    pub case_insensitive: bool,
    /// Show only the non-empty matched parts of lines, one per line, in
    /// content mode (`-o`).
    pub only_matching: bool,
    /// A ripgrep file type to search, such as `rust` or `py` (`--type`).
    pub file_type: Option<String>,
    /// The most entries (lines, paths or counts) to show: [`HEAD_LIMIT`]
    /// when `None`, all of them when 0.
    pub head_limit: Option<usize>,
    /// How many entries to skip before the first one shown.
    pub offset: Option<usize>,
    /// Let a match span lines, with `.` matching a line break (`-U
    /// --multiline-dotall`).
    pub multiline: bool,
}

/// The files, lines or counts of lines that match
/// `options.pattern` under `options.path`.
///
/// A directory is searched as ripgrep searches it: hidden files included
/// (but not version control directories), `.gitignore` rules followed in a
/// git repository, binary files skipped, files in path order. Files mode
/// lists the most recently modified first. A single file omits path prefixes.
pub fn grep(ws: &Workspace, options: &GrepOptions) -> Result<Page<Hits>, FileIssue> {
    let target = match &options.path {
        Some(path) => {
            let target = resolve(ws, path)?;
            if !target.exists() {
                return Err(FileIssue::SearchPath {
                    path: path.clone(),
                    root: shown(ws.root()),
                    directory: false,
                });
            }
            target
        }
        None => ws.root().to_path_buf(),
    };
    let matcher = matcher(options)?;
    let mode = options.output_mode;
    let (before, after) = match options.context.or(options.context_lines) {
        _ if mode != OutputMode::Content => (0, 0),
        Some(both) => (both, both),
        None => (options.before.unwrap_or(0), options.after.unwrap_or(0)),
    };
    let mut searcher = SearcherBuilder::new()
        .line_number(true)
        .multi_line(options.multiline)
        .before_context(before)
        .after_context(after)
        .binary_detection(BinaryDetection::quit(b'\0'))
        .build();
    let count_each = searcher.multi_line_with_matcher(&matcher);
    let single = !target.is_dir();
    // Keep one item beyond the requested page to distinguish a truncated
    // result from an exact fit. Counts and content follow the walk's order.
    let skip = options.offset.unwrap_or(0);
    let limit = match options.head_limit {
        Some(0) => usize::MAX,
        limit => limit.unwrap_or(HEAD_LIMIT),
    };
    let needed = skip.saturating_add(limit).saturating_add(1);
    let mut remaining = needed;
    let candidates: Box<dyn Iterator<Item = PathBuf>> = if single {
        Box::new(std::iter::once(target))
    } else {
        Box::new(files(&target, options)?)
    };
    let found = candidates.filter_map(|file| {
        let mut sink = Found {
            matcher: &matcher,
            mode,
            only_matching: options.only_matching,
            count_each,
            count: 0,
            lines: Vec::new(),
            line_limit: remaining,
        };
        searcher.search_path(&matcher, &file, &mut sink).ok()?;
        if sink.count == 0 && sink.lines.is_empty() {
            return None;
        }
        remaining = remaining.saturating_sub(sink.lines.len());
        Some((file, sink.count, sink.lines))
    });
    Ok(match mode {
        OutputMode::FilesWithMatches => {
            let ordered = first_by_order(
                found.map(|(file, _, _)| (Reverse(modified(&file)), file)),
                needed,
            );
            let (files, limit) = page(ordered, limit, skip);
            Page {
                items: Hits::Paths(
                    files
                        .into_iter()
                        .map(|(_, file)| relative(ws, &file))
                        .collect(),
                ),
                cut: limit,
            }
        }
        OutputMode::Count => {
            let (counts, cut) = page(found.take(needed).collect(), limit, skip);
            let items = counts
                .into_iter()
                .map(|(file, count, _)| ((!single).then(|| relative(ws, &file)), count))
                .collect();
            Page {
                items: Hits::Counts(items),
                cut,
            }
        }
        OutputMode::Content => {
            let mut lines = Vec::new();
            for (file, _, shown) in found {
                if (before > 0 || after > 0) && !lines.is_empty() {
                    lines.push((None, Shown::Break));
                }
                let prefix = (!single).then(|| relative(ws, &file));
                for line in shown {
                    lines.push((prefix.clone(), line));
                }
                if lines.len() >= needed {
                    break;
                }
            }
            let (lines, limit) = page(lines, limit, skip);
            Page {
                items: Hits::Lines(lines),
                cut: limit,
            }
        }
    })
}

#[derive(Debug)]
pub enum LineText {
    Text(String),
    LongMatch,
    LongLine(u64),
    LongContext,
}

/// A line of content-mode output from one file, before its path is put in
/// front.
#[derive(Debug)]
pub enum Shown {
    /// A matching line (or a part of one, with `-o`) or a context line.
    Line {
        number: u64,
        matched: bool,
        text: LineText,
    },
    /// The break between groups of lines that are not next to each other.
    Break,
}

/// What one file's search found: a sink for ripgrep's searcher.
struct Found<'m> {
    matcher: &'m RegexMatcher,
    mode: OutputMode,
    only_matching: bool,
    /// Count each match rather than each run of matching lines, as ripgrep
    /// does when a match can span lines.
    count_each: bool,
    count: u64,
    /// The lines content mode shows.
    lines: Vec<Shown>,
    line_limit: usize,
}

impl Found<'_> {
    /// The non-empty matches in `bytes`.
    fn matches(&self, bytes: &[u8]) -> u64 {
        let mut count = 0;
        let _ = self.matcher.find_iter(bytes, |found| {
            if !found.is_empty() {
                count += 1;
            }
            true
        });
        count
    }
}

impl Sink for Found<'_> {
    type Error = io::Error;

    fn matched(&mut self, _: &Searcher, found: &SinkMatch<'_>) -> Result<bool, io::Error> {
        self.count += if self.mode == OutputMode::Count && self.count_each {
            self.matches(found.bytes()).max(1)
        } else {
            1
        };
        match self.mode {
            OutputMode::FilesWithMatches => return Ok(false),
            OutputMode::Count => return Ok(true),
            OutputMode::Content => {}
        }
        let first = found.line_number().unwrap_or(1);
        if self.only_matching {
            let bytes = found.bytes();
            let (mut number, mut cursor) = (first, 0);
            let _ = self.matcher.find_iter(bytes, |part| {
                if part.is_empty() {
                    return true;
                }
                number += bytes[cursor..part.start()]
                    .iter()
                    .filter(|&&b| b == b'\n')
                    .count() as u64;
                cursor = part.start();
                for (index, line) in bytes[part].split_inclusive(|&b| b == b'\n').enumerate() {
                    let text = if line.len() > MAX_COLUMNS {
                        LineText::LongMatch
                    } else {
                        LineText::Text(text(line))
                    };
                    self.lines.push(Shown::Line {
                        number: number + index as u64,
                        matched: true,
                        text,
                    });
                    if self.lines.len() >= self.line_limit {
                        return false;
                    }
                }
                true
            });
        } else {
            for (index, line) in found.lines().enumerate() {
                let text = if line.len() > MAX_COLUMNS {
                    LineText::LongLine(self.matches(line))
                } else {
                    LineText::Text(text(line))
                };
                self.lines.push(Shown::Line {
                    number: first + index as u64,
                    matched: true,
                    text,
                });
                if self.lines.len() >= self.line_limit {
                    return Ok(false);
                }
            }
        }
        Ok(self.lines.len() < self.line_limit)
    }

    fn context(&mut self, _: &Searcher, context: &SinkContext<'_>) -> Result<bool, io::Error> {
        let line = context.bytes();
        let text = if line.len() > MAX_COLUMNS {
            LineText::LongContext
        } else {
            LineText::Text(text(line))
        };
        self.lines.push(Shown::Line {
            number: context.line_number().unwrap_or(0),
            matched: false,
            text,
        });
        Ok(self.lines.len() < self.line_limit)
    }

    fn context_break(&mut self, _: &Searcher) -> Result<bool, io::Error> {
        self.lines.push(Shown::Break);
        Ok(self.lines.len() < self.line_limit)
    }
}

/// A line's text without its line break (a CR before it stays, as ripgrep
/// prints it), with invalid UTF-8 replaced.
fn text(line: &[u8]) -> String {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    String::from_utf8_lossy(line).into_owned()
}

/// The matcher ripgrep builds for `options`: `^` and `$` match at line
/// ends, and a match stays within a line unless `multiline`.
fn matcher(options: &GrepOptions) -> Result<RegexMatcher, String> {
    let mut builder = RegexMatcherBuilder::new();
    builder
        .multi_line(true)
        .case_insensitive(options.case_insensitive)
        .ban_byte(Some(b'\0'));
    if options.multiline {
        builder.dot_matches_new_line(true);
    } else {
        builder.line_terminator(Some(b'\n'));
    }
    builder
        .build(&options.pattern)
        .map_err(|error| error.to_string())
}

/// The files under `dir` that Grep searches, in path order.
fn files(
    dir: &Path,
    options: &GrepOptions,
) -> Result<impl Iterator<Item = PathBuf> + use<>, String> {
    let mut overrides = OverrideBuilder::new(dir);
    for glob in globs(options.glob.as_deref().unwrap_or_default()) {
        overrides.add(&glob).map_err(|error| error.to_string())?;
    }
    for vcs in VCS {
        overrides
            .add(&format!("!{vcs}"))
            .map_err(|error| error.to_string())?;
    }
    let mut walk = WalkBuilder::new(dir);
    walk.hidden(false)
        .overrides(overrides.build().map_err(|error| error.to_string())?);
    if let Some(kind) = &options.file_type {
        let mut types = TypesBuilder::new();
        types.add_defaults().select(kind);
        walk.types(types.build().map_err(|error| error.to_string())?);
    }
    Ok(walk
        .sort_by_file_path(Path::cmp)
        .build()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
        .map(ignore::DirEntry::into_path))
}

/// The globs in a Grep `glob`: whitespace separates them, and so do commas
/// outside braces.
fn globs(text: &str) -> Vec<String> {
    let mut globs = Vec::new();
    for word in text.split_whitespace() {
        let mut depth = 0usize;
        let mut glob = String::new();
        for c in word.chars() {
            match c {
                ',' if depth == 0 => {
                    if !glob.is_empty() {
                        globs.push(std::mem::take(&mut glob));
                    }
                    continue;
                }
                '{' => depth += 1,
                '}' => depth = depth.saturating_sub(1),
                _ => {}
            }
            glob.push(c);
        }
        if !glob.is_empty() {
            globs.push(glob);
        }
    }
    globs
}

/// An absolute glob split where ripgrep would search it: the directory
/// before its first part with a wildcard (or before its last part, if none
/// has one), and the rest of the pattern.
fn split_base(pattern: &str) -> (String, String) {
    let parts: Vec<&str> = pattern.split(['/', '\\']).collect();
    let wild = parts
        .iter()
        .position(|part| part.contains(['*', '?', '[', '{']))
        .unwrap_or(parts.len() - 1);
    let mut base = parts[..wild].join("/");
    if base.is_empty() || base.ends_with(':') {
        base.push('/');
    }
    (base, parts[wild..].join("/"))
}

/// The directory a Glob call names, or the error result for one that is
/// missing or not a directory.
fn directory(ws: &Workspace, path: &str) -> Result<PathBuf, FileIssue> {
    let dir = resolve(ws, path)?;
    match fs::metadata(&dir) {
        Ok(metadata) if metadata.is_dir() => Ok(dir),
        Ok(_) => Err(refused(&format!("Path is not a directory: {path}"))),
        Err(_) => Err(FileIssue::SearchPath {
            path: path.to_owned(),
            root: shown(ws.root()),
            directory: true,
        }),
    }
}

/// Time ordered output needs to examine every candidate, but retain only
/// the first page and any earlier items the caller wants skipped.
fn first_by_order<T: Ord>(items: impl Iterator<Item = T>, needed: usize) -> Vec<T> {
    let mut best = BinaryHeap::new();
    for item in items {
        if best.len() < needed {
            best.push(item);
        } else if let Some(mut last) = best.peek_mut()
            && item < *last
        {
            *last = item;
        }
    }
    best.into_sorted_vec()
}

/// The requested page and the limit if it left any entries out.
fn page<T>(items: Vec<T>, limit: usize, skip: usize) -> (Vec<T>, Option<usize>) {
    let left = items.len().saturating_sub(skip);
    let cut = (left > limit).then_some(limit);
    (items.into_iter().skip(skip).take(limit).collect(), cut)
}

/// When the file at `path` was last modified; the epoch if that is unknown.
fn modified(path: &Path) -> SystemTime {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// `path` relative to the workspace root, with the platform's separators.
fn relative(ws: &Workspace, path: &Path) -> String {
    match path.strip_prefix(ws.root()) {
        Ok(rest) => rest
            .components()
            .map(|part| part.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join(MAIN_SEPARATOR_STR),
        Err(_) => shown(path),
    }
}
