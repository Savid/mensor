//! Which hosts the browser may load anything from.

use std::net::{Ipv4Addr, Ipv6Addr};

/// Hosts the browser may load from. Empty, it may load any public host.
///
/// A pattern is a host, such as `example.org`, which allows that host
/// alone, or `*.` and a host, such as `*.github.com`, which allows that host
/// and every host under it. Only `http` and `https` are allowed, and
/// `about:blank`. Hosts are compared as the browser writes them: lower case,
/// with no port and no trailing dot.
///
/// Apart from the list, private hosts are refused unless `private` is set or
/// a pattern names them: loopback, private, link-local and shared (CGNAT,
/// Tailscale) addresses, `localhost`, single-label names, and the suffixes
/// local networks use (`.local`, `.lan`, `.internal`, `.home.arpa`,
/// `.ts.net`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Allow {
    patterns: Vec<Pattern>,
    private: bool,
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
    /// Its host is on a private network.
    Private,
}

impl Allow {
    /// The hosts in `patterns`, with private hosts refused.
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
        Ok(Self {
            patterns: parsed,
            private: false,
        })
    }

    /// The same list, with private hosts allowed too when `private`.
    #[must_use]
    pub(crate) fn private(mut self, private: bool) -> Self {
        self.private = private;
        self
    }

    /// Whether any host is left out by name.
    pub(crate) fn limits(&self) -> bool {
        !self.patterns.is_empty()
    }

    /// Whether the browser must hold its requests to check them: true unless
    /// it may load anything.
    pub(crate) fn checks(&self) -> bool {
        self.limits() || !self.private
    }

    /// Whether the browser may load `url`.
    #[cfg(test)]
    pub(crate) fn allows(&self, url: &str) -> bool {
        self.verdict(url) == Verdict::Pass
    }

    /// What the browser may do with a request for `url`.
    pub(crate) fn verdict(&self, url: &str) -> Verdict {
        if url == "about:blank" {
            return Verdict::Pass;
        }
        let Some(host) = host(url) else {
            // Not the web: only an unlimited browser loads it, and then the
            // browser decides.
            return if self.checks() {
                Verdict::NotAllowed
            } else {
                Verdict::Pass
            };
        };
        if self.named(&host) {
            return Verdict::Pass;
        }
        if self.limits() {
            return Verdict::NotAllowed;
        }
        if !self.private && private(&host) {
            return Verdict::Private;
        }
        Verdict::Pass
    }

    /// Arguments for the browser the harness starts, so the browser holds every
    /// connection itself as well, web sockets and speculative ones included,
    /// which `Fetch` never sees. What it refuses goes to a proxy that cannot
    /// be reached, and fails.
    ///
    /// With a list, every host but those named goes to that proxy. Without
    /// one, a proxy auto-config script sends private hosts there; the
    /// browser never asks such a script about loopback and link-local
    /// hosts, so for those `Fetch` is the only check.
    pub(crate) fn browser_args(&self) -> Vec<String> {
        const NOWHERE: &str = "255.255.255.255:9";
        if !self.checks() {
            return Vec::new();
        }
        if self.limits() {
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
            return vec![
                format!("--proxy-server=http://{NOWHERE}"),
                format!("--proxy-bypass-list={}", bypass.join(";")),
            ];
        }
        // A public name can resolve to a private address (`7f000001.nip.io` is 127.0.0.1), so the addresses it
        // resolves to are checked as well as the name.
        let pac = format!(
            "function FindProxyForURL(url, host) {{\n  \
             var p = /^(?:{PRIVATE_HOSTS})$/;\n  \
             host = host.toLowerCase().replace(/^\\[|\\]$/g, '').replace(/\\.$/, '');\n  \
             if (p.test(host)) return 'PROXY {NOWHERE}';\n  \
             var ips = (typeof dnsResolveEx == 'function' ? dnsResolveEx(host) : dnsResolve(host)) || '';\n  \
             var list = ips.toLowerCase().split(';');\n  \
             for (var i = 0; i < list.length; i++) if (list[i] && p.test(list[i])) return 'PROXY {NOWHERE}';\n  \
             return 'DIRECT';\n}}\n"
        );
        vec![format!(
            "--proxy-pac-url=data:application/x-ns-proxy-autoconfig;base64,{}",
            base64(pac.as_bytes())
        )]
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

/// About what [`private`] refuses, as one regular expression for a host as
/// a proxy auto-config script is given it: IPv6 addresses without brackets.
const PRIVATE_HOSTS: &str = concat!(
    r"[^.:]+|localhost|.*\.localhost",
    r"|.*\.(?:local|lan|internal|intranet|home\.arpa|ts\.net)",
    r"|0\..*|10\..*|127\..*|169\.254\..*|192\.168\..*|255\..*",
    r"|172\.(?:1[6-9]|2[0-9]|3[01])\..*",
    r"|100\.(?:6[4-9]|[7-9][0-9]|1[01][0-9]|12[0-7])\..*",
    r"|198\.1[89]\..*|(?:22[4-9]|2[3-5][0-9])\..*",
    r"|::1?|::ffff:.*|64:ff9b:.*|f[cd].*:.*|fe[89a-f].*:.*|ff.*:.*",
);

/// `bytes` in standard base64, padded.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (i, shift) in [18u32, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[((n >> shift) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Whether `host`, as [`host`] gives it, is on a private network, or a name
/// only a private network resolves.
pub(crate) fn private(host: &str) -> bool {
    if let Some(inside) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return inside.parse::<Ipv6Addr>().map_or(true, private_v6);
    }
    if let Ok(v4) = host.parse::<Ipv4Addr>() {
        return private_v4(v4);
    }
    // A host of digits and dots that is not an address as written is one
    // the browser would read some other way: never a public name.
    if host.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return true;
    }
    !host.contains('.')
        || [
            "localhost",
            "local",
            "lan",
            "internal",
            "intranet",
            "home.arpa",
            "ts.net",
        ]
        .iter()
        .any(|suffix| {
            host == *suffix
                || host
                    .strip_suffix(suffix)
                    .is_some_and(|rest| rest.ends_with('.'))
        })
}

fn private_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || a == 0
        // Shared address space: carrier NAT and Tailscale.
        || (a == 100 && (64..128).contains(&b))
        // Benchmarking.
        || (a == 198 && (18..20).contains(&b))
}

fn private_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return private_v4(v4);
    }
    let first = ip.segments()[0];
    ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        // Unique local, fc00::/7.
        || (first & 0xfe00) == 0xfc00
        // Link-local, fe80::/10.
        || (first & 0xffc0) == 0xfe80
        // Site-local, fec0::/10, deprecated but still routed by some.
        || (first & 0xffc0) == 0xfec0
        // NAT64 of an IPv4 address, 64:ff9b::/96.
        || (ip.segments()[..6] == [0x64, 0xff9b, 0, 0, 0, 0] && {
            let octets = ip.octets();
            private_v4(Ipv4Addr::new(octets[12], octets[13], octets[14], octets[15]))
        })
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
    fn base64_is_the_standard_alphabet_padded() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(&[0xfb, 0xff, 0xfe]), "+//+");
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
    fn with_no_patterns_every_public_host_is_allowed_but_only_the_web_can_be_opened() {
        let allow = Allow::new(&[" ".to_owned()]).unwrap();
        assert!(!allow.limits());
        assert!(allow.checks());
        assert!(allow.allows("https://example.org/"));
        assert!(!allow.allows("file:///etc/passwd"));
        let open = allow.private(true);
        assert!(!open.checks());
        assert!(open.allows("file:///etc/passwd"));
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
    fn private_hosts_are_refused_unless_named_or_allowed() {
        let allow = allow(&[]);
        for private in [
            "http://127.0.0.1:7878/",
            "http://127.0.0.2/",
            "http://10.1.2.3/",
            "http://172.17.0.1/",
            "http://192.168.0.2:8080/",
            "http://169.254.169.254/latest/meta-data",
            "http://100.100.0.1:8080/",
            "http://100.64.0.1/",
            "http://0.0.0.0/",
            "http://[::1]/",
            "http://[fd7a:115c:a1e0::1]/",
            "http://[fe80::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[64:ff9b::a00:1]/",
            "http://localhost:8080/",
            "http://app.localhost/",
            "http://desktop/",
            "http://desktop.tail1234.ts.net/",
            "http://printer.local/",
            "http://nas.lan/",
            "http://router.home.arpa/",
            "ws://127.0.0.1:9222/devtools",
            "http://127.1/",
        ] {
            assert_eq!(allow.verdict(private), Verdict::Private, "{private}");
        }
        for public in [
            "https://example.org/",
            "http://100.128.0.1/",
            "http://8.8.8.8/",
            "http://[2606:4700::1111]/",
            "wss://example.org/socket",
        ] {
            assert_eq!(allow.verdict(public), Verdict::Pass, "{public}");
        }
        // Named, a private host is allowed; the rest of the list still holds.
        let named = super::Allow::new(&["127.0.0.1".to_owned()]).unwrap();
        assert!(named.allows("http://127.0.0.1:1234/"));
        assert_eq!(named.verdict("http://127.0.0.2/"), Verdict::NotAllowed);
        assert!(allow.clone().private(true).allows("http://127.0.0.1/"));
    }

    #[test]
    fn the_browser_is_told_what_to_refuse_too() {
        assert!(allow(&[]).private(true).browser_args().is_empty());
        let listed = allow(&["example.org", "*.github.com"]).browser_args();
        assert_eq!(
            listed,
            [
                "--proxy-server=http://255.255.255.255:9",
                "--proxy-bypass-list=<-loopback>;example.org;github.com;*.github.com"
            ]
        );
        let open = allow(&[]).browser_args();
        assert_eq!(open.len(), 1);
        assert!(open[0].starts_with("--proxy-pac-url=data:"));
    }
}
