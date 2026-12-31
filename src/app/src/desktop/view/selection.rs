//! One selection per pane. Shaped text uses byte positions in the displayed
//! block. A drag across blocks uses their order in the transcript.
use super::*;
use crate::desktop::tabs::WorkKey;
use std::ops::Range;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Part {
    Prompt,
    Update(usize),
    Answer,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Block {
    turn: usize,
    part: Part,
    number: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Endpoint(Block, usize);

pub(in crate::desktop) struct Selection {
    pub(in crate::desktop) focus: FocusHandle,
    ends: Option<(Endpoint, Endpoint)>,
    local: Option<Arc<inline::Plain>>,
    pub(in crate::desktop) dragging: bool,
}

impl Selection {
    pub(in crate::desktop) fn new(cx: &App) -> Self {
        Self {
            focus: cx.focus_handle(),
            ends: None,
            local: None,
            dragging: false,
        }
    }

    fn range(&self, block: Block, len: usize) -> Option<Range<usize>> {
        let (a, b) = self.ends?;
        let (from, to) = (a.min(b), a.max(b));
        if !(from.0..=to.0).contains(&block) {
            return None;
        }
        if block.part != Part::Prompt && (from.0 != to.0 || self.local.is_none()) {
            return (from.0 != to.0).then_some(0..len);
        }
        let start = if block == from.0 { from.1 } else { 0 };
        let end = if block == to.0 { to.1 } else { len };
        (start < end && end <= len).then_some(start..end)
    }
}

impl Desktop {
    pub(in crate::desktop) fn selectable_pane(
        &self,
        pane: Div,
        id: usize,
        cx: &mut Context<Self>,
    ) -> Div {
        let selection = &self.tabs[&id].selection;
        let release =
            move |this: &mut Self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>| {
                this.tabs.get_mut(&id).unwrap().selection.dragging = false;
            };
        pane.track_focus(&selection.focus)
            .key_context("TextView")
            .on_mouse_down_out(cx.listener(move |this, _, _, cx| {
                let selection = &mut this.tabs.get_mut(&id).unwrap().selection;
                if selection.ends.take().is_some() {
                    selection.local = None;
                    selection.dragging = false;
                    cx.notify();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    let selection = &mut this.tabs.get_mut(&id).unwrap().selection;
                    if !selection.dragging && selection.ends.take().is_some() {
                        selection.local = None;
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up(MouseButton::Left, cx.listener(release))
            .on_mouse_up_out(MouseButton::Left, cx.listener(release))
            .capture_action(
                cx.listener(move |this, _: &gpui_component::input::Copy, _, cx| {
                    if let Some(text) = this.selected_text(id) {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        cx.stop_propagation();
                    }
                }),
            )
    }

    // Collect on copy so virtualized turns are included without retaining
    // a second copy of the chat. Hidden work is never copied.
    fn selected_text(&self, id: usize) -> Option<String> {
        let tab = &self.tabs[&id];
        let selection = &tab.selection;
        let (a, b) = selection.ends?;
        if a.0 == b.0 && a.0.part != Part::Prompt {
            // TextView owns selections in fallback blocks such as fenced code.
            let text = selection.local.as_ref()?;
            return text.copy(selection.range(a.0, text.text.len())?);
        }
        let view = self.chat_view(id);
        if !view.turns.contains(&a.0.turn) || !view.turns.contains(&b.0.turn) {
            return None;
        }
        let chat = view.index;
        let transcript = &self.chats[chat].transcript;
        let turns = &transcript.turns;
        let start = a.0.turn.min(b.0.turn);
        let mut chunks = Vec::new();
        for (n, turn) in turns
            .get(start..=a.0.turn.max(b.0.turn))?
            .iter()
            .enumerate()
        {
            let i = start + n;
            let prompt = Block {
                turn: i,
                part: Part::Prompt,
                number: 0,
            };
            if turn.sender.is_none()
                && let Some(range) = selection.range(prompt, turn.prompt.len())
            {
                chunks.push(turn.prompt.get(range)?.to_owned());
            }
            if prompt == a.0.max(b.0) {
                break;
            }
            let mut append = |part: Part, text: &str| {
                for (number, block) in markdown_blocks(text).into_iter().enumerate() {
                    let key = Block {
                        turn: i,
                        part,
                        number,
                    };
                    if selection.range(key, block.text.len()).is_some() {
                        chunks.push(block.text.to_string());
                    }
                }
            };
            let key = WorkKey {
                chat,
                turn: i,
                group: None,
            };
            if turn.sender.is_some() && tab.messages.contains(&(chat, i)) {
                append(Part::Update(0), &turn.prompt);
            }
            let work = transcript.turn_work(i);
            if work.visible(tab.disclosed.contains(&key)) {
                for group in work.groups() {
                    if let Some((_, text)) = group.message {
                        append(Part::Update(group.start), text);
                    }
                }
            }
            if let Some(text) = &turn.summary {
                append(Part::Answer, text);
            }
        }
        (!chunks.is_empty()).then(|| chunks.join("\n\n"))
    }
}

#[derive(Clone, Copy)]
pub(super) struct Message<'a> {
    pub pane: usize,
    pub turn: usize,
    pub part: Part,
    pub selection: &'a Selection,
    pub fade: Option<&'a crate::desktop::transcript::Arrivals>,
}

impl Message<'_> {
    fn block(self, number: usize) -> Block {
        Block {
            turn: self.turn,
            part: self.part,
            number,
        }
    }

    pub(super) fn prompt(self, bubble: Div, text: &str, cx: &mut Context<Desktop>) -> Div {
        let content = inline::literal(text, self.selection.range(self.block(0), text.len()), cx);
        let layout = content.layout().clone();
        // Keep tracking across the row when a drag crosses the edge of a
        // short bubble. The text layout clamps either side to a byte offset.
        let bubble = bubble
            .cursor_text()
            .child(div().w_full().min_w_0().whitespace_normal().child(content));
        self.block(0).listen(
            row().justify_end().child(bubble),
            self.pane,
            Some((layout, 0, None)),
            cx,
        )
    }

    pub(super) fn selected(self, n: usize, len: usize) -> Option<Range<usize>> {
        self.selection.range(self.block(n), len)
    }

    pub(super) fn listen_text(
        self,
        n: usize,
        div: Div,
        layout: TextLayout,
        start: usize,
        plain: Arc<inline::Plain>,
        cx: &mut Context<Desktop>,
    ) -> Div {
        self.block(n)
            .listen(div, self.pane, Some((layout, start, Some(plain))), cx)
    }

    pub(super) fn markdown(self, n: usize, view: TextView, cx: &mut Context<Desktop>) -> Div {
        let selected = self.selection.range(self.block(n), 1).is_some();
        let div = div()
            .when(selected, |el| el.bg(cx.theme().selection))
            .child(view);
        self.block(n).listen(div, self.pane, None, cx)
    }
}

impl Block {
    fn listen(
        self,
        div: Div,
        id: usize,
        layout: Option<(TextLayout, usize, Option<Arc<inline::Plain>>)>,
        cx: &mut Context<Desktop>,
    ) -> Div {
        let local = layout.as_ref().and_then(|(_, _, text)| text.clone());
        let endpoint = move |position| {
            Endpoint(
                self,
                layout.as_ref().map_or(0, |(l, offset, _)| {
                    offset + l.index_for_position(position).unwrap_or_else(|i| i)
                }),
            )
        };
        let start = endpoint.clone();
        div.w_full()
            .min_w_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    let state = &mut this.tabs.get_mut(&id).unwrap().selection;
                    let at = start(event.position);
                    state.ends = Some((at, at));
                    state.local = local.clone();
                    state.dragging = true;
                    if self.part == Part::Prompt || local.is_some() {
                        window.focus(&state.focus);
                    }
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                let state = &mut this.tabs.get_mut(&id).unwrap().selection;
                if state.dragging
                    && event.dragging()
                    && let Some((_, head)) = &mut state.ends
                {
                    let at = endpoint(event.position);
                    if *head != at {
                        *head = at;
                        cx.notify();
                    }
                }
            }))
    }
}
