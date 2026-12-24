//! Credentials kept out of what is shown: the values of headers and query parameters named for one, and those same
//! values wherever else an exchange repeats them.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, RandomState};
use std::sync::LazyLock;

use harness_kit::reply::clip;

/// Words that name a credential, alone or among others in a name: `x-api-key`, `session_token`.
const SECRET: [&str; 23] = [
    "apikey",
    "auth",
    "authentication",
    "authorization",
    "bearer",
    "cookie",
    "credential",
    "credentials",
    "jwt",
    "key",
    "keys",
    "pass",
    "passphrase",
    "passwd",
    "password",
    "pwd",
    "secret",
    "session",
    "sessionid",
    "sid",
    "sig",
    "signature",
    "token",
];
/// Names with such a word that hold no credential.
const OPEN: [&str; 4] = [
    "access-control-allow-credentials",
    "idempotency-key",
    "sec-websocket-key",
    "x-idempotency-key",
];
/// The words an `Authorization` may begin with that are no part of the credential.
const SCHEMES: [&str; 6] = ["apikey", "basic", "bearer", "bot", "digest", "token"];
/// The most bytes of one line of a head kept.
const LINE_MAX: usize = 2000;
/// The fewest bytes of a hidden value looked for elsewhere: a shorter one is in too much that is no secret.
const REPEAT_MIN: usize = 6;

/// Whether what `name` names is a credential.
fn secret(name: &str) -> bool {
    if OPEN.contains(&name.to_ascii_lowercase().as_str()) {
        return false;
    }
    // `accessKey` is two words, as `access_key` is.
    let mut words = String::with_capacity(name.len() + 4);
    let mut lower = false;
    for c in decoded(name).chars() {
        if lower && c.is_ascii_uppercase() {
            words.push(' ');
        }
        lower = c.is_ascii_lowercase();
        words.push(if c.is_ascii_alphanumeric() {
            c.to_ascii_lowercase()
        } else {
            ' '
        });
    }
    let compact = words.replace(' ', "");
    words.split(' ').any(|word| SECRET.contains(&word))
        || ["apikey", "token", "secret", "password"]
            .iter()
            .any(|end| compact.ends_with(end))
}

/// `text` with each `%41` as the byte it stands for.
fn decoded(text: &str) -> String {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&first, after)) = rest.split_first() {
        let pair = after.get(..2).and_then(|hex| std::str::from_utf8(hex).ok());
        match pair.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
            Some(byte) if first == b'%' => {
                out.push(byte);
                rest = &after[2..];
            }
            _ => {
                out.push(first);
                rest = after;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What a hidden value is shown as: the same digits for the same value, by a key that is this process's alone, so that a
/// changed credential shows as changed.
fn hidden(value: &[u8]) -> String {
    static KEY: LazyLock<RandomState> = LazyLock::new(RandomState::new);
    format!(
        "[hidden {:04x}, {} B]",
        KEY.hash_one(value) & 0xffff,
        value.len()
    )
}

/// What one exchange's record must not show, by its first bytes.
#[derive(Clone, Debug, Default)]
pub(crate) struct Hidden(HashMap<[u8; REPEAT_MIN], HashSet<Vec<u8>>>);

impl Hidden {
    fn hide(&mut self, value: &str) -> String {
        // A scheme says how a credential is given, and is none itself.
        let (scheme, rest) = match value.split_once(' ') {
            Some((scheme, rest)) if SCHEMES.contains(&scheme.to_ascii_lowercase().as_str()) => {
                (format!("{scheme} "), rest.trim())
            }
            _ => (String::new(), value),
        };
        // A cookie's values, or a scheme's, each on its own, as a body would repeat them.
        for part in rest.split([';', ',', ' ']) {
            let part = part.trim();
            self.keep(part.trim_matches('"'));
            if let Some((_, value)) = part.split_once('=') {
                self.keep(value.trim_matches('"'));
            }
        }
        self.keep(rest);
        self.keep(&decoded(rest));
        format!("{scheme}{}", hidden(rest.as_bytes()))
    }

    fn keep(&mut self, value: &str) {
        if let Some(first) = value.as_bytes().first_chunk() {
            self.0
                .entry(*first)
                .or_default()
                .insert(value.as_bytes().to_vec());
        }
    }

    /// How many bytes it holds.
    pub(crate) fn weight(&self) -> usize {
        self.0
            .values()
            .flatten()
            .map(|value| value.len() + 64)
            .sum()
    }

    /// A head's lines as shown, one a line, each at most `LINE_MAX` bytes.
    pub(crate) fn head(&mut self, raw: &[u8]) -> String {
        let text = String::from_utf8_lossy(raw);
        let mut lines = text
            .trim_start()
            .lines()
            .take_while(|line| !line.is_empty());
        let first = self.query(lines.next().unwrap_or_default());
        let mut out = clip(&first, LINE_MAX).to_owned();
        for line in lines {
            out.push('\n');
            let shown = match line.split_once(':') {
                Some((name, value)) => self.header(name, value),
                None => hidden(line.as_bytes()),
            };
            out.push_str(clip(&shown, LINE_MAX));
        }
        out
    }

    /// One header as shown.
    fn header(&mut self, name: &str, value: &str) -> String {
        let value = value.trim();
        let (lower, start) = (name.trim().to_ascii_lowercase(), value.to_ascii_lowercase());
        let shown = if lower == "www-authenticate" || lower == "proxy-authenticate" {
            value.to_owned()
        } else if secret(name.trim()) || start.starts_with("bearer ") || start.starts_with("basic ")
        {
            self.hide(value)
        } else if lower == "sec-websocket-protocol" {
            // A browser has no other place for a credential of a WebSocket's.
            self.protocols(value)
        } else {
            self.query(value)
        };
        format!("{name}: {shown}")
    }

    /// Bytes that were not read as HTTP but may hold it: each line that looks like a head's, as a head shows it.
    pub(crate) fn loose(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len());
        // Whether the line before was a header that was hidden, which a line that begins with a space goes on.
        let mut under = false;
        for line in bytes.split_inclusive(|&b| b == b'\n') {
            let body = line.trim_ascii_end();
            let folded = line.starts_with(b" ") || line.starts_with(b"\t");
            let text = String::from_utf8_lossy(body);
            let header = text.split_once(':').filter(|(name, _)| {
                name.len() <= 100 && !name.is_empty() && !name.contains(['"', '/', '{', '?'])
            });
            let shown = match header {
                _ if folded && under => hidden(body),
                Some((name, value)) => self.header(name, value),
                None if text.contains(" HTTP/1.") => self.query(&text),
                None => String::new(),
            };
            under = (folded && under) || shown.contains("[hidden ");
            if under {
                out.extend_from_slice(shown.as_bytes());
                out.extend_from_slice(&line[body.len()..]);
            } else {
                out.extend_from_slice(line);
            }
        }
        out
    }

    /// `text`, such as a request's target, with the value of each `name=value` named for a credential hidden, and a
    /// URL's password.
    pub(crate) fn query(&mut self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        for part in text.split_inclusive(['?', '&', ';', '#', ' ']) {
            let (body, end) = match part.char_indices().next_back() {
                Some((at, '?' | '&' | ';' | '#' | ' ')) => part.split_at(at),
                _ => (part, ""),
            };
            match body.split_once('=') {
                Some((name, value)) if secret(name) && !value.is_empty() => {
                    out.push_str(name);
                    out.push('=');
                    out.push_str(&self.hide(value));
                }
                _ => match userinfo(body) {
                    Some((before, secret, after)) => {
                        out.push_str(before);
                        out.push_str(&self.hide(secret));
                        out.push_str(after);
                    }
                    None => out.push_str(body),
                },
            }
            out.push_str(end);
        }
        out
    }

    /// A list of WebSocket subprotocols, each that names a credential, or is as long as one, hidden.
    fn protocols(&mut self, value: &str) -> String {
        let shown = value.split(',').map(|word| {
            let word = word.trim();
            if secret(word) || word.len() > 40 || word.split(['.', '-']).any(|w| w.len() > 24) {
                self.hide(word)
            } else {
                word.to_owned()
            }
        });
        shown.collect::<Vec<_>>().join(", ")
    }

    /// `text` with every hidden value in it hidden.
    pub(crate) fn text(&self, text: &str) -> String {
        String::from_utf8_lossy(&self.mask(text.as_bytes())).into_owned()
    }

    /// `bytes` with every hidden value in them hidden, and the start of one they were cut in.
    pub(crate) fn mask(&self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len());
        let mut rest = bytes;
        while let Some(first) = rest.first_chunk::<REPEAT_MIN>() {
            let values = self.0.get(first).into_iter().flatten();
            let here = values.filter(|value| rest.starts_with(value) || value.starts_with(rest));
            // The longest, so that no part of one is left when another is in it.
            if let Some(value) = here.max_by_key(|value| value.len()) {
                out.extend_from_slice(hidden(value).as_bytes());
                rest = rest.get(value.len()..).unwrap_or_default();
            } else {
                out.push(rest[0]);
                rest = &rest[1..];
            }
        }
        out.extend_from_slice(rest);
        out
    }
}

/// A URL's `user:password@`, as what is before it, itself, and what is after.
fn userinfo(url: &str) -> Option<(&str, &str, &str)> {
    let start = url.find("://")? + 3;
    let authority = url[start..].split('/').next()?;
    let at = authority.rfind('@')?;
    Some((&url[..start], &authority[..at], &url[start + at..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_credential_is_hidden_wherever_a_head_carries_it() {
        let mut hidden = Hidden::default();
        let shown = hidden.head(
            b"GET /v1/x?user=bob&api_key=SECRET-1&page=2 HTTP/1.1\r\nHost: a.example\r\nAuthorization: Bearer SECRET-2\r\n\
              X-Goog-Api-Key: SECRET-3\r\ncookie: theme=dark; sid=SECRET-4\r\nX-Custom: Basic SECRET-5\r\n\
              x-amz-security-token: SECRET-6\r\nx-authtoken: SECRET-7\r\n\
              Sec-WebSocket-Protocol: realtime, openai-insecure-api-key.SECRET-8\r\n\
              Referer: https://bob:SECRET-9@b.example/?access_token=SECRET-0\r\n\r\n",
        );
        assert!(!shown.contains("SECRET"), "{shown}");
        for kept in [
            "user=bob&",
            "&page=2 HTTP/1.1",
            "Host: a.example",
            "Bearer [hidden ",
            "realtime, ",
        ] {
            assert!(shown.contains(kept), "{kept:?} in {shown}");
        }
        let body = b"the server saw SECRET-2 and SECRET-4, and SECRET-";
        let masked = String::from_utf8(hidden.mask(body)).unwrap();
        assert_eq!(masked.matches("[hidden ").count(), 3, "{masked}");
        assert!(!masked.contains("SECRET"), "{masked}");
    }

    #[test]
    fn a_credential_is_hidden_in_whatever_form_it_is_given_and_repeated() {
        for (given, repeated) in [
            ("Authorization: Bot SECRET-1", "SECRET-1"),
            ("Authorization: Token token=\"SECRET-1\"", "SECRET-1"),
            ("X-AccessKey: SECRET-1", "SECRET-1"),
            ("Referer: https://a.example/?key=SECRET%2D1", "SECRET-1"),
            ("Referer: https://a.example/?api%5Fkey=SECRET-1", "SECRET-1"),
        ] {
            let mut hidden = Hidden::default();
            let shown = hidden.head(format!("GET / HTTP/1.1\r\n{given}\r\n\r\n").as_bytes());
            assert!(!shown.contains("SECRET"), "{shown}");
            let echo = String::from_utf8(hidden.mask(repeated.as_bytes())).unwrap();
            assert!(!echo.contains("SECRET"), "{given}: {echo}");
        }
    }

    #[test]
    fn a_head_that_was_not_read_as_one_shows_no_credential() {
        let bytes = b"GET /?token=SECRET-1 HTTP/1.1\r\nX : 1\r\nCookie : a=SECRET-2;\r\n  b=SECRET-3\r\n\r\n\xff{\"key\": 1}";
        let shown = Hidden::default().loose(bytes);
        let shown = String::from_utf8_lossy(&shown);
        assert!(!shown.contains("SECRET"), "{shown}");
        assert!(
            shown.contains("X : 1\r\n") && shown.contains("{\"key\": 1}"),
            "{shown}"
        );
    }

    #[test]
    fn what_only_looks_like_a_credential_is_shown() {
        let head = "HTTP/1.1 200 OK\nx-ratelimit-remaining-tokens: 149984\nidempotency-key: 7f3a-1\n\
                    sec-websocket-key: dGhlIHNhbXBsZQ==\nwww-authenticate: Bearer realm=\"x\"\ncontent-type: a; b=c\n\
                    sec-websocket-protocol: graphql-transport-ws";
        assert_eq!(Hidden::default().head(head.as_bytes()), head);
    }
}
