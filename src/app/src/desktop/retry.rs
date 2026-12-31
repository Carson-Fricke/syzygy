//! The engine owns the retry deadline. Only repaint the visible notice
//! when the remaining time changes, without waking the chat driver.
use super::{
    Chat,
    view::{MUTED, glyph, label, row},
};
use chrono::{DateTime, Local};
use gpui::{prelude::*, *};
use runtime::engine::{
    Lifecycle,
    read::{Retry, failures},
};
use std::{
    sync::{Arc, LazyLock},
    time::{Duration, SystemTime},
};

static WIFI: LazyLock<Arc<Image>> = LazyLock::new(|| {
    Arc::new(Image::from_bytes(
        ImageFormat::Svg,
        include_bytes!("../../assets/wifi.svg").to_vec(),
    ))
});
static CLOCK: LazyLock<Arc<Image>> =
    LazyLock::new(|| glyph("M22 12a10 10 0 1 1-20 0 10 10 0 1 1 20 0M12 6v6l4 2", MUTED));

impl Chat {
    pub(super) fn running(&self) -> bool {
        self.busy || self.agent_status == Some(Lifecycle::Running)
    }

    pub(super) fn retry(&self) -> Option<&Retry> {
        if self.running() && !self.stopping && self.submitted.is_none() {
            self.transcript.retry()
        } else {
            None
        }
    }
}

#[derive(IntoElement)]
pub(super) struct RetryLine {
    pane: usize,
    attempt: u64,
    disconnected: bool,
    status: Option<u16>,
    deadline: Option<SystemTime>,
}

impl RetryLine {
    pub(super) fn new(pane: usize, retry: &Retry) -> Self {
        let failure = retry.failure.as_ref();
        let status = failure.and_then(|f| f.status);
        Self {
            pane,
            attempt: retry.attempt,
            disconnected: failure.is_some_and(|f| f.kind == failures::UNREACHABLE),
            status,
            deadline: (retry.later || status == Some(429)).then_some(retry.at),
        }
    }

    pub(super) fn text(&self, now: SystemTime) -> String {
        let attempt = self.attempt;
        let Some(at) = self.deadline else {
            let action = if self.disconnected {
                "Reconnecting"
            } else {
                "Retrying"
            };
            return format!("{action} · attempt {attempt}");
        };
        let reason = match self.status {
            Some(429) => "Rate limited".into(),
            Some(status) => format!("HTTP {status}"),
            None if self.disconnected => "Connection lost".into(),
            None => "Waiting".into(),
        };
        let left = at.duration_since(now).unwrap_or_default();
        if left.is_zero() {
            return format!("{reason} · retry due now · attempt {attempt}");
        }
        let seconds = left.as_secs() + u64::from(left.subsec_nanos() > 0);
        let time = if seconds <= 60 {
            format!("{seconds}s")
        } else {
            let minutes = seconds.div_ceil(60);
            let duration = match (minutes / 60, minutes % 60) {
                (0, m) => format!("{m}m"),
                (h, 0) => format!("{h}h"),
                (h, m) => format!("{h}h {m}m"),
            };
            // Round for the wall-clock label only. A reset at :59.893
            // belongs to the following minute at this precision.
            let due = DateTime::<Local>::from(at + Duration::from_secs(30));
            let clock = if due.date_naive() == DateTime::<Local>::from(now).date_naive() {
                "%-I:%M %p"
            } else {
                "%a %-I:%M %p"
            };
            format!("{duration} ({})", due.format(clock))
        };
        format!("{reason} · retry in {time} · attempt {attempt}")
    }
}

// Wake on the next displayed minute, then second in the last minute.
fn next_tick(left: Duration) -> Duration {
    let quantum = if left > Duration::from_secs(60) {
        60
    } else {
        1
    };
    let fraction = Duration::new(left.as_secs() % quantum, left.subsec_nanos());
    if fraction.is_zero() {
        Duration::from_secs(quantum)
    } else {
        fraction
    }
}

impl RenderOnce for RetryLine {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let now = SystemTime::now();
        if let Some(at) = self.deadline.filter(|at| *at > now) {
            // Element state owns the task. Hiding this pane, stopping, or
            // receiving a new deadline drops the previous timer.
            let key = SharedString::from(format!("retry-{}-{at:?}", self.pane));
            window.use_keyed_state(key, cx, |_, cx: &mut Context<Task<()>>| {
                cx.spawn(async move |this, cx| {
                    while let Ok(left) = at.duration_since(SystemTime::now()) {
                        if left.is_zero() {
                            break;
                        }
                        cx.background_executor().timer(next_tick(left)).await;
                        if this.update(cx, |_, cx| cx.notify()).is_err() {
                            break;
                        }
                    }
                })
            });
        }
        let icon = if self.disconnected { &WIFI } else { &CLOCK };
        row()
            .id(("chat-retry", self.pane))
            .debug_selector(move || format!("chat-retry-{}", self.pane))
            .h(px(16.))
            .gap_1p5()
            .child(img(Arc::clone(icon)).size(px(14.)).flex_none())
            .child(label(self.text(now), MUTED).min_w_0().truncate())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/retry.rs"]
mod tests;
