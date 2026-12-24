//! The owner's policy: which `mensor` runs the deployment, the models a mind may ask and where they are, the hands a
//! mind may be given, and how many minds and children there may be. A request names a model or a hand; this says what
//! each is.

use std::path::{Path, PathBuf};

use harness_kit::{Args, Field, Spec};
use serde_json::{Map, Value};

/// How many minds a deployment may hold unless the policy says, and at most.
const MAX_MINDS: u64 = 4;
const MOST_MINDS: u64 = 64;
/// The most children, forked or spawned, under each mind the policy may allow.
const MOST_FORKS: u64 = 64;

/// The APIs a model may be asked through, as `mensor serve` names them.
const APIS: &[&str] = &["chat", "responses", "messages"];

/// What the policy's schema says it holds.
pub(crate) fn spec() -> Spec {
    let harness = harness();
    let hand = vec![
        Field::line(
            "name",
            "The template's name, which `mind_make` names and the hand is called.",
            1,
            55,
        )
        .required(),
        Field::texts(
            "capabilities",
            "The hand's capabilities, from commands, files and clone; none if not given.",
            3,
            (1, 16),
        ),
        Field::objects("harnesses", "The harnesses the hand runs.", 8, harness),
    ];
    let model = vec![
        Field::line("name", "The model, as its server names it.", 1, 200).required(),
        Field::choice("api", "The API it is asked through.", APIS).required(),
        Field::line(
            "url",
            "Where that API is, as OPENAI_BASE_URL or ANTHROPIC_BASE_URL takes it, such as \
http://127.0.0.1:8080/v1. It is sent the placeholder key `keyless`, never a real one.",
            8,
            2048,
        )
        .required(),
    ];
    Spec::new(
        "policy",
        "The deployment's limits: the mensor it runs, the models its minds may ask, the hands they may have, and how \
many there may be.",
    )
    .field(Field::line("mensor", "The mensor binary; `mensor` on PATH if not given.", 1, 4096))
    .field(Field::objects(
        "models",
        "The models a mind may be made with, or give a child, each at a server that needs no key; the first is the \
host's own. Models behind chat and responses share one url, and those behind messages another.",
        16,
        model,
    ))
    .field(Field::objects("hands", "The hands a mind may be given, by name.", 16, hand))
    .field(Field::int("max_minds", "How many minds `mind_make` may have made and not ended; 4 if not given.", 1, MOST_MINDS))
    .field(Field::int(
        "max_forks",
        "How many child minds each of those minds may make, forked or spawned, its children's included (`--max-forks`); \
0 if not given.",
        0,
        MOST_FORKS,
    ))
    .field(Field::int(
        "compact_at",
        "The tokens a mind's conversation may hold before it is summed up (`--compact-at`): below the smallest context \
of `models`. mensor's own if not given.",
        1000,
        10_000_000,
    ))
    .field(Field::line(
        "mind_tools",
        "The minds' own tools, a comma list as `--mind-tools` takes it; mensor's own if not given, empty for none.",
        0,
        200,
    ))
    .field(Field::line(
        "watch",
        "A short absolute folder in which each session serves a Unix socket of its own, `<session id>.sock`, mode \
0600, through which the minds' status, history and events are read with a GET while the harness works; `minds` says \
which is this session's. None if not given.",
        1,
        200,
    ))
    .field(Field::line(
        "dir",
        "Where the hands' directories go, relative to where the harness runs, which it is if not given. A template \
with a harness needs it short, for the harness's socket.",
        1,
        4096,
    ))
}

/// The fields of a harness a template's hand runs.
fn harness() -> Vec<Field> {
    vec![
        Field::line(
            "name",
            "The harness's name, the capability it is offered as.",
            1,
            64,
        )
        .required(),
        Field::line(
            "path",
            "The harness's program, as `mensor hand --harness NAME=PATH` takes it.",
            1,
            4096,
        )
        .required(),
        Field::line(
            "policy",
            "The policy it runs under, a JSON object on one line.",
            2,
            16_384,
        ),
        Field::texts(
            "env",
            "Variables of this session's environment the harness is given, as `--harness-env` takes them: never a \
token or a model's key, which `mensor hand` refuses.",
            32,
            (1, 128),
        ),
        Field::flag(
            "share",
            "Let the hand be cloned though the harness's sessions are shared (`--harness-share`).",
        ),
    ]
}

/// The policy, read.
pub(crate) struct Policy {
    pub(crate) mensor: String,
    pub(crate) models: Vec<Model>,
    pub(crate) hands: Vec<Template>,
    pub(crate) max_minds: u64,
    pub(crate) max_forks: u64,
    pub(crate) compact_at: Option<u64>,
    pub(crate) mind_tools: Option<String>,
    /// Where the hands' directories go, if the policy says.
    pub(crate) dir: Option<PathBuf>,
    /// The folder each session serves its watch socket in, if the policy says.
    pub(crate) watch: Option<PathBuf>,
}

/// A model a mind may ask.
pub(crate) struct Model {
    pub(crate) name: String,
    pub(crate) api: String,
    pub(crate) url: String,
}

/// A hand a mind may be given.
pub(crate) struct Template {
    pub(crate) name: String,
    pub(crate) capabilities: Vec<String>,
    pub(crate) harnesses: Vec<HarnessUse>,
}

impl Template {
    /// Every variable its harnesses are given.
    pub(crate) fn env(&self) -> impl Iterator<Item = &str> {
        let every = self.harnesses.iter().flat_map(|h| &h.env);
        every.map(String::as_str)
    }
}

/// A harness a hand runs.
pub(crate) struct HarnessUse {
    pub(crate) name: String,
    pub(crate) path: String,
    pub(crate) policy: Option<String>,
    pub(crate) env: Vec<String>,
    pub(crate) share: bool,
}

impl Policy {
    /// Reads the policy the kit checked against [`spec`], a relative `dir` from `cwd`. A relative `watch` is refused:
    /// each clone of a hand runs from a directory of its own, so it would put each copy's socket somewhere else.
    pub(crate) fn read(policy: &Args, cwd: &Path) -> Result<Policy, String> {
        let watch = policy.text("watch").map(PathBuf::from);
        if let Some(watch) = &watch
            && !watch.is_absolute()
        {
            return Err(format!(
                "the policy's watch {} is not an absolute folder: give it a short absolute one",
                watch.display()
            ));
        }
        let models = policy
            .objects("models")
            .iter()
            .map(|m| Model {
                name: text(m, "name"),
                api: text(m, "api"),
                url: text(m, "url"),
            })
            .collect();
        let policy = Policy {
            mensor: policy.text("mensor").unwrap_or("mensor").to_owned(),
            models,
            hands: policy.objects("hands").iter().map(template).collect(),
            max_minds: policy.int("max_minds").unwrap_or(MAX_MINDS),
            max_forks: policy.int("max_forks").unwrap_or(0),
            compact_at: policy.int("compact_at"),
            mind_tools: policy.text("mind_tools").map(str::to_owned),
            dir: policy.text("dir").map(|d| cwd.join(d)),
            watch,
        };
        policy.check()?;
        Ok(policy)
    }

    /// Why `mensor serve` and `mensor hand` could not run as the policy says, if they could not: a model or hand named
    /// twice, a url that is none, an API at two places, or a harness's variable that is not set here.
    fn check(&self) -> Result<(), String> {
        let models = &self.models;
        for (i, model) in models.iter().enumerate() {
            if model.name.contains(',') || model.name.trim() != model.name {
                return Err(format!(
                    "the model {:?} has a comma or spaces around it",
                    model.name
                ));
            }
            if !["http://", "https://"]
                .iter()
                .any(|scheme| model.url.starts_with(scheme))
            {
                return Err(format!(
                    "the model {}'s url {} starts with neither http:// nor https://",
                    model.name, model.url
                ));
            }
            if models[..i].iter().any(|m| m.name == model.name) {
                return Err(format!("the model {} is named twice", model.name));
            }
            if let Some(other) = models[..i]
                .iter()
                .find(|m| variable(&m.api) == variable(&model.api) && m.url != model.url)
            {
                return Err(format!(
                    "{} and {} are behind {} at two urls: mensor serve reaches each at one",
                    other.name,
                    model.name,
                    variable(&model.api)
                ));
            }
        }
        for (i, h) in self.hands.iter().enumerate() {
            root(&h.name).map_err(|why| format!("the hand {why}"))?;
            if self.hands[..i].iter().any(|o| o.name == h.name) {
                return Err(format!("the hand {} is named twice", h.name));
            }
            for (j, harness) in h.harnesses.iter().enumerate() {
                if h.harnesses[..j].iter().any(|o| o.name == harness.name) {
                    return Err(format!(
                        "the hand {} names the harness {} twice",
                        h.name, harness.name
                    ));
                }
                // `mensor hand` passes on what is set and says nothing of the rest.
                if let Some(unset) =
                    (harness.env.iter()).find(|name| std::env::var_os(name).is_none())
                {
                    return Err(format!(
                        "the hand {} gives the harness {} the variable {unset}, which is not set here: a hand that \
runs mensor-harness passes it on with --harness-env",
                        h.name, harness.name
                    ));
                }
            }
        }
        Ok(())
    }

    /// The model called `name`, if the policy allows it.
    pub(crate) fn model(&self, name: &str) -> Option<&Model> {
        self.models.iter().find(|m| m.name == name)
    }

    /// The hand called `name`, if the policy names it.
    pub(crate) fn hand(&self, name: &str) -> Option<&Template> {
        self.hands.iter().find(|h| h.name == name)
    }
}

/// The variable that holds the address of `api`'s server: the APIs behind one share it.
pub(crate) fn variable(api: &str) -> &'static str {
    if api == "messages" {
        "ANTHROPIC_BASE_URL"
    } else {
        "OPENAI_BASE_URL"
    }
}

/// `name` if it names a mind `mind_make` may make, or a hand: as mensor's names are, with no `.` and at most 55 bytes.
pub(crate) fn root(name: &str) -> Result<String, String> {
    if name.contains('.') || name.len() > 55 {
        return Err(format!(
            "{name:?} is not a root's name: it has a `.` or more than 55 bytes"
        ));
    }
    minds_client::named(name)
}

fn text(object: &Map<String, Value>, name: &str) -> String {
    object
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn texts(object: &Map<String, Value>, name: &str) -> Vec<String> {
    object
        .get(name)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn template(object: &Map<String, Value>) -> Template {
    let harnesses = object
        .get("harnesses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .map(|h| HarnessUse {
            name: text(h, "name"),
            path: text(h, "path"),
            policy: h.get("policy").and_then(Value::as_str).map(str::to_owned),
            env: texts(h, "env"),
            share: h.get("share").and_then(Value::as_bool).unwrap_or(false),
        })
        .collect();
    Template {
        name: text(object, "name"),
        capabilities: texts(object, "capabilities"),
        harnesses,
    }
}
