//! Which hosts the browser may load a page from.

/// Hosts the browser may load a document from. Empty, it may load any.
///
/// A pattern is a host, such as `example.org`, which allows that host
/// alone, or `*.` and a host, such as `*.github.com`, which allows that host
/// and every host under it. Only `http` and `https` pages are allowed, and
/// `about:blank`. Hosts are compared as the browser writes them: lower case,
/// with no port and no trailing dot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Allow {
    patterns: Vec<Pattern>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Pattern {
    Host(String),
    Under(String),
}

impl Allow {
    /// The hosts in `patterns`.
    pub fn new(patterns: &[String]) -> Result<Self, String> {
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

    /// Whether any host is left out.
    pub fn limits(&self) -> bool {
        !self.patterns.is_empty()
    }

    /// Whether the browser may load `url`.
    pub fn allows(&self, url: &str) -> bool {
        if !self.limits() || url == "about:blank" {
            return true;
        }
        let Some(host) = host(url) else {
            return false;
        };
        self.patterns.iter().any(|pattern| match pattern {
            Pattern::Host(allowed) => host == *allowed,
            Pattern::Under(allowed) => {
                host == *allowed
                    || host
                        .strip_suffix(allowed.as_str())
                        .is_some_and(|rest| rest.ends_with('.'))
            }
        })
    }
}

/// The host of an `http` or `https` URL: lower case, with no user, port or
/// trailing dot. `None` for any other URL.
pub(crate) fn host(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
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

/// Whether the model may ask for `url` at all, whatever the allow list.
pub(crate) fn openable(url: &str) -> bool {
    url == "about:blank" || host(url).is_some()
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
    fn with_no_patterns_everything_is_allowed_but_only_the_web_can_be_opened() {
        let allow = Allow::new(&[" ".to_owned()]).unwrap();
        assert!(!allow.limits());
        assert!(allow.allows("file:///etc/passwd"));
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
}
