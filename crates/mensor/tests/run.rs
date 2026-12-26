//! The binaries as a person runs them: `mensor run`, the host alone and
//! `mensor token`.

mod common;

use std::process::Command;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::{Running, spawn};
use mensor_mind::{Item, MindRecord, MindSettings, Store};
use mensor_protocol::Name;
use mensor_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

fn client() -> reqwest::Client {
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::Client::new()
}

/// An address on loopback for a binary to listen on. Its port is below the
/// kernel's ephemeral range, where a test binding port 0 is never given it,
/// in a block of this process's own, and free when it is handed out.
fn listen() -> String {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let block = 20_000 + u16::try_from(std::process::id() % 500).unwrap() * 20;
    for _ in 0..20 {
        let port = block + NEXT.fetch_add(1, Ordering::Relaxed) % 20;
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return format!("127.0.0.1:{port}");
        }
    }
    panic!("no port free in {block}..{}", block + 20);
}

async fn until(what: &str, mut check: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !check().await {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        sleep(Duration::from_millis(50)).await;
    }
}

/// What `GET url` answers, with `token` as the bearer token if there is
/// one, if it answers with success.
async fn get(client: &reqwest::Client, url: &str, token: Option<&str>) -> Option<Value> {
    let mut request = client.get(url);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    let response = request.send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json().await.ok()
}

#[tokio::test]
async fn mensor_run_serves_on_once_its_hand_is_let_go() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("work");
    std::fs::create_dir(&work).unwrap();
    let listen = listen();
    let store = root.path().join("mensor.sqlite");
    // No model is asked: a key that opens nothing is enough to start.
    let mut running = spawn(
        env!("CARGO_BIN_EXE_mensor"),
        &[
            "run",
            "--listen",
            &listen,
            "--dir",
            work.to_str().unwrap(),
            "--store",
            store.to_str().unwrap(),
        ],
        &[("ANTHROPIC_API_KEY", "not-a-key")],
    );
    let (client, main) = (client(), format!("http://{listen}/v1/minds/main"));

    until("local has joined main", async || {
        get(&client, &main, None)
            .await
            .is_some_and(|status| status["hands"] == json!(["local"]))
    })
    .await;
    let released = client
        .post(format!("{main}/release"))
        .json(&json!({"hand": "local"}))
        .send()
        .await
        .unwrap();
    assert_eq!(released.status(), 200);

    sleep(Duration::from_millis(300)).await;
    assert!(running.0.try_wait().unwrap().is_none(), "mensor run exited");
    let status = get(&client, &main, None)
        .await
        .expect("the host stopped serving");
    assert_eq!(status["hands"], json!([]));
    assert!(work.exists(), "the hand's own directory is kept");
}

#[tokio::test]
async fn mensor_run_ends_though_nobody_is_left_to_read_its_log() {
    let work = tempfile::tempdir().unwrap();
    let listen = listen();
    // As when the terminal it logs to has closed.
    let (read, log) = std::io::pipe().unwrap();
    let mut running = common::spawn_logging(
        env!("CARGO_BIN_EXE_mensor"),
        &[
            "run",
            "--listen",
            &listen,
            "--dir",
            work.path().to_str().unwrap(),
        ],
        &[("ANTHROPIC_API_KEY", "not-a-key")],
        log,
    );
    let (client, main) = (client(), format!("http://{listen}/v1/minds/main"));
    until("local has joined main", async || {
        get(&client, &main, None)
            .await
            .is_some_and(|status| status["hands"] == json!(["local"]))
    })
    .await;
    drop(read);
    assert!(running.terminate().success());
}

/// A delete whose rows are committed has deleted them, though the disk then
/// takes no write to the file they were in: the host says so, and logs that
/// the text may be left in the store's log. So it does when it starts again.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_delete_the_store_committed_is_done_though_its_file_takes_no_write() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("mensor.sqlite");
    let store = SqliteStore::open(&path).unwrap();
    let prompt = |text: String| Item::Prompt {
        key: None,
        text,
        from: None,
    };
    // The rows of `m` are the last in the file, past what the host may write.
    let first = MindRecord::root(Name::new("first").unwrap());
    let filler = prompt("x".repeat(2 << 20));
    store.create(&first, &[filler]).unwrap();
    let m = MindRecord {
        settings: std::sync::Arc::new(MindSettings {
            system: Some("a private role".into()),
            ..MindSettings::default()
        }),
        ..MindRecord::root(Name::new("m").unwrap())
    };
    let private = prompt("a private word ".repeat(3000));
    store.create(&m, &[private, Item::Ended]).unwrap();
    drop(store);

    let listen = listen();
    let log = root.path().join("log");
    // No file grows past 512 KiB or 1 MiB, as the shell counts: the store's
    // log holds the commit, and the file it is then written to fails.
    let limited = "trap '' XFSZ; ulimit -f 1024; exec \"$0\" \"$@\"";
    let serve = || {
        common::spawn_logging(
            "sh",
            &[
                "-c",
                limited,
                env!("CARGO_BIN_EXE_mensor"),
                "serve",
                "--listen",
                &listen,
                "--store",
                path.to_str().unwrap(),
            ],
            &[("ANTHROPIC_API_KEY", "not-a-key")],
            std::fs::File::create(&log).unwrap(),
        )
    };
    let (client, m) = (client(), format!("http://{listen}/v1/minds/m"));
    let serves = async || get(&client, &m, None).await.is_some();
    let mut host = serve();
    until("the host serves", serves).await;
    let deleted = client.delete(&m).send().await.unwrap();
    assert_eq!(deleted.status(), 200);
    let left = get(&client, &m, None).await.unwrap();
    assert_eq!(
        (&left["state"], &left["length"], &left["system"]),
        (&json!("ended"), &json!(1), &Value::Null)
    );
    let logged = std::fs::read_to_string(&log).unwrap();
    assert!(logged.contains("the deleted text may stay"), "{logged}");
    assert!(!logged.contains("private"), "{logged}");

    host.terminate();
    let _host = serve();
    until("the host serves again", serves).await;
    assert_eq!(get(&client, &m, None).await.unwrap(), left);
    let logged = std::fs::read_to_string(&log).unwrap();
    assert!(
        logged.contains("text deleted earlier may still be in it"),
        "{logged}"
    );
}

/// A Messages API whose model asks for `command` once, then ends its turn.
#[cfg(target_os = "linux")]
async fn model(command: &'static str) -> String {
    let answer = move |axum::Json(body): axum::Json<Value>| async move {
        let usage = json!({"input_tokens": 1, "output_tokens": 1});
        axum::Json(if body["messages"].to_string().contains("tool_result") {
            json!({"content": [{"type": "text", "text": "Done."}], "stop_reason": "end_turn", "usage": usage})
        } else {
            let asked = json!({"type": "tool_use", "id": "toolu_1", "name": "bash", "input": {"command": command}});
            json!({"content": [asked], "stop_reason": "tool_use", "usage": usage})
        })
    };
    let app = axum::Router::new().route("/v1/messages", axum::routing::post(answer));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    format!("http://{address}")
}

/// `mensor run` whose model asks for `command` once, with fake credentials:
/// the process, and the history of its mind once the model has its answer.
#[cfg(target_os = "linux")]
async fn run_once(command: &'static str, work: &std::path::Path) -> (Running, String) {
    let base = model(command).await;
    let listen = listen();
    let running = spawn(
        env!("CARGO_BIN_EXE_mensor"),
        &["run", "--listen", &listen, "--dir", work.to_str().unwrap()],
        &[
            ("ANTHROPIC_API_KEY", "fake-model-key"),
            ("ANTHROPIC_BASE_URL", &base),
            ("MENSOR_TOKEN", "fake-host-token"),
        ],
    );
    let (client, main) = (client(), format!("http://{listen}/v1/minds/main"));
    let token = Some("fake-host-token");
    until("local has joined main", async || {
        get(&client, &main, token)
            .await
            .is_some_and(|status| status["hands"] == json!(["local"]))
    })
    .await;

    let prompted = client
        .post(format!("{main}/prompt"))
        .bearer_auth("fake-host-token")
        .json(&json!({"text": "run it"}))
        .send()
        .await
        .unwrap();
    assert_eq!(prompted.status(), 202);
    let mut history = String::new();
    until("the model has its answer", async || {
        let read = get(&client, &format!("{main}/history"), token).await;
        history = read.map(|read| read.to_string()).unwrap_or_default();
        history.contains("Done.")
    })
    .await;
    (running, history)
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_command_cannot_read_the_credentials_of_the_mensor_run_it_runs_in() {
    common::not_root();
    let work = tempfile::tempdir().unwrap();
    let (running, history) = run_once(common::PROBE, work.path()).await;

    // The command looked at the process it runs in, and was refused.
    let parent = format!("parent={}", running.0.id());
    assert!(history.contains(&parent), "{history}");
    assert!(history.contains("Permission denied"), "{history}");
    assert!(!history.contains("fake-model-key"), "{history}");
    assert!(!history.contains("fake-host-token"), "{history}");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn what_a_command_leaves_running_ends_with_the_mensor_run_a_signal_stops() {
    let work = tempfile::tempdir().unwrap();
    let (mut running, history) = run_once(common::LEAVES, work.path()).await;
    let leftover = common::leftover(&history);
    assert!(!common::gone(leftover), "{leftover} ended with its call");

    assert!(running.terminate().success());
    common::ends(leftover);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_host_alone_hides_its_environment_from_its_users_other_processes() {
    common::not_root();
    let listen = listen();
    let running = spawn(
        env!("CARGO_BIN_EXE_mensor-mind"),
        &["--listen", &listen],
        &[
            ("ANTHROPIC_API_KEY", "fake-model-key"),
            ("MENSOR_TOKEN", "fake-host-token"),
        ],
    );
    let (client, minds) = (client(), format!("http://{listen}/v1/minds"));
    until("the host serves", async || {
        get(&client, &minds, Some("fake-host-token"))
            .await
            .is_some()
    })
    .await;

    let pid = running.0.id();
    for file in ["environ", "mem"] {
        let read = std::fs::read(format!("/proc/{pid}/{file}"));
        let error = read.expect_err(file);
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied, "{file}");
    }
}

/// What `mensor token` does, given `args` and `vars` alone.
fn token(args: &[&str], vars: &[(&str, &str)]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_mensor"))
        .arg("token")
        .args(args)
        .env_clear()
        .envs(vars.iter().copied())
        .output()
        .unwrap()
}

#[tokio::test]
async fn a_host_takes_the_tokens_mensor_token_makes_until_they_are_revoked_for_good() {
    let host = [("MENSOR_TOKEN", "fake-host-token")];
    let made = |args: &[&str]| {
        let made = token(&[&["--mind", "m"], args].concat(), &host);
        assert!(made.status.success(), "{made:?}");
        let token = String::from_utf8(made.stdout).unwrap().trim().to_owned();
        let name = token.split('.').take(2).collect::<Vec<_>>().join(".");
        let told = String::from_utf8(made.stderr).unwrap();
        assert!(told.ends_with(&format!(" {name}\n")), "{told}");
        (token, name)
    };
    let now = || SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    for (time, seconds) in [
        ("90s", 90),
        ("2m", 120),
        ("12h", 43_200),
        ("30d", 2_592_000),
    ] {
        let before = now().as_secs();
        let (made, _) = made(&["--expires", time]);
        let expires: u64 = made.split('.').nth(2).unwrap().parse().unwrap();
        let lasts = before + seconds..=now().as_secs() + seconds;
        assert!(lasts.contains(&expires), "{time}: {made}");
    }

    let (kept, _) = made(&["--expires", "1h"]);
    let (revoked, name) = made(&[]);
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("mensor.sqlite");
    let client = client();
    let serve = async || {
        let listen = listen();
        let args = ["--listen", &listen, "--store", store.to_str().unwrap()];
        let vars = [("ANTHROPIC_API_KEY", "fake-model-key"), host[0]];
        let running = spawn(env!("CARGO_BIN_EXE_mensor-mind"), &args, &vars);
        let minds = format!("http://{listen}/v1/minds");
        until("the host serves", async || {
            get(&client, &minds, Some(&kept)).await.is_some()
        })
        .await;
        (running, listen, minds)
    };
    let (running, listen, minds) = serve().await;
    assert!(get(&client, &minds, Some(&revoked)).await.is_some());
    let revoke = async |by: &str| {
        let url = format!("http://{listen}/v1/tokens/revoke");
        let asked = client.post(url).bearer_auth(by);
        let asked = asked.json(&json!({"token": name})).send().await;
        asked.unwrap().status()
    };
    assert_eq!(revoke(&revoked).await, 403);
    assert_eq!(revoke("fake-host-token").await, 204);
    assert_eq!(get(&client, &minds, Some(&revoked)).await, None);
    assert!(get(&client, &minds, Some(&kept)).await.is_some());

    drop(running);
    let (_running, _, minds) = serve().await;
    assert_eq!(get(&client, &minds, Some(&revoked)).await, None);
}

#[test]
fn mensor_token_makes_none_without_the_hosts_or_for_a_child_or_no_time() {
    let host = [("MENSOR_TOKEN", "fake-host-token")];
    for vars in [&[][..], &[("MENSOR_TOKEN", "")]] {
        let without = token(&["--mind", "m"], vars);
        assert!(!without.status.success());
        let told = String::from_utf8(without.stderr).unwrap();
        assert!(told.contains("MENSOR_TOKEN holds no host token"), "{told}");
    }
    let mut refused = vec![vec!["--mind", "m.d3342iuj"]];
    for time in ["0d", "12", "h", "1w", "-1h", "1.5h", ""] {
        refused.push(vec!["--mind", "m", "--expires", time]);
    }
    for args in refused {
        let refused = token(&args, &host);
        assert!(!refused.status.success(), "{args:?}");
        assert!(refused.stdout.is_empty(), "{args:?}");
    }
}

/// What `mensor serve` says as it refuses to start, given only `vars` and
/// `args`: its error, and its exit.
fn refused(args: &[&str], vars: &[(&str, &str)]) -> String {
    let ran = Command::new(env!("CARGO_BIN_EXE_mensor"))
        .arg("serve")
        .args(args)
        .env_clear()
        .envs(vars.iter().copied())
        .output()
        .unwrap();
    assert!(!ran.status.success(), "it started");
    String::from_utf8(ran.stderr).unwrap()
}

/// A Postgres URL nothing answers at, with a password it must never show.
const UNREACHED: &str = "postgres://mensor:not-a-secret@127.0.0.1:1/m?sslmode=disable";

#[test]
fn a_host_keeps_its_histories_in_one_store_and_is_refused_two() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("mensor.sqlite");
    let said = refused(
        &["--store", file.to_str().unwrap()],
        &[("MENSOR_POSTGRES", UNREACHED)],
    );
    assert!(
        said.contains("--store and MENSOR_POSTGRES are both set"),
        "{said}"
    );
    assert!(!said.contains("not-a-secret"), "{said}");
    assert!(!file.exists(), "it made the file");
}

#[cfg(not(feature = "postgres"))]
#[test]
fn a_mensor_built_without_postgres_refuses_a_postgres_url() {
    let said = refused(&[], &[("MENSOR_POSTGRES", UNREACHED)]);
    assert!(said.contains("built without Postgres"), "{said}");
    assert!(!said.contains("not-a-secret"), "{said}");
}

#[cfg(feature = "postgres")]
#[test]
fn a_host_that_cannot_reach_its_postgres_says_so_without_its_password() {
    let said = refused(&[], &[("MENSOR_POSTGRES", UNREACHED)]);
    assert!(said.contains("error connecting to server"), "{said}");
    assert!(!said.contains("not-a-secret"), "{said}");
}
