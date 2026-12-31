//! Durable admission logic over transactional storage ports.

use sha2::{Digest, Sha256};

pub mod conformance;
mod files;
mod local_projection;
mod log;
mod notifications;
mod timeline;

pub use files::{FileStore, MemoryFiles, Upload, file_hash};
pub use local_projection::{
    ReadProjectionError, create_projection, projection_parent, read_projection, replace_projection,
};
pub use log::{
    Appended, CONVERSATION, Changed, Entry, Feeds, Found, Header, Hold, Holding, Log, LogError,
    MemoryLog, Metadata, NewEntry, Plan, Query, Revision, Subscription, Watch, Write, combine,
    plan, select, validate,
};
pub use notifications::{CommitVersions, ConversationKey};
pub use timeline::{
    AppendFailure, EventConflict, append_log_transaction, append_transaction, reconcile_event,
};

pub fn document_identity(prefix: &str, value: &str) -> String {
    format!("{prefix}{}", digest(value.as_bytes()))
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
