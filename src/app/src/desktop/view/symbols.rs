//! Scale the title logo and select the chat, workflow and fork icons.
use super::{ACTIVE_CHAT, MUTED, RUNNING_CHAT, icon};
use crate::desktop::Chat;
use gpui::{prelude::*, *};
use gpui_component::IconName;
use std::sync::{Arc, LazyLock};

// GPUI samples the full texture directly. Filter once per physical size so
// the thin arcs stay smooth, including when moving between displays.
struct TitleLogo;

impl Asset for TitleLogo {
    type Source = u32;
    type Output = Arc<RenderImage>;

    fn load(side: u32, _: &mut App) -> impl Future<Output = Self::Output> + Send + 'static {
        Self::render(side)
    }
}

impl TitleLogo {
    // The asset future must be static and Send. It cannot borrow App.
    async fn render(side: u32) -> Arc<RenderImage> {
        let mut pixels = image::load_from_memory(include_bytes!("../../../assets/syzygy.png"))
            .expect("valid embedded Syzygy logo")
            .resize_exact(side, side, image::imageops::FilterType::Lanczos3)
            .into_rgba8();
        // RenderImage stores BGRA.
        for pixel in pixels.pixels_mut() {
            pixel.0.swap(0, 2);
        }
        Arc::new(RenderImage::new([image::Frame::new(pixels)]))
    }
}

pub(super) fn title_logo() -> impl IntoElement {
    const SIDE: f32 = 23.;
    img(|window: &mut Window, cx: &mut App| {
        let side = (SIDE * window.scale_factor()).ceil() as u32;
        window.use_asset::<TitleLogo>(&side, cx).map(Ok)
    })
    .size(px(SIDE))
    .flex_none()
}

pub(in crate::desktop) fn glyph(path: &str, rgb: u32) -> Arc<Image> {
    stroked_glyph(path, rgb, 1.7, false)
}

fn stroked_glyph(path: &str, rgb: u32, width: f32, filled: bool) -> Arc<Image> {
    // GPUI 0.2.2 passes in-memory SVG pixels through as RGBA to a BGRA renderer.
    let [_, r, g, b] = rgb.to_be_bytes();
    let color = format!("#{b:02x}{g:02x}{r:02x}");
    let fill = if filled { &color } else { "none" };
    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" width="24" height="24" fill="{fill}" stroke="{color}" stroke-width="{width}" stroke-linejoin="round" stroke-linecap="round"><path d="{path}"/></svg>"##
    );
    Arc::new(Image::from_bytes(ImageFormat::Svg, svg.into_bytes()))
}

/// The chat carries on while a new one leaves it. White for the reply
/// action, then a chat's idle, active and running colors.
pub(super) static FORKS: LazyLock<[Arc<Image>; 4]> = LazyLock::new(|| {
    [
        (0xffffff, 1.7),
        (0xaaaab5, 2.),
        (ACTIVE_CHAT, 2.),
        (RUNNING_CHAT, 2.),
    ]
    .map(|(color, width)| {
        stroked_glyph(
            "M7 21V3M3.5 6.5 7 3l3.5 3.5M7 20c0-5 2.5-7 6.5-7H21M17.5 9.5 21 13l-3.5 3.5",
            color,
            width,
            false,
        )
    })
});

fn bubble(color: u32) -> Arc<Image> {
    stroked_glyph(
        "M6 4h12a3 3 0 0 1 3 3v8a3 3 0 0 1-3 3H9l-5 3v-4a3 3 0 0 1-1-2V7a3 3 0 0 1 3-3Z",
        color,
        2.5,
        false,
    )
}

/// An outline to add a favorite, then a filled star.
pub(in crate::desktop) static STAR: LazyLock<[Arc<Image>; 2]> = LazyLock::new(|| {
    [(0xaaaab5, false), (0xe9bc79, true)].map(|(color, filled)| {
        stroked_glyph(
            "m12 3 2.8 5.7 6.2.9-4.5 4.4 1.1 6.2-5.6-2.9-5.6 2.9 1.1-6.2L3 9.6l6.2-.9Z",
            color,
            1.7,
            filled,
        )
    })
});

pub(in crate::desktop) static BUBBLE: LazyLock<[Arc<Image>; 2]> =
    LazyLock::new(|| [0xaaaab5, ACTIVE_CHAT].map(bubble));
static RUNNING_BUBBLE: LazyLock<Arc<Image>> = LazyLock::new(|| bubble(RUNNING_CHAT));
static FLOW: LazyLock<[Arc<Image>; 2]> = LazyLock::new(|| {
    [0xaaaab5, ACTIVE_CHAT].map(|color| {
        glyph(
            "M3 3h7v6H3zM14 15h7v6h-7zM6.5 9v6q0 3 3 3H14M10 6h4q3 0 3 3v2",
            color,
        )
    })
});
impl Chat {
    pub(in crate::desktop) fn symbol(&self, active: bool, phase: bool) -> AnyElement {
        let tone = if self.busy {
            RUNNING_CHAT
        } else if active {
            ACTIVE_CHAT
        } else {
            MUTED
        };
        let (symbol, color) = if !self.approvals.is_empty() {
            (IconName::Bell, 0xe9bc79)
        } else if phase || self.agent {
            (IconName::Bot, tone)
        } else {
            let image = if self.fork_at.is_some() {
                &FORKS[if self.busy {
                    3
                } else {
                    1 + usize::from(active)
                }]
            } else if self.workflow.is_some() {
                &FLOW[usize::from(active)]
            } else if self.busy {
                &RUNNING_BUBBLE
            } else {
                &BUBBLE[usize::from(active)]
            };
            return img(Arc::clone(image))
                .size(px(16.))
                .flex_none()
                .into_any_element();
        };
        icon(symbol, 15.)
            .text_color(rgb(color))
            .flex_none()
            .into_any_element()
    }
}
