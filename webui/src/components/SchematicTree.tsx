import { useMemo, useState } from 'react'
import {
  authorityPath,
  isBlockedStatus,
  isBranchSalvaged,
  isPromotionAccepted,
  isSalvageAccepted,
  isTerminalStatus,
  latestModel,
  statusLabel,
  type BranchState,
  type ChanceState,
  type TaskState,
} from '../fold'
import { formatDuration, shortId } from '../format'
import { useAppStore } from '../store'
import { groupBranchCalls, type CallGroup } from '../tree/calls'

type SemanticStatus = 'committed' | 'salvaged' | 'speculative' | 'denied' | 'pruned'

export interface AdoptionRef {
  chanceId: string
  fromBranchId: string
  toolName: string
}

interface CallMarker {
  call: CallGroup
  x: number
  label: string
  tone: 'llm' | 'tool-ok' | 'tool-fail' | 'tool-cancel'
  isZeroUsage: boolean
}

interface LaneLayout {
  branch: BranchState
  chance: ChanceState | null
  adoptedBy: AdoptionRef[]
  semanticStatus: SemanticStatus
  kindBadge: 'ROOT' | 'LLM' | 'TOOL'
  branchShort: string
  metaText: string
  rowIndex: number
  y: number
  forkX: number | null
  startX: number
  endX: number
  cutoffX: number | null
  promoX: number | null
  salvageX: number | null
  markers: CallMarker[]
  hasChildren: boolean
  isCollapsed: boolean
  hiddenCount: number
}

interface ChanceRing {
  id: string
  chance: ChanceState
  x: number
  y: number
  status: SemanticStatus
}

interface Connector {
  id: string
  kind: 'fork' | 'promote' | 'salvage' | 'adopt'
  d: string
  status: SemanticStatus
  title?: string
}

interface TimeTick {
  x: number
  label: string
}

const LABEL_W = 164
const RAIL_PAD_LEFT = 22
const RAIL_PAD_RIGHT = 32
const HEADER_H = 26
const ROW_H = 34
const PAD_BOTTOM = 18

function shortBranchName(branchId: string): string {
  if (branchId === 'authority') return 'auth'
  const m = /^candidate-(\d+)$/.exec(branchId)
  if (m) return `c-${m[1]}`
  return shortId(branchId)
}

function semanticStatusFor(
  branch: BranchState,
  isOnAuthorityPath: boolean,
  isCurrentAuthority: boolean,
): SemanticStatus {
  if (isCurrentAuthority || branch.status === 'promoted' || isOnAuthorityPath) {
    return 'committed'
  }
  if (isBranchSalvaged(branch)) {
    return 'salvaged'
  }
  if (isBlockedStatus(branch.status)) {
    return 'denied'
  }
  if (branch.status === 'discarded') {
    const reason = branch.statusReason ?? ''
    if (reason && !/no policy error/i.test(reason) && /\b(fail|failed|error|deny|denied)\b/i.test(reason)) {
      return 'denied'
    }
    return 'pruned'
  }
  return 'speculative'
}

function statusColorVar(status: SemanticStatus): string {
  switch (status) {
    case 'committed':
      return 'var(--state-committed)'
    case 'salvaged':
      return 'var(--state-salvaged)'
    case 'speculative':
      return 'var(--state-speculative)'
    case 'denied':
      return 'var(--state-denied)'
    case 'pruned':
      return 'var(--state-pruned)'
  }
}

function branchDurationMs(branch: BranchState): number | null {
  let sum = 0
  let hasCallDuration = false
  for (const m of branch.modelUsages) {
    if (m.duration_ms !== null) {
      sum += m.duration_ms
      hasCallDuration = true
    }
  }
  for (const t of branch.tools) {
    if (t.duration_ms !== null) {
      sum += t.duration_ms
      hasCallDuration = true
    }
  }
  if (hasCallDuration) return sum
  if (branch.speculationStartedAtMs !== null) {
    const end = branch.terminalAtMs ?? branch.lastTimestampMs
    return Math.max(0, end - branch.speculationStartedAtMs)
  }
  return null
}

function formatCompactDuration(ms: number): string {
  if (ms < 1000) return `${Math.round(ms)}ms`
  const sec = ms / 1000
  if (sec < 60) return `${sec < 10 ? sec.toFixed(1) : Math.round(sec)}s`
  const m = Math.floor(sec / 60)
  const r = Math.round(sec % 60)
  return r > 0 ? `${m}m${r}s` : `${m}m`
}

function formatOffset(ms: number): string {
  if (ms <= 0) return '0s'
  return `+${formatCompactDuration(ms)}`
}

export function findBranchAdoptions(task: TaskState): Map<string, AdoptionRef[]> {
  const map = new Map<string, AdoptionRef[]>()
  const add = (branchId: string, ref: AdoptionRef) => {
    const list = map.get(branchId) ?? []
    if (!list.some((item) => item.chanceId === ref.chanceId)) {
      list.push(ref)
      map.set(branchId, list)
    }
  }

  for (const branch of Object.values(task.branches)) {
    if (branch.chanceId) {
      const chance = task.chances[branch.chanceId]
      if (
        chance &&
        chance.parentBranchId &&
        branch.parentBranchId &&
        chance.parentBranchId !== branch.parentBranchId
      ) {
        add(branch.branchId, {
          chanceId: chance.chanceId,
          fromBranchId: chance.parentBranchId,
          toolName: chance.toolName || 'model',
        })
      }
    }
  }

  for (const chance of Object.values(task.chances)) {
    for (const branchId of chance.branchIds) {
      const branch = task.branches[branchId]
      if (!branch) continue
      if (
        (branch.chanceId && branch.chanceId !== chance.chanceId) ||
        (chance.parentBranchId &&
          branch.parentBranchId &&
          chance.parentBranchId !== branch.parentBranchId)
      ) {
        add(branchId, {
          chanceId: chance.chanceId,
          fromBranchId: chance.parentBranchId,
          toolName: chance.toolName || 'model',
        })
      }
    }
  }

  return map
}

function acceptedValidationMs(chance: ChanceState): number | null {
  if (chance.validationId === null) return null
  const v = chance.validations[chance.validationId]
  return v && typeof v.validatedAtMs === 'number' && Number.isFinite(v.validatedAtMs)
    ? v.validatedAtMs
    : null
}

function buildTimelineLayout(
  task: TaskState,
  collapsed: Set<string>,
): {
  lanes: LaneLayout[]
  rings: ChanceRing[]
  connectors: Connector[]
  ticks: TimeTick[]
  width: number
  height: number
  totalCount: number
} {
  const branches = task.branchOrder
    .map((id) => task.branches[id])
    .filter((b): b is BranchState => Boolean(b))

  if (branches.length === 0) {
    return {
      lanes: [],
      rings: [],
      connectors: [],
      ticks: [],
      width: 360,
      height: 180,
      totalCount: 0,
    }
  }

  const authPath = authorityPath(task)
  const adoptions = findBranchAdoptions(task)
  const childrenMap = new Map<string, BranchState[]>()
  const roots: BranchState[] = []

  for (const branch of branches) {
    if (branch.parentBranchId && task.branches[branch.parentBranchId]) {
      const list = childrenMap.get(branch.parentBranchId) ?? []
      list.push(branch)
      childrenMap.set(branch.parentBranchId, list)
    } else {
      roots.push(branch)
    }
  }

  const chanceStartOf = (branch: BranchState): number => {
    const ch = branch.chanceId ? task.chances[branch.chanceId] : null
    return (
      ch?.speculationStartedAtMs ??
      branch.speculationStartedAtMs ??
      branch.createdTimestampMs
    )
  }

  // Sort siblings chronologically by fork/chance start time, keeping sibling candidates
  // of the same chance adjacent and placing promoted/salvaged winners first within a chance.
  for (const list of childrenMap.values()) {
    list.sort((a, b) => {
      const ta = chanceStartOf(a)
      const tb = chanceStartOf(b)
      if (ta !== tb) return ta - tb
      if (a.chanceId !== b.chanceId) {
        return (a.chanceId ?? '').localeCompare(b.chanceId ?? '')
      }
      const rank = (br: BranchState) =>
        authPath.has(br.branchId) ? 0 : isBranchSalvaged(br) ? 1 : 2
      const ra = rank(a)
      const rb = rank(b)
      if (ra !== rb) return ra - rb
      return a.createdAtSequence - b.createdAtSequence
    })
  }

  const countDescendants = (branchId: string, seen = new Set<string>()): number => {
    if (seen.has(branchId)) return 0
    seen.add(branchId)
    let count = 0
    for (const child of childrenMap.get(branchId) ?? []) {
      count += 1 + countDescendants(child.branchId, seen)
    }
    return count
  }

  // 1. Collect visible branches in DFS swimlane order
  const visibleBranches: BranchState[] = []
  const visited = new Set<string>()
  const walk = (branch: BranchState) => {
    if (visited.has(branch.branchId)) return
    visited.add(branch.branchId)
    visibleBranches.push(branch)
    if (collapsed.has(branch.branchId)) return
    for (const child of childrenMap.get(branch.branchId) ?? []) {
      walk(child)
    }
  }
  for (const root of roots) walk(root)
  const visibleSet = new Set(visibleBranches.map((b) => b.branchId))

  // 2. Compute promotion cutoffs per parent branch (ignoring Salvage)
  const cutoffMsByBranch = new Map<string, number>()
  for (const chance of Object.values(task.chances)) {
    if (!isPromotionAccepted(chance)) continue
    if (!visibleSet.has(chance.parentBranchId)) continue
    const valMs = acceptedValidationMs(chance)
    if (valMs !== null) {
      const prev = cutoffMsByBranch.get(chance.parentBranchId)
      if (prev === undefined || valMs < prev) {
        cutoffMsByBranch.set(chance.parentBranchId, valMs)
      }
    }
  }

  // 3. Collect all relevant timestamps to build a monotonic log-compressed X scale
  const tsSet = new Set<number>()
  const addTs = (v: number | null | undefined) => {
    if (typeof v === 'number' && Number.isFinite(v)) tsSet.add(v)
  }

  const callsByBranch = new Map<string, CallGroup[]>()
  for (const branch of visibleBranches) {
    const cutoffMs = cutoffMsByBranch.get(branch.branchId)
    const calls = [...groupBranchCalls(branch)]
      .filter((c) => cutoffMs === undefined || c.startMs === null || c.startMs <= cutoffMs)
      .sort((a, b) => (a.startMs ?? 0) - (b.startMs ?? 0) || a.firstSequence - b.firstSequence)
    callsByBranch.set(branch.branchId, calls)

    addTs(chanceStartOf(branch))
    addTs(branch.createdTimestampMs)
    if (cutoffMs !== undefined) addTs(cutoffMs)
    else if (branch.terminalAtMs !== null) addTs(branch.terminalAtMs)
    else addTs(branch.lastTimestampMs)

    for (const c of calls) {
      addTs(c.startMs)
      const fin = c.events[0]?.finished_at_ms
      if (typeof fin === 'number' && Number.isFinite(fin)) addTs(fin)
    }
    const ch = branch.chanceId ? task.chances[branch.chanceId] : null
    if (ch) {
      addTs(ch.speculationStartedAtMs)
      addTs(acceptedValidationMs(ch))
    }
  }

  const anchors = Array.from(tsSet).sort((a, b) => a - b)
  const tMin = anchors[0] ?? 0
  const anchorXs: number[] = []
  let curX = LABEL_W + RAIL_PAD_LEFT
  for (let i = 0; i < anchors.length; i++) {
    if (i > 0) {
      const dt = Math.max(0, anchors[i] - anchors[i - 1])
      const step = dt === 0 ? 0 : Math.min(36, 4 + 7.5 * Math.log1p(dt / 450))
      curX += step
    }
    anchorXs.push(curX)
  }

  const timeToX = (t: number): number => {
    if (anchors.length === 0) return LABEL_W + RAIL_PAD_LEFT
    if (t <= anchors[0]) return anchorXs[0]
    const last = anchors.length - 1
    if (t >= anchors[last]) return anchorXs[last]
    let lo = 0
    let hi = last
    while (lo + 1 < hi) {
      const mid = (lo + hi) >>> 1
      if (anchors[mid] <= t) lo = mid
      else hi = mid
    }
    const span = anchors[hi] - anchors[lo]
    const frac = span > 0 ? (t - anchors[lo]) / span : 0
    return anchorXs[lo] + (anchorXs[hi] - anchorXs[lo]) * frac
  }

  // 4. Build swimlane rows
  const lanes: LaneLayout[] = []
  const laneById = new Map<string, LaneLayout>()

  visibleBranches.forEach((branch, rowIndex) => {
    const y = HEADER_H + rowIndex * ROW_H + ROW_H / 2
    const chance = branch.chanceId ? task.chances[branch.chanceId] ?? null : null
    const isOnAuth = authPath.has(branch.branchId)
    const isCurrentAuth = task.authority === branch.branchId
    const semanticStatus = semanticStatusFor(branch, isOnAuth, isCurrentAuth)
    const adoptedBy = adoptions.get(branch.branchId) ?? []
    const kids = childrenMap.get(branch.branchId) ?? []
    const isCollapsed = collapsed.has(branch.branchId)
    const hiddenCount = isCollapsed ? countDescendants(branch.branchId) : 0

    const kindBadge: LaneLayout['kindBadge'] =
      branch.parentBranchId === null
        ? 'ROOT'
        : branch.speculationKind === 'model_inference'
          ? 'LLM'
          : 'TOOL'

    const forkTime = branch.parentBranchId ? chanceStartOf(branch) : null
    const startTime = forkTime ?? branch.createdTimestampMs
    const forkX = forkTime !== null ? timeToX(forkTime) : null
    const startX = timeToX(startTime)

    const cutoffMs = cutoffMsByBranch.get(branch.branchId)
    const cutoffX = cutoffMs !== undefined ? timeToX(cutoffMs) : null

    const isPromotedWinner =
      Boolean(chance && isPromotionAccepted(chance)) &&
      (isOnAuth || branch.status === 'promoted' || branch.authorityChangedAtMs !== null)
    const promoMs = isPromotedWinner
      ? branch.authorityChangedAtMs ?? (chance ? acceptedValidationMs(chance) : null)
      : null
    const promoX = promoMs !== null ? timeToX(promoMs) : null

    const isSalvagedWinner = isBranchSalvaged(branch)
    const salvageMs = isSalvagedWinner
      ? (chance ? acceptedValidationMs(chance) : null) ??
        branch.settlements.find((s) => s.disposition === 'Salvage' && s.hit)?.timestamp_ms ??
        branch.terminalAtMs
      : null
    const salvageX = salvageMs !== null ? timeToX(salvageMs) : null

    const calls = callsByBranch.get(branch.branchId) ?? []
    const markers: CallMarker[] = []
    let lastMarkerX = -Infinity

    for (const call of calls) {
      const rawTime = call.startMs ?? branch.createdTimestampMs
      let x = timeToX(rawTime)
      if (x - lastMarkerX < 10) x = lastMarkerX + 10
      lastMarkerX = x

      if (call.kind === 'model') {
        const ev = call.events[0]
        const isZeroUsage =
          ev.event === 'model_usage' &&
          ev.action_id === null &&
          (ev.duration_ms ?? 0) === 0 &&
          (ev.total_tokens ?? 0) === 0
        const modelName = ev.event === 'model_usage' ? ev.model : latestModel(branch) ?? 'model'
        const dur = call.durationMs !== null ? formatDuration(call.durationMs) : '—'
        const toks =
          ev.event === 'model_usage' && ev.total_tokens !== null
            ? ` · ${ev.total_tokens} tok`
            : ''
        markers.push({
          call,
          x,
          label: isZeroUsage
            ? `取消态模型结算 (#${call.firstSequence})`
            : `LLM ${modelName} · ${dur}${toks}`,
          tone: 'llm',
          isZeroUsage,
        })
      } else {
        const ev = call.events[0]
        const tName = ev.event === 'tool_finished' ? ev.tool_name ?? 'tool' : 'tool'
        const dur = call.durationMs !== null ? formatDuration(call.durationMs) : '—'
        const tone: CallMarker['tone'] =
          call.tone === 'success'
            ? 'tool-ok'
            : call.tone === 'cancelled'
              ? 'tool-cancel'
              : 'tool-fail'
        markers.push({
          call,
          x,
          label: `Tool ${tName} · ${call.tone} · ${dur}`,
          tone,
          isZeroUsage: false,
        })
      }
    }

    const rawEndTime =
      cutoffMs ??
      (isSalvagedWinner && salvageMs !== null ? salvageMs : null) ??
      branch.terminalAtMs ??
      branch.lastTimestampMs
    let endX = Math.max(startX + 14, timeToX(rawEndTime))
    if (markers.length > 0) {
      endX = Math.max(endX, markers[markers.length - 1].x + 8)
    }
    if (cutoffX !== null) endX = Math.max(startX + 8, cutoffX)
    if (salvageX !== null) endX = Math.max(endX, salvageX)

    const dur = branchDurationMs(branch)
    const durText =
      dur !== null
        ? formatCompactDuration(dur)
        : isTerminalStatus(branch.status)
          ? '—'
          : '…'

    const metaText = isPromotedWinner
      ? 'PROMO'
      : isSalvagedWinner
        ? 'SALV'
        : semanticStatus === 'denied'
          ? 'BLOCK'
          : durText

    const lane: LaneLayout = {
      branch,
      chance,
      adoptedBy,
      semanticStatus,
      kindBadge,
      branchShort: shortBranchName(branch.branchId),
      metaText,
      rowIndex,
      y,
      forkX,
      startX,
      endX,
      cutoffX,
      promoX,
      salvageX,
      markers,
      hasChildren: kids.length > 0,
      isCollapsed,
      hiddenCount,
    }
    lanes.push(lane)
    laneById.set(branch.branchId, lane)
  })

  // 5. Build connectors (fork elbows, promotion handoffs, salvage return arcs, adoptions) & chance rings
  const connectors: Connector[] = []
  const ringsByChance = new Map<string, ChanceRing>()

  for (const lane of lanes) {
    const parentId = lane.branch.parentBranchId
    const parentLane = parentId ? laneById.get(parentId) : undefined

    if (parentLane && lane.forkX !== null) {
      const fx = lane.forkX
      const py = parentLane.y
      const cy = lane.y
      const radius = Math.min(8, Math.abs(cy - py) / 2)
      const dir = cy >= py ? 1 : -1
      const d = `M ${fx} ${py} L ${fx} ${cy - dir * radius} Q ${fx} ${cy}, ${fx + radius} ${cy}`
      connectors.push({
        id: `fork:${parentId}->${lane.branch.branchId}`,
        kind: 'fork',
        d,
        status: lane.semanticStatus,
        title: lane.chance
          ? `${lane.chance.chanceId} · ${lane.chance.toolName || 'model'}`
          : undefined,
      })

      if (lane.chance && !ringsByChance.has(lane.chance.chanceId)) {
        const ringStatus: SemanticStatus = isPromotionAccepted(lane.chance)
          ? 'committed'
          : isSalvageAccepted(lane.chance)
            ? 'salvaged'
            : lane.semanticStatus
        ringsByChance.set(lane.chance.chanceId, {
          id: lane.chance.chanceId,
          chance: lane.chance,
          x: fx,
          y: py,
          status: ringStatus,
        })
      }

      // Promotion handoff connector from parent cutoff to promoted child
      if (lane.promoX !== null && parentLane.cutoffX !== null) {
        const px = parentLane.cutoffX
        const dPromo = `M ${px} ${py} C ${px} ${(py + cy) / 2}, ${lane.promoX} ${(py + cy) / 2}, ${lane.promoX} ${cy}`
        connectors.push({
          id: `promote:${parentId}->${lane.branch.branchId}`,
          kind: 'promote',
          d: dPromo,
          status: 'committed',
          title: `Promotion · ${lane.branch.branchId} 接管 authority`,
        })
      }

      // Salvage return arc back to parent rail
      if (lane.salvageX !== null) {
        const sx = lane.salvageX
        const ctrlX = sx + 16
        const midY = (cy + py) / 2
        const dSalv = `M ${sx} ${cy} Q ${ctrlX} ${midY}, ${sx} ${py}`
        connectors.push({
          id: `salvage:${lane.branch.branchId}->${parentId}`,
          kind: 'salvage',
          d: dSalv,
          status: 'salvaged',
          title: `Salvage · 回收 ${lane.branch.branchId} 成果至 ${parentId}`,
        })
      }
    }

    // Cross-chance adoption arcs
    for (const ref of lane.adoptedBy) {
      const source = laneById.get(ref.fromBranchId)
      if (!source || source.branch.branchId === lane.branch.branchId) continue
      const sx = source.endX
      const sy = source.y
      const tx = lane.startX
      const ty = lane.y
      const ctrlX = Math.max(sx, tx) + 24
      const midY = (sy + ty) / 2
      connectors.push({
        id: `adopt:${ref.chanceId}:${source.branch.branchId}->${lane.branch.branchId}`,
        kind: 'adopt',
        d: `M ${sx} ${sy} Q ${ctrlX} ${midY}, ${tx} ${ty}`,
        status: 'speculative',
        title: `过继 → ${shortId(ref.chanceId)} (${ref.toolName})`,
      })
    }
  }

  // 6. Build top time ruler ticks spaced at least 76px apart
  const ticks: TimeTick[] = []
  let lastTickX = -Infinity
  for (let i = 0; i < anchors.length; i++) {
    const x = anchorXs[i]
    if (i === 0 || x - lastTickX >= 76) {
      ticks.push({ x, label: formatOffset(anchors[i] - tMin) })
      lastTickX = x
    }
  }

  const maxRailX = lanes.reduce((m, l) => Math.max(m, l.endX), LABEL_W + 180)
  const width = Math.max(420, Math.ceil(maxRailX + RAIL_PAD_RIGHT))
  const height = Math.max(180, HEADER_H + lanes.length * ROW_H + PAD_BOTTOM)

  return {
    lanes,
    rings: Array.from(ringsByChance.values()),
    connectors,
    ticks,
    width,
    height,
    totalCount: branches.length,
  }
}

export function SchematicTree({
  task,
  zoom,
}: {
  task: TaskState | null
  zoom: number
}) {
  const selectedBranchId = useAppStore((store) => store.selectedBranchId)
  const selectBranch = useAppStore((store) => store.selectBranch)
  const openBranch = useAppStore((store) => store.openBranch)
  const [collapsed, setCollapsed] = useState<Set<string>>(() => new Set())

  const layout = useMemo(
    () => (task ? buildTimelineLayout(task, collapsed) : null),
    [task, collapsed],
  )

  const toggleCollapse = (branchId: string) => {
    setCollapsed((prev) => {
      const next = new Set(prev)
      if (next.has(branchId)) next.delete(branchId)
      else next.add(branchId)
      return next
    })
  }

  if (!task || !layout || layout.lanes.length === 0) {
    return (
      <div className="tree-empty">
        <p className="muted">暂无分支</p>
      </div>
    )
  }

  const scaledW = Math.max(layout.width * zoom, 320)
  const scaledH = Math.max(layout.height * zoom, 180)

  return (
    <div className="schematic-viewport">
      <svg
        className="schematic-svg"
        width={scaledW}
        height={scaledH}
        viewBox={`0 0 ${layout.width} ${layout.height}`}
        role="img"
        aria-label="工程轨道时间线投机树"
      >
        <defs>
          <marker
            id="salvage-arrow"
            viewBox="0 0 8 8"
            refX="7"
            refY="4"
            markerWidth="5.5"
            markerHeight="5.5"
            orient="auto"
          >
            <path d="M 0 1 L 7 4 L 0 7 z" fill="var(--state-salvaged)" />
          </marker>
          <marker
            id="adopt-arrow"
            viewBox="0 0 8 8"
            refX="7"
            refY="4"
            markerWidth="5.5"
            markerHeight="5.5"
            orient="auto"
          >
            <path d="M 0 1 L 7 4 L 0 7 z" fill="var(--state-speculative)" />
          </marker>
        </defs>

        {/* Top time ruler */}
        <g className="schematic-ruler">
          <line
            x1={0}
            y1={HEADER_H}
            x2={layout.width}
            y2={HEADER_H}
            stroke="var(--border-hairline)"
            strokeWidth="1"
          />
          <line
            x1={LABEL_W}
            y1={0}
            x2={LABEL_W}
            y2={layout.height}
            stroke="var(--border-hairline)"
            strokeWidth="1"
          />
          <text
            x={10}
            y={HEADER_H - 9}
            fill="var(--text-muted)"
            fontFamily="var(--font-mono)"
            fontSize="9"
            letterSpacing="0.06em"
          >
            BRANCH
          </text>
          {layout.ticks.map((tick, idx) => (
            <g key={`tick-${idx}`}>
              <line
                x1={tick.x}
                y1={HEADER_H}
                x2={tick.x}
                y2={layout.height}
                stroke="var(--border-hairline)"
                strokeWidth="1"
                opacity="0.35"
              />
              <text
                x={tick.x + 3}
                y={HEADER_H - 9}
                fill="var(--text-muted)"
                fontFamily="var(--font-mono)"
                fontSize="9"
              >
                {tick.label}
              </text>
            </g>
          ))}
        </g>

        {/* Lane background rows */}
        {layout.lanes.map((lane) => {
          const isSelected = lane.branch.branchId === selectedBranchId
          const rowTop = HEADER_H + lane.rowIndex * ROW_H
          return (
            <g
              key={`row-${lane.branch.branchId}`}
              className="schematic-lane-row"
              onClick={() => selectBranch(lane.branch.branchId)}
            >
              <rect
                className="schematic-lane-bg"
                x={0}
                y={rowTop}
                width={layout.width}
                height={ROW_H}
                fill={isSelected ? 'var(--bg-selected)' : 'transparent'}
              />
              <line
                x1={0}
                y1={rowTop + ROW_H}
                x2={layout.width}
                y2={rowTop + ROW_H}
                stroke="var(--border-hairline)"
                strokeWidth="1"
                opacity="0.28"
              />
            </g>
          )
        })}

        {/* Connectors: fork elbows, promotion handoffs, salvage return arcs, adoptions */}
        {layout.connectors.map((conn) => {
          if (conn.kind === 'salvage') {
            return (
              <path
                key={conn.id}
                d={conn.d}
                fill="none"
                stroke="var(--state-salvaged)"
                strokeWidth="1.25"
                strokeDasharray="3 2.5"
                markerEnd="url(#salvage-arrow)"
              >
                {conn.title ? <title>{conn.title}</title> : null}
              </path>
            )
          }
          if (conn.kind === 'adopt') {
            return (
              <path
                key={conn.id}
                d={conn.d}
                fill="none"
                stroke="var(--state-speculative)"
                strokeWidth="1.15"
                strokeDasharray="3 3"
                opacity="0.85"
                markerEnd="url(#adopt-arrow)"
              >
                {conn.title ? <title>{conn.title}</title> : null}
              </path>
            )
          }
          if (conn.kind === 'promote') {
            return (
              <path
                key={conn.id}
                d={conn.d}
                fill="none"
                stroke="var(--state-committed)"
                strokeWidth="1.75"
              >
                {conn.title ? <title>{conn.title}</title> : null}
              </path>
            )
          }
          const isPruned = conn.status === 'pruned'
          return (
            <path
              key={conn.id}
              d={conn.d}
              fill="none"
              stroke={isPruned ? 'var(--state-pruned)' : statusColorVar(conn.status)}
              strokeWidth={conn.status === 'committed' ? 1.5 : 1}
              strokeDasharray={isPruned ? '2.5 2.5' : undefined}
              opacity={isPruned ? 0.5 : 0.8}
            >
              {conn.title ? <title>{conn.title}</title> : null}
            </path>
          )
        })}

        {/* Rails, call markers, and left lane headers */}
        {layout.lanes.map((lane) => {
          const isSelected = lane.branch.branchId === selectedBranchId
          const isPruned = lane.semanticStatus === 'pruned'
          const color = statusColorVar(lane.semanticStatus)
          const railStrokeW = lane.semanticStatus === 'committed' ? 2 : 1.25

          return (
            <g key={`lane-${lane.branch.branchId}`}>
              {/* Left track header */}
              <g
                className="schematic-node"
                opacity={isPruned && !isSelected ? 0.6 : 1}
                onClick={() => selectBranch(lane.branch.branchId)}
              >
                <title>
                  {`${lane.branch.branchId} · ${statusLabel(lane.branch.status)}${lane.chance ? ` · ${lane.chance.chanceId} (${lane.chance.toolName || 'model'})` : ''}`}
                </title>
                <circle cx={12} cy={lane.y} r="3" fill={color} />
                <text
                  x={21}
                  y={lane.y + 3.5}
                  fill="var(--text-primary)"
                  fontFamily="var(--font-mono)"
                  fontSize="10.5"
                  fontWeight={lane.semanticStatus === 'committed' ? 600 : 400}
                >
                  {lane.branchShort}
                </text>
                <text
                  x={66}
                  y={lane.y + 3}
                  fill={lane.kindBadge === 'LLM' ? 'var(--kind-llm)' : 'var(--text-muted)'}
                  fontFamily="var(--font-mono)"
                  fontSize="8.5"
                >
                  {lane.kindBadge}
                </text>
                <text
                  x={lane.hasChildren ? LABEL_W - 22 : LABEL_W - 8}
                  y={lane.y + 3}
                  textAnchor="end"
                  fill={
                    lane.metaText === 'PROMO'
                      ? 'var(--state-committed)'
                      : lane.metaText === 'SALV'
                        ? 'var(--state-salvaged)'
                        : lane.metaText === 'BLOCK'
                          ? 'var(--state-denied)'
                          : 'var(--text-muted)'
                  }
                  fontFamily="var(--font-mono)"
                  fontSize="9"
                >
                  {lane.metaText}
                </text>
              </g>

              {/* Collapse toggle */}
              {lane.hasChildren ? (
                <g
                  className="schematic-toggle"
                  onClick={(event) => {
                    event.stopPropagation()
                    toggleCollapse(lane.branch.branchId)
                  }}
                >
                  <title>
                    {lane.isCollapsed ? `展开 ${lane.hiddenCount} 个子分支` : '折叠子分支'}
                  </title>
                  <rect
                    x={LABEL_W - 18}
                    y={lane.y - 6}
                    width="12"
                    height="12"
                    rx="2"
                    fill="var(--bg-canvas)"
                    stroke="var(--border-hairline)"
                    strokeWidth="1"
                  />
                  <text
                    x={LABEL_W - 12}
                    y={lane.y + 3}
                    textAnchor="middle"
                    fill="var(--text-secondary)"
                    fontFamily="var(--font-mono)"
                    fontSize="9.5"
                  >
                    {lane.isCollapsed ? '+' : '−'}
                  </text>
                </g>
              ) : null}

              {/* Branch rail */}
              <line
                x1={lane.startX}
                y1={lane.y}
                x2={lane.endX}
                y2={lane.y}
                stroke={color}
                strokeWidth={railStrokeW}
                strokeDasharray={isPruned ? '3 3' : undefined}
                opacity={isPruned && !isSelected ? 0.55 : 0.9}
              />

              {/* Parent promotion cutoff tick */}
              {lane.cutoffX !== null ? (
                <line
                  x1={lane.cutoffX}
                  y1={lane.y - 6}
                  x2={lane.cutoffX}
                  y2={lane.y + 6}
                  stroke="var(--state-committed)"
                  strokeWidth="2"
                >
                  <title>父分支在此被晋升的子分支接管</title>
                </line>
              ) : null}

              {/* Promotion handoff dot on child */}
              {lane.promoX !== null ? (
                <circle
                  cx={lane.promoX}
                  cy={lane.y}
                  r="4"
                  fill="var(--state-committed)"
                  stroke="var(--bg-canvas)"
                  strokeWidth="1.5"
                >
                  <title>{`Promotion 生效 · ${lane.branch.branchId}`}</title>
                </circle>
              ) : null}

              {/* Call markers (model diamonds & tool squares) */}
              {lane.markers.map((marker) => {
                const onCallClick = (event: React.MouseEvent<SVGGElement>) => {
                  event.stopPropagation()
                  openBranch(lane.branch.branchId, {
                    kind: marker.call.kind,
                    actionId: marker.call.events[0]?.action_id ?? null,
                    sequences: marker.call.events.map((e) => e.sequence),
                  })
                }

                if (marker.tone === 'llm') {
                  if (marker.isZeroUsage) {
                    return (
                      <g
                        key={marker.call.id}
                        className="schematic-call"
                        onClick={onCallClick}
                      >
                        <title>{marker.label}</title>
                        <line
                          x1={marker.x}
                          y1={lane.y - 3}
                          x2={marker.x}
                          y2={lane.y + 3}
                          stroke="var(--text-muted)"
                          strokeWidth="1"
                          opacity="0.55"
                        />
                      </g>
                    )
                  }
                  const r = 4.2
                  const pts = `${marker.x},${lane.y - r} ${marker.x + r},${lane.y} ${marker.x},${lane.y + r} ${marker.x - r},${lane.y}`
                  return (
                    <g
                      key={marker.call.id}
                      className="schematic-call"
                      onClick={onCallClick}
                    >
                      <title>{marker.label}</title>
                      <polygon
                        points={pts}
                        fill="var(--bg-canvas)"
                        stroke={
                          lane.semanticStatus === 'committed'
                            ? 'var(--state-committed)'
                            : 'var(--kind-llm)'
                        }
                        strokeWidth="1.5"
                      />
                    </g>
                  )
                }

                const fill =
                  marker.tone === 'tool-ok'
                    ? lane.semanticStatus === 'committed'
                      ? 'var(--state-committed)'
                      : lane.semanticStatus === 'salvaged'
                        ? 'var(--state-salvaged)'
                        : 'var(--text-secondary)'
                    : marker.tone === 'tool-cancel'
                      ? 'var(--state-pruned)'
                      : 'var(--state-denied)'

                return (
                  <g
                    key={marker.call.id}
                    className="schematic-call"
                    onClick={onCallClick}
                  >
                    <title>{marker.label}</title>
                    <rect
                      x={marker.x - 3.5}
                      y={lane.y - 3.5}
                      width="7"
                      height="7"
                      rx="1.5"
                      fill={fill}
                      stroke="var(--bg-canvas)"
                      strokeWidth="1"
                    />
                  </g>
                )
              })}
            </g>
          )
        })}

        {/* Chance fork junction rings drawn on top of parent rails */}
        {layout.rings.map((ring) => (
          <circle
            key={`ring-${ring.id}`}
            cx={ring.x}
            cy={ring.y}
            r="3.2"
            fill="var(--bg-canvas)"
            stroke={statusColorVar(ring.status)}
            strokeWidth="1.4"
          >
            <title>
              {`${ring.chance.chanceId} · ${ring.chance.toolName || 'model'}${ring.chance.stageReason ? ` · ${ring.chance.stageReason}` : ''}`}
            </title>
          </circle>
        ))}
      </svg>
    </div>
  )
}
