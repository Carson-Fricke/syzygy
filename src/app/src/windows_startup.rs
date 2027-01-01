//! Direct launches of the Windows app installed by scripts/install-desktop.ps1.
use super::{ChatOptions, Home, Result, desktop, open_chats};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};
use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MessageBoxW};

pub(super) fn launch() {
    if let Err(error) = open() {
        let message: Vec<u16> = format!("Syzygy couldn't start.\n\n{error}\0")
            .encode_utf16()
            .collect();
        // SAFETY: Both strings are NUL-terminated and live through the dialog.
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                message.as_ptr(),
                windows_sys::w!("Syzygy"),
                MB_ICONERROR,
            );
        }
        std::process::exit(1);
    }
}

// A release may be built in a temporary worktree. The installer records the
// checkout to open beside the executable. Never use Explorer's cwd.
fn workspace(exe: &Path) -> Result<PathBuf> {
    let config = exe.with_extension("workspace");
    let root = match fs::read_to_string(&config) {
        Ok(value) => {
            let path = PathBuf::from(value.trim());
            if !path.is_absolute() {
                return Err(format!(
                    "Expected an absolute workspace path in {}.",
                    config.display()
                )
                .into());
            }
            path
        }
        // Support development builds and installations created before the path was recorded.
        Err(e) if e.kind() == ErrorKind::NotFound => {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
        }
        Err(e) => return Err(format!("Cannot read {}. {e}", config.display()).into()),
    };
    if !root.is_dir() {
        return Err(format!("Cannot open the Syzygy workspace at {}. Run scripts/install-desktop.ps1 from your Syzygy checkout.", root.display()).into());
    }
    Ok(root.canonicalize()?)
}

fn open() -> Result<()> {
    let root = workspace(&std::env::current_exe()?)?;
    let home = desktop::interactive(Home::open(None)?);
    let store = open_chats(&home)?;
    let options = ChatOptions {
        workspace: root,
        ..Default::default()
    };
    desktop::open(home, options, None, store)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_workspace_is_independent_of_build_and_launch_directories() {
        let install = tempfile::tempdir().unwrap();
        let checkout = install.path().join("Syzygy source");
        fs::create_dir(&checkout).unwrap();
        let exe = install.path().join("Syzygy.exe");
        let config = install.path().join("Syzygy.workspace");
        fs::write(&config, format!("{}\r\n", checkout.display())).unwrap();
        assert_eq!(workspace(&exe).unwrap(), checkout.canonicalize().unwrap());
        fs::remove_dir(&checkout).unwrap();
        assert!(workspace(&exe).is_err());
        fs::write(&config, ".").unwrap();
        assert!(workspace(&exe).is_err());
    }
}
