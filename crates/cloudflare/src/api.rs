//! The API as this worker serves it, with no I/O: which request means
//! what, and who may ask. The bodies of its requests and answers are
//! [`mensor_api`]'s, the ones `mensor serve` uses.

use mensor_api::{Access, Listed, Problem, TokenName, Writing, media_place};
use mensor_mind::Item;
use mensor_protocol::Name;

/// What a request asks of one mind's object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    /// `POST /v1/minds/{name}/prompt`
    Prompt(Name),
    /// `POST /v1/minds/{name}/interrupt`
    Interrupt(Name),
    /// `GET /v1/minds/{name}`
    Status(Name),
    /// `GET /v1/minds/{name}/history`
    History(Name),
    /// `GET /v1/minds/{name}/events`
    Events(Name),
    /// `GET /v1/minds/{name}/media/{at}/{index}`
    Media(Name, (u64, usize)),
    /// `GET /v1/minds/{name}/attach`
    Attach(Name),
    /// `POST /v1/minds/{name}/release`
    Release(Name),
    /// `DELETE /v1/tokens/{token}`, of the token's mind.
    Revoke(TokenName),
}

impl Route {
    /// The mind asked about.
    pub(crate) fn name(&self) -> &Name {
        match self {
            Self::Prompt(name)
            | Self::Interrupt(name)
            | Self::Status(name)
            | Self::History(name)
            | Self::Events(name)
            | Self::Media(name, _)
            | Self::Attach(name)
            | Self::Release(name) => name,
            Self::Revoke(token) => token.mind(),
        }
    }

    /// Whether `access` reaches what is asked, or the problem it is refused with.
    pub(crate) fn allows(&self, access: &Access) -> Result<(), Problem> {
        let why = match self {
            Self::Revoke(_) if !access.is_host() => {
                "only the host's own token revokes one".to_owned()
            }
            _ if !access.reaches(self.name()) => {
                format!("this token does not reach the mind {}", self.name())
            }
            _ => return Ok(()),
        };
        Err(Problem::new(403, why))
    }
}

/// Reads a request's method and path.
pub(crate) fn route(method: &str, path: &str) -> Result<Route, Problem> {
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let (name, rest) = match parts[..] {
        ["v1", "minds"] => {
            return Err(Problem::new(
                501,
                "each mind is an object of its own, and none of them lists the others",
            ));
        }
        ["v1", "minds", name, ref rest @ ..] => (name, rest),
        ["v1", "tokens", token] if method == "DELETE" => {
            let token = token.parse::<TokenName>();
            return token
                .map(Route::Revoke)
                .map_err(|error| Problem::new(400, error.to_string()));
        }
        _ => return Err(Problem::new(404, format!("nothing is served at {path}"))),
    };
    let name = Name::new(name).map_err(|error| Problem::new(404, error.to_string()))?;
    let (allowed, route) = match rest {
        [] => ("GET", Route::Status(name)),
        ["prompt"] => ("POST", Route::Prompt(name)),
        ["interrupt"] => ("POST", Route::Interrupt(name)),
        ["history"] => ("GET", Route::History(name)),
        ["events"] => ("GET", Route::Events(name)),
        ["media", at, index] => ("GET", Route::Media(name, media_place(at, index)?)),
        ["attach"] => ("GET", Route::Attach(name)),
        ["release"] => ("POST", Route::Release(name)),
        _ => return Err(Problem::new(404, format!("nothing is served at {path}"))),
    };
    if method == allowed {
        Ok(route)
    } else {
        Err(Problem::new(405, format!("{path} takes {allowed}")))
    }
}

/// One item as a server-sent event whose id is the item's index, its
/// images described and not carried: [`Listed`].
pub(crate) fn event(index: u64, item: &Item) -> Vec<u8> {
    let data = serde_json::to_string(&Listed(item)).unwrap_or_else(|_| "null".into());
    format!("id: {index}\ndata: {data}\n\n").into_bytes()
}

/// Text a model is writing, as a server-sent event with no id.
pub(crate) fn writing(at: u64, text: &str) -> Vec<u8> {
    let data = serde_json::to_string(&Writing { at, text }).unwrap_or_else(|_| "null".into());
    format!("event: {}\ndata: {data}\n\n", Writing::EVENT).into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(name: &str) -> Name {
        Name::new(name).unwrap()
    }

    #[test]
    fn each_path_is_one_question_about_one_mind() {
        assert_eq!(route("GET", "/v1/minds/a1"), Ok(Route::Status(name("a1"))));
        assert_eq!(
            route("POST", "/v1/minds/a1/prompt"),
            Ok(Route::Prompt(name("a1")))
        );
        assert_eq!(
            route("POST", "/v1/minds/a1/interrupt"),
            Ok(Route::Interrupt(name("a1")))
        );
        assert_eq!(
            route("GET", "/v1/minds/a1/history"),
            Ok(Route::History(name("a1")))
        );
        assert_eq!(
            route("GET", "/v1/minds/a1/events/"),
            Ok(Route::Events(name("a1")))
        );
        assert_eq!(
            route("GET", "/v1/minds/a1/media/4/0"),
            Ok(Route::Media(name("a1"), (4, 0)))
        );
        assert_eq!(
            route("GET", "/v1/minds/a1/attach"),
            Ok(Route::Attach(name("a1")))
        );
        assert_eq!(
            route("POST", "/v1/minds/a1/release"),
            Ok(Route::Release(name("a1")))
        );
        // A token is its mind's to know of.
        let revoke = route("DELETE", "/v1/tokens/a1.3fa9c21b").unwrap();
        assert_eq!(revoke.name(), &name("a1"));
    }

    #[test]
    fn what_is_not_served_says_why() {
        let status = |method, path| route(method, path).unwrap_err().status;
        assert_eq!(status("GET", "/v1/minds"), 501);
        assert_eq!(status("GET", "/"), 404);
        assert_eq!(status("GET", "/v1/minds/a1/files"), 404);
        assert_eq!(status("GET", "/v1/minds/not a name"), 404);
        assert_eq!(status("GET", "/v1/minds/a1/prompt"), 405);
        assert_eq!(status("POST", "/v1/minds/a1"), 405);
    }

    #[test]
    fn an_event_carries_its_items_index() {
        let item = Item::Paused {
            reason: "forked".into(),
        };
        assert_eq!(
            String::from_utf8(event(7, &item)).unwrap(),
            "id: 7\ndata: {\"type\":\"paused\",\"reason\":\"forked\"}\n\n"
        );
        assert_eq!(
            String::from_utf8(writing(3, "lo")).unwrap(),
            "event: writing\ndata: {\"at\":3,\"text\":\"lo\"}\n\n"
        );
    }
}
