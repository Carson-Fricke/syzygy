//! What a tool call returned and what it did, the same whichever provider's
//! model made the call. Adapters map a result onto their wire; an effect
//! stays in the log for whoever reads what happened.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One part of what a message or a call's result carries.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Part {
    Text {
        text: String,
    },
    /// An image's bytes in base64 and their media type, such as `image/png`.
    Image {
        media_type: String,
        data: String,
    },
    /// A document's bytes in base64 and their media type, such as
    /// `application/pdf` or `text/plain`, with its file name if it has one.
    Document {
        media_type: String,
        data: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// A file kept in the host's file store, named by its content. A
    /// provider reads its bytes, or the id it gave the file on upload,
    /// through the request's [`Files`](super::Files).
    File(FileRef),
    /// Structured data. A provider whose results take no structured data
    /// reads it as compact JSON text.
    ToolReference {
        name: String,
    },
    /// The opaque assignment of a trusted delegated message.
    TaskPayload {
        text: String,
    },
    Json {
        value: Value,
    },
}

impl Part {
    /// The part as a provider that takes only text reads it: structured
    /// data as compact JSON, and an image, document or file as a note
    /// naming it.
    pub fn to_text(&self) -> String {
        match self {
            Self::Text { text } => text.clone(),
            Self::TaskPayload { .. } => "[Encrypted assignment]".into(),
            Self::Image { media_type, .. } => format!("[{media_type} image not shown]"),
            Self::Document {
                media_type, name, ..
            } => format!("[{} not shown]", described(media_type, name.as_deref())),
            Self::File(file) => format!(
                "[{} not shown]",
                described(&file.media_type, file.name.as_deref())
            ),
            Self::Json { value } => value.to_string(),
            Self::ToolReference { name } => name.clone(),
        }
    }
}

fn described(media_type: &str, name: Option<&str>) -> String {
    match name {
        Some(name) => format!("{media_type} file {name:?}"),
        None => format!("{media_type} file"),
    }
}

/// A file in the host's file store: the SHA-256 of its bytes in lowercase
/// hex, its media type and size, and its name if it has one. The log keeps
/// this reference, never the bytes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileRef {
    pub sha256: String,
    pub media_type: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// What a call returned, as every provider receives it: its parts in order,
/// and whether the call failed.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolOutput {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub preserve_parts: bool,
    pub parts: Vec<Part>,
    /// The call failed, and its parts say why.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub error: bool,
}

impl ToolOutput {
    /// Output that is one text part.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            preserve_parts: false,
            parts: vec![Part::Text { text: text.into() }],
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
    /// text: one line per part, as [`Part::to_text`] reads each.
    pub fn to_text(&self) -> String {
        let parts: Vec<String> = self.parts.iter().map(Part::to_text).collect();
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
