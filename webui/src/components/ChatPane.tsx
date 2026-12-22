import { useEffect, useMemo, useRef, useState } from 'react'
import {
  AlertTriangle,
  ChevronDown,
  CornerDownLeft,
  Moon,
  PanelLeft,
  PanelRight,
  Power,
  SlidersHorizontal,
  Sparkles,
  Square,
  Sun,
} from 'lucide-react'
import { createRun, sendRunRequest } from '../api'
import { currentAuthority } from '../fold'
import { formatDuration, shortId } from '../format'
import { computeRunStats } from '../stats'
import { useAppStore } from '../store'
import type { ConversationMessage, MaterializationResolution } from '../types'
import { useAuthorityConversation } from '../useAuthorityConversation'
import { ConversationView } from './ConversationView'
import { AgentPrompt } from './AgentPrompt'

function connectionLabel(connection: string): string {
  switch (connection) {
    case 'idle':
      return '未连接'
    case 'loading':
      return '读取中…'
    case 'connecting':
      return '连接中…'
    case 'open':
      return '已连接'
    case 'reconnecting':
      return '重连中…'
    case 'dormant':
      return '已休眠'
    case 'closed':
      return '已停止'
    case 'error':
      return '连接失败'
    default:
      return connection
  }
}

function messageText(content: unknown): string {
  if (typeof content === 'string') return content
  if (!Array.isArray(content)) return ''
  return content
    .map((part) => {
      if (typeof part === 'string') return part
      if (part && typeof part === 'object' && 'text' in part) {
        const text = (part as { text?: unknown }).text
        return typeof text === 'string' ? text : ''
      }
      return ''
    })
    .join('')
}

function isMatchingUserMessage(message: ConversationMessage, text: string): boolean {
  return message.role === 'user' && messageText(message.content).trim() === text.trim()
}

function shortModelName(model: string | null): string {
  if (!model) return '模型'
  const parts = model.split('/')
  return parts.length > 1 ? parts[parts.length - 1] : model
}

function workspaceShort(path: string | null | undefined): string | null {
  if (!path) return null
  const parts = path.split(/[\\/]/).filter(Boolean)
  if (parts.length <= 2) return path
  return `…/${parts.slice(-2).join('/')}`
}

export function ChatPane() {
  const state = useAppStore((store) => store.state)
  const uiPrompts = useAppStore((store) => store.uiPrompts)
  const agentCommands = useAppStore((store) => store.agentCommands)
  const notification = useAppStore((store) => store.notification)
  const activeRunId = useAppStore((store) => store.activeRunId)
  const activeRunLive = useAppStore((store) => store.activeRunLive)
  const activeRunResumable = useAppStore((store) => store.activeRunResumable)
  const runs = useAppStore((store) => store.runs)
  const selectedTaskId = useAppStore((store) => store.selectedTaskId)
  const connection = useAppStore((store) => store.connection)
  const historyOpen = useAppStore((store) => store.historyOpen)
  const setHistoryOpen = useAppStore((store) => store.setHistoryOpen)
  const attachActiveRunStream = useAppStore((store) => store.attachActiveRunStream)
  const panelOpen = useAppStore((store) => store.panelOpen)
  const setPanelOpen = useAppStore((store) => store.setPanelOpen)
  const theme = useAppStore((store) => store.theme)
  const toggleTheme = useAppStore((store) => store.toggleTheme)
  const selectTask = useAppStore((store) => store.selectTask)
  const error = useAppStore((store) => store.error)
  const dismissError = useAppStore((store) => store.dismissError)
  const resync = useAppStore((store) => store.resync)

  const activeRunSummary = useMemo(
    () => (activeRunId ? runs.find((r) => r.run_id === activeRunId) ?? null : null),
    [runs, activeRunId],
  )
  const workspaceLabel = workspaceShort(activeRunSummary?.workspace_path)

  const task = selectedTaskId ? state.tasks[selectedTaskId] ?? null : null
  const current = currentAuthority(task)
  const conversation = useAuthorityConversation(task)
  const runStats = useMemo(() => computeRunStats(task), [task])

  const draftKey = activeRunId ?? ''
  const [drafts, setDrafts] = useState<Record<string, string>>({})
  const prompt = drafts[draftKey] ?? ''
  const updateDraft = (key: string, value: string | ((current: string) => string)) => {
    setDrafts((all) => {
      const current = all[key] ?? ''
      const next = typeof value === 'function' ? value(current) : value
      if (next === current) return all
      return { ...all, [key]: next }
    })
  }
  const setPrompt = (value: string | ((current: string) => string)) => updateDraft(draftKey, value)
  const [model, setModel] = useState('')
  const [settingsOpen, setSettingsOpen] = useState(false)
  const [busy, setBusy] = useState(false)
  const [confirmOverwrite, setConfirmOverwrite] = useState(false)
  const [commandIndex, setCommandIndex] = useState(0)
  const [dismissedCommandPrompt, setDismissedCommandPrompt] = useState<string | null>(null)
  const [requestError, setRequestError] = useState<string | null>(null)
  const [nowMs, setNowMs] = useState(() => Date.now())
  const [pendingMessages, setPendingMessages] = useState<ConversationMessage[]>([])
  const seedPending = useRef<{ runId: string; pending: ConversationMessage } | null>(null)
  const lastSubmission = useRef<{ runId: string; pending: ConversationMessage; sequence: number; transcriptLength: number } | null>(null)
  const textarea = useRef<HTMLTextAreaElement>(null)
  const popoverRef = useRef<HTMLDivElement>(null)
  const commandListRef = useRef<HTMLDivElement>(null)

  const connected = connection === 'open'
  const newChat = activeRunId === null && connection !== 'loading' && connection !== 'error'
  const connectionText = activeRunId || connection !== 'idle' ? connectionLabel(connection) : '新对话'
  const isDormant = !activeRunLive && connection === 'dormant'
  const ready = activeRunLive && (state.runStatus?.ready ?? false)
  const running = activeRunLive && Boolean(state.runStatus?.running)
  const isCurrent = Boolean(isDormant ? activeRunResumable : Boolean(current))
  const pendingVisible = Boolean(activeRunId) && (isCurrent || !isDormant)
  const notice = activeRunLive ? (state.runStatus?.notice ?? '') : ''
  const runError = state.runStatus?.error
  const failedSubmission = runError && lastSubmission.current?.runId === activeRunId
    && state.runStatusSequence > lastSubmission.current.sequence
    ? lastSubmission.current : null
  // Prefer authoritative entries, but don't wait for a transcript fetch to
  // acknowledge a failed submission.
  const messages = conversation.data?.messages ?? []
  const submittedIndex = failedSubmission
    ? messages.findIndex((message, index) => index >= failedSubmission.transcriptLength
      && isMatchingUserMessage(message, messageText(failedSubmission.pending.content)))
    : -1
  const replyStart = submittedIndex >= 0 ? submittedIndex + 1 : failedSubmission?.transcriptLength ?? messages.length
  const nextUser = messages.findIndex((message, index) => index >= replyStart && message.role === 'user')
  const recordedReply = messages.slice(replyStart, nextUser < 0 ? undefined : nextUser).some((message) =>
    message.role === 'assistant' && (message.stopReason === 'error' || message.errorMessage === runError),
  )
  const failedReply: ConversationMessage = { role: 'assistant', stopReason: 'error', errorMessage: runError }
  const displayedConversation = failedSubmission && !recordedReply && submittedIndex >= 0 && conversation.data
    ? { ...conversation, data: { ...conversation.data, messages: [
        ...messages.slice(0, replyStart), failedReply, ...messages.slice(replyStart),
      ] } }
    : conversation
  const displayedPending = failedSubmission
    ? [...pendingMessages.filter((message) => message !== failedSubmission.pending),
        ...(submittedIndex < 0 && !recordedReply ? [{ ...failedSubmission.pending, pending: false }, failedReply] : [])]
    : pendingMessages
  const conflicts = activeRunLive ? (state.runStatus?.materialization_conflicts ?? []) : []
  const canSend = Boolean(
    !busy &&
      conflicts.length === 0 &&
      (newChat ||
        (activeRunId &&
          ((activeRunLive && connected && ready) || (isDormant && activeRunResumable)))),
  )
  const canOverwriteAll =
    conflicts.length > 0 && conflicts.every((conflict) => conflict.overwritable)
  const conflictSignature = useMemo(
    () => conflicts.map((c) => `${c.path}\0${c.reason}\0${c.overwritable}`).join('\n'),
    [conflicts],
  )
  const activeModel = current?.modelUsages.at(-1)?.model ?? null
  const trimmedModel = model.trim()
  const pendingAction = current?.latestAction
  const lastActionStarted = current?.lastActionStarted
  const elapsedSeconds = lastActionStarted
    ? Math.max(0, Math.floor((nowMs - lastActionStarted.timestamp_ms) / 1000))
    : null
  const lastModelOutcome = current?.lastModelFinished ?? null

  const savedTimeText = useMemo(() => {
    if (runStats.time.measured !== null) {
      if (runStats.time.measured > 0) {
        return `省时 ${formatDuration(runStats.time.measured)}`
      }
      if (runStats.time.measured < 0) {
        return null
      }
    }
    if (runStats.time.estimated !== null && runStats.time.estimated > 0) {
      return `省时 ~${formatDuration(runStats.time.estimated)}`
    }
    return null
  }, [runStats.time.measured, runStats.time.estimated])

  const taskTitles = useMemo(() => {
    const map = new Map<string, string>()
    for (const summary of activeRunSummary?.tasks ?? []) {
      if (summary.title) map.set(summary.task_id, summary.title)
    }
    return map
  }, [activeRunSummary])

  useEffect(() => {
    const seeded = seedPending.current
    seedPending.current = null
    if (seeded && seeded.runId === activeRunId) {
      setPendingMessages([seeded.pending])
      lastSubmission.current = {
        runId: activeRunId, pending: seeded.pending, sequence: 0, transcriptLength: 0,
      }
    } else {
      setPendingMessages([])
      lastSubmission.current = null
    }
    setRequestError(null)
    setConfirmOverwrite(false)
    setModel('')
    setSettingsOpen(false)
    setDismissedCommandPrompt(null)
  }, [activeRunId])

  useEffect(() => {
    setConfirmOverwrite(false)
  }, [conflictSignature])

  useEffect(() => {
    if (!running || (!pendingAction && !lastActionStarted)) return
    const timer = window.setInterval(() => setNowMs(Date.now()), 1000)
    return () => window.clearInterval(timer)
  }, [lastActionStarted, pendingAction, running])

  useEffect(() => {
    if (!settingsOpen) return
    const onPointerDown = (event: MouseEvent) => {
      if (popoverRef.current && !popoverRef.current.contains(event.target as Node)) {
        setSettingsOpen(false)
      }
    }
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        event.preventDefault()
        event.stopImmediatePropagation()
        setSettingsOpen(false)
      }
    }
    document.addEventListener('mousedown', onPointerDown)
    window.addEventListener('keydown', onKeyDown, true)
    return () => {
      document.removeEventListener('mousedown', onPointerDown)
      window.removeEventListener('keydown', onKeyDown, true)
    }
  }, [settingsOpen])

  useEffect(() => {
    const el = textarea.current
    if (!el) return
    el.style.height = 'auto'
    el.style.height = `${Math.min(el.scrollHeight, 180)}px`
  }, [prompt])

  const activity = running
    ? lastModelOutcome &&
      ['failed', 'timed_out'].includes(lastModelOutcome.status) &&
      (!pendingAction || lastModelOutcome.sequence > pendingAction.sequence)
      ? `上次模型请求失败，Agent 正在重试或等待恢复 · ${elapsedSeconds ?? 0}s`
      : pendingAction?.action_kind === 'tool_execution'
        ? `正在运行 ${pendingAction.name} · ${Math.max(0, Math.floor((nowMs - pendingAction.timestamp_ms) / 1000))}s`
        : pendingAction?.action_kind === 'model_inference'
          ? `模型推理中 · ${Math.max(0, Math.floor((nowMs - pendingAction.timestamp_ms) / 1000))}s`
          : pendingAction
            ? `${pendingAction.name} · ${Math.max(0, Math.floor((nowMs - pendingAction.timestamp_ms) / 1000))}s`
            : 'Agent 正在执行…'
    : null

  useEffect(() => {
    if (!conversation.data || pendingMessages.length === 0) return
    setPendingMessages((messages) => {
      const matched = new Set<number>()
      let removed = false
      const remaining = messages.filter((pending) => {
        const after = typeof pending.transcriptLength === 'number' ? pending.transcriptLength : 0
        const index = conversation.data!.messages.findIndex((message, index) =>
          index >= after && !matched.has(index) && isMatchingUserMessage(message, messageText(pending.content)),
        )
        if (index < 0) return true
        matched.add(index)
        removed = true
        return false
      })
      return removed ? remaining : messages
    })
  }, [conversation.data, pendingMessages.length])

  useEffect(() => {
    if (pendingMessages.length === 0) return
    const timers = pendingMessages.map((pending) => {
      const sentAt =
        typeof pending.pendingAt === 'number' ? pending.pendingAt : Date.now()
      return window.setTimeout(() => {
        setPendingMessages((messages) => {
          return messages.filter((message) => message !== pending)
        })
      }, Math.max(0, sentAt + 30_000 - Date.now()))
    })
    return () => timers.forEach((timer) => window.clearTimeout(timer))
  }, [pendingMessages])

  useEffect(() => {
    if (!requestError) return
    const timer = window.setTimeout(() => setRequestError(null), 6000)
    return () => window.clearTimeout(timer)
  }, [requestError])

  const matchedCommands = useMemo(() => {
    if (
      !activeRunLive ||
      !isCurrent ||
      !prompt.startsWith('/') ||
      /\s/.test(prompt) ||
      prompt === dismissedCommandPrompt ||
      !agentCommands
    ) {
      return []
    }
    return agentCommands.commands.filter((command) =>
      `/${command.name}`.startsWith(prompt),
    )
  }, [activeRunLive, isCurrent, prompt, dismissedCommandPrompt, agentCommands])

  useEffect(() => {
    setCommandIndex(0)
  }, [matchedCommands.length, prompt])

  useEffect(() => {
    if (matchedCommands.length === 0) return
    const activeOption = commandListRef.current?.querySelector<HTMLElement>(
      '[data-command-active="true"]',
    )
    activeOption?.scrollIntoView({ block: 'nearest' })
  }, [commandIndex, matchedCommands.length])

  function fillCommand(name: string) {
    setDismissedCommandPrompt(null)
    setPrompt(`/${name} `)
    textarea.current?.focus()
  }

  function toggleSettings() {
    const next = !settingsOpen
    if (next && !model.trim() && activeModel) {
      setModel(activeModel)
    }
    setSettingsOpen(next)
  }

  async function submit(text = prompt) {
    if (!text.trim() || !canSend) return
    if (!activeRunId) {
      await startNewChat(text)
      return
    }
    setBusy(true)
    setRequestError(null)
    const pending: ConversationMessage = {
      role: 'user',
      content: text,
      pending: true,
      pendingAt: Date.now(),
      transcriptLength: conversation.data?.messages.length ?? 0,
    }
    lastSubmission.current = {
      runId: activeRunId, pending, sequence: state.runStatusSequence,
      transcriptLength: conversation.data?.messages.length ?? 0,
    }
    setPendingMessages((messages) => [...messages, pending])
    setPrompt('')
    try {
      const result = await sendRunRequest(activeRunId, { action: 'prompt', prompt: text })
      if (result.resumed) {
        attachActiveRunStream()
      }
      textarea.current?.focus()
    } catch (failure) {
      if (lastSubmission.current?.pending === pending) lastSubmission.current = null
      setPendingMessages((messages) => messages.filter((message) => message !== pending))
      setPrompt((draft) => draft || text)
      setRequestError(failure instanceof Error ? failure.message : String(failure))
    } finally {
      setBusy(false)
    }
  }

  async function startNewChat(text: string) {
    setBusy(true)
    setRequestError(null)
    setPrompt('')
    let pending: ConversationMessage | null = null
    try {
      const { run_id } = await createRun({})
      pending = {
        role: 'user',
        content: text,
        pending: true,
        pendingAt: Date.now(),
        transcriptLength: 0,
      }
      seedPending.current = { runId: run_id, pending }
      await useAppStore.getState().selectRun(run_id)
      await sendRunRequest(run_id, { action: 'prompt', prompt: text })
      textarea.current?.focus()
    } catch (failure) {
      seedPending.current = null
      if (pending) {
        if (lastSubmission.current?.pending === pending) lastSubmission.current = null
        setPendingMessages((messages) => messages.filter((message) => message !== pending))
      }
      updateDraft(useAppStore.getState().activeRunId ?? '', text)
      setRequestError(failure instanceof Error ? failure.message : String(failure))
    } finally {
      setBusy(false)
    }
  }

  async function interrupt() {
    if (!activeRunId) return
    setRequestError(null)
    try {
      await sendRunRequest(activeRunId, { action: 'interrupt' })
    } catch (failure) {
      setRequestError(failure instanceof Error ? failure.message : String(failure))
    }
  }

  async function shutdown() {
    if (!activeRunId) return
    setSettingsOpen(false)
    if (!window.confirm('停止当前会话的后台运行？')) return
    setRequestError(null)
    try {
      await sendRunRequest(activeRunId, { action: 'shutdown' })
    } catch (failure) {
      setRequestError(failure instanceof Error ? failure.message : String(failure))
    }
  }

  async function applyModelSwitch() {
    if (!activeRunId || !connected || running || !trimmedModel) return
    setRequestError(null)
    try {
      await sendRunRequest(activeRunId, {
        action: 'model',
        model: trimmedModel,
      })
      setSettingsOpen(false)
    } catch (failure) {
      setRequestError(failure instanceof Error ? failure.message : String(failure))
    }
  }

  async function resolveConflicts(resolution: MaterializationResolution) {
    if (!activeRunId) return
    setBusy(true)
    setRequestError(null)
    try {
      await sendRunRequest(activeRunId, { action: 'resolve_materialization', resolution })
      setConfirmOverwrite(false)
    } catch (failure) {
      setRequestError(failure instanceof Error ? failure.message : String(failure))
    } finally {
      setBusy(false)
    }
  }

  return (
    <section className="chat-pane" aria-label="权威对话">
      <header className="chat-header">
        <div className="chat-header-left">
          <button
            type="button"
            className={`header-icon-btn${historyOpen ? ' active' : ''}`}
            aria-expanded={historyOpen}
            aria-controls="history-drawer"
            title={historyOpen ? '隐藏会话列表' : '打开会话列表'}
            onClick={() => setHistoryOpen(!historyOpen)}
          >
            <PanelLeft size={14} />
          </button>

          <div className="brand">
            <span className="brand-name">ascout</span>
            {activeRunId ? (
              <>
                <span className="brand-sep">/</span>
                <span className="brand-run-id" title={activeRunId}>
                  {shortId(activeRunId)}
                </span>
              </>
            ) : null}
            {workspaceLabel ? (
              <>
                <span className="brand-sep hide-sm">·</span>
                <span
                  className="brand-workspace hide-sm"
                  title={activeRunSummary?.workspace_path ?? undefined}
                >
                  {workspaceLabel}
                </span>
              </>
            ) : null}
          </div>
        </div>

        <div className="header-actions">
          <span
            className={`connection connection-${connection}`}
            role="status"
            title={connectionText}
          >
            <span className="connection-dot" aria-hidden="true" />
            <span className="connection-text hide-sm">{connectionText}</span>
          </span>

          <span className="header-divider" aria-hidden="true" />

          {activeRunLive ? (
            <div className="settings-anchor" ref={popoverRef}>
              <button
                type="button"
                className={`header-pill${settingsOpen ? ' active' : ''}`}
                aria-expanded={settingsOpen}
                onClick={toggleSettings}
                title={activeModel ? `当前模型：${activeModel}` : '模型与运行设置'}
              >
                <SlidersHorizontal size={12} />
                <span className="header-pill-label">{shortModelName(activeModel)}</span>
                <ChevronDown size={11} />
              </button>

              {settingsOpen ? (
                <div className="settings-popover" role="dialog" aria-label="模型与运行设置">
                  <div className="popover-section">
                    <div className="popover-current">
                      Policy：<code>{activeRunSummary?.policy_name ?? '未知'}</code>
                    </div>
                  </div>
                  <div className="popover-section">
                    {activeModel ? (
                      <div className="popover-current">
                        当前：<code>{activeModel}</code>
                      </div>
                    ) : null}
                    <label className="popover-field">
                      <span>模型</span>
                      <input
                        aria-label="模型 provider/model"
                        placeholder={activeModel ?? 'provider/model'}
                        value={model}
                        onChange={(event) => setModel(event.target.value)}
                      />
                    </label>
                    {running ? (
                      <div className="popover-hint">任务执行中，等待空闲后可切换模型</div>
                    ) : null}
                    <button
                      type="button"
                      className="popover-primary-btn"
                      disabled={!connected || running || !trimmedModel}
                      onClick={() => void applyModelSwitch()}
                    >
                      应用
                    </button>
                  </div>

                  <div className="popover-divider" />

                  <div className="popover-section">
                    <button
                      type="button"
                      className="popover-danger-btn"
                      onClick={() => void shutdown()}
                      disabled={!connected}
                    >
                      <Power size={12} />
                      <span>停止此运行</span>
                    </button>
                  </div>
                </div>
              ) : null}
            </div>
          ) : null}

          <button
            type="button"
            className="header-pill"
            onClick={toggleTheme}
            title={theme === 'dark' ? '切换浅色主题' : '切换深色主题'}
            aria-label={theme === 'dark' ? '切换浅色主题' : '切换深色主题'}
          >
            {theme === 'dark' ? <Sun size={12} /> : <Moon size={12} />}
            <span className="hide-sm">{theme === 'dark' ? '浅色' : '深色'}</span>
          </button>

          {runStats.activeCandidates > 0 || savedTimeText ? (
            <button
              type="button"
              className={`header-pill spec-status-pill${runStats.activeCandidates > 0 ? ' spec-status-live' : ''}`}
              onClick={() => setPanelOpen(true)}
              title="点击打开投机树查看详情"
            >
              <Sparkles size={11} />
              <span>
                {runStats.activeCandidates > 0
                  ? `投机中 · ${runStats.activeCandidates}`
                  : savedTimeText}
              </span>
            </button>
          ) : null}

          <button
            type="button"
            className={`header-pill${panelOpen ? ' active' : ''}`}
            aria-expanded={panelOpen}
            aria-controls="speculation-panel"
            title={panelOpen ? '隐藏投机树面板' : '显示投机树面板'}
            onClick={() => setPanelOpen(!panelOpen)}
          >
            <PanelRight size={12} />
            <span>投机图</span>
          </button>
        </div>
      </header>

      {state.taskOrder.length > 1 ? (
        <div className="window-bar">
          <label className="inline-field">
            <span>任务</span>
            <select
              value={selectedTaskId ?? ''}
              onChange={(event) => selectTask(event.target.value)}
            >
              {state.taskOrder.map((taskId) => (
                <option key={taskId} value={taskId}>
                  {taskTitles.get(taskId) ?? shortId(taskId)}
                </option>
              ))}
            </select>
          </label>
        </div>
      ) : null}

      {conflicts.length > 0 ? (
        <section className="conflict-card" aria-label="工作区写回冲突">
          <div className="conflict-header">
            <AlertTriangle size={14} className="conflict-icon" aria-hidden="true" />
            <div className="conflict-heading">
              <strong>工作区写回冲突（{conflicts.length} 个文件）</strong>
              <span>以下文件在工作区中已发生变化，请选择如何处理本次写回：</span>
            </div>
          </div>

          <ul className="conflict-list">
            {conflicts.map((conflict) => (
              <li key={conflict.path} className="conflict-item">
                <code className="conflict-path">{conflict.path}</code>
                <span className="conflict-reason">{conflict.reason}</span>
                {!conflict.overwritable ? (
                  <span className="conflict-tag">不可覆盖</span>
                ) : null}
              </li>
            ))}
          </ul>

          <div className="conflict-actions">
            <button
              type="button"
              className="conflict-btn conflict-btn-primary"
              disabled={busy || !connected}
              title="保留本地已修改的文件，仅写回无冲突文件"
              onClick={() => void resolveConflicts('skip')}
            >
              跳过冲突文件
            </button>
            <button
              type="button"
              className="conflict-btn"
              disabled={busy || !connected}
              title="放弃本次所有待写回改动，保持工作区原样"
              onClick={() => void resolveConflicts('discard')}
            >
              放弃本次改动
            </button>
            {confirmOverwrite ? (
              <div className="conflict-confirm-group">
                <button
                  type="button"
                  className="conflict-btn conflict-btn-danger-solid"
                  disabled={busy || !connected || !canOverwriteAll}
                  onClick={() => void resolveConflicts('overwrite')}
                >
                  确认覆盖本地文件
                </button>
                <button
                  type="button"
                  className="conflict-btn"
                  disabled={busy}
                  onClick={() => setConfirmOverwrite(false)}
                >
                  取消
                </button>
              </div>
            ) : (
              <button
                type="button"
                className="conflict-btn conflict-btn-danger"
                disabled={busy || !connected || !canOverwriteAll}
                title={
                  canOverwriteAll
                    ? '用 Agent 产物覆盖工作区中的冲突文件（本地修改将丢失）'
                    : '存在不可覆盖的冲突项，无法执行覆盖'
                }
                onClick={() => setConfirmOverwrite(true)}
              >
                覆盖本地文件
              </button>
            )}
          </div>
        </section>
      ) : null}

      {notice ? (
        <div className="notice" role="status">
          {notice}
        </div>
      ) : null}

      {error ? (
        <div className="notice notice-error" role="alert">
          <span>{error}</span>
          <div className="notice-actions">
            <button
              type="button"
              className="notice-dismiss"
              onClick={() => {
                dismissError()
                void resync()
              }}
            >
              重试
            </button>
            <button type="button" className="notice-dismiss" onClick={dismissError}>
              关闭
            </button>
          </div>
        </div>
      ) : null}

      {connection === 'loading' ? (
        <div className="empty-chat">
          <span className="empty-chat-code">ascout</span>
          <p className="muted">正在加载会话…</p>
        </div>
      ) : current || (pendingVisible && displayedPending.length > 0) ? (
        <ConversationView
          entry={displayedConversation}
          variant="main"
          pendingMessages={pendingVisible ? displayedPending : []}
          activity={isCurrent ? activity : null}
          emptyText=""
        />
      ) : newChat ? (
        <div className="empty-chat">
          <span className="empty-chat-code">ascout</span>
          <p className="muted">输入消息开始新对话</p>
        </div>
      ) : (
        <div className="empty-chat">
          <span className="empty-chat-code">ascout</span>
          <p className="muted">{isDormant ? '输入消息以继续对话' : '等待任务'}</p>
        </div>
      )}

      <footer className="composer">
        <div className="composer-inner">
          {activeRunLive &&
            isCurrent &&
            Object.values(uiPrompts)
              .filter((item) => item.branch_id === current?.branchId)
              .map((item) => (
                <AgentPrompt key={item.prompt_id} prompt={item} connected={connected} />
              ))}

          {activeRunLive && isCurrent && notification && notification.branch_id === current?.branchId ? (
            <div className="composer-notice">{notification.text}</div>
          ) : null}

          {matchedCommands.length > 0 ? (
            <div className="agent-commands">
              <div className="agent-commands-hint">↑↓ 选择 · Tab 补全 · Enter 发送 · Esc 关闭</div>
              <div
                className="agent-commands-list"
                ref={commandListRef}
                role="listbox"
                aria-label="可用斜杠命令"
              >
                {matchedCommands.map((command, index) => (
                  <button
                    key={`${command.source}:${command.name}`}
                    type="button"
                    role="option"
                    aria-selected={index === commandIndex}
                    data-command-active={index === commandIndex ? 'true' : undefined}
                    className={index === commandIndex ? 'active' : undefined}
                    disabled={!canSend}
                    onMouseEnter={() => setCommandIndex(index)}
                    onClick={() => fillCommand(command.name)}
                  >
                    <code>/{command.name}</code>
                    {command.description ? <span>{command.description}</span> : null}
                  </button>
                ))}
              </div>
            </div>
          ) : null}

          {requestError ? <div className="composer-error" role="alert">{requestError}</div> : null}

          {newChat ? null : conflicts.length > 0 ? (
            <div className="composer-hint">存在未处理的写回冲突，请先在上方选择处理方式</div>
          ) : isDormant && !activeRunResumable ? (
            <div className="composer-hint">该运行缺少可恢复的会话记录，仅支持只读回看</div>
          ) : !isDormant && !connected ? (
            <div className="composer-hint">控制面未连接，输入暂不可用。</div>
          ) : !isDormant && !ready && !runError ? (
            <div className="composer-hint">等待控制面就绪…</div>
          ) : null}

          <div className="composer-box">
            <span className="composer-prompt-chevron" aria-hidden="true">&gt;</span>
            <textarea
              ref={textarea}
              rows={1}
              value={prompt}
              disabled={!canSend}
              placeholder={
                newChat
                  ? '输入消息开始新对话…'
                  : conflicts.length > 0
                    ? '请先处理上方写回冲突'
                    : isDormant && activeRunResumable
                      ? '输入消息以恢复会话…'
                      : isDormant
                        ? '只读'
                        : '输入消息或引导当前执行…'
              }
              aria-label="消息"
              onChange={(event) => {
                setDismissedCommandPrompt(null)
                setPrompt(event.target.value)
              }}
              onKeyDown={(event) => {
                if (matchedCommands.length > 0 && !event.nativeEvent.isComposing) {
                  if (event.key === 'ArrowDown') {
                    event.preventDefault()
                    setCommandIndex((idx) => (idx + 1) % matchedCommands.length)
                    return
                  }
                  if (event.key === 'ArrowUp') {
                    event.preventDefault()
                    setCommandIndex((idx) => (idx - 1 + matchedCommands.length) % matchedCommands.length)
                    return
                  }
                  if (event.key === 'Escape') {
                    event.preventDefault()
                    event.stopPropagation()
                    setDismissedCommandPrompt(prompt)
                    return
                  }
                  if (event.key === 'Tab') {
                    event.preventDefault()
                    const chosen = matchedCommands[commandIndex] ?? matchedCommands[0]
                    if (chosen) fillCommand(chosen.name)
                    return
                  }
                  if (event.key === 'Enter' && !event.shiftKey) {
                    const chosen = matchedCommands[commandIndex] ?? matchedCommands[0]
                    if (chosen) {
                      event.preventDefault()
                      void submit(`/${chosen.name}`)
                      return
                    }
                  }
                }
                if (
                  event.key === 'Enter' &&
                  !event.shiftKey &&
                  !event.nativeEvent.isComposing
                ) {
                  event.preventDefault()
                  void submit()
                }
              }}
            />

            <div className="composer-actions">
              {running && connected ? (
                <button
                  type="button"
                  className="stop-button"
                  onClick={() => void interrupt()}
                  aria-label="中断当前执行"
                  title="中断当前执行"
                >
                  <Square size={11} fill="currentColor" />
                  <span>中断</span>
                </button>
              ) : null}

              <button
                type="button"
                className="send-button"
                disabled={!canSend || !prompt.trim()}
                onClick={() => void submit()}
                aria-label="发送消息"
                title="发送 (Enter)"
              >
                <CornerDownLeft size={13} />
              </button>
            </div>
          </div>
        </div>
      </footer>
    </section>
  )
}
