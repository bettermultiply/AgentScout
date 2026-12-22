import { useEffect, useMemo, useRef, useState } from 'react'
import { Plus, RefreshCw, X } from 'lucide-react'
import { shortId } from '../format'
import { useAppStore } from '../store'
import type { HistoryRunSummary } from '../types'

function formatRelativeTime(ms: number | null): string {
  if (ms === null || !Number.isFinite(ms)) return '—'
  const diffSec = Math.max(0, Math.floor((Date.now() - ms) / 1000))
  if (diffSec < 60) return '刚刚'
  const diffMin = Math.floor(diffSec / 60)
  if (diffMin < 60) return `${diffMin} 分钟前`
  const diffHr = Math.floor(diffMin / 60)
  if (diffHr < 24) return `${diffHr} 小时前`
  const diffDay = Math.floor(diffHr / 24)
  if (diffDay < 30) return `${diffDay} 天前`
  const date = new Date(ms)
  return `${String(date.getMonth() + 1).padStart(2, '0')}-${String(date.getDate()).padStart(2, '0')}`
}

function runTitle(run: HistoryRunSummary): string {
  const titled = run.tasks.find((task) => task.title)?.title
  if (titled) return titled
  return run.active ? '新会话' : shortId(run.run_id)
}

function runStatusDotColor(run: HistoryRunSummary): string {
  if (run.running) return 'var(--state-speculative)'
  const lastStatus = run.tasks.at(-1)?.status
  if (lastStatus === 'failed') return 'var(--state-denied)'
  if (run.active || lastStatus === 'succeeded') return 'var(--state-committed)'
  return 'var(--state-pruned)'
}

export function HistoryDrawer() {
  const runs = useAppStore((store) => store.runs)
  const historyLoading = useAppStore((store) => store.historyLoading)
  const historyError = useAppStore((store) => store.historyError)
  const activeRunId = useAppStore((store) => store.activeRunId)
  const selectedTaskId = useAppStore((store) => store.selectedTaskId)
  const creatingRun = useAppStore((store) => store.creatingRun)
  const setHistoryOpen = useAppStore((store) => store.setHistoryOpen)
  const refreshRuns = useAppStore((store) => store.refreshRuns)
  const selectRun = useAppStore((store) => store.selectRun)
  const createNewRun = useAppStore((store) => store.createNewRun)

  const policies = useAppStore((store) => store.policies)
  const defaultPolicy = useAppStore((store) => store.defaultPolicy)
  const policiesLoading = useAppStore((store) => store.policiesLoading)
  const policiesError = useAppStore((store) => store.policiesError)
  const fetchPolicies = useAppStore((store) => store.fetchPolicies)
  const creationError = useAppStore((store) => store.error)
  const [newRunOpen, setNewRunOpen] = useState(false)
  const [policy, setPolicy] = useState('')
  const [workspace, setWorkspace] = useState('')
  const [query, setQuery] = useState('')
  const formRef = useRef<HTMLFormElement>(null)
  const toggleRef = useRef<HTMLButtonElement>(null)

  useEffect(() => {
    if (newRunOpen) setPolicy(defaultPolicy)
  }, [defaultPolicy, newRunOpen])

  useEffect(() => {
    const timer = window.setInterval(() => {
      void refreshRuns()
    }, 4000)
    return () => window.clearInterval(timer)
  }, [refreshRuns])

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') return
      const target = event.target
      if (
        target instanceof HTMLElement &&
        (target.tagName === 'TEXTAREA' ||
          target.tagName === 'INPUT' ||
          target.tagName === 'SELECT')
      ) {
        return
      }
      setHistoryOpen(false)
    }
    window.addEventListener('keydown', onKeyDown)
    return () => window.removeEventListener('keydown', onKeyDown)
  }, [setHistoryOpen])

  useEffect(() => {
    if (!newRunOpen) return
    const onPointerDown = (event: MouseEvent) => {
      const target = event.target as Node
      if (formRef.current && formRef.current.contains(target)) return
      if (toggleRef.current && toggleRef.current.contains(target)) return
      setNewRunOpen(false)
    }
    document.addEventListener('mousedown', onPointerDown)
    return () => document.removeEventListener('mousedown', onPointerDown)
  }, [newRunOpen])

  const filtered = useMemo(() => {
    const trimmed = query.trim().toLowerCase()
    if (!trimmed) return runs
    return runs.filter((run) => {
      if (run.run_id.toLowerCase().includes(trimmed)) return true
      if (run.workspace_path?.toLowerCase().includes(trimmed)) return true
      return run.tasks.some(
        (task) =>
          task.task_id.toLowerCase().includes(trimmed) ||
          (task.title?.toLowerCase().includes(trimmed) ?? false),
      )
    })
  }, [runs, query])

  return (
    <aside className="runs-drawer" id="history-drawer" aria-label="会话列表">
      <header className="runs-drawer-header">
        <div className="runs-drawer-label">
          <span>会话</span>
          <span className="runs-count">{runs.length}</span>
        </div>
        <div className="runs-drawer-actions">
          <button
            type="button"
            className="runs-icon-btn"
            disabled={creatingRun}
            ref={toggleRef}
            onClick={() => {
              setNewRunOpen(!newRunOpen)
              if (!newRunOpen) void fetchPolicies()
            }}
            aria-expanded={newRunOpen}
            aria-controls="new-run-form"
            aria-label="新建会话"
            title="新建会话"
          >
            <Plus size={13} />
          </button>
          <button
            type="button"
            className="runs-icon-btn"
            onClick={() => void refreshRuns()}
            disabled={historyLoading}
            aria-label="刷新会话列表"
            title="刷新"
          >
            <RefreshCw size={12} className={historyLoading ? 'spin' : undefined} />
          </button>
        </div>
      </header>

      {newRunOpen ? (
        <form
          id="new-run-form"
          className="new-run-form"
          ref={formRef}
          onSubmit={(event) => {
            event.preventDefault()
            void createNewRun({ policy, workspace: workspace.trim() || undefined }).then(() => {
              if (!useAppStore.getState().error) setNewRunOpen(false)
            })
          }}
        >
          <div className="new-run-form-header">
            <span className="new-run-form-title">新建会话</span>
            <button
              type="button"
              className="runs-icon-btn"
              onClick={() => setNewRunOpen(false)}
              aria-label="取消"
              title="取消"
            >
              <X size={13} />
            </button>
          </div>
          <label className="popover-field">
            <span>Policy</span>
            <select
              value={policy}
              onChange={(event) => setPolicy(event.target.value)}
              disabled={policiesLoading || creatingRun}
              required
            >
              <option value="" disabled>{policiesLoading ? '加载中…' : '选择 Policy'}</option>
              {policies.map((name) => <option key={name} value={name}>{name}</option>)}
            </select>
          </label>
          <label className="popover-field">
            <span>Workspace（可选）</span>
            <input
              value={workspace}
              onChange={(event) => setWorkspace(event.target.value)}
              placeholder="默认工作目录"
              disabled={creatingRun}
            />
          </label>
          {policiesError ? (
            <div className="popover-hint" role="alert">
              {policiesError}
              <button type="button" className="micro-btn" onClick={() => void fetchPolicies()}>重试</button>
            </div>
          ) : null}
          {creationError ? <div className="popover-hint" role="alert">{creationError}</div> : null}
          <button
            type="submit"
            className="popover-primary-btn"
            disabled={creatingRun || policiesLoading || !!policiesError || !policies.includes(policy)}
          >
            {creatingRun ? '创建中…' : '创建'}
          </button>
        </form>
      ) : null}

      {runs.length > 4 ? (
        <div className="runs-search">
          <input
            type="search"
            value={query}
            placeholder="筛选会话…"
            aria-label="筛选会话"
            onChange={(event) => setQuery(event.target.value)}
          />
        </div>
      ) : null}

      <div className="runs-list" role="list">
        {historyError ? (
          <div className="runs-empty runs-empty-error" role="alert">
            <span>{historyError}</span>
            <button type="button" className="micro-btn" onClick={() => void refreshRuns()}>
              重试
            </button>
          </div>
        ) : historyLoading && runs.length === 0 ? (
          <div className="runs-empty">加载中…</div>
        ) : filtered.length === 0 ? (
          <div className="runs-empty">{query.trim() ? '无匹配会话' : '暂无会话'}</div>
        ) : (
          filtered.map((run) => {
            const isSelected = activeRunId === run.run_id
            return (
              <div key={run.run_id} className="runs-group" role="listitem">
                <button
                  type="button"
                  className={`runs-item${isSelected ? ' active' : ''}`}
                  onClick={() => void selectRun(run.run_id)}
                  title={`${run.run_id}${run.workspace_path ? `\n${run.workspace_path}` : ''}`}
                >
                  <div className="runs-item-row1">
                    <span
                      className="runs-dot"
                      style={{ backgroundColor: runStatusDotColor(run) }}
                    />
                    <span className="runs-item-title">{runTitle(run)}</span>
                  </div>
                  <div className="runs-item-row2">
                    <span>{shortId(run.run_id)}</span>
                    <span>{formatRelativeTime(run.updated_at_ms)}</span>
                  </div>
                </button>

                {run.tasks.length > 1 ? (
                  <div className="runs-subtasks">
                    {run.tasks.map((task) => {
                      const isActiveTask = isSelected && selectedTaskId === task.task_id
                      return (
                        <button
                          key={task.task_id}
                          type="button"
                          className={`runs-subtask-item${isActiveTask ? ' active' : ''}`}
                          onClick={() => void selectRun(run.run_id, task.task_id)}
                          title={task.title ?? task.task_id}
                        >
                          <span className="truncate">{task.title ?? shortId(task.task_id)}</span>
                          <span className="runs-subtask-count">{task.branch_count}</span>
                        </button>
                      )
                    })}
                  </div>
                ) : null}
              </div>
            )
          })
        )}
      </div>
    </aside>
  )
}
