//! mensor on Cloudflare Workers: each mind is one Durable Object.
//!
//! A `Mind` object holds a mind, a hand of its own and that hand's files in
//! the object's own `SQLite` database. The two pass the protocol's messages in
//! memory, through [`mensor_object::Object`]. The hand's capabilities are
//! `files`, kept as rows in that database, and `fetch`. Hands elsewhere dial
//! in, over connections the platform keeps while the object is out of memory.
//!
//! The Worker in front of the objects serves the API `mensor serve` does,
//! for one mind at a time:
//!
//! - `PUT /v1/minds/{name}` makes a mind with settings of its own.
//! - `POST /v1/minds/{name}/prompt` stores a prompt. The first prompt to a
//!   name starts its mind, if none was made.
//! - `POST /v1/minds/{name}/interrupt` stops its turn.
//! - `GET /v1/minds/{name}` says what the mind is doing.
//! - `GET /v1/minds/{name}/history` and `/events` read its history, the
//!   second as server-sent events, and `/media/{at}/{index}` an image in it.
//! - `GET /v1/minds/{name}/attach` is the WebSocket hands dial, and
//!   `POST /v1/minds/{name}/release` lets one go.
//! - `POST /v1/minds/{name}/end` ends the mind, and `DELETE /v1/minds/{name}`
//!   deletes one that has ended.
//! - `DELETE /v1/tokens/{token}` revokes a token made for one mind.
//!
//! `GET /v1/minds` asks each of them: one more object, an `Index`, holds their
//! names.
//!
//! An object does its work on its alarm, so a prompt is answered before the
//! model is asked, and an object the platform stops mid-work is woken to
//! carry on from what it stored.

mod api;
mod index;
mod mind;
mod provider;
mod sql;
mod web;

use std::collections::{BTreeMap, BTreeSet};

use futures_util::{StreamExt, TryStreamExt, stream};
use serde::Serialize;
use serde_json::Value;
use worker::{Context, Date, Env, Request, RequestInit, Response, Result, console_error, event};

use mensor_api::{Access, Problem, Token};
use mensor_protocol::{DETAIL, Name};

/// The binding of the mind objects, as `wrangler.toml` names it.
const MINDS: &str = "MINDS";

/// Sends each request to the object of the mind it names.
#[event(fetch)]
async fn fetch(request: Request, env: Env, _context: Context) -> Result<Response> {
    let asked = access(&request, &env)?.and_then(|access| {
        // An object alone knows which of its mind's tokens were revoked. One
        // that has expired wakes none.
        access.good(now(), &BTreeSet::new())?;
        let route = api::route(request.method().as_ref(), &request.path())?;
        route.allows(&access)?;
        Ok((route, access))
    });
    match asked {
        Ok((route, access)) => match route.name() {
            Some(name) => reach(&env, name, request).await,
            None => list(&env, &access, &request).await,
        },
        Err(refused) => problem(&refused),
    }
}

/// Has the object of the mind `name` answer `request`.
async fn reach(env: &Env, name: &Name, request: Request) -> Result<Response> {
    let object = env.durable_object(MINDS)?.get_by_name(name.as_str())?;
    object.fetch_with_request(request).await
}

/// How many minds a list asks at once.
const ASKED_AT_ONCE: usize = 32;

/// Every mind that `request`, which has `access`, reaches and that has not
/// ended, as `mensor serve` lists them: what the object of each says of it, but
/// for its system prompt and its last turn's report. Each object is asked with
/// the request's own token, as it alone knows whether that was revoked. One
/// whose history cannot be read is left out, and logged.
async fn list(env: &Env, access: &Access, request: &Request) -> Result<Response> {
    let names = match access {
        Access::Host => index::names(env).await?,
        Access::Root { token, .. } => vec![token.mind().clone()],
    };
    let answers = names.into_iter().map(|name| async move {
        let mut url = request.url()?;
        url.set_path(&format!("/v1/minds/{name}"));
        let mut init = RequestInit::new();
        init.with_headers(request.headers().clone());
        let asked = Request::new_with_init(url.as_str(), &init)?;
        let answer = reach(env, &name, asked).await;
        let mut answer =
            answer.map_err(|error| format!("the mind {name} could not be asked: {error}"))?;
        if answer.status_code() != 200 {
            return Ok(Err((name, answer)));
        }
        answer.json::<Value>().await.map(Ok)
    });
    let mut answers = stream::iter(answers).buffered(ASKED_AT_ONCE);
    let mut minds = Vec::new();
    while let Some(answer) = answers.try_next().await? {
        match answer {
            Ok(mut mind) => {
                if let Some(mind) = mind.as_object_mut()
                    && mind.get("state").is_some_and(|state| state != "ended")
                {
                    mind.remove("system");
                    mind.remove("report");
                    minds.push(Value::Object(std::mem::take(mind)));
                }
            }
            // It has a name in the index, and did not start.
            Err((_, answer)) if answer.status_code() == 404 => {}
            // A mind's own token, revoked.
            Err((_, answer)) if !access.is_host() => return Ok(answer),
            Err((name, answer)) => {
                console_error!(
                    "the mind {name} is not listed: it answered {}",
                    answer.status_code()
                );
            }
        }
    }
    json(200, &minds)
}

/// What `request` reaches with the token it carries.
fn access(request: &Request, env: &Env) -> Result<std::result::Result<Access, Problem>> {
    let token = env
        .var("MENSOR_TOKEN")
        .ok()
        .and_then(|token| Token::new(token.to_string()));
    let mut given = BTreeMap::new();
    for name in ["authorization", "origin", "sec-fetch-site"] {
        given.insert(name, request.headers().get(name)?);
    }
    given.insert("host", request.url()?.host_str().map(str::to_owned));
    let header = |name: &str| given.get(name)?.as_deref();
    Ok(Access::of_request(token.as_ref(), header))
}

/// Now, in seconds since 1970, as a token's expiry is told.
fn now() -> u64 {
    Date::now().as_millis() / 1000
}

/// A JSON answer.
fn json<T: Serialize>(status: u16, body: &T) -> Result<Response> {
    Ok(Response::from_json(body)?.with_status(status))
}

/// A refusal, as RFC 9457 problem details.
fn problem(refused: &Problem) -> Result<Response> {
    let mut response = json(refused.status, refused)?;
    let headers = response.headers_mut();
    headers.set("content-type", Problem::CONTENT_TYPE)?;
    // A detail that no header may hold is in the body alone.
    let _ = headers.set(DETAIL, &refused.detail);
    Ok(response)
}
