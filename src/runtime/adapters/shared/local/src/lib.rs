//! Shared local configuration for desktop, CLI and standalone account stores.
mod protection;
pub use protection::{protect, unprotect};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

pub fn directory() -> io::Result<PathBuf> {
    env::var_os("SYZYGY_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|p| p.join(".syzygy")))
        .ok_or_else(|| io::Error::other("set SYZYGY_HOME to a private directory"))
}

pub fn ensure_private(directory: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(directory)?.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Syzygy data directory must be private (mode 0700)",
            ));
        }
    }
    Ok(())
}
