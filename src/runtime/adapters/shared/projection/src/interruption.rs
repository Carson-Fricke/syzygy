//! Project interrupted model output identically for live and replayed histories.
const STEERED: &str = "Model output interrupted by operator steering.\n";
const FAILED: &str = "Model output interrupted by provider failure; partial evidence only.\n";
const STOPPED: &str = "Model output stopped before it completed.\n";

pub fn interrupted_text(text: &str, reasoning: &str, failed: bool, stopped: bool) -> String {
    let headline = if failed {
        FAILED
    } else if stopped {
        STOPPED
    } else {
        STEERED
    };
    format!("{headline}Reasoning so far:\n{reasoning}\nPartial answer:\n{text}")
}
