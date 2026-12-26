use super::*;

pub(super) struct MarkdownBlock {
    pub(super) text: SharedString,
    pub(super) heading: Option<(u8, SharedString)>,
    pub(super) gap: Pixels,
}

// Non-scrolling TextView treats every root block as the last one, skipping
// paragraph spacing. Use GFM boundaries so lists, tables and fences stay intact.
pub(super) fn markdown_blocks(text: &str) -> Vec<MarkdownBlock> {
    use ::markdown::{ParseOptions, mdast::Node};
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
            text: text.to_owned().into(),
            gap: px(0.),
            heading: None,
        }]
    };
    let Ok(Node::Root(root)) = ::markdown::to_mdast(text, &ParseOptions::gfm()) else {
        return whole();
    };
    let mut blocks = Vec::new();
    let mut previous: Option<&Node> = None;
    for node in &root.children {
        // Reference links need their definitions in the same Markdown document.
        if matches!(node, Node::Definition(_) | Node::FootnoteDefinition(_)) {
            return whole();
        }
        let Some(pos) = node.position() else {
            return whole();
        };
        let gap = match previous {
            None | Some(Node::Table(_)) => 0.,
            Some(Node::Heading(_)) => 4.,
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
            heading,
            text: text[start..pos.end.offset].to_owned().into(),
            gap: px(gap),
        });
        previous = Some(node);
    }
    blocks
}

pub(super) fn markdown_reply(
    message: Message<'_>,
    id: &str,
    text: &str,
    window: &mut Window,
    cx: &mut Context<Desktop>,
) -> Div {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let version = |s: &str| {
        let mut hash = DefaultHasher::new();
        s.hash(&mut hash);
        hash.finish()
    };
    let key = SharedString::from(format!("{id}-blocks-{}", version(text)));
    let blocks = window.use_keyed_state(key, cx, |_, _| Arc::new(markdown_blocks(text)));
    let blocks = blocks.read(cx).clone();
    let mut reply = stack().w_full().min_w_0().line_height(relative(1.65));
    for (n, block) in blocks.iter().enumerate() {
        // TextView debounces edits until the stream pauses. Give only a
        // changed block a fresh identity so open fences render immediately.
        let key = SharedString::from(format!("{id}-{n}-{}", version(&block.text)));
        let content = block.heading.as_ref().map_or(&block.text, |(_, text)| text);
        let mut view = TextView::markdown(key, content.clone(), window, cx)
            .w_full()
            .min_w_0()
            .mt(block.gap)
            .selectable(true);
        if let Some((level, _)) = block.heading {
            let size = match level {
                1 => 28.,
                2 => 21.,
                3 => 17.5,
                4 => 16.,
                _ => 15.,
            };
            view = view
                .text_size(px(size))
                .line_height(relative(1.35))
                .font_weight(if level == 1 {
                    FontWeight::BOLD
                } else {
                    FontWeight::SEMIBOLD
                });
        }
        reply = reply.child(message.markdown(n, view, cx));
    }
    reply
}
