//! Exact UTF-8 continuation on the original cl100k_base token stream. Callers
//! choose their own budgets and word these errors for their own tools.

use std::{error::Error, fmt};

pub const TOKENIZER: &str = "cl100k_base";

fn encode(text: &str) -> Vec<u32> {
    tiktoken_rs::cl100k_base_singleton().encode_ordinary(text)
}

pub fn count_tokens(text: &str) -> usize {
    encode(text).len()
}

/// Why a page could not be cut.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PageError {
    /// The offset lies past the end of the text's `total` tokens.
    Offset { total: usize },
    /// The offset falls inside a character that spans several tokens.
    Split,
    /// The budget cannot fit the next character.
    Character,
}

impl fmt::Display for PageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Offset { total } => write!(f, "the token offset must be between 0 and {total}"),
            Self::Split => f.write_str("the token offset splits a UTF-8 character"),
            Self::Character => f.write_str("the token budget cannot fit the next character"),
        }
    }
}

impl Error for PageError {}

/// One page of text and where the next page starts.
#[derive(Debug)]
pub struct TextPage {
    pub content: String,
    pub offset: usize,
    pub next: Option<usize>,
    pub total: usize,
    pub cost: usize,
}

fn quoted_cost(text: &str) -> usize {
    let quoted = serde_json::to_string(text).expect("a string is serializable");
    count_tokens(&quoted)
}

/// Cut the page that starts `offset` tokens into `text` and whose JSON-quoted
/// form costs at most `budget` tokens.
pub fn text_page(text: &str, offset: usize, budget: usize) -> Result<TextPage, PageError> {
    let codec = tiktoken_rs::cl100k_base_singleton();
    let tokens = codec.encode_ordinary(text);
    let total = tokens.len();
    if offset > total {
        return Err(PageError::Offset { total });
    }
    if codec.decode(&tokens[..offset]).is_err() {
        return Err(PageError::Split);
    }
    let mut end = total;
    let mut content = codec
        .decode(&tokens[offset..])
        .map_err(|_| PageError::Split)?;
    let mut cost = quoted_cost(&content);
    if cost > budget {
        end = end.min(offset.saturating_add(budget.saturating_mul(3) / 4));
        loop {
            if end <= offset {
                return Err(PageError::Character);
            }
            match codec.decode(&tokens[offset..end]) {
                Ok(value) => {
                    cost = quoted_cost(&value);
                    if cost <= budget {
                        content = value;
                        break;
                    }
                    end -= ((end - offset) / 2)
                        .max(1)
                        .min(((cost - budget) / 2).max(1));
                }
                Err(_) => end -= 1,
            }
        }
    }
    Ok(TextPage {
        content,
        offset,
        next: (end < total).then_some(end),
        total,
        cost,
    })
}

/// An image's share of a request estimate, a conservative default for unmeasured images.
pub const IMAGE_TOKENS: usize = 1_600;

/// A document's share of a request estimate: a text document like any text,
/// a third of its bytes, and another, such as a PDF, a tenth of its bytes,
/// about what a PDF's pages cost as text and page images.
pub fn document_tokens(media_type: &str, size: usize) -> usize {
    if media_type.starts_with("text/") {
        size / 3
    } else {
        size / 10
    }
}
