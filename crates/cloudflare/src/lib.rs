//! mensor on Cloudflare Workers: each mind is one Durable Object.
//!
//! A `Mind` object holds a mind, its one hand and the hand's files in the
//! object's own `SQLite` database. Nothing dials in: the mind and the hand
//! pass the protocol's messages in memory, through
//! [`mensor_object::Object`]. The hand's capabilities are `files`, kept as
//! rows in that database, and `fetch`.
//!
//! The Worker in front of the objects serves the API `mensor serve` does,
//! for one mind at a time:
//!
//! - `POST /v1/minds/{name}/prompt` stores a prompt. The first prompt to a
//!   name starts its mind.
//! - `POST /v1/minds/{name}/interrupt` stops its turn.
//! - `GET /v1/minds/{name}` says what the mind is doing.
//! - `GET /v1/minds/{name}/history` and `/events` read its history, the
//!   second as server-sent events.
//!
//! An object does its work on its alarm, so a prompt is answered before the
//! model is asked, and an object the platform stops mid-work is woken to
//! carry on from what it stored.

mod api;
mod mind;
mod provider;
mod sql;
mod web;

use serde::Serialize;
use worker::{Context, Date, Env, Request, Response, Result, event};

use mensor_api::{Access, Problem, Token};

/// The binding of the mind objects, as `wrangler.toml` names it.
const MINDS: &str = "MINDS";

/// Sends each request to the object of the mind it names.
#[event(fetch)]
async fn fetch(request: Request, env: Env, _context: Context) -> Result<Response> {
    let url = request.url()?;
    let token = env
        .var("MENSOR_TOKEN")
        .ok()
        .and_then(|token| Token::new(token.to_string()));
    let mut given = std::collections::BTreeMap::new();
    for name in ["authorization", "origin", "sec-fetch-site"] {
        given.insert(name, request.headers().get(name)?);
    }
    given.insert("host", url.host_str().map(str::to_owned));
    let now = Date::now().as_millis() / 1000;
    match Access::of_request(
        token.as_ref(),
        now,
        |_| false,
        |name| given.get(name)?.as_deref(),
    ) {
        Ok(Access::Host) => {}
        Ok(Access::Root { .. }) => {
            return problem(&Problem::new(401, "this host takes no token for one mind"));
        }
        Err(refused) => return problem(&refused),
    }
    match api::route(request.method().as_ref(), url.path()) {
        Ok(route) => {
            let object = env
                .durable_object(MINDS)?
                .get_by_name(route.name().as_str())?;
            object.fetch_with_request(request).await
        }
        Err(refused) => problem(&refused),
    }
}

/// A JSON answer.
fn json<T: Serialize>(status: u16, body: &T) -> Result<Response> {
    Ok(Response::from_json(body)?.with_status(status))
}

/// A refusal, as RFC 9457 problem details.
fn problem(refused: &Problem) -> Result<Response> {
    let mut response = json(refused.status, refused)?;
    response
        .headers_mut()
        .set("content-type", Problem::CONTENT_TYPE)?;
    Ok(response)
}
