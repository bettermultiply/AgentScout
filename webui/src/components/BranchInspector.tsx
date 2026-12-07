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
import { useConversation } from '../useConversation'
import { ConversationView } from './ConversationView'
import { findBranchAdoptions } from './SchematicTree'

type InspectorTab = 'calls' | 'stream' | 'runtime'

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

  const primaryMoney = runStats.money[0] ?? null

  return (
    <div className="inspector-root">
      {/* Prototype-style 2x2 Hairline Key-Value Strip: ONLY Status, Latency, Cost, Cost Delta */}
      <div className="inspector-kv-grid">
        <div className="inspector-kv-cell">
          <span className="inspector-kv-k">STATUS</span>
          <span className="inspector-kv-v">
            <span className="runs-dot" style={{ backgroundColor: semanticDotColor(branch) }} />
            <span className="truncate">{roleLabel(branch.role)} · {statusLabel(branch.status)}</span>
          </span>
        </div>

        <div className="inspector-kv-cell" title="本分支耗时 / 投机累计净时间收益（精确与估计严格分开）">
          <span className="inspector-kv-k">LATENCY</span>
          <span className="inspector-kv-v">
            <span>{branchLatencyMs !== null ? formatDuration(branchLatencyMs) : '—'}</span>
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
          </span>
        </div>

        <div className="inspector-kv-cell" title="任务累计费用与 Token">
          <span className="inspector-kv-k">COST</span>
          <span className="inspector-kv-v">
            <span>{runStats.cost.value !== null ? formatCost(runStats.cost.value) : '—'}</span>
            {runStats.tokens.value !== null ? (
              <span className="inspector-kv-sub">{formatTokens(runStats.tokens.value)} tok</span>
            ) : null}
          </span>
        </div>

        <div className="inspector-kv-cell" title="投机系统带来的成本变化（精确与估计严格分开）">
          <span className="inspector-kv-k">COST Δ</span>
          <span className="inspector-kv-v">
            {primaryMoney && (primaryMoney.measured !== null || primaryMoney.estimated !== null) ? (
              <>
                {primaryMoney.measured !== null ? (
                  <span className={primaryMoney.measured >= 0 ? 'val-positive' : 'val-negative'} title="精确成本变化">
                    {formatSignedMoney(primaryMoney.measured, primaryMoney.currency)}
                  </span>
                ) : null}
                {primaryMoney.estimated !== null ? (
                  <span className={primaryMoney.estimated >= 0 ? 'val-positive' : 'val-negative'} title="估计成本变化">
                    ~{formatSignedMoney(primaryMoney.estimated, primaryMoney.currency)}
                  </span>
                ) : null}
              </>
            ) : (
              <span className="muted">—</span>
            )}
          </span>
        </div>
      </div>

      {/* Prototype-style Minimalist Underline Tabs */}
      <div className="inspector-tabs">
        <button
          type="button"
          className={`inspector-tab${tab === 'calls' ? ' active' : ''}`}
          onClick={() => setTab('calls')}
        >
          Calls
        </button>
        <button
          type="button"
          className={`inspector-tab${tab === 'stream' ? ' active' : ''}`}
          onClick={() => setTab('stream')}
        >
          Stream
        </button>
        <button
          type="button"
          className={`inspector-tab${tab === 'runtime' ? ' active' : ''}`}
          onClick={() => setTab('runtime')}
        >
          Runtime
        </button>
      </div>

      {/* Prototype-style Clean Monospace Scrollable Body */}
      <div className="inspector-body" ref={bodyRef}>
        {tab === 'calls' ? (
          <div className="inspector-log">
            {branch.settlements.map((s) => {
              const timeParts: string[] = []
              if (s.time_ms.measured !== null) timeParts.push(formatSignedDuration(s.time_ms.measured))
              if (s.time_ms.estimated !== null) timeParts.push(`~${formatSignedDuration(s.time_ms.estimated)}`)
              const moneyParts: string[] = []
              if (s.money.measured !== null) moneyParts.push(formatSignedMoney(s.money.measured, s.currency ?? 'USD'))
              if (s.money.estimated !== null) moneyParts.push(`~${formatSignedMoney(s.money.estimated, s.currency ?? 'USD')}`)
              return (
                <div key={`settle-${s.sequence}`} className="log-line">
                  <span className={s.hit ? 'val-positive' : 'val-negative'}>
                    {s.hit ? '[HIT]' : '[MISS]'}
                  </span>
                  {s.disposition && s.disposition !== 'Promote' && s.disposition !== 'Discard' ? (
                    <span className="text-muted"> {s.disposition}</span>
                  ) : null}{' '}
                  <span className="text-secondary">
                    time {timeParts.length > 0 ? timeParts.join(' / ') : '—'}
                    {'  '}cost {moneyParts.length > 0 ? moneyParts.join(' / ') : '—'}
                    {s.validation_duration_ms != null ? `  val ${formatDuration(s.validation_duration_ms)}` : ''}
                  </span>
                </div>
              )
            })}

            {branch.modelUsages.map((u) => (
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
            ))}

            {branch.tools.map((t) => (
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
            ))}

            {branch.modelUsages.length === 0 && branch.tools.length === 0 && branch.settlements.length === 0 ? (
              <span className="text-muted">(no calls recorded)</span>
            ) : null}
          </div>
        ) : tab === 'stream' ? (
          <div className="inspector-conversation">
            <ConversationView
              entry={conversation}
              variant="detail"
              emptyText="(no messages in this branch)"
            />
          </div>
        ) : (
          <div className="inspector-log">
            {model ? (
              <div className="log-line">
                <span className="text-muted">model      </span>
                <span className="text-primary">{model}</span>
              </div>
            ) : null}
            {chance ? (
              <div className="log-line">
                <span className="text-muted">chance     </span>
                <span className="text-primary">
                  {shortId(chance.chanceId)} ({chanceStageLabel(chance.stage)} · {authorityStateLabel(chance.authorityState)})
                </span>
              </div>
            ) : null}
            {adoptions.length > 0 ? (
              <div className="log-line">
                <span className="text-muted">adopted    </span>
                <span className="val-spec">
                  → {adoptions.map((a) => `${shortId(a.chanceId)} (${a.toolName})`).join(', ')}
                </span>
              </div>
            ) : null}
            {branch.cleanupState !== 'not_needed' ? (
              <div className="log-line">
                <span className="text-muted">cleanup    </span>
                <span className="text-secondary">{cleanupStateLabel(branch.cleanupState)}</span>
              </div>
            ) : null}
            {branch.environment ? (
              <>
                <div className="log-line">
                  <span className="text-muted">runtime    </span>
                  <span className="text-primary">
                    {runtimeStateLabel(branch.environment.state)}
                    {branch.environment.independentInstance !== null
                      ? branch.environment.independentInstance ? ' · isolated' : ' · shared'
                      : ''}
                  </span>
                </div>
                {Object.keys(branch.environment.configuration).length > 0 ? (
                  <pre className="log-pre">{formatJson(branch.environment.configuration)}</pre>
                ) : null}
              </>
            ) : (
              <div className="log-line text-muted">(no environment metadata)</div>
            )}
          </div>
        )}
      </div>
    </div>
  )
}
