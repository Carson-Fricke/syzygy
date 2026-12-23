//! Tool names on a wire that has no namespaces.

use sha2::{Digest, Sha256};

/// How tool names appear on a wire that has no namespaces.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ToolNames {
    /// `namespace__name`, or a stable digest when that would be ambiguous or
    /// longer than 64 characters.
    #[default]
    Namespaced,
    /// The tool's own name. Names must then be unique across namespaces.
    Flat,
}

impl ToolNames {
    /// The name a tool goes by on the wire. A top-level tool, one in the
    /// unnamed namespace, keeps its own name.
    pub fn wire(self, namespace: &str, name: &str) -> String {
        self.prefixed("", namespace, name)
    }

    /// A provider prefix applies only to named namespaces. Include it
    /// when checking the provider's name length limit.
    pub fn prefixed(self, prefix: &str, namespace: &str, name: &str) -> String {
        if namespace.is_empty() {
            return name.to_owned();
        }
        match self {
            Self::Flat => name.to_owned(),
            Self::Namespaced => {
                // Readable when unambiguous; a stable digest when the joined
                // name would be ambiguous or too long.
                let readable = format!("{prefix}{namespace}__{name}");
                if readable.len() <= 64
                    && !namespace.contains("__")
                    && !name.contains("__")
                    && !namespace.ends_with('_')
                    && !name.starts_with('_')
                {
                    return readable;
                }
                let digest = format!("{:x}", Sha256::digest(format!("{namespace}/{name}")));
                format!("tool_{}", &digest[..59])
            }
        }
    }
}
