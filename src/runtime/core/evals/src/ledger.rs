//! Append-only study receipts. Uncertain effects require an explicit host
//! reconciliation. Attempts have different paths, including after a crash.
use crate::Trial;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

pub fn publish(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut file = File::create_new(&temp)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::hard_link(&temp, path)
    })();
    let _ = fs::remove_file(temp);
    result
}

pub fn append_event(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(bytes)?;
    file.sync_data()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Plan {
    pub study: String,
    pub baseline: String,
    pub checkpoint: Option<String>,
    pub candidates: std::collections::BTreeMap<String, String>,
    pub incidents: std::collections::BTreeMap<String, String>,
    pub trials: Vec<Trial>,
    #[serde(default)]
    pub held_out: std::collections::BTreeSet<String>,
}

impl Plan {
    pub fn validate(&self) -> Result<(), String> {
        let mut cells = std::collections::BTreeSet::new();
        if self.study.is_empty()
            || self.trials.is_empty()
            || self.baseline.is_empty()
            || self.trials.iter().any(|t| {
                self.candidates.get(&t.variant).is_none_or(String::is_empty)
                    || !self.incidents.contains_key(&t.case)
                    || !cells.insert(t)
            })
        {
            return Err("invalid or duplicate planned trial".into());
        }
        let mut arms = std::collections::BTreeMap::new();
        for t in &self.trials {
            arms.entry((&t.case, t.seed, t.replica))
                .and_modify(|n| *n += 1)
                .or_insert(1usize);
        }
        if !self.candidates.contains_key(&self.baseline)
            || arms.values().any(|n| *n != self.candidates.len())
        {
            return Err("every cell requires a baseline and all planned candidates".into());
        }
        Ok(())
    }
    pub fn admit(&self) -> Result<Vec<String>, String> {
        self.validate()?;
        self.trials.iter().map(|t| self.key(t)).collect()
    }
    /// Physical identity deliberately excludes the other arms in the batch.
    fn key(&self, t: &Trial) -> Result<String, String> {
        let candidate = self.candidates.get(&t.variant).ok_or("unknown candidate")?;
        let bytes = serde_json::to_vec(&(&self.study, candidate, t, &self.checkpoint))
            .map_err(|e| e.to_string())?;
        Ok(syzygy_runtime_storage::file_hash(&bytes))
    }
    pub fn check(&self, t: &Trial, row: &crate::Outcome) -> Result<(), String> {
        if row.study != self.study
            || row.case != t.case
            || row.seed != t.seed
            || row.replica != t.replica
            || row.variant != t.variant
            || self.candidates.get(&t.variant) != Some(&row.candidate_id)
            || row.checkpoint != self.checkpoint
            || row.mode
                != if self.checkpoint.is_some() {
                    "checkpoint"
                } else {
                    "full"
                }
        {
            return Err("receipt does not match study, candidate, mode or planned trial".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Ledger {
    pub(super) root: PathBuf,
}

#[derive(Debug)]
pub struct Claim {
    pub path: PathBuf,
    pub reused: bool,
    _lock: File,
}

impl Ledger {
    pub fn open(root: &Path, identity: &str) -> io::Result<Self> {
        fs::create_dir_all(root)?;
        let file = root.join("study.json");
        let bytes = serde_json::to_vec(&serde_json::json!({"identity":identity}))?;
        match publish(&file, &bytes) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && fs::read(&file)? == bytes => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return Err(io::Error::other("incompatible study revision"));
            }
            Err(e) => return Err(e),
        }
        Ok(Self {
            root: root.to_owned(),
        })
    }

    pub fn claim(&self, key: &str, reconciliation: Option<&str>) -> io::Result<Claim> {
        if key.is_empty()
            || key.len() > 214
            || !key
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
            || !key.as_bytes()[0].is_ascii_alphanumeric()
        {
            return Err(io::Error::other("invalid trial key"));
        }
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(self.root.join(format!(".{key}.lock")))?;
        file.try_lock()
            .map_err(|_| io::Error::other("trial is active"))?;
        let mut path = self.root.join(key);
        if path.exists() {
            let mut attempt = 1;
            loop {
                let next = self.root.join(format!(".retry-{key}-{attempt}"));
                if !next.exists() {
                    let receipt = path.join("result.json");
                    if receipt.is_file() && !path.join("termination.json").exists() {
                        let row: Value = serde_json::from_slice(&fs::read(&receipt)?)?;
                        if matches!(row["status"].as_str(), Some("completed" | "not_applicable")) {
                            return Ok(Claim {
                                path,
                                reused: true,
                                _lock: file,
                            });
                        }
                    }
                    let reason = reconciliation.filter(|s| !s.trim().is_empty()).ok_or_else(
                        || {
                            io::Error::other(
                                "trial incomplete or failed, reconcile its effects before retry",
                            )
                        },
                    )?;
                    fs::create_dir(&next)?;
                    publish(
                        &next.join("reconciliation.json"),
                        &serde_json::to_vec(
                            &serde_json::json!({"reason":reason,"attempt":attempt}),
                        )?,
                    )?;
                    path = next;
                    break;
                }
                path = next;
                attempt += 1;
            }
        } else {
            fs::create_dir(&path)?;
        }
        Ok(Claim {
            path,
            reused: false,
            _lock: file,
        })
    }
}
