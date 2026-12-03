// CLI argument parsing using clap.
// Defines the command-line interface for pr-loop.

use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(name = "pr-loop")]
#[command(about = "CLI tool to help Claude Code manage PR workflows")]
#[command(version)]
pub struct Cli {
    /// GitHub repository in OWNER/REPO format (auto-detected if not specified)
    #[arg(long, global = true)]
    pub repo: Option<String>,

    /// Pull request number (auto-detected if not specified)
    #[arg(long, global = true)]
    pub pr: Option<u64>,

    /// Glob pattern for CI checks to include (can be repeated)
    #[arg(long = "include-checks", global = true, env = "PR_LOOP_INCLUDE_CHECKS", value_delimiter = ',')]
    pub include_checks: Vec<String>,

    /// Glob pattern for CI checks to exclude (can be repeated)
    #[arg(long = "exclude-checks", global = true, env = "PR_LOOP_EXCLUDE_CHECKS", value_delimiter = ',')]
    pub exclude_checks: Vec<String>,

    /// Wait until the PR becomes actionable (has comments needing response or CI failures)
    #[arg(long, conflicts_with = "wait_until_actionable_or_happy")]
    pub wait_until_actionable: bool,

    /// Wait until PR is "happy" (CI passing, no comments) or actionable. Exits successfully
    /// when CI passes with no unaddressed comments (after waiting for CI to trigger).
    #[arg(long, conflicts_with = "wait_until_actionable")]
    pub wait_until_actionable_or_happy: bool,

    /// Timeout in seconds for wait modes (default: 1800 = 30 minutes)
    #[arg(long, default_value = "1800")]
    pub timeout: u64,

    /// Polling interval in seconds for wait modes (default: 5)
    #[arg(long, default_value = "5")]
    pub poll_interval: u64,

    /// Minimum seconds to wait after last push before considering PR "happy" (default: 30)
    #[arg(long, default_value = "30")]
    pub min_wait_after_push: u64,

    /// Keep looping even if the PR has been merged or closed. Without this, the main command
    /// (and the wait modes) stop as soon as they see the PR is no longer open.
    #[arg(long)]
    pub allow_closed: bool,

    /// Maintain a status block in the PR description indicating LLM iteration is in progress.
    /// Requires the PR to be in draft mode.
    #[arg(long)]
    pub maintain_status: bool,

    /// Custom status message to include in the PR description status block.
    /// Only used when --maintain-status is set.
    #[arg(long)]
    pub status_message: Option<String>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Reply to a review thread comment
    Reply {
        /// The comment ID this reply is responding to. The thread is derived from
        /// the comment. If there are newer human comments after this one, an
        /// acknowledgment will be added and those comments will be printed for
        /// the invoker to address.
        #[arg(long)]
        in_reply_to: String,

        /// The message to post (will be prefixed with "🤖 From Claude:")
        #[arg(long)]
        message: String,

        /// Post this as a quick interim acknowledgment rather than a final
        /// reply. Use this when you want to let the human know you've seen
        /// their comment before you've actually finished addressing it —
        /// the thread will keep showing up as needing a response until you
        /// reply again without this flag.
        #[arg(long)]
        in_progress: bool,
    },

    /// Apply a pending commit-message reword request (see the tool's default
    /// output for pending requests). Rewrites the target commit's message
    /// in place via `git rebase -i` and deletes the request comment on
    /// success. Does not push — follow up with `git push --force-with-lease`.
    RewordCommit {
        /// Full SHA of the commit to reword, as given in the reword request.
        #[arg(long)]
        commit: String,

        /// The new commit message (replaces the entire message, headline
        /// and body), exactly as given in the reword request.
        #[arg(long)]
        message: String,

        /// The GitHub comment ID of the request being applied; deleted once
        /// the reword succeeds.
        #[arg(long)]
        request_id: String,
    },

    /// Mark the PR as ready for review.
    /// Validates the PR is happy (CI passing, no unresolved threads), removes the status block,
    /// and marks the PR as non-draft.
    Ready {
        /// Preserve review threads where all comments are from Claude (resolved threads only).
        /// By default, these are deleted as they are typically noise from the LLM iteration process.
        #[arg(long)]
        preserve_claude_threads: bool,

        /// GitHub username(s) to request review from after marking the PR ready.
        /// Can be specified multiple times: --reviewer alice --reviewer bob
        #[arg(long)]
        reviewer: Vec<String>,

        /// Require the PR to have exactly this many commits. By default, `ready` requires
        /// exactly one commit. Use this when you intentionally craft a multi-commit PR and
        /// want to verify the expected number of commits before marking ready.
        #[arg(long)]
        expected_commits: Option<u64>,
    },

    /// Delete resolved review threads where all comments are from Claude.
    /// These are typically noise from the LLM iteration process.
    /// Unlike `ready`, this does not validate PR state or mark it as non-draft.
    CleanThreads,

    /// Show CI check status and failure logs.
    /// Does not modify the PR or post comments. Works on any PR (draft or not).
    Checks,

    /// Run the web UI server. Intended to run at login (see `--install`) so
    /// you can keep a single bookmark like http://127.0.0.1:10099/ that
    /// always "just works" — every `pr-loop` invocation registers the PR
    /// it's working on with the hub, so PRs show up automatically as you
    /// work on them and drop off a while after you stop.
    /// (Port 10099 reads as "LOOpp" if you squint.)
    Hub {
        /// TCP port to bind on. Overrides config file's `[hub].port`.
        #[arg(long)]
        port: Option<u16>,

        /// Address(es) to bind on. Overrides config file's `[hub].bind`.
        /// Repeat for multiple: `--bind 127.0.0.1 --bind 100.64.1.2`.
        #[arg(long)]
        bind: Vec<String>,

        /// Write a LaunchAgent plist to ~/Library/LaunchAgents. Does NOT
        /// start it automatically; prints the `launchctl bootstrap` command.
        #[arg(long, conflicts_with = "uninstall")]
        install: bool,

        /// Print the `launchctl bootout` and `rm` commands for the installed
        /// LaunchAgent. Does NOT run them automatically.
        #[arg(long, conflicts_with = "install")]
        uninstall: bool,
    },

    /// Inspect the config file (~/.config/pr-loop/config.toml).
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },

    /// Print the Claude Code status that `pr-loop web` infers for the current
    /// directory — the transcript path it picked, the session file it matched,
    /// and the resulting activity. Useful for debugging why the web UI isn't
    /// showing the expected state.
    CcStatus,

    /// Print a one-line summary of the PRs that have a `--wait-until-*` loop
    /// running right now (machine-wide), for use as a Claude Code
    /// `statusLine` command. Prints nothing when no loops are running.
    Statusline,

    /// Print your GitHub inbox: the notification threads where someone
    /// (not you, not a bot) has done something since you last looked, and
    /// the PRs that personally request your review. Reads the cache that
    /// `pr-loop hub` keeps when `[inbox] enabled = true` is in the config
    /// file; never talks to GitHub itself.
    Inbox {
        /// Print the inbox as JSON instead of text, for programs (the
        /// gh-inbox plugin's pane reads this):
        /// `{fetchedAt, threads: [{id, reason, unread, updatedAt, repo,
        /// number, title, url, last: {who, what, body} | null}], reviews:
        /// [{repo, number, title, author, updatedAt, url}], error?}`.
        /// `threads` are the shown ones only, newest first; `error` is why
        /// the last poll failed, when it did.
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        action: Option<InboxAction>,
    },
    /// Manage the per-viewer "Viewed" checkboxes on the PR's Files Changed tab.
    ViewState {
        #[command(subcommand)]
        action: ViewStateAction,
    },
}

#[derive(clap::Subcommand, Debug)]
pub enum ViewStateAction {
    /// Export the current viewed/unviewed/dismissed state of every file in
    /// the PR to a JSON file. Useful to snapshot before a bulk "mark all" so
    /// you can restore it afterward with `set`.
    Export {
        /// Path to write the exported state to.
        #[arg(long)]
        file: PathBuf,
    },

    /// Read a file written by `export` and apply its viewed state to the PR.
    /// Refuses to run if the file was exported from a different repo/PR.
    /// Paths that no longer exist in the current PR are skipped and reported,
    /// not treated as an error.
    Set {
        /// Path to a previously exported state file.
        #[arg(long)]
        file: PathBuf,
    },

    /// Mark every file in the PR as viewed.
    MarkAllViewed {
        /// Only affect files with this extension (e.g. `yaml`). Can be
        /// repeated to match multiple extensions, mirroring the extension
        /// filter in the GitHub PR "Files changed" tab.
        #[arg(long = "extension")]
        extension: Vec<String>,
    },

    /// Mark every file in the PR as unviewed.
    MarkAllUnviewed {
        /// Only affect files with this extension (e.g. `yaml`). Can be
        /// repeated to match multiple extensions, mirroring the extension
        /// filter in the GitHub PR "Files changed" tab.
        #[arg(long = "extension")]
        extension: Vec<String>,
    },
}

#[derive(clap::Subcommand, Debug)]
pub enum InboxAction {
    /// Ask the hub to poll GitHub right now, and wait until it has.
    Refresh,
    /// Print the path of the inbox cache file (whether or not it exists).
    Path,
    /// Run one poll cycle in this process, without the hub, against the
    /// given cache file (which also seeds it), and report what it cost.
    /// For trying the poller out by hand.
    #[command(hide = true)]
    PollOnce {
        #[arg(long)]
        cache_path: PathBuf,
        /// Keep going for this many cycles, a poll interval apart.
        #[arg(long, default_value = "1")]
        cycles: u32,
    },
}

#[derive(clap::Subcommand, Debug)]
pub enum ConfigAction {
    /// Print the path to the config file (whether or not it exists).
    Path,
    /// Print the effective config (file contents + defaults filled in) as TOML.
    Print,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use serial_test::serial;

    #[test]
    fn verify_cli() {
        // Verifies that the CLI is well-formed
        Cli::command().debug_assert();
    }

    #[test]
    fn parse_inbox_subcommands() {
        let cli = Cli::parse_from(["pr-loop", "inbox"]);
        assert!(matches!(cli.command, Some(Command::Inbox { json: false, action: None })));
        let cli = Cli::parse_from(["pr-loop", "inbox", "--json"]);
        assert!(matches!(cli.command, Some(Command::Inbox { json: true, action: None })));
        let cli = Cli::parse_from(["pr-loop", "inbox", "refresh"]);
        assert!(matches!(cli.command, Some(Command::Inbox { action: Some(InboxAction::Refresh), .. })));
        let cli = Cli::parse_from(["pr-loop", "inbox", "path"]);
        assert!(matches!(cli.command, Some(Command::Inbox { action: Some(InboxAction::Path), .. })));
        let cli = Cli::parse_from(["pr-loop", "inbox", "poll-once", "--cache-path", "/x/y.json"]);
        match cli.command {
            Some(Command::Inbox { action: Some(InboxAction::PollOnce { cache_path, cycles }), .. }) => {
                assert_eq!(cache_path, PathBuf::from("/x/y.json"));
                assert_eq!(cycles, 1);
            }
            other => panic!("unexpected: {:?}", other),
        }
    }

    #[test]
    #[serial]
    fn parse_no_args() {
        // Clear env vars to ensure clean state
        // SAFETY: Test is serialized via #[serial]
        unsafe {
            std::env::remove_var("PR_LOOP_INCLUDE_CHECKS");
            std::env::remove_var("PR_LOOP_EXCLUDE_CHECKS");
        }

        let cli = Cli::parse_from(["pr-loop"]);
        assert!(cli.repo.is_none());
        assert!(cli.pr.is_none());
        assert!(cli.include_checks.is_empty());
        assert!(cli.exclude_checks.is_empty());
        assert!(cli.command.is_none());
    }

    #[test]
    fn parse_with_repo_and_pr() {
        let cli = Cli::parse_from(["pr-loop", "--repo", "owner/repo", "--pr", "123"]);
        assert_eq!(cli.repo, Some("owner/repo".to_string()));
        assert_eq!(cli.pr, Some(123));
    }

    #[test]
    fn parse_with_check_filters() {
        let cli = Cli::parse_from([
            "pr-loop",
            "--include-checks",
            "ci/*",
            "--include-checks",
            "build",
            "--exclude-checks",
            "lint",
        ]);
        assert_eq!(cli.include_checks, vec!["ci/*", "build"]);
        assert_eq!(cli.exclude_checks, vec!["lint"]);
    }

    #[test]
    fn parse_reply_command() {
        let cli = Cli::parse_from([
            "pr-loop",
            "reply",
            "--in-reply-to",
            "PRRC_456",
            "--message",
            "Fixed the issue",
        ]);
        match cli.command {
            Some(Command::Reply { in_reply_to, message, in_progress }) => {
                assert_eq!(in_reply_to, "PRRC_456");
                assert_eq!(message, "Fixed the issue");
                assert!(!in_progress);
            }
            _ => panic!("Expected Reply command"),
        }
    }

    #[test]
    fn parse_reword_commit_command() {
        let cli = Cli::parse_from([
            "pr-loop",
            "reword-commit",
            "--commit",
            "abc123",
            "--message",
            "New message",
            "--request-id",
            "789",
        ]);
        match cli.command {
            Some(Command::RewordCommit { commit, message, request_id }) => {
                assert_eq!(commit, "abc123");
                assert_eq!(message, "New message");
                assert_eq!(request_id, "789");
            }
            _ => panic!("Expected RewordCommit command"),
        }
    }

    #[test]
    fn parse_reply_command_in_progress() {
        let cli = Cli::parse_from([
            "pr-loop",
            "reply",
            "--in-reply-to",
            "PRRC_456",
            "--message",
            "Looking into it",
            "--in-progress",
        ]);
        match cli.command {
            Some(Command::Reply { in_reply_to, message, in_progress }) => {
                assert_eq!(in_reply_to, "PRRC_456");
                assert_eq!(message, "Looking into it");
                assert!(in_progress);
            }
            _ => panic!("Expected Reply command"),
        }
    }

    #[test]
    fn global_args_work_with_subcommand() {
        let cli = Cli::parse_from([
            "pr-loop",
            "--repo",
            "foo/bar",
            "--pr",
            "42",
            "reply",
            "--in-reply-to",
            "C1",
            "--message",
            "msg",
        ]);
        assert_eq!(cli.repo, Some("foo/bar".to_string()));
        assert_eq!(cli.pr, Some(42));
        assert!(matches!(cli.command, Some(Command::Reply { .. })));
    }

    #[test]
    #[serial]
    fn parse_check_filters_from_env() {
        // SAFETY: Test is serialized via #[serial]
        unsafe {
            std::env::set_var("PR_LOOP_INCLUDE_CHECKS", "ci/*,build");
            std::env::set_var("PR_LOOP_EXCLUDE_CHECKS", "lint,codecov/*");
        }

        let cli = Cli::parse_from(["pr-loop"]);
        assert_eq!(cli.include_checks, vec!["ci/*", "build"]);
        assert_eq!(cli.exclude_checks, vec!["lint", "codecov/*"]);

        // Clean up
        unsafe {
            std::env::remove_var("PR_LOOP_INCLUDE_CHECKS");
            std::env::remove_var("PR_LOOP_EXCLUDE_CHECKS");
        }
    }

    #[test]
    #[serial]
    fn cli_args_override_env() {
        // SAFETY: Test is serialized via #[serial]
        unsafe {
            std::env::set_var("PR_LOOP_INCLUDE_CHECKS", "from-env");
        }

        let cli = Cli::parse_from(["pr-loop", "--include-checks", "from-cli"]);
        assert_eq!(cli.include_checks, vec!["from-cli"]);

        // Clean up
        unsafe {
            std::env::remove_var("PR_LOOP_INCLUDE_CHECKS");
        }
    }

    #[test]
    fn parse_wait_until_actionable() {
        let cli = Cli::parse_from(["pr-loop", "--wait-until-actionable"]);
        assert!(cli.wait_until_actionable);
        assert_eq!(cli.timeout, 1800); // default 30 minutes
        assert_eq!(cli.poll_interval, 5); // default 5 seconds
    }

    #[test]
    fn parse_wait_with_custom_timeout() {
        let cli = Cli::parse_from([
            "pr-loop",
            "--wait-until-actionable",
            "--timeout",
            "600",
            "--poll-interval",
            "10",
        ]);
        assert!(cli.wait_until_actionable);
        assert_eq!(cli.timeout, 600);
        assert_eq!(cli.poll_interval, 10);
    }

    #[test]
    fn parse_wait_until_actionable_or_happy() {
        let cli = Cli::parse_from(["pr-loop", "--wait-until-actionable-or-happy"]);
        assert!(cli.wait_until_actionable_or_happy);
        assert!(!cli.wait_until_actionable);
        assert_eq!(cli.min_wait_after_push, 30); // default 30 seconds
    }

    #[test]
    fn parse_wait_until_actionable_or_happy_with_min_wait() {
        let cli = Cli::parse_from([
            "pr-loop",
            "--wait-until-actionable-or-happy",
            "--min-wait-after-push",
            "60",
        ]);
        assert!(cli.wait_until_actionable_or_happy);
        assert_eq!(cli.min_wait_after_push, 60);
    }

    #[test]
    fn parse_allow_closed() {
        assert!(!Cli::parse_from(["pr-loop", "--wait-until-actionable"]).allow_closed);
        assert!(Cli::parse_from(["pr-loop", "--wait-until-actionable", "--allow-closed"]).allow_closed);
    }

    #[test]
    fn parse_maintain_status() {
        let cli = Cli::parse_from(["pr-loop", "--maintain-status"]);
        assert!(cli.maintain_status);
        assert!(cli.status_message.is_none());
    }

    #[test]
    fn parse_maintain_status_with_message() {
        let cli = Cli::parse_from([
            "pr-loop",
            "--maintain-status",
            "--status-message",
            "Struggling with CI failures",
        ]);
        assert!(cli.maintain_status);
        assert_eq!(
            cli.status_message,
            Some("Struggling with CI failures".to_string())
        );
    }

    #[test]
    fn parse_ready_command() {
        let cli = Cli::parse_from(["pr-loop", "ready"]);
        match cli.command {
            Some(Command::Ready { preserve_claude_threads, reviewer, expected_commits }) => {
                assert!(!preserve_claude_threads);
                assert!(reviewer.is_empty());
                assert!(expected_commits.is_none());
            }
            _ => panic!("Expected Ready command"),
        }
    }

    #[test]
    fn parse_ready_command_with_global_args() {
        let cli = Cli::parse_from(["pr-loop", "--repo", "owner/repo", "--pr", "123", "ready"]);
        assert_eq!(cli.repo, Some("owner/repo".to_string()));
        assert_eq!(cli.pr, Some(123));
        match cli.command {
            Some(Command::Ready { preserve_claude_threads, reviewer, expected_commits }) => {
                assert!(!preserve_claude_threads);
                assert!(reviewer.is_empty());
                assert!(expected_commits.is_none());
            }
            _ => panic!("Expected Ready command"),
        }
    }

    #[test]
    fn parse_clean_threads_command() {
        let cli = Cli::parse_from(["pr-loop", "clean-threads"]);
        assert!(matches!(cli.command, Some(Command::CleanThreads)));
    }

    #[test]
    fn parse_clean_threads_command_with_global_args() {
        let cli = Cli::parse_from(["pr-loop", "--repo", "owner/repo", "--pr", "123", "clean-threads"]);
        assert_eq!(cli.repo, Some("owner/repo".to_string()));
        assert_eq!(cli.pr, Some(123));
        assert!(matches!(cli.command, Some(Command::CleanThreads)));
    }

    #[test]
    fn parse_checks_command() {
        let cli = Cli::parse_from(["pr-loop", "checks"]);
        assert!(matches!(cli.command, Some(Command::Checks)));
    }

    #[test]
    fn parse_checks_command_with_global_args() {
        let cli = Cli::parse_from(["pr-loop", "--repo", "owner/repo", "--pr", "123", "checks"]);
        assert_eq!(cli.repo, Some("owner/repo".to_string()));
        assert_eq!(cli.pr, Some(123));
        assert!(matches!(cli.command, Some(Command::Checks)));
    }

    #[test]
    fn parse_ready_command_with_preserve_claude_threads() {
        let cli = Cli::parse_from(["pr-loop", "ready", "--preserve-claude-threads"]);
        match cli.command {
            Some(Command::Ready { preserve_claude_threads, reviewer, expected_commits }) => {
                assert!(preserve_claude_threads);
                assert!(reviewer.is_empty());
                assert!(expected_commits.is_none());
            }
            _ => panic!("Expected Ready command"),
        }
    }

    #[test]
    fn parse_hub_command_defaults() {
        let cli = Cli::parse_from(["pr-loop", "hub"]);
        match cli.command {
            Some(Command::Hub { port, bind, install, uninstall }) => {
                assert!(port.is_none());
                assert!(bind.is_empty());
                assert!(!install);
                assert!(!uninstall);
            }
            _ => panic!("Expected Hub command"),
        }
    }

    #[test]
    fn parse_hub_command_with_flags() {
        let cli = Cli::parse_from([
            "pr-loop", "hub",
            "--port", "11111",
            "--bind", "0.0.0.0",
        ]);
        match cli.command {
            Some(Command::Hub { port, bind, .. }) => {
                assert_eq!(port, Some(11111));
                assert_eq!(bind, vec!["0.0.0.0".to_string()]);
            }
            _ => panic!("Expected Hub command"),
        }
    }

    #[test]
    fn parse_config_path() {
        let cli = Cli::parse_from(["pr-loop", "config", "path"]);
        assert!(matches!(
            cli.command,
            Some(Command::Config { action: ConfigAction::Path })
        ));
    }

    #[test]
    fn parse_config_print() {
        let cli = Cli::parse_from(["pr-loop", "config", "print"]);
        assert!(matches!(
            cli.command,
            Some(Command::Config { action: ConfigAction::Print })
        ));
    }

    #[test]
    fn parse_ready_command_with_reviewer() {
        let cli = Cli::parse_from(["pr-loop", "ready", "--reviewer", "octocat"]);
        match cli.command {
            Some(Command::Ready { preserve_claude_threads, reviewer, expected_commits }) => {
                assert!(!preserve_claude_threads);
                assert_eq!(reviewer, vec!["octocat".to_string()]);
                assert!(expected_commits.is_none());
            }
            _ => panic!("Expected Ready command"),
        }
    }

    #[test]
    fn parse_view_state_export() {
        let cli = Cli::parse_from(["pr-loop", "view-state", "export", "--file", "state.json"]);
        match cli.command {
            Some(Command::ViewState { action: ViewStateAction::Export { file } }) => {
                assert_eq!(file, PathBuf::from("state.json"));
            }
            _ => panic!("Expected ViewState Export command"),
        }
    }

    #[test]
    fn parse_view_state_set() {
        let cli = Cli::parse_from(["pr-loop", "view-state", "set", "--file", "state.json"]);
        match cli.command {
            Some(Command::ViewState { action: ViewStateAction::Set { file } }) => {
                assert_eq!(file, PathBuf::from("state.json"));
            }
            _ => panic!("Expected ViewState Set command"),
        }
    }

    #[test]
    fn parse_view_state_mark_all_viewed() {
        let cli = Cli::parse_from(["pr-loop", "view-state", "mark-all-viewed"]);
        match cli.command {
            Some(Command::ViewState { action: ViewStateAction::MarkAllViewed { extension } }) => {
                assert!(extension.is_empty());
            }
            _ => panic!("Expected ViewState MarkAllViewed command"),
        }
    }

    #[test]
    fn parse_view_state_mark_all_viewed_with_extension() {
        let cli = Cli::parse_from([
            "pr-loop", "view-state", "mark-all-viewed", "--extension", "yaml", "--extension", "yml",
        ]);
        match cli.command {
            Some(Command::ViewState { action: ViewStateAction::MarkAllViewed { extension } }) => {
                assert_eq!(extension, vec!["yaml".to_string(), "yml".to_string()]);
            }
            _ => panic!("Expected ViewState MarkAllViewed command"),
        }
    }

    #[test]
    fn parse_view_state_mark_all_unviewed() {
        let cli = Cli::parse_from(["pr-loop", "view-state", "mark-all-unviewed"]);
        match cli.command {
            Some(Command::ViewState { action: ViewStateAction::MarkAllUnviewed { extension } }) => {
                assert!(extension.is_empty());
            }
            _ => panic!("Expected ViewState MarkAllUnviewed command"),
        }
    }

    #[test]
    fn parse_view_state_mark_all_unviewed_with_extension() {
        let cli = Cli::parse_from([
            "pr-loop", "view-state", "mark-all-unviewed", "--extension", "yaml",
        ]);
        match cli.command {
            Some(Command::ViewState { action: ViewStateAction::MarkAllUnviewed { extension } }) => {
                assert_eq!(extension, vec!["yaml".to_string()]);
            }
            _ => panic!("Expected ViewState MarkAllUnviewed command"),
        }
    }

    #[test]
    fn parse_view_state_with_global_args() {
        let cli = Cli::parse_from([
            "pr-loop", "--repo", "owner/repo", "--pr", "123", "view-state", "mark-all-viewed",
        ]);
        assert_eq!(cli.repo, Some("owner/repo".to_string()));
        assert_eq!(cli.pr, Some(123));
        assert!(matches!(
            cli.command,
            Some(Command::ViewState { action: ViewStateAction::MarkAllViewed { .. } })
        ));
    }

    #[test]
    fn parse_ready_command_with_expected_commits() {
        let cli = Cli::parse_from(["pr-loop", "ready", "--expected-commits", "3"]);
        match cli.command {
            Some(Command::Ready { preserve_claude_threads, reviewer, expected_commits }) => {
                assert!(!preserve_claude_threads);
                assert!(reviewer.is_empty());
                assert_eq!(expected_commits, Some(3));
            }
            _ => panic!("Expected Ready command"),
        }
    }
}
