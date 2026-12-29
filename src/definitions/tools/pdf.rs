//! Bounded rendering from bytes the caller has already obtained permission to read.
use crate::process;
use std::{
    env, fs,
    io::{self, Read},
    path::PathBuf,
    time::Duration,
};

pub const MAX_PAGES: u32 = 20;
const MAX_BYTES: u64 = 32 * 1024 * 1024;

pub enum RenderError {
    Unavailable,
    Failed(String),
    Empty,
}

impl From<io::Error> for RenderError {
    fn from(error: io::Error) -> Self {
        Self::Failed(error.to_string())
    }
}

// Do not let a file in the current project shadow a PATH installation.
fn renderer() -> Option<PathBuf> {
    let name = format!("pdftoppm{}", env::consts::EXE_SUFFIX);
    env::split_paths(&env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(&name))
        .find(|p| p.is_file())
}

pub fn render(
    bytes: &[u8],
    (first, last): (u32, u32),
    cancelled: impl Fn() -> bool,
) -> Result<Vec<Vec<u8>>, RenderError> {
    use RenderError::*;
    if first == 0 || last < first || last - first >= MAX_PAGES {
        return Err(Failed("Invalid PDF page range".into()));
    }
    let program = renderer().ok_or(Unavailable)?;
    let folder = tempfile::tempdir()?;
    fs::write(folder.path().join("input.pdf"), bytes)?;
    let argv = [
        program
            .into_os_string()
            .into_string()
            .map_err(|_| Unavailable)?,
        "-f".into(),
        first.to_string(),
        "-l".into(),
        last.to_string(),
        "-scale-to".into(),
        "1600".into(),
        "-png".into(),
        "input.pdf".into(),
        "page".into(),
    ];
    let result = process::run_until(
        &argv,
        folder.path(),
        Duration::from_secs(60),
        8192,
        std::process::Stdio::null(),
        &cancelled,
    )?;
    if result.timed_out {
        return Err(Failed("renderer timed out".into()));
    }
    if result.code != Some(0) {
        return Err(Failed(result.stderr.trim().to_owned()));
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(folder.path())? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_file() && path.extension().is_some_and(|ext| ext == "png") {
            if files.len() > (last - first) as usize {
                return Err(Failed("Too many pages".into()));
            }
            files.push(path);
        }
    }
    if files.is_empty() {
        return Err(Empty);
    }
    files.sort();
    let mut remaining = MAX_BYTES;
    files
        .into_iter()
        .map(|path| {
            if cancelled() {
                return Err(Failed("Command cancelled".into()));
            }
            let mut png = Vec::new();
            fs::File::open(path)?
                .take(remaining + 1)
                .read_to_end(&mut png)?;
            remaining = remaining
                .checked_sub(png.len() as u64)
                .ok_or_else(|| Failed("Rendered pages exceed 32 MiB".into()))?;
            Ok(png)
        })
        .collect()
}
