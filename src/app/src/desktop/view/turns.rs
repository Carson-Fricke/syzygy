//! Render visible turns, work groups and reply actions for a transcript pane.
use super::*;
use crate::desktop::{tabs::WorkKey, transcript::SavedUpdate, workflow::ChatView};
use gpui_component::scroll::Scrollbar;

impl Desktop {
    fn reply_actions(
        &self,
        id: usize,
        index: usize,
        i: usize,
        update: Option<SavedUpdate>,
        cx: &mut Context<Self>,
    ) -> Div {
        let turn = &self.chats[index].transcript.turns[i];
        let origin = if turn.source == self.chats[index].id {
            Some(index)
        } else {
            self.chats
                .iter()
                .position(|c| !c.removed && c.id == turn.source)
        };
        let target = origin.zip(update.map(|u| u.through).or(turn.through));
        let action = |name: &'static str| {
            Button::new((name, i))
                .xsmall()
                .ghost()
                .w(px(24.))
                .h(px(24.))
                .p_0()
        };
        let fork = action("fork")
            .debug_selector(|| format!("fork-{id}-{i}"))
            .glyph(|t| {
                img(Arc::clone(&FORKS[0]))
                    .size(px(15.))
                    .opacity(0.66 + 0.34 * t)
                    .into_any_element()
            })
            .disabled(target.is_none())
            .tooltip(match (target, update) {
                (None, _) => "No saved reply available to fork",
                (_, Some(_)) => "Fork through this update, before the tools below",
                _ => "Fork into a new chat",
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                if let Some((source, position)) = target {
                    this.focus_tab(id, cx);
                    this.fork_turn(source, position, window, cx);
                }
            }));
        row()
            .gap_1()
            .child(fork)
            .when(turn.reply_text(update).is_some(), |el| {
                el.child(
                    action("copy-reply")
                        .debug_selector(|| format!("copy-{id}-{i}"))
                        .glyph(|t| {
                            icon(IconName::Copy, 14.)
                                .text_color(motion::mix(rgb(MUTED), rgb(0xffffff), t))
                                .into_any_element()
                        })
                        .tooltip("Copy reply as Markdown")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(text) =
                                this.chats[index].transcript.turns[i].reply_text(update)
                            {
                                cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
                            }
                        })),
                )
            })
    }

    pub(in crate::desktop) fn turn(
        &self,
        id: usize,
        index: usize,
        i: usize,
        column: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let tab = &self.tabs[&id];
        let chat = &self.chats[index];
        let turn = chat.transcript.turns.get(i);
        let text = match turn {
            Some(turn) => &turn.prompt,
            None => &chat.submitted.as_ref().expect("pending prompt").prompt,
        };
        let inherited = i < chat.transcript.inherited;
        // A max-width alone lets flex measure a one-line height before it
        // shrinks the bubble. Give the text its final width during measurement.
        let cap = column * 0.84;
        let mut prompt_width = cap;
        let assignment = chat.agent && turn.is_some_and(|t| !t.operator);
        if text.len() < 256 && !assignment && !inherited {
            let mut run = window.text_style().to_run(0);
            run.font = font(".SystemUIFont");
            let natural = text
                .lines()
                .map(|line| {
                    run.len = line.len();
                    window
                        .text_system()
                        .shape_line(
                            line.to_owned().into(),
                            px(15.),
                            std::slice::from_ref(&run),
                            None,
                        )
                        .width
                })
                .max()
                .unwrap_or_default();
            prompt_width = cap.min(natural.ceil() + px(32.));
        }
        let message = |part| Message {
            pane: id,
            turn: i,
            part,
            selection: &tab.selection,
            fade: Some(&chat.transcript.arrivals).filter(|a| {
                a.turn == i
                    && match part {
                        Part::Update(group) => a.group == group,
                        Part::Answer => {
                            turn.is_some_and(|t| t.latest_update.is_none_or(|u| u.start < a.group))
                        }
                        Part::Prompt => false,
                    }
            }),
        };
        let prompt = stack()
            .debug_selector(|| format!("prompt-{id}-{i}"))
            .w(prompt_width)
            .flex_none()
            .min_w_0()
            .gap_1()
            .rounded(px(15.))
            .px(px(15.))
            .py(px(10.))
            .bg(rgb(if tab.jumped_to == Some(i) {
                0x393642
            } else {
                HOVER
            }))
            .line_height(relative(1.5))
            .when(assignment, |el| el.child(label("Assignment", MUTED)))
            .when(inherited, |el| el.child(label("Inherited", MUTED)));
        let body = stack()
            .w(column)
            .min_w_0()
            .font_family(".SystemUIFont")
            .text_size(px(15.))
            .gap_3();
        let container = stack().w_full().flex_none().items_center();
        let sent = turn.and_then(|turn| Some((turn, turn.sender.as_deref()?)));
        // Messages that share an answer read as one stack.
        let above = i > 0 && chat.transcript.turns[i - 1].joined_message();
        let container = if sent.is_some() && above {
            container.pt(px(6.))
        } else {
            container.pt_4()
        };
        let mut body = if let Some((_, sender)) = sent {
            let note = messages::Note {
                chat: index,
                sender,
                text,
                marked: tab.jumped_to == Some(i),
            };
            body.child(self.agent_message(note, message(Part::Update(0)), cap, window, cx))
        } else {
            let interrupts = turn.is_some() && chat.transcript.interrupts(i);
            body.child(
                stack()
                    .gap_1()
                    .when(interrupts, |el| el.child(work::interrupted(id, i)))
                    .child(message(Part::Prompt).prompt(prompt, text, cx)),
            )
        };
        if sent.is_some_and(|(turn, _)| turn.joined_message()) {
            return container.id(("message", i)).child(body);
        }
        let container = container.pb_4();
        let working =
            chat.running() && !chat.stopping && chat.approvals.is_empty() && chat.retry().is_none();
        let Some(turn) = turn else {
            return container
                .id(("sending", id))
                .child(body.when(working, |b| b.child(work::working(id, i, "Working"))));
        };
        let reply_id = SharedString::from(format!("reply-{id}-{}-{}-{i}", chat.id, turn.id));
        let key = WorkKey {
            chat: index,
            turn: i,
            group: None,
        };
        let work = chat.transcript.turn_work(i);
        let mut indicator = (working && work.active && chat.submitted.is_none()).then(|| {
            let caption = if chat.transcript.waits_for_calls(i) {
                "Waiting for running tools"
            } else {
                "Working"
            };
            work::working(id, i, caption)
        });
        let hover = Hover::read(reply_id.clone(), window, cx);
        let show_work = work.visible(tab.disclosed.contains(&key));
        let update = turn
            .latest_update
            .filter(|_| show_work && turn.reply_text(None).is_none());
        if !work.inline()
            && let Some(caption) = work.label()
        {
            body = body.child(self.work_toggle(id, key, caption, cx));
        }
        if show_work {
            let group_toggles = work.group_toggles();
            for group in work.groups() {
                let start = group.start;
                if let Some(text) = group.message {
                    let message = self
                        .markdown
                        .reply(
                            index,
                            message(Part::Update(start)),
                            &format!("{reply_id}-update-{start}"),
                            text,
                            window,
                            cx,
                        )
                        .debug_selector(|| {
                            if group.current && !turn.partial.is_empty() {
                                format!("stream-{id}-{i}")
                            } else {
                                format!("update-{id}-{i}-{start}")
                            }
                        });
                    body = body.child(message);
                    if update.is_some_and(|u| u.start == start) {
                        body =
                            body.child(hover.reveal(self.reply_actions(id, index, i, update, cx)));
                    }
                }
                if !group.agents.is_empty() {
                    body = body.child(self.agent_block(id, group.agents, column, cx));
                }
                if !group.has_activity() {
                    continue;
                }
                let start = group.detail_start();
                let activity_key = WorkKey {
                    group: Some(start),
                    ..key
                };
                if group_toggles {
                    if let Some(caption) = group.label() {
                        let toggle = self.work_toggle(id, activity_key, caption, cx);
                        body = body.child(
                            if group.current
                                && let Some(status) = indicator.take()
                            {
                                row().gap_1().child(status).child(toggle)
                            } else {
                                toggle
                            },
                        );
                    }
                    if !tab.disclosed.contains(&activity_key) {
                        continue;
                    }
                }
                body = body.child(
                    self.work_details(id, activity_key, &group, cx)
                        .debug_selector(|| format!("work-{id}-{i}-{start}")),
                );
            }
        }
        body = body.children(indicator);
        if let Some(text) = &turn.summary {
            // The failure or the message that took over explains the ending.
            if turn.fault.is_none()
                && turn.takeover.is_none()
                && (turn.ending.is_some() || text.is_empty())
            {
                body = body.child(label(turn.without_text().to_owned(), MUTED));
            }
            if !text.is_empty() {
                body = body.child(
                    self.markdown
                        .reply(index, message(Part::Answer), &reply_id, text, window, cx)
                        .debug_selector(|| format!("reply-{id}-{i}")),
                );
            }
        }
        if let Some(fault) = &turn.fault {
            let last = i + 1 == chat.transcript.turns.len();
            body = body.child(work::fault(id, i, fault, last));
        }
        if turn.summary.is_some() && update.is_none() && !turn.unanswered() {
            body = body.child(hover.reveal(self.reply_actions(id, index, i, None, cx)));
        }
        body = body.children(self.inline_runs(index, i, column, cx));
        if !turn.notes.is_empty() {
            let notes = turn.notes.iter().map(|note| {
                row()
                    .gap_2()
                    .child(icon(IconName::Settings2, 13.).text_color(rgb(MUTED)))
                    .child(label(note.clone(), MUTED))
            });
            body = body.child(stack().gap_1().children(notes));
        }
        container
            .id(reply_id)
            .on_hover(hover.listener())
            .child(body)
    }

    pub(in crate::desktop) fn transcript(
        &self,
        id: usize,
        view: &ChatView,
        column: Pixels,
        cx: &mut Context<Self>,
    ) -> Div {
        let tab = &self.tabs[&id];
        let index = view.index;
        let first = view.turns.start;
        let chat = &self.chats[index];
        let count = view.turns.len() + usize::from(chat.submitted.is_some());
        let state = &tab.turns;
        let old = state.item_count();
        if count != old {
            let follow = tab.jumped_to.is_none() && (old == 0 || tab.following());
            let from = old.min(count);
            state.splice(from..old, count - from);
            if follow {
                tab.scroll_to_bottom();
            }
        }
        let mut area = div().relative().overflow_hidden().min_h_0().flex_1();
        if count == 0 {
            return area.children(self.inline_runs(index, 0, column, cx));
        }
        let turns = list(
            state.clone(),
            cx.processor(move |this, i, window, cx| {
                this.turn(id, index, first + i, column, window, cx)
                    .into_any_element()
            }),
        )
        .size_full();
        area = area.child(turns).child(Scrollbar::vertical(state));
        area.child(tab.selector.clone())
    }
}
