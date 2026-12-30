//! Browser operations are validated before permission and desktop dispatch.
use super::{Args, ToolError, http_url};
use reqwest::Url;
use serde_json::Value;

pub type Browser = fn(&str, &BrowserRequest) -> Result<String, ToolError>;

#[derive(Clone, Debug)]
pub enum BrowserRequest {
    Open(Url),
    List,
    Tab { id: usize, action: PageAction },
}

#[derive(Clone, Debug)]
pub enum PageAction {
    Close,
    Navigate(Url),
    Back,
    Forward,
    Reload,
    Console,
    Network,
    Snapshot,
    Screenshot,
    Scroll(i64),
    Click(String),
    Fill { selector: String, text: String },
}

impl BrowserRequest {
    pub fn parse(args: &Args) -> Result<Self, ToolError> {
        let field = |key: &str| args.get(key).and_then(Value::as_str);
        let url = || http_url(field("url").ok_or("Expected URL")?);
        let selector = || {
            field("selector")
                .filter(|s| !s.is_empty() && s.len() <= 2048)
                .map(str::to_owned)
                .ok_or("Expected CSS selector")
        };
        let action = match field("action") {
            Some("open") => return Ok(Self::Open(url()?)),
            Some("list") => return Ok(Self::List),
            Some("navigate") => PageAction::Navigate(url()?),
            Some("back") => PageAction::Back,
            Some("forward") => PageAction::Forward,
            Some("reload") => PageAction::Reload,
            Some("console") => PageAction::Console,
            Some("network") => PageAction::Network,
            Some("snapshot") => PageAction::Snapshot,
            Some("screenshot") => PageAction::Screenshot,
            Some("close") => PageAction::Close,
            Some("scroll") => PageAction::Scroll(
                args.get("delta")
                    .and_then(Value::as_i64)
                    .ok_or("Expected delta")?
                    .clamp(-100000, 100000),
            ),
            Some("click") => PageAction::Click(selector()?),
            Some("fill") => PageAction::Fill {
                selector: selector()?,
                text: field("text")
                    .filter(|s| s.len() <= 32000)
                    .ok_or("Expected text up to 32 KB")?
                    .to_owned(),
            },
            _ => return Err("Unknown browser action".into()),
        };
        let id = args
            .get("tab")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n > 0)
            .ok_or("Expected tab")?;
        Ok(Self::Tab { id, action })
    }
}
