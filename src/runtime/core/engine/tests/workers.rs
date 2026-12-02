//! Workers on the in-memory log: two workers never run one conversation at
//! once, a starting worker recovers a turn that died, and a scheduled
//! continuation runs when its time comes.

mod support;

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::Value;
use support::{Step, fixture, fixture_with, reply};
use syzygy_runtime_contracts::model::ProviderError;
use syzygy_runtime_engine::{Activity, Ended, SystemClock, Worker, WorkerOptions};
use syzygy_runtime_storage::{Log, MemoryLog};

fn memory() -> Arc<dyn Log> {
    Arc::new(MemoryLog::default())
}

#[test]
fn two_workers_never_run_one_conversation_at_once() {
    let f = fixture_with(memory(), |settings| settings.clock = Arc::new(SystemClock));
    let chats = ["chat-0", "chat-1", "chat-2"];
    for chat in chats {
        f.chat(chat);
    }
    for n in 0..60 {
        f.script.then(vec![
            Step::Sleep(Duration::from_millis(2)),
            Step::Text("ok"),
            Step::Complete(reply(&format!("r{n}"), "ok", &[])),
        ]);
    }
    let stop = Arc::new(AtomicBool::new(false));
    let workers: Vec<_> = (0..2)
        .map(|_| {
            let engine = f.engine.clone();
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                let options = WorkerOptions {
                    busy_retry: Duration::from_millis(5),
                    ..WorkerOptions::default()
                };
                let mut worker = Worker::new(engine, options).unwrap();
                let mut turns = 0;
                while !stop.load(Ordering::SeqCst) {
                    for ran in worker.step(Duration::from_millis(10)).unwrap() {
                        ran.result.unwrap();
                        turns += 1;
                    }
                }
                turns
            })
        })
        .collect();
    for round in 0..5 {
        for chat in chats {
            f.engine
                .send(chat, &format!("input-{round}"), "Hello", Value::Null)
                .unwrap();
        }
        thread::sleep(Duration::from_millis(3));
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    while chats
        .iter()
        .any(|chat| f.engine.activity(chat).unwrap() != Activity::Idle)
    {
        assert!(Instant::now() < deadline, "the workers did not finish");
        thread::sleep(Duration::from_millis(10));
    }
    stop.store(true, Ordering::SeqCst);
    let turns: usize = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .sum();
    assert!(turns >= chats.len());
    assert!(f.overlap.entered.load(Ordering::SeqCst) >= chats.len());
    assert_eq!(
        f.overlap.overlaps.load(Ordering::SeqCst),
        0,
        "two turns of one conversation overlapped"
    );
}

#[test]
fn a_starting_worker_recovers_a_turn_that_died() {
    let f = fixture(memory());
    f.chat("chat");
    f.script.reply("r1", "Working.", &[("c1", "crash", "{}")]);
    f.engine.send("chat", "input-1", "Go", Value::Null).unwrap();
    assert!(catch_unwind(AssertUnwindSafe(|| f.engine.turn("chat"))).is_err());
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::InFlight);

    let mut worker = Worker::new(f.engine.clone(), WorkerOptions::default()).unwrap();
    let ran = worker.step(Duration::from_millis(100)).unwrap();
    assert_eq!(ran.len(), 1);
    let outcome = ran[0].result.as_ref().unwrap();
    assert!(outcome.recovered);
    assert_eq!((outcome.requests, outcome.calls), (0, 0));
    assert_eq!(
        f.result("chat", "result:c1")["failure"]["kind"],
        "interrupted"
    );
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Idle);
}

#[test]
fn a_worker_runs_a_continuation_when_it_is_due() {
    let f = fixture(memory());
    f.chat("chat");
    for _ in 0..4 {
        f.script
            .then(vec![Step::Fail(ProviderError::transient("busy"))]);
    }
    f.engine
        .send("chat", "input-1", "Hello", Value::Null)
        .unwrap();
    let mut worker = Worker::new(f.engine.clone(), WorkerOptions::default()).unwrap();
    let ran = worker.step(Duration::from_millis(100)).unwrap();
    assert!(matches!(
        ran[0].result.as_ref().unwrap().ended,
        Ended::Scheduled(_)
    ));
    assert!(
        worker.step(Duration::from_millis(20)).unwrap().is_empty(),
        "not yet due"
    );
    assert_eq!(f.script.count(), 4);

    f.script.reply("r1", "Recovered.", &[]);
    f.clock.advance(Duration::from_secs(30));
    let ran = worker.step(Duration::from_millis(100)).unwrap();
    assert_eq!(ran.len(), 1);
    assert_eq!(ran[0].result.as_ref().unwrap().ended, Ended::Idle);
    assert_eq!(f.script.count(), 5);
}
