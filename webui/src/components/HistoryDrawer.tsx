import { useEffect, useMemo, useState } from 'react'
import { Folder, GitBranch, History, Plus, RefreshCw, Search, X } from 'lucide-react'
import { shortId } from '../format'
import { useAppStore } from '../store'
import type { HistoryRunSummary } from '../types'

function formatRunTime(ms: number | null): string {
  if (ms === null || !Number.isFinite(ms)) return '时间未知'
  const date = new Date(ms)
  const now = new Date()
  const hh = String(date.getHours()).padStart(2, '0')
  const mm = String(date.getMinutes()).padStart(2, '0')
  const sameYear = date.getFullYear() === now.getFullYear()
  const sameDay =
    sameYear &&
    date.getMonth() === now.getMonth() &&
    date.getDate() === now.getDate()
  if (sameDay) return `今天 ${hh}:${mm}`
  const month = String(date.getMonth() + 1).padStart(2, '0')
  const day = String(date.getDate()).padStart(2, '0')
  return sameYear
    ? `${month}-${day} ${hh}:${mm}`
    : `${date.getFullYear()}-${month}-${day}`
}

function workspaceName(path: string | null): string | null {
  if (!path) return null
  const parts = path.split(/[\\/]/).filter(Boolean)
  return parts.at(-1) ?? path
}

function taskStatusLabel(status: string | null): string | null {
  switch (status) {
    case 'succeeded':
      return '完成'
    case 'failed':
      return '失败'
    case 'cancelled':
      return '已取消'
    case 'running':
      return '运行中'
    default:
      return null
  }
}

function runTitle(run: HistoryRunSummary): string {
  const titled = run.tasks.find((task) => task.title)?.title
  if (titled) return titled
  return run.active ? '新对话' : shortId(run.run_id)
}

function runCounts(run: HistoryRunSummary): { branches: number; hits: number } {
  let branches = 0
  let hits = 0
  for (const task of run.tasks) {
    branches += task.branch_count
    hits += task.hit_count
  }
  return { branches, hits }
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

  const [query, setQuery] = useState('')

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

  const filtered = useMemo(() => {
    const trimmed = query.trim().toLowerCase()
    if (!trimmed) return runs
    return runs.filter((run) => {
      if (run.run_id.toLowerCase().includes(trimmed)) return true
      if (run.workspace_path?.toLowerCase().includes(trimmed)) return true
      if (run.policy_name?.toLowerCase().includes(trimmed)) return true
      return run.tasks.some(
        (task) =>
          task.task_id.toLowerCase().includes(trimmed) ||
          (task.title?.toLowerCase().includes(trimmed) ?? false),
      )
    })
  }, [runs, query])

  return (
    <aside className="history-drawer" id="history-drawer" aria-label="会话列表">
      <header className="history-drawer-header">
        <div className="history-drawer-title">
          <History size={15} />
          <h2>会话</h2>
        </div>
        <div className="history-drawer-actions">
          <button
            type="button"
            className="history-new-btn"
            disabled={creatingRun}
            onClick={() => void createNewRun()}
            title="新建对话"
          >
            <Plus size={13} />
            <span>{creatingRun ? '创建中…' : '新建'}</span>
          </button>
          <button
            type="button"
            className="icon-button"
            onClick={() => void refreshRuns()}
            disabled={historyLoading}
            aria-label="刷新会话列表"
            title="刷新"
          >
            <RefreshCw size={14} className={historyLoading ? 'spin' : undefined} />
          </button>
          <button
            type="button"
            className="icon-button"
            onClick={() => setHistoryOpen(false)}
            aria-label="关闭会话列表"
            title="关闭 (Esc)"
          >
            <X size={15} />
          </button>
        </div>
      </header>

      {runs.length > 4 ? (
        <div className="history-search">
          <Search size={13} className="history-search-icon" aria-hidden="true" />
          <input
            type="search"
            value={query}
            placeholder="筛选会话、任务或目录…"
            aria-label="筛选会话"
            onChange={(event) => setQuery(event.target.value)}
          />
        </div>
      ) : null}

      <div className="history-list" role="list">
        {historyError ? (
          <div className="history-empty history-empty-error" role="alert">
            <span>{historyError}</span>
            <button
              type="button"
              className="toolbar-chip"
              onClick={() => void refreshRuns()}
            >
              重试
            </button>
          </div>
        ) : historyLoading && runs.length === 0 ? (
          <div className="history-empty">读取会话列表…</div>
        ) : filtered.length === 0 ? (
          <div className="history-empty">
            {query.trim() ? '没有匹配的会话' : '暂无会话记录'}
          </div>
        ) : (
          filtered.map((run) => {
            const isSelected = activeRunId === run.run_id
            const workspace = workspaceName(run.workspace_path)
            const counts = runCounts(run)
            const singleStatus =
              run.tasks.length === 1 ? taskStatusLabel(run.tasks[0].status) : null

            return (
              <div
                key={run.run_id}
                className={`history-run-group${isSelected ? ' active' : ''}`}
                role="listitem"
              >
                <button
                  type="button"
                  className={`history-run-item${isSelected ? ' active' : ''}`}
                  onClick={() => void selectRun(run.run_id)}
                  title={`${run.run_id}${run.workspace_path ? `\n${run.workspace_path}` : ''}`}
                >
                  <div className="history-run-head">
                    <span className="history-run-title">
                      {run.running ? (
                        <span className="history-live-dot running" aria-hidden="true" />
                      ) : run.active ? (
                        <span className="history-live-dot" aria-hidden="true" />
                      ) : null}
                      <span>{runTitle(run)}</span>
                    </span>
                    <span className="history-run-time">
                      {formatRunTime(run.updated_at_ms)}
                    </span>
                  </div>

                  <div className="history-run-meta">
                    {run.running ? (
                      <span className="history-tag history-tag-running">运行中</span>
                    ) : run.active ? (
                      <span className="history-tag history-tag-live">活跃</span>
                    ) : singleStatus ? (
                      <span className="history-tag">{singleStatus}</span>
                    ) : null}
                    {workspace ? (
                      <span className="history-meta-item" title={run.workspace_path ?? undefined}>
                        <Folder size={11} />
                        <span>{workspace}</span>
                      </span>
                    ) : null}
                    {counts.branches > 0 ? (
                      <span className="history-meta-item">
                        <GitBranch size={11} />
                        <span>
                          {counts.branches} 分支
                          {counts.hits > 0 ? ` · ${counts.hits} 命中` : ''}
                        </span>
                      </span>
                    ) : null}
                  </div>
                </button>

                {run.tasks.length > 1 ? (
                  <div className="history-task-sublist">
                    {run.tasks.map((task) => {
                      const isActiveTask =
                        isSelected && selectedTaskId === task.task_id
                      const statusText = taskStatusLabel(task.status)
                      return (
                        <button
                          key={task.task_id}
                          type="button"
                          className={`history-task-item${isActiveTask ? ' active' : ''}`}
                          onClick={() => void selectRun(run.run_id, task.task_id)}
                          title={task.title ?? task.task_id}
                        >
                          <span className="history-task-title">
                            {task.title ?? shortId(task.task_id)}
                          </span>
                          <span className="history-task-meta">
                            {statusText ? `${statusText} · ` : ''}
                            {task.branch_count} 分支
                          </span>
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
