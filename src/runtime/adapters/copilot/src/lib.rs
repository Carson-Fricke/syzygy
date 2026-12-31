//! GitHub Copilot through its API, with a GitHub device-flow grant owned by
//! Syzygy.
//!
//! The account's `/models` response selects each model's wire from its
//! `supported_endpoints`. Requests carry GitHub Copilot's auth and client
//! headers over the existing Chat Completions, Messages or Responses codec.

mod account;
mod catalog;
mod decode;
mod http;

pub use account::{DeviceLogin, Endpoints, Store, scope, sign_in, sign_out};
pub use catalog::{CopilotModel, cached as cached_model};

use std::time::Duration;

use reqwest::{Client, Url, header};
use serde_json::Value;
use syzygy_provider_http::endpoint;
use syzygy_provider_projection::ToolNames;
use syzygy_runtime_contracts::model::{
    Account, Body, Cancellation, Codec, Dialect, EventStream, ModelItem, Prepared, ProviderBinding,
    ProviderError, ProviderModel, RequestOptions, Response, Support, Transport, WireContract,
    WireKind,
};

use account::{API_VERSION, USER_AGENT};
use http::LABEL;

const REPLAY_PROVIDER: &str = "github-copilot";

impl Store {
    pub fn models(&self) -> Result<Vec<CopilotModel>, ProviderError> {
        let grant = self.grant()?;
        let client = self.client()?;
        catalog::fetch(&client, &self.endpoints().api, &grant.access_token)
    }

    pub fn model(&self, name: &str) -> Result<CopilotModel, ProviderError> {
        if let Some(model) = catalog::cached(name) {
            return Ok(model);
        }
        self.models()?
            .into_iter()
            .find(|model| model.served.id == name)
            .ok_or_else(|| ProviderError::invalid(format!("GitHub Copilot does not list {name}")))
    }

    pub fn transport(&self, model: &str, chat: Option<&str>) -> Result<Copilot, ProviderError> {
        let grant = self.grant()?;
        let listed = self.model(model)?;
        Copilot::new(listed, grant, chat, &self.endpoints().api)
    }
}

/// What every GitHub Copilot wire contract is.
pub fn contract(wire: &WireKind) -> Option<WireContract> {
    match wire {
        WireKind::AnthropicMessages => Some(syzygy_codec_messages::contract(false)),
        WireKind::OpenAiResponses => Some(syzygy_codec_responses::Protocol::Standard.contract()),
        WireKind::ChatCompletions(Dialect::Plain) => {
            Some(syzygy_codec_chat_completions::contract(Dialect::Plain))
        }
        _ => None,
    }
}

/// The GitHub Copilot transport for one model and one account grant.
pub struct Copilot {
    http: Client,
    scope: String,
    model: CopilotModel,
    endpoint: Url,
    chat: Option<String>,
}

impl Copilot {
    fn new(
        model: CopilotModel,
        grant: account::Grant,
        chat: Option<&str>,
        api: &str,
    ) -> Result<Self, ProviderError> {
        if grant.access_token.trim().is_empty() {
            return Err(ProviderError::auth(
                "GitHub Copilot is not connected; run `syzygy login --provider github-copilot` \
                 to sign in",
            ));
        }
        let path = match model.wire {
            WireKind::AnthropicMessages => "v1/messages",
            WireKind::OpenAiResponses => "responses",
            WireKind::ChatCompletions(_) => "chat/completions",
            _ => {
                return Err(ProviderError::invalid(
                    "GitHub Copilot uses an unsupported wire",
                ));
            }
        };
        let endpoint = endpoint(api, path, LABEL)?;
        let mut authorization =
            header::HeaderValue::from_str(&format!("Bearer {}", grant.access_token))
                .map_err(|_| ProviderError::auth("invalid GitHub Copilot token"))?;
        authorization.set_sensitive(true);
        let mut headers = header::HeaderMap::new();
        headers.insert(header::AUTHORIZATION, authorization);
        headers.insert(
            "x-github-api-version",
            header::HeaderValue::from_static(API_VERSION),
        );
        headers.insert(
            header::USER_AGENT,
            header::HeaderValue::from_static(USER_AGENT),
        );
        let http = syzygy_provider_http::client(Duration::from_secs(15), Duration::from_secs(300))
            .default_headers(headers)
            .build()
            .map_err(|_| ProviderError::invalid("could not build the GitHub Copilot client"))?;
        Ok(Self {
            http,
            scope: grant.scope,
            model,
            endpoint,
            chat: chat.map(str::to_owned),
        })
    }

    fn post(
        &self,
        payload: String,
        cancellation: Option<&Cancellation>,
    ) -> Result<Response, ProviderError> {
        let (agent, vision) = request_context(&self.model.wire, &payload);
        let client = &self.http;
        let endpoint = &self.endpoint;
        let chat = self.chat.as_deref();
        let wire = &self.model.wire;
        let build = || {
            let mut request = client
                .post(endpoint.clone())
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, "text/event-stream")
                .header("openai-intent", "conversation-edits")
                .header("x-initiator", if agent { "agent" } else { "user" });
            if let Some(chat) = chat {
                request = request.header("x-interaction-id", chat);
            }
            if vision {
                request = request.header("copilot-vision-request", "true");
            }
            if matches!(wire, WireKind::AnthropicMessages) {
                request = request
                    .header("anthropic-version", "2023-06-01")
                    .header("anthropic-beta", "interleaved-thinking-2025-05-14");
            }
            request.body(payload.clone())
        };
        syzygy_provider_http::deliver(build, cancellation, LABEL)
    }
}

fn request_context(wire: &WireKind, payload: &str) -> (bool, bool) {
    let Ok(value) = serde_json::from_str::<Value>(payload) else {
        return (false, false);
    };
    match wire {
        WireKind::ChatCompletions(_) => {
            let messages = value["messages"].as_array();
            let vision = messages.is_some_and(|messages| {
                messages.iter().any(|message| {
                    message["content"].as_array().is_some_and(|blocks| {
                        blocks
                            .iter()
                            .any(|block| block["type"].as_str() == Some("image_url"))
                    })
                })
            });
            let agent = messages
                .and_then(|messages| messages.last())
                .is_some_and(|last| last["role"].as_str() != Some("user"));
            (agent, vision)
        }
        WireKind::AnthropicMessages => {
            let messages = value["messages"].as_array();
            let vision = messages.is_some_and(|messages| {
                messages
                    .iter()
                    .any(|message| content_has_image(&message["content"]))
            });
            let agent = messages
                .and_then(|messages| messages.last())
                .is_some_and(|last| {
                    let has_text = last["content"].as_array().is_some_and(|blocks| {
                        blocks
                            .iter()
                            .any(|block| block["type"].as_str() != Some("tool_result"))
                    });
                    !(last["role"].as_str() == Some("user") && has_text)
                });
            (agent, vision)
        }
        WireKind::OpenAiResponses => {
            let input = value["input"].as_array();
            let vision = input.is_some_and(|input| {
                input.iter().any(|item| {
                    item["content"].as_array().is_some_and(|blocks| {
                        blocks
                            .iter()
                            .any(|block| block["type"].as_str() == Some("input_image"))
                    })
                })
            });
            let agent = input
                .and_then(|input| input.last())
                .is_some_and(|last| last["role"].as_str() != Some("user"));
            (agent, vision)
        }
        _ => (false, false),
    }
}

fn content_has_image(content: &Value) -> bool {
    let Some(blocks) = content.as_array() else {
        return false;
    };
    blocks.iter().any(|block| {
        block["type"].as_str() == Some("image")
            || (block["type"].as_str() == Some("tool_result")
                && block["content"].as_array().is_some_and(|nested| {
                    nested
                        .iter()
                        .any(|inner| inner["type"].as_str() == Some("image"))
                }))
    })
}

struct CopilotCodec<'a> {
    transport: &'a Copilot,
}

impl Codec for CopilotCodec<'_> {
    fn contract(&self) -> Option<WireContract> {
        contract(&self.transport.model.wire)
    }

    fn render(&self, request: &Prepared<'_>, model: &ProviderModel) -> Result<Body, ProviderError> {
        match self.transport.model.wire.clone() {
            WireKind::AnthropicMessages => {
                let format = syzygy_codec_messages::Format {
                    replay_provider: REPLAY_PROVIDER,
                    tool_names: ToolNames::Namespaced,
                    output_limit: self.transport.model.served.output_limit,
                    default_reasoning: self.transport.model.served.default_reasoning.clone(),
                    billing_header: None,
                };
                let sources = syzygy_codec_messages::Sources {
                    files: request.options.files.as_ref(),
                    connection: &request.binding.account,
                    until: 0,
                    audit: false,
                };
                let (catalog, body) = syzygy_codec_messages::prepare(
                    &model.id,
                    format,
                    request.history,
                    request.options,
                    &sources,
                )?;
                let payload = body.to_string();
                Ok(Body::new(request, payload, move |response| {
                    decode::messages_stream(response, catalog)
                }))
            }
            WireKind::OpenAiResponses => {
                let format = syzygy_codec_responses::Format {
                    replay_provider: REPLAY_PROVIDER,
                    protocol: syzygy_codec_responses::Protocol::Standard,
                    parallel_tool_calls: true,
                    reasoning_summary: Some("auto"),
                    prompt_cache_key: self.transport.chat.as_deref(),
                    encrypted_reasoning: true,
                    verbosity: None,
                };
                let (_, body) = syzygy_codec_responses::render(
                    &model.id,
                    &request.binding.account,
                    request.history,
                    request.options,
                    format,
                )?;
                let binding = request.binding.clone();
                let assignments = request.options.presentation.assignment_tools.clone();
                Ok(Body::json(request, body, move |response| {
                    decode::responses_stream(response, binding, assignments)
                }))
            }
            WireKind::ChatCompletions(_) => {
                let format = syzygy_codec_chat_completions::Format {
                    dialect: Dialect::Plain,
                    tool_names: ToolNames::Namespaced,
                    upstream: None,
                    replay_provider: REPLAY_PROVIDER,
                };
                let (catalog, body) = syzygy_codec_chat_completions::prepare(
                    &model.id,
                    &request.binding.account,
                    format,
                    request.history,
                    request.options,
                )?;
                Ok(Body::new(request, body, move |response| {
                    decode::chat_stream(response, catalog)
                }))
            }
            _ => Err(ProviderError::invalid(
                "GitHub Copilot uses an unsupported wire",
            )),
        }
    }
}

impl Transport for Copilot {
    fn connection(&self) -> &str {
        &self.scope
    }

    fn wire(&self) -> WireKind {
        self.model.wire.clone()
    }

    fn model_id(&self) -> Option<&str> {
        Some(&self.model.served.id)
    }

    fn support(&self) -> Support {
        self.model.served.support.clone()
    }

    fn codec(&self) -> Box<dyn Codec + '_> {
        Box::new(CopilotCodec { transport: self })
    }

    fn send(&self, body: Body, account: &Account) -> Result<EventStream, ProviderError> {
        if account.fingerprint != self.scope {
            return Err(ProviderError::auth("the GitHub Copilot account changed"));
        }
        body.deliver(account, |payload, cancellation| {
            self.post(payload, cancellation)
        })
    }

    fn audit(&self, history: &[ModelItem], options: &RequestOptions) -> Option<Value> {
        let binding = ProviderBinding {
            provider: REPLAY_PROVIDER.into(),
            account: self.scope.clone(),
            model_id: self.model.served.id.clone(),
        };
        let request = Prepared {
            history,
            options,
            binding: &binding,
        };
        let row = ProviderModel {
            model: self.model.served.id.clone(),
            id: self.model.served.id.clone(),
            wire: self.model.wire.clone(),
            contract: contract(&self.model.wire),
            support: self.model.served.support.clone(),
        };
        let body = CopilotCodec { transport: self }
            .render(&request, &row)
            .ok()?;
        match body {
            Body::Encoded(encoded) => serde_json::from_str(&encoded.payload).ok(),
            Body::Json(encoded) => Some(encoded.payload),
            Body::Session(_) => None,
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/provider.rs"]
mod tests;
