//! Images, documents and stored files as a provider sends them inline. Every
//! provider takes the same image types and PDFs; a text document is sent as
//! its text, and anything else as a note naming it.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use syzygy_runtime_contracts::model::{ErrorKind, FileRef, Files, Part, ProviderError};

/// The image types Claude, GPT and OpenRouter's vision models all read.
const IMAGES: [&str; 4] = ["image/jpeg", "image/png", "image/gif", "image/webp"];
const PDF: &str = "application/pdf";

/// A part's media as a provider sends it inline.
#[derive(Clone, Debug, PartialEq)]
pub enum Media {
    /// An image's bytes in base64.
    Image { media_type: String, data: String },
    /// A PDF's bytes in base64.
    Pdf { data: String, name: Option<String> },
    /// A text document's text.
    Text { text: String, name: Option<String> },
    /// Media the provider cannot read, or a file it cannot reach, as a note.
    Note(String),
}

/// How a provider takes a file of this media type, if it takes it at all.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Image,
    Pdf,
    Text,
}

pub fn kind(media_type: &str) -> Option<Kind> {
    if IMAGES.contains(&media_type) {
        Some(Kind::Image)
    } else if media_type == PDF {
        Some(Kind::Pdf)
    } else if media_type.starts_with("text/") {
        Some(Kind::Text)
    } else {
        None
    }
}

impl Media {
    /// A `data:` URL for an image or a PDF.
    pub fn data_url(media_type: &str, data: &str) -> String {
        format!("data:{media_type};base64,{data}")
    }
}

/// A text document's text as a provider sends it: its name, when it has
/// one, then its text.
pub fn text_document(name: Option<&str>, text: &str) -> String {
    match name {
        Some(name) => format!("File {name:?}:\n{text}"),
        None => text.to_owned(),
    }
}

/// An image, document or file part as inline media; `None` for text and
/// structured data. A file part reads its bytes through `files`. A file
/// that is gone, or a request without files, gives a note in its place; a
/// store that cannot answer fails the request, which can be retried.
pub fn media(part: &Part, files: Option<&Files>) -> Result<Option<Media>, ProviderError> {
    Ok(Some(match part {
        Part::Text { .. }
        | Part::TaskPayload { .. }
        | Part::Json { .. }
        | Part::ToolReference { .. } => return Ok(None),
        Part::Image { media_type, data } => match kind(media_type) {
            Some(Kind::Image) => Media::Image {
                media_type: media_type.clone(),
                data: data.clone(),
            },
            _ => Media::Note(part.to_text()),
        },
        Part::Document {
            media_type,
            data,
            name,
        } => match STANDARD.decode(data) {
            Ok(bytes) => inline(media_type, name.as_deref(), &bytes, || part.to_text()),
            Err(_) => Media::Note(part.to_text()),
        },
        Part::File(file) => {
            let Some(files) = files else {
                return Ok(Some(Media::Note(part.to_text())));
            };
            if kind(&file.media_type).is_none() {
                return Ok(Some(Media::Note(part.to_text())));
            }
            match files.read(file) {
                Ok(bytes) => inline(&file.media_type, file.name.as_deref(), &bytes, || {
                    part.to_text()
                }),
                Err(error) if error.kind == ErrorKind::Invalid => Media::Note(unavailable(file)),
                Err(error) => return Err(error),
            }
        }
    }))
}

fn inline(media_type: &str, name: Option<&str>, bytes: &[u8], note: impl Fn() -> String) -> Media {
    let name = name.map(str::to_owned);
    match kind(media_type) {
        Some(Kind::Image) => Media::Image {
            media_type: media_type.to_owned(),
            data: STANDARD.encode(bytes),
        },
        Some(Kind::Pdf) => Media::Pdf {
            data: STANDARD.encode(bytes),
            name,
        },
        Some(Kind::Text) => Media::Text {
            text: String::from_utf8_lossy(bytes).into_owned(),
            name,
        },
        None => Media::Note(note()),
    }
}

fn unavailable(file: &FileRef) -> String {
    match &file.name {
        Some(name) => format!("[{} file {name:?} is no longer available]", file.media_type),
        None => format!("[{} file is no longer available]", file.media_type),
    }
}
