// `pr-loop hub`: the single long-running process. Fixed port, no separate
// `pr-loop web` processes to babysit.
//
// Any `pr-loop` invocation (any subcommand, plus the bare wait modes) pings
// `POST /api/register` on this fixed port right after it resolves its PR
// context — see `notify_register` below, called from `main.rs`. The hub
// keeps an in-process tracker (poll thread + cached state, from `crate::web`)
// per PR that's pinged it within `FRESHNESS_WINDOW`, and tears trackers down
// once they go stale. There's no discovery step and no proxying: the hub
// *is* the server for every tracked PR.
//
// A tracker can also spring up purely from a browser visit: if you load
// `/pr/<owner>/<repo>/<pr>/` (or any sub-path under it) for a PR nobody has
// registered, that request itself is treated as "someone cares about this"
// and a tracker is created on the spot — see the per-PR route handling in
// `handle()`. Every request through an existing tracker (page loads, the
// `/api/state` poll, etc.) also refreshes its `last_seen`, so a PR stays
// tracked for as long as a tab is open on it even if no `pr-loop` command is
// ever run against it.
//
//   - Root `/` renders a chooser page listing all currently tracked PRs,
//     each link going to `/pr/<owner>/<repo>/<pr>/`.
//   - `/pr/<owner>/<repo>/<pr>/<rest>` is served in-process by that PR's
//     tracker.
//
//   - `/inbox` is a page showing the GitHub inbox: the list kept by the
//     inbox poller, a thread the hub runs when `[inbox]` is enabled in config
//     and which is otherwise independent of everything above (see
//     `crate::inbox`). The page draws what `GET /api/inbox` returns, and its
//     refresh button uses `POST /api/inbox/refresh`, which asks the poller to
//     poll now. All three answer this machine only (see `is_this_machine`):
//     the inbox is your private notifications, and unlike the PR pages it is
//     never served beyond this machine, whatever addresses the hub binds.
//   - `GET /api/nav` feeds the strip at the top of every page (`web::HUB_NAV`):
//     how many PRs are tracked, and, for this machine only, the inbox counts.
//   - `GET /api/hub` says whether the binary has been rebuilt since the hub
//     started, and which run of the hub is answering, for the inbox page's
//     restart / reload pill (the PR pages get the same from their state).
//
// Use one stable URL (http://127.0.0.1:10099/) as your bookmark and never
// chase per-PR processes or ports. With a Tailscale bind address added in
// config, the same URL works from your phone.
//
// Every request is checked by `crate::hub_guard` before any of the routing
// above: the `Host` it's addressed to, where the browser says it came from,
// and, for anything that changes state, the `X-Pr-Loop` header. See that
// file for what each check is for. One consequence for the "tracker from a
// browser visit" behavior: a page on another site can't trigger it (an
// `<img>` or a link pointing at a PR path is refused by the `Sec-Fetch-Site`
// check) in browsers that send that header to the hub, which is all current
// ones on loopback. On a non-loopback bind over plain http browsers don't
// send it, so there another site can still make the hub start tracking (that
// is, polling, read-only) a PR of its choosing. It can't read anything back.

use crate::github::PrContext;
use crate::hub_guard::{self, AllowedHosts};
use crate::inbox::poller::{self, RefreshHandle, RefreshOutcome};
use crate::web::{self, PeerInfo, RequestContext, Shared};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Method, Response, Server};

const LAUNCHD_LABEL: &str = "local.pr-loop.hub";

/// How long a tracker survives without a fresh `/api/register` ping before
/// the hub tears it down. "Recently active" per the design: any `pr-loop`
/// invocation (not just long waits) counts, and a wait loop re-pings well
/// inside this window (see `main.rs`), so a PR stays tracked for as long as
/// you're actually working on it.
const FRESHNESS_WINDOW: Duration = Duration::from_secs(10 * 60);
/// How often the reaper sweeps for stale trackers.
const REAP_INTERVAL: Duration = Duration::from_secs(30);

type PrKey = (String, String, u64);

pub fn run(binds: &[String], port: u16, cfg: &crate::config::Config) -> Result<()> {
    let bind_list: Vec<String> = if binds.is_empty() {
        vec![crate::config::DEFAULT_BIND.to_string()]
    } else {
        binds.to_vec()
    };

    let mut listeners = Vec::with_capacity(bind_list.len());
    for bind in &bind_list {
        let addr = parse_socket_addr(bind, port)?;
        let listener = TcpListener::bind(addr)
            .with_context(|| format!("bind {}", addr))?;
        listeners.push((bind.clone(), listener));
    }

    let allowed_hosts = AllowedHosts::new(&bind_list, port, &cfg.hub_allowed_hosts());
    if bind_list.iter().any(|b| b.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_unspecified())) {
        eprintln!(
            "pr-loop hub: bound to a wildcard address; requests are only answered when addressed to \
a loopback name or a name listed in [hub] allowed_hosts"
        );
    }

    let shared = Arc::new(HubShared {
        trackers: Mutex::new(HashMap::new()),
        allowed_hosts,
        spawn_tracker: web::spawn_tracker,
        update_available: Arc::new(AtomicBool::new(false)),
        server_instance_id: new_server_instance_id(),
        inbox: start_inbox(cfg),
        inbox_cache: if cfg.inbox_enabled() { crate::inbox::cache_path(cfg) } else { None },
        inbox_refresh_wait: INBOX_REFRESH_WAIT,
    });

    // Watch our own binary for rebuilds. Canonicalize so we follow symlinks
    // (e.g., ~/.dotfiles/bin/pr-loop → target/release/pr-loop) and watch the
    // file `cargo build` actually rewrites. Best-effort — if any of this
    // fails we just skip the thread. This now covers the whole hub (there's
    // no per-PR process left to restart individually).
    if let Some((exe, mtime)) = std::env::current_exe()
        .ok()
        .and_then(|p| p.canonicalize().ok())
        .and_then(|p| std::fs::metadata(&p).and_then(|m| m.modified()).ok().map(|m| (p, m)))
    {
        eprintln!("pr-loop hub: watching binary for rebuilds at {}", exe.display());
        let update_available = Arc::clone(&shared.update_available);
        thread::spawn(move || web::watch_binary_mtime(exe, mtime, update_available));
    } else {
        eprintln!("pr-loop hub: could not resolve binary path — restart detection disabled");
    }

    // Reaper: drop trackers nobody has pinged in a while.
    let shared_reap = Arc::clone(&shared);
    thread::spawn(move || reap_loop(shared_reap));

    let mut handles = Vec::new();
    for (bind, listener) in listeners {
        let server = Server::from_listener(listener, None)
            .map_err(|e| anyhow::anyhow!("Failed to create HTTP server on {}: {}", bind, e))?;
        eprintln!("pr-loop hub: listening on http://{}:{}/", bind, port);
        let shared = Arc::clone(&shared);
        handles.push(thread::spawn(move || {
            for request in server.incoming_requests() {
                if let Err(e) = handle(request, &shared) {
                    eprintln!("hub: request error: {}", e);
                }
            }
        }));
    }

    for h in handles {
        let _ = h.join();
    }
    Ok(())
}

fn parse_socket_addr(host: &str, port: u16) -> Result<SocketAddr> {
    let s = format!("{}:{}", host, port);
    s.parse::<SocketAddr>()
        .with_context(|| format!("parse bind address {}", s))
}

/// A value that's different every time the hub process starts, including
/// across `exec()`-based restarts (which keep the same PID) — used so a
/// browser tab that loaded its page from a since-restarted process can tell
/// its in-memory JS is now stale and prompt for a reload. Doesn't need to be
/// unguessable, just distinct per run.
fn new_server_instance_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{}", std::process::id(), nanos)
}

struct HubShared {
    trackers: Mutex<HashMap<PrKey, Arc<Shared>>>,
    /// The `Host` values this hub answers to (see `crate::hub_guard`).
    allowed_hosts: AllowedHosts,
    /// How a tracker for a newly seen PR is made: `web::spawn_tracker`,
    /// except in tests, which mustn't start polling GitHub.
    spawn_tracker: fn(PrContext, PathBuf, Option<u32>) -> Arc<Shared>,
    update_available: Arc<AtomicBool>,
    server_instance_id: String,
    /// The inbox poller's doorbell, when `[inbox]` is enabled.
    inbox: Option<Arc<RefreshHandle>>,
    /// The inbox cache file, when `[inbox]` is enabled (even if the poller
    /// couldn't start: its error file sits beside this path).
    inbox_cache: Option<PathBuf>,
    /// How long a refresh request may wait for the poll to finish.
    inbox_refresh_wait: Duration,
}

/// Starts the GitHub inbox poller thread (see `crate::inbox`) if the config
/// asks for it. A config it can't run with is reported, here and in the
/// inbox's error file (so the status line shows it), and the hub carries on
/// without an inbox.
fn start_inbox(cfg: &crate::config::Config) -> Option<Arc<RefreshHandle>> {
    if !cfg.inbox_enabled() {
        return None;
    }
    let started = poller::Settings::from_config(cfg).and_then(|settings| {
        let client = crate::inbox::client::RealInboxClient::new()?;
        Ok((settings, client))
    });
    match started {
        Ok((settings, client)) => {
            eprintln!("pr-loop hub: keeping the GitHub inbox in {}", settings.cache_path.display());
            let handle = Arc::new(RefreshHandle::default());
            let for_thread = Arc::clone(&handle);
            thread::spawn(move || poller::run(Arc::new(client), settings, for_thread));
            Some(handle)
        }
        Err(e) => {
            eprintln!("pr-loop hub: inbox not started: {:#}", e);
            if let Some(path) = crate::inbox::cache_path(cfg) {
                let _ = std::fs::write(crate::inbox::error_path(&path), format!("{:#}\n", e));
            }
            None
        }
    }
}

/// Header every POST (and DELETE) to the hub must carry, `/api/inbox/refresh`
/// included; `hub_guard` enforces it before routing. A web page in a browser
/// on this machine can make the browser POST to 127.0.0.1, but not with a
/// custom header (that needs a CORS preflight, which the hub never grants).
pub const INBOX_REFRESH_HEADER: &str = hub_guard::MARKER_HEADER;
/// How long the hub lets a refresh request wait for the poll to finish.
const INBOX_REFRESH_WAIT: Duration = Duration::from_secs(90);
/// How long `pr-loop inbox refresh` waits for the hub's answer.
pub const INBOX_REFRESH_CLIENT_TIMEOUT: Duration = Duration::from_secs(100);

/// Whether a request came from this machine (a loopback peer).
///
/// The hub may also be bound to other addresses (a Tailscale IP, say, so the
/// PR pages work from a phone). The inbox is different from the PR pages: it
/// is your private GitHub notifications, across every repo you can see, so
/// the inbox routes answer loopback peers only, whatever the hub is bound to.
/// A peer that can't be determined is treated as not this machine.
///
/// (Something on this machine that forwards outside requests to the hub, a
/// reverse proxy for instance, makes them look local. Don't put one in front
/// of the hub if you rely on this.)
fn is_this_machine(peer: Option<std::net::IpAddr>) -> bool {
    peer.is_some_and(|ip| ip.to_canonical().is_loopback())
}

/// What a request for the inbox from another machine is told.
const INBOX_LOCAL_ONLY: &str = "The inbox holds your private GitHub notifications, so the hub only shows it \
to the machine it runs on, even though PR pages are served on every address the hub listens on. \
Open the inbox in a browser on that machine instead.";

/// The JSON the inbox API routes answer another machine with (status 403).
fn inbox_local_only_json() -> String {
    serde_json::json!({ "status": "forbidden", "error": INBOX_LOCAL_ONLY }).to_string()
}

/// The page `/inbox` answers another machine with (status 403).
fn render_inbox_local_only_page() -> String {
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1"><title>pr-loop hub</title>
<style>
body {{ font: 14px -apple-system, BlinkMacSystemFont, sans-serif;
       max-width: 480px; margin: 0 auto; padding: 0 16px; color: #1f2328; }}
h1 {{ font-size: 18px; margin-top: 48px; }}
</style></head><body>
{nav}
<h1>The inbox is only shown on this hub's own machine</h1>
<p id="local-only">{why}</p>
</body></html>"#,
        nav = web::HUB_NAV,
        why = esc(INBOX_LOCAL_ONLY),
    )
}

/// Whether a request to `/api/inbox/refresh` may trigger a poll; if not, the
/// status and body to refuse it with. Like the rest of the inbox, it only
/// listens to this machine. It answers with whether the poll worked and
/// nothing else. (That a POST carries the `X-Pr-Loop` header was already
/// checked, for this route as for every other, by `hub_guard`.)
fn inbox_refresh_gate(
    method: &Method,
    peer: Option<std::net::IpAddr>,
    is_enabled: bool,
) -> std::result::Result<(), (u16, String)> {
    if !is_this_machine(peer) {
        return Err((403, inbox_local_only_json()));
    }
    if *method != Method::Post {
        return Err((405, r#"{"status":"method not allowed"}"#.to_string()));
    }
    if !is_enabled {
        return Err((404, r#"{"status":"disabled"}"#.to_string()));
    }
    Ok(())
}

fn refresh_outcome_response(outcome: RefreshOutcome) -> (u16, &'static str) {
    match outcome {
        RefreshOutcome::Refreshed => (200, r#"{"status":"ok"}"#),
        RefreshOutcome::Failed => (502, r#"{"status":"failed"}"#),
        RefreshOutcome::TimedOut => (504, r#"{"status":"timeout"}"#),
    }
}

fn handle_inbox_refresh(request: tiny_http::Request, shared: &Arc<HubShared>) -> Result<()> {
    let peer = request.remote_addr().map(|a| a.ip());
    if let Err((status, body)) = inbox_refresh_gate(request.method(), peer, shared.inbox.is_some()) {
        return respond_json(request, &body, status);
    }
    let Some(handle) = shared.inbox.clone() else { unreachable!("the gate checked") };
    let wait = shared.inbox_refresh_wait;
    // The poll can take a while, and this listener handles one request at a
    // time: wait for it on a thread of its own.
    thread::spawn(move || {
        let (status, body) = refresh_outcome_response(handle.refresh(wait));
        let _ = respond_json(request, body, status);
    });
    Ok(())
}

/// `GET /api/inbox`: status and body. The body is the inbox exactly as
/// `pr-loop inbox --json` prints it (`inbox::view::to_json`), which is what
/// the `/inbox` page draws. Before the first successful poll there is no
/// cache; that reads as an empty list with `fetchedAt` 0 (and the error, if
/// polls are failing).
fn inbox_json_response(peer: Option<std::net::IpAddr>, cache_path: Option<&Path>) -> (u16, String) {
    if !is_this_machine(peer) {
        return (403, inbox_local_only_json());
    }
    let Some(path) = cache_path else {
        return (404, r#"{"status":"disabled"}"#.to_string());
    };
    let cache = crate::inbox::read_cache(path).unwrap_or_default();
    let error = std::fs::read_to_string(crate::inbox::error_path(path)).ok();
    (200, crate::inbox::view::to_json(&cache, error.as_deref()))
}

/// `GET /api/nav`: what the strip at the top of every page shows. `inbox` is
/// null when the hub isn't keeping one (no link), an empty object for a
/// viewer on another machine (a plain link: the counts are part of the inbox,
/// and following the link explains why it isn't shown there), and the counts
/// for this machine.
fn nav_json(shared: &HubShared, peer: Option<std::net::IpAddr>) -> String {
    let prs = shared.trackers.lock().unwrap().len();
    let inbox = shared.inbox_cache.as_deref().map(|path| {
        if !is_this_machine(peer) {
            return serde_json::json!({});
        }
        let cache = crate::inbox::read_cache(path).unwrap_or_default();
        serde_json::json!({
            "threads": cache.threads.len(),
            "reviews": cache.reviews.len(),
            "error": crate::inbox::error_path(path).exists(),
        })
    });
    serde_json::json!({ "prs": prs, "inbox": inbox }).to_string()
}

/// `GET /api/hub`: whether the binary has been rebuilt since this hub started
/// (so a restart would pick it up), and this run's instance id (so a page can
/// tell the hub restarted since it loaded).
fn hub_json(shared: &HubShared) -> String {
    serde_json::json!({
        "updateAvailable": shared.update_available.load(Ordering::Relaxed),
        "instance": shared.server_instance_id,
    })
    .to_string()
}

const INBOX_HTML: &str = include_str!("web/inbox.html");

/// `GET /inbox`: status and page. The page itself holds nothing from the
/// inbox (it fetches `/api/inbox`), but another machine gets the explanation
/// rather than a page that can only fail.
fn inbox_page_response(peer: Option<std::net::IpAddr>) -> (u16, String) {
    if !is_this_machine(peer) {
        return (403, render_inbox_local_only_page());
    }
    (200, INBOX_HTML.replace(web::HUB_NAV_PLACEHOLDER, web::HUB_NAV))
}

/// How a `pr-loop inbox refresh` went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboxRefresh {
    Refreshed,
    /// The hub polled and the poll failed (the inbox's error file says why).
    Failed,
    TimedOut,
    /// The hub is running without `[inbox] enabled = true`.
    Disabled,
    Unreachable(String),
}

/// Asks the hub on this machine to poll the inbox now, and waits for it.
pub fn request_inbox_refresh(port: u16, timeout: Duration) -> InboxRefresh {
    let url = format!("http://127.0.0.1:{}/api/inbox/refresh", port);
    let sent = reqwest::blocking::Client::builder()
        .timeout(timeout)
        .build()
        .and_then(|client| client.post(&url).header(INBOX_REFRESH_HEADER, "1").send());
    match sent {
        Ok(response) => match response.status().as_u16() {
            200 => InboxRefresh::Refreshed,
            502 => InboxRefresh::Failed,
            504 => InboxRefresh::TimedOut,
            // an older hub (no such route) answers 404 too
            404 => InboxRefresh::Disabled,
            other => InboxRefresh::Unreachable(format!("unexpected HTTP {}", other)),
        },
        Err(e) if e.is_timeout() => InboxRefresh::TimedOut,
        Err(e) => InboxRefresh::Unreachable(e.without_url().to_string()),
    }
}

/// Periodically drop trackers that haven't been re-registered recently, or
/// that we've learned are merged. Merged is permanent (unlike closed, which
/// can be reopened), so it evicts regardless of how recently the PR was
/// pinged — there's nothing left to track.
fn reap_loop(shared: Arc<HubShared>) {
    loop {
        thread::sleep(REAP_INTERVAL);
        let now = Instant::now();
        let mut trackers = shared.trackers.lock().unwrap();
        trackers.retain(|_, t| {
            let fresh = now.duration_since(*t.last_seen.lock().unwrap()) < FRESHNESS_WINDOW;
            let keep = fresh && !t.is_merged();
            if !keep {
                t.request_stop();
            }
            keep
        });
    }
}

/// Snapshot every currently-tracked PR as `PeerInfo`, optionally excluding
/// one (for the in-page "N other pr-loops" widget, which excludes self).
fn snapshot_peers(shared: &HubShared, exclude: Option<&PrKey>) -> Vec<PeerInfo> {
    let trackers = shared.trackers.lock().unwrap();
    let mut peers: Vec<PeerInfo> = trackers
        .iter()
        .filter(|(k, _)| Some(*k) != exclude)
        .map(|(_, t)| web::peer_info(t))
        .collect();
    peers.sort_by(|a, b| {
        a.pr_owner
            .cmp(&b.pr_owner)
            .then_with(|| a.pr_repo.cmp(&b.pr_repo))
            .then_with(|| a.pr_number.cmp(&b.pr_number))
    });
    peers
}

#[derive(serde::Deserialize)]
struct RegisterReq {
    owner: String,
    repo: String,
    pr_number: u64,
    checkout_path: String,
    /// `CLAUDE_PID` from the registering process's environment, if it was
    /// run under Claude Code — see `web::Shared::claude_pid`.
    #[serde(default)]
    claude_pid: Option<u32>,
}

fn handle(mut request: tiny_http::Request, shared: &Arc<HubShared>) -> Result<()> {
    // Before anything else, and before any tracker is created or touched.
    if let Err(refusal) = hub_guard::check_request(&shared.allowed_hosts, &request) {
        return hub_guard::refuse(request, refusal);
    }

    let method = request.method().clone();
    let raw_url = request.url().to_string();
    let path = raw_url.split('?').next().unwrap_or("").to_string();

    if method == Method::Post && path == "/api/register" {
        let mut body_bytes = Vec::new();
        request
            .as_reader()
            .read_to_end(&mut body_bytes)
            .context("read register body")?;
        return match serde_json::from_slice::<RegisterReq>(&body_bytes) {
            Ok(req) => {
                register(shared, req);
                respond_json(request, "{}", 200)
            }
            Err(e) => respond_json(
                request,
                &format!("{{\"error\":\"invalid JSON: {}\"}}", e),
                400,
            ),
        };
    }

    if path == "/api/inbox/refresh" {
        return handle_inbox_refresh(request, shared);
    }
    let peer = request.remote_addr().map(|a| a.ip());
    if method == Method::Get && path == "/api/inbox" {
        let (status, body) = inbox_json_response(peer, shared.inbox_cache.as_deref());
        return respond_json(request, &body, status);
    }
    if method == Method::Get && (path == "/inbox" || path == "/inbox/") {
        let (status, body) = inbox_page_response(peer);
        let resp = Response::from_string(body)
            .with_status_code(status)
            .with_header(content_type("text/html; charset=utf-8"))
            .with_header(no_store());
        return request.respond(resp).map_err(|e| anyhow::anyhow!("respond: {}", e));
    }
    if method == Method::Get && path == "/api/nav" {
        return respond_json(request, &nav_json(shared, peer), 200);
    }
    if method == Method::Get && path == "/api/hub" {
        return respond_json(request, &hub_json(shared), 200);
    }

    // Restart the whole hub (re-exec), e.g. after a rebuild. The same action
    // the per-PR pages offer, available from the root page too.
    if method == Method::Post && path == "/api/restart" {
        #[cfg(unix)]
        {
            thread::spawn(web::restart_self);
            return respond_json(request, "{}", 200);
        }
        #[cfg(not(unix))]
        {
            return respond_json(request, r#"{"error":"restart is only supported on Unix"}"#, 501);
        }
    }

    // Root page — always the chooser.
    if method == Method::Get && path == "/" {
        return serve_root(request, shared);
    }

    // Per-PR routes: /pr/<owner>/<repo>/<pr>/<rest>
    if let Some(pr) = parse_pr_path(&path) {
        // Only redirect-to-trailing-slash for the bare PR root like
        // `/pr/owner/repo/1` (no rest). Sub-paths like
        // `/pr/owner/repo/1/api/state` proxy as-is.
        if pr.rest.is_empty() && !pr.has_trailing_slash {
            let loc = format!(
                "/pr/{}/{}/{}/{}",
                pr.owner,
                pr.repo,
                pr.pr_number,
                pr.query(&raw_url)
            );
            return respond_redirect(request, 301, &loc);
        }

        let key = (pr.owner.clone(), pr.repo.clone(), pr.pr_number);
        let tracker = get_or_create_tracker(shared, &key, &pr);
        // Any request through a tracker — a page load, `/api/state` polling,
        // whatever — counts as "someone cares about this PR right now",
        // same as a `pr-loop` invocation's register ping.
        *tracker.last_seen.lock().unwrap() = Instant::now();

        let peers = snapshot_peers(shared, Some(&key));
        let ctx = RequestContext {
            update_available: shared.update_available.load(Ordering::Relaxed),
            peers: &peers,
            server_instance_id: &shared.server_instance_id,
        };
        let sub_path = format!("/{}", pr.rest);
        return web::handle_request(request, &sub_path, &tracker, &ctx);
    }

    let resp = Response::from_string("not found")
        .with_status_code(404)
        .with_header(content_type("text/plain"));
    request
        .respond(resp)
        .map_err(|e| anyhow::anyhow!("respond: {}", e))
}

/// Create or refresh a tracker from a `/api/register` ping.
fn register(shared: &Arc<HubShared>, req: RegisterReq) {
    let key = (req.owner.clone(), req.repo.clone(), req.pr_number);
    let mut trackers = shared.trackers.lock().unwrap();
    match trackers.get(&key) {
        Some(t) => {
            *t.checkout_path.lock().unwrap() = PathBuf::from(&req.checkout_path);
            *t.claude_pid.lock().unwrap() = req.claude_pid;
            *t.last_seen.lock().unwrap() = Instant::now();
        }
        None => {
            let pr_context = PrContext {
                owner: req.owner,
                repo: req.repo,
                pr_number: req.pr_number,
            };
            eprintln!(
                "pr-loop hub: now tracking {}/{} #{}",
                pr_context.owner, pr_context.repo, pr_context.pr_number
            );
            let tracker = (shared.spawn_tracker)(
                pr_context,
                PathBuf::from(&req.checkout_path),
                req.claude_pid,
            );
            trackers.insert(key, tracker);
        }
    }
}

/// Return the tracker for `key`, spawning one on the spot if nobody has
/// registered it yet. A direct page load is itself a signal that someone
/// cares about this PR — no reason to make them go run a `pr-loop` command
/// first just to get the hub to notice.
fn get_or_create_tracker(shared: &Arc<HubShared>, key: &PrKey, pr: &PrRoute) -> Arc<Shared> {
    let mut trackers = shared.trackers.lock().unwrap();
    trackers
        .entry(key.clone())
        .or_insert_with(|| {
            eprintln!(
                "pr-loop hub: now tracking {}/{} #{} (from browser)",
                pr.owner, pr.repo, pr.pr_number
            );
            let pr_context = PrContext {
                owner: pr.owner.clone(),
                repo: pr.repo.clone(),
                pr_number: pr.pr_number,
            };
            // No real checkout path or Claude PID to offer — the git-ref
            // and cc_status lookups that would use them already fail soft.
            (shared.spawn_tracker)(pr_context, PathBuf::new(), None)
        })
        .clone()
}

fn respond_json(request: tiny_http::Request, body: &str, status: u16) -> Result<()> {
    let resp = Response::from_string(body.to_string())
        .with_status_code(status)
        .with_header(content_type("application/json"))
        .with_header(no_store());
    request
        .respond(resp)
        .map_err(|e| anyhow::anyhow!("respond: {}", e))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrRoute {
    pub owner: String,
    pub repo: String,
    pub pr_number: u64,
    /// The rest of the path after `/pr/<owner>/<repo>/<pr>/`, without the
    /// leading slash. Empty if the request is for the root of the instance.
    pub rest: String,
    pub has_trailing_slash: bool,
}

impl PrRoute {
    fn query<'a>(&self, raw_url: &'a str) -> &'a str {
        match raw_url.find('?') {
            Some(i) => &raw_url[i..],
            None => "",
        }
    }
}

/// Parse a request path of the form `/pr/<owner>/<repo>/<pr>[/<rest>]`.
/// Returns None if the path doesn't match the expected shape.
pub fn parse_pr_path(path: &str) -> Option<PrRoute> {
    let stripped = path.strip_prefix("/pr/")?;
    let mut parts = stripped.splitn(4, '/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    let pr_str = parts.next()?;
    if owner.is_empty() || repo.is_empty() || pr_str.is_empty() {
        return None;
    }
    let pr_number: u64 = pr_str.parse().ok()?;
    let (rest, has_trailing_slash) = match parts.next() {
        // `/pr/a/b/1/` → rest "", had the trailing slash
        Some("") => (String::new(), true),
        Some(r) => (r.to_string(), r.ends_with('/')),
        None => (String::new(), false),
    };
    Some(PrRoute {
        owner: owner.to_string(),
        repo: repo.to_string(),
        pr_number,
        rest,
        has_trailing_slash,
    })
}

fn respond_redirect(request: tiny_http::Request, code: u16, location: &str) -> Result<()> {
    let resp = Response::from_string("")
        .with_status_code(code)
        .with_header(Header::from_bytes(&b"Location"[..], location.as_bytes()).unwrap());
    request
        .respond(resp)
        .map_err(|e| anyhow::anyhow!("respond: {}", e))
}

fn serve_root(request: tiny_http::Request, shared: &Arc<HubShared>) -> Result<()> {
    let peers = snapshot_peers(shared, None);
    let update_available = shared.update_available.load(Ordering::Relaxed);
    let body = if peers.is_empty() {
        render_none_page(update_available)
    } else {
        render_chooser_page(&peers, update_available)
    };
    let resp = Response::from_string(body).with_header(content_type("text/html; charset=utf-8"));
    request
        .respond(resp)
        .map_err(|e| anyhow::anyhow!("respond: {}", e))
}

fn content_type(v: &str) -> Header {
    Header::from_bytes(&b"Content-Type"[..], v.as_bytes()).unwrap()
}

fn no_store() -> Header {
    Header::from_bytes(&b"Cache-Control"[..], &b"no-store"[..]).unwrap()
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// A "restart the hub" button for the root page. It's always there; when the
/// binary has been rebuilt it's highlighted and says so. After the POST it
/// waits for the re-exec'd hub to answer again, then reloads.
fn restart_control(update_available: bool) -> String {
    let (class, label) = if update_available {
        ("restart updated", "pr-loop updated — restart hub")
    } else {
        ("restart", "Restart hub")
    };
    format!(
        r#"<div class="restart-row"><button class="{class}" id="restart">{label}</button></div>
<script>
document.getElementById('restart').addEventListener('click', async (e) => {{
  const b = e.currentTarget;
  b.disabled = true;
  b.textContent = 'Restarting…';
  try {{ await fetch('/api/restart', {{ method: 'POST', headers: {{ 'X-Pr-Loop': '1' }} }}); }} catch (_) {{}}
  for (let i = 0; i < 40; i++) {{
    await new Promise((r) => setTimeout(r, 500));
    try {{ if ((await fetch('/', {{ cache: 'no-store' }})).ok) break; }} catch (_) {{}}
  }}
  location.reload();
}});
</script>"#
    )
}

const RESTART_CSS: &str = "#hub-nav { margin: 0 -16px 12px; }
.restart-row { text-align: right; margin-bottom: 12px; }
.restart { font: inherit; font-size: 12px; padding: 3px 10px; border-radius: 12px;
           border: 1px solid #d0d7de; background: #f6f8fa; color: #1f2328; cursor: pointer; }
.restart:hover:not(:disabled) { border-color: #0969da; }
.restart.updated { background: #ddf4ff; border-color: #0969da; color: #0969da; font-weight: 600; }
.restart:disabled { opacity: 0.6; cursor: default; }";

fn render_none_page(update_available: bool) -> String {
    r#"<!doctype html><html><head><meta charset="utf-8"><title>pr-loop hub</title>
<style>
body { font: 14px -apple-system, BlinkMacSystemFont, sans-serif;
       max-width: 480px; margin: 0 auto; padding: 0 16px; color: #1f2328; }
h1 { font-size: 18px; margin-top: 48px; }
code { background: #f6f8fa; padding: 2px 5px; border-radius: 4px; }
{restart_css}
</style></head><body>
{nav}
{restart}
<h1>No recently-active PRs</h1>
<p>Run any <code>pr-loop</code> command in a PR checkout and refresh this page.</p>
</body></html>"#
        .replace("{restart_css}", RESTART_CSS)
        .replace("{nav}", web::HUB_NAV)
        .replace("{restart}", &restart_control(update_available))
}

pub fn render_chooser_page(peers: &[PeerInfo], update_available: bool) -> String {
    let cards = peers
        .iter()
        .map(|p| {
            let title = p.pr_title.as_deref().unwrap_or("");
            let attn = if p.needs_response > 0 {
                format!(
                    r#"<span class="attn">{} need{} reply</span> · "#,
                    p.needs_response,
                    if p.needs_response == 1 { "s" } else { "" }
                )
            } else {
                String::new()
            };
            let href = format!(
                "/pr/{}/{}/{}/",
                esc(&p.pr_owner),
                esc(&p.pr_repo),
                p.pr_number
            );
            format!(
                r#"<a class="peer" href="{href}">
  <div class="pr">{owner}/{repo} #{num}</div>
  <div class="title">{title}</div>
  <div class="meta">{attn}{unresolved} unresolved</div>
</a>"#,
                href = href,
                owner = esc(&p.pr_owner),
                repo = esc(&p.pr_repo),
                num = p.pr_number,
                title = esc(title),
                attn = attn,
                unresolved = p.unresolved_threads,
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><title>pr-loop hub</title>
<style>
body {{ font: 14px -apple-system, BlinkMacSystemFont, sans-serif;
       max-width: 560px; margin: 0 auto; padding: 0 16px; color: #1f2328; }}
h1 {{ font-size: 18px; margin-bottom: 16px; }}
.peer {{ display: block; padding: 12px 14px; border: 1px solid #d0d7de;
         border-radius: 6px; margin-bottom: 10px; text-decoration: none; color: inherit; }}
.peer:hover {{ border-color: #0969da; }}
.pr {{ color: #656d76; font-size: 12px; }}
.title {{ font-weight: 600; margin-top: 2px; }}
.meta {{ margin-top: 4px; font-size: 12px; color: #656d76; }}
.attn {{ color: #cf222e; font-weight: 600; }}
{restart_css}
</style></head><body>
{nav}
{restart}
<h1>Recently active PRs</h1>
{cards}
</body></html>"#,
        restart_css = RESTART_CSS,
        nav = web::HUB_NAV,
        restart = restart_control(update_available),
    )
}

// -- Client-side helpers: any `pr-loop` invocation calls these -------------

/// Best-effort: tell the hub (assumed to be at the configured/default port
/// on 127.0.0.1 — no discovery, per design) that `pr-loop` was just run
/// against this PR from `checkout_path`. Creates the tracker if this is the
/// first ping, or just refreshes its checkout path + freshness clock.
///
/// Also reads `CLAUDE_PID` from our own environment and forwards it, if
/// set — Claude Code sets it on every subprocess it spawns, including the
/// Bash tool's shell, so this is automatic: no flag for the agent to pass,
/// nothing to get wrong by `cd`ing somewhere before running `pr-loop`. See
/// `web::Shared::claude_pid`.
///
/// Returns false if the hub couldn't be reached at all (e.g. not running).
/// Callers must never fail the command over this — it's purely so the web UI
/// picks the PR up; a non-fatal notice is the right response to `false`.
pub fn notify_register(pr_context: &PrContext, checkout_path: &Path) -> bool {
    register_at(crate::config::load().hub_port(), pr_context, checkout_path)
}

fn register_at(port: u16, pr_context: &PrContext, checkout_path: &Path) -> bool {
    let url = format!("http://127.0.0.1:{}/api/register", port);
    let claude_pid: Option<u32> = std::env::var("CLAUDE_PID")
        .ok()
        .and_then(|s| s.parse().ok());
    let body = serde_json::json!({
        "owner": pr_context.owner,
        "repo": pr_context.repo,
        "pr_number": pr_context.pr_number,
        "checkout_path": checkout_path.to_string_lossy(),
        "claude_pid": claude_pid,
    });
    let Ok(client) = reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(500))
        .build()
    else {
        return false;
    };
    client
        .post(&url)
        .header(hub_guard::MARKER_HEADER, "1")
        .json(&body)
        .send()
        .map(|r| r.status().is_success())
        .unwrap_or(false)
}

/// The hub's page for a PR, on the same loopback address `notify_register`
/// assumes the hub is reachable at.
pub fn pr_page_url(port: u16, owner: &str, repo: &str, pr_number: u64) -> String {
    format!("http://127.0.0.1:{}/pr/{}/{}/{}/", port, owner, repo, pr_number)
}

/// Best-effort: if the hub has a tracker for this PR, ask it to refetch from
/// GitHub immediately, so a UI open on it updates right away after e.g.
/// `pr-loop reply`. Silently does nothing if the hub or the tracker isn't up
/// — same "don't fail the command over this" rule as `notify_register`.
pub fn poke(pr_context: &PrContext) -> bool {
    poke_at(crate::config::load().hub_port(), pr_context)
}

fn poke_at(port: u16, pr_context: &PrContext) -> bool {
    let url = format!(
        "http://127.0.0.1:{}/pr/{}/{}/{}/api/poke",
        port, pr_context.owner, pr_context.repo, pr_context.pr_number
    );
    let Ok(client) = reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(500))
        .build()
    else {
        return false;
    };
    client
        .post(&url)
        .header(hub_guard::MARKER_HEADER, "1")
        .send()
        .map(|r| r.status().is_success())
        .unwrap_or(false)
}

// -- LaunchAgent install/uninstall (unchanged behavior) ----------------------

pub fn install() -> Result<()> {
    let plist_path = plist_path()?;
    let exe = std::env::current_exe().context("current_exe")?;
    let log_path = log_path()?;
    if let Some(parent) = plist_path.parent() {
        std::fs::create_dir_all(parent).context("create LaunchAgents dir")?;
    }
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent).context("create log dir")?;
    }
    let contents = render_plist(&exe, &log_path);
    std::fs::write(&plist_path, contents)
        .with_context(|| format!("write plist at {}", plist_path.display()))?;
    println!("Wrote {}", plist_path.display());
    println!("Binary: {}", exe.display());
    println!("Log:    {}", log_path.display());
    println!();
    println!("Bind addresses and port are picked up from ~/.config/pr-loop/config.toml.");
    println!("Example:");
    println!();
    println!("  [hub]");
    println!("  bind = [\"127.0.0.1\", \"100.64.1.2\"]  # add your tailnet IP");
    println!();
    println!("The plist is in place, so launchd will start the hub at your");
    println!("next login. To start it right now without logging out:");
    println!();
    println!("  If it's not already bootstrapped:");
    println!("    launchctl bootstrap gui/$UID {}", plist_path.display());
    println!("  If it's already running and you just changed this plist");
    println!("  (e.g. rerunning --install after an update): `kickstart` alone");
    println!("  restarts the process but won't pick up plist-level changes");
    println!("  like PATH — bootout then bootstrap again:");
    println!("    launchctl bootout gui/$UID/{}", LAUNCHD_LABEL);
    println!("    launchctl bootstrap gui/$UID {}", plist_path.display());
    println!();
    println!("Then open http://127.0.0.1:10099/ and bookmark it.");
    println!();
    println!("Note: the plist pins the binary to its current path. If you");
    println!("move or rebuild somewhere else, rerun `pr-loop hub --install`.");
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let plist_path = plist_path()?;
    if !plist_path.exists() {
        println!("Nothing to uninstall — {} does not exist.", plist_path.display());
        return Ok(());
    }
    println!("To stop the hub right now (for this session):");
    println!("  launchctl bootout gui/$UID/{}", LAUNCHD_LABEL);
    println!();
    println!("To prevent it from starting again at next login, delete the plist:");
    println!("  rm {}", plist_path.display());
    println!();
    println!("(Not running these for you — up to you to confirm.)");
    Ok(())
}

fn plist_path() -> Result<PathBuf> {
    let home = std::env::var("HOME").context("HOME not set")?;
    Ok(PathBuf::from(home)
        .join("Library/LaunchAgents")
        .join(format!("{}.plist", LAUNCHD_LABEL)))
}

fn log_path() -> Result<PathBuf> {
    let home = std::env::var("HOME").context("HOME not set")?;
    Ok(PathBuf::from(home).join("Library/Logs/pr-loop-hub.log"))
}

/// launchd hands agents a bare-bones default PATH
/// (`/usr/bin:/bin:/usr/sbin:/sbin`) — enough for `git` (Xcode CLT), but not
/// for `gh`, which is virtually always a Homebrew install. The hub shells
/// out to both, so bake Homebrew's bin dirs in (both Apple Silicon and Intel
/// locations, harmlessly — a nonexistent PATH entry is just skipped) rather
/// than relying on whatever shell happened to run `--install`.
const LAUNCHD_PATH: &str =
    "/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin:/usr/local/sbin:/usr/bin:/bin:/usr/sbin:/sbin";

fn render_plist(exe: &std::path::Path, log: &std::path::Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>hub</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>{path}</string>
    </dict>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#,
        label = LAUNCHD_LABEL,
        exe = exe.display(),
        log = log.display(),
        path = LAUNCHD_PATH,
    )
}

/// A hub for tests: a listener on an ephemeral loopback port served by
/// `handle`, with these trackers (none of which poll GitHub unless the test
/// built them that way) and this inbox. Returns the port.
#[cfg(test)]
pub(crate) fn serve_test_hub(
    trackers: Vec<Arc<Shared>>,
    inbox: Option<Arc<RefreshHandle>>,
    inbox_cache: Option<PathBuf>,
    inbox_refresh_wait: Duration,
) -> u16 {
    let server = Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let trackers = trackers
        .into_iter()
        .map(|t| {
            let pr = &t.pr_context;
            ((pr.owner.clone(), pr.repo.clone(), pr.pr_number), t)
        })
        .collect();
    let shared = Arc::new(HubShared {
        trackers: Mutex::new(trackers),
        allowed_hosts: AllowedHosts::new(&["127.0.0.1".to_string()], port, &[]),
        spawn_tracker: idle_tracker,
        update_available: Arc::new(AtomicBool::new(false)),
        server_instance_id: "test-instance".to_string(),
        inbox,
        inbox_cache,
        inbox_refresh_wait,
    });
    thread::spawn(move || {
        for request in server.incoming_requests() {
            let _ = handle(request, &shared);
        }
    });
    port
}

/// What a test hub "spawns" for a newly seen PR: a tracker that never polls.
#[cfg(test)]
fn idle_tracker(pr: PrContext, _checkout_path: PathBuf, _claude_pid: Option<u32>) -> Arc<Shared> {
    web::idle_tracker_for_test(&pr.owner, &pr.repo, pr.pr_number)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pr_root() {
        let pr = parse_pr_path("/pr/owner/repo/1234/").unwrap();
        assert_eq!(pr.owner, "owner");
        assert_eq!(pr.repo, "repo");
        assert_eq!(pr.pr_number, 1234);
        assert_eq!(pr.rest, "");
        assert!(pr.has_trailing_slash);
    }

    #[test]
    fn parses_pr_root_without_trailing_slash() {
        let pr = parse_pr_path("/pr/owner/repo/1234").unwrap();
        assert_eq!(pr.pr_number, 1234);
        assert_eq!(pr.rest, "");
        assert!(!pr.has_trailing_slash);
    }

    #[test]
    fn parses_pr_with_subpath() {
        let pr = parse_pr_path("/pr/a/b/1/api/state").unwrap();
        assert_eq!(pr.rest, "api/state");
        assert!(!pr.has_trailing_slash);
    }

    #[test]
    fn parses_pr_with_subdir_trailing_slash() {
        let pr = parse_pr_path("/pr/a/b/1/foo/").unwrap();
        assert_eq!(pr.rest, "foo/");
        assert!(pr.has_trailing_slash);
    }

    #[test]
    fn rejects_missing_segments() {
        assert!(parse_pr_path("/pr").is_none());
        assert!(parse_pr_path("/pr/owner").is_none());
        assert!(parse_pr_path("/pr/owner/repo").is_none());
        assert!(parse_pr_path("/pr//repo/1").is_none());
        assert!(parse_pr_path("/pr/owner//1").is_none());
    }

    #[test]
    fn rejects_non_numeric_pr() {
        assert!(parse_pr_path("/pr/a/b/xyz/").is_none());
    }

    #[test]
    fn rejects_non_pr_paths() {
        assert!(parse_pr_path("/").is_none());
        assert!(parse_pr_path("/api/state").is_none());
        assert!(parse_pr_path("/xy/a/b/1/").is_none());
    }

    #[test]
    fn chooser_uses_proxy_paths() {
        let peers = vec![PeerInfo {
            pr_owner: "a".into(),
            pr_repo: "b".into(),
            pr_number: 7,
            pr_title: Some("hello".into()),
            unresolved_threads: 2,
            needs_response: 1,
        }];
        let html = render_chooser_page(&peers, false);
        assert!(html.contains(r#"href="/pr/a/b/7/""#));
        assert!(html.contains("hello"));
        assert!(html.contains("1 needs reply"));
    }

    #[test]
    fn none_page_is_non_empty() {
        let html = render_none_page(false);
        assert!(html.contains("No"));
        assert!(html.contains("pr-loop"));
    }

    #[test]
    fn root_pages_offer_restart() {
        for html in [render_none_page(false), render_chooser_page(&[], false)] {
            assert!(html.contains("/api/restart"));
            assert!(html.contains(">Restart hub<"));
            assert!(!html.contains("{restart"));
        }
        for html in [render_none_page(true), render_chooser_page(&[], true)] {
            assert!(html.contains("pr-loop updated — restart hub"));
            assert!(html.contains(r#"class="restart updated""#));
        }
    }

    fn empty_hub_shared() -> Arc<HubShared> {
        Arc::new(HubShared {
            trackers: Mutex::new(HashMap::new()),
            allowed_hosts: AllowedHosts::new(&[], crate::config::DEFAULT_HUB_PORT, &[]),
            spawn_tracker: idle_tracker,
            update_available: Arc::new(AtomicBool::new(false)),
            server_instance_id: "test-instance".to_string(),
            inbox: None,
            inbox_cache: None,
            inbox_refresh_wait: INBOX_REFRESH_WAIT,
        })
    }

    const LOOPBACK: Option<std::net::IpAddr> = Some(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));

    #[test]
    fn inbox_refresh_gate_allows_only_local_posts() {
        assert_eq!(inbox_refresh_gate(&Method::Post, LOOPBACK, true), Ok(()));
        assert_eq!(inbox_refresh_gate(&Method::Post, Some("::1".parse().unwrap()), true), Ok(()));
        assert_eq!(inbox_refresh_gate(&Method::Post, Some("::ffff:127.0.0.1".parse().unwrap()), true), Ok(()));
        // other machines (a tailnet peer, say) are refused before anything else
        for peer in ["100.64.1.2", "192.168.1.5", "::ffff:100.64.1.2", "fd7a:115c:a1e0::1"] {
            let (status, body) = inbox_refresh_gate(&Method::Post, Some(peer.parse().unwrap()), true).unwrap_err();
            assert_eq!(status, 403, "{peer}");
            // and told why, whatever else is wrong with the request
            assert_eq!(body, inbox_local_only_json(), "{peer}");
            let (status, body) = inbox_refresh_gate(&Method::Get, Some(peer.parse().unwrap()), false).unwrap_err();
            assert_eq!((status, body), (403, inbox_local_only_json()), "{peer}");
        }
        assert_eq!(inbox_refresh_gate(&Method::Post, None, true).unwrap_err().0, 403);
        assert_eq!(inbox_refresh_gate(&Method::Get, LOOPBACK, true).unwrap_err().0, 405);
        assert_eq!(
            inbox_refresh_gate(&Method::Post, LOOPBACK, false),
            Err((404, r#"{"status":"disabled"}"#.to_string()))
        );
    }

    #[test]
    fn refresh_outcomes_map_to_statuses_without_contents() {
        assert_eq!(refresh_outcome_response(RefreshOutcome::Refreshed), (200, r#"{"status":"ok"}"#));
        assert_eq!(refresh_outcome_response(RefreshOutcome::Failed).0, 502);
        assert_eq!(refresh_outcome_response(RefreshOutcome::TimedOut).0, 504);
    }

    fn serve_hub(inbox: Option<Arc<RefreshHandle>>, wait: Duration) -> u16 {
        serve_test_hub(Vec::new(), inbox, None, wait)
    }

    const TAILNET_PEER: Option<std::net::IpAddr> =
        Some(std::net::IpAddr::V4(std::net::Ipv4Addr::new(100, 64, 1, 2)));

    fn sample_cache() -> crate::inbox::Cache {
        let thread = |id: &str, title: &str| crate::inbox::Thread {
            id: id.into(),
            reason: "mention".into(),
            unread: true,
            updated_at: "2026-03-01T11:00:00Z".into(),
            last_read_at: None,
            repo: "acme/widgets".into(),
            author: None,
            number: "42".into(),
            title: title.into(),
            kind: "PullRequest".into(),
            repo_id: "777".into(),
            page: "https://github.com/acme/widgets/pull/42".into(),
            anchor: String::new(),
            url: "https://github.com/acme/widgets/pull/42".into(),
            notified: None,
            activity: None,
            last: Some(crate::inbox::Last { who: "alice".into(), what: "commented".into(), body: "hello".into() }),
            last_key: None,
            referrer: None,
        };
        crate::inbox::Cache {
            fetched_at: 77,
            threads: vec![thread("1", "Thing one"), thread("2", "<b>Thing</b> \"two\"")],
            hidden: vec![thread("9", "Hidden thing")],
            reviews: vec![crate::inbox::Review {
                repo: "acme/gadgets".into(),
                number: 8,
                title: "Please look".into(),
                author: "bob".into(),
                updated_at: "2026-02-27T12:00:00Z".into(),
                url: "https://github.com/acme/gadgets/pull/8".into(),
            }],
            ..Default::default()
        }
    }

    fn write_sample_cache(tag: &str) -> PathBuf {
        let path = crate::inbox::testutil::tempdir(tag).join("inbox.json");
        std::fs::write(&path, serde_json::to_string(&sample_cache()).unwrap()).unwrap();
        path
    }

    #[test]
    fn this_machine_means_loopback_peers_only() {
        for peer in ["127.0.0.1", "127.8.9.10", "::1", "::ffff:127.0.0.1"] {
            assert!(is_this_machine(Some(peer.parse().unwrap())), "{peer}");
        }
        for peer in ["100.64.1.2", "192.168.1.5", "10.0.0.1", "0.0.0.0", "::ffff:100.64.1.2", "fd7a:115c:a1e0::1", "::"] {
            assert!(!is_this_machine(Some(peer.parse().unwrap())), "{peer}");
        }
        assert!(!is_this_machine(None));
    }

    #[test]
    fn inbox_json_is_the_same_view_as_the_cli() {
        let path = write_sample_cache("hub-json");
        let (status, body) = inbox_json_response(LOOPBACK, Some(&path));
        assert_eq!(status, 200);
        assert_eq!(body, crate::inbox::view::to_json(&sample_cache(), None));
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["fetchedAt"], 77);
        assert_eq!(v["threads"].as_array().unwrap().len(), 2);
        assert_eq!(v["threads"][1]["title"], "<b>Thing</b> \"two\"");
        assert_eq!(v["reviews"][0]["author"], "bob");
        // only the shown threads: nothing of the cache's bookkeeping
        assert!(!body.contains("Hidden thing"));
        assert!(v.get("error").is_none());

        // a failing poll's reason rides along with the last good list
        std::fs::write(crate::inbox::error_path(&path), "reviews: HTTP 502\n").unwrap();
        let (status, body) = inbox_json_response(LOOPBACK, Some(&path));
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!((status, v["error"].as_str()), (200, Some("reviews: HTTP 502")));
        assert_eq!(v["threads"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn inbox_json_when_disabled_or_not_polled_yet() {
        assert_eq!(inbox_json_response(LOOPBACK, None), (404, r#"{"status":"disabled"}"#.to_string()));

        // enabled, but no poll has succeeded: an empty list from time zero
        let path = crate::inbox::testutil::tempdir("hub-json-none").join("inbox.json");
        let (status, body) = inbox_json_response(LOOPBACK, Some(&path));
        assert_eq!(status, 200);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).unwrap(),
            serde_json::json!({"fetchedAt": 0, "threads": [], "reviews": []})
        );
        std::fs::write(crate::inbox::error_path(&path), "no token\n").unwrap();
        let v: serde_json::Value = serde_json::from_str(&inbox_json_response(LOOPBACK, Some(&path)).1).unwrap();
        assert_eq!(v["error"], "no token");
        // an unreadable cache is the same as none
        std::fs::write(&path, "{not json").unwrap();
        let v: serde_json::Value = serde_json::from_str(&inbox_json_response(LOOPBACK, Some(&path)).1).unwrap();
        assert_eq!(v["fetchedAt"], 0);
    }

    #[test]
    fn other_machines_get_an_explanation_instead_of_the_inbox() {
        let path = write_sample_cache("hub-remote");
        for peer in [TAILNET_PEER, Some("fd7a:115c:a1e0::1".parse().unwrap()), None] {
            // the API: 403 and the reason, enabled or not
            for cache_path in [Some(path.as_path()), None] {
                let (status, body) = inbox_json_response(peer, cache_path);
                assert_eq!(status, 403);
                let v: serde_json::Value = serde_json::from_str(&body).unwrap();
                assert_eq!(v["error"], INBOX_LOCAL_ONLY);
                assert!(!body.contains("Thing"), "{body}");
            }
            // the page: 403 and the same reason, as HTML
            let (status, html) = inbox_page_response(peer);
            assert_eq!(status, 403);
            assert!(html.contains(&esc(INBOX_LOCAL_ONLY)));
            assert!(html.contains(r#"id="hub-nav""#));
            assert!(!html.contains("/api/inbox"));
        }
        assert!(INBOX_LOCAL_ONLY.contains("private GitHub notifications"));
        assert!(INBOX_LOCAL_ONLY.contains("PR pages are served on every address the hub listens on"));
        // the reason is one line of plain words
        assert!(!INBOX_LOCAL_ONLY.contains('\n') && !INBOX_LOCAL_ONLY.contains("  "));
    }

    #[test]
    fn inbox_page_for_this_machine_is_the_app_with_the_nav() {
        let (status, html) = inbox_page_response(LOOPBACK);
        assert_eq!(status, 200);
        assert!(html.contains(r#"id="hub-nav""#));
        assert!(!html.contains(web::HUB_NAV_PLACEHOLDER));
        assert!(html.contains("'/api/inbox'"));
        assert!(html.contains("/api/inbox/refresh"));
        assert!(html.contains(INBOX_REFRESH_HEADER));
        // Everything from GitHub is drawn as text, never parsed as markup.
        for sink in ["innerHTML", "outerHTML", "insertAdjacentHTML", "document.write"] {
            assert!(!html.contains(sink), "{sink}");
            assert!(!web::HUB_NAV.contains(sink), "{sink}");
        }
        // and nothing from the inbox is in the page itself
        assert_eq!(html, inbox_page_response(Some("::1".parse().unwrap())).1);
    }

    fn hub_shared_with_inbox_cache(inbox_cache: Option<PathBuf>) -> HubShared {
        HubShared {
            trackers: Mutex::new(HashMap::new()),
            allowed_hosts: AllowedHosts::new(&[], crate::config::DEFAULT_HUB_PORT, &[]),
            spawn_tracker: idle_tracker,
            update_available: Arc::new(AtomicBool::new(false)),
            server_instance_id: "test-instance".to_string(),
            inbox: None,
            inbox_cache,
            inbox_refresh_wait: INBOX_REFRESH_WAIT,
        }
    }

    #[test]
    fn nav_counts_prs_and_the_inbox() {
        let nav = |shared: &HubShared, peer| serde_json::from_str::<serde_json::Value>(&nav_json(shared, peer)).unwrap();

        // no inbox: no link
        let shared = hub_shared_with_inbox_cache(None);
        assert_eq!(nav(&shared, LOOPBACK), serde_json::json!({"prs": 0, "inbox": null}));

        let path = write_sample_cache("hub-nav");
        let shared = hub_shared_with_inbox_cache(Some(path.clone()));
        assert_eq!(
            nav(&shared, LOOPBACK),
            serde_json::json!({"prs": 0, "inbox": {"threads": 2, "reviews": 1, "error": false}})
        );
        std::fs::write(crate::inbox::error_path(&path), "boom").unwrap();
        assert_eq!(nav(&shared, LOOPBACK)["inbox"]["error"], true);
        // not polled yet: zeros
        std::fs::remove_file(&path).unwrap();
        assert_eq!(nav(&shared, LOOPBACK)["inbox"]["threads"], 0);

        // tracked PRs are counted
        let pr = parse_pr_path("/pr/owner/repo/42/").unwrap();
        let tracker = get_or_create_tracker_for_test(&shared, &pr);
        assert_eq!(nav(&shared, LOOPBACK)["prs"], 1);
        tracker.request_stop();
    }

    #[test]
    fn hub_json_reports_update_and_instance() {
        let shared = hub_shared_with_inbox_cache(None);
        let v = |s: &HubShared| serde_json::from_str::<serde_json::Value>(&hub_json(s)).unwrap();
        assert_eq!(v(&shared), serde_json::json!({"updateAvailable": false, "instance": "test-instance"}));
        shared.update_available.store(true, Ordering::Relaxed);
        assert_eq!(v(&shared)["updateAvailable"], true);
    }

    #[test]
    fn nav_gives_other_machines_no_inbox_counts() {
        let path = write_sample_cache("hub-nav-remote");
        let shared = hub_shared_with_inbox_cache(Some(path));
        for peer in [TAILNET_PEER, None] {
            // a plain link, nothing about what's behind it
            assert_eq!(nav_json(&shared, peer), r#"{"inbox":{},"prs":0}"#);
        }
        // and no link at all when there's no inbox
        assert_eq!(nav_json(&hub_shared_with_inbox_cache(None), TAILNET_PEER), r#"{"inbox":null,"prs":0}"#);
    }

    /// A tracker that never polls GitHub, registered like a real one.
    fn get_or_create_tracker_for_test(shared: &HubShared, pr: &PrRoute) -> Arc<Shared> {
        let tracker = web::idle_tracker_for_test(&pr.owner, &pr.repo, pr.pr_number);
        let key = (pr.owner.clone(), pr.repo.clone(), pr.pr_number);
        shared.trackers.lock().unwrap().insert(key, Arc::clone(&tracker));
        tracker
    }

    #[test]
    fn every_root_page_has_the_nav() {
        for html in [render_none_page(false), render_chooser_page(&[], false)] {
            assert!(html.contains(r#"<a href="/" id="hub-nav-prs">"#));
            assert!(html.contains(r#"<a href="/inbox" id="hub-nav-inbox" hidden>"#));
            assert!(html.contains("/api/nav"));
            assert!(!html.contains("{nav}"));
        }
    }

    #[test]
    fn chooser_escapes_pr_titles() {
        let peers = vec![PeerInfo {
            pr_owner: "a".into(),
            pr_repo: "b".into(),
            pr_number: 7,
            pr_title: Some("<script>alert(1)</script> & \"more\"".into()),
            unresolved_threads: 0,
            needs_response: 0,
        }];
        let html = render_chooser_page(&peers, false);
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt; &amp; &quot;more&quot;"));
        assert!(!html.contains("<script>alert(1)"));
    }

    #[test]
    fn hub_routes_the_inbox_page_api_and_nav() {
        let path = write_sample_cache("hub-routes");
        let port = serve_test_hub(Vec::new(), None, Some(path), Duration::from_secs(1));
        let http = reqwest::blocking::Client::new();
        let get = |p: &str| http.get(format!("http://127.0.0.1:{}{}", port, p)).send().unwrap();

        for page in ["/inbox", "/inbox/", "/inbox?x=1"] {
            let r = get(page);
            assert_eq!(r.status().as_u16(), 200, "{page}");
            assert!(r.headers()["content-type"].to_str().unwrap().starts_with("text/html"));
            assert!(r.text().unwrap().contains(r#"id="open-all""#));
        }
        let r = get("/api/inbox");
        assert_eq!(r.status().as_u16(), 200);
        assert_eq!(r.headers()["content-type"], "application/json");
        assert_eq!(r.headers()["cache-control"], "no-store");
        assert_eq!(r.text().unwrap(), crate::inbox::view::to_json(&sample_cache(), None));
        let v: serde_json::Value = get("/api/nav").json().unwrap();
        assert_eq!(v, serde_json::json!({"prs": 0, "inbox": {"threads": 2, "reviews": 1, "error": false}}));
        assert!(get("/").text().unwrap().contains(r#"id="hub-nav""#));

        // reading only: these aren't things to POST to, and nothing else
        // under /inbox or /api/inbox hands the cache out
        let post = |p: &str| {
            let url = format!("http://127.0.0.1:{}{}", port, p);
            http.post(url).header(INBOX_REFRESH_HEADER, "1").send().unwrap().status().as_u16()
        };
        assert_eq!(post("/inbox"), 404);
        assert_eq!(post("/api/inbox"), 404);
        for path in ["/api/inbox/", "/api/inbox/cache", "/inbox/cache", "/inbox.json"] {
            assert_eq!(get(path).status().as_u16(), 404, "{path}");
        }

        // a hub without an inbox still serves the page (which says so)
        let port = serve_test_hub(Vec::new(), None, None, Duration::from_secs(1));
        let get = |p: &str| http.get(format!("http://127.0.0.1:{}{}", port, p)).send().unwrap();
        assert_eq!(get("/inbox").status().as_u16(), 200);
        let r = get("/api/inbox");
        assert_eq!((r.status().as_u16(), r.text().unwrap().as_str()), (404, r#"{"status":"disabled"}"#));
        assert_eq!(get("/api/nav").text().unwrap(), r#"{"inbox":null,"prs":0}"#);
    }

    /// One request written by hand, so the test controls every header
    /// (`Host` included). Returns the status, the response headers
    /// (lower-cased, one per line) and the body.
    fn raw(port: u16, method: &str, path: &str, headers: &[&str], body: &str) -> (u16, String, String) {
        use std::io::{Read, Write};
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut req = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
        for h in headers {
            req.push_str(h);
            req.push_str("\r\n");
        }
        if !body.is_empty() || method == "POST" {
            req.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        req.push_str("\r\n");
        req.push_str(body);
        stream.write_all(req.as_bytes()).unwrap();
        let mut response = Vec::new();
        let _ = stream.read_to_end(&mut response);
        let response = String::from_utf8_lossy(&response).into_owned();
        let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
        let status = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
        (status, head.to_ascii_lowercase(), body.to_string())
    }

    /// A hub with one idle tracker (acme/widgets#7), an inbox cache, and a
    /// poller that never answers. Returns the port, the tracker, and the
    /// poller's doorbell.
    fn guarded_hub(tag: &str) -> (u16, Arc<Shared>, Arc<RefreshHandle>) {
        let tracker = web::idle_tracker_for_test("acme", "widgets", 7);
        let inbox = Arc::new(RefreshHandle::default());
        let port = serve_test_hub(
            vec![Arc::clone(&tracker)],
            Some(Arc::clone(&inbox)),
            Some(write_sample_cache(tag)),
            Duration::from_millis(50),
        );
        (port, tracker, inbox)
    }

    const PR: &str = "/pr/acme/widgets/7";

    #[test]
    fn requests_for_another_host_are_refused_before_routing() {
        let (port, _tracker, _inbox) = guarded_hub("guard-host");
        let good = format!("Host: 127.0.0.1:{port}");
        let state = format!("{PR}/api/state");
        let paths = ["/", "/inbox", "/api/inbox", "/api/nav", "/api/hub", state.as_str(), "/pr/acme/widgets/99/"];

        // addressed properly, everything answers (the last path "spawns" an
        // idle tracker; undone below by checking the count first)
        for path in &paths[..6] {
            assert_eq!(raw(port, "GET", path, &[&good], "").0, 200, "{path}");
        }
        for name in ["localhost", "LOCALHOST", "[::1]"] {
            assert_eq!(raw(port, "GET", "/api/nav", &[&format!("Host: {name}:{port}")], "").0, 200, "{name}");
        }

        // a rebound name, the right name on the wrong port, no port, no
        // Host at all, two Hosts
        let bad_hosts: Vec<Vec<String>> = vec![
            vec![format!("Host: evil.example:{port}")],
            vec!["Host: evil.example".to_string()],
            vec!["Host: 127.0.0.1".to_string()],
            vec![format!("Host: 127.0.0.1:{}", port.wrapping_add(1))],
            vec![format!("Host: 127.0.0.1.evil.example:{port}")],
            vec![format!("Host: <script>alert(1)</script>:{port}")],
            vec![],
            vec![good.clone(), format!("Host: evil.example:{port}")],
        ];
        for bad in &bad_hosts {
            let headers: Vec<&str> = bad.iter().map(String::as_str).collect();
            for path in paths {
                let (status, head, body) = raw(port, "GET", path, &headers, "");
                assert_eq!(status, 421, "{bad:?} {path}");
                assert!(head.contains("content-type: text/plain"), "{head}");
                assert!(body.starts_with("pr-loop hub: this request's Host header"), "{body}");
                // nothing of the inbox or the PR, and nothing echoed
                assert!(!body.contains("Thing") && !body.contains("widgets") && !body.contains("evil"), "{body}");
                assert!(!body.contains('<'), "{body}");
            }
            // and POSTs, marked or not
            let mut marked = headers.clone();
            marked.push("X-Pr-Loop: 1");
            assert_eq!(raw(port, "POST", &format!("{PR}/api/poke"), &marked, "{}").0, 421, "{bad:?}");
        }
        // none of that created a tracker for the PR nobody had asked about
        let nav: serde_json::Value = serde_json::from_str(&raw(port, "GET", "/api/nav", &[&good], "").2).unwrap();
        assert_eq!(nav["prs"], 1);
    }

    #[test]
    fn posts_without_the_marker_header_do_nothing() {
        let (port, tracker, inbox) = guarded_hub("guard-marker");
        let host = format!("Host: 127.0.0.1:{port}");
        let register = r#"{"owner":"acme","repo":"gadgets","pr_number":3,"checkout_path":"/tmp"}"#;
        let prs = || {
            let nav: serde_json::Value = serde_json::from_str(&raw(port, "GET", "/api/nav", &[&host], "").2).unwrap();
            nav["prs"].as_u64().unwrap()
        };

        // What another site can make a browser send without a preflight: a
        // "simple" POST, its body dressed as text, a form, or nothing.
        let routes: Vec<(String, &str)> = vec![
            (format!("{PR}/api/clean-threads"), ""),
            (format!("{PR}/api/clean-threads"), "{}"),
            (format!("{PR}/api/threads/T_1/reply"), r#"{"body":"hello"}"#),
            (format!("{PR}/api/threads/T_1/resolve"), ""),
            (format!("{PR}/api/commits/abc123/reword"), r#"{"message":"hello"}"#),
            (format!("{PR}/api/restart"), ""),
            (format!("{PR}/api/poke"), ""),
            ("/api/restart".to_string(), ""),
            ("/api/register".to_string(), register),
            ("/api/inbox/refresh".to_string(), ""),
            // a PR nobody tracks: not even a tracker comes of it
            ("/pr/acme/widgets/99/api/poke".to_string(), ""),
        ];
        for (path, body) in &routes {
            for content_type in [
                None,
                Some("Content-Type: text/plain"),
                Some("Content-Type: application/x-www-form-urlencoded"),
                Some("Content-Type: multipart/form-data; boundary=x"),
                // a JSON content type is not what the hub goes by
                Some("Content-Type: application/json"),
            ] {
                let mut headers = vec![host.as_str()];
                headers.extend(content_type);
                let (status, head, text) = raw(port, "POST", path, &headers, body);
                assert_eq!(status, 403, "{path} {content_type:?}");
                assert!(text.contains("X-Pr-Loop"), "{text}");
                assert!(!head.contains("access-control-"), "{head}");
            }
        }
        // DELETE is held to the same rule
        let reword = format!("{PR}/api/commits/abc123/reword");
        assert_eq!(raw(port, "DELETE", &reword, &[&host], "").0, 403);

        // Nothing happened: the tracker wasn't poked, no PR was registered or
        // tracked, the poller wasn't asked to poll, and this process wasn't
        // re-exec'd (it's still here to say so).
        assert!(!tracker.has_pending_poke());
        assert_eq!(prs(), 1);
        assert!(!inbox.is_requested());

        // With the header, the same routes act. (Only the ones that touch
        // nothing outside this process are tried.)
        let marked = [host.as_str(), "X-Pr-Loop: 1"];
        assert_eq!(raw(port, "POST", &format!("{PR}/api/poke"), &marked, "").0, 200);
        assert!(tracker.has_pending_poke());
        // whatever the body is called
        assert_eq!(raw(port, "POST", "/api/register", &[&host, "x-pr-loop: yes", "Content-Type: text/plain"], register).0, 200);
        assert_eq!(prs(), 2);
        // the poller here never answers: asked, then given up on
        assert_eq!(raw(port, "POST", "/api/inbox/refresh", &marked, "").0, 504);
    }

    #[test]
    fn requests_from_other_sites_pages_are_refused() {
        let (port, tracker, _inbox) = guarded_hub("guard-site");
        let host = format!("Host: 127.0.0.1:{port}");
        let poke = format!("{PR}/api/poke");
        let state = format!("{PR}/api/state");

        for site in ["cross-site", "same-site"] {
            let from = format!("Sec-Fetch-Site: {site}");
            // reading: the inbox, a PR's state, pages; and the <img> that
            // would have started tracking a PR
            for path in ["/", "/inbox", "/api/inbox", "/api/nav", state.as_str(), "/pr/acme/widgets/99/"] {
                let (status, _, body) = raw(port, "GET", path, &[&host, &from], "");
                assert_eq!(status, 403, "{site} {path}");
                assert!(body.contains("another site") && !body.contains("Thing"), "{body}");
            }
            // even as a top-level navigation
            let nav = [host.as_str(), from.as_str(), "Sec-Fetch-Mode: navigate", "Sec-Fetch-Dest: document"];
            assert_eq!(raw(port, "GET", "/pr/acme/widgets/99/", &nav, "").0, 403, "{site}");
            // acting, even with the marker header
            assert_eq!(raw(port, "POST", &poke, &[&host, &from, "X-Pr-Loop: 1"], "").0, 403, "{site}");
        }
        assert!(!tracker.has_pending_poke());

        // a hub page, the address bar, or not a browser
        for from in [Some("Sec-Fetch-Site: same-origin"), Some("Sec-Fetch-Site: none"), None] {
            let mut headers = vec![host.as_str()];
            headers.extend(from);
            assert_eq!(raw(port, "GET", "/api/inbox", &headers, "").0, 200, "{from:?}");
            assert_eq!(raw(port, "GET", &state, &headers, "").0, 200, "{from:?}");
        }
        let nav: serde_json::Value = serde_json::from_str(&raw(port, "GET", "/api/nav", &[&host], "").2).unwrap();
        assert_eq!(nav["prs"], 1);

        // a POST naming an origin that isn't the hub's
        let hub_origin = format!("Origin: http://127.0.0.1:{port}");
        assert_eq!(raw(port, "POST", &poke, &[&host, "X-Pr-Loop: 1", "Origin: http://evil.example"], "").0, 403);
        assert!(!tracker.has_pending_poke());
        assert_eq!(raw(port, "POST", &poke, &[&host, "X-Pr-Loop: 1", &hub_origin, "Sec-Fetch-Site: same-origin"], "").0, 200);
        assert!(tracker.has_pending_poke());
    }

    #[test]
    fn preflights_are_never_approved_and_nothing_sends_cors_headers() {
        let (port, tracker, _inbox) = guarded_hub("guard-cors");
        let host = format!("Host: 127.0.0.1:{port}");
        let poke = format!("{PR}/api/poke");

        // the preflight a browser sends before another origin's POST with a
        // custom header
        for path in [poke.as_str(), "/api/restart", "/api/inbox/refresh", "/api/inbox", "/", "/pr/acme/widgets/99/"] {
            let (status, head, _) = raw(
                port,
                "OPTIONS",
                path,
                &[
                    &host,
                    "Origin: http://evil.example",
                    "Access-Control-Request-Method: POST",
                    "Access-Control-Request-Headers: x-pr-loop",
                ],
                "",
            );
            assert_eq!(status, 405, "{path}");
            assert!(!head.contains("access-control-"), "{head}");
        }
        assert!(!tracker.has_pending_poke());

        // and no other response has them either, asked for or not
        let origin = "Origin: http://evil.example";
        for (method, path, headers) in [
            ("GET", "/", vec![host.as_str(), origin]),
            ("GET", "/inbox", vec![host.as_str(), origin]),
            ("GET", "/api/inbox", vec![host.as_str(), origin]),
            ("GET", "/api/nav", vec![host.as_str(), origin]),
            ("GET", "/pr/acme/widgets/7/", vec![host.as_str(), origin]),
            ("GET", "/pr/acme/widgets/7/api/state", vec![host.as_str(), origin]),
            ("GET", "/nope", vec![host.as_str(), origin]),
            ("POST", poke.as_str(), vec![host.as_str(), "X-Pr-Loop: 1"]),
            ("POST", poke.as_str(), vec![host.as_str(), origin]),
            ("GET", "/", vec!["Host: evil.example", origin]),
        ] {
            let (status, head, _) = raw(port, method, path, &headers, "");
            assert_ne!(status, 0, "{method} {path}");
            assert!(!head.contains("access-control-"), "{method} {path}: {head}");
        }
        let nav: serde_json::Value = serde_json::from_str(&raw(port, "GET", "/api/nav", &[&host], "").2).unwrap();
        assert_eq!(nav["prs"], 1);
    }

    #[test]
    fn hub_pages_and_the_cli_send_the_marker_header() {
        // Every state-changing request a page makes goes through a helper
        // that adds the header, or names it right there.
        let index = include_str!("web/index.html");
        assert!(index.contains("'X-Pr-Loop': '1'"));
        for (name, page) in [("index.html", index), ("inbox.html", INBOX_HTML), ("hub_nav.html", web::HUB_NAV)] {
            for (i, _) in page.match_indices("method: '") {
                let before = &page[..i];
                let via_helper = before.rfind("hubSend(") > before.rfind("fetch(");
                let nearby = &page[i..(i + 200).min(page.len())];
                assert!(
                    via_helper || nearby.contains("X-Pr-Loop"),
                    "{name}: a POST/DELETE without the X-Pr-Loop header: {nearby}"
                );
            }
        }
        for html in [render_none_page(false), render_chooser_page(&[], false)] {
            assert!(html.contains("fetch('/api/restart', { method: 'POST', headers: { 'X-Pr-Loop': '1' } })"));
        }

        // The CLI's calls: register, poke, inbox refresh.
        let (port, tracker, _inbox) = guarded_hub("guard-cli");
        let pr = PrContext { owner: "acme".into(), repo: "widgets".into(), pr_number: 7 };
        assert!(poke_at(port, &pr));
        assert!(tracker.has_pending_poke());
        let other = PrContext { owner: "acme".into(), repo: "gadgets".into(), pr_number: 3 };
        assert!(register_at(port, &other, Path::new("/tmp")));
        let host = format!("Host: 127.0.0.1:{port}");
        let nav: serde_json::Value = serde_json::from_str(&raw(port, "GET", "/api/nav", &[&host], "").2).unwrap();
        assert_eq!(nav["prs"], 2);
        // (the poller here never answers, but the request got as far as asking)
        assert_eq!(request_inbox_refresh(port, Duration::from_secs(10)), InboxRefresh::TimedOut);
    }

    #[test]
    fn inbox_refresh_round_trip() {
        // a real poller thread, against the fake GitHub
        let dir = crate::inbox::testutil::tempdir("hub");
        let settings = poller::Settings {
            bots: crate::inbox::rules::BotRules::new(&[], None).unwrap(),
            participation_days: 30,
            cache_path: dir.join("inbox.json"),
        };
        let handle = Arc::new(RefreshHandle::default());
        {
            let handle = Arc::clone(&handle);
            let client = Arc::new(crate::inbox::client::fake::FakeInboxClient::new());
            thread::spawn(move || poller::run(client, settings, handle));
        }
        let port = serve_hub(Some(handle), Duration::from_secs(30));
        assert_eq!(request_inbox_refresh(port, Duration::from_secs(30)), InboxRefresh::Refreshed);
        assert!(dir.join("inbox.json").exists());

        // without the header, or with GET, nothing happens
        let http = reqwest::blocking::Client::new();
        let url = format!("http://127.0.0.1:{}/api/inbox/refresh", port);
        assert_eq!(http.post(&url).send().unwrap().status().as_u16(), 403);
        assert_eq!(http.get(&url).header(INBOX_REFRESH_HEADER, "1").send().unwrap().status().as_u16(), 405);
    }

    #[test]
    fn inbox_refresh_when_disabled_failing_slow_or_absent() {
        let port = serve_hub(None, Duration::from_secs(1));
        assert_eq!(request_inbox_refresh(port, Duration::from_secs(10)), InboxRefresh::Disabled);

        // a poller that never answers: the hub gives up first...
        let stuck = Arc::new(RefreshHandle::default());
        let port = serve_hub(Some(Arc::clone(&stuck)), Duration::from_millis(50));
        assert_eq!(request_inbox_refresh(port, Duration::from_secs(10)), InboxRefresh::TimedOut);
        // ...or the client does
        let port = serve_hub(Some(stuck), Duration::from_secs(5));
        assert_eq!(request_inbox_refresh(port, Duration::from_millis(100)), InboxRefresh::TimedOut);

        // nothing listening
        let free = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        assert!(matches!(
            request_inbox_refresh(free, Duration::from_secs(2)),
            InboxRefresh::Unreachable(_)
        ));
    }

    #[test]
    fn inbox_does_not_start_when_disabled() {
        assert!(start_inbox(&crate::config::Config::default()).is_none());
    }

    #[test]
    fn get_or_create_tracker_spawns_when_missing() {
        let shared = empty_hub_shared();
        let pr = parse_pr_path("/pr/owner/repo/42/").unwrap();
        let key = (pr.owner.clone(), pr.repo.clone(), pr.pr_number);

        let tracker = get_or_create_tracker(&shared, &key, &pr);

        assert_eq!(tracker.pr_context.owner, "owner");
        assert_eq!(tracker.pr_context.repo, "repo");
        assert_eq!(tracker.pr_context.pr_number, 42);
        assert_eq!(shared.trackers.lock().unwrap().len(), 1);
        tracker.request_stop();
    }

    #[test]
    fn get_or_create_tracker_reuses_existing() {
        let shared = empty_hub_shared();
        let pr = parse_pr_path("/pr/owner/repo/42/").unwrap();
        let key = (pr.owner.clone(), pr.repo.clone(), pr.pr_number);

        let first = get_or_create_tracker(&shared, &key, &pr);
        let second = get_or_create_tracker(&shared, &key, &pr);

        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(shared.trackers.lock().unwrap().len(), 1);
        first.request_stop();
    }

    #[test]
    fn plist_sets_path_for_homebrew_gh() {
        // launchd's default PATH is just /usr/bin:/bin:/usr/sbin:/sbin,
        // which is enough for `git` but not a Homebrew-installed `gh` — the
        // hub shells out to both, so the plist must set PATH explicitly.
        let plist = render_plist(
            std::path::Path::new("/usr/local/bin/pr-loop"),
            std::path::Path::new("/tmp/pr-loop-hub.log"),
        );
        assert!(plist.contains("<key>EnvironmentVariables</key>"));
        assert!(plist.contains("/opt/homebrew/bin"));
        assert!(plist.contains("/usr/local/bin"));
    }
}
