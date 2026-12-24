//! Short transitions scoped to the rendered element. A change of direction
//! starts at the currently displayed value. No timers run on idle controls.
use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme, Disableable, Icon, Selectable, Sizable,
    button::{
        Button as Control, ButtonCustomVariant, ButtonRounded, ButtonVariant, ButtonVariants,
    },
    menu::DropdownMenu,
};
use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};

const DURATION: Duration = Duration::from_millis(115);

#[derive(Clone, Copy)]
struct Tween {
    from: f32,
    to: f32,
    start: Instant,
}
impl Tween {
    fn new(value: f32, now: Instant) -> Self {
        Self {
            from: value,
            to: value,
            start: now,
        }
    }
    fn value(self, now: Instant) -> f32 {
        let elapsed = now.saturating_duration_since(self.start);
        if self.from == self.to || elapsed >= DURATION {
            return self.to;
        }
        let remaining = 1. - elapsed.as_secs_f32() / DURATION.as_secs_f32();
        self.to + (self.from - self.to) * remaining * remaining
    }
    fn target(&mut self, value: f32, now: Instant) {
        if self.to != value {
            self.from = self.value(now);
            self.to = value;
            self.start = now;
        }
    }
    fn sample(self, window: &Window, now: Instant) -> f32 {
        let current = self.value(now);
        if self.to != current {
            window.request_animation_frame();
        }
        current
    }
}

/// Interpolate a changing measurement without animating its initial layout.
pub(super) fn approach(id: impl Into<ElementId>, target: f32, w: &mut Window, cx: &App) -> f32 {
    let now = cx.background_executor().now();
    w.with_global_id(id.into(), |id, w| {
        w.with_element_state(id, |state, w| {
            let mut tween = state.unwrap_or_else(|| Tween::new(target, now));
            tween.target(target, now);
            (tween.sample(w, now), tween)
        })
    })
}

pub(super) fn mix(a: impl Into<Rgba>, b: impl Into<Rgba>, t: f32) -> Hsla {
    let (a, b) = (a.into(), b.into());
    let channel = |a: f32, b: f32| a + (b - a) * t;
    Rgba {
        r: channel(a.r, b.r),
        g: channel(a.g, b.g),
        b: channel(a.b, b.b),
        a: channel(a.a, b.a),
    }
    .into()
}

pub(super) struct Hover {
    state: Rc<Cell<Tween>>,
    owner: EntityId,
    pub amount: f32,
}
impl Hover {
    pub fn read(id: impl Into<ElementId>, w: &mut Window, cx: &App) -> Self {
        let now = cx.background_executor().now();
        let state = w.with_global_id(id.into(), |id, w| {
            w.with_element_state(id, |state, _| {
                let state = state.unwrap_or_else(|| Rc::new(Cell::new(Tween::new(0., now))));
                (state.clone(), state)
            })
        });
        Self {
            amount: state.get().sample(w, now),
            state,
            owner: w.current_view(),
        }
    }
    pub fn listener(self) -> impl Fn(&bool, &mut Window, &mut App) {
        move |over, _, cx| {
            let mut tween = self.state.get();
            tween.target(u8::from(*over) as f32, cx.background_executor().now());
            self.state.set(tween);
            cx.notify(self.owner);
        }
    }
    pub fn reveal(&self, el: Div) -> Div {
        el.opacity(self.amount)
            .when(self.amount == 0. && self.state.get().to == 0., |el| {
                el.invisible()
            })
    }
}

type Paint = Box<dyn FnOnce(Stateful<Div>, f32) -> Stateful<Div>>;
#[derive(IntoElement)]
pub(super) struct HoverDiv {
    base: Stateful<Div>,
    paint: Paint,
}
pub(super) trait HoverExt: Sized {
    fn transition(self, paint: impl FnOnce(Self, f32) -> Self + 'static) -> HoverDiv;
    fn hover_fill(self, color: u32) -> HoverDiv;
    fn hover_edge(self, from: u32, to: u32) -> HoverDiv;
}
impl HoverExt for Stateful<Div> {
    fn transition(self, paint: impl FnOnce(Self, f32) -> Self + 'static) -> HoverDiv {
        HoverDiv {
            base: self,
            paint: Box::new(paint),
        }
    }
    fn hover_fill(self, color: u32) -> HoverDiv {
        self.transition(move |el, t| {
            if t == 0. {
                el
            } else {
                el.bg(Hsla::from(rgb(color)).opacity(t))
            }
        })
    }
    fn hover_edge(self, from: u32, to: u32) -> HoverDiv {
        self.transition(move |el, t| el.border_color(mix(rgb(from), rgb(to), t)))
    }
}
impl RenderOnce for HoverDiv {
    fn render(self, w: &mut Window, cx: &mut App) -> impl IntoElement {
        let hover = Hover::read(Element::id(&self.base).unwrap(), w, cx);
        (self.paint)(self.base, hover.amount).on_hover(hover.listener())
    }
}
impl StatefulInteractiveElement for HoverDiv {}

/// Keep the component's sizing, focus, press, tooltip and disabled behavior.
/// Supply its normal and hover colors from the same transition each frame.
#[derive(IntoElement)]
pub(super) struct Button {
    base: Control,
    id: ElementId,
    variant: ButtonVariant,
    disabled: bool,
    glyph: Option<Box<dyn FnOnce(f32) -> AnyElement>>,
}
impl Button {
    pub fn new(id: impl Into<ElementId>) -> Self {
        let id = id.into();
        Self {
            base: Control::new(id.clone()),
            id,
            variant: ButtonVariant::Secondary,
            disabled: false,
            glyph: None,
        }
    }
    pub fn label(mut self, text: impl Into<SharedString>) -> Self {
        self.base = self.base.label(text);
        self
    }
    pub fn icon(mut self, icon: impl Into<Icon>) -> Self {
        self.base = self.base.icon(icon);
        self
    }
    pub fn tooltip(mut self, text: impl Into<SharedString>) -> Self {
        self.base = self.base.tooltip(text);
        self
    }
    pub fn rounded(mut self, radius: impl Into<ButtonRounded>) -> Self {
        self.base = self.base.rounded(radius);
        self
    }
    pub fn on_click(mut self, cb: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.base = self.base.on_click(cb);
        self
    }
    pub fn glyph(mut self, render: impl FnOnce(f32) -> AnyElement + 'static) -> Self {
        self.glyph = Some(Box::new(render));
        self
    }
}
impl ButtonVariants for Button {
    fn with_variant(mut self, variant: ButtonVariant) -> Self {
        self.variant = variant;
        self.base = self.base.with_variant(variant);
        self
    }
}
impl Sizable for Button {
    fn with_size(mut self, size: impl Into<gpui_component::Size>) -> Self {
        self.base = self.base.with_size(size);
        self
    }
}
impl Disableable for Button {
    fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self.base = self.base.disabled(disabled);
        self
    }
}
impl Selectable for Button {
    fn selected(mut self, selected: bool) -> Self {
        self.base = self.base.selected(selected);
        self
    }
    fn is_selected(&self) -> bool {
        self.base.is_selected()
    }
}
impl DropdownMenu for Button {}
impl RenderOnce for Button {
    fn render(self, w: &mut Window, cx: &mut App) -> impl IntoElement {
        let mut base = self.base;
        if self.disabled || base.is_selected() {
            return base.when_some(self.glyph, |base, glyph| base.child(glyph(0.)));
        }
        let hover = Hover::read(self.id, w, cx);
        let t = hover.amount;
        if let Some(glyph) = self.glyph {
            base = base.child(glyph(t));
        }
        let theme = cx.theme();
        let (bg, fg, press) = match self.variant {
            ButtonVariant::Primary => (
                mix(theme.primary, theme.primary_hover, t),
                theme.primary_foreground,
                theme.primary_active,
            ),
            ButtonVariant::Secondary => (
                mix(theme.secondary, theme.secondary_hover, t),
                theme.secondary_foreground,
                theme.secondary_active,
            ),
            ButtonVariant::Ghost => (
                Hsla::from(rgb(0x45454c)).opacity(t * 0.85),
                theme.secondary_foreground,
                theme.secondary_active,
            ),
            _ => return base,
        };
        let colors = ButtonCustomVariant::new(cx)
            .color(bg)
            .hover(bg)
            .border(if self.variant == ButtonVariant::Ghost {
                theme.transparent
            } else {
                bg
            })
            .foreground(fg)
            .active(press);
        base.custom(colors).on_hover(hover.listener())
    }
}

// Forward builders to the original element so hitboxes and flex layout stay unchanged.
macro_rules! forward {
    ($ty:ty) => {
        impl Styled for $ty {
            fn style(&mut self) -> &mut StyleRefinement {
                self.base.style()
            }
        }
        impl ParentElement for $ty {
            fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
                self.base.extend(elements)
            }
        }
        impl InteractiveElement for $ty {
            fn interactivity(&mut self) -> &mut Interactivity {
                self.base.interactivity()
            }
        }
    };
}
forward!(Button);
forward!(HoverDiv);

#[cfg(test)]
mod tests {
    use super::{DURATION, Tween};
    use std::time::Instant;

    #[test]
    fn fast_pointer_reversals_start_at_the_current_value_and_settle() {
        let start = Instant::now();
        let mut t = Tween::new(0., start);
        t.target(1., start);
        let leave = start + DURATION / 2;
        let mid = t.value(leave);
        assert!(mid > 0. && mid < 1.);
        t.target(0., leave);
        assert_eq!(t.value(leave), mid);
        let reenter = leave + DURATION / 2;
        let fading = t.value(reenter);
        assert!(fading > 0. && fading < mid);
        t.target(1., reenter);
        assert!((t.value(reenter) - fading).abs() < f32::EPSILON);
        t.target(1., reenter + DURATION / 2);
        assert_eq!(t.value(reenter + DURATION), 1.);
        t.target(0., reenter + DURATION);
        assert_eq!(t.value(reenter + 2 * DURATION), 0.);
    }
}
