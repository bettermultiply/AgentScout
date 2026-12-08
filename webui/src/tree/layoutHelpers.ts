import type { ClosedPath, Cubic } from '../geometry/curves'

type Side = -1 | 1
type Point = { x: number; y: number }
interface Fork { distance: number; heading: number }

export function placeForks<T extends Fork>(forks: T[], angleMin: number, angleMax: number) {
  const min = Math.min(angleMin, angleMax)
  const max = Math.max(angleMin, angleMax)
  const ordered = [...forks].sort((a, b) => a.distance - b.distance)
  const last = { [-1]: -Infinity, [1]: -Infinity }
  const placements: Array<T & { side: Side; angleDeg: number; angle: number }> = []
  for (let start = 0; start < ordered.length;) {
    const { distance, heading } = ordered[start]
    let end = start + 1
    while (end < ordered.length && ordered[end].distance === distance) end++
    const headingDeg = heading * 180 / Math.PI
    const limit = { [-1]: Math.min(max, 90 + headingDeg), [1]: Math.min(max, 90 - headingDeg) }
    const count = { [-1]: 0, [1]: 0 }
    const sides: Side[] = []
    for (let i = start; i < end; i++) {
      const preferred: Side = last[-1] < last[1] || (last[-1] === last[1] && headingDeg > 0) ? -1 : 1
      const side = limit[preferred] + 1e-9 >= min ? preferred : preferred === 1 ? -1 : 1
      sides.push(side)
      count[side]++
      last[side] = distance
    }
    const rank = { [-1]: 0, [1]: 0 }
    for (let i = start; i < end; i++) {
      const side = sides[i - start]
      const share = (++rank[side] - .5) / count[side]
      const angleDeg = min + share * Math.max(0, limit[side] - min)
      placements.push({ ...ordered[i], side, angleDeg, angle: heading + side * angleDeg * Math.PI / 180 })
    }
    start = end
  }
  return placements
}

export function makeWidthAt(
  items: { d: number; n: number }[],
  total: number,
  startWidth: number,
  tuning: { widthExponent: number; minTrunkWidth: number },
): (distance: number) => number {
  const width = (remaining: number) => Math.max(
    tuning.minTrunkWidth,
    startWidth * Math.pow(total ? remaining / total : 1, tuning.widthExponent),
  )
  const anchors = [{ d: 0, w: width(total) }]
  let remaining = total
  for (const item of items) {
    remaining -= item.n
    const anchor = { d: item.d, w: width(Math.max(0, remaining)) }
    if (Math.abs(anchor.d - anchors[anchors.length - 1].d) < 1e-9) anchors[anchors.length - 1] = anchor
    else anchors.push(anchor)
  }
  return (distance: number): number => {
    if (distance <= anchors[0].d) return anchors[0].w
    if (distance >= anchors[anchors.length - 1].d) return anchors[anchors.length - 1].w
    let low = 1
    let high = anchors.length - 1
    while (low < high) {
      const mid = (low + high) >>> 1
      if (anchors[mid].d < distance) low = mid + 1
      else high = mid
    }
    const before = anchors[low - 1], after = anchors[low]
    const t = (distance - before.d) / (after.d - before.d)
    return before.w + (after.w - before.w) * (t * t * (3 - 2 * t))
  }
}

export function startLead(
  points: Point[],
  widths: number[],
  initialAngle: number,
  ratio: number,
): { points: Point[]; widths: number[] } {
  if (points.length < 2 || ratio <= 0) return { points, widths }
  const dx = points[1].x - points[0].x, dy = points[1].y - points[0].y
  const length = Math.hypot(dx, dy)
  const directionX = length > 0 ? dx / length : Math.sin(initialAngle)
  const directionY = length > 0 ? dy / length : Math.cos(initialAngle)
  const distance = ratio * widths[0]
  return {
    points: [{ x: points[0].x - directionX * distance, y: points[0].y - directionY * distance }, ...points],
    widths: [widths[0], ...widths],
  }
}

export interface StemNeighbor { distance: number; side: -1 | 1; angleDeg: number }
export interface StemCandidate {
  id: string
  distance: number
  range: number
  preferred: -1 | 1
  base: number
  angles: number[]
}

export function placeStems(stems: StemCandidate[], children: StemNeighbor[]): Map<string, { side: -1 | 1; tilt: number }> {
  const placed: StemNeighbor[] = []
  const result = new Map<string, { side: -1 | 1; tilt: number }>()
  for (const stem of [...stems].sort((a, b) => a.distance - b.distance)) {
    const choices = ([-1, 1] as const).map(side => {
      const nearby = [...children, ...placed].filter(n => n.side === side && Math.abs(n.distance - stem.distance) <= stem.range)
      const choices = stem.angles.map(tilt => ({ tilt, clearance: nearby.reduce((gap, n) => Math.min(gap, Math.abs(90 - tilt - n.angleDeg)), Infinity) }))
      choices.sort((a, b) => (a.clearance === b.clearance ? 0 : a.clearance > b.clearance ? -1 : 1) || Math.abs(a.tilt - stem.base) - Math.abs(b.tilt - stem.base) || a.tilt - b.tilt)
      return { side, ...choices[0] }
    })
    choices.sort((a, b) => (a.clearance === b.clearance ? 0 : a.clearance > b.clearance ? -1 : 1) || Number(b.side === stem.preferred) - Number(a.side === stem.preferred))
    const best = choices[0]
    result.set(stem.id, { side: best.side, tilt: best.tilt })
    placed.push({ distance: stem.distance, side: best.side, angleDeg: 90 - best.tilt })
  }
  return result
}

export function ordinaryOutline([a, b]: [Cubic[], Cubic[]]): ClosedPath {
  return {
    start: a[0].start,
    segments: [
      ...a.map(c => ({ kind: 'cubic' as const, c1: c.c1, c2: c.c2, end: c.end })),
      { kind: 'line', end: b[b.length - 1].end },
      ...[...b].reverse().map(c => ({ kind: 'cubic' as const, c1: c.c2, c2: c.c1, end: c.start })),
      { kind: 'line', end: a[0].start },
    ],
  }
}
