//! Code-mode values are private to the conversation. Journal each assignment
//! immediately, even when the script yields or subsequently throws. These are
//! host records, never model messages.
use runtime::{
    engine::ToolContext,
    storage::{Entry, LogError, NewEntry, Query, Write},
};
use serde_json::json;

const KIND: &str = "codex.store";
const VALUES: usize = 2 * 1024 * 1024;

/// JSON-quote arbitrary JS keys before using them as log metadata.
fn key(name: &str) -> String {
    json!(name).to_string()
}

fn latest(context: &ToolContext, key: Option<&str>) -> Result<Option<Entry>, String> {
    let mut query = Query::conversation(context.engine.workspace(), &context.conversation)
        .kinds(&[KIND])
        .newest_first()
        .limit(1);
    let filter;
    if let Some(key) = key {
        filter = [("key", key)];
        query = query.metadata(&filter);
    }
    context
        .engine
        .log()
        .read(&query)
        .map(|mut rows| rows.pop())
        .map_err(|e| e.to_string())
}

pub fn get(context: &ToolContext, name: &str) -> Result<Option<String>, String> {
    Ok(latest(context, Some(&key(name)))?
        .map(|row| row.body["value"].as_str().unwrap_or_default().to_owned()))
}

pub fn set(context: &ToolContext, name: String, value: String) -> Result<(), String> {
    let log = context.engine.log();
    let workspace = context.engine.workspace();
    let conversation = &context.conversation;
    // The latest assignment carries the aggregate size. Overwrites replace
    // their old charge without reading every previous version into memory.
    loop {
        let head = log
            .revision(workspace, conversation)
            .map_err(|e| e.to_string())?
            .ok_or("Code-mode conversation no longer exists")?;
        let total = latest(context, None)?
            .and_then(|row| row.body["bytes"].as_u64())
            .unwrap_or(0) as usize;
        let old = get(context, &name)?.map_or(0, |s| name.len() + s.len());
        let bytes = total.saturating_sub(old) + name.len() + value.len();
        if bytes > VALUES {
            return Err(format!(
                "Unable to store {name:?}. Stored values are limited to {} MiB per session.",
                VALUES >> 20
            ));
        }
        let entry = NewEntry::new(
            format!("{KIND}:{}", head.position + 1),
            KIND,
            json!({"value":value,"bytes":bytes}),
        )
        .with("key", key(&name));
        match log.append(
            workspace,
            &[Write {
                conversation,
                after: Some(head.position),
                entries: &[entry],
            }],
        ) {
            Ok(_) => return Ok(()),
            Err(LogError::Stale | LogError::Reused) => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
}
