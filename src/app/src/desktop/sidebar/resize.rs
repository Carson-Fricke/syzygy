//! Sidebar width, drag tracking and the divider grip.
use super::super::workspace::Divider;
use super::*;

// Keep the grip clear of the native window resize border.
pub(super) const COLLAPSED: Pixels = px(12.);
pub(super) const MIN_WIDTH: Pixels = px(144.);
const CHAT_MIN_WIDTH: Pixels = px(420.);

pub(in super::super) fn width(preferred: Option<Pixels>, viewport: Pixels) -> Pixels {
    let default = if viewport < px(840.) {
        px(190.)
    } else {
        px(238.)
    };
    preferred
        .unwrap_or(default)
        .min((viewport - CHAT_MIN_WIDTH).max(MIN_WIDTH))
}

pub(in super::super) struct ResizeSidebar {
    offset: Pixels,
    threshold: Pixels,
    collapsed: bool,
}

impl ResizeSidebar {
    pub(super) fn new(width: Pixels, pointer: Pixels) -> Self {
        let collapsed = width == COLLAPSED;
        Self {
            offset: pointer - width,
            threshold: if collapsed { px(24.) } else { px(80.) },
            collapsed,
        }
    }

    pub(in super::super) fn width(&mut self, pointer: Pixels, viewport: Pixels) -> Pixels {
        let x = pointer - self.offset;
        // A slight reversal at the snap point shouldn't toggle the whole panel.
        if x < self.threshold - px(4.) {
            self.collapsed = true;
        } else if x > self.threshold + px(4.) {
            self.collapsed = false;
        }
        if self.collapsed {
            COLLAPSED
        } else {
            width(Some(x.max(MIN_WIDTH)), viewport)
        }
    }
}

impl Desktop {
    pub(in super::super) fn divider(
        &self,
        width: Pixels,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let collapsed = width == COLLAPSED;
        let left = width - px(5.);
        div()
            .id("sidebar-divider")
            .absolute()
            .top_0()
            .bottom_0()
            .left(left)
            .w(px(10.))
            .occlude()
            .cursor_col_resize()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    this.begin_resize(
                        Divider::Sidebar(ResizeSidebar::new(width, event.position.x)),
                        cx,
                    );
                }),
            )
            .transition(move |el, t| {
                el.child(
                    div()
                        .absolute()
                        .left_0()
                        .w(px(10.))
                        .h_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(div().h_full().w(px(1. + t)).bg(motion::mix(
                            rgb(0x303030),
                            rgb(0x887bff),
                            t,
                        )))
                        .when(collapsed, |el| {
                            el.child(
                                div()
                                    .absolute()
                                    .w(px(3.))
                                    .h(px(40.))
                                    .rounded_full()
                                    .bg(motion::mix(rgb(MUTED), rgb(0x887bff), t)),
                            )
                        }),
                )
            })
    }
}
