//! Running commands: to completion, in the background as held jobs, and as
//! sessions, and finding jobs whose runner is gone.

use std::{
    fs,
    path::Path,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use runtime::{
    engine::{
        Engine, Host, Job, JobStart, JobState, Settings, Window, configuration::PermissionMode,
    },
    storage::MemoryLog,
};
use serde_json::{Map, json};
use syzygy_local_tools::{
    process::{self, BACKGROUND, Interpreter, LocalShell, SESSION},
    shell::{Background, Command, Ended, Limit, Notice, Owner},
    shell::{BackgroundJobs, InteractiveSessions},
};
use tempfile::tempdir;

/// A host whose conversations never ask a model: these tests only track
/// jobs.
struct Quiet;

impl Host for Quiet {}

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
    Interpreter::bash().expect("bash").argv(line, false)
}

/// `line` run by bash in `cwd` for at most `duration`.
fn command(line: &str, cwd: &Path, duration: Duration) -> Command {
    Command {
        argv: bash(line),
        cwd: cwd.into(),
        permissions: PermissionMode::Autonomous,
        limit: Limit {
            duration,
            bytes: 1024,
        },
    }
}

/// Words the notice plainly, and tells the test how the task ended.
fn told(sender: mpsc::Sender<Ended>) -> Box<dyn FnOnce(&Ended) -> Notice + Send> {
    Box::new(move |ended| {
        sender.send(ended.clone()).unwrap();
        Notice::plain(ended, "the command\nand more")
    })
}

/// The notice about task `id`, once its job is over: its summary, and whether
/// it wakes the conversation. None when the job ended without one.
fn notice(engine: &Engine, id: &str) -> Option<(String, bool)> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while engine.job(id).unwrap().unwrap().state == JobState::Running {
        assert!(Instant::now() < deadline, "{id} never ended");
        std::thread::sleep(Duration::from_millis(20));
    }
    let messages = engine.messages("chat", Window::default()).unwrap();
    let notice = messages.iter().find(|m| m.data["job_wakeup"] == id)?;
    assert!(engine.woken("chat").unwrap().is_some() == messages.iter().any(|m| m.wake));
    Some((notice.data["summary"].as_str()?.to_owned(), notice.wake))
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

/// A script that counts its own `lines` lines of text, then says `end`.
fn long(lines: usize) -> String {
    let text = "0123456789\n".repeat(lines);
    format!("wc -c <<'E'\n{text}E\necho end")
}

#[test]
fn a_terminal_session_runs_a_long_script() {
    let engine = engine();
    let dir = tempdir().unwrap();
    let line = command(&long(1_000), dir.path(), Duration::from_secs(30));
    let (session, polled) = LocalShell::default()
        .open_pty(&line, &owner(&engine))
        .unwrap();
    assert_eq!((session, polled.code), (None, Some(0)));
    let shown = &polled.output;
    assert!(shown.contains("11000") && shown.contains("end"), "{shown}");
}

#[test]
fn bash_gets_the_exact_line_however_long() {
    let dir = tempdir().unwrap();
    let run = |line: &str| {
        let argv = bash(line);
        let ran = process::run(&argv, dir.path(), Duration::from_secs(30), 1024).unwrap();
        assert_eq!(ran.argv, argv, "the record shows the command as written");
        (ran.stdout, ran.code)
    };
    // Git Bash cut the first without an error. Windows refuses the second.
    for lines in [1_000, 10_000] {
        let (out, code) = run(&long(lines));
        let out: Vec<_> = out.split_whitespace().collect();
        assert_eq!(out, [(lines * 11).to_string().as_str(), "end"]);
        assert_eq!(code, Some(0));
    }
    let (out, _) = run(r"printf '%s|' 'a\b' 'a\\b' C:\\x 'é'");
    assert_eq!(out, r"a\b|a\\b|C:\x|é|");
    // Without a space, Windows arguments are not quoted.
    assert_eq!(run("true\nfalse").1, Some(1));
    let (out, code) = run("echo \"$#|${__line-unset}|$?\"; exit 3");
    assert_eq!((out.as_str(), code), ("0|unset|0\n", Some(3)));
}

#[cfg(windows)]
#[test]
fn a_script_file_is_gone_when_its_command_ends() {
    let engine = engine();
    let dir = tempdir().unwrap();
    let shell = LocalShell::default();
    let own = "tr '\\0' '\\n' </proc/$$/cmdline | tail -1";
    let gone = |printed: &str| {
        let path = Path::new(printed.trim());
        assert!(
            path.extension().is_some_and(|kind| kind == "sh"),
            "{printed}"
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while path.exists() {
            assert!(Instant::now() < deadline, "{printed} was left behind");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let ran = process::run(&bash(own), dir.path(), Duration::from_secs(30), 1024).unwrap();
    gone(&ran.stdout);

    let output = dir.path().join("script.output");
    let (sender, ended) = mpsc::channel();
    let task = Background {
        socket: None,
        on_line: None,
        job: "script".into(),
        output: output.clone(),
        ended: told(sender),
    };
    let line = command(own, dir.path(), Duration::from_secs(30));
    shell.background(&line, owner(&engine), task).unwrap();
    ended.recv_timeout(Duration::from_secs(30)).unwrap();
    gone(&fs::read_to_string(&output).unwrap());

    let line = command(&format!("{own}; sleep 1"), dir.path(), Duration::ZERO);
    let (session, _) = shell.open(&line, &owner(&engine)).unwrap();
    let wait = Duration::from_secs(30);
    let read = shell.poll(&owner(&engine), &session.unwrap(), "", wait);
    gone(&read.unwrap().output);
}

#[test]
fn a_command_that_runs_too_long_is_stopped() {
    let dir = tempdir().unwrap();
    let started = Instant::now();
    let ran = process::run(
        &bash("echo first; sleep 30; echo never"),
        dir.path(),
        Duration::from_secs(3),
        1024,
    )
    .unwrap();
    assert!(ran.timed_out);
    assert_eq!(ran.code, None);
    assert_eq!(ran.stdout, "first\n");
    assert!(started.elapsed() < Duration::from_secs(20));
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
            &command("sleep 1; echo done", dir.path(), Duration::from_secs(60)),
            owner(&engine),
            Background {
                socket: None,
                on_line: None,
                job: "task1".into(),
                output: output.clone(),
                ended: told(sender),
            },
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
    let news = notice(&engine, "task1").unwrap();
    assert_eq!(news, ("completed · the command".into(), true));
    let finished = engine.job("task1").unwrap().unwrap();
    assert_eq!(finished.state, JobState::Succeeded);
    assert_eq!(finished.end.unwrap().result["exit_code"], 0);
}

#[test]
fn websocket_monitors_emit_frames_and_close_without_running_a_command() {
    use tungstenite::Message;
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("ws://{}/events", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut socket = tungstenite::accept(stream).unwrap();
        socket.send(Message::Text("ready".into())).unwrap();
        socket.send(Message::Binary(vec![1, 2].into())).unwrap();
        socket.close(None).unwrap();
    });
    let engine = engine();
    let dir = tempdir().unwrap();
    let (tx, rx) = mpsc::channel();
    let (finished, done) = mpsc::channel();
    let timeout = Duration::from_secs(8);
    LocalShell::default()
        .background(
            &command("exit 1", dir.path(), timeout),
            owner(&engine),
            Background {
                job: "socket".into(),
                output: dir.path().join("socket.output"),
                socket: Some(syzygy_local_tools::shell::WebSocket {
                    url,
                    protocols: vec![],
                }),
                on_line: Some(Box::new(move |line| tx.send(line).unwrap())),
                ended: told(finished),
            },
        )
        .unwrap();
    assert_eq!(rx.recv_timeout(timeout).unwrap(), "ready");
    assert_eq!(rx.recv_timeout(timeout).unwrap(), "[binary frame: 2 bytes]");
    assert_eq!(done.recv_timeout(timeout).unwrap().code, Some(0));
    server.join().unwrap();
}

#[test]
fn a_monitor_emits_lines_before_exit_and_only_its_owner_can_stop_it() {
    let engine = engine();
    let dir = tempdir().unwrap();
    let shell = LocalShell::default();
    let (events, lines) = mpsc::channel();
    let (sender, ended) = mpsc::channel();
    shell
        .background(
            &command(
                "printf 'ready\\nsecond\\n'; echo diagnostic >&2; sleep 30",
                dir.path(),
                Duration::from_secs(45),
            ),
            owner(&engine),
            Background {
                socket: None,
                job: "watch1".into(),
                output: dir.path().join("watch1.output"),
                on_line: Some(Box::new(move |line| events.send(line).unwrap())),
                ended: told(sender),
            },
        )
        .unwrap();
    let wait = Duration::from_secs(10);
    assert_eq!(lines.recv_timeout(wait).unwrap(), "ready");
    assert_eq!(lines.recv_timeout(wait).unwrap(), "second");
    let mut stranger = owner(&engine);
    stranger.conversation = "other".into();
    assert!(!shell.stop_background(&stranger, "watch1"));
    assert!(shell.stop_background(&owner(&engine), "watch1"));
    let result = ended.recv_timeout(wait).unwrap();
    assert!(result.stopped && !result.timed_out);
    let news = notice(&engine, "watch1").unwrap();
    assert_eq!(news, ("stopped · the command".into(), false));
    assert!(lines.try_recv().is_err());
    assert!(!shell.stop_background(&owner(&engine), "watch1"));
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
        .open(
            &command("echo hi", dir.path(), Duration::from_secs(30)),
            &owner(&engine),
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
fn an_unpolled_completed_session_keeps_one_final_read_for_its_owner() {
    let engine = engine();
    let dir = tempdir().unwrap();
    let processes = LocalShell::default();
    let chat = owner(&engine);
    let (session, first) = processes
        .open(
            &command("sleep 0.2; echo done", dir.path(), Duration::ZERO),
            &chat,
        )
        .unwrap();
    let session = session.unwrap();
    assert!(first.running);
    let deadline = Instant::now() + Duration::from_secs(10);
    while engine.jobs(Some("chat")).unwrap()[0].state == JobState::Running {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    let stranger = Owner {
        conversation: "other".into(),
        ..owner(&engine)
    };
    assert!(
        processes
            .poll(&stranger, &session, "", Duration::ZERO)
            .is_err()
    );
    let final_read = processes.poll(&chat, &session, "", Duration::ZERO).unwrap();
    assert!(!final_read.running);
    assert_eq!(final_read.code, Some(0));
    assert_eq!(final_read.output, "done\n");
    assert!(processes.poll(&chat, &session, "", Duration::ZERO).is_err());
}

#[test]
fn a_session_runs_past_its_call_and_takes_input() {
    let engine = engine();
    let dir = tempdir().unwrap();
    let processes = LocalShell::default();
    let (session, first) = processes
        .open(
            &command(
                "echo ready; read name; echo hello $name",
                dir.path(),
                Duration::from_millis(500),
            ),
            &owner(&engine),
        )
        .unwrap();
    let session = session.expect("the command waits for input");
    assert!(first.running);
    // A busy machine can take longer than the first wait to start bash.
    let mut output = first.output;
    let deadline = Instant::now() + Duration::from_secs(30);
    while output.is_empty() && Instant::now() < deadline {
        let wait = Duration::from_millis(100);
        let more = processes.poll(&owner(&engine), &session, "", wait).unwrap();
        output.push_str(&more.output);
    }
    assert_eq!(output, "ready\n");
    let jobs = engine.jobs(Some("chat")).unwrap();
    assert_eq!(
        (jobs[0].job.kind.as_str(), jobs[0].state),
        (SESSION, JobState::Running)
    );

    // Another conversation can't reach it.
    let stranger = Owner {
        conversation: "other".into(),
        ..owner(&engine)
    };
    assert_eq!(
        processes
            .poll(&stranger, &session, "", Duration::ZERO)
            .unwrap_err(),
        format!("Unknown process id {session}")
    );

    let second = processes
        .poll(
            &owner(&engine),
            &session,
            "syzygy\n",
            Duration::from_secs(30),
        )
        .unwrap();
    assert_eq!(
        (second.output.as_str(), second.code, second.running),
        ("hello syzygy\n", Some(0), false)
    );
    assert_eq!(
        processes
            .poll(&owner(&engine), &session, "", Duration::ZERO)
            .unwrap_err(),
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
            &command(
                "echo started; sleep 30",
                dir.path(),
                Duration::from_millis(500),
            ),
            owner(&engine),
            Background {
                socket: None,
                on_line: None,
                job: "slow".into(),
                output: dir.path().join("slow.output"),
                ended: told(sender),
            },
        )
        .unwrap();
    let end = ended.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_eq!((end.code, end.timed_out, end.stopped), (None, true, false));
    let news = notice(&engine, "slow").unwrap();
    assert_eq!(news, ("timed out · the command".into(), true));
    assert_eq!(engine.job("slow").unwrap().unwrap().state, JobState::Failed);
}

#[test]
fn stopping_a_command_stops_what_it_detached() {
    let engine = engine();
    let dir = tempdir().unwrap();
    let shell = LocalShell::default();
    // The inner shells exit, so the loop has no living parent to be found by.
    let line = "( (while :; do echo x >>beats; sleep 0.1; done) & ); sleep 60";
    let beats = || fs::metadata(dir.path().join("beats")).map_or(0, |file| file.len());
    let (sender, ended) = mpsc::channel();
    shell
        .background(
            &command(line, dir.path(), Duration::from_secs(60)),
            owner(&engine),
            Background {
                socket: None,
                on_line: None,
                job: "detached".into(),
                output: dir.path().join("detached.output"),
                ended: told(sender),
            },
        )
        .unwrap();
    let wait = Duration::from_secs(30);
    let started = Instant::now();
    while beats() == 0 {
        assert!(started.elapsed() < wait, "the loop never started");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(shell.stop_background(&owner(&engine), "detached"));
    assert!(ended.recv_timeout(wait).unwrap().stopped);
    let stopped = beats();
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(beats(), stopped, "the loop outlived its command");
}

#[test]
fn closing_the_host_records_its_commands_and_wakes_nothing() {
    let engine = engine();
    let dir = tempdir().unwrap();
    let shell = LocalShell::default();
    let long = |line| command(line, dir.path(), Duration::from_secs(60));
    let (sender, _ended) = mpsc::channel();
    shell
        .background(
            &long("sleep 30"),
            owner(&engine),
            Background {
                socket: None,
                on_line: None,
                job: "open".into(),
                output: dir.path().join("open.output"),
                ended: told(sender),
            },
        )
        .unwrap();
    shell.shutdown();
    // The record is there when shutdown returns, as the process exits next.
    assert_eq!(engine.job("open").unwrap().unwrap().state, JobState::Failed);
    let news = notice(&engine, "open").unwrap();
    assert_eq!(news, ("stopped · the command".into(), false));
}

#[test]
fn a_session_wakes_its_conversation_only_for_an_end_nobody_read() {
    let engine = engine();
    let dir = tempdir().unwrap();
    let processes = LocalShell::default();
    let chat = owner(&engine);
    let open = |line: &str| {
        let command = command(line, dir.path(), Duration::ZERO);
        let (session, first) = processes.open(&command, &chat).unwrap();
        assert!(first.running);
        let session = session.unwrap();
        let job = process::session_job_id("chat", &session);
        (session, job)
    };
    // Waiting for the end, or stopping it, leaves nothing to tell.
    let (session, job) = open("sleep 0.5; echo read");
    let read = processes
        .poll(&chat, &session, "", Duration::from_secs(30))
        .unwrap();
    assert_eq!((read.code, read.output.as_str()), (Some(0), "read\n"));
    assert_eq!(notice(&engine, &job), None);

    let (session, job) = open("sleep 0.5; echo unread; exit 3");
    let (summary, wakes) = loop {
        if let Some(news) = notice(&engine, &job) {
            break news;
        }
    };
    assert!(summary.starts_with("failed · ") && wakes, "{summary}");
    // The output is still there for the model that is woken.
    let end = processes.poll(&chat, &session, "", Duration::ZERO).unwrap();
    assert_eq!((end.code, end.output.as_str()), (Some(3), "unread\n"));

    let (_, job) = open("sleep 30");
    processes.shutdown();
    assert!(!notice(&engine, &job).is_some_and(|(_, wakes)| wakes));
}

#[test]
fn cancelling_a_running_command_does_not_close_the_shared_shell() {
    use runtime::contracts::model::Cancellation;
    use syzygy_local_tools::shell::CommandRunner;
    let dir = tempdir().unwrap();
    let shell = LocalShell::default();
    let lifetime = Arc::new(());
    let scoped = shell.scoped(Some(Cancellation::new(&lifetime)));
    let cmd = command(
        "echo running > started; sleep 30",
        dir.path(),
        Duration::from_secs(35),
    );
    let worker = std::thread::spawn(move || scoped.run(&cmd));
    let started = Instant::now();
    while !dir.path().join("started").exists() {
        assert!(started.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(lifetime);
    assert!(worker.join().unwrap().unwrap_err().contains("cancelled"));
    assert!(started.elapsed() < Duration::from_secs(15));
    let next = command("echo after", dir.path(), Duration::from_secs(10));
    assert_eq!(shell.run(&next).unwrap().stdout.trim(), "after");
    shell.shutdown();
    assert!(shell.run(&next).is_err());
}
