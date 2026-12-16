export type Thread = {
  id: string
  reason: string
  unread: boolean
  updatedAt: string
  repo: string
  number: string
  title: string
  /** Who opened the PR/issue, when known. */
  author?: string | null
  url: string
  /** The newest thing someone else did: who did what, and a short snippet. */
  last?: { who: string; what: string; body: string } | null
}

export type ReviewRequest = {
  repo: string
  number: number
  title: string
  author: string
  url: string
  updatedAt: string
}

export type Inbox = {
  threads: Thread[]
  reviews: ReviewRequest[]
  fetchedAt: number
  error?: string
  isLoading: boolean
}

declare module 'claude-code' {
  interface PluginState {
    'gh-inbox': { inbox: Shaped<Inbox> }
  }
}
