// What `pr-loop hub` checks on every request before routing it.
//
// The hub listens on loopback (and whatever else `[hub] bind` names) with no
// login, and some of its routes act on GitHub as you. A browser on this
// machine can be made to send it requests by any web page you visit, so the
// hub has to tell its own pages and the CLI apart from everything else:
//
// 1. Host allowlist (every request). DNS rebinding: a site whose hostname is
//    re-pointed at 127.0.0.1 becomes same-origin with the hub as far as the
//    browser is concerned, and could read every response. But the browser
//    still sends that site's name in `Host`, so the hub only answers requests
//    addressed to a name it knows is its own. See `AllowedHosts`.
// 2. Methods: only GET, HEAD, POST and DELETE get past this point. In
//    particular OPTIONS (a CORS preflight) is refused, and no response the
//    hub sends carries an `Access-Control-Allow-*` header, so a browser never
//    lets another origin read a response or send a non-"simple" request.
// 3. `Sec-Fetch-Site` (every request, when the browser sends it): requests
//    that another site's page caused are refused. This is defense in depth
//    for 4, and it also stops another site from making the hub start
//    tracking a PR with an `<img src="http://127.0.0.1:10099/pr/...">`.
// 4. `X-Pr-Loop` header (every POST and DELETE, with or without a body).
//    This is the CSRF control. A page on another origin can make a browser
//    send a POST here, but adding a header of its own choosing requires a
//    CORS preflight, which the hub never approves (see 2).
// 5. `Origin` (POST and DELETE, when present) must be one of the hub's own
//    origins. More defense in depth for 4.
//
// None of this is authentication. Anything that can reach a bound address
// and speak HTTP directly (another program on this machine; another machine
// on a network the hub is bound to) can send whatever headers it likes.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv6Addr};
use tiny_http::{Header, Method, Response};

/// Header every POST and DELETE must carry (any value).
pub const MARKER_HEADER: &str = "X-Pr-Loop";

/// The `Host` values the hub answers to, lower-cased, as browsers send them.
///
/// Always the loopback names (`127.0.0.1`, `localhost`, `[::1]`), plus each
/// `[hub] bind` address, plus each `[hub] allowed_hosts` entry, all with the
/// hub's port. A wildcard bind (`0.0.0.0`, `::`) adds nothing: the hub can't
/// know what names reach the machine, so those have to be listed in
/// `allowed_hosts`. The same goes for a DNS name for a bound address, such as
/// a Tailscale MagicDNS name.
///
/// A `Host` without a port is accepted only when the hub's port is 80, the
/// one case where a browser leaves it off.
#[derive(Debug, Clone)]
pub struct AllowedHosts {
    hosts: HashSet<String>,
}

impl AllowedHosts {
    pub fn new(binds: &[String], port: u16, extra: &[String]) -> Self {
        // names that take the hub's port, and `name:port` entries as written
        let mut names: Vec<String> = ["127.0.0.1", "localhost", "[::1]"].map(String::from).to_vec();
        let mut hosts = HashSet::new();
        for bind in binds {
            match bind.trim().parse::<IpAddr>() {
                Ok(ip) if !ip.is_unspecified() => names.push(host_form(ip)),
                _ => {}
            }
        }
        for entry in extra {
            let entry = entry.trim().to_ascii_lowercase();
            if entry.is_empty() {
                continue;
            }
            let unbracketed = entry.strip_prefix('[').and_then(|e| e.strip_suffix(']')).unwrap_or(&entry);
            if let Ok(ip) = unbracketed.parse::<IpAddr>() {
                names.push(host_form(ip));
            } else if entry.contains(':') {
                // already `name:port` (the hub reached through a forwarded
                // port, say): taken as written
                hosts.insert(entry);
            } else {
                names.push(entry);
            }
        }
        for name in names {
            hosts.insert(format!("{}:{}", name, port));
            if port == 80 {
                hosts.insert(name);
            }
        }
        Self { hosts }
    }

    pub fn allows(&self, host: &str) -> bool {
        self.hosts.contains(&host.to_ascii_lowercase())
    }

    /// Whether `origin` (an `Origin` header) is one of the hub's own pages.
    /// The hub serves plain http only.
    pub fn allows_origin(&self, origin: &str) -> bool {
        let origin = origin.to_ascii_lowercase();
        origin.strip_prefix("http://").is_some_and(|host| self.hosts.contains(host))
    }
}

/// An address the way it appears in a URL's host: IPv6 in brackets, in the
/// canonical short form browsers normalize to.
fn host_form(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{}]", Ipv6Addr::to_string(&v6)),
    }
}

/// The parts of a request the checks look at.
#[derive(Debug, Clone, Default)]
pub struct Facts<'a> {
    pub method: Option<&'a Method>,
    /// Every `Host` header on the request (there should be exactly one).
    pub hosts: Vec<&'a str>,
    pub has_marker: bool,
    pub origin: Option<&'a str>,
    pub sec_fetch_site: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refusal {
    pub status: u16,
    pub message: &'static str,
}

const BAD_HOST: Refusal = Refusal {
    status: 421,
    message: "pr-loop hub: this request's Host header is not a name the hub answers to. \
Use http://127.0.0.1 with the hub's port, or one of the [hub] bind addresses, or add the name to \
[hub] allowed_hosts in ~/.config/pr-loop/config.toml and restart the hub.\n",
};
const BAD_METHOD: Refusal = Refusal { status: 405, message: "pr-loop hub: method not allowed.\n" };
const CROSS_SITE: Refusal = Refusal {
    status: 403,
    message: "pr-loop hub: this request was started by a page on another site, so the hub \
refused it. If you followed a link here from another web page, open the address directly \
instead (paste it into the address bar).\n",
};
const NO_MARKER: Refusal = Refusal {
    status: 403,
    message: "pr-loop hub: requests that change anything must carry the X-Pr-Loop header. \
If this is a hub page, reload it: the hub has been updated since the page loaded.\n",
};
const BAD_ORIGIN: Refusal = Refusal {
    status: 403,
    message: "pr-loop hub: this request's Origin is not one of the hub's own pages.\n",
};

pub fn check(allowed: &AllowedHosts, facts: &Facts) -> Result<(), Refusal> {
    match facts.hosts.as_slice() {
        [host] if allowed.allows(host.trim()) => {}
        _ => return Err(BAD_HOST),
    }
    let changes_state = match facts.method {
        Some(Method::Get) | Some(Method::Head) => false,
        Some(Method::Post) | Some(Method::Delete) => true,
        _ => return Err(BAD_METHOD),
    };
    // `Sec-Fetch-Site` says how the page that caused the request relates to
    // the hub. `same-origin` is a hub page; `none` is the user (address bar,
    // bookmark, a link opened from a terminal). `cross-site` is some other
    // site's page. `same-site` is refused too: ports don't count toward
    // "site", so every other server on 127.0.0.1 (or on localhost) is
    // same-site with the hub. Absent means not a browser (the CLI, curl), an
    // old browser, or a browser talking to a non-loopback address over plain
    // http (browsers only send the header to trustworthy origins), so this
    // check can't be what the hub relies on.
    //
    // This also refuses a top-level navigation from another site (a link to
    // a hub page on some web page). That's deliberate: such a navigation
    // would otherwise let any site make the hub start tracking a PR of its
    // choosing, and the hub's links are normally opened from a terminal or a
    // bookmark, which arrive as `none`.
    if let Some(site) = facts.sec_fetch_site {
        let site = site.trim().to_ascii_lowercase();
        if site != "same-origin" && site != "none" {
            return Err(CROSS_SITE);
        }
    }
    if changes_state {
        if !facts.has_marker {
            return Err(NO_MARKER);
        }
        if facts.origin.is_some_and(|origin| !allowed.allows_origin(origin.trim())) {
            return Err(BAD_ORIGIN);
        }
    }
    Ok(())
}

pub fn check_request(allowed: &AllowedHosts, request: &tiny_http::Request) -> Result<(), Refusal> {
    let headers = request.headers();
    let all = |name: &str| -> Vec<&str> {
        headers
            .iter()
            .filter(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
            .map(|h| h.value.as_str())
            .collect()
    };
    let first = |name: &str| all(name).first().copied();
    check(
        allowed,
        &Facts {
            method: Some(request.method()),
            hosts: all("Host"),
            has_marker: first(MARKER_HEADER).is_some(),
            origin: first("Origin"),
            sec_fetch_site: first("Sec-Fetch-Site"),
        },
    )
}

/// Answers a refused request. Plain text, a fixed message: nothing from the
/// request is echoed.
pub fn refuse(request: tiny_http::Request, refusal: Refusal) -> anyhow::Result<()> {
    let resp = Response::from_string(refusal.message)
        .with_status_code(refusal.status)
        .with_header(Header::from_bytes(&b"Content-Type"[..], &b"text/plain; charset=utf-8"[..]).unwrap())
        .with_header(Header::from_bytes(&b"Cache-Control"[..], &b"no-store"[..]).unwrap());
    request.respond(resp).map_err(|e| anyhow::anyhow!("respond: {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts(binds: &[&str], port: u16, extra: &[&str]) -> AllowedHosts {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        AllowedHosts::new(&s(binds), port, &s(extra))
    }

    #[test]
    fn loopback_names_with_the_port_are_allowed() {
        let a = hosts(&["127.0.0.1"], 10099, &[]);
        for ok in ["127.0.0.1:10099", "localhost:10099", "[::1]:10099", "LOCALHOST:10099", "LocalHost:10099"] {
            assert!(a.allows(ok), "{ok}");
        }
    }

    #[test]
    fn other_names_ports_and_spellings_are_not() {
        let a = hosts(&["127.0.0.1"], 10099, &[]);
        for bad in [
            "evil.example:10099",
            "evil.example",
            "127.0.0.1.evil.example:10099",
            "localhost.evil.example:10099",
            "evil.example:10099@127.0.0.1:10099",
            // right name, wrong or missing port
            "127.0.0.1",
            "localhost",
            "[::1]",
            "127.0.0.1:80",
            "127.0.0.1:10098",
            "localhost:100990",
            // near misses
            "localhost.:10099",
            "::1:10099",
            "[::1]10099",
            "127.1:10099",
            "0.0.0.0:10099",
            "100.64.1.2:10099",
            " 127.0.0.1:10099",
            "127.0.0.1:10099/",
            "",
        ] {
            assert!(!a.allows(bad), "{bad:?}");
        }
    }

    #[test]
    fn bind_addresses_are_allowed_v6_in_brackets() {
        let a = hosts(&["127.0.0.1", "100.64.1.2", "fd7a:115c:a1e0:0:0:0:0:1"], 10099, &[]);
        assert!(a.allows("100.64.1.2:10099"));
        assert!(a.allows("[fd7a:115c:a1e0::1]:10099"));
        assert!(a.allows("[FD7A:115C:A1E0::1]:10099"));
        assert!(!a.allows("fd7a:115c:a1e0::1:10099"));
        assert!(!a.allows("100.64.1.3:10099"));
        // loopback names stay even when loopback isn't in the list
        assert!(hosts(&["100.64.1.2"], 10099, &[]).allows("localhost:10099"));
    }

    #[test]
    fn wildcard_binds_add_no_names() {
        for bind in ["0.0.0.0", "::"] {
            let a = hosts(&[bind], 10099, &[]);
            assert!(a.allows("127.0.0.1:10099"));
            for bad in ["0.0.0.0:10099", "[::]:10099", "192.168.1.5:10099", "myhost.example:10099"] {
                assert!(!a.allows(bad), "{bind} {bad}");
            }
            // the names that reach the machine have to be listed
            let a = hosts(&[bind], 10099, &["myhost.example", "192.168.1.5"]);
            assert!(a.allows("myhost.example:10099") && a.allows("192.168.1.5:10099"));
        }
    }

    #[test]
    fn allowed_hosts_entries() {
        let a = hosts(&["127.0.0.1"], 10099, &["MyHost.Example", " [fd00::2] ", "fd00::3", "fwd.example:8443", ""]);
        assert!(a.allows("myhost.example:10099"));
        assert!(a.allows("MYHOST.example:10099"));
        assert!(!a.allows("myhost.example"));
        assert!(!a.allows("myhost.example:8443"));
        assert!(a.allows("[fd00::2]:10099"));
        assert!(a.allows("[fd00::3]:10099"));
        // an entry with a port is that exact host:port
        assert!(a.allows("fwd.example:8443"));
        assert!(!a.allows("fwd.example:10099"));
        assert!(!a.allows(":10099"));
    }

    #[test]
    fn portless_host_only_on_port_80() {
        let a = hosts(&["127.0.0.1", "100.64.1.2"], 80, &["myhost.example"]);
        for ok in ["127.0.0.1", "localhost", "[::1]", "100.64.1.2", "myhost.example", "127.0.0.1:80"] {
            assert!(a.allows(ok), "{ok}");
        }
        assert!(!a.allows("evil.example"));
        assert!(!hosts(&["127.0.0.1"], 8080, &[]).allows("127.0.0.1"));
    }

    #[test]
    fn origins() {
        let a = hosts(&["127.0.0.1"], 10099, &[]);
        assert!(a.allows_origin("http://127.0.0.1:10099"));
        assert!(a.allows_origin("HTTP://LocalHost:10099"));
        for bad in [
            "https://127.0.0.1:10099",
            "http://127.0.0.1:3000",
            "http://evil.example:10099",
            "http://127.0.0.1:10099/",
            "null",
            "",
        ] {
            assert!(!a.allows_origin(bad), "{bad}");
        }
    }

    const HOST: &str = "127.0.0.1:10099";

    fn facts<'a>(method: &'a Method) -> Facts<'a> {
        Facts { method: Some(method), hosts: vec![HOST], ..Default::default() }
    }

    fn status(f: &Facts) -> u16 {
        match check(&hosts(&["127.0.0.1"], 10099, &[]), f) {
            Ok(()) => 200,
            Err(r) => r.status,
        }
    }

    #[test]
    fn host_is_checked_on_every_method_and_first() {
        for method in [Method::Get, Method::Head, Method::Post, Method::Delete, Method::Options] {
            // missing, wrong, or more than one
            for bad in [vec![], vec!["evil.example:10099"], vec![HOST, HOST], vec![HOST, "evil.example:10099"]] {
                let f = Facts { hosts: bad.clone(), has_marker: true, ..facts(&method) };
                assert_eq!(check(&hosts(&["127.0.0.1"], 10099, &[]), &f), Err(BAD_HOST), "{method} {bad:?}");
            }
        }
        assert_eq!(BAD_HOST.status, 421);
        // surrounding whitespace in the header value is not part of the name
        assert_eq!(status(&Facts { hosts: vec![" 127.0.0.1:10099 "], ..facts(&Method::Get) }), 200);
    }

    #[test]
    fn only_get_head_post_delete_are_routed() {
        assert_eq!(status(&facts(&Method::Get)), 200);
        assert_eq!(status(&facts(&Method::Head)), 200);
        for method in [Method::Options, Method::Put, Method::Patch, Method::Trace, Method::Connect] {
            let f = Facts { has_marker: true, ..facts(&method) };
            assert_eq!(status(&f), 405, "{method}");
        }
        assert_eq!(status(&Facts { method: None, hosts: vec![HOST], ..Default::default() }), 405);
    }

    #[test]
    fn sec_fetch_site_values() {
        for method in [Method::Get, Method::Post, Method::Delete] {
            let with = |site: Option<&'static str>| {
                status(&Facts { sec_fetch_site: site, has_marker: true, ..facts(&method) })
            };
            assert_eq!(with(None), 200, "{method}");
            assert_eq!(with(Some("same-origin")), 200, "{method}");
            assert_eq!(with(Some("none")), 200, "{method}");
            assert_eq!(with(Some("Same-Origin")), 200, "{method}");
            assert_eq!(with(Some("cross-site")), 403, "{method}");
            assert_eq!(with(Some("same-site")), 403, "{method}");
            assert_eq!(with(Some("CROSS-SITE")), 403, "{method}");
            // anything unrecognized is refused, not waved through
            assert_eq!(with(Some("")), 403, "{method}");
            assert_eq!(with(Some("something-new")), 403, "{method}");
        }
        let f = Facts { sec_fetch_site: Some("cross-site"), ..facts(&Method::Get) };
        assert_eq!(check(&hosts(&[], 10099, &[]), &f), Err(CROSS_SITE));
    }

    #[test]
    fn posts_and_deletes_need_the_marker_header() {
        for method in [Method::Post, Method::Delete] {
            assert_eq!(check(&hosts(&[], 10099, &[]), &facts(&method)), Err(NO_MARKER), "{method}");
            assert_eq!(status(&Facts { has_marker: true, ..facts(&method) }), 200, "{method}");
            // even when the browser says it's a hub page asking
            let f = Facts { sec_fetch_site: Some("same-origin"), origin: Some("http://127.0.0.1:10099"), ..facts(&method) };
            assert_eq!(status(&f), 403, "{method}");
        }
        // reading needs no marker
        assert_eq!(status(&facts(&Method::Get)), 200);
        assert_eq!(NO_MARKER.status, 403);
    }

    #[test]
    fn a_present_origin_must_be_the_hubs_own() {
        for method in [Method::Post, Method::Delete] {
            let with = |origin: &'static str| status(&Facts { origin: Some(origin), has_marker: true, ..facts(&method) });
            assert_eq!(with("http://127.0.0.1:10099"), 200);
            assert_eq!(with("http://localhost:10099"), 200);
            assert_eq!(with("http://127.0.0.1:3000"), 403);
            assert_eq!(with("http://evil.example:10099"), 403);
            assert_eq!(with("null"), 403);
        }
        // not looked at for reads (a GET can't change anything, and can't be
        // read cross-origin without CORS headers the hub never sends)
        assert_eq!(status(&Facts { origin: Some("http://evil.example"), ..facts(&Method::Get) }), 200);
    }

    #[test]
    fn refusals_are_fixed_text() {
        for r in [BAD_HOST, BAD_METHOD, CROSS_SITE, NO_MARKER, BAD_ORIGIN] {
            assert!(r.message.starts_with("pr-loop hub: ") && r.message.ends_with('\n'));
            assert!(!r.message.contains('<'));
        }
    }
}
