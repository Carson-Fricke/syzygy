//! Built-in role capabilities and reusable skill documents.
use std::{collections::BTreeMap, sync::LazyLock};

#[derive(Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Role {
    pub description: Option<String>,
    pub read_only: bool,
    pub files_only: bool,
    pub workers: Option<u64>,
}
impl Role {
    pub fn specialized(&self) -> bool {
        self.read_only || self.files_only
    }
}

pub static CLAUDE_ROLES: LazyLock<BTreeMap<String, Role>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../claude_code.json")).expect("pinned role definitions")
});
pub static CLAUDE_SKILLS: LazyLock<BTreeMap<String, String>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../skills/claude_code.json"))
        .expect("pinned skill definitions")
});

/// The same fan-out bounds the live tree and partitions its delegation budget.
pub const MAX_WORKERS: usize = 3;
pub static CODEX_ROLES: LazyLock<BTreeMap<String, Role>> = LazyLock::new(|| {
    BTreeMap::from([(
        "worker".into(),
        Role {
            workers: Some(MAX_WORKERS as u64),
            ..Default::default()
        },
    )])
});
