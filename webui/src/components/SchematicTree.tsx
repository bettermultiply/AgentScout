import { useMemo, useState } from 'react'
import {
  authorityPath,
  isBlockedStatus,
  isTerminalStatus,
  latestModel,
  statusLabel,
  type BranchState,
  type ChanceState,
  type TaskState,
} from '../fold'
import { formatDuration, shortId } from '../format'
import { useAppStore } from '../store'

type SemanticStatus = 'committed' | 'speculative' | 'denied' | 'pruned'

export interface AdoptionRef {
  chanceId: string
  fromBranchId: string
  toolName: string
}

interface LayoutNode {
  branch: BranchState
  chance: ChanceState | null
  adoptedBy: AdoptionRef[]
  semanticStatus: SemanticStatus
  kindPrefix: 'llm' | 'tool' | 'auth' | null
  label: string
  durationText: string
  x: number
  y: number
  w: number
  h: number
  hasChildren: boolean
  isCollapsed: boolean
  hiddenCount: number
}

interface LayoutEdge {
  id: string
  fromX: number
  fromY: number
  toX: number
  toY: number
  status: SemanticStatus
  kind: 'tree' | 'adopt'
  label?: string
}

// Match prototype 3fc22093.html sleek single-line node proportions
const NODE_W = 204
const NODE_H = 34
const COL_GAP = 42
const ROW_GAP = 16
const PAD_X = 20
const PAD_Y = 20

function shortModel(model: string | null): string {
  if (!model) return 'model'
  return model.split('/').at(-1) ?? model
}

function truncate(text: string, max: number): string {
  return text.length > max ? `${text.slice(0, max - 1)}…` : text
}

function semanticStatusFor(
  branch: BranchState,
  isOnAuthorityPath: boolean,
  isCurrentAuthority: boolean,
): SemanticStatus {
  if (isCurrentAuthority || branch.status === 'promoted' || isOnAuthorityPath) {
    return 'committed'
  }
  if (isBlockedStatus(branch.status)) {
    return 'denied'
  }
  if (branch.status === 'discarded') {
    if (branch.statusReason && /fail|error|deny/i.test(branch.statusReason)) {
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

function buildSchematicLayout(
  task: TaskState,
  collapsed: Set<string>,
): {
  nodes: LayoutNode[]
  edges: LayoutEdge[]
  width: number
  height: number
  totalCount: number
} {
  const branches = task.branchOrder
    .map((id) => task.branches[id])
    .filter((b): b is BranchState => Boolean(b))

  if (branches.length === 0) {
    return { nodes: [], edges: [], width: 320, height: 180, totalCount: 0 }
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

  const countDescendants = (branchId: string, seen = new Set<string>()): number => {
    if (seen.has(branchId)) return 0
    seen.add(branchId)
    let count = 0
    for (const child of childrenMap.get(branchId) ?? []) {
      count += 1 + countDescendants(child.branchId, seen)
    }
    return count
  }

  const nodes: LayoutNode[] = []
  const edges: LayoutEdge[] = []
  const posById = new Map<string, LayoutNode>()
  let nextRow = 0

  const layout = (branch: BranchState, depth: number, visited: Set<string>): number => {
    if (visited.has(branch.branchId)) {
      return PAD_Y + nextRow * (NODE_H + ROW_GAP)
    }
    visited.add(branch.branchId)

    const kids = childrenMap.get(branch.branchId) ?? []
    const isCollapsed = collapsed.has(branch.branchId)
    const hiddenCount = isCollapsed ? countDescendants(branch.branchId) : 0
    const visibleKids = isCollapsed ? [] : kids

    let y: number
    if (visibleKids.length === 0) {
      y = PAD_Y + nextRow * (NODE_H + ROW_GAP)
      nextRow += 1
    } else {
      const childYs = visibleKids.map((child) => layout(child, depth + 1, visited))
      y = (childYs[0] + childYs[childYs.length - 1]) / 2
    }

    const x = PAD_X + depth * (NODE_W + COL_GAP)
    const chance = branch.chanceId ? task.chances[branch.chanceId] ?? null : null
    const isOnAuth = authPath.has(branch.branchId)
    const isCurrentAuth = task.authority === branch.branchId
    const semanticStatus = semanticStatusFor(branch, isOnAuth, isCurrentAuth)

    let kindPrefix: LayoutNode['kindPrefix'] = null
    if (branch.parentBranchId === null && branch.role === 'authority') {
      kindPrefix = 'auth'
    } else if (branch.speculationKind === 'model_inference') {
      kindPrefix = 'llm'
    } else if (branch.speculationKind === 'tool_execution') {
      kindPrefix = 'tool'
    }

    const modelName = latestModel(branch)
    const latestTool = branch.tools.at(-1)?.tool_name ?? null
    const adoptedBy = adoptions.get(branch.branchId) ?? []

    let rawLabel: string
    if (kindPrefix === 'llm') {
      rawLabel = `llm:${shortModel(modelName)}`
    } else if (kindPrefix === 'auth') {
      rawLabel = latestTool || shortModel(modelName) || 'root'
    } else {
      rawLabel = chance?.toolName || latestTool || shortModel(modelName) || shortId(branch.branchId)
    }

    const dur = branchDurationMs(branch)
    const durationText = dur !== null ? formatDuration(dur).replace(' ', '') : isTerminalStatus(branch.status) ? '—' : '…'

    const layoutNode: LayoutNode = {
      branch,
      chance,
      adoptedBy,
      semanticStatus,
      kindPrefix,
      label: truncate(adoptedBy.length > 0 ? `↪ ${rawLabel}` : rawLabel, 19),
      durationText,
      x,
      y,
      w: NODE_W,
      h: NODE_H,
      hasChildren: kids.length > 0,
      isCollapsed,
      hiddenCount,
    }

    nodes.push(layoutNode)
    posById.set(branch.branchId, layoutNode)

    for (const child of visibleKids) {
      const childNode = posById.get(child.branchId)
      if (childNode) {
        edges.push({
          id: `tree:${branch.branchId}->${child.branchId}`,
          fromX: x + NODE_W,
          fromY: y + NODE_H / 2,
          toX: childNode.x,
          toY: childNode.y + NODE_H / 2,
          status: childNode.semanticStatus,
          kind: 'tree',
        })
      }
    }

    return y
  }

  const visited = new Set<string>()
  for (const root of roots) {
    layout(root, 0, visited)
  }

  // Adoption arcs (过继给其它 chance)
  for (const node of nodes) {
    for (const ref of node.adoptedBy) {
      const source = posById.get(ref.fromBranchId)
      if (!source || source.branch.branchId === node.branch.branchId) continue
      edges.push({
        id: `adopt:${ref.chanceId}:${source.branch.branchId}->${node.branch.branchId}`,
        fromX: source.x + source.w / 2,
        fromY: source.y + source.h,
        toX: node.x + node.w / 2,
        toY: node.y,
        status: 'speculative',
        kind: 'adopt',
        label: `过继 → ${shortId(ref.chanceId)} (${ref.toolName})`,
      })
    }
  }

  const maxX = Math.max(...nodes.map((n) => n.x + n.w)) + PAD_X + 24
  const maxY = Math.max(...nodes.map((n) => n.y + n.h)) + PAD_Y + 16

  return {
    nodes,
    edges,
    width: Math.max(maxX, 320),
    height: Math.max(maxY, 180),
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
  const [collapsed, setCollapsed] = useState<Set<string>>(() => new Set())

  const layout = useMemo(
    () => (task ? buildSchematicLayout(task, collapsed) : null),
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

  if (!task || !layout || layout.nodes.length === 0) {
    return (
      <div className="tree-empty">
        <p className="muted">暂无分支</p>
      </div>
    )
  }

  const scaledW = Math.max(layout.width * zoom, 300)
  const scaledH = Math.max(layout.height * zoom, 180)

  return (
    <div className="schematic-viewport">
      <svg
        className="schematic-svg"
        width={scaledW}
        height={scaledH}
        viewBox={`0 0 ${layout.width} ${layout.height}`}
        role="img"
        aria-label="工程风格投机树"
      >
        <defs>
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

        {layout.edges.map((edge) => {
          if (edge.kind === 'adopt') {
            const ctrlX = Math.max(edge.fromX, edge.toX) + 32
            const midY = (edge.fromY + edge.toY) / 2
            const d = `M ${edge.fromX} ${edge.fromY} Q ${ctrlX} ${midY}, ${edge.toX} ${edge.toY}`
            return (
              <path
                key={edge.id}
                d={d}
                fill="none"
                stroke="var(--state-speculative)"
                strokeWidth="1.15"
                strokeDasharray="3 3"
                opacity="0.8"
                markerEnd="url(#adopt-arrow)"
              >
                {edge.label ? <title>{edge.label}</title> : null}
              </path>
            )
          }

          const midX = (edge.fromX + edge.toX) / 2
          const d = `M ${edge.fromX} ${edge.fromY} C ${midX} ${edge.fromY}, ${midX} ${edge.toY}, ${edge.toX} ${edge.toY}`
          const isPruned = edge.status === 'pruned'
          return (
            <path
              key={edge.id}
              d={d}
              fill="none"
              stroke={isPruned ? 'var(--state-pruned)' : 'var(--border-strong)'}
              strokeWidth="1"
              strokeDasharray={isPruned ? '3 3' : undefined}
              opacity={isPruned ? 0.65 : 1}
            />
          )
        })}

        {layout.nodes.map((node) => {
          const isSelected = node.branch.branchId === selectedBranchId
          const isPruned = node.semanticStatus === 'pruned'
          const dotColor = statusColorVar(node.semanticStatus)
          const borderColor = isSelected ? 'var(--text-primary)' : 'var(--border-hairline)'
          const fill = isSelected ? 'var(--bg-selected)' : 'var(--bg-surface)'

          return (
            <g key={node.branch.branchId}>
              <g
                className="schematic-node"
                opacity={isPruned && !isSelected ? 0.55 : 1}
                onClick={() => selectBranch(node.branch.branchId)}
              >
                <title>
                  {`${node.label} · ${statusLabel(node.branch.status)}${node.adoptedBy.length > 0 ? ` · 过继至 ${node.adoptedBy.map((a) => shortId(a.chanceId)).join(', ')}` : ''}`}
                </title>
                <rect
                  className="schematic-node-rect"
                  x={node.x}
                  y={node.y}
                  width={node.w}
                  height={node.h}
                  rx="3"
                  ry="3"
                  fill={fill}
                  stroke={borderColor}
                  strokeWidth={isSelected ? 1.25 : 1}
                  strokeDasharray={isPruned && !isSelected ? '3 2' : undefined}
                />
                <circle cx={node.x + 12} cy={node.y + node.h / 2} r="3" fill={dotColor} />
                <text
                  x={node.x + 22}
                  y={node.y + node.h / 2 + 3.5}
                  fill={node.kindPrefix === 'llm' ? 'var(--kind-llm)' : 'var(--text-primary)'}
                  fontFamily="var(--font-mono)"
                  fontSize="10.5"
                >
                  {node.label}
                </text>
                <text
                  x={node.x + node.w - 8}
                  y={node.y + node.h / 2 + 3.5}
                  textAnchor="end"
                  fill="var(--text-muted)"
                  fontFamily="var(--font-mono)"
                  fontSize="9.5"
                >
                  {node.durationText}
                </text>
              </g>

              {node.hasChildren ? (
                <g
                  className="schematic-toggle"
                  onClick={(event) => {
                    event.stopPropagation()
                    toggleCollapse(node.branch.branchId)
                  }}
                >
                  <rect
                    x={node.x + node.w - 6}
                    y={node.y + node.h / 2 - 6}
                    width="12"
                    height="12"
                    rx="2"
                    fill="var(--bg-canvas)"
                    stroke="var(--border-hairline)"
                    strokeWidth="1"
                  />
                  <text
                    x={node.x + node.w}
                    y={node.y + node.h / 2 + 3}
                    textAnchor="middle"
                    fill="var(--text-secondary)"
                    fontFamily="var(--font-mono)"
                    fontSize="10"
                  >
                    {node.isCollapsed ? '+' : '−'}
                  </text>
                  {node.isCollapsed && node.hiddenCount > 0 ? (
                    <text
                      x={node.x + node.w + 11}
                      y={node.y + node.h / 2 + 3}
                      fill="var(--text-muted)"
                      fontFamily="var(--font-mono)"
                      fontSize="9.5"
                    >
                      +{node.hiddenCount}
                    </text>
                  ) : null}
                </g>
              ) : null}
            </g>
          )
        })}
      </svg>
    </div>
  )
}
