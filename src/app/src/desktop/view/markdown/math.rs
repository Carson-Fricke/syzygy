use super::{
    Arc, Div, Image, ImageFormat, LazyLock, ObjectFit, ParentElement, Pixels, Styled, StyledImage,
    TEXT, div, img, px,
};
use ::markdown::mdast::Node;
use latex_rust::{Color, Dim, MathFont, MathStyle, SvgOptions};

// Markdown normalizes spaces and removes delimiters. Keep the exact spelling
// for selection and for literal fallback when a dollar pair is ambiguous.
pub(super) fn restore_inline_source(node: &mut Node, text: &str) {
    if let Node::InlineMath(m) = node
        && let Some(pos) = &m.position
    {
        let raw = &text[pos.start.offset..pos.end.offset];
        if text[pos.end.offset..].starts_with(|c: char| c.is_ascii_digit()) {
            *node = Node::Text(::markdown::mdast::Text {
                value: raw.into(),
                position: m.position.clone(),
            });
        } else {
            m.value = raw.into();
        }
    } else if let Some(children) = node.children_mut() {
        for child in children {
            restore_inline_source(child, text);
        }
    }
}

#[derive(Debug, PartialEq)]
pub(in super::super) struct Equation {
    image: Arc<Image>,
    width: Pixels,
    height: Pixels,
}

impl Equation {
    pub(super) fn parse(node: &Node, source: &str) -> Option<Self> {
        let body = match node {
            // Markdown also accepts an unclosed fence at EOF while streaming.
            Node::Math(m) if source.lines().next_back()?.trim() == "$$" => m.value.trim(),
            Node::Paragraph(_) => source.trim().strip_prefix("$$")?.strip_suffix("$$")?.trim(),
            _ => return None,
        };
        Self::typeset(body, true)
    }

    pub(in super::super) fn inline(raw: &str) -> Option<Self> {
        let body = raw.strip_prefix('$')?.strip_suffix('$')?;
        if body.trim() != body || body.contains(['$', '\n', '\r']) {
            return None;
        }
        Self::typeset(body, false)
    }

    fn typeset(body: &str, display: bool) -> Option<Self> {
        if body.is_empty() || body.len() > 4096 || body.contains("$$") {
            return None;
        }
        static FONT: LazyLock<Option<MathFont>> = LazyLock::new(|| MathFont::stix_two_math().ok());
        let font = FONT.as_ref()?;
        let ast = latex_rust::parse(body).ok()?;
        let tree = latex_rust::layout(
            &ast,
            font,
            if display {
                MathStyle::Display
            } else {
                MathStyle::Text
            },
        )
        .ok()?;
        let em = Dim::from_i64(if display { 18 } else { 16 });
        let width = (&tree.width * &em).ceil_to_u32().ok()?;
        let height = ((&tree.height + &tree.depth) * &em).ceil_to_u32().ok()?;
        // Bound the texture GPUI will allocate for untrusted message content.
        if !(1..=4096).contains(&width) || !(1..=1024).contains(&height) {
            return None;
        }
        let [_, r, g, b] = TEXT.to_be_bytes();
        let options = SvgOptions {
            font_size_pt: em,
            color: Color::rgb(b, g, r),
            display,
        };
        let svg = latex_rust::render_svg(&tree, font, &options).ok()?;
        Some(Self {
            image: Arc::new(Image::from_bytes(ImageFormat::Svg, svg.into_bytes())),
            width: px(width as f32),
            height: px(height as f32),
        })
    }

    pub(super) fn render(&self) -> Div {
        div()
            .flex()
            .w_full()
            .min_w_0()
            .justify_center()
            .child(self.inline_view())
    }

    pub(in super::super) fn inline_view(&self) -> Div {
        div().w(self.width).max_w_full().h(self.height).child(
            img(self.image.clone())
                .w(self.width)
                .max_w_full()
                .h(self.height)
                .object_fit(ObjectFit::Contain),
        )
    }
}

#[test]
fn display_math() {
    use super::{Markdown, markdown_blocks};
    let source = r"$$
P(\text{future} \mid \text{now}) = \sum_{\text{causes}} P(\text{cause} \mid \text{now}) \times P(\text{future} \mid \text{cause}, \text{now})
$$";
    let mut doc = Markdown::default();
    assert!(
        doc.update(source.trim_end_matches('$'))[0]
            .equation
            .is_none()
    );
    let blocks = doc.update(source);
    assert_eq!(blocks[0].text.as_ref(), source);
    let equation = blocks[0].equation.as_ref().unwrap();
    assert!(equation.width > px(300.));
    assert!(equation.height > px(18.));
    assert!(markdown_blocks("$$x^2$$")[0].equation.is_some());
    for literal in ["$5 and $10", "~~~\n$$x$$\n~~~", "$$\n\\frac{\n$$"] {
        assert!(markdown_blocks(literal)[0].equation.is_none());
    }
}
