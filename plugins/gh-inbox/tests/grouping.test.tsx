import { expect, test } from 'claude-code/testing'

import type { Inbox, ReviewRequest, Thread } from '../types'

const PANE = {
  plugin: 'gh-inbox',
  component: 'Pane',
  requestId: 'gh-inbox',
  surface: 'terminal',
  props: {
    title: 'GitHub inbox',
    isFocused: false,
    bodyColumns: 60,
    placement: 'dock',
    scroll: { offset: 0, bodyRows: 80 },
    view: {},
  },
} as const

function thread(repo: string, number: string, author: string | null): Thread {
  return {
    id: number, reason: 'mention', unread: false, updatedAt: '2026-01-01T00:00:00Z',
    repo, number, title: `${repo} ${number}`, author, url: `https://github.com/${repo}/pull/${number}`, last: null,
  }
}

function review(repo: string, number: number, title: string, author: string): ReviewRequest {
  return { repo, number, title, author, updatedAt: '2026-01-01T00:00:00Z',
    url: `https://github.com/${repo}/pull/${number}` }
}

test('the pane groups by org, then repo, then opener, nesting only where there is a choice', async ($, on) => {
  // newest first, as the inbox keeps them
  const inbox: Inbox = {
    threads: [
      thread('zeta/solo', '1', 'alice'),
      thread('acme/widgets', '2', 'bob'),
      thread('Acme/apps', '3', null),
      thread('acme/widgets', '4', 'Alice'),
      thread('beta/thing', '5', 'carol'),
      thread('acme/widgets', '6', 'alice'),
      thread('beta/thing', '7', null),
    ],
    reviews: [review('acme/gadgets', 8, 'Review me', 'carol')],
    fetchedAt: Date.parse('2026-01-01T01:00:00Z') / 1000,
    isLoading: false,
  }
  on('state.get', () => ({ value: { value: { shape: 'inbox-1', value: inbox }, version: 1 } }))

  const ui = await $.ui.mount(PANE)
  const all = (await ui.findAll({ type: 'Text' })).map(t => t.text.trim())
  const texts = all.filter(t => t && !t.startsWith('#') && !t.startsWith('as of'))
  // A Text holding Texts is found just before them: keep the outer one.
  const outline: string[] = []
  for (const t of texts) {
    const outer = outline[outline.length - 1]
    if (outer !== undefined && outer.includes(t)) continue
    outline.push(t)
  }
  expect(outline).toEqual([
    'Inbox 7',
    'acme 4',
    'apps 1',
    'Acme/apps 3',
    'widgets 3',
    'Alice 2',
    'acme/widgets 4',
    'acme/widgets 6',
    'bob 1',
    'acme/widgets 2',
    'beta/thing 2',
    'carol 1',
    'beta/thing 5',
    'others 1',
    'beta/thing 7',
    'zeta/solo by alice 1',
    'zeta/solo 1',
    'Review requests 1',
    'acme/gadgets by carol 1',
    'Review me',
  ])
  // rows no longer repeat the repo or (for reviews) the author
  expect(all).toContain('#2 · mentioned · 1h')
  expect(all).toContain('#8 · 1h')

  // "open all" on each heading over more than one link, beside the top one:
  // acme, widgets, Alice, beta/thing.
  const buttons = (await ui.findAll({ type: 'Button' })).map(b => b.text.trim())
  expect(buttons.filter(b => b === 'open all')).toHaveLength(5)
  await ui.unmount()
})
