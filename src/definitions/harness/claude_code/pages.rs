//! Render only the requested pages from the already authorized PDF bytes.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use runtime::{contracts::model::Part, engine::ToolOutcome};
use std::{env, fs, io, path::PathBuf, process::Command};

const MISSING: &str = "pdftoppm is not installed. Install poppler-utils (e.g. `brew install poppler` or `apt-get install poppler-utils`) to enable PDF page rendering.";

fn range(pages: &str) -> Result<(u32, u32), String> {
    let (a, b) = pages.split_once('-').unwrap_or((pages, pages));
    let number = |n: &str| {
        n.parse::<u32>()
            .ok()
            .filter(|v| (1..=i32::MAX as u32).contains(v))
    };
    let Some((first, last)) = number(a).zip(number(b)).filter(|(a, b)| a <= b) else {
        return Err(format!(
            "<tool_use_error>Invalid pages parameter: \"{pages}\". Give one page (\"3\") or one range (\"1-5\"), not a list. To read several pages or ranges, read each one separately. Pages are 1-indexed.</tool_use_error>"
        ));
    };
    if last - first >= 20 {
        return Err(format!(
            "<tool_use_error>Page range \"{pages}\" exceeds maximum of 20 pages per request. Please use a smaller range.</tool_use_error>"
        ));
    }
    Ok((first, last))
}

// Do not let a file in the current project shadow a PATH installation.
fn renderer() -> Option<PathBuf> {
    let name = format!("pdftoppm{}", env::consts::EXE_SUFFIX);
    env::split_paths(&env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(&name))
        .find(|p| p.is_file())
}

pub(super) fn render(bytes: &[u8], pages: &str) -> Result<ToolOutcome, String> {
    let (first, last) = range(pages)?;
    let program = renderer().ok_or(MISSING)?;
    let failed = |e: io::Error| format!("PDF page rendering failed: {e}");
    let folder = tempfile::tempdir().map_err(failed)?;
    fs::write(folder.path().join("input.pdf"), bytes).map_err(failed)?;
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let result = command
        .current_dir(folder.path())
        .args([
            "-f",
            &first.to_string(),
            "-l",
            &last.to_string(),
            "-scale-to",
            "1600",
            "-png",
            "input.pdf",
            "page",
        ])
        .output()
        .map_err(failed)?;
    if !result.status.success() {
        return Err(format!(
            "PDF page rendering failed: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        ));
    }
    let mut files = fs::read_dir(folder.path())
        .map_err(failed)?
        .map(|e| e.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()
        .map_err(failed)?;
    files.retain(|p| p.extension().is_some_and(|ext| ext == "png"));
    files.sort();
    if files.is_empty() {
        return Err("The PDF contains no pages in that range.".into());
    }
    let mut outcome = ToolOutcome::ok("");
    for path in files {
        outcome = outcome.with_part(Part::Image {
            media_type: "image/png".into(),
            data: STANDARD.encode(fs::read(path).map_err(failed)?),
        });
    }
    Ok(outcome)
}
