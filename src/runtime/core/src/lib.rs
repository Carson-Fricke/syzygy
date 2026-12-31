//! Portable workflow execution and conversation runtime policies.

#[cfg(feature = "evals")]
pub use syzygy_runtime_evals as evals;
pub use syzygy_workflow_graph as workflows;

#[cfg(feature = "workspace")]
pub mod workspace;

#[cfg(feature = "anthropic")]
pub use syzygy_adapter_anthropic_messages as anthropic;
#[cfg(feature = "copilot")]
pub use syzygy_adapter_copilot as copilot;
#[cfg(feature = "files")]
pub use syzygy_adapter_files as files;
#[cfg(feature = "responses")]
pub use syzygy_adapter_openai_responses as responses;
#[cfg(feature = "openrouter")]
pub use syzygy_adapter_openrouter as openrouter;
#[cfg(feature = "postgres")]
pub use syzygy_adapter_postgres as postgres;
pub use syzygy_provider_projection as projection;
pub use syzygy_runtime_contracts as contracts;
pub use syzygy_runtime_engine as engine;
pub use syzygy_runtime_storage as storage;
pub use syzygy_session_policy as sessions;
pub use syzygy_subagent_tree as subagents;
pub use syzygy_tool_dispatch as tools;
pub use syzygy_worker_execution as execution;
