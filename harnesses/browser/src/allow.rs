//! Which hosts the browser may load anything from.

/// Hosts the browser may load from. Empty, it may load anything.
///
/// A pattern is a host, such as `example.org`, which allows that host
/// alone, or `*.` and a host, such as `*.github.com`, which allows that host
/// and every host under it. With a list, only `http` and `https` to a named
/// host are allowed, and `about:blank`. Hosts are compared as the browser
/// writes them: lower case, with no port and no trailing dot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Allow {
    patterns: Vec<Pattern>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Pattern {
    Host(String),
    Under(String),
}

/// What the browser may do with one request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// It may go.
    Pass,
    /// Its host is not on the allow list.
    NotAllowed,
}

impl Allow {
    /// The hosts in `patterns`.
    pub(crate) fn new(patterns: &[String]) -> Result<Self, String> {
        let mut parsed = Vec::new();
        for pattern in patterns {
            let pattern = pattern.trim().trim_end_matches('.').to_ascii_lowercase();
            if pattern.is_empty() {
                continue;
            }
            let (under, host) = match pattern.strip_prefix("*.") {
                Some(host) => (true, host.to_owned()),
                None => (false, pattern.clone()),
            };
            let valid = !host.is_empty()
                && host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '[' | ']' | ':'))
                && !host.starts_with('.')
                && !host.contains("..");
            if !valid {
                return Err(format!("{pattern} is not a host or *.host"));
            }
            parsed.push(if under {
                Pattern::Under(host)
            } else {
                Pattern::Host(host)
            });
        }
        Ok(Self { patterns: parsed })
    }

    /// Whether any host is left out by name.
    pub(crate) fn limits(&self) -> bool {
        !self.patterns.is_empty()
    }

    /// Whether the browser may load `url`.
    #[cfg(test)]
    pub(crate) fn allows(&self, url: &str) -> bool {
        self.verdict(url) == Verdict::Pass
    }

    /// What the browser may do with a request for `url`.
    pub(crate) fn verdict(&self, url: &str) -> Verdict {
        if url == "about:blank" || !self.limits() {
            return Verdict::Pass;
        }
        match host(url) {
            Some(host) if self.named(&host) => Verdict::Pass,
            _ => Verdict::NotAllowed,
        }
    }

    /// Arguments for the browser the harness starts, so that with a list the
    /// browser holds every connection itself as well, web sockets and
    /// speculative ones included, which `Fetch` never sees: every host but
    /// those named goes to a proxy that cannot be reached, and fails.
    pub(crate) fn browser_args(&self) -> Vec<String> {
        if !self.limits() {
            return Vec::new();
        }
        let mut bypass = vec!["<-loopback>".to_owned()];
        for pattern in &self.patterns {
            match pattern {
                Pattern::Host(host) => bypass.push(host.clone()),
                Pattern::Under(host) => {
                    bypass.push(host.clone());
                    bypass.push(format!("*.{host}"));
                }
            }
        }
        vec![
            "--proxy-server=http://255.255.255.255:9".to_owned(),
            format!("--proxy-bypass-list={}", bypass.join(";")),
        ]
    }

    /// Whether a pattern names `host`.
    fn named(&self, host: &str) -> bool {
        self.patterns.iter().any(|pattern| match pattern {
            Pattern::Host(allowed) => host == allowed,
            Pattern::Under(allowed) => {
                host == allowed
                    || host
                        .strip_suffix(allowed.as_str())
                        .is_some_and(|rest| rest.ends_with('.'))
            }
        })
    }
}

/// The host of an `http`, `https`, `ws` or `wss` URL: lower case, with no user, port or
/// trailing dot. `None` for any other URL.
pub(crate) fn host(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if !["http", "https", "ws", "wss"]
        .iter()
        .any(|web| scheme.eq_ignore_ascii_case(web))
    {
        return None;
    }
    // A browser ends the authority at any of these; `\` included, as it
    // reads `\` as `/` in http URLs.
    let authority = rest.split(['/', '\\', '?', '#']).next()?;
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, after)| after);
    let host = if host_port.starts_with('[') {
        host_port
            .split_once(']')
            .map(|(inside, _)| format!("{inside}]"))?
    } else {
        host_port.split(':').next()?.to_owned()
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// Whether the caller may ask for `url` at all, whatever the allow list.
pub(crate) fn openable(url: &str) -> bool {
    url == "about:blank"
        || url.split_once("://").is_some_and(|(scheme, _)| {
            ["http", "https"]
                .iter()
                .any(|web| scheme.eq_ignore_ascii_case(web))
        }) && host(url).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allow(patterns: &[&str]) -> Allow {
        Allow::new(&patterns.iter().map(|&p| p.to_owned()).collect::<Vec<_>>()).unwrap()
    }

    #[test]
    fn hosts_and_the_hosts_under_them() {
        let allow = allow(&["example.org", "*.github.com"]);
        assert!(allow.allows("https://example.org/"));
        assert!(allow.allows("http://EXAMPLE.org.:8080/a?b#c"));
        assert!(!allow.allows("https://www.example.org/"));
        assert!(allow.allows("https://github.com/x"));
        assert!(allow.allows("https://api.github.com/x"));
        assert!(!allow.allows("https://evilgithub.com/"));
        assert!(!allow.allows("https://github.com.evil.net/"));
        assert!(allow.allows("about:blank"));
    }

    #[test]
    fn tricks_in_urls_do_not_pass() {
        let allow = allow(&["example.org"]);
        // The host is what follows the user.
        assert!(!allow.allows("https://example.org@evil.net/"));
        assert!(allow.allows("https://evil.net@example.org/"));
        // A browser reads `\` as `/`: the host is evil.net.
        assert!(!allow.allows("https://evil.net\\@example.org/"));
        assert!(!allow.allows("https://example.org.evil.net/"));
        for other in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,hi",
            "chrome://settings",
            "ftp://example.org/",
            "example.org",
        ] {
            assert!(!allow.allows(other), "{other}");
        }
    }

    #[test]
    fn with_no_patterns_anything_loads_but_only_the_web_can_be_opened() {
        let open = Allow::new(&[" ".to_owned()]).unwrap();
        assert!(!open.limits());
        assert!(open.browser_args().is_empty());
        for url in [
            "https://example.org/",
            "http://127.0.0.1:7878/",
            "http://[::1]/",
            "file:///etc/passwd",
        ] {
            assert!(open.allows(url), "{url}");
        }
        assert!(!openable("ws://example.org/"));
        assert!(openable("https://example.org/"));
        assert!(openable("about:blank"));
        assert!(!openable("file:///etc/passwd"));
        assert!(!openable("javascript:alert(1)"));
    }

    #[test]
    fn bad_patterns_are_refused() {
        for bad in ["*.", "a/b", "*.*.x", "..x", "x..y"] {
            assert!(Allow::new(&[bad.to_owned()]).is_err(), "{bad}");
        }
        assert_eq!(host("http://[::1]:80/"), Some("[::1]".into()));
    }

    #[test]
    fn the_browser_is_told_what_to_refuse_too() {
        assert_eq!(
            allow(&["example.org", "*.github.com"]).browser_args(),
            [
                "--proxy-server=http://255.255.255.255:9",
                "--proxy-bypass-list=<-loopback>;example.org;github.com;*.github.com"
            ]
        );
    }
}
