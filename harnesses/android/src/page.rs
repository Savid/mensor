//! Chrome's page: what its web content shows, read through Chrome's `DevTools` socket. Chrome builds a page's
//! accessibility tree only for an accessibility service, which the reader is not, so without this a look in Chrome
//! lists its toolbar and nothing of the page.
//!
//! Read-only by construction: `allowed` passes only the three reads of `Request` and the few messages that only
//! watch a tab's traffic for `net`, and `send` is the one way out to the socket; the only script run is [`SCRIPT`], the harness's own, in an isolated world of its own, so the page's
//! scripts never see it. No domain is enabled, so nothing tells the page it is read. Only the tab Chrome lists first
//! is read, and only when the page says it is visible and the address bar names its host; never in an incognito
//! window, whose window is secure. Any failure leaves the look as it was.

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
/// Chrome's data directory, owned by Chrome's uid.
const DATA: &str = "/data/data/com.android.chrome";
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
/// The most items of a page taken, and the longest text of one.
const ITEMS_MAX: usize = 150;
const TEXT_MAX: usize = 300;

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
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::net::{SocketAddr, UnixStream};
        let address = SocketAddr::from_abstract_name(SOCKET)?;
        let stream = UnixStream::connect_addr(&address)?;
        // Any app may bind an abstract name first: only a socket held by Chrome's own uid is Chrome's.
        let chrome = std::fs::metadata(DATA)?.uid();
        let peer = rustix::net::sockopt::socket_peercred(&stream)?.uid.as_raw();
        if peer != chrome {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{SOCKET} is held by uid {peer}, not Chrome's {chrome}"),
            ));
        }
        Ok(Box::new(stream))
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

/// Whether `message` may be sent: a read of [`Request`]'s, or one of the few that only watch the tab's traffic
/// (`net`), each with its own parameters and no others: watching a tab's network and its bodies, stopping that,
/// a session on each page with each new one held at its start, and letting it go. Nothing that changes, blocks or
/// replays a request, sets a cookie, clears anything or runs a script of the page's is among them. Nothing reaches
/// the socket without passing this.
pub(crate) fn allowed(message: &Value) -> bool {
    let params = message.get("params").and_then(Value::as_object);
    let only = |keys: &[&str]| params.is_some_and(|p| p.keys().all(|k| keys.contains(&k.as_str())));
    let param = |key: &str| params.and_then(|p| p.get(key));
    let request = || only(&["requestId"]) && param("requestId").is_some_and(Value::is_string);
    match message.get("method").and_then(Value::as_str) {
        Some(
            "Page.getFrameTree"
            | "Target.getTargetInfo"
            | "Target.getBrowserContexts"
            | "Network.disable"
            | "Runtime.runIfWaitingForDebugger",
        ) => message.get("params").is_none(),
        Some("Page.createIsolatedWorld") => {
            only(&["frameId", "worldName"]) && param("worldName") == Some(&json!(WORLD))
        }
        Some("Runtime.evaluate") => {
            only(&["expression", "contextId", "returnByValue", "silent"])
                && param("expression").and_then(Value::as_str) == Some(SCRIPT)
                && param("contextId").is_some_and(Value::is_i64)
        }
        Some("Network.enable") => {
            only(&[
                "maxTotalBufferSize",
                "maxResourceBufferSize",
                "maxPostDataSize",
            ]) && params.is_some_and(|p| p.values().all(Value::is_u64))
        }
        Some("Network.getResponseBody" | "Network.getRequestPostData") => request(),
        Some("Target.setAutoAttach") => message.get("params") == Some(&auto_attach()),
        _ => false,
    }
}

/// One item of a page.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    kind: String,
    text: String,
    hint: String,
    /// Its box in CSS pixels from the visual viewport's top left: x, y, width, height.
    rect: [f64; 4],
    checked: bool,
}

/// What a page shows.
#[derive(Clone, Debug, PartialEq)]
pub struct Page {
    /// The visual viewport's size, in CSS pixels.
    width: f64,
    height: f64,
    items: Vec<Item>,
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

/// Sends `message` on `ws`, if [`allowed`] lets it: the one way out to the socket.
pub(crate) fn send(ws: &mut dyn Stream, message: &Value) -> Result<(), String> {
    if !allowed(message) {
        return Err(format!(
            "refused to send {}: only reads are sent",
            message.get("method").unwrap_or(&Value::Null)
        ));
    }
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
            let text = |i: usize| {
                let s = field(i).and_then(Value::as_str).unwrap_or_default();
                s.chars().take(TEXT_MAX).collect::<String>()
            };
            let rect = field(2)?.as_array()?;
            let n = |i: usize| rect.get(i).and_then(Value::as_f64);
            Some(Item {
                kind: text(0),
                text: text(1),
                hint: text(3),
                rect: [n(0)?, n(1)?, n(2)?, n(3)?],
                checked: field(4).and_then(Value::as_bool).unwrap_or(false),
            })
        })
        .collect();
    Ok(Page {
        width,
        height,
        items,
    })
}

/// Whether a page in front may be read: Chrome has focus, the list of windows can be trusted, and the window is not
/// secure, as an incognito one is.
pub fn readable(window: &Window) -> bool {
    window.package() == Some(CHROME)
        && window.focus_package.as_deref() == Some(CHROME)
        && window.unreadable.is_none()
        && !window.secure
}

/// Where Chrome shows the page, among `nodes`: its view of the page (a `WebView`, or the layout a screen reader
/// calls "Web View" when Chrome builds no tree of the page), less its toolbar above and its bar below, which it draws
/// over the view.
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
    let top = edge("com.android.chrome:id/toolbar")
        .map(|bar| bar.y + bar.height)
        .filter(|&y| y > top && y < bottom)
        .unwrap_or(top);
    let bottom = edge("com.android.chrome:id/bottom_bar_container")
        .map(|bar| bar.y)
        .filter(|&y| y > top && y < bottom)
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
/// does not fit there, as while its toolbar slides away.
fn place(page: &Page, web: Rect) -> Result<Vec<Node>, String> {
    let scale = f64::from(web.width) / page.width;
    if (page.height * scale - f64::from(web.height)).abs() > FIT_PX {
        return Err("the page's size does not fit Chrome's view of it".into());
    }
    // Items are kept clear of the view's top and bottom edges, so a tap on one never lands on the status bar or a
    // bar of Chrome's beside them, but on the page.
    let (top, bottom) = (
        f64::from(web.y + EDGE_PX),
        f64::from((web.y + web.height).saturating_sub(EDGE_PX)),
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
        let (class, flags) = match item.kind.as_str() {
            "text" => ("android.widget.TextView", Flags::default()),
            "link" => (
                "link",
                Flags {
                    clickable: true,
                    ..Flags::default()
                },
            ),
            "button" => (
                "android.widget.Button",
                Flags {
                    clickable: true,
                    ..Flags::default()
                },
            ),
            "edit" => (
                "android.widget.EditText",
                Flags {
                    clickable: true,
                    ..Flags::default()
                },
            ),
            "check" => (
                "android.widget.CheckBox",
                Flags {
                    clickable: true,
                    checkable: true,
                    checked: item.checked,
                    ..Flags::default()
                },
            ),
            _ => return None,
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

/// The elements of the page in front, to list after `nodes`: none when it is not Chrome's, or the page cannot be
/// read.
pub fn elements(pages: &mut Pages, nodes: &[Node], window: &Window) -> Result<Vec<Node>, String> {
    if !readable(window) {
        return Ok(Vec::new());
    }
    let Some(area) = page_area(nodes) else {
        return Ok(Vec::new());
    };
    let page = pages.read(address(nodes), Instant::now() + BUDGET)?;
    place(&page, area)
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
                    Some("Target.getBrowserContexts") => json!({"defaultBrowserContextId": "D"}),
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
    fn nothing_but_reads_and_watching_is_ever_sent() {
        // What `net` watches with passes, with exactly its parameters.
        for watched in [
            json!({"id": 1, "method": "Network.enable", "params": {"maxTotalBufferSize": 1, "maxResourceBufferSize": 1, "maxPostDataSize": 1}}),
            json!({"id": 1, "method": "Network.getResponseBody", "params": {"requestId": "1.2"}}),
            json!({"id": 1, "method": "Network.getRequestPostData", "params": {"requestId": "1.2"}}),
            json!({"id": 1, "method": "Target.getTargetInfo"}),
            json!({"id": 1, "method": "Target.getBrowserContexts"}),
            json!({"id": 1, "method": "Target.setAutoAttach", "params": auto_attach()}),
            json!({"id": 1, "sessionId": "S", "method": "Runtime.runIfWaitingForDebugger"}),
            json!({"id": 1, "sessionId": "S", "method": "Network.disable"}),
        ] {
            assert!(allowed(&watched), "{watched}");
        }
        // Nothing that changes, blocks, replays or clears, nor a watch with a parameter of another kind.
        for refused in [
            json!({"id": 1, "method": "Fetch.enable"}),
            json!({"id": 1, "method": "Fetch.continueRequest", "params": {"requestId": "1"}}),
            json!({"id": 1, "method": "Network.setRequestInterception", "params": {"patterns": []}}),
            json!({"id": 1, "method": "Network.replayXHR", "params": {"requestId": "1"}}),
            json!({"id": 1, "method": "Network.setCookie", "params": {"name": "a", "value": "b"}}),
            json!({"id": 1, "method": "Network.clearBrowserCache"}),
            json!({"id": 1, "method": "Network.clearBrowserCookies"}),
            json!({"id": 1, "method": "Network.setBlockedURLs", "params": {"urls": []}}),
            json!({"id": 1, "method": "Network.setExtraHTTPHeaders", "params": {"headers": {}}}),
            json!({"id": 1, "method": "Network.setCacheDisabled", "params": {"cacheDisabled": true}}),
            json!({"id": 1, "method": "Network.emulateNetworkConditions", "params": {"offline": true}}),
            json!({"id": 1, "method": "Network.enable", "params": {"maxTotalBufferSize": 1, "reportDirectSocketTraffic": true}}),
            json!({"id": 1, "method": "Network.getResponseBody", "params": {"requestId": "1", "x": 1}}),
            json!({"id": 1, "method": "Target.setDiscoverTargets", "params": {"discover": true}}),
            json!({"id": 1, "method": "Target.setAutoAttach", "params": {"autoAttach": true, "waitForDebuggerOnStart": true}}),
            json!({"id": 1, "method": "Target.setAutoAttach", "params": {"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true, "filter": [{}]}}),
            json!({"id": 1, "method": "Runtime.runIfWaitingForDebugger", "params": {"x": 1}}),
            json!({"id": 1, "method": "Target.attachToTarget", "params": {"targetId": "1"}}),
            json!({"id": 1, "method": "Target.closeTarget", "params": {"targetId": "1"}}),
            json!({"id": 1, "method": "Target.createTarget", "params": {"url": "about:blank"}}),
            json!({"id": 1, "method": "Runtime.enable"}),
            json!({"id": 1, "method": "Input.dispatchTouchEvent", "params": {"type": "touchStart"}}),
            json!({"id": 1, "method": "Network.getCookies"}),
            json!({"id": 1, "method": "Runtime.evaluate", "params": {"expression": "document.cookie", "contextId": 7}}),
            json!({"id": 1, "method": "Runtime.evaluate",
                "params": {"expression": SCRIPT, "contextId": 7, "returnByValue": true, "userGesture": true}}),
            json!({"id": 1, "method": "Page.createIsolatedWorld",
                "params": {"frameId": "F1", "worldName": "x", "grantUniveralAccess": true}}),
            json!({"id": 1, "method": "Page.getFrameTree", "params": {"x": 1}}),
        ] {
            assert!(!allowed(&refused), "{refused}");
        }
        let (chrome, mut pages) =
            with_tabs(&[("T1", "https://example.org/")], fake::page(json!([])));
        pages.read(None, Instant::now() + BUDGET).unwrap();
        let session = pages.session.as_mut().unwrap();
        assert!(
            send(
                &mut *session.ws,
                &json!({"id": 9, "method": "Runtime.enable"})
            )
            .is_err()
        );
        let sent = chrome.0.borrow().sent.clone();
        let methods: Vec<&str> = sent.iter().filter_map(|m| m["method"].as_str()).collect();
        assert_eq!(
            methods,
            [
                "Page.getFrameTree",
                "Page.createIsolatedWorld",
                "Runtime.evaluate"
            ]
        );
        assert!(sent.iter().all(allowed));
    }

    #[test]
    fn a_page_is_read_from_the_first_tab_and_placed_in_chrome_s_view() {
        let items = json!([
            ["text", "Rust is a language", [16, 100, 440, 60], "", false],
            ["link", "Rust (fungus)", [100, 200, 80, 20], "", false],
            ["edit", "", [0, 0, 480, 40], "Search", false],
            ["text", "below the view", [0, 900, 100, 20], "", false],
            [
                "sprite",
                "unknown kinds are left out",
                [0, 0, 10, 10],
                "",
                false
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
            ["link", "a sliver at the top", [100, 0, 80, 2], "", false],
            ["link", "half shown at the top", [200, 0, 80, 20], "", false],
            [
                "link",
                "a sliver at the bottom",
                [100, 837, 80, 3],
                "",
                false
            ],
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
