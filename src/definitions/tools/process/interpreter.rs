use super::*;
use tempfile::NamedTempFile;

/// Has bash run the file named by its argument, as if the file's text had
/// been the argument: `$0`, `$#`, line numbers and standard input are the same.
const RUN_FILE: &str = r#"IFS= read -rd "" __line <"$1"; eval "shift; unset -v __line; $__line""#;

/// The arguments that start `argv`, with a file to keep until its process has
/// ended. Records and approvals show `argv` itself.
///
/// Git Bash damages a line it gets from Windows as an argument. It drops what
/// follows about 8,000 characters, and every later line of one without spaces.
/// It also halves backslashes. None of this is an error, so a cut command can
/// even succeed. From a file it reads the line as it is.
pub(super) fn startable(argv: &[String]) -> io::Result<(Vec<String>, Option<NamedTempFile>)> {
    let [program, flag, line] = argv else {
        return Ok((argv.to_vec(), None));
    };
    if !cfg!(windows) || !matches!(flag.as_str(), "-c" | "-lc") || !git_bash(Path::new(program)) {
        return Ok((argv.to_vec(), None));
    }
    let mut file = script_file()?;
    file.write_all(line.as_bytes())?;
    let path = file.path().to_string_lossy().replace('\\', "/");
    let argv = [program, flag, RUN_FILE, "/usr/bin/bash", &path];
    Ok((argv.map(str::to_owned).to_vec(), Some(file)))
}

/// Windows deletes the file once it is closed, so a host that is killed leaves
/// no commands behind.
fn script_file() -> io::Result<NamedTempFile> {
    tempfile::Builder::new()
        .prefix("syzygy-")
        .suffix(".sh")
        .make(|path| {
            let mut options = File::options();
            options.write(true).create_new(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
                options.custom_flags(FILE_FLAG_DELETE_ON_CLOSE);
            }
            options.open(path)
        })
}

/// Whether this is a bash built for Windows. WSL's reads other paths and
/// lives with Windows itself, which a bare name finds first.
fn git_bash(program: &Path) -> bool {
    program.is_absolute()
        && program
            .file_stem()
            .is_some_and(|stem| stem.eq_ignore_ascii_case("bash"))
        && !std::env::var_os("SystemRoot").is_some_and(|windows| {
            let lower = |path: &Path| path.to_string_lossy().to_lowercase().replace('/', "\\");
            lower(program).starts_with(&lower(Path::new(&windows)))
        })
}

/// The program that reads a command line, and how it is invoked.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Interpreter {
    /// bash, zsh or sh: `<path> -c <line>`, or `-lc` for a login shell.
    Posix(PathBuf),
    /// Windows PowerShell or pwsh: `<path> [-NoProfile] -Command <line>`;
    /// a login shell loads the user's profile.
    PowerShell(PathBuf),
}

impl Interpreter {
    /// bash: on Windows Git for Windows' bash, never WSL's; elsewhere
    /// `/bin/bash`. `SYZYGY_GIT_BASH` names another.
    pub fn bash() -> io::Result<Self> {
        if let Some(path) = std::env::var_os("SYZYGY_GIT_BASH") {
            return Ok(Self::Posix(path.into()));
        }
        if !cfg!(windows) {
            return Ok(Self::Posix("/bin/bash".into()));
        }
        let mut candidates: Vec<PathBuf> = ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
            .iter()
            .filter_map(std::env::var_os)
            .flat_map(|base| {
                let base = PathBuf::from(base);
                [base.join("Git"), base.join("Programs").join("Git")]
            })
            .map(|git| git.join("bin").join("bash.exe"))
            .collect();
        // git.exe in PATH lives in <git>\cmd or <git>\bin.
        if let Some(path) = std::env::var_os("PATH") {
            for directory in std::env::split_paths(&path) {
                if directory.join("git.exe").is_file()
                    && let Some(git) = directory.parent()
                {
                    candidates.push(git.join("bin").join("bash.exe"));
                }
            }
        }
        candidates
            .into_iter()
            .find(|path| path.is_file())
            .map(Self::Posix)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "Git Bash was not found; install Git for Windows or set SYZYGY_GIT_BASH",
                )
            })
    }

    /// The user's shell as Codex picks it: PowerShell on Windows (pwsh when
    /// installed), and `$SHELL` or bash elsewhere.
    pub fn user() -> Self {
        if cfg!(windows) {
            let pwsh = std::env::var_os("PATH").and_then(|path| {
                std::env::split_paths(&path)
                    .map(|directory| directory.join("pwsh.exe"))
                    .find(|path| path.is_file())
            });
            return Self::PowerShell(pwsh.unwrap_or_else(|| "powershell.exe".into()));
        }
        let shell = std::env::var_os("SHELL").map_or_else(|| "/bin/bash".into(), PathBuf::from);
        Self::Posix(shell)
    }

    /// The shell's name, such as `bash`, `zsh` or `powershell`.
    pub fn name(&self) -> String {
        let (Self::Posix(path) | Self::PowerShell(path)) = self;
        let stem = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        match self {
            Self::PowerShell(_) if stem != "pwsh" => "powershell".into(),
            _ => stem,
        }
    }

    /// The program and arguments that run `line`.
    pub fn argv(&self, line: &str, login: bool) -> Vec<String> {
        match self {
            Self::Posix(path) => vec![
                path.to_string_lossy().into_owned(),
                if login { "-lc" } else { "-c" }.into(),
                line.into(),
            ],
            Self::PowerShell(path) => {
                let mut argv = vec![path.to_string_lossy().into_owned()];
                if !login {
                    argv.push("-NoProfile".into());
                }
                argv.extend(["-Command".into(), line.into()]);
                argv
            }
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_killed_host_leaves_no_script_behind() {
        let argv = Interpreter::bash().unwrap().argv("echo secret", false);
        let (started_as, file) = startable(&argv).unwrap();
        let (file, path) = file.unwrap().into_parts();
        assert_eq!(started_as[4], path.to_string_lossy().replace('\\', "/"));
        // Windows closes a dead process's files. Nothing else runs for it.
        let path = path.keep().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "echo secret");
        drop(file);
        assert!(!path.exists());
    }
}
