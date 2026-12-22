import { useEffect, useRef, useState } from 'react'
import { fetchRunConversation } from './api'
import { useAppStore } from './store'
import type { Conversation } from './types'

type ConversationStatus = 'idle' | 'loading' | 'refreshing' | 'ready' | 'error'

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

type ConversationRefreshHandlers = {
  onStart: (runId: string, branchId: string) => void
  onData: (runId: string, branchId: string, conversation: Conversation) => void
  onError: (runId: string, branchId: string, error: unknown) => void
}

const conversationRefreshInterval = 80

/** Keep one conversation request in flight and coalesce streamed updates. */
export function useConversationRefresh(
  runId: string | null,
  branchId: string | null,
  enabled: boolean,
  version: number,
  handlers: ConversationRefreshHandlers,
): void {
  const handlersRef = useRef(handlers)
  handlersRef.current = handlers
  const requestRef = useRef<(() => void) | null>(null)

  useEffect(() => {
    if (!enabled || !runId || !branchId) {
      requestRef.current = null
      return
    }

    let disposed = false
    let inFlight = false
    let dirty = false
    let lastStartedAt = 0
    let timer: number | null = null
    let controller: AbortController | null = null

    const scheduleDirtyRequest = () => {
      if (timer !== null || disposed) return
      const delay = Math.max(0, conversationRefreshInterval - (Date.now() - lastStartedAt))
      timer = window.setTimeout(() => {
        timer = null
        if (disposed || inFlight || !dirty) return
        dirty = false
        request()
      }, delay)
    }

    const request = () => {
      if (disposed) return
      if (inFlight) {
        dirty = true
        return
      }

      const delay = Math.max(0, conversationRefreshInterval - (Date.now() - lastStartedAt))
      if (delay > 0) {
        dirty = true
        scheduleDirtyRequest()
        return
      }

      dirty = false
      inFlight = true
      lastStartedAt = Date.now()
      const currentController = new AbortController()
      controller = currentController
      handlersRef.current.onStart(runId, branchId)

      fetchRunConversation(runId, branchId, currentController.signal)
        .then(
          (conversation) => {
            if (!disposed) handlersRef.current.onData(runId, branchId, conversation)
          },
          (error: unknown) => {
            if (disposed || (error instanceof Error && error.name === 'AbortError')) return
            handlersRef.current.onError(runId, branchId, error)
          },
        )
        .finally(() => {
          if (controller === currentController) controller = null
          inFlight = false
          if (dirty) scheduleDirtyRequest()
        })
    }

    requestRef.current = request
    return () => {
      disposed = true
      if (timer !== null) window.clearTimeout(timer)
      controller?.abort()
      requestRef.current = null
    }
  }, [runId, branchId, enabled])

  useEffect(() => {
    requestRef.current?.()
  }, [runId, branchId, enabled, version])
}

/** Refresh conversation data while coalescing high-frequency stream updates. */
export function useConversation(
  branchId: string | null,
  enabled: boolean,
): ConversationEntry {
  const activeRunId = useAppStore((state) => state.activeRunId)
  const version = useAppStore((state) =>
    branchId && state.activeRunLive ? state.conversationVersions[branchId] ?? 0 : 0,
  )
  const [entry, setEntry] = useState<ConversationEntry>(idle)
  const key = activeRunId && branchId && enabled ? `${activeRunId}:${branchId}` : null

  useEffect(() => {
    if (!key) {
      setEntry(idle)
      return
    }
    setEntry((previous) =>
      previous.branchId === key && previous.data
        ? { ...previous, status: 'refreshing', error: null }
        : { branchId: key, status: 'loading', data: null, error: null },
    )
  }, [key])

  useConversationRefresh(activeRunId, branchId, enabled, version, {
    onStart: (runId, currentBranchId) => {
      const currentKey = `${runId}:${currentBranchId}`
      setEntry((previous) =>
        previous.branchId === currentKey && previous.data
          ? { ...previous, status: 'refreshing', error: null }
          : { branchId: currentKey, status: 'loading', data: null, error: null },
      )
    },
    onData: (runId, currentBranchId, data) => {
      if (`${runId}:${currentBranchId}` !== key) return
      setEntry({ branchId: key, status: 'ready', data, error: null })
    },
    onError: (runId, currentBranchId, error) => {
      if (`${runId}:${currentBranchId}` !== key) return
      setEntry((previous) => ({
        branchId: key,
        status: 'error',
        data: previous.branchId === key ? previous.data : null,
        error: error instanceof Error ? error.message : String(error),
      }))
    },
  })

  return entry
}

