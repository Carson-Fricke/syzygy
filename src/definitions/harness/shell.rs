//! Scheduling only. Even a recognized command uses the original handler,
//! including its permission checks, process limits and cancellation.
use runtime::engine::{Tool, ToolContext, ToolError, ToolOutcome};
use serde_json::{Map, Value};

pub(crate) struct Command<T>(pub &'static str, pub T);

impl<T: Tool> Tool for Command<T> {
    fn independent(&self, args: &Map<String, Value>) -> bool {
        !["shell", "ws"].iter().any(|k| args.contains_key(*k))
            && args
                .get("sandbox_permissions")
                .is_none_or(|mode| mode == "use_default")
            && !["tty", "run_in_background"]
                .iter()
                .any(|k| args.get(*k) == Some(&Value::Bool(true)))
            && args
                .get(self.0)
                .and_then(Value::as_str)
                .is_some_and(read_only)
    }

    fn call(
        &self,
        context: &ToolContext,
        args: &Map<String, Value>,
    ) -> Result<ToolOutcome, ToolError> {
        self.1.call(context, args)
    }
}

// Deliberately recognize a small grammar, not arbitrary shell programs.
// Reject expansions, redirections, control operators and unknown options.
fn read_only(line: &str) -> bool {
    line.split('|').all(read_command)
}

fn read_command(line: &str) -> bool {
    if !line
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || b" _-./:\\,*?=+'\"".contains(&c))
    {
        return false;
    }
    let mut words = line.split_ascii_whitespace();
    let Some(program) = words.next() else {
        return false;
    };
    let flags: &[&str] = match program.to_ascii_lowercase().as_str() {
        "pwd" | "get-location" => return words.next().is_none(),
        "cat" | "head" | "tail" | "wc" => &["-n", "-l", "-c", "-w", "-b"],
        "ls" => &["-a", "-l", "-la", "-al", "-lh", "-lah", "-R", "-1"],
        "select-object" => &[
            "-First",
            "-Last",
            "-Skip",
            "-Property",
            "-ExpandProperty",
            "-Unique",
        ],
        "rg" | "grep" => &[
            "--files",
            "--hidden",
            "--line-number",
            "-g",
            "--glob",
            "-n",
            "-i",
            "-l",
            "-c",
            "-F",
            "-w",
            "-e",
            "-r",
            "-A",
            "-B",
            "-C",
            "-m",
            "--no-heading",
            "--no-ignore",
        ],
        "get-content" | "get-childitem" | "get-item" | "select-string" | "test-path"
        | "resolve-path" => &[
            "-Path",
            "-LiteralPath",
            "-Raw",
            "-TotalCount",
            "-Tail",
            "-First",
            "-Name",
            "-Recurse",
            "-File",
            "-Force",
            "-Filter",
            "-Pattern",
            "-SimpleMatch",
            "-Context",
        ],
        "git" => {
            if !matches!(
                words.next(),
                Some("status" | "diff" | "show" | "log" | "ls-files" | "rev-parse" | "grep")
            ) {
                return false;
            }
            &[
                "--short",
                "--porcelain",
                "--stat",
                "--name-only",
                "--name-status",
                "--cached",
                "--staged",
                "--oneline",
                "--no-patch",
                "--no-color",
                "--check",
                "--show-toplevel",
                "--abbrev-ref",
                "-s",
                "-n",
                "-p",
            ]
        }
        _ => return false,
    };
    words.all(|word| {
        let word = match word.chars().next() {
            Some(q @ ('\'' | '"')) => match word[1..].strip_suffix(q) {
                Some(literal) => literal,
                None => return false,
            },
            _ => word,
        };
        !word.contains(['\'', '"'])
            && !word.starts_with('\\')
            && (!word.starts_with('-')
                || word == "--"
                || flags.contains(&word)
                || word[1..].parse::<u32>().is_ok())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uncertain_commands_stay_ordered() {
        for cmd in [
            "ls -la",
            "git diff --stat",
            "git log -2 --oneline",
            "rg -n 'name' src | head -n 5",
            "Get-Content src/main.rs | Select-Object -First 12",
        ] {
            assert!(read_only(cmd), "{cmd}");
        }
        for cmd in [
            "cd src",
            "git add .",
            "git diff --output=file",
            "rg --pre=tool x",
            "rg '--pre=tool' x",
            "cat a > b",
            "ls; rm f",
            "ls && pwd",
            "cat a\ncd b",
            "ls $(cmd)",
            "git -c alias.x=y status",
            "cargo test",
            "unknown",
            "cat a | tee out",
            "pwd || ls",
        ] {
            assert!(!read_only(cmd), "{cmd}");
        }
    }
}
