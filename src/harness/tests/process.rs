//! Running commands: to completion, in the background as held jobs, and as
//! sessions, and finding jobs whose runner is gone.

use std::{
    fs,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use runtime::{
    engine::{
        Conversation, Engine, Host, HostError, Job, JobStart, JobState, Model, Settings, ToolSet,
    },
    storage::MemoryLog,
};
use serde_json::{Map, json};
use syzygy_harness::process::{self, BACKGROUND, LocalShell, Owner, SESSION, Shell};
use tempfile::tempdir;

/// A host whose conversations never ask a model: these tests only track
/// jobs.
struct Quiet;

impl Host for Quiet {
    fn model(&self, _: &Conversation) -> Result<Model, HostError> {
        Err("no model in these tests".into())
    }

    fn tools(&self, _: &Conversation) -> Result<Arc<ToolSet>, HostError> {
        Ok(Arc::new(ToolSet::top_level()))
    }
}

fn engine() -> Engine {
    let engine = Engine::new(
        Arc::new(MemoryLog::default()),
        "tests",
        Arc::new(Quiet),
        Settings::default(),
    )
    .unwrap();
    assert!(
        engine
            .create_chat("chat", Default::default(), Map::new())
            .unwrap()
    );
    engine
}

fn owner(engine: &Engine) -> Owner {
    Owner {
        engine: engine.clone(),
        conversation: "chat".into(),
    }
}

fn bash(line: &str) -> Vec<String> {
    Shell::bash().expect("bash").argv(line, false)
}

#[test]
fn a_command_runs_to_completion_with_its_streams_apart() {
    let dir = tempdir().unwrap();
    let ran = process::run(
        &bash("echo out; echo err 1>&2; exit 3"),
        dir.path(),
        Duration::from_secs(30),
        1024,
    )
    .unwrap();
    assert_eq!(
        (ran.stdout.as_str(), ran.stderr.as_str(), ran.code),
        ("out\n", "err\n", Some(3))
    );
    assert!(!ran.timed_out && !ran.truncated);
}

#[test]
fn a_command_that_runs_too_long_is_stopped() {
    let dir = tempdir().unwrap();
    let started = Instant::now();
    let ran = process::run(
        &bash("echo first; sleep 30; echo never"),
        dir.path(),
        Duration::from_millis(500),
        1024,
    )
    .unwrap();
    assert!(ran.timed_out);
    assert_eq!(ran.code, None);
    assert_eq!(ran.stdout, "first\n");
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn long_output_keeps_its_start_and_end() {
    let dir = tempdir().unwrap();
    let ran = process::run(
        &bash("for i in $(seq 1 2000); do echo line$i; done"),
        dir.path(),
        Duration::from_secs(30),
        200,
    )
    .unwrap();
    assert!(ran.truncated);
    assert!(ran.stdout.starts_with("line1\nline2\n"));
    assert!(ran.stdout.ends_with("line2000\n"));
    assert!(ran.stdout.contains("bytes dropped"));
}

#[test]
fn a_background_command_is_a_job_its_runner_holds() {
    let engine = engine();
    let dir = tempdir().unwrap();
    let output = dir.path().join("task.output");
    let (sender, ended) = mpsc::channel();
    LocalShell::default()
        .background(
            owner(&engine),
            "task1",
            (&bash("sleep 1; echo done"), dir.path()),
            &output,
            Duration::from_secs(60),
            move |end| sender.send(end).unwrap(),
        )
        .unwrap();
    let running = engine.job("task1").unwrap().unwrap();
    assert_eq!(
        (running.state, running.job.kind.as_str()),
        (JobState::Running, BACKGROUND)
    );
    // The runner holds the job, so the sweep leaves it running.
    assert!(LocalShell::sweep(&engine).unwrap().is_empty());

    let end = ended.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(
        (end.id.as_str(), end.code, end.timed_out),
        ("task1", Some(0), false)
    );
    assert_eq!(fs::read_to_string(&output).unwrap(), "done\n");
    let finished = engine.job("task1").unwrap().unwrap();
    assert_eq!(finished.state, JobState::Succeeded);
    assert_eq!(finished.end.unwrap().result["exit_code"], 0);
}

#[test]
fn the_sweep_fails_a_running_job_no_runner_holds() {
    let engine = engine();
    engine
        .submit("chat", Job::new("orphan", BACKGROUND))
        .unwrap();
    engine
        .start_job(JobStart {
            id: "orphan".into(),
            detail: json!({"pid": 1}),
        })
        .unwrap();
    engine
        .submit("chat", Job::new("study", "fca.study"))
        .unwrap();
    engine
        .start_job(JobStart {
            id: "study".into(),
            detail: json!({}),
        })
        .unwrap();
    assert_eq!(LocalShell::sweep(&engine).unwrap(), ["orphan"]);
    let lost = engine.job("orphan").unwrap().unwrap();
    assert_eq!(lost.state, JobState::Failed);
    assert!(lost.end.unwrap().failure.unwrap().starts_with("lost"));
    // Other kinds of job are their submitter's to reconcile.
    assert_eq!(
        engine.job("study").unwrap().unwrap().state,
        JobState::Running
    );
}

#[test]
fn a_command_that_ends_within_its_wait_needs_no_session() {
    let engine = engine();
    let dir = tempdir().unwrap();
    let (session, polled) = LocalShell::default()
        .exec(
            &owner(&engine),
            &bash("echo hi"),
            dir.path(),
            Duration::from_secs(30),
            1024,
        )
        .unwrap();
    assert_eq!(session, None);
    assert_eq!(
        (polled.output.as_str(), polled.code, polled.running),
        ("hi\n", Some(0), false)
    );
    assert_eq!(polled.ran.unwrap().stdout, "hi\n");
    assert!(engine.jobs(None).unwrap().is_empty());
}

#[test]
fn a_session_runs_past_its_call_and_takes_input() {
    let engine = engine();
    let dir = tempdir().unwrap();
    let processes = LocalShell::default();
    let (session, first) = processes
        .exec(
            &owner(&engine),
            &bash("echo ready; read name; echo hello $name"),
            dir.path(),
            Duration::from_millis(500),
            1024,
        )
        .unwrap();
    let session = session.expect("the command waits for input");
    assert_eq!((first.output.as_str(), first.running), ("ready\n", true));
    let jobs = engine.jobs(Some("chat")).unwrap();
    assert_eq!(
        (jobs[0].job.kind.as_str(), jobs[0].state),
        (SESSION, JobState::Running)
    );

    let second = processes
        .poll(
            &session,
            "syzygy\n",
            Instant::now() + Duration::from_secs(30),
        )
        .unwrap();
    assert_eq!(
        (second.output.as_str(), second.code, second.running),
        ("hello syzygy\n", Some(0), false)
    );
    assert_eq!(
        processes.poll(&session, "", Instant::now()).unwrap_err(),
        format!("Unknown process id {session}")
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while engine.jobs(Some("chat")).unwrap()[0].state == JobState::Running
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        engine.jobs(Some("chat")).unwrap()[0].state,
        JobState::Succeeded
    );
}

#[test]
fn a_background_command_past_its_limit_is_stopped() {
    let engine = engine();
    let dir = tempdir().unwrap();
    let (sender, ended) = mpsc::channel();
    LocalShell::default()
        .background(
            owner(&engine),
            "slow",
            (&bash("echo started; sleep 30"), dir.path()),
            &dir.path().join("slow.output"),
            Duration::from_millis(500),
            move |end| sender.send(end).unwrap(),
        )
        .unwrap();
    let end = ended.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_eq!((end.code, end.timed_out), (None, true));
    assert_eq!(engine.job("slow").unwrap().unwrap().state, JobState::Failed);
}
