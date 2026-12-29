//! Cache the GFM structure once. A cell, list item and paragraph use the same
//! inline renderer and the same byte offsets for drag selection.
use super::*;
use ::markdown::mdast::{AlignKind, Node};
use inline::{Line, Paint, Plain};

#[derive(Debug, PartialEq)]
pub(super) struct Flow {
    pub plain: Arc<Plain>,
    body: Body,
}

#[derive(Debug, PartialEq)]
enum Body {
    Text(Line),
    Code(Line),
    Quote(Vec<Body>),
    List(Vec<(String, Vec<Body>)>),
    Table {
        columns: Vec<(AlignKind, f32)>,
        rows: Vec<Vec<Line>>,
    },
}

impl Flow {
    pub fn parse(node: &Node, offset: usize) -> Option<Self> {
        let mut plain = Plain::default();
        let body = Body::parse(node, offset, &mut plain)?;
        Some(Self {
            plain: plain.into(),
            body,
        })
    }

    pub fn render(&self, paint: Paint, cx: &mut Context<Desktop>) -> Div {
        self.body.render(&paint, cx)
    }
}

impl Body {
    fn parse(node: &Node, offset: usize, plain: &mut Plain) -> Option<Self> {
        let children = |nodes: &[Node], plain: &mut Plain| {
            nodes
                .iter()
                .enumerate()
                .map(|(i, n)| {
                    if i > 0 {
                        plain.text.push('\n');
                    }
                    Self::parse(n, offset, plain)
                })
                .collect::<Option<Vec<_>>>()
        };
        Some(match node {
            Node::Heading(_) | Node::Paragraph(_) => Self::Text(Line::parse(node, offset, plain)?),
            Node::Code(c)
                if matches!(
                    c.lang.as_deref(),
                    None | Some("text" | "txt" | "plain" | "plaintext")
                ) =>
            {
                Self::Code(Line::parse(node, offset, plain)?)
            }
            Node::Blockquote(q) => Self::Quote(children(&q.children, plain)?),
            Node::List(list) => {
                let mut items = Vec::new();
                for (i, item) in list.children.iter().enumerate() {
                    let Node::ListItem(item) = item else {
                        return None;
                    };
                    if i > 0 {
                        plain.text.push('\n');
                    }
                    let marker = match item.checked {
                        Some(true) => "☑".to_string(),
                        Some(false) => "☐".to_string(),
                        None if list.ordered => {
                            format!("{}.", list.start.unwrap_or(1) as usize + i)
                        }
                        _ => "•".to_string(),
                    };
                    plain.text.push_str(&marker);
                    plain.text.push(' ');
                    items.push((marker, children(&item.children, plain)?));
                }
                Self::List(items)
            }
            Node::Table(t) => {
                let mut rows = Vec::new();
                let mut widths = vec![6usize; t.align.len()];
                for (r, row) in t.children.iter().enumerate() {
                    if r > 0 {
                        plain.text.push('\n');
                    }
                    let cells = row.children()?;
                    let mut lines = Vec::new();
                    for (i, width) in widths.iter_mut().enumerate() {
                        if i > 0 {
                            plain.text.push('\t');
                        }
                        let Some(cell) = cells.get(i) else { break };
                        let line = Line::parse(cell, offset, plain)?;
                        *width = (*width).max(line.text.chars().take(48).count());
                        lines.push(line);
                    }
                    rows.push(lines);
                }
                // A long path must wrap without starving adjacent columns.
                let total: f32 = widths.iter().map(|&w| (w as f32).sqrt()).sum();
                let columns = t
                    .align
                    .iter()
                    .zip(widths)
                    .map(|(&align, w)| (align, (w as f32).sqrt() / total))
                    .collect();
                Self::Table { columns, rows }
            }
            _ => return None,
        })
    }

    fn render(&self, paint: &Paint, cx: &mut Context<Desktop>) -> Div {
        let group = |nodes: &[Body], cx: &mut Context<Desktop>| {
            stack()
                .min_w_0()
                .gap_1()
                .children(nodes.iter().map(|node| node.render(paint, cx)))
        };
        match self {
            Self::Text(line) => line.render(paint, cx),
            Self::Code(line) => div()
                .w_full()
                .min_w_0()
                .bg(rgb(0x232227))
                .rounded(px(7.))
                .border_1()
                .border_color(rgb(LINE))
                .px(px(11.))
                .py(px(if line.text.contains('\n') { 9. } else { 5. }))
                .text_size(px(13.5))
                .line_height(relative(1.55))
                .child(line.render(paint, cx)),
            Self::Quote(nodes) => group(nodes, cx).pl_3().border_l_2().border_color(rgb(LINE)),
            Self::List(items) => {
                let mut list = stack().w_full().gap_1();
                for (marker, nodes) in items {
                    list = list.child(
                        row()
                            .items_start()
                            .gap_2()
                            .child(
                                div()
                                    .flex_none()
                                    .min_w(px(13.))
                                    .text_right()
                                    .text_color(rgb(MUTED))
                                    .child(marker.clone()),
                            )
                            .child(group(nodes, cx).flex_1()),
                    );
                }
                list
            }
            Self::Table { columns, rows } => {
                let mut table = stack()
                    .w_full()
                    .border_1()
                    .border_color(rgb(LINE))
                    .rounded(px(7.))
                    .line_height(relative(1.5))
                    .mb(px(11.));
                for (r, cells) in rows.iter().enumerate() {
                    let mut row = div()
                        .flex()
                        .w_full()
                        .border_color(rgb(LINE))
                        .when(r > 0, |el| el.border_t_1())
                        .when(r == 0, |el| el.bg(rgb(0x212122)).rounded_t(px(7.)));
                    for (i, &(align, share)) in columns.iter().enumerate() {
                        let mut cell = div()
                            .debug_selector(|| {
                                format!(
                                    "cell-{}-{}-{}-{r}-{i}",
                                    paint.message.pane, paint.message.turn, paint.number
                                )
                            })
                            .w(relative(share))
                            .min_w_0()
                            .flex_none()
                            .px(px(9.))
                            .py(px(6.))
                            .when(i > 0, |el| el.border_l_1().border_color(rgb(LINE)));
                        if let Some(line) = cells.get(i).filter(|l| !l.text.is_empty()) {
                            let mut text = line.render(
                                &Paint {
                                    weight: if r == 0 {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        paint.weight
                                    },
                                    ..paint.clone()
                                },
                                cx,
                            );
                            text = match align {
                                AlignKind::Right => text.text_right(),
                                AlignKind::Center => text.text_center(),
                                _ => text,
                            };
                            cell = cell.child(text);
                        }
                        row = row.child(cell);
                    }
                    table = table.child(row);
                }
                table
            }
        }
    }
}
