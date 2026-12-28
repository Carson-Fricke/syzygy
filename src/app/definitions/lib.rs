//! Defaults and host policy shared by the Syzygy terminal and desktop.
pub mod agents;
pub mod skills;
pub mod tools;
pub mod workflows;

use runtime::engine::configuration::{AgentConfig, HostPolicy, Resolved};

pub struct Operator;
impl HostPolicy for Operator {
    fn change(&self, actor: &str, _: &AgentConfig, _: &AgentConfig) -> Result<(), String> {
        self.check_actor(actor)
            .map_err(|_| "only the operator may change coding settings".into())
    }
    fn replace(&self, actor: &str, _: &AgentConfig, _: &AgentConfig) -> Result<(), String> {
        self.check_actor(actor)
    }
    fn check_actor(&self, actor: &str) -> Result<(), String> {
        if actor == "operator" {
            Ok(())
        } else {
            Err("operator identity required".into())
        }
    }
    fn authorize(&self, _: &AgentConfig, _: &Resolved) -> Result<(), String> {
        Ok(())
    }
}
