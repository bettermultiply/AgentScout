import { useEffect, useMemo, useRef, useState } from 'react'
import {
  ArrowUp,
  ChevronDown,
  PanelRight,
  Power,
  SlidersHorizontal,
  Square,
} from 'lucide-react'
import { sendRequest } from '../api'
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
      return '读取状态…'
    case 'connecting':
      return '正在连接…'
    case 'open':
      return '已连接'
    case 'reconnecting':
      return '正在重连…'
    case 'closed':
      return 'control plane 已断开'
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
  if (!model) return '模型设置'
  const parts = model.split('/')
  return parts.length > 1 ? parts[parts.length - 1] : model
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
      <span className={`badge badge-status-${status}`}>{statusLabel(status)}</span>
    </span>
  )
}

export function ChatPane() {
  const state = useAppStore((store) => store.state)
  const uiPrompts = useAppStore((store) => store.uiPrompts)
  const agentCommands = useAppStore((store) => store.agentCommands)
  const notification = useAppStore((store) => store.notification)
  const selectedTaskId = useAppStore((store) => store.selectedTaskId)
  const explicitAuthority = useAppStore((store) => store.selectedAuthorityBranchId)
  const connection = useAppStore((store) => store.connection)
  const panelOpen = useAppStore((store) => store.panelOpen)
  const setPanelOpen = useAppStore((store) => store.setPanelOpen)
  const selectTask = useAppStore((store) => store.selectTask)
  const selectAuthorityWindow = useAppStore((store) => store.selectAuthorityWindow)
  const error = useAppStore((store) => store.error)
  const dismissError = useAppStore((store) => store.dismissError)
  const resync = useAppStore((store) => store.resync)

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
  const ready = state.runStatus?.ready ?? false
  const running = Boolean(state.runStatus?.running)
  const isCurrent = Boolean(
    selected && current && selected.branchId === current.branchId,
  )
  const canSend = Boolean(selected && isCurrent && connected && ready && !busy)
  const notice = state.runStatus?.notice ?? ''
  const activeModel = selected?.modelUsages.at(-1)?.model ?? null
  const pendingAction = selected?.latestAction
  const lastActionStarted = selected?.lastActionStarted
  const elapsedSeconds = lastActionStarted
    ? Math.max(0, Math.floor((nowMs - lastActionStarted.timestamp_ms) / 1000))
    : null
  const lastModelOutcome = selected?.lastModelFinished ?? null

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
    el.style.height = `${Math.min(el.scrollHeight, 200)}px`
  }, [prompt])

  const activity = running
    ? lastModelOutcome &&
      ['failed', 'timed_out'].includes(lastModelOutcome.status) &&
      (!pendingAction || lastModelOutcome.sequence > pendingAction.sequence)
      ? `上次模型请求失败，Agent 正在重试或等待恢复 · ${elapsedSeconds ?? 0}s`
      : pendingAction?.action_kind === 'tool_execution'
        ? `正在运行 ${pendingAction.name} · ${Math.max(0, Math.floor((nowMs - pendingAction.timestamp_ms) / 1000))}s`
        : pendingAction?.action_kind === 'model_inference'
          ? `模型思考与生成中 · ${Math.max(0, Math.floor((nowMs - pendingAction.timestamp_ms) / 1000))}s`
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
      }, Math.max(0, sentAt + 15_000 - Date.now()))
    })
    return () => timers.forEach((timer) => window.clearTimeout(timer))
  }, [pendingMessages])

  useEffect(() => {
    if (!requestError) return
    const timer = window.setTimeout(() => setRequestError(null), 6000)
    return () => window.clearTimeout(timer)
  }, [requestError])

  async function submit(text = prompt) {
    if (!text.trim() || !canSend) return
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
      await sendRequest({ action: 'prompt', prompt: text })
      setPrompt('')
      textarea.current?.focus()
    } catch (failure) {
      setPendingMessages((messages) => messages.filter((message) => message !== pending))
      setRequestError(failure instanceof Error ? failure.message : String(failure))
    } finally {
      setBusy(false)
    }
  }

  async function interrupt() {
    setRequestError(null)
    try {
      await sendRequest({ action: 'interrupt' })
    } catch (failure) {
      setRequestError(failure instanceof Error ? failure.message : String(failure))
    }
  }

  async function shutdown() {
    setSettingsOpen(false)
    if (!window.confirm('结束这次运行？')) return
    setRequestError(null)
    try {
      await sendRequest({ action: 'shutdown' })
    } catch (failure) {
      setRequestError(failure instanceof Error ? failure.message : String(failure))
    }
  }

  async function applyModelSwitch() {
    if (!connected || !model.trim()) return
    setRequestError(null)
    try {
      await sendRequest({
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
    isCurrent && prompt.startsWith('/') && agentCommands
      ? agentCommands.commands.filter((command) =>
          `/${command.name}`.startsWith(prompt),
        )
      : []

  return (
    <section className="chat-pane" aria-label="权威对话">
      <header className="chat-header">
        <div className="brand">
          <span className="brand-mark" aria-hidden="true">
            A
          </span>
          <strong className="brand-name">AScout</strong>
          <span
            className={`connection connection-${connection}`}
            role="status"
            title={connectionLabel(connection)}
          >
            <span className="connection-dot" aria-hidden="true" />
            {connection !== 'open' ? (
              <span className="connection-text">{connectionLabel(connection)}</span>
            ) : null}
          </span>
        </div>

        <div className="header-actions">
          <div className="settings-anchor" ref={popoverRef}>
            <button
              type="button"
              className={`header-pill${settingsOpen ? ' active' : ''}`}
              aria-expanded={settingsOpen}
              onClick={() => setSettingsOpen((open) => !open)}
              title={activeModel ? `当前模型：${activeModel}` : '模型与运行设置'}
            >
              <SlidersHorizontal size={13} />
              <span className="header-pill-label">{shortModelName(activeModel)}</span>
              <ChevronDown size={12} />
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
                    <Power size={13} />
                    <span>结束运行</span>
                  </button>
                </div>
              </div>
            ) : null}
          </div>

          <button
            type="button"
            className={`header-pill${panelOpen ? ' active' : ''}`}
            aria-expanded={panelOpen}
            aria-controls="speculation-panel"
            title={panelOpen ? '隐藏投机树面板' : '显示投机树面板'}
            onClick={() => setPanelOpen(!panelOpen)}
          >
            <PanelRight size={14} />
            <span>投机树</span>
          </button>
        </div>
      </header>

      {showContextBar ? (
        <div className="window-bar">
          {state.taskOrder.length > 1 ? (
            <label className="inline-field">
              <span>任务</span>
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
            <span>窗口</span>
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
              {!isCurrent ? <span className="readonly-note">只读回看</span> : null}
            </div>
          ) : null}
        </div>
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

      {selected ? (
        <ConversationView
          entry={conversation}
          variant="main"
          pendingMessages={isCurrent ? pendingMessages : []}
          activity={isCurrent ? activity : null}
          emptyText={
            isCurrent
              ? ''
              : '无消息'
          }
        />
      ) : (
        <div className="empty-chat">
          <div className="empty-chat-mark" aria-hidden="true">
            A
          </div>
          <h2>等待任务</h2>
        </div>
      )}

      <footer className="composer">
        <div className="composer-inner">
          {isCurrent &&
            Object.values(uiPrompts)
              .filter((item) => item.branch_id === current?.branchId)
              .map((item) => (
                <AgentPrompt key={item.prompt_id} prompt={item} connected={connected} />
              ))}

          {isCurrent && notification && notification.branch_id === current?.branchId ? (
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

          {!isCurrent && selected ? (
            <div className="composer-hint">
              历史窗口只读
            </div>
          ) : !connected ? (
            <div className="composer-hint">control plane 未连接，输入暂不可用。</div>
          ) : !ready ? (
            <div className="composer-hint">等待 control plane 就绪…</div>
          ) : null}

          <div className="composer-box">
            <textarea
              ref={textarea}
              rows={1}
              value={prompt}
              disabled={!canSend}
              placeholder={
                isCurrent ? '输入消息…' : '只读'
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
                  <Square size={13} fill="currentColor" />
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
                <ArrowUp size={16} />
              </button>
            </div>
          </div>

        </div>
      </footer>
    </section>
  )
}
