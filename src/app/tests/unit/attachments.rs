use super::*;
use attachments::Source;
use std::io::Cursor;

fn picture(colour: u8) -> Image {
    let mut bytes = Cursor::new(Vec::new());
    image::RgbImage::from_pixel(3, 2, image::Rgb([colour, 0, 0]))
        .write_to(&mut bytes, image::ImageFormat::Png)
        .unwrap();
    Image::from_bytes(ImageFormat::Png, bytes.into_inner())
}

const PASTE: &str = if cfg!(target_os = "macos") {
    "cmd-v"
} else {
    "ctrl-v"
};

#[gpui::test]
fn image_paste_uses_selection_and_sends_the_actual_file_while_busy(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let (view, cx) = busy_chat(cx, dir.path());
    cx.write_to_clipboard(ClipboardItem::new_string("See 🌒 here!".into()));
    cx.simulate_keystrokes(PASTE);
    cx.simulate_keystrokes("left shift-left shift-left shift-left shift-left");
    let image = picture(90);
    cx.write_to_clipboard(ClipboardItem::new_image(&image));
    cx.simulate_keystrokes(PASTE);
    cx.run_until_parked();
    let preview = cx.debug_bounds("attached-image-1-0").unwrap();
    assert!(preview.bottom() <= cx.debug_bounds("composer-1").unwrap().top());
    cx.update(|_, cx| {
        let d = view.read(cx);
        let tab = &d.tabs[&d.focused];
        assert_eq!(tab.input.read(cx).value().as_ref(), "See 🌒 [Image 1]!");
        assert!(tab.images_ready());
        assert!(
            d.store
                .events("chat", 0)
                .unwrap()
                .iter()
                .all(|e| !matches!(e.fact, runtime::engine::read::Fact::Input(_)))
        );
    });
    cx.simulate_keystrokes("enter enter");
    cx.run_until_parked();
    cx.update(|_, cx| {
        let d = view.read(cx);
        let tab = &d.tabs[&d.focused];
        assert!(tab.input.read(cx).value().is_empty());
        assert!(tab.images.is_empty());
        assert_eq!(
            d.chats[0].transcript.turns[0].prompt,
            "See 🌒 [Attached image 1]!"
        );
        let parts = d
            .store
            .events("chat", 0)
            .unwrap()
            .into_iter()
            .find_map(|e| match e.fact {
                runtime::engine::read::Fact::Input(input) => Some(input.parts()),
                _ => None,
            })
            .unwrap();
        let [runtime::contracts::model::Part::File(file)] = &parts[..] else {
            panic!("missing image")
        };
        assert_eq!(file.media_type, "image/png");
        assert_eq!(
            d.store.engine().file(&file.sha256).unwrap().unwrap(),
            image.bytes
        );
    });
}

#[gpui::test]
fn taking_back_a_queued_image_restores_the_attachment(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let (view, cx) = busy_chat(cx, dir.path());
    let image = picture(42);
    cx.write_to_clipboard(ClipboardItem::new_image(&image));
    cx.simulate_keystrokes(PASTE);
    cx.run_until_parked();
    let send = cx.debug_bounds("send-button-1").unwrap().center();
    cx.simulate_click(send, Modifiers::default());
    cx.simulate_keystrokes("tab");
    cx.simulate_click(send, Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |d, _| {
        assert_eq!(&*d.chats[0].queued[0].prompt.images[0].bytes, image.bytes);
        assert!(d.tabs[&d.focused].images.is_empty());
    });
    let row = cx.debug_bounds("queued-0-0").unwrap();
    cx.simulate_click(
        point(row.right() - px(11.), row.center().y),
        Modifiers::default(),
    );
    cx.run_until_parked();
    view.read_with(cx, |d, cx| {
        assert!(d.chats[0].queued.is_empty());
        let tab = &d.tabs[&d.focused];
        assert_eq!(tab.input.read(cx).value().as_ref(), "[Image 1]");
        assert_eq!(&*tab.prompt(cx).unwrap().images[0].bytes, image.bytes);
    });
}

#[gpui::test]
fn image_files_survive_failed_sends_and_follow_marker_edits(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let store = support::chats_with(&home);
    let options = ChatOptions {
        workspace: dir.path().to_owned(),
        ..Default::default()
    };
    let start = Startup::load(home, options, None, store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    let path = dir.path().join("test.png");
    std::fs::write(&path, picture(0).bytes).unwrap();
    let other = picture(123);
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            let id = d.focused;
            d.focus_input(w, cx);
            d.attach_images(
                id,
                vec![Source::File(path), Source::Encoded(other.bytes.clone())],
                w,
                cx,
            );
            assert!(d.tabs[&id].prompt(cx).is_none());
        })
    });
    cx.run_until_parked();
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            let id = d.focused;
            assert_eq!(d.tabs[&id].prompt(cx).unwrap().images.len(), 2);
            d.remove_image(id, "[Image 1]", w, cx);
            let prompt = d.tabs[&id].prompt(cx).unwrap();
            assert_eq!(prompt.text.trim(), "[Attached image 1]");
            assert_eq!(prompt.images.len(), 1);
            assert_eq!(&*prompt.images[0].bytes, other.bytes);
            d.chats[d.active].submitted =
                Some(d.take_submission(Destination::Chat(d.active), prompt.id, prompt.text, w, cx));
            assert!(d.tabs[&id].images.is_empty());
            d.receive(d.active, Update::Finished(Err("offline".into())), w, cx);
            assert_eq!(d.tabs[&id].input.read(cx).value().trim(), "[Image 2]");
            assert_eq!(
                &*d.tabs[&id].prompt(cx).unwrap().images[0].bytes,
                other.bytes
            );
        })
    });
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-a backspace"
    } else {
        "ctrl-a backspace"
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        let d = view.read(cx);
        assert!(d.tabs[&d.focused].images.is_empty());
    });
}

#[gpui::test]
fn typed_markers_are_literal_and_bad_images_block_send(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let (view, cx) = busy_chat(cx, dir.path());
    let path = dir.path().join("private.png");
    std::fs::write(&path, picture(42).bytes).unwrap();
    let literal = format!("[Image 1] {} ", path.display());
    cx.write_to_clipboard(ClipboardItem::new_string(literal.clone()));
    cx.simulate_keystrokes(PASTE);
    cx.write_to_clipboard(ClipboardItem::new_image(&Image::from_bytes(
        ImageFormat::Png,
        vec![0, 1, 2],
    )));
    cx.simulate_keystrokes(PASTE);
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            let id = d.focused;
            let tab = &d.tabs[&id];
            assert_eq!(tab.images.len(), 1);
            assert!(matches!(tab.images[0].preview, Some(Err(_))));
            assert!(tab.prompt(cx).is_none());
            assert!(tab.send_menu.is_none());
            assert!(d.chats[0].transcript.turns.is_empty());
            d.remove_image(id, "[Image 2]", w, cx);
            let prompt = d.tabs[&id].prompt(cx).unwrap();
            assert_eq!(prompt.text, literal);
            assert!(prompt.images.is_empty());
        });
    });
}
