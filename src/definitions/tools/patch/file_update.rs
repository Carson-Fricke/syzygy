// Ported from openai/codex `codex-rs/apply-patch/src/file_update.rs` at
// `rust-v0.179.0` (def35dc), Apache License 2.0; see
// `../third_party/codex/LICENSE`. Changed: it updates text the caller read
// rather than reading the file, and leaves out the unified diff Codex shows
// its user.

//! An update hunk's new text for a file: where each chunk's lines are, and
//! what replaces them.

use super::PatchError;
use super::parser::UpdateFileChunk;
use super::seek;
use super::text_file::Replacement;
use super::text_file::SourceFile;

/// `original` with `chunks` applied. `path` names the file in errors, as
/// Codex names it: absolute, in the platform's form.
pub(super) fn derive_new_contents(
    original: &str,
    path: &str,
    chunks: &[UpdateFileChunk],
) -> Result<String, PatchError> {
    let mut source_file = SourceFile::parse(original);
    let original_lines = source_file.line_texts();
    let replacements = compute_replacements(&original_lines, path, chunks)?;
    source_file.apply_replacements(&replacements);
    Ok(source_file.into_contents())
}

/// The replacements that turn `original_lines` into the new lines, in file
/// order, each as (start index, lines replaced, new lines).
fn compute_replacements(
    original_lines: &[String],
    path: &str,
    chunks: &[UpdateFileChunk],
) -> Result<Vec<Replacement>, PatchError> {
    let mut replacements: Vec<Replacement> = Vec::new();
    let mut line_index: usize = 0;

    for chunk in chunks {
        // A chunk with a `change_context` line continues the search after it.
        if let Some(ctx_line) = &chunk.change_context {
            if let Some(idx) = seek::seek_sequence(
                original_lines,
                std::slice::from_ref(ctx_line),
                line_index,
                /*eof*/ false,
            ) {
                line_index = idx + 1;
            } else {
                return Err(PatchError::ComputeReplacements(format!(
                    "Failed to find context '{ctx_line}' in {path}"
                )));
            }
        }

        if chunk.old_lines.is_empty() {
            replacements.push((original_lines.len(), 0, chunk.new_lines.clone()));
            continue;
        }

        // Find the chunk's old lines in the file and replace them. Often the
        // last old line is an empty string standing for the newline that ends
        // the region. `SourceFile` keeps that ending on the line before rather
        // than as a line of its own, so if the lines are not found and the
        // last is empty, look again without it, so changes at the end of a
        // file are found.
        let mut pattern: &[String] = &chunk.old_lines;
        let mut found =
            seek::seek_sequence(original_lines, pattern, line_index, chunk.is_end_of_file);

        let mut new_slice: &[String] = &chunk.new_lines;

        if found.is_none() && pattern.last().is_some_and(String::is_empty) {
            // Retry without the trailing empty line, which stands for the
            // file's final newline.
            pattern = &pattern[..pattern.len() - 1];
            if new_slice.last().is_some_and(String::is_empty) {
                new_slice = &new_slice[..new_slice.len() - 1];
            }

            found = seek::seek_sequence(original_lines, pattern, line_index, chunk.is_end_of_file);
        }

        if let Some(start_idx) = found {
            // Context lines are on both sides of a chunk. Keep the file's own
            // lines in their place so their text and endings survive, which
            // matters most in files with mixed line endings.
            let mut old_start = 0;
            let mut new_start = 0;
            for &(old_context, new_context) in &chunk.context_line_indices {
                // A trailing empty context line may have been dropped from
                // `pattern` and `new_slice` above as the final newline.
                if old_context >= pattern.len() || new_context >= new_slice.len() {
                    break;
                }
                if old_start != old_context || new_start != new_context {
                    replacements.push((
                        start_idx + old_start,
                        old_context - old_start,
                        new_slice[new_start..new_context].to_vec(),
                    ));
                }
                old_start = old_context + 1;
                new_start = new_context + 1;
            }
            if old_start != pattern.len() || new_start != new_slice.len() {
                replacements.push((
                    start_idx + old_start,
                    pattern.len() - old_start,
                    new_slice[new_start..].to_vec(),
                ));
            }
            line_index = start_idx + pattern.len();
        } else {
            return Err(PatchError::ComputeReplacements(format!(
                "Failed to find expected lines in {}:\n{}",
                path,
                chunk.old_lines.join("\n"),
            )));
        }
    }

    replacements.sort_by_key(|(index, _, _)| *index);

    Ok(replacements)
}
