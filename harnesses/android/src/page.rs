//! Chrome's page: what its web content shows, read through Chrome's `DevTools` socket. Chrome builds a page's
//! accessibility tree only for an accessibility service, which the reader is not, so without this a look in Chrome
//! lists its toolbar and nothing of the page.
//!
//! The only script run is [`SCRIPT`], the harness's own, in an isolated world of its own, so the page's scripts never
//! see it. No domain is enabled, so nothing tells the page it is read. Only the tab Chrome lists first is read, and
//! only when the page says it is visible and the address bar names its host. Any failure leaves the look as it was.

use std::io::{self, Read, Write};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::tree::{Flags, Node};
use crate::units::Rect;
use crate::window::Window;

/// The package whose pages are read.
pub const CHROME: &str = "com.android.chrome";
/// Chrome's `DevTools` socket, in the abstract namespace.
const SOCKET: &str = "chrome_devtools_remote";
/// How long one read of the page may take.
pub const BUDGET: std::time::Duration = std::time::Duration::from_millis(600);
/// The script that reads the page.
pub const SCRIPT: &str = include_str!("page.js");
/// The name of the isolated world the script runs in.
const WORLD: &str = "android-harness";
/// The most bytes of the list of tabs, of one message, and of the head of an HTTP answer.
const LIST_MAX: usize = 1 << 20;
const MESSAGE_MAX: usize = 256 * 1024;
const HEAD_MAX: usize = 4096;
/// The most messages read for one answer: the others are events, and none is enabled.
const SKIP_MAX: usize = 64;
/// How far, in pixels, the page's height may be from where Chrome shows it: a few for rounding. Off by more, the
/// toolbar is sliding and the items would be placed wrong.
const FIT_PX: f64 = 12.0;
/// How far, in pixels, from the top and bottom of Chrome's view an item is kept: what is nearer is cut off, so a tap
/// on it never lands on the status bar or a bar of Chrome's, where it would be lost or do something else.
const EDGE_PX: u32 = 16;
/// The most items of a page taken. [`SCRIPT`] bounds their text.
const ITEMS_MAX: usize = 150;

/// A connection to the socket, its waits bounded.
pub trait Stream: Read + Write {
    /// Waits on it end at `until`.
    fn until(&mut self, until: Instant) -> io::Result<()>;
}

/// What connects to the socket.
pub trait Dial {
    /// A new connection to the socket.
    fn dial(&mut self) -> io::Result<Box<dyn Stream>>;
}

/// Chrome's socket on this device.
pub struct Chrome;

impl Dial for Chrome {
    fn dial(&mut self) -> io::Result<Box<dyn Stream>> {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{SocketAddr, UnixStream};
        let address = SocketAddr::from_abstract_name(SOCKET)?;
        Ok(Box::new(UnixStream::connect_addr(&address)?))
    }
}

impl Stream for std::os::unix::net::UnixStream {
    fn until(&mut self, until: Instant) -> io::Result<()> {
        let left = until
            .saturating_duration_since(Instant::now())
            .max(std::time::Duration::from_millis(1));
        self.set_read_timeout(Some(left))?;
        self.set_write_timeout(Some(left))
    }
}

/// The only messages sent.
#[derive(Debug)]
enum Request {
    /// The frames of the page: its main frame's id.
    FrameTree,
    /// The isolated world named [`WORLD`] in that frame.
    World(String),
    /// [`SCRIPT`], in that world.
    Evaluate(i64),
}

impl Request {
    fn message(&self, id: u64) -> Value {
        match self {
            Request::FrameTree => json!({"id": id, "method": "Page.getFrameTree"}),
            Request::World(frame) => json!({"id": id, "method": "Page.createIsolatedWorld",
                "params": {"frameId": frame, "worldName": WORLD}}),
            Request::Evaluate(context) => json!({"id": id, "method": "Runtime.evaluate",
                "params": {"expression": SCRIPT, "contextId": context, "returnByValue": true, "silent": true}}),
        }
    }
}

/// What `net` asks of the browser: a session on each page, each page Chrome opens held at its start until let go.
pub(crate) fn auto_attach() -> Value {
    json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true, "filter": [{"type": "page"}]})
}

/// One item of a page.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    kind: String,
    text: String,
    hint: String,
    /// Its box in CSS pixels from the visual viewport's top left: x, y, width, height.
    rect: [f64; 4],
    /// Its state, as the words a look shows: `checked`, `focused`, `disabled`, `password`, `invalid`.
    states: Vec<String>,
}

/// What a page shows.
#[derive(Clone, Debug, PartialEq)]
pub struct Page {
    /// The visual viewport's size, in CSS pixels.
    width: f64,
    height: f64,
    /// Its height without the keyboard, which covers the rest.
    full: f64,
    items: Vec<Item>,
    truncated: bool,
}

/// One open `DevTools` connection to a tab.
struct Session {
    target: String,
    ws: Box<dyn Stream>,
    next: u64,
}

impl Session {
    fn open(dial: &mut dyn Dial, target: &str, until: Instant) -> Result<Session, String> {
        Ok(Session {
            target: target.to_owned(),
            ws: upgrade(dial, &format!("/devtools/page/{target}"), until)?,
            next: 1,
        })
    }

    /// The result of `request`.
    fn call(&mut self, request: &Request, until: Instant) -> Result<Value, String> {
        self.ws.until(until).map_err(|e| e.to_string())?;
        let id = self.next;
        self.next += 1;
        send(&mut *self.ws, &request.message(id))?;
        for _ in 0..SKIP_MAX {
            let answer: Value =
                serde_json::from_slice(&read_message(&mut *self.ws)?).map_err(|e| e.to_string())?;
            if answer.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = answer.get("error") {
                return Err(format!("the tab said {error}"));
            }
            return answer
                .get("result")
                .cloned()
                .ok_or_else(|| "an answer with no result".into());
        }
        Err("no answer among the messages".into())
    }
}

/// A WebSocket connection to `path` on the socket: `/devtools/page/<id>` for a tab, `/devtools/browser` (Android names no id) for
/// the browser.
pub(crate) fn upgrade(
    dial: &mut dyn Dial,
    path: &str,
    until: Instant,
) -> Result<Box<dyn Stream>, String> {
    let mut ws = dial.dial().map_err(|e| format!("no connection: {e}"))?;
    ws.until(until).map_err(|e| e.to_string())?;
    let upgrade = format!(
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    ws.write_all(upgrade.as_bytes())
        .map_err(|e| e.to_string())?;
    // Byte by byte, so nothing after the head is taken.
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= HEAD_MAX {
            return Err("the answer to the upgrade has no end".into());
        }
        ws.read_exact(&mut byte).map_err(|e| e.to_string())?;
        head.push(byte[0]);
    }
    if !head.starts_with(b"HTTP/1.1 101") {
        return Err("the tab refused the connection".into());
    }
    Ok(ws)
}

/// Sends `message` on `ws`.
pub(crate) fn send(ws: &mut dyn Stream, message: &Value) -> Result<(), String> {
    let mask = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0x5a5a_5a5a, |d| d.subsec_nanos())
        .to_le_bytes();
    ws.write_all(&frame(message.to_string().as_bytes(), mask))
        .map_err(|e| e.to_string())
}

/// A WebSocket text frame from a client: masked, as a client's must be.
fn frame(payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
    let mut out = vec![0x81];
    let len = payload.len();
    if let Ok(tiny @ 0..126) = u8::try_from(len) {
        out.push(0x80 | tiny);
    } else if let Ok(short) = u16::try_from(len) {
        // 126: a 16-bit length follows.
        out.push(0x80 | 0x7e);
        out.extend(short.to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend((len as u64).to_be_bytes());
    }
    out.extend(mask);
    out.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    out
}

/// One whole message, its fragments joined; pings and pongs passed over.
fn read_message(ws: &mut dyn Stream) -> Result<Vec<u8>, String> {
    let io = |e: io::Error| e.to_string();
    let mut message = Vec::new();
    loop {
        let mut head = [0u8; 2];
        ws.read_exact(&mut head).map_err(io)?;
        let (fin, opcode, masked) = (head[0] & 0x80 != 0, head[0] & 0x0f, head[1] & 0x80 != 0);
        let len = match head[1] & 0x7f {
            126 => {
                let mut b = [0u8; 2];
                ws.read_exact(&mut b).map_err(io)?;
                u64::from(u16::from_be_bytes(b))
            }
            127 => {
                let mut b = [0u8; 8];
                ws.read_exact(&mut b).map_err(io)?;
                u64::from_be_bytes(b)
            }
            n => u64::from(n),
        };
        let len = usize::try_from(len)
            .ok()
            .filter(|len| message.len() + len <= MESSAGE_MAX)
            .ok_or("a message too long")?;
        let mut mask = [0u8; 4];
        if masked {
            ws.read_exact(&mut mask).map_err(io)?;
        }
        let mut payload = vec![0u8; len];
        ws.read_exact(&mut payload).map_err(io)?;
        if masked {
            payload
                .iter_mut()
                .enumerate()
                .for_each(|(i, b)| *b ^= mask[i % 4]);
        }
        match opcode {
            0x0 | 0x1 => message.extend(payload),
            0x9 | 0xA => continue,
            0x8 => return Err("the tab closed the connection".into()),
            other => return Err(format!("a frame of kind {other}")),
        }
        if fin {
            return Ok(message);
        }
    }
}

/// The body of an HTTP answer, read until its length or the end.
fn read_body(s: &mut dyn Stream) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
            if !head.starts_with("http/1.1 200") {
                return Err("the list of tabs was refused".into());
            }
            let length = head.lines().find_map(|line| {
                line.strip_prefix("content-length:")
                    .and_then(|n| n.trim().parse::<usize>().ok())
            });
            if let Some(length) = length
                && buf.len() >= end + 4 + length
            {
                return Ok(buf[end + 4..end + 4 + length].to_vec());
            }
        }
        let read = s.read(&mut chunk).map_err(|e| e.to_string())?;
        if read == 0 {
            return match buf.windows(4).position(|w| w == b"\r\n\r\n") {
                Some(end) => Ok(buf[end + 4..].to_vec()),
                None => Err("the list of tabs ended early".into()),
            };
        }
        buf.extend_from_slice(&chunk[..read]);
        if buf.len() > LIST_MAX {
            return Err("the list of tabs is too long".into());
        }
    }
}

/// The answer to a GET of `path` on the socket, as JSON: `/json/list`, `/json/version`.
pub(crate) fn get(dial: &mut dyn Dial, path: &str, until: Instant) -> Result<Value, String> {
    let mut s = dial.dial().map_err(|e| format!("no connection: {e}"))?;
    s.until(until).map_err(|e| e.to_string())?;
    s.write_all(
        format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .map_err(|e| e.to_string())?;
    serde_json::from_slice(&read_body(&mut *s)?).map_err(|e| e.to_string())
}

/// The first tab Chrome lists, the one in front: its id and address.
pub(crate) fn first_tab(dial: &mut dyn Dial, until: Instant) -> Result<(String, String), String> {
    let tabs = get(dial, "/json/list", until)?;
    let tab = tabs
        .as_array()
        .into_iter()
        .flatten()
        .find(|t| t.get("type").and_then(Value::as_str) == Some("page"))
        .ok_or("no tab is open")?;
    let id = tab.get("id").and_then(Value::as_str).unwrap_or_default();
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err("the tab's id is not one".into());
    }
    let url = tab.get("url").and_then(Value::as_str).unwrap_or_default();
    Ok((id.to_owned(), url.to_owned()))
}

/// The host of `url`, without `www.`, lower case.
fn host(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let end = rest.find(['/', ':', '?', '#']).unwrap_or(rest.len());
    let host = rest[..end].to_lowercase();
    host.strip_prefix("www.").map(str::to_owned).unwrap_or(host)
}

/// Pages read through one socket, the connection to the tab last read kept open.
pub struct Pages {
    dial: Box<dyn Dial>,
    session: Option<Session>,
}

impl Pages {
    /// Pages read through what `dial` connects to.
    pub fn new(dial: Box<dyn Dial>) -> Pages {
        Pages {
            dial,
            session: None,
        }
    }

    /// The first tab Chrome lists: its id and address.
    fn first_tab(&mut self, until: Instant) -> Result<(String, String), String> {
        first_tab(&mut *self.dial, until)
    }

    /// What the tab on screen shows. `shown` is what the address bar shows: when it names a host, the tab read must
    /// be at that host.
    pub fn read(&mut self, shown: Option<&str>, until: Instant) -> Result<Page, String> {
        let (tab, url) = self.first_tab(until)?;
        if let Some(shown) = shown.filter(|s| !s.is_empty() && s.contains('.') && !s.contains(' '))
            && host(shown) != host(&url)
        {
            return Err("the tab listed first is not the one the address bar shows".into());
        }
        if self.session.as_ref().is_none_or(|s| s.target != tab) {
            self.session = None;
            self.session = Some(Session::open(&mut *self.dial, &tab, until)?);
        }
        let read = self.evaluate(until);
        if read.is_err() {
            // What is still on its way would be taken for the next answer.
            self.session = None;
        }
        parse(&read?)
    }

    fn evaluate(&mut self, until: Instant) -> Result<Value, String> {
        let session = self.session.as_mut().ok_or("no connection")?;
        let tree = session.call(&Request::FrameTree, until)?;
        let frame = tree
            .pointer("/frameTree/frame/id")
            .and_then(Value::as_str)
            .ok_or("no main frame")?
            .to_owned();
        let world = session.call(&Request::World(frame), until)?;
        let context = world
            .get("executionContextId")
            .and_then(Value::as_i64)
            .ok_or("no isolated world")?;
        let result = session.call(&Request::Evaluate(context), until)?;
        if result.get("exceptionDetails").is_some() {
            return Err("the script failed on this page".into());
        }
        result
            .pointer("/result/value")
            .cloned()
            .ok_or_else(|| "the script returned nothing".into())
    }
}

/// The script's result as a page; one that is not visible is refused.
fn parse(value: &Value) -> Result<Page, String> {
    if value.get("v").and_then(Value::as_str) != Some("visible") {
        return Err("the tab is not visible".into());
    }
    let number = |key| value.get(key).and_then(Value::as_f64).filter(|n| *n > 0.0);
    let (Some(width), Some(height)) = (number("w"), number("h")) else {
        return Err("the page did not say its size".into());
    };
    let items = value
        .get("i")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(ITEMS_MAX)
        .filter_map(|item| {
            let field = |i: usize| item.get(i);
            let word = |v: &Value| v.as_str().unwrap_or_default().to_owned();
            let text = |i: usize| field(i).map(word).unwrap_or_default();
            let rect = field(2)?.as_array()?;
            let n = |i: usize| rect.get(i).and_then(Value::as_f64);
            Some(Item {
                kind: text(0),
                text: text(1),
                hint: text(3),
                rect: [n(0)?, n(1)?, n(2)?, n(3)?],
                states: field(4)?.as_array()?.iter().map(word).collect(),
            })
        })
        .collect();
    Ok(Page {
        width,
        height,
        full: number("f").unwrap_or(height).max(height),
        items,
        truncated: value["truncated"] == true
            || value["i"].as_array().is_none_or(|i| i.len() > ITEMS_MAX),
    })
}

/// Whether a page in front may be read: Chrome has focus, and the list of windows can be trusted.
pub fn readable(window: &Window) -> bool {
    window.package() == Some(CHROME)
        && window.focus_package.as_deref() == Some(CHROME)
        && window.unreadable.is_none()
}

/// Where Chrome shows the page, among `nodes`: its view of the page (a `WebView`, or the layout a screen reader
/// calls "Web View" when Chrome builds no tree of the page), less its toolbar, above or below, and its bar below, which
/// it draws over the view.
fn page_area(nodes: &[Node]) -> Option<Rect> {
    let web = nodes.iter().find(|n| {
        n.package == CHROME
            && (n.class == "android.webkit.WebView" || n.description == "Web View")
            && n.bounds.width > 0
            && n.bounds.height > 0
    })?;
    let (top, bottom) = (web.bounds.y, web.bounds.y + web.bounds.height);
    let edge = |id: &str| {
        nodes
            .iter()
            .find(|n| n.id == id && n.bounds.height > 0)
            .map(|n| n.bounds)
    };
    let toolbar = edge("com.android.chrome:id/toolbar");
    let below = toolbar.filter(|bar| bar.y > top + web.bounds.height / 2);
    let top = toolbar
        .filter(|_| below.is_none())
        .map(|bar| bar.y + bar.height)
        .filter(|&y| y > top && y < bottom)
        .unwrap_or(top);
    let bottom = [below, edge("com.android.chrome:id/bottom_bar_container")]
        .into_iter()
        .flatten()
        .map(|bar| bar.y)
        .filter(|&y| y > top && y < bottom)
        .min()
        .unwrap_or(bottom);
    Some(Rect::of(web.bounds.x, top, web.bounds.width, bottom - top))
}

/// What the address bar shows, among `nodes`.
fn address(nodes: &[Node]) -> Option<&str> {
    nodes
        .iter()
        .find(|n| n.id == "com.android.chrome:id/url_bar")
        .map(|n| n.text.as_str())
}

/// `page`'s items as elements inside `web`, where Chrome shows the page, in screen pixels; none when the page's size
/// does not fit there, as while its toolbar slides away. The keyboard covers the page from below, and Chrome's view may
/// go on under it.
fn place(page: &Page, web: Rect) -> Result<Vec<Node>, String> {
    let scale = f64::from(web.width) / page.width;
    let (seen, full) = (page.height * scale, page.full * scale);
    if !(seen - FIT_PX..=full + FIT_PX).contains(&f64::from(web.height)) {
        return Err(format!(
            "the page's size does not fit Chrome's view of it: {seen:.0} px high, {full:.0} without the keyboard, in {} \
             from y {}",
            web.height, web.y
        ));
    }
    // Items are kept clear of the view's top and bottom edges, so a tap on one never lands on the status bar or a
    // bar of Chrome's beside them, but on the page.
    let (top, bottom) = (
        f64::from(web.y + EDGE_PX),
        f64::from(web.y) + seen.min(f64::from(web.height)) - f64::from(EDGE_PX),
    );
    let right = f64::from(web.x + web.width);
    let nodes = page.items.iter().filter_map(|item| {
        let [x, y, w, h] = item.rect.map(|n| n * scale);
        let (x1, y1) = (
            f64::from(web.x) + x.max(0.0),
            (f64::from(web.y) + y).max(top),
        );
        let (x2, y2) = (
            (f64::from(web.x) + x + w).min(right),
            (f64::from(web.y) + y + h).min(bottom),
        );
        if x2 - x1 < 1.0 || y2 - y1 < 1.0 {
            return None;
        }
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "each is clamped to the view and at least 0, and `as` saturates"
        )]
        let bounds = Rect::of(x1 as u32, y1 as u32, (x2 - x1) as u32, (y2 - y1) as u32);
        let class = match item.kind.as_str() {
            "text" => "android.widget.TextView",
            "link" => "link",
            "button" => "android.widget.Button",
            "edit" => "android.widget.EditText",
            "check" => "android.widget.CheckBox",
            _ => return None,
        };
        let is = |state: &str| item.states.iter().any(|s| s == state);
        let flags = Flags {
            clickable: item.kind != "text",
            checkable: item.kind == "check",
            checked: is("checked"),
            disabled: is("disabled"),
            focused: is("focused"),
            password: is("password"),
            invalid: is("invalid"),
            ..Flags::default()
        };
        Some(Node {
            class: class.into(),
            text: item.text.clone(),
            hint: item.hint.clone(),
            package: CHROME.into(),
            bounds,
            flags,
            page: true,
            ..Node::default()
        })
    });
    Ok(nodes.collect())
}

/// The page's visible elements and whether the script had to omit any content.
pub fn elements(
    pages: &mut Pages,
    nodes: &[Node],
    window: &Window,
) -> Result<(Vec<Node>, bool), String> {
    if window.package() != Some(CHROME) && window.focus_package.as_deref() != Some(CHROME) {
        return Ok((Vec::new(), false));
    }
    if !readable(window) {
        return Err("Chrome's focused window cannot be verified".into());
    }
    let Some(area) = page_area(nodes) else {
        // Native Chrome screens have no page. A WebView can also be
        // temporarily missing while accessibility connects. Neither is a
        // DevTools error, and the native view alone cannot prove absence.
        return Ok((Vec::new(), true));
    };
    let page = pages.read(address(nodes), Instant::now() + BUDGET)?;
    // Chrome's view goes on behind Android's navigation bar. The page ends above it, until it is scrolled and Chrome
    // gives it that strip too: its size tells which.
    let above = window
        .navigation_top
        .and_then(|y| y.checked_sub(area.y))
        .map_or(area.height, |height| height.min(area.height));
    let above = Rect::of(area.x, area.y, area.width, above);
    let placed = place(&page, above).or_else(|_| place(&page, area))?;
    Ok((placed, page.truncated))
}

/// A Chrome that answers on a socket in memory, for tests: its tabs, the page its script reads, and every message
/// it was sent.
#[cfg(test)]
pub mod fake {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    /// What the fake Chrome holds and has been sent.
    #[derive(Default)]
    pub struct State {
        /// Each tab's id and address, first the one in front.
        pub tabs: Vec<(String, String)>,
        /// What the script returns.
        pub page: Value,
        /// Every message sent, in order, each with the target it went `to`.
        pub sent: Vec<Value>,
        /// Connections made.
        pub dials: usize,
        /// For `net`: each listed tab's target id and profile.
        pub targets: std::collections::HashMap<String, (String, String)>,
        /// The tabs (target, profile) Chrome opens once the browser holds new tabs, each held until let go.
        pub opened: Vec<(String, String)>,
        /// Each target's network events, told once it is watched.
        pub events: std::collections::HashMap<String, Vec<Value>>,
        /// Targets let go after being held.
        pub resumed: Vec<String>,
        /// Whether watching a tab's network fails.
        pub refuse_watch: bool,
        /// Connections closed.
        pub closed: usize,
        /// Response bodies, and whether each is base64, by request id.
        pub bodies: std::collections::HashMap<String, (String, bool)>,
        /// Post data, by request id.
        pub posts: std::collections::HashMap<String, String>,
    }

    /// The fake Chrome, shared with the test that reads its state.
    #[derive(Clone, Default)]
    pub struct Chrome(pub Rc<RefCell<State>>);

    struct Conn {
        state: Rc<RefCell<State>>,
        inbox: Vec<u8>,
        outbox: std::collections::VecDeque<u8>,
        /// The target connected to, or "browser"; whether it holds new tabs; the targets whose network is watched
        /// through their sessions on it, a session being "S" and its target.
        target: String,
        attaching: bool,
        watched: std::collections::BTreeSet<String>,
    }

    impl Dial for Chrome {
        fn dial(&mut self) -> io::Result<Box<dyn Stream>> {
            self.0.borrow_mut().dials += 1;
            Ok(Box::new(Conn {
                state: self.0.clone(),
                inbox: Vec::new(),
                outbox: std::collections::VecDeque::new(),
                target: String::new(),
                attaching: false,
                watched: std::collections::BTreeSet::new(),
            }))
        }
    }

    impl Stream for Conn {
        fn until(&mut self, _: Instant) -> io::Result<()> {
            Ok(())
        }
    }

    impl Drop for Conn {
        fn drop(&mut self) {
            self.state.borrow_mut().closed += 1;
        }
    }

    impl Read for Conn {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.outbox.is_empty() {
                let mut state = self.state.borrow_mut();
                let mut told = Vec::new();
                if self.attaching {
                    for (target, profile) in std::mem::take(&mut state.opened) {
                        told.push(json!({"method": "Target.attachedToTarget", "params": {"sessionId": format!("S{target}"),
                            "waitingForDebugger": true,
                            "targetInfo": {"targetId": target, "type": "page", "browserContextId": profile}}}));
                    }
                }
                for target in &self.watched {
                    for mut event in state.events.remove(target).unwrap_or_default() {
                        event["sessionId"] = json!(format!("S{target}"));
                        told.push(event);
                    }
                }
                for event in told {
                    self.outbox
                        .extend(server_frame(event.to_string().as_bytes()));
                }
            }
            if self.outbox.is_empty() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let n = buf.len().min(self.outbox.len());
            for b in buf.iter_mut().take(n) {
                *b = self.outbox.pop_front().unwrap_or_default();
            }
            Ok(n)
        }
    }

    /// A server's frame: not masked.
    fn server_frame(payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0x81];
        if let Ok(tiny @ 0..126) = u8::try_from(payload.len()) {
            out.push(tiny);
        } else {
            out.push(127);
            out.extend((payload.len() as u64).to_be_bytes());
        }
        out.extend(payload);
        out
    }

    impl Write for Conn {
        #[expect(
            clippy::too_many_lines,
            reason = "the fake Chrome's whole server: its HTTP requests, its frames, and an answer to each method"
        )]
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.inbox.extend_from_slice(buf);
            let text = String::from_utf8_lossy(&self.inbox).into_owned();
            let state = self.state.clone();
            let mut state = state.borrow_mut();
            if text.starts_with("GET /json/list") && text.ends_with("\r\n\r\n") {
                let tabs: Vec<Value> = state
                    .tabs
                    .iter()
                    .map(|(id, url)| json!({"id": id, "type": "page", "url": url}))
                    .collect();
                let body = Value::from(tabs).to_string();
                let answer = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                self.outbox.extend(answer.bytes());
                self.inbox.clear();
            } else if text.starts_with("GET /json/version") && text.ends_with("\r\n\r\n") {
                let body =
                    json!({"webSocketDebuggerUrl": "ws://localhost/devtools/browser"}).to_string();
                let answer = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                self.outbox.extend(answer.bytes());
                self.inbox.clear();
            } else if text.starts_with("GET /devtools/") && text.ends_with("\r\n\r\n") {
                let path = text.split(' ').nth(1).unwrap_or_default();
                self.target = match path.strip_prefix("/devtools/page/") {
                    Some(id) => state
                        .targets
                        .get(id)
                        .map_or(id.to_owned(), |(hex, _)| hex.clone()),
                    None => "browser".to_owned(),
                };
                self.outbox
                    .extend(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n");
                self.inbox.clear();
            } else if self.inbox.first() == Some(&0x81) {
                // A client's frame: its length, its mask, the payload.
                let (len, at) = match self.inbox[1] & 0x7f {
                    126 => (
                        usize::from(u16::from_be_bytes([self.inbox[2], self.inbox[3]])),
                        4,
                    ),
                    n => (usize::from(n), 2),
                };
                if self.inbox.len() < at + 4 + len {
                    return Ok(buf.len());
                }
                let mask = [
                    self.inbox[at],
                    self.inbox[at + 1],
                    self.inbox[at + 2],
                    self.inbox[at + 3],
                ];
                let payload: Vec<u8> = self.inbox[at + 4..at + 4 + len]
                    .iter()
                    .enumerate()
                    .map(|(i, b)| b ^ mask[i % 4])
                    .collect();
                self.inbox.drain(..at + 4 + len);
                let mut message: Value = serde_json::from_slice(&payload).unwrap_or_default();
                let id = message["id"].clone();
                let request = message["params"]["requestId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let session = message["sessionId"].as_str().map(str::to_owned);
                let to = session
                    .as_deref()
                    .and_then(|s| s.strip_prefix('S'))
                    .unwrap_or(&self.target)
                    .to_owned();
                let mut before = Vec::new();
                let result = match message["method"].as_str() {
                    Some("Page.getFrameTree") => json!({"frameTree": {"frame": {"id": "F1"}}}),
                    Some("Page.createIsolatedWorld") => json!({"executionContextId": 7}),
                    Some("Runtime.evaluate") => {
                        json!({"result": {"type": "object", "value": state.page}})
                    }
                    Some("Target.setAutoAttach") => {
                        self.attaching = true;
                        // The pages open now are reached, none held; told before the answer.
                        for (target, profile) in state.targets.values() {
                            before.push(json!({"method": "Target.attachedToTarget", "params": {"sessionId": format!("S{target}"),
                                "waitingForDebugger": false,
                                "targetInfo": {"targetId": target, "type": "page", "browserContextId": profile}}}));
                        }
                        json!({})
                    }
                    Some("Runtime.runIfWaitingForDebugger") => {
                        state.resumed.push(to.clone());
                        json!({})
                    }
                    Some("Network.disable") => {
                        self.watched.remove(&to);
                        json!({})
                    }
                    Some("Target.getTargetInfo") => {
                        let profile = state
                            .targets
                            .values()
                            .find(|(hex, _)| *hex == self.target)
                            .map(|(_, profile)| profile.clone());
                        json!({"targetInfo": {"targetId": self.target, "type": "page", "browserContextId": profile}})
                    }
                    Some("Network.enable") if state.refuse_watch => Value::Null,
                    Some("Network.enable") => {
                        self.watched.insert(to.clone());
                        json!({})
                    }
                    Some("Network.getResponseBody") => match state.bodies.get(&request) {
                        Some((body, base64)) => json!({"body": body, "base64Encoded": base64}),
                        None => Value::Null,
                    },
                    Some("Network.getRequestPostData") => match state.posts.get(&request) {
                        Some(post) => json!({"postData": post}),
                        None => Value::Null,
                    },
                    _ => json!({}),
                };
                message["to"] = json!(to);
                state.sent.push(message);
                // An event first, as Chrome may send: it is passed over.
                self.outbox
                    .extend(server_frame(br#"{"method":"Inspector.detached"}"#));
                for event in before {
                    self.outbox
                        .extend(server_frame(event.to_string().as_bytes()));
                }
                let mut answer = if result.is_null() {
                    json!({"id": id, "error": {"code": -32000, "message": "No resource with given identifier found"}})
                } else {
                    json!({"id": id, "result": result})
                };
                if let Some(session) = session {
                    answer["sessionId"] = json!(session);
                }
                let answer = answer.to_string();
                self.outbox.extend(server_frame(answer.as_bytes()));
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A page with these items, the viewport 480 by 840 CSS pixels.
    pub fn page(items: Value) -> Value {
        let mut page = json!({"v": "visible", "w": 480, "h": 840});
        page["i"] = items;
        page
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_tabs(tabs: &[(&str, &str)], page: Value) -> (fake::Chrome, Pages) {
        let chrome = fake::Chrome::default();
        {
            let mut state = chrome.0.borrow_mut();
            state.tabs = tabs
                .iter()
                .map(|(i, u)| ((*i).into(), (*u).into()))
                .collect();
            state.page = page;
        }
        (chrome.clone(), Pages::new(Box::new(chrome)))
    }

    #[test]
    fn a_page_is_read_from_the_first_tab_and_placed_in_chrome_s_view() {
        let items = json!([
            ["text", "Rust is a language", [16, 100, 440, 60], "", []],
            ["link", "Rust (fungus)", [100, 200, 80, 20], "", []],
            ["edit", "", [0, 0, 480, 40], "Search", []],
            ["text", "below the view", [0, 900, 100, 20], "", []],
            [
                "sprite",
                "unknown kinds are left out",
                [0, 0, 10, 10],
                "",
                []
            ],
        ]);
        let (chrome, mut pages) = with_tabs(
            &[
                ("T1", "https://www.example.org/wiki"),
                ("T2", "https://other.example/"),
            ],
            fake::page(items),
        );
        // Chrome's view: 1440 pixels wide from y 300, three pixels to a CSS pixel.
        let web = Rect::of(0, 300, 1440, 2520);
        let page = pages
            .read(Some("example.org"), Instant::now() + BUDGET)
            .unwrap();
        let nodes = place(&page, web).unwrap();
        let summary: Vec<(&str, &str, (u32, u32))> = nodes
            .iter()
            .map(|n| (n.class.as_str(), n.text.as_str(), n.bounds.centre()))
            .collect();
        assert_eq!(
            summary,
            [
                ("android.widget.TextView", "Rust is a language", (708, 690)),
                ("link", "Rust (fungus)", (420, 930)),
                ("android.widget.EditText", "", (720, 368)),
            ]
        );
        assert!(nodes.iter().all(|n| n.page && n.package == CHROME));
        assert!(nodes[1].flags.clickable && !nodes[0].flags.clickable);
        // A second read keeps the connection to the same tab.
        pages
            .read(Some("example.org"), Instant::now() + BUDGET)
            .unwrap();
        assert_eq!(chrome.0.borrow().dials, 3);
    }

    #[test]
    fn a_tap_on_the_page_lands_clear_of_the_bars_at_its_edges() {
        // Scrolled with the toolbar away, the view starts right under the status bar: a link cut to a sliver there,
        // tapped at its middle, would land on the status bar.
        let items = json!([
            ["link", "a sliver at the top", [100, 0, 80, 2], "", []],
            ["link", "half shown at the top", [200, 0, 80, 20], "", []],
            ["link", "a sliver at the bottom", [100, 837, 80, 3], "", []],
        ]);
        let page = parse(&fake::page(items)).unwrap();
        let web = Rect::of(0, 113, 1440, 2520);
        let nodes = place(&page, web).unwrap();
        let texts: Vec<&str> = nodes.iter().map(|n| n.text.as_str()).collect();
        assert_eq!(texts, ["half shown at the top"]);
        let (_, y) = nodes[0].bounds.centre();
        assert!(
            y >= web.y + EDGE_PX && nodes[0].bounds.y >= web.y + EDGE_PX,
            "{y}"
        );
    }

    #[test]
    fn a_page_is_placed_above_the_keyboard_that_covers_the_rest_of_it() {
        let mut page = fake::page(json!([
            ["edit", "Sam", [0, 100, 480, 40], "Name", ["focused"]],
            ["button", "cut by the keyboard", [0, 480, 480, 20], "", []],
        ]));
        page["h"] = json!(500);
        page["f"] = json!(840);
        let page = parse(&page).unwrap();
        // Chrome's view goes on under the keyboard, or ends at it, or at the bar of suggestions over it.
        for height in [2520, 1650, 1500] {
            let nodes = place(&page, Rect::of(0, 300, 1440, height)).unwrap();
            assert!(nodes[0].flags.focused);
            assert_eq!(nodes[0].bounds.centre(), (720, 660));
            assert_eq!(
                nodes[1].bounds.y + nodes[1].bounds.height,
                1800 - EDGE_PX,
                "a tap lands on no key"
            );
        }
        for height in [2600, 1400] {
            assert!(place(&page, Rect::of(0, 300, 1440, height)).is_err());
        }
    }

    #[test]
    fn the_page_is_what_chrome_s_bars_leave_of_its_view_wherever_its_toolbar_is() {
        let node = |id: &str, description: &str, y, height| Node {
            id: id.into(),
            description: description.into(),
            package: CHROME.into(),
            bounds: Rect::of(0, y, 1440, height),
            ..Node::default()
        };
        let area = |y| {
            let web = node("", "Web View", 100, 2800);
            page_area(&[web, node("com.android.chrome:id/toolbar", "", y, 200)])
        };
        assert_eq!(area(100), Some(Rect::of(0, 300, 1440, 2600)));
        assert_eq!(area(2700), Some(Rect::of(0, 100, 1440, 2600)));
    }

    #[test]
    fn a_page_ends_above_android_s_navigation_bar_until_it_is_scrolled() {
        // As measured on a Note10 with Android 16.
        let view = Node {
            description: "Web View".into(),
            package: CHROME.into(),
            bounds: Rect::of(0, 113, 1440, 2927),
            ..Node::default()
        };
        let toolbar = Node {
            id: "com.android.chrome:id/toolbar".into(),
            bounds: Rect::of(0, 113, 1440, 168),
            ..Node::default()
        };
        let window = Window {
            activity: Some(format!("{CHROME}/.Main")),
            focus_package: Some(CHROME.into()),
            navigation_top: Some(2968),
            ..Window::default()
        };
        let centre = |nodes: &[Node], height: f64| {
            let mut page = fake::page(json!([[
                "edit",
                "",
                [16, 158.24, 241.67, 25.67],
                "Email",
                []
            ]]));
            page["h"] = json!(height);
            let (_, mut pages) = with_tabs(&[("T1", "https://example.org/")], page);
            let (placed, _) = elements(&mut pages, nodes, &window)?;
            Ok::<_, String>(placed[0].bounds.centre())
        };
        let shown = [view, toolbar];
        assert_eq!(centre(&shown, 895.67), Ok((410, 793)));
        // Scrolled, the toolbar and the strip behind the navigation bar are the page's.
        assert_eq!(centre(&shown[..1], 975.67), Ok((410, 625)));
        // Between the two they still move.
        assert!(centre(&shown[..1], 960.0).is_err());
    }

    #[test]
    fn a_tab_that_is_not_the_one_shown_is_not_read() {
        let (chrome, mut pages) =
            with_tabs(&[("T1", "https://example.org/")], fake::page(json!([])));
        assert!(
            pages
                .read(Some("other.example"), Instant::now() + BUDGET)
                .is_err()
        );
        assert!(chrome.0.borrow().sent.is_empty());
        let hidden = json!({"v": "hidden", "w": 480, "h": 840, "i": []});
        let (_, mut pages) = with_tabs(&[("T1", "https://example.org/")], hidden);
        assert!(
            pages
                .read(Some("example.org"), Instant::now() + BUDGET)
                .is_err()
        );
        // A page whose size does not fit the view is not placed.
        let page = parse(&fake::page(json!([]))).unwrap();
        assert!(place(&page, Rect::of(0, 0, 1440, 600)).is_err());
    }

    #[test]
    fn long_and_fragmented_messages_are_read_whole() {
        struct Bytes(io::Cursor<Vec<u8>>);
        impl Read for Bytes {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.0.read(buf)
            }
        }
        impl Write for Bytes {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        impl Stream for Bytes {
            fn until(&mut self, _: Instant) -> io::Result<()> {
                Ok(())
            }
        }
        let big = "x".repeat(70_000);
        let mut bytes = vec![0x01, 126];
        bytes.extend(3u16.to_be_bytes());
        bytes.extend(b"abc");
        bytes.extend([0x89, 0]);
        bytes.extend([0x80, 127]);
        bytes.extend((big.len() as u64).to_be_bytes());
        bytes.extend(big.as_bytes());
        let message = read_message(&mut Bytes(io::Cursor::new(bytes))).unwrap();
        assert_eq!(message.len(), 70_003);
        assert!(message.starts_with(b"abcxx"));
    }
}
