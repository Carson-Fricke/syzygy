//! Retried appends never replay an unknown outcome, and a retried event joins
//! its original only when its immutable facts match.

use syzygy_runtime_storage::{
    AppendFailure, EventConflict, Metadata, NewEntry, Write, append_log_transaction,
    append_transaction, reconcile_event,
};

#[test]
fn transactional_backends_retry_only_confirmed_conflicts() {
    let mut attempts = 0;
    let result = append_transaction(
        || {
            attempts += 1;
            match attempts {
                1 => Err(AppendFailure::Conflict("transaction rolled back")),
                2 => Err(AppendFailure::Unknown("ack lost")),
                _ => panic!("uncertain transaction was replayed"),
            }
        },
        || Ok::<Option<u64>, _>(None),
    );
    assert_eq!(result, Err("ack lost"));
    assert_eq!(attempts, 2);
    assert_eq!(
        append_transaction(|| Err(AppendFailure::Unknown("ack lost")), || Ok(Some(8))),
        Ok(8)
    );
    assert_eq!(
        append_transaction(
            || Err::<u64, _>(AppendFailure::Rejected("invalid")),
            || panic!("rejected operation reconciled")
        ),
        Err("invalid")
    );
}

#[test]
fn a_position_check_cannot_be_joined_by_reading_back_entries_after_a_conflict() {
    let check = Write {
        conversation: "source",
        after: Some(2),
        entries: &[],
    };
    let create = Write {
        conversation: "target",
        after: Some(0),
        entries: &[NewEntry::conversation(None, Metadata::new())],
    };
    let writes = [check, create];
    let mut attempts = 0;
    let result = append_log_transaction(
        &writes,
        || {
            attempts += 1;
            match attempts {
                1 => Err(AppendFailure::Conflict("transaction rolled back")),
                2 => Err(AppendFailure::Rejected("source advanced")),
                _ => panic!("retried a rejection"),
            }
        },
        || Ok(Some(1)),
    );
    assert_eq!(result, Err("source advanced"));
    assert_eq!(attempts, 2);
    assert_eq!(
        append_log_transaction(
            &writes,
            || Err(AppendFailure::Unknown("ack lost")),
            || Ok(Some(1)),
        ),
        Ok(1)
    );
    assert_eq!(
        append_log_transaction(
            &[check],
            || Err::<u64, _>(AppendFailure::Unknown("ack lost")),
            || panic!("a check alone left no entries to reconcile"),
        ),
        Err("ack lost")
    );
}

#[test]
fn a_retried_event_joins_only_identical_facts() {
    assert_eq!(reconcile_event("same", "same", 7), Ok(7));
    assert_eq!(
        reconcile_event("proposed", "retained", 7),
        Err(EventConflict)
    );
}
