use super::*;

// DeepSeek Harness dsh-v0.3.0-rc.3, MIT. See third_party/dsh.
pub(super) struct Dsh(pub(super) Vec<NativeTool>);
impl Profile for Dsh {
    fn summary(&self, model: &ModelFacts) -> Option<runtime::engine::Compaction> {
        Some(syzygy_plain::summary(model))
    }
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
        Some(block(Role::BasePrompt, include_str!("../dsh/prompt.md")))
    }
    fn tools(
        &self,
        _: Option<&AgentConfig>,
        _: &Variant,
        c: &CapabilitySet,
        _: &Support,
    ) -> Vec<NativeTool> {
        granted(&self.0, c)
    }
    fn context(
        &self,
        f: &Facts,
        changed: &[FactKind],
        _agent: &AgentConfig,
        _: &[PermissionMode],
    ) -> Vec<Block> {
        if let Some(update) = permission_update(f, changed) {
            return vec![update];
        }
        if changed.is_empty() {
            return vec![];
        }
        let context = include_str!("../dsh/session.txt")
            .replace("{workspace}", &json!(f.workspace).to_string());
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
impl Local {
    pub(super) fn dsh_tools(
        &self,
        setup: &claude_code::Setup,
        claude: &[NativeTool],
        codex: &[NativeTool],
    ) -> Vec<NativeTool> {
        use Capability::Shell;
        let mut dsh = vec![];
        static SCHEMAS: std::sync::LazyLock<Vec<Value>> = std::sync::LazyLock::new(|| {
            serde_json::from_str(include_str!("../dsh/tools.json"))
                .expect("pinned DSH declarations")
        });
        for spec in SCHEMAS.iter() {
            let name = spec["name"].as_str().unwrap().to_owned();
            if name == "pwsh" {
                let command = crate::dsh::PowerShell {
                    workspace: setup.workspace.clone(),
                    tasks: self.tasks.clone(),
                    approve: setup.approve.clone(),
                    shell: self.shell.clone(),
                    permissions: setup.permissions,
                };
                dsh.push(function(
                    Shell,
                    spec,
                    crate::shell::Command("command", command),
                ));
                continue;
            }
            let origin = if name == "read_image" {
                "view_image"
            } else {
                &name
            };
            let shared = claude
                .iter()
                .chain(codex)
                .find(|t| t.declaration.name().eq_ignore_ascii_case(origin))
                .expect("DSH implementation");
            dsh.push(function(
                shared.capability,
                spec,
                crate::dsh::FileTool {
                    workspace: setup.workspace.clone(),
                    name,
                    handler: shared.handler.clone(),
                },
            ));
        }

        dsh
    }
}
