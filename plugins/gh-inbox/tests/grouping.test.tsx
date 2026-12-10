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
    scroll: { offset: 0, bodyRows: 60 },
    view: {},
  },
} as const

function thread(repo: string, number: string, title: string): Thread {
  return {
    id: `${repo}#${number}`, reason: 'mention', unread: false, updatedAt: '2026-01-01T00:00:00Z',
    repo, number, title, url: `https://github.com/${repo}/pull/${number}`, last: null,
  }
}

function review(repo: string, number: number, title: string): ReviewRequest {
  return { repo, number, title, author: 'alice', updatedAt: '2026-01-01T00:00:00Z',
    url: `https://github.com/${repo}/pull/${number}` }
}

test('the pane groups by org, then repo, alphabetically', async ($, on) => {
  const inbox: Inbox = {
    threads: [
      thread('zeta/solo', '1', 'Zeta thing'),
      thread('acme/widgets', '2', 'Widget newer'),
      thread('Acme/apps', '3', 'App thing'),
      thread('acme/widgets', '4', 'Widget older'),
    ],
    reviews: [review('beta/tool', 5, 'Review me')],
    fetchedAt: Date.parse('2026-01-01T01:00:00Z') / 1000,
    isLoading: false,
  }
  on('state.get', () => ({ value: { value: { shape: 'inbox-1', value: inbox }, version: 1 } }))

  const ui = await $.ui.mount(PANE)
  const texts = (await ui.findAll({ type: 'Text' })).map(t => t.text.trim()).filter(Boolean)
  const at = (s: string) => texts.indexOf(s)

  // One org with two repos (case differences merged): an org heading, then
  // its repos, labeled as its first row spells it; single-repo orgs read
  // "org/repo".
  for (const s of ['acme', 'apps', 'App thing', 'widgets', 'Widget newer', 'Widget older',
                   'zeta/solo', 'Zeta thing', 'beta/tool', 'Review me']) {
    expect(at(s)).toBeGreaterThan(-1)
  }
  expect(at('acme')).toBeLessThan(at('apps'))
  expect(at('App thing')).toBeLessThan(at('widgets'))
  expect(at('Widget newer')).toBeLessThan(at('Widget older'))
  expect(at('Widget older')).toBeLessThan(at('zeta/solo'))
  expect(at('zeta/solo')).toBeLessThan(at('beta/tool'))
  expect(texts).toContain('#2 · mentioned · 1h')

  // Only the repo with two links gets its own "open all" (beside the top one).
  const buttons = (await ui.findAll({ type: 'Button' })).map(b => b.text.trim())
  expect(buttons.filter(b => b === 'open all')).toHaveLength(2)
  await ui.unmount()
})
