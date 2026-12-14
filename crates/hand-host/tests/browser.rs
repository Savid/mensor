//! The `browser` capability against a real Chromium and a page served here.
//!
//! Runs only with `CHROMIUM_BIN` set to a Chromium or Chrome binary:
//! `CHROMIUM_BIN=$(which chromium) cargo test -p mensor-hand-host --test browser`.

use std::path::PathBuf;
use std::time::Duration;

use mensor_hand::Capability;
use mensor_hand_host::capabilities::{Allow, Browser, BrowserSettings};
use mensor_protocol::Reply;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn chromium() -> Option<PathBuf> {
    let bin = std::env::var_os("CHROMIUM_BIN")?;
    Some(PathBuf::from(bin))
}

/// Serves the test site on 127.0.0.1, and gives its port. `localhost` on the
/// same port is the host the allow list leaves out.
async fn serve() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut request = vec![0u8; 8192];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).to_string();
                let path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let (status, extra, body) = route(&path, port);
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n{extra}\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    port
}

fn route(path: &str, port: u16) -> (&'static str, String, String) {
    let page = |title: &str, body: &str| {
        format!(
            "<!doctype html><html><head><title>{title}</title></head><body>{body}</body></html>"
        )
    };
    if let Some(query) = path.strip_prefix("/result?q=") {
        let fruit: String = query.chars().filter(char::is_ascii_alphanumeric).collect();
        return (
            "200 OK",
            String::new(),
            page("Result", &format!("<h1>You searched for {fruit}</h1>")),
        );
    }
    match path {
        "/" => (
            "200 OK",
            String::new(),
            page(
                "Search test",
                &format!(
                    "<h1>Find a fruit</h1>\
                     <form action=\"/result\" method=\"get\">\
                     <label for=\"q\">Fruit</label> <input id=\"q\" name=\"q\" type=\"text\">\
                     <button type=\"submit\">Search</button></form>\
                     <a href=\"http://localhost:{port}/elsewhere\">Elsewhere</a> \
                     <a href=\"/go\">Redirect</a>"
                ),
            ),
        ),
        "/go" => (
            "302 Found",
            format!("Location: http://localhost:{port}/elsewhere\r\n"),
            String::new(),
        ),
        "/elsewhere" => (
            "200 OK",
            String::new(),
            page("Elsewhere", "<h1>Elsewhere</h1>"),
        ),
        "/frame" => (
            "200 OK",
            String::new(),
            page(
                "Framed",
                &format!(
                    "<h1>Framed</h1><iframe src=\"http://localhost:{port}/elsewhere\"></iframe>"
                ),
            ),
        ),
        _ => (
            "404 Not Found",
            String::new(),
            page("Missing", "<h1>Missing</h1>"),
        ),
    }
}

async fn ok(browser: &Browser, operation: &str, input: Value) -> String {
    let started = std::time::Instant::now();
    let reply = browser.call(operation, input.clone()).await;
    eprintln!("{operation} {input}: {:?}", started.elapsed());
    match reply {
        Reply::Output(Value::String(text)) => text,
        other => panic!("{operation} {input}: {other:?}"),
    }
}

async fn error(browser: &Browser, operation: &str, input: Value) -> String {
    let started = std::time::Instant::now();
    let reply = browser.call(operation, input.clone()).await;
    eprintln!("{operation} {input}: {:?}", started.elapsed());
    match reply {
        Reply::Error(error) => error,
        other => panic!("{operation} {input} did not fail: {other:?}"),
    }
}

/// The ref on the line of the snapshot that holds `text`.
fn ref_of(snapshot: &str, text: &str) -> String {
    let line = snapshot
        .lines()
        .find(|line| line.contains(text))
        .unwrap_or_else(|| panic!("no line holds {text}:\n{snapshot}"));
    let start = line.find("[r").expect("the line has a ref") + 1;
    let end = start + line[start..].find(']').unwrap();
    line[start..end].to_owned()
}

/// Whether any process still runs with `needle` in its command line.
fn running(needle: &str) -> bool {
    std::fs::read_dir("/proc").unwrap().flatten().any(|entry| {
        std::fs::read(entry.path().join("cmdline"))
            .is_ok_and(|cmdline| String::from_utf8_lossy(&cmdline).contains(needle))
    })
}

/// A browser allowed only 127.0.0.1, the port of the test site, and the
/// browser's profile directory; or `None` without `CHROMIUM_BIN`.
async fn start() -> Option<(Browser, u16, tempfile::TempDir)> {
    let bin = chromium()?;
    let port = serve().await;
    let profile = tempfile::tempdir().unwrap();
    let browser = Browser::new(BrowserSettings {
        bin: Some(bin),
        profile: Some(profile.path().to_path_buf()),
        allow: Allow::new(&["127.0.0.1".to_owned()]).unwrap(),
        ..BrowserSettings::default()
    });
    Some((browser, port, profile))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_is_read_filled_in_and_shown() {
    let Some((browser, port, profile)) = start().await else {
        eprintln!("CHROMIUM_BIN is not set: skipped");
        return;
    };
    let site = format!("http://127.0.0.1:{port}");

    let page = ok(&browser, "open", json!({"url": format!("{site}/")})).await;
    assert!(page.contains("heading \"Find a fruit\" level=1"), "{page}");
    assert!(page.contains("status: 200"), "{page}");
    assert!(page.starts_with("tab t1: Search test\n"), "{page}");
    let field = ref_of(&page, "textbox \"Fruit\"");
    let search = ref_of(&page, "button \"Search\"");

    let typed = ok(&browser, "type", json!({"ref": field, "text": "pear"})).await;
    assert!(typed.contains("value=\"pear\""), "{typed}");
    let result = ok(&browser, "click", json!({"ref": search})).await;
    assert!(
        result.contains("heading \"You searched for pear\""),
        "{result}"
    );
    assert!(result.contains("/result?q=pear"), "{result}");
    assert!(
        error(&browser, "click", json!({"ref": search}))
            .await
            .contains("not on this page")
    );

    let back = ok(&browser, "back", json!({})).await;
    assert!(back.contains("Find a fruit"), "{back}");
    let forward = ok(&browser, "forward", json!({})).await;
    assert!(forward.contains("You searched for pear"), "{forward}");
    ok(&browser, "back", json!({})).await;

    let Reply::Shown { output, media } = browser.call("screenshot", json!({})).await else {
        panic!("a screenshot carries an image");
    };
    assert!(
        output
            .as_str()
            .unwrap()
            .starts_with("screenshot of the view in tab t1")
    );
    assert_eq!(media.len(), 1);
    assert_eq!(media[0].media_type, "image/png");
    assert_eq!(media[0].width, 1280);
    assert!(
        (600..=800).contains(&media[0].height),
        "{}",
        media[0].height
    );
    assert!(media[0].problem().is_none());
    let Reply::Shown { media, .. } = browser.call("screenshot", json!({"ref": search})).await
    else {
        panic!("an element's screenshot carries an image");
    };
    assert!(
        media[0].width < 200 && media[0].height < 100,
        "{:?}",
        (media[0].width, media[0].height)
    );

    let _ = profile;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_allow_list_refuses_other_hosts_however_the_page_gets_there() {
    let Some((browser, port, profile)) = start().await else {
        eprintln!("CHROMIUM_BIN is not set: skipped");
        return;
    };
    let site = format!("http://127.0.0.1:{port}");

    // Refused before it starts, by a redirect, and when the page navigates.
    let refused = error(
        &browser,
        "open",
        json!({"url": format!("http://localhost:{port}/elsewhere")}),
    )
    .await;
    assert!(refused.contains("refused: localhost"), "{refused}");
    let redirected = error(&browser, "open", json!({"url": format!("{site}/go")})).await;
    assert!(redirected.contains("refused: localhost"), "{redirected}");
    let page = ok(&browser, "open", json!({"url": format!("{site}/")})).await;
    let away = ok(
        &browser,
        "click",
        json!({"ref": ref_of(&page, "link \"Elsewhere\"")}),
    )
    .await;
    assert!(
        away.contains(&format!(
            "blocked by the allow list: http://localhost:{port}/elsewhere"
        )),
        "{away}"
    );
    assert!(!away.contains("heading \"Elsewhere\""), "{away}");
    // A frame from another host is a page the browser loads too.
    let framed = ok(&browser, "open", json!({"url": format!("{site}/frame")})).await;
    assert!(
        framed.contains(&format!(
            "blocked by the allow list: http://localhost:{port}/elsewhere"
        )),
        "{framed}"
    );
    let javascript = error(&browser, "open", json!({"url": "javascript:alert(1)"})).await;
    assert!(javascript.contains("only http, https"), "{javascript}");
    // Going back passes over the page that was refused.
    let back = ok(&browser, "back", json!({})).await;
    assert!(back.contains("Find a fruit"), "{back}");

    let _ = profile;
}

#[tokio::test(flavor = "multi_thread")]
async fn tabs_keys_and_waiting_and_the_browser_goes_with_its_hand() {
    let Some((browser, port, profile)) = start().await else {
        eprintln!("CHROMIUM_BIN is not set: skipped");
        return;
    };
    let site = format!("http://127.0.0.1:{port}");
    ok(&browser, "open", json!({"url": format!("{site}/")})).await;

    // Tabs, keys and waiting.
    let blank = ok(
        &browser,
        "open",
        json!({"url": "about:blank", "newTab": true}),
    )
    .await;
    assert!(blank.starts_with("tab t2:"), "{blank}");
    let tabs = ok(&browser, "tabs", json!({})).await;
    assert!(
        tabs.contains("t1: Search test") && tabs.contains("t2 (current): about:blank"),
        "{tabs}"
    );
    let closed = ok(&browser, "close", json!({})).await;
    assert!(
        closed.contains("closed t2") && !closed.contains("t2:"),
        "{closed}"
    );
    ok(&browser, "tab", json!({"id": "t1"})).await;
    ok(&browser, "key", json!({"key": "Tab"})).await;
    let waited = ok(
        &browser,
        "wait",
        json!({"text": "Find a fruit", "ms": 2000}),
    )
    .await;
    assert!(!waited.starts_with("waited"), "{waited}");
    let not_seen = ok(
        &browser,
        "wait",
        json!({"text": "Never on the page", "ms": 300}),
    )
    .await;
    assert!(not_seen.starts_with("waited 300 ms"), "{not_seen}");
    assert!(
        error(&browser, "eval", json!({"js": "1"}))
            .await
            .contains("no operation named eval")
    );
    assert!(
        !browser
            .declare()
            .operations
            .iter()
            .any(|op| op.name == "eval")
    );

    // The browser goes with the hand.
    let needle = profile.path().display().to_string();
    assert!(running(&needle));
    drop(browser);
    for _ in 0..40 {
        if !running(&needle) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!running(&needle), "the browser outlived its hand");
}

#[tokio::test(flavor = "multi_thread")]
async fn eval_is_there_only_when_turned_on_and_a_dead_browser_starts_again() {
    let Some(bin) = chromium() else {
        eprintln!("CHROMIUM_BIN is not set: skipped");
        return;
    };
    let profile = tempfile::tempdir().unwrap();
    let browser = Browser::new(BrowserSettings {
        bin: Some(bin),
        profile: Some(profile.path().to_path_buf()),
        eval: true,
        ..BrowserSettings::default()
    });
    assert!(
        browser
            .declare()
            .operations
            .iter()
            .any(|op| op.name == "eval")
    );
    assert_eq!(ok(&browser, "eval", json!({"js": "1 + 2"})).await, "3");
    assert_eq!(
        ok(&browser, "eval", json!({"js": "Promise.resolve({a: [1]})"})).await,
        r#"{"a":[1]}"#
    );
    assert!(
        error(&browser, "eval", json!({"js": "throw new Error('boom')"}))
            .await
            .contains("boom")
    );

    // Kill it from outside: the next call starts a new one.
    let needle = profile.path().display().to_string();
    let status = std::process::Command::new("pkill")
        .args(["-KILL", "-f", &needle])
        .status()
        .unwrap();
    assert!(status.success());
    for _ in 0..40 {
        if !running(&needle) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let first = browser.call("eval", json!({"js": "1"})).await;
    let again = match first {
        Reply::Output(_) => first,
        Reply::Error(error) => {
            assert!(error.contains("starts again"), "{error}");
            browser.call("eval", json!({"js": "2"})).await
        }
        other @ Reply::Shown { .. } => panic!("{other:?}"),
    };
    assert!(matches!(again, Reply::Output(_)), "{again:?}");
}
