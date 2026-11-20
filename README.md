# pr-loop

A CLI tool to help Claude Code manage PR workflows. It monitors PRs for review comments and CI failures, enabling LLM-assisted iteration on pull requests.

## Features

- **PR Status Analysis**: Shows current state of CI checks and review threads
- **Wait Modes**: Block until the PR needs attention or becomes "happy" (CI passing, no unaddressed comments)
- **Review Thread Management**: Reply to review comments with Claude-marked messages
- **CI Failure Investigation**: Fetches CircleCI logs for failed checks
- **Status Tracking**: Maintains a status block in the PR description showing iteration progress
- **GitHub Inbox** (optional): Keeps a filtered view of your GitHub notifications for the status line and a Claude Code side pane

## Installation

```bash
cargo install --path .
```

Requires the `gh` CLI to be installed and authenticated.

## Usage

### Check PR Status

```bash
# In a repo with a PR for the current branch
pr-loop

# Or specify explicitly
pr-loop --repo owner/repo --pr 123
```

### Wait for PR to Need Attention

```bash
# Wait until there are review comments or CI failures
pr-loop --wait-until-actionable --maintain-status

# Wait until PR is "happy" (CI passing, no comments) or needs attention
pr-loop --wait-until-actionable-or-happy --maintain-status
```

### Show Running Loops in the Claude Code Status Line

While a `--wait-until-*` run is in progress, it records itself in
`~/.local/state/pr-loop/loops/` (or `$XDG_STATE_HOME/pr-loop/loops/`).
`pr-loop statusline` prints a summary such as
`pr-looping on 1 PR: #1234 (until happy)`. It only lists loops started by the
Claude Code session whose status line it's rendering. That session is identified
by the `session_id` Claude Code passes on stdin. Run by hand, it lists every loop
on the machine. Each PR number links to that PR's hub page. When no matching loops
are running it prints nothing. The `(until happy)` marker appears only for
`--wait-until-actionable-or-happy`. Add this to `~/.claude/settings.json`:

```json
"statusLine": { "type": "command", "command": "pr-loop statusline", "refreshInterval": 5 }
```

Keep `refreshInterval` in the config. Without it, the status line doesn't refresh
while the agent is blocked inside a wait. The hub's PR page shows a "looping"
pill in the header whenever any session has a loop running on that PR.

### GitHub Inbox

GitHub's notifications page fills up with threads where nothing needs you: a
team review request you already handled, a bot's comment, someone merging
`main` into their branch. With `[inbox]` enabled, `pr-loop hub` watches your
notifications and keeps a short list of the threads where a person has done
something since you last looked, plus the PRs that request your review
personally. It only reads from GitHub. It never marks anything read or done.

Enable it in `~/.config/pr-loop/config.toml`, then restart the hub:

```toml
[inbox]
enabled = true

# Optional. Logins of bots that run as ordinary user accounts. GitHub Apps
# are recognized without being listed.
ignore_bot_logins = ["some-machine-user"]

# Optional. A case-insensitive regex. Comments that match it count as bot
# activity even when a person posts them, such as commands addressed to a bot.
bot_comment_pattern = '^\s*/deploy\b'

# Optional. How many days back "PRs and issues you took part in" goes.
participation_days = 30

# Optional. Where the cache file goes.
# cache_path = "~/.cache/claude-statusline/gh-inbox.json"
```

**What's in the inbox.** A notification thread qualifies if it isn't marked
Done and either

- its reason is `author`, `comment`, `mention` or `state_change` (the web
  filter `reason:author reason:comment reason:mention reason:state-change`), or
- it's on a PR or issue you reviewed or commented on in the last
  `participation_days` days, whatever its reason.

A qualifying thread gets onto the list when another person does something
that counts as news after you last read the thread, and after the last thing
you did on it yourself. These don't count as news:

- anything a bot did (see the config above)
- merge commits, commits whose message says they merge `main` or `master`, and
  empty commits
- on threads that qualify only because you took part: an approval with no
  comment, and the PR being merged or closed

Once a thread is on the list it stays until you deal with it. Opening it on
GitHub doesn't remove it. Marking it Done does, within about a minute, and so
does acting on it yourself: commenting, reviewing, pushing, merging or
closing. After that it comes back only when a person does something new.

**Where it shows up.**

- `pr-loop inbox` prints the list, and `pr-loop inbox --json` prints it as
  JSON for other programs (`pr-loop inbox --help` gives the shape).
  `pr-loop inbox refresh` asks the hub to check GitHub right now and waits
  for it.
- `pr-loop statusline` gains a segment like `/gh-inbox 5 · 3 rev`: threads
  shown and personal review requests. A
  dim `gh ⚠` follows when the last check failed or the list is more than ten
  minutes old.
- The `gh-inbox` Claude Code plugin in this repo shows the list in a side
  pane, which it gets by running `pr-loop inbox --json` every few seconds.
  Arrow keys and Enter open a thread in your browser, and `r` refreshes.
  Install it at the prompt of a terminal session:

  ```
  /plugin install gh-inbox --marketplace glasser/pr-loop
  ```

  or from a shell: `claude plugin install gh-inbox --marketplace glasser/pr-loop`.
  The plugin needs `pr-loop` on your `PATH`.

**How it works.** The hub polls from a background thread using the token from
`gh auth token`, which it holds in memory only. Most polls are a single
conditional request that GitHub answers `304 Not Modified` at no cost to your
rate limit, followed by one request per listed thread to see whether you've
marked it Done. Every 15 minutes it pages through the whole
notifications list. The result goes to a JSON file readable only by you
(`~/.cache/claude-statusline/gh-inbox.json` by default), since it holds titles
and comment snippets from private repos. The hub never serves the list over
HTTP. Its one inbox endpoint, `POST /api/inbox/refresh`, accepts requests only
from the same machine and answers with a status and nothing else. If a poll
fails, the previous list stays and the reason goes to `gh-inbox-error` beside
the cache.

Links open the PR with GitHub's notification bar (the one with the Done
button) by adding a `notification_referrer_id` parameter. That parameter is
unofficial: its format was worked out from GitHub's own links, and it may stop
working. If it does, the links still open the right page.

### Reply to Review Comments

```bash
pr-loop reply --in-reply-to COMMENT_ID --message "Fixed the issue"
```

The message will be prefixed with a Claude marker. If there are newer comments posted while you were working, they'll be shown for you to address.

### Mark PR as Ready

```bash
pr-loop ready
```

Validates CI is passing and no unresolved threads, removes the status block, and marks the PR as non-draft.

## CI Check Filtering

Filter which CI checks to monitor:

```bash
# Only include specific checks
pr-loop --include-checks "build,test/*"

# Exclude checks
pr-loop --exclude-checks "codecov/*,lint"
```

Or via environment variables:

```bash
export PR_LOOP_INCLUDE_CHECKS="ci/*,build"
export PR_LOOP_EXCLUDE_CHECKS="lint"
```

## Claude Code Skills

This repo includes Claude Code skills in `.claude/skills/` that automate PR iteration:

- **`/pr-loop`** (Attended Mode): Runs a loop responding to review comments and CI failures until you tell it to stop. Use when you want to stay engaged and provide guidance.

- **`/pr-loop-unattended`** (Unattended Mode): Runs autonomously until the PR is "happy" (CI passing, no unaddressed comments). Use when you're stepping away and want Claude to handle things.

Both skills require the PR to be in draft mode when using `--maintain-status`.

## GraphQL Schema Validation

The project validates all GraphQL queries against GitHub's schema at test time. Query files are in `graphql/operation/` and the schema is in `graphql/schema/`. The source code uses `include_str!` to load queries from these files, ensuring the validated queries are the same ones used at runtime.

## Web UI Browser Tests

The web UI (`src/web/`) has a browser-driven test suite in `src/web/browser_tests.rs` that drives a real headless Chrome via the `headless_chrome` crate — some bugs (like keyboard-event handling) only show up in an actual browser, not in Rust unit tests. They run as part of the regular `cargo test`, no separate command needed; the first run downloads and caches a pinned Chromium build (via the `fetch` Cargo feature), so no system Chrome install is required, and each run after that takes ~20-30s longer than a Chrome-free test run since it launches a real browser several times.

The web UI's own JS/CSS dependencies (Preact, htm, markdown-it, highlight.js, etc.) are vendored into `src/web/vendor/` rather than loaded from a CDN — see `scripts/update-web-vendor.sh` (or `mise run web:update-vendor`) to refresh pinned versions.

## License

MIT
