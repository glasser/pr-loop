# pr-loop

A CLI tool to help Claude Code manage PR workflows. It monitors PRs for review comments and CI failures, enabling LLM-assisted iteration on pull requests.

## Features

- **PR Status Analysis**: Shows current state of CI checks and review threads
- **Wait Modes**: Block until the PR needs attention or becomes "happy" (CI passing, no unaddressed comments)
- **Review Thread Management**: Reply to review comments with Claude-marked messages
- **CI Failure Investigation**: Fetches CircleCI logs for failed checks
- **Status Tracking**: Maintains a status block in the PR description showing iteration progress
- **GitHub Inbox** (optional): Keeps a filtered view of your GitHub notifications for a page in the hub, the status line and a Claude Code side pane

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

- The hub's inbox page, <http://127.0.0.1:10099/inbox>, lists each thread
  (title, who last did what, repo and number, why it's there, how long ago)
  and then the review requests. Each one opens on GitHub in a new tab, and
  "open all" opens every thread at once; if your browser stops all but the
  first, allow pop-ups for the page. The page follows the list as it changes,
  and "refresh" has the hub check GitHub right now. Every hub page has a
  strip across the top linking the PR list and the inbox, with counts like
  `Inbox 5 · 3 rev`. The inbox page and those counts are only shown to a
  browser on the hub's own machine (see below).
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
  Like the hub's inbox page, it groups the list by org, then repo, then who
  opened the PR or issue; a level with only one group joins its parent's
  heading. Arrow keys and Enter open a thread in your browser, `o` opens
  them all, and `r` refreshes. Its tests run with `claude plugin test plugins/gh-inbox`.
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
and comment snippets from private repos. If a poll fails, the previous list
stays and the reason goes to `gh-inbox-error` beside the cache.

**Only this machine sees it.** The hub serves the inbox (the `/inbox` page,
`GET /api/inbox`, which returns the same JSON as `pr-loop inbox --json`, and
`POST /api/inbox/refresh`) only to requests from the machine it runs on
(`127.0.0.1` or `::1`). That holds even if you've added other addresses to
`[hub] bind`, such as a Tailscale IP so you can reach PR pages from your
phone. PR pages are served on every address the hub listens on. The inbox
isn't, because it holds your private GitHub notifications across every repo
you can see, not one PR you chose to work on. A request from anywhere else
gets a `403` with that explanation instead of the list, and the strip at the
top of the page shows such a browser a plain "Inbox" link with no counts.
The check is on the address the request comes from, so a proxy on the same
machine that forwards outside requests to the hub would defeat it.

Links open the PR, issue or discussion with GitHub's notification bar (the one with the Done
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

## Security

`pr-loop hub` is a local web server with no login, and some of its pages act
on GitHub as you (replying, resolving, deleting pure-Claude threads). Any web
page you visit can make your browser send requests to it, so the hub checks
every request before doing anything with it:

- **Host allowlist.** A request is answered only if its `Host` header is
  `127.0.0.1`, `localhost` or `[::1]`, or one of the `[hub] bind` addresses,
  with the hub's port. Anything else gets a `421`. This is what stops DNS
  rebinding, where a site re-points its own hostname at `127.0.0.1` so that
  your browser treats the hub as part of that site. If you reach the hub by a
  DNS name (a Tailscale MagicDNS name, say), or bind a wildcard address
  (`0.0.0.0`, `::`), list the names you use, without the port:

  ```toml
  [hub]
  bind = ["127.0.0.1", "100.64.1.2"]
  allowed_hosts = ["my-laptop.example.ts.net"]
  ```

- **`X-Pr-Loop` header on every POST and DELETE.** Requests that change
  anything are refused with a `403` unless they carry an `X-Pr-Loop` header
  (any value). The hub's own pages and the `pr-loop` CLI send it. A page on
  another site can't: a browser only lets it add a custom header after asking
  the hub's permission (a CORS preflight), and the hub never gives it. The
  hub answers `OPTIONS` with a `405` and sends no `Access-Control-Allow-*`
  header on anything, so other sites can't read its responses either. If you
  script against the hub with `curl`, add `-H 'X-Pr-Loop: 1'`.

- **`Sec-Fetch-Site`.** Browsers say whether a request was caused by a page
  on another site. When that header is present and isn't `same-origin` (a hub
  page) or `none` (the address bar, a bookmark, a link opened from a
  terminal), the hub refuses the request with a `403`, reads included. Other
  servers on `127.0.0.1` count as another site (`same-site`: ports aren't
  part of a "site"). This is a second line of defense behind the header rule,
  and it is also what stops another site from making the hub start tracking a
  PR of its choosing with an `<img>` pointed at a PR page (visiting a PR's
  page is enough to make the hub track it). It has two limits. A link to a
  hub page on some other web page won't work: the hub refuses it and says to
  open the address directly. And browsers only send the header to `127.0.0.1`
  and `localhost` (or over https), so on another bind address, such as a
  Tailscale IP, this check does nothing: there, another site can still make
  the hub start polling a PR, read-only, though it can't see the result or
  change anything.

None of this is authentication. Anything that can connect to an address the
hub is bound to and send its own headers (another program on your machine,
another machine on a network you've bound the hub to) can use the hub, so
only bind addresses on networks you trust.

## Web UI Browser Tests

The web UI (`src/web/`) has a browser-driven test suite in `src/web/browser_tests.rs` that drives a real headless Chrome via the `headless_chrome` crate — some bugs (like keyboard-event handling) only show up in an actual browser, not in Rust unit tests. They run as part of the regular `cargo test`, no separate command needed; the first run downloads and caches a pinned Chromium build (via the `fetch` Cargo feature), so no system Chrome install is required, and each run after that takes ~20-30s longer than a Chrome-free test run since it launches a real browser several times.

The web UI's own JS/CSS dependencies (Preact, htm, markdown-it, highlight.js, etc.) are vendored into `src/web/vendor/` rather than loaded from a CDN — see `scripts/update-web-vendor.sh` (or `mise run web:update-vendor`) to refresh pinned versions.

## License

MIT
