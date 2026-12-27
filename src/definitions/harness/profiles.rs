//! Workspace-bound profiles over the shared tool implementations.
//! Sources and capture procedure in tests/fixtures/PROVENANCE.md.
use crate::{claude_code, codex};
use runtime::engine::{AskTool, DelegateTool, Error, Tool, ToolContext, configuration::*};
use runtime::workspace::Workspace;
use serde_json::{Map, Value, json};
use std::{path::PathBuf, sync::Arc};
use syzygy_local_tools::{Approve, Shell, approve, process};
use syzygy_plain::{Plain, block, notice, permission_update, permissions};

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
    local_fetch: Option<Arc<dyn Tool>>,
}
impl Claude {
    fn catalog(&self, agent: &AgentConfig, mut tools: Vec<NativeTool>) -> Vec<NativeTool> {
        let child = agent.spec().completion.is_some();
        let shell = tools.iter().any(|t| t.capability == Capability::Shell);
        let search = tools.iter().any(|t| t.capability == Capability::Search);
        if child {
            tools.retain(|t| {
                !matches!(
                    t.declaration.name(),
                    "CronList" | "CronCreate" | "CronDelete"
                )
            });
        }
        for (name, cap, include) in [
            ("TaskStop", Capability::Shell, shell),
            ("SendMessage", Capability::Search, child && search),
            ("ListAgents", Capability::Search, child && search),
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
        self.register_with_mcp(r, f, None)
    }
    /// A configured host can supply the path to its own trusted server list.
    pub fn register_with_mcp(
        &self,
        r: &mut Registries,
        f: &Facts,
        mcp: Option<PathBuf>,
    ) -> Result<(), Error> {
        self.register_with_sessions(r, f, mcp, Default::default())
    }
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
        // The same tools, as a code mode script calls them.
        let calls = codex::nested_tools(setup)?;
        let mut nested: Vec<NativeTool> = codex
            .iter()
            .zip(calls.registered())
            .map(|(tool, call)| NativeTool {
                capability: tool.capability,
                declaration: call.declaration,
                handler: call.handler,
            })
            .collect();
        let configured = mcp.as_ref().is_some_and(|p| p.is_file());
        for spec in syzygy_local_tools::mcp::specs(configured) {
            let config = mcp.clone();
            let sessions = sessions.clone();
            let ws = workspace.clone();
            let approval = approve.clone();
            let tool = function(
                Shell,
                spec,
                move |ctx: &ToolContext, args: &Map<String, Value>| {
                    sessions.call(
                        &ctx.conversation,
                        config.as_deref(),
                        &ws,
                        approval.as_ref(),
                        &ctx.tool,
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
            let tool = function(cap, spec, codex::tools::call);
            if cap == Plan {
                codex.push(tool.clone());
            }
            nested.push(tool);
        }
        let dsh = self.dsh_tools(&monitor, &claude, &codex);
        Codex::operator_input(&mut codex, &mut nested);
        self.extend_claude(r, &mut claude, monitor);
        operator_tools(r);
        r.plain = Plain::default().id();
        r.harnesses.register(Arc::new(Plain::default()))?;
        r.harnesses.register(Arc::new(Claude {
            tools: claude,
            workspace: workspace.clone(),
            local_fetch: r
                .tools
                .get(syzygy_local_tools::web::FETCH)
                .map(|t| t.handler.clone()),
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

mod codex_profile;

mod claude_profile;

mod dsh_profile;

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
