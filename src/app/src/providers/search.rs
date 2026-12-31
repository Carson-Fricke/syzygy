//! The operator can explicitly select a search service or use the first configured key.
use runtime::engine::ToolError;
use syzygy_local_tools::web::Backend;

pub(crate) fn configured() -> Result<Backend, ToolError> {
    select(|name| std::env::var(name).ok())
}

fn select(read: impl Fn(&str) -> Option<String>) -> Result<Backend, ToolError> {
    let key = |name: &str| read(name).filter(|k| !k.trim().is_empty());
    match read("SYZYGY_WEB_SEARCH").unwrap_or_default().as_str() {
        "hosted" => Ok(Backend::Hosted),
        "exa" => key("EXA_API_KEY")
            .map(Backend::Exa)
            .ok_or_else(|| ToolError::new("Missing EXA_API_KEY")),
        "tavily" => key("TAVILY_API_KEY")
            .map(Backend::Tavily)
            .ok_or_else(|| ToolError::new("Missing TAVILY_API_KEY")),
        "" | "auto" => Ok(key("EXA_API_KEY")
            .map(Backend::Exa)
            .or_else(|| key("TAVILY_API_KEY").map(Backend::Tavily))
            .unwrap_or(Backend::Hosted)),
        _ => Err(ToolError::new(
            "Expected SYZYGY_WEB_SEARCH=auto, hosted, exa or tavily.",
        )),
    }
}

#[test]
fn explicit_search_selection_never_falls_through_to_another_service() {
    let choose = |mode: &str, exa: &str, tavily: &str| {
        select(|name| {
            Some(
                match name {
                    "SYZYGY_WEB_SEARCH" => mode,
                    "EXA_API_KEY" => exa,
                    "TAVILY_API_KEY" => tavily,
                    _ => unreachable!(),
                }
                .to_owned(),
            )
        })
    };
    assert!(matches!(choose("", "", ""), Ok(Backend::Hosted)));
    assert!(matches!(choose("auto", "a", "b"), Ok(Backend::Exa(k)) if k == "a"));
    assert!(matches!(choose("auto", " ", "b"), Ok(Backend::Tavily(k)) if k == "b"));
    assert!(matches!(choose("hosted", "a", "b"), Ok(Backend::Hosted)));
    assert!(matches!(choose("tavily", "a", "b"), Ok(Backend::Tavily(k)) if k == "b"));
    assert!(choose("exa", "", "b").is_err());
    assert!(choose("unknown", "a", "b").is_err());
}
