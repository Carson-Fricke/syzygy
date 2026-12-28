//! Files beside the log: a host stores a file and sends it, a tool's image
//! is stored instead of kept inline, a model request reads both through the
//! engine's store, and a file goes once no entry refers to it.

mod support;

use std::sync::Arc;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use support::{PIXEL, fixture};
use syzygy_runtime_contracts::model::{FileRef, ModelItem, Part, Uploaded};
use syzygy_runtime_engine::{Ended, Error, FILE_KEY};
use syzygy_runtime_storage::{
    FileStore, Log, LogError, MemoryFiles, MemoryLog, NewEntry, Upload, Write, file_hash,
};

fn memory() -> Arc<dyn Log> {
    Arc::new(MemoryLog::default())
}

const PDF: &[u8] = b"%PDF-1.7 the quarterly report";

fn stored(name: Option<&str>, media_type: &str, bytes: &[u8]) -> FileRef {
    FileRef {
        sha256: file_hash(bytes),
        media_type: media_type.into(),
        size: bytes.len() as u64,
        name: name.map(str::to_owned),
    }
}

#[test]
fn files_reach_the_model_by_reference_and_tool_images_are_stored() {
    let files = Arc::new(MemoryFiles::default());
    let mut f = fixture(memory());
    f.engine = f.engine.clone().with_files(files.clone());
    f.chat("chat");

    let report = f
        .engine
        .store_file(PDF, "application/pdf", Some("report.pdf"))
        .unwrap();
    assert_eq!(report, stored(Some("report.pdf"), "application/pdf", PDF));
    assert_eq!(
        f.engine
            .store_file(PDF, "application/pdf", Some("report.pdf"))
            .unwrap(),
        report,
        "the same bytes are the same file"
    );
    assert_eq!(f.engine.file(&report.sha256).unwrap().as_deref(), Some(PDF));
    assert!(matches!(
        f.engine.store_file(PDF, "pdf", None),
        Err(Error::Invalid(_))
    ));

    f.script.reply("r1", "Looking.", &[("c1", "inspect", "{}")]);
    f.script.reply("r2", "Done.", &[]);
    f.engine
        .send_parts(
            "chat",
            "input-1",
            "Read the report.",
            vec![Part::File(report.clone())],
            Value::Null,
        )
        .unwrap();
    let outcome = f.turn("chat");
    assert_eq!((outcome.ended, outcome.calls), (Ended::Idle, 1));

    // The log keeps references, never the bytes.
    assert_eq!(
        f.result("chat", "input-1")["parts"],
        json!([{"type": "file", "sha256": report.sha256, "media_type": "application/pdf",
            "size": PDF.len(), "name": "report.pdf"}])
    );
    let pixel = STANDARD.decode(PIXEL).unwrap();
    let image = stored(None, "image/png", &pixel);
    assert_eq!(
        f.result("chat", "result:c1")["parts"],
        json!([
            {"type": "file", "sha256": image.sha256, "media_type": "image/png", "size": pixel.len()},
            {"type": "json", "value": {"width": 1, "height": 1}},
        ])
    );
    assert_eq!(f.engine.file(&image.sha256).unwrap(), Some(pixel.clone()));

    // The model reads the input's text, then its file; the result's image
    // is a file too.
    let requests = f.script.requests();
    let ModelItem::User(input) = &requests[0][0] else {
        panic!("the input is user input: {:?}", requests[0]);
    };
    assert!(matches!(&input[..], [Part::Text { text }, Part::File(file)]
        if text.contains("Read the report.") && file == &report));
    let ModelItem::Assistant { results, .. } = &requests[1][1] else {
        panic!("the call's result follows the reply: {:?}", requests[1]);
    };
    assert!(matches!(&results[0].output.parts[1], Part::File(file) if file == &image));

    // Each request reads the files through the engine's store, and the
    // uploads a provider records last until they expire.
    let options = f.script.options();
    let files_of = options[0].files.as_ref().expect("requests carry files");
    assert_eq!(files_of.read(&report).unwrap(), PDF);
    assert!(files_of.uploaded("account", &report, 0).is_none());
    files_of.record_upload(
        "account",
        &report,
        &Uploaded {
            id: "file_1".into(),
            expires: Some(1_000),
        },
    );
    assert_eq!(
        files_of.uploaded("account", &report, 999).as_deref(),
        Some("file_1")
    );
    assert_eq!(files_of.uploaded("account", &report, 1_000), None);
    assert_eq!(files_of.uploaded("other", &report, 0), None);
}

#[test]
fn removing_a_conversation_forgets_the_files_nothing_else_refers_to() {
    let files = Arc::new(MemoryFiles::default());
    let mut f = fixture(memory());
    f.engine = f.engine.clone().with_files(files.clone());
    f.chat("first");
    f.chat("second");
    let report = f.engine.store_file(PDF, "application/pdf", None).unwrap();
    let notes = f
        .engine
        .store_file(b"notes", "text/plain", Some("notes.txt"))
        .unwrap();
    let part = |file: &FileRef| vec![Part::File(file.clone())];
    f.engine
        .send_parts(
            "first",
            "a",
            "Both.",
            [part(&report), part(&notes)].concat(),
            Value::Null,
        )
        .unwrap();
    f.engine
        .send_parts("second", "b", "One.", part(&report), Value::Null)
        .unwrap();

    f.engine.delete("first").unwrap();
    assert!(f.engine.file(&notes.sha256).unwrap().is_none());
    assert!(
        f.engine.file(&report.sha256).unwrap().is_some(),
        "the second chat still refers to the report"
    );
    f.engine.delete("second").unwrap();
    assert!(files.get("tests", &report.sha256).unwrap().is_none());
}

#[test]
fn any_entry_that_carries_a_files_key_keeps_it() {
    let files = Arc::new(MemoryFiles::default());
    let log = memory();
    let mut f = fixture(log.clone());
    f.engine = f.engine.clone().with_files(files);
    f.chat("first");
    f.chat("second");
    let sent = f.engine.store_file(PDF, "application/pdf", None).unwrap();
    let held = f.engine.store_file(b"held", "text/plain", None).unwrap();
    let stray = f.engine.store_file(b"stray", "text/plain", None).unwrap();
    f.engine
        .send_parts(
            "first",
            "a",
            "Read it.",
            vec![Part::File(sent.clone())],
            Value::Null,
        )
        .unwrap();
    // A host's records in another chat hold the same file and one of its own.
    let key = |file: &FileRef| format!("{FILE_KEY}{}", file.sha256);
    let records = [
        NewEntry::new("upload-1", "host.upload", json!({})).with(key(&sent), "1"),
        NewEntry::new("upload-2", "host.upload", json!({})).with(key(&held), "1"),
    ];
    let write = Write {
        conversation: "second",
        after: None,
        entries: &records,
    };
    log.append("tests", &[write]).unwrap();

    f.engine
        .forget_files([&sent, &held, &stray].map(|file| file.sha256.as_str()))
        .unwrap();
    assert!(f.engine.file(&stray.sha256).unwrap().is_none());
    assert!(f.engine.file(&held.sha256).unwrap().is_some());
    f.engine.delete("first").unwrap();
    assert!(
        f.engine.file(&sent.sha256).unwrap().is_some(),
        "the second chat's record still holds it"
    );
    f.engine.delete("second").unwrap();
    assert!(f.engine.file(&sent.sha256).unwrap().is_none());
    assert!(f.engine.file(&held.sha256).unwrap().is_none());
}

#[test]
fn without_a_file_store_tool_images_stay_inline() {
    let f = fixture(memory());
    f.chat("chat");
    assert!(matches!(
        f.engine.store_file(PDF, "application/pdf", None),
        Err(Error::Invalid(_))
    ));
    f.script.reply("r1", "Looking.", &[("c1", "inspect", "{}")]);
    f.script.reply("r2", "Done.", &[]);
    f.engine
        .send("chat", "input-1", "Look", Value::Null)
        .unwrap();
    f.turn("chat");
    assert_eq!(
        f.result("chat", "result:c1")["parts"][0],
        json!({"type": "image", "media_type": "image/png", "data": PIXEL})
    );
    assert!(f.script.options()[0].files.is_none());
}

#[test]
fn oversized_tool_text_keeps_the_original_and_bounds_the_receipt() {
    let mut f = fixture(memory());
    f.engine = f
        .engine
        .clone()
        .with_files(Arc::new(MemoryFiles::default()));
    f.chat("chat");
    let text = "前🌲".repeat(7000);
    let args = json!({"text":text}).to_string();
    f.script.reply("r1", "Inspect.", &[("c1", "echo", &args)]);
    f.script.reply("r2", "Done.", &[]);
    f.engine.send("chat", "a", "Inspect.", Value::Null).unwrap();
    assert_eq!(f.turn("chat").ended, Ended::Idle);
    let result = f.result("chat", "result:c1");
    let key = result["artifacts"][0]["sha256"].as_str().unwrap();
    assert_eq!(key, file_hash(text.as_bytes()));
    assert_eq!(f.engine.file(key).unwrap().unwrap(), text.as_bytes());
    let preview = result["text"].as_str().unwrap();
    assert!(preview.len() < 8500 && preview.contains(key));
    assert!(preview.starts_with("前🌲") && preview.ends_with("前🌲"));
    f.engine.delete("chat").unwrap();
    assert!(f.engine.file(key).unwrap().is_none());
}

#[test]
#[ignore = "scripted request history performance probe"]
fn perf_probe_audit() {
    use syzygy_runtime_engine::Window;
    let mut f = fixture(memory());
    f.engine = f
        .engine
        .clone()
        .with_files(Arc::new(MemoryFiles::default()));
    f.chat("chat");
    for i in 0..16 {
        *f.script.wire_audit.lock().unwrap() =
            Some(json!({"history":"a".repeat(256*1024),"call":i}));
        f.engine
            .send("chat", &format!("m{i}"), "hello", Value::Null)
            .unwrap();
        f.script.reply(&format!("r{i}"), "done", &[]);
        f.turn("chat");
    }
    let mut elapsed = vec![];
    for _ in 0..11 {
        let now = std::time::Instant::now();
        let events = f.engine.events("chat", Window::default()).unwrap();
        elapsed.push(now.elapsed());
        assert!(events.len() >= 16);
    }
    elapsed.sort();
    let bytes = f
        .engine
        .entries("chat", Window::default())
        .unwrap()
        .iter()
        .map(|e| e.body.to_string().len())
        .sum::<usize>();
    println!(
        "PERF 16 x 256KiB audits event replay median {:?}, {bytes} bytes in event bodies",
        elapsed[5]
    );
}

#[test]
fn wire_audits_are_lazy_readable_and_collected() {
    let mut f = fixture(memory());
    f.engine = f
        .engine
        .clone()
        .with_files(Arc::new(MemoryFiles::default()));
    f.chat("chat");
    for size in [4, 8192] {
        let audit = json!({"history":"a".repeat(size)});
        *f.script.wire_audit.lock().unwrap() = Some(audit.clone());
        f.engine
            .send("chat", &format!("m{size}"), "hello", Value::Null)
            .unwrap();
        f.script.reply(&format!("r{size}"), "done", &[]);
        f.turn("chat");
        let body = f.newest("chat", syzygy_runtime_engine::kinds::MODEL);
        assert_eq!(body.get("request").is_some(), size == 4);
        assert_eq!(
            f.engine
                .request_audit("chat", body["invocation"].as_str().unwrap())
                .unwrap(),
            Some(audit)
        );
    }
    let hash = file_hash(&serde_json::to_vec(&json!({"history":"a".repeat(8192)})).unwrap());
    assert!(f.engine.file(&hash).unwrap().is_some());
    f.engine.delete("chat").unwrap();
    assert!(f.engine.file(&hash).unwrap().is_none());
}

/// Files that can be stored and read but not removed.
struct Stuck(MemoryFiles);

impl FileStore for Stuck {
    fn put(&self, workspace: &str, sha256: &str, bytes: &[u8]) -> Result<(), LogError> {
        self.0.put(workspace, sha256, bytes)
    }
    fn get(&self, workspace: &str, sha256: &str) -> Result<Option<Vec<u8>>, LogError> {
        self.0.get(workspace, sha256)
    }
    fn record_upload(
        &self,
        workspace: &str,
        sha256: &str,
        account: &str,
        upload: &Upload,
    ) -> Result<(), LogError> {
        self.0.record_upload(workspace, sha256, account, upload)
    }
    fn upload(
        &self,
        workspace: &str,
        sha256: &str,
        account: &str,
    ) -> Result<Option<Upload>, LogError> {
        self.0.upload(workspace, sha256, account)
    }
    fn remove(&self, _: &str, _: &[&str]) -> Result<(), LogError> {
        Err(LogError::Invalid("the files cannot be removed".into()))
    }
}

#[test]
fn a_superseded_request_continues_when_its_audit_cannot_be_removed() {
    let log = Arc::new(support::InterruptedLog::default());
    let mut f = fixture(log.clone());
    f.engine = f
        .engine
        .clone()
        .with_files(Arc::new(Stuck(MemoryFiles::default())));
    f.chat("chat");
    *f.script.wire_audit.lock().unwrap() = Some(json!({"history":"a".repeat(8192)}));
    f.engine.send("chat", "one", "first", Value::Null).unwrap();
    // Another message lands between the request's snapshot and its claim.
    let engine = f.engine.clone();
    log.before_append(syzygy_runtime_engine::kinds::MODEL, None, move || {
        engine.send("chat", "two", "second", Value::Null).unwrap();
    });
    f.script.reply("reply", "done", &[]);
    f.turn("chat");
    let requests = f.script.requests();
    assert_eq!(requests.len(), 1);
    assert!(format!("{requests:?}").contains("second"));
}
