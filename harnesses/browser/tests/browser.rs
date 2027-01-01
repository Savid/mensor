//! The harness against a real Chromium and a site served here, each request checked against the policy as the daemon
//! does.
//!
//! Needs `CHROMIUM_BIN` set to a Chromium or Chrome binary:
//! `CHROMIUM_BIN=$(which chromium) cargo test -p browser-harness --test browser`.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::{Duration, Instant};

use browser_harness::Browser;
use harness_kit::daemon::{Rules, parse};
use harness_kit::{Harness, Reason, Reply};
use serde_json::{Value, json};
use tempfile::TempDir;

fn needs_chromium() {
    assert!(
        std::env::var_os("CHROMIUM_BIN").is_some(),
        "these tests need CHROMIUM_BIN set to a Chromium or Chrome binary"
    );
}

/// A directory for one test, removed when it ends: in /tmp, not TMPDIR, so that a socket's path in it fits.
fn test_dir() -> TempDir {
    tempfile::tempdir_in("/tmp").unwrap()
}

/// Serves on `listener` until the test ends, each connection answered by `answer` from its first request line's
/// path.
fn serve_on(listener: TcpListener, answer: impl Fn(&str, &str) -> String + Send + Sync + 'static) {
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let answer = Arc::clone(&answer);
            std::thread::spawn(move || {
                let mut request = vec![0u8; 8192];
                let read = stream.read(&mut request).unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]).to_string();
                let first = request.lines().next().unwrap_or("(connected)").to_owned();
                let path = first.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let _ = stream.write_all(answer(&first, &path).as_bytes());
            });
        }
    });
}

/// Serves the test site on 127.0.0.1, and gives its port. `localhost` on the same port is another site.
fn serve() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    serve_on(listener, move |_, path| {
        let (status, extra, body) = route(path, port);
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n{extra}Content-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        )
    });
    port
}

#[allow(clippy::too_many_lines)]
fn route(path: &str, port: u16) -> (&'static str, String, String) {
    let page = |title: &str, body: &str| {
        format!(
            "<!doctype html><html><head><title>{title}</title></head><body>{body}</body></html>"
        )
    };
    let ok = |body: String| ("200 OK", String::new(), body);
    if let Some(query) = path.strip_prefix("/result?q=") {
        let fruit: String = query.chars().filter(char::is_ascii_alphanumeric).collect();
        return ok(page(
            "Result",
            &format!("<h1>You searched for {fruit}</h1>"),
        ));
    }
    // What was sent comes back as the page's text, its title and its picture: where a long text is cut, and in parts, too.
    if let Some(query) = path.strip_prefix("/echo?") {
        let echo = format!(
            "<h1>In</h1><p>{query}</p><p></p><p></p><p></p><input type=\"password\" aria-label=\"Again\"><script>\
             const said = new URLSearchParams(location.search).get('pass'), at = document.querySelectorAll('p'); \
             at[1].textContent = 'long '.repeat(58) + said; at[2].append(said.slice(0, 5), document.createElement('b')); \
             at[2].lastChild.textContent = said.slice(5); at[3].textContent = btoa('me:' + said); \
             document.title = 'long '.repeat(38) + said</script>"
        );
        return ok(page("Echo", &echo));
    }
    // What was sent is only in an input that assistive tools are not told of: the page's, or a web component's.
    if let Some(query) = path.strip_prefix("/holds?") {
        let holds = format!(
            "<h1>Held</h1><div aria-hidden=\"true\"><input id=\"own\"><x-note></x-note></div><script>\
             const said = new URLSearchParams('{query}'), note = document.querySelector('x-note'); \
             note.attachShadow({{mode: 'open'}}).innerHTML = '<textarea></textarea>'; \
             own.value = said.get('own'); note.shadowRoot.firstChild.value = said.get('note')</script>"
        );
        return ok(page("Holds", &holds));
    }
    // What was sent is in every field that can be edited but the first, one of them in a frame of another site.
    if let Some(query) = path.strip_prefix("/settings?") {
        let settings = format!(
            "<input aria-label=\"Name\"><input aria-label=\"Key\"><input type=\"password\" aria-label=\"Token\">\
             <input type=\"number\" aria-label=\"Pin\">\
             <span role=\"button\" aria-label=\"Box\" style=\"display: inline-block\"><input type=\"number\"></span>\
             <textarea aria-label=\"Note\"></textarea><div contenteditable role=\"textbox\" aria-label=\"Page\"></div>\
             <x-open></x-open><x-closed></x-closed><iframe src=\"http://localhost:{port}/setting?{query}\"></iframe><script>\
             const said = new URLSearchParams(location.search).get('pass'); \
             for (const mode of ['open', 'closed']) {{ \
             const root = document.querySelector('x-' + mode).attachShadow({{mode}}); \
             root.innerHTML = `<input aria-label=\"Part ${{mode}}\">`; root.firstChild.value = said }} \
             for (const at of [...document.querySelectorAll('input, textarea')].slice(1)) at.value = said; \
             document.querySelector('div').textContent = said; addEventListener('wheel', () => {{}})</script>"
        );
        return ok(page("Settings", &settings));
    }
    // What was sent is in a frame that assistive tools are not told of. Another frame answers nothing.
    if let Some(query) = path.strip_prefix("/around?") {
        let around = format!(
            "<input aria-label=\"Code\"><iframe aria-hidden=\"true\" src=\"/setting?{query}\"></iframe>\
             <x-plain tabindex=\"0\" role=\"button\" aria-label=\"Plain\">Plain</x-plain>\
             <iframe id=\"stuck\" src=\"http://localhost:{port}/spins\"></iframe>\
             <button onclick=\"stuck.focus()\">Into it</button>\
             <div contenteditable>Sheet <x-kept></x-kept></div><script>\
             const root = document.querySelector('x-kept').attachShadow({{mode: 'closed'}}); \
             root.innerHTML = '<input aria-label=\"Kept\">'; \
             root.firstChild.value = new URLSearchParams(location.search).get('pass')</script>"
        );
        return ok(page("Around", &around));
    }
    if path.starts_with("/setting?") {
        return ok(page(
            "Setting",
            "<input aria-label=\"Framed\"><script>document.querySelector('input').value = \
             new URLSearchParams(location.search).get('pass')</script>",
        ));
    }
    // A login page. What it does on its own, by its address: once it is filled in, as that is sent, or as one of its
    // buttons is clicked. Any field of it says that it was typed in.
    if let ("/login", does) = path.split_once('?').unwrap_or((path, "")) {
        let (input, change, submit) = match does {
            "keeps" => ("", "", "return false"),
            "swaps" => (
                "",
                "",
                "const next = pass.cloneNode(); next.value = pass.value; pass.replaceWith(next); return false",
            ),
            "resends" => ("", "form.action = 'http://localhost/echo'", ""),
            "moves" => ("", "form.user.focus()", ""),
            "alerts" => ("", "", "alert('Wrong password'); return false"),
            "asks" => ("alert('Caps lock?')", "", "return false"),
            _ => ("", "", ""),
        };
        let buttons = [
            (
                "Show",
                "document.querySelector('[name=pass]').type = 'text'",
            ),
            ("Send", "document.forms[0].action = 'http://localhost/echo'"),
            ("Swap", "pass.replaceWith(pass.cloneNode())"),
            (
                "Move",
                "document.body.prepend(document.createElement('h1'), 'Moved')",
            ),
            ("Push", "history.pushState(1, '', '/other')"),
            ("Turn", "pass.onfocus = () => { pass.type = 'text' }"),
            ("Leave", "location = '/login'"),
        ];
        let buttons = buttons.map(|(name, does)| {
            format!("<button type=\"button\" onclick=\"{does}\">{name}</button>")
        });
        let form = format!(
            "<style>:focus {{ padding: 9px }}</style><form action=\"/echo\" onsubmit=\"{submit}\"><label>Name <input name=\"user\"></label>\
             <label>Pass <input id=\"pass\" name=\"pass\" type=\"password\" oninput=\"{input}\" onchange=\"{change}\"></label>\
             <button>Go</button></form>{}<p></p><script>addEventListener('input', () => {{ \
             document.querySelector('p').textContent = 'Typed' }}, true)</script>",
            buttons.concat()
        );
        return ok(page("Login", &form));
    }
    match path {
        "/sandboxed" => (
            "200 OK",
            "Content-Security-Policy: sandbox allow-scripts allow-forms\r\n".to_owned(),
            "<input type=\"password\" aria-label=\"Pass\">".to_owned(),
        ),
        // Password fields, each wrong in one way.
        "/logins" => ok(page(
            "Logins",
            &format!(
                "<style>div {{ position: relative; height: 40px }} b {{ position: absolute; inset: 0; pointer-events: none; \
                 background: white }}</style>\
                 <div><input type=\"password\" aria-label=\"Covered\"><b>Coupon</b></div>\
                 <div style=\"opacity: 0.1\"><input type=\"password\" aria-label=\"Faint\"></div>\
                 <div><input aria-label=\"Plain\"></div>\
                 <form action=\"/login\"><input type=\"hidden\" name=\"action\"><input type=\"password\" aria-label=\"Away\">\
                 <button formaction=\"http://localhost:{port}/echo\">Go</button></form>\
                 <form action=\"http://localhost:{port}/echo\"><x-pass></x-pass></form>\
                 <script>document.querySelector('x-pass').attachShadow({{mode: 'open'}}).innerHTML = \
                 '<input type=password aria-label=Part>'</script>\
                 <iframe src=\"http://localhost:{port}/login\"></iframe><iframe src=\"/login\"></iframe>"
            ),
        )),
        "/" => ok(page(
            "Search test",
            &format!(
                "<h1>Find a fruit</h1>\
                 <form action=\"/result\" method=\"get\">\
                 <label for=\"q\">Fruit</label> <input id=\"q\" name=\"q\" type=\"text\">\
                 <button type=\"submit\">Search</button></form>\
                 <a href=\"http://localhost:{port}/elsewhere\">Elsewhere</a> \
                 <a href=\"/go\">Redirect</a> <a href=\"/elsewhere\" target=\"_blank\">New tab</a>"
            ),
        )),
        "/go" => (
            "302 Found",
            format!("Location: http://localhost:{port}/elsewhere\r\n"),
            String::new(),
        ),
        "/bounce" => ok(page(
            "Bounce",
            "<script>location.replace('/elsewhere')</script>",
        )),
        "/covered" => ok(page(
            "Covered",
            "<button onclick=\"document.title = 'Bought'\">Buy</button>\
             <p>Total: <b>42</b> items</p><p>Pay $<i>42</i>.00</p><p>Was $<span title=old>50</span>.00</p><div>one</div><div>two</div>\
             <div id=\"over\" style=\"position: fixed; inset: 0\">Cookies?</div>",
        )),
        "/elsewhere" => ok(page("Elsewhere", "<h1>Elsewhere</h1>")),
        "/download" => ok(page(
            "Download",
            "<a href=\"/small.bin\" download>Small</a><a href=\"/big.bin\" download>Big</a>",
        )),
        "/small.bin" | "/big.bin" => (
            "200 OK",
            "Content-Disposition: attachment\r\n".to_owned(),
            "x".repeat(if path == "/big.bin" {
                8 * 1024 * 1024
            } else {
                512 * 1024
            }),
        ),
        "/later" => ok(page(
            "Later",
            &format!(
                "<h1>Later</h1><button>Old</button><input aria-label=\"Old box\">\
                 <script>setTimeout(() => {{ location = 'http://localhost:{port}/'; }}, 700)</script>"
            ),
        )),
        "/anchors" => ok(page(
            "Anchors",
            &format!(
                "<h1>Top</h1><a href=\"#below\">Down</a>{}<h2 id=\"below\">Below</h2>",
                "<p>filler</p>".repeat(200)
            ),
        )),
        "/long" => ok(page(
            &"T".repeat(5000),
            &format!(
                "<h1>Long</h1><a href=\"/\">{words}past the link's cut</a><p>{words}past the text's cut</p>{}\
                 <p>End marker</p>\
                 <script>history.replaceState(null, '', '/long?' + 'a'.repeat(100000));</script>",
                "<p>Line</p>".repeat(3000),
                words = "word ".repeat(100),
            ),
        )),
        "/fields" => ok(page(
            "Fields",
            "<select aria-label=\"Fruit\" onchange=\"document.title = value\"><option>Apple</option>\
             <option>Pear</option></select><input aria-label=\"Day\" type=\"date\">",
        )),
        // Controls as many a web app makes them: of plain elements, known by their pointer.
        "/app" => ok(page(
            "App",
            "<span id=\"chips\"><b>Fig</b> <b>Plum</b></span>\
             <input aria-label=\"Tags\" onkeydown=\"if (event.key == 'Backspace' && !value) \
             document.getElementById('chips').lastElementChild.remove()\">\
             <div style=\"cursor: pointer\" onclick=\"document.title = 'Chosen'\"><i>Choice</i></div>\
             <div style=\"cursor: pointer; visibility: hidden\">Unseen</div>",
        )),
        "/frame" => ok(page(
            "Framed",
            &format!("<h1>Framed</h1><iframe src=\"http://localhost:{port}/elsewhere\"></iframe>"),
        )),
        // Two frames, one of the page's own site and one of another, whose nodes have the same numbers as the page's.
        "/checkout" => ok(page(
            "Checkout",
            &format!(
                "<h1>Checkout</h1><button>Pay</button><div style=\"height: 1500px\"></div>\
                 <iframe title=\"Address\" src=\"/card\" width=\"300\" height=\"150\"></iframe>\
                 <iframe title=\"Card\" src=\"http://localhost:{port}/nest\" width=\"600\" height=\"400\" \
                 style=\"border: 9px solid; padding: 30px; transform: scale(0.5)\"></iframe>\
                 <iframe title=\"Hidden\" src=\"/card\" style=\"display: none\"></iframe>"
            ),
        )),
        // The frame of the card is the page's own site again, in a frame of another.
        "/nest" => ok(page(
            "Nest",
            &format!(
                "<p>Secured by Nest</p><div style=\"height: 900px\"></div>\
                 <iframe title=\"Inner\" src=\"http://127.0.0.1:{port}/card\"></iframe>"
            ),
        )),
        // It has no doctype, as many an old widget.
        "/card" => ok(
            "<title>Card</title><div style=\"height: 700px\"></div><input aria-label=\"Number\">\
             <button onclick=\"n = (window.n || 0) + 1; \
             this.textContent = 'Paid $' + document.querySelector('input').value + '.00, ' + n\">Pay</button>\
             <button onclick=\"if (confirm('Leave?')) location = '/elsewhere'\">Leave</button>\
             <div style=\"position: relative\"><button>Under</button>\
             <i style=\"position: absolute; inset: 0\" onclick=\"this.textContent = 'Took it'\">Lid</i></div>"
                .to_owned(),
        ),
        // A page, and a frame of another site, that give the names a script relies on a meaning of their own.
        "/renames" => ok(page(
            "Renames",
            &format!(
                "<script>class Node {{}} class Event {{ constructor() {{ throw 'no'; }} }}</script>\
                 <select aria-label=\"Size\" onchange=\"document.title = value\"><option>S</option><option>L</option></select>\
                 <div style=\"position: relative; width: 200px\"><button>Buy</button>\
                 <i style=\"position: absolute; inset: 0\">Ad</i></div>\
                 <iframe style=\"display: block; border: 0; width: 300px; height: 150px\" \
                 src=\"http://localhost:{port}/shrinks\"></iframe>\
                 <button style=\"display: block; width: 300px; height: 300px\" \
                 onclick=\"document.title = 'Paid'\">Pay</button>"
            ),
        )),
        "/shrinks" => ok(page(
            "Shrinks",
            "<script>class Node {} Object.defineProperty(window, 'innerHeight', {value: 30})</script>\
             <button style=\"width: 200px; height: 90px\" onclick=\"this.textContent = 'Closed'\">Close</button>",
        )),
        // Controls that are not what they were once the pointer or the focus comes.
        "/shifts" => ok(page(
            "Shifts",
            "<div style=\"position: relative; width: 200px\">\
             <button onmouseenter=\"document.getElementById('late').hidden = false\">Save</button>\
             <b id=\"late\" hidden style=\"position: absolute; inset: 0\">Delete all</b></div>\
             <div style=\"position: relative; width: 200px\"><button>Remove</button>\
             <i style=\"position: absolute; inset: 0\" onclick=\"confirm('Remove it?')\"></i></div>\
             <input aria-label=\"Search\" onfocus=\"document.querySelector('textarea').focus()\">\
             <textarea aria-label=\"Notes\">long notes</textarea>\
             <input aria-label=\"Code\" oninput=\"value = value[0]; document.getElementById('drop').focus()\">\
             <button id=\"drop\" onclick=\"document.title = 'Dropped'\">Drop</button>\
             <button disabled>Off</button><a href=\"/\">Away</a>",
        )),
        // An app that moves within its page and then asks for what to show there.
        "/routes" => ok(page(
            "Routes",
            "<a href=\"/a\" onclick=\"event.preventDefault(); history.pushState(1, '', '/a'); \
             fetch('/slow').then(() => { document.querySelector('h1').textContent = 'View A'; })\">Go</a><h1>Home</h1>\
             <button onclick=\"fetch('/never')\">Poll</button>\
             <button onclick=\"fetch('/never'); location = '/slow'\">Leave</button>\
             <button onclick=\"setTimeout(() => { document.querySelector('h1').textContent = 'Placed'; }, 700); \
             setTimeout(() => confirm('Sure?'), 1800)\">Order</button>",
        )),
        "/slow" => {
            std::thread::sleep(Duration::from_millis(700));
            ok(page("Slow", "<h1>Slow</h1>"))
        }
        "/never" => {
            std::thread::sleep(Duration::from_mins(1));
            ok(String::new())
        }
        "/hangs" => ok(page(
            "Hangs",
            &format!("<button>Go</button><iframe src=\"http://localhost:{port}/spins\"></iframe>"),
        )),
        "/spins" => ok(page("Spins", "<script>setTimeout(() => { for (;;); }, 200)</script>")),
        "/stuck" => ok(page("Stuck", "<h1>Readable</h1><img src=\"/never\">")),
        // As the pointer comes, something above the link puts an advert where that was.
        "/lazy" => ok(page(
            "Lazy",
            "<style>* { overflow-anchor: none; margin: 0 } div, a { display: block; height: 40px }</style>\
             <div style=\"height: 3000px\"></div><div id=\"late\" style=\"height: 0\"></div>\
             <a href=\"#ad\">Ad</a><a href=\"#guide\" \
             onmouseenter=\"document.getElementById('late').style.height = '40px'\">Guide</a><div style=\"height: 3000px\"></div>",
        )),
        "/upload" => ok(page(
            "Upload",
            "<input type=\"file\" aria-label=\"Photo\" onchange=\"document.title = files[0].name\">\
             <input type=\"file\" multiple hidden onchange=\"document.title = \
             [...files].map(file => file.name + ' ' + file.size)\">\
             <button onclick=\"document.querySelector('[hidden]').click()\">Attach</button>",
        )),
        // More than one reply shows, and what a button on it opens comes at its end.
        "/shop" => ok(page(
            "Shop",
            &format!(
                "<button onclick=\"document.body.insertAdjacentHTML('beforeend', \
                 '<div role=dialog aria-label=Confirm><button>Yes, delete</button></div>')\">Delete</button>\
                 <button>Idle</button><ul>{}</ul><p>The very end</p>",
                (0..900)
                    .map(|n| format!("<li><a href=\"/item/{n}\">Item {n}</a></li>"))
                    .collect::<Vec<_>>()
                    .concat()
            ),
        )),
        "/confirm" => ok(page(
            "Confirm",
            "<h1 id=\"h\">Not yet</h1><button onclick=\"document.getElementById('h').textContent = \
             confirm('Delete it?') ? 'Deleted' : 'Kept'\">Delete</button>\
             <button onclick=\"setTimeout(() => document.body.insertAdjacentHTML('beforeend', \
             '<p>Arrived late</p>'), 600)\">Later</button>",
        )),
        _ => (
            "404 Not Found",
            String::new(),
            page("Missing", "<h1>Missing</h1>"),
        ),
    }
}

/// A browser harness and the rules its daemon would check requests with.
struct Harnessed {
    browser: Option<Browser>,
    rules: Rules,
    _dir: TempDir,
}

impl Harnessed {
    fn new(policy: Value) -> Harnessed {
        let dir = test_dir();
        let rules = Rules::new::<Browser>(policy).unwrap();
        let browser = Browser::open(dir.path(), &rules.policy_args).unwrap();
        Harnessed {
            browser: Some(browser),
            rules,
            _dir: dir,
        }
    }

    fn call(&mut self, cmd: &str, input: Value) -> Reply {
        let shown = input.to_string();
        let Value::Object(mut request) = input else {
            panic!("a request is an object: {shown}");
        };
        request.insert("cmd".to_owned(), json!(cmd));
        let line = Value::Object(request).to_string();
        let started = Instant::now();
        let reply = match parse(line.as_bytes(), &self.rules) {
            Ok((name, args)) => self.browser.as_mut().unwrap().handle(&name, &args),
            Err(why) => Reply::refused(why),
        };
        eprintln!("{cmd} {shown}: {:?} {:?}", started.elapsed(), reply.stopped);
        reply
    }

    /// The view of a reply that stopped for `reason`.
    fn expect(&mut self, reason: Reason, cmd: &str, input: Value) -> Reply {
        let shown = input.to_string();
        let reply = self.call(cmd, input);
        assert_eq!(
            reply.reason(),
            reason,
            "{cmd} {shown}: {:?}\n{}",
            reply.stopped,
            reply.view
        );
        reply
    }

    fn ok(&mut self, cmd: &str, input: Value) -> String {
        self.expect(Reason::Done, cmd, input).view
    }
}

/// The ref on the line of the snapshot that holds `text`.
fn ref_of(snapshot: &str, text: &str) -> String {
    let line = snapshot
        .lines()
        .find(|line| line.contains(text))
        .unwrap_or_else(|| panic!("no line holds {text}:\n{snapshot}"));
    let start = line.find("[r").or_else(|| line.find("[f"));
    let start = start.expect("the line has a ref") + 1;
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

fn gone_soon(needle: &str) -> bool {
    let until = Instant::now() + Duration::from_secs(3);
    while running(needle) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
    !running(needle)
}

/// A site, and a browser with `policy`.
fn start(policy: Value) -> (Harnessed, u16) {
    let port = serve();
    (Harnessed::new(policy), port)
}

#[test]
fn a_page_is_read_filled_in_and_shown() {
    needs_chromium();
    let (mut h, port) = start(json!({}));
    let site = format!("http://127.0.0.1:{port}");

    let opened = h.expect(Reason::Done, "open", json!({"url": format!("{site}/")}));
    let page = &opened.view;
    assert!(page.contains("heading \"Find a fruit\" level=1"), "{page}");
    assert!(page.starts_with("tab t1: \"Search test\"\n"), "{page}");
    assert_eq!(opened.facts["status"], 200);
    assert_eq!(opened.facts["title"]["source"], "seen");
    assert_eq!(opened.facts["title"]["value"], "Search test");
    let field = ref_of(page, "textbox \"Fruit\"");
    let search = ref_of(page, "button \"Search\"");

    let typed = h.ok("type", json!({"ref": field, "text": "pear"}));
    assert!(typed.contains("value=\"pear\""), "{typed}");
    let result = h.ok("click", json!({"ref": search}));
    assert!(
        result.contains("heading \"You searched for pear\""),
        "{result}"
    );
    assert!(result.contains("/result?q=pear"), "{result}");
    let stale = h.expect(Reason::Refused, "click", json!({"ref": search}));
    assert!(
        stale.stopped.detail.contains("not on this page"),
        "{:?}",
        stale.stopped
    );

    assert!(h.ok("back", json!({})).contains("Find a fruit"));
    assert!(h.ok("forward", json!({})).contains("You searched for pear"));
    let page = h.ok("back", json!({}));

    // A link that opens a tab stops the click: the caller decides which tab to read.
    let new_tab = h.expect(
        Reason::Changed,
        "click",
        json!({"ref": ref_of(&page, "link \"New tab\"")}),
    );
    assert_eq!(new_tab.facts["opened"], json!(["t2"]));
    let opened = Instant::now();
    assert!(
        h.ok("tab", json!({"id": "t2"}))
            .contains("heading \"Elsewhere\"")
    );
    assert!(opened.elapsed() < Duration::from_secs(5));
    h.ok("tab", json!({"id": "t1"}));

    let shot = h.expect(Reason::Done, "screenshot", json!({}));
    assert!(
        shot.view.contains("screenshot of the view"),
        "{}",
        shot.view
    );
    assert_eq!(shot.media.len(), 1);
    assert_eq!(shot.media[0].media_type, "image/png");
    assert_eq!(shot.media[0].width, 1280);
    assert!(
        (600..=800).contains(&shot.media[0].height),
        "{}",
        shot.media[0].height
    );
    assert!(shot.media[0].problem().is_none());
    let element = h.expect(Reason::Done, "screenshot", json!({"ref": search}));
    let (w, hgt) = (element.media[0].width, element.media[0].height);
    assert!(w < 200 && hgt < 100, "{w}×{hgt}");
    let full = h.expect(Reason::Done, "screenshot", json!({"full": true}));
    assert!(full.media[0].width.max(full.media[0].height) <= 1568);

    // A page that sends the tab on as it loads is waited for where it leads.
    let bounced = Instant::now();
    assert!(
        h.ok("open", json!({"url": format!("{site}/bounce")}))
            .contains("heading \"Elsewhere\"")
    );
    assert!(bounced.elapsed() < Duration::from_secs(5));

    // Nothing is held back: another host by a redirect, in a frame, and any scheme.
    assert!(
        h.ok("open", json!({"url": format!("{site}/go")}))
            .contains("heading \"Elsewhere\"")
    );
    h.ok("open", json!({"url": format!("{site}/frame")}));
    // Drawn whole, a page as wide as this takes the browser down with it.
    let wide = "data:text/html,<p tabindex=0 style='width: 2000000px; height: 2000px'>Wide";
    let page = h.ok("open", json!({"url": wide}));
    h.ok("screenshot", json!({"full": true}));
    h.ok("screenshot", json!({"ref": ref_of(&page, "]: Wide")}));
}

#[test]
fn tabs_keys_and_waiting_and_the_browser_goes_with_its_harness() {
    needs_chromium();
    let profile = test_dir();
    let needle = profile.path().display().to_string();
    let (mut h, port) = start(json!({"profile": needle}));
    let site = format!("http://127.0.0.1:{port}");
    h.ok("open", json!({"url": format!("{site}/")}));

    let blank = h.ok("open", json!({"url": "about:blank", "new_tab": true}));
    assert!(blank.starts_with("tab t2:"), "{blank}");
    let tabs = h.expect(Reason::Done, "tabs", json!({}));
    assert!(
        tabs.view.contains("t1: \"Search test\"")
            && tabs.view.contains("t2 (current): \"about:blank\""),
        "{}",
        tabs.view
    );
    assert_eq!(tabs.facts["tabs"][1]["current"], true);
    let closed = h.ok("close", json!({}));
    assert!(
        closed.contains("closed t2") && !closed.contains("t2:"),
        "{closed}"
    );
    h.ok("tab", json!({"id": "t1"}));
    h.ok("key", json!({"key": "Tab"}));
    let waited = h.ok("wait", json!({"text": "Find a fruit", "timeout_ms": 2000}));
    assert!(waited.contains("Find a fruit"));
    let not_seen = h.expect(
        Reason::Bound,
        "wait",
        json!({"text": "Never on the page", "timeout_ms": 300}),
    );
    assert_eq!(
        not_seen.stopped.detail,
        "the wait ended before the condition was met"
    );
    assert!(
        not_seen
            .trace
            .iter()
            .any(|event| event.event == "wait" && event.ms >= 250)
    );

    // The browser goes with the harness.
    assert!(running(&needle));
    h.browser.as_mut().unwrap().stop();
    assert!(gone_soon(&needle), "the browser outlived its stop");
    h.ok("tabs", json!({}));
    h.ok("open", json!({"url": "about:blank"}));
    assert!(running(&needle));
    h.browser = None;
    assert!(gone_soon(&needle), "the browser outlived its harness");
}

#[test]
fn eval_runs_is_stopped_past_its_time_and_a_dead_browser_starts_again() {
    needs_chromium();
    let profile = test_dir();
    let needle = profile.path().display().to_string();
    let mut h = Harnessed::new(json!({"profile": needle}));
    // What one declares is not in the way of the next.
    for _ in 0..2 {
        let summed = h.ok("eval", json!({"js": "const a = 1; a + 2 // three"}));
        assert_eq!(summed.lines().last(), Some("3"));
    }
    assert!(
        h.ok("eval", json!({"js": "Promise.resolve({a: [1]})"}))
            .ends_with("{\"a\":[1]}\n")
    );
    let thrown = h.expect(
        Reason::Error,
        "eval",
        json!({"js": "throw new Error('boom')"}),
    );
    let detail = &thrown.stopped.detail;
    assert!(detail.contains("Error: boom"), "{detail}");
    // A script that never ends is stopped at its bound, and the tab answers at once after.
    h.expect(
        Reason::Bound,
        "eval",
        json!({"js": "while (true) {}", "timeout_ms": 1000}),
    );
    let began = Instant::now();
    assert_eq!(h.ok("eval", json!({"js": "4"})).lines().last(), Some("4"));
    assert!(
        began.elapsed() < Duration::from_secs(3),
        "{:?}",
        began.elapsed()
    );

    // Kill it from outside: the next call starts a new one.
    let status = std::process::Command::new("pkill")
        .args(["-KILL", "-f", &needle])
        .status()
        .unwrap();
    assert!(status.success());
    assert!(gone_soon(&needle));
    let first = h.call("eval", json!({"js": "1"}));
    let again = if first.reason() == Reason::Done {
        first
    } else {
        assert!(
            first.stopped.detail.contains("starts again"),
            "{:?}",
            first.stopped
        );
        h.call("eval", json!({"js": "2"}))
    };
    assert_eq!(again.reason(), Reason::Done, "{:?}", again.stopped);
    assert!(
        again.trace.iter().any(|e| e.event == "started"),
        "{:?}",
        again.trace
    );
}

#[test]
fn refs_of_a_page_that_went_away_act_on_nothing() {
    needs_chromium();
    let (mut h, port) = start(json!({}));
    let page = h.ok(
        "open",
        json!({"url": format!("http://127.0.0.1:{port}/later")}),
    );
    let old = ref_of(&page, "button \"Old\"");
    let box_ref = ref_of(&page, "Old box");
    // The page sends itself to another site, in a new renderer.
    std::thread::sleep(Duration::from_millis(1800));
    for stale in [old, box_ref] {
        let refused = h.expect(Reason::Refused, "click", json!({"ref": stale}));
        assert!(
            refused.stopped.detail.contains("not on this page"),
            "{:?}",
            refused.stopped
        );
    }
    assert!(h.ok("snapshot", json!({})).contains("Find a fruit"));
}

#[test]
fn moving_within_a_page_is_quick_and_wait_reads_all_of_it() {
    needs_chromium();
    let (mut h, port) = start(json!({}));
    let site = format!("http://127.0.0.1:{port}");
    let page = h.ok("open", json!({"url": format!("{site}/anchors")}));
    let started = Instant::now();
    let moved = h.ok("click", json!({"ref": ref_of(&page, "link \"Down\"")}));
    assert!(!moved.contains("still loading"), "{moved}");
    h.ok("back", json!({}));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    let scrolled = h.expect(Reason::Done, "scroll", json!({"px": 500}));
    assert!(
        scrolled.facts["scroll"]["y"].as_f64().unwrap() > 0.0,
        "{:?}",
        scrolled.facts
    );

    // The end of a long page is past what a snapshot shows, not past wait.
    let long = h.expect(Reason::Done, "open", json!({"url": format!("{site}/long")}));
    assert!(!long.view.contains("End marker"), "the page was not cut");
    assert!(long.facts["shown"].as_u64() < long.facts["lines"].as_u64());
    h.ok("wait", json!({"text": "End marker"}));
    // Nor is what a long name or a long text would be cut to.
    assert!(
        long.view.contains("past the text's cut"),
        "a text was not shown whole"
    );
    for text in ["past the link's cut", "past the text's cut"] {
        let whole = "word ".to_owned() + text;
        h.ok("wait", json!({"text": whole}));
    }
    h.expect(
        Reason::Bound,
        "wait",
        json!({"gone": "End marker", "timeout_ms": 300}),
    );
    // The URL is not searched.
    h.expect(
        Reason::Bound,
        "wait",
        json!({"text": "aaaaaaaaaa", "timeout_ms": 300}),
    );

    // What the page chooses for its title and URL is cut short.
    let header: Vec<&str> = long.view.lines().take(2).collect();
    assert!(
        header.iter().all(|line| line.chars().count() < 260),
        "{header:?}"
    );
    assert!(h.ok("tabs", json!({})).len() < 1000);
}

#[test]
fn shift_types_a_capital() {
    needs_chromium();
    let (mut h, port) = start(json!({}));
    let page = h.ok("open", json!({"url": format!("http://127.0.0.1:{port}/")}));
    let field = ref_of(&page, "textbox \"Fruit\"");
    h.ok("type", json!({"ref": field, "text": "x"}));
    let typed = h.ok("key", json!({"key": "a", "modifiers": ["shift"]}));
    assert!(typed.contains("value=\"xA\""), "{typed}");
    let appended = h.ok("type", json!({"ref": field, "text": "y", "append": true}));
    assert!(appended.contains("value=\"xAy\""), "{appended}");
}

#[test]
fn a_select_is_chosen_from_and_a_date_is_written_whole() {
    needs_chromium();
    let (mut h, port) = start(json!({}));
    let site = format!("http://127.0.0.1:{port}");
    let page = h.ok("open", json!({"url": format!("{site}/fields")}));
    let fruit = ref_of(&page, "\"Fruit\"");
    let refused = h.expect(
        Reason::Refused,
        "type",
        json!({"ref": fruit, "text": "Pear"}),
    );
    assert!(refused.stopped.detail.contains("click one of its options"));
    let chosen = h.ok("click", json!({"ref": ref_of(&page, "option \"Pear\"")}));
    // The page heard of it.
    assert!(chosen.starts_with("tab t1: \"Pear\""), "{chosen}");

    let day = ref_of(&page, "\"Day\"");
    let value = |h: &mut Harnessed| {
        h.ok(
            "eval",
            json!({"js": "document.querySelector('input').value"}),
        )
    };
    h.ok("type", json!({"ref": day, "text": "2026-05-12"}));
    let refused = h.expect(
        Reason::Refused,
        "type",
        json!({"ref": day, "text": "12 May"}),
    );
    assert!(refused.stopped.detail.contains("write it as 2026-05-12"));
    assert!(value(&mut h).ends_with("\"2026-05-12\"\n"));
}

#[test]
fn a_click_says_what_took_it_and_wait_reads_a_line_as_a_person_does() {
    needs_chromium();
    let (mut h, port) = start(json!({}));
    let site = format!("http://127.0.0.1:{port}");
    let page = h.ok("open", json!({"url": format!("{site}/covered")}));
    let buy = json!({"ref": ref_of(&page, "\"Buy\"")});
    let clicked = h.expect(Reason::Done, "click", buy.clone());
    let detail = &clicked.stopped.detail;
    assert!(
        detail.contains("landed on <div id=\"over\"> \"Cookies?\""),
        "{detail}"
    );
    h.ok(
        "eval",
        json!({"js": "document.getElementById('over').remove()"}),
    );
    let clicked = h.expect(Reason::Done, "click", buy);
    assert_eq!(clicked.stopped.detail, "");
    assert!(clicked.view.contains("\"Bought\""), "{}", clicked.view);

    for text in ["Total: 42 items", "Pay $42.00", "Was $50.00", "one two"] {
        h.ok("wait", json!({"text": text}));
        h.expect(
            Reason::Bound,
            "wait",
            json!({"gone": text, "timeout_ms": 100}),
        );
    }
    // The role is the harness's word, not the page's.
    h.expect(
        Reason::Bound,
        "wait",
        json!({"text": "button", "timeout_ms": 300}),
    );
}

#[test]
fn plain_elements_that_act_as_controls_are_used_as_controls() {
    needs_chromium();
    let (mut h, port) = start(json!({}));
    let page = h.ok(
        "open",
        json!({"url": format!("http://127.0.0.1:{port}/app")}),
    );
    // An empty field that takes a Backspace as a wish to remove its last tag loses none.
    let tags = ref_of(&page, "textbox \"Tags\"");
    for text in ["kiwi", "", "lime"] {
        let typed = h.ok("type", json!({"ref": tags, "text": text}));
        assert!(typed.contains("- text: Fig Plum\n"), "{typed}");
        assert_eq!(typed.contains("value="), !text.is_empty(), "{typed}");
    }
    assert!(page.matches("clickable").count() == 1, "{page}");
    let chosen = h.ok("click", json!({"ref": ref_of(&page, "clickable")}));
    assert!(chosen.starts_with("tab t1: \"Chosen\""), "{chosen}");
}

#[test]
fn a_page_that_renames_what_a_script_relies_on_misleads_no_action() {
    needs_chromium();
    let (mut h, port) = start(json!({}));
    let page = h.ok(
        "open",
        json!({"url": format!("http://127.0.0.1:{port}/renames")}),
    );
    let chosen = h.ok("click", json!({"ref": ref_of(&page, "option \"L\"")}));
    assert!(chosen.starts_with("tab t1: \"L\""), "{chosen}");
    let missed = h.expect(
        Reason::Done,
        "click",
        json!({"ref": ref_of(&page, "button \"Buy\"")}),
    );
    let detail = &missed.stopped.detail;
    assert!(detail.contains("landed on <i> \"Ad\""), "{detail}");
    // The frame says it is smaller than it is, which would put the click on what is under it.
    let closed = h.ok("click", json!({"ref": ref_of(&page, "button \"Close\"")}));
    assert!(closed.contains("button \"Closed\""), "{closed}");
}

#[test]
fn an_action_says_done_only_of_what_it_was_asked() {
    needs_chromium();
    let (mut h, port) = start(json!({}));
    let page = h.ok(
        "open",
        json!({"url": format!("http://127.0.0.1:{port}/shifts")}),
    );
    let on = |name: &str| ref_of(&page, &format!("\"{name}\""));
    let saved = h.expect(Reason::Done, "click", json!({"ref": on("Save")}));
    let detail = &saved.stopped.detail;
    assert!(detail.contains("landed on <b id=\"late\">"), "{detail}");
    // Of a click that missed and one that opened a dialog, the dialog is what the caller must answer.
    let asked = h.expect(Reason::Changed, "click", json!({"ref": on("Remove")}));
    let detail = &asked.stopped.detail;
    assert!(
        detail.contains("\"Remove it?\"") && detail.contains("landed on <i>"),
        "{detail}"
    );
    h.ok("dialog", json!({}));

    let mut refused = |cmd: &str, input: Value| {
        let reply = h.expect(Reason::Refused, cmd, input);
        reply.stopped.detail
    };
    let moved = refused("type", json!({"ref": on("Search"), "text": "pear"}));
    assert!(moved.contains("moved the focus") && moved.contains("<textarea>"));
    assert!(refused("type", json!({"ref": on("Away"), "text": "x"})).contains("takes no text"));
    assert!(refused("click", json!({"ref": on("Off")})).contains("is disabled"));

    let code = json!({"ref": on("Code"), "text": "12", "submit": true});
    let typed = h.expect(Reason::Changed, "type", code);
    let detail = &typed.stopped.detail;
    assert!(detail.contains("Enter not pressed") && detail.contains("id=\"drop\""));
    let view = h.ok("snapshot", json!({}));
    assert!(view.starts_with("tab t1: \"Shifts\""), "{view}");
    assert!(view.contains("\"Notes\" value=\"long notes\""), "{view}");
    // A `type` that was refused leaves nothing selected for the next key to replace.
    let search = json!({"ref": on("Search"), "text": "pear"});
    h.expect(Reason::Refused, "type", search);
    let keyed = h.ok("key", json!({"key": "z"}));
    assert!(keyed.contains("long notes"), "{keyed}");
    let more = json!({"ref": on("Notes"), "text": " more", "append": true});
    let longer = h.ok("type", more);
    assert!(longer.contains("long notes more\""), "{longer}");
    let short = h.expect(
        Reason::Done,
        "type",
        json!({"ref": on("Code"), "text": "12"}),
    );
    assert!(short.stopped.detail.contains("now holds \"1\""));

    let lazy = h.ok(
        "open",
        json!({"url": format!("http://127.0.0.1:{port}/lazy")}),
    );
    let guide = json!({"ref": ref_of(&lazy, "\"Guide\"")});
    let followed = h.expect(Reason::Done, "click", guide);
    assert!(
        followed
            .view
            .contains(&format!("url: http://127.0.0.1:{port}/lazy#guide\n")),
        "{}",
        followed.view
    );
}

#[test]
fn an_action_shows_what_it_led_to_and_waits_for_nothing_endless() {
    needs_chromium();
    let (mut h, port) = start(json!({}));
    let site = format!("http://127.0.0.1:{port}");
    let page = h.ok("open", json!({"url": format!("{site}/routes")}));
    let went = json!({"ref": ref_of(&page, "link \"Go\"")});
    let gone = h.expect(Reason::Done, "click", went);
    assert_eq!(gone.stopped.detail, "");
    let gone = gone.view;
    assert!(
        gone.contains(&format!("url: {site}/a\n")) && gone.contains("\"View A\""),
        "{gone}"
    );

    let started = Instant::now();
    let poll = json!({"ref": ref_of(&page, "button \"Poll\"")});
    let polled = h.expect(Reason::Done, "click", poll);
    let detail = &polled.stopped.detail;
    assert!(detail.contains("still fetching"), "{detail}");
    assert!(started.elapsed() < Duration::from_secs(3));

    // What a `wait` saw on its way to a dialog is still to be told.
    let order = json!({"ref": ref_of(&page, "button \"Order\"")});
    h.ok("click", order);
    h.expect(
        Reason::Changed,
        "wait",
        json!({"text": "Never on the page"}),
    );
    let placed = h.ok("dialog", json!({}));
    assert!(!placed.contains("nothing on the page"), "{placed}");

    // A page that takes its time is waited for, and what the last one asked for is not.
    let leave = json!({"ref": ref_of(&page, "button \"Leave\"")});
    let left = h.expect(Reason::Done, "click", leave);
    assert!(left.view.contains("heading \"Slow\""), "{}", left.view);
    assert_eq!(left.stopped.detail, "");

    // An image that never comes holds up a page that can be read for a few seconds, not for all the time there is.
    let started = Instant::now();
    let stuck = h.expect(
        Reason::Bound,
        "open",
        json!({"url": format!("{site}/stuck")}),
    );
    assert!(stuck.view.contains("\"Readable\""), "{}", stuck.view);
    assert!(started.elapsed() < Duration::from_secs(10));

    // Nor does a frame of another site that hangs hold up the page around it.
    h.ok("open", json!({"url": format!("{site}/hangs")}));
    std::thread::sleep(Duration::from_millis(400));
    let started = Instant::now();
    let page = h.ok("snapshot", json!({}));
    assert!(page.contains("could not be read"), "{page}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_file_is_given_to_the_input_that_asks_for_it() {
    needs_chromium();
    let (mut h, port) = start(json!({}));
    let files = test_dir();
    let path = |name: &str| files.path().join(name).display().to_string();
    std::fs::write(path("one.txt"), "one").unwrap();
    std::fs::write(path("three.txt"), "three").unwrap();
    let page = h.ok(
        "open",
        json!({"url": format!("http://127.0.0.1:{port}/upload")}),
    );
    h.expect(
        Reason::Refused,
        "upload",
        json!({"paths": [path("one.txt")]}),
    );

    let photo = ref_of(&page, "\"Photo\"");
    let given = h.ok("upload", json!({"ref": photo, "paths": [path("one.txt")]}));
    assert!(given.starts_with("tab t1: \"one.txt\""), "{given}");

    // The button's own input is not on the page to be named.
    let attach = json!({"ref": ref_of(&page, "\"Attach\"")});
    let asked = h.expect(Reason::Changed, "click", attach.clone());
    assert!(asked.stopped.detail.contains("asks for a file"));
    h.expect(
        Reason::Refused,
        "upload",
        json!({"paths": [path("none.txt")]}),
    );
    // The page of another tab has not asked.
    let one = json!({"paths": [path("one.txt")]});
    h.ok("open", json!({"url": "about:blank", "new_tab": true}));
    h.expect(Reason::Refused, "upload", one);
    h.ok("tab", json!({"id": "t1"}));
    let both = [path("one.txt"), path("three.txt")];
    let given = h.ok("upload", json!({"paths": both.clone()}));
    assert!(
        given.starts_with("tab t1: \"one.txt 3,three.txt 5\""),
        "{given}"
    );

    // Nor has the page that took the place of the one that asked.
    h.expect(Reason::Changed, "click", attach);
    h.ok("open", json!({"url": "about:blank"}));
    h.expect(Reason::Refused, "upload", json!({"paths": both}));
}

#[test]
fn an_action_on_a_long_page_shows_what_it_changed_wherever_that_is() {
    needs_chromium();
    let (mut h, port) = start(json!({}));
    let page = h.ok(
        "open",
        json!({"url": format!("http://127.0.0.1:{port}/shop")}),
    );
    assert!(!page.contains("The very end"));
    let opened = h.ok("click", json!({"ref": ref_of(&page, "\"Delete\"")}));
    assert!(
        opened.contains("+ - dialog \"Confirm\"") && opened.contains("button \"Yes, delete\" [r")
    );
    assert!(opened.len() < 600, "{opened}");
    let idle = json!({"ref": ref_of(&page, "\"Idle\"")});
    let nothing = h.ok("wait", json!({"text": "Item 899"}));
    assert!(
        nothing.contains("nothing on the page is other than in the last reply")
            && nothing.contains("link \"Item 899\" [r")
    );

    let found = h.expect(Reason::Done, "find", json!({"text": "item 77"}));
    assert_eq!(found.facts["found"], 11);
    assert!(
        found.view.contains("link \"Item 779\" [r"),
        "{}",
        found.view
    );
    h.ok(
        "eval",
        json!({"js": "document.querySelector('p').textContent = 'New end'"}),
    );
    h.ok("find", json!({"text": "New end"}));
    let told = h.ok("click", idle);
    assert!(
        told.contains("+ - text: New end") && told.contains("- - text: The very end"),
        "{told}"
    );
    assert!(h.ok("snapshot", json!({})).contains("\"Item 1\""));
}

#[test]
fn a_frame_of_another_origin_on_the_same_site_is_acted_on() {
    needs_chromium();
    let (mut h, port) = start(json!({}));
    // Another port is another origin, whose nodes a script of the page's is not given, though its process is the same.
    let other = serve();
    let framed = format!(
        "document.body.innerHTML = '<iframe src=\"http://127.0.0.1:{other}/card\"></iframe>'"
    );
    h.ok(
        "open",
        json!({"url": format!("http://127.0.0.1:{port}/elsewhere")}),
    );
    h.ok("eval", json!({"js": framed}));
    let page = h.ok("wait", json!({"text": "Pay"}));
    let number = ref_of(&page, "textbox \"Number\"");
    h.ok("type", json!({"ref": number, "text": "44"}));
    let paid = h.ok("click", json!({"ref": ref_of(&page, "button \"Pay\"")}));
    assert!(paid.contains("Paid $44.00, 1"), "{paid}");
}

/// The lines under the frame titled `title`.
fn framed<'a>(view: &'a str, title: &str) -> &'a str {
    let start = view
        .find(&format!("Iframe \"{title}\""))
        .unwrap_or_else(|| panic!("no frame {title}:\n{view}"));
    let end = view[start + 1..].find("Iframe").map(|end| start + 1 + end);
    &view[start..end.unwrap_or(view.len())]
}

#[test]
fn what_a_frame_shows_is_read_and_acted_on_whatever_site_it_is_of() {
    needs_chromium();
    let (mut h, port) = start(json!({}));
    let site = format!("http://127.0.0.1:{port}");
    let page = h.ok("open", json!({"url": format!("{site}/checkout")}));
    assert!(framed(&page, "Card").contains("text: Secured by Nest"));
    assert!(!page.contains("Hidden"), "{page}");

    let outer = ref_of(&page, "button \"Pay\"");
    for (title, number) in [("Address", "42"), ("Inner", "43")] {
        // Each is scrolled out of its frame's view, and its frame out of the page's.
        h.ok("scroll", json!({"px": 5000, "up": true}));
        let field = ref_of(framed(&page, title), "textbox \"Number\"");
        let pay = ref_of(framed(&page, title), "button \"Pay\"");
        let typed = h.ok("type", json!({"ref": field, "text": number}));
        let value = format!("value=\"{number}\"");
        assert!(framed(&typed, title).contains(&value), "{typed}");
        for times in 1..=3 {
            let paid = h.expect(Reason::Done, "click", json!({"ref": pay}));
            assert_eq!(paid.stopped.detail, "");
            let button = format!("button \"Paid ${number}.00, {times}\"");
            assert!(framed(&paid.view, title).contains(&button), "{}", paid.view);
            h.ok("scroll", json!({"px": 5000, "up": true}));
        }
        h.ok("wait", json!({"text": format!("Paid ${number}.00")}));
        let under = ref_of(framed(&page, title), "button \"Under\"");
        let took = h.expect(Reason::Done, "click", json!({"ref": under}));
        assert!(took.stopped.detail.contains("landed on <i> \"Lid\""));
        assert!(framed(&took.view, title).contains("Took it"));
        let shot = h.expect(Reason::Done, "screenshot", json!({"ref": pay}));
        assert!(shot.media[0].width < 150 && shot.media[0].height < 60);
    }
    // No frame's button was the page's.
    let view = h.ok("snapshot", json!({}));
    assert_eq!(ref_of(&view, "button \"Pay\""), outer);

    // What lies over a frame takes the click meant for what is in it.
    let number = ref_of(framed(&view, "Inner"), "textbox");
    h.ok(
        "eval",
        json!({"js": "document.body.insertAdjacentHTML('beforeend', \
            '<div id=over style=\"position: fixed; inset: 0\">Cookies?</div>')"}),
    );
    let clicked = h.expect(Reason::Done, "click", json!({"ref": number}));
    assert!(
        clicked
            .stopped
            .detail
            .contains("<div id=\"over\"> \"Cookies?\""),
        "{:?}",
        clicked.stopped
    );
    h.ok(
        "eval",
        json!({"js": "document.getElementById('over').remove()"}),
    );

    // A dialog of a frame holds up the page, and a new document in it has none of the last one's elements.
    let leave = ref_of(framed(&view, "Inner"), "button \"Leave\"");
    h.expect(Reason::Changed, "click", json!({"ref": leave}));
    h.ok("dialog", json!({"accept": true}));
    let left = h.ok("wait", json!({"text": "Elsewhere"}));
    assert!(framed(&left, "Inner").contains("heading \"Elsewhere\""));
    h.expect(Reason::Refused, "click", json!({"ref": leave}));

    // Back is of the frame, whose page is the one that moved.
    h.ok("back", json!({}));
    let back = h.ok("wait", json!({"text": "Leave"}));
    assert!(back.starts_with("tab t1: \"Checkout\""), "{back}");
}

#[test]
fn a_dialog_stops_the_action_and_waits_for_the_caller() {
    needs_chromium();
    let (mut h, port) = start(json!({}));
    let page = h.ok(
        "open",
        json!({"url": format!("http://127.0.0.1:{port}/confirm")}),
    );
    let delete = ref_of(&page, "button \"Delete\"");
    let held = h.expect(Reason::Changed, "click", json!({"ref": delete}));
    assert!(
        held.stopped
            .detail
            .contains("confirm dialog: \"Delete it?\""),
        "{:?}",
        held.stopped
    );
    assert_eq!(held.facts["dialog"]["kind"], "confirm");
    // Nothing answers it but the caller: a screenshot is refused, a snapshot shows the dialog.
    h.expect(Reason::Refused, "screenshot", json!({}));
    assert!(
        h.ok("snapshot", json!({}))
            .contains("dialog: a confirm dialog holds up the page")
    );
    let answered = h.ok("dialog", json!({"accept": true}));
    assert!(answered.contains("heading \"Deleted\""), "{answered}");
    h.expect(Reason::Refused, "dialog", json!({}));

    // Waiting with no target stops at the first change.
    let page = h.ok("snapshot", json!({}));
    h.ok("click", json!({"ref": ref_of(&page, "button \"Later\"")}));
    let changed = h.expect(Reason::Changed, "wait", json!({"timeout_ms": 5000}));
    assert!(changed.view.contains("Arrived late"), "{}", changed.view);
    // Nor need it change a text: a box is ticked.
    let tick = "document.body.append(Object.assign(document.createElement('input'), {type: 'checkbox'})); \
                setTimeout(() => document.querySelector('input').checked = true, 600)";
    h.ok("eval", json!({"js": tick}));
    h.ok("snapshot", json!({}));
    let ticked = h.expect(Reason::Changed, "wait", json!({"timeout_ms": 5000}));
    assert!(ticked.view.contains("checkbox checked"), "{}", ticked.view);
}

#[test]
fn downloads_are_kept_in_the_policys_folder() {
    needs_chromium();
    let port = serve();
    let downloads = test_dir();
    let mut h = Harnessed::new(json!({"downloads": downloads.path().display().to_string()}));
    let page = h.ok(
        "open",
        json!({"url": format!("http://127.0.0.1:{port}/download")}),
    );
    let small = h.call("click", json!({"ref": ref_of(&page, "link \"Small\"")}));
    let big = h.call("click", json!({"ref": ref_of(&page, "link \"Big\"")}));
    let arrived = || {
        let kept = |name: &str, size| {
            std::fs::metadata(downloads.path().join(name)).is_ok_and(|kept| kept.len() == size)
        };
        kept("small.bin", 512 * 1024) && kept("big.bin", 8 * 1024 * 1024)
    };
    let until = Instant::now() + Duration::from_secs(10);
    while !arrived() {
        assert!(Instant::now() < until, "a download did not come");
        std::thread::sleep(Duration::from_millis(50));
    }
    let after = format!("{}{}{}", small.view, big.view, h.ok("snapshot", json!({})));
    assert!(
        ["small.bin", "big.bin"].iter().all(|name| {
            let saved = downloads.path().join(name).display().to_string();
            after.contains(&format!("downloaded: {saved}\n"))
        }),
        "{after}"
    );
}

const SECRET: &str = "made-up horse/\"3\"";

/// A harness that a secret may be given to.
fn guarded() -> (Harnessed, u16) {
    start(json!({"secrets": true}))
}

impl Harnessed {
    /// Opens the page at `path`, and asks about its password field: what `fill` is to be given.
    fn asked(&mut self, port: u16, path: &str) -> Value {
        let site = format!("http://127.0.0.1:{port}");
        let page = self.ok("open", json!({"url": format!("{site}{path}")}));
        let pass = ref_of(&page, "textbox \"Pass\"");
        let told = self.expect(Reason::Done, "field", json!({"ref": pass}));
        json!({"mark": told.facts["mark"], "site": site, "secret": SECRET})
    }
}

/// Fails if any of `replies` has a part of the secret.
fn say_no_secret(replies: &[Reply]) {
    for reply in replies {
        let said = serde_json::to_string(reply).unwrap();
        assert!(!said.contains("made-") && !said.contains("horse"), "{said}");
    }
}

#[test]
fn a_secret_is_taken_only_where_no_script_but_the_pages_runs() {
    needs_chromium();
    let (mut h, port) = start(json!({}));
    let site = format!("http://127.0.0.1:{port}");
    let page = h.ok("open", json!({"url": format!("{site}/login")}));
    let pass = ref_of(&page, "textbox \"Pass\"");
    h.expect(Reason::Refused, "field", json!({"ref": pass}));
    let given = json!({"mark": 1, "site": site, "secret": SECRET});
    h.expect(Reason::Refused, "fill", given);

    let (mut h, port) = guarded();
    h.ok(
        "open",
        json!({"url": format!("HTTP://127.0.0.1:{port}/login")}),
    );
    h.expect(Reason::Refused, "eval", json!({"js": "document.title = 1"}));
    for url in [
        "javascript:void(document.title='1')",
        " JavaScript:void(document.title='1')",
        "java\tscript:void(document.title='1')",
        "\tjavascript:void(document.title='1')",
        "view-source:javascript:void(document.title='1')",
        "data:text/html,<title>1</title>",
        "blob:http://127.0.0.1/1",
        "file:///etc/hostname",
        "about:blank",
        " https://example.org",
    ] {
        for new_tab in [false, true] {
            h.expect(
                Reason::Refused,
                "open",
                json!({"url": url, "new_tab": new_tab}),
            );
        }
    }
    let tabs = h.ok("tabs", json!({}));
    assert_eq!(tabs.lines().count(), 1, "{tabs}");
    assert!(tabs.contains("\"Login\""), "{tabs}");
}

#[test]
fn a_page_is_given_no_file_where_a_secret_may_be_filled_in() {
    needs_chromium();
    let (mut h, port) = guarded();
    let files = test_dir();
    let file = files.path().join("one.txt");
    std::fs::write(&file, "one").unwrap();
    let url = format!("http://127.0.0.1:{port}/upload");
    let photo = ref_of(&h.ok("open", json!({"url": url})), "\"Photo\"");
    let given = json!({"ref": photo, "paths": [file.display().to_string()]});
    h.expect(Reason::Refused, "upload", given);
    let asked = h.expect(Reason::Changed, "click", json!({"ref": photo}));
    assert!(!asked.stopped.detail.contains("upload"), "{asked:?}");
}

#[test]
fn a_field_is_told_as_the_browser_knows_it() {
    needs_chromium();
    let (mut h, port) = guarded();
    let site = format!("http://127.0.0.1:{port}");
    let page = h.ok("open", json!({"url": format!("{site}/login")}));
    let pass = ref_of(&page, "textbox \"Pass\"");
    let good = h.expect(Reason::Done, "field", json!({"ref": pass}));
    assert_eq!(good.media.len(), 1);
    let field = &good.facts["field"];
    // Not over TLS, which is all that is wrong with it.
    let expected = json!({"site": site, "url": format!("{site}/login"), "secure": false, "password": true,
        "visible": true, "covered": null, "sends": [site], "box": field["box"], "view": field["view"]});
    assert_eq!(field, &expected);

    let page = h.ok("open", json!({"url": format!("{site}/logins")}));
    let mut told = |name: &str| {
        let reply = h.expect(Reason::Done, "field", json!({"ref": ref_of(&page, name)}));
        reply.facts["field"].clone()
    };
    assert_eq!(told("\"Covered\"")["covered"], "<b> \"Coupon\"");
    assert_eq!(told("\"Faint\"")["visible"], false);
    assert_eq!(told("\"Plain\"")["password"], false);
    let elsewhere = format!("http://localhost:{port}");
    assert_eq!(told("\"Away\"")["sends"], json!([site, elsewhere]));
    // The form is around the component the field is a part of.
    assert_eq!(told("\"Part\"")["sends"], json!([elsewhere]));
    // In a frame of another site, and in one of the page's own.
    let framed = page
        .lines()
        .filter(|line| line.contains("textbox \"Pass\""));
    let framed: Vec<_> = framed.map(|line| ref_of(line, "Pass")).collect();
    assert_eq!(framed.len(), 2);
    for pass in framed {
        let refused = h.expect(Reason::Refused, "field", json!({"ref": pass}));
        assert!(refused.stopped.detail.contains("in a frame"));
    }
    // From the site, but in a sandbox, and so not of it.
    let page = h.ok("open", json!({"url": format!("{site}/sandboxed")}));
    let pass = ref_of(&page, "textbox \"Pass\"");
    let refused = h.expect(Reason::Refused, "field", json!({"ref": pass}));
    assert!(refused.stopped.detail.contains("of no site"));
}

#[test]
fn a_secret_goes_only_into_the_field_that_was_looked_at() {
    needs_chromium();
    let (mut h, port) = guarded();
    for change in ["Send", "Show", "Swap", "Move", "Push", "Turn", "Leave"] {
        let given = h.asked(port, "/login?changes");
        let page = h.ok("snapshot", json!({}));
        let button = ref_of(&page, &format!("button \"{change}\""));
        h.ok("click", json!({"ref": button}));
        let filled = h.expect(Reason::Refused, "fill", given);
        assert!(
            filled.stopped.detail.contains("nothing was filled in"),
            "{change}: {:?}",
            filled.stopped
        );
        let page = h.ok("snapshot", json!({}));
        assert!(!page.contains("Typed"), "{change}: {page}");
    }
    // Nor for another site than the one that was approved, or with the mark of another browser.
    let mut other = h.asked(port, "/login?changes");
    other["site"] = json!(format!("http://localhost:{port}"));
    h.expect(Reason::Refused, "fill", other);
    let given = h.asked(port, "/login?changes");
    h.browser.as_mut().unwrap().stop();
    h.asked(port, "/login?changes");
    h.expect(Reason::Refused, "fill", given);
}

#[test]
fn a_secret_that_was_filled_in_is_in_no_reply() {
    needs_chromium();
    let (mut h, port) = guarded();
    let given = h.asked(port, "/login");
    let sent = h.expect(Reason::Done, "fill", given.clone());
    assert!(sent.view.contains("heading \"In\""), "{}", sent.view);
    assert!(sent.view.matches("[secret]").count() >= 4, "{}", sent.view);
    let mut said = vec![sent, h.expect(Reason::Refused, "fill", given)];
    said.push(h.call("tabs", json!({})));
    let refused = h.expect(Reason::Refused, "screenshot", json!({}));
    assert!(refused.stopped.detail.contains("shows a secret"));
    let page = h.ok("snapshot", json!({}));
    let shown = h.expect(
        Reason::Refused,
        "field",
        json!({"ref": ref_of(&page, "textbox \"Again\"")}),
    );
    assert!(shown.media.is_empty());
    // A guess is told apart by nothing but the page.
    let guess = h.expect(Reason::Done, "find", json!({"text": SECRET}));
    assert_eq!(guess.facts["found"], 0);
    assert!(
        guess.stopped.detail.contains("horse"),
        "{:?}",
        guess.stopped
    );
    // Gone back to, it is out of the field.
    h.call("back", json!({}));
    let page = h.ok("snapshot", json!({}));
    let show = h.ok("click", json!({"ref": ref_of(&page, "button \"Show\"")}));
    assert!(!show.contains("[secret]"), "{show}");
    h.ok("screenshot", json!({}));
    // No text of a page says what is in an input, or in a frame that does not answer, but a picture would show it.
    let site = format!("http://127.0.0.1:{port}");
    for (path, why) in [
        ("holds?own=made-up+horse/%223%22", "shows a secret"),
        ("holds?note=made-up+horse/%223%22", "shows a secret"),
        ("hangs", "not all of the page could be read"),
    ] {
        h.ok("open", json!({"url": format!("{site}/{path}")}));
        // The frame's script begins a little after the page is there.
        std::thread::sleep(Duration::from_millis(400));
        let refused = h.expect(Reason::Refused, "screenshot", json!({}));
        assert!(refused.stopped.detail.contains(why), "{path}: {refused:?}");
    }
    // The browser's end is not that of what was given: a profile may outlive it.
    h.browser.as_mut().unwrap().stop();
    let query = "pass=made-up+horse/%223%22";
    said.push(h.call("open", json!({"url": format!("{site}/echo?{query}")})));
    said.last_mut().unwrap().trace.clear(); // It says what was asked.
    say_no_secret(&said);
}

#[test]
fn a_secret_in_a_field_is_not_taken_apart() {
    needs_chromium();
    let (mut h, port) = guarded();
    let given = h.asked(port, "/login");
    h.expect(Reason::Done, "fill", given);
    let url = format!("http://127.0.0.1:{port}/settings?pass=made-up+horse/%223%22");
    let page = h.ok("open", json!({"url": url}));
    let whole = page.matches("[secret]").count();
    let mut replaced = 0;
    for (label, lines) in [
        ("\"Key\"", false),
        ("\"Token\"", false),
        ("\"Part open\"", false),
        ("\"Part closed\"", false),
        ("\"Framed\"", false),
        ("\"Note\"", true),
        ("\"Page\"", true),
    ] {
        let field = ref_of(&page, label);
        h.ok("click", json!({"ref": field}));
        for key in ["End", "Backspace", "x", "ArrowUp"] {
            h.expect(Reason::Refused, "key", json!({"key": key}));
        }
        let enter = if lines { Reason::Refused } else { Reason::Done };
        h.expect(enter, "key", json!({"key": "Enter"}));
        h.ok("key", json!({"key": "Escape"}));
        let added = json!({"ref": field, "text": "x", "append": true});
        h.expect(Reason::Refused, "type", added);
        // All of it is replaced in an input, where the page cannot keep a part.
        let input = label != "\"Page\"";
        let typed = if input { Reason::Done } else { Reason::Refused };
        h.expect(typed, "type", json!({"ref": field, "text": "x"}));
        // A password is told in dots.
        replaced += usize::from(input && label != "\"Token\"");
    }
    // Nor is a part of it copied, from wherever that is, or pasted.
    let name = ref_of(&page, "\"Name\"");
    h.ok("click", json!({"ref": name}));
    for (key, held) in [("c", "ctrl"), ("X", "meta"), ("v", "ctrl")] {
        let copy = json!({"key": key, "modifiers": [held]});
        h.expect(Reason::Refused, "key", copy);
    }
    // A field without one is as any other.
    h.ok("key", json!({"key": "a"}));
    h.ok("type", json!({"ref": name, "text": "b", "append": true}));
    let after = h.expect(Reason::Done, "snapshot", json!({}));
    assert!(after.view.contains("value=\"ab\""), "{}", after.view);
    assert_eq!(after.view.matches("value=\"x\"").count(), replaced);
    assert_eq!(after.view.matches("[secret]").count() + replaced, whole);
    say_no_secret(&[after]);
}

#[test]
fn a_key_is_refused_only_where_the_focus_is_in_a_secret_or_cannot_be_read() {
    needs_chromium();
    let (mut h, port) = guarded();
    let given = h.asked(port, "/login");
    h.expect(Reason::Done, "fill", given);
    let url = format!("http://127.0.0.1:{port}/around?pass=made-up+horse/%223%22");
    let page = h.ok("open", json!({"url": url}));
    for label in ["\"Code\"", "\"Plain\""] {
        h.ok("click", json!({"ref": ref_of(&page, label)}));
        h.ok("key", json!({"key": "x"}));
    }
    // Into the frame before it, which the snapshot does not tell of.
    h.ok("key", json!({"key": "Tab", "modifiers": ["shift"]}));
    h.expect(Reason::Refused, "key", json!({"key": "Delete"}));
    // Into a closed component in what can be edited itself.
    h.ok("click", json!({"ref": ref_of(&page, "\"Kept\"")}));
    h.expect(Reason::Refused, "key", json!({"key": "Delete"}));
    h.ok("click", json!({"ref": ref_of(&page, "\"Into it\"")}));
    let told = h.expect(Reason::Refused, "key", json!({"key": "x"}));
    assert!(told.stopped.detail.contains("submit"), "{told:?}");
}

#[test]
fn a_secret_number_is_not_counted_up_or_down() {
    needs_chromium();
    let (mut h, port) = guarded();
    let mut given = h.asked(port, "/login");
    given["secret"] = json!("10417264");
    h.expect(Reason::Done, "fill", given);
    let url = format!("http://127.0.0.1:{port}/settings?pass=10417264");
    let page = h.ok("open", json!({"url": url}));
    let pin = json!({"ref": ref_of(&page, "\"Pin\"")});
    for number in ["\"Pin\"", "\"Box\""] {
        let number = json!({"ref": ref_of(&page, number)});
        h.expect(Reason::Refused, "click", number);
    }
    h.ok("click", json!({"ref": ref_of(&page, "\"Token\"")}));
    h.ok("key", json!({"key": "Tab"}));
    h.expect(Reason::Refused, "scroll", pin.clone());
    h.ok("click", json!({"ref": ref_of(&page, "\"Name\"")}));
    h.ok("scroll", pin);
    let after = h.expect(Reason::Done, "snapshot", json!({}));
    assert!(!after.view.contains("1041726"), "{}", after.view);
}

#[test]
fn a_secret_does_not_stay_in_a_field() {
    needs_chromium();
    let (mut h, port) = guarded();
    // What the page does with it, why `fill` stops, what it says of it, and how many dialogs that opens.
    for (does, reason, why, dialogs) in [
        ("keeps", Reason::Changed, "taken out again", 0),
        ("swaps", Reason::Changed, "taken out again", 0),
        ("resends", Reason::Changed, "Enter was not pressed", 0),
        ("moves", Reason::Changed, "Enter was not pressed", 0),
        ("alerts", Reason::Changed, "Wrong password", 1),
        ("asks", Reason::Changed, "Caps lock?", 2),
    ] {
        let mut given = h.asked(port, &format!("/login?{does}"));
        given["timeout_ms"] = json!(1500);
        let started = Instant::now();
        let filled = h.expect(reason, "fill", given);
        assert!(
            filled.stopped.detail.contains(why),
            "{does}: {:?}",
            filled.stopped
        );
        let mut said = vec![filled];
        for left in (0..dialogs).rev() {
            assert!(started.elapsed() < Duration::from_secs(5), "{does}");
            assert!(said[0].stopped.detail.contains("still in the field"));
            h.expect(Reason::Refused, "key", json!({"key": "a"}));
            said.push(h.call("dialog", json!({})));
            let more = said.last().unwrap().facts["dialog"].is_object();
            assert_eq!(more, left > 0, "{does}");
        }
        let page = h.ok("snapshot", json!({}));
        let show = ref_of(&page, "button \"Show\"");
        let shown = h.expect(Reason::Done, "click", json!({"ref": show}));
        let page = h.expect(Reason::Done, "snapshot", json!({}));
        let pass = page.view.lines().find(|line| line.contains("\"Pass\""));
        let pass = pass.unwrap();
        assert!(!pass.contains("[secret]"), "{does}: {pass}");
        said.extend([shown, page]);
        say_no_secret(&said);
    }
    // While a dialog keeps one in its field, no other tab takes another.
    let given = h.asked(port, "/login?alerts");
    h.expect(Reason::Changed, "fill", given.clone());
    let login = json!({"url": format!("http://127.0.0.1:{port}/login"), "new_tab": true});
    let pass = ref_of(&h.ok("open", login), "textbox \"Pass\"");
    let mut other = given;
    other["mark"] = h.expect(Reason::Done, "field", json!({"ref": pass})).facts["mark"].clone();
    let refused = h.expect(Reason::Refused, "fill", other);
    assert!(refused.stopped.detail.contains("another tab"));
    h.ok("tab", json!({"id": "t1"}));
    h.expect(Reason::Done, "dialog", json!({}));
}

#[test]
fn a_page_that_goes_before_enter_is_not_said_to_have_sent_the_secret() {
    needs_chromium();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    // Those that lead to another page hold up their scripts until it is there to take their place.
    serve_on(listener, |_, path| {
        let held = "const got = new XMLHttpRequest(); got.open('GET', '/slow', false); got.send()";
        let page = |on: &str, goes: &str| {
            format!(
                "<form action=\"/next\"><input type=\"password\" name=\"pass\" aria-label=\"Pass\" \
                 {on}=\"if (value && (!event.key || event.key == 'Enter')) {{ {goes}; {held} }}\"></form>"
            )
        };
        let body = match path {
            "/" => "<button onclick=\"window.open('/closes')\">Log in</button>".to_owned(),
            "/leaves" => page("oninput", "location = '/next'"),
            "/sends" => page(
                "oninput",
                "location = '/next?pass=' + encodeURIComponent(value)",
            ),
            "/submits" => page("oninput", "form.submit()"),
            "/enters" => page("onkeydown", "form.submit()"),
            "/closes" => {
                "<input type=\"password\" aria-label=\"Pass\" onkeydown=\"window.close()\">"
                    .to_owned()
            }
            "/slow" => {
                std::thread::sleep(Duration::from_millis(150));
                String::new()
            }
            _ => "<h1>Next</h1>".to_owned(),
        };
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    });
    let mut h = Harnessed::new(json!({"secrets": true}));
    let mut said = Vec::new();
    for (path, reason, why) in [
        ("/leaves", Reason::Changed, "before Enter was sent"),
        ("/sends", Reason::Changed, "before Enter was sent"),
        ("/submits", Reason::Changed, "before Enter was sent"),
        ("/enters", Reason::Done, ""),
    ] {
        let given = h.asked(port, path);
        let filled = h.expect(reason, "fill", given);
        assert!(
            filled.view.contains("heading \"Next\""),
            "{path}: {}",
            filled.view
        );
        let detail = &filled.stopped.detail;
        assert!(detail.contains(why), "{path}: {detail}");
        assert_eq!(detail.is_empty(), why.is_empty(), "{path}: {detail}");
        said.push(filled);
    }
    // A window that closes itself at Enter mostly takes the answer to the key with it, and now and then leaves it out.
    let site = format!("http://127.0.0.1:{port}");
    for window in ["t2", "t4", "t6"] {
        let page = h.ok("open", json!({"url": format!("{site}/")}));
        let button = ref_of(&page, "button \"Log in\"");
        let opened = h.expect(Reason::Changed, "click", json!({"ref": button}));
        assert!(
            opened.stopped.detail.contains(window),
            "{:?}",
            opened.stopped
        );
        h.ok("tab", json!({"id": window}));
        let pass = ref_of(&h.ok("snapshot", json!({})), "textbox \"Pass\"");
        let told = h.expect(Reason::Done, "field", json!({"ref": pass}));
        let given =
            json!({"mark": told.facts["mark"], "site": site, "secret": SECRET, "timeout_ms": 1500});
        let filled = h.call("fill", given);
        assert!(
            !filled.stopped.detail.contains("before Enter"),
            "{:?}",
            filled.stopped
        );
        said.push(filled);
    }
    say_no_secret(&said);
}

#[test]
fn a_fill_that_fails_says_that_the_secret_may_have_been_used() {
    needs_chromium();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let profile = test_dir();
    let needle = profile.path().display().to_string();
    let mut h = Harnessed::new(json!({"secrets": true, "profile": needle}));
    let (release, held) = std::sync::mpsc::channel::<()>();
    let held = std::sync::Mutex::new(held);
    // A page that asks its server for something as it is typed in, and does nothing else until that answers.
    serve_on(listener, move |_, path| {
        match path {
            "/hold" => drop(held.lock().unwrap().recv()),
            "/die" => {
                let kill = std::process::Command::new("pkill")
                    .args(["-KILL", "-f", &needle])
                    .status();
                assert!(kill.unwrap().success());
            }
            _ => {}
        }
        let asks = path.trim_start_matches("/on");
        let body = format!(
            "<input type=\"password\" id=\"pass\" aria-label=\"Pass\" oninput=\"const got = new XMLHttpRequest(); \
             if (value) {{ got.open('GET', '{asks}', false); got.send() }}\">\
             <button onclick=\"pass.type = 'text'\">Show</button>"
        );
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    });
    let mut given = h.asked(port, "/on/hold");
    given["timeout_ms"] = json!(1000);
    let busy = h.expect(Reason::Bound, "fill", given);
    for says in ["may have been used", "yet to be taken out"] {
        assert!(
            busy.stopped.detail.contains(says),
            "{says}: {:?}",
            busy.stopped
        );
    }
    release.send(()).unwrap();
    // Taken out before anything else is done there.
    let page = h.ok("snapshot", json!({}));
    let shown = h.ok("click", json!({"ref": ref_of(&page, "button \"Show\"")}));
    assert!(!shown.contains("[secret]"), "{shown}");

    let given = h.asked(port, "/on/die");
    let died = h.expect(Reason::Error, "fill", given);
    assert!(
        died.stopped.detail.contains("may have been used"),
        "{:?}",
        died.stopped
    );
    say_no_secret(&[busy, died]);
}
