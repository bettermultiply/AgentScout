import { useEffect, useMemo, useRef, useState } from 'react'
import {
  ChevronDown,
  CornerDownLeft,
  Moon,
  PanelLeft,
  PanelRight,
  Power,
  SlidersHorizontal,
  Square,
  Sun,
} from 'lucide-react'
import { sendRunRequest } from '../api'
import {
  authorityWindows,
  currentAuthority,
  roleLabel,
  statusLabel,
} from '../fold'
import { shortId } from '../format'
import { useAppStore } from '../store'
import type { BranchRole, BranchStatus, ConversationMessage } from '../types'
import { useConversation } from '../useConversation'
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
  if (!model) return 'model'
  const parts = model.split('/')
  return parts.length > 1 ? parts[parts.length - 1] : model
}

function workspaceShort(path: string | null | undefined): string | null {
  if (!path) return null
  const parts = path.split(/[\\/]/).filter(Boolean)
  if (parts.length <= 2) return path
  return `…/${parts.slice(-2).join('/')}`
}

function BranchBadges({
  role,
  status,
}: {
  role: BranchRole
  status: BranchStatus
}) {
  return (
    <span className="badges">
      <span className={`badge badge-role-${role}`}>{roleLabel(role)}</span>
      <span className={`badge badge-status-${typeof status === 'string' ? status : 'blocked'}`}>
        {statusLabel(status)}
      </span>
    </span>
  )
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
  const explicitAuthority = useAppStore((store) => store.selectedAuthorityBranchId)
  const connection = useAppStore((store) => store.connection)
  const historyOpen = useAppStore((store) => store.historyOpen)
  const setHistoryOpen = useAppStore((store) => store.setHistoryOpen)
  const attachActiveRunStream = useAppStore((store) => store.attachActiveRunStream)
  const panelOpen = useAppStore((store) => store.panelOpen)
  const setPanelOpen = useAppStore((store) => store.setPanelOpen)
  const theme = useAppStore((store) => store.theme)
  const toggleTheme = useAppStore((store) => store.toggleTheme)
  const selectTask = useAppStore((store) => store.selectTask)
  const selectAuthorityWindow = useAppStore((store) => store.selectAuthorityWindow)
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
  const selected = explicitAuthority
    ? task?.branches[explicitAuthority] ?? current
    : current
  const windows = useMemo(() => authorityWindows(task), [task])
  const branchConversation = useConversation(selected?.branchId ?? null, Boolean(selected))
  const authorityConversation = useAuthorityConversation(task)
  const conversation = explicitAuthority ? branchConversation : authorityConversation

  const [prompt, setPrompt] = useState('')
  const [model, setModel] = useState('')
  const [thinking, setThinking] = useState('')
  const [settingsOpen, setSettingsOpen] = useState(false)
  const [busy, setBusy] = useState(false)
  const [requestError, setRequestError] = useState<string | null>(null)
  const [nowMs, setNowMs] = useState(() => Date.now())
  const [pendingMessages, setPendingMessages] = useState<ConversationMessage[]>([])
  const textarea = useRef<HTMLTextAreaElement>(null)
  const popoverRef = useRef<HTMLDivElement>(null)

  const connected = connection === 'open'
  const isDormant = !activeRunLive && connection === 'dormant'
  const ready = activeRunLive && (state.runStatus?.ready ?? false)
  const running = activeRunLive && Boolean(state.runStatus?.running)
  const isCurrent = Boolean(
    !explicitAuthority && (isDormant ? activeRunResumable : Boolean(selected && current && selected.branchId === current.branchId)),
  )
  const canSend = Boolean(
    activeRunId &&
      !busy &&
      !explicitAuthority &&
      ((activeRunLive && connected && ready) || (isDormant && activeRunResumable)),
  )
  const notice = activeRunLive ? (state.runStatus?.notice ?? '') : ''
  const conflicts = activeRunLive ? (state.runStatus?.materialization_conflicts ?? []) : []
  const activeModel = selected?.modelUsages.at(-1)?.model ?? null
  const pendingAction = selected?.latestAction
  const lastActionStarted = selected?.lastActionStarted
  const elapsedSeconds = lastActionStarted
    ? Math.max(0, Math.floor((nowMs - lastActionStarted.timestamp_ms) / 1000))
    : null
  const lastModelOutcome = selected?.lastModelFinished ?? null

  useEffect(() => {
    setPendingMessages([])
    setRequestError(null)
  }, [activeRunId])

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
      if (event.key === 'Escape') setSettingsOpen(false)
    }
    document.addEventListener('mousedown', onPointerDown)
    window.addEventListener('keydown', onKeyDown)
    return () => {
      document.removeEventListener('mousedown', onPointerDown)
      window.removeEventListener('keydown', onKeyDown)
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
      const unmatched = [...conversation.data!.messages]
      let removed = false
      const remaining = messages.filter((pending) => {
        const index = unmatched.findIndex((message) =>
          isMatchingUserMessage(message, messageText(pending.content)),
        )
        if (index < 0) return true
        unmatched.splice(index, 1)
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
          if (!messages.includes(pending)) return messages
          setRequestError('消息等待确认超时')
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

  async function submit(text = prompt) {
    if (!activeRunId || !text.trim() || !canSend) return
    setBusy(true)
    setRequestError(null)
    const pending: ConversationMessage = {
      role: 'user',
      content: text,
      pending: true,
      pendingAt: Date.now(),
    }
    setPendingMessages((messages) => [...messages, pending])
    try {
      const result = await sendRunRequest(activeRunId, { action: 'prompt', prompt: text })
      setPrompt('')
      if (result.resumed) {
        attachActiveRunStream()
      }
      textarea.current?.focus()
    } catch (failure) {
      setPendingMessages((messages) => messages.filter((message) => message !== pending))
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
    if (!activeRunId || !connected || !model.trim()) return
    setRequestError(null)
    try {
      await sendRunRequest(activeRunId, {
        action: 'model',
        model: model.trim(),
        ...(thinking.trim() ? { thinking: thinking.trim() } : {}),
      })
      setSettingsOpen(false)
    } catch (failure) {
      setRequestError(failure instanceof Error ? failure.message : String(failure))
    }
  }

  const showContextBar =
    state.taskOrder.length > 1 || windows.length > 1 || Boolean(explicitAuthority)

  const matchedCommands =
    activeRunLive && isCurrent && prompt.startsWith('/') && agentCommands
      ? agentCommands.commands.filter((command) =>
          `/${command.name}`.startsWith(prompt),
        )
      : []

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
            title={connectionLabel(connection)}
          >
            <span className="connection-dot" aria-hidden="true" />
            <span className="connection-text hide-sm">{connectionLabel(connection)}</span>
          </span>

          <span className="header-divider" aria-hidden="true" />

          {activeRunLive ? (
            <div className="settings-anchor" ref={popoverRef}>
              <button
                type="button"
                className={`header-pill${settingsOpen ? ' active' : ''}`}
                aria-expanded={settingsOpen}
                onClick={() => setSettingsOpen((open) => !open)}
                title={activeModel ? `当前模型：${activeModel}` : '模型与运行设置'}
              >
                <SlidersHorizontal size={12} />
                <span className="header-pill-label">{shortModelName(activeModel)}</span>
                <ChevronDown size={11} />
              </button>

              {settingsOpen ? (
                <div className="settings-popover" role="dialog" aria-label="模型与运行设置">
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
                    <label className="popover-field">
                      <span>Thinking</span>
                      <input
                        aria-label="thinking level"
                        placeholder="low / medium / high"
                        value={thinking}
                        onChange={(event) => setThinking(event.target.value)}
                      />
                    </label>
                    <button
                      type="button"
                      className="popover-primary-btn"
                      disabled={!connected || !model.trim()}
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
            <span className="hide-sm">{theme === 'dark' ? 'light' : 'dark'}</span>
          </button>

          <button
            type="button"
            className={`header-pill${panelOpen ? ' active' : ''}`}
            aria-expanded={panelOpen}
            aria-controls="speculation-panel"
            title={panelOpen ? '隐藏投机树面板' : '显示投机树面板'}
            onClick={() => setPanelOpen(!panelOpen)}
          >
            <PanelRight size={12} />
            <span>inspector</span>
          </button>
        </div>
      </header>

      {showContextBar ? (
        <div className="window-bar">
          {state.taskOrder.length > 1 ? (
            <label className="inline-field">
              <span>TASK</span>
              <select
                value={selectedTaskId ?? ''}
                onChange={(event) => selectTask(event.target.value)}
              >
                {state.taskOrder.map((taskId) => (
                  <option key={taskId} value={taskId}>
                    {shortId(taskId)}
                  </option>
                ))}
              </select>
            </label>
          ) : null}

          <label className="inline-field">
            <span>WINDOW</span>
            <select
              value={explicitAuthority ?? ''}
              disabled={windows.length === 0}
              onChange={(event) =>
                selectAuthorityWindow(event.target.value || null)
              }
            >
              <option value="">跟随权威窗口</option>
              {windows.map((window) => (
                <option key={window.branchId} value={window.branchId}>
                  {window.branchId === current?.branchId
                    ? `当前权威 · ${shortId(window.branchId)}`
                    : `${shortId(window.branchId)} · ${statusLabel(window.status)}`}
                </option>
              ))}
            </select>
          </label>

          {selected && explicitAuthority ? (
            <div className="window-identity">
              <BranchBadges role={selected.role} status={selected.status} />
              <span className="readonly-note">只读</span>
            </div>
          ) : null}
        </div>
      ) : null}

      {conflicts.length > 0 && (
        <section aria-label="Writeback conflicts">
          <ul>{conflicts.map((conflict) => (
            <li key={conflict.path}>{conflict.path} · {conflict.reason}</li>
          ))}</ul>
          {(['overwrite', 'skip', 'discard'] as const).map((resolution) => (
            <button key={resolution} type="button" disabled={busy || !connected ||
              (resolution === 'overwrite' && conflicts.some((conflict) => !conflict.overwritable))}
              onClick={async () => {
                if (!activeRunId) return
                setBusy(true)
                setRequestError(null)
                try {
                  await sendRunRequest(activeRunId, { action: 'resolve_materialization', resolution })
                } catch (error) {
                  setRequestError(error instanceof Error ? error.message : String(error))
                } finally {
                  setBusy(false)
                }
              }}>
              {resolution[0].toUpperCase() + resolution.slice(1)}
            </button>
          ))}
        </section>
      )}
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
          <p className="muted">loading session…</p>
        </div>
      ) : selected ? (
        <ConversationView
          entry={conversation}
          variant="main"
          pendingMessages={isCurrent ? pendingMessages : []}
          activity={isCurrent ? activity : null}
          emptyText={isCurrent ? '' : '无消息'}
        />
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
              {matchedCommands.map((command) => (
                <button
                  key={`${command.source}:${command.name}`}
                  type="button"
                  disabled={!canSend}
                  onClick={() => void submit(`/${command.name}`)}
                >
                  <code>/{command.name}</code>
                  {command.description ? <span>{command.description}</span> : null}
                </button>
              ))}
            </div>
          ) : null}

          {requestError ? <div className="composer-error">{requestError}</div> : null}

          {explicitAuthority ? (
            <div className="composer-hint">分支窗口只读，切回“跟随权威窗口”可继续对话</div>
          ) : isDormant && !activeRunResumable ? (
            <div className="composer-hint">该运行缺少可恢复的会话记录，仅支持只读回看</div>
          ) : !isDormant && !connected ? (
            <div className="composer-hint">control plane 未连接，输入暂不可用。</div>
          ) : !isDormant && !ready ? (
            <div className="composer-hint">等待 control plane 就绪…</div>
          ) : null}

          <div className="composer-box">
            <span className="composer-prompt-chevron" aria-hidden="true">&gt;</span>
            <textarea
              ref={textarea}
              rows={1}
              value={prompt}
              disabled={!canSend}
              placeholder={
                explicitAuthority
                  ? '分支窗口只读'
                  : isDormant && activeRunResumable
                    ? 'Resume session or steer execution…'
                    : isDormant
                      ? '只读'
                      : 'Send prompt or steer execution…'
              }
              aria-label="消息"
              onChange={(event) => setPrompt(event.target.value)}
              onKeyDown={(event) => {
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
