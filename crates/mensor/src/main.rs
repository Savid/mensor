//! Run a mind's host, a hand that dials one, or both in one process.

use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::{Args, Parser, Subcommand};
use mensor::hand::{Does, Hand, Hands};
use mensor::host::{Hosting, open};
use mensor::local::Local;
use mensor::stopped;
use mensor_mind_host::{TokenName, mind_token};
use mensor_protocol::Name;

#[derive(Parser)]
#[command(
    name = "mensor",
    version,
    about = "Run a mind's host, a hand that attaches to one, or both together"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Host minds: serve the endpoint hands attach to, and the API.
    Serve(Hosting),
    /// Run a hand on this machine, and dial a mind's host.
    Hand(Hand),
    /// Host minds and run one hand, named `local`, in this one process.
    ///
    /// The hand's commands run on this machine as this user, beside a
    /// process that holds the model's credentials. Use it on a machine you
    /// trust the model with. Its clones run in this process too, and start
    /// again with it.
    Run(Box<Run>),
    /// Print a token for one mind, made from the host's token in
    /// `MENSOR_TOKEN`.
    ///
    /// It reaches that mind and its children, and no other: give it to
    /// their hands in place of the host's. Its name, the first two of its
    /// parts, is told on standard error: `DELETE /v1/tokens/{name}` takes
    /// it back. A host with a new token refuses every token made from
    /// the old one.
    Token(Token),
}

#[derive(Args)]
struct Token {
    /// The mind the token is for, which has no '.'. Its children are
    /// reached too.
    #[arg(long)]
    mind: Name,
    /// How long the token is good for: a number and `s`, `m`, `h` or `d`,
    /// such as `12h` or `30d`. It never expires unless this is given.
    #[arg(long, value_parser = lasting)]
    expires: Option<Duration>,
}

/// A time from a second up, as a number and its unit.
fn lasting(said: &str) -> Result<Duration, String> {
    let unit = |unit: char| match unit {
        's' => Some(1),
        'm' => Some(60),
        'h' => Some(60 * 60),
        'd' => Some(24 * 60 * 60),
        _ => None,
    };
    let seconds = said.char_indices().last().and_then(|(at, last)| {
        let number: u32 = said[..at].parse().ok()?;
        (number > 0).then_some(u64::from(number) * unit(last)?)
    });
    seconds
        .map(Duration::from_secs)
        .ok_or_else(|| format!("{said} is not a time such as 12h or 30d"))
}

#[derive(Args)]
struct Run {
    #[command(flatten)]
    host: Hosting,
    /// The mind the hand joins.
    #[arg(long, default_value = "main")]
    mind: Name,
    #[command(flatten)]
    does: Does,
}

fn main() -> ExitCode {
    mensor::start();
    let command = Cli::parse().command;
    let runtime = tokio::runtime::Builder::new_multi_thread();
    mensor::exit(mensor::block_on(runtime, async move {
        match command {
            Command::Serve(hosting) => mensor::host::serve(hosting).await,
            Command::Hand(hand) => mensor::hand::run(hand).await,
            Command::Run(run) => self::run(*run).await,
            Command::Token(token) => self::token(&token),
        }
    }))
}

/// Prints the token: that is what it is asked for. Its name, which is no
/// secret, goes to standard error.
fn token(token: &Token) -> Result<(), String> {
    let host = mensor::token()
        .and_then(mensor_mind_host::Token::new)
        .ok_or_else(|| format!("{} holds no host token to make one from", mensor::TOKEN))?;
    let mut id = [0; 4];
    getrandom::fill(&mut id).map_err(|error| format!("no random name could be made: {error}"))?;
    let name = TokenName::new(token.mind.clone(), u32::from_be_bytes(id))
        .map_err(|error| error.to_string())?;
    let until = match token.expires {
        Some(lasts) => {
            let now = SystemTime::now().duration_since(UNIX_EPOCH);
            let now = now.map_err(|error| format!("the clock is before 1970: {error}"))?;
            Some((now + lasts).as_secs())
        }
        None => None,
    };
    eprintln!("mensor: this token's name is {name}");
    println!("{}", mind_token(&host, &name, until));
    Ok(())
}

/// Serves until the process is asked to stop. A hand may end before then,
/// when its mind lets it go, and the host serves on.
async fn run(run: Run) -> Result<(), String> {
    if !run.mind.is_root() {
        return Err(format!(
            "{} cannot start a mind: a mind's name has no '.' and is at most {} bytes",
            run.mind,
            Name::ROOT_MAX_LEN
        ));
    }
    let (host, listener) = open(run.host).await?;
    let hands = Hands::new(Local::new(host.clone()), run.does);
    let local = Name::new("local").map_err(|error| error.to_string())?;
    hands.start(run.mind, local)?;
    tokio::select! {
        served = host.serve(listener, std::future::pending()) => {
            served.map_err(|error| format!("the host stopped: {error}"))
        }
        () = stopped() => {
            hands.stop();
            hands.ended().await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_is_a_number_and_its_unit() {
        for (said, seconds) in [
            ("90s", 90),
            ("2m", 120),
            ("12h", 43_200),
            ("30d", 2_592_000),
        ] {
            assert_eq!(lasting(said), Ok(Duration::from_secs(seconds)), "{said}");
        }
        for said in ["0d", "12", "h", "1w", "-1h", "1.5h", ""] {
            assert!(lasting(said).is_err(), "{said}");
        }
    }
}
