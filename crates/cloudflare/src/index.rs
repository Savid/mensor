//! The names of the worker's minds, in one object of their own.
//!
//! The platform does not say which objects it holds, so each mind's object adds
//! its name here before the mind starts, and takes it out once the mind has
//! ended. A name may be here and its mind not have started, or have ended, as
//! when the object was stopped between the two: what a mind is doing, its object
//! alone says.

use mensor_protocol::Name;
use worker::wasm_bindgen;
use worker::{
    DurableObject, Env, Method, Request, Response, Result, SqlStorageValue, State, Stub,
    console_error, durable_object,
};

/// The binding of the index, as `wrangler.toml` names it, and the one object of
/// it there is.
const INDEX: &str = "INDEX";

/// The names of the minds that may be live. Only this worker's own objects reach
/// it: `PUT` and `DELETE` of a path that is a name, and `GET`.
#[durable_object]
pub(crate) struct Index {
    state: State,
}

impl DurableObject for Index {
    fn new(state: State, _env: Env) -> Self {
        let made = state.storage().sql().exec(
            "CREATE TABLE IF NOT EXISTS minds (name TEXT PRIMARY KEY) WITHOUT ROWID",
            None,
        );
        if let Err(error) = made {
            console_error!("the index's table could not be made: {error}");
        }
        Self { state }
    }

    async fn fetch(&self, request: Request) -> Result<Response> {
        let sql = self.state.storage().sql();
        let path = request.path();
        let name = || vec![SqlStorageValue::from(path.trim_matches('/').to_owned())];
        match request.method() {
            Method::Put => sql.exec("INSERT OR IGNORE INTO minds (name) VALUES (?)", name())?,
            Method::Delete => sql.exec("DELETE FROM minds WHERE name = ?", name())?,
            _ => {
                let rows = sql.exec("SELECT name FROM minds ORDER BY name", None)?;
                let names = rows.raw().map(|row| match row?.pop() {
                    Some(SqlStorageValue::String(name)) => Ok(name),
                    other => Err(format!("a name was {other:?}").into()),
                });
                return Response::from_json(&names.collect::<Result<Vec<String>>>()?);
            }
        };
        Response::empty()
    }
}

fn index(env: &Env) -> Result<Stub> {
    env.durable_object(INDEX)?.get_by_name("index")
}

async fn ask(env: &Env, method: Method, path: &str) -> Result<Response> {
    let request = Request::new(&format!("https://index/{path}"), method)?;
    let response = index(env)?.fetch_with_request(request).await?;
    if response.status_code() == 200 {
        return Ok(response);
    }
    Err(format!("the index answered {}", response.status_code()).into())
}

/// Adds `name`, whose mind is about to start.
pub(crate) async fn add(env: &Env, name: &Name) -> Result<()> {
    ask(env, Method::Put, name.as_str()).await.map(drop)
}

/// Takes `name` out, whose mind has ended.
pub(crate) async fn remove(env: &Env, name: &Name) -> Result<()> {
    ask(env, Method::Delete, name.as_str()).await.map(drop)
}

/// The names of the minds that may be live, in order.
pub(crate) async fn names(env: &Env) -> Result<Vec<Name>> {
    ask(env, Method::Get, "").await?.json().await
}
