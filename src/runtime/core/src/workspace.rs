//! The directory a chat's tools work in, and the paths a model names in it.

pub mod project;

use std::{
    io,
    path::{Component, Path, PathBuf},
};

/// A chat's workspace: a canonical directory. File tools reach only paths
/// inside it; commands start in it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Workspace {
    root: PathBuf,
}

impl Workspace {
    /// The workspace at `root`, which must be an existing directory.
    pub fn new(root: impl AsRef<Path>) -> io::Result<Self> {
        let root = root.as_ref().canonicalize()?;
        if !root.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "a workspace is a directory",
            ));
        }
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The path a model named, absolute or relative to the root, as a path
    /// inside the workspace. `..` is resolved by its text, and the nearest
    /// existing ancestor must also be inside once links are followed, so
    /// neither escapes the workspace. The path itself need not exist, but a
    /// link whose target is missing is refused: a write through it would
    /// make a file wherever it points.
    pub fn resolve(&self, path: &str) -> io::Result<PathBuf> {
        if path.trim().is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "an empty path"));
        }
        let named = Path::new(path);
        let joined = if named.is_absolute() {
            named.to_path_buf()
        } else {
            self.root.join(named)
        };
        let mut lexical = PathBuf::new();
        for part in joined.components() {
            match part {
                Component::ParentDir => {
                    lexical.pop();
                }
                Component::CurDir => {}
                other => lexical.push(other),
            }
        }
        let outside = || {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{path} is outside the workspace {}", self.root.display()),
            )
        };
        let lexical = canonical_prefix(&lexical);
        if !lexical.starts_with(&self.root) {
            return Err(outside());
        }
        let mut existing = lexical.as_path();
        while existing.symlink_metadata().is_err() {
            existing = existing.parent().ok_or_else(outside)?;
        }
        if !existing.canonicalize()?.starts_with(&self.root) {
            return Err(outside());
        }
        Ok(lexical)
    }

    /// A path inside the workspace as the log names it: relative to the
    /// root, with `/` between its parts.
    pub fn relative(&self, path: &Path) -> String {
        let parts: Vec<_> = path
            .strip_prefix(&self.root)
            .unwrap_or(path)
            .components()
            .map(|part| part.as_os_str().to_string_lossy())
            .collect();
        parts.join("/")
    }
}

/// `path` with its longest existing prefix in canonical form, so it
/// compares with the canonical root (on Windows, the `\\?\` form).
fn canonical_prefix(path: &Path) -> PathBuf {
    let mut existing = path;
    let mut rest = Vec::new();
    loop {
        if let Ok(canonical) = existing.canonicalize() {
            let mut full = canonical;
            for part in rest.iter().rev() {
                full.push(part);
            }
            return full;
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// `path` as people and programs write it: on Windows without the `\\?\`
/// prefix canonical paths carry, which shells and models do not expect.
pub fn plain(path: &Path) -> PathBuf {
    // Windows may supply a short TEMP alias while canonicalization returns
    // its long spelling. Normalize even a not-yet-created child for display.
    #[cfg(windows)]
    let long;
    #[cfg(windows)]
    let path = if path.is_absolute() && path.as_os_str().as_encoded_bytes().contains(&b'~') {
        long = canonical_prefix(path);
        long.as_path()
    } else {
        path
    };
    let text = path.to_string_lossy();
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{unc}"));
    }
    match text.strip_prefix(r"\\?\") {
        Some(local) if local.as_bytes().get(1) == Some(&b':') => PathBuf::from(local),
        _ => path.to_path_buf(),
    }
}

#[cfg(all(windows, test))]
#[test]
fn short_and_long_temp_aliases_resolve_to_the_same_workspace() {
    let root = tempfile::Builder::new()
        .prefix("syzygy long folder name ")
        .tempdir()
        .unwrap();
    let output = std::process::Command::new("cmd.exe")
        .current_dir(root.path())
        .args(["/D", "/C", "for %I in (.) do @echo %~fsI"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let short = String::from_utf8(output.stdout).unwrap();
    let alias = Path::new(short.trim());
    let ws = Workspace::new(root.path()).unwrap();
    assert_eq!(plain(&alias.join("new")), plain(&ws.root().join("new")));
    assert_eq!(ws.resolve(alias.to_str().unwrap()).unwrap(), ws.root());
    assert!(ws.resolve("..").is_err());
}
