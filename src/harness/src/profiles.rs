//! Workspace-bound profiles over the shared tool implementations.
//! Sources and capture procedure in tests/fixtures/PROVENANCE.md.
use crate::{Approve, Shell, Workspace, approve, claude_code, codex, process};
use runtime::engine::{AskTool, Error, SpawnTool, Tool, ToolContext, configuration::*};
use serde_json::{Map, Value, json};
use std::{path::PathBuf, sync::Arc};

pub struct Local {
    pub tasks: PathBuf,
    pub shell: Arc<dyn Shell>,
    pub approve: Arc<dyn Approve>,
}

fn block(role: Role, text: impl Into<String>) -> Block {
    Block {
        role,
        text: text.into(),
    }
}
fn notice(n: &Notice) -> String {
    match n {
        Notice::JobEnded {
            job,
            status,
            output,
        } => format!(
            "Job {job} {}. {}",
            status.as_str(),
            output
                .as_ref()
                .map_or(String::new(), |p| format!("Output: {}", p.display()))
        ),
        Notice::ToolsChanged { from, to } => {
            format!("Available tools changed from {from} to {to}. Use the current declarations.")
        }
    }
}
fn permissions(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::ReadOnly => "Commands and edits are denied.",
        PermissionMode::Ask => "Commands and edits require approval.",
        PermissionMode::AcceptEdits => "Commands require approval. File edits are allowed.",
        PermissionMode::Autonomous => "Commands and edits are allowed without approval.",
    }
}

pub struct Plain;
impl Profile for Plain {
    fn id(&self) -> String {
        "plain".into()
    }
    fn version(&self) -> &str {
        "1"
    }
    fn variant(&self, _: &ModelFacts) -> String {
        "plain".into()
    }
    fn needs(&self, _: &Variant) -> WireNeeds {
        WireNeeds::default()
    }
    fn prompt(&self, _: &Variant) -> Option<Block> {
        None
    }
    fn tools(&self, _: &Variant, _: &CapabilitySet, _: &Support) -> Vec<NativeTool> {
        vec![]
    }
    fn context(&self, f: &Facts, changed: &[FactKind]) -> Vec<Block> {
        if changed.is_empty() {
            return vec![];
        }
        vec![block(
            Role::UserNote,
            format!(
                "Workspace: {}\nShell: {}\nPlatform: {}\nDate: {} ({})\nGit: {}\n{}",
                f.workspace.display(),
                f.shell,
                f.platform,
                f.date,
                f.timezone,
                f.git,
                permissions(f.permissions)
            ),
        )]
    }
    fn notice(&self, n: &Notice) -> Block {
        block(Role::UserNote, notice(n))
    }
}
fn granted(tools: &[NativeTool], caps: &CapabilitySet) -> Vec<NativeTool> {
    tools
        .iter()
        .filter(|t| caps.contains(t.capability))
        .cloned()
        .collect()
}
struct Claude(Vec<NativeTool>);
impl Profile for Claude {
    fn id(&self) -> String {
        "claude-code".into()
    }
    fn version(&self) -> &str {
        "2.1.347"
    }
    fn variant(&self, _: &ModelFacts) -> String {
        "tools".into()
    }
    fn needs(&self, _: &Variant) -> WireNeeds {
        WireNeeds {
            context_management: true,
            ..Default::default()
        }
    }
    fn prompt(&self, _: &Variant) -> Option<Block> {
        Some(block(Role::BasePrompt, claude_code::INSTRUCTIONS))
    }
    fn tools(&self, _: &Variant, c: &CapabilitySet, _: &Support) -> Vec<NativeTool> {
        granted(&self.0, c)
    }
    fn context(&self, f: &Facts, changed: &[FactKind]) -> Vec<Block> {
        if changed.is_empty() {
            return vec![];
        }
        let text = claude_code::environment(&claude_code::Environment {
            cwd: &f.workspace,
            git: f.git,
            platform: match f.platform.as_str() {
                "windows" => "win32",
                "macos" => "darwin",
                p => p,
            },
            os: &f.platform,
            model: None,
            date: &f.date.to_string(),
        });
        vec![block(
            Role::UserNote,
            format!(
                "<system-reminder>\n{text}\n{}\n</system-reminder>",
                permissions(f.permissions)
            ),
        )]
    }
    fn notice(&self, n: &Notice) -> Block {
        let text = match n {
            Notice::JobEnded {
                job,
                status,
                output,
            } => format!(
                "<task-notification>\n<task-id>{job}</task-id>\n<output-file>{}</output-file>\n<status>{}</status>\n</task-notification>",
                output
                    .as_ref()
                    .map_or(String::new(), |p| p.display().to_string()),
                status.as_str()
            ),
            _ => format!("<system-reminder>{}</system-reminder>", notice(n)),
        };
        block(Role::UserNote, text)
    }
}
struct Codex(Vec<NativeTool>);
impl Profile for Codex {
    fn id(&self) -> String {
        "codex".into()
    }
    fn version(&self) -> &str {
        codex::VERSION
    }
    fn variant(&self, m: &ModelFacts) -> String {
        let model = m.model.rsplit('/').next().unwrap_or_default();
        if model.starts_with("gpt-5.6") || model.starts_with("gpt-6.") || model == "gpt-6" {
            "code-mode"
        } else {
            "tools"
        }
        .into()
    }
    fn needs(&self, v: &Variant) -> WireNeeds {
        WireNeeds {
            freeform_tools: v == "tools",
            ..Default::default()
        }
    }
    fn prompt(&self, v: &Variant) -> Option<Block> {
        Some(block(
            Role::BasePrompt,
            if v == "code-mode" {
                include_str!("codex/vendor/gpt-5.6.md")
            } else {
                codex::INSTRUCTIONS
            },
        ))
    }
    fn tools(&self, v: &Variant, c: &CapabilitySet, _: &Support) -> Vec<NativeTool> {
        granted(&self.0, c)
            .into_iter()
            .filter(|t| v != "code-mode" || t.capability != Capability::WriteFiles)
            .collect()
    }
    fn context(&self, f: &Facts, changed: &[FactKind]) -> Vec<Block> {
        let mut blocks = vec![];
        if changed.contains(&FactKind::Permissions) {
            blocks.push(block(Role::Instruction, codex::permissions(f.permissions)))
        }
        if changed.iter().any(|c| {
            matches!(
                c,
                FactKind::Workspace | FactKind::Shell | FactKind::Date | FactKind::Timezone
            )
        }) {
            blocks.push(block(
                Role::UserNote,
                codex::environment_context(&codex::Environment {
                    cwd: &f.workspace,
                    shell: &f.shell,
                    date: &f.date.to_string(),
                    timezone: &f.timezone,
                }),
            ))
        }
        blocks
    }
    fn notice(&self, n: &Notice) -> Block {
        block(Role::UserNote, notice(n))
    }
}

// DeepSeek Harness dsh-v0.3.0-rc.3, MIT. See third_party/dsh.
struct Dsh(Vec<NativeTool>);
impl Profile for Dsh {
    fn id(&self) -> String {
        "dsh".into()
    }
    fn version(&self) -> &str {
        "dsh-v0.3.0-rc.3"
    }
    fn variant(&self, _: &ModelFacts) -> String {
        "headless".into()
    }
    fn needs(&self, _: &Variant) -> WireNeeds {
        WireNeeds::default()
    }
    fn prompt(&self, _: &Variant) -> Option<Block> {
        Some(block(Role::BasePrompt, include_str!("dsh/prompt.md")))
    }
    fn tools(&self, _: &Variant, c: &CapabilitySet, _: &Support) -> Vec<NativeTool> {
        granted(&self.0, c)
    }
    fn context(&self, f: &Facts, changed: &[FactKind]) -> Vec<Block> {
        if changed.is_empty() {
            return vec![];
        }
        let context =
            include_str!("dsh/session.txt").replace("{workspace}", &json!(f.workspace).to_string());
        let mut text = String::new();
        for line in context.lines() {
            if line.starts_with("Current DSH file policy") {
                text.push_str(permissions(f.permissions))
            } else if !line.starts_with("Approval prompts") {
                text.push_str(line)
            }
            text.push('\n')
        }
        vec![block(Role::UserNote, text)]
    }
    fn notice(&self, n: &Notice) -> Block {
        block(Role::UserNote, notice(n))
    }
}
fn function(capability: Capability, d: &Value, handler: impl Tool + 'static) -> NativeTool {
    NativeTool {
        capability,
        handler: Arc::new(handler),
        declaration: Declaration::Function {
            name: d["name"].as_str().unwrap().into(),
            description: d["description"].as_str().unwrap().into(),
            schema: d.get("input_schema").unwrap_or(&d["parameters"]).clone(),
            strict: d["strict"] == true,
        },
    }
}
fn renamed(mut tool: NativeTool, name: &str) -> RegisteredTool {
    if let Declaration::Function { name: n, .. } = &mut tool.declaration {
        *n = name.to_owned()
    }
    tool.into()
}
impl Local {
    pub fn register(&self, r: &mut Registries, f: &Facts) -> Result<(), Error> {
        use Capability::*;
        let workspace = Workspace::new(&f.workspace).map_err(|e| Error::Invalid(e.to_string()))?;
        let approve = approve::gate(f.permissions, self.approve.clone());
        let cs = claude_code::tools(claude_code::Setup {
            workspace: workspace.clone(),
            tasks: self.tasks.clone(),
            processes: self.shell.clone(),
            permissions: f.permissions,
            approve: approve.clone(),
        })?;
        let xs = codex::tools(codex::Setup {
            workspace,
            processes: self.shell.clone(),
            permissions: f.permissions,
            approve,
            shell: process::Shell::user(),
            custom_tools: true,
        })?;
        let mut claude = vec![];
        let mut codex = vec![];
        for tool in cs.registered().chain(xs.registered()) {
            let (family, capability, generic) = match tool.declaration.name() {
                "Bash" => (&mut claude, Shell, Some("run_command")),
                "Read" => (&mut claude, ReadFiles, Some("read_file")),
                "Edit" => (&mut claude, WriteFiles, Some("edit_file")),
                "Write" => (&mut claude, WriteFiles, Some("write_file")),
                "Grep" => (&mut claude, Search, Some("search_files")),
                "Glob" => (&mut claude, Search, Some("find_files")),
                "exec_command" | "write_stdin" => (&mut codex, Shell, None),
                "apply_patch" => (&mut codex, WriteFiles, None),
                "view_image" => (&mut codex, ViewImages, Some("inspect_image")),
                other => return Err(Error::Invalid(format!("unassigned capability for {other}"))),
            };
            let native = NativeTool {
                capability,
                declaration: tool.declaration,
                handler: tool.handler,
            };
            if let Some(name) = generic {
                r.system
                    .entry(capability)
                    .or_default()
                    .push(renamed(native.clone(), name));
            }
            family.push(native);
        }
        let mut dsh = vec![];
        let schemas: Vec<Value> =
            serde_json::from_str(include_str!("dsh/tools.json")).expect("pinned DSH declarations");
        for spec in schemas {
            let name = spec["name"].as_str().unwrap().to_owned();
            let origin = match name.as_str() {
                "pwsh" => "exec_command",
                "read_image" => "view_image",
                n => n,
            };
            let shared = claude
                .iter()
                .chain(&codex)
                .find(|t| t.declaration.name().eq_ignore_ascii_case(origin))
                .expect("DSH implementation");
            let handler = shared.handler.clone();
            dsh.push(function(
                shared.capability,
                &spec,
                move |ctx: &ToolContext, args: &Map<String, Value>| {
                    let mut a = args.clone();
                    for (key, target) in [
                        ("command", "cmd"),
                        ("timeoutMs", "yield_time_ms"),
                        ("file_path", "path"),
                        ("include", "glob"),
                    ] {
                        if (key != "file_path" || name == "read_image")
                            && let Some(value) = a.remove(key)
                        {
                            a.insert(target.into(), value);
                        }
                    }
                    handler.call(ctx, &a)
                },
            ))
        }
        let ask = serde_json::from_str(include_str!("codex/vendor/request_user_input.json"))
            .expect("pinned request_user_input");
        codex.push(function(
            OperatorInput,
            &ask,
            |ctx: &ToolContext, args: &Map<String, Value>| {
                let message = args["questions"].to_string();
                AskTool.call(ctx, json!({"message":message}).as_object().unwrap())
            },
        ));
        let agent =
            serde_json::from_str(include_str!("claude_code/agent.json")).expect("pinned Agent");
        claude.push(function(
            SubAgents,
            &agent,
            |ctx: &ToolContext, args: &Map<String, Value>| {
                let config = ctx.configuration().map_err(|e| e.to_string())?;
                let role = args
                    .get("subagent_type")
                    .and_then(Value::as_str)
                    .or_else(|| config.effective.delegates.first().map(String::as_str))
                    .ok_or("missing delegate")?;
                if !config.effective.delegates.iter().any(|d| d == role) {
                    return Err("unauthorized delegate".into());
                }
                SpawnTool.call(
                    ctx,
                    json!({"role":role,"task":args["prompt"]})
                        .as_object()
                        .unwrap(),
                )
            },
        ));
        for (capability, name, schema, handler) in [
            (
                OperatorInput,
                "ask_operator",
                AskTool::parameters(),
                Arc::new(AskTool) as Arc<dyn Tool>,
            ),
            (
                SubAgents,
                "spawn_agent",
                SpawnTool::parameters(),
                Arc::new(SpawnTool) as Arc<dyn Tool>,
            ),
        ] {
            r.system.entry(capability).or_default().push(
                NativeTool {
                    capability,
                    handler,
                    declaration: Declaration::Function {
                        name: name.into(),
                        description: name.replace('_', " "),
                        schema,
                        strict: false,
                    },
                }
                .into(),
            );
        }
        r.plain = Plain.id();
        r.harnesses.register(Arc::new(Plain))?;
        r.harnesses.register(Arc::new(Claude(claude)))?;
        r.harnesses.register(Arc::new(Codex(codex)))?;
        r.harnesses.register(Arc::new(Dsh(dsh)))?;
        Ok(())
    }
}
