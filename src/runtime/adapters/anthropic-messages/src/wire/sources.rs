//! Encode text, media and stored file references as Messages content blocks.
use super::*;

/// How a request sends parts: text as text blocks, an image as an image
/// block and a PDF or text document as a document block. A stored file goes
/// by the id its upload to the Files API gave it while that upload lasts
/// past `until`, and otherwise inline. An audit names a stored file not
/// uploaded yet by its SHA-256 instead of reading it.
pub(crate) struct Sources<'a> {
    pub files: Option<&'a Files>,
    pub connection: &'a str,
    /// Milliseconds since the Unix epoch.
    pub until: u64,
    pub audit: bool,
}

impl Sources<'_> {
    /// Content blocks for parts. Blank text is not sent: the API refuses it.
    pub(super) fn blocks(&self, parts: &[Part]) -> Result<Vec<Value>, ProviderError> {
        let mut blocks = Vec::new();
        for part in parts {
            match part {
                Part::Text { text } if text.trim().is_empty() => {}
                Part::TaskPayload { .. } => {
                    return Err(ProviderError::invalid("unsupported encrypted assignment"));
                }
                Part::Text { text } => blocks.push(json!({"type":"text","text":text})),
                Part::Json { .. } | Part::ToolReference { .. } => {
                    blocks.push(json!({"type":"text","text":part.to_text()}))
                }
                Part::File(file) => match self.stored(file) {
                    Some(block) => blocks.push(block),
                    None => blocks.extend(media(part, self.files)?.map(inline)),
                },
                _ => blocks.extend(media(part, self.files)?.map(inline)),
            }
        }
        Ok(blocks)
    }

    /// A stored file's block by reference: by its upload's id, or in an
    /// audit by its SHA-256. `None` sends it inline.
    fn stored(&self, file: &FileRef) -> Option<Value> {
        let kind = kind(&file.media_type)?;
        let files = self.files?;
        let source = match files.uploaded(self.connection, file, self.until) {
            Some(id) => json!({"type":"file","file_id":id}),
            None if self.audit => json!({"type":"stored_file","sha256":file.sha256}),
            None => return None,
        };
        Some(block(kind, source, file.name.as_deref()))
    }
}

fn block(kind: Kind, source: Value, name: Option<&str>) -> Value {
    let mut block = match kind {
        Kind::Image => return json!({"type":"image","source":source}),
        Kind::Pdf | Kind::Text => json!({"type":"document","source":source}),
    };
    if let Some(name) = name {
        block["title"] = name.into();
    }
    block
}

/// Inline media as a content block; a note is a text block.
fn inline(media: Media) -> Value {
    match media {
        Media::Image { media_type, data } => block(
            Kind::Image,
            json!({"type":"base64","media_type":media_type,"data":data}),
            None,
        ),
        Media::Pdf { data, name } => block(
            Kind::Pdf,
            json!({"type":"base64","media_type":"application/pdf","data":data}),
            name.as_deref(),
        ),
        Media::Text { text, name } => block(
            Kind::Text,
            json!({"type":"text","media_type":"text/plain","data":text}),
            name.as_deref(),
        ),
        Media::Note(text) => json!({"type":"text","text":text}),
    }
}
