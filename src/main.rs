// pr-loop: CLI tool to help Claude Code manage PR workflows.
// Analyzes PR state (CI checks, review threads) and recommends next actions.

mod analysis;
mod cc_status;
mod checks;
mod circleci;
mod cli;
mod commit_edits;
mod commits;
mod config;
mod credentials;
mod gh_actions;
mod git;
mod github;
mod hub;
mod hub_guard;
mod inbox;
mod loops;
#[cfg(test)]
mod graphql_validation;
mod pr;
mod reply;
mod threads;
mod view_state;
mod wait;
mod web;

use analysis::{analyze_pr, NextAction};
use checks::{get_checks_summary, CheckStatus, ChecksSummary, RealChecksClient};
use circleci::{
    get_job_failures, is_circleci_url, parse_circleci_url, CircleCiFailureInfo, FailedStepLog,
    RealCircleCiClient,
};
use clap::Parser;
use cli::{Cli, Command, InboxAction, ViewStateAction};
use commit_edits::{CommitEditsClient, RealCommitEditsClient};
use credentials::{CredentialProvider, Credentials, RealCredentialProvider};
use git::{GitClient, RealGitClient};
use github::{
    resolve_pr_context, GitHubClient, MergeableClient, MergeableStatus, PrContext,
    RealGitHubClient, RealMergeableClient, RealPrStateClient,
};
use pr::{has_status_block, remove_status_block, update_body_with_status, PrClient, RealPrClient};
use reply::{format_claude_message, should_post_as_in_progress, RealReplyClient, ReplyClient};
use threads::{
    cleanable_threads, RealThreadsClient, ReviewThread, ThreadsClient, CLAUDE_MARKER,
    PAPERCLIP_EMOJI, PAPERCLIP_SHORTCODE,
};
use view_state::{
    filter_by_extensions, plan_set, paths_needing_mark_unviewed, paths_needing_mark_viewed,
    RealViewStateClient, ViewStateClient, ViewStateFile,
};
use wait::{
    capture_snapshot, closed_pr_message, closed_state, wait_until_actionable,
    wait_until_actionable_or_happy, WaitResult,
};
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

fn main() {
    let cli = Cli::parse();

    // Commands that don't need PR context, credentials, or GitHub access:
    // handle them before the rest of setup.
    match &cli.command {
        Some(Command::Hub { port, bind, install, uninstall }) => {
            let cfg = config::load();
            let result = if *install {
                hub::install()
            } else if *uninstall {
                hub::uninstall()
            } else {
                let resolved_port = port.unwrap_or_else(|| cfg.hub_port());
                let resolved_binds = if !bind.is_empty() {
                    bind.clone()
                } else {
                    cfg.hub_binds()
                };
                hub::run(&resolved_binds, resolved_port, &cfg)
            };
            if let Err(e) = result {
                eprintln!("Error: {}", e);
                std::process::exit(1);
            }
            return;
        }
        Some(Command::CcStatus) => {
            let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
            let diag = cc_status::diagnose_cc_status(&cwd);
            println!("cwd:              {}", diag.cwd.display());
            println!(
                "project dir:      {}",
                diag.project_dir
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "<none>".to_string())
            );
            println!(
                "transcript:       {}",
                diag.transcript
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "<none>".to_string())
            );
            println!(
                "sessionId:        {}",
                diag.session_id.as_deref().unwrap_or("<none>")
            );
            println!(
                "session file:     {}",
                diag.session_file
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "<none — CC running? version too old?>".to_string())
            );
            println!(
                "session status:   {}",
                diag.session_status_raw.as_deref().unwrap_or("<none>")
            );
            println!(
                "session waitingFor: {}",
                diag.session_waiting_for.as_deref().unwrap_or("<none>")
            );
            println!();
            match &diag.status {
                Some(s) => {
                    let json = serde_json::to_string_pretty(s).unwrap_or_default();
                    println!("{}", json);
                }
                None => println!("<no CcStatus computed>"),
            }
            return;
        }
        Some(Command::Statusline) => {
            run_statusline();
            return;
        }
        Some(Command::Inbox { json, action }) => {
            if let Err(e) = run_inbox_command(action.as_ref(), *json) {
                eprintln!("Error: {}", e);
                std::process::exit(1);
            }
            return;
        }
        Some(Command::Config { action }) => {
            match action {
                cli::ConfigAction::Path => {
                    match config::config_path() {
                        Ok(p) => println!("{}", p.display()),
                        Err(e) => {
                            eprintln!("Error: {}", e);
                            std::process::exit(1);
                        }
                    }
                }
                cli::ConfigAction::Print => {
                    let cfg = config::load();
                    match toml::to_string_pretty(&cfg) {
                        Ok(s) => print!("{}", s),
                        Err(e) => {
                            eprintln!("Error: {}", e);
                            std::process::exit(1);
                        }
                    }
                }
            }
            return;
        }
        _ => {}
    }

    // Get credentials
    let provider = RealCredentialProvider;
    let creds = match provider.get_credentials() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
    };

    // Warn if CircleCI token is missing (needed for detailed CI logs, deferred)
    if creds.circleci_token.is_none() {
        eprintln!("Note: CIRCLECI_TOKEN not set. CircleCI log details will be unavailable.");
    }

    // Resolve PR context (from args or auto-detect)
    let gh_client = RealGitHubClient;
    let pr_context = match resolve_pr_context(&gh_client, cli.repo.as_deref(), cli.pr) {
        Ok(ctx) => ctx,
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
    };

    // Let `pr-loop hub` (if running) know we're working on this PR, so its
    // web UI picks it up. The hub is assumed to be at its configured/default
    // port on 127.0.0.1 — no discovery. Best-effort: never fail the command
    // over this, just let the user know once so they're not left wondering
    // why the PR never shows up in the browser.
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if !hub::notify_register(&pr_context, &cwd) {
        eprintln!(
            "Note: pr-loop hub doesn't seem to be running on port {} — this PR won't show in \
             the web UI. Run `pr-loop hub` to start it.",
            config::load().hub_port()
        );
    }
    // Keep the hub's tracker alive for the life of this process. Matters for
    // long `--wait-until-actionable[-or-happy]` runs, which can otherwise
    // outlast the hub's staleness window between re-registrations.
    {
        let heartbeat_ctx = pr_context.clone();
        let heartbeat_cwd = cwd.clone();
        thread::spawn(move || loop {
            thread::sleep(Duration::from_secs(60));
            hub::notify_register(&heartbeat_ctx, &heartbeat_cwd);
        });
    }

    // Initialize PR client for status operations
    let pr_client = RealPrClient;

    // The main loop command has nothing to do on a merged or closed PR, and
    // the user is almost certainly done with it: say so and stop, before the
    // --maintain-status draft check below (a merged PR is never a draft).
    let state_client = RealPrStateClient;
    if cli.command.is_none() {
        if let Some(state) = closed_state(
            &state_client,
            &pr_context.owner,
            &pr_context.repo,
            pr_context.pr_number,
            cli.allow_closed,
        ) {
            print!(
                "{}",
                closed_pr_message(&pr_context.owner, &pr_context.repo, pr_context.pr_number, state)
            );
            return;
        }
    }

    // If --maintain-status is set, check draft mode first
    if cli.maintain_status {
        match pr_client.is_draft(&pr_context.owner, &pr_context.repo, pr_context.pr_number) {
            Ok(true) => {
                // Good, PR is in draft mode
            }
            // A merged or closed PR can't be a draft, and isn't in review
            // anyway: with --allow-closed, keep its status block up to date.
            Ok(false)
                if cli.allow_closed
                    && closed_state(&state_client, &pr_context.owner, &pr_context.repo, pr_context.pr_number, false)
                        .is_some() => {}
            Ok(false) => {
                eprintln!("Error: --maintain-status requires the PR to be in draft mode.");
                eprintln!("It's not polite to iterate with an AI on a non-draft PR!");
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!("Error: Failed to check PR draft status: {}", e);
                std::process::exit(1);
            }
        }

        // Update the status block
        if let Err(e) = update_pr_status(
            &pr_client,
            &pr_context,
            cli.status_message.as_deref(),
        ) {
            eprintln!("Warning: Failed to update PR status: {}", e);
        }
    }

    match cli.command {
        Some(Command::Reply { in_reply_to, message, in_progress }) => {
            let reply_client = RealReplyClient;
            let threads_client = RealThreadsClient;

            // Fetch the thread containing this comment
            let thread_data = match threads_client.fetch_thread_by_comment_id(&in_reply_to) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("Error: Could not fetch thread for comment {}: {}", in_reply_to, e);
                    std::process::exit(1);
                }
            };

            let thread_id = thread_data.id.clone();

            // Check for newer human comments after the one we're replying to
            let newer_comments = match thread_data.human_comments_after(&in_reply_to) {
                Some(comments) => comments,
                None => {
                    eprintln!(
                        "Error: Comment {} not found in thread {}",
                        in_reply_to, thread_id
                    );
                    std::process::exit(1);
                }
            };

            // Modify message if there are newer human comments
            let final_message = if !newer_comments.is_empty() {
                format!(
                    "{}\n\n(Looks like you had something else to say here while I was working. I'll look at that now.)",
                    message
                )
            } else {
                message.clone()
            };

            let has_newer_comments = !newer_comments.is_empty();
            let effective_in_progress = should_post_as_in_progress(in_progress, has_newer_comments);
            let formatted_message = format_claude_message(&final_message, effective_in_progress);

            println!(
                "Replying to thread {} on {}/{}#{}{}",
                thread_id,
                pr_context.owner,
                pr_context.repo,
                pr_context.pr_number,
                if effective_in_progress { " (interim ack)" } else { "" }
            );

            match reply_client.post_reply(&thread_id, &formatted_message) {
                Ok(result) => {
                    println!("✓ Reply posted (comment ID: {})", result.comment_id);
                    if effective_in_progress {
                        if has_newer_comments && !in_progress {
                            println!(
                                "  Note: newer comments arrived after the one you replied to, so this was posted as an in-progress ack, not a final reply. The thread will keep showing up as needing a response until you address the comments below and reply again."
                            );
                        } else {
                            println!(
                                "  Note: this thread will keep showing up as needing a response until you reply again without --in-progress."
                            );
                        }
                    }

                    // If there were newer comments, print them for the invoker
                    if has_newer_comments {
                        print_newer_comments(&newer_comments, &thread_id);
                    }

                    // Poke the hub (if it's tracking this PR) so its UI
                    // refreshes immediately. Best-effort, ignore failures.
                    hub::poke(&pr_context);
                }
                Err(e) => {
                    eprintln!("Error: Failed to post reply: {}", e);
                    std::process::exit(1);
                }
            }
        }

        Some(Command::RewordCommit { commit, message, request_id }) => {
            let git_client = RealGitClient;
            let commit_edits_client = RealCommitEditsClient;

            println!("Rewording commit {}...", commit);
            if let Err(e) = git_client.reword_commit(&commit, &message) {
                eprintln!("Error: Failed to reword commit: {}", e);
                std::process::exit(1);
            }
            println!("✓ Commit reworded locally.");

            if let Err(e) = commit_edits_client.delete_request(&pr_context.owner, &pr_context.repo, &request_id) {
                eprintln!(
                    "Warning: Reword applied locally, but failed to delete the request comment: {}",
                    e
                );
            } else {
                println!("✓ Request comment {} deleted.", request_id);
            }

            println!();
            println!("This rewrote local history — push with:");
            println!("  git push --force-with-lease");

            hub::poke(&pr_context);
        }

        Some(Command::Ready { preserve_claude_threads, reviewer, expected_commits }) => {
            let my_login = match gh_client.current_user() {
                Ok(login) => login,
                Err(e) => {
                    eprintln!("Error: Failed to determine authenticated GitHub user: {}", e);
                    std::process::exit(1);
                }
            };
            run_ready_command(
                &pr_client,
                &pr_context,
                &cli.include_checks,
                &cli.exclude_checks,
                preserve_claude_threads,
                &reviewer,
                expected_commits,
                &my_login,
            );
        }

        Some(Command::CleanThreads) => {
            run_clean_threads_command(&pr_context);
        }

        Some(Command::Checks) => {
            run_checks_command(
                &creds,
                &pr_context,
                &cli.include_checks,
                &cli.exclude_checks,
            );
        }

        Some(Command::ViewState { action }) => {
            let view_state_client = RealViewStateClient;
            run_view_state_command(&view_state_client, &pr_context, action);
        }

        Some(Command::Hub { .. })
        | Some(Command::Config { .. })
        | Some(Command::CcStatus)
        | Some(Command::Inbox { .. })
        | Some(Command::Statusline) => {
            // Handled above before setup; unreachable.
            unreachable!();
        }

        None => {
            let checks_client = RealChecksClient;
            let threads_client = RealThreadsClient;
            let commit_edits_client = RealCommitEditsClient;
            let git_client = RealGitClient;
            let mergeable_client = RealMergeableClient;

            // Only engage with threads the current GitHub user started —
            // someone else's (or a bot's) thread is left for a human, even
            // if the user later joined it.
            let my_login = match gh_client.current_user() {
                Ok(login) => login,
                Err(e) => {
                    eprintln!("Error: Failed to determine authenticated GitHub user: {}", e);
                    std::process::exit(1);
                }
            };

            // If --wait-until-actionable, poll until something needs attention
            if cli.wait_until_actionable {
                let loop_guard = register_loop(&pr_context, loops::LoopMode::Actionable, cli.timeout);
                let result = wait_until_actionable(
                    &checks_client,
                    &threads_client,
                    &commit_edits_client,
                    &state_client,
                    &pr_context.owner,
                    &pr_context.repo,
                    pr_context.pr_number,
                    &cli.include_checks,
                    &cli.exclude_checks,
                    cli.timeout,
                    cli.poll_interval,
                    &my_login,
                    cli.allow_closed,
                );
                drop(loop_guard);
                match result {
                    Ok(WaitResult::Actionable) => {
                        eprintln!("PR is now actionable.");
                    }
                    Ok(WaitResult::Happy) => {
                        // Should not happen with wait_until_actionable
                        eprintln!("PR is happy.");
                    }
                    Ok(WaitResult::Closed(state)) => {
                        print!(
                            "{}",
                            closed_pr_message(&pr_context.owner, &pr_context.repo, pr_context.pr_number, state)
                        );
                        return;
                    }
                    Ok(WaitResult::Timeout) => {
                        eprintln!("Timeout reached without PR becoming actionable.");
                        std::process::exit(2);
                    }
                    Err(e) => {
                        eprintln!("Error while waiting: {}", e);
                        std::process::exit(1);
                    }
                }
            }

            // If --wait-until-actionable-or-happy, poll until actionable or happy
            if cli.wait_until_actionable_or_happy {
                let loop_guard = register_loop(&pr_context, loops::LoopMode::UntilHappy, cli.timeout);
                let result = wait_until_actionable_or_happy(
                    &checks_client,
                    &threads_client,
                    &commit_edits_client,
                    &state_client,
                    &git_client,
                    &pr_context.owner,
                    &pr_context.repo,
                    pr_context.pr_number,
                    &cli.include_checks,
                    &cli.exclude_checks,
                    cli.timeout,
                    cli.poll_interval,
                    cli.min_wait_after_push,
                    &my_login,
                    cli.allow_closed,
                );
                drop(loop_guard);
                match result {
                    Ok(WaitResult::Actionable) => {
                        eprintln!("PR is now actionable.");
                    }
                    Ok(WaitResult::Happy) => {
                        eprintln!("PR is happy (CI passing, no comments).");
                        std::process::exit(0);
                    }
                    Ok(WaitResult::Closed(state)) => {
                        print!(
                            "{}",
                            closed_pr_message(&pr_context.owner, &pr_context.repo, pr_context.pr_number, state)
                        );
                        return;
                    }
                    Ok(WaitResult::Timeout) => {
                        eprintln!("Timeout reached.");
                        std::process::exit(2);
                    }
                    Err(e) => {
                        eprintln!("Error while waiting: {}", e);
                        std::process::exit(1);
                    }
                }
            }

            // Fetch checks
            let checks_summary = match get_checks_summary(
                &checks_client,
                &pr_context.owner,
                &pr_context.repo,
                pr_context.pr_number,
                &cli.include_checks,
                &cli.exclude_checks,
            ) {
                Ok(summary) => summary,
                Err(e) => {
                    eprintln!("Error: Failed to fetch checks: {}", e);
                    // Continue with empty checks
                    ChecksSummary { checks: vec![] }
                }
            };

            // Fetch review threads
            let threads = match threads_client.fetch_threads(
                &pr_context.owner,
                &pr_context.repo,
                pr_context.pr_number,
            ) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("Error: Failed to fetch review threads: {}", e);
                    vec![]
                }
            };

            // Fetch pending commit-message reword requests
            let pending_reword_requests = match commit_edits_client.fetch_pending(
                &pr_context.owner,
                &pr_context.repo,
                pr_context.pr_number,
            ) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("Error: Failed to fetch commit reword requests: {}", e);
                    vec![]
                }
            };

            // Analyze and output recommendation
            let action = analyze_pr(&checks_summary, threads, pending_reword_requests, &my_login);

            // If there are CI failures, fetch logs. fetch_ci_failure_info
            // handles the no-CircleCI-token case internally; GitHub Actions
            // logs don't need extra credentials.
            let circleci_info = fetch_ci_failure_info(&creds, &checks_summary);

            let mergeable_status = match mergeable_client.fetch_mergeable_status(
                &pr_context.owner,
                &pr_context.repo,
                pr_context.pr_number,
            ) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("Warning: Failed to fetch merge conflict status: {}", e);
                    MergeableStatus::Unknown
                }
            };

            print_recommendation(
                &pr_context,
                &checks_summary,
                &action,
                &circleci_info,
                &mergeable_status,
            );
        }
    }
}

/// Fetch CI failure info (logs + test failures) for failed checks. Handles
/// both CircleCI (via their API; requires CIRCLECI_TOKEN) and GitHub Actions
/// (via `gh api`, no extra credentials needed).
/// `pr-loop statusline`. Must stay fast and must never fail: a non-zero exit
/// blanks the status line, and so does empty output, which is what we want
/// when there's nothing to say.
///
/// Two segments, either of which may be absent: the GitHub inbox summary
/// (when `[inbox]` is enabled; read from the cache the hub keeps, never
/// fetched here), then the running loops.
///
/// Claude Code pipes session JSON on stdin; when it carries a `session_id`,
/// only that session's loops are shown. Run by hand (no stdin JSON), it
/// shows every loop on the machine.
fn run_statusline() {
    use std::io::{IsTerminal, Read};
    let mut input = String::new();
    if !std::io::stdin().is_terminal() {
        let _ = std::io::stdin().read_to_string(&mut input);
    }
    let session_id = serde_json::from_str::<serde_json::Value>(&input)
        .ok()
        .and_then(|v| v.get("session_id")?.as_str().map(str::to_string));

    let mut records = loops::list_active_now();
    if let Some(session_id) = session_id {
        let claude_pid = std::env::var("HOME").ok().and_then(|home| {
            loops::claude_pid_for_session(&PathBuf::from(home).join(".claude/sessions"), &session_id)
        });
        records = loops::filter_for_session(&records, &session_id, claude_pid);
    }

    let cfg = config::load();
    let inbox_segment = if cfg.inbox_enabled() {
        inbox::cache_path(&cfg).and_then(|path| inbox::view::statusline_segment(&path, unix_now()))
    } else {
        None
    };
    let port = cfg.hub_port();
    let link = |owner: &str, repo: &str, n: u64| hub::pr_page_url(port, owner, repo, n);
    let loops_segment = loops::format_statusline(&records, Some(&link));
    if let Some(line) = inbox::view::join_statusline(&[inbox_segment, loops_segment]) {
        println!("{}", line);
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `pr-loop inbox [--json] [refresh|path|poll-once]`.
fn run_inbox_command(action: Option<&InboxAction>, json: bool) -> anyhow::Result<()> {
    use anyhow::{bail, Context};
    let cfg = config::load();
    let cache_path = || inbox::cache_path(&cfg).context("no cache path (HOME not set?)");
    let last_error = |path: &std::path::Path| {
        std::fs::read_to_string(inbox::error_path(path)).ok().filter(|s| !s.trim().is_empty())
    };
    match action {
        None => {
            let path = cache_path()?;
            let error = last_error(&path);
            let Some(cache) = inbox::read_cache(&path) else {
                bail!(
                    "no inbox cache at {}{}.\nSet `enabled = true` under `[inbox]` in {} and restart `pr-loop hub`.",
                    path.display(),
                    error.map(|e| format!(" (last error: {})", e.trim())).unwrap_or_default(),
                    config::config_path().map(|p| p.display().to_string()).unwrap_or_else(|_| "the config file".into()),
                );
            };
            if json {
                println!("{}", inbox::view::to_json(&cache, error.as_deref()));
            } else {
                print!("{}", inbox::view::render(&cache, error.as_deref(), unix_now()));
            }
            Ok(())
        }
        Some(InboxAction::Path) => {
            println!("{}", cache_path()?.display());
            Ok(())
        }
        Some(InboxAction::Refresh) => match hub::request_inbox_refresh(cfg.hub_port(), hub::INBOX_REFRESH_CLIENT_TIMEOUT) {
            hub::InboxRefresh::Refreshed => {
                println!("Inbox refreshed.");
                Ok(())
            }
            hub::InboxRefresh::Failed => bail!(
                "the poll failed: {}",
                cache_path().ok().and_then(|p| last_error(&p)).unwrap_or_else(|| "see the hub's log".into()).trim()
            ),
            hub::InboxRefresh::TimedOut => bail!("the hub is still polling; the cache will update when it finishes"),
            hub::InboxRefresh::Disabled => bail!(
                "the hub isn't keeping an inbox. Set `enabled = true` under `[inbox]` in the config file and restart `pr-loop hub`."
            ),
            hub::InboxRefresh::Unreachable(why) => bail!("could not reach `pr-loop hub`: {}", why),
        },
        Some(InboxAction::PollOnce { cache_path, cycles }) => {
            let mut settings = inbox::poller::Settings::from_config(&cfg)?;
            settings.cache_path = cache_path.clone();
            let client = inbox::client::RealInboxClient::new()?;
            let mut state = inbox::poller::State::from_cache(inbox::read_cache(cache_path));
            let mut before = client.call_counts();
            for cycle in 0..*cycles {
                if cycle > 0 {
                    thread::sleep(Duration::from_secs(state.poll_interval()));
                }
                let started = std::time::Instant::now();
                let mode = inbox::poller::poll(&mut state, &client, &settings, unix_now(), false)?;
                let after = client.call_counts();
                eprintln!(
                    "{:?} cycle in {:.1}s: {} REST + {} GraphQL requests, {} free (304)",
                    mode,
                    started.elapsed().as_secs_f64(),
                    after.rest - before.rest,
                    after.graphql - before.graphql,
                    after.not_modified - before.not_modified
                );
                before = after;
            }
            Ok(())
        }
    }
}

/// Announce an in-progress wait in the machine-wide loop registry (see
/// `loops.rs`). Best-effort: `None` just means the wait goes untracked.
fn register_loop(pr_context: &PrContext, mode: loops::LoopMode, timeout_secs: u64) -> Option<loops::LoopGuard> {
    let dir = loops::loops_dir()?;
    let record = loops::LoopRecord {
        pid: std::process::id(),
        owner: pr_context.owner.clone(),
        repo: pr_context.repo.clone(),
        pr_number: pr_context.pr_number,
        mode,
        checkout_path: std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
        claude_pid: std::env::var("CLAUDE_PID").ok().and_then(|s| s.parse().ok()),
        claude_session_id: std::env::var("CLAUDE_CODE_SESSION_ID").ok().filter(|s| !s.is_empty()),
        started_at: loops::now_secs(),
        timeout_secs,
    };
    loops::register(&dir, &record)
}

fn fetch_ci_failure_info(creds: &Credentials, checks: &ChecksSummary) -> CircleCiFailureInfo {
    let circleci_client = creds
        .circleci_token
        .as_ref()
        .map(|t| RealCircleCiClient::new(t.clone()));
    let gh_actions_client = gh_actions::RealGhActionsClient;
    let mut combined = CircleCiFailureInfo::default();

    for check in checks.failed() {
        let Some(url) = &check.url else { continue };
        if is_circleci_url(url) {
            let Some(c) = &circleci_client else { continue };
            if let Some(job_info) = parse_circleci_url(url) {
                match get_job_failures(c, &job_info) {
                    Ok(info) => {
                        combined.step_logs.extend(info.step_logs);
                        combined.test_failures.extend(info.test_failures);
                    }
                    Err(e) => eprintln!(
                        "Warning: Failed to fetch CircleCI logs for {}: {}",
                        check.name, e
                    ),
                }
            }
        } else if gh_actions::is_gh_actions_url(url) {
            if let Some(job_info) = gh_actions::parse_gh_actions_url(url) {
                match gh_actions::get_failed_step_logs(&gh_actions_client, &job_info) {
                    Ok(logs) => combined.step_logs.extend(logs),
                    Err(e) => eprintln!(
                        "Warning: Failed to fetch GitHub Actions logs for {}: {}",
                        check.name, e
                    ),
                }
            }
        }
    }

    combined
}

fn print_recommendation(
    pr_context: &github::PrContext,
    checks: &ChecksSummary,
    action: &NextAction,
    circleci_info: &CircleCiFailureInfo,
    mergeable_status: &MergeableStatus,
) {
    println!(
        "# PR Analysis: {}/{}#{}",
        pr_context.owner, pr_context.repo, pr_context.pr_number
    );
    println!();

    if *mergeable_status == MergeableStatus::Conflicting {
        println!("⚠ **MERGE CONFLICTS**: This PR has merge conflicts that must be resolved.");
        println!();
    }

    match action {
        NextAction::RewordCommits { requests } => {
            println!("## ACTION REQUIRED: Reword commit message(s)");
            println!();
            println!(
                "A human has requested {} commit message reword{}:",
                requests.len(),
                if requests.len() == 1 { "" } else { "s" }
            );
            println!();

            for (i, req) in requests.iter().enumerate() {
                println!("### Reword {} - commit `{}`", i + 1, req.sha);
                println!("Request comment ID: `{}`", req.comment_id);
                println!();
                println!("New message:");
                for line in req.new_message.lines() {
                    println!("> {}", line);
                }
                println!();
                println!("To apply, run:");
                println!(
                    "  pr-loop reword-commit --commit {} --message \"...\" --request-id {}",
                    req.sha, req.comment_id
                );
                println!(
                    "  (pass --message exactly as shown above, headline and body included)"
                );
                println!();

                if i < requests.len() - 1 {
                    println!("---");
                    println!();
                }
            }

            println!(
                "This rewrites history, so after applying it push with `git push --force-with-lease`"
            );
            println!("instead of a plain `git push` — do not create a new commit for this.");
        }

        NextAction::RespondToComments {
            threads,
            also_has_ci_failures,
            ci_pending,
        } => {
            println!("## ACTION REQUIRED: Respond to review comments");
            println!();
            println!(
                "There {} {} unaddressed review thread{}:",
                if threads.len() == 1 { "is" } else { "are" },
                threads.len(),
                if threads.len() == 1 { "" } else { "s" }
            );
            println!();

            for (i, actionable) in threads.iter().enumerate() {
                println!("### Thread {} - {}", i + 1, actionable.location());
                println!("Thread ID: `{}`", actionable.thread.id);
                println!();

                for comment in &actionable.thread.comments {
                    println!("**@{}** (comment `{}`):", comment.author, comment.id);
                    for line in comment.body.lines() {
                        println!("> {}", line);
                    }
                    print_suggestion_note(comment);
                    println!();
                }

                if i < threads.len() - 1 {
                    println!("---");
                    println!();
                }
            }

            println!("To reply, use:");
            println!(
                "  pr-loop reply --in-reply-to <COMMENT_ID> --message \"Your response\""
            );
            println!();
            println!("The --in-reply-to should be the ID of the last comment shown above.");
            println!(
                "Your message will be prefixed with \"{}\"",
                CLAUDE_MARKER
            );

            if *also_has_ci_failures {
                println!();
                println!(
                    "⚠ Note: {} CI check(s) have also failed.",
                    checks.failed().len()
                );
            }
            if *ci_pending {
                println!();
                println!("○ Note: {} CI check(s) are still pending.", checks.pending().len());
            }
        }

        NextAction::FixCiFailures { failed_check_names } => {
            println!("## ACTION REQUIRED: Fix CI failures");
            println!();
            println!(
                "The following {} check{} failed:",
                failed_check_names.len(),
                if failed_check_names.len() == 1 { "" } else { "s" }
            );
            for name in failed_check_names {
                println!("  ✗ {}", name);
            }

            if *mergeable_status == MergeableStatus::Conflicting {
                println!();
                println!("⚠ This PR has merge conflicts. Consider rebasing to resolve conflicts");
                println!("  before investigating CI failures — some failures may be caused by the");
                println!("  conflicts, and CI will re-run after rebasing anyway.");
            }

            // Show CircleCI test failures if available (structured, most useful)
            if !circleci_info.test_failures.is_empty() {
                println!();
                println!("## CI Test Failures");
                print_test_failures(&circleci_info.test_failures);
            }

            // Show CircleCI step logs if available
            if !circleci_info.step_logs.is_empty() {
                println!();
                println!("## CI Failure Logs");
                print_step_logs(&circleci_info.step_logs);
                println!();
                println!("Analyze the errors above and push fixes to resolve them.");
            } else if circleci_info.test_failures.is_empty() {
                println!();
                println!("Use the CircleCI MCP server to investigate the failures:");
                println!("  - List recent pipelines for this project");
                println!("  - Get job details and logs for the failed workflow");
                println!();
                println!("Then push fixes to resolve the issues.");
            } else {
                println!();
                println!("Analyze the test failures above and push fixes to resolve them.");
            }
        }

        NextAction::WaitForCi { pending_check_names } => {
            println!("## WAITING: CI checks in progress");
            println!();
            println!(
                "The following {} check{} still running:",
                pending_check_names.len(),
                if pending_check_names.len() == 1 { " is" } else { "s are" }
            );
            for name in pending_check_names {
                println!("  ○ {}", name);
            }
            println!();
            println!("No action needed. Wait for CI to complete.");
        }

        NextAction::PrReady => {
            println!("## PR READY");
            println!();
            println!("✓ All CI checks passed");
            println!("✓ No unaddressed review comments");
            println!();
            println!("The PR is ready for merge or further review.");
        }
    }
}

/// Print newer comments that were posted while the LLM was working.
fn print_newer_comments(comments: &[threads::ThreadComment], thread_id: &str) {
    println!();
    println!("## NEWER COMMENTS DETECTED");
    println!();
    println!(
        "The following {} comment{} {} posted to this thread while you were working.",
        comments.len(),
        if comments.len() == 1 { "" } else { "s" },
        if comments.len() == 1 { "was" } else { "were" }
    );
    println!("Please address {} as well:", if comments.len() == 1 { "it" } else { "them" });
    println!();

    for (i, comment) in comments.iter().enumerate() {
        println!("### Comment {} (in thread {})", i + 1, thread_id);
        println!("**@{}:**", comment.author);
        for line in comment.body.lines() {
            println!("> {}", line);
        }
        print_suggestion_note(comment);
        println!();
    }
}

/// Under a human comment carrying a ```suggestion block, says how to treat it.
fn print_suggestion_note(comment: &threads::ThreadComment) {
    if !threads::is_claude_body(&comment.body) && threads::has_suggestion_block(&comment.body) {
        println!();
        println!("⚠ {}", threads::SUGGESTION_NOTE);
    }
}

/// Print structured test failures, grouped by job name.
fn print_test_failures(failures: &[circleci::TestFailure]) {
    println!();
    println!(
        "{} test failure{}:",
        failures.len(),
        if failures.len() == 1 { "" } else { "s" }
    );

    // Group by job name, preserving order of first appearance
    let mut job_order: Vec<&str> = Vec::new();
    let mut by_job: std::collections::HashMap<&str, Vec<&circleci::TestFailure>> =
        std::collections::HashMap::new();
    for failure in failures {
        let entry = by_job.entry(failure.job_name.as_str()).or_default();
        if entry.is_empty() {
            job_order.push(&failure.job_name);
        }
        entry.push(failure);
    }

    for job_name in &job_order {
        println!();
        println!("### Job: {}", job_name);
        for failure in &by_job[job_name] {
            println!();
            println!("- **{}** / {}", failure.classname, failure.test_name);
            if !failure.message.is_empty() {
                println!("  ```");
                // Truncate long messages (stack traces can be very long)
                let msg = truncate_log(&failure.message, 500);
                for line in msg.lines() {
                    println!("  {}", line);
                }
                println!("  ```");
            }
        }
    }
}

/// Print step log details.
fn print_step_logs(logs: &[FailedStepLog]) {
    for log in logs {
        println!();
        println!("### Job: {} / Step: {}", log.job_name, log.step_name);
        if !log.error.is_empty() {
            println!();
            println!("**Stderr:**");
            println!("```");
            let error_truncated = truncate_log(&log.error, 2000);
            println!("{}", error_truncated);
            println!("```");
        }
        if !log.output.is_empty() {
            println!();
            println!("**Stdout (last lines):**");
            println!("```");
            // Gradle/Java failures often end with ~15 lines of "Try: Run
            // with --stacktrace / BUILD FAILED / Publishing Build Scan"
            // boilerplate, so keep a decently sized tail so the actual
            // error is visible above it.
            let output_truncated = truncate_log_tail(&log.output, 4000);
            println!("{}", output_truncated);
            println!("```");
        }
    }
}

/// Truncate a log string to a maximum length, from the beginning.
fn truncate_log(s: &str, max_len: usize) -> String {
    if s.len() <= max_len {
        s.to_string()
    } else {
        format!("{}...\n[truncated, {} more bytes]", &s[..max_len], s.len() - max_len)
    }
}

/// Truncate a log string to show only the tail (last lines).
fn truncate_log_tail(s: &str, max_len: usize) -> String {
    if s.len() <= max_len {
        s.to_string()
    } else {
        let start = s.len() - max_len;
        // Find the next newline to start on a line boundary
        let start = s[start..].find('\n').map(|i| start + i + 1).unwrap_or(start);
        format!("[... {} bytes truncated]\n{}", start, &s[start..])
    }
}

/// Update the PR description with a status block.
fn update_pr_status(
    pr_client: &dyn PrClient,
    pr_context: &PrContext,
    status_message: Option<&str>,
) -> anyhow::Result<()> {
    let current_body = pr_client.get_body(&pr_context.owner, &pr_context.repo, pr_context.pr_number)?;
    let new_body = update_body_with_status(&current_body, status_message);
    pr_client.set_body(&pr_context.owner, &pr_context.repo, pr_context.pr_number, &new_body)?;
    eprintln!("✓ Updated PR status block");
    Ok(())
}

/// Delete a batch of comments in parallel with bounded concurrency.
/// Returns (success_count, failure_count).
fn delete_comments_parallel(comment_ids: &[&str], max_concurrent: usize) -> (usize, usize) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let success_count = Arc::new(AtomicUsize::new(0));
    let failure_count = Arc::new(AtomicUsize::new(0));

    // Process in chunks of max_concurrent
    for chunk in comment_ids.chunks(max_concurrent) {
        let handles: Vec<_> = chunk
            .iter()
            .map(|&id| {
                let id = id.to_string();
                let success = Arc::clone(&success_count);
                let failure = Arc::clone(&failure_count);
                std::thread::spawn(move || {
                    let client = RealReplyClient;
                    match client.delete_comment(&id) {
                        Ok(()) => {
                            success.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => {
                            eprintln!("Warning: Failed to delete comment {}: {}", id, e);
                            failure.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                })
            })
            .collect();

        for handle in handles {
            handle.join().expect("thread panicked during comment deletion");
        }
    }

    (
        success_count.load(Ordering::Relaxed),
        failure_count.load(Ordering::Relaxed),
    )
}

/// Strip the paperclip marker from comments in paperclip threads.
/// These threads are preserved for human review; the marker is removed so the
/// human reviewer sees the comments without the marker noise.
fn strip_paperclips(threads: &[ReviewThread]) {
    let paperclip_threads: Vec<_> = threads.iter().filter(|t| t.has_paperclip()).collect();

    if paperclip_threads.is_empty() {
        return;
    }

    let client = RealReplyClient;
    let mut updated = 0;
    let mut failed = 0;

    for thread in &paperclip_threads {
        for comment in &thread.comments {
            if comment.body.contains(PAPERCLIP_SHORTCODE)
                || comment.body.contains(PAPERCLIP_EMOJI)
            {
                let new_body = comment
                    .body
                    .replace(PAPERCLIP_SHORTCODE, "")
                    .replace(PAPERCLIP_EMOJI, "");
                match client.update_comment(&comment.id, &new_body) {
                    Ok(()) => updated += 1,
                    Err(e) => {
                        eprintln!(
                            "Warning: Failed to strip paperclip from comment {}: {}",
                            comment.id, e
                        );
                        failed += 1;
                    }
                }
            }
        }
    }

    if updated > 0 {
        println!(
            "✓ Stripped paperclip marker from {} comment(s) in {} thread(s)",
            updated,
            paperclip_threads.len()
        );
    }
    if failed > 0 {
        eprintln!("  ({} update(s) failed)", failed);
    }
}

/// Run the `clean-threads` subcommand: delete resolved pure-Claude threads.
fn run_clean_threads_command(pr_context: &PrContext) {
    let threads_client = RealThreadsClient;

    println!("Deleting resolved pure-Claude threads...");
    match threads_client.fetch_threads(&pr_context.owner, &pr_context.repo, pr_context.pr_number) {
        Ok(threads) => {
            // Delete pure-Claude threads first, before stripping paperclips.
            // This ordering matters: if we stripped paperclips first and then
            // deletion failed midway, a retry would no longer detect the
            // paperclip threads and might incorrectly delete them.
            let pure_claude_threads = cleanable_threads(&threads);

            if pure_claude_threads.is_empty() {
                println!("  (no resolved pure-Claude threads found)");
            } else {
                let comment_ids: Vec<&str> = pure_claude_threads
                    .iter()
                    .flat_map(|t| t.comment_ids())
                    .collect();

                let (deleted, failed) = delete_comments_parallel(&comment_ids, 10);
                println!(
                    "✓ Deleted {} comment(s) from {} pure-Claude thread(s)",
                    deleted,
                    pure_claude_threads.len()
                );
                if failed > 0 {
                    eprintln!("  ({} deletion(s) failed)", failed);
                }
            }

            // Strip paperclip markers (these threads are preserved for human review)
            strip_paperclips(&threads);
        }
        Err(e) => {
            eprintln!("Error: Failed to fetch threads: {}", e);
            std::process::exit(1);
        }
    }
}

/// Run the `checks` subcommand: show CI check status and failure logs.
fn run_checks_command(
    creds: &Credentials,
    pr_context: &PrContext,
    include_checks: &[String],
    exclude_checks: &[String],
) {
    let checks_client = RealChecksClient;
    let mergeable_client = RealMergeableClient;

    let checks_summary = match get_checks_summary(
        &checks_client,
        &pr_context.owner,
        &pr_context.repo,
        pr_context.pr_number,
        include_checks,
        exclude_checks,
    ) {
        Ok(summary) => summary,
        Err(e) => {
            eprintln!("Error: Failed to fetch checks: {}", e);
            std::process::exit(1);
        }
    };

    let mergeable_status = match mergeable_client.fetch_mergeable_status(
        &pr_context.owner,
        &pr_context.repo,
        pr_context.pr_number,
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Warning: Failed to fetch merge conflict status: {}", e);
            MergeableStatus::Unknown
        }
    };

    println!(
        "# CI Checks: {}/{}#{}",
        pr_context.owner, pr_context.repo, pr_context.pr_number
    );
    println!();

    if mergeable_status == MergeableStatus::Conflicting {
        println!("⚠ **MERGE CONFLICTS**: This PR has merge conflicts that must be resolved.");
        println!();
    }

    if checks_summary.checks.is_empty() {
        println!("No checks found.");
        return;
    }

    // Group checks by status for display
    let passed: Vec<_> = checks_summary
        .checks
        .iter()
        .filter(|c| c.status == CheckStatus::Pass)
        .collect();
    let failed = checks_summary.failed();
    let pending = checks_summary.pending();
    let skipped: Vec<_> = checks_summary
        .checks
        .iter()
        .filter(|c| c.status == CheckStatus::Skipping)
        .collect();
    let cancelled: Vec<_> = checks_summary
        .checks
        .iter()
        .filter(|c| c.status == CheckStatus::Cancelled)
        .collect();

    if !failed.is_empty() {
        println!(
            "## Failed ({})",
            failed.len()
        );
        for check in &failed {
            println!("  ✗ {}", check.name);
        }
        println!();
        if mergeable_status == MergeableStatus::Conflicting {
            println!("⚠ This PR has merge conflicts. Consider rebasing to resolve conflicts");
            println!("  before investigating CI failures — some failures may be caused by the");
            println!("  conflicts, and CI will re-run after rebasing anyway.");
            println!();
        }
    }

    if !pending.is_empty() {
        println!(
            "## Pending ({})",
            pending.len()
        );
        for check in &pending {
            println!("  ○ {}", check.name);
        }
        println!();
    }

    if !passed.is_empty() {
        println!(
            "## Passed ({})",
            passed.len()
        );
        for check in &passed {
            println!("  ✓ {}", check.name);
        }
        println!();
    }

    if !skipped.is_empty() {
        println!(
            "## Skipped ({})",
            skipped.len()
        );
        for check in &skipped {
            println!("  ⊘ {}", check.name);
        }
        println!();
    }

    if !cancelled.is_empty() {
        println!(
            "## Cancelled ({})",
            cancelled.len()
        );
        for check in &cancelled {
            println!("  ⊘ {}", check.name);
        }
        println!();
    }

    // Fetch and display CI failure info (CircleCI + GH Actions)
    if !failed.is_empty() {
        let circleci_info = fetch_ci_failure_info(creds, &checks_summary);
        if !circleci_info.test_failures.is_empty() {
            println!("## CI Test Failures");
            print_test_failures(&circleci_info.test_failures);
        }
        if !circleci_info.step_logs.is_empty() {
            println!("## CI Failure Logs");
            print_step_logs(&circleci_info.step_logs);
        }
    }
}

/// Run the `ready` subcommand.
fn run_ready_command(
    pr_client: &dyn PrClient,
    pr_context: &PrContext,
    include_checks: &[String],
    exclude_checks: &[String],
    preserve_claude_threads: bool,
    reviewers: &[String],
    expected_commits: Option<u64>,
    my_login: &str,
) {
    let checks_client = RealChecksClient;
    let threads_client = RealThreadsClient;
    let commit_edits_client = RealCommitEditsClient;

    // Step 1: Check that PR is in draft mode
    println!("Checking PR draft status...");
    match pr_client.is_draft(&pr_context.owner, &pr_context.repo, pr_context.pr_number) {
        Ok(true) => {
            println!("✓ PR is in draft mode");
        }
        Ok(false) => {
            eprintln!("Error: PR is not in draft mode. The 'ready' command is for marking draft PRs as ready.");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("Error: Failed to check PR draft status: {}", e);
            std::process::exit(1);
        }
    }

    // Step 2: Check commit count
    let required = expected_commits.unwrap_or(1) as usize;
    println!("Checking PR commit count...");
    match pr_client.get_commit_count(&pr_context.owner, &pr_context.repo, pr_context.pr_number) {
        Ok(count) if count == required => {
            if required == 1 {
                println!("✓ PR has a single commit");
            } else {
                println!("✓ PR has {} commits (expected {})", count, required);
            }
        }
        Ok(count) => {
            if required == 1 {
                eprintln!("Error: PR has {} commits. Please squash to a single commit before marking ready.", count);
                eprintln!();
                eprintln!("First, fetch the latest from origin:");
                eprintln!("  git fetch origin");
                eprintln!();
                eprintln!("To squash commits interactively:");
                eprintln!("  git rebase -i origin/main");
                eprintln!();
                eprintln!("Or to squash all commits on this branch:");
                eprintln!("  git reset --soft $(git merge-base HEAD origin/main) && git commit");
                eprintln!();
                eprintln!("When writing the squashed commit message:");
                eprintln!("  - Describe the full change as a single cohesive commit");
                eprintln!("  - Summarize what the PR accomplishes, not the individual commits");
                eprintln!("  - After squashing, update the PR description to match (keep any status blocks");
                eprintln!("    and follow any PR template in the repo)");
                eprintln!();
                eprintln!("After squashing and force-pushing, wait for CI to pass by running:");
                eprintln!("  pr-loop --wait-until-actionable-or-happy --maintain-status");
                eprintln!();
                eprintln!("NOTE: You MUST use --wait-until-actionable-or-happy (not --wait-until-actionable)");
                eprintln!("so that the command exits successfully when CI passes. Then run `pr-loop ready` again.");
                eprintln!();
                eprintln!("If this repo accepts multi-commit PRs, pass --expected-commits N to specify the expected count.");
            } else {
                eprintln!(
                    "Error: PR has {} commit(s) but expected {}. Please ensure the PR has exactly {} commits.",
                    count, required, required
                );
            }
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("Error: Failed to check PR commit count: {}", e);
            std::process::exit(1);
        }
    }

    // Step 3: Validate PR is "happy" (no unresolved threads, CI passing)
    println!("Validating PR state...");
    let snapshot = match capture_snapshot(
        &checks_client,
        &threads_client,
        &commit_edits_client,
        &pr_context.owner,
        &pr_context.repo,
        pr_context.pr_number,
        include_checks,
        exclude_checks,
        my_login,
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Error: Failed to check PR state: {}", e);
            std::process::exit(1);
        }
    };

    // Check for unresolved threads I started (not just non-actionable ones —
    // even a thread whose last reply is mine still needs the human to resolve
    // it). Threads other people started aren't mine to gate on.
    if !snapshot.unresolved_thread_ids.is_empty() {
        eprintln!(
            "Error: PR has {} unresolved review thread(s) you started. Those must be resolved before marking ready.",
            snapshot.unresolved_thread_ids.len()
        );
        std::process::exit(1);
    }

    if !snapshot.pending_reword_ids.is_empty() {
        eprintln!(
            "Error: PR has {} pending commit-message reword request(s). Handle those with `pr-loop reword-commit` before marking ready.",
            snapshot.pending_reword_ids.len()
        );
        std::process::exit(1);
    }

    if !snapshot.failed_check_names.is_empty() {
        eprintln!(
            "Error: PR has {} failing CI check(s): {}",
            snapshot.failed_check_names.len(),
            snapshot.failed_check_names.iter().cloned().collect::<Vec<_>>().join(", ")
        );
        std::process::exit(1);
    }

    if !snapshot.pending_check_names.is_empty() {
        eprintln!(
            "Error: PR has {} pending CI check(s): {}",
            snapshot.pending_check_names.len(),
            snapshot.pending_check_names.iter().cloned().collect::<Vec<_>>().join(", ")
        );
        eprintln!("Wait for CI to complete before marking ready.");
        std::process::exit(1);
    }

    println!("✓ All threads resolved");
    println!("✓ All CI checks passed");

    // Step 4: Clean up threads (delete pure-Claude threads, then strip paperclips)
    // Deletion before stripping: if we stripped first and deletion failed midway,
    // a retry would no longer detect paperclip threads and might delete them.
    match threads_client.fetch_threads(&pr_context.owner, &pr_context.repo, pr_context.pr_number) {
        Ok(threads) => {
            if !preserve_claude_threads {
                println!("Deleting pure-Claude threads...");
                let pure_claude_threads: Vec<_> = threads
                    .iter()
                    .filter(|t| !t.has_paperclip() && t.is_resolved && t.is_pure_claude())
                    .collect();

                if pure_claude_threads.is_empty() {
                    println!("  (no pure-Claude threads found)");
                } else {
                    let comment_ids: Vec<&str> = pure_claude_threads
                        .iter()
                        .flat_map(|t| t.comment_ids())
                        .collect();

                    let (deleted, _) = delete_comments_parallel(&comment_ids, 10);
                    println!("✓ Deleted {} comment(s) from pure-Claude threads", deleted);
                }
            }

            // Strip paperclip markers (these threads are preserved for human review)
            strip_paperclips(&threads);
        }
        Err(e) => {
            eprintln!("Warning: Failed to fetch threads for cleanup: {}", e);
        }
    }

    // Step 5: Remove status block from PR description
    println!("Removing status block from PR description...");
    match pr_client.get_body(&pr_context.owner, &pr_context.repo, pr_context.pr_number) {
        Ok(body) => {
            if has_status_block(&body) {
                let new_body = remove_status_block(&body);
                if let Err(e) = pr_client.set_body(
                    &pr_context.owner,
                    &pr_context.repo,
                    pr_context.pr_number,
                    &new_body,
                ) {
                    eprintln!("Warning: Failed to remove status block: {}", e);
                } else {
                    println!("✓ Status block removed");
                }
            } else {
                println!("  (no status block present)");
            }
        }
        Err(e) => {
            eprintln!("Warning: Failed to get PR body: {}", e);
        }
    }

    // Step 6: Mark PR as ready (non-draft)
    println!("Marking PR as ready for review...");
    match pr_client.mark_ready(&pr_context.owner, &pr_context.repo, pr_context.pr_number) {
        Ok(()) => {
            println!("✓ PR marked as ready for review");
        }
        Err(e) => {
            eprintln!("Error: Failed to mark PR as ready: {}", e);
            std::process::exit(1);
        }
    }

    // Step 7 (optional): Request review from specified reviewers
    for username in reviewers {
        println!("Requesting review from @{}...", username);
        match pr_client.add_reviewer(&pr_context.owner, &pr_context.repo, pr_context.pr_number, username) {
            Ok(()) => {
                println!("✓ Review requested from @{}", username);
            }
            Err(e) => {
                eprintln!("Error: Failed to request review from @{}: {}", username, e);
                std::process::exit(1);
            }
        }
    }

    println!();
    println!("🎉 PR is now ready for human review!");
}

/// Run the `view-state` subcommand group.
fn run_view_state_command(
    client: &dyn ViewStateClient,
    pr_context: &PrContext,
    action: ViewStateAction,
) {
    match action {
        ViewStateAction::Export { file } => run_view_state_export(client, pr_context, &file),
        ViewStateAction::Set { file } => run_view_state_set(client, pr_context, &file),
        ViewStateAction::MarkAllViewed { extension } => {
            run_view_state_mark_all_viewed(client, pr_context, &extension)
        }
        ViewStateAction::MarkAllUnviewed { extension } => {
            run_view_state_mark_all_unviewed(client, pr_context, &extension)
        }
    }
}

/// `view-state export --file <path>`: dump every file's viewed state to JSON.
fn run_view_state_export(client: &dyn ViewStateClient, pr_context: &PrContext, file: &std::path::Path) {
    println!(
        "Fetching file viewed state for {}/{}#{}...",
        pr_context.owner, pr_context.repo, pr_context.pr_number
    );

    let (_pr_id, files) = match client.fetch_pr_files(&pr_context.owner, &pr_context.repo, pr_context.pr_number) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Error: Failed to fetch PR files: {}", e);
            std::process::exit(1);
        }
    };

    let export = ViewStateFile {
        owner: pr_context.owner.clone(),
        repo: pr_context.repo.clone(),
        pr: pr_context.pr_number,
        files,
    };

    let json = match serde_json::to_string_pretty(&export) {
        Ok(j) => j,
        Err(e) => {
            eprintln!("Error: Failed to serialize view state: {}", e);
            std::process::exit(1);
        }
    };

    if let Err(e) = std::fs::write(file, json) {
        eprintln!("Error: Failed to write {}: {}", file.display(), e);
        std::process::exit(1);
    }

    println!(
        "✓ Exported viewed state for {} file(s) to {}",
        export.files.len(),
        file.display()
    );
}

/// `view-state set --file <path>`: read a file written by `export` and apply it.
fn run_view_state_set(client: &dyn ViewStateClient, pr_context: &PrContext, file: &std::path::Path) {
    let contents = match std::fs::read_to_string(file) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error: Failed to read {}: {}", file.display(), e);
            std::process::exit(1);
        }
    };

    let saved: ViewStateFile = match serde_json::from_str(&contents) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("Error: Failed to parse {}: {}", file.display(), e);
            std::process::exit(1);
        }
    };

    if saved.owner != pr_context.owner || saved.repo != pr_context.repo || saved.pr != pr_context.pr_number {
        eprintln!(
            "Error: {} was exported from {}/{}#{}, but the current PR is {}/{}#{}.",
            file.display(),
            saved.owner,
            saved.repo,
            saved.pr,
            pr_context.owner,
            pr_context.repo,
            pr_context.pr_number
        );
        eprintln!("Refusing to apply state from a different PR. Pass --repo/--pr to target it explicitly.");
        std::process::exit(1);
    }

    println!(
        "Fetching current file list for {}/{}#{}...",
        pr_context.owner, pr_context.repo, pr_context.pr_number
    );

    let (pr_id, current_files) = match client.fetch_pr_files(&pr_context.owner, &pr_context.repo, pr_context.pr_number) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Error: Failed to fetch PR files: {}", e);
            std::process::exit(1);
        }
    };
    let current_paths: std::collections::HashSet<String> =
        current_files.into_iter().map(|f| f.path).collect();

    let plan = plan_set(&saved.files, &current_paths);

    if !plan.missing_paths.is_empty() {
        println!(
            "Note: {} path(s) from {} no longer exist in this PR (skipped):",
            plan.missing_paths.len(),
            file.display()
        );
        for p in &plan.missing_paths {
            println!("  - {}", p);
        }
    }

    if let Err(e) = client.mark_viewed(&pr_id, &plan.to_mark_viewed) {
        eprintln!("Error: Failed to mark files as viewed: {}", e);
        std::process::exit(1);
    }
    if let Err(e) = client.mark_unviewed(&pr_id, &plan.to_mark_unviewed) {
        eprintln!("Error: Failed to mark files as unviewed: {}", e);
        std::process::exit(1);
    }

    println!(
        "✓ Applied viewed state: {} marked viewed, {} marked unviewed",
        plan.to_mark_viewed.len(),
        plan.to_mark_unviewed.len()
    );
}

/// `view-state mark-all-viewed`: mark every file in the PR (optionally
/// restricted to `extensions`) as viewed.
fn run_view_state_mark_all_viewed(client: &dyn ViewStateClient, pr_context: &PrContext, extensions: &[String]) {
    println!(
        "Fetching file list for {}/{}#{}...",
        pr_context.owner, pr_context.repo, pr_context.pr_number
    );

    let (pr_id, files) = match client.fetch_pr_files(&pr_context.owner, &pr_context.repo, pr_context.pr_number) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Error: Failed to fetch PR files: {}", e);
            std::process::exit(1);
        }
    };

    let scoped = filter_by_extensions(&files, extensions);
    if let Some(suffix) = extension_filter_suffix(extensions) {
        if scoped.is_empty() {
            println!("No files match {} out of {} total", suffix, files.len());
            return;
        }
        println!("{} of {} file(s) match {}", scoped.len(), files.len(), suffix);
    }

    let paths = paths_needing_mark_viewed(&scoped);
    if paths.is_empty() {
        println!("✓ All {} file(s) already marked viewed", scoped.len());
        return;
    }

    println!("Marking {} of {} file(s) as viewed...", paths.len(), scoped.len());
    match client.mark_viewed(&pr_id, &paths) {
        Ok(()) => println!("✓ Marked {} file(s) as viewed", paths.len()),
        Err(e) => {
            eprintln!("Error: Failed to mark files as viewed: {}", e);
            std::process::exit(1);
        }
    }
}

/// `view-state mark-all-unviewed`: mark every file in the PR (optionally
/// restricted to `extensions`) as unviewed.
fn run_view_state_mark_all_unviewed(client: &dyn ViewStateClient, pr_context: &PrContext, extensions: &[String]) {
    println!(
        "Fetching file list for {}/{}#{}...",
        pr_context.owner, pr_context.repo, pr_context.pr_number
    );

    let (pr_id, files) = match client.fetch_pr_files(&pr_context.owner, &pr_context.repo, pr_context.pr_number) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Error: Failed to fetch PR files: {}", e);
            std::process::exit(1);
        }
    };

    let scoped = filter_by_extensions(&files, extensions);
    if let Some(suffix) = extension_filter_suffix(extensions) {
        if scoped.is_empty() {
            println!("No files match {} out of {} total", suffix, files.len());
            return;
        }
        println!("{} of {} file(s) match {}", scoped.len(), files.len(), suffix);
    }

    let paths = paths_needing_mark_unviewed(&scoped);
    if paths.is_empty() {
        println!("✓ All {} file(s) already marked unviewed", scoped.len());
        return;
    }

    println!("Marking {} of {} file(s) as unviewed...", paths.len(), scoped.len());
    match client.mark_unviewed(&pr_id, &paths) {
        Ok(()) => println!("✓ Marked {} file(s) as unviewed", paths.len()),
        Err(e) => {
            eprintln!("Error: Failed to mark files as unviewed: {}", e);
            std::process::exit(1);
        }
    }
}

/// Human-readable description of an `--extension` filter for status messages,
/// or `None` when no filter was given.
fn extension_filter_suffix(extensions: &[String]) -> Option<String> {
    if extensions.is_empty() {
        return None;
    }
    Some(format!("extension(s): {}", extensions.join(", ")))
}
