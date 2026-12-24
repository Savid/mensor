//! Credentials kept out of what is shown: the values of headers and query parameters named for one, and those same
//! values wherever else an exchange repeats them.

/// Words that name a credential, alone or among others in a name: `x-api-key`, `session_token`.
const SECRET: [&str; 21] = [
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
    "pass",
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
/// The fewest bytes of a hidden value looked for elsewhere: a shorter one is in too much that is no secret.
const REPEAT_MIN: usize = 6;

/// Whether what `name` names is a credential.
fn secret(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    if OPEN.contains(&name.as_str()) {
        return false;
    }
    let compact: String = name.chars().filter(char::is_ascii_alphanumeric).collect();
    name.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| SECRET.contains(&word))
        || ["apikey", "token", "secret", "password"]
            .iter()
            .any(|end| compact.ends_with(end))
}

/// What a hidden value is shown as.
fn hidden(value: &str) -> String {
    format!("[hidden, {} B]", value.len())
}

/// What one exchange's record must not show.
#[derive(Clone, Debug, Default)]
pub(crate) struct Hidden(Vec<String>);

impl Hidden {
    fn hide(&mut self, value: &str) -> String {
        // A scheme says how a credential is given, and is none itself.
        let (scheme, rest) = match value.split_once(' ') {
            Some((scheme, rest))
                if ["bearer", "basic", "token", "digest"]
                    .contains(&scheme.to_ascii_lowercase().as_str()) =>
            {
                (format!("{scheme} "), rest.trim())
            }
            _ => (String::new(), value),
        };
        // A cookie's values, each on its own, as a body would repeat them.
        for part in rest.split([';', ',']) {
            let part = part.split_once('=').map_or(part, |(_, v)| v).trim();
            self.keep(part);
        }
        self.keep(rest);
        format!("{scheme}{}", hidden(rest))
    }

    fn keep(&mut self, value: &str) {
        if value.len() >= REPEAT_MIN && !self.0.iter().any(|v| v == value) {
            self.0.push(value.to_owned());
            // The longest first, so that no part of one is left when another is in it.
            self.0.sort_by_key(|v| std::cmp::Reverse(v.len()));
        }
    }

    /// A head's lines as shown, one a line.
    pub(crate) fn head(&mut self, raw: &[u8]) -> String {
        let text = String::from_utf8_lossy(raw);
        let mut lines = text
            .trim_start()
            .lines()
            .take_while(|line| !line.is_empty());
        let mut out = self.query(lines.next().unwrap_or_default());
        for line in lines {
            out.push('\n');
            match line.split_once(':') {
                Some((name, value)) => {
                    let value = value.trim();
                    out.push_str(name);
                    out.push_str(": ");
                    let (lower, shown) = (name.to_ascii_lowercase(), value.to_ascii_lowercase());
                    if lower == "www-authenticate" || lower == "proxy-authenticate" {
                        out.push_str(value);
                    } else if secret(name)
                        || shown.starts_with("bearer ")
                        || shown.starts_with("basic ")
                    {
                        out.push_str(&self.hide(value));
                    } else if lower == "sec-websocket-protocol" {
                        // A browser has no other place for a credential of a WebSocket's.
                        out.push_str(&self.protocols(value));
                    } else {
                        out.push_str(&self.query(value));
                    }
                }
                None => out.push_str(&hidden(line)),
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
        while !rest.is_empty() {
            let found = self.0.iter().map(String::as_bytes).find(|value| {
                rest.starts_with(value) || rest.len() >= REPEAT_MIN && value.starts_with(rest)
            });
            if let Some(value) = found {
                out.extend_from_slice(format!("[hidden, {} B]", value.len()).as_bytes());
                rest = rest.get(value.len()..).unwrap_or_default();
            } else {
                out.push(rest[0]);
                rest = &rest[1..];
            }
        }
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
            "Bearer [hidden, 8 B]",
            "realtime, ",
        ] {
            assert!(shown.contains(kept), "{kept:?} in {shown}");
        }
        let body = b"the server saw SECRET-2 and SECRET-4, and SECRET-";
        assert_eq!(
            String::from_utf8(hidden.mask(body)).unwrap(),
            "the server saw [hidden, 8 B] and [hidden, 8 B], and [hidden, 8 B]"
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
