//! Search presentation shared by the coding profiles.
use runtime::workspace::Workspace;
use syzygy_local_tools::{
    files::FileIssue,
    search::{self, GrepOptions, Hits, LineText, Matches, Shown},
};

const NO_FILES: &str = "No files found";
const NO_MATCHES: &str = "No matches found";

pub(crate) fn glob(ws: &Workspace, pattern: &str, path: Option<&str>) -> Result<String, FileIssue> {
    let page = search::glob(ws, pattern, path)?;
    let mut lines = page.items;
    if lines.is_empty() {
        return Ok(NO_FILES.into());
    }
    if page.cut.is_some() {
        lines.push(
            "(Results are truncated. Consider using a more specific path or pattern.)".into(),
        );
    }
    Ok(lines.join("\n"))
}

pub(crate) fn grep(
    ws: &Workspace,
    options: &GrepOptions,
    grouped: bool,
) -> Result<String, FileIssue> {
    let page = search::grep(ws, options)?;
    let info = pagination(page.cut, options.offset.unwrap_or_default());
    Ok(match page.items {
        Hits::Paths(files) => {
            if files.is_empty() {
                return Ok(NO_FILES.into());
            }
            let mut text = format!("Found {} {}", files.len(), plural(files.len(), "file"));
            if !info.is_empty() {
                text.push(' ');
                text.push_str(&info);
            }
            for file in &files {
                text.push('\n');
                text.push_str(file);
            }
            text
        }
        Hits::Counts(counts) => {
            let total: u64 = counts.iter().map(|(_, count)| count).sum();
            let lines: Vec<_> = counts
                .iter()
                .map(|(path, count)| match path {
                    Some(path) => format!("{path}:{count}"),
                    None => count.to_string(),
                })
                .collect();
            let body = if lines.is_empty() {
                NO_MATCHES.to_owned()
            } else {
                lines.join("\n")
            };
            let mut text = format!(
                "{body}\n\nFound {total} total {} across {} {}.",
                plural(total as usize, "occurrence"),
                counts.len(),
                plural(counts.len(), "file")
            );
            if !info.is_empty() {
                text.push_str(&format!(" with pagination = {info}"));
            }
            text
        }
        Hits::Lines(lines) => {
            let render = if grouped {
                matches_text
            } else {
                render_content
            };
            render(lines, options.line_numbers.unwrap_or(true), info)
        }
    })
}

/// How Claude Code describes a page of results: the limit that cut them
/// short and the entries skipped, where there are any.
fn pagination(limit: Option<usize>, skip: usize) -> String {
    let mut parts = Vec::new();
    if let Some(limit) = limit {
        parts.push(format!("limit: {limit}"));
    }
    if skip > 0 {
        parts.push(format!("offset: {skip}"));
    }
    parts.join(", ")
}

/// `noun`, with an `s` unless there is one.
fn plural(count: usize, noun: &str) -> String {
    match count {
        1 => noun.to_owned(),
        _ => format!("{noun}s"),
    }
}

/// The line as ripgrep prints it: the path (if any) and line number (if
/// wanted), each followed by `:` on matching lines and `-` on context
/// lines, then the text.
fn render_line(line: &Shown, path: Option<&str>, numbers: bool) -> String {
    let Shown::Line {
        number,
        matched,
        text,
    } = line
    else {
        return "--".to_owned();
    };
    let separator = if *matched { ':' } else { '-' };
    let mut line = String::new();
    if let Some(path) = path {
        line.push_str(path);
        line.push(separator);
    }
    if numbers {
        line.push_str(&number.to_string());
        line.push(separator);
    }
    line.push_str(&line_text(text));
    line
}
fn line_text(text: &LineText) -> std::borrow::Cow<'_, str> {
    match text {
        LineText::Text(line) => line.as_str().into(),
        LineText::LongMatch => "[Omitted long matching line]".into(),
        LineText::LongLine(count) => format!("[Omitted long line with {count} matches]").into(),
        LineText::LongContext => "[Omitted long context line]".into(),
    }
}
fn render_content(lines: Matches, numbers: bool, info: String) -> String {
    let lines: Vec<_> = lines
        .into_iter()
        .map(|(path, line)| render_line(&line, path.as_deref(), numbers))
        .collect();
    let body = if lines.is_empty() {
        NO_MATCHES.to_owned()
    } else {
        lines.join("\n")
    };

    if info.is_empty() {
        body
    } else {
        format!("{body}\n\n[Showing results with pagination = {info}]")
    }
}
fn matches_text(lines: Matches, numbers: bool, info: String) -> String {
    let mut last = None;
    let mut count = 0;
    let mut body = String::new();
    for (path, line) in &lines {
        if let (Some(file), Shown::Line { number, text, .. }) = (path, line) {
            if last != Some(file) {
                body.push_str(&format!("\n\n{file}"));
                last = Some(file);
            }
            body.push_str(&format!("\nLine {number}: {}", line_text(text)));
            count += 1;
        }
    }
    if count == 0 {
        return render_content(lines, numbers, info);
    }
    if !info.is_empty() {
        body.push_str(&format!("\n\n[Showing results with pagination = {info}]"));
    }
    format!(
        "Found {count} match{}{body}",
        if count == 1 { "" } else { "es" }
    )
}

#[cfg(test)]
#[path = "tests/unit/search.rs"]
mod tests;
