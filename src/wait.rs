// Wait-until-actionable polling logic.
// Blocks until PR state changes to something requiring action.

use crate::checks::{CheckStatus, ChecksClient, ChecksSummary};
use crate::commit_edits::CommitEditsClient;
use crate::git::GitClient;
use crate::github::{PrState, PrStateClient};
use crate::threads::{ThreadsClient, CLAUDE_MARKER};
use anyhow::Result;
use std::collections::HashSet;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

/// Snapshot of PR state for comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrSnapshot {
    /// IDs of threads that need a response (unresolved, last comment not from Claude)
    pub actionable_thread_ids: HashSet<String>,
    /// IDs of all unresolved threads (regardless of who commented last)
    pub unresolved_thread_ids: HashSet<String>,
    /// Names of failed CI checks
    pub failed_check_names: HashSet<String>,
    /// Names of pending CI checks
    pub pending_check_names: HashSet<String>,
    /// Comment IDs of pending commit-message reword requests
    pub pending_reword_ids: HashSet<String>,
}

impl PrSnapshot {
    /// Returns true if the PR is currently actionable (needs work).
    pub fn is_actionable(&self) -> bool {
        !self.actionable_thread_ids.is_empty()
            || !self.failed_check_names.is_empty()
            || !self.pending_reword_ids.is_empty()
    }

    /// Returns true if CI is "happy" - all checks passed, none pending or failed.
    pub fn is_ci_happy(&self) -> bool {
        self.failed_check_names.is_empty() && self.pending_check_names.is_empty()
    }

    /// Returns true if the PR is "happy" - CI passing and no actionable comments.
    pub fn is_happy(&self) -> bool {
        self.is_ci_happy() && self.actionable_thread_ids.is_empty() && self.pending_reword_ids.is_empty()
    }
}

/// Capture current PR state as a snapshot.
pub fn capture_snapshot(
    checks_client: &dyn ChecksClient,
    threads_client: &dyn ThreadsClient,
    commit_edits_client: &dyn CommitEditsClient,
    owner: &str,
    repo: &str,
    pr_number: u64,
    include_patterns: &[String],
    exclude_patterns: &[String],
    my_login: &str,
) -> Result<PrSnapshot> {
    // Fetch checks
    let checks = checks_client.fetch_checks(owner, repo, pr_number).unwrap_or_default();
    let filtered = crate::checks::filter_checks(checks, include_patterns, exclude_patterns)?;
    let checks_summary = ChecksSummary { checks: filtered };

    let failed_check_names: HashSet<String> = checks_summary
        .checks
        .iter()
        .filter(|c| c.status == CheckStatus::Fail)
        .map(|c| c.name.clone())
        .collect();

    let pending_check_names: HashSet<String> = checks_summary
        .checks
        .iter()
        .filter(|c| c.status == CheckStatus::Pending)
        .map(|c| c.name.clone())
        .collect();

    // Fetch threads, excluding paperclip threads (preserved for human review)
    let threads: Vec<_> = threads_client
        .fetch_threads(owner, repo, pr_number)
        .unwrap_or_default()
        .into_iter()
        .filter(|t| !t.has_paperclip())
        .collect();

    // All unresolved threads that I started (regardless of who commented last).
    // Threads other people started are someone else's conversation — `ready`
    // shouldn't block on those being resolved.
    let unresolved_thread_ids: HashSet<String> = threads
        .iter()
        .filter(|t| !t.is_resolved && t.started_by(my_login))
        .map(|t| t.id.clone())
        .collect();

    // Actionable threads (unresolved, started by me, and last comment not from Claude).
    let actionable_thread_ids: HashSet<String> = threads
        .into_iter()
        .filter(|t| {
            if t.is_resolved || !t.started_by(my_login) {
                return false;
            }
            match t.comments.last() {
                Some(comment) => !comment.body.starts_with(CLAUDE_MARKER),
                None => false,
            }
        })
        .map(|t| t.id)
        .collect();

    let pending_reword_ids: HashSet<String> = commit_edits_client
        .fetch_pending(owner, repo, pr_number)
        .unwrap_or_default()
        .into_iter()
        .map(|r| r.comment_id)
        .collect();

    Ok(PrSnapshot {
        actionable_thread_ids,
        unresolved_thread_ids,
        failed_check_names,
        pending_check_names,
        pending_reword_ids,
    })
}

/// Result of waiting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitResult {
    /// PR became actionable (has work to do)
    Actionable,
    /// PR is "happy" (CI passing, no comments needing response)
    Happy,
    /// Timeout reached
    Timeout,
    /// The PR was merged or closed (and `--allow-closed` wasn't given)
    Closed(PrState),
}

/// The PR's state if it's merged or closed and that should end the loop.
/// A failed lookup counts as open: a blip shouldn't end a loop.
pub fn closed_state(
    state_client: &dyn PrStateClient,
    owner: &str,
    repo: &str,
    pr_number: u64,
    allow_closed: bool,
) -> Option<PrState> {
    if allow_closed {
        return None;
    }
    match state_client.fetch_pr_state(owner, repo, pr_number) {
        Ok(PrState::Open) | Err(_) => None,
        Ok(state) => Some(state),
    }
}

/// What the agent running the loop is told when the PR is no longer open.
pub fn closed_pr_message(owner: &str, repo: &str, pr_number: u64, state: PrState) -> String {
    let (heading, what) = match state {
        PrState::Merged => ("PR MERGED", "has been merged"),
        _ => ("PR CLOSED", "has been closed without being merged"),
    };
    format!(
        "# PR Analysis: {owner}/{repo}#{pr_number}

## {heading}: stop looping

This PR {what}. There's nothing left for the loop to do, and the user is almost certainly done with it: stop looping on this PR and tell the user it {short}.

Only if the user has clearly and explicitly said they want to keep looping on this PR even though it {short}, rerun with `--allow-closed`.
",
        short = if state == PrState::Merged { "merged" } else { "was closed" },
    )
}

/// Summarized PR status for printing during wait polling.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WaitStatus {
    ci_happy: bool,
    has_unresolved_threads: bool,
}

impl WaitStatus {
    fn from_snapshot(snapshot: &PrSnapshot) -> Self {
        Self {
            ci_happy: snapshot.is_ci_happy(),
            has_unresolved_threads: !snapshot.unresolved_thread_ids.is_empty(),
        }
    }

    fn print(&self) {
        match (self.ci_happy, self.has_unresolved_threads) {
            (true, true) => {
                eprintln!("✓ CI checks all passing, but there are unresolved review comments.");
            }
            (true, false) => {
                eprintln!("✓ CI checks all passing. Waiting for review activity...");
            }
            (false, true) => {
                eprintln!("○ CI checks running; there are also unresolved review comments.");
            }
            (false, false) => {
                eprintln!("○ CI checks running. Waiting for review activity...");
            }
        }
    }
}

/// Wait until PR becomes actionable or timeout is reached.
pub fn wait_until_actionable(
    checks_client: &dyn ChecksClient,
    threads_client: &dyn ThreadsClient,
    commit_edits_client: &dyn CommitEditsClient,
    state_client: &dyn PrStateClient,
    owner: &str,
    repo: &str,
    pr_number: u64,
    include_patterns: &[String],
    exclude_patterns: &[String],
    timeout_secs: u64,
    poll_interval_secs: u64,
    my_login: &str,
    allow_closed: bool,
) -> Result<WaitResult> {
    let start = Instant::now();
    let timeout = Duration::from_secs(timeout_secs);
    let poll_interval = Duration::from_secs(poll_interval_secs);

    // Check immediately first
    if let Some(state) = closed_state(state_client, owner, repo, pr_number, allow_closed) {
        return Ok(WaitResult::Closed(state));
    }
    let snapshot = capture_snapshot(
        checks_client,
        threads_client,
        commit_edits_client,
        owner,
        repo,
        pr_number,
        include_patterns,
        exclude_patterns,
        my_login,
    )?;

    if snapshot.is_actionable() {
        return Ok(WaitResult::Actionable);
    }

    eprintln!(
        "Waiting for PR to become actionable (timeout: {}s, polling every {}s)...",
        timeout_secs, poll_interval_secs
    );

    let mut prev_status = WaitStatus::from_snapshot(&snapshot);
    prev_status.print();

    loop {
        if start.elapsed() >= timeout {
            return Ok(WaitResult::Timeout);
        }

        thread::sleep(poll_interval);

        if let Some(state) = closed_state(state_client, owner, repo, pr_number, allow_closed) {
            return Ok(WaitResult::Closed(state));
        }
        let snapshot = capture_snapshot(
            checks_client,
            threads_client,
            commit_edits_client,
            owner,
            repo,
            pr_number,
            include_patterns,
            exclude_patterns,
            my_login,
        )?;

        if snapshot.is_actionable() {
            return Ok(WaitResult::Actionable);
        }

        let status = WaitStatus::from_snapshot(&snapshot);
        if status != prev_status {
            status.print();
            prev_status = status;
        }
    }
}

/// Wait until PR is actionable or "happy" (CI passing, no comments, min time since last push).
/// Returns Happy when the PR is in a good state, Actionable if work is needed, or Timeout.
pub fn wait_until_actionable_or_happy(
    checks_client: &dyn ChecksClient,
    threads_client: &dyn ThreadsClient,
    commit_edits_client: &dyn CommitEditsClient,
    state_client: &dyn PrStateClient,
    git_client: &dyn GitClient,
    owner: &str,
    repo: &str,
    pr_number: u64,
    include_patterns: &[String],
    exclude_patterns: &[String],
    timeout_secs: u64,
    poll_interval_secs: u64,
    min_wait_after_push_secs: u64,
    my_login: &str,
    allow_closed: bool,
) -> Result<WaitResult> {
    let start = Instant::now();
    let timeout = Duration::from_secs(timeout_secs);
    let poll_interval = Duration::from_secs(poll_interval_secs);
    let min_wait_after_push = Duration::from_secs(min_wait_after_push_secs);

    eprintln!(
        "Waiting for PR to become actionable or happy (timeout: {}s, polling every {}s)...",
        timeout_secs, poll_interval_secs
    );

    loop {
        if start.elapsed() >= timeout {
            return Ok(WaitResult::Timeout);
        }

        if let Some(state) = closed_state(state_client, owner, repo, pr_number, allow_closed) {
            return Ok(WaitResult::Closed(state));
        }
        let snapshot = capture_snapshot(
            checks_client,
            threads_client,
            commit_edits_client,
            owner,
            repo,
            pr_number,
            include_patterns,
            exclude_patterns,
            my_login,
        )?;

        // If actionable (comments or failures), return immediately
        if snapshot.is_actionable() {
            return Ok(WaitResult::Actionable);
        }

        // Check if "happy": CI passing (no failures, no pending) and no comments
        if snapshot.is_happy() {
            // Also need to wait min time after last push to ensure CI has triggered
            let last_commit_time = git_client.get_last_commit_time()?;
            let elapsed_since_commit = SystemTime::now()
                .duration_since(last_commit_time)
                .unwrap_or(Duration::ZERO);

            if elapsed_since_commit >= min_wait_after_push {
                return Ok(WaitResult::Happy);
            } else {
                let remaining = min_wait_after_push - elapsed_since_commit;
                eprintln!(
                    "PR looks happy but waiting {}s more to ensure CI has triggered...",
                    remaining.as_secs()
                );
            }
        }

        thread::sleep(poll_interval);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checks::{Check, CheckStatus};
    use crate::commit_edits::tests::TestCommitEditsClient;
    use crate::threads::{ReviewThread, ThreadComment};

    struct TestChecksClient {
        checks: Vec<Check>,
    }

    impl ChecksClient for TestChecksClient {
        fn fetch_checks(&self, _owner: &str, _repo: &str, _pr: u64) -> Result<Vec<Check>> {
            Ok(self.checks.clone())
        }
    }

    struct TestThreadsClient {
        threads: Vec<ReviewThread>,
    }

    impl ThreadsClient for TestThreadsClient {
        fn fetch_threads(&self, _owner: &str, _repo: &str, _pr: u64) -> Result<Vec<ReviewThread>> {
            Ok(self.threads.clone())
        }

        fn fetch_thread_by_comment_id(&self, comment_id: &str) -> Result<ReviewThread> {
            self.threads
                .iter()
                .find(|t| t.comments.iter().any(|c| c.id == comment_id))
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("Comment not found: {}", comment_id))
        }
    }

    /// Answers each `fetch_pr_state` with the next state in line (the last
    /// one repeats); `None` stands for a failed lookup.
    struct TestPrStateClient {
        states: std::sync::Mutex<Vec<Option<PrState>>>,
    }

    impl TestPrStateClient {
        fn new(states: &[Option<PrState>]) -> Self {
            Self { states: std::sync::Mutex::new(states.to_vec()) }
        }
    }

    impl PrStateClient for TestPrStateClient {
        fn fetch_pr_state(&self, _owner: &str, _repo: &str, _pr: u64) -> Result<PrState> {
            let mut states = self.states.lock().unwrap();
            let next = if states.len() > 1 { states.remove(0) } else { states[0] };
            next.ok_or_else(|| anyhow::anyhow!("gh blew up"))
        }
    }

    struct OldCommitGitClient;

    impl GitClient for OldCommitGitClient {
        fn get_last_commit_time(&self) -> Result<SystemTime> {
            Ok(SystemTime::UNIX_EPOCH)
        }
        fn get_head_hash_at(&self, _dir: &std::path::Path) -> Result<String> {
            Ok("abc".into())
        }
        fn reword_commit(&self, _sha: &str, _new_message: &str) -> Result<()> {
            Ok(())
        }
    }

    /// Runs both wait modes against a quiet PR (CI pending, no threads: never
    /// actionable, never happy) whose state goes through `states`.
    fn wait_both(states: &[Option<PrState>], allow_closed: bool, timeout: u64) -> (WaitResult, WaitResult) {
        let checks = TestChecksClient { checks: vec![make_check("ci", CheckStatus::Pending)] };
        let threads = TestThreadsClient { threads: vec![] };
        let edits = TestCommitEditsClient::default();
        let a = wait_until_actionable(
            &checks, &threads, &edits, &TestPrStateClient::new(states),
            "o", "r", 1, &[], &[], timeout, 0, "me", allow_closed,
        )
        .unwrap();
        let b = wait_until_actionable_or_happy(
            &checks, &threads, &edits, &TestPrStateClient::new(states), &OldCommitGitClient,
            "o", "r", 1, &[], &[], timeout, 0, 0, "me", allow_closed,
        )
        .unwrap();
        (a, b)
    }

    #[test]
    fn wait_stops_when_pr_is_already_merged_or_closed() {
        for state in [PrState::Merged, PrState::Closed] {
            let (a, b) = wait_both(&[Some(state)], false, 60);
            assert_eq!(a, WaitResult::Closed(state));
            assert_eq!(b, WaitResult::Closed(state));
        }
    }

    #[test]
    fn wait_stops_when_pr_gets_merged_while_waiting() {
        let states = [Some(PrState::Open), None, Some(PrState::Open), Some(PrState::Merged)];
        let (a, b) = wait_both(&states, false, 60);
        assert_eq!(a, WaitResult::Closed(PrState::Merged));
        assert_eq!(b, WaitResult::Closed(PrState::Merged));
    }

    #[test]
    fn wait_ignores_merge_with_allow_closed() {
        let (a, b) = wait_both(&[Some(PrState::Merged)], true, 0);
        assert_eq!(a, WaitResult::Timeout);
        assert_eq!(b, WaitResult::Timeout);
    }

    #[test]
    fn closed_pr_message_says_to_stop_and_mentions_the_flag() {
        let m = closed_pr_message("acme", "widgets", 7, PrState::Merged);
        assert!(m.contains("acme/widgets#7"), "{m}");
        assert!(m.contains("PR MERGED: stop looping"), "{m}");
        assert!(m.contains("tell the user it merged."), "{m}");
        assert!(m.contains("--allow-closed"), "{m}");
        let m = closed_pr_message("acme", "widgets", 7, PrState::Closed);
        assert!(m.contains("PR CLOSED: stop looping"), "{m}");
        assert!(m.contains("closed without being merged"), "{m}");
        assert!(m.contains("--allow-closed"), "{m}");
    }

    fn make_check(name: &str, status: CheckStatus) -> Check {
        Check {
            name: name.to_string(),
            status,
            url: None,
        }
    }

    fn make_thread(id: &str, resolved: bool, last_comment_body: &str) -> ReviewThread {
        ReviewThread {
            id: id.to_string(),
            is_resolved: resolved,
            is_outdated: false,
            path: Some("test.rs".to_string()),
            line: Some(1),
            comments: vec![ThreadComment {
                id: format!("comment_{}", id),
                author: "reviewer".to_string(),
                body: last_comment_body.to_string(),
                diff_hunk: None,
                url: None,
                created_at: None,
            }],
        }
    }

    #[test]
    fn snapshot_actionable_with_failed_checks() {
        let checks_client = TestChecksClient {
            checks: vec![
                make_check("build", CheckStatus::Pass),
                make_check("test", CheckStatus::Fail),
            ],
        };
        let threads_client = TestThreadsClient { threads: vec![] };

        let commit_edits_client = TestCommitEditsClient::default();
        let snapshot = capture_snapshot(
            &checks_client,
            &threads_client,
            &commit_edits_client,
            "owner",
            "repo",
            1,
            &[],
            &[],
            "reviewer",
        )
        .unwrap();

        assert!(snapshot.is_actionable());
        assert!(snapshot.failed_check_names.contains("test"));
        assert!(snapshot.actionable_thread_ids.is_empty());
    }

    #[test]
    fn snapshot_actionable_with_unresolved_thread() {
        let checks_client = TestChecksClient {
            checks: vec![make_check("build", CheckStatus::Pass)],
        };
        let threads_client = TestThreadsClient {
            threads: vec![make_thread("T1", false, "Please fix this")],
        };

        let commit_edits_client = TestCommitEditsClient::default();
        let snapshot = capture_snapshot(
            &checks_client,
            &threads_client,
            &commit_edits_client,
            "owner",
            "repo",
            1,
            &[],
            &[],
            "reviewer",
        )
        .unwrap();

        assert!(snapshot.is_actionable());
        assert!(snapshot.actionable_thread_ids.contains("T1"));
    }

    #[test]
    fn snapshot_not_actionable_resolved_thread() {
        let checks_client = TestChecksClient {
            checks: vec![make_check("build", CheckStatus::Pass)],
        };
        let threads_client = TestThreadsClient {
            threads: vec![make_thread("T1", true, "Please fix this")],
        };

        let commit_edits_client = TestCommitEditsClient::default();
        let snapshot = capture_snapshot(
            &checks_client,
            &threads_client,
            &commit_edits_client,
            "owner",
            "repo",
            1,
            &[],
            &[],
            "reviewer",
        )
        .unwrap();

        assert!(!snapshot.is_actionable());
    }

    #[test]
    fn snapshot_not_actionable_claude_replied() {
        let checks_client = TestChecksClient {
            checks: vec![make_check("build", CheckStatus::Pass)],
        };
        let threads_client = TestThreadsClient {
            threads: vec![make_thread("T1", false, "🤖 From Claude: Fixed!")],
        };

        let commit_edits_client = TestCommitEditsClient::default();
        let snapshot = capture_snapshot(
            &checks_client,
            &threads_client,
            &commit_edits_client,
            "owner",
            "repo",
            1,
            &[],
            &[],
            "reviewer",
        )
        .unwrap();

        assert!(!snapshot.is_actionable());
    }

    #[test]
    fn snapshot_not_actionable_all_passing() {
        let checks_client = TestChecksClient {
            checks: vec![
                make_check("build", CheckStatus::Pass),
                make_check("test", CheckStatus::Pass),
            ],
        };
        let threads_client = TestThreadsClient { threads: vec![] };

        let commit_edits_client = TestCommitEditsClient::default();
        let snapshot = capture_snapshot(
            &checks_client,
            &threads_client,
            &commit_edits_client,
            "owner",
            "repo",
            1,
            &[],
            &[],
            "reviewer",
        )
        .unwrap();

        assert!(!snapshot.is_actionable());
    }

    #[test]
    fn snapshot_pending_checks_not_actionable() {
        let checks_client = TestChecksClient {
            checks: vec![make_check("build", CheckStatus::Pending)],
        };
        let threads_client = TestThreadsClient { threads: vec![] };

        let commit_edits_client = TestCommitEditsClient::default();
        let snapshot = capture_snapshot(
            &checks_client,
            &threads_client,
            &commit_edits_client,
            "owner",
            "repo",
            1,
            &[],
            &[],
            "reviewer",
        )
        .unwrap();

        assert!(!snapshot.is_actionable());
    }

    #[test]
    fn snapshot_is_ci_happy_all_passing() {
        let snapshot = PrSnapshot {
            actionable_thread_ids: HashSet::new(),
            unresolved_thread_ids: HashSet::new(),
            failed_check_names: HashSet::new(),
            pending_check_names: HashSet::new(),
            pending_reword_ids: HashSet::new(),
        };
        assert!(snapshot.is_ci_happy());
    }

    #[test]
    fn snapshot_is_ci_happy_with_pending() {
        let mut pending = HashSet::new();
        pending.insert("build".to_string());
        let snapshot = PrSnapshot {
            actionable_thread_ids: HashSet::new(),
            unresolved_thread_ids: HashSet::new(),
            failed_check_names: HashSet::new(),
            pending_check_names: pending,
            pending_reword_ids: HashSet::new(),
        };
        assert!(!snapshot.is_ci_happy());
    }

    #[test]
    fn snapshot_is_ci_happy_with_failures() {
        let mut failed = HashSet::new();
        failed.insert("test".to_string());
        let snapshot = PrSnapshot {
            actionable_thread_ids: HashSet::new(),
            unresolved_thread_ids: HashSet::new(),
            failed_check_names: failed,
            pending_check_names: HashSet::new(),
            pending_reword_ids: HashSet::new(),
        };
        assert!(!snapshot.is_ci_happy());
    }

    #[test]
    fn snapshot_is_happy_no_comments_ci_passing() {
        let snapshot = PrSnapshot {
            actionable_thread_ids: HashSet::new(),
            unresolved_thread_ids: HashSet::new(),
            failed_check_names: HashSet::new(),
            pending_check_names: HashSet::new(),
            pending_reword_ids: HashSet::new(),
        };
        assert!(snapshot.is_happy());
    }

    #[test]
    fn snapshot_is_happy_with_comments() {
        let mut threads = HashSet::new();
        threads.insert("T1".to_string());
        let snapshot = PrSnapshot {
            actionable_thread_ids: threads,
            unresolved_thread_ids: HashSet::new(),
            failed_check_names: HashSet::new(),
            pending_check_names: HashSet::new(),
            pending_reword_ids: HashSet::new(),
        };
        assert!(!snapshot.is_happy());
    }

    #[test]
    fn snapshot_is_happy_with_pending_ci() {
        let mut pending = HashSet::new();
        pending.insert("build".to_string());
        let snapshot = PrSnapshot {
            actionable_thread_ids: HashSet::new(),
            unresolved_thread_ids: HashSet::new(),
            failed_check_names: HashSet::new(),
            pending_check_names: pending,
            pending_reword_ids: HashSet::new(),
        };
        assert!(!snapshot.is_happy());
    }

    #[test]
    fn snapshot_ignores_paperclip_threads() {
        let checks_client = TestChecksClient {
            checks: vec![make_check("build", CheckStatus::Pass)],
        };
        // An unresolved thread with a paperclip should be ignored
        let threads_client = TestThreadsClient {
            threads: vec![ReviewThread {
                id: "T1".to_string(),
                is_resolved: false,
                is_outdated: false,
                path: Some("test.rs".to_string()),
                line: Some(1),
                comments: vec![ThreadComment {
                    id: "C1".to_string(),
                    author: "reviewer".to_string(),
                    body: ":paperclip: This is for human review".to_string(),
                    diff_hunk: None,
                    url: None,
                    created_at: None,
                }],
            }],
        };

        let commit_edits_client = TestCommitEditsClient::default();
        let snapshot = capture_snapshot(
            &checks_client,
            &threads_client,
            &commit_edits_client,
            "owner",
            "repo",
            1,
            &[],
            &[],
            "reviewer",
        )
        .unwrap();

        // Paperclip thread should not appear in either actionable or unresolved
        assert!(snapshot.actionable_thread_ids.is_empty());
        assert!(snapshot.unresolved_thread_ids.is_empty());
        assert!(snapshot.is_happy());
    }

    #[test]
    fn snapshot_ignores_paperclip_thread_where_only_one_comment_has_marker() {
        let checks_client = TestChecksClient {
            checks: vec![make_check("build", CheckStatus::Pass)],
        };
        // Thread has paperclip in only one comment but entire thread is excluded
        let threads_client = TestThreadsClient {
            threads: vec![ReviewThread {
                id: "T1".to_string(),
                is_resolved: false,
                is_outdated: false,
                path: Some("test.rs".to_string()),
                line: Some(1),
                comments: vec![
                    ThreadComment {
                        id: "C1".to_string(),
                        author: "reviewer".to_string(),
                        body: "Please fix this".to_string(),
                        diff_hunk: None,
                        url: None,
                        created_at: None,
                    },
                    ThreadComment {
                        id: "C2".to_string(),
                        author: "reviewer".to_string(),
                        body: ":paperclip: But note this for human review".to_string(),
                        diff_hunk: None,
                        url: None,
                        created_at: None,
                    },
                ],
            }],
        };

        let commit_edits_client = TestCommitEditsClient::default();
        let snapshot = capture_snapshot(
            &checks_client,
            &threads_client,
            &commit_edits_client,
            "owner",
            "repo",
            1,
            &[],
            &[],
            "reviewer",
        )
        .unwrap();

        assert!(snapshot.actionable_thread_ids.is_empty());
        assert!(snapshot.unresolved_thread_ids.is_empty());
    }

    #[test]
    fn snapshot_ignores_unresolved_thread_started_by_someone_else() {
        // A thread someone else started, still unresolved, shouldn't block
        // `ready` — only conversations I started need to be resolved.
        let checks_client = TestChecksClient {
            checks: vec![make_check("build", CheckStatus::Pass)],
        };
        let threads_client = TestThreadsClient {
            threads: vec![ReviewThread {
                id: "T1".to_string(),
                is_resolved: false,
                is_outdated: false,
                path: Some("test.rs".to_string()),
                line: Some(1),
                comments: vec![ThreadComment {
                    id: "C1".to_string(),
                    author: "someone-else".to_string(),
                    body: "Their own question".to_string(),
                    diff_hunk: None,
                    url: None,
                    created_at: None,
                }],
            }],
        };

        let commit_edits_client = TestCommitEditsClient::default();
        let snapshot = capture_snapshot(
            &checks_client,
            &threads_client,
            &commit_edits_client,
            "owner",
            "repo",
            1,
            &[],
            &[],
            "reviewer",
        )
        .unwrap();

        assert!(snapshot.actionable_thread_ids.is_empty());
        assert!(snapshot.unresolved_thread_ids.is_empty());
        assert!(snapshot.is_happy());
    }
}
