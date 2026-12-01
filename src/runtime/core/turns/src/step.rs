//! One model step: stream a response, honour stop requests, and retry
//! transient failures under the session recovery policy.

use std::{thread, time::Duration};

use syzygy_runtime_contracts::OutputChannel;
use syzygy_session_policy::{SessionPolicy, wait_for_recovery};

use crate::{
    Error, Frame, ModelItem, ModelReply, OutputDelta, Provider, ProviderError, RequestOptions,
    TurnHost,
};

pub(crate) enum Response {
    Completed(ModelReply),
    /// The host stopped the step; the text streamed so far.
    Stopped(String),
}

/// Run one model step. Output from a failed attempt is superseded by the retry.
pub(crate) fn respond(
    provider: &dyn Provider,
    options: &RequestOptions,
    history: &[ModelItem],
    host: &mut dyn TurnHost,
) -> Result<Response, Error> {
    let mut policy = SessionPolicy::default();
    loop {
        let error = match stream(provider, options, history, host) {
            Ok(response) => return Ok(response),
            Err(error) => error,
        };
        let retry_after = error.retry_after().map(|delay| delay.as_secs_f64());
        let Some((delay, _, _)) = policy.provider_recovery(retry_after, error.is_transient(), true)
        else {
            return Err(Error::Provider(error));
        };
        policy.record_provider_recovery();
        host.retrying(Duration::from_secs_f64(delay), &error);
        wait_for_recovery(
            delay,
            || Ok::<(), Error>(()),
            || Ok(host.stop_requested()),
            |seconds| {
                thread::sleep(Duration::from_secs_f64(seconds));
                Ok(())
            },
        )?;
        if host.stop_requested() {
            return Ok(Response::Stopped(String::new()));
        }
    }
}

/// Stream one attempt. A reply whose text never streamed is shown whole.
fn stream(
    provider: &dyn Provider,
    options: &RequestOptions,
    history: &[ModelItem],
    host: &mut dyn TurnHost,
) -> Result<Response, ProviderError> {
    let mut streamed = String::new();
    for frame in provider.stream(history, options)? {
        if host.stop_requested() {
            return Ok(Response::Stopped(streamed));
        }
        match frame? {
            Frame::Delta(delta) => {
                if delta.channel == OutputChannel::Text {
                    streamed.push_str(&delta.text);
                }
                host.output(delta);
            }
            Frame::Completed(reply) => {
                if streamed.is_empty() && !reply.text.is_empty() {
                    host.output(OutputDelta {
                        channel: OutputChannel::Text,
                        text: reply.text.clone(),
                    });
                }
                return Ok(Response::Completed(reply));
            }
        }
    }
    Err(ProviderError::transient(
        "the provider stream ended before its reply completed",
    ))
}
