//! A model, asked with the platform's `fetch`.
//!
//! [`mensor_model`] decides what to send and what an answer means. This is
//! the sending, and the reading of an answer as it streams.

use std::time::Duration;

use futures_util::StreamExt;
use futures_util::future::{Either, select};
use mensor_mind::{ModelError, ModelReply, ModelRequest, Offered};
use mensor_model::{Answer, Api, BODY_END, Config, Exchange, Next};
use mensor_object::Model;
use worker::wasm_bindgen::JsValue;
use worker::{
    AbortController, Delay, Env, Fetch, Headers, Method, Request, RequestInit, RequestRedirect,
    console_warn,
};

/// How long one request to the model may take. It is shorter than a
/// server allows, because the platform bounds how long an object's alarm
/// runs.
pub(crate) const TIMEOUT: Duration = Duration::from_mins(4);

/// A model the worker offers: its name, and how it is asked, or the reason it
/// cannot be.
type Offer = (String, Result<Config, ModelError>);

/// The models the worker offers, each behind an HTTP API, its own first.
pub(crate) struct Provider<W> {
    offers: Vec<Offer>,
    /// Told the text of a reply as the model writes it: the `seen` of the
    /// request it answers, how many bytes of the text came before, and the
    /// next piece.
    wrote: W,
}

/// The models `var` describes: `MENSOR_MODEL`, Claude Opus 5.5 unless set, and
/// the comma list `MENSOR_MODELS`, each with its API if it says one. As
/// `mensor serve --effort` does, `MENSOR_EFFORT` goes to the first and to those
/// behind its API. What that host refuses to start with is why a model cannot be
/// asked here: an effort its API does not take, or a name that is there twice.
fn offers(var: impl Fn(&str) -> Option<String>) -> Vec<Offer> {
    let own = var("MENSOR_MODEL").unwrap_or_else(|| "claude-opus-5-5".into());
    let more = var("MENSOR_MODELS").unwrap_or_default();
    let more = more.split(',').map(str::trim);
    let more = more.filter(|named| !named.is_empty());
    let effort = var("MENSOR_EFFORT").filter(|effort| !effort.is_empty());
    let mut offers: Vec<Offer> = Vec::new();
    for named in std::iter::once(own.as_str()).chain(more) {
        let name = Api::named(named).1;
        if let Some((_, twice)) = offers.iter_mut().find(|(other, _)| other == name) {
            *twice = Err(ModelError::new(format!("{name} is offered twice")));
            continue;
        }
        let config = Config::from_vars(named, &var).and_then(|mut config| {
            let own = offers.first().map(|(_, own)| own.as_ref());
            if own.is_none_or(|own| own.is_ok_and(|own| own.api == config.api)) {
                config.effort.clone_from(&effort);
            }
            let taken = config.api.efforts().zip(config.effort.as_deref());
            if let Some((taken, effort)) = taken.filter(|(taken, effort)| !taken.contains(effort)) {
                let taken = taken.join(", ");
                let why = format!("MENSOR_EFFORT {effort} is not one its API takes: {taken}");
                return Err(ModelError::new(why));
            }
            config.fallbacks = var("MENSOR_FALLBACKS").as_deref() != Some("off");
            Ok(config)
        });
        offers.push((name.to_owned(), config));
    }
    offers
}

fn var(env: &Env) -> impl Fn(&str) -> Option<String> {
    |name| env.var(name).ok().map(|value| value.to_string())
}

/// The models a mind may be made with, the worker's own first.
pub(crate) fn offered(env: &Env) -> Vec<Offered> {
    let offers = offers(var(env)).into_iter();
    let offered = offers.map(|(name, config)| Offered {
        name,
        efforts: config.ok().and_then(|config| config.api.efforts()),
    });
    offered.collect()
}

/// Why `model`, one of those offered, cannot be asked, such as for want of a
/// credential.
pub(crate) fn unaskable(env: &Env, model: &str) -> Option<ModelError> {
    let offer = offers(var(env)).into_iter().find(|(name, _)| name == model);
    offer.and_then(|(_, config)| config.err())
}

impl<W: Fn(u64, u64, &str)> Provider<W> {
    /// The models the object's variables and secrets describe.
    pub(crate) fn from_env(env: &Env, wrote: W) -> Self {
        let offers = offers(var(env));
        Self { offers, wrote }
    }
}

impl<W: Fn(u64, u64, &str)> Model for Provider<W> {
    async fn ask(&self, request: &ModelRequest) -> Result<ModelReply, ModelError> {
        let asked = request.model.as_deref();
        let offer = self.offers.iter().find(|(name, _)| asked == Some(name));
        let (_, config) = offer.unwrap_or(&self.offers[0]);
        let config = config.as_ref().map_err(Clone::clone)?;
        let mut exchange = Exchange::new(config, request);
        // A summary is no reply, so nobody is told it is being written.
        let mut wrote = |at: u64, text: &str| {
            if !request.text_only {
                (self.wrote)(request.seen, at, text);
            }
        };
        loop {
            let answer = send(&exchange, &mut wrote).await;
            match exchange.answered(answer) {
                Next::Done(done) => return done,
                Next::Again { wait, why } => {
                    console_warn!("the model request failed, trying again: {why}");
                    Delay::from(wait).await;
                }
            }
        }
    }
}

/// Sends one request and reads what comes back, a stream of events as it
/// arrives and anything else whole. It gives up after [`TIMEOUT`], and has
/// none of [`Config`]'s limits.
async fn send(exchange: &Exchange<'_>, wrote: &mut dyn FnMut(u64, &str)) -> Answer {
    let post = exchange.post();
    let controller = AbortController::default();
    let signal = controller.signal();
    // Ends the request whenever this returns or is dropped: after a
    // timeout, and when the request is given up.
    let _aborts = Aborts(Some(controller));
    let answered = std::pin::pin!(async {
        let headers = Headers::new();
        headers.set("content-type", "application/json")?;
        for (name, value) in &post.headers {
            headers.set(name, value)?;
        }
        let mut init = RequestInit::new();
        // Followed, a redirect would take the credential and the
        // conversation wherever it says.
        init.with_method(Method::Post)
            .with_redirect(RequestRedirect::Manual)
            .with_headers(headers)
            .with_body(Some(JsValue::from_str(&post.body)));
        let request = Request::new_with_init(&post.url, &init)?;
        let mut response = Fetch::Request(request).send_with_signal(&signal).await?;
        let status = response.status_code();
        let retry_after = response.headers().get("retry-after")?;
        let should_retry = response.headers().get("x-should-retry")?;
        let request_id = match response.headers().get("request-id")? {
            Some(id) => Some(id),
            None => response.headers().get("x-request-id")?,
        };
        let kind = response.headers().get("content-type")?.unwrap_or_default();
        let body = if (200..300).contains(&status) && kind.starts_with("text/event-stream") {
            let mut reading = exchange.reading();
            let mut stream = std::pin::pin!(response.stream()?);
            let mut broke = None;
            while let Some(bytes) = stream.next().await {
                match bytes {
                    Ok(bytes) => {
                        reading.read(&bytes, wrote);
                        if reading.ended() {
                            let rest = async { while let Some(Ok(_)) = stream.next().await {} };
                            let end = Delay::from(BODY_END);
                            select(std::pin::pin!(rest), std::pin::pin!(end)).await;
                            break;
                        }
                        broke = reading.overlong();
                        if broke.is_some() {
                            break;
                        }
                    }
                    Err(error) => {
                        broke = Some(error.to_string());
                        break;
                    }
                }
            }
            match reading.finish(broke) {
                Ok(body) => body,
                Err(lost) => return Ok(lost),
            }
        } else {
            response.text().await?
        };
        Ok::<_, worker::Error>(Answer::Response {
            status,
            retry_after,
            should_retry,
            request_id,
            body,
        })
    });
    let waited = std::pin::pin!(Delay::from(TIMEOUT));
    match select(answered, waited).await {
        Either::Left((Ok(answer), _)) => answer,
        Either::Left((Err(error), _)) => Answer::Unreachable(error.to_string()),
        // The model may be answering still, and the request billed.
        Either::Right(((), _)) => {
            Answer::BrokeOff(format!("no answer in {} seconds", TIMEOUT.as_secs()))
        }
    }
}

/// Aborts its request when dropped: a request given up, whose future is
/// dropped unfinished, is not left to go on. Aborting one that has ended does
/// nothing.
pub(crate) struct Aborts(pub(crate) Option<AbortController>);

impl Drop for Aborts {
    fn drop(&mut self) {
        if let Some(controller) = self.0.take() {
            controller.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each model offered, with its effort or why it cannot be asked.
    fn offered(models: &str, effort: &str) -> Vec<(String, Result<Option<String>, String>)> {
        let offers = offers(|name| match name {
            "ANTHROPIC_API_KEY" | "OPENAI_API_KEY" => Some("key".into()),
            "MENSOR_MODELS" => Some(models.into()),
            "MENSOR_EFFORT" => Some(effort.into()),
            _ => None,
        });
        let offers = offers.into_iter().map(|(name, config)| {
            let effort = config.map(|config| config.effort);
            (name, effort.map_err(|error| error.to_string()))
        });
        offers.collect()
    }

    #[test]
    fn the_workers_effort_goes_to_the_models_behind_its_own_api() {
        let offered = offered("claude-haiku-5-5, responses:gpt-6.2", "max");
        let max = Ok(Some("max".to_owned()));
        let expected = [
            ("claude-opus-5-5".to_owned(), max.clone()),
            ("claude-haiku-5-5".to_owned(), max),
            ("gpt-6.2".to_owned(), Ok(None)),
        ];
        assert_eq!(offered, expected);
    }

    #[test]
    fn a_model_a_host_would_not_start_with_is_not_asked() {
        let twice = offered("messages:shared,responses:shared", "");
        assert_eq!(twice.len(), 2);
        assert_eq!(twice[1].1, Err("shared is offered twice".into()));
        let [own, other] = &offered("responses:gpt-6.2", "none")[..] else {
            panic!("two are offered");
        };
        let why = "MENSOR_EFFORT none is not one its API takes: low, medium, high, xhigh, max";
        assert_eq!(own.1, Err(why.into()));
        assert_eq!(other.1, Ok(None));
    }
}
