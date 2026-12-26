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
//! - `POST /v1/minds/{name}/prompt` stores a prompt. The first prompt to a
//!   name starts its mind.
//! - `POST /v1/minds/{name}/interrupt` stops its turn.
//! - `GET /v1/minds/{name}` says what the mind is doing.
//! - `GET /v1/minds/{name}/history` and `/events` read its history, the
//!   second as server-sent events, and `/media/{at}/{index}` an image in it.
//! - `GET /v1/minds/{name}/attach` is the WebSocket hands dial, and
//!   `POST /v1/minds/{name}/release` lets one go.
//! - `DELETE /v1/tokens/{token}` revokes a token made for one mind.
//!
//! An object does its work on its alarm, so a prompt is answered before the
//! model is asked, and an object the platform stops mid-work is woken to
//! carry on from what it stored.

mod api;
mod mind;
mod provider;
mod sql;
mod web;

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use worker::{Context, Date, Env, Request, Response, Result, event};

use mensor_api::{Access, Problem, Token};
use mensor_protocol::DETAIL;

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
        Ok(route)
    });
    match asked {
        Ok(route) => {
            let object = env
                .durable_object(MINDS)?
                .get_by_name(route.name().as_str())?;
            object.fetch_with_request(request).await
        }
        Err(refused) => problem(&refused),
    }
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
