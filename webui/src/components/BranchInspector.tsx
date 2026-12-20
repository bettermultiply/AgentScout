import { useEffect, useMemo, useRef, useState } from 'react'
import {
  actionStatusLabel,
  authorityStateLabel,
  chanceStageLabel,
  cleanupStateLabel,
  isBlockedStatus,
  latestModel,
  roleLabel,
  runtimeStateLabel,
  statusLabel,
  type BranchState,
  type ChanceState,
  type TaskState,
} from '../fold'
import {
  formatCost,
  formatDuration,
  formatJson,
  formatSignedDuration,
  formatSignedMoney,
  formatTokens,
  shortId,
} from '../format'
import { computeRunStats } from '../stats'
import { toolName } from '../tree'
import { type DetailAnchor } from '../store'
import type { ModelUsageEvent, SettlementEvent, ToolFinishedEvent } from '../types'
import { useConversation } from '../useConversation'
import { ConversationView } from './ConversationView'
import { findBranchAdoptions } from './SchematicTree'

type InspectorTab = 'calls' | 'stream' | 'runtime'

type TimelineItem =
  | { kind: 'settlement'; sequence: number; event: SettlementEvent }
  | { kind: 'model'; sequence: number; event: ModelUsageEvent }
  | { kind: 'tool'; sequence: number; event: ToolFinishedEvent }

function semanticDotColor(branch: BranchState): string {
  if (branch.role === 'authority' || branch.status === 'promoted') return 'var(--state-committed)'
  if (isBlockedStatus(branch.status)) return 'var(--state-denied)'
  if (branch.status === 'discarded') return 'var(--state-pruned)'
  return 'var(--state-speculative)'
}

export function BranchInspector({
  task,
  branch,
  chance,
  anchor,
}: {
  task: TaskState
  branch: BranchState
  chance: ChanceState | null
  anchor: DetailAnchor | null
}) {
  const [tab, setTab] = useState<InspectorTab>('calls')
  const conversation = useConversation(branch.branchId, tab === 'stream')
  const bodyRef = useRef<HTMLDivElement>(null)
  const highlighted = useMemo(() => new Set(anchor?.sequences ?? []), [anchor])

  useEffect(() => {
    if (anchor) setTab('calls')
  }, [anchor])

  const runStats = useMemo(() => computeRunStats(task), [task])
  const model = latestModel(branch)
  const adoptions = useMemo(
    () => findBranchAdoptions(task).get(branch.branchId) ?? [],
    [task, branch.branchId],
  )

  const branchLatencyMs = useMemo(() => {
    let sum = 0
    let known = false
    for (const m of branch.modelUsages) {
      if (m.duration_ms !== null) { sum += m.duration_ms; known = true }
    }
    for (const t of branch.tools) {
      if (t.duration_ms !== null) { sum += t.duration_ms; known = true }
    }
    return known ? sum : null
  }, [branch])

  const timeline = useMemo<TimelineItem[]>(() => {
    const items: TimelineItem[] = [
      ...branch.settlements.map((event) => ({ kind: 'settlement' as const, sequence: event.sequence, event })),
      ...branch.modelUsages.map((event) => ({ kind: 'model' as const, sequence: event.sequence, event })),
      ...branch.tools.map((event) => ({ kind: 'tool' as const, sequence: event.sequence, event })),
    ]
    items.sort((a, b) => a.sequence - b.sequence)
    return items
  }, [branch.settlements, branch.modelUsages, branch.tools])

  const primaryMoney = runStats.money[0] ?? null
  const hasTaskTime = runStats.time.measured !== null || runStats.time.estimated !== null
  const hasMoneyDelta = Boolean(
    primaryMoney && (primaryMoney.measured !== null || primaryMoney.estimated !== null),
  )

  return (
    <div className="inspector-root">
      {/* 2x2 Hairline Key-Value Strip: explicit branch-level vs task-level scope */}
      <div className="inspector-kv-grid">
        <div className="inspector-kv-cell" title="当前选中分支的角色与状态">
          <span className="inspector-kv-k">分支状态</span>
          <span className="inspector-kv-v">
            <span className="runs-dot" style={{ backgroundColor: semanticDotColor(branch) }} />
            <span className="truncate">{roleLabel(branch.role)} · {statusLabel(branch.status)}</span>
          </span>
        </div>

        <div className="inspector-kv-cell" title="当前选中分支的模型与工具累计耗时">
          <span className="inspector-kv-k">分支耗时</span>
          <span className="inspector-kv-v">
            <span>{branchLatencyMs !== null ? formatDuration(branchLatencyMs) : '—'}</span>
          </span>
        </div>

        <div className="inspector-kv-cell" title="当前任务投机执行的累计净时间收益（精确与估计严格分开）">
          <span className="inspector-kv-k">任务净省时</span>
          <span className="inspector-kv-v">
            {hasTaskTime ? (
              <>
                {runStats.time.measured !== null ? (
                  <span className={runStats.time.measured >= 0 ? 'val-positive' : 'val-negative'} title="精确净时间收益">
                    {formatSignedDuration(runStats.time.measured)}
                  </span>
                ) : null}
                {runStats.time.estimated !== null ? (
                  <span className={runStats.time.estimated >= 0 ? 'val-positive' : 'val-negative'} title="估计净时间收益">
                    ~{formatSignedDuration(runStats.time.estimated)}
                  </span>
                ) : null}
              </>
            ) : (
              <span className="muted">—</span>
            )}
          </span>
        </div>

        <div className="inspector-kv-cell" title="当前任务累计费用、Token 与投机成本变化">
          <span className="inspector-kv-k">任务费用</span>
          <span className="inspector-kv-v">
            <span>{runStats.cost.value !== null ? formatCost(runStats.cost.value) : '—'}</span>
            {runStats.tokens.value !== null ? (
              <span className="inspector-kv-sub">{formatTokens(runStats.tokens.value)} tok</span>
            ) : null}
            {hasMoneyDelta && primaryMoney ? (
              <>
                {primaryMoney.measured !== null ? (
                  <span className={primaryMoney.measured >= 0 ? 'val-positive' : 'val-negative'} title="投机精确成本变化">
                    ({formatSignedMoney(primaryMoney.measured, primaryMoney.currency)})
                  </span>
                ) : null}
                {primaryMoney.estimated !== null ? (
                  <span className={primaryMoney.estimated >= 0 ? 'val-positive' : 'val-negative'} title="投机估计成本变化">
                    (~{formatSignedMoney(primaryMoney.estimated, primaryMoney.currency)})
                  </span>
                ) : null}
              </>
            ) : null}
          </span>
        </div>
      </div>

      {/* Minimalist Underline Tabs */}
      <div className="inspector-tabs">
        <button
          type="button"
          className={`inspector-tab${tab === 'calls' ? ' active' : ''}`}
          onClick={() => setTab('calls')}
        >
          调用
        </button>
        <button
          type="button"
          className={`inspector-tab${tab === 'stream' ? ' active' : ''}`}
          onClick={() => setTab('stream')}
        >
          对话
        </button>
        <button
          type="button"
          className={`inspector-tab${tab === 'runtime' ? ' active' : ''}`}
          onClick={() => setTab('runtime')}
        >
          环境
        </button>
      </div>

      {/* Clean Monospace Scrollable Body */}
      <div className="inspector-body" ref={bodyRef}>
        {tab === 'calls' ? (
          <div className="inspector-log">
            {timeline.map((item) => {
              if (item.kind === 'settlement') {
                const s = item.event
                const timeParts: string[] = []
                if (s.time_ms.measured !== null) timeParts.push(formatSignedDuration(s.time_ms.measured))
                if (s.time_ms.estimated !== null) timeParts.push(`~${formatSignedDuration(s.time_ms.estimated)}`)
                const moneyParts: string[] = []
                if (s.money.measured !== null) moneyParts.push(formatSignedMoney(s.money.measured, s.currency ?? 'USD'))
                if (s.money.estimated !== null) moneyParts.push(`~${formatSignedMoney(s.money.estimated, s.currency ?? 'USD')}`)
                return (
                  <div key={`settle-${s.sequence}`} className="log-line">
                    <span className={s.hit ? 'val-positive' : 'val-negative'}>
                      {s.hit ? '[命中]' : '[未命中]'}
                    </span>
                    {s.disposition && s.disposition !== 'Promote' && s.disposition !== 'Discard' ? (
                      <span className="text-muted"> {s.disposition}</span>
                    ) : null}{' '}
                    <span className="text-secondary">
                      耗时 {timeParts.length > 0 ? timeParts.join(' / ') : '—'}
                      {'  '}费用 {moneyParts.length > 0 ? moneyParts.join(' / ') : '—'}
                      {s.validation_duration_ms != null ? `  校验 ${formatDuration(s.validation_duration_ms)}` : ''}
                    </span>
                  </div>
                )
              }
              if (item.kind === 'model') {
                const u = item.event
                return (
                  <div
                    key={`m-${u.sequence}`}
                    className={`log-line${highlighted.has(u.sequence) ? ' log-line-active' : ''}`}
                  >
                    <span className="log-kind-llm">LLM</span>{' '}
                    <span className="text-primary">{u.model.split('/').at(-1)}</span>{' '}
                    <span className="text-muted">
                      {u.total_tokens !== null ? `${formatTokens(u.total_tokens)} tok` : ''}
                      {u.cost !== null ? ` · ${formatCost(u.cost)}` : ''}
                      {u.duration_ms !== null ? ` · ${formatDuration(u.duration_ms)}` : ''}
                    </span>
                  </div>
                )
              }
              const t = item.event
              return (
                <div
                  key={`t-${t.sequence}`}
                  className={`log-line${highlighted.has(t.sequence) ? ' log-line-active' : ''}`}
                >
                  <span className="text-muted">TOOL</span>{' '}
                  <span className="text-primary">{toolName(t)}</span>{' '}
                  <span className={t.status === 'succeeded' ? 'val-positive' : 'val-negative'}>
                    {actionStatusLabel(t.status)}
                  </span>
                  {t.duration_ms !== null ? (
                    <span className="text-muted"> · {formatDuration(t.duration_ms)}</span>
                  ) : null}
                </div>
              )
            })}

            {timeline.length === 0 ? (
              <span className="text-muted">暂无调用记录</span>
            ) : null}
          </div>
        ) : tab === 'stream' ? (
          <div className="inspector-conversation">
            <ConversationView
              entry={conversation}
              variant="detail"
              emptyText="该分支暂无对话消息"
            />
          </div>
        ) : (
          <div className="inspector-log">
            {model ? (
              <div className="log-line">
                <span className="text-muted">模型       </span>
                <span className="text-primary">{model}</span>
              </div>
            ) : null}
            {chance ? (
              <div className="log-line">
                <span className="text-muted">投机点     </span>
                <span className="text-primary">
                  {shortId(chance.chanceId)} ({chanceStageLabel(chance.stage)} · {authorityStateLabel(chance.authorityState)})
                </span>
              </div>
            ) : null}
            {adoptions.length > 0 ? (
              <div className="log-line">
                <span className="text-muted">采纳       </span>
                <span className="val-spec">
                  → {adoptions.map((a) => `${shortId(a.chanceId)} (${a.toolName})`).join(', ')}
                </span>
              </div>
            ) : null}
            {branch.cleanupState !== 'not_needed' ? (
              <div className="log-line">
                <span className="text-muted">清理       </span>
                <span className="text-secondary">{cleanupStateLabel(branch.cleanupState)}</span>
              </div>
            ) : null}
            {branch.environment ? (
              <>
                <div className="log-line">
                  <span className="text-muted">运行环境   </span>
                  <span className="text-primary">
                    {runtimeStateLabel(branch.environment.state)}
                    {branch.environment.independentInstance !== null
                      ? branch.environment.independentInstance ? ' · 独立隔离' : ' · 共享'
                      : ''}
                  </span>
                </div>
                {Object.keys(branch.environment.configuration).length > 0 ? (
                  <pre className="log-pre">{formatJson(branch.environment.configuration)}</pre>
                ) : null}
              </>
            ) : (
              <div className="log-line text-muted">暂无运行环境信息</div>
            )}
          </div>
        )}
      </div>
    </div>
  )
}
