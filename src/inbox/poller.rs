// The inbox poller: a thread inside `pr-loop hub` that keeps the cache file
// up to date. Its working state lives in memory; the cache file is its
// output (and, at startup, its seed).
//
// Each cycle starts with a conditional request for the top of the
// notifications list (If-None-Match), which GitHub answers 304, at no cost
// to the rate limit, when nothing new has been sent to you. Then one of:
//
//   Full         every 15 minutes: page through the whole notifications list.
//   Incremental  when something is new (or on a manual refresh, or after five
//                quiet minutes just in case): ask only for threads notified
//                since the last such query, and threads marked Done since.
//   Light        when nothing is new: only the checks below.
//
// Two things about GitHub's notifications API shape all this:
//
// * `since`/`before` don't filter on a thread's `updated_at` but on the time
//   you were last *notified* about it, which the API never returns (your own
//   actions, like merging, move updated_at without notifying you). So each
//   thread carries `notified`, a window known to contain that time: whenever
//   a thread turns up in a "since" query it is stamped with that query's
//   window. Windows under about two minutes are ignored by GitHub.
//
// * Marking a thread Done (on the web, say) changes none of its timestamps,
//   so no "what's new" query notices. For each thread currently shown, every
//   non-full cycle asks whether it is still listed within its notification
//   window, and drops it if not. A thread with no window yet (first seen in a
//   full sweep) gets a guessed one; a guess can confirm a thread is there but
//   never that it's gone. Hidden threads wait for the next full sweep.
//
// Which threads are shown is sticky (see `rules.rs`): a thread has to earn
// its way in, and then stays until you mark it Done or act on it. The set of
// shown threads is part of the state, and survives a restart through the
// cache file's `threads` list.
//
// A failed cycle leaves the previous state and cache alone and writes the
// reason to the error file; a failed per-thread call (timeline, issue id)
// just keeps that thread's previous answer and tries again next cycle.

use super::client::{Discussion, InboxClient, NotificationQuery, Timeline, Validators, Viewer};
use super::rules::{self, BotRules, WindowKind};
use super::{referrer, Cache, Review, Thread, Window};
use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// A full sweep at least this often.
const FULL_SECS: u64 = 900;
/// Without news, look for news the long way at least this often.
const QUIET_SECS: u64 = 300;
/// "Since" queries reach this far back before the last one, so nothing
/// notified mid-cycle is missed.
const SINCE_OVERLAP_SECS: u64 = 120;
/// Participation searches reach further back: search indexing can lag.
const PARTICIPATION_OVERLAP_SECS: u64 = 600;
/// Seconds between cycles, unless GitHub's X-Poll-Interval asks for more.
const MIN_POLL_SECS: u64 = 60;
const TIMELINE_WORKERS: usize = 4;

pub struct Settings {
    pub bots: BotRules,
    /// How far back "PRs/issues you took part in" goes.
    pub participation_days: u64,
    pub cache_path: PathBuf,
}

impl Settings {
    pub fn from_config(cfg: &crate::config::Config) -> Result<Self> {
        Ok(Settings {
            bots: BotRules::new(&cfg.inbox_ignore_bot_logins(), cfg.inbox.bot_comment_pattern.as_deref())
                .context("[inbox] bot_comment_pattern is not a valid regex")?,
            participation_days: cfg.inbox_participation_days(),
            cache_path: super::cache_path(cfg).context("no cache path (HOME not set?)")?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Full,
    Incremental,
    Light,
}

/// What the poller remembers between cycles.
#[derive(Default)]
pub struct State {
    /// Every thread in the inbox, shown or hidden.
    threads: Vec<Thread>,
    /// Ids of the threads shown as of the last cycle.
    shown: HashSet<String>,
    participated: BTreeSet<String>,
    reviews: Vec<Review>,
    full_at: u64,
    /// When the last "since" query (or full sweep) ran.
    since_at: u64,
    /// The last probe's validators, for the next conditional request.
    validators: Option<Validators>,
    poll_interval: u64,
    viewer: Option<Viewer>,
    subjects: Subjects,
}

/// What's been looked up about the threads' subjects, by "owner/name#123"
/// (issues, PRs and discussions share one sequence of numbers per repo).
#[derive(Default)]
struct Subjects {
    /// Issue database ids (a PR goes by its issue's), for referrer ids.
    issues: HashMap<String, u64>,
    /// Discussions' database ids and real pages.
    discussions: HashMap<String, Discussion>,
}

impl State {
    /// Starts from a previous run's cache file, so a restart keeps what was
    /// learned about each thread (its notification window above all).
    pub fn from_cache(cache: Option<Cache>) -> Self {
        let Some(cache) = cache else { return State::default() };
        let shown = cache.threads.iter().map(|t| t.id.clone()).collect();
        State {
            threads: cache.threads.into_iter().chain(cache.hidden).collect(),
            shown,
            participated: cache.participated.into_iter().filter(|k| rules::is_participation_key(k)).collect(),
            reviews: cache.reviews,
            full_at: cache.full_at,
            // Everything up to the last full sweep is certainly accounted for.
            since_at: cache.full_at,
            ..State::default()
        }
    }

    /// Seconds to wait before the next cycle.
    pub fn poll_interval(&self) -> u64 {
        self.poll_interval.max(MIN_POLL_SECS)
    }
}

/// What a cycle produces, to be committed to `State` only if all of it worked.
struct Next {
    threads: Vec<Thread>,
    shown: HashSet<String>,
    participated: BTreeSet<String>,
    reviews: Vec<Review>,
    full_at: u64,
    since_at: u64,
}

/// Results of window queries, so one cycle never asks for a window twice.
type WindowCache = HashMap<(u64, u64), Option<Vec<Value>>>;

/// Runs one cycle. On error `state` is as it was (apart from harmless
/// lookups: who you are, issue ids).
pub fn run_cycle(
    state: &mut State,
    client: &dyn InboxClient,
    settings: &Settings,
    now: u64,
    forced: bool,
) -> Result<(Cache, Mode)> {
    let viewer = match &state.viewer {
        Some(v) => v.clone(),
        None => {
            let v = client.viewer()?;
            state.viewer = Some(v.clone());
            v
        }
    };
    let probe = client.probe(state.validators.as_ref())?;
    if let Some(secs) = probe.poll_interval {
        state.poll_interval = secs;
    }
    let mut mode = if state.full_at == 0 || now.saturating_sub(state.full_at) >= FULL_SECS {
        Mode::Full
    } else if probe.modified || forced || now.saturating_sub(state.since_at) >= QUIET_SECS {
        Mode::Incremental
    } else {
        Mode::Light
    };
    let mut windows = WindowCache::new();
    let mut subjects = std::mem::take(&mut state.subjects);
    let result = loop {
        match attempt(state, client, settings, &viewer, now, mode, &mut windows, &mut subjects) {
            // A light cycle that finds a thread gone doesn't trust itself: a
            // thread also leaves its window when you're notified about it
            // again, which only a "since" query can tell apart.
            Ok(None) => mode = Mode::Incremental,
            Ok(Some(next)) => break Ok(next),
            Err(e) => break Err(e),
        }
    };
    state.subjects = subjects;
    let next = result?;

    let (shown, hidden): (Vec<Thread>, Vec<Thread>) =
        next.threads.iter().cloned().partition(|t| next.shown.contains(&t.id));
    let cache = Cache {
        fetched_at: now,
        full_at: next.full_at,
        threads: shown,
        hidden,
        reviews: next.reviews.clone(),
        participated: next.participated.iter().cloned().collect(),
    };
    state.threads = next.threads;
    state.shown = next.shown;
    state.participated = next.participated;
    state.reviews = next.reviews;
    state.full_at = next.full_at;
    state.since_at = next.since_at;
    state.validators = Some(probe.validators);
    Ok((cache, mode))
}

/// One try at a cycle in `mode`. `Ok(None)` means a light cycle should be
/// redone as an incremental one.
#[allow(clippy::too_many_arguments)]
fn attempt(
    state: &State,
    client: &dyn InboxClient,
    settings: &Settings,
    viewer: &Viewer,
    now: u64,
    mode: Mode,
    windows: &mut WindowCache,
    subjects: &mut Subjects,
) -> Result<Option<Next>> {
    let old: HashMap<&str, &Thread> = state.threads.iter().map(|t| (t.id.as_str(), t)).collect();
    let mut seen: HashSet<String> = HashSet::new();
    let mut threads: Vec<Thread>;
    let mut participated = state.participated.clone();
    let (mut full_at, mut since_at) = (state.full_at, state.since_at);

    if mode == Mode::Light {
        threads = state.threads.clone();
    } else {
        // Threads you were notified about since the last such query. On a
        // full sweep this is only for stamping their windows.
        let since = (state.since_at > 0).then(|| rules::iso(state.since_at.saturating_sub(SINCE_OVERLAP_SECS)));
        let mut fresh: Vec<Thread> = Vec::new();
        if let Some(since) = &since {
            let query = NotificationQuery { done: false, since: Some(since.clone()), before: None };
            fresh = client.notifications(&query)?.iter().filter_map(rules::thread_from_notification).collect();
            seen = fresh.iter().map(|t| t.id.clone()).collect();
        }

        // PRs/issues you've taken part in: the whole period on a full sweep,
        // else the known set plus whatever was updated lately.
        let updated_since = if mode == Mode::Full {
            participated.clear();
            rules::iso_date(now.saturating_sub(settings.participation_days * 86400))
        } else {
            rules::iso(state.since_at.saturating_sub(PARTICIPATION_OVERLAP_SECS))
        };
        for qualifier in ["reviewed-by", "commenter"] {
            participated.extend(
                client
                    .participated(qualifier, &updated_since)?
                    .into_iter()
                    .filter(|k| rules::is_participation_key(k)),
            );
        }
        fresh.retain(|t| rules::keep(t, &participated));

        if mode == Mode::Full {
            threads = client
                .notifications(&NotificationQuery::default())?
                .iter()
                .filter_map(rules::thread_from_notification)
                .filter(|t| rules::keep(t, &participated))
                .collect();
            full_at = now;
        } else {
            // Threads notified since then replace ours (those whose reason no
            // longer qualifies are in `seen` but not `fresh`, so they go),
            // and threads marked Done since then are dropped.
            let query = NotificationQuery { done: true, since: since.clone(), before: None };
            let done: HashSet<String> = client
                .notifications(&query)?
                .iter()
                .filter_map(rules::thread_from_notification)
                .map(|t| t.id)
                .collect();
            threads = state
                .threads
                .iter()
                .filter(|t| !seen.contains(&t.id) && !done.contains(&t.id))
                .cloned()
                .collect();
            threads.extend(fresh);
        }
        since_at = now;

        // What was known about each thread carries over; threads in the
        // "since" query get that query's window.
        let window = since.map(|from| Window { from, to: rules::iso(now) });
        for t in &mut threads {
            if let Some(o) = old.get(t.id.as_str()) {
                t.notified = t.notified.take().or_else(|| o.notified.clone());
                t.activity = t.activity.take().or_else(|| o.activity.clone());
                t.last = t.last.take().or_else(|| o.last.clone());
                t.last_key = t.last_key.take().or_else(|| o.last_key.clone());
                t.author = t.author.take().or_else(|| o.author.clone());
                t.referrer = t.referrer.take().or_else(|| o.referrer.clone());
            }
            if seen.contains(&t.id) {
                t.notified = window.clone();
            }
        }
    }

    if mode != Mode::Full {
        let mut gone: HashSet<String> = HashSet::new();
        for check in rules::plan_done_checks(&threads, &seen, &state.shown) {
            let listed = windows.entry((check.from, check.to)).or_insert_with(|| {
                let query = NotificationQuery {
                    done: false,
                    since: Some(rules::iso(check.from)),
                    before: Some(rules::iso(check.to)),
                };
                client.notifications(&query).ok()
            });
            // A failed query settles nothing.
            let Some(listed) = listed else { continue };
            let found = listed
                .iter()
                .filter_map(rules::thread_from_notification)
                .find(|n| n.id == check.id);
            let Some(t) = threads.iter_mut().find(|t| t.id == check.id) else { continue };
            match (found, check.kind) {
                (Some(current), kind) => {
                    if kind == WindowKind::Guess {
                        t.notified = Some(check.window());
                    }
                    // While we're here: this is the thread as it is now, so
                    // its unread mark follows what you do on the web (which
                    // notifies nobody) without waiting for a full sweep, and
                    // a changed updated_at gets its activity looked at again
                    // (your own comment, say, which is what hides it).
                    if rules::keep(&current, &participated) {
                        t.reason = current.reason;
                        t.unread = current.unread;
                        t.updated_at = current.updated_at;
                        t.last_read_at = current.last_read_at;
                        t.title = current.title;
                    }
                }
                (None, WindowKind::Known) => {
                    gone.insert(check.id.clone());
                }
                (None, WindowKind::Guess) => {}
            }
        }
        if !gone.is_empty() && mode == Mode::Light {
            return Ok(None);
        }
        threads.retain(|t| !gone.contains(&t.id));
    }

    refresh_activity(&mut threads, client, &viewer.login, &settings.bots);

    let reviews = rules::reviews_from_search(&client.review_requests()?, &viewer.login);

    threads.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    // A thread already shown stays until you act on it; any other has to
    // earn its way in. (One that left the inbox isn't in `threads`, so if it
    // comes back it starts over.)
    let shown: HashSet<String> = threads
        .iter()
        .filter(|t| {
            if state.shown.contains(&t.id) { !rules::is_hidden_once_shown(t) } else { !rules::is_hidden(t) }
        })
        .map(|t| t.id.clone())
        .collect();
    for t in threads.iter_mut().filter(|t| shown.contains(&t.id)) {
        add_notification_link(t, client, viewer, subjects);
    }

    Ok(Some(Next { threads, shown, participated, reviews, full_at, since_at }))
}

/// Recomputes `last`/`activity` (and learns who opened it) for every
/// PR/issue thread whose key changed
/// (one GraphQL call each, a few at a time). A thread whose call fails keeps
/// what it had, old key included, so it's tried again next cycle.
fn refresh_activity(threads: &mut [Thread], client: &dyn InboxClient, me: &str, bots: &BotRules) {
    struct Job {
        index: usize,
        owner: String,
        name: String,
        number: u64,
    }
    let jobs: Vec<Job> = threads
        .iter()
        .enumerate()
        .filter(|(_, t)| rules::has_timeline(t) && t.last_key.as_deref() != Some(rules::last_key(t, bots).as_str()))
        .filter_map(|(index, t)| {
            let (owner, name) = t.repo.split_once('/')?;
            Some(Job { index, owner: owner.to_string(), name: name.to_string(), number: t.number.parse().ok()? })
        })
        .collect();
    if jobs.is_empty() {
        return;
    }
    let next_job = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<Timeline>>> = Mutex::new(vec![None; jobs.len()]);
    std::thread::scope(|scope| {
        for _ in 0..TIMELINE_WORKERS.min(jobs.len()) {
            scope.spawn(|| loop {
                let i = next_job.fetch_add(1, Ordering::Relaxed);
                let Some(job) = jobs.get(i) else { break };
                let nodes = client.timeline(&job.owner, &job.name, job.number).ok();
                results.lock().unwrap()[i] = nodes;
            });
        }
    });
    for (job, timeline) in jobs.iter().zip(results.into_inner().unwrap()) {
        let Some(Timeline { author, nodes }) = timeline else { continue };
        let t = &mut threads[job.index];
        if let Some(author) = author.map(|a| clean_login(&a)).filter(|a| !a.is_empty()) {
            t.author = Some(author);
        }
        // A timeline with nothing worth a line leaves the thread as it was
        // (shown, if it never had activity: say, an issue that mentions you
        // in its description).
        if let Some((last, activity)) = rules::evaluate_timeline(&nodes, me, rules::is_core_reason(&t.reason), bots) {
            t.last = Some(last);
            t.activity = Some(activity);
        }
        t.last_key = Some(rules::last_key(t, bots));
    }
}

/// A login as shown: GitHub's are letters, digits and dashes (plus "[bot]").
fn clean_login(login: &str) -> String {
    login.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '[' | ']')).take(64).collect()
}

/// Points a thread's link at its page with GitHub's notification bar, given
/// its referrer id (which costs one API call the first time: the issue's or
/// discussion's database id).
///
/// A discussion is looked up once per run even when its referrer id came from
/// the cache file, because the lookup also says where its page is: an
/// organization's discussions live at `/orgs/{org}/discussions/{n}`, and the
/// redirect there from the repo's URL drops the query string, and the
/// notification bar with it.
fn add_notification_link(t: &mut Thread, client: &dyn InboxClient, viewer: &Viewer, subjects: &mut Subjects) {
    let is_discussion = t.kind == "Discussion" && !t.number.is_empty();
    if !(rules::has_timeline(t) || is_discussion) || t.repo_id.is_empty() || t.page.is_empty() {
        return;
    }
    let key = rules::participation_key(&t.repo, &t.number);
    if is_discussion {
        if !subjects.discussions.contains_key(&key) {
            if let Ok(d) = client.discussion(&t.repo, &t.number) {
                subjects.discussions.insert(key.clone(), d);
            }
        }
        if let Some(d) = subjects.discussions.get(&key) {
            if rules::is_github_page_url(&d.page) {
                t.page = d.page.clone();
            }
            let subject = referrer::Subject::Discussion(d.id);
            t.referrer = Some(referrer::notification_referrer_id(viewer.id, &t.repo_id, subject));
        }
    } else if t.referrer.as_deref().is_none_or(|r| !referrer::is_referrer_id(r)) {
        let id = match subjects.issues.get(&key) {
            Some(id) => *id,
            None => match client.issue_id(&t.repo, &t.number) {
                Ok(id) => {
                    subjects.issues.insert(key, id);
                    id
                }
                Err(_) => return,
            },
        };
        t.referrer = Some(referrer::notification_referrer_id(viewer.id, &t.repo_id, referrer::Subject::Issue(id)));
    }
    if let Some(r) = t.referrer.as_deref().filter(|r| referrer::is_referrer_id(r)) {
        t.url = rules::thread_url(&t.page, r, &t.anchor);
    }
}

// --- the cache and error files ---

#[cfg(unix)]
fn private_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    // in case it already existed with other permissions
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

#[cfg(not(unix))]
fn private_file(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::create(path)
}

/// Writes `contents` to `path` atomically (temp file + rename), readable
/// only by you: the cache holds private repos' titles.
fn write_private(path: &Path, contents: &[u8]) -> Result<()> {
    use std::io::Write;
    let dir = path.parent().context("cache path has no directory")?;
    if !dir.exists() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let name = path.file_name().context("cache path has no file name")?.to_string_lossy();
    let tmp = dir.join(format!(".{}.{}.tmp", name, std::process::id()));
    let written = private_file(&tmp)
        .and_then(|mut f| f.write_all(contents))
        .and_then(|_| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written.with_context(|| format!("write {}", path.display()))
}

pub fn write_cache(path: &Path, cache: &Cache) -> Result<()> {
    write_private(path, &serde_json::to_vec(cache).context("serialize cache")?)
}

/// Runs a cycle and records how it went: the cache on success (and the error
/// file removed), the error file on failure (and the cache left alone).
pub fn poll(state: &mut State, client: &dyn InboxClient, settings: &Settings, now: u64, forced: bool) -> Result<Mode> {
    let error_path = super::error_path(&settings.cache_path);
    let result = run_cycle(state, client, settings, now, forced)
        .and_then(|(cache, mode)| write_cache(&settings.cache_path, &cache).map(|_| mode));
    match &result {
        Ok(_) => {
            let _ = std::fs::remove_file(&error_path);
        }
        Err(e) => {
            let _ = write_private(&error_path, format!("{} {}\n", rules::iso(now), e).as_bytes());
        }
    }
    result
}

// --- the thread ---

/// How `pr-loop inbox refresh` (through the hub) asks the poller for a cycle
/// right now and waits for it.
#[derive(Default)]
pub struct RefreshHandle {
    requests: Mutex<Requests>,
    changed: Condvar,
}

#[derive(Default)]
struct Requests {
    requested: u64,
    /// The newest request a finished cycle started after.
    served: u64,
    was_ok: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshOutcome {
    Refreshed,
    /// The cycle ran and failed (the error file says why).
    Failed,
    TimedOut,
}

impl RefreshHandle {
    /// Asks for a cycle and waits until one that started afterwards finishes.
    pub fn refresh(&self, timeout: Duration) -> RefreshOutcome {
        let deadline = Instant::now() + timeout;
        let mut requests = self.requests.lock().unwrap();
        requests.requested += 1;
        let mine = requests.requested;
        self.changed.notify_all();
        while requests.served < mine {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return RefreshOutcome::TimedOut;
            };
            requests = self.changed.wait_timeout(requests, left).unwrap().0;
        }
        if requests.was_ok { RefreshOutcome::Refreshed } else { RefreshOutcome::Failed }
    }

    /// Whether anyone has ever asked for a refresh.
    #[cfg(test)]
    pub(crate) fn is_requested(&self) -> bool {
        self.requests.lock().unwrap().requested > 0
    }

    /// The newest request so far, if nobody has served it yet.
    fn pending(&self) -> (u64, bool) {
        let requests = self.requests.lock().unwrap();
        (requests.requested, requests.requested > requests.served)
    }

    fn serve(&self, upto: u64, was_ok: bool) {
        let mut requests = self.requests.lock().unwrap();
        requests.served = requests.served.max(upto);
        requests.was_ok = was_ok;
        self.changed.notify_all();
    }

    /// Sleeps for `duration`, or until someone asks for a refresh.
    fn sleep(&self, duration: Duration) {
        let deadline = Instant::now() + duration;
        let mut requests = self.requests.lock().unwrap();
        while requests.requested <= requests.served {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else { return };
            requests = self.changed.wait_timeout(requests, left).unwrap().0;
        }
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A refresh asked for this soon after a good cycle is answered with that
/// cycle, so nothing can make the hub hammer GitHub.
const REFRESH_FLOOR: Duration = Duration::from_secs(5);

/// The poller thread's body: cycles forever.
pub fn run(client: Arc<dyn InboxClient>, settings: Settings, handle: Arc<RefreshHandle>) {
    let mut state = State::from_cache(super::read_cache(&settings.cache_path));
    let mut last_good: Option<Instant> = None;
    let mut was_failing = false;
    loop {
        let (upto, forced) = handle.pending();
        if forced && last_good.is_some_and(|at| at.elapsed() < REFRESH_FLOOR) {
            handle.serve(upto, true);
        } else {
            let result = poll(&mut state, client.as_ref(), &settings, unix_now(), forced);
            match &result {
                // Errors name the failed call and GitHub's status, never
                // anything from the inbox itself.
                Err(e) => eprintln!("pr-loop hub: inbox: {}", e),
                Ok(_) if was_failing => eprintln!("pr-loop hub: inbox: recovered"),
                Ok(_) => {}
            }
            was_failing = result.is_err();
            last_good = result.is_ok().then(Instant::now);
            handle.serve(upto, result.is_ok());
        }
        handle.sleep(Duration::from_secs(state.poll_interval()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inbox::client::fake::{FakeInboxClient, FakeNotification};
    use crate::inbox::testutil::tempdir;
    use crate::inbox::{error_path, read_cache};
    use serde_json::json;

    /// 2026-03-01T12:00:00Z
    const T0: u64 = 1_772_366_400;

    fn settings(dir: &Path) -> Settings {
        Settings {
            bots: BotRules::new(&[], None).unwrap(),
            participation_days: 30,
            cache_path: dir.join("inbox.json"),
        }
    }

    fn notification(id: &str, number: u64, reason: &str, updated_at: u64) -> Value {
        json!({
            "id": id, "reason": reason, "unread": true, "updated_at": rules::iso(updated_at), "last_read_at": null,
            "subject": {"title": format!("Thing {number}"), "type": "PullRequest",
                        "url": format!("https://api.github.com/repos/acme/widgets/pulls/{number}"),
                        "latest_comment_url": null},
            "repository": {"id": 777, "full_name": "acme/widgets", "html_url": "https://github.com/acme/widgets"}
        })
    }

    fn comment(who: &str, at: u64) -> Value {
        json!({"__typename": "IssueComment", "author": {"__typename": "User", "login": who},
               "body": format!("words from {who}"), "createdAt": rules::iso(at)})
    }

    /// A GitHub with a notification about acme/widgets#`number`, last sent
    /// at `at`, on which `who` commented just before.
    fn add(client: &FakeInboxClient, id: &str, number: u64, reason: &str, at: u64, who: &str) {
        client.with(|s| {
            s.notifications.push(FakeNotification { json: notification(id, number, reason, at), notified_at: at, done: false });
            s.timelines.insert(format!("acme/widgets#{number}"), vec![comment(who, at - 1)]);
            s.issue_ids.insert(format!("acme/widgets#{number}"), 9000 + number);
        });
    }

    fn cycle(state: &mut State, client: &FakeInboxClient, dir: &Path, now: u64) -> (Cache, Mode) {
        run_cycle(state, client, &settings(dir), now, false).unwrap()
    }

    fn ids(threads: &[Thread]) -> Vec<&str> {
        threads.iter().map(|t| t.id.as_str()).collect()
    }

    fn count(calls: &[String], prefix: &str) -> usize {
        calls.iter().filter(|c| c.starts_with(prefix)).count()
    }

    #[test]
    fn first_cycle_is_a_full_sweep() {
        let dir = tempdir("full");
        let client = FakeInboxClient::new();
        add(&client, "1", 1, "mention", T0 - 500, "alice"); // news
        add(&client, "2", 2, "author", T0 - 400, "me"); // my own doing: hidden
        add(&client, "3", 3, "review_requested", T0 - 300, "alice"); // not in the inbox
        add(&client, "4", 4, "review_requested", T0 - 200, "alice"); // took part: in
        client.with(|s| {
            s.participated.push(("reviewed-by".into(), "acme/widgets#4".into()));
            s.participated.push(("commenter".into(), "not a key".into()));
        });
        let mut state = State::default();
        let (cache, mode) = cycle(&mut state, &client, &dir, T0);
        assert_eq!(mode, Mode::Full);
        assert_eq!((cache.fetched_at, cache.full_at), (T0, T0));
        assert_eq!(ids(&cache.threads), ["4", "1"]); // newest first
        assert_eq!(ids(&cache.hidden), ["2"]);
        assert_eq!(cache.participated, ["acme/widgets#4"]);
        assert_eq!(cache.threads[1].last.as_ref().unwrap().who, "alice");
        // nothing was seen in a "since" query, so no windows yet
        assert!(cache.threads.iter().all(|t| t.notified.is_none()));

        let calls = client.take_calls();
        assert_eq!(calls[0], "viewer");
        assert_eq!(calls[1], "probe -");
        assert!(calls.contains(&"participated reviewed-by 2026-01-30".to_string()), "{calls:?}");
        assert!(calls.contains(&"participated commenter 2026-01-30".to_string()));
        assert!(calls.contains(&"notifications done=false since=- before=-".to_string()));
        assert_eq!(count(&calls, "timeline"), 3); // not for the thread that isn't kept
        assert_eq!(count(&calls, "issue_id"), 2); // only for shown threads
        assert_eq!(count(&calls, "reviews"), 1);
        assert_eq!(count(&calls, "notifications done=true"), 0);
    }

    #[test]
    fn shown_threads_get_notification_links() {
        let dir = tempdir("links");
        let client = FakeInboxClient::new();
        add(&client, "1", 1, "mention", T0 - 500, "alice");
        add(&client, "2", 2, "author", T0 - 400, "me");
        let mut state = State::default();
        let (cache, _) = cycle(&mut state, &client, &dir, T0);
        let shown = &cache.threads[0];
        let referrer = referrer::notification_referrer_id(12345, "777", referrer::Subject::Issue(9001));
        assert_eq!(shown.referrer.as_deref(), Some(referrer.as_str()));
        assert_eq!(shown.url, rules::thread_url("https://github.com/acme/widgets/pull/1", &referrer, ""));
        assert!(shown.url.starts_with("https://github.com/acme/widgets/pull/1?notification_referrer_id=NT_"));
        // hidden threads don't cost the call
        assert_eq!(cache.hidden[0].referrer, None);
        assert_eq!(cache.hidden[0].url, "https://github.com/acme/widgets/pull/2");

        // the issue id is remembered
        client.take_calls();
        client.with(|s| s.modified = false);
        cycle(&mut state, &client, &dir, T0 + 60);
        assert_eq!(count(&client.take_calls(), "issue_id"), 0);
    }

    #[test]
    fn discussions_get_notification_links_by_discussion_id() {
        let dir = tempdir("discussion");
        let client = FakeInboxClient::new();
        let mut n = notification("1", 5, "mention", T0 - 500);
        n["subject"]["type"] = json!("Discussion");
        n["subject"]["url"] = json!("https://api.github.com/repos/acme/widgets/discussions/5");
        client.with(|s| {
            s.notifications.push(FakeNotification { json: n, notified_at: T0 - 500, done: false });
            let page = "https://github.com/acme/widgets/discussions/5".into();
            s.discussions.insert("acme/widgets#5".into(), Discussion { id: 4242, page });
        });
        let mut state = State::default();
        let (cache, _) = cycle(&mut state, &client, &dir, T0);
        let referrer = referrer::notification_referrer_id(12345, "777", referrer::Subject::Discussion(4242));
        assert_eq!(cache.threads[0].referrer.as_deref(), Some(referrer.as_str()));
        assert_eq!(cache.threads[0].url, rules::thread_url("https://github.com/acme/widgets/discussions/5", &referrer, ""));
        let calls = client.take_calls();
        assert_eq!(count(&calls, "discussion acme/widgets#5"), 1);
        assert_eq!(count(&calls, "issue_id"), 0);
        assert_eq!(count(&calls, "timeline"), 0);
    }

    /// An organization's discussions live at /orgs/{org}/discussions/{n}; the
    /// redirect there from the repo's URL drops the query string, so the link
    /// has to go to the real page.
    #[test]
    fn org_discussions_link_to_their_real_page() {
        let dir = tempdir("orgdiscussion");
        let client = FakeInboxClient::new();
        let mut n = notification("1", 5, "mention", T0 - 500);
        n["subject"]["type"] = json!("Discussion");
        n["subject"]["url"] = json!("https://api.github.com/repos/acme/widgets/discussions/5");
        let page = "https://github.com/orgs/acme/discussions/5";
        client.with(|s| {
            s.notifications.push(FakeNotification { json: n, notified_at: T0 - 500, done: false });
            s.discussions.insert("acme/widgets#5".into(), Discussion { id: 4242, page: page.into() });
        });
        let referrer = referrer::notification_referrer_id(12345, "777", referrer::Subject::Discussion(4242));
        let url = rules::thread_url(page, &referrer, "");
        let mut state = State::default();
        let (cache, _) = cycle(&mut state, &client, &dir, T0);
        assert_eq!(cache.threads[0].url, url);
        assert_eq!(count(&client.take_calls(), "discussion acme/widgets#5"), 1);

        // Later cycles keep the page without asking again.
        let (cache, _) = cycle(&mut state, &client, &dir, T0 + 60);
        assert_eq!(cache.threads[0].url, url);
        assert_eq!(count(&client.take_calls(), "discussion "), 0);

        // A cache file written before the page was known (referrer id, repo
        // URL) is put right after a restart, with one lookup.
        let mut old = cache.clone();
        old.threads[0].page = "https://github.com/acme/widgets/discussions/5".into();
        old.threads[0].url = rules::thread_url(&old.threads[0].page, &referrer, "");
        let mut state = State::from_cache(Some(old));
        let (cache, _) = cycle(&mut state, &client, &dir, T0 + 120);
        assert_eq!(cache.threads[0].url, url);
        assert_eq!(count(&client.take_calls(), "discussion acme/widgets#5"), 1);
    }

    #[test]
    fn discussion_lookup_failure_leaves_the_plain_link() {
        let dir = tempdir("nodiscussion");
        let client = FakeInboxClient::new();
        let mut n = notification("1", 5, "mention", T0 - 500);
        n["subject"]["type"] = json!("Discussion");
        n["subject"]["url"] = json!("https://api.github.com/repos/acme/widgets/discussions/5");
        client.with(|s| s.notifications.push(FakeNotification { json: n, notified_at: T0 - 500, done: false }));
        let mut state = State::default();
        let (cache, _) = cycle(&mut state, &client, &dir, T0);
        assert_eq!(cache.threads[0].referrer, None);
        assert_eq!(cache.threads[0].url, "https://github.com/acme/widgets/discussions/5");
    }

    #[test]
    fn issue_id_failure_leaves_the_plain_link() {
        let dir = tempdir("noref");
        let client = FakeInboxClient::new();
        add(&client, "1", 1, "mention", T0 - 500, "alice");
        client.with(|s| s.issue_ids.clear());
        let mut state = State::default();
        let (cache, _) = cycle(&mut state, &client, &dir, T0);
        assert_eq!(cache.threads[0].referrer, None);
        assert_eq!(cache.threads[0].url, "https://github.com/acme/widgets/pull/1");
    }

    #[test]
    fn quiet_cycles_are_light_and_cheap() {
        let dir = tempdir("light");
        let client = FakeInboxClient::new();
        add(&client, "1", 1, "mention", T0 - 500, "alice");
        add(&client, "2", 2, "author", T0 - 400, "me");
        let mut state = State::default();
        cycle(&mut state, &client, &dir, T0);
        client.take_calls();

        client.with(|s| s.modified = false);
        let (cache, mode) = cycle(&mut state, &client, &dir, T0 + 60);
        assert_eq!(mode, Mode::Light);
        assert_eq!(cache.fetched_at, T0 + 60);
        assert_eq!(cache.full_at, T0);
        assert_eq!(ids(&cache.threads), ["1"]);
        // the probe carries the last ETag; then one window query for
        // the one shown thread, and the review search. That's all.
        assert_eq!(
            client.take_calls(),
            [
                "probe stamp-1",
                "notifications done=false since=2026-03-01T11:50:39Z before=2026-03-01T11:52:40Z",
                "reviews"
            ]
        );
        // the guessed window held the thread, so now it's known
        assert_eq!(
            cache.threads[0].notified,
            Some(Window { from: "2026-03-01T11:50:39Z".into(), to: "2026-03-01T11:52:40Z".into() })
        );
    }

    #[test]
    fn news_makes_an_incremental_cycle_that_stamps_windows() {
        let dir = tempdir("incr");
        let client = FakeInboxClient::new();
        add(&client, "1", 1, "mention", T0 - 500, "alice");
        let mut state = State::default();
        cycle(&mut state, &client, &dir, T0);
        client.take_calls();

        add(&client, "5", 5, "comment", T0 + 30, "bob");
        client.with(|s| s.etag = Some("stamp-2".into()));
        let (cache, mode) = cycle(&mut state, &client, &dir, T0 + 60);
        assert_eq!(mode, Mode::Incremental);
        assert_eq!(ids(&cache.threads), ["5", "1"]);
        assert_eq!(cache.full_at, T0);
        assert_eq!(
            cache.threads[0].notified,
            Some(Window { from: rules::iso(T0 - 120), to: rules::iso(T0 + 60) })
        );
        let calls = client.take_calls();
        assert!(calls.contains(&format!("notifications done=false since={} before=-", rules::iso(T0 - 120))));
        assert!(calls.contains(&format!("notifications done=true since={} before=-", rules::iso(T0 - 120))));
        assert!(calls.contains(&format!("participated commenter {}", rules::iso(T0 - 600))));
        assert_eq!(count(&calls, "timeline"), 1); // only the new thread

        // next probe sends the new stamp
        client.with(|s| s.modified = false);
        cycle(&mut state, &client, &dir, T0 + 120);
        assert_eq!(client.take_calls()[0], "probe stamp-2");
    }

    #[test]
    fn renotified_thread_replaces_the_old_copy_and_recomputes() {
        let dir = tempdir("renotify");
        let client = FakeInboxClient::new();
        add(&client, "1", 1, "author", T0 - 500, "me"); // hidden: only my own comment
        let mut state = State::default();
        let (cache, _) = cycle(&mut state, &client, &dir, T0);
        assert_eq!(ids(&cache.hidden), ["1"]);

        // alice replies
        client.with(|s| {
            s.notifications[0] = FakeNotification { json: notification("1", 1, "author", T0 + 30), notified_at: T0 + 30, done: false };
            s.timelines.get_mut("acme/widgets#1").unwrap().push(comment("alice", T0 + 30));
        });
        let (cache, mode) = cycle(&mut state, &client, &dir, T0 + 60);
        assert_eq!(mode, Mode::Incremental);
        assert_eq!(ids(&cache.threads), ["1"]);
        assert!(cache.hidden.is_empty());
        assert_eq!(cache.threads[0].last.as_ref().unwrap().who, "alice");
    }

    #[test]
    fn thread_whose_reason_stops_qualifying_is_dropped() {
        let dir = tempdir("unqualify");
        let client = FakeInboxClient::new();
        add(&client, "1", 1, "mention", T0 - 500, "alice");
        let mut state = State::default();
        cycle(&mut state, &client, &dir, T0);
        client.with(|s| {
            s.notifications[0] = FakeNotification { json: notification("1", 1, "subscribed", T0 + 30), notified_at: T0 + 30, done: false };
        });
        let (cache, _) = cycle(&mut state, &client, &dir, T0 + 60);
        assert!(cache.threads.is_empty() && cache.hidden.is_empty());
    }

    #[test]
    fn done_on_the_web_shows_up_in_the_done_query() {
        let dir = tempdir("donequery");
        let client = FakeInboxClient::new();
        add(&client, "1", 1, "mention", T0 - 500, "alice");
        add(&client, "2", 2, "mention", T0 - 400, "alice");
        let mut state = State::default();
        cycle(&mut state, &client, &dir, T0);
        // thread 2 was notified again and then marked Done
        client.with(|s| {
            s.notifications[1].notified_at = T0 + 10;
            s.notifications[1].done = true;
        });
        let (cache, mode) = cycle(&mut state, &client, &dir, T0 + 60);
        assert_eq!(mode, Mode::Incremental);
        assert_eq!(ids(&cache.threads), ["1"]);
    }

    /// Two cycles, so thread "1" is shown with a known window.
    fn settled(dir: &Path) -> (FakeInboxClient, State) {
        let client = FakeInboxClient::new();
        add(&client, "1", 1, "mention", T0 - 500, "alice");
        add(&client, "2", 2, "mention", T0 - 400, "alice");
        let mut state = State::default();
        cycle(&mut state, &client, dir, T0);
        client.with(|s| s.modified = false);
        let (cache, mode) = cycle(&mut state, &client, dir, T0 + 60);
        assert_eq!(mode, Mode::Light);
        assert!(cache.threads.iter().all(|t| t.notified.is_some()));
        client.take_calls();
        (client, state)
    }

    #[test]
    fn done_without_any_timestamp_change_is_noticed_by_the_window_check() {
        let dir = tempdir("donecheck");
        let (client, mut state) = settled(&dir);
        client.with(|s| s.notifications[0].done = true);
        let (cache, mode) = cycle(&mut state, &client, &dir, T0 + 120);
        // the light cycle saw it gone and double-checked incrementally
        assert_eq!(mode, Mode::Incremental);
        assert_eq!(ids(&cache.threads), ["2"]);
        assert!(cache.hidden.is_empty());
        let calls = client.take_calls();
        assert_eq!(calls.iter().filter(|c| c.contains("before=2026")).count(), 2); // each window asked once
    }

    #[test]
    fn thread_notified_again_is_not_mistaken_for_done() {
        // A probe that wrongly says "nothing new" must not cost a thread: it
        // left its old window because it was notified again, not because it
        // was marked Done.
        let dir = tempdir("renotified-light");
        let (client, mut state) = settled(&dir);
        client.with(|s| {
            s.notifications[0] = FakeNotification { json: notification("1", 1, "mention", T0 + 90), notified_at: T0 + 90, done: false };
        });
        let (cache, mode) = cycle(&mut state, &client, &dir, T0 + 120);
        assert_eq!(mode, Mode::Incremental);
        assert_eq!(ids(&cache.threads), ["1", "2"]);
        assert_eq!(
            cache.threads[0].notified,
            Some(Window { from: rules::iso(T0 - 120), to: rules::iso(T0 + 120) })
        );
    }

    #[test]
    fn guessed_window_never_drops_a_thread() {
        let dir = tempdir("guess");
        let client = FakeInboxClient::new();
        add(&client, "1", 1, "mention", T0 - 500, "alice");
        // GitHub last notified long before anything on the timeline: the
        // guess (newest other activity .. updated_at) misses it.
        client.with(|s| s.notifications[0].notified_at = T0 - 5000);
        let mut state = State::default();
        cycle(&mut state, &client, &dir, T0);
        client.with(|s| s.modified = false);
        let (cache, mode) = cycle(&mut state, &client, &dir, T0 + 60);
        assert_eq!(mode, Mode::Light);
        assert_eq!(ids(&cache.threads), ["1"]);
        assert_eq!(cache.threads[0].notified, None);
    }

    #[test]
    fn failed_window_query_settles_nothing() {
        let dir = tempdir("windowfail");
        let (client, mut state) = settled(&dir);
        client.with(|s| {
            s.notifications[0].done = true;
            // thread 1's stored window, widened a minute each way
            s.failing.insert("notifications done=false since=2026-03-01T11:49:39Z before=2026-03-01T11:53:40Z".into());
        });
        let (cache, mode) = cycle(&mut state, &client, &dir, T0 + 120);
        assert_eq!(mode, Mode::Light);
        assert_eq!(ids(&cache.threads), ["2", "1"]);
    }

    /// What reading thread 1 on the web does to its notification.
    fn read_on_the_web(client: &FakeInboxClient, at: u64) {
        client.with(|s| {
            s.notifications[0].json["unread"] = json!(false);
            s.notifications[0].json["last_read_at"] = json!(rules::iso(at));
        });
    }

    /// Something happens on thread 1's PR without GitHub notifying you
    /// (your own doing): its updated_at moves, its notification time doesn't.
    fn quietly(client: &FakeInboxClient, at: u64, item: Value) {
        client.with(|s| {
            s.notifications[0].json["updated_at"] = json!(rules::iso(at));
            s.timelines.get_mut("acme/widgets#1").unwrap().push(item);
        });
    }

    /// Something happens on thread 1's PR that GitHub notifies you about.
    fn notify(client: &FakeInboxClient, at: u64, item: Value) {
        client.with(|s| {
            s.notifications[0].json["updated_at"] = json!(rules::iso(at));
            s.notifications[0].notified_at = at;
            s.notifications[0].done = false;
            s.timelines.get_mut("acme/widgets#1").unwrap().push(item);
            s.modified = true;
        });
    }

    fn bot_comment(at: u64) -> Value {
        json!({"__typename": "IssueComment", "author": {"__typename": "Bot", "login": "ci-app"},
               "body": "build passed", "createdAt": rules::iso(at)})
    }

    #[test]
    fn reading_a_shown_thread_does_not_hide_it() {
        let dir = tempdir("read");
        let (client, mut state) = settled(&dir);
        read_on_the_web(&client, T0 + 100);
        let (cache, mode) = cycle(&mut state, &client, &dir, T0 + 120);
        assert_eq!(mode, Mode::Light);
        assert_eq!(ids(&cache.threads), ["2", "1"]);
        assert!(cache.hidden.is_empty());
        // its unread mark does follow
        assert!(!cache.threads[1].unread);
        assert_eq!(cache.threads[1].last_read_at, Some(rules::iso(T0 + 100)));
        // and it keeps staying, sweep after sweep
        let (cache, mode) = cycle(&mut state, &client, &dir, T0 + FULL_SECS);
        assert_eq!(mode, Mode::Full);
        assert_eq!(ids(&cache.threads), ["2", "1"]);
    }

    #[test]
    fn your_own_comment_hides_a_shown_thread() {
        let dir = tempdir("own-comment");
        let (client, mut state) = settled(&dir);
        quietly(&client, T0 + 100, comment("me", T0 + 100));
        let (cache, mode) = cycle(&mut state, &client, &dir, T0 + 120);
        assert_eq!(mode, Mode::Light);
        assert_eq!(ids(&cache.threads), ["2"]);
        assert_eq!(ids(&cache.hidden), ["1"]);
        // hidden threads aren't checked any more
        client.take_calls();
        cycle(&mut state, &client, &dir, T0 + 180);
        assert_eq!(count(&client.take_calls(), "notifications"), 1);
    }

    #[test]
    fn your_own_wordless_approval_hides_a_shown_thread() {
        let dir = tempdir("own-approval");
        let client = FakeInboxClient::new();
        add(&client, "1", 1, "review_requested", T0 - 500, "alice");
        client.with(|s| s.participated.push(("reviewed-by".into(), "acme/widgets#1".into())));
        let mut state = State::default();
        let (cache, _) = cycle(&mut state, &client, &dir, T0);
        assert_eq!(ids(&cache.threads), ["1"]);
        client.with(|s| s.modified = false);
        quietly(
            &client,
            T0 + 30,
            json!({"__typename": "PullRequestReview", "author": {"__typename": "User", "login": "me"},
                   "state": "APPROVED", "body": "", "submittedAt": rules::iso(T0 + 30), "comments": {"nodes": []}}),
        );
        let (cache, _) = cycle(&mut state, &client, &dir, T0 + 60);
        assert!(cache.threads.is_empty());
        assert_eq!(ids(&cache.hidden), ["1"]);
    }

    #[test]
    fn hidden_thread_comes_back_when_someone_responds() {
        let dir = tempdir("respond");
        let (client, mut state) = settled(&dir);
        quietly(&client, T0 + 100, comment("me", T0 + 100));
        cycle(&mut state, &client, &dir, T0 + 120);
        notify(&client, T0 + 150, comment("alice", T0 + 150));
        let (cache, _) = cycle(&mut state, &client, &dir, T0 + 180);
        assert_eq!(ids(&cache.threads), ["1", "2"]);
    }

    #[test]
    fn done_thread_resurfaced_by_a_bot_stays_hidden() {
        let dir = tempdir("done-bot");
        let (client, mut state) = settled(&dir);
        // read it, then mark it Done
        read_on_the_web(&client, T0 + 100);
        client.with(|s| s.notifications[0].done = true);
        let (cache, _) = cycle(&mut state, &client, &dir, T0 + 120);
        assert_eq!(ids(&cache.threads), ["2"]);
        assert!(cache.hidden.is_empty());

        // a bot speaks: the thread is back in the inbox, but there is no
        // human news since you read it, and being shown before earns nothing
        notify(&client, T0 + 150, bot_comment(T0 + 150));
        let (cache, _) = cycle(&mut state, &client, &dir, T0 + 180);
        assert_eq!(ids(&cache.threads), ["2"]);
        assert_eq!(ids(&cache.hidden), ["1"]);
    }

    #[test]
    fn done_thread_with_new_human_activity_is_shown_again() {
        let dir = tempdir("done-human");
        let (client, mut state) = settled(&dir);
        read_on_the_web(&client, T0 + 100);
        client.with(|s| s.notifications[0].done = true);
        cycle(&mut state, &client, &dir, T0 + 120);
        notify(&client, T0 + 150, comment("alice", T0 + 150));
        let (cache, _) = cycle(&mut state, &client, &dir, T0 + 180);
        assert_eq!(ids(&cache.threads), ["1", "2"]);
    }

    #[test]
    fn restart_keeps_which_threads_are_shown() {
        let dir = tempdir("sticky-restart");
        let settings = settings(&dir);
        let (client, mut state) = settled(&dir);
        // thread 1: shown, then read (so it could not get in afresh);
        // thread 2: hidden by your own comment
        read_on_the_web(&client, T0 + 100);
        client.with(|s| {
            s.notifications[1].json["updated_at"] = json!(rules::iso(T0 + 100));
            s.timelines.get_mut("acme/widgets#2").unwrap().push(comment("me", T0 + 100));
        });
        poll(&mut state, &client, &settings, T0 + 120, false).unwrap();
        let before = read_cache(&settings.cache_path).unwrap();
        assert_eq!((ids(&before.threads), ids(&before.hidden)), (vec!["1"], vec!["2"]));
        assert!(rules::is_hidden(&before.threads[0]));

        for now in [T0 + 180, T0 + 120 + FULL_SECS] {
            let mut restarted = State::from_cache(read_cache(&settings.cache_path));
            client.with(|s| s.modified = true); // no ETag to send
            poll(&mut restarted, &client, &settings, now, false).unwrap();
            let after = read_cache(&settings.cache_path).unwrap();
            assert_eq!((ids(&after.threads), ids(&after.hidden)), (vec!["1"], vec!["2"]));
        }
    }

    #[test]
    fn forced_cycle_is_incremental_and_so_is_one_after_a_long_quiet() {
        let dir = tempdir("forced");
        let (client, mut state) = settled(&dir);
        let (_, mode) = run_cycle(&mut state, &client, &settings(&dir), T0 + 120, true).unwrap();
        assert_eq!(mode, Mode::Incremental);
        let (_, mode) = cycle(&mut state, &client, &dir, T0 + 180);
        assert_eq!(mode, Mode::Light);
        let (_, mode) = cycle(&mut state, &client, &dir, T0 + 120 + QUIET_SECS);
        assert_eq!(mode, Mode::Incremental);
    }

    #[test]
    fn full_sweep_again_after_fifteen_minutes() {
        let dir = tempdir("refull");
        let (client, mut state) = settled(&dir);
        // marked Done while hidden threads aren't being checked; and a new
        // participation that only the full search window covers
        client.with(|s| s.notifications[1].done = true);
        let (cache, mode) = cycle(&mut state, &client, &dir, T0 + FULL_SECS);
        assert_eq!(mode, Mode::Full);
        assert_eq!(cache.full_at, T0 + FULL_SECS);
        assert_eq!(ids(&cache.threads), ["1"]);
        // what was learned carries over a full sweep
        assert!(cache.threads[0].notified.is_some());
        assert!(cache.threads[0].referrer.is_some());
        let calls = client.take_calls();
        assert_eq!(count(&calls, "timeline"), 0);
        assert_eq!(count(&calls, "issue_id"), 0);
        // the sweep's "since" query is there to stamp windows
        assert!(calls.contains(&format!("notifications done=false since={} before=-", rules::iso(T0 - 120))));
    }

    #[test]
    fn participation_accumulates_between_full_sweeps() {
        let dir = tempdir("part");
        let client = FakeInboxClient::new();
        add(&client, "1", 1, "review_requested", T0 - 500, "alice");
        client.with(|s| s.participated.push(("commenter".into(), "acme/widgets#9".into())));
        let mut state = State::default();
        let (cache, _) = cycle(&mut state, &client, &dir, T0);
        assert!(cache.threads.is_empty());

        // you review #1, and alice responds
        client.with(|s| {
            s.participated = vec![("reviewed-by".into(), "acme/widgets#1".into())];
            s.notifications[0] = FakeNotification { json: notification("1", 1, "review_requested", T0 + 30), notified_at: T0 + 30, done: false };
        });
        let (cache, _) = cycle(&mut state, &client, &dir, T0 + 60);
        assert_eq!(ids(&cache.threads), ["1"]);
        assert_eq!(cache.participated, ["acme/widgets#1", "acme/widgets#9"]);
    }

    #[test]
    fn timeline_failure_keeps_the_previous_answer_and_retries() {
        let dir = tempdir("tlfail");
        let client = FakeInboxClient::new();
        add(&client, "1", 1, "author", T0 - 500, "me");
        let mut state = State::default();
        let (cache, _) = cycle(&mut state, &client, &dir, T0);
        assert_eq!(ids(&cache.hidden), ["1"]);

        client.with(|s| {
            s.notifications[0] = FakeNotification { json: notification("1", 1, "author", T0 + 30), notified_at: T0 + 30, done: false };
            s.timelines.get_mut("acme/widgets#1").unwrap().push(comment("alice", T0 + 30));
            s.failing.insert("timeline".into());
        });
        let (cache, _) = cycle(&mut state, &client, &dir, T0 + 60);
        // still hidden, with its old line, under its old key
        assert_eq!(ids(&cache.hidden), ["1"]);
        assert_eq!(cache.hidden[0].last.as_ref().unwrap().who, "me");
        assert_ne!(cache.hidden[0].last_key.as_deref(), Some(rules::last_key(&cache.hidden[0], &settings(&dir).bots).as_str()));

        client.with(|s| {
            s.failing.clear();
            s.modified = false;
        });
        client.take_calls();
        let (cache, mode) = cycle(&mut state, &client, &dir, T0 + 120);
        assert_eq!(mode, Mode::Light);
        assert_eq!(count(&client.take_calls(), "timeline"), 1);
        assert_eq!(ids(&cache.threads), ["1"]);
    }

    #[test]
    fn threads_learn_who_opened_them_and_keep_it() {
        let dir = tempdir("author");
        let client = FakeInboxClient::new();
        add(&client, "1", 1, "mention", T0 - 500, "alice");
        client.with(|s| {
            s.authors.insert("acme/widgets#1".into(), "bob<script>".into());
        });
        let mut state = State::default();
        let (cache, _) = cycle(&mut state, &client, &dir, T0);
        assert_eq!(cache.threads[0].author.as_deref(), Some("bobscript"));
        assert!(super::super::view::to_json(&cache, None).contains(r#""author":"bobscript""#));

        // A newer notification whose timeline can't be fetched keeps the opener.
        client.with(|s| {
            s.notifications[0] = FakeNotification { json: notification("1", 1, "mention", T0 + 30), notified_at: T0 + 30, done: false };
            s.failing.insert("timeline".into());
        });
        let (cache, _) = cycle(&mut state, &client, &dir, T0 + 60);
        assert_eq!(cache.threads[0].author.as_deref(), Some("bobscript"));
    }

    #[test]
    fn thread_with_no_timeline_is_shown_and_not_refetched() {
        let dir = tempdir("notl");
        let client = FakeInboxClient::new();
        add(&client, "1", 1, "mention", T0 - 500, "alice");
        client.with(|s| {
            s.timelines.clear(); // mentioned in the description; no comments
            let mut other = notification("2", 2, "mention", T0 - 400);
            other["subject"] = json!({"title": "v1.2.3", "type": "Release", "url": "https://api.github.com/repos/acme/widgets/releases/5"});
            s.notifications.push(FakeNotification { json: other, notified_at: T0 - 400, done: false });
        });
        let mut state = State::default();
        let (cache, _) = cycle(&mut state, &client, &dir, T0);
        assert_eq!(ids(&cache.threads), ["2", "1"]);
        assert_eq!(cache.threads[1].activity, None);
        assert_eq!(count(&client.take_calls(), "timeline"), 1); // not for the release
        client.with(|s| s.modified = false);
        cycle(&mut state, &client, &dir, T0 + 60);
        assert_eq!(count(&client.take_calls(), "timeline"), 0);
    }

    #[test]
    fn many_timelines_are_all_fetched() {
        let dir = tempdir("many");
        let client = FakeInboxClient::new();
        for n in 1..=25 {
            add(&client, &n.to_string(), n, "mention", T0 - 1000 + n, if n % 2 == 0 { "alice" } else { "me" });
        }
        let mut state = State::default();
        let (cache, _) = cycle(&mut state, &client, &dir, T0);
        assert_eq!(cache.threads.len(), 12);
        assert_eq!(cache.hidden.len(), 13);
        assert!(cache.threads.iter().all(|t| t.last.as_ref().unwrap().who == "alice"));
        assert_eq!(count(&client.take_calls(), "timeline"), 25);
    }

    #[test]
    fn reviews_are_listed() {
        let dir = tempdir("reviews");
        let client = FakeInboxClient::new();
        client.with(|s| {
            s.reviews.push(json!({"number": 8, "title": "Please look", "url": "https://github.com/acme/widgets/pull/8",
                "updatedAt": rules::iso(T0), "author": {"login": "alice"}, "repository": {"nameWithOwner": "acme/widgets"},
                "reviewRequests": {"nodes": [{"asCodeOwner": false, "requestedReviewer": {"login": "me"}}]}}));
        });
        let mut state = State::default();
        let (cache, _) = cycle(&mut state, &client, &dir, T0);
        assert_eq!(cache.reviews.len(), 1);
        assert_eq!(cache.reviews[0].number, 8);
    }

    #[test]
    fn failed_cycle_changes_nothing_and_writes_the_error_file() {
        let dir = tempdir("fail");
        let settings = settings(&dir);
        let client = FakeInboxClient::new();
        add(&client, "1", 1, "mention", T0 - 500, "alice");
        let mut state = State::default();
        assert_eq!(poll(&mut state, &client, &settings, T0, false).unwrap(), Mode::Full);
        let before = std::fs::read_to_string(&settings.cache_path).unwrap();
        assert!(!error_path(&settings.cache_path).exists());

        add(&client, "5", 5, "comment", T0 + 30, "bob");
        client.with(|s| {
            s.failing.insert("reviews".into());
            s.etag = Some("stamp-2".into());
        });
        client.take_calls();
        let err = poll(&mut state, &client, &settings, T0 + 60, false).unwrap_err();
        assert_eq!(err.to_string(), "reviews: HTTP 502 synthetic failure");
        assert_eq!(std::fs::read_to_string(&settings.cache_path).unwrap(), before);
        assert_eq!(
            std::fs::read_to_string(error_path(&settings.cache_path)).unwrap(),
            "2026-03-01T12:01:00Z reviews: HTTP 502 synthetic failure\n"
        );

        // the next cycle starts from where the last good one left off: same
        // If-None-Match, same "since"
        client.with(|s| s.failing.clear());
        client.take_calls();
        assert_eq!(poll(&mut state, &client, &settings, T0 + 120, false).unwrap(), Mode::Incremental);
        let calls = client.take_calls();
        assert_eq!(calls[0], "probe stamp-1");
        assert!(calls.contains(&format!("notifications done=false since={} before=-", rules::iso(T0 - 120))));
        assert!(!error_path(&settings.cache_path).exists());
        assert_eq!(ids(&read_cache(&settings.cache_path).unwrap().threads), ["5", "1"]);
    }

    #[test]
    fn each_kind_of_fatal_failure_fails_the_cycle() {
        for op in ["viewer", "probe", "participated", "notifications", "reviews"] {
            let dir = tempdir("fatal");
            let client = FakeInboxClient::new();
            client.with(|s| s.failing.insert(op.into()));
            let mut state = State::default();
            assert!(run_cycle(&mut state, &client, &settings(&dir), T0, false).is_err(), "{op}");
            assert_eq!(state.full_at, 0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn cache_file_is_private_and_replaced_atomically() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir("perms").join("nested").join("deeper");
        let path = dir.join("inbox.json");
        write_cache(&path, &Cache { fetched_at: 1, ..Cache::default() }).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        // an existing, more open file is replaced by a private one
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_cache(&path, &Cache { fetched_at: 2, ..Cache::default() }).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(read_cache(&path).unwrap().fetched_at, 2);
        // no temp files left behind
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn unwritable_cache_path_is_an_error() {
        let dir = tempdir("unwritable");
        std::fs::write(dir.join("file"), "x").unwrap();
        assert!(write_cache(&dir.join("file").join("inbox.json"), &Cache::default()).is_err());
    }

    #[test]
    fn restart_seeds_from_the_cache_file() {
        let dir = tempdir("seed");
        let settings = settings(&dir);
        let (client, mut state) = settled(&dir);
        poll(&mut state, &client, &settings, T0 + 120, false).unwrap();
        let before = read_cache(&settings.cache_path).unwrap();
        client.take_calls();

        let mut restarted = State::from_cache(read_cache(&settings.cache_path));
        client.with(|s| s.modified = true); // no ETag to send
        let (cache, mode) = cycle(&mut restarted, &client, &dir, T0 + 180);
        // incremental from the last full sweep, not a sweep from scratch
        assert_eq!(mode, Mode::Incremental);
        let calls = client.take_calls();
        assert!(calls.contains(&format!("notifications done=false since={} before=-", rules::iso(T0 - 120))));
        // everything learned survives: windows, links, activity
        assert_eq!(cache.threads, before.threads);
        assert_eq!(count(&calls, "timeline"), 0);
        assert_eq!(count(&calls, "issue_id"), 0);
    }

    #[test]
    fn changed_bot_rules_recompute_activity() {
        let dir = tempdir("rules-change");
        let (client, mut state) = settled(&dir);
        let mut stricter = settings(&dir);
        stricter.bots = BotRules::new(&["alice".to_string()], None).unwrap();
        let (cache, _) = run_cycle(&mut state, &client, &stricter, T0 + 120, false).unwrap();
        assert_eq!(count(&client.take_calls(), "timeline"), 2);
        // alice is a bot now: nothing she did is news
        assert!(cache.threads.is_empty());
        assert_eq!(cache.hidden.len(), 2);
    }

    #[test]
    fn no_cache_means_a_cold_start() {
        let state = State::from_cache(None);
        assert_eq!(state.full_at, 0);
        assert_eq!(state.poll_interval(), MIN_POLL_SECS);
    }

    #[test]
    fn poll_interval_follows_github_but_not_below_a_minute() {
        let dir = tempdir("interval");
        let client = FakeInboxClient::new();
        let mut state = State::default();
        client.with(|s| s.poll_interval = Some(90));
        cycle(&mut state, &client, &dir, T0);
        assert_eq!(state.poll_interval(), 90);
        client.with(|s| s.poll_interval = Some(10));
        cycle(&mut state, &client, &dir, T0 + 60);
        assert_eq!(state.poll_interval(), 60);
    }

    #[test]
    fn settings_from_config() {
        let mut cfg = crate::config::Config::default();
        cfg.inbox.cache_path = Some("/somewhere/inbox.json".into());
        cfg.inbox.bot_comment_pattern = Some("^ok".into());
        let s = Settings::from_config(&cfg).unwrap();
        assert_eq!(s.cache_path, PathBuf::from("/somewhere/inbox.json"));
        assert_eq!(s.participation_days, 30);
        cfg.inbox.bot_comment_pattern = Some("(".into());
        let err = Settings::from_config(&cfg).err().unwrap().to_string();
        assert!(err.contains("bot_comment_pattern"), "{err}");
    }

    #[test]
    fn refresh_waits_for_a_cycle_started_after_the_request() {
        let handle = Arc::new(RefreshHandle::default());
        assert_eq!(handle.pending(), (0, false));
        let waiter = {
            let handle = Arc::clone(&handle);
            std::thread::spawn(move || handle.refresh(Duration::from_secs(10)))
        };
        while !handle.pending().1 {
            std::thread::yield_now();
        }
        let (upto, forced) = handle.pending();
        assert!(forced);
        handle.serve(upto, true);
        assert_eq!(waiter.join().unwrap(), RefreshOutcome::Refreshed);
        assert_eq!(handle.pending(), (1, false));
    }

    #[test]
    fn refresh_reports_failure_and_timeout() {
        let handle = Arc::new(RefreshHandle::default());
        assert_eq!(handle.refresh(Duration::from_millis(20)), RefreshOutcome::TimedOut);
        let waiter = {
            let handle = Arc::clone(&handle);
            std::thread::spawn(move || handle.refresh(Duration::from_secs(10)))
        };
        while handle.pending().0 < 2 {
            std::thread::yield_now();
        }
        handle.serve(1, true); // a cycle that started before the second request
        std::thread::sleep(Duration::from_millis(20));
        assert!(!waiter.is_finished());
        handle.serve(2, false);
        assert_eq!(waiter.join().unwrap(), RefreshOutcome::Failed);
    }

    #[test]
    fn sleep_ends_early_on_a_request() {
        let handle = Arc::new(RefreshHandle::default());
        let started = Instant::now();
        handle.sleep(Duration::from_millis(30));
        assert!(started.elapsed() >= Duration::from_millis(30));
        let sleeper = {
            let handle = Arc::clone(&handle);
            std::thread::spawn(move || {
                let started = Instant::now();
                handle.sleep(Duration::from_secs(30));
                started.elapsed()
            })
        };
        std::thread::sleep(Duration::from_millis(20));
        handle.refresh(Duration::from_millis(1));
        assert!(sleeper.join().unwrap() < Duration::from_secs(10));
    }

    #[test]
    fn poller_thread_serves_refreshes() {
        let dir = tempdir("thread");
        let settings = settings(&dir);
        let cache_path = settings.cache_path.clone();
        let client = Arc::new(FakeInboxClient::new());
        add(&client, "1", 1, "mention", unix_now() - 500, "alice");
        let handle = Arc::new(RefreshHandle::default());
        {
            let (client, handle) = (Arc::clone(&client), Arc::clone(&handle));
            std::thread::spawn(move || run(client, settings, handle));
        }
        assert_eq!(handle.refresh(Duration::from_secs(30)), RefreshOutcome::Refreshed);
        assert_eq!(ids(&read_cache(&cache_path).unwrap().threads), ["1"]);
        // asked again right away: answered by the cycle that just ran
        let probes = |c: &FakeInboxClient| c.with(|s| s.calls.iter().filter(|l| l.starts_with("probe")).count());
        let before = probes(&client);
        assert_eq!(handle.refresh(Duration::from_secs(30)), RefreshOutcome::Refreshed);
        assert_eq!(probes(&client), before);
    }
}
