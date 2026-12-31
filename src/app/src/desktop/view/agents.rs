use super::super::transcript::{Spawn, Work};
use super::*;
use gpui_component::tooltip::Tooltip;

static OPEN: LazyLock<[Arc<Image>; 2]> =
    LazyLock::new(|| [MUTED, ACTIVE_CHAT].map(|color| glyph("M5 19 19 5M6 5h13v13", color)));

impl Desktop {
    pub(super) fn agent_block(
        &self,
        pane: usize,
        agents: &[Work],
        column: Pixels,
        cx: &mut Context<Self>,
    ) -> Div {
        let narrow = column <= px(510.);
        let header = row()
            .h(px(20.))
            .mb(px(3.))
            .gap(px(8.))
            .child(icon(IconName::Bot, 17.).text_color(rgb(ACTIVE_CHAT)))
            .child(
                label("Agents", 0xdfdfdf)
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD),
            )
            .child(div().size(px(3.)).rounded_full().bg(rgb(0x838383)))
            .child(label(agents.len().to_string(), MUTED).text_size(px(13.)));
        let mut block = stack()
            .min_w_0()
            .border_1()
            .border_color(rgb(LINE))
            .rounded(px(10.))
            .bg(rgb(0x1e1e1e))
            .pt(px(10.))
            .pl(px(if narrow { 10. } else { 14. }))
            .pr(px(8.))
            .pb(px(8.))
            .child(header);
        for (i, entry) in agents.iter().enumerate() {
            let Work::Spawn(agent) = entry else {
                unreachable!("only launches form an agent block")
            };
            let stem = || {
                div()
                    .absolute()
                    .left(px(8.))
                    .top_0()
                    .border_l_1()
                    .border_color(rgb(0x474747))
            };
            let branch = stem()
                .w(px(if narrow { 10. } else { 13. }))
                .h(px(if narrow { 15. } else { 18. }))
                .border_b_1()
                .rounded_bl(px(6.));
            block = block.child(
                stack()
                    .relative()
                    .pl(px(if narrow { 22. } else { 25. }))
                    .when(i + 1 < agents.len(), |el| el.child(stem().bottom_0()))
                    .child(branch)
                    .child(self.agent_row(pane, agent, narrow, cx)),
            );
        }
        block
    }

    fn agent_row(
        &self,
        pane: usize,
        agent: &Spawn,
        narrow: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        use runtime::engine::Lifecycle;
        let status = self
            .conversation_index(&agent.child)
            .and_then(|i| self.chats[i].agent_status);
        let (caption, color, symbol) = match status {
            Some(Lifecycle::Running) => ("Running", RUNNING_CHAT, None),
            Some(Lifecycle::NeedsInput) => ("Needs input", 0xe9bc79, Some(IconName::Bell)),
            Some(Lifecycle::Completed) => ("Done", MUTED, Some(IconName::Check)),
            Some(Lifecycle::Failed) => ("Failed", 0xf28b82, Some(IconName::CircleX)),
            Some(Lifecycle::Cancelled) => ("Cancelled", MUTED, Some(IconName::CircleX)),
            _ => ("Pending", MUTED, Some(IconName::Dash)),
        };
        let marker = row().size(px(14.)).justify_center().flex_none();
        let marker = match symbol {
            Some(symbol) => marker.child(icon(symbol, 14.).text_color(rgb(color))),
            None => marker
                .rounded_full()
                .bg(rgba(0x80d1ae13))
                .child(div().size(px(7.)).rounded_full().bg(rgb(color))),
        };
        let name = label(agent.name.clone(), TEXT)
            .font_weight(FontWeight::SEMIBOLD)
            .text_size(px(13.))
            .min_w_0()
            .truncate()
            .when(narrow, |el| el.flex_1())
            .when(!narrow, |el| el.w(px(86.)).flex_none());
        let assignment = div().min_w_0().child(agent.assignment.clone());
        let line = row()
            .gap(px(if narrow { 8. } else { 10. }))
            .h(px(if narrow { 18. } else { 36. }))
            .child(marker)
            .child(name);
        let (line, second) = if narrow {
            (
                line,
                Some(
                    assignment
                        .ml(px(22.))
                        .text_size(px(12.))
                        .line_height(px(17.)),
                ),
            )
        } else {
            (
                line.child(assignment.flex_1().text_size(px(13.)).truncate()),
                None,
            )
        };
        let problem = agent
            .problem
            .clone()
            .filter(|_| status == Some(Lifecycle::Failed))
            .map(|problem| {
                div()
                    .debug_selector(|| format!("agent-problem-{pane}-{}", agent.name))
                    .ml(px(if narrow { 22. } else { 24. }))
                    .mr(px(23.))
                    .when(!narrow, |el| el.pb(px(8.)))
                    .text_size(px(12.))
                    .line_height(px(17.))
                    .text_color(rgb(color))
                    .line_clamp(2)
                    .child(problem)
            });
        let line = line.child(
            label(caption, color)
                .flex_none()
                .whitespace_nowrap()
                .when(!narrow, |el| el.w(px(88.)).text_right()),
        );
        let tip = format!("Open {} · Shift-click to open beside", agent.name);
        stack()
            .id(SharedString::from(format!("agent-{pane}-{}", agent.child)))
            .debug_selector(|| format!("agent-{pane}-{}-{caption}", agent.name))
            .min_w_0()
            .rounded(px(6.))
            .pl(px(7.))
            .pr(px(10.))
            .when(narrow, |el| el.py(px(6.)).min_h(px(48.)).gap(px(1.)))
            .cursor_pointer()
            .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
            .on_click(cx.listener(Self::conversation_click(&agent.child)))
            .transition(move |el, t| {
                let arrow = img(OPEN[usize::from(t > 0.5)].clone())
                    .size(px(15.))
                    .flex_none();
                el.bg(Hsla::from(rgb(HOVER)).opacity(t))
                    .text_color(motion::mix(rgb(0xbcbcbc), rgb(TEXT), t))
                    .child(line.child(arrow))
                    .children(second)
                    .children(problem)
            })
    }
}
