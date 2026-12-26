//! The values scripts keep with `store` for later scripts of the same
//! conversation. They live as long as the host's process.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{LazyLock, Mutex, PoisonError},
    time::Instant,
};

use runtime::engine::ToolContext;

/// How much one conversation can keep, in bytes of JSON.
const VALUES: usize = 2 * 1024 * 1024;
/// How many conversations keep values. Past it, the one unused for longest
/// loses its own.
const CONVERSATIONS: usize = 64;

struct Values {
    values: BTreeMap<String, String>,
    used: Instant,
}

type Key = (String, String);
static STORED: LazyLock<Mutex<HashMap<Key, Values>>> = LazyLock::new(Default::default);

fn key(context: &ToolContext) -> Key {
    (context.workspace.clone(), context.conversation.clone())
}

/// Keep `value`, a JSON text, under `name`.
pub fn set(context: &ToolContext, name: String, value: String) -> Result<(), String> {
    let mut stored = STORED.lock().unwrap_or_else(PoisonError::into_inner);
    let key = key(context);
    if !stored.contains_key(&key) && stored.len() >= CONVERSATIONS {
        let oldest = stored
            .iter()
            .min_by_key(|(_, values)| values.used)
            .map(|(key, _)| key.clone());
        oldest.map(|key| stored.remove(&key));
    }
    let kept = stored.entry(key).or_insert_with(|| Values {
        values: BTreeMap::new(),
        used: Instant::now(),
    });
    kept.used = Instant::now();
    let others: usize = kept
        .values
        .iter()
        .filter(|(other, _)| **other != name)
        .map(|(other, value)| other.len() + value.len())
        .sum();
    if others + name.len() + value.len() > VALUES {
        return Err(format!(
            "Unable to store {name:?}. Stored values are limited to {} MiB per session.",
            VALUES >> 20
        ));
    }
    kept.values.insert(name, value);
    Ok(())
}

/// The JSON text kept under `name`.
pub fn get(context: &ToolContext, name: &str) -> Option<String> {
    let mut stored = STORED.lock().unwrap_or_else(PoisonError::into_inner);
    let kept = stored.get_mut(&key(context))?;
    kept.used = Instant::now();
    kept.values.get(name).cloned()
}
