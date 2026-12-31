//! Serialize request snapshots and estimate their text and media costs.
use super::*;

/// Everything a request sends, as JSON, and the tokens its images,
/// documents and files count for. Without `bytes`, their bytes are left
/// out.
fn request(history: &[ModelItem], options: &RequestOptions, bytes: bool) -> (String, usize) {
    let mut media = 0;
    let items: Vec<Value> = history
        .iter()
        .map(|item| match item {
            ModelItem::Developer(text) => json!({"developer": text}),
            ModelItem::Reasoning(effort) => json!({"reasoning": effort}),
            ModelItem::Agent {
                author,
                recipient,
                parts,
                ..
            } => {
                let mut parts = json!(parts);
                media += elide(parts.as_array_mut(), bytes);
                json!({"agent_message":{"author":author,"recipient":recipient,"content":parts}})
            }
            ModelItem::User(parts) => {
                let mut parts = json!(parts);
                media += elide(parts.as_array_mut(), bytes);
                json!({"user": parts})
            }
            ModelItem::Assistant { reply, results } => {
                let mut results = json!(results);
                for result in results.as_array_mut().into_iter().flatten() {
                    let parts = result.pointer_mut("/output/parts");
                    media += elide(parts.and_then(Value::as_array_mut), bytes);
                }
                json!({"assistant": reply, "results": results})
            }
        })
        .collect();
    let mut request = json!({
        "items": null,
        "instructions": options.instructions,
        "tools": options.tools,
        "tool_choice": options.tool_choice,
        "max_output_tokens": options.max_output_tokens,
        "output_format": options.output_format.as_ref().map(|format| format!("{format:?}")),
        "reasoning_effort": options.reasoning_effort,
        "provider_tools":options.provider_tools,
        "context_management":options.context_management,
    });
    request["items"] = Value::Array(items);
    if options.fast {
        request["fast"] = true.into();
    }
    (request.to_string(), media)
}

/// The tokens serialized parts' images, documents and files count for,
/// leaving out inline bytes unless `keep`.
fn elide(parts: Option<&mut Vec<Value>>, keep: bool) -> usize {
    let mut tokens = 0;
    for part in parts.into_iter().flatten() {
        let media_type = part["media_type"].as_str().unwrap_or_default().to_owned();
        tokens += match part["type"].as_str() {
            Some("image") => IMAGE_TOKENS,
            Some("document") => {
                let encoded = part["data"].as_str().map_or(0, str::len);
                document_tokens(&media_type, encoded / 4 * 3)
            }
            Some("file") if media_type.starts_with("image/") => IMAGE_TOKENS,
            Some("file") => {
                let size = part["size"].as_u64().unwrap_or_default();
                document_tokens(&media_type, usize::try_from(size).unwrap_or(usize::MAX))
            }
            _ => continue,
        };
        if !keep && let Value::Object(fields) = part {
            fields.remove("data");
        }
    }
    tokens
}

/// Use the same serialized request for the digest and the token estimate.
/// Inline media needs a second encoding with its payloads elided.
pub(crate) struct Measurement {
    pub snapshot: String,
    pub usage: usize,
}
pub(crate) fn measure(
    host: Option<&dyn Host>,
    history: &[ModelItem],
    options: &RequestOptions,
) -> Measurement {
    let (text, media) = request(history, options, true);
    let snapshot = format!("sha256:{:x}", Sha256::digest(text.as_bytes()));
    let usage = host.map_or(0, |host| {
        if media == 0 {
            host.estimate_tokens(&text)
        } else {
            estimate(host, history, options)
        }
    });
    Measurement { snapshot, usage }
}

/// The approximate size of everything a request sends: its instructions,
/// tools, history and native replay evidence, with each image counted by
/// [`IMAGE_TOKENS`] and each document or file by its size, rather than
/// their bytes as text.
pub(crate) fn estimate(host: &dyn Host, history: &[ModelItem], options: &RequestOptions) -> usize {
    let (request, media) = request(history, options, false);
    host.estimate_tokens(&request) + media
}
