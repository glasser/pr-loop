import { atom, read, update } from 'claude-code'
import type { Register, EngineInterface } from 'claude-code'

import type { Inbox, ReviewRequest, Thread } from '../types'

// The pane shows the inbox that `pr-loop hub` keeps when `[inbox] enabled =
// true` is in pr-loop's config (the same one `pr-loop statusline`
// summarizes). This mod never talks to GitHub and never reads pr-loop's
// files: every few seconds it runs `pr-loop inbox --json`, which prints the
// current list, and "r" asks the hub to poll right now (`pr-loop inbox
// refresh`).
//
// Security: commands are run by argv with no data in them; pr-loop strips
// control characters from titles and snippets and only keeps
// https://github.com/ URLs, and the URL is checked again here before it is
// handed to `open`.

const PANE = 'gh-inbox'
const REREAD_MS = 5_000

const inbox = atom(
  { plugin: 'gh-inbox', key: 'inbox' } as const,
  { threads: [], reviews: [], fetchedAt: 0, isLoading: true } as Inbox,
  { shape: 'inbox-1' },
)

type $ = EngineInterface

type Ran = { exitCode: number; stdout: string; stderr: string }

// Runs pr-loop with fixed arguments (never data, never through a shell that
// sees data). It is looked up on the session's PATH; if it isn't there, a
// login shell gets a try, since its PATH may know more.
async function prLoop($: $, args: readonly string[], timeoutMs: number): Promise<Ran | undefined> {
  try {
    return await $.process.run(['pr-loop', ...args], { timeoutMs })
  } catch {
    try {
      return await $.process.run(['/bin/sh', '-lc', 'exec pr-loop "$@"', 'pr-loop', ...args], { timeoutMs })
    } catch {
      return undefined
    }
  }
}

// What `pr-loop inbox --json` prints.
type Listing = { fetchedAt: number; threads: Thread[]; reviews: ReviewRequest[]; error?: string }

// The output the pane last drew from, so a re-read that finds nothing new
// draws nothing.
let lastSeen = ''
// Why the last "r" failed, shown until one works.
let refreshError: string | undefined

async function load($: $): Promise<void> {
  const ran = await prLoop($, ['inbox', '--json'], 10_000)
  let listing: Listing | undefined
  let failure: string | undefined
  if (ran === undefined) {
    failure = 'could not run pr-loop (is it on your PATH?)'
  } else if (ran.exitCode !== 0) {
    failure = ran.stderr.trim().replace(/^Error: /, '') || `pr-loop inbox: exit ${ran.exitCode}`
  } else {
    try {
      listing = JSON.parse(ran.stdout) as Listing
    } catch {
      failure = 'pr-loop inbox --json printed something that is not JSON (is pr-loop up to date?)'
    }
  }
  const stamp = `${ran?.stdout ?? ''}\n${failure ?? ''}\n${refreshError ?? ''}`
  if (stamp === lastSeen) return
  lastSeen = stamp
  if (listing === undefined) {
    // Keep showing the last good list, under the reason there's no new one.
    await update($, inbox, v => ({ ...v, isLoading: false, error: failure }))
    return
  }
  const next: Inbox = {
    threads: listing.threads ?? [],
    reviews: listing.reviews ?? [],
    fetchedAt: listing.fetchedAt ?? 0,
    isLoading: false,
    error: listing.error ?? refreshError,
  }
  await update($, inbox, () => next)
}

let isRefreshing = false
async function refresh($: $): Promise<void> {
  if (isRefreshing) return
  isRefreshing = true
  try {
    await update($, inbox, v => ({ ...v, isLoading: true }))
    const ran = await prLoop($, ['inbox', 'refresh'], 110_000)
    refreshError =
      ran === undefined
        ? 'could not run pr-loop (is it on your PATH?)'
        : ran.exitCode === 0
          ? undefined
          : ran.stderr.trim().replace(/^Error: /, '') || `pr-loop inbox refresh: exit ${ran.exitCode}`
    lastSeen = '' // redraw even if nothing changed, to clear "refreshing…"
    await load($)
  } finally {
    isRefreshing = false
  }
}

// Opens a thread's link in the default browser. pr-loop only keeps
// https://github.com/ URLs; this checks again before handing it to `open`
// (argv, no shell, and `--` so nothing can be read as an option).
const GITHUB_URL = /^https:\/\/github\.com\/[A-Za-z0-9._\/?=&%#:+-]+$/

async function openInBrowser($: $, url: string): Promise<void> {
  await openAllInBrowser($, [url])
}

// Opens several links with one `open` call (each becomes a tab).
async function openAllInBrowser($: $, urls: readonly string[]): Promise<void> {
  const ok = urls.filter(u => GITHUB_URL.test(u))
  if (ok.length === 0) return
  await $.process.run(['/usr/bin/open', '--', ...ok])
}

function ago(iso: string, now: number): string {
  const s = Math.max(0, Math.floor(now - Date.parse(iso) / 1000))
  if (s < 3600) return `${Math.max(1, Math.floor(s / 60))}m`
  if (s < 86400) return `${Math.floor(s / 3600)}h`
  return `${Math.floor(s / 86400)}d`
}

// Groups rows by org, then repo, both alphabetical and case-insensitive (as
// GitHub names are), keeping each group's rows in the order given. An org
// with one repo becomes one "org/repo" group; an org with several gets a
// heading and its repos under it. Same shape as the hub's inbox page.
type RepoGroup<T> = { label: string; items: T[] }
type OrgGroup<T> = { org: string; repos: RepoGroup<T>[] }

function byLabel(a: string, b: string): number {
  return a.toLowerCase() < b.toLowerCase() ? -1 : a.toLowerCase() > b.toLowerCase() ? 1 : 0
}

function groupByRepo<T extends { repo: string }>(rows: readonly T[]): OrgGroup<T>[] {
  const orgs = new Map<string, { org: string; repos: Map<string, RepoGroup<T>> }>()
  for (const r of rows) {
    const slash = r.repo.indexOf('/')
    const org = slash < 0 ? r.repo : r.repo.slice(0, slash)
    const name = slash < 0 ? '' : r.repo.slice(slash + 1)
    let o = orgs.get(org.toLowerCase())
    if (!o) orgs.set(org.toLowerCase(), (o = { org, repos: new Map() }))
    let g = o.repos.get(name.toLowerCase())
    if (!g) o.repos.set(name.toLowerCase(), (g = { label: name, items: [] }))
    g.items.push(r)
  }
  return [...orgs.values()]
    .sort((a, b) => byLabel(a.org, b.org))
    .map(o => {
      const repos = [...o.repos.values()].sort((a, b) => byLabel(a.label, b.label))
      if (repos.length === 1) {
        const only = repos[0]!
        return { org: '', repos: [{ label: only.label ? `${o.org}/${only.label}` : o.org, items: only.items }] }
      }
      return { org: o.org, repos }
    })
}

const REASON: Record<string, string> = {
  author: 'yours',
  comment: 'commented',
  mention: 'mentioned',
  state_change: 'merged/closed',
}

export const register: Register = on => {
  on('session.start', async ($, e, next) => {
    await $.command.register({
      name: 'gh-inbox',
      description: 'Show your filtered GitHub notifications in a side pane',
    })
    const started = await next(e)
    void load($)
    $.clock.every(REREAD_MS, () => void load($))
    if ((await $.ui.panes()).every(p => p.id !== PANE)) {
      void $.ui.open({ id: PANE, title: 'GitHub inbox' })
    }
    return started
  })

  on('command.run', { command: 'gh-inbox' }, async $ => {
    await $.ui.open({ id: PANE, title: 'GitHub inbox' })
    void refresh($)
    return { text: 'GitHub inbox pane opened.' }
  })

  on('ui.render', { component: 'Pane', requestId: PANE }, async ($, e) => {
    const { Box, Text, Button } = $.ui.resolve(e)
    const v = await read($, inbox)
    const now = v.fetchedAt || Math.floor(Date.now() / 1000)
    const width = e.props.bodyColumns ?? 60

    // Each PR row is a Button: click it, or focus the pane (click / ctrl+x tab),
    // walk with the arrow keys and press Enter, to open it in the browser.
    const open = (url: string) => () => void openInBrowser($, url)

    // Draws groups from groupByRepo: an org heading (only when it has several
    // repos), each repo's heading with its own "open all" when it has more
    // than one link, and its rows indented under it.
    function grouped<T>(orgs: OrgGroup<T>[], urlOf: (row: T) => string,
                        row: (item: T, first: boolean) => JSX.Element): JSX.Element[] {
      let first = true
      return orgs.map(o => (
        <Box key={`org-${o.org || o.repos[0]!.label}`} flexDirection="column" marginTop={1}>
          {o.org && <Text bold color="magenta" wrap="truncate-end">{o.org}</Text>}
          {o.repos.map(g => (
            <Box key={`repo-${g.label}`} flexDirection="column" paddingLeft={o.org ? 2 : 0}>
              <Box flexDirection="row" justifyContent="space-between">
                <Text bold color="magenta" wrap="truncate-end">{g.label}</Text>
                {g.items.length > 1 && (
                  <Button key={`open-${o.org}/${g.label}`} plain dimColor
                          onPress={() => void openAllInBrowser($, g.items.map(urlOf))}>
                    open all
                  </Button>
                )}
              </Box>
              {g.items.map(item => {
                const el = <Box key={urlOf(item)} paddingLeft={2}>{row(item, first)}</Box>
                first = false
                return el
              })}
            </Box>
          ))}
        </Box>
      ))
    }

    return (
      <Box flexDirection="column" width={width}>
        <Box flexDirection="row" justifyContent="space-between">
          <Text bold>
            Inbox {v.threads.length}
          </Text>
          <Box flexDirection="row">
            <Text dimColor>
              {v.isLoading ? 'refreshing… ' : v.fetchedAt ? `as of ${new Date(v.fetchedAt * 1000).toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' })} ` : ''}
            </Text>
            {v.threads.length > 0 && (
              <Button key="open-all" plain hotkey="o" dimColor
                onPress={() => void openAllInBrowser($, v.threads.map(t => t.url))}>
                open all
              </Button>
            )}
            <Text dimColor> </Text>
            <Button key="refresh" plain hotkey="r" dimColor onPress={() => void refresh($)}>
              refresh
            </Button>
          </Box>
        </Box>
        {v.error && <Text color="red" wrap="truncate-end">⚠ {v.error}</Text>}
        {v.threads.length === 0 && !v.isLoading && <Text dimColor>Nothing here. 🎉</Text>}
        {grouped(groupByRepo(v.threads), t => t.url, (t, first) => (
          <Box key={`t-${t.id}`} flexDirection="column">
            <Button key={`t-${t.id}`} plain autoFocus={first ? true : undefined} onPress={open(t.url)}>
              <Text bold wrap="truncate-end">{t.title}</Text>
            </Button>
            {t.last && (
              <Text wrap="truncate-end">
                {'  '}
                <Text color="cyan">{t.last.who}</Text>
                <Text> {t.last.what}</Text>
                {t.last.body ? <Text dimColor>: {t.last.body}</Text> : ''}
              </Text>
            )}
            <Text dimColor wrap="truncate-end">
              {'  '}#{t.number} · {REASON[t.reason] ?? 'participating'} · {ago(t.updatedAt, now)}
            </Text>
          </Box>
        ))}
        <Box marginTop={1}>
          <Text bold>Review requests {v.reviews.length}</Text>
        </Box>
        {grouped(groupByRepo(v.reviews), r => r.url, (r, first) => (
          <Box key={`r-${r.repo}-${r.number}`} flexDirection="column">
            <Button key={`r-${r.repo}-${r.number}`} plain
                    autoFocus={first && v.threads.length === 0 ? true : undefined} onPress={open(r.url)}>
              <Text wrap="truncate-end">{r.title}</Text>
            </Button>
            <Text dimColor wrap="truncate-end">
              {'  '}#{r.number} · {r.author} · {ago(r.updatedAt, now)}
            </Text>
          </Box>
        ))}
      </Box>
    )
  })
}
