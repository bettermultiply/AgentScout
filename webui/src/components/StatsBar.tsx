import { useMemo } from 'react'
import {
  formatCost,
  formatCount,
  formatSignedDuration,
  formatSignedMoney,
  formatTokens,
} from '../format'
import { computeRunStats, type SavingsValue } from '../stats'
import type { TaskState } from '../fold'

function amountClass(value: number | null): string {
  if (value === null || value === 0) return 'stat-val'
  return value > 0 ? 'stat-val stat-positive' : 'stat-val stat-negative'
}

function InlineSavings({
  value,
  format,
}: {
  value: SavingsValue
  format: (n: number) => string
}) {
  if (value.measured === null && value.estimated === null) {
    return <span className="stat-val stat-empty">—</span>
  }
  return (
    <span className="stat-pair">
      {value.measured !== null ? (
        <span className={amountClass(value.measured)} title="实测">
          {format(value.measured)}
        </span>
      ) : null}
      {value.measured !== null && value.estimated !== null ? (
        <span className="stat-sep">/</span>
      ) : null}
      {value.estimated !== null ? (
        <span className={`${amountClass(value.estimated)} stat-est`} title="估计">
          ~{format(value.estimated)}
        </span>
      ) : null}
    </span>
  )
}

export function StatsBar({ task }: { task: TaskState | null }) {
  const stats = useMemo(() => computeRunStats(task), [task])

  const tokenPartial = stats.tokens.completeness === 'partial'
  const costPartial = stats.cost.completeness === 'partial'

  return (
    <div className="stats-strip" aria-label="投机统计">
      <div className="stat-item" title="当前处于候选角色的 Branch 数量">
        <span className="stat-k">投机</span>
        <span className="stat-val">{formatCount(stats.activeCandidates)}</span>
      </div>

      <div
        className="stat-item"
        title={
          tokenPartial
            ? '累计已上报 token（部分事件未上报）'
            : '累计已上报 token'
        }
      >
        <span className="stat-k">Token</span>
        <span className="stat-val">
          {stats.tokens.value === null ? '—' : formatTokens(stats.tokens.value)}
          {tokenPartial ? '*' : ''}
        </span>
      </div>

      <div
        className="stat-item"
        title={
          costPartial
            ? '累计已上报费用 USD（部分事件未上报）'
            : '累计已上报费用 USD'
        }
      >
        <span className="stat-k">费用</span>
        <span className="stat-val">
          {stats.cost.value === null ? '—' : formatCost(stats.cost.value)}
          {costPartial ? '*' : ''}
        </span>
      </div>

      <div
        className="stat-item"
        title="节约时间（实测 / ~估计，分开累加）"
      >
        <span className="stat-k">省时</span>
        <InlineSavings value={stats.time} format={formatSignedDuration} />
      </div>

      <div
        className="stat-item"
        title="节约金钱（按币种分列实测 / ~估计）"
      >
        <span className="stat-k">省钱</span>
        {stats.money.length === 0 ? (
          <span className="stat-val stat-empty">—</span>
        ) : (
          <span className="stat-money-list">
            {stats.money.map((entry) => (
              <span className="stat-money-entry" key={entry.currency}>
                <InlineSavings
                  value={entry}
                  format={(n) => formatSignedMoney(n, entry.currency)}
                />
              </span>
            ))}
          </span>
        )}
      </div>
    </div>
  )
}
