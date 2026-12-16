// A filtered view of your GitHub notifications ("the inbox") plus the PRs
// that personally request your review, kept in a JSON cache file by a poller
// thread inside `pr-loop hub` (see `poller.rs`). The cache is read by
// `pr-loop inbox`, `pr-loop statusline`, the hub's `/inbox` page, and the
// gh-inbox Claude Code plugin (`plugins/gh-inbox/`). Nothing here ever writes
// to GitHub.
//
//   client.rs    the GitHub calls, behind a trait (real: reqwest; tests: fake)
//   rules.rs     pure functions: what's in the inbox, what counts as news
//   referrer.rs  the (unofficial) notification_referrer_id link parameter
//   poller.rs    the poll cycle, its in-memory state, and the cache file
//   view.rs      rendering the cache: status line segment and `pr-loop inbox`
//
// The inbox contents are private (titles of private repos, comment
// snippets): they live in the 0600 cache file, and the hub serves them only
// to this machine (loopback peers), never beyond it, even when it is also
// bound to other addresses for the PR pages. See `hub::is_this_machine`.

pub mod client;
pub mod poller;
pub mod referrer;
pub mod rules;
pub mod view;

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// One notification thread, as stored in the cache.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Thread {
    pub id: String,
    pub reason: String,
    pub unread: bool,
    pub updated_at: String,
    #[serde(default)]
    pub last_read_at: Option<String>,
    /// "owner/name"
    pub repo: String,
    /// The PR/issue number, or "" for other kinds of subject.
    pub number: String,
    pub title: String,
    /// Who opened the PR/issue (from its timeline), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(rename = "type")]
    pub kind: String,
    pub repo_id: String,
    /// The subject's web page (no anchor, no query), or "".
    pub page: String,
    /// "#issuecomment-123" and the like, or "".
    pub anchor: String,
    /// What to open: `page` + notification referrer (when known) + `anchor`.
    pub url: String,
    /// A time window known to contain the moment GitHub last notified you
    /// about this thread (see `poller.rs`); `None` until one is known.
    #[serde(default)]
    pub notified: Option<Window>,
    #[serde(default)]
    pub activity: Option<Activity>,
    /// The line shown under the title: who last did what.
    #[serde(default)]
    pub last: Option<Last>,
    /// What `last`/`activity` were computed from; they're recomputed when it
    /// no longer matches.
    #[serde(default)]
    pub last_key: Option<String>,
    /// The notification_referrer_id (see `referrer.rs`).
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub referrer: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Window {
    pub from: String,
    pub to: String,
}

/// When things last happened on a thread's PR/issue (ISO-8601 timestamps).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Activity {
    /// Whether the newest thing someone else did was a bot's doing.
    #[serde(default)]
    pub bot_newest: bool,
    /// The newest thing anyone else (bots included) did.
    #[serde(default)]
    pub other_at: Option<String>,
    /// The newest thing you did.
    #[serde(default)]
    pub me_at: Option<String>,
    /// The newest thing another human did that counts as news.
    #[serde(default)]
    pub human_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Last {
    pub who: String,
    pub what: String,
    pub body: String,
}

/// An open PR that personally requests your review.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Review {
    pub repo: String,
    pub number: u64,
    pub title: String,
    pub author: String,
    pub updated_at: String,
    pub url: String,
}

/// The cache file. `threads` is the inbox proper; `hidden` holds threads that
/// match the inbox filter but have no news for you (kept so the poller, and
/// anyone curious, can see why).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Cache {
    /// Unix seconds of the last successful poll.
    pub fetched_at: u64,
    /// Unix seconds of the last full sweep of the notifications list.
    #[serde(default)]
    pub full_at: u64,
    #[serde(default)]
    pub threads: Vec<Thread>,
    #[serde(default)]
    pub hidden: Vec<Thread>,
    #[serde(default)]
    pub reviews: Vec<Review>,
    /// "owner/name#123" for each PR/issue you reviewed or commented on lately.
    #[serde(default)]
    pub participated: Vec<String>,
}

const CACHE_SUBDIR: &str = "claude-statusline";
const CACHE_FILE: &str = "gh-inbox.json";
const ERROR_FILE: &str = "gh-inbox-error";

/// Where the cache lives when the config doesn't say:
/// `$XDG_CACHE_HOME/claude-statusline/gh-inbox.json` (`~/.cache/...`).
pub fn default_cache_path(xdg_cache_home: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    let base = match xdg_cache_home {
        Some(x) if !x.is_empty() => PathBuf::from(x),
        _ => PathBuf::from(home?).join(".cache"),
    };
    Some(base.join(CACHE_SUBDIR).join(CACHE_FILE))
}

/// The cache path for this config: its `cache_path` override (a leading `~/`
/// is your home directory), else the default.
pub fn cache_path(cfg: &crate::config::Config) -> Option<PathBuf> {
    let home = std::env::var("HOME").ok();
    match cfg.inbox.cache_path.as_deref() {
        Some(p) if !p.is_empty() => Some(match (p.strip_prefix("~/"), home.as_deref()) {
            (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
            _ => PathBuf::from(p),
        }),
        _ => default_cache_path(std::env::var("XDG_CACHE_HOME").ok().as_deref(), home.as_deref()),
    }
}

/// The file that says why the last poll failed; it sits beside the cache and
/// exists only while polls are failing.
pub fn error_path(cache_path: &Path) -> PathBuf {
    cache_path.with_file_name(ERROR_FILE)
}

pub fn read_cache(path: &Path) -> Option<Cache> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

#[cfg(test)]
pub mod testutil {
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// A fresh directory under the system temp dir.
    pub fn tempdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "pr-loop-inbox-{}-{}-{}",
            tag,
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_path_prefers_xdg_then_home() {
        assert_eq!(
            default_cache_path(Some("/x"), Some("/h")).unwrap(),
            PathBuf::from("/x/claude-statusline/gh-inbox.json")
        );
        assert_eq!(
            default_cache_path(Some(""), Some("/h")).unwrap(),
            PathBuf::from("/h/.cache/claude-statusline/gh-inbox.json")
        );
        assert_eq!(
            default_cache_path(None, Some("/h")).unwrap(),
            PathBuf::from("/h/.cache/claude-statusline/gh-inbox.json")
        );
        assert_eq!(default_cache_path(None, None), None);
    }

    #[test]
    fn error_file_sits_beside_the_cache() {
        assert_eq!(error_path(Path::new("/a/b/whatever.json")), PathBuf::from("/a/b/gh-inbox-error"));
    }

    #[test]
    fn config_override_wins() {
        let mut cfg = crate::config::Config::default();
        cfg.inbox.cache_path = Some("/somewhere/inbox.json".into());
        assert_eq!(cache_path(&cfg).unwrap(), PathBuf::from("/somewhere/inbox.json"));
    }

    #[test]
    fn cache_round_trips_with_script_field_names() {
        let json = r##"{"fetchedAt": 10, "fullAt": 5, "threads": [{
            "id": "1", "reason": "mention", "unread": true, "updatedAt": "2026-01-02T03:04:05Z",
            "lastReadAt": null, "repo": "o/r", "number": "7", "title": "T", "type": "PullRequest",
            "repoId": "9", "page": "https://github.com/o/r/pull/7", "anchor": "", "url": "https://github.com/o/r/pull/7",
            "notified": {"from": "a", "to": "b"},
            "activity": {"botNewest": false, "otherAt": "x", "meAt": null, "humanAt": "x"},
            "last": {"who": "w", "what": "commented", "body": "hi"}, "lastKey": "k", "ref": "NT_abc"}],
          "hidden": [], "reviews": [{"repo": "o/r", "number": 3, "title": "R", "author": "a",
            "updatedAt": "u", "url": "https://github.com/o/r/pull/3"}], "participated": ["o/r#7"]}"##;
        let cache: Cache = serde_json::from_str(json).unwrap();
        assert_eq!(cache.threads[0].referrer.as_deref(), Some("NT_abc"));
        assert_eq!(cache.threads[0].activity.as_ref().unwrap().human_at.as_deref(), Some("x"));
        let back: serde_json::Value = serde_json::to_value(&cache).unwrap();
        let orig: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(back, orig);
    }

    #[test]
    fn read_cache_is_none_for_missing_or_garbage() {
        let d = testutil::tempdir("read");
        assert_eq!(read_cache(&d.join("nope.json")), None);
        std::fs::write(d.join("bad.json"), "{nope").unwrap();
        assert_eq!(read_cache(&d.join("bad.json")), None);
    }
}
