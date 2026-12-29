//! The app's selectable grants and their names in saved catalogs.
use runtime::{contracts::model::ProviderToolKind, engine::configuration::*};

/// Something an agent may use: a tool the harness runs here, or one the
/// provider runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grant {
    Local(Capability),
    Hosted(ProviderToolKind),
    Application(&'static str),
}
pub const GRANTS: [(Grant, &str, &str); 13] = [
    (
        Grant::Application(crate::workflows::LAUNCH),
        crate::workflows::LAUNCH,
        "Launch workflows",
    ),
    (
        Grant::Local(Capability::Plan),
        "plan-mode",
        "Plan mode (read only)",
    ),
    (Grant::Local(Capability::Shell), "shell", "Run commands"),
    (
        Grant::Local(Capability::ReadFiles),
        "read-files",
        "Read files",
    ),
    (
        Grant::Local(Capability::WriteFiles),
        "write-files",
        "Edit files",
    ),
    (Grant::Local(Capability::Search), "search", "Search files"),
    (
        Grant::Local(Capability::ViewImages),
        "view-images",
        "View images",
    ),
    (
        Grant::Local(Capability::OperatorInput),
        "ask-operator",
        "Ask questions",
    ),
    (
        Grant::Hosted(ProviderToolKind::WebFetch),
        "web-fetch",
        "Read web pages",
    ),
    (
        Grant::Hosted(ProviderToolKind::CodeExecution),
        "code-execution",
        "Run code at the provider",
    ),
    (
        Grant::Application(syzygy_harness::profiles::web::SEARCH),
        syzygy_harness::profiles::web::SEARCH,
        "Search web (auto)",
    ),
    (
        Grant::Application(syzygy_harness::profiles::web::FETCH),
        syzygy_harness::profiles::web::FETCH,
        "Fetch URL as Markdown",
    ),
    (
        Grant::Application(syzygy_harness::profiles::web::BROWSER),
        syzygy_harness::profiles::web::BROWSER,
        "Control browser",
    ),
];

pub fn application_tools(grants: &[Grant]) -> ToolSelection {
    grants
        .iter()
        .filter_map(|g| match g {
            Grant::Application(name) => Some((*name).to_owned()),
            _ => None,
        })
        .collect()
}

/// Whether `values` include `grant`.
pub fn granted(values: &Values, apps: &[String], grant: Grant) -> bool {
    match grant {
        Grant::Application(name) => {
            apps.iter().any(|app| app == name)
                || (name == syzygy_harness::profiles::web::SEARCH
                    && values
                        .provider_tools
                        .iter()
                        .any(syzygy_harness::profiles::web::legacy_search))
        }
        Grant::Local(capability) => values.capabilities.contains(capability),
        Grant::Hosted(kind) => values.provider_tools.iter().any(|tool| tool.kind() == kind),
    }
}

/// The local and provider tools in `grants`.
pub fn split(grants: &[Grant]) -> (CapabilitySet, Vec<ProviderTool>) {
    let local = grants.iter().filter_map(|grant| match grant {
        Grant::Local(capability) => Some(*capability),
        Grant::Hosted(_) | Grant::Application(_) => None,
    });
    let hosted = grants.iter().filter_map(|grant| match grant {
        Grant::Local(_) | Grant::Application(_) => None,
        Grant::Hosted(ProviderToolKind::WebSearch) => None,
        Grant::Hosted(ProviderToolKind::WebFetch) => Some(ProviderTool::WebFetch),
        Grant::Hosted(ProviderToolKind::CodeExecution) => Some(ProviderTool::CodeExecution),
    });
    (CapabilitySet::new(local), hosted.collect())
}
