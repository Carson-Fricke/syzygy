use super::*;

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
