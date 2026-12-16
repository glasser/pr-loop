// Reading the cache for people: the status line segment and `pr-loop inbox`
// (as text, or with --json for the gh-inbox plugin's pane). None of it ever
// fetches anything; the hub's poller keeps the cache fresh.

use super::{Cache, Last, Review, Thread};
use serde::Serialize;
use std::path::Path;
use std::time::UNIX_EPOCH;

/// A cache older than this isn't worth showing numbers from.
const MAX_AGE_SECS: u64 = 3600;
/// A cache older than this means the poller isn't keeping up.
const STALE_SECS: u64 = 600;

/// The cache file's age in seconds, if it exists.
fn age_secs(path: &Path, now: u64) -> Option<u64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(now.saturating_sub(modified.duration_since(UNIX_EPOCH).ok()?.as_secs()))
}

/// The status line's inbox segment: `/gh-inbox 5 · 6 rev` (named after the
/// plugin's command), followed
/// by a dim `gh ⚠` when the last poll failed or the cache has gone stale.
/// `None` when there's nothing to say (no cache yet).
pub fn statusline_segment(cache_path: &Path, now: u64) -> Option<String> {
    let age = age_secs(cache_path, now);
    let mut out = String::new();
    if age.is_some_and(|a| a < MAX_AGE_SECS) {
        if let Some(cache) = super::read_cache(cache_path) {
            out = format!("/gh-inbox {}", cache.threads.len());
            if !cache.reviews.is_empty() {
                out.push_str(&format!(" · {} rev", cache.reviews.len()));
            }
        }
    }
    if super::error_path(cache_path).exists() || age.is_some_and(|a| a >= STALE_SECS) {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str("\x1b[2mgh ⚠\x1b[0m");
    }
    (!out.is_empty()).then_some(out)
}

/// Joins the status line's segments (inbox first, then running loops).
pub fn join_statusline(segments: &[Option<String>]) -> Option<String> {
    let present: Vec<&str> = segments.iter().flatten().map(String::as_str).collect();
    (!present.is_empty()).then(|| present.join("  |  "))
}

/// "5m", "3h", "2d": how long ago `iso` was.
fn ago(iso: &str, now: u64) -> String {
    let Some(then) = super::rules::parse_iso(iso) else { return "?".to_string() };
    let secs = now.saturating_sub(then);
    if secs < 3600 {
        format!("{}m", (secs / 60).max(1))
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    }
}

/// Why a thread is in the inbox, in a word or two.
fn reason_label(reason: &str) -> &'static str {
    match reason {
        "author" => "yours",
        "comment" => "commented",
        "mention" => "mentioned",
        "state_change" => "merged/closed",
        _ => "participating",
    }
}

/// `pr-loop inbox --json`, and the hub's `GET /api/inbox` (which its `/inbox`
/// page draws): the inbox as other programs get it. A deliberate
/// subset of the cache file, so the cache's bookkeeping (hidden threads,
/// notification windows, activity times, keys) can change without breaking
/// readers. Add fields freely; don't rename or remove them.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonView<'a> {
    fetched_at: u64,
    threads: Vec<JsonThread<'a>>,
    reviews: &'a [Review],
    /// Why the last poll failed, if it did (the list is then the last good one).
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonThread<'a> {
    id: &'a str,
    reason: &'a str,
    unread: bool,
    updated_at: &'a str,
    repo: &'a str,
    number: &'a str,
    title: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    author: &'a Option<String>,
    url: &'a str,
    last: &'a Option<Last>,
}

pub fn to_json(cache: &Cache, error: Option<&str>) -> String {
    let view = JsonView {
        fetched_at: cache.fetched_at,
        threads: cache
            .threads
            .iter()
            .map(|t| JsonThread {
                id: &t.id,
                reason: &t.reason,
                unread: t.unread,
                updated_at: &t.updated_at,
                repo: &t.repo,
                number: &t.number,
                title: &t.title,
                author: &t.author,
                url: &t.url,
                last: &t.last,
            })
            .collect(),
        reviews: &cache.reviews,
        error: error.map(|e| super::rules::clean_body(e.trim())).filter(|e| !e.is_empty()),
    };
    serde_json::to_string(&view).expect("plain data serializes")
}

/// `pr-loop inbox`'s output.
pub fn render(cache: &Cache, error: Option<&str>, now: u64) -> String {
    let mut out = String::new();
    out.push_str(&format!("Inbox {}", cache.threads.len()));
    out.push_str(&format!(" · as of {} ago\n", ago(&super::rules::iso(cache.fetched_at), now)));
    if let Some(error) = error {
        out.push_str(&format!("⚠ {}\n", super::rules::clean_body(error.trim())));
    }
    if cache.threads.is_empty() {
        out.push_str("  Nothing here.\n");
    }
    for t in &cache.threads {
        out.push_str(&format!("\n{}\n", t.title));
        if let Some(last) = &t.last {
            out.push_str(&format!("  {} {}", last.who, last.what));
            if !last.body.is_empty() {
                out.push_str(&format!(": {}", last.body));
            }
            out.push('\n');
        }
        out.push_str(&format!(
            "  {}#{} · {} · {}\n",
            t.repo,
            t.number,
            reason_label(&t.reason),
            ago(&t.updated_at, now)
        ));
        if !t.url.is_empty() {
            out.push_str(&format!("  {}\n", t.url));
        }
    }
    out.push_str(&format!("\nReview requests {}\n", cache.reviews.len()));
    for r in &cache.reviews {
        out.push_str(&format!("\n  {}\n", r.title));
        out.push_str(&format!("  {}#{} · {} · {}\n", r.repo, r.number, r.author, ago(&r.updated_at, now)));
        if !r.url.is_empty() {
            out.push_str(&format!("  {}\n", r.url));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inbox::testutil::tempdir;
    use crate::inbox::{error_path, Last, Review};
    use std::time::SystemTime;

    fn thread(id: &str, unread: bool) -> Thread {
        Thread {
            id: id.into(),
            reason: "mention".into(),
            unread,
            updated_at: "2026-03-01T11:00:00Z".into(),
            last_read_at: None,
            repo: "acme/widgets".into(),
            author: None,
            number: "42".into(),
            title: format!("Thing {id}"),
            kind: "PullRequest".into(),
            repo_id: "777".into(),
            page: "https://github.com/acme/widgets/pull/42".into(),
            anchor: String::new(),
            url: "https://github.com/acme/widgets/pull/42".into(),
            notified: None,
            activity: None,
            last: Some(Last { who: "alice".into(), what: "commented".into(), body: "hello".into() }),
            last_key: None,
            referrer: None,
        }
    }

    fn review() -> Review {
        Review {
            repo: "acme/gadgets".into(),
            number: 8,
            title: "Please look".into(),
            author: "bob".into(),
            updated_at: "2026-02-27T12:00:00Z".into(),
            url: "https://github.com/acme/gadgets/pull/8".into(),
        }
    }

    fn now() -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
    }

    fn write(dir: &Path, cache: &Cache) -> std::path::PathBuf {
        let path = dir.join("inbox.json");
        std::fs::write(&path, serde_json::to_string(cache).unwrap()).unwrap();
        path
    }

    #[test]
    fn segment_counts_threads_and_reviews() {
        let dir = tempdir("seg");
        let cache = Cache {
            threads: vec![thread("1", true), thread("2", false), thread("3", true)],
            hidden: vec![thread("4", true)],
            reviews: vec![review()],
            ..Cache::default()
        };
        let path = write(&dir, &cache);
        assert_eq!(
            statusline_segment(&path, now()).unwrap(),
            "/gh-inbox 3 · 1 rev"
        );
    }

    #[test]
    fn segment_omits_empty_parts() {
        let dir = tempdir("seg-plain");
        let path = write(&dir, &Cache { threads: vec![thread("1", false)], ..Cache::default() });
        assert_eq!(statusline_segment(&path, now()).unwrap(), "/gh-inbox 1");
        let path = write(&dir, &Cache::default());
        assert_eq!(statusline_segment(&path, now()).unwrap(), "/gh-inbox 0");
    }

    #[test]
    fn no_cache_no_segment() {
        let dir = tempdir("seg-none");
        assert_eq!(statusline_segment(&dir.join("inbox.json"), now()), None);
    }

    #[test]
    fn error_file_adds_a_warning() {
        let dir = tempdir("seg-err");
        let path = write(&dir, &Cache::default());
        std::fs::write(error_path(&path), "boom").unwrap();
        assert_eq!(statusline_segment(&path, now()).unwrap(), "/gh-inbox 0 \x1b[2mgh ⚠\x1b[0m");
        // even with no cache at all
        std::fs::remove_file(&path).unwrap();
        assert_eq!(statusline_segment(&path, now()).unwrap(), "\x1b[2mgh ⚠\x1b[0m");
    }

    #[test]
    fn stale_cache_warns_and_very_old_cache_only_warns() {
        let dir = tempdir("seg-stale");
        let path = write(&dir, &Cache::default());
        assert_eq!(statusline_segment(&path, now() + 599).unwrap(), "/gh-inbox 0");
        assert_eq!(statusline_segment(&path, now() + 700).unwrap(), "/gh-inbox 0 \x1b[2mgh ⚠\x1b[0m");
        assert_eq!(statusline_segment(&path, now() + 4000).unwrap(), "\x1b[2mgh ⚠\x1b[0m");
    }

    #[test]
    fn unreadable_cache_shows_nothing_but_does_not_fail() {
        let dir = tempdir("seg-bad");
        let path = dir.join("inbox.json");
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(statusline_segment(&path, now()), None);
    }

    #[test]
    fn joining_segments() {
        assert_eq!(join_statusline(&[None, None]), None);
        assert_eq!(join_statusline(&[Some("a".into()), None]).unwrap(), "a");
        assert_eq!(join_statusline(&[None, Some("b".into())]).unwrap(), "b");
        assert_eq!(join_statusline(&[Some("a".into()), Some("b".into())]).unwrap(), "a  |  b");
    }

    #[test]
    fn ago_units() {
        let now = crate::inbox::rules::parse_iso("2026-03-01T12:00:00Z").unwrap();
        assert_eq!(ago("2026-03-01T11:59:50Z", now), "1m");
        assert_eq!(ago("2026-03-01T11:15:00Z", now), "45m");
        assert_eq!(ago("2026-03-01T09:00:00Z", now), "3h");
        assert_eq!(ago("2026-02-27T09:00:00Z", now), "2d");
        assert_eq!(ago("2026-03-02T09:00:00Z", now), "1m"); // clock skew
        assert_eq!(ago("garbage", now), "?");
    }

    #[test]
    fn render_lists_threads_and_reviews() {
        let now = crate::inbox::rules::parse_iso("2026-03-01T12:00:00Z").unwrap();
        let mut second = thread("2", false);
        second.reason = "review_requested".into();
        second.last = Some(Last { who: "bob".into(), what: "approved".into(), body: String::new() });
        second.url = String::new();
        let cache = Cache {
            fetched_at: now - 120,
            threads: vec![thread("1", true), second],
            reviews: vec![review()],
            ..Cache::default()
        };
        assert_eq!(
            render(&cache, None, now),
            "Inbox 2 · as of 2m ago\n\
             \n\
             Thing 1\n\
             \x20 alice commented: hello\n\
             \x20 acme/widgets#42 · mentioned · 1h\n\
             \x20 https://github.com/acme/widgets/pull/42\n\
             \n\
             Thing 2\n\
             \x20 bob approved\n\
             \x20 acme/widgets#42 · participating · 1h\n\
             \n\
             Review requests 1\n\
             \n\
             \x20 Please look\n\
             \x20 acme/gadgets#8 · bob · 2d\n\
             \x20 https://github.com/acme/gadgets/pull/8\n"
        );
    }

    #[test]
    fn render_empty_inbox_with_error() {
        let now = 1_000_000;
        let out = render(&Cache { fetched_at: now - 30, ..Cache::default() }, Some("2026 notifications:\u{1b} HTTP 502\n"), now);
        assert_eq!(out, "Inbox 0 · as of 1m ago\n⚠ 2026 notifications: HTTP 502\n  Nothing here.\n\nReview requests 0\n");
    }

    #[test]
    fn json_view_is_the_shown_threads_and_reviews_only() {
        let mut second = thread("2", false);
        second.last = None;
        let cache = Cache {
            fetched_at: 77,
            full_at: 70,
            threads: vec![thread("1", true), second],
            hidden: vec![thread("9", true)],
            reviews: vec![review()],
            participated: vec!["acme/widgets#42".into()],
        };
        let v: serde_json::Value = serde_json::from_str(&to_json(&cache, None)).unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "fetchedAt": 77,
                "threads": [
                    {"id": "1", "reason": "mention", "unread": true, "updatedAt": "2026-03-01T11:00:00Z",
                     "repo": "acme/widgets", "number": "42", "title": "Thing 1",
                     "url": "https://github.com/acme/widgets/pull/42",
                     "last": {"who": "alice", "what": "commented", "body": "hello"}},
                    {"id": "2", "reason": "mention", "unread": false, "updatedAt": "2026-03-01T11:00:00Z",
                     "repo": "acme/widgets", "number": "42", "title": "Thing 2",
                     "url": "https://github.com/acme/widgets/pull/42", "last": null}
                ],
                "reviews": [{"repo": "acme/gadgets", "number": 8, "title": "Please look", "author": "bob",
                             "updatedAt": "2026-02-27T12:00:00Z", "url": "https://github.com/acme/gadgets/pull/8"}]
            })
        );
    }

    #[test]
    fn json_view_carries_the_poll_error_on_one_line() {
        let v: serde_json::Value =
            serde_json::from_str(&to_json(&Cache::default(), Some("2026 reviews:\u{1b} HTTP 502\n"))).unwrap();
        assert_eq!(v["error"], "2026 reviews: HTTP 502");
        let v: serde_json::Value = serde_json::from_str(&to_json(&Cache::default(), Some(" \n"))).unwrap();
        assert!(v.get("error").is_none());
    }

    #[test]
    fn reason_labels() {
        assert_eq!(reason_label("author"), "yours");
        assert_eq!(reason_label("comment"), "commented");
        assert_eq!(reason_label("state_change"), "merged/closed");
        assert_eq!(reason_label("subscribed"), "participating");
    }
}
