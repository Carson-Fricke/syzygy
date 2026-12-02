//! Retried appends never replay an unknown outcome, and a retried event joins
//! its original only when its immutable facts match.

use syzygy_runtime_storage::{AppendFailure, EventConflict, append_transaction, reconcile_event};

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
fn a_retried_event_joins_only_identical_facts() {
    assert_eq!(reconcile_event("same", "same", 7), Ok(7));
    assert_eq!(
        reconcile_event("proposed", "retained", 7),
        Err(EventConflict)
    );
}
