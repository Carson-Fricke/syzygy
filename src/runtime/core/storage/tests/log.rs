//! The in-memory log keeps every guarantee a conversation store must keep.

use syzygy_runtime_storage::{MemoryLog, conformance::check_log};

#[test]
fn memory_log_keeps_the_conversation_log_guarantees() {
    check_log(&mut MemoryLog::default(), "chat");
}
