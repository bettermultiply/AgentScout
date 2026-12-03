import { authorityPath, type TaskState } from '../fold'
import type { BranchFlowNode } from '../components/BranchNode'
import {
  computeFoldedTreeView,
  DEFAULT_TREE_FOLD,
  isBranchFoldable,
  layoutTree,
  type FoldedTreeView,
  type TreeFoldState,
  type TreeLayoutOptions,
  type TreeTuning,
} from '../tree'

export interface TreeGraph {
  nodes: BranchFlowNode[]
  latestNodeId: string | null
  error: string | null
  hiddenBranchCount: number
  foldableFinishedCount: number
}

export const EMPTY_TREE_GRAPH: TreeGraph = {
  nodes: [],
  latestNodeId: null,
  error: null,
  hiddenBranchCount: 0,
  foldableFinishedCount: 0,
}

type LayoutFn = (task: TaskState, tuning: TreeTuning, options?: TreeLayoutOptions) => ReturnType<typeof layoutTree>

export function buildTree(
  task: TaskState | null,
  tuning: TreeTuning,
  layout: LayoutFn = layoutTree,
  previous?: TreeGraph,
  fold: TreeFoldState | FoldedTreeView = DEFAULT_TREE_FOLD,
): TreeGraph {
  if (!task) return EMPTY_TREE_GRAPH
  const folded: FoldedTreeView = 'hiddenBranchIds' in fold ? fold : computeFoldedTreeView(task, fold)
  const path = authorityPath(task)
  let geometry: ReturnType<typeof layoutTree>
  try {
    geometry = layout(task, tuning, { hiddenBranchIds: folded.hiddenBranchIds })
  } catch (error) {
    return {
      ...EMPTY_TREE_GRAPH,
      error: error instanceof Error ? error.message : String(error),
    }
  }

  const nodes: BranchFlowNode[] = []
  const previousNodes = new Map(previous?.nodes.map(node => [node.id, node]))
  const drawn = new Set<string>()
  const depth = new Map<string, number>()
  const branchDepth = (branchId: string): number => {
    const cached = depth.get(branchId)
    if (cached !== undefined) return cached
    const parentId = task.branches[branchId]?.parentBranchId
    const value = parentId && !folded.hiddenBranchIds.has(parentId)
      ? branchDepth(parentId) + 1
      : 0
    depth.set(branchId, value)
    return value
  }
  let latestNodeId: string | null = null
  let latestSequence = -1

  for (const branchId of task.branchOrder) {
    if (folded.hiddenBranchIds.has(branchId)) continue
    const branch = task.branches[branchId]
    const layoutGeom = geometry.get(branchId)
    if (!branch || !layoutGeom) continue

    const isAuthorityPath = path.has(branchId)
    const isCurrentAuthority = task.authority === branchId
    const foldable = isBranchFoldable(task, branchId)

    const id = `branch:${branchId}`
    const old = previousNodes.get(id)
    const zIndex = 100 - branchDepth(branchId)
    const oldData = old?.data
    const childForks = oldData?.geometry === layoutGeom &&
      oldData.childForks.length === layoutGeom.chanceCircles.length &&
      oldData.childForks.every((fork, i) => {
        const circle = layoutGeom.chanceCircles[i]
        const foldedSummary = folded.foldedByChance.get(circle.chanceId)
        return fork.chance === (task.chances[circle.chanceId] ?? null) &&
          fork.foldedCount === (foldedSummary?.hiddenBranchCount ?? 0)
      })
      ? oldData.childForks
      : layoutGeom.chanceCircles.map(circle => {
          const foldedSummary = folded.foldedByChance.get(circle.chanceId)
          return {
            ...circle,
            chance: task.chances[circle.chanceId] ?? null,
            foldedCount: foldedSummary?.hiddenBranchCount ?? 0,
          }
        })
    const data = oldData &&
      oldData.branch === branch &&
      oldData.geometry === layoutGeom &&
      oldData.tuning === tuning &&
      oldData.isAuthorityPath === isAuthorityPath &&
      oldData.isCurrentAuthority === isCurrentAuthority &&
      oldData.foldable === foldable &&
      oldData.childForks === childForks
      ? oldData
      : {
          branch,
          geometry: layoutGeom,
          tuning,
          isAuthorityPath,
          isCurrentAuthority,
          foldable,
          childForks,
        }

    nodes.push(old && old.data === data && old.zIndex === zIndex ? old : {
      id,
      type: 'branch',
      position: old && old.position.x === layoutGeom.x && old.position.y === layoutGeom.y ? old.position : { x: layoutGeom.x, y: layoutGeom.y },
      width: layoutGeom.width,
      height: layoutGeom.height,
      data,
      draggable: false,
      selectable: false,
      focusable: false,
      zIndex,
    })
    drawn.add(branchId)

    if (branch.lastEventSequence > latestSequence) {
      latestSequence = branch.lastEventSequence
      latestNodeId = `branch:${branchId}`
    }
  }

  for (const chance of Object.values(task.chances)) {
    if (chance.lastEventSequence > latestSequence && drawn.has(chance.parentBranchId)) {
      latestSequence = chance.lastEventSequence
      latestNodeId = `branch:${chance.parentBranchId}`
    }
  }

  const sameNodes = previous && nodes.length === previous.nodes.length && nodes.every((node, i) => node === previous.nodes[i])
  if (
    sameNodes &&
    previous.error === null &&
    previous.latestNodeId === latestNodeId &&
    previous.hiddenBranchCount === folded.hiddenCount &&
    previous.foldableFinishedCount === folded.foldableFinishedCount
  ) {
    return previous
  }
  return {
    nodes: sameNodes ? previous.nodes : nodes,
    latestNodeId,
    error: null,
    hiddenBranchCount: folded.hiddenCount,
    foldableFinishedCount: folded.foldableFinishedCount,
  }
}
