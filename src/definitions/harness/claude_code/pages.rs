//! Render only the requested pages from the already authorized PDF bytes.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use runtime::{contracts::model::Part, engine::ToolOutcome};
use syzygy_local_tools::pdf::{self, RenderError};

const MISSING: &str = "pdftoppm is not installed. Install poppler-utils (e.g. `brew install poppler` or `apt-get install poppler-utils`) to enable PDF page rendering.";

fn range(pages: &str) -> Result<(u32, u32), String> {
    let (a, b) = pages.split_once('-').unwrap_or((pages, pages));
    let number = |n: &str| {
        n.parse::<u32>()
            .ok()
            .filter(|v| (1..=i32::MAX as u32).contains(v))
    };
    let Some((first, last)) = number(a).zip(number(b)).filter(|(a, b)| a <= b) else {
        return Err(format!(
            "<tool_use_error>Invalid pages parameter: \"{pages}\". Give one page (\"3\") or one range (\"1-5\"), not a list. To read several pages or ranges, read each one separately. Pages are 1-indexed.</tool_use_error>"
        ));
    };
    if last - first >= pdf::MAX_PAGES {
        return Err(format!(
            "<tool_use_error>Page range \"{pages}\" exceeds maximum of 20 pages per request. Please use a smaller range.</tool_use_error>"
        ));
    }
    Ok((first, last))
}

pub(super) fn render(
    bytes: &[u8],
    pages: &str,
    cancelled: impl Fn() -> bool,
) -> Result<ToolOutcome, String> {
    let images = pdf::render(bytes, range(pages)?, cancelled).map_err(|err| match err {
        RenderError::Unavailable => MISSING.to_owned(),
        RenderError::Failed(why) => format!("PDF page rendering failed: {why}"),
        RenderError::Empty => "The PDF contains no pages in that range.".into(),
    })?;
    let mut outcome = ToolOutcome::ok("");
    for png in images {
        outcome = outcome.with_part(Part::Image {
            media_type: "image/png".into(),
            data: STANDARD.encode(png),
        });
    }
    Ok(outcome)
}
