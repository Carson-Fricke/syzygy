//! Trusted study admission. Hosts resolve callbacks and content fingerprints.
//! A plan must be retained before any trial can acquire its effect lease.
use crate::{Claim, Ledger, Outcome, Plan, Report, Trial};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::Path,
};
use syzygy_runtime_storage::file_hash;

pub struct Study {
    storage: Ledger,
    identity: String,
}
pub struct Admission {
    storage: Ledger,
    spec: Plan,
    id: String,
    keys: Vec<String>,
}
impl Study {
    pub fn open(root: &Path, identity: &str) -> io::Result<Self> {
        if identity.is_empty() {
            return Err(io::Error::other("missing study identity"));
        }
        Ok(Self {
            storage: Ledger::open(root, identity)?,
            identity: identity.into(),
        })
    }
    pub fn admit(&self, spec: Plan) -> io::Result<Admission> {
        if spec.study != self.identity {
            return Err(io::Error::other("incompatible study revision"));
        }
        let keys = spec.admit().map_err(io::Error::other)?;
        let bytes = serde_json::to_vec(&spec)?;
        let id = file_hash(&bytes);
        let path = self.storage.root.join(format!("plan-{id}.json"));
        match crate::publish(&path, &bytes) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && fs::read(path)? == bytes => {}
            other => other?,
        }
        Ok(Admission {
            storage: self.storage.clone(),
            spec,
            id,
            keys,
        })
    }
    pub fn load(&self, id: &str) -> io::Result<Plan> {
        if id.len() != 64 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(io::Error::other("invalid plan id"));
        }
        let bytes = fs::read(self.storage.root.join(format!("plan-{id}.json")))?;
        let spec: Plan = serde_json::from_slice(&bytes)?;
        if file_hash(&bytes) != id || spec.study != self.identity {
            return Err(io::Error::other("retained plan mismatch"));
        }
        spec.validate().map_err(io::Error::other)?;
        Ok(spec)
    }
}

impl Admission {
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn keys(&self) -> &[String] {
        &self.keys
    }
    pub fn trials(&self) -> &[Trial] {
        &self.spec.trials
    }
    pub fn claim(&self, index: usize, reconcile: Option<&str>) -> io::Result<Claim> {
        let key = self
            .keys
            .get(index)
            .ok_or_else(|| io::Error::other("outside plan"))?;
        let claim = self
            .storage
            .claim(key, reconcile)
            .map_err(|e| io::Error::other(format!("{key}: {e}")))?;
        if claim.reused {
            let outcome = serde_json::from_slice(&fs::read(claim.path.join("result.json"))?)?;
            self.check(index, &outcome).map_err(io::Error::other)?;
        }
        Ok(claim)
    }
    pub fn check(&self, index: usize, outcome: &Outcome) -> Result<(), String> {
        self.spec
            .check(self.trials().get(index).ok_or("outside plan")?, outcome)
    }
    pub fn compare(&self, rows: &[Outcome]) -> Result<Report, String> {
        crate::compare(rows, &self.spec)
    }
}

/// A proposal cannot install code, replace the provider or modify the oracle.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proposal {
    pub name: String,
    pub prompts: Vec<PromptEdit>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptEdit {
    pub slot: String,
    pub case: Option<String>,
    pub text: String,
}
impl Proposal {
    pub fn validate(
        &self,
        allowed: &BTreeSet<String>,
        search: &BTreeMap<String, BTreeSet<String>>,
    ) -> Result<(), String> {
        if self.name.trim().is_empty() || self.prompts.is_empty() {
            return Err("expected named prompt edits".into());
        }
        let mut seen = BTreeSet::new();
        for edit in &self.prompts {
            if !seen.insert((&edit.slot, &edit.case))
                || !allowed.contains(&edit.slot)
                || !search.iter().any(|(name, slots)| {
                    edit.case.as_ref().is_none_or(|case| case == name) && slots.contains(&edit.slot)
                })
            {
                return Err("duplicate or undeclared prompt edit".into());
            }
        }
        Ok(())
    }
}
