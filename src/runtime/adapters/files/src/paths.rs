//! Where each workspace, conversation and private file lives.

use sha2::{Digest, Sha256};
use std::{
    fmt::Write,
    path::{Path, PathBuf},
};

/// Longer names are cut and end in a hash, within every platform's limit.
const LONGEST: usize = 150;

pub(crate) struct Paths {
    root: PathBuf,
    /// The workspace whose files sit directly in the root.
    home: String,
}

impl Paths {
    pub fn new(root: &Path, home: &str) -> Self {
        Self {
            root: root.to_owned(),
            home: home.to_owned(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// No file name starts with `@`, so a workspace's folder never meets one.
    pub fn workspace(&self, workspace: &str) -> PathBuf {
        if workspace == self.home {
            self.root.clone()
        } else {
            self.root.join(format!("@{}", file_name(workspace)))
        }
    }

    pub fn conversation(&self, workspace: &str, conversation: &str) -> PathBuf {
        self.workspace(workspace)
            .join(format!("{}.jsonl", file_name(conversation)))
    }

    /// The store's own bookkeeping.
    pub fn private(&self, name: &str) -> PathBuf {
        self.root.join(".store").join(name)
    }
}

/// A readable file name no other id shares, on any platform. Characters some
/// platform refuses are written as `%XX`, as are capitals, since Windows and
/// macOS would read `A` and `a` as one name.
pub(crate) fn file_name(id: &str) -> String {
    let mut name = String::new();
    let last = id.len().saturating_sub(1);
    for (index, byte) in id.bytes().enumerate() {
        let plain = byte.is_ascii_lowercase()
            || byte.is_ascii_digit()
            || matches!(byte, b'-' | b'_')
            || (byte == b'.' && index != 0 && index != last);
        if plain && !(index == 0 && reserved(id)) {
            name.push(char::from(byte));
        } else {
            write!(name, "%{byte:02X}").expect("a string accepts text");
        }
    }
    if name.len() <= LONGEST {
        return name;
    }
    let hash = format!("{:x}", Sha256::digest(id.as_bytes()));
    format!("{}~{}", &name[..80], &hash[..40])
}

/// Names Windows keeps for devices, whatever their extension.
fn reserved(id: &str) -> bool {
    let stem = id.split('.').next().unwrap_or_default();
    matches!(stem, "con" | "prn" | "aux" | "nul")
        || (stem.len() == 4
            && (stem.starts_with("com") || stem.starts_with("lpt"))
            && stem.ends_with(|c: char| c.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn names_are_distinct_and_valid_everywhere() {
        let long = "x".repeat(400);
        let longer = format!("{long}y");
        let ids = [
            "01a2c836-1cd5-7043-b2bf-f135764474d9",
            "syzygy:deleted",
            "syzygy%3Adeleted",
            "Chat",
            "chat",
            "..",
            ".store",
            "a/../b",
            "con",
            "nul.txt",
            "com1",
            "trailing.",
            "trailing ",
            "é",
            &long,
            &longer,
        ];
        let names: HashSet<_> = ids.iter().map(|id| file_name(id).to_lowercase()).collect();
        assert_eq!(names.len(), ids.len());
        for name in &names {
            assert!(name.len() <= LONGEST && !name.starts_with(['.', '@']));
            assert!(!name.ends_with(['.', ' ']) && !name.contains(['/', '\\', ':', '*', '?']));
        }
        assert_eq!(file_name("agent-1_b.c"), "agent-1_b.c");
        assert_eq!(file_name("syzygy:deleted"), "syzygy%3Adeleted");
        assert_eq!(file_name("con"), "%63on");
    }
}
