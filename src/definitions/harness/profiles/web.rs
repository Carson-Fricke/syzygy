//! Project application grants onto the selected harness's native tools.
use super::*;
use syzygy_local_tools::web::{SEARCH, legacy_search};
pub(super) fn route(
    harness: &str,
    caps: &CapabilitySet,
    apps: &mut Vec<String>,
    hosted: &mut Vec<ProviderTool>,
) -> Result<(), String> {
    // Older saved agents selected provider search. Keep an explicit domain
    // policy on its original provider rather than silently dropping restrictions.
    let claude = harness == "claude-code";
    let native = claude && caps.contains(Capability::Shell);
    let mut search = apps
        .iter()
        .any(|name| name == SEARCH || (claude && name == "WebSearch"));
    hosted.retain(|tool| {
        if legacy_search(tool) {
            search = true;
            return false;
        }
        true
    });
    if (search || native)
        && hosted
            .iter()
            .any(|t| matches!(t, ProviderTool::WebSearch { .. }))
    {
        return Err(
            "A domain-restricted provider search cannot be combined with a second search grant."
                .into(),
        );
    }
    if !search {
        return Ok(());
    }
    let mut keep = false;
    apps.retain_mut(|name| {
        if name != SEARCH && !(claude && name == "WebSearch") {
            return true;
        }
        if native || keep {
            return false;
        }
        keep = true;
        if claude {
            *name = "WebSearch".into()
        }
        true
    });
    if !keep && !native {
        apps.push(if claude { "WebSearch" } else { SEARCH }.into())
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_search_per_harness_and_no_wider_grants() {
        for (name, shell, expected) in [
            ("claude-code", true, vec![]),
            ("claude-code", false, vec!["WebSearch"]),
            ("codex", true, vec![SEARCH]),
        ] {
            let caps = CapabilitySet::new(shell.then_some(Capability::Shell));
            let mut apps = vec![SEARCH.into(), SEARCH.into()];
            let mut hosted = vec![ProviderTool::WebSearch {
                allowed_domains: vec![],
                blocked_domains: vec![],
            }];
            route(name, &caps, &mut apps, &mut hosted).unwrap();
            assert_eq!(apps, expected);
            assert!(hosted.is_empty());
            hosted.push(ProviderTool::WebSearch {
                allowed_domains: vec!["example.org".into()],
                blocked_domains: vec![],
            });
            assert!(route(name, &caps, &mut apps, &mut hosted).is_err());
        }
    }
}
