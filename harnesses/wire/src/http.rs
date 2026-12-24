//! HTTP/1.1 messages as they pass: where each one's head, body and end are in a stream of bytes split anywhere. It only
//! reads. What it cannot follow it says so of, and the bytes pass all the same.

/// The most bytes of one head followed. A longer one is not followed, and passes as raw bytes.
const HEAD_MAX: usize = 256 * 1024;
/// The most headers in one head.
const HEADERS_MAX: usize = 256;
/// The most bytes in a chunk's size line, or a trailer's.
const LINE_MAX: usize = 16 * 1024;

/// A message's head, as it came.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Head {
    /// A request's method, or empty.
    pub(crate) method: String,
    /// A request's target, or empty.
    pub(crate) target: String,
    /// An answer's status, or 0.
    pub(crate) status: u16,
    /// Whether it is HTTP/1.0.
    pub(crate) old: bool,
    /// Its header lines, in order.
    pub(crate) headers: Vec<(String, Vec<u8>)>,
    /// Its start line and headers as they came, with the empty line that ends them.
    pub(crate) raw: Vec<u8>,
}

impl Head {
    /// The values of the header `name`, joined by commas, in lower case.
    pub(crate) fn value(&self, name: &str) -> String {
        let values: Vec<String> = (self.headers.iter())
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| String::from_utf8_lossy(v).trim().to_ascii_lowercase())
            .collect();
        values.join(",")
    }

    /// Whether the header `name`, a comma list, holds `word`.
    pub(crate) fn has(&self, name: &str, word: &str) -> bool {
        self.value(name).split(',').any(|w| w.trim() == word)
    }

    /// Where a request's body ends.
    pub(crate) fn request_body(&self) -> Body {
        self.length().unwrap_or(Body::Length(0))
    }

    /// Where the body of an answer to a `method` request ends.
    pub(crate) fn answer_body(&self, method: &str) -> Body {
        if method == "HEAD" || self.status < 200 || matches!(self.status, 204 | 304) {
            return Body::Length(0);
        }
        self.length().unwrap_or(Body::ToClose)
    }

    /// The length the head states, chunked before any `content-length`.
    fn length(&self) -> Option<Body> {
        let coding = self.value("transfer-encoding");
        if !coding.is_empty() {
            let last = coding.rsplit(',').next().unwrap_or_default().trim();
            return Some(match last {
                "chunked" => Body::Chunked(Chunk::Size(Vec::new())),
                _ => Body::ToClose,
            });
        }
        let length = self.value("content-length");
        let mut lengths = length.split(',').map(|n| n.trim().parse().ok());
        let first = if length.is_empty() {
            return None;
        } else {
            lengths.next()?
        };
        // One repeated is that one. What it means otherwise is the server's to say: all that follows is taken for body.
        Some(match first {
            Some(n) if lengths.all(|other| other == first) => Body::Length(n),
            _ => Body::ToClose,
        })
    }
}

/// Where a body ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Body {
    /// After this many more bytes.
    Length(u64),
    /// After its last chunk and trailers.
    Chunked(Chunk),
    /// With the connection.
    ToClose,
}

/// Where in a chunked body the stream is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Chunk {
    /// In a size line, this much of it read.
    Size(Vec<u8>),
    /// In a chunk's data, this much of it left.
    Data(u64),
    /// In the line end after a chunk's data.
    After,
    /// In the trailers, this many bytes into a line.
    Trailer(usize),
}

/// What the next bytes of a stream are.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Part of a head, or nothing: more must come.
    More,
    /// The rest of a head. [`Messages::body`] says what follows it.
    Head(Head),
    /// Bytes of a body.
    Body,
    /// Bytes between a body's: chunk sizes and trailers.
    Frame,
    /// The message ended.
    End,
    /// Not HTTP/1.1 from here on, or not such as this follows. What came of the head it is in; empty, if in a body.
    Lost(Vec<u8>),
}

/// The messages of one direction of a connection.
#[derive(Debug)]
pub(crate) struct Messages {
    /// Whether they are requests.
    requests: bool,
    /// The head read so far.
    head: Vec<u8>,
    /// The body under way, or none in a head or between messages.
    body: Option<Body>,
}

impl Messages {
    pub(crate) fn new(requests: bool) -> Messages {
        Messages {
            requests,
            head: Vec::new(),
            body: None,
        }
    }

    /// Whether no message is under way.
    pub(crate) fn idle(&self) -> bool {
        self.body.is_none() && self.head.is_empty()
    }

    /// What has come of a head that is not whole, if one has begun.
    pub(crate) fn begun(&self) -> Option<&[u8]> {
        (!self.head.is_empty()).then_some(&self.head)
    }

    /// Whether the message under way ends with the connection.
    pub(crate) fn to_close(&self) -> bool {
        self.body == Some(Body::ToClose)
    }

    /// Says what follows the head just read.
    pub(crate) fn body(&mut self, body: Body) {
        self.body = Some(body);
    }

    /// Reads the front of `bytes`: how many bytes of it, and what they are. At most `most` bytes of a body are read at
    /// once.
    pub(crate) fn step(&mut self, bytes: &[u8], most: u64) -> (usize, Step) {
        let lost = |used: usize| (used, Step::Lost(Vec::new()));
        let Some(body) = &mut self.body else {
            return self.head_step(bytes);
        };
        let part = |left: u64| {
            let least = left.min(most).min(bytes.len() as u64);
            usize::try_from(least).unwrap_or(bytes.len())
        };
        match body {
            Body::Length(0) => {
                self.body = None;
                (0, Step::End)
            }
            _ if bytes.is_empty() => (0, Step::More),
            Body::Length(left) => {
                let used = part(*left);
                *left -= used as u64;
                (used, Step::Body)
            }
            Body::ToClose => (part(u64::MAX), Step::Body),
            Body::Chunked(chunk) => match chunk {
                Chunk::Size(line) => {
                    let end = bytes.iter().position(|&b| b == b'\n');
                    let used = end.map_or(bytes.len(), |end| end + 1);
                    line.extend_from_slice(&bytes[..used]);
                    if end.is_none() && line.len() <= LINE_MAX {
                        return (used, Step::Frame);
                    }
                    let size = line.split(|b| matches!(b, b';' | b'\r' | b'\n')).next();
                    let size = size.and_then(|size| std::str::from_utf8(size).ok());
                    let size = size.and_then(|size| u64::from_str_radix(size.trim(), 16).ok());
                    match (end, size) {
                        (Some(_), Some(0)) => *chunk = Chunk::Trailer(0),
                        (Some(_), Some(size)) => *chunk = Chunk::Data(size),
                        _ => return lost(used),
                    }
                    (used, Step::Frame)
                }
                Chunk::Data(left) => {
                    let used = part(*left);
                    *left -= used as u64;
                    if *left == 0 {
                        *chunk = Chunk::After;
                    }
                    (used, Step::Body)
                }
                Chunk::After => match bytes[0] {
                    b'\r' => (1, Step::Frame),
                    b'\n' => {
                        *chunk = Chunk::Size(Vec::new());
                        (1, Step::Frame)
                    }
                    _ => lost(0),
                },
                Chunk::Trailer(at) => {
                    let end = bytes.iter().position(|&b| b == b'\n');
                    let used = end.map_or(bytes.len(), |end| end + 1);
                    let text = bytes[..used].iter().filter(|b| !matches!(b, b'\r' | b'\n'));
                    *at += text.count();
                    match end {
                        // An empty line ends the trailers, and the message.
                        Some(_) if *at == 0 => *body = Body::Length(0),
                        Some(_) => *at = 0,
                        None if *at > LINE_MAX => return lost(used),
                        None => {}
                    }
                    (used, Step::Frame)
                }
            },
        }
    }

    fn head_step(&mut self, bytes: &[u8]) -> (usize, Step) {
        if bytes.is_empty() {
            return (0, Step::More);
        }
        let before = self.head.len();
        let room = (HEAD_MAX - before).min(bytes.len());
        self.head.extend_from_slice(&bytes[..room]);
        // A head ends with a line, and what is not HTTP shows in its first bytes: nothing else is worth another look.
        if before > 64 && self.head.len() < HEAD_MAX && !bytes.contains(&b'\n') {
            return (room, Step::More);
        }
        match parse(&self.head, self.requests) {
            Ok(Some((head, len))) => {
                self.head.clear();
                (len - before, Step::Head(head))
            }
            Ok(None) if self.head.len() < HEAD_MAX => (room, Step::More),
            _ => (room, Step::Lost(std::mem::take(&mut self.head))),
        }
    }
}

/// The head at the front of `bytes` and its length, or none while it has not all come.
fn parse(bytes: &[u8], request: bool) -> Result<Option<(Head, usize)>, httparse::Error> {
    let mut headers = [httparse::EMPTY_HEADER; HEADERS_MAX];
    let mut head = Head::default();
    let status = if request {
        let mut parsed = httparse::Request::new(&mut headers);
        let status = parsed.parse(bytes)?;
        parsed
            .method
            .unwrap_or_default()
            .clone_into(&mut head.method);
        parsed.path.unwrap_or_default().clone_into(&mut head.target);
        head.old = parsed.version == Some(0);
        status
    } else {
        let mut parsed = httparse::Response::new(&mut headers);
        let status = parsed.parse(bytes)?;
        head.status = parsed.code.unwrap_or_default();
        head.old = parsed.version == Some(0);
        status
    };
    let httparse::Status::Complete(len) = status else {
        return Ok(None);
    };
    head.headers = (headers.iter().take_while(|h| !h.name.is_empty()))
        .map(|h| (h.name.to_owned(), h.value.to_vec()))
        .collect();
    bytes[..len].clone_into(&mut head.raw);
    Ok(Some((head, len)))
}

/// A request's head with `host` as its `Host`, all else as it came.
pub(crate) fn with_host(raw: &[u8], host: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + host.len());
    for line in raw.split_inclusive(|&b| b == b'\n') {
        if line.len() > 5 && line[..5].eq_ignore_ascii_case(b"host:") {
            out.extend_from_slice(&line[..5]);
            out.push(b' ');
            out.extend_from_slice(host.as_bytes());
            let end = if line.ends_with(b"\r\n") {
                "\r\n"
            } else {
                "\n"
            };
            out.extend_from_slice(end.as_bytes());
        } else {
            out.extend_from_slice(line);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The stream's messages, read in pieces of `size`: each head's start, and each body.
    fn read(bytes: &[u8], requests: bool, size: usize) -> Vec<(String, Vec<u8>)> {
        let mut messages = Messages::new(requests);
        let mut out: Vec<(String, Vec<u8>)> = Vec::new();
        for piece in bytes.chunks(size) {
            let mut at = 0;
            loop {
                let (used, step) = messages.step(&piece[at..], u64::MAX);
                match step {
                    Step::More if used == 0 => break,
                    Step::Head(head) => {
                        let body = if requests {
                            head.request_body()
                        } else {
                            head.answer_body("GET")
                        };
                        messages.body(body);
                        out.push((format!("{}{}", head.target, head.status), Vec::new()));
                    }
                    Step::Body => out.last_mut().unwrap().1.extend(&piece[at..at + used]),
                    Step::Lost(_) => {
                        out.push(("lost".to_owned(), Vec::new()));
                        return out;
                    }
                    Step::More | Step::Frame | Step::End => {}
                }
                at += used;
            }
        }
        if !messages.idle() {
            out.push(("open".to_owned(), Vec::new()));
        }
        out
    }

    fn check(bytes: &[u8], requests: bool, want: &[(&str, &str)]) {
        let want: Vec<_> = (want.iter())
            .map(|(head, body)| ((*head).to_owned(), body.as_bytes().to_vec()))
            .collect();
        for size in 1..=bytes.len() {
            assert_eq!(read(bytes, requests, size), want, "in pieces of {size}");
        }
    }

    #[test]
    fn requests_end_where_their_heads_say_however_they_are_split() {
        check(
            b"POST /a HTTP/1.1\r\nContent-Length: 3\r\n\r\nabcGET /b HTTP/1.1\r\n\r\n\r\nPOST /c HTTP/1.1\r\n\
              content-length: 9\r\nTransfer-Encoding: gzip, Chunked\r\n\r\n4;x=y\r\nA\r\nb\r\n1\r\n!\r\n0\r\nt: v\r\n\r\n\
              GET /d HTTP/1.0\n\nPOST /e HTTP/1.1\r\ncontent-length: -1\r\n\r\nGET /f HTTP/1.1\r\n\r\n",
            true,
            &[
                ("/a0", "abc"),
                ("/b0", ""),
                ("/c0", "A\r\nb!"),
                ("/d0", ""),
                ("/e0", "GET /f HTTP/1.1\r\n\r\n"),
                ("open", ""),
            ],
        );
    }

    #[test]
    fn answers_end_where_their_heads_say_however_they_are_split() {
        check(
            b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nhiHTTP/1.1 204 No\r\n\
              content-length: 5\r\n\r\nHTTP/1.1 500\r\n\r\nto the end\r\n\r\n",
            false,
            &[
                ("100", ""),
                ("200", "hi"),
                ("204", ""),
                ("500", "to the end\r\n\r\n"),
                ("open", ""),
            ],
        );
        let head = parse(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n", false);
        let head = head.unwrap().unwrap().0;
        assert_eq!(head.answer_body("HEAD"), Body::Length(0));
    }

    #[test]
    fn what_is_not_http_is_lost_at_once() {
        for bytes in [
            &b"\x00\x00\x00\x08\x04\xd2\x16\x2f"[..],
            b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n",
        ] {
            assert_eq!(read(bytes, true, 64).last().unwrap().0, "lost");
        }
        let chunks = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\nzz\r\n";
        assert_eq!(read(chunks, false, 64).last().unwrap().0, "lost");
    }
}
