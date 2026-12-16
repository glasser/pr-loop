// The inbox's rules, as pure functions over the JSON GitHub returns.
//
// Inbox = notifications not marked Done whose reason is author, comment,
// mention or state_change ("core" reasons; the web filter
// `reason:author reason:comment reason:mention reason:state-change`), plus
// threads on PRs/issues you've reviewed or commented on, whatever their
// reason (a team review request stays "review_requested" after you review).
//
// A thread in the inbox is either *shown* or *hidden*. Bots don't count as
// people, and noise isn't news (merging main in, empty commits, wordless
// approvals on threads you're only in because you took part).
//
//   To become shown, a thread needs another human to have done something
//   that counts as news after you last read the thread and after the last
//   thing you did on it yourself (`is_hidden`). Having read it stands for
//   "already dealt with": a thread you read and marked Done doesn't come
//   back just because a bot spoke.
//
//   Once shown, a thread stays shown until you deal with it: mark it Done
//   (it leaves the inbox) or do something on it yourself, such as comment,
//   review, push, merge or close (`is_hidden_once_shown`). Merely opening
//   it doesn't make it go away.
//
// Everything that ends up on screen is attacker-controlled (anyone can open a
// PR): titles and snippets have control characters stripped, ids must be
// numeric, and URLs must be plain https://github.com/ ones.

use super::{Activity, Last, Review, Thread, Window};
use regex::Regex;
use serde_json::Value;
use std::collections::{BTreeSet, HashSet};
use std::sync::OnceLock;

/// Reasons that put a thread in the inbox by themselves.
pub fn is_core_reason(reason: &str) -> bool {
    matches!(reason, "author" | "comment" | "mention" | "state_change")
}

/// The web notifications filter matching the core reasons, used in links.
pub const NOTIFICATIONS_QUERY: &str = "reason:author reason:comment reason:mention reason:state-change";

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("static regex"))
}

fn str_at<'a>(v: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut cur = v;
    for key in path {
        cur = cur.get(key)?;
    }
    cur.as_str()
}

fn num_at(v: &Value, path: &[&str]) -> Option<i64> {
    let mut cur = v;
    for key in path {
        cur = cur.get(key)?;
    }
    cur.as_i64()
}

/// A JSON string or number as a string of digits ("" if it isn't one).
fn digits(v: Option<&Value>) -> String {
    let s = match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    s.chars().filter(|c| c.is_ascii_digit()).collect()
}

/// Control characters (C0, DEL, C1) become spaces, so text from GitHub can't
/// smuggle terminal escape sequences anywhere.
pub fn strip_control(s: &str) -> String {
    s.chars()
        .map(|c| {
            let n = c as u32;
            if n < 32 || (127..160).contains(&n) { ' ' } else { c }
        })
        .collect()
}

/// A comment body as a one-line snippet: control characters and runs of
/// whitespace become one space, and only the first 140 characters are kept.
pub fn clean_body(s: &str) -> String {
    let mut out = String::new();
    let mut prev_space = true; // drops leading spaces
    for c in strip_control(s).chars() {
        if c == ' ' {
            if !prev_space {
                out.push(' ');
            }
            prev_space = true;
        } else {
            out.push(c);
            prev_space = false;
        }
    }
    out.chars().take(140).collect()
}

/// Whether `url` is a plain https://github.com/ page URL (path only).
pub fn is_github_page_url(url: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    re(&RE, r"^https://github\.com/[A-Za-z0-9._/-]+$").is_match(url)
}

fn is_github_page_url_with_anchor(url: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    re(&RE, r"^https://github\.com/[A-Za-z0-9._/#-]+$").is_match(url)
}

/// Turns one element of the REST notifications list into a `Thread` (without
/// `notified`, activity or referrer). `None` if it has no numeric id.
pub fn thread_from_notification(n: &Value) -> Option<Thread> {
    let id = match n.get("id") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => return None,
    };
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let subject_url = str_at(n, &["subject", "url"]).unwrap_or("");
    let comment_url = str_at(n, &["subject", "latest_comment_url"]).unwrap_or("");
    let base = if subject_url.is_empty() {
        str_at(n, &["repository", "html_url"]).unwrap_or("").to_string()
    } else {
        let web = match subject_url.strip_prefix("https://api.github.com/repos/") {
            Some(rest) => format!("https://github.com/{}", rest),
            None => subject_url.to_string(),
        };
        web.replacen("/pulls/", "/pull/", 1)
    };
    static ISSUE_COMMENT: OnceLock<Regex> = OnceLock::new();
    static REVIEW_COMMENT: OnceLock<Regex> = OnceLock::new();
    let anchor = if let Some(c) = re(&ISSUE_COMMENT, r"/issues/comments/([0-9]+)$").captures(comment_url) {
        format!("#issuecomment-{}", &c[1])
    } else if let Some(c) = re(&REVIEW_COMMENT, r"/pulls/comments/([0-9]+)$").captures(comment_url) {
        format!("#discussion_r{}", &c[1])
    } else {
        String::new()
    };
    let url = format!("{}{}", base, anchor);
    Some(Thread {
        id,
        reason: str_at(n, &["reason"]).unwrap_or("").to_string(),
        unread: n.get("unread").and_then(Value::as_bool).unwrap_or(false),
        updated_at: str_at(n, &["updated_at"]).unwrap_or("").to_string(),
        last_read_at: str_at(n, &["last_read_at"]).map(str::to_string),
        repo: str_at(n, &["repository", "full_name"])
            .unwrap_or("")
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-'))
            .collect(),
        number: subject_url
            .rsplit('/')
            .next()
            .unwrap_or("")
            .chars()
            .filter(|c| c.is_ascii_digit())
            .collect(),
        title: strip_control(str_at(n, &["subject", "title"]).unwrap_or("")),
        author: None,
        kind: str_at(n, &["subject", "type"]).unwrap_or("").to_string(),
        repo_id: digits(n.get("repository").and_then(|r| r.get("id"))),
        page: if is_github_page_url(&base) { base } else { String::new() },
        anchor,
        url: if is_github_page_url_with_anchor(&url) { url } else { String::new() },
        notified: None,
        activity: None,
        last: None,
        last_key: None,
        referrer: None,
    })
}

/// "owner/name#123", the form participation is recorded in.
pub fn participation_key(repo: &str, number: &str) -> String {
    format!("{}#{}", repo, number)
}

pub fn is_participation_key(s: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    re(&RE, r"^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+#[0-9]+$").is_match(s)
}

/// Whether a thread belongs in the inbox at all.
pub fn keep(t: &Thread, participated: &BTreeSet<String>) -> bool {
    is_core_reason(&t.reason) || participated.contains(&participation_key(&t.repo, &t.number))
}

/// Whether a thread's subject has a timeline we can ask about.
pub fn has_timeline(t: &Thread) -> bool {
    (t.kind == "PullRequest" || t.kind == "Issue") && !t.number.is_empty()
}

/// Who doesn't count as a person.
#[derive(Debug, Clone, Default)]
pub struct BotRules {
    /// Lowercased logins of bots that run as ordinary user accounts (GitHub
    /// Apps are recognized by account type and need no listing).
    logins: Vec<String>,
    /// Comments (and comment-only reviews) matching this are bot chatter even
    /// when a human posts them, e.g. commands addressed to a bot.
    comment: Option<Regex>,
    /// Identifies these rules in `last_key`.
    fingerprint: String,
}

impl BotRules {
    /// `comment_pattern` is a case-insensitive regex.
    pub fn new(logins: &[String], comment_pattern: Option<&str>) -> Result<Self, regex::Error> {
        let comment = match comment_pattern {
            Some(p) if !p.is_empty() => {
                Some(regex::RegexBuilder::new(p).case_insensitive(true).build()?)
            }
            _ => None,
        };
        let logins: Vec<String> = logins.iter().map(|l| l.to_ascii_lowercase()).filter(|l| !l.is_empty()).collect();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(&(&logins, comment.as_ref().map(Regex::as_str)), &mut hasher);
        let fingerprint = format!("{:08x}", std::hash::Hasher::finish(&hasher) as u32);
        Ok(BotRules { logins, comment, fingerprint })
    }
}

/// One timeline item, reduced to what the rules look at.
#[derive(Debug, Clone, PartialEq)]
struct Item {
    who: String,
    at: String,
    what: &'static str,
    body: String,
    is_bot: bool,
    is_noise: bool,
}

fn is_merge_of_main(headline: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    re(
        &RE,
        r"(?i)merg(e|ing) (remote-tracking )?(branch )?.?(origin/)?(main|master)\b",
    )
    .is_match(headline)
}

fn item_from_node(node: &Value, me: &str, core: bool, bots: &BotRules) -> Option<Item> {
    let typename = str_at(node, &["__typename"])?;
    let what = match typename {
        "IssueComment" => "commented",
        "PullRequestReview" => match str_at(node, &["state"]) {
            Some("APPROVED") => "approved",
            Some("CHANGES_REQUESTED") => "requested changes",
            Some("DISMISSED") => "review dismissed",
            _ => "reviewed",
        },
        "PullRequestCommit" => "pushed",
        "MergedEvent" => "merged",
        "ClosedEvent" => "closed",
        "ReopenedEvent" => "reopened",
        "ReadyForReviewEvent" => "marked ready for review",
        _ => return None,
    };
    let who = str_at(node, &["author", "login"])
        .or_else(|| str_at(node, &["actor", "login"]))
        .or_else(|| str_at(node, &["commit", "author", "user", "login"]))
        .or_else(|| str_at(node, &["commit", "author", "name"]))
        .unwrap_or("someone")
        .to_string();
    let account_type = str_at(node, &["author", "__typename"])
        .or_else(|| str_at(node, &["actor", "__typename"]))
        .unwrap_or("");
    let at = str_at(node, &["createdAt"])
        .or_else(|| str_at(node, &["submittedAt"]))
        .or_else(|| str_at(node, &["commit", "committedDate"]))
        .unwrap_or("")
        .to_string();
    let review_comments = node
        .get("comments")
        .and_then(|c| c.get("nodes"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let own_body = str_at(node, &["body"]).unwrap_or("");
    let body = if typename == "PullRequestCommit" {
        str_at(node, &["commit", "messageHeadline"]).unwrap_or("")
    } else if !own_body.is_empty() {
        own_body
    } else {
        review_comments.first().and_then(|c| str_at(c, &["body"])).unwrap_or("")
    }
    .to_string();
    // Not news: merging main in (or follow-ups like "regenerate lockfiles
    // after merging main"), empty commits ("re-trigger CI"), and on threads
    // you are only in because you took part, an approval by someone else with
    // nothing to say.
    let is_noise = match typename {
        "PullRequestCommit" => {
            num_at(node, &["commit", "parents", "totalCount"]).unwrap_or(1) > 1
                || is_merge_of_main(&body)
                || num_at(node, &["commit", "additions"]).unwrap_or(1)
                    + num_at(node, &["commit", "deletions"]).unwrap_or(1)
                    == 0
        }
        "PullRequestReview" => {
            !core
                && who != me
                && what == "approved"
                && own_body.is_empty()
                && review_comments.is_empty()
        }
        _ => false,
    };
    let is_bot = account_type == "Bot"
        || who.ends_with("[bot]")
        || bots.logins.contains(&who.to_ascii_lowercase())
        || ((what == "commented" || what == "reviewed")
            && bots.comment.as_ref().is_some_and(|r| r.is_match(&body)));
    Some(Item { who, at, what, body, is_bot, is_noise })
}

fn non_empty(s: &str) -> Option<String> {
    if s.is_empty() { None } else { Some(s.to_string()) }
}

/// Reads a PR/issue timeline (GraphQL `timelineItems` nodes, oldest first)
/// for a thread: the line to show (`last`) and when who last did what
/// (`activity`). `core` is whether the thread's reason is a core one: on
/// other threads (you're in them only because you took part), a merge or
/// close by someone else is not news, and neither is a wordless approval.
/// `None` when nothing on the timeline is worth a line.
pub fn evaluate_timeline(nodes: &[Value], me: &str, core: bool, bots: &BotRules) -> Option<(Last, Activity)> {
    let mut all: Vec<Item> = Vec::new();
    for item in nodes.iter().filter_map(|n| item_from_node(n, me, core, bots)) {
        // GitHub records a merge as a MergedEvent and then a ClosedEvent: the
        // close is part of the merge, not news of its own.
        if item.what == "closed" && all.last().is_some_and(|prev| prev.what == "merged") {
            continue;
        }
        all.push(item);
    }
    // Anything you did yourself means you've seen the thread up to then,
    // noise or not.
    let me_at = all.iter().rev().find(|i| i.who == me).and_then(|i| non_empty(&i.at));
    let items: Vec<&Item> = all.iter().filter(|i| !i.is_noise).collect();
    let others: Vec<&Item> = items.iter().copied().filter(|i| i.who != me).collect();
    let humans: Vec<&Item> = others.iter().copied().filter(|i| !i.is_bot).collect();
    let counted: Vec<&Item> = humans
        .iter()
        .copied()
        .filter(|i| core || (i.what != "merged" && i.what != "closed"))
        .collect();
    let shown = counted
        .last()
        .or(humans.last())
        .or(others.last())
        .or(items.last())?;
    let last = Last {
        who: shown
            .who
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '[' | ']' | ' ' | '-'))
            .collect(),
        what: shown.what.to_string(),
        body: clean_body(&shown.body),
    };
    let activity = Activity {
        bot_newest: others.last().is_some_and(|i| i.is_bot),
        other_at: others.last().and_then(|i| non_empty(&i.at)),
        me_at,
        human_at: counted.last().and_then(|i| non_empty(&i.at)),
    };
    Some((last, activity))
}

/// Whether a thread stays out of sight: nobody (who counts) has done anything
/// since you last read it or last acted on it. A thread whose activity isn't
/// known (not a PR/issue, or its timeline couldn't be fetched yet) is shown.
/// Timestamps are all GitHub's `YYYY-MM-DDTHH:MM:SSZ`, which sorts as text.
pub fn is_hidden(t: &Thread) -> bool {
    let Some(a) = &t.activity else { return false };
    let Some(human_at) = &a.human_at else { return true };
    [a.me_at.as_ref(), t.last_read_at.as_ref()]
        .into_iter()
        .flatten()
        .any(|seen| seen >= human_at)
}

/// Whether a thread that is already shown should stop being shown: only when
/// there's no news from another human newer than the last thing you did on
/// it. Unlike `is_hidden`, when you last read it doesn't matter.
pub fn is_hidden_once_shown(t: &Thread) -> bool {
    let Some(a) = &t.activity else { return false };
    let Some(human_at) = &a.human_at else { return true };
    a.me_at.as_ref().is_some_and(|mine| mine >= human_at)
}

/// The key `last`/`activity` are cached under: they're recomputed when the
/// thread's updated_at (or whether its reason is core) changes, or the bot
/// rules do. (Bump the leading version when the rules in this file, or what
/// a timeline fetch records, change: p3 started recording who opened it.)
pub fn last_key(t: &Thread, bots: &BotRules) -> String {
    format!("p3.{}:{}@{}@{}", bots.fingerprint, t.id, t.updated_at, is_core_reason(&t.reason))
}

/// The open PRs that request your review personally and not through
/// CODEOWNERS (a CODEOWNERS file can name you individually: `asCodeOwner`
/// says so), newest first. `nodes` are the review search's PullRequest nodes.
pub fn reviews_from_search(nodes: &[Value], me: &str) -> Vec<Review> {
    let mut out: Vec<Review> = nodes
        .iter()
        .filter(|pr| {
            pr.get("reviewRequests")
                .and_then(|r| r.get("nodes"))
                .and_then(Value::as_array)
                .is_some_and(|reqs| {
                    reqs.iter().any(|r| {
                        str_at(r, &["requestedReviewer", "login"]) == Some(me)
                            && !r.get("asCodeOwner").and_then(Value::as_bool).unwrap_or(false)
                    })
                })
        })
        .filter_map(|pr| {
            let url = str_at(pr, &["url"]).unwrap_or("");
            Some(Review {
                repo: str_at(pr, &["repository", "nameWithOwner"])?
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-'))
                    .collect(),
                number: pr.get("number")?.as_u64()?,
                title: strip_control(str_at(pr, &["title"]).unwrap_or("")),
                author: str_at(pr, &["author", "login"])
                    .unwrap_or("ghost")
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '[' | ']' | '-'))
                    .collect(),
                updated_at: str_at(pr, &["updatedAt"]).unwrap_or("").to_string(),
                url: if is_github_page_url(url) { url.to_string() } else { String::new() },
            })
        })
        .collect();
    out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    out
}

/// How sure we are about the window a Done check looks in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowKind {
    /// The thread was seen in a query for exactly this window.
    Known,
    /// Guessed from the newest thing someone else did and the thread's
    /// updated_at: finding the thread there confirms it, not finding it
    /// proves nothing.
    Guess,
}

/// A question for GitHub: is thread `id` still in the inbox, looking only at
/// notifications last sent between `from` and `to` (Unix seconds)?
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoneCheck {
    pub id: String,
    pub kind: WindowKind,
    pub from: u64,
    pub to: u64,
}

/// GitHub ignores since/before windows narrower than about two minutes, so
/// windows are widened by this much each way.
const WINDOW_SLACK_SECS: u64 = 60;

/// Marking a thread Done (on the web, say) changes none of its timestamps, so
/// the "what's new" queries never notice. For each thread that was shown last
/// time and that those queries didn't cover (`seen`), this plans a look at
/// the thread's notification window.
pub fn plan_done_checks(threads: &[Thread], seen: &HashSet<String>, shown: &HashSet<String>) -> Vec<DoneCheck> {
    threads
        .iter()
        .filter(|t| !seen.contains(&t.id) && shown.contains(&t.id))
        .filter_map(|t| {
            let (kind, from, to) = match (&t.notified, t.activity.as_ref().and_then(|a| a.other_at.as_ref())) {
                (Some(w), _) => (WindowKind::Known, w.from.as_str(), w.to.as_str()),
                (None, Some(other_at)) => (WindowKind::Guess, other_at.as_str(), t.updated_at.as_str()),
                (None, None) => return None,
            };
            Some(DoneCheck {
                id: t.id.clone(),
                kind,
                from: parse_iso(from)?.saturating_sub(WINDOW_SLACK_SECS),
                to: parse_iso(to)? + WINDOW_SLACK_SECS,
            })
        })
        .collect()
}

impl DoneCheck {
    /// The window as stored on a thread once confirmed.
    pub fn window(&self) -> Window {
        Window { from: iso(self.from), to: iso(self.to) }
    }
}

/// The link that opens a thread's page with GitHub's notification bar (the
/// one with the Done button): the page, the referrer id, the inbox filter the
/// bar's "next" arrows walk through, then the anchor.
pub fn thread_url(page: &str, referrer: &str, anchor: &str) -> String {
    format!(
        "{}?notification_referrer_id={}&notifications_query={}{}",
        page,
        urlencoding::encode(referrer),
        urlencoding::encode(NOTIFICATIONS_QUERY),
        anchor
    )
}

// --- time: just enough ISO-8601 to avoid a date crate ---

/// Unix seconds as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn iso(secs: u64) -> String {
    let (y, m, d) = civil_from_days((secs / 86400) as i64);
    let rem = secs % 86400;
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, m, d, rem / 3600, rem % 3600 / 60, rem % 60)
}

/// Unix seconds as `YYYY-MM-DD` (UTC).
pub fn iso_date(secs: u64) -> String {
    iso(secs)[..10].to_string()
}

/// Parses `YYYY-MM-DDTHH:MM:SSZ` (the only form GitHub's REST and GraphQL
/// APIs return here) to Unix seconds.
pub fn parse_iso(s: &str) -> Option<u64> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let c = re(&RE, r"^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})Z$").captures(s)?;
    let n = |i: usize| c[i].parse::<i64>().ok();
    let (y, m, d, h, mi, sec) = (n(1)?, n(2)?, n(3)?, n(4)?, n(5)?, n(6)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    let secs = days_from_civil(y, m, d) * 86400 + h * 3600 + mi * 60 + sec;
    u64::try_from(secs).ok()
}

// Howard Hinnant's civil-date algorithms.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ME: &str = "me";

    fn notification() -> Value {
        json!({
            "id": "1001",
            "reason": "mention",
            "unread": true,
            "updated_at": "2026-03-01T10:00:00Z",
            "last_read_at": "2026-03-01T09:00:00Z",
            "subject": {
                "title": "Add the frobnicator",
                "url": "https://api.github.com/repos/acme/widgets/pulls/42",
                "latest_comment_url": "https://api.github.com/repos/acme/widgets/issues/comments/555",
                "type": "PullRequest"
            },
            "repository": {"id": 777, "full_name": "acme/widgets", "html_url": "https://github.com/acme/widgets"}
        })
    }

    fn thread(v: Value) -> Thread {
        thread_from_notification(&v).unwrap()
    }

    // --- notifications ---

    #[test]
    fn notification_becomes_thread() {
        let t = thread(notification());
        assert_eq!(t.id, "1001");
        assert_eq!(t.reason, "mention");
        assert!(t.unread);
        assert_eq!(t.updated_at, "2026-03-01T10:00:00Z");
        assert_eq!(t.last_read_at.as_deref(), Some("2026-03-01T09:00:00Z"));
        assert_eq!(t.repo, "acme/widgets");
        assert_eq!(t.number, "42");
        assert_eq!(t.title, "Add the frobnicator");
        assert_eq!(t.kind, "PullRequest");
        assert_eq!(t.repo_id, "777");
        assert_eq!(t.page, "https://github.com/acme/widgets/pull/42");
        assert_eq!(t.anchor, "#issuecomment-555");
        assert_eq!(t.url, "https://github.com/acme/widgets/pull/42#issuecomment-555");
        assert_eq!((t.notified, t.activity, t.last, t.last_key, t.referrer), (None, None, None, None, None));
    }

    #[test]
    fn review_comment_anchor_and_issue_urls() {
        let mut n = notification();
        n["subject"]["url"] = json!("https://api.github.com/repos/acme/widgets/issues/7");
        n["subject"]["latest_comment_url"] = json!("https://api.github.com/repos/acme/widgets/pulls/comments/99");
        n["subject"]["type"] = json!("Issue");
        let t = thread(n);
        assert_eq!(t.page, "https://github.com/acme/widgets/issues/7");
        assert_eq!(t.anchor, "#discussion_r99");
        assert_eq!(t.number, "7");
    }

    #[test]
    fn latest_comment_that_is_not_a_comment_gives_no_anchor() {
        let mut n = notification();
        n["subject"]["latest_comment_url"] = json!("https://api.github.com/repos/acme/widgets/pulls/42");
        assert_eq!(thread(n).anchor, "");
        let mut n = notification();
        n["subject"]["latest_comment_url"] = Value::Null;
        assert_eq!(thread(n).anchor, "");
    }

    #[test]
    fn subject_without_url_links_to_the_repo() {
        let mut n = notification();
        n["subject"] = json!({"title": "CI failed", "url": null, "latest_comment_url": null, "type": "CheckSuite"});
        let t = thread(n);
        assert_eq!(t.page, "https://github.com/acme/widgets");
        assert_eq!(t.url, "https://github.com/acme/widgets");
        assert_eq!(t.number, "");
        assert!(!has_timeline(&t));
    }

    #[test]
    fn non_numeric_or_missing_id_is_dropped() {
        for id in [json!("12; rm -rf"), json!(""), Value::Null, json!(["1"])] {
            let mut n = notification();
            n["id"] = id;
            assert_eq!(thread_from_notification(&n), None);
        }
        let mut n = notification();
        n["id"] = json!(55);
        assert_eq!(thread(n).id, "55");
    }

    #[test]
    fn title_control_characters_become_spaces() {
        let mut n = notification();
        n["subject"]["title"] = json!("evil\u{1b}[31mred\u{7}\u{9b}x\ny");
        assert_eq!(thread(n).title, "evil [31mred  x y");
    }

    #[test]
    fn hostile_urls_are_blanked() {
        let mut n = notification();
        n["subject"]["url"] = json!("https://evil.example/repos/acme/widgets/pulls/42");
        let t = thread(n);
        assert_eq!((t.page.as_str(), t.url.as_str()), ("", ""));

        let mut n = notification();
        n["subject"]["url"] = json!("https://api.github.com/repos/acme/widgets/pulls/42?x=$(boom)");
        let t = thread(n);
        assert_eq!((t.page.as_str(), t.url.as_str()), ("", ""));
        assert_eq!(t.number, "42"); // digits only, whatever surrounds them

        let mut n = notification();
        n["subject"]["url"] = Value::Null;
        n["repository"]["html_url"] = json!("javascript:alert(1)");
        assert_eq!(thread(n).url, "");
    }

    #[test]
    fn repo_name_and_id_are_filtered() {
        let mut n = notification();
        n["repository"]["full_name"] = json!("ac me/wid\u{1b}gets;x");
        n["repository"]["id"] = json!("77x7");
        let t = thread(n);
        assert_eq!(t.repo, "acme/widgetsx");
        assert_eq!(t.repo_id, "777");
    }

    #[test]
    fn missing_fields_default() {
        let t = thread(json!({"id": "5"}));
        assert_eq!(t.reason, "");
        assert!(!t.unread);
        assert_eq!(t.last_read_at, None);
        assert_eq!(t.url, "");
    }

    // --- keep ---

    #[test]
    fn core_reasons_are_kept() {
        let none = BTreeSet::new();
        for (reason, kept) in [
            ("author", true),
            ("comment", true),
            ("mention", true),
            ("state_change", true),
            ("review_requested", false),
            ("subscribed", false),
            ("team_mention", false),
            ("ci_activity", false),
        ] {
            let mut n = notification();
            n["reason"] = json!(reason);
            assert_eq!(keep(&thread(n), &none), kept, "{reason}");
        }
    }

    #[test]
    fn participation_keeps_any_reason() {
        let mut n = notification();
        n["reason"] = json!("review_requested");
        let t = thread(n);
        let part: BTreeSet<String> = ["acme/widgets#42".to_string()].into();
        assert!(keep(&t, &part));
        let other: BTreeSet<String> = ["acme/widgets#4".to_string(), "acme/other#42".to_string()].into();
        assert!(!keep(&t, &other));
    }

    #[test]
    fn participation_key_validation() {
        assert!(is_participation_key("acme/widgets#42"));
        assert!(is_participation_key("a.b-c_d/e.f#1"));
        for bad in ["acme/widgets", "acme#1", "acme/widgets#", "acme/wid gets#1", "a/b/c#1", "acme/widgets#1x", ""] {
            assert!(!is_participation_key(bad), "{bad}");
        }
    }

    // --- timeline ---

    fn bots() -> BotRules {
        BotRules::new(&["Machine-User".to_string()], Some(r"^\s*robot,")).unwrap()
    }

    fn comment(who: &str, at: &str, body: &str) -> Value {
        json!({"__typename": "IssueComment", "author": {"__typename": "User", "login": who}, "body": body, "createdAt": at})
    }

    fn app_comment(who: &str, at: &str) -> Value {
        json!({"__typename": "IssueComment", "author": {"__typename": "Bot", "login": who}, "body": "coverage 99%", "createdAt": at})
    }

    fn review(who: &str, at: &str, state: &str, body: &str, inline: &[&str]) -> Value {
        json!({"__typename": "PullRequestReview", "author": {"__typename": "User", "login": who}, "state": state,
               "body": body, "submittedAt": at,
               "comments": {"nodes": inline.iter().map(|b| json!({"body": b})).collect::<Vec<_>>()}})
    }

    fn commit(login: Option<&str>, name: &str, at: &str, headline: &str, adds: i64, dels: i64, parents: i64) -> Value {
        json!({"__typename": "PullRequestCommit", "commit": {
            "messageHeadline": headline, "committedDate": at, "additions": adds, "deletions": dels,
            "parents": {"totalCount": parents},
            "author": {"user": login.map(|l| json!({"login": l})), "name": name}}})
    }

    fn event(typename: &str, who: &str, at: &str) -> Value {
        json!({"__typename": typename, "actor": {"__typename": "User", "login": who}, "createdAt": at})
    }

    fn eval(nodes: &[Value], core: bool) -> (Last, Activity) {
        evaluate_timeline(nodes, ME, core, &bots()).unwrap()
    }

    #[test]
    fn empty_timeline_is_none() {
        assert_eq!(evaluate_timeline(&[], ME, true, &bots()), None);
        assert_eq!(evaluate_timeline(&[json!({"__typename": "LabeledEvent"})], ME, true, &bots()), None);
    }

    #[test]
    fn human_comment_is_last_and_counts() {
        let (last, a) = eval(&[comment(ME, "t1", "mine"), comment("alice", "t2", "hello\n\n  there")], true);
        assert_eq!(last, Last { who: "alice".into(), what: "commented".into(), body: "hello there".into() });
        assert_eq!(
            a,
            Activity { bot_newest: false, other_at: Some("t2".into()), me_at: Some("t1".into()), human_at: Some("t2".into()) }
        );
    }

    #[test]
    fn what_labels() {
        let cases: Vec<(Value, &str)> = vec![
            (review("a", "t", "APPROVED", "lgtm", &[]), "approved"),
            (review("a", "t", "CHANGES_REQUESTED", "no", &[]), "requested changes"),
            (review("a", "t", "DISMISSED", "x", &[]), "review dismissed"),
            (review("a", "t", "COMMENTED", "x", &[]), "reviewed"),
            (commit(Some("a"), "A", "t", "Fix it", 1, 0, 1), "pushed"),
            (event("MergedEvent", "a", "t"), "merged"),
            (event("ClosedEvent", "a", "t"), "closed"),
            (event("ReopenedEvent", "a", "t"), "reopened"),
            (event("ReadyForReviewEvent", "a", "t"), "marked ready for review"),
        ];
        for (node, what) in cases {
            assert_eq!(eval(&[node], true).0.what, what);
        }
    }

    #[test]
    fn review_body_falls_back_to_first_inline_comment() {
        let (last, _) = eval(&[review("alice", "t", "COMMENTED", "", &["inline one", "inline two"])], true);
        assert_eq!(last.body, "inline one");
        let (last, _) = eval(&[review("alice", "t", "COMMENTED", "top", &["inline"])], true);
        assert_eq!(last.body, "top");
    }

    #[test]
    fn commit_author_falls_back_to_name_then_someone() {
        let (last, _) = eval(&[commit(None, "Ann Onymous", "t", "Fix", 1, 1, 1)], true);
        assert_eq!((last.who.as_str(), last.body.as_str()), ("Ann Onymous", "Fix"));
        let node = json!({"__typename": "PullRequestCommit", "commit": {"messageHeadline": "Fix", "committedDate": "t"}});
        assert_eq!(eval(&[node], true).0.who, "someone");
    }

    #[test]
    fn app_accounts_are_bots() {
        let (last, a) = eval(&[comment("alice", "t1", "real"), app_comment("coverage-app", "t2")], true);
        assert_eq!(last.who, "alice"); // the line prefers humans
        assert!(a.bot_newest);
        assert_eq!(a.other_at.as_deref(), Some("t2"));
        assert_eq!(a.human_at.as_deref(), Some("t1"));
    }

    #[test]
    fn bot_suffixed_commit_authors_are_bots() {
        let (last, a) = eval(&[commit(None, "dependency-updater[bot]", "t1", "Bump x", 1, 1, 1)], true);
        assert_eq!(last.who, "dependency-updater[bot]"); // nothing better to show
        assert!(a.bot_newest);
        assert_eq!(a.human_at, None);
    }

    #[test]
    fn configured_logins_are_bots_case_insensitively() {
        let (_, a) = eval(&[comment("machine-user", "t1", "report")], true);
        assert!(a.bot_newest);
        assert_eq!(a.human_at, None);
    }

    #[test]
    fn comments_matching_the_pattern_are_bot_chatter() {
        let (_, a) = eval(&[comment("alice", "t1", "  Robot, deploy this")], true);
        assert!(a.bot_newest);
        assert_eq!(a.human_at, None);
        // ...and so are comment-only reviews
        let (_, a) = eval(&[review("alice", "t1", "COMMENTED", "robot, again", &[])], true);
        assert_eq!(a.human_at, None);
        // ...but not approvals, pushes, or comments that merely mention it
        let (_, a) = eval(&[review("alice", "t1", "APPROVED", "robot, thanks", &[])], true);
        assert_eq!(a.human_at.as_deref(), Some("t1"));
        let (_, a) = eval(&[commit(Some("alice"), "A", "t1", "robot, fix", 1, 0, 1)], true);
        assert_eq!(a.human_at.as_deref(), Some("t1"));
        let (_, a) = eval(&[comment("alice", "t1", "ask the robot, maybe")], true);
        assert_eq!(a.human_at.as_deref(), Some("t1"));
    }

    #[test]
    fn no_bot_rules_means_only_account_type_and_suffix() {
        let none = BotRules::new(&[], None).unwrap();
        let (_, a) = evaluate_timeline(&[comment("machine-user", "t1", "robot, x")], ME, true, &none).unwrap();
        assert_eq!(a.human_at.as_deref(), Some("t1"));
        let empty = BotRules::new(&[String::new()], Some("")).unwrap();
        let (_, a) = evaluate_timeline(&[comment("x", "t1", "")], ME, true, &empty).unwrap();
        assert_eq!(a.human_at.as_deref(), Some("t1"));
    }

    #[test]
    fn invalid_pattern_is_an_error() {
        assert!(BotRules::new(&[], Some("(unclosed")).is_err());
    }

    #[test]
    fn merge_commits_are_noise() {
        let nodes = [
            comment("alice", "t1", "real"),
            commit(Some("bob"), "Bob", "t2", "Combine things", 5, 5, 2),
        ];
        let (last, a) = eval(&nodes, true);
        assert_eq!(last.who, "alice");
        assert_eq!(a.other_at.as_deref(), Some("t1"));
    }

    #[test]
    fn merge_of_main_headlines_are_noise() {
        for headline in [
            "Merge branch 'main' into feature",
            "Merge remote-tracking branch 'origin/main' into feature",
            "merge main",
            "Merging master into topic",
            "Merge branch main",
            "Regenerate lockfiles after merging main",
            "Merge origin/main",
        ] {
            assert!(is_merge_of_main(headline), "{headline}");
            assert_eq!(
                evaluate_timeline(&[commit(Some("bob"), "Bob", "t", headline, 3, 3, 1)], ME, true, &bots()),
                None,
                "{headline}"
            );
        }
        for headline in ["Merge branch 'feature' into other", "Fix the mainframe", "Emerge maintenance mode", "merge mainline"] {
            assert!(!is_merge_of_main(headline), "{headline}");
        }
    }

    #[test]
    fn empty_commits_are_noise() {
        assert_eq!(
            evaluate_timeline(&[commit(Some("bob"), "Bob", "t", "Re-trigger CI", 0, 0, 1)], ME, true, &bots()),
            None
        );
        // a commit whose stats are missing is not assumed empty
        let node = json!({"__typename": "PullRequestCommit", "commit": {"messageHeadline": "x", "committedDate": "t",
                          "author": {"user": {"login": "bob"}}}});
        assert!(evaluate_timeline(&[node], ME, true, &bots()).is_some());
    }

    #[test]
    fn wordless_approval_is_noise_only_off_core_threads() {
        let nodes = [comment("alice", "t1", "real"), review("bob", "t2", "APPROVED", "", &[])];
        let (last, a) = eval(&nodes, false);
        assert_eq!(last.who, "alice");
        assert_eq!(a.human_at.as_deref(), Some("t1"));
        let (last, a) = eval(&nodes, true);
        assert_eq!((last.who.as_str(), last.what.as_str()), ("bob", "approved"));
        assert_eq!(a.human_at.as_deref(), Some("t2"));
    }

    #[test]
    fn approval_with_words_or_inline_comments_is_news() {
        let (_, a) = eval(&[review("bob", "t2", "APPROVED", "nice", &[])], false);
        assert_eq!(a.human_at.as_deref(), Some("t2"));
        let (_, a) = eval(&[review("bob", "t2", "APPROVED", "", &["nit"])], false);
        assert_eq!(a.human_at.as_deref(), Some("t2"));
    }

    #[test]
    fn merges_and_closes_by_others_only_count_on_core_threads() {
        for closer in ["MergedEvent", "ClosedEvent"] {
            let nodes = [comment("alice", "t1", "real"), event(closer, "bob", "t2")];
            let (last, a) = eval(&nodes, false);
            assert_eq!(last.who, "alice");
            assert_eq!(a.human_at.as_deref(), Some("t1"));
            assert_eq!(a.other_at.as_deref(), Some("t2"));
            let (last, a) = eval(&nodes, true);
            assert_eq!(last.who, "bob");
            assert_eq!(a.human_at.as_deref(), Some("t2"));
        }
        // a reopen is news either way
        let (_, a) = eval(&[event("ReopenedEvent", "bob", "t4")], false);
        assert_eq!(a.human_at.as_deref(), Some("t4"));
    }

    #[test]
    fn a_merge_is_shown_as_merged_not_as_the_close_that_follows_it() {
        // GitHub records a merge as a MergedEvent then a ClosedEvent, same second
        let nodes = [comment("alice", "t1", "lgtm"), event("MergedEvent", "bob", "t2"), event("ClosedEvent", "bob", "t2")];
        let (last, a) = eval(&nodes, true);
        assert_eq!((last.who.as_str(), last.what.as_str()), ("bob", "merged"));
        assert_eq!(a.human_at.as_deref(), Some("t2"));
        // a close on its own is still a close
        let (last, _) = eval(&[comment("alice", "t1", "nah"), event("ClosedEvent", "bob", "t2")], true);
        assert_eq!(last.what, "closed");
    }

    #[test]
    fn last_line_falls_back_humans_then_others_then_anything() {
        // only an uncounted human item: shown, but humanAt stays empty
        let (last, a) = eval(&[event("MergedEvent", "bob", "t2")], false);
        assert_eq!((last.who.as_str(), last.what.as_str()), ("bob", "merged"));
        assert_eq!(a.human_at, None);
        // only your own items
        let (last, a) = eval(&[comment(ME, "t1", "note to self")], true);
        assert_eq!(last.who, ME);
        assert_eq!(a, Activity { bot_newest: false, other_at: None, me_at: Some("t1".into()), human_at: None });
    }

    #[test]
    fn your_own_items_set_me_at_even_when_noise() {
        // your wordless approval on a non-core thread still means you looked
        let nodes = [commit(Some("bob"), "Bob", "t1", "Fix", 1, 1, 1), review(ME, "t2", "APPROVED", "", &[])];
        let (last, a) = eval(&nodes, false);
        assert_eq!(a.me_at.as_deref(), Some("t2"));
        assert_eq!(a.human_at.as_deref(), Some("t1"));
        assert_eq!(last.who, "bob");
        // and so does your merging main in
        let nodes = [comment("alice", "t1", "x"), commit(Some(ME), "Me", "t2", "Merge branch 'main' into f", 9, 9, 2)];
        let (last, a) = eval(&nodes, true);
        assert_eq!(a.me_at.as_deref(), Some("t2"));
        assert_eq!(last.who, "alice");
    }

    #[test]
    fn who_and_body_are_sanitized() {
        let long = "x".repeat(300);
        let (last, _) = eval(&[comment("al\u{1b}ice<script>", "t", &format!("  \u{1b}[2J{long}"))], true);
        assert_eq!(last.who, "alicescript");
        assert_eq!(last.body.chars().count(), 140);
        assert!(last.body.starts_with("[2Jxxx"));
    }

    #[test]
    fn clean_body_collapses_whitespace() {
        assert_eq!(clean_body("a\r\n\r\n   b\tc"), "a b c");
        assert_eq!(clean_body("   "), "");
        assert_eq!(clean_body("é".repeat(200).as_str()).chars().count(), 140);
    }

    #[test]
    fn missing_timestamps_are_none() {
        let node = json!({"__typename": "IssueComment", "author": {"login": "alice"}, "body": "x"});
        let (_, a) = eval(&[node], true);
        assert_eq!((a.other_at, a.human_at), (None, None));
    }

    // --- hidden ---

    fn with_activity(last_read: Option<&str>, me: Option<&str>, human: Option<&str>) -> Thread {
        let mut t = thread(notification());
        t.last_read_at = last_read.map(str::to_string);
        t.activity = Some(Activity {
            bot_newest: false,
            other_at: human.map(str::to_string),
            me_at: me.map(str::to_string),
            human_at: human.map(str::to_string),
        });
        t
    }

    #[test]
    fn hidden_rules() {
        const EARLY: &str = "2026-03-01T10:00:00Z";
        const LATE: &str = "2026-03-01T11:00:00Z";
        // unknown activity: shown
        let mut t = thread(notification());
        t.activity = None;
        assert!(!is_hidden(&t));
        // no human news at all: hidden
        assert!(is_hidden(&with_activity(None, None, None)));
        // human news, never read, never acted: shown
        assert!(!is_hidden(&with_activity(None, None, Some(EARLY))));
        // read before the news: shown; at or after: hidden
        assert!(!is_hidden(&with_activity(Some(EARLY), None, Some(LATE))));
        assert!(is_hidden(&with_activity(Some(LATE), None, Some(EARLY))));
        assert!(is_hidden(&with_activity(Some(EARLY), None, Some(EARLY))));
        // acted after the news: hidden, whatever the read time
        assert!(is_hidden(&with_activity(None, Some(LATE), Some(EARLY))));
        assert!(is_hidden(&with_activity(Some(EARLY), Some(LATE), Some(EARLY))));
        assert!(!is_hidden(&with_activity(Some(EARLY), Some(EARLY), Some(LATE))));
    }

    #[test]
    fn once_shown_only_your_own_action_hides() {
        const EARLY: &str = "2026-03-01T10:00:00Z";
        const LATE: &str = "2026-03-01T11:00:00Z";
        let mut unknown = thread(notification());
        unknown.activity = None;
        assert!(!is_hidden_once_shown(&unknown));
        // reading it, however recently, changes nothing
        assert!(!is_hidden_once_shown(&with_activity(Some(LATE), None, Some(EARLY))));
        assert!(!is_hidden_once_shown(&with_activity(Some(LATE), Some(EARLY), Some(LATE))));
        // doing something yourself at or after the news does
        assert!(is_hidden_once_shown(&with_activity(None, Some(LATE), Some(EARLY))));
        assert!(is_hidden_once_shown(&with_activity(None, Some(EARLY), Some(EARLY))));
        // and so does the news no longer counting (say, the bot rules changed)
        assert!(is_hidden_once_shown(&with_activity(None, None, None)));
    }

    #[test]
    fn last_key_changes_with_update_time_and_coreness() {
        let t = thread(notification());
        let none = BotRules::new(&[], None).unwrap();
        let k = last_key(&t, &none);
        assert!(k.starts_with("p3.") && k.ends_with(":1001@2026-03-01T10:00:00Z@true"), "{k}");
        assert_eq!(last_key(&t, &BotRules::new(&[String::new()], Some("")).unwrap()), k);
        let mut t2 = t.clone();
        t2.updated_at = "2026-03-01T10:00:01Z".into();
        assert_ne!(last_key(&t2, &none), k);
        let mut t3 = t.clone();
        t3.reason = "review_requested".into();
        assert_ne!(last_key(&t3, &none), k);
        // different bot rules, different answers
        assert_ne!(last_key(&t, &bots()), k);
        assert_ne!(last_key(&t, &BotRules::new(&["x".to_string()], None).unwrap()), k);
        assert_ne!(last_key(&t, &BotRules::new(&[], Some("x")).unwrap()), k);
    }

    // --- reviews ---

    fn pr(number: u64, updated: &str, requests: Value) -> Value {
        json!({"number": number, "title": format!("PR {number}\u{7}"), "url": format!("https://github.com/acme/widgets/pull/{number}"),
               "updatedAt": updated, "author": {"login": "alice"}, "repository": {"nameWithOwner": "acme/widgets"},
               "reviewRequests": {"nodes": requests}})
    }

    #[test]
    fn personal_review_requests_only() {
        let nodes = [
            pr(1, "2026-03-01T00:00:00Z", json!([{"asCodeOwner": false, "requestedReviewer": {"login": ME}}])),
            pr(2, "2026-03-03T00:00:00Z", json!([{"asCodeOwner": true, "requestedReviewer": {"login": ME}}])),
            pr(3, "2026-03-02T00:00:00Z", json!([{"asCodeOwner": false, "requestedReviewer": {"login": "someone-else"}},
                                                  {"asCodeOwner": false, "requestedReviewer": {}}])),
            pr(4, "2026-03-04T00:00:00Z", json!([{"asCodeOwner": true, "requestedReviewer": {}},
                                                  {"asCodeOwner": false, "requestedReviewer": {"login": ME}}])),
            json!({}),
        ];
        let reviews = reviews_from_search(&nodes, ME);
        assert_eq!(reviews.iter().map(|r| r.number).collect::<Vec<_>>(), vec![4, 1]); // newest first
        assert_eq!(reviews[0].title, "PR 4 ");
        assert_eq!(reviews[0].author, "alice");
        assert_eq!(reviews[0].repo, "acme/widgets");
        assert_eq!(reviews[0].url, "https://github.com/acme/widgets/pull/4");
    }

    #[test]
    fn review_sanitizing() {
        let mut node = pr(1, "u", json!([{"asCodeOwner": false, "requestedReviewer": {"login": ME}}]));
        node["url"] = json!("https://evil.example/x");
        node["author"] = Value::Null;
        let r = &reviews_from_search(&[node], ME)[0];
        assert_eq!(r.url, "");
        assert_eq!(r.author, "ghost");
    }

    // --- done checks ---

    fn ids(list: &[&str]) -> HashSet<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn done_checks_use_known_windows_widened() {
        let mut t = thread(notification());
        t.notified = Some(Window { from: "2026-03-01T10:00:00Z".into(), to: "2026-03-01T10:05:00Z".into() });
        let checks = plan_done_checks(&[t], &ids(&[]), &ids(&["1001"]));
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].kind, WindowKind::Known);
        assert_eq!(
            checks[0].window(),
            Window { from: "2026-03-01T09:59:00Z".into(), to: "2026-03-01T10:06:00Z".into() }
        );
    }

    #[test]
    fn done_checks_guess_from_other_activity() {
        let mut t = thread(notification());
        t.activity = Some(Activity { other_at: Some("2026-03-01T09:30:00Z".into()), ..Default::default() });
        let checks = plan_done_checks(&[t], &ids(&[]), &ids(&["1001"]));
        assert_eq!(checks[0].kind, WindowKind::Guess);
        assert_eq!(
            checks[0].window(),
            Window { from: "2026-03-01T09:29:00Z".into(), to: "2026-03-01T10:01:00Z".into() }
        );
    }

    #[test]
    fn done_checks_skip_seen_hidden_and_windowless_threads() {
        let mut known = thread(notification());
        known.notified = Some(Window { from: "2026-03-01T10:00:00Z".into(), to: "2026-03-01T10:05:00Z".into() });
        assert!(plan_done_checks(&[known.clone()], &ids(&["1001"]), &ids(&["1001"])).is_empty());
        assert!(plan_done_checks(&[known.clone()], &ids(&[]), &ids(&[])).is_empty());
        let bare = thread(notification());
        assert!(plan_done_checks(&[bare], &ids(&[]), &ids(&["1001"])).is_empty());
        let mut garbled = known;
        garbled.notified = Some(Window { from: "yesterday".into(), to: "today".into() });
        assert!(plan_done_checks(&[garbled], &ids(&[]), &ids(&["1001"])).is_empty());
    }

    // --- links ---

    #[test]
    fn thread_url_shape() {
        assert_eq!(
            thread_url("https://github.com/acme/widgets/pull/42", "NT_ab+/=", "#issuecomment-5"),
            "https://github.com/acme/widgets/pull/42?notification_referrer_id=NT_ab%2B%2F%3D\
             &notifications_query=reason%3Aauthor%20reason%3Acomment%20reason%3Amention%20reason%3Astate-change\
             #issuecomment-5"
        );
    }

    // --- time ---

    #[test]
    fn iso_round_trip() {
        for (secs, text) in [
            (0, "1970-01-01T00:00:00Z"),
            (951_782_400, "2000-02-29T00:00:00Z"),
            (1_795_128_900, "2026-11-19T22:55:00Z"),
            (4_102_444_799, "2099-12-31T23:59:59Z"),
        ] {
            assert_eq!(iso(secs), text);
            assert_eq!(parse_iso(text), Some(secs));
        }
        assert_eq!(iso_date(1_795_128_900), "2026-11-19");
    }

    #[test]
    fn parse_iso_rejects_other_shapes() {
        for bad in ["", "2026-11-19", "2026-11-19T22:55:00+00:00", "2026-13-01T00:00:00Z", "2026-11-19T24:00:00Z", "1969-12-31T23:59:59Z", "x2026-11-19T22:55:00Z"] {
            assert_eq!(parse_iso(bad), None, "{bad}");
        }
    }
}
