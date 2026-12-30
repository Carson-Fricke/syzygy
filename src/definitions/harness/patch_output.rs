// Ported from openai/codex at `rust-v0.179.0` (def35dc), Apache License 2.0;
// see `../third_party/codex/LICENSE`. From `codex-rs/apply-patch/src/lib.rs`
// (`print_summary`, `apply_hunks_with_options`),
// `codex-rs/core/src/tools/mod.rs` (`format_exec_output_for_model`),
// `codex-rs/core/src/tools/handlers/apply_patch.rs`
// (`patch_verification_error`), `codex-rs/core/src/apply_patch.rs` and
// `codex-rs/core/src/tools/events.rs`. Changed: the output is not truncated
// to the model's budget.

//! The texts Codex's freeform `apply_patch` returns to the model.

use std::{io, time::Duration};

use syzygy_local_tools::patch::{Change, Kind, PatchError};

/// What the tool returns when the host declines a patch.
pub const DECLINED: &str = "patch rejected by user";

/// Codex's summary of an applied patch: the files added, then modified,
/// then deleted, each as the patch writes it, a moved file by its
/// destination.
pub fn summary(changes: &[Change]) -> String {
    summary_with(changes, str::to_owned)
}

pub fn summary_with(changes: &[Change], display: impl Fn(&str) -> String) -> String {
    let (mut added, mut modified, mut deleted) = (Vec::new(), Vec::new(), Vec::new());
    for change in changes {
        match &change.kind {
            Kind::Add => added.push(&change.written),
            Kind::Update { move_to } => {
                modified.push(move_to.as_ref().map_or(&change.written, |to| &to.written))
            }
            Kind::Delete => deleted.push(&change.written),
        }
    }
    let mut out = String::from("Success. Updated the following files:\n");
    for (mark, paths) in [("A", added), ("M", modified), ("D", deleted)] {
        for path in paths {
            out.push_str(&format!("{mark} {}\n", display(path)));
        }
    }
    out
}

/// A finished run as Codex reports it to the model: its exit code, its wall
/// time in seconds to one decimal place, and its output.
pub fn exec_output(exit_code: i32, wall_time: Duration, output: &str) -> String {
    // Rounded as Codex rounds it, in single precision.
    let duration_seconds = (wall_time.as_secs_f32() * 10.0).round() / 10.0;
    format!("Exit code: {exit_code}\nWall time: {duration_seconds} seconds\nOutput:\n{output}")
}

/// What the tool returns for committed changes that took `wall_time`.
pub fn applied(changes: &[Change], wall_time: Duration) -> String {
    exec_output(0, wall_time, &summary(changes))
}

/// What the tool returns when [`syzygy_local_tools::patch::commit`] fails after `wall_time`:
/// the error's message, without its cause, as Codex prints it.
pub fn not_applied(error: &io::Error, wall_time: Duration) -> String {
    exec_output(1, wall_time, &format!("{error}\n"))
}

/// What the tool returns for a patch [`syzygy_local_tools::patch::plan`] refused.
pub fn refused(error: &PatchError) -> String {
    match error {
        PatchError::Empty => format!("patch rejected: {error}"),
        _ => format!("apply_patch verification failed: {error}"),
    }
}
