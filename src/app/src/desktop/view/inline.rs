//! Shape whole paragraphs, including inline code and emoji. The visible text
//! and its source offsets are independent of decoration and animation.
use super::*;
use ::markdown::mdast::Node;
use std::ops::Range;
use unicode_properties::{UnicodeEmoji, emoji::EmojiStatus};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Default, Clone, Copy, Debug, PartialEq)]
struct Style {
    bold: bool,
    italic: bool,
    strike: bool,
    link: bool,
    code: bool,
    fenced: bool,
    emoji: bool,
    tone: Option<u32>,
}

#[derive(Debug, PartialEq)]
struct Span {
    bytes: Range<usize>,
    source: usize,
    style: Style,
}

#[derive(Default, Debug, PartialEq)]
pub(super) struct Line {
    pub start: usize,
    pub text: SharedString,
    spans: Vec<Span>,
    links: Vec<(Range<usize>, SharedString)>,
}

fn pictograph(cluster: &str) -> bool {
    let Some(first) = cluster.chars().next() else {
        return false;
    };
    if cluster.contains('\u{fe0e}') {
        return false;
    }
    matches!(
        first.emoji_status(),
        EmojiStatus::EmojiPresentation
            | EmojiStatus::EmojiPresentationAndModifierBase
            | EmojiStatus::EmojiPresentationAndEmojiComponent
            | EmojiStatus::EmojiPresentationAndModifierAndEmojiComponent
    ) || (first.is_emoji_char()
        && (cluster.contains(['\u{fe0f}', '\u{20e3}', '\u{200d}']) || cluster.chars().count() > 1))
}

/// Byte positions in the displayed block drive hit testing. Restore the exact
/// input symbols when copying, including presentation selectors.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Plain {
    pub text: String,
    originals: Vec<(Range<usize>, String)>,
}

impl Plain {
    pub fn copy(&self, range: Range<usize>) -> Option<String> {
        let mut result = self.text.get(range.clone())?.to_owned();
        for (at, source) in self.originals.iter().rev() {
            if range.start <= at.start && at.end <= range.end {
                result.replace_range(at.start - range.start..at.end - range.start, source);
            }
        }
        Some(result)
    }
}

fn status(cluster: &str) -> Option<(&'static str, u32)> {
    Some(match cluster.trim_end_matches('\u{fe0f}') {
        "✅" | "✔" => ("✓", 0x80d1ae),
        "❎" | "❌" => ("✕", 0xf9a1aa),
        "⚠" => ("⚠", 0xe9bc79),
        "🟢" => ("●", 0x80d1ae),
        "🔴" => ("●", 0xf18894),
        "🟡" => ("●", 0xead077),
        "🟠" => ("●", 0xf2a367),
        "🔵" => ("●", 0x8bbafd),
        "🟣" => ("●", ACTIVE_CHAT),
        "⚪" => ("●", 0xd4d4d4),
        "⚫" => ("●", 0x83838a),
        _ => return None,
    })
}

impl Line {
    fn push(
        &mut self,
        value: &str,
        source: usize,
        style: Style,
        plain: &mut Plain,
        decorate: bool,
    ) {
        let mut append = |bytes: Range<usize>, emoji| {
            if bytes.is_empty() {
                return;
            }
            let start = plain.text.len();
            let mut text = &value[bytes.clone()];
            let mut style = Style { emoji, ..style };
            if emoji
                && decorate
                && let Some((symbol, tone)) = status(text)
            {
                plain
                    .originals
                    .push((start..start + symbol.len(), text.to_owned()));
                text = symbol;
                style.tone = Some(tone);
            }
            plain.text.push_str(text);
            self.spans.push(Span {
                source: source + bytes.start,
                bytes: start - self.start..plain.text.len() - self.start,
                style,
            });
        };
        let mut from = 0;
        if !value.is_ascii() {
            for (at, cluster) in value.grapheme_indices(true) {
                if pictograph(cluster) {
                    append(from..at, false);
                    from = at + cluster.len();
                    append(at..from, true);
                }
            }
        }
        append(from..value.len(), false);
    }

    pub fn parse(node: &Node, offset: usize, plain: &mut Plain) -> Option<Self> {
        let mut line = Self {
            start: plain.text.len(),
            ..Default::default()
        };
        if let Node::Code(c) = node {
            let pos = c.position.as_ref()?;
            let start = offset
                + pos.start.offset
                + if pos.start.line != pos.end.line {
                    4 + c.lang.as_deref().unwrap_or_default().len()
                } else {
                    0
                };
            line.push(
                &c.value,
                start,
                Style {
                    fenced: true,
                    ..Default::default()
                },
                plain,
                false,
            );
        } else {
            for child in node.children()? {
                line.visit(child, offset, Style::default(), plain)?;
            }
        }
        line.text = plain.text[line.start..].to_owned().into();
        Some(line)
    }

    fn visit(
        &mut self,
        node: &Node,
        offset: usize,
        mut style: Style,
        plain: &mut Plain,
    ) -> Option<()> {
        let start = plain.text.len() - self.start;
        let mut source = offset + node.position()?.start.offset;
        let value = match node {
            Node::Text(t) => t.value.as_str(),
            Node::InlineCode(c) => {
                style.code = true;
                source += 1;
                &c.value
            }
            Node::Break(_) => "\n",
            Node::Html(tag)
                if matches!(
                    tag.value.to_ascii_lowercase().as_str(),
                    "<br>" | "<br />" | "<br/>"
                ) =>
            {
                "\n"
            }
            _ => {
                match node {
                    Node::Strong(_) => style.bold = true,
                    Node::Emphasis(_) => style.italic = true,
                    Node::Delete(_) => style.strike = true,
                    Node::Link(_) => style.link = true,
                    _ => return None,
                }
                for child in node.children()? {
                    self.visit(child, offset, style, plain)?;
                }
                if let Node::Link(link) = node {
                    self.links.push((
                        start..plain.text.len() - self.start,
                        link.url.clone().into(),
                    ));
                }
                return Some(());
            }
        };
        self.push(value, source, style, plain, !style.code);
        Some(())
    }

    fn runs(
        &self,
        weight: FontWeight,
        selection: &Option<Range<usize>>,
        fade: &[(usize, f32)],
        cx: &App,
    ) -> Vec<TextRun> {
        let mut runs = Vec::with_capacity(self.spans.len());
        for span in &self.spans {
            let style = span.style;
            let mut base = TextStyle::default().to_run(0);
            base.font = font(".SystemUIFont");
            base.color = rgb(TEXT).into();
            base.font.weight = if style.bold { FontWeight::BOLD } else { weight };
            if style.italic {
                base.font.style = FontStyle::Italic;
            }
            if style.strike {
                base.strikethrough = Some(StrikethroughStyle {
                    thickness: px(1.),
                    ..Default::default()
                });
            }
            if style.code || style.fenced {
                base.font = font(cx.theme().mono_font_family.clone());
                base.color = rgb(0xe1dafa).into();
            }
            if style.link {
                base.color = cx.theme().link;
                base.underline = Some(UnderlineStyle {
                    thickness: px(1.),
                    ..Default::default()
                });
            }
            if let Some(color) = style.tone {
                base.font = font(if cfg!(windows) {
                    "Segoe UI Symbol"
                } else {
                    ".SystemUIFont"
                });
                base.color = rgb(color).into();
            } else if style.emoji {
                let family = if cfg!(windows) {
                    "Segoe UI Emoji"
                } else if cfg!(target_os = "macos") {
                    "Apple Color Emoji"
                } else {
                    "Noto Color Emoji"
                };
                base.font = font(family);
            }

            // Never cut inside an emoji sequence or a multi-byte character.
            let mut pos = span.bytes.start;
            while pos < span.bytes.end {
                let mut run = base.clone();
                let mut end = span.bytes.end;
                let source = span.source + pos - span.bytes.start;
                let count = fade.partition_point(|&(at, _)| at <= source);
                if count > 0 {
                    run.color = run.color.opacity(fade[count - 1].1);
                }
                if let Some(&(next, _)) = fade.get(count)
                    && !style.emoji
                {
                    end = self.text.ceil_char_boundary(end.min(pos + next - source));
                }
                if let Some(range) = selection {
                    let at = self.start + pos;
                    if range.contains(&at) {
                        run.background_color = Some(cx.theme().selection);
                        end = end.min(range.end - self.start);
                    } else if range.start > at {
                        end = end.min(range.start - self.start);
                    }
                }
                end = self.text.ceil_char_boundary(end);
                run.len = end - pos;
                runs.push(run);
                pos = end;
            }
        }
        runs
    }

    pub fn render(&self, paint: &Paint, cx: &mut Context<Desktop>) -> Div {
        let content = StyledText::new(self.text.clone()).with_runs(self.runs(
            paint.weight,
            &paint.selection,
            paint.fade,
            cx,
        ));
        let layout = content.layout().clone();
        let mut view = div()
            .w_full()
            .min_w_0()
            .relative()
            .cursor_text()
            .whitespace_normal();
        let mut code: Vec<Range<usize>> = Vec::new();
        for span in self.spans.iter().filter(|s| s.style.code) {
            if let Some(last) = code.last_mut()
                && last.end == span.bytes.start
            {
                last.end = span.bytes.end;
            } else {
                code.push(span.bytes.clone());
            }
        }
        if !code.is_empty() {
            let positions = layout.clone();
            let text = self.text.clone();
            view = view.child(
                canvas(
                    |_, _, _| (),
                    move |_, _, window, _| {
                        for range in code {
                            paint_code(&positions, &text, range, window);
                        }
                    },
                )
                .absolute()
                .size_full()
                .top_0()
                .left_0(),
            );
        }
        if self.links.is_empty() {
            view = view.child(content);
        } else {
            let (ranges, links): (Vec<_>, Vec<_>) = self.links.iter().cloned().unzip();
            let link_id = SharedString::from(format!("{}-link-{}", paint.id, self.start));
            view = view.child(InteractiveText::new(link_id, content).on_click(
                ranges,
                move |i, _, cx| {
                    let url = &links[i];
                    if url.starts_with("https://")
                        || url.starts_with("http://")
                        || url.starts_with("mailto:")
                    {
                        cx.open_url(url);
                    }
                },
            ));
        }
        paint.message.listen_text(
            paint.number,
            view,
            layout,
            self.start,
            paint.plain.clone(),
            cx,
        )
    }
}

#[derive(Clone)]
pub(super) struct Paint<'a> {
    pub message: Message<'a>,
    pub number: usize,
    pub id: &'a str,
    pub plain: &'a Arc<Plain>,
    pub weight: FontWeight,
    pub selection: Option<Range<usize>>,
    pub fade: &'a [(usize, f32)],
}

pub(super) fn literal(value: &str, selection: Option<Range<usize>>, cx: &App) -> StyledText {
    let mut line = Line {
        text: value.to_owned().into(),
        ..Default::default()
    };
    line.push(value, 0, Style::default(), &mut Plain::default(), false);
    let runs = line.runs(FontWeight::NORMAL, &selection, &[], cx);
    StyledText::new(line.text).with_runs(runs)
}

// Use the shaped row boundaries so code can wrap without additional spaces,
// clipped text, or any change to clipboard offsets.
fn paint_code(layout: &TextLayout, text: &str, range: Range<usize>, window: &mut Window) {
    let Some(line) = layout.line_layout_for_index(range.start) else {
        return;
    };
    let base = text[..range.start].rfind('\n').map_or(0, |i| i + 1);
    let Some(origin) = layout.position_for_index(base) else {
        return;
    };
    let mut row_start = 0;
    let height = layout.line_height();
    let chip = height.min(px(20.));
    let unwrapped = &line.unwrapped_layout;
    let ends = line
        .wrap_boundaries()
        .iter()
        .map(|w| unwrapped.runs[w.run_ix].glyphs[w.glyph_ix].index)
        .chain([line.len()]);
    for (row, end) in ends.enumerate() {
        let left = row_start.max(range.start - base);
        let right = end.min(range.end - base);
        if left < right {
            let x = origin.x + unwrapped.x_for_index(left) - unwrapped.x_for_index(row_start);
            let y = origin.y + height * row as f32 + (height - chip) * 0.5;
            let width = unwrapped.x_for_index(right) - unwrapped.x_for_index(left);
            window.paint_quad(quad(
                Bounds::new(point(x - px(2.), y), size(width + px(4.), chip)),
                px(4.),
                rgb(0x302e38),
                Edges::all(px(1.)),
                rgb(0x403c4d),
                BorderStyle::default(),
            ));
        }
        if end >= range.end - base {
            break;
        }
        row_start = end;
    }
}
