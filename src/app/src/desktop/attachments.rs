//! The editor contains plain text. Only images explicitly added to this
//! draft can supply attachments, even if pasted text looks like a marker.
use super::{Desktop, Id, Prompt, Tab};
use crate::chats::Attachment;
use gpui::{prelude::*, *};
use std::{path::PathBuf, sync::Arc};
use uuid::Uuid;

mod decode;
#[cfg(windows)]
mod windows;

pub(super) enum Source {
    File(PathBuf),
    Encoded(Vec<u8>),
    #[cfg(windows)]
    Bitmap(Vec<u8>),
}

pub(super) struct Preview {
    file: Attachment,
    pub thumbnail: Arc<Image>,
}

pub(super) struct ImageSlot {
    number: usize,
    // A removed marker may be reused while its original decoder is running.
    pub(super) key: Uuid,
    pub preview: Option<Result<Preview, String>>,
}

impl ImageSlot {
    pub(super) fn marker(&self) -> String {
        format!("[Image {}]", self.number)
    }
}

impl Tab {
    pub(super) fn images_ready(&self) -> bool {
        self.images
            .iter()
            .all(|image| matches!(image.preview, Some(Ok(_))))
    }

    pub(super) fn prompt(&self, cx: &App) -> Option<Prompt> {
        let mut prompt = Prompt::new(
            Uuid::new_v4().to_string(),
            self.input.read(cx).value().to_string(),
        );
        for image in &self.images {
            let preview = image.preview.as_ref()?.as_ref().ok()?;
            let marker = image.marker();
            if prompt.text.contains(&marker) {
                prompt.images.push(preview.file.clone());
                // Deleting a middle image leaves draft numbers stable. Resolve
                // them to the actual attachment order only at submission.
                prompt.text = prompt.text.replace(
                    &marker,
                    &format!("[Attached image {}]", prompt.images.len()),
                );
            }
        }
        Some(prompt)
    }
}

impl Desktop {
    pub(super) fn pick_images(&mut self, id: Id, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_tab(id, cx);
        self.focus_input(window, cx);
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach images".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let selection = paths.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let Some(tab) = this.tabs.get(&id) else {
                    return;
                };
                match selection {
                    Ok(Ok(Some(paths))) => this.attach_images(
                        id,
                        paths.into_iter().map(Source::File).collect(),
                        window,
                        cx,
                    ),
                    Ok(Err(error)) => {
                        this.chats[tab.page.index].error = Some(error.to_string());
                        cx.notify();
                    }
                    _ => {}
                }
            });
        })
        .detach();
    }

    pub(super) fn paste_images(&mut self, id: Id, window: &mut Window, cx: &mut Context<Self>) {
        let item = cx.read_from_clipboard();
        #[cfg(windows)]
        let empty = item.is_none();
        let mut sources = Vec::new();
        if let Some(item) = item {
            for entry in item.into_entries() {
                if let ClipboardEntry::Image(image) = entry {
                    sources.push(Source::Encoded(image.bytes));
                }
            }
        }
        #[cfg(windows)]
        if !cfg!(test) && sources.is_empty() {
            sources = windows::clipboard(empty);
        }
        if !sources.is_empty() {
            cx.stop_propagation();
            self.attach_images(id, sources, window, cx);
        }
    }

    pub(super) fn attach_images(
        &mut self,
        id: Id,
        sources: Vec<Source>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if sources.is_empty() || self.destination(id).is_none() {
            return;
        }
        let tab = self.tabs.get_mut(&id).unwrap();
        if tab.images.len() + sources.len() > 10 {
            self.chats[tab.page.index].error = Some("Attach up to 10 images per message.".into());
            cx.notify();
            return;
        }
        // Reserve the selection immediately. Typing during decoding must
        // neither move the paste nor send a prompt with missing files.
        let text = tab.input.read(cx).value();
        let mut number = tab.images.last().map_or(0, |slot| slot.number);
        let mut markers = Vec::new();
        let mut jobs = Vec::new();
        for source in sources {
            number += 1;
            while text.contains(&format!("[Image {number}]")) {
                number += 1;
            }
            let key = Uuid::new_v4();
            jobs.push((key, source));
            let slot = ImageSlot {
                number,
                key,
                preview: None,
            };
            markers.push(slot.marker());
            tab.images.push(slot);
        }
        tab.input
            .update(cx, |input, cx| input.replace(markers.join(" "), window, cx));
        cx.notify();
        cx.spawn(async move |this, cx| {
            for (key, source) in jobs {
                let result = cx
                    .background_executor()
                    .spawn(async move { decode::preview(source).map_err(|e| e.to_string()) })
                    .await;
                if this
                    .update(cx, |this, cx| {
                        if let Some(tab) = this.tabs.get_mut(&id)
                            && let Some(slot) = tab.images.iter_mut().find(|s| s.key == key)
                        {
                            slot.preview = Some(result);
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    pub(super) fn remove_image(
        &mut self,
        id: Id,
        marker: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.tabs.get_mut(&id).unwrap();
        tab.images.retain(|image| image.marker() != marker);
        tab.input.update(cx, |input, cx| {
            let text = input.value();
            for (offset, _) in text.rmatch_indices(marker) {
                let start = text[..offset].encode_utf16().count();
                input.replace_text_in_range(Some(start..start + marker.len()), "", window, cx);
            }
            input.focus(window, cx);
        });
        cx.notify();
    }
}
