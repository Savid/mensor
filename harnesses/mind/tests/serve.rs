//! The harness against a real `mensor serve` on loopback, its model a fake Chat Completions server and its one hand a
//! `mensor hand` that can do nothing: what a turn is on a real host, and what a session sees of another's.
//! `MENSOR_BIN` names the binary: `make test-mind` builds it and runs this.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use harness_kit::{Harness, Reply};
use mind_harness::Minds;
use serde_json::{Value, json};

const TOKEN: &str = "e2e-token-0123456789";

struct Running(Vec<Child>, PathBuf);

impl Drop for Running {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

fn port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A Chat Completions server that streams `pong: ` and the start of the last message to every request.
fn model() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let body: Value = serde_json::from_slice(&body).unwrap();
                // A prompt to slow down is answered late, so that its turn can be interrupted.
                if body.to_string().contains("slow down") {
                    std::thread::sleep(Duration::from_secs(5));
                }
                let last =
                    body["messages"].as_array().unwrap().last().unwrap()["content"].to_string();
                let said: String = last.chars().take(40).collect();
                let chunk = |delta: Value, finish: Value| {
                    json!({"id": "x", "object": "chat.completion.chunk", "model": "fake",
                        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
                };
                let events = [
                    chunk(
                        json!({"role": "assistant", "content": format!("pong: {said}")}),
                        Value::Null,
                    ),
                    chunk(json!({}), json!("stop")),
                    json!({"id": "x", "object": "chat.completion.chunk", "model": "fake", "choices": [],
                        "usage": {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}}),
                ];
                let mut out = stream;
                let _ = write!(
                    out,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
                );
                for event in events {
                    let _ = write!(out, "data: {event}\n\n");
                }
                let _ = write!(out, "data: [DONE]\n\n");
            });
        }
    });
    port
}

fn run(minds: &mut Minds, command: &str, input: &Value) -> Value {
    let spec = Minds::commands()
        .into_iter()
        .find(|s| s.name == command)
        .unwrap();
    let args = spec.check(input.as_object().unwrap().clone()).unwrap();
    let reply: Reply = minds.handle(command, &args);
    serde_json::to_value(&reply).unwrap()
}

fn text<'a>(reply: &'a Value, field: &str) -> &'a str {
    match field {
        "detail" => reply["stopped"]["detail"].as_str().unwrap(),
        "reason" => reply["stopped"]["reason"].as_str().unwrap(),
        _ => reply[field].as_str().unwrap(),
    }
}

/// Runs `command` until its view starts with `start`, for up to 10 s.
fn until(minds: &mut Minds, command: &str, start: &str) {
    let began = Instant::now();
    while !text(&run(minds, command, &json!({})), "view").starts_with(start) {
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "{command} never began {start:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A `mensor serve` on loopback, its store in `dir`, and a hand `h` of mind `main`, the second of its children.
fn host(dir: &Path) -> (Running, u16) {
    let bin = PathBuf::from(std::env::var("MENSOR_BIN").expect("MENSOR_BIN names a mensor binary"));
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir.join("hand")).unwrap();
    let (host, model) = (port(), model());
    let start = |args: &[&str]| {
        Command::new(&bin)
            .args(args)
            .env("MENSOR_TOKEN", TOKEN)
            .env("OPENAI_API_KEY", "fake")
            .env("OPENAI_BASE_URL", format!("http://127.0.0.1:{model}/v1"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    let store = dir.join("minds.sqlite");
    let mut running = Running(Vec::new(), dir.to_owned());
    let listen = format!("127.0.0.1:{host}");
    running.0.push(start(&[
        "serve",
        "--listen",
        &listen,
        "--store",
        store.to_str().unwrap(),
        "--model",
        "chat:fake",
    ]));
    let attach = format!("ws://127.0.0.1:{host}/v1/attach");
    let hand = dir.join("hand");
    running.0.push(start(&[
        "hand",
        "--url",
        &attach,
        "--mind",
        "main",
        "--hand",
        "h",
        "--dir",
        hand.to_str().unwrap(),
        "--capabilities",
        "",
    ]));
    (running, host)
}

#[test]
#[ignore = "needs a mensor binary in MENSOR_BIN: make test-mind"]
fn a_real_mind_is_asked_answers_is_interrupted_and_waits_for_its_hand() {
    let dir = Path::new("/tmp").join(format!("mind-harness-e2e-{}", std::process::id()));
    let (mut running, host) = host(&dir);
    let policy = json!({"url": format!("http://127.0.0.1:{host}"), "default_mind": "main"});
    let policy = Minds::policy_spec()
        .check(policy.as_object().unwrap().clone())
        .unwrap();
    let session = || Minds::connect(&policy, Some(TOKEN.to_owned())).unwrap();
    let (mut ours, mut theirs) = (session(), session());
    until(&mut ours, "minds", "main: idle, 1 hand(s)");

    let asked = run(
        &mut ours,
        "ask",
        &json!({"text": "hello there", "timeout_ms": 10_000}),
    );
    assert_eq!(text(&asked, "reason"), "done", "{asked}");
    assert_eq!(asked["facts"]["stored"], "accepted");
    assert!(text(&asked, "view").contains("\npong: "), "{asked}");

    // Two sessions give the same words: both are stored. Another's prompt, given just after ours, is not our turn.
    for minds in [&mut ours, &mut theirs] {
        let same = run(
            minds,
            "ask",
            &json!({"text": "the same words", "timeout_ms": 0}),
        );
        assert_eq!(same["facts"]["stored"], "accepted", "{same}");
    }
    let given = run(
        &mut theirs,
        "ask",
        &json!({"text": "bravo words", "timeout_ms": 0}),
    );
    assert_eq!(text(&given, "reason"), "done");
    let waited = run(&mut ours, "wait", &json!({"timeout_ms": 10_000}));
    assert_eq!(text(&waited, "reason"), "done", "{waited}");
    assert!(!text(&waited, "view").contains("bravo"), "{waited}");
    let theirs_waited = run(&mut theirs, "wait", &json!({"timeout_ms": 10_000}));
    assert_eq!(text(&theirs_waited, "reason"), "done", "{theirs_waited}");
    let read = run(
        &mut ours,
        "read",
        &json!({"limit": 512, "from": 0, "chars": 50_000}),
    );
    assert_eq!(
        text(&read, "view")
            .matches(" prompt: the same words")
            .count(),
        2,
        "{read}"
    );

    // A turn interrupted ends its wait changed.
    run(
        &mut ours,
        "ask",
        &json!({"text": "slow down", "timeout_ms": 0}),
    );
    until(&mut ours, "minds", "main: thinking");
    let interrupted = run(&mut ours, "interrupt", &json!({}));
    assert!(
        text(&interrupted, "view").starts_with("main was interrupted: it is "),
        "{interrupted}"
    );
    let paused = run(&mut ours, "wait", &json!({"timeout_ms": 5000}));
    assert_eq!(text(&paused, "reason"), "changed", "{paused}");
    assert_eq!(text(&paused, "detail"), "main paused: interrupted");

    // Its hand gone, a mind given a prompt waits for it: a wait ends there, and one that begins there waits on.
    let _ = running.0[1].kill();
    let _ = running.0[1].wait();
    until(&mut ours, "minds", "main: idle, 0 hand(s)");
    let away = run(
        &mut ours,
        "ask",
        &json!({"text": "are you there", "timeout_ms": 5000}),
    );
    assert_eq!(text(&away, "reason"), "changed", "{away}");
    assert_eq!(
        text(&away, "detail"),
        "main waits for its hand h; it goes on when that attaches"
    );
    let still = run(
        &mut ours,
        "ask",
        &json!({"text": "still there", "timeout_ms": 300}),
    );
    assert_eq!(text(&still, "reason"), "bound", "{still}");
    assert!(
        text(&still, "view").starts_with("main has the prompt; main waits for its hand h;"),
        "{still}"
    );
}
