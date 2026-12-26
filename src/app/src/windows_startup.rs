//! Direct launches of the Windows app installed by scripts/install-desktop.ps1.
use super::{AccountStore, ChatOptions, Chats, Home, Result, connect_chats, desktop};
use std::{
    fs,
    io::ErrorKind,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::Duration,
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
// checkout that owns the settings beside the executable. Never use Explorer's cwd.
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
    let home = desktop::interactive(Home::new(AccountStore::default_location()?, None));
    let store = match std::env::var("SYZYGY_DATABASE_URL") {
        Ok(url) => connect_chats(&url, &home)?,
        Err(_) => {
            let settings = fs::read_to_string(root.join(".env"))
                .map_err(|_| "Cannot read the local database settings. Run scripts/postgres.ps1 in the Syzygy checkout.")?;
            let url = database_url(&settings)
                .ok_or("Missing SYZYGY_DATABASE_URL in the Syzygy .env file.")?;
            local_chats(url, &home)?
        }
    };
    let options = ChatOptions {
        workspace: root,
        ..Default::default()
    };
    desktop::open(home, options, None, store)
}

fn database_url(settings: &str) -> Option<&str> {
    settings
        .lines()
        .filter_map(|line| line.trim().strip_prefix("SYZYGY_DATABASE_URL="))
        .map(str::trim)
        .find(|url| !url.is_empty())
}

fn docker(args: &[&str]) -> Result<bool> {
    // CREATE_NO_WINDOW keeps the Docker CLI from opening terminal windows.
    Ok(Command::new("docker.exe")
        .args(args)
        .creation_flags(0x08000000)
        .output()
        .map_err(|_| "Cannot run Docker. Check that Docker Desktop is installed.")?
        .status
        .success())
}

fn local_chats(url: &str, home: &Home) -> Result<Chats> {
    match connect_chats(url, home) {
        Ok(store) => return Ok(store),
        Err(error) if !url.ends_with("@127.0.0.1:5434/syzygy") => return Err(error),
        Err(_) => {}
    }
    if !docker(&["info", "--format", "{{.ServerVersion}}"])?
        && !docker(&["desktop", "start", "--timeout", "90"])?
    {
        return Err("Docker Desktop could not start. Open Docker Desktop and try again.".into());
    }
    if !docker(&["start", "syzygy-postgres"])? {
        return Err(
            "Cannot start syzygy-postgres. Check Docker Desktop or run scripts/postgres.ps1."
                .into(),
        );
    }
    for _ in 0..60 {
        if docker(&[
            "exec",
            "syzygy-postgres",
            "pg_isready",
            "-q",
            "-h",
            "127.0.0.1",
            "-U",
            "syzygy",
            "-d",
            "syzygy",
        ])? {
            return connect_chats(url, home);
        }
        thread::sleep(Duration::from_millis(500));
    }
    Err("The local PostgreSQL database did not become ready.".into())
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

    #[test]
    fn reads_only_the_app_database_from_local_settings() {
        let text = "SYZYGY_TEST_DATABASE_URL=test\r\n SYZYGY_DATABASE_URL=postgres://localhost/app?x=y \r\n";
        assert_eq!(database_url(text), Some("postgres://localhost/app?x=y"));
        assert_eq!(
            database_url("SYZYGY_TEST_DATABASE_URL=test\nSYZYGY_DATABASE_URL= "),
            None
        );
    }
}
