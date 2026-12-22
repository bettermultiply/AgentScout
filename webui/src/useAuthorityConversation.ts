import { useEffect, useRef, useState } from 'react'
import { fetchRunConversation } from './api'
import { currentAuthority, type TaskState } from './fold'
import type { ConversationMessage } from './types'
import type { ConversationEntry } from './useConversation'
import { useAppStore } from './store'

function messageIdentity(message: ConversationMessage, index: number): string {
  const value = message.id ?? message.timestamp ?? message.ts ?? message.message_id
  return typeof value === 'string' || typeof value === 'number'
    ? String(value)
    : `${index}:${JSON.stringify(message)}`
}

function appendStable(
  previous: ConversationMessage[],
  next: ConversationMessage[],
): ConversationMessage[] {
  // A recovered assistant message can be split across several tool calls with the same timestamp.
  const previousById = new Map<string, ConversationMessage>()
  previous.forEach((message, index) => {
    if (message.ascoutOrigin !== 'salvage') previousById.set(messageIdentity(message, index), message)
  })
  return next.map((message, index) => message.ascoutOrigin === 'salvage'
    ? message
    : previousById.get(messageIdentity(message, index)) ?? message)
}

export function useAuthorityConversation(task: TaskState | null): ConversationEntry {
  const activeRunId = useAppStore((state) => state.activeRunId)
  const activeRunLive = useAppStore((state) => state.activeRunLive)
  const versions = useAppStore((state) => state.conversationVersions)
  const current = currentAuthority(task)
  const currentId = current?.branchId ?? null
  const currentVersion = activeRunLive && currentId ? versions[currentId] ?? 0 : 0
  const [data, setData] = useState<ConversationEntry['data']>(null)
  const [status, setStatus] = useState<ConversationEntry['status']>('idle')
  const [error, setError] = useState<string | null>(null)
  const previous = useRef<ConversationEntry['data']>(null)
  const previousRunRef = useRef<string | null>(activeRunId)

  useEffect(() => {
    if (previousRunRef.current !== activeRunId) {
      previousRunRef.current = activeRunId
      previous.current = null
      setData(null)
    }
    if (!activeRunId || !current || !currentId) {
      setData(null)
      setStatus('idle')
      return
    }
    let cancelled = false
    setStatus(previous.current ? 'refreshing' : 'loading')
    // The backend already reconstructs the exact fork_len-sliced ancestor chain in
    // `inherited + messages` for the current authority branch. Fetching and concatenating
    // retired authority branches leaks their post-fork aborted/superseded messages.
    fetchRunConversation(activeRunId, currentId).then((conversation) => {
      if (cancelled) return
      const combined = [...conversation.inherited, ...conversation.messages]
      const stablePrevious = previous.current
      const next = {
        inherited: [],
        messages: appendStable(stablePrevious?.messages ?? [], combined),
        streaming: conversation.streaming,
        role: 'authority' as const,
        status: current.status,
      }
      previous.current = next
      setData(next)
      setStatus('ready')
      setError(null)
    }).catch((failure: unknown) => {
      if (!cancelled) {
        setStatus('error')
        setError(failure instanceof Error ? failure.message : String(failure))
      }
    })
    return () => { cancelled = true }
    // Only observation version of the current authority and activeRunId invalidate the transcript.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [activeRunId, currentId, currentVersion])

  return { branchId: currentId, status, data, error }
}
