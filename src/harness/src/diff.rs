//! Unified diffs of text files, for the file changes the tools report.

use std::iter::{once, repeat_n};

use runtime::contracts::model::{ChangeKind, FileChange, ToolEffect};

/// Unchanged lines shown around each change.
const CONTEXT: usize = 3;
/// The most cells of the table that finds the unchanged lines inside a
/// change. A larger change shows all its old lines replaced by its new ones.
const COMPARED: usize = 1 << 20;

/// The change from `before` to `after` of the file at `path`, relative to
/// the workspace, as the log records it beside the call.
pub fn effect(path: &str, before: Option<&str>, after: Option<&str>) -> ToolEffect {
    let kind = match (before, after) {
        (None, _) => ChangeKind::Added,
        (Some(_), None) => ChangeKind::Deleted,
        (Some(_), Some(_)) => ChangeKind::Modified,
    };
    ToolEffect::FileChange(FileChange {
        path: path.to_owned(),
        kind,
        diff: unified(path, before, after),
    })
}

/// What a line of the diff does.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Line {
    Kept,
    Removed,
    Added,
}

/// A unified diff from `old` to `new` of the file at `path`, relative to
/// the workspace. `None` is a file that does not exist: the side of a
/// created or deleted file is `/dev/null`. Lines keep their own endings,
/// and a last line without one is marked as git marks it.
pub fn unified(path: &str, old: Option<&str>, new: Option<&str>) -> String {
    let side = |text: Option<&str>, prefix: &str| match text {
        Some(_) => format!("{prefix}/{path}"),
        None => "/dev/null".to_owned(),
    };
    let mut diff = format!("--- {}\n+++ {}\n", side(old, "a"), side(new, "b"));
    let (old, new) = (lines(old), lines(new));
    let script = script(&old, &new);
    // Where each step of the script starts in the old and the new file, and
    // where the last one ends.
    let at: Vec<(usize, usize)> = once((0, 0))
        .chain(script.iter().scan((0, 0), |at, line| {
            match line {
                Line::Kept => *at = (at.0 + 1, at.1 + 1),
                Line::Removed => at.0 += 1,
                Line::Added => at.1 += 1,
            }
            Some(*at)
        }))
        .collect();
    for (start, end) in hunks(&script) {
        let ((i, j), (to_i, to_j)) = (at[start], at[end]);
        diff.push_str(&format!(
            "@@ -{} +{} @@\n",
            range(i, to_i - i),
            range(j, to_j - j)
        ));
        for (line, &(i, j)) in script[start..end].iter().zip(&at[start..end]) {
            match line {
                Line::Kept => push(&mut diff, ' ', old[i]),
                Line::Removed => push(&mut diff, '-', old[i]),
                Line::Added => push(&mut diff, '+', new[j]),
            }
        }
    }
    diff
}

/// A file's lines, each with its ending.
fn lines(text: Option<&str>) -> Vec<&str> {
    text.map_or_else(Vec::new, |text| text.split_inclusive('\n').collect())
}

/// A hunk's lines on one side: its first line, counted from 1, and how many
/// there are. A side with no lines names the line before the hunk.
fn range(start: usize, count: usize) -> String {
    match count {
        0 => format!("{start},0"),
        1 => format!("{}", start + 1),
        _ => format!("{},{count}", start + 1),
    }
}

fn push(diff: &mut String, mark: char, line: &str) {
    diff.push(mark);
    diff.push_str(line);
    if !line.ends_with('\n') {
        diff.push_str("\n\\ No newline at end of file\n");
    }
}

/// The steps that turn `old` into `new`: the lines both start and end with
/// are kept, and inside the change as few lines as possible are removed and
/// added.
fn script(old: &[&str], new: &[&str]) -> Vec<Line> {
    let head = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let tail = old[head..]
        .iter()
        .rev()
        .zip(new[head..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (a, b) = (&old[head..old.len() - tail], &new[head..new.len() - tail]);
    let mut script = vec![Line::Kept; head];
    if (a.len() + 1).saturating_mul(b.len() + 1) <= COMPARED {
        script.extend(fewest(a, b));
    } else {
        script.extend(repeat_n(Line::Removed, a.len()));
        script.extend(repeat_n(Line::Added, b.len()));
    }
    script.extend(repeat_n(Line::Kept, tail));
    script
}

/// The fewest removals and additions that turn `a` into `b`, through their
/// longest common subsequence. Removals come before additions.
fn fewest(a: &[&str], b: &[&str]) -> Vec<Line> {
    let width = b.len() + 1;
    // common[i * width + j]: the longest common subsequence of a[i..], b[j..].
    let mut common = vec![0u32; (a.len() + 1) * width];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            common[i * width + j] = if a[i] == b[j] {
                common[(i + 1) * width + j + 1] + 1
            } else {
                common[(i + 1) * width + j].max(common[i * width + j + 1])
            };
        }
    }
    let mut script = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            script.push(Line::Kept);
            (i, j) = (i + 1, j + 1);
        } else if i < a.len()
            && (j == b.len() || common[(i + 1) * width + j] >= common[i * width + j + 1])
        {
            script.push(Line::Removed);
            i += 1;
        } else {
            script.push(Line::Added);
            j += 1;
        }
    }
    script
}

/// The hunks of a script, as ranges of its steps: each change with up to
/// [`CONTEXT`] kept lines on either side, joined where those meet.
fn hunks(script: &[Line]) -> Vec<(usize, usize)> {
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    for (n, line) in script.iter().enumerate() {
        if *line == Line::Kept {
            continue;
        }
        let (start, end) = (
            n.saturating_sub(CONTEXT),
            (n + 1 + CONTEXT).min(script.len()),
        );
        match hunks.last_mut() {
            Some(last) if start <= last.1 => last.1 = end,
            _ => hunks.push((start, end)),
        }
    }
    hunks
}

#[cfg(test)]
#[path = "../tests/unit/diff.rs"]
mod tests;
