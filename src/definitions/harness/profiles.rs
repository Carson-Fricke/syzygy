//! Workspace-bound profiles over the shared tool implementations.
//! Sources and capture procedure in tests/fixtures/PROVENANCE.md.
use crate::{claude_code, codex};
use runtime::engine::{
    AskTool, DelegateTool, Error, Operation, Tool, ToolContext, configuration::*,
};
use runtime::workspace::Workspace;
use serde_json::{Map, Value, json};
use std::{path::PathBuf, sync::Arc};
use syzygy_local_tools::{Approve, Shell, approve, process};
use syzygy_plain::{Plain, block, notice, permission_update, permissions};

/// The same repository context is rendered in each profile's native
/// project-instruction envelope. Keep it separate from the AGENTS budget.
pub(crate) fn ownership(ws: &Workspace) -> Option<(PathBuf, String)> {
    use runtime::workspace::project;
    match project::ontology(ws) {
        Ok(Some((path, text))) => Some((
            path,
            format!(
                "Before editing, map each changed behavior to its owner and permitted dependencies. Reuse that implementation and remove competing paths. Review against the original boundaries. Change ownership only when the request calls for it.\n\n{text}"
            ),
        )),
        Ok(None) => None,
        Err(error) => Some((
            project::repository(ws).join("ONTOLOGY.md"),
            format!(
                "Cannot read the repository ownership map ({error}). Resolve this gap before claiming architectural conformance."
            ),
        )),
    }
}

pub struct Local {
    pub tasks: PathBuf,
    pub shell: Arc<dyn Shell>,
    pub approve: Arc<dyn Approve>,
}

fn granted(tools: &[NativeTool], caps: &CapabilitySet) -> Vec<NativeTool> {
    tools
        .iter()
        .filter(|t| caps.contains(t.capability))
        .cloned()
        .collect()
}
struct Claude {
    tools: Vec<NativeTool>,
    workspace: Workspace,
    local_fetch: Option<RegisteredTool>,
}
impl Claude {
    fn catalog(&self, agent: &AgentConfig, mut tools: Vec<NativeTool>) -> Vec<NativeTool> {
        let delegate = agent.spec().completion == Some(CompletionMode::Text);
        let shell = tools.iter().any(|t| t.capability == Capability::Shell);
        let search = tools.iter().any(|t| t.capability == Capability::Search);
        if agent.spec().completion.is_some() {
            tools.retain(|t| {
                !matches!(
                    t.declaration.name(),
                    "CronList" | "CronCreate" | "CronDelete"
                )
            });
        }
        for (name, cap, include) in [
            ("TaskStop", Capability::Shell, shell),
            ("SendMessage", Capability::Search, delegate && search),
            ("ListAgents", Capability::Search, delegate && search),
        ] {
            if include
                && !tools.iter().any(|t| t.declaration.name() == name)
                && let Some(t) = self.tools.iter().find(|t| t.declaration.name() == name)
            {
                tools.push(NativeTool {
                    capability: cap,
                    ..t.clone()
                });
            }
        }
        tools
    }
}
/// Codex, with its tools as the model calls them and as a code mode script
/// does.
struct Codex {
    workspace: Workspace,
    tools: Vec<NativeTool>,
    nested: Vec<NativeTool>,
}

use dsh_profile::Dsh;

fn function(
    capability: Capability,
    operation: Operation,
    d: &Value,
    handler: impl Tool + 'static,
) -> NativeTool {
    NativeTool {
        operation,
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
    if let Declaration::Function {
        name: n,
        description,
        schema,
        ..
    } = &mut tool.declaration
    {
        *n = name.to_owned();
        let (summary, properties, required) = match name {
            "read_file" => (
                "Read a workspace file. Use a one-based offset and line limit for text. Images and PDFs are returned whole.",
                json!({"file_path":{"type":"string"},"offset":{"type":"integer","minimum":1},"limit":{"type":"integer","minimum":1}}),
                vec!["file_path"],
            ),
            "write_file" => (
                "Create or overwrite a workspace file with UTF-8 text. Missing parent directories are created.",
                json!({"file_path":{"type":"string"},"content":{"type":"string"}}),
                vec!["file_path", "content"],
            ),
            "edit_file" => (
                "Replace exact text in a workspace file. Supply a unique match or set replace_all. An empty old_string creates a missing file or fills a blank one.",
                json!({"file_path":{"type":"string"},"old_string":{"type":"string"},"new_string":{"type":"string"},"replace_all":{"type":"boolean","default":false}}),
                vec!["file_path", "old_string", "new_string"],
            ),
            "find_files" => (
                "Find workspace files matching a glob pattern under the given directory. The path defaults to the workspace root.",
                json!({"pattern":{"type":"string"},"path":{"type":"string"}}),
                vec!["pattern"],
            ),
            "search_files" => (
                "Search workspace files using a regular expression. Returns matching paths by default. Use content for lines or count for match totals.",
                json!({"pattern":{"type":"string"},"path":{"type":"string"},"glob":{"type":"string"},"type":{"type":"string"},
                "output_mode":{"type":"string","enum":["files_with_matches","content","count"]},
                "-i":{"type":"boolean"},"-o":{"type":"boolean"},"-n":{"type":"boolean"},"multiline":{"type":"boolean"},
                "-A":{"type":"integer","minimum":0},"-B":{"type":"integer","minimum":0},"-C":{"type":"integer","minimum":0},"context":{"type":"integer","minimum":0},
                "offset":{"type":"integer","minimum":0},"head_limit":{"type":"integer","minimum":0}}),
                vec!["pattern"],
            ),
            _ => return tool.into(),
        };
        *description = summary.into();
        *schema = json!({"type":"object","properties":properties,"required":required,"additionalProperties":false});
    }
    tool.into()
}
impl Local {
    pub fn register(&self, r: &mut Registries, f: &Facts) -> Result<(), Error> {
        self.register_with_sessions(r, f, None, Default::default())
    }
    /// A configured host can supply the path to its own trusted server list.
    /// Rebuilding the run's registry need not restart approved MCP servers.
    pub fn register_with_sessions(
        &self,
        r: &mut Registries,
        f: &Facts,
        mcp: Option<PathBuf>,
        sessions: syzygy_local_tools::mcp::Sessions,
    ) -> Result<(), Error> {
        use Capability::*;
        let workspace = Workspace::new(&f.workspace).map_err(|e| Error::Invalid(e.to_string()))?;
        let approve = approve::gate(f.permissions, self.approve.clone());
        let setup = claude_code::Setup {
            workspace: workspace.clone(),
            tasks: self.tasks.clone(),
            processes: self.shell.clone(),
            permissions: f.permissions,
            approve: approve.clone(),
        };
        let cs = claude_code::tools(setup.clone())?;
        let monitor = setup;
        let setup = codex::Setup {
            workspace: workspace.clone(),
            processes: self.shell.clone(),
            permissions: f.permissions,
            approve: approve.clone(),
            shell: process::Interpreter::user(),
            custom_tools: true,
        };
        let xs = codex::tools(setup.clone())?;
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
                operation: tool.operation,
                capability,
                declaration: tool.declaration,
                handler: tool.handler,
            };
            if let Some(name) = generic {
                r.system.entry(capability).or_default().push({
                    let mut generic = renamed(native.clone(), name);
                    if matches!(capability, ReadFiles | WriteFiles | Search) {
                        generic.handler = Arc::new(crate::files::FileTool {
                            workspace: workspace.clone(),
                            approve: approve.clone(),
                            dsh: false,
                            name: native.declaration.name().to_ascii_lowercase(),
                        });
                    }
                    generic
                });
            }
            family.push(native);
        }
        // The same tools, as a code mode script calls them.
        let calls = codex::nested_tools(setup)?;
        let mut nested: Vec<NativeTool> = codex
            .iter()
            .zip(calls.registered())
            .map(|(tool, call)| NativeTool {
                operation: call.operation,
                capability: tool.capability,
                declaration: call.declaration,
                handler: call.handler,
            })
            .collect();
        let configured = mcp.as_ref().is_some_and(|p| p.is_file());
        for (method, spec) in mcp::specs(configured) {
            let config = mcp.clone();
            let sessions = sessions.clone();
            let ws = workspace.clone();
            let approval = approve.clone();
            let tool = function(
                Shell,
                Operation::Execute,
                spec,
                move |ctx: &ToolContext, args: &Map<String, Value>| {
                    sessions.call(
                        &ctx.conversation,
                        config.as_deref(),
                        &ws,
                        approval.as_ref(),
                        *method,
                        args,
                    )
                },
            );
            if configured {
                claude.push(tool.clone());
                codex.push(tool.clone());
            }
            nested.push(tool);
        }
        for spec in codex::tools::specs() {
            let cap = if spec["name"] == "update_plan" {
                Plan
            } else {
                Shell
            };
            let tool = function(
                cap,
                if matches!(
                    spec["name"].as_str(),
                    Some("clock__curr_time" | "goals__get_goal")
                ) {
                    Operation::Read
                } else {
                    Operation::Write
                },
                spec,
                codex::tools::call,
            );
            if cap == Plan {
                codex.push(tool.clone());
            }
            nested.push(tool);
        }
        let dsh = self.dsh_tools(&workspace, approve.clone(), f.permissions);
        Codex::operator_input(&mut codex, &mut nested);
        self.extend_claude(r, &mut claude, monitor);
        operator_tools(r);
        r.route_tools = Some(web::route);
        r.plain = Plain::default().id();
        r.harnesses.register(Arc::new(Plain::default()))?;
        r.harnesses.register(Arc::new(Claude {
            tools: claude,
            workspace: workspace.clone(),
            local_fetch: r.tools.get(crate::profiles::web::FETCH).cloned(),
        }))?;
        r.harnesses.register(Arc::new(Codex {
            workspace,
            tools: codex,
            nested,
        }))?;
        r.harnesses.register(Arc::new(Dsh(dsh)))?;
        Ok(())
    }
}

/// Profile names for a workspace picker. Constructing labels opens no provider.
pub fn names() -> [String; 4] {
    [
        "claude-code".into(),
        "codex".into(),
        Dsh(vec![]).id(),
        Plain::default().id(),
    ]
}

mod mcp;
/// Function declaration shared by native and MCP tools.
pub(crate) fn spec(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({"name":name,"description":description,
        "parameters":{"type":"object","properties":properties,"required":required,"additionalProperties":false}})
}

mod codex_profile;

mod claude_profile;

mod dsh_profile;
pub mod web;

fn operator_tools(r: &mut Registries) {
    use Capability::*;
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
            DelegateTool::parameters(),
            Arc::new(DelegateTool) as Arc<dyn Tool>,
        ),
    ] {
        r.system.entry(capability).or_default().push(
            NativeTool {
                operation: Operation::Interact,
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
}
