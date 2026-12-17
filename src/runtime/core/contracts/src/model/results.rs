//! What a tool call returned and what it did, the same whichever provider's
//! model made the call. Adapters map a result onto their wire; an effect
//! stays in the log for whoever reads what happened.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One part of what a call returned.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolPart {
    Text {
        text: String,
    },
    /// An image's bytes in base64 and their media type, such as `image/png`.
    Image {
        media_type: String,
        data: String,
    },
    /// Structured data. A provider whose results take no structured data
    /// reads it as compact JSON text.
    Json {
        value: Value,
    },
}

/// What a call returned, as every provider receives it: its parts in order,
/// and whether the call failed.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolOutput {
    pub parts: Vec<ToolPart>,
    /// The call failed, and its parts say why.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub error: bool,
}

impl ToolOutput {
    /// Output that is one text part.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            parts: vec![ToolPart::Text { text: text.into() }],
            error: false,
        }
    }

    /// The same output, marked as a failure.
    pub fn failed(self) -> Self {
        Self {
            error: true,
            ..self
        }
    }

    /// The output as text alone, for a provider whose results take only
    /// text: one line per part, structured data as compact JSON and each
    /// image as a note naming its media type.
    pub fn to_text(&self) -> String {
        let parts: Vec<String> = self
            .parts
            .iter()
            .map(|part| match part {
                ToolPart::Text { text } => text.clone(),
                ToolPart::Image { media_type, .. } => format!("[{media_type} image not shown]"),
                ToolPart::Json { value } => value.to_string(),
            })
            .collect();
        parts.join("\n")
    }
}

/// What a call did, the same whichever provider's tool did it, such as a
/// file an edit or a patch changed. The log keeps each beside the call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolEffect {
    /// A file the call created, changed or deleted.
    FileChange(FileChange),
    /// A command the call ran.
    Command(CommandRun),
    /// The plan as the call left it.
    Plan(PlanUpdate),
}

impl ToolEffect {
    /// The name its type goes by: `file_change`, `command` or `plan`.
    pub fn name(&self) -> &'static str {
        match self {
            Self::FileChange(_) => "file_change",
            Self::Command(_) => "command",
            Self::Plan(_) => "plan",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    /// The file's path, for a tool that works in a workspace relative to
    /// it, with `/` between its parts.
    pub path: String,
    pub kind: ChangeKind,
    /// A unified diff from the file's old content to its new content.
    pub diff: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandRun {
    /// The program and its arguments, as run.
    pub command: Vec<String>,
    /// The code it exited with; none when it was stopped first, as by a
    /// signal or a limit.
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    /// The output was cut to a limit.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanUpdate {
    /// Why the plan changed, when the update says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explanation: Option<String>,
    pub steps: Vec<PlanStep>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub text: String,
    pub status: StepStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    InProgress,
    Completed,
}
