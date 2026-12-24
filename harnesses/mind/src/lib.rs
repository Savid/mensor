//! mind-harness: mensor minds behind the harness contract, over their HTTP API. It lists the minds a token reaches,
//! asks one and waits for the turn that prompt starts, reads its history and interrupts it.

#![forbid(unsafe_code)]

use std::path::Path;

use harness_kit::{Args, Field, Harness, Reason, Reply, Sessions, Spec};
use minds_client::api::{Api, NO_TOKEN};
use minds_client::{Client, named};

/// The host asked unless the policy names another.
pub const URL: &str = "http://127.0.0.1:7878";

/// The harness: a host's minds, and the prompts this session gave them.
pub struct Minds {
    client: Client,
    /// The mind a command acts on when it names none.
    mind: Option<String>,
}

impl Harness for Minds {
    const NAME: &'static str = "mind-harness";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const ABOUT: &'static str = "mensor minds, each a model with hands that works through prompts: list them, ask \
one and wait for its answer, read its history and interrupt it.";
    const STOPS: &'static str = "End this session with the host. Every mind carries on.";

    fn commands() -> Vec<Spec> {
        minds_client::commands(
            "List the minds the token reaches, with their state, hands and length.",
            || {
                Field::line(
                    "mind",
                    "The mind's name; the policy's `default_mind` if not given.",
                    1,
                    64,
                )
            },
        )
    }

    fn policy_spec() -> Spec {
        Spec::new(
            "policy",
            "Which host, and the mind a command acts on when it names none.",
        )
        .field(Field::line(
            "url",
            "The host, such as https://minds.example.com; http://127.0.0.1:7878 if not given.",
            8,
            200,
        ))
        .field(Field::line(
            "default_mind",
            "The mind a command acts on when it names none.",
            1,
            64,
        ))
    }

    // Every session acts on the same host and its minds.
    fn sessions(_: &Args) -> Sessions {
        Sessions::Shared
    }

    fn open(_: &Path, policy: &Args) -> Result<Minds, String> {
        Minds::connect(
            policy,
            std::env::var("MIND_TOKEN").ok().filter(|t| !t.is_empty()),
        )
    }

    fn handle(&mut self, command: &str, args: &Args) -> Reply {
        let mut reply = if command == "minds" {
            self.client.list()
        } else {
            match self.mind(args) {
                Ok(mind) => self.client.handle(command, &mind, args),
                Err(why) => Reply::refused(why),
            }
        };
        // The token is this harness's MIND_TOKEN, and a daemon keeps the one it started with: say how to give another.
        let why = &mut reply.stopped.detail;
        if why == NO_TOKEN {
            "the host wants a token, and this session started with no MIND_TOKEN (a hand passes it with \
`--harness-env NAME=MIND_TOKEN`): `stop` it to give one"
                .clone_into(why);
        } else if why.ends_with("(401)") {
            why.push_str(
                "; this session keeps the MIND_TOKEN it started with: `stop` it to give another",
            );
        }
        reply
    }

    fn stop(&mut self) -> Reply {
        Reply::new(Reason::Done, "stopped; the minds carry on")
    }
}

impl Minds {
    /// The harness for `policy`, asking with `token`.
    pub fn connect(policy: &Args, token: Option<String>) -> Result<Minds, String> {
        let mind = policy.text("default_mind").map(named).transpose()?;
        Ok(Minds {
            client: Client::new(
                Api::new(policy.text("url").unwrap_or(URL), token)
                    .map_err(|_| "MIND_TOKEN holds a character a header cannot carry")?,
            ),
            mind,
        })
    }

    /// The same harness running another `curl`, for tests that look at how it is run.
    #[doc(hidden)]
    #[must_use]
    pub fn with_curl(mut self, curl: &str) -> Minds {
        self.client = self.client.with_curl(curl);
        self
    }

    /// The mind a request names, or the policy's.
    fn mind(&self, args: &Args) -> Result<String, String> {
        match args.text("mind") {
            Some(mind) => named(mind),
            None => self
                .mind
                .clone()
                .ok_or_else(|| "name the mind, or give the policy a default_mind".to_owned()),
        }
    }
}
