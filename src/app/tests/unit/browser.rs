use super::{
    super::workspace_tests::mount_desktop,
    preview::{Document, Preview},
    *,
};
use crate::support;
use core::prelude::v1::test;
use std::{
    fs,
    io::{Read, Write},
    net::TcpStream,
    thread,
    time::Instant,
};
use tempfile::tempdir;
use url::Url;

thread_local! {
    /// How often the app asked Windows for the keyboard.
    pub(super) static TAKEN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn request(url: &str, host: Option<&str>) -> String {
    let (addr, path) = url
        .strip_prefix("http://")
        .unwrap()
        .split_once('/')
        .unwrap();
    assert!(addr.starts_with("127.0.0.1:"));
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    write!(
        stream,
        "GET /{path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        host.unwrap_or(addr)
    )
    .unwrap();
    let mut out = String::new();
    stream.read_to_string(&mut out).unwrap();
    out
}

#[test]
fn preview_is_private_refreshes_loaded_assets_and_closes_with_last_tab() {
    let root = tempdir().unwrap();
    let directory = root.path().join("mock");
    fs::create_dir_all(directory.join("assets")).unwrap();
    let file = directory.join("my #demo.HTML");
    let css = directory.join("assets/style.css");
    fs::write(&file, "<link rel=stylesheet href='assets/style.css'>").unwrap();
    fs::write(&css, "body{color:red}").unwrap();
    fs::write(root.path().join("private.js"), "secret").unwrap();
    fs::write(directory.join(".secret.js"), "secret").unwrap();
    fs::write(directory.join("note.txt"), "secret").unwrap();
    let (tx, rx) = async_channel::unbounded();
    let preview = Preview::start(Document::File(file.clone()), tx).unwrap();
    let entry = preview.entry.clone();
    assert!(entry.ends_with("my%20%23demo.HTML"));
    let page = request(&entry, None);
    assert!(
        page.contains("text/html")
            && page.contains("sandbox allow-scripts")
            && page.contains("assets/style.css"),
        "{page}"
    );
    let source = preview.toggle(&entry).unwrap();
    assert_eq!(preview.toggle(&source).unwrap(), entry);
    assert!(request(&source, None).contains("text/plain"));
    let asset = format!("{}assets/style.css?v=2", preview.base);
    assert!(request(&asset, None).ends_with("body{color:red}"));
    for name in [
        "../private.js",
        "%2e%2e%2fprivate.js",
        r"..%5cprivate.js",
        "note.txt",
        ".secret.js",
        "C:/private.js",
        "assets/style.css:other",
    ] {
        assert!(
            request(&format!("{}{name}", preview.base), None).contains("404 Not Found"),
            "{name}"
        );
    }
    assert!(request(&entry, Some("other.example")).contains("404 Not Found"));
    assert!(
        request(
            &entry.replace(&preview.base, &format!("{}wrong/", preview.base)),
            None
        )
        .contains("404 Not Found")
    );
    let port = Url::parse(&entry).unwrap().port().unwrap();
    assert!(
        request(&format!("http://127.0.0.1:{port}/my%20%23demo.HTML"), None)
            .contains("404 Not Found")
    );
    for (path, text) in [(css, "body{color:blue}"), (file, "<h1>Edited</h1>")] {
        fs::write(path, text).unwrap();
        let start = Instant::now();
        loop {
            if let Ok(Incoming::Refresh(origin)) = rx.try_recv() {
                assert_eq!(origin, preview.base);
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(25));
        }
    }
    let second = preview.clone();
    drop(preview);
    assert!(request(&entry, None).ends_with("<h1>Edited</h1>"));
    drop(second);
    let start = Instant::now();
    while !rx.is_closed() {
        assert!(start.elapsed() < Duration::from_secs(5));
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
#[ignore = "requires the local Windows CEF host and a desktop session"]
fn preview_in_cef_loads_external_assets_and_responds_to_clicks() {
    let root = tempdir().unwrap();
    let file = root.path().join("prototype.html");
    fs::write(&file, r#"<link rel="stylesheet" href="style.css"><button>Test</button><script src="actions.js"></script>"#).unwrap();
    fs::write(
        root.path().join("style.css"),
        "body{height:4000px;background:lime}",
    )
    .unwrap();
    fs::write(root.path().join("actions.js"), "document.querySelector('button').onclick = function(){this.innerText=42}; console.log('hello')").unwrap();
    let (tx, _rx) = async_channel::unbounded();
    let preview = Preview::start(Document::File(file), tx).unwrap();
    let status = std::process::Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-File",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../scripts/test-browser.ps1"
            ),
            "-Base",
        ])
        .arg(
            std::env::var_os("SYZYGY_CEF_TEST_DIR")
                .expect("set SYZYGY_CEF_TEST_DIR to the folder containing syzygy-browser.exe"),
        )
        .args(["-PreviewUrl", &preview.entry])
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn inline_html_only_serves_the_supplied_document() {
    let (tx, _) = async_channel::unbounded();
    let preview = Preview::start(Document::Inline("<button>OK</button>".into()), tx).unwrap();
    assert!(request(&preview.entry, None).ends_with("<button>OK</button>"));
    assert!(request(&format!("{}other.html", preview.base), None).contains("404 Not Found"));
}

#[gpui::test]
fn clicking_the_app_takes_the_keyboard_back_from_a_page(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let store = support::chats_with(&home);
    store.create("chat", &support::binding(dir.path())).unwrap();
    let start = Startup::load(home, ChatOptions::default(), Some("chat".into()), store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.run_until_parked();
    let clicks = |cx: &mut gpui::VisualTestContext, id: &'static str| {
        let target = cx
            .debug_bounds(id)
            .unwrap_or_else(|| panic!("missing {id}"));
        let before = TAKEN.with(|taken| taken.get());
        cx.simulate_click(target.center(), Modifiers::default());
        cx.run_until_parked();
        TAKEN.with(|taken| taken.get()) - before
    };
    // Without a page there is nothing to take it from.
    assert_eq!(clicks(cx, "composer-1"), 0);

    let (send, commands) = mpsc::channel();
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            d.browser.connection = Some(Rc::new(Connection { send }));
            let html = "<input autofocus>".into();
            d.preview_html(1, html, w, cx);
        })
    });
    cx.run_until_parked();
    let _ = commands;
    assert!(cx.debug_bounds("inline-preview-1").is_some());
    assert!(clicks(cx, "composer-1") > 0);
    // The composer has the app's focus too, so typing lands in the draft.
    cx.simulate_input("still typing");
    view.read_with(cx, |d, cx| {
        assert_eq!(d.tabs[&1].input.read(cx).value().as_ref(), "still typing");
    });
    // These stop clicks from reaching the elements below them.
    assert!(clicks(cx, "header-search") > 0);
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(clicks(cx, "open-settings") > 0);
}

#[gpui::test]
fn transcript_clicks_open_the_right_page_and_reuse_the_preview_group(
    cx: &mut gpui::TestAppContext,
) {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let file = root.join("my page.html");
    fs::write(&file, "<h1>File</h1>").unwrap();
    let home = support::home(root);
    let store = support::chats_with(&home);
    let binding = support::binding(root);
    store.create("chat", &binding).unwrap();
    let script = Arc::new(support::Script::default());
    script.reply("r1", "[Open mockup](my%20page.html#area)\n\n\x60\x60\x60HTML\n<button>Preview me</button>\n\x60\x60\x60", &[]);
    let run = support::run(&binding, &script, &Arc::default(), false);
    store
        .drive("chat", run, Some(Prompt::new("first", "Make it")))
        .unwrap();
    let options = ChatOptions {
        workspace: root.to_owned(),
        ..Default::default()
    };
    let start = Startup::load(home, options, Some("chat".into()), store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    let (send, _commands) = mpsc::channel();
    cx.update(|_, cx| {
        view.update(cx, |desktop, _| {
            desktop.browser.connection = Some(Rc::new(Connection { send }));
        })
    });
    cx.run_until_parked();
    let link = cx.debug_bounds("link-1-0-0").unwrap();
    cx.simulate_click(
        point(link.left() + px(15.), link.center().y),
        Modifiers::default(),
    );
    cx.run_until_parked();
    let first = cx.update(|_, cx| {
        let d = view.read(cx);
        assert_eq!(d.layout.visible().len(), 2);
        let pane = d.tabs[&d.focused].browser.as_ref().unwrap();
        assert!(pane.url.ends_with("my%20page.html#area"), "{}", pane.url);
        pane.id
    });
    let mut uri = Url::from_file_path(&file).unwrap();
    uri.set_fragment(Some("area"));
    for target in [
        uri.to_string(),
        format!("{}#area", file.display()),
        format!("/{}#area", file.to_string_lossy().replace('\\', "/")),
    ] {
        cx.update(|w, cx| view.update(cx, |d, cx| d.open_link(1, &target, w, cx)));
        cx.run_until_parked();
        cx.update(|_, cx| {
            let d = view.read(cx);
            assert_eq!(d.tabs.len(), 2);
            assert_eq!(d.focused, first);
        });
    }
    let button = cx.debug_bounds("html-1-0-1").unwrap();
    cx.simulate_click(
        point(button.left() + px(32.), button.center().y),
        Modifiers::default(),
    );
    cx.run_until_parked();
    assert!(cx.debug_bounds("inline-preview-1").is_some());
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            assert_eq!(d.layout.visible().len(), 2);
            assert_eq!(d.tabs.len(), 3);
            let pane = d.embedded_browser(1).unwrap();
            let id = pane.id;
            assert!(request(&pane.url, None).ends_with("<button>Preview me</button>"));
            d.detach_preview(id, w, cx);
            assert_eq!(d.focused, id);
            assert!(d.embedded_browser(1).is_none());
            assert_eq!(d.layout.visible().len(), 2);
        });
    });
}
