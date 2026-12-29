//! Claude Code 2.1.347's default padded countdown, captured on loopback.
//! The displayed allowance is independent of the model's context limit.
use runtime::contracts::model::{ModelItem, Part, TokenUsage, ToolResult};

#[derive(Clone, Copy)]
pub(crate) enum Countdown {
    User,
    System,
    WrappedSystem,
}

impl Countdown {
    pub(crate) fn for_model(model: &str) -> Option<Self> {
        let id = model.rsplit('/').next()?;
        let id = match id.rsplit_once('-') {
            Some((name, date)) if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) => {
                name
            }
            _ => id,
        };
        match id {
            "claude-3-5-sonnet" | "claude-3-7-sonnet" | "claude-sonnet-4" | "claude-sonnet-4-5"
            | "claude-sonnet-4-6" | "claude-haiku-4-5" | "claude-opus-4-5" | "claude-opus-4-6"
            | "claude-opus-4-7" => Some(Self::User),
            "claude-sonnet-5" => Some(Self::WrappedSystem),
            "claude-opus-4-8" | "claude-opus-5" | "claude-haiku-5-5" | "claude-fable-5"
            | "claude-fable-5-1" | "claude-mythos-5-1" => Some(Self::System),
            _ => None,
        }
    }

    pub(crate) fn reminder(self, used: u64) -> String {
        let left = 15_000_000_u64.saturating_sub(used);
        self.envelope(format!("<total_tokens>{left} tokens left</total_tokens>"))
    }

    pub(crate) fn envelope(self, text: String) -> String {
        match self {
            Self::System => text,
            _ => format!("<system-reminder>\n{text}\n</system-reminder>"),
        }
    }

    pub(crate) fn after_tools(
        self,
        usage: Option<TokenUsage>,
        results: &mut [ToolResult],
    ) -> Option<ModelItem> {
        let used = usage.and_then(TokenUsage::normalized)?.total_tokens?;
        let reminder = self.reminder(used);
        if matches!(self, Self::User) {
            let parts = &mut results.last_mut()?.output.parts;
            if let Some(Part::Text { text }) = parts.last_mut() {
                text.truncate(text.trim_end().len());
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(&reminder);
            } else {
                parts.push(Part::Text { text: reminder });
            }
            None
        } else {
            Some(ModelItem::Developer(reminder))
        }
    }
}
