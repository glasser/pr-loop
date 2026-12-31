// The GitHub calls the inbox makes, behind a trait so the poller can be
// tested without GitHub. Every call here is a read.
//
// The real client talks to api.github.com directly (rather than through `gh
// api` like the rest of pr-loop) because the poller needs response headers:
// a conditional request that comes back 304 Not Modified doesn't count
// against the rate limit. (Observed, November 2026: the notifications
// endpoint answers 304 to If-None-Match with its ETag, at no cost, but
// ignores If-Modified-Since on its own despite sending Last-Modified. The
// probe sends both.) It borrows `gh`'s token (`gh auth token`), keeps
// it only in memory, and sends it nowhere but the API host.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// The authenticated user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Viewer {
    pub login: String,
    pub id: u64,
}

/// What a response said about its own version, to send back next time as
/// If-None-Match / If-Modified-Since.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Validators {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

/// The answer to "has anything in my notifications changed?".
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Probe {
    /// False when GitHub answered 304 Not Modified.
    pub modified: bool,
    /// For the next probe.
    pub validators: Validators,
    /// X-Poll-Interval: how many seconds GitHub wants between polls.
    pub poll_interval: Option<u64>,
}

/// Which notifications to list. Read ones are always included (`all=true`).
/// `since`/`before` (ISO-8601) filter on when GitHub last *notified* you
/// about a thread, which is not its `updated_at` and is never returned.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NotificationQuery {
    /// Threads marked Done instead of the ones that aren't.
    pub done: bool,
    pub since: Option<String>,
    pub before: Option<String>,
}

/// What graphql/operation/inbox_timeline.graphql returns about a PR/issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discussion {
    /// The database id.
    pub id: u64,
    /// `html_url`: where the discussion really lives. Not always
    /// `/{owner}/{repo}/discussions/{n}`: an organization's discussions are
    /// at `/orgs/{org}/discussions/{n}`.
    pub page: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Timeline {
    /// Who opened it (`None` for a deleted account).
    pub author: Option<String>,
    /// The newest timeline items, oldest first, in the shape of the query's
    /// `nodes`.
    pub nodes: Vec<Value>,
}

pub trait InboxClient: Send + Sync {
    fn viewer(&self) -> Result<Viewer>;

    /// A conditional request for the top of the notifications list (newest
    /// first, so anything you're newly notified about changes it).
    /// `previous` is the last probe's `validators`.
    fn probe(&self, previous: Option<&Validators>) -> Result<Probe>;

    /// Every page of the notifications list for `query`, as GitHub's JSON.
    fn notifications(&self, query: &NotificationQuery) -> Result<Vec<Value>>;

    /// "owner/name#123" for every PR/issue matching `<qualifier>:@me` and
    /// updated since `updated_since` (a date or ISO-8601 time). `qualifier`
    /// is a search qualifier like `reviewed-by` or `commenter`.
    fn participated(&self, qualifier: &str, updated_since: &str) -> Result<Vec<String>>;

    /// Who opened a PR/issue, and its newest timeline items.
    fn timeline(&self, owner: &str, name: &str, number: u64) -> Result<Timeline>;

    /// The database id of a PR/issue's issue.
    fn issue_id(&self, repo: &str, number: &str) -> Result<u64>;

    /// A discussion's database id and web page.
    fn discussion(&self, repo: &str, number: &str) -> Result<Discussion>;

    /// Open PRs with a review request for you, in the shape of
    /// graphql/operation/inbox_review_requests.graphql's `nodes`.
    fn review_requests(&self) -> Result<Vec<Value>>;
}

const PARTICIPATED_QUERY: &str = include_str!("../../graphql/operation/inbox_participated.graphql");
const TIMELINE_QUERY: &str = include_str!("../../graphql/operation/inbox_timeline.graphql");
const REVIEW_REQUESTS_QUERY: &str = include_str!("../../graphql/operation/inbox_review_requests.graphql");

const GITHUB_API: &str = "https://api.github.com";

/// How many requests a client has made, by what they cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CallCounts {
    /// REST requests that count against the core rate limit.
    pub rest: u64,
    /// GraphQL requests (their own rate limit; searches have another).
    pub graphql: u64,
    /// Conditional requests answered 304, which are free.
    pub not_modified: u64,
}

type TokenSource = Box<dyn Fn() -> Result<String> + Send + Sync>;

pub struct RealInboxClient {
    http: reqwest::blocking::Client,
    base: String,
    token_source: TokenSource,
    /// Never logged, never written anywhere.
    token: Mutex<Option<String>>,
    rest: AtomicU64,
    graphql: AtomicU64,
    not_modified: AtomicU64,
}

/// Asks the GitHub CLI for its token.
fn gh_auth_token() -> Result<String> {
    let output = std::process::Command::new("gh")
        .args(["auth", "token", "--hostname", "github.com"])
        .output()
        .context("could not run `gh auth token` (is the GitHub CLI installed?)")?;
    if !output.status.success() {
        bail!("`gh auth token` failed: run `gh auth login`");
    }
    let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if token.is_empty() {
        bail!("`gh auth token` printed nothing: run `gh auth login`");
    }
    Ok(token)
}

impl RealInboxClient {
    pub fn new() -> Result<Self> {
        Self::with_base(GITHUB_API, Box::new(gh_auth_token))
    }

    fn with_base(base: &str, token_source: TokenSource) -> Result<Self> {
        Ok(RealInboxClient {
            http: reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(30))
                // Cycles are a minute apart: don't come back to a connection
                // the server has since closed.
                .pool_idle_timeout(Duration::from_secs(20))
                .user_agent("pr-loop")
                // The token must never follow a redirect to another host.
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .context("build HTTP client")?,
            base: base.trim_end_matches('/').to_string(),
            token_source,
            token: Mutex::new(None),
            rest: AtomicU64::new(0),
            graphql: AtomicU64::new(0),
            not_modified: AtomicU64::new(0),
        })
    }

    pub fn call_counts(&self) -> CallCounts {
        CallCounts {
            rest: self.rest.load(Ordering::Relaxed),
            graphql: self.graphql.load(Ordering::Relaxed),
            not_modified: self.not_modified.load(Ordering::Relaxed),
        }
    }

    fn token(&self) -> Result<String> {
        let mut cached = self.token.lock().unwrap();
        if let Some(t) = cached.as_ref() {
            return Ok(t.clone());
        }
        let t = (self.token_source)()?;
        *cached = Some(t.clone());
        Ok(t)
    }

    /// Sends a request built by `build`, with credentials. Everything this
    /// client sends is a read, so a request that fails in transit is sent
    /// once more; and if the token has gone stale (401), a new one is asked
    /// for and the request tried once more.
    fn send(
        &self,
        what: &str,
        build: &dyn Fn() -> reqwest::blocking::RequestBuilder,
    ) -> Result<reqwest::blocking::Response> {
        let (mut may_resend, mut may_reauthenticate) = (true, true);
        loop {
            let sent = build()
                .bearer_auth(self.token()?)
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28")
                .send();
            match sent {
                Err(_) if may_resend => may_resend = false,
                // without_url: keep query strings out of error files
                Err(e) => bail!("{}: {}", what, e.without_url()),
                Ok(response) if response.status().as_u16() == 401 && may_reauthenticate => {
                    may_reauthenticate = false;
                    *self.token.lock().unwrap() = None;
                }
                Ok(response) => return Ok(response),
            }
        }
    }

    fn url(&self, path_and_query: &str) -> String {
        format!("{}/{}", self.base, path_and_query)
    }

    /// GET, counting it; an error for anything but 2xx.
    fn get(&self, what: &str, url: &str) -> Result<reqwest::blocking::Response> {
        let response = self.send(what, &|| self.http.get(url))?;
        self.rest.fetch_add(1, Ordering::Relaxed);
        check_status(what, response)
    }

    /// GET every page (following `Link: rel="next"`) of a JSON-array endpoint.
    fn get_all_pages(&self, what: &str, path_and_query: &str) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        let mut next = Some(self.url(path_and_query));
        while let Some(url) = next {
            let response = self.get(what, &url)?;
            next = response
                .headers()
                .get("link")
                .and_then(|v| v.to_str().ok())
                .and_then(next_link)
                // never send the token anywhere a response tells us to
                .filter(|n| n.starts_with(&format!("{}/", self.base)));
            match response.json::<Value>().with_context(|| format!("{}: bad JSON", what))? {
                Value::Array(items) => out.extend(items),
                _ => bail!("{}: expected a JSON array", what),
            }
        }
        Ok(out)
    }

    /// Runs a GraphQL operation and returns its `data`. Any `errors` fail it.
    fn graphql(&self, what: &str, query: &str, variables: Value) -> Result<Value> {
        let url = self.url("graphql");
        let body = json!({"query": query, "variables": variables});
        let response = self.send(what, &|| self.http.post(&url).json(&body))?;
        self.graphql.fetch_add(1, Ordering::Relaxed);
        let mut v: Value = check_status(what, response)?
            .json()
            .with_context(|| format!("{}: bad JSON", what))?;
        if let Some(first) = v.get("errors").and_then(Value::as_array).and_then(|e| e.first()) {
            bail!("{}: {}", what, short(first.get("message").and_then(Value::as_str).unwrap_or("GraphQL error")));
        }
        match v.get_mut("data").map(Value::take) {
            Some(data) if !data.is_null() => Ok(data),
            _ => bail!("{}: no data", what),
        }
    }
}

/// An error message from GitHub, made safe for a one-line error file.
fn short(s: &str) -> String {
    super::rules::clean_body(s)
}

fn check_status(what: &str, response: reqwest::blocking::Response) -> Result<reqwest::blocking::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let message = response
        .json::<Value>()
        .ok()
        .and_then(|v| v.get("message").and_then(Value::as_str).map(short))
        .unwrap_or_default();
    bail!("{}: HTTP {} {}", what, status.as_u16(), message)
}

/// The `rel="next"` URL of a Link header.
fn next_link(header: &str) -> Option<String> {
    header.split(',').find_map(|part| {
        let (url, params) = part.split_once(';')?;
        if !params.split(';').any(|p| p.trim() == "rel=\"next\"") {
            return None;
        }
        Some(url.trim().strip_prefix('<')?.strip_suffix('>')?.to_string())
    })
}

impl InboxClient for RealInboxClient {
    fn viewer(&self) -> Result<Viewer> {
        let v: Value = self.get("user", &self.url("user"))?.json().context("user: bad JSON")?;
        Ok(Viewer {
            login: v.get("login").and_then(Value::as_str).context("user: no login")?.to_string(),
            id: v.get("id").and_then(Value::as_u64).context("user: no id")?,
        })
    }

    fn probe(&self, previous: Option<&Validators>) -> Result<Probe> {
        let url = self.url("notifications?all=true&per_page=1");
        let response = self.send("notifications", &|| {
            let mut request = self.http.get(&url);
            if let Some(etag) = previous.and_then(|p| p.etag.as_deref()) {
                request = request.header("If-None-Match", etag);
            }
            if let Some(when) = previous.and_then(|p| p.last_modified.as_deref()) {
                request = request.header("If-Modified-Since", when);
            }
            request
        })?;
        let header = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
        let poll_interval = header("x-poll-interval").and_then(|s| s.parse().ok());
        let validators = Validators { etag: header("etag"), last_modified: header("last-modified") };
        if response.status().as_u16() == 304 {
            self.not_modified.fetch_add(1, Ordering::Relaxed);
            return Ok(Probe {
                modified: false,
                validators: previous.cloned().unwrap_or(validators),
                poll_interval,
            });
        }
        self.rest.fetch_add(1, Ordering::Relaxed);
        check_status("notifications", response)?;
        Ok(Probe { modified: true, validators, poll_interval })
    }

    fn notifications(&self, query: &NotificationQuery) -> Result<Vec<Value>> {
        // `is_done` is what the web UI's Done state is called here; it isn't
        // in the REST docs, but the endpoint honors it.
        let mut path = format!("notifications?all=true&is_done={}&per_page=50", query.done);
        for (name, value) in [("since", &query.since), ("before", &query.before)] {
            if let Some(value) = value {
                path.push_str(&format!("&{}={}", name, urlencoding::encode(value)));
            }
        }
        self.get_all_pages(if query.done { "done notifications" } else { "notifications" }, &path)
    }

    fn participated(&self, qualifier: &str, updated_since: &str) -> Result<Vec<String>> {
        let q = format!("{}:@me updated:>={}", qualifier, updated_since);
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let data = self.graphql("participation search", PARTICIPATED_QUERY, json!({"q": q, "endCursor": cursor}))?;
            let search = &data["search"];
            for node in search["nodes"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
                if let (Some(repo), Some(number)) =
                    (node["repository"]["nameWithOwner"].as_str(), node["number"].as_u64())
                {
                    out.push(format!("{}#{}", repo, number));
                }
            }
            match (search["pageInfo"]["hasNextPage"].as_bool(), search["pageInfo"]["endCursor"].as_str()) {
                (Some(true), Some(end)) => cursor = Some(end.to_string()),
                _ => return Ok(out),
            }
        }
    }

    fn timeline(&self, owner: &str, name: &str, number: u64) -> Result<Timeline> {
        let mut data = self.graphql("timeline", TIMELINE_QUERY, json!({"owner": owner, "name": name, "number": number}))?;
        let subject = &mut data["repository"]["issueOrPullRequest"];
        let author = subject["author"]["login"].as_str().map(str::to_string);
        let nodes = match subject["timelineItems"]["nodes"].take() {
            Value::Array(nodes) => nodes,
            _ => Vec::new(),
        };
        Ok(Timeline { author, nodes })
    }

    fn issue_id(&self, repo: &str, number: &str) -> Result<u64> {
        let v: Value = self
            .get("issue", &self.url(&format!("repos/{}/issues/{}", repo, number)))?
            .json()
            .context("issue: bad JSON")?;
        v.get("id").and_then(Value::as_u64).context("issue: no id")
    }

    fn discussion(&self, repo: &str, number: &str) -> Result<Discussion> {
        let v: Value = self
            .get("discussion", &self.url(&format!("repos/{}/discussions/{}", repo, number)))?
            .json()
            .context("discussion: bad JSON")?;
        Ok(Discussion {
            id: v.get("id").and_then(Value::as_u64).context("discussion: no id")?,
            page: v.get("html_url").and_then(Value::as_str).unwrap_or("").to_string(),
        })
    }

    fn review_requests(&self) -> Result<Vec<Value>> {
        let mut data = self.graphql("review search", REVIEW_REQUESTS_QUERY, json!({}))?;
        match data["search"]["nodes"].take() {
            Value::Array(nodes) => Ok(nodes),
            _ => Ok(Vec::new()),
        }
    }
}

/// A stand-in GitHub for tests: holds notifications (each with the hidden
/// "last notified" time and Done flag that the real API filters on),
/// timelines and so on, and logs every call.
#[cfg(test)]
pub mod fake {
    use super::*;
    use crate::inbox::rules::parse_iso;
    use std::collections::{HashMap, HashSet};

    pub struct FakeNotification {
        pub json: Value,
        pub notified_at: u64,
        pub done: bool,
    }

    pub struct FakeState {
        pub viewer: Viewer,
        pub notifications: Vec<FakeNotification>,
        /// What the next probes answer.
        pub modified: bool,
        pub etag: Option<String>,
        pub poll_interval: Option<u64>,
        /// (qualifier, "owner/name#123")
        pub participated: Vec<(String, String)>,
        /// keyed "owner/name#123"
        pub timelines: HashMap<String, Vec<Value>>,
        /// Who opened each PR/issue, by the same key as `timelines`.
        pub authors: HashMap<String, String>,
        pub issue_ids: HashMap<String, u64>,
        pub discussions: HashMap<String, Discussion>,
        pub reviews: Vec<Value>,
        /// Calls that fail: a call's log line, or its first word.
        pub failing: HashSet<String>,
        pub calls: Vec<String>,
    }

    pub struct FakeInboxClient {
        pub state: Mutex<FakeState>,
    }

    impl FakeInboxClient {
        pub fn new() -> Self {
            FakeInboxClient {
                state: Mutex::new(FakeState {
                    viewer: Viewer { login: "me".into(), id: 12345 },
                    notifications: Vec::new(),
                    modified: true,
                    etag: Some("stamp-1".into()),
                    poll_interval: None,
                    participated: Vec::new(),
                    timelines: HashMap::new(),
                    authors: HashMap::new(),
                    issue_ids: HashMap::new(),
                    discussions: HashMap::new(),
                    reviews: Vec::new(),
                    failing: HashSet::new(),
                    calls: Vec::new(),
                }),
            }
        }

        pub fn with<R>(&self, f: impl FnOnce(&mut FakeState) -> R) -> R {
            f(&mut self.state.lock().unwrap())
        }

        /// The calls made since the last time this was asked.
        pub fn take_calls(&self) -> Vec<String> {
            std::mem::take(&mut self.state.lock().unwrap().calls)
        }

        fn call(&self, line: String) -> Result<std::sync::MutexGuard<'_, FakeState>> {
            let mut state = self.state.lock().unwrap();
            state.calls.push(line.clone());
            let op = line.split(' ').next().unwrap_or("").to_string();
            if state.failing.contains(&line) || state.failing.contains(&op) {
                bail!("{}: HTTP 502 synthetic failure", op);
            }
            Ok(state)
        }
    }

    impl InboxClient for FakeInboxClient {
        fn viewer(&self) -> Result<Viewer> {
            Ok(self.call("viewer".into())?.viewer.clone())
        }

        fn probe(&self, previous: Option<&Validators>) -> Result<Probe> {
            let sent = previous.and_then(|p| p.etag.as_deref()).unwrap_or("-");
            let state = self.call(format!("probe {}", sent))?;
            Ok(Probe {
                modified: state.modified,
                validators: Validators { etag: state.etag.clone(), last_modified: None },
                poll_interval: state.poll_interval,
            })
        }

        fn notifications(&self, query: &NotificationQuery) -> Result<Vec<Value>> {
            let state = self.call(format!(
                "notifications done={} since={} before={}",
                query.done,
                query.since.as_deref().unwrap_or("-"),
                query.before.as_deref().unwrap_or("-")
            ))?;
            let bound = |s: &Option<String>| s.as_deref().map(|s| parse_iso(s).expect("ISO time"));
            let (since, before) = (bound(&query.since), bound(&query.before));
            Ok(state
                .notifications
                .iter()
                .filter(|n| n.done == query.done)
                .filter(|n| since.is_none_or(|s| n.notified_at >= s))
                .filter(|n| before.is_none_or(|b| n.notified_at <= b))
                .map(|n| n.json.clone())
                .collect())
        }

        fn participated(&self, qualifier: &str, updated_since: &str) -> Result<Vec<String>> {
            let state = self.call(format!("participated {} {}", qualifier, updated_since))?;
            Ok(state.participated.iter().filter(|(q, _)| q == qualifier).map(|(_, k)| k.clone()).collect())
        }

        fn timeline(&self, owner: &str, name: &str, number: u64) -> Result<Timeline> {
            let key = format!("{}/{}#{}", owner, name, number);
            let state = self.call(format!("timeline {}", key))?;
            Ok(Timeline {
                author: state.authors.get(&key).cloned(),
                nodes: state.timelines.get(&key).cloned().unwrap_or_default(),
            })
        }

        fn issue_id(&self, repo: &str, number: &str) -> Result<u64> {
            let key = format!("{}#{}", repo, number);
            let state = self.call(format!("issue_id {}", key))?;
            state.issue_ids.get(&key).copied().context("issue: HTTP 404")
        }

        fn discussion(&self, repo: &str, number: &str) -> Result<Discussion> {
            let key = format!("{}#{}", repo, number);
            let state = self.call(format!("discussion {}", key))?;
            state.discussions.get(&key).cloned().context("discussion: HTTP 404")
        }

        fn review_requests(&self) -> Result<Vec<Value>> {
            Ok(self.call("reviews".into())?.reviews.clone())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tiny_http::{Header, Response, Server};

    /// What the stub server saw of one request.
    #[derive(Debug, Clone)]
    struct Seen {
        method: String,
        url: String,
        authorization: Option<String>,
        if_modified_since: Option<String>,
        if_none_match: Option<String>,
        body: String,
    }

    type Reply = (u16, Vec<(String, String)>, String);

    /// A local HTTP server standing in for api.github.com: answers each
    /// request with `respond(seen, base_url)` and records it.
    fn stub(respond: impl Fn(&Seen, &str) -> Reply + Send + 'static) -> (String, Arc<Mutex<Vec<Seen>>>) {
        let server = Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://{}", server.server_addr().to_ip().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (log, base_for_thread) = (Arc::clone(&seen), base.clone());
        std::thread::spawn(move || {
            for mut request in server.incoming_requests() {
                let header = |name: &str| {
                    request
                        .headers()
                        .iter()
                        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
                        .map(|h| h.value.as_str().to_string())
                };
                let mut body = String::new();
                let (authorization, if_modified_since) = (header("authorization"), header("if-modified-since"));
                let if_none_match = header("if-none-match");
                let _ = request.as_reader().read_to_string(&mut body);
                let one = Seen {
                    method: request.method().as_str().to_string(),
                    url: request.url().to_string(),
                    authorization,
                    if_modified_since,
                    if_none_match,
                    body,
                };
                log.lock().unwrap().push(one.clone());
                let (status, headers, text) = respond(&one, &base_for_thread);
                let mut response = Response::from_string(text).with_status_code(status);
                for (name, value) in headers {
                    response.add_header(Header::from_bytes(name.as_bytes(), value.as_bytes()).unwrap());
                }
                let _ = request.respond(response);
            }
        });
        (base, seen)
    }

    fn client(base: &str) -> RealInboxClient {
        RealInboxClient::with_base(base, Box::new(|| Ok("test-token".to_string()))).unwrap()
    }

    fn ok(body: &str) -> Reply {
        (200, vec![], body.to_string())
    }

    #[test]
    fn viewer_sends_the_token_and_reads_login_and_id() {
        let (base, seen) = stub(|_, _| ok(r#"{"login": "me", "id": 12345}"#));
        let c = client(&base);
        assert_eq!(c.viewer().unwrap(), Viewer { login: "me".into(), id: 12345 });
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].url, "/user");
        assert_eq!(seen[0].authorization.as_deref(), Some("Bearer test-token"));
        assert_eq!(c.call_counts(), CallCounts { rest: 1, graphql: 0, not_modified: 0 });
    }

    #[test]
    fn probe_modified_then_not_modified() {
        let (base, seen) = stub(|req, _| match &req.if_none_match {
            Some(_) => (304, vec![("X-Poll-Interval".into(), "75".into())], String::new()),
            None => (
                200,
                vec![
                    ("ETag".into(), "\"abc123\"".into()),
                    ("Last-Modified".into(), "Thu, 01 Jan 2026 00:00:00 GMT".into()),
                    ("X-Poll-Interval".into(), "60".into()),
                ],
                "[]".into(),
            ),
        });
        let c = client(&base);
        let first = c.probe(None).unwrap();
        let validators = Validators {
            etag: Some("\"abc123\"".into()),
            last_modified: Some("Thu, 01 Jan 2026 00:00:00 GMT".into()),
        };
        assert_eq!(first, Probe { modified: true, validators: validators.clone(), poll_interval: Some(60) });
        let second = c.probe(Some(&first.validators)).unwrap();
        assert_eq!(second, Probe { modified: false, validators, poll_interval: Some(75) });
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].url, "/notifications?all=true&per_page=1");
        assert_eq!((seen[0].if_none_match.as_deref(), seen[0].if_modified_since.as_deref()), (None, None));
        assert_eq!(seen[1].if_none_match.as_deref(), Some("\"abc123\""));
        assert_eq!(seen[1].if_modified_since.as_deref(), Some("Thu, 01 Jan 2026 00:00:00 GMT"));
        // the 304 was free
        assert_eq!(c.call_counts(), CallCounts { rest: 1, graphql: 0, not_modified: 1 });
    }

    #[test]
    fn notifications_follow_next_links_and_encode_the_window() {
        let (base, seen) = stub(|req, base| {
            if req.url.contains("page=2") {
                ok(r#"[{"id": "3"}]"#)
            } else {
                let link = format!("<{}/notifications?page=2>; rel=\"next\", <{}/notifications?page=9>; rel=\"last\"", base, base);
                (200, vec![("Link".into(), link)], r#"[{"id": "1"}, {"id": "2"}]"#.into())
            }
        });
        let c = client(&base);
        let query = NotificationQuery {
            done: false,
            since: Some("2026-01-01T00:00:00Z".into()),
            before: Some("2026-01-01T00:05:00Z".into()),
        };
        let got = c.notifications(&query).unwrap();
        assert_eq!(got.iter().map(|n| n["id"].as_str().unwrap()).collect::<Vec<_>>(), ["1", "2", "3"]);
        let seen = seen.lock().unwrap();
        assert_eq!(
            seen[0].url,
            "/notifications?all=true&is_done=false&per_page=50&since=2026-01-01T00%3A00%3A00Z&before=2026-01-01T00%3A05%3A00Z"
        );
        assert_eq!(seen.len(), 2);
    }

    #[test]
    fn done_notifications_ask_for_is_done_true() {
        let (base, seen) = stub(|_, _| ok("[]"));
        client(&base).notifications(&NotificationQuery { done: true, since: None, before: None }).unwrap();
        assert_eq!(seen.lock().unwrap()[0].url, "/notifications?all=true&is_done=true&per_page=50");
    }

    #[test]
    fn next_links_to_other_hosts_are_not_followed() {
        let (base, seen) = stub(|_, _| {
            (200, vec![("Link".into(), "<http://203.0.113.1/steal>; rel=\"next\"".into())], "[]".into())
        });
        client(&base).notifications(&NotificationQuery::default()).unwrap();
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn http_errors_carry_status_and_message_but_never_the_token() {
        let (base, _) = stub(|_, _| (403, vec![], r#"{"message": "API rate limit\u001b exceeded"}"#.into()));
        let err = client(&base).notifications(&NotificationQuery::default()).unwrap_err().to_string();
        assert_eq!(err, "notifications: HTTP 403 API rate limit exceeded");
        assert!(!err.contains("test-token"));
        let err = client(&base).probe(None).unwrap_err().to_string();
        assert!(err.starts_with("notifications: HTTP 403"), "{err}");
    }

    #[test]
    fn non_array_notifications_are_an_error() {
        let (base, _) = stub(|_, _| ok(r#"{"oops": true}"#));
        assert!(client(&base).notifications(&NotificationQuery::default()).is_err());
    }

    #[test]
    fn a_stale_token_is_refreshed_once() {
        let (base, seen) = stub(|req, _| match req.authorization.as_deref() {
            Some("Bearer token-2") => ok(r#"{"login": "me", "id": 1}"#),
            _ => (401, vec![], r#"{"message": "Bad credentials"}"#.into()),
        });
        let issued = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&issued);
        let c = RealInboxClient::with_base(
            &base,
            Box::new(move || Ok(format!("token-{}", counter.fetch_add(1, Ordering::SeqCst) + 1))),
        )
        .unwrap();
        assert_eq!(c.viewer().unwrap().login, "me");
        assert_eq!(issued.load(Ordering::SeqCst), 2);
        assert_eq!(seen.lock().unwrap().len(), 2);
        // the good token is kept
        c.viewer().unwrap();
        assert_eq!(issued.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn persistent_401_is_an_error() {
        let (base, _) = stub(|_, _| (401, vec![], r#"{"message": "Bad credentials"}"#.into()));
        assert_eq!(client(&base).viewer().unwrap_err().to_string(), "user: HTTP 401 Bad credentials");
    }

    #[test]
    fn token_source_failure_is_reported() {
        let c = RealInboxClient::with_base("http://127.0.0.1:1", Box::new(|| bail!("no gh"))).unwrap();
        assert_eq!(c.viewer().unwrap_err().to_string(), "no gh");
    }

    #[test]
    fn unreachable_host_is_an_error_naming_the_call() {
        let c = client("http://127.0.0.1:1");
        assert!(c.viewer().unwrap_err().to_string().starts_with("user: "));
    }

    #[test]
    fn participated_pages_through_search() {
        let (base, seen) = stub(|req, _| {
            let body: Value = serde_json::from_str(&req.body).unwrap();
            if body["variables"]["endCursor"].is_null() {
                ok(r#"{"data": {"search": {"pageInfo": {"hasNextPage": true, "endCursor": "c1"},
                     "nodes": [{"number": 1, "repository": {"nameWithOwner": "acme/widgets"}}, {}]}}}"#)
            } else {
                ok(r#"{"data": {"search": {"pageInfo": {"hasNextPage": false, "endCursor": "c2"},
                     "nodes": [{"number": 2, "repository": {"nameWithOwner": "acme/gadgets"}}]}}}"#)
            }
        });
        let c = client(&base);
        assert_eq!(c.participated("commenter", "2026-01-01").unwrap(), ["acme/widgets#1", "acme/gadgets#2"]);
        let seen = seen.lock().unwrap();
        assert_eq!((seen[0].method.as_str(), seen[0].url.as_str()), ("POST", "/graphql"));
        let first: Value = serde_json::from_str(&seen[0].body).unwrap();
        assert_eq!(first["variables"]["q"], "commenter:@me updated:>=2026-01-01");
        assert_eq!(first["query"], PARTICIPATED_QUERY);
        let second: Value = serde_json::from_str(&seen[1].body).unwrap();
        assert_eq!(second["variables"]["endCursor"], "c1");
        assert_eq!(c.call_counts(), CallCounts { rest: 0, graphql: 2, not_modified: 0 });
    }

    #[test]
    fn timeline_returns_author_and_nodes_or_nothing() {
        let (base, seen) = stub(|req, _| {
            if req.body.contains("\"number\":7") {
                ok(r#"{"data": {"repository": {"issueOrPullRequest": {"author": {"login": "alice"},
                       "timelineItems": {"nodes": [{"__typename": "IssueComment"}]}}}}}"#)
            } else {
                ok(r#"{"data": {"repository": {"issueOrPullRequest": null}}}"#)
            }
        });
        let c = client(&base);
        let t = c.timeline("acme", "widgets", 7).unwrap();
        assert_eq!((t.author.as_deref(), t.nodes.len()), (Some("alice"), 1));
        assert_eq!(c.timeline("acme", "widgets", 8).unwrap(), Timeline::default());
        let body: Value = serde_json::from_str(&seen.lock().unwrap()[0].body).unwrap();
        assert_eq!(body["variables"], json!({"owner": "acme", "name": "widgets", "number": 7}));
    }

    #[test]
    fn graphql_errors_fail_the_call() {
        let (base, _) = stub(|_, _| ok(r#"{"data": null, "errors": [{"message": "Something went wrong"}]}"#));
        let c = client(&base);
        assert_eq!(c.timeline("a", "b", 1).unwrap_err().to_string(), "timeline: Something went wrong");
        assert_eq!(c.review_requests().unwrap_err().to_string(), "review search: Something went wrong");
        let (base, _) = stub(|_, _| ok("{}"));
        assert_eq!(client(&base).review_requests().unwrap_err().to_string(), "review search: no data");
    }

    #[test]
    fn issue_id_and_review_requests() {
        let (base, seen) = stub(|req, _| {
            if req.url == "/repos/acme/widgets/issues/42" {
                ok(r#"{"id": 9001, "number": 42}"#)
            } else if req.url == "/repos/acme/widgets/discussions/43" {
                ok(r#"{"id": 9002, "number": 43, "html_url": "https://github.com/orgs/acme/discussions/43"}"#)
            } else {
                ok(r#"{"data": {"search": {"nodes": [{"number": 5}, {"number": 6}]}}}"#)
            }
        });
        let c = client(&base);
        assert_eq!(c.issue_id("acme/widgets", "42").unwrap(), 9001);
        assert_eq!(
            c.discussion("acme/widgets", "43").unwrap(),
            Discussion { id: 9002, page: "https://github.com/orgs/acme/discussions/43".into() }
        );
        assert_eq!(c.review_requests().unwrap().len(), 2);
        assert_eq!(seen.lock().unwrap().len(), 3);
    }

    #[test]
    fn next_link_parsing() {
        assert_eq!(
            next_link("<https://x/a?page=2>; rel=\"next\", <https://x/a?page=5>; rel=\"last\"").as_deref(),
            Some("https://x/a?page=2")
        );
        assert_eq!(next_link("<https://x/a?page=1>; rel=\"prev\""), None);
        assert_eq!(next_link(""), None);
    }

    #[test]
    fn fake_filters_like_the_api() {
        use fake::*;
        let c = FakeInboxClient::new();
        c.with(|s| {
            s.notifications.push(FakeNotification { json: json!({"id": "1"}), notified_at: 100, done: false });
            s.notifications.push(FakeNotification { json: json!({"id": "2"}), notified_at: 200, done: false });
            s.notifications.push(FakeNotification { json: json!({"id": "3"}), notified_at: 200, done: true });
        });
        let ids = |q: NotificationQuery| -> Vec<String> {
            c.notifications(&q).unwrap().iter().map(|n| n["id"].as_str().unwrap().to_string()).collect()
        };
        assert_eq!(ids(NotificationQuery::default()), ["1", "2"]);
        assert_eq!(ids(NotificationQuery { done: true, ..Default::default() }), ["3"]);
        assert_eq!(ids(NotificationQuery { since: Some("1970-01-01T00:02:30Z".into()), ..Default::default() }), ["2"]);
        assert_eq!(ids(NotificationQuery { before: Some("1970-01-01T00:02:30Z".into()), ..Default::default() }), ["1"]);
        c.with(|s| s.failing.insert("reviews".into()));
        assert!(c.review_requests().is_err());
        assert_eq!(c.take_calls().len(), 5);
    }
}
