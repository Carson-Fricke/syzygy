//! A handler runs only for an offered, permitted tool whose arguments fit its
//! schema, and every failure is settled by what the tool does.

use std::{cell::Cell, collections::BTreeSet};

use serde_json::json;
use syzygy_tool_dispatch::{
    ArgumentSchema, Catalog, Certainty, Dispatched, Operation, Refusal, Registered, Settlement,
};

fn catalog(policy: Option<&[&str]>) -> Catalog<Registered<&'static str>> {
    let policy = policy.map(|names| names.iter().map(|name| name.to_string()).collect());
    let mut catalog = Catalog::new(policy);
    let schema = json!({"type": "object", "required": ["count"],
        "properties": {"count": {"type": "integer", "minimum": 1}}});
    for (name, operation) in [("lookup", Operation::Read), ("record", Operation::Write)] {
        let tool = Registered {
            schema: ArgumentSchema::cached(&schema).unwrap(),
            operation,
            handler: name,
        };
        assert!(catalog.insert(name.into(), tool));
    }
    catalog
}

#[test]
fn refused_calls_never_reach_the_handler() {
    let ran = Cell::new(false);
    let handle = |_: &&str| -> Result<(), ()> {
        ran.set(true);
        Ok(())
    };
    let open = catalog(None);
    let refusal = |outcome: Dispatched<(), ()>| match outcome {
        Dispatched::Refused(refusal) => refusal,
        other => panic!("expected a refusal, got {other:?}"),
    };

    let unknown = refusal(open.dispatch("erase", &json!({}), || true, handle));
    assert_eq!(unknown, Refusal::UnknownTool);
    assert_eq!(unknown.message("erase"), "unknown tool: erase");

    let invalid = refusal(open.dispatch("lookup", &json!({"count": 0}), || true, handle));
    assert_eq!(invalid.kind(), "invalid_arguments");
    assert_eq!(
        invalid.message("lookup"),
        "invalid arguments: count: constraint minimum requires 1; received 0"
    );

    let caller_denies = refusal(open.dispatch("lookup", &json!({"count": 1}), || false, handle));
    let narrowed = catalog(Some(&["lookup"]));
    let policy_denies = refusal(narrowed.dispatch("record", &json!({"count": 1}), || true, handle));
    for denied in [caller_denies, policy_denies] {
        assert_eq!(denied, Refusal::Denied);
        assert_eq!(
            denied.message("record"),
            "tool is not permitted by the effective policy: record"
        );
        assert_eq!(
            denied.settlement(),
            Settlement {
                certainty: Certainty::NotStarted,
                retry_safe: true
            }
        );
    }
    assert!(!ran.get());
    assert_eq!(
        narrowed.policy(),
        Some(&BTreeSet::from(["lookup".to_string()]))
    );
}

#[test]
fn valid_calls_run_and_raised_failures_settle_by_operation() {
    let tools = catalog(None);
    let finished = tools.dispatch(
        "lookup",
        &json!({"count": 2}),
        || true,
        |name| Ok::<_, ()>(format!("ran {name}")),
    );
    assert_eq!(finished, Dispatched::Finished("ran lookup".to_string()));

    let failed = |name| match tools.dispatch(
        name,
        &json!({"count": 2}),
        || true,
        |_| Err::<(), _>("disk full"),
    ) {
        Dispatched::Failed { error, settlement } => (error, settlement),
        other => panic!("expected a failure, got {other:?}"),
    };
    assert_eq!(
        failed("lookup"),
        (
            "disk full",
            Settlement {
                certainty: Certainty::ObservedFailure,
                retry_safe: true
            }
        )
    );
    assert_eq!(
        failed("record"),
        (
            "disk full",
            Settlement {
                certainty: Certainty::UnknownOutcome,
                retry_safe: false
            }
        )
    );
}

#[test]
fn reported_failures_keep_what_the_tool_knows_except_for_reads() {
    let settle = |operation: Operation, declared| operation.reported(declared);
    let unknown = Some(Certainty::UnknownOutcome);
    assert_eq!(
        settle(Operation::Write, None),
        Settlement {
            certainty: Certainty::ObservedFailure,
            retry_safe: false
        }
    );
    assert_eq!(
        settle(Operation::Execute, unknown).certainty,
        Certainty::UnknownOutcome
    );
    assert_eq!(
        settle(Operation::Read, unknown),
        Settlement {
            certainty: Certainty::ObservedFailure,
            retry_safe: true
        }
    );
    assert_eq!(
        settle(Operation::Read, Some(Certainty::NotStarted)).certainty,
        Certainty::NotStarted
    );
    assert_eq!(
        Operation::Interact.raised(false),
        Settlement {
            certainty: Certainty::NotStarted,
            retry_safe: true
        }
    );
}
