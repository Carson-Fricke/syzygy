//! PostgreSQL storage: the runtime's append-only log, and the document
//! tables in `documents` for hosts that keep records.

pub mod documents;
mod log;
mod pool;

pub use log::{PostgresLog, Settings};

use sha2::{Digest, Sha256};

/// An advisory lock's key for a name: the first eight bytes of its SHA-256,
/// big-endian, as FCA has always derived workspace locks.
pub(crate) fn lock_key(name: &str) -> i64 {
    let digest = Sha256::digest(name.as_bytes());
    i64::from_be_bytes(digest[..8].try_into().expect("SHA-256 has eight bytes"))
}
