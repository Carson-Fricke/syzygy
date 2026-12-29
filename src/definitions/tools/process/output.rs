//! Files used to exchange task output and working directories with child processes.
use runtime::workspace::{Workspace, plain};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub fn transcript(directory: &Path, prefix: &str, suffix: &str) -> io::Result<PathBuf> {
    fs::create_dir_all(directory)?;
    let (_, path) = tempfile::Builder::new()
        .prefix(prefix)
        .suffix(suffix)
        .tempfile_in(directory)?
        .keep()?;
    Ok(plain(&path))
}

pub struct DirectoryReport(tempfile::NamedTempFile);

impl DirectoryReport {
    pub fn new() -> io::Result<Self> {
        tempfile::NamedTempFile::new().map(Self)
    }
    pub fn path(&self) -> &Path {
        self.0.path()
    }
    pub fn read(self, workspace: &Workspace) -> Option<PathBuf> {
        use std::io::Read;
        let mut value = String::new();
        self.0
            .as_file()
            .take(32769)
            .read_to_string(&mut value)
            .ok()?;
        if value.is_empty() || value.len() > 32768 {
            return None;
        }
        Some(
            workspace
                .resolve(value.trim_end_matches(['\n', '\r']))
                .ok()
                .filter(|p| p.is_dir())
                .map(|p| plain(&p))
                .unwrap_or_else(|| plain(workspace.root())),
        )
    }
}
