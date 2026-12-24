//! The harness between clients and servers on the loopback: that it changes nothing with no rule, and breaks exactly
//! what a rule says.

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::Path;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use harness_kit::{Args, Harness, Reply};
use proptest::prelude::*;
use serde_json::{Value, json};
use wire_harness::Wire;

/// What proptest's cases come from, the same each run unless `PROPTEST_RNG_SEED` says otherwise.
const PROPERTY_SEED: u64 = 0x77_69_72_65;

fn open(policy: &Value) -> Wire {
    let policy = Wire::policy_spec().check(policy.as_object().unwrap().clone());
    Wire::open(Path::new("."), &policy.unwrap()).unwrap()
}

fn run(wire: &mut Wire, command: &str, input: &Value) -> Reply {
    let spec = Wire::commands().into_iter().find(|s| s.name == command);
    let args: Args = spec
        .unwrap()
        .check(input.as_object().unwrap().clone())
        .unwrap();
    wire.handle(command, &args)
}

/// The view of a reply that is done.
fn view(wire: &mut Wire, command: &str, input: &Value) -> String {
    let reply = run(wire, command, input);
    assert_eq!(reply.code, 0, "{reply:?}");
    reply.view
}

/// A harness, its relay's port, and each connection the server behind it takes.
type Relayed = (Wire, u16, Receiver<TcpStream>);

/// Gives the session's one relay these rules, in place of those it had: what is new.
fn rules(wire: &mut Wire, rules: &Value) -> String {
    let to = view(wire, "show", &json!({}));
    let to = to
        .lines()
        .next()
        .unwrap()
        .split(" to ")
        .nth(1)
        .unwrap()
        .to_owned();
    view(wire, "relay", &json!({"to": to, "rules": rules}))
}

/// What `show` says once `count` more have ended or are held.
fn wait(wire: &mut Wire, count: u64) -> String {
    view(wire, "show", &json!({"wait": count}))
}

/// A server that hands over each connection it takes, and a relay in front of it.
fn relayed(scheme: &str) -> Relayed {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let (taken, connections) = channel();
    std::thread::spawn(move || {
        for connection in server.incoming().flatten() {
            if taken.send(connection).is_err() {
                return;
            }
        }
    });
    let mut wire = open(&json!({}));
    let reply = run(
        &mut wire,
        "relay",
        &json!({"to": format!("{scheme}://127.0.0.1:{port}")}),
    );
    let port = u16::try_from(reply.facts["port"].as_u64().unwrap()).unwrap();
    (wire, port, connections)
}

fn connect(port: u16) -> TcpStream {
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream.set_nodelay(true).unwrap();
    stream
}

/// A server that answers each request with what `answer` gives for it, on as many connections as come.
fn served(scheme: &str, answer: fn(&str) -> Vec<u8>) -> (Wire, u16) {
    let (wire, port, connections) = relayed(scheme);
    std::thread::spawn(move || {
        for connection in connections {
            std::thread::spawn(move || {
                let mut reader = BufReader::new(connection.try_clone().unwrap());
                while let Some(request) = message(&mut reader) {
                    if (&connection).write_all(&answer(&request)).is_err() {
                        return;
                    }
                }
            });
        }
    });
    (wire, port)
}

/// The next message with a `content-length`, head and body; none at the end, or a reset.
fn message(reader: &mut BufReader<TcpStream>) -> Option<String> {
    let mut text = String::new();
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = n.trim().parse().unwrap();
        }
        text.push_str(&line);
        if line == "\r\n" {
            break;
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    Some(text + &String::from_utf8(body).unwrap())
}

/// Everything to the end of the connection, and whether it ended with a reset.
fn rest(mut stream: &TcpStream) -> (Vec<u8>, bool) {
    let (mut all, mut buffer) = (Vec::new(), [0; 4096]);
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => return (all, false),
            Ok(n) => all.extend_from_slice(&buffer[..n]),
            Err(e) if e.kind() == ErrorKind::ConnectionReset => return (all, true),
            Err(e) => panic!("{e} after {} B", all.len()),
        }
    }
}

fn hello(_: &str) -> Vec<u8> {
    b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello".to_vec()
}

/// Asks once on `stream`, which stays open: the answer.
fn ask(stream: &TcpStream, request: &str) -> Option<String> {
    let mut stream = stream;
    stream.write_all(request.as_bytes()).unwrap();
    message(&mut BufReader::new(stream.try_clone().unwrap()))
}

/// What one side sends, in pieces: whole messages, broken ones and bytes that are none.
fn sends(messages: &'static [&'static str]) -> impl Strategy<Value = Vec<Vec<u8>>> {
    let part = prop_oneof![
        4 => proptest::sample::select(messages).prop_map(|text| text.as_bytes().to_vec()),
        1 => proptest::collection::vec(any::<u8>(), 0..200),
    ];
    let parts = proptest::collection::vec(part, 0..5);
    (parts, proptest::collection::vec(1usize..90, 1..12)).prop_map(|(parts, sizes)| {
        let bytes = parts.concat();
        let mut rest = bytes.as_slice();
        let mut pieces = Vec::new();
        for size in sizes.iter().cycle() {
            if rest.is_empty() {
                break;
            }
            let (piece, left) = rest.split_at((*size).min(rest.len()));
            pieces.push(piece.to_vec());
            rest = left;
        }
        pieces
    })
}

fn config() -> ProptestConfig {
    let mut config = ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    if std::env::var_os("PROPTEST_RNG_SEED").is_none() {
        config.rng_seed = proptest::test_runner::RngSeed::Fixed(PROPERTY_SEED);
    }
    config
}

proptest! {
    #![proptest_config(config())]

    /// Whatever the two sides send, in whatever pieces, HTTP or not, whichever closes first, each gets every byte of
    /// the other's and then its end. A rule that matches nothing changes none of it.
    #[test]
    fn what_no_rule_takes_passes_as_it_was_sent(
        up in sends(&[
            "GET /a HTTP/1.1\r\nhost: x\r\n\r\n",
            "POST /b HTTP/1.1\r\nContent-Length: 11\r\n\r\nhello\r\n\r\nxx",
            "POST /c HTTP/1.1\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
            "GET /ws HTTP/1.1\r\nconnection: upgrade\r\nupgrade: websocket\r\n\r\n",
            "HEAD /d HTTP/1.0\n\n",
            "PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n",
        ]),
        down in sends(&[
            "HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello",
            "HTTP/1.1 100 Continue\r\n\r\n",
            "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5;x\r\nhello\r\n0\r\nt: v\r\n\r\n",
            "HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\n\r\n\x01\x05hello",
            "HTTP/1.1 304 Not Modified\r\n\r\n",
            "HTTP/1.0 200 OK\r\n\r\nto the end",
        ]),
        armed: bool,
        raw: bool,
        server_first: bool,
    ) {
        // Every case goes through the same two relays, as a long session's connections do.
        static RELAYS: LazyLock<Mutex<[Relayed; 2]>> =
            LazyLock::new(|| Mutex::new([relayed("http"), relayed("tcp")]));
        let mut relays = RELAYS.lock().unwrap_or_else(PoisonError::into_inner);
        let (wire, port, connections) = &mut relays[usize::from(raw)];
        let mut set = json!([{"do": "reset", "match": "no such line", "times": 9}]);
        if !armed {
            set = json!([]);
        }
        rules(wire, &set);
        let client = connect(*port);
        let server = connections.recv().unwrap();
        server.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        server.set_nodelay(true).unwrap();
        let speak = |mut stream: &TcpStream, pieces: &[Vec<u8>]| {
            for piece in pieces {
                stream.write_all(piece).unwrap();
            }
            stream.shutdown(Shutdown::Write).unwrap();
        };
        let (got, answered) = std::thread::scope(|scope| {
            let (server, up, down) = (&server, &up, &down);
            let far = scope.spawn(move || {
                if server_first {
                    speak(server, down);
                    rest(server)
                } else {
                    let got = rest(server);
                    speak(server, down);
                    got
                }
            });
            if server_first {
                let answered = rest(&client);
                speak(&client, up);
                (far.join().unwrap(), answered)
            } else {
                speak(&client, up);
                let got = far.join().unwrap();
                (got, rest(&client))
            }
        });
        prop_assert_eq!(got, (up.concat(), false));
        prop_assert_eq!(answered, (down.concat(), false));
    }
}

#[test]
fn a_reset_comes_after_exactly_the_bytes_the_rule_says() {
    // Chunked, in chunks no cut falls between, and more than the sockets' buffers hold.
    fn stream(_: &str) -> Vec<u8> {
        let mut out = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n".to_vec();
        for _ in 0..20_000 {
            out.extend_from_slice(b"400\r\n");
            out.extend_from_slice(&[b'x'; 1024]);
            out.extend_from_slice(b"\r\n");
        }
        out
    }
    let (mut wire, port) = served("http", stream);
    for after in [0, 300, 15_000_000] {
        rules(
            &mut wire,
            &json!([{"do": "reset", "match": "GET /s", "after": after}]),
        );
        let client = connect(port);
        (&client).write_all(b"GET /s HTTP/1.1\r\n\r\n").unwrap();
        // A client that is slow to read gets them all the same.
        let mut got = vec![0; 200_000];
        std::thread::sleep(Duration::from_millis(100));
        let first = (&client).read(&mut got).unwrap();
        got.truncate(first);
        std::thread::sleep(Duration::from_millis(300));
        let (more, reset) = rest(&client);
        got.extend(more);
        assert!(reset);
        assert_eq!(String::from_utf8(got).unwrap().matches('x').count(), after);
        let line = wait(&mut wire, 1);
        assert!(line.contains(&format!("got {after} B")), "{line}");
        assert!(line.contains(&format!("after {after} B")), "{line}");
    }
}

#[test]
fn rules_take_exchanges_in_turn_and_the_connection_carries_on() {
    let (mut wire, port) = served("http", |request| {
        assert!(!request.contains("taken"), "the server got {request}");
        hello(request)
    });
    let script = json!([
        {"do": "pass", "match": "POST /x"},
        {"do": "status", "match": "POST /x", "times": 2, "status": 529, "headers": ["retry-after: 1"], "body": "busy"},
    ]);
    rules(&mut wire, &script);
    let client = connect(port);
    let send = |body: &str| {
        let request = format!(
            "POST /x HTTP/1.1\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        ask(&client, &request).unwrap()
    };
    assert!(send("first").ends_with("hello"));
    // Not one the rule matches, so it counts for nothing.
    assert!(
        ask(&client, "GET /x HTTP/1.1\r\n\r\n")
            .unwrap()
            .ends_with("hello")
    );
    for _ in 0..2 {
        let answer = send("taken");
        assert!(answer.starts_with("HTTP/1.1 529 "), "{answer}");
        assert!(answer.contains("\r\nretry-after: 1\r\n"), "{answer}");
        assert!(answer.ends_with("\r\n\r\nbusy"), "{answer}");
    }
    assert!(send("last").ends_with("hello"));
    let lines = wait(&mut wire, 5);
    assert_eq!(lines.matches("complete").count(), 3, "{lines}");
    assert_eq!(
        lines.matches("529, sent 5 B, got 4 B").count(),
        2,
        "{lines}"
    );
    // Each is shown as what it has that the one before did not.
    let second = lines.split("\n#2 ").nth(1).unwrap();
    assert!(
        second.contains("\n> request as #1's, but:\n  GET /x HTTP/1.1"),
        "{lines}"
    );
    assert!(second.contains("\n  no body\n"), "{lines}");
    // What was shown is not new, and is still there to ask for.
    let reply = run(&mut wire, "show", &json!({"wait": 1, "timeout_ms": 0}));
    assert_eq!(reply.code, 2, "{reply:?}");
    assert!(reply.view.contains("nothing new"), "{reply:?}");
    assert!(view(&mut wire, "show", &json!({"exchange": 3})).contains("\n> body, 5 B:\ntaken\n"));
}

#[test]
fn a_server_that_does_not_change_protocol_is_followed_on_the_same_connection() {
    let (mut wire, port) = served("http", hello);
    let client = connect(port);
    for _ in 0..2 {
        let request = "GET /up HTTP/1.1\r\nconnection: upgrade\r\nupgrade: h2c\r\n\r\n";
        assert!(ask(&client, request).unwrap().ends_with("hello"));
    }
    let lines = wait(&mut wire, 2);
    assert_eq!(lines.matches("GET /up 200, got 5 B").count(), 2, "{lines}");
}

#[test]
fn a_rule_answers_even_as_the_server_closes() {
    let (mut wire, port, connections) = relayed("http");
    rules(
        &mut wire,
        &json!([{"do": "status", "status": 503, "body": "no"}]),
    );
    let mut client = connect(port);
    client
        .write_all(b"POST /x HTTP/1.1\r\ncontent-length: 2\r\n\r\n")
        .unwrap();
    // The rule has the request before the server goes, and gives its answer after.
    let server = connections.recv().unwrap();
    std::thread::sleep(Duration::from_millis(50));
    drop(server);
    std::thread::sleep(Duration::from_millis(50));
    client.write_all(b"hi").unwrap();
    let (got, reset) = rest(&client);
    let got = String::from_utf8(got).unwrap();
    assert!(
        got.starts_with("HTTP/1.1 503 ") && got.ends_with("no") && !reset,
        "{got} {reset}"
    );
}

#[test]
fn a_reset_before_the_server_and_one_after_it_differ_in_what_the_server_got() {
    let (mut wire, port, connections) = relayed("http");
    for (does, reaches) in [("reset", false), ("lose", true), ("close", false)] {
        rules(&mut wire, &json!([{"do": does}]));
        let mut client = connect(port);
        client
            .write_all(b"POST /pay HTTP/1.1\r\ncontent-length: 2\r\n\r\nhi")
            .unwrap();
        let server = connections.recv().unwrap();
        let mut reader = BufReader::new(server.try_clone().unwrap());
        assert_eq!(message(&mut reader).is_some(), reaches, "{does}");
        if reaches {
            (&server).write_all(&hello("")).unwrap();
        }
        assert_eq!(rest(&client), (Vec::new(), does != "close"), "{does}");
        let line = wait(&mut wire, 1);
        assert_eq!(line.contains("the server answered"), reaches, "{line}");
    }
}

#[test]
fn a_hold_ends_when_cleared_or_timed_out_or_the_client_leaves() {
    let (mut wire, port) = served("http", hello);
    let get = b"GET /h HTTP/1.1\r\n\r\n";

    rules(&mut wire, &json!([{"do": "hold", "after": 2}]));
    let mut client = connect(port);
    client.write_all(get).unwrap();
    let held = wait(&mut wire, 1);
    assert!(
        held.contains("got 2 B") && held.contains("held by rule 1"),
        "{held}"
    );
    client
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let mut got = Vec::new();
    assert!(client.read_to_end(&mut got).is_err());
    assert!(got.ends_with(b"\r\n\r\nhe"), "{got:?}");
    // Held anew by the rules that follow, nothing passes between.
    let anew = rules(&mut wire, &json!([{"do": "hold", "exchange": 1}]));
    assert!(anew.contains("held by rule 2"), "{anew}");
    assert!(client.read_to_end(&mut got).is_err());
    assert!(got.ends_with(b"\r\n\r\nhe"), "{got:?}");
    rules(&mut wire, &json!([]));
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut left = [0; 3];
    client.read_exact(&mut left).unwrap();
    assert_eq!(&left, b"llo");
    // It is news again once it ends.
    let ended = wait(&mut wire, 1);
    assert!(ended.contains("complete"), "{ended}");

    rules(&mut wire, &json!([{"do": "hold", "ms": 300}]));
    let began = Instant::now();
    assert!(
        ask(&connect(port), "GET /h HTTP/1.1\r\n\r\n")
            .unwrap()
            .ends_with("hello")
    );
    assert!(began.elapsed() >= Duration::from_millis(300));
    wait(&mut wire, 1);

    rules(&mut wire, &json!([{"do": "hold"}]));
    let mut client = connect(port);
    client.write_all(get).unwrap();
    wait(&mut wire, 1);
    drop(client);
    let left = wait(&mut wire, 1);
    assert!(
        left.contains("the client left, held ") && left.contains(" ms by rule 4"),
        "{left}"
    );
}

#[test]
fn rules_that_go_leave_nothing_held() {
    let (mut wire, port) = served("http", hello);
    // Two holds on one connection, the second taking it over.
    rules(
        &mut wire,
        &json!([{"do": "hold", "after": 2}, {"do": "hold"}]),
    );
    let mut client = connect(port);
    for _ in 0..2 {
        client.write_all(b"GET /h HTTP/1.1\r\n\r\n").unwrap();
        wait(&mut wire, 1);
    }
    rules(&mut wire, &json!([]));
    let mut reader = BufReader::new(client);
    assert!(message(&mut reader).unwrap().ends_with("hello"));
    assert!(message(&mut reader).unwrap().ends_with("hello"));
    // Rules that go as one of them takes an exchange.
    for i in 0..300 {
        rules(&mut wire, &json!([{"do": "hold"}]));
        let mut client = connect(port);
        client.write_all(b"GET /h HTTP/1.1\r\n\r\n").unwrap();
        std::thread::sleep(Duration::from_micros(i));
        rules(&mut wire, &json!([]));
        let answer = message(&mut BufReader::new(client));
        assert!(answer.is_some_and(|a| a.ends_with("hello")), "round {i}");
    }
}

#[test]
fn a_connection_whose_client_left_a_rule_waiting_is_let_go() {
    let (mut wire, port) = served("http", hello);
    rules(
        &mut wire,
        &json!([{"do": "status", "status": 503, "times": 200}]),
    );
    // More than may be open at once, each gone before its request is whole.
    for _ in 0..200 {
        let mut client = connect(port);
        client
            .write_all(b"POST / HTTP/1.1\r\ncontent-length: 9\r\n\r\nabc")
            .unwrap();
    }
    rules(&mut wire, &json!([]));
    assert!(
        ask(&connect(port), "GET / HTTP/1.1\r\n\r\n")
            .unwrap()
            .ends_with("hello")
    );
}

#[test]
fn a_lost_answer_is_lost_whatever_it_is() {
    for answer in [
        "HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\n\r\n\u{1}\u{5}hello",
        "HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\ncut",
        "no HTTP at all\r\n\r\n",
    ] {
        let (mut wire, port, connections) = relayed("http");
        rules(&mut wire, &json!([{"do": "lose"}]));
        let mut client = connect(port);
        client
            .write_all(b"GET / HTTP/1.1\r\nupgrade: websocket\r\n\r\n")
            .unwrap();
        let mut server = connections.recv().unwrap();
        message(&mut BufReader::new(server.try_clone().unwrap())).unwrap();
        server.write_all(answer.as_bytes()).unwrap();
        server.shutdown(Shutdown::Write).unwrap();
        assert_eq!(rest(&client), (Vec::new(), true), "{answer}");
    }
}

#[test]
fn a_reset_now_says_how_much_had_passed() {
    let (mut wire, port, connections) = relayed("tcp");
    let client = connect(port);
    let mut server = connections.recv().unwrap();
    std::thread::spawn(move || while server.write_all(&[b'x'; 10_000]).is_ok() {});
    let reader = std::thread::spawn(move || rest(&client));
    std::thread::sleep(Duration::from_millis(100));
    let line = rules(&mut wire, &json!([{"do": "reset", "exchange": 1}]));
    let (got, reset) = reader.join().unwrap();
    assert!(
        reset && line.contains(&format!("reset by rule 1 after {} B", got.len())),
        "{} B: {line}",
        got.len()
    );
}

#[test]
fn a_compressed_body_is_shown_unpacked() {
    fn gzip(_: &str) -> Vec<u8> {
        // "hello hello hello hello", as `gzip` packs it.
        let body = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x00\x03\xcbH\xcd\xc9\xc9W\xc8@'\x01\xe3Q=\x8d\x17\x00\x00\x00";
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-encoding: gzip\r\ncontent-length: {}\r\n\r\n",
            body.len()
        );
        [head.as_bytes(), body].concat()
    }
    let (mut wire, port) = served("http", gzip);
    let mut client = connect(port);
    client
        .write_all(b"GET / HTTP/1.1\r\nconnection: close\r\n\r\n")
        .unwrap();
    let shown = wait(&mut wire, 1);
    assert!(shown.contains("hello hello hello hello"), "{shown}");
}

#[test]
fn an_open_websocket_is_read_and_cut_where_it_stands() {
    let (mut wire, port, connections) = relayed("http");
    let upgrade = "GET /ws HTTP/1.1\r\nconnection: Upgrade\r\nupgrade: websocket\r\n\r\n";
    let mut client = connect(port);
    client.write_all(upgrade.as_bytes()).unwrap();
    let mut server = connections.recv().unwrap();
    message(&mut BufReader::new(server.try_clone().unwrap())).unwrap();
    // The first message in the same write as the head, as a server may.
    server
        .write_all(b"HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\n\r\n\x81\x05hello")
        .unwrap();
    let mut got = [0; 63];
    client.read_exact(&mut got).unwrap();
    client
        .write_all(b"\x81\x85\x37\xfa\x21\x3d\x7f\x9f\x4d\x51\x58")
        .unwrap();
    let mut frame = [0; 11];
    server.read_exact(&mut frame).unwrap();
    let shown = view(&mut wire, "show", &json!({"exchange": 1}));
    assert!(
        shown.contains("WebSocket, 1 messages sent, 1 received"),
        "{shown}"
    );
    assert!(
        shown.contains("text 5 B: hello") && shown.contains("text 5 B: Hello"),
        "{shown}"
    );
    let cut = rules(&mut wire, &json!([{"do": "reset", "exchange": 1}]));
    assert!(cut.contains("reset by rule 1"), "{cut}");
    assert_eq!(rest(&client), (Vec::new(), true));
    assert_eq!(rest(&server), (Vec::new(), true));

    // A server's close says why.
    let mut client = connect(port);
    client.write_all(upgrade.as_bytes()).unwrap();
    let mut server = connections.recv().unwrap();
    message(&mut BufReader::new(server.try_clone().unwrap())).unwrap();
    server
        .write_all(
            b"HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\n\r\n\x88\x05\x0f\xa0bye",
        )
        .unwrap();
    drop(server);
    rest(&client);
    drop(client);
    let mut ended = String::new();
    while !ended.contains("#2") {
        ended = wait(&mut wire, 1);
    }
    assert!(
        ended.contains("closed by the server: 4000 \"bye\""),
        "{ended}"
    );
}

#[test]
fn a_reset_by_one_side_reaches_the_other_as_a_reset() {
    fn reset(stream: TcpStream) {
        let zero = Some(Duration::ZERO);
        rustix::net::sockopt::set_socket_linger(&stream, zero).unwrap();
        drop(stream);
    }
    let (mut wire, port, connections) = relayed("http");
    let client = connect(port);
    (&client).write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
    let mut server = connections.recv().unwrap();
    message(&mut BufReader::new(server.try_clone().unwrap())).unwrap();
    server
        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\npart")
        .unwrap();
    std::thread::sleep(Duration::from_millis(50));
    reset(server);
    let (got, was_reset) = rest(&client);
    assert!(got.ends_with(b"part") && was_reset);
    let line = wait(&mut wire, 1);
    assert!(
        line.contains("the server reset the connection after 4 B"),
        "{line}"
    );

    let client = connect(port);
    (&client).write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
    let server = connections.recv().unwrap();
    message(&mut BufReader::new(server.try_clone().unwrap())).unwrap();
    reset(client);
    assert_eq!(rest(&server), (Vec::new(), true));
}

#[test]
fn a_relay_stands_only_where_the_policy_lets_it() {
    let mut wire = open(&json!({"to": ["a.example", "b.example:81"]}));
    for (to, refused) in [
        ("http://a.example:8080", false),
        ("tcp://B.example:81", false),
        ("http://b.example", true),
        ("https://a.example.evil.example", true),
        ("http://a.example@evil.example", true),
    ] {
        let reply = run(&mut wire, "relay", &json!({"to": to}));
        assert_eq!(reply.code == 64, refused, "{to}: {reply:?}");
    }
}
