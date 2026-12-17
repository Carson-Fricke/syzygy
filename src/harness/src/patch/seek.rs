// Ported from openai/codex `codex-rs/apply-patch/src/seek_sequence.rs` at
// `rust-v0.179.0` (def35dc), Apache License 2.0; see
// `third_party/codex/LICENSE`. Unchanged but for comments.

//! Finding a chunk's lines in a file, with less strict matches tried after
//! the exact one.

/// Where `pattern` first occurs in `lines` at or after `start`, if anywhere.
///
/// Matches are tried with decreasing strictness: exactly, then ignoring
/// trailing whitespace, then ignoring whitespace at both ends, then also
/// treating typographic dashes, quotes and spaces as their ASCII forms. With
/// `eof`, the search starts where the pattern would end the file, so a chunk
/// meant for the end of a file matches there first.
///
/// An empty pattern matches at `start`; a pattern longer than the file
/// matches nowhere.
pub(super) fn seek_sequence(
    lines: &[String],
    pattern: &[String],
    start: usize,
    eof: bool,
) -> Option<usize> {
    if pattern.is_empty() {
        return Some(start);
    }

    // A pattern longer than the file cannot match, and the loops below would
    // slice past its end.
    if pattern.len() > lines.len() {
        return None;
    }
    let search_start = if eof && lines.len() >= pattern.len() {
        let eof_start = lines.len() - pattern.len();
        eof_start.max(start)
    } else {
        start
    };
    // Exact match first.
    for i in search_start..=lines.len().saturating_sub(pattern.len()) {
        if lines[i..i + pattern.len()] == *pattern {
            return Some(i);
        }
    }
    // Then ignoring trailing whitespace.
    for i in search_start..=lines.len().saturating_sub(pattern.len()) {
        let mut ok = true;
        for (p_idx, pat) in pattern.iter().enumerate() {
            if lines[i + p_idx].trim_end() != pat.trim_end() {
                ok = false;
                break;
            }
        }
        if ok {
            return Some(i);
        }
    }
    // Then ignoring whitespace at both ends.
    for i in search_start..=lines.len().saturating_sub(pattern.len()) {
        let mut ok = true;
        for (p_idx, pat) in pattern.iter().enumerate() {
            if lines[i + p_idx].trim() != pat.trim() {
                ok = false;
                break;
            }
        }
        if ok {
            return Some(i);
        }
    }

    // Last, the most permissive pass: compare after turning common Unicode
    // punctuation into ASCII, so a patch written with plain ASCII still
    // applies to a file with typographic dashes, quotes or spaces, much as
    // `git apply` tolerates them.
    fn normalise(s: &str) -> String {
        s.trim()
            .chars()
            .map(|c| match c {
                // Dashes and hyphens become '-'.
                '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
                | '\u{2212}' => '-',
                // Typographic single quotes become '\''.
                '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
                // Typographic double quotes become '"'.
                '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
                // Non-breaking and other odd spaces become ' '.
                '\u{00A0}' | '\u{2002}' | '\u{2003}' | '\u{2004}' | '\u{2005}' | '\u{2006}'
                | '\u{2007}' | '\u{2008}' | '\u{2009}' | '\u{200A}' | '\u{202F}' | '\u{205F}'
                | '\u{3000}' => ' ',
                other => other,
            })
            .collect::<String>()
    }

    for i in search_start..=lines.len().saturating_sub(pattern.len()) {
        let mut ok = true;
        for (p_idx, pat) in pattern.iter().enumerate() {
            if normalise(&lines[i + p_idx]) != normalise(pat) {
                ok = false;
                break;
            }
        }
        if ok {
            return Some(i);
        }
    }

    None
}

#[cfg(test)]
#[path = "../../tests/unit/patch_seek.rs"]
mod tests;
