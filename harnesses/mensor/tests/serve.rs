//! The harness running a real `mensor serve` and `mensor hand`, its model a fake Chat Completions server that needs no
//! key and answers some prompts with a tool call: minds made, asked, forked and ended within the policy, the daemon's
//! memory closed, and nothing it started left running however it ends. `MENSOR_BIN` names mensor and
//! `TTY_HARNESS_BIN` tty-harness: `make test-mensor-harness` builds both and runs this.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use harness_kit::Harness;
use mensor_harness::Mensor;
use minds_client::Client;
use minds_client::api::Api;
use serde_json::{Value, json};

/// What the tty-harness template's mind is told to start: a program no other test runs.
const SLEEP: &str = "31415926";

/// Each request's system prompt and `Authorization` header.
type Seen = Arc<Mutex<Vec<(String, String)>>>;

/// A Chat Completions server. A prompt to "fork please" is answered with a fork into two, one to "spawn please" with
/// a spawn of two, "spawn slowly please" with one of two that "slow down", one to "make a judge" with mensor-harness's `mind_make` of one, one to "start sleep" with
/// tty-harness's `start` of a `sleep`, one to "slow down" 5 s late, a tool's result with "done", and any other with
/// `pong: ` and its start.
fn model() -> (u16, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Seen::default();
    let kept = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let kept = Arc::clone(&kept);
            std::thread::spawn(move || answer(stream, &kept));
        }
    });
    (port, seen)
}

fn answer(stream: std::net::TcpStream, kept: &Seen) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let (mut length, mut authorization) = (0, String::new());
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            } else if name.eq_ignore_ascii_case("authorization") {
                value.trim().clone_into(&mut authorization);
            }
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    let messages = body["messages"].as_array().unwrap();
    let system = messages
        .iter()
        .find(|m| m["role"] == "system")
        .map_or(String::new(), |m| m["content"].to_string());
    kept.lock().unwrap().push((system, authorization));
    let last = messages.last().unwrap();
    let said = last["content"].to_string();
    let chunk = |delta: Value, finish: Value| {
        json!({"id": "x", "object": "chat.completion.chunk", "model": "fake",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
    };
    let call = |name: &str, input: Value| {
        [
            chunk(
                json!({"role": "assistant", "tool_calls": [{"index": 0, "id": "call_1", "type": "function",
                    "function": {"name": name, "arguments": input.to_string()}}]}),
                Value::Null,
            ),
            chunk(json!({}), json!("tool_calls")),
        ]
    };
    let text = |text: String| {
        [
            chunk(json!({"role": "assistant", "content": text}), Value::Null),
            chunk(json!({}), json!("stop")),
        ]
    };
    if said.contains("slow down") {
        std::thread::sleep(Duration::from_secs(5));
    }
    let events = if last["role"] == "tool" {
        text("done".to_owned())
    } else if said.contains("fork please") {
        call("fork", json!({"prompts": ["one", "two"]}))
    } else if said.contains("spawn please") {
        call("spawn", json!({"prompts": ["three", "four"]}))
    } else if said.contains("spawn slowly please") {
        call("spawn", json!({"prompts": ["slow down", "slow down"]}))
    } else if said.contains("make a judge") {
        call(
            "mind_make",
            json!({"name": "judge", "prompt": "You judge.", "template": "plain", "model": "fake"}),
        )
    } else if said.contains("start sleep") {
        call("start", json!({"argv": ["sleep", SLEEP]}))
    } else {
        text(format!(
            "pong: {}",
            said.chars().take(40).collect::<String>()
        ))
    };
    let mut out = stream;
    let _ = write!(
        out,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
    );
    for event in events {
        let _ = write!(out, "data: {event}\n\n");
    }
    let _ = write!(out, "data: [DONE]\n\n");
}

fn bin(variable: &str) -> PathBuf {
    PathBuf::from(std::env::var(variable).unwrap_or_else(|_| panic!("{variable} names a binary")))
}

/// A session of the harness in a directory of its own, stopped when dropped.
struct Session {
    dir: tempfile::TempDir,
    policy: Value,
}

impl Session {
    fn new(policy: Value) -> Session {
        Session {
            dir: tempfile::tempdir().unwrap(),
            policy,
        }
    }

    /// Runs the harness, from a shell that holds credentials it must pass to no one: its exit code and reply. Given
    /// to `mensor serve`, `MENSOR_POSTGRES` beside `--store` stops it.
    fn run(&self, args: &[&str]) -> (i32, Value) {
        let out = Command::new(env!("CARGO_BIN_EXE_mensor-harness"))
            .arg("--dir")
            .arg(self.dir.path().join("session"))
            .args(["--json", "--policy", &self.policy.to_string()])
            .args(args)
            .current_dir(self.dir.path())
            .env("MENSOR_POSTGRES", "postgres://leak@127.0.0.1:1/leak")
            .env("OPENAI_API_KEY", "sk-leak")
            .env("ANTHROPIC_API_KEY", "sk-leak")
            .output()
            .unwrap();
        let reply = serde_json::from_slice(&out.stdout).unwrap();
        (out.status.code().unwrap(), reply)
    }

    /// Asks `mind` and waits up to 10 s.
    fn ask(&self, mind: &str, text: &str) -> (i32, Value) {
        self.run(&["mind_ask", "--mind", mind, "--timeout_ms", "10000", text])
    }

    fn make(&self, name: &str, hand: &str) -> (i32, Value) {
        let prompt = format!("You are {name}.");
        self.run(&[
            "mind_make",
            "--name",
            name,
            "--prompt",
            &prompt,
            "--template",
            hand,
            "--model",
            "fake",
        ])
    }

    /// The daemon's pid, from the kit's record.
    fn daemon(&self) -> u32 {
        let record = std::fs::read(self.dir.path().join("session/daemon.json")).unwrap();
        serde_json::from_slice::<Value>(&record).unwrap()["pid"]
            .as_u64()
            .unwrap()
            .try_into()
            .unwrap()
    }

    /// Every process whose command line names a path in this session's directory.
    fn running(&self) -> Vec<(u32, String)> {
        let real = self.dir.path().canonicalize().unwrap();
        processes(&real.to_string_lossy())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.run(&["stop"]);
    }
}

fn detail(reply: &Value) -> &str {
    reply["stopped"]["detail"].as_str().unwrap()
}

fn view(reply: &Value) -> &str {
    reply["view"].as_str().unwrap()
}

/// Every process whose command line holds `marker`, with that command line.
fn processes(marker: &str) -> Vec<(u32, String)> {
    let me = std::process::id();
    std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| *pid != me)
        .filter_map(|pid| {
            let line = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
            let line = String::from_utf8_lossy(&line).replace('\0', " ");
            line.contains(marker).then_some((pid, line))
        })
        .collect()
}

/// Waits up to 10 s for `done`.
fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let began = Instant::now();
    while !done() {
        assert!(began.elapsed() < Duration::from_secs(10), "{what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore = "needs mensor in MENSOR_BIN: make test-mensor-harness"]
fn a_deployment_makes_asks_forks_and_ends_minds_within_its_policy() {
    let (port, seen) = model();
    let session = Session::new(json!({
        "mensor": bin("MENSOR_BIN"),
        "models": [{"name": "fake", "api": "chat", "url": format!("http://127.0.0.1:{port}/v1")}],
        "hands": [{"name": "plain"}, {"name": "brood", "capabilities": ["clone"]}],
        "max_minds": 2,
        "max_forks": 4,
        "compact_at": 90_000,
        "dir": "team",
    }));

    let (code, made) = session.make("judge", "plain");
    assert_eq!(code, 0, "{made}");
    assert_eq!(made["facts"]["mind"]["hands"], json!(["plain"]), "{made}");
    let dir = PathBuf::from(made["facts"]["dir"].as_str().unwrap());
    let team = session.dir.path().canonicalize().unwrap().join("team");
    assert_eq!(dir, team.join("0/judge"));

    let (code, asked) = session.ask("judge", "hello there");
    assert_eq!(code, 0, "{asked}");
    assert!(view(&asked).contains("\npong: "), "{asked}");
    // The prompt it was made with is its system prompt, and the model is sent no key of the shell's.
    let requests = seen.lock().unwrap().clone();
    assert_eq!(
        requests.last().unwrap(),
        &("\"You are judge.\"".to_owned(), "Bearer keyless".to_owned())
    );
    // The host forks and sums up as the policy says.
    let host = session
        .running()
        .into_iter()
        .find(|(_, line)| line.contains(" serve --listen "));
    let host = host.unwrap().1;
    assert!(
        host.contains(" --max-forks 4 --compact-at 90000 "),
        "{host}"
    );

    // A mind made with one hand is not made again with another.
    let (code, other) = session.make("judge", "brood");
    assert_eq!(code, 64, "{other}");
    assert!(detail(&other).contains("template plain"), "{other}");
    let (_, minds) = session.run(&["minds"]);
    assert_eq!(minds["facts"]["hands"][0]["hand"], "plain", "{minds}");

    // Past the policy's minds: nothing is made.
    let (code, clerk) = session.make("clerk", "brood");
    assert_eq!(code, 0, "{clerk}");
    let (code, refused) = session.make("third", "plain");
    assert_eq!(code, 64, "{refused}");
    let (_, minds) = session.run(&["minds"]);
    assert!(!view(&minds).contains("third"), "{minds}");

    // The daemon, which holds the host's token, is closed to its user's other processes.
    let environ = std::fs::read(format!("/proc/{}/environ", session.daemon()));
    assert_eq!(
        environ.unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );

    // A mind's end ends the children it forked and spawned, which share its `max_forks`, and its place is free.
    let (code, forked) = session.ask("clerk", "fork please");
    assert_eq!(code, 0, "{forked}");
    let children = || {
        let (_, minds) = session.run(&["minds"]);
        view(&minds).matches("clerk.").count()
    };
    // Both have answered too, so that only those it spawns next are at work.
    eventually("clerk's fork never rested", || {
        let (_, minds) = session.run(&["minds"]);
        view(&minds).matches(": idle, 1 hand(s), ").count() == 4
    });
    let (code, spawned) = session.ask("clerk", "spawn slowly please");
    assert_eq!(code, 0, "{spawned}");
    // The clerk rests, and is told nothing when they finish: its answer is not theirs.
    let working = view(&spawned).lines().next().unwrap();
    assert!(
        working.starts_with("still at work under clerk"),
        "{spawned}"
    );
    assert_eq!(working.matches("clerk.").count(), 2, "{spawned}");
    eventually("clerk never spawned", || children() == 4);
    let (code, ended) = session.run(&["mind_end", "--mind", "clerk"]);
    assert_eq!(code, 0, "{ended}");
    assert_eq!(children(), 0);

    // An ended mind's hand stops.
    let hand = || processes(&dir.to_string_lossy());
    assert_eq!(hand().len(), 1, "{:?}", hand());
    let (code, ended) = session.run(&["mind_end", "--mind", "judge"]);
    assert_eq!(code, 0, "{ended}");
    assert!(view(&ended).ends_with("; its hand has stopped"), "{ended}");
    assert!(hand().is_empty(), "{:?}", hand());
    let (code, again) = session.make("judge", "plain");
    assert_eq!(code, 64, "{again}");

    // `stop` ends the host and every hand, and leaves the store.
    let (code, stopped) = session.run(&["stop"]);
    assert_eq!(code, 0, "{stopped}");
    let store = detail(&stopped).rsplit(' ').next().unwrap();
    assert!(Path::new(store).is_file(), "{stopped}");
    eventually("stop left processes running", || {
        session.running().is_empty()
    });
}

/// A session whose one mind, given a tty-harness hand, has started a `sleep` through it, with a hands' folder 51 bytes
/// long, as a hand directory a few folders deep is: the sockets of minds named with up to 12 characters fit, and no
/// longer. Each is checked: a longer name is refused with nothing started.
fn sleeping(port: u16) -> Session {
    let tmp = tempfile::tempdir().unwrap().path().canonicalize().unwrap();
    let pad = 51 - "/0".len() - tmp.as_os_str().len() - 1;
    let mut session = Session::new(json!({
        "mensor": bin("MENSOR_BIN"),
        "models": [{"name": "fake", "api": "chat", "url": format!("http://127.0.0.1:{port}/v1")}],
        "hands": [{"name": "shell", "harnesses": [{"name": "tty", "path": bin("TTY_HARNESS_BIN")}]}],
    }));
    let dir = session
        .dir
        .path()
        .canonicalize()
        .unwrap()
        .join("d".repeat(pad));
    assert_eq!(dir.join("0").as_os_str().len(), 51);
    session.policy["dir"] = json!(dir);

    let (code, long) = session.make("w123456789012", "shell");
    assert_eq!(code, 64, "{long}");
    let (_, minds) = session.run(&["minds"]);
    assert!(view(&minds).starts_with("no mind is made yet"), "{minds}");
    let (code, made) = session.make("w12345678901", "shell");
    assert_eq!(code, 0, "{made}");
    let (code, started) = session.run(&[
        "mind_ask",
        "--mind",
        "w12345678901",
        "--timeout_ms",
        "20000",
        "start sleep",
    ]);
    assert_eq!(code, 0, "{started}");
    let mine = |session: &Session| {
        let running = session.running();
        running.iter().any(|(_, line)| line.contains("tty-harness"))
            && running.iter().any(|(pid, _)| {
                // The sleep works in the hand's directory, so its command line holds no path: its parent's does.
                processes(SLEEP)
                    .iter()
                    .any(|(sleep, _)| parent(*sleep) == Some(*pid))
            })
    };
    eventually("the sleep never started through tty-harness", || {
        mine(&session)
    });
    session
}

/// The parent of `pid`.
fn parent(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat[stat.rfind(')')? + 1..]
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

#[test]
#[ignore = "needs mensor in MENSOR_BIN and tty-harness in TTY_HARNESS_BIN: make test-mensor-harness"]
fn a_daemon_that_ends_mid_request_takes_its_hosts_hands_and_harnesses_with_it() {
    let (port, _) = model();
    let leftovers = |session: &Session| {
        let mut left = session.running();
        left.extend(processes(SLEEP));
        left
    };

    // `stop` while a request runs: the kit kills the daemon's group.
    let session = sleeping(port);
    let mut asking = Command::new(env!("CARGO_BIN_EXE_mensor-harness"))
        .arg("--dir")
        .arg(session.dir.path().join("session"))
        .args(["--json", "--policy", &session.policy.to_string()])
        .args(["mind_ask", "--mind", "w12345678901", "slow down"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let (code, stopped) = session.run(&["stop", "--timeout", "500"]);
    assert_eq!(code, 0, "{stopped}");
    assert!(detail(&stopped).starts_with("killed"), "{stopped}");
    let _ = asking.wait();
    let began = Instant::now();
    while !leftovers(&session).is_empty() && began.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        leftovers(&session).is_empty(),
        "outlived a killed daemon's group: {:#?}",
        leftovers(&session)
    );
    drop(session);

    // The daemon alone killed, as by the system.
    let session = sleeping(port);
    let daemon = session.daemon().to_string();
    let killed = Command::new("kill").args(["-KILL", &daemon]).status();
    assert!(killed.unwrap().success());
    eventually("the deployment outlived its daemon", || {
        leftovers(&session).is_empty()
    });
    let (code, stopped) = session.run(&["stop"]);
    assert_eq!(
        (code, detail(&stopped)),
        (0, "no daemon is running"),
        "{stopped}"
    );
    drop(session);

    // A hand killed so stops no session of its harnesses: the end of its mind does, and so does `stop`.
    for ending in [&["mind_end", "--mind", "w12345678901"][..], &["stop"]] {
        let session = sleeping(port);
        let hand = (session.running().into_iter()).find(|(_, line)| line.contains(" hand --url "));
        let hand = hand.unwrap().0.to_string();
        let killed = Command::new("kill").args(["-KILL", &hand]).status();
        assert!(killed.unwrap().success());
        // Its mind waits for a hand that never comes by itself: a wait says so at once, and what starts it.
        let began = Instant::now();
        session.run(&[
            "mind_ask",
            "--mind",
            "w12345678901",
            "--timeout_ms",
            "0",
            "hello",
        ]);
        let (code, waited) = session.run(&["mind_wait", "--mind", "w12345678901"]);
        assert_eq!(code, 2, "{waited}");
        assert!(
            detail(&waited).contains("`mind_make` with the same name"),
            "{waited}"
        );
        assert!(
            began.elapsed() < Duration::from_secs(8),
            "{:?}",
            began.elapsed()
        );
        let (code, ended) = session.run(ending);
        assert_eq!(code, 0, "{ended}");
        let left = leftovers(&session);
        assert!(
            !left
                .iter()
                .any(|(_, l)| l.contains("tty-harness --dir ") || l.contains(SLEEP)),
            "{left:#?}"
        );
    }
}

/// Processes killed when dropped.
struct Running(Vec<std::process::Child>);

impl Drop for Running {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
#[ignore = "needs mensor in MENSOR_BIN: make test-mensor-harness"]
fn a_host_that_dies_ends_the_request_under_way_and_its_hands() {
    let (port, _) = model();
    let session = Session::new(json!({
        "mensor": bin("MENSOR_BIN"),
        "models": [{"name": "fake", "api": "chat", "url": format!("http://127.0.0.1:{port}/v1")}],
        "hands": [{"name": "plain"}],
    }));
    let (code, made) = session.make("judge", "plain");
    assert_eq!(code, 0, "{made}");
    let kill_host = || {
        let running = session.running();
        let host = running.iter().find(|(_, l)| l.contains(" serve --listen "));
        let host = host.unwrap().0.to_string();
        let killed = Command::new("kill").args(["-KILL", &host]).status();
        assert!(killed.unwrap().success());
    };
    let began = Instant::now();
    let (code, asked) = std::thread::scope(|scope| {
        let asked = scope.spawn(|| session.ask("judge", "slow down"));
        std::thread::sleep(Duration::from_millis(500));
        kill_host();
        asked.join().unwrap()
    });
    assert_eq!(code, 1, "{asked}");
    assert!(detail(&asked).contains("the host has exited"), "{asked}");
    assert!(began.elapsed() < Duration::from_secs(8));
    // Its hands would dial its port, which may be anyone's, with their tokens: they end though nothing is asked.
    let hands = || {
        let running = session.running();
        running.iter().any(|(_, l)| l.contains(" hand --url "))
    };
    assert!(!hands());
    let (code, stopped) = session.run(&["stop"]);
    assert_eq!(code, 0, "{stopped}");
    let (code, made) = session.make("judge", "plain");
    assert_eq!(code, 0, "{made}");
    assert!(hands());
    kill_host();
    eventually("a hand outlived its host", || !hands());
}

#[test]
#[ignore = "needs mensor in MENSOR_BIN: make test-mensor-harness"]
fn a_mind_makes_a_mind_through_a_hand_that_runs_the_harness() {
    let (port, _) = model();
    let mensor = bin("MENSOR_BIN");
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().canonicalize().unwrap();
    let hand_dir = marker.join("bench");
    std::fs::create_dir(&hand_dir).unwrap();
    let host = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let policy = json!({
        "mensor": mensor,
        "models": [{"name": "fake", "api": "chat", "url": format!("http://127.0.0.1:{port}/v1")}],
        "hands": [{"name": "plain"}],
    });
    let start = |args: &[&str]| {
        Command::new(&mensor)
            .args(args)
            .env("OPENAI_API_KEY", "fake")
            .env("OPENAI_BASE_URL", format!("http://127.0.0.1:{port}/v1"))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    };
    let listen = format!("127.0.0.1:{host}");
    let mut running = Running(vec![start(&[
        "serve",
        "--listen",
        &listen,
        "--model",
        "chat:fake",
    ])]);
    running.0.push(start(&[
        "hand",
        "--url",
        &format!("ws://{listen}/v1/attach"),
        "--mind",
        "chief",
        "--hand",
        "bench",
        "--dir",
        hand_dir.to_str().unwrap(),
        "--capabilities",
        "",
        "--harness",
        &format!("court={}", env!("CARGO_BIN_EXE_mensor-harness")),
        "--harness-policy",
        &format!("court={policy}"),
    ]));
    let mut client = Client::new(Api::new(&format!("http://{listen}"), None).unwrap());
    let run = |client: &mut Client, command: &str, input: Value| {
        let spec = Mensor::commands()
            .into_iter()
            .find(|s| s.name == command)
            .unwrap();
        let args = spec.check(input.as_object().unwrap().clone()).unwrap();
        serde_json::to_value(client.handle(command, "chief", &args)).unwrap()
    };
    // The hand loads the harness, and joins.
    eventually("chief's hand bench never joined", || {
        let read = client
            .api()
            .mind("chief", Instant::now() + Duration::from_secs(5));
        read.is_ok_and(|status| status.hands == ["bench"])
    });

    let asked = run(
        &mut client,
        "mind_ask",
        json!({"mind": "chief", "text": "make a judge", "timeout_ms": 20_000}),
    );
    assert_eq!(asked["stopped"]["reason"], "done", "{asked}");
    let read = run(
        &mut client,
        "mind_read",
        json!({"mind": "chief", "chars": 50_000}),
    );
    assert!(view(&read).contains("judge is made"), "{read}");
    assert!(!processes(&marker.to_string_lossy()).is_empty());

    // The hand's end stops its session of the harness, and the deployment with it.
    let hand = &running.0[1];
    let killed = Command::new("kill")
        .args(["-TERM", &hand.id().to_string()])
        .status();
    assert!(killed.unwrap().success());
    eventually("the deployment outlived the hand that ran it", || {
        processes(&marker.to_string_lossy()).is_empty()
    });
}

#[test]
#[ignore = "needs mensor in MENSOR_BIN: make test-mensor-harness"]
fn a_host_that_failed_after_it_listened_is_started_afresh() {
    let (port, _) = model();
    let dir = tempfile::tempdir().unwrap();
    // A mensor whose first serve says it listens where nothing does, and then hangs: the real one from then on.
    let mensor = dir.path().join("mensor");
    std::fs::write(
        &mensor,
        format!(
            "#!/bin/sh\nif [ ! -e \"$0.ran\" ] && [ \"$1\" = serve ]; then touch \"$0.ran\"\n\
             echo 'INFO mensor::host: serving hands and the API listen=127.0.0.1:1 model=x' >&2; exec sleep 60; fi\n\
             exec {} \"$@\"\n",
            bin("MENSOR_BIN").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&mensor, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let session = Session::new(json!({
        "mensor": mensor,
        "models": [{"name": "fake", "api": "chat", "url": format!("http://127.0.0.1:{port}/v1")}],
        "hands": [{"name": "plain"}],
    }));
    let (code, failed) = session.make("judge", "plain");
    assert_ne!(code, 0, "{failed}");
    let (code, made) = session.make("judge", "plain");
    assert_eq!(code, 0, "{made}");
}
