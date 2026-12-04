import { useEffect, useState } from 'react'
import { fetchRunConversation } from './api'
import { useAppStore } from './store'
import type { Conversation } from './types'

export type ConversationStatus = 'idle' | 'loading' | 'refreshing' | 'ready' | 'error'

export interface ConversationEntry {
  branchId: string | null
  status: ConversationStatus
  data: Conversation | null
  error: string | null
}

const idle: ConversationEntry = {
  branchId: null,
  status: 'idle',
  data: null,
  error: null,
}

/** Debounce updates: a streamed chunk can trigger its own conversation_updated event. */
export function useConversation(
  branchId: string | null,
  enabled: boolean,
): ConversationEntry {
  const activeRunId = useAppStore((state) => state.activeRunId)
  const activeRunLive = useAppStore((state) => state.activeRunLive)
  const version = useAppStore((state) =>
    branchId && state.activeRunLive ? state.conversationVersions[branchId] ?? 0 : 0,
  )
  const [entry, setEntry] = useState<ConversationEntry>(idle)

  useEffect(() => {
    if (!activeRunId || !branchId || !enabled) {
      setEntry(idle)
      return
    }
    let cancelled = false
    const key = `${activeRunId}:${branchId}`
    setEntry((previous) =>
      previous.branchId === key && previous.data
        ? { ...previous, status: 'refreshing', error: null }
        : { branchId: key, status: 'loading', data: null, error: null },
    )
    const delay = activeRunLive ? 140 : 0
    const timer = window.setTimeout(() => {
      fetchRunConversation(activeRunId, branchId)
        .then((data) => {
          if (cancelled) return
          setEntry({ branchId: key, status: 'ready', data, error: null })
        })
        .catch((error: unknown) => {
          if (cancelled) return
          setEntry((previous) => ({
            branchId: key,
            status: 'error',
            data: previous.branchId === key ? previous.data : null,
            error: error instanceof Error ? error.message : String(error),
          }))
        })
    }, delay)
    return () => {
      cancelled = true
      window.clearTimeout(timer)
    }
  }, [activeRunId, activeRunLive, branchId, enabled, version])

  return entry
}

export function useNow(active: boolean): number {
  const [now, setNow] = useState(() => Date.now())
  useEffect(() => {
    if (!active) return
    setNow(Date.now())
    const timer = window.setInterval(() => setNow(Date.now()), 1000)
    return () => window.clearInterval(timer)
  }, [active])
  return now
}
