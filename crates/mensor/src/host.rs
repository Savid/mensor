//! Hosting minds: the flags, and the host they describe.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use clap::Args;
use mensor_mind::{
    AllThinking, MAX_IMAGE_BYTES, MIN_IMAGE_BYTES, MemoryStore, MindSettings, MindTool,
    ModelRequest, NoMindTool, Settings, Store, Trim,
};
use mensor_mind_host::{Config, Host, Model, ModelFuture, Provider, Token, Wrote};
use mensor_model::ToolImages;
use mensor_store_sqlite::SqliteStore;
use tokio::net::TcpListener;

use crate::{POSTGRES, TOKEN, stopped, token};

/// How minds are hosted.
#[derive(Args)]
pub struct Hosting {
    /// The address to listen on. Anything but loopback needs `MENSOR_TOKEN`.
    /// Port 0 takes a free one, which the log names.
    #[arg(long, default_value = "127.0.0.1:7878")]
    listen: SocketAddr,
    /// The `SQLite` file that keeps every history. `MENSOR_POSTGRES` names a
    /// Postgres database instead. Without either, nothing outlives this
    /// process.
    #[arg(long)]
    store: Option<PathBuf>,
    /// How many clones a mind may have made with `clone_hand` and not let
    /// go. Hands that join by themselves are not counted.
    #[arg(long, default_value_t = 4)]
    max_clones: usize,
    /// How many child minds a mind that starts from nothing may make, by
    /// `fork` or `spawn`, its children's included. Zero turns both off, and
    /// `unlimited` sets no limit: a hand's `clone` then decides whether
    /// children are made.
    #[arg(long, default_value = "64", value_parser = forks)]
    max_forks: Forks,
    /// A comma list of the mind's own tools a model is offered, from
    /// `fork`, `spawn`, `clone_hand`, `release_hand`, `tell`, `wait`, `end` and
    /// `background`, which brings `cancel` with it; `''` offers none. Each
    /// is still shown only while it applies. `POST /v1/minds/{m}/release`
    /// lets a hand go, and `POST /v1/minds/{m}/end` ends a mind and what it
    /// made, whatever this says.
    #[arg(long, default_value_t = Tools(MindTool::DEFAULT.to_vec()), value_parser = tools)]
    mind_tools: Tools,
    /// How many returns from the background may wake a mind at rest after
    /// the owner last wrote; one that joins a busy turn spends none. Later
    /// ones are stored and told at the owner's next prompt.
    #[arg(long, default_value_t = 5)]
    max_wakes: usize,
    /// How many times in a row a mind asks its model again by itself, after
    /// a failure that may pass: busy, overloaded or unreachable. It waits
    /// 30 seconds doubling up to five minutes, or as long as the API asks
    /// when that is longer. The next such failure stops it until it is
    /// prompted. 0 stops it at the first.
    #[arg(long, default_value_t = 10)]
    max_retries: usize,
    /// The model every mind asks, unless it was made with its own. A name
    /// may start with the API it is asked through: `messages:`, `chat:` or
    /// `responses:`. Without one it is the Messages API if
    /// `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN` is set, else Chat
    /// Completions with `OPENAI_API_KEY`.
    #[arg(long, default_value = "claude-opus-5-5")]
    model: String,
    /// A comma list of more models a mind may be made with, or give a child
    /// it forks or spawns, beside `--model`, each named as `--model` is. A
    /// mind made from another's history may ask a model behind another API.
    #[arg(long, value_delimiter = ',', value_parser = model_name)]
    models: Vec<String>,
    /// The most tokens one reply through the Messages API may hold, at
    /// least 16: that API needs a cap, and the others are sent none. A reply
    /// cut off while it asks for a tool is asked for again, with that tool
    /// not run; one cut off in its text ends the turn. A model's reasoning
    /// counts in it.
    #[arg(long, default_value_t = 16_000, value_parser = clap::value_parser!(u32).range(16..))]
    max_tokens: u32,
    /// How many seconds a model's server may send nothing at all before the
    /// host gives the request up, and sends it once more. Many send nothing
    /// while they load a model or read a long prompt. For one that sends a
    /// sign of life meanwhile, such as every 30 seconds, less finds out
    /// sooner that it has frozen. One that sends only those, and none of the
    /// answer, is given up after 600 seconds, or after this if it is more.
    #[arg(
        long,
        default_value_t = mensor_model::Config::SILENCE_TIMEOUT.as_secs(),
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    silence_timeout: u64,
    /// How hard `--model`, and the models behind its API, work unless a
    /// mind says, in that API's words: for Claude low, medium, high, xhigh
    /// or max.
    #[arg(long)]
    effort: Option<String>,
    /// A file holding the system prompt a mind gives its model, unless it
    /// was made with its own.
    #[arg(long)]
    system_file: Option<PathBuf>,
    /// Do not let a request Claude declines be served by a fallback model.
    #[arg(long)]
    no_fallbacks: bool,
    /// The tokens one step may read and write before a mind sums its
    /// conversation up and carries on from the summary. Zero never does.
    #[arg(long, default_value_t = 150_000)]
    compact_at: u64,
    /// For each mind made without a trim of its own: how many of the
    /// newest results stay whole when it trims. Once a request would hold
    /// `--trim-at` tokens, every older result is shown as a one-line note,
    /// if that at least halves the conversation, and the mind sums up only
    /// when a trim cannot. Without it, such a mind never trims.
    #[arg(long)]
    trim_keep: Option<u64>,
    /// The tokens a request may hold before `--trim-keep` trims. Left out,
    /// it trims where it would sum up.
    #[arg(long, requires = "trim_keep")]
    trim_at: Option<u64>,
    /// Where a model is shown the images a tool returned: `tool`, in the
    /// tool's result, or `user`, in the user's turn after the step's
    /// results, for a model that heeds what a user shows more. By default
    /// each API's own: `tool` for the Messages and Responses APIs, `user`
    /// for Chat Completions, which refuses an image in a tool message.
    #[arg(long, value_parser = tool_images)]
    tool_images: Option<ToolImages>,
    /// Send the model every step's thinking, not only the newest's: for a
    /// server that reads its cache of a conversation only up to the first
    /// change, such as a local one. Claude takes the newest without the
    /// older. Only the Messages API sends thinking back.
    #[arg(long)]
    all_thinking: bool,
    /// Show the model no image a result carries, but a one-line note of
    /// each: for a model that reads no images.
    #[arg(long)]
    no_images: bool,
    /// How many images, the newest, one request shows: older ones are told
    /// in a line each. New results can exceed this count within the limit
    /// on image data, `--max-image-bytes`. Past it, a trim keeps the newest
    /// half, rounded up, so the model's cache reads on until it is reached
    /// again.
    #[arg(long, default_value_t = 3)]
    max_images: usize,
    /// How many bytes of base64 image data a mind holds in its window, the
    /// newest images first: keep a request under what its API accepts,
    /// such as 14 MiB for Amazon Bedrock's 20 MB. At least 1 MiB.
    #[arg(long, default_value_t = MAX_IMAGE_BYTES, value_parser = image_bytes)]
    max_image_bytes: usize,
}

/// The trim a mind made without its own is given, if the host gives one.
fn host_trim(hosting: &Hosting) -> Option<Trim> {
    hosting.trim_keep.map(|keep| Trim {
        keep,
        at: hosting.trim_at,
    })
}

/// A number of bytes, at least [`MIN_IMAGE_BYTES`].
fn image_bytes(said: &str) -> Result<usize, String> {
    let bytes: usize = said
        .parse()
        .map_err(|_| format!("{said} is not a number of bytes"))?;
    if bytes < MIN_IMAGE_BYTES {
        return Err(format!("{bytes} is less than {MIN_IMAGE_BYTES} bytes"));
    }
    Ok(bytes)
}

/// `tool` or `user`.
fn tool_images(said: &str) -> Result<ToolImages, String> {
    match said {
        "tool" => Ok(ToolImages::InResult),
        "user" => Ok(ToolImages::AfterResults),
        _ => Err(format!("{said} is neither tool nor user")),
    }
}

/// A limit to forks, or none.
#[derive(Clone, Copy, Debug)]
struct Forks(Option<u64>);

/// `unlimited`, or a number.
fn forks(said: &str) -> Result<Forks, String> {
    if said == "unlimited" {
        return Ok(Forks(None));
    }
    said.parse()
        .map(|limit| Forks(Some(limit)))
        .map_err(|_| format!("{said} is neither a number nor unlimited"))
}

/// A model's name, which is not empty.
fn model_name(said: &str) -> Result<String, String> {
    let said = said.trim();
    if said.is_empty() {
        return Err("a model's name is not empty".into());
    }
    Ok(said.to_owned())
}

/// Some of the mind's own tools.
#[derive(Clone, Debug)]
struct Tools(Vec<MindTool>);

impl std::fmt::Display for Tools {
    /// As they are named on the command line.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.0.iter().map(|tool| tool.name()).collect();
        f.write_str(&names.join(","))
    }
}

/// The tools named, each once, split at commas. None is none of them.
fn tools(said: &str) -> Result<Tools, String> {
    let mut tools = Vec::new();
    for name in said
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        let tool: MindTool = name
            .parse()
            .map_err(|error: NoMindTool| error.to_string())?;
        if !tools.contains(&tool) {
            tools.push(tool);
        }
    }
    Ok(Tools(tools))
}

/// Opens a host over its store and model, and the address it serves on.
pub async fn open(hosting: Hosting) -> Result<(Host, TcpListener), String> {
    let token = token().and_then(Token::new);
    if token.is_none() && !hosting.listen.ip().is_loopback() {
        return Err(format!(
            "{} is not loopback: set {TOKEN} so that only its holders reach this host",
            hosting.listen
        ));
    }
    let system = match &hosting.system_file {
        Some(path) => Some(
            std::fs::read_to_string(path)
                .map_err(|error| format!("{} could not be read: {error}", path.display()))?,
        ),
        None => None,
    };
    let store = store(hosting.store.as_deref()).await?;
    let (model, models, all_thinking) = models(&hosting, |name| std::env::var(name).ok())?;
    let config = Config {
        token,
        mind: Settings {
            own: MindSettings {
                system,
                trim: host_trim(&hosting),
                ..MindSettings::default()
            },
            compact_at: (hosting.compact_at > 0).then_some(hosting.compact_at),
            images: !hosting.no_images,
            max_images: hosting.max_images,
            max_image_bytes: hosting.max_image_bytes,
            all_thinking,
            max_clones: hosting.max_clones,
            max_forks: hosting.max_forks.0,
            tools: hosting.mind_tools.0,
            max_wakes: hosting.max_wakes,
            max_retries: hosting.max_retries,
            ..Settings::default()
        },
        models,
        ..Config::default()
    };
    let host = Host::open(store, model, config)
        .await
        .map_err(|error| error.to_string())?;
    let listener = TcpListener::bind(hosting.listen)
        .await
        .map_err(|error| format!("{} could not be listened on: {error}", hosting.listen))?;
    // The address bound, which names the port the system chose for `:0`.
    // mensor-harness reads this line for it (`harnesses/mensor`'s
    // `logged_port`): keep its words and `listen=` field.
    let listen = listener
        .local_addr()
        .map_err(|error| format!("{} has no address: {error}", hosting.listen))?;
    tracing::info!(%listen, model = %hosting.model, "serving hands and the API");
    tokio::spawn(async {
        let mut every = tokio::time::interval(TRIM_EVERY);
        loop {
            every.tick().await;
            trim();
        }
    });
    Ok((host, listener))
}

/// The models a host offers beside its own, by name.
type Offered = BTreeMap<String, Arc<dyn Model>>;

/// A provider whose error says, when its server was given up on, which flag
/// has the host wait longer.
#[derive(Debug)]
struct Waited(Provider);

impl Model for Waited {
    fn call(&self, request: ModelRequest, wrote: Wrote) -> ModelFuture<'_> {
        Box::pin(async move {
            let mut reply = self.0.call(request, wrote).await;
            if let Err(error) = &mut reply
                && error.silent
            {
                error.message += ": to wait longer, set --silence-timeout above that";
            }
            reply
        })
    }

    fn name(&self) -> &str {
        self.0.name()
    }

    fn efforts(&self) -> Option<&'static [&'static str]> {
        self.0.efforts()
    }
}

/// The host's own model, every other it offers, each asked with the
/// variables `var` gives, and with `--all-thinking` those sent every step's
/// reasoning: the ones behind the Messages API, by name, `None` for the
/// host's own. Models behind one API share a client.
fn models(
    hosting: &Hosting,
    var: impl Fn(&str) -> Option<String>,
) -> Result<(Arc<dyn Model>, Offered, AllThinking), String> {
    let own =
        mensor_model::Config::from_vars(&hosting.model, &var).map_err(|error| error.to_string())?;
    if let Some(effort) = &hosting.effort {
        let efforts = own.api.efforts();
        if effort.is_empty() || efforts.is_some_and(|known| !known.contains(&effort.as_str())) {
            let known = efforts.map_or_else(|| "any not empty".into(), |known| known.join(", "));
            return Err(format!(
                "--effort {effort} is not one the model's API takes: {known}"
            ));
        }
    }
    let mut clients: Vec<(mensor_model::Api, Arc<dyn Model>)> = Vec::new();
    let mut client = |mut config: mensor_model::Config, effort: Option<String>| {
        if let Some((_, model)) = clients.iter().find(|(api, _)| *api == config.api) {
            return Ok(Arc::clone(model));
        }
        config.effort = effort;
        config.fallbacks = !hosting.no_fallbacks;
        config.max_tokens = hosting.max_tokens;
        config.silence_timeout = Duration::from_secs(hosting.silence_timeout);
        if let Some(placed) = hosting.tool_images {
            config.tool_images = placed;
        }
        // Only the Messages API sends thinking back.
        config.all_thinking = hosting.all_thinking && config.api == mensor_model::Api::Messages;
        let api = config.api;
        let model: Arc<dyn Model> = Arc::new(Waited(
            Provider::new(config).map_err(|error| error.to_string())?,
        ));
        clients.push((api, Arc::clone(&model)));
        Ok::<_, String>(model)
    };
    let thinks = |config: &mensor_model::Config| {
        hosting.all_thinking && config.api == mensor_model::Api::Messages
    };
    let mut all_thinking = AllThinking {
        own: thinks(&own),
        ..AllThinking::default()
    };
    let own_name = own.model.clone();
    let model = client(own, hosting.effort.clone())?;
    let mut models = BTreeMap::new();
    for named in &hosting.models {
        let config =
            mensor_model::Config::from_vars(named, &var).map_err(|error| error.to_string())?;
        let name = config.model.clone();
        if name == own_name || models.contains_key(&name) {
            return Err(format!("{name} is offered twice"));
        }
        all_thinking.offered.insert(name.clone(), thinks(&config));
        models.insert(name, client(config, None)?);
    }
    Ok((model, models, all_thinking))
}

/// Where every history is kept: the `SQLite` file `path`, the Postgres
/// database `MENSOR_POSTGRES` names, or memory. One place, never two.
async fn store(path: Option<&Path>) -> Result<Arc<dyn Store>, String> {
    let postgres = std::env::var(POSTGRES).ok().filter(|url| !url.is_empty());
    match (path, postgres) {
        (Some(_), Some(_)) => Err(format!(
            "--store and {POSTGRES} are both set: keep every history in one place"
        )),
        (Some(path), None) => Ok(Arc::new(
            SqliteStore::open(path).map_err(|error| error.to_string())?,
        )),
        (None, Some(url)) => postgres_store(url).await,
        (None, None) => {
            tracing::warn!(
                "no --store and no {POSTGRES}: histories are kept in memory and end with this process"
            );
            Ok(Arc::new(MemoryStore::new()))
        }
    }
}

/// The Postgres database `url` names. Connecting blocks, so it is done off
/// the runtime's threads.
#[cfg(feature = "postgres")]
async fn postgres_store(url: String) -> Result<Arc<dyn Store>, String> {
    let opened =
        tokio::task::spawn_blocking(move || mensor_store_postgres::PostgresStore::open(&url))
            .await
            .map_err(|error| format!("the store could not be opened: {error}"))?;
    Ok(Arc::new(opened.map_err(|error| error.to_string())?))
}

/// No Postgres in this build.
#[cfg(not(feature = "postgres"))]
async fn postgres_store(_: String) -> Result<Arc<dyn Store>, String> {
    Err(format!(
        "{POSTGRES} is set, but this mensor was built without Postgres: build it with \
         --features postgres"
    ))
}

/// How often the memory the host has freed is given back to the system.
const TRIM_EVERY: Duration = Duration::from_secs(30);

/// Gives the memory this process has freed back to the system.
///
/// glibc keeps what a program frees, to hand it out again, and returns it
/// only from the top of its heap. A host frees a great deal at once, when
/// minds rest and when a mind sheds what a summary replaced, and something
/// newer is always above it. So a host would hold its peak for ever unless
/// it asked. Asking takes well under a millisecond.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn trim() {
    #[expect(
        unsafe_code,
        reason = "glibc's malloc_trim is reached only by declaring it, and has no safe wrapper"
    )]
    unsafe extern "C" {
        /// `malloc_trim(3)`, which any thread may call at any time.
        safe fn malloc_trim(pad: usize) -> std::ffi::c_int;
    }
    malloc_trim(0);
}

/// Other allocators return memory by themselves, or cannot be asked.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn trim() {}

/// Hosts minds until the process is asked to stop.
pub async fn serve(hosting: Hosting) -> Result<(), String> {
    let (host, listener) = open(hosting).await?;
    // Hands hold their connections open, so the host does not wait for
    // them to finish: every history is already stored.
    tokio::select! {
        served = host.serve(listener, std::future::pending()) => {
            served.map_err(|error| format!("the host stopped: {error}"))
        }
        () = stopped() => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(clap::Parser)]
    struct Cli {
        #[command(flatten)]
        hosting: Hosting,
    }

    fn parsed(flags: &[&str]) -> Result<Hosting, clap::Error> {
        use clap::Parser;
        let args = std::iter::once("mensor").chain(flags.iter().copied());
        Cli::try_parse_from(args).map(|cli| cli.hosting)
    }

    #[test]
    fn host_flags_read_as_the_readme_says_and_refuse_the_rest() {
        assert_eq!(forks("64").unwrap().0, Some(64));
        assert_eq!(forks("unlimited").unwrap().0, None);
        assert!(forks("lots").is_err());
        assert!(parsed(&["--max-tokens", "16"]).is_ok());
        assert!(parsed(&["--max-tokens", "15"]).is_err());
        assert!(parsed(&["--silence-timeout", "0"]).is_err());
        let offered = parsed(&["--models", "claude-haiku-5-5, claude-sonnet-5-5"]).unwrap();
        assert_eq!(offered.models, ["claude-haiku-5-5", "claude-sonnet-5-5"]);
        assert!(parsed(&["--models", "claude-haiku-5-5,,b"]).is_err());
        assert_eq!(
            tools("tell, fork,tell").unwrap().0,
            [MindTool::Tell, MindTool::Fork]
        );
        let none = parsed(&["--mind-tools", ""]).unwrap();
        assert!(none.mind_tools.0.is_empty());
        assert!(tools("fork,bash").unwrap_err().contains("bash"));
        let after = parsed(&["--tool-images", "user"]).unwrap();
        assert_eq!(after.tool_images, Some(ToolImages::AfterResults));
        assert!(parsed(&["--tool-images", "assistant"]).is_err());
        assert!(parsed(&["--max-image-bytes", "14680064"]).is_ok());
        assert!(parsed(&["--max-image-bytes", "1000"]).is_err());
        assert!(parsed(&["--trim-at", "60000"]).is_err(), "nothing to keep");
        assert_eq!(host_trim(&parsed(&[]).unwrap()), None);
        let trims = parsed(&["--trim-keep", "8", "--trim-at", "60000"]).unwrap();
        let at = Some(60_000);
        assert_eq!(host_trim(&trims), Some(Trim { keep: 8, at }));
    }

    #[test]
    fn each_model_is_asked_through_the_api_its_name_says() {
        let keys = |name: &str| match name {
            "ANTHROPIC_API_KEY" => Some("sk-claude".to_owned()),
            "OPENAI_API_KEY" => Some("sk-openai".to_owned()),
            _ => None,
        };
        let hosting = parsed(&[
            "--model",
            "claude-opus-5-5",
            "--models",
            "claude-haiku-5-5,responses:gpt-6.2,chat:gpt-6.1",
        ])
        .unwrap();
        let (own, offered, all_thinking) = models(&hosting, keys).unwrap();
        let offered_names: Vec<&str> = offered.keys().map(String::as_str).collect();
        assert_eq!(offered_names, ["claude-haiku-5-5", "gpt-6.1", "gpt-6.2"]);
        // Models behind one API share its client; the others take any effort.
        assert!(Arc::ptr_eq(&offered["claude-haiku-5-5"], &own));
        assert!(!Arc::ptr_eq(&offered["gpt-6.1"], &offered["gpt-6.2"]));
        assert!(own.efforts().is_some());
        assert_eq!(offered["gpt-6.2"].efforts(), None);
        assert!(!all_thinking.sends(None), "without --all-thinking");
        assert!(!all_thinking.offered.values().any(|sends| *sends));

        // Only the models behind the Messages API are sent every step's
        // thinking, the host's own as `None` too.
        let thinking = parsed(&[
            "--model",
            "claude-opus-5-5",
            "--models",
            "claude-haiku-5-5,responses:gpt-6.2,chat:gpt-6.1",
            "--all-thinking",
        ])
        .unwrap();
        let (_, _, all_thinking) = models(&thinking, keys).unwrap();
        assert_eq!(
            all_thinking,
            AllThinking {
                own: true,
                offered: BTreeMap::from([
                    ("claude-haiku-5-5".to_owned(), true),
                    ("gpt-6.1".to_owned(), false),
                    ("gpt-6.2".to_owned(), false),
                ]),
            }
        );
        // As the host asks them: its own by its name and by none, and a model
        // it no longer offers by its own too.
        for asked in [None, Some("claude-opus-5-5"), Some("claude-gone-1")] {
            assert!(all_thinking.sends(asked), "{asked:?}");
        }
        assert!(!all_thinking.sends(Some("gpt-6.2")));
        let gpt = parsed(&["--model", "responses:gpt-6.2", "--all-thinking"]).unwrap();
        let gpt = models(&gpt, keys).unwrap().2;
        assert!(!gpt.sends(None) && !gpt.sends(Some("claude-gone-1")));

        let twice = parsed(&["--models", "claude-haiku-5-5,messages:claude-haiku-5-5"]);
        let error = models(&twice.unwrap(), keys).unwrap_err();
        assert!(
            error.contains("claude-haiku-5-5 is offered twice"),
            "{error}"
        );
        let claude_only = |name: &str| keys(name).filter(|_| name.starts_with("ANTHROPIC"));
        let gpt = parsed(&["--models", "responses:gpt-6.2"]).unwrap();
        let error = models(&gpt, claude_only).unwrap_err();
        assert!(error.contains("OPENAI_API_KEY"), "{error}");
    }

    #[tokio::test]
    async fn a_model_given_up_on_says_which_flag_has_the_host_wait_longer() {
        // The kernel takes the connection, and nobody answers.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let var = |name: &str| match name {
            "ANTHROPIC_API_KEY" => Some("sk-test".to_owned()),
            "ANTHROPIC_BASE_URL" => Some(url.clone()),
            _ => None,
        };
        let hosting = parsed(&["--silence-timeout", "1"]).unwrap();
        let (model, _, _) = models(&hosting, var).unwrap();
        let request = ModelRequest {
            seen: 1,
            model: None,
            effort: None,
            system: None,
            messages: Vec::new(),
            tools: Vec::new(),
            text_only: false,
        };
        let error = model.call(request, Box::new(|_, _| {})).await.unwrap_err();
        assert_eq!(
            error.message,
            "the model was given up on: its server sent nothing for 1s: to wait longer, set \
             --silence-timeout above that"
        );
    }
}
