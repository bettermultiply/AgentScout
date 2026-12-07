import { isPromotionAccepted, type BranchState, type ChanceState, type TaskState } from '../fold'
import { groupBranchCalls, pairCalls, requiredStart, type CallGroup, type CallUnit } from './calls'
import { DEFAULT_TUNING, FIXED_GEOMETRY, ranged, type TreeTuning } from './tuning'
import { placeForks } from './forkSide'
import { makeWidthAt } from './widthProfile'
import { startLead } from './startLead'
import { placeStems } from './stemPlacement'
import { ordinaryOutline } from './ordinaryOutline'
import { ellipseSides, sectionSides, outlineCurves, type ClosedPath, type Cubic } from '../geometry/curves'
import { connectionSide, connectSides, type ConnectionSides } from '../geometry/connection'

export const NODE_HALF_WIDTH = FIXED_GEOMETRY.nodeOrigin
export const NODE_WIDTH = NODE_HALF_WIDTH * 2

export interface TreeLayoutOptions {
  hiddenBranchIds?: ReadonlySet<string>
}

export interface TreeLayoutStats {
  computedBranches: number
  computedWalks: number
  incrementalWalks: number
  reusedWalks: number
  computedWalkSegments: number
  layouts: number
  entries: number
}

export interface BranchSection {
  id: string
  twig: CallGroup | null
  leaves: CallGroup[]
  side: -1 | 1
  y: number
  x: number
  tx: number
  ty: number
  nx: number
  ny: number
  width: number
  shape?: StemGeometry
}

interface PathGeometry { d: string; points: Point[]; stroke: number }
interface EllipseGeometry { cx: number; cy: number; rx: number; ry: number }
interface LeafGeometry {
  tool: CallGroup
  at: Point
  angle: number
  transform: string
  size: number
  width: number
  outline: PathGeometry
  stroke: number
  petiole: PathGeometry
  vein: PathGeometry
}
interface StemGeometry {
  width: number
  outline?: PathGeometry
  cap?: { cx: number; cy: number; r: number }
  anchor: Point
  angle: number
  transform: string
  length: number
  path: PathGeometry
  tip: Point
  tipRadius: number
  leaves: LeafGeometry[]
}

export interface BranchGeometry {
  branchId: string
  calls: CallGroup[]
  sections: BranchSection[]
  x: number
  y: number
  width: number
  offsetX: number
  offsetY: number
  initialAngle: number
  height: number
  forkPoints: Map<string, { x: number; y: number }>
  chancePositions: Map<string, number>
  pathPoints: Array<{ x: number; y: number }>
  pathDistances: number[]
  trunkWidths: number[]
  trunk: PathGeometry
  connection?: PathGeometry & { rootWidth: number }
  bud: { transform: string; angle: number; base: Point; tip: Point; ellipse: EllipseGeometry }
  chanceCircles: Array<{ chanceId: string; candidateBranchIds: string[]; x: number; y: number; radius: number }>
  validationEnd: { x1: number; y1: number; x2: number; y2: number; validatedAtMs: number } | null
}

export function stemLength(durationMs: number | null, tuning: TreeTuning = DEFAULT_TUNING): number {
  return tuning.stemK * Math.log1p((durationMs ?? 0) / tuning.stemTauMs)
}

export function leafLength(durationMs: number | null, tuning: TreeTuning = DEFAULT_TUNING): number {
  const share = Math.min(1, Math.log1p((durationMs ?? 0) / tuning.leafTauMs) / Math.log1p(tuning.leafReferenceMs / tuning.leafTauMs))
  return tuning.leafMin + (tuning.leafMax - tuning.leafMin) * share
}

type Point = { x: number; y: number }

function hash(value: string): number {
  let h = 2166136261
  for (let i = 0; i < value.length; i++) {
    h ^= value.charCodeAt(i)
    h = Math.imul(h, 16777619)
  }
  return (h >>> 0) / 4294967296
}

function segmentLength(dt: number, tuning: TreeTuning): number {
  return tuning.segmentK * Math.log1p(Math.max(0, dt) / tuning.segmentTauMs)
}

function lowerBound(values: readonly number[], target: number): number {
  let low = 1
  let high = values.length - 1
  while (low < high) {
    const mid = (low + high) >>> 1
    if (values[mid] < target) low = mid + 1
    else high = mid
  }
  return low
}

export function sampleGeometry(geometry: BranchGeometry, distance: number): { x: number; y: number; width: number } {
  const points = geometry.pathPoints
  if (points.length === 1) return { ...points[0], width: geometry.trunkWidths[0] }
  const distances = geometry.pathDistances
  const index = lowerBound(distances, distance)
  const span = Math.max(1e-6, distances[index] - distances[index - 1])
  const t = Math.max(0, Math.min(1, (distance - distances[index - 1]) / span))
  return {
    x: points[index - 1].x + (points[index].x - points[index - 1].x) * t,
    y: points[index - 1].y + (points[index].y - points[index - 1].y) * t,
    width: geometry.trunkWidths[index - 1] + (geometry.trunkWidths[index] - geometry.trunkWidths[index - 1]) * t,
  }
}

function normalAt(points: Point[], index: number, initialAngle: number): Point {
  const before = points[Math.max(0, index - 1)]
  const after = points[Math.min(points.length - 1, index + 1)]
  const length = Math.hypot(after.x - before.x, after.y - before.y)
  return length > 0
    ? { x: -(after.y - before.y) / length, y: (after.x - before.x) / length }
    : { x: -Math.cos(initialAngle), y: Math.sin(initialAngle) }
}

function trunkSide(g: BranchGeometry, side: number): Cubic[] {
  const direction = { x: Math.sin(g.initialAngle), y: Math.cos(g.initialAngle) }
  if (!g.calls.length) return ellipseSides(g.bud.base, direction, g.bud.ellipse.rx * 2, g.bud.ellipse.ry * 2)[side === 1 ? 0 : 1]
  if (g.pathPoints.length === 1) return sectionSides(g.pathPoints[0], direction, g.trunkWidths[0], g.trunk.stroke)[side === 1 ? 0 : 1]
  return outlineCurves(g.pathPoints.map((p, i) => {
    const n = normalAt(g.pathPoints, i, g.initialAngle)
    return { x: p.x + side * n.x * g.trunkWidths[i] / 2, y: p.y + side * n.y * g.trunkWidths[i] / 2 }
  }))
}

function connectionPath(path: ClosedPath): PathGeometry {
  const points = [path.start]
  const parts = [`M ${path.start.x} ${path.start.y}`]
  for (const segment of path.segments) {
    if (segment.kind === 'cubic') {
      points.push(segment.c1, segment.c2)
      parts.push(`C ${segment.c1.x} ${segment.c1.y} ${segment.c2.x} ${segment.c2.y} ${segment.end.x} ${segment.end.y}`)
    } else parts.push(`L ${segment.end.x} ${segment.end.y}`)
    points.push(segment.end)
  }
  return { d: `${parts.join(' ')} Z`, points, stroke: 0 }
}

export function trunkOutline(points: Point[], widths: number[], initialAngle = 0, crossSectionStroke = 1): PathGeometry {
  const left: Point[] = []
  const right: Point[] = []
  points.forEach((point, index) => {
    const { x: nx, y: ny } = normalAt(points, index, initialAngle)
    left.push({ x: point.x + nx * widths[index] / 2, y: point.y + ny * widths[index] / 2 })
    right.push({ x: point.x - nx * widths[index] / 2, y: point.y - ny * widths[index] / 2 })
  })
  // A zero-length branch still has a cross-section at its call position.
  if (points.length === 1) return {
    d: `M ${left[0].x} ${left[0].y} L ${right[0].x} ${right[0].y}`,
    points: [left[0], right[0]], stroke: crossSectionStroke,
  }
  const controls: Point[] = [...left, ...right]
  const curve = (side: Point[]) => side.slice(1).map((point, index) => {
    const start = side[index]
    const before = side[Math.max(0, index - 1)]
    const after = side[Math.min(side.length - 1, index + 2)]
    const c1 = { x: start.x + (point.x - before.x) / 6, y: start.y + (point.y - before.y) / 6 }
    const c2 = { x: point.x - (after.x - start.x) / 6, y: point.y - (after.y - start.y) / 6 }
    controls.push(c1, c2)
    return `C ${c1.x} ${c1.y} ${c2.x} ${c2.y} ${point.x} ${point.y}`
  }).join(' ')
  const d = `M ${left[0].x} ${left[0].y} ${curve(left)} L ${right.at(-1)!.x} ${right.at(-1)!.y} ${curve([...right].reverse())} Z`
  return { d, points: controls, stroke: 0 }
}

const rotate = (p: Point, angle: number, origin: Point): Point => ({
  x: origin.x + p.x * Math.cos(angle) - p.y * Math.sin(angle),
  y: origin.y + p.x * Math.sin(angle) + p.y * Math.cos(angle),
})
const transform = (p: Point, angle: number) => `translate(${p.x} ${p.y}) rotate(${angle * 180 / Math.PI})`

function stemGeometry(p: BranchSection, t: TreeTuning, tiltDeg: number, anchor: Point): StemGeometry {
  const tilt = tiltDeg * Math.PI / 180
  const bend = ranged(t, 'stemBend', p.id)
  const angle = Math.atan2(p.side * p.ny * Math.cos(tilt) + p.ty * Math.sin(tilt), p.side * p.nx * Math.cos(tilt) + p.tx * Math.sin(tilt))
  const length = p.twig ? stemLength(p.twig.durationMs, t) : Math.max(4, t.stemWidth)
  const control = { x: length * t.stemControlX, y: -length * t.stemControlY * bend }
  const tip = { x: length, y: -length * t.stemTipY * bend }
  const leaves = p.leaves.map((tool, index): LeafGeometry => {
    const u = p.leaves.length === 1 ? 1 : t.leafStart + (1 - t.leafStart) * index / (p.leaves.length - 1)
    const at = { x: 2 * (1 - u) * u * control.x + u * u * tip.x, y: 2 * (1 - u) * u * control.y + u * u * tip.y }
    const tangent = { x: 2 * (1 - u) * control.x + 2 * u * (tip.x - control.x), y: 2 * (1 - u) * control.y + 2 * u * (tip.y - control.y) }
    const random = (Math.imul(tool.firstSequence, 2654435761) >>> 0) / 4294967296
    const leafAngle = Math.atan2(tangent.y, tangent.x) + (random < t.leafSideProbability ? -p.side : p.side) * t.leafSpread * Math.PI / 180
    const size = leafLength(tool.durationMs, t)
    const width = size * ranged(t, 'leafWidth', tool.id)
    const line = (a: number, b: number, stroke: number): PathGeometry => ({ d: `M ${a} 0 L ${b} 0`, points: [{ x: a, y: 0 }, { x: b, y: 0 }], stroke })
    const base = t.petioleLength, end = base + size
    // At t = 1/2 the half-width is 3/4 of the control height.
    const middle = base + size / 2, controlHeight = width * 2 / 3
    const outline = connectionPath({ start: { x: base, y: 0 }, segments: [
      { kind: 'cubic', c1: { x: middle, y: -controlHeight }, c2: { x: middle, y: -controlHeight }, end: { x: end, y: 0 } },
      { kind: 'cubic', c1: { x: middle, y: controlHeight }, c2: { x: middle, y: controlHeight }, end: { x: base, y: 0 } },
    ] })
    return { tool, at, angle: leafAngle, transform: transform(at, leafAngle), size, width, stroke: FIXED_GEOMETRY.leafStrokeWidth,
      outline,
      petiole: line(0, t.petioleLength, FIXED_GEOMETRY.petioleWidth),
      vein: line(t.petioleLength + size * FIXED_GEOMETRY.veinStart, t.petioleLength + size * FIXED_GEOMETRY.veinEnd, FIXED_GEOMETRY.veinWidth) }
  })
  return { anchor, angle, transform: transform(anchor, angle), length, tip, tipRadius: t.modelTipRadius, leaves,
    width: Math.min(t.stemWidth, t.stemWidthRatio * p.width),
    path: { d: `M 0 0 Q ${control.x} ${control.y} ${tip.x} ${tip.y}`, points: [{ x: 0, y: 0 }, control, tip], stroke: t.stemWidth } }
}

function contentOf(branch: BranchState, units: CallUnit[], distanceOfCall: Map<string, number>): BranchSection[] {
  const baseSide: -1 | 1 = hash(`${branch.branchId}/side`) < .5 ? -1 : 1
  return units.map((unit, index) => {
    const side: -1 | 1 = index % 2 === 0 ? baseSide : baseSide === 1 ? -1 : 1
    const anchorCall = unit.model ?? unit.tools[0]
    return {
      id: anchorCall.id,
      twig: unit.model,
      leaves: unit.tools,
      side,
      y: distanceOfCall.get(anchorCall.id) ?? 0,
      x: 0, tx: 0, ty: 1, nx: 1, ny: 0, width: 0,
    }
  })
}

interface WalkCache {
  calls: Array<[number, number]>
  points: Point[]
  distances: number[]
  callDistances: number[]
  endHeading: number
}

interface LayoutEntry {
  key: string
  raw: BranchGeometry
  final: BranchGeometry
  boundary: ConnectionSides
  input: { root: Point; initialAngle: number; startWidth: number; attach?: { center: Point; distance: number; width: number; side: -1 | 1; heading: number } }
  revision: number
  walkConfigKey: string
  walk: WalkCache
}

// JSON normally aliases NaN/Infinity to null, which is unsafe for invalidation.
const inputKey = (value: unknown) => JSON.stringify(value, (_key, item: unknown) =>
  typeof item === 'number' && !Number.isFinite(item) ? String(item) : item)

/** One latest entry per currently visible Branch, never an archive of input revisions. */
export function createTreeLayoutCache() {
  let entries = new Map<string, LayoutEntry>()
  let taskId: string | null = null
  const stats: TreeLayoutStats = {
    computedBranches: 0,
    computedWalks: 0,
    incrementalWalks: 0,
    reusedWalks: 0,
    computedWalkSegments: 0,
    layouts: 0,
    entries: 0,
  }
  return {
    stats,
    clear() { entries.clear(); taskId = null; stats.entries = 0 },
    layout(task: TaskState, tuning: TreeTuning = DEFAULT_TUNING, options?: TreeLayoutOptions) {
      if (taskId !== task.taskId) entries.clear()
      taskId = task.taskId
      const next = new Map<string, LayoutEntry>()
      try {
        const result = computeLayout(task, tuning, options, entries, next, stats)
        entries = next
        stats.entries = entries.size
        return result
      } catch (error) {
        entries.clear()
        stats.entries = 0
        throw error
      }
    },
  }
}

const activeTreeLayouts = createTreeLayoutCache()
export function cachedLayoutTree(task: TaskState, tuning: TreeTuning = DEFAULT_TUNING, options?: TreeLayoutOptions) {
  return activeTreeLayouts.layout(task, tuning, options)
}
export function clearCachedTreeLayout() { activeTreeLayouts.clear() }
export function treeLayoutStats(): TreeLayoutStats { return { ...activeTreeLayouts.stats } }

function withCalls(g: BranchGeometry, calls: CallGroup[]): BranchGeometry {
  if (g.calls.length === calls.length && g.calls.every((call, i) => call.events[0] === calls[i].events[0])) return g
  const byId = new Map(calls.map(call => [call.id, call]))
  return { ...g, calls, sections: g.sections.map(section => ({ ...section,
    twig: section.twig ? byId.get(section.twig.id)! : null, leaves: section.leaves.map(call => byId.get(call.id)!),
    shape: section.shape ? { ...section.shape, leaves: section.shape.leaves.map(leaf => ({ ...leaf, tool: byId.get(leaf.tool.id)! })) } : undefined,
  })) }
}

export function layoutTree(
  task: TaskState,
  tuning: TreeTuning = DEFAULT_TUNING,
  options?: TreeLayoutOptions,
): Map<string, BranchGeometry> {
  return computeLayout(task, tuning, options)
}

function computeLayout(
  task: TaskState,
  tuning: TreeTuning,
  options?: TreeLayoutOptions,
  previous = new Map<string, LayoutEntry>(),
  next = new Map<string, LayoutEntry>(),
  stats?: TreeLayoutStats,
): Map<string, BranchGeometry> {
  const result = new Map<string, BranchGeometry>()
  const boundaries = new WeakMap<BranchGeometry, ConnectionSides>()
  const hidden = options?.hiddenBranchIds
  const isHidden = (id: string) => Boolean(hidden && hidden.has(id))
  const branches = task.branchOrder
    .map(id => task.branches[id])
    .filter((b): b is BranchState => Boolean(b) && !isHidden(b.branchId))
  const visibleIds = new Set(branches.map(b => b.branchId))
  const childrenByParent = new Map<string, BranchState[]>()
  const chancesByParent = new Map<string, ChanceState[]>()
  const taskChances = Object.values(task.chances)
  for (const branch of branches) {
    if (branch.parentBranchId === null || !visibleIds.has(branch.parentBranchId)) continue
    const siblings = childrenByParent.get(branch.parentBranchId) ?? []
    siblings.push(branch)
    childrenByParent.set(branch.parentBranchId, siblings)
  }
  for (const chance of taskChances) {
    if (!visibleIds.has(chance.parentBranchId)) continue
    const siblings = chancesByParent.get(chance.parentBranchId) ?? []
    siblings.push(chance)
    chancesByParent.set(chance.parentBranchId, siblings)
  }
  const children = (id: string) => childrenByParent.get(id) ?? []
  const chancesFor = (id: string) => chancesByParent.get(id) ?? []

  const candidatesByChance = new Map<string, string[]>()
  for (const branch of branches) {
    if (branch.chanceId === null) continue
    const ids = candidatesByChance.get(branch.chanceId) ?? []
    ids.push(branch.branchId)
    candidatesByChance.set(branch.chanceId, ids)
  }
  for (const ids of candidatesByChance.values()) ids.sort()

  const cutoff = (branch: BranchState): number | null => {
    const accepted = chancesFor(branch.branchId).filter(isPromotionAccepted)
    if (accepted.length > 1) throw new Error(`Branch ${branch.branchId} 有多个已接受的 Chance，无法确定截止点`)
    if (!accepted.length) return null
    const chance = accepted[0]
    const proposal = (chance.stage as { accepted: string }).accepted
    const validation = chance.validationId === null ? undefined : chance.validations[chance.validationId]
    if (!validation || validation.proposalId !== proposal || validation.validatedAtMs === null || !Number.isFinite(validation.validatedAtMs)) {
      throw new Error(`Chance ${chance.chanceId} 缺少已接受 Proposal 的验证时间，无法确定父枝截止点`)
    }
    return validation.validatedAtMs
  }
  const cutoffs = new Map(branches.map(branch => [branch.branchId, cutoff(branch)]))
  const visibleCalls = (branch: BranchState): CallGroup[] => {
    const end = cutoffs.get(branch.branchId) ?? null
    return groupBranchCalls(branch).filter(call => end === null || requiredStart(call, `Branch ${branch.branchId} 的调用`) <= end)
  }
  const counts = new Map<string, number>()
  const count = (b: BranchState): number => {
    if (!counts.has(b.branchId)) counts.set(b.branchId, visibleCalls(b).length + children(b.branchId).reduce((sum, child) => sum + count(child), 0))
    return counts.get(b.branchId)!
  }
  const hits = new Map<string, LayoutEntry>()
  let computed = false
  const tuningKey = inputKey(tuning)
  let revision = 0
  for (const entry of previous.values()) revision = Math.max(revision, entry.revision)

  const place = (
    branch: BranchState,
    root: Point,
    initialAngle: number,
    startWidth: number,
    attach?: { parent: BranchGeometry; center: Point; distance: number; width: number; side: -1 | 1; heading: number },
  ): void => {
    const allCalls = [...groupBranchCalls(branch)].sort(
      (a, b) => (a.startMs ?? 0) - (b.startMs ?? 0) || a.firstSequence - b.firstSequence,
    )
    const starts = allCalls.map(call => requiredStart(call, `Branch ${branch.branchId} 的调用`))
    const end = cutoffs.get(branch.branchId) ?? null
    const calls = end === null ? allCalls : allCalls.filter(call => call.startMs! <= end)
    const kids = children(branch.branchId)
    const chances = chancesFor(branch.branchId)
    const key = inputKey([
      tuningKey, root, initialAngle, startWidth,
      branch.parentBranchId, branch.chanceId, end,
      allCalls.map(c => [c.id, c.kind, c.firstSequence, c.startMs, c.durationMs, c.events[0]?.finished_at_ms]),
      kids.map(child => {
        const childCalls = groupBranchCalls(child)
        return [
          child.branchId, child.chanceId, count(child),
          childCalls.slice(0, 2).map(c => [c.firstSequence, c.startMs]),
          cutoffs.get(child.branchId),
        ]
      }),
      chances.map(c => [c.chanceId, c.speculationStartedAtMs, candidatesByChance.get(c.chanceId) ?? []]),
      attach ? [next.get(attach.parent.branchId)?.revision, attach.center, attach.distance, attach.width, attach.side, attach.heading] : null,
    ])
    const cached = previous.get(branch.branchId)
    if (cached?.key === key && kids.every(child => previous.has(child.branchId))) {
      // A changed child can write its fork point. Keep cached geometry immutable.
      const raw = withCalls(cached.raw, calls)
      const geometry = { ...raw, forkPoints: new Map(raw.forkPoints) }
      result.set(branch.branchId, geometry)
      boundaries.set(geometry, cached.boundary)
      hits.set(branch.branchId, cached)
      next.set(branch.branchId, { ...cached, raw: geometry })
      for (const child of kids) {
        const old = previous.get(child.branchId)!
        const input = old.input
        place(child, input.root, input.initialAngle, input.startWidth,
          input.attach ? { ...input.attach, parent: geometry } : undefined)
      }
      return
    }
    const units = pairCalls(calls)
    if (stats) stats.computedBranches++
    computed = true

    // Single-branch incremental prefix walk cache:
    // Because the random walk is strictly prefix-deterministic per (branchId, firstSequence, startMs),
    // appending new calls to a branch reuses the cached prefix and computes only the new tail segments.
    const walkConfigKey = inputKey([
      initialAngle, tuning.segmentK, tuning.segmentTauMs,
      tuning.recenterRange, tuning.turnStepDeg, tuning.maxLeanDeg, tuning.sampleGap,
    ])
    const prevWalk = cached && cached.walkConfigKey === walkConfigKey ? cached.walk : null
    let walkPoints: Point[]
    let walkDistances: number[]
    let callDistances: number[]
    let heading: number
    let x: number
    let y: number
    let startIndex: number

    let prefixMatches = false
    if (prevWalk && prevWalk.calls.length > 0 && prevWalk.calls.length <= allCalls.length) {
      prefixMatches = true
      for (let j = 0; j < prevWalk.calls.length; j++) {
        if (prevWalk.calls[j][0] !== allCalls[j].firstSequence || prevWalk.calls[j][1] !== starts[j]) {
          prefixMatches = false
          break
        }
      }
    }

    if (prevWalk && prefixMatches) {
      if (prevWalk.calls.length === allCalls.length) {
        walkPoints = prevWalk.points
        walkDistances = prevWalk.distances
        callDistances = prevWalk.callDistances
        heading = prevWalk.endHeading
        x = walkPoints[walkPoints.length - 1].x
        y = walkPoints[walkPoints.length - 1].y
        startIndex = allCalls.length
        if (stats) stats.reusedWalks++
      } else {
        walkPoints = prevWalk.points.slice()
        walkDistances = prevWalk.distances.slice()
        callDistances = prevWalk.callDistances.slice()
        heading = prevWalk.endHeading
        x = walkPoints[walkPoints.length - 1].x
        y = walkPoints[walkPoints.length - 1].y
        startIndex = prevWalk.calls.length
        if (stats) stats.incrementalWalks++
      }
    } else {
      walkPoints = [{ x: NODE_HALF_WIDTH, y: 0 }]
      walkDistances = [0]
      callDistances = [0]
      heading = initialAngle
      x = NODE_HALF_WIDTH
      y = 0
      startIndex = 1
      if (stats) stats.computedWalks++
    }

    const turn = tuning.turnStepDeg * Math.PI / 180
    const lean = tuning.maxLeanDeg * Math.PI / 180
    for (let i = startIndex; i < allCalls.length; i++) {
      if (stats) stats.computedWalkSegments++
      const length = segmentLength(starts[i] - starts[i - 1], tuning)
      if (length === 0) {
        callDistances.push(callDistances[i - 1])
        continue
      }
      const aim = (x - NODE_HALF_WIDTH) + tuning.recenterRange * Math.sin(heading)
      const pRight = Math.max(0, Math.min(1, .5 - aim / (2 * tuning.recenterRange)))
      const nextHeading = Math.max(-lean, Math.min(lean, heading + (hash(`${branch.branchId}/turn/${allCalls[i].firstSequence}`) < pRight ? turn : -turn)))
      const steps = Math.max(1, Math.ceil(length / tuning.sampleGap))
      for (let step = 1; step <= steps; step++) {
        const t = step / steps
        const eased = t * t * (3 - 2 * t)
        const h = heading + (nextHeading - heading) * eased
        x += Math.sin(h) * length / steps
        y += Math.cos(h) * length / steps
        walkPoints.push({ x, y })
        walkDistances.push(callDistances[i - 1] + length * t)
      }
      heading = nextHeading
      callDistances.push(callDistances[i - 1] + length)
    }

    const walkCalls: Array<[number, number]> = allCalls.map((c, idx) => [c.firstSequence, starts[idx]])
    const fullLength = callDistances[callDistances.length - 1]
    const fullDistanceAtTime = (time: number): number => {
      if (!starts.length || time <= starts[0]) return 0
      if (time >= starts[starts.length - 1]) return fullLength
      const index = lowerBound(starts, time)
      const span = starts[index] - starts[index - 1]
      return callDistances[index - 1] + (callDistances[index] - callDistances[index - 1]) * (span > 0 ? (time - starts[index - 1]) / span : 0)
    }
    const totalLength = end === null ? fullLength : fullDistanceAtTime(end)
    let points = walkPoints, pointDistances = walkDistances
    if (end !== null && totalLength < fullLength) {
      const index = lowerBound(walkDistances, totalLength)
      points = walkPoints.slice(0, index)
      pointDistances = walkDistances.slice(0, index)
      if (totalLength > 0 && index < walkDistances.length) {
        const t = (totalLength - walkDistances[index - 1]) / (walkDistances[index] - walkDistances[index - 1])
        points.push({ x: walkPoints[index - 1].x + (walkPoints[index].x - walkPoints[index - 1].x) * t,
          y: walkPoints[index - 1].y + (walkPoints[index].y - walkPoints[index - 1].y) * t })
        pointDistances.push(totalLength)
      }
    }
    if (attach) {
      const direction = points.length > 1
        ? { x: points[1].x - points[0].x, y: points[1].y - points[0].y }
        : { x: Math.sin(initialAngle), y: Math.cos(initialAngle) }
      const normal = { x: Math.cos(attach.heading), y: -Math.sin(attach.heading) }
      const projection = direction.x * normal.x + direction.y * normal.y
      const side: -1 | 1 = projection === 0 ? attach.side : projection > 0 ? 1 : -1
      const fork = {
        x: attach.center.x + side * normal.x * attach.width / 2,
        y: attach.center.y + side * normal.y * attach.width / 2,
      }
      attach.parent.forkPoints.set(branch.branchId, fork)
      root = { x: attach.parent.x + attach.center.x, y: attach.parent.y + attach.center.y }
    }
    const distanceOfCall = new Map(allCalls.map((call, index) => [call.id, callDistances[index]]))

    const chancePositions = new Map<string, number>()
    const distanceAtTime = (time: number): number => Math.min(totalLength, fullDistanceAtTime(time))
    for (const chance of chances) {
      if (chance.speculationStartedAtMs === null || !Number.isFinite(chance.speculationStartedAtMs)) {
        throw new Error(`Chance ${chance.chanceId} 缺少投机起点时间，无法确定它在枝上的位置`)
      }
      chancePositions.set(chance.chanceId, distanceAtTime(chance.speculationStartedAtMs))
    }

    const at = (distance: number): Point => {
      if (points.length === 1) return points[0]
      const index = lowerBound(pointDistances, distance)
      const span = Math.max(1e-6, pointDistances[index] - pointDistances[index - 1])
      const t = Math.max(0, Math.min(1, (distance - pointDistances[index - 1]) / span))
      return {
        x: points[index - 1].x + (points[index].x - points[index - 1].x) * t,
        y: points[index - 1].y + (points[index].y - points[index - 1].y) * t,
      }
    }
    const headingAt = (distance: number): number => {
      if (points.length === 1) return initialAngle
      const index = lowerBound(pointDistances, distance)
      const before = points[index - 1]
      const after = points[index]
      return Math.atan2(after.x - before.x, after.y - before.y)
    }

    const work = [
      ...calls.map(call => ({ d: distanceOfCall.get(call.id) ?? 0, n: 1 })),
      ...kids.map(child => ({ d: chancePositions.get(child.chanceId ?? '') ?? 0, n: count(child) })),
    ].sort((a, b) => a.d - b.d)
    const total = count(branch)
    const remainingAt = (distance: number): number => {
      let remaining = total
      for (const item of work) if (item.d <= distance) remaining -= item.n
      return Math.max(0, remaining)
    }
    const widthAt = makeWidthAt(work, total, startWidth, tuning)

    const childPlacements = placeForks(kids.map(child => {
      const distance = chancePositions.get(child.chanceId ?? '') ?? 0
      return { child, distance, heading: headingAt(distance) }
    }), tuning.childAngleMin, tuning.childAngleMax)
    const sections = contentOf(branch, units, distanceOfCall).map(section => {
      const anchorCall = section.twig ?? section.leaves[0]
      const finished = section.twig ? section.twig.events[0]?.finished_at_ms : anchorCall.startMs
      const finish = typeof finished === 'number' && Number.isFinite(finished) ? finished : anchorCall.startMs! + (anchorCall.durationMs ?? 0)
      const stemDistance = distanceAtTime(finish)
      const point = at(stemDistance)
      const localHeading = headingAt(stemDistance)
      return {
        ...section,
        side: (hash(`${section.id}/side`) < .5 - tuning.stemOppositeBias * Math.sin(localHeading) ? 1 : -1) as -1 | 1,
        ...point,
        y: stemDistance,
        tx: Math.sin(localHeading),
        ty: Math.cos(localHeading),
        nx: Math.cos(localHeading),
        ny: -Math.sin(localHeading),
        width: widthAt(stemDistance),
      }
    })
    const placements = placeStems(sections.map(s => {
      const base = ranged(tuning, 'stemAngle', s.id)
      const min = Math.min(tuning.stemAngleMin, tuning.stemAngleMax), max = Math.max(tuning.stemAngleMin, tuning.stemAngleMax)
      return { id: s.id, distance: s.y, range: s.twig ? stemLength(s.twig.durationMs, tuning) : Math.max(4, tuning.stemWidth), preferred: s.side, base,
        angles: tuning.stemAngleRandom ? Array.from({ length: 8 }, (_, i) => min + (max - min) * i / 7) : [base] }
    }), childPlacements)

    const forkPoints = new Map<string, Point>()
    const widths = pointDistances.map(widthAt)
    const outline = attach ? { points, widths } : startLead(points, widths, initialAngle, tuning.startLeadRatio)
    const maxStem = calls.reduce((max, call) => call.kind === 'model' ? Math.max(max, stemLength(call.durationMs, tuning)) : max, 0)
    const geometry: BranchGeometry = {
      branchId: branch.branchId,
      calls,
      sections,
      x: root.x - NODE_HALF_WIDTH,
      y: root.y,
      width: NODE_WIDTH,
      offsetX: 0,
      offsetY: 0,
      initialAngle,
      height: Math.max(0, points[points.length - 1].y) + maxStem + tuning.leafMax,
      forkPoints,
      chancePositions,
      pathPoints: points,
      pathDistances: pointDistances,
      trunkWidths: widths,
      trunk: trunkOutline(outline.points, outline.widths, initialAngle, tuning.minTrunkWidth),
      bud: {
        base: points[0], tip: rotate({ x: tuning.budLength, y: 0 }, Math.PI / 2 - initialAngle, points[0]),
        angle: Math.PI / 2 - initialAngle, transform: transform(points[0], Math.PI / 2 - initialAngle),
        ellipse: { cx: tuning.budLength / 2, cy: 0, rx: tuning.budLength / 2, ry: tuning.budWidth / 2 },
      },
      chanceCircles: [],
      validationEnd: end === null ? null : (() => {
        const point = at(totalLength), h = headingAt(totalLength), half = widthAt(totalLength) / 2
        return { x1: point.x - Math.cos(h) * half, y1: point.y + Math.sin(h) * half,
          x2: point.x + Math.cos(h) * half, y2: point.y - Math.sin(h) * half, validatedAtMs: end }
      })(),
    }
    sections.forEach(section => {
      const placement = placements.get(section.id)!
      section.side = placement.side
      section.shape = stemGeometry(section, tuning, placement.tilt, at(section.y))
    })
    let boundary: ConnectionSides
    if (points.length > 1) {
      const positions = outline.points.length > points.length
        ? [-tuning.startLeadRatio * widths[0], ...pointDistances] : pointDistances
      boundary = [1, -1].map(side => connectionSide(outlineCurves(outline.points.map((p, i) => {
        const n = normalAt(outline.points, i, initialAngle)
        return { x: p.x + side * n.x * outline.widths[i] / 2, y: p.y + side * n.y * outline.widths[i] / 2 }
      })), positions)) as ConnectionSides
    } else {
      boundary = [connectionSide(trunkSide(geometry, 1)), connectionSide(trunkSide(geometry, -1))]
      for (const side of boundary) { const half = side.positions.at(-1)! / 2; side.positions = side.positions.map(p => p - half) }
    }
    result.set(branch.branchId, geometry)

    if (attach && geometry.calls.length) {
      const { parent, center } = attach
      const convert = (p: Point): Point => ({ x: p.x - center.x + NODE_HALF_WIDTH, y: p.y - center.y })
      const W = geometry.trunkWidths[0]
      const connected = connectSides({ parent: boundaries.get(parent)!, child: boundary,
        position: attach.distance, anchor: center, convert,
        parentDistance: tuning.connectionParentRatio * W, childDistance: tuning.connectionRootRatio * W })
      if (connected) {
        geometry.connection = { ...connectionPath(connected.outline), rootWidth: W }
        boundary = connected.sides
      }
    }

    boundaries.set(geometry, boundary)
    for (const section of sections) {
      const shape = section.shape!, [origin, control, tip] = shape.path.points
      const edges: [Point[], Point[]] = [[], []]
      for (let i = 0; i <= 16; i++) {
        const u = i / 16, v = 1 - u
        const center = rotate({ x: v * v * origin.x + 2 * v * u * control.x + u * u * tip.x, y: v * v * origin.y + 2 * v * u * control.y + u * u * tip.y }, shape.angle, shape.anchor)
        const dx = 2 * v * (control.x - origin.x) + 2 * u * (tip.x - control.x), dy = 2 * v * (control.y - origin.y) + 2 * u * (tip.y - control.y)
        const derivative = rotate({ x: dx, y: dy }, shape.angle, { x: 0, y: 0 }), length = Math.hypot(dx, dy) || 1
        for (const side of [0, 1]) { const sign = side === 0 ? 1 : -1; edges[side].push({ x: center.x - sign * derivative.y / length * shape.width / 2, y: center.y + sign * derivative.x / length * shape.width / 2 }) }
      }
      const sides: [Cubic[], Cubic[]] = [outlineCurves(edges[0]), outlineCurves(edges[1])]
      const connected = connectSides({ parent: boundary, position: section.y, anchor: shape.anchor,
        child: [connectionSide(sides[0]), connectionSide(sides[1])],
        parentDistance: tuning.connectionParentRatio * shape.width, childDistance: tuning.connectionRootRatio * shape.width })
      shape.outline = connectionPath(connected?.outline ?? ordinaryOutline(sides))
      const cap = rotate(tip, shape.angle, shape.anchor)
      shape.cap = { cx: cap.x, cy: cap.y, r: shape.width / 2 }
    }
    next.set(branch.branchId, {
      key, raw: geometry, final: geometry, boundary,
      revision: ++revision,
      walkConfigKey,
      walk: { calls: walkCalls, points: walkPoints, distances: walkDistances, callDistances, endHeading: heading },
      input: { root, initialAngle, startWidth, attach: attach ? { center: attach.center, distance: attach.distance, width: attach.width, side: attach.side, heading: attach.heading } : undefined },
    })

    for (const { child, distance, side, angle } of childPlacements) {
      const point = at(distance)
      const width = widthAt(distance)
      const localHeading = headingAt(distance)
      const childWidth = width * Math.pow(
        count(child) / Math.max(1, remainingAt(distance) + count(child)),
        tuning.widthExponent,
      )
      place(child, { x: geometry.x + point.x, y: geometry.y + point.y }, angle, childWidth,
        { parent: geometry, center: point, distance, width, side, heading: localHeading })
    }
  }

  for (const branch of branches.filter(b => !b.parentBranchId || !visibleIds.has(b.parentBranchId))) {
    place(branch, { x: 0, y: 0 }, 0, tuning.rootWidth)
  }

  for (const geometry of result.values()) {
    const hit = hits.get(geometry.branchId)
    if (hit) {
      const final = withCalls(hit.final, geometry.calls)
      result.set(geometry.branchId, final)
      next.get(geometry.branchId)!.final = final
      continue
    }
    next.get(geometry.branchId)!.raw = { ...geometry, chanceCircles: [] }
    // Even legal sample counts can exceed the engine's argument limit if spread.
    let minX = Infinity, maxX = -Infinity, minY = Infinity, maxY = -Infinity
    const add = (point: Point, radius: number) => {
      minX = Math.min(minX, point.x - radius)
      maxX = Math.max(maxX, point.x + radius)
      minY = Math.min(minY, point.y - radius)
      maxY = Math.max(maxY, point.y + radius)
    }
    const ellipsePoints = (e: EllipseGeometry): Point[] => [-1, 1].flatMap(x => [-1, 1].map(y => ({ x: e.cx + x * e.rx, y: e.cy + y * e.ry })))
    if (geometry.connection) geometry.connection.points.forEach(point => add(point, 0))
    else if (geometry.calls.length) geometry.trunk.points.forEach(point => add(point, geometry.trunk.stroke / 2))
    else ellipsePoints(geometry.bud.ellipse).forEach(point => add(rotate(point, geometry.bud.angle, geometry.bud.base), 0))
    for (const section of geometry.sections) {
      const shape = section.shape!
      const stemPoint = (point: Point) => rotate(point, shape.angle, shape.anchor)
      shape.outline!.points.forEach(point => add(point, 0))
      add({ x: shape.cap!.cx, y: shape.cap!.cy }, shape.cap!.r)
      if (!shape.leaves.length) ellipsePoints({ cx: shape.tip.x, cy: shape.tip.y, rx: shape.tipRadius, ry: shape.tipRadius }).forEach(point => add(stemPoint(point), 0))
      for (const leaf of shape.leaves) {
        const leafPoint = (point: Point) => stemPoint(rotate(point, leaf.angle, leaf.at))
        leaf.outline.points.forEach(point => add(leafPoint(point), leaf.stroke / 2))
        for (const path of [leaf.petiole, leaf.vein]) path.points.forEach(point => add(leafPoint(point), path.stroke / 2))
      }
    }
    if (geometry.validationEnd) {
      add({ x: geometry.validationEnd.x1, y: geometry.validationEnd.y1 }, 1)
      add({ x: geometry.validationEnd.x2, y: geometry.validationEnd.y2 }, 1)
    }
    for (const [chanceId, distance] of geometry.chancePositions) {
      const candidateBranchIds = candidatesByChance.get(chanceId) ?? []
      const onlyChild = candidateBranchIds.length === 1 ? candidateBranchIds[0] : null
      const sample = sampleGeometry(geometry, distance)
      const { x, y } = (onlyChild ? geometry.forkPoints.get(onlyChild) : undefined) ?? sample
      const width = (onlyChild ? result.get(onlyChild)?.trunkWidths[0] : undefined) ?? sample.width
      const circle = { chanceId, candidateBranchIds, x, y, radius: width * tuning.chanceRadiusRatio }
      geometry.chanceCircles.push(circle)
      add(circle, circle.radius)
    }
    geometry.offsetX = -minX
    geometry.offsetY = -minY
    geometry.x += minX
    geometry.y += minY
    geometry.width = Math.max(1, maxX - minX)
    geometry.height = Math.max(1, maxY - minY)
  }
  if (computed && stats) stats.layouts++
  return result
}
