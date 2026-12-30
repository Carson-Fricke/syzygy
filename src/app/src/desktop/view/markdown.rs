use super::*;
mod flow;
pub(super) mod math;
use flow::Flow;

#[derive(Debug, PartialEq)]
pub(super) struct MarkdownBlock {
    start: usize,
    end: usize,
    table: bool,
    version: u64,
    flow: Option<Flow>,
    #[cfg(windows)]
    html: Option<SharedString>,
    equation: Option<math::Equation>,
    pub(super) text: SharedString,
    pub(super) heading: Option<(u8, SharedString)>,
    pub(super) gap: Pixels,
}

// Non-scrolling TextView treats every root block as the last one, skipping
// paragraph spacing. Use GFM boundaries so lists, tables and fences stay intact.
pub(super) fn markdown_blocks(text: &str) -> Vec<MarkdownBlock> {
    parse(text, 0, None)
}

fn version(s: &str) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hash = DefaultHasher::new();
    s.hash(&mut hash);
    hash.finish()
}

// markdown-rs can end a table early when the optional first pipe is
// missing and the first cell starts with emphasis or inline code. Retry
// just that case using the same GFM parser. Keep the original byte positions
// for copying, incremental parsing and the stream fade.
pub(super) fn document(text: &str) -> Option<::markdown::mdast::Root> {
    let mut root = parse_document(text)?;
    if text.contains('$') {
        for node in &mut root.children {
            math::restore_inline_source(node, text);
        }
    }
    Some(root)
}

fn parse_document(text: &str) -> Option<::markdown::mdast::Root> {
    use ::markdown::{ParseOptions, mdast::Node};
    let mut options = ParseOptions::gfm();
    options.constructs.math_flow = true;
    options.constructs.math_text = true;
    let Node::Root(root) = ::markdown::to_mdast(text, &options).ok()? else {
        return None;
    };
    let mut pipes = Vec::new();
    for pair in root.children.windows(2) {
        let [Node::Table(table), Node::Paragraph(p)] = pair else {
            continue;
        };
        let pos = p.position.as_ref()?;
        let mut at = pos.start.offset;
        let rows = &text[at..pos.end.offset];
        if pos.start.line != table.position.as_ref()?.end.line + 1
            || !rows.starts_with(['`', '*', '_'])
            || !rows.lines().all(|line| line.contains('|'))
        {
            continue;
        }
        for line in rows.split_inclusive('\n') {
            if line.starts_with(['`', '*', '_']) {
                pipes.push(at);
            }
            at += line.len();
        }
    }
    if pipes.is_empty() {
        return Some(root);
    }
    let mut normalized = String::with_capacity(text.len() + pipes.len());
    let mut from = 0;
    for (n, at) in pipes.iter_mut().enumerate() {
        normalized.push_str(&text[from..*at]);
        normalized.push('|');
        from = *at;
        *at += n;
    }
    normalized.push_str(&text[from..]);
    fn restore(node: &mut Node, pipes: &[usize]) {
        if let Some(pos) = node.position_mut() {
            for point in [&mut pos.start, &mut pos.end] {
                point.offset -= pipes.partition_point(|&at| at < point.offset);
            }
        }
        if let Some(children) = node.children_mut() {
            for child in children {
                restore(child, pipes);
            }
        }
    }
    let Ok(mut adjusted) = ::markdown::to_mdast(&normalized, &options) else {
        return Some(root);
    };
    restore(&mut adjusted, &pipes);
    match adjusted {
        Node::Root(fixed) => Some(fixed),
        _ => Some(root),
    }
}

fn html_document(text: &str) -> bool {
    let text = text.trim();
    let starts = |prefix: &str| {
        text.get(..prefix.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
    };
    (starts("<html") || starts("<!doctype html"))
        && text
            .as_bytes()
            .last_chunk::<7>()
            .is_some_and(|s| s.eq_ignore_ascii_case(b"</html>"))
}

fn parse(text: &str, offset: usize, prior: Option<&MarkdownBlock>) -> Vec<MarkdownBlock> {
    use ::markdown::mdast::Node;
    // Some replies use apostrophes for a text fence. Normalize those markers
    // only for display. Never rewrite quoted text inside a Markdown code block.
    let normalized;
    let text = if text.contains("'''text") {
        let mut quoted = false;
        let mut fence = None;
        let mut output = String::with_capacity(text.len());
        for line in text.split_inclusive('\n') {
            let trimmed = line.trim_end();
            if quoted && trimmed == "'''" || !quoted && fence.is_none() && trimmed == "'''text" {
                output.push_str("```");
                output.push_str(&line[3..]);
                quoted = !quoted;
            } else {
                if !quoted {
                    let start = trimmed.trim_start();
                    if let Some(mark) = fence {
                        if start == mark {
                            fence = None;
                        }
                    } else if start.starts_with("```") || start.starts_with("~~~") {
                        fence = Some(&start[..3]);
                    }
                }
                output.push_str(line);
            }
        }
        normalized = output;
        normalized.as_str()
    } else {
        text
    };

    let whole = || {
        vec![MarkdownBlock {
            start: offset,
            end: offset + text.len(),
            table: false,
            version: version(text),
            flow: None,
            #[cfg(windows)]
            html: None,
            equation: None,
            text: text.to_owned().into(),
            gap: px(0.),
            heading: None,
        }]
    };
    #[cfg(windows)]
    if html_document(text) {
        let mut blocks = whole();
        blocks[0].html = Some(blocks[0].text.clone());
        return blocks;
    }
    let Some(root) = document(text) else {
        return whole();
    };
    let mut blocks = Vec::new();
    let mut previous = prior;
    for node in &root.children {
        // Reference links need their definitions in the same Markdown document.
        if matches!(node, Node::Definition(_) | Node::FootnoteDefinition(_)) {
            return whole();
        }
        let Some(pos) = node.position() else {
            return whole();
        };
        let gap = match previous {
            None | Some(MarkdownBlock { table: true, .. }) => 0.,
            Some(MarkdownBlock {
                heading: Some(_), ..
            }) => 4.,
            _ if matches!(node, Node::Heading(_)) => 18.,
            _ => 11.,
        };
        let start = text[..pos.start.offset].rfind('\n').map_or(0, |i| i + 1);
        // GPUI Component lays a heading out as a horizontal flex row. Its
        // inline text can measure at max-content even when the pane is narrow.
        // Use the same wrapping paragraph renderer, retaining inline Markdown.
        let heading = if let Node::Heading(h) = node
            && let Some(first) = h.children.first().and_then(Node::position)
            && let Some(last) = h.children.last().and_then(Node::position)
        {
            Some((
                h.depth,
                text[first.start.offset..last.end.offset].to_owned().into(),
            ))
        } else {
            None
        };
        blocks.push(MarkdownBlock {
            start: offset + start,
            end: offset + pos.end.offset,
            table: matches!(node, Node::Table(_)),
            version: version(&text[start..pos.end.offset]),
            flow: Flow::parse(node, offset),
            #[cfg(windows)]
            html: match node {
                Node::Code(code)
                    if code.lang.as_deref().is_some_and(|lang| {
                        lang.eq_ignore_ascii_case("html") || lang.eq_ignore_ascii_case("htm")
                    }) =>
                {
                    Some(code.value.clone().into())
                }
                _ => None,
            },
            equation: math::Equation::parse(node, &text[start..pos.end.offset]),
            heading,
            text: text[start..pos.end.offset].to_owned().into(),
            gap: px(gap),
        });
        previous = blocks.last();
    }
    blocks
}

/// Streaming changes only the last open group of blocks. Restart at a
/// blank line before that group so setext headings, tables, lists and
/// unclosed fences can still absorb earlier lines.
#[derive(Default)]
pub(super) struct Markdown {
    source: String,
    blocks: Vec<MarkdownBlock>,
}

impl Markdown {
    pub(super) fn update(&mut self, text: &str) -> &[MarkdownBlock] {
        if self.source == text {
            return &self.blocks;
        }
        // Definitions can resolve links anywhere. Non-standard fences
        // need to know whether earlier lines opened a quoted block.
        let restart = if text.starts_with(&self.source)
            && !html_document(text)
            && !text.contains("]:")
            && !text.contains("[^")
            && !text.contains("'''")
        {
            self.blocks
                .windows(2)
                .rposition(|pair| text[pair[0].end..pair[1].start].contains("\n\n"))
                .map_or(0, |i| i + 1)
        } else {
            0
        };
        let offset = if restart == 0 {
            0
        } else {
            self.blocks[restart].start
        };
        self.blocks.truncate(restart);
        let tail = parse(&text[offset..], offset, self.blocks.last());
        self.blocks.extend(tail);
        self.source.truncate(offset);
        self.source.push_str(&text[offset..]);
        &self.blocks
    }
}

type CachedDocument = ((usize, usize, Part), Markdown);

/// Parsed blocks belong to a message. Selection and TextView identities
/// stay local to each pane. Keep only recently displayed messages.
#[derive(Default)]
pub(in crate::desktop) struct MarkdownCache(
    std::cell::RefCell<std::collections::VecDeque<CachedDocument>>,
);

impl MarkdownCache {
    pub(in crate::desktop) fn evict(&self, chat: usize) {
        self.0
            .borrow_mut()
            .retain(|((index, _, _), _)| *index != chat);
    }

    pub(super) fn reply(
        &self,
        chat: usize,
        message: Message<'_>,
        id: &str,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Desktop>,
    ) -> Div {
        let key = (chat, message.turn, message.part);
        let mut entries = self.0.borrow_mut();
        let entry = entries
            .iter()
            .position(|e| e.0 == key)
            .and_then(|i| entries.remove(i))
            .unwrap_or_else(|| (key, Markdown::default()));
        entries.push_front(entry);
        entries.truncate(64);
        let blocks = entries[0].1.update(text);
        let fade: Vec<_> = message
            .fade
            .into_iter()
            .flat_map(|a| a.samples(std::time::Instant::now()))
            .collect();
        if !fade.is_empty() {
            window.request_animation_frame();
        }
        let mut reply = stack().w_full().min_w_0().line_height(relative(1.65));
        for (n, block) in blocks.iter().enumerate() {
            // TextView debounces edits until the stream pauses. Give only a
            // changed block a fresh identity so open fences render immediately.
            let key = SharedString::from(format!("{id}-{n}-{}", block.version));
            let mut frame = div().w_full().min_w_0().mt(block.gap);
            #[cfg(windows)]
            if let Some(html) = &block.html {
                let at = message.pane;
                let html = html.clone();
                let turn = message.turn;
                frame = frame.flex().flex_col().gap_1().child(
                    row()
                        .debug_selector(move || format!("html-{at}-{turn}-{n}"))
                        .child(
                            Button::new(SharedString::from(format!("{key}-preview")))
                                .small()
                                .icon(IconName::Eye)
                                .label("Preview HTML")
                                .on_click(cx.listener(move |desktop, _, w, cx| {
                                    desktop.preview_html(at, html.clone(), w, cx);
                                })),
                        ),
                );
            }
            let mut weight = FontWeight::NORMAL;
            if let Some((level, _)) = block.heading {
                let size = match level {
                    1 => 28.,
                    2 => 21.,
                    3 => 17.5,
                    4 => 16.,
                    _ => 15.,
                };
                weight = if level == 1 {
                    FontWeight::BOLD
                } else {
                    FontWeight::SEMIBOLD
                };
                frame = frame
                    .text_size(px(size))
                    .line_height(relative(1.35))
                    .font_weight(weight);
            }
            let child = if let Some(equation) = &block.equation {
                equation.render()
            } else if let Some(flow) = &block.flow {
                flow.render(
                    inline::Paint {
                        message,
                        number: n,
                        id: &key,
                        plain: &flow.plain,
                        weight,
                        selection: message.selected(n, flow.plain.text.len()),
                        fade: &fade,
                    },
                    cx,
                )
            } else {
                let content = block.heading.as_ref().map_or(&block.text, |(_, text)| text);
                let view = TextView::markdown(key, content.clone(), window, cx)
                    .w_full()
                    .min_w_0()
                    .selectable(true);
                message.markdown(n, view, cx)
            };
            reply = reply.child(frame.child(child));
        }
        reply
    }
}
