//! Workflow runs: child conversations used as ledgers whose turn is a graph
//! driver instead of a model.
//!
//! The host registers [`Definition`]s: agent phases a root agent completes,
//! deterministic phases its [`Extension`] runs, terminal phases with an
//! outcome, named routes `{phase: {route: [destinations]}}` and the initial
//! phase. The `workflows` crate validates the topology and replays accepted
//! completions into the frontier. Launching creates the run conversation
//! with its `launch` entry and answers the call with the run's handle; the
//! caller awaits `pending:<run>`.
//!
//! The driver folds new ledger entries on each pass and reconstructs the
//! view on restart. It enters each frontier phase once per attempt. An
//! agent phase spawns its root agent as a child of the run; a deterministic
//! phase records `invoked` before the extension runs it and `completed`
//! after. An invocation without a completion is an unknown outcome that
//! blocks the run and never runs again, unless the phase is replay-safe. A
//! root agent completes its phase with [`PhaseCompleteTool`]: the extension
//! checks the completion, which takes a declared route, and the completion
//! lands with the agent's end in one append conditioned on the ledger. A
//! terminal phase finishes the run and delivers the outcome to the caller.
//!
//! Controls: start, stop (no new phase is entered until started again),
//! cancel (`Engine::cancel_tree`) and steer, which records a new epoch and
//! delivers the steering message to the active phase agents. A completion
//! derived before the newest steering is stale.

mod definitions;
pub(crate) mod feeds;
pub(crate) mod graph;
pub use feeds::*;
pub use graph::*;
mod driver;
mod launch;
mod ledger;
mod steering;
mod tools;

pub use definitions::{
    Accepted, Definition, Extension, Launch, Launched, Phase, PhaseCompletion, PhaseInput,
    PhaseKind, Seed,
};
pub use ledger::{ActivePhase, Attempt, Frontier, RunState, RunView};
pub use steering::Steering;
pub use tools::{LaunchTool, PhaseCompleteTool};

pub use syzygy_workflow_graph::Outcome;

pub use crate::configuration::AgentPhase;

pub(crate) use driver::{Dispatch, dispatch, drive};
pub(crate) use ledger::Ledger;
