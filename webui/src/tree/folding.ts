import { authorityPath, isTerminalStatus, type BranchState, type TaskState } from '../fold'

export interface TreeFoldState {
  /** Branch IDs whose subtrees (including themselves) are folded into their parent's Chance marker. */
  collapsedSubtrees: readonly string[]
}

export const DEFAULT_TREE_FOLD: TreeFoldState = {
  collapsedSubtrees: [],
}

export interface FoldedChanceSummary {
  chanceId: string
  collapsedRootIds: string[]
  hiddenBranchCount: number
}

export interface FoldedTreeView {
  hiddenBranchIds: Set<string>
  foldedByChance: Map<string, FoldedChanceSummary>
  hiddenCount: number
  foldableFinishedCount: number
}

function buildChildrenMap(task: TaskState): Map<string, BranchState[]> {
  const childrenByParent = new Map<string, BranchState[]>()
  for (const branchId of task.branchOrder) {
    const branch = task.branches[branchId]
    if (!branch || branch.parentBranchId === null) continue
    const list = childrenByParent.get(branch.parentBranchId)
    if (list) list.push(branch)
    else childrenByParent.set(branch.parentBranchId, [branch])
  }
  return childrenByParent
}

export function isBranchFoldable(task: TaskState | null, branchId: string): boolean {
  if (!task) return false
  const branch = task.branches[branchId]
  if (!branch || branch.parentBranchId === null) return false
  return !authorityPath(task).has(branchId)
}

export function collectSubtreeIds(
  rootId: string,
  childrenByParent: ReadonlyMap<string, BranchState[]>,
  out = new Set<string>(),
): Set<string> {
  const stack = [rootId]
  while (stack.length > 0) {
    const id = stack.pop()!
    if (out.has(id)) continue
    out.add(id)
    const kids = childrenByParent.get(id)
    if (!kids) continue
    for (const child of kids) stack.push(child.branchId)
  }
  return out
}

/**
 * Returns the minimal set of top-level terminal non-authority subtree roots
 * that can be collapsed to hide all finished side branches.
 */
export function collectFinishedNonAuthorityRoots(task: TaskState | null): string[] {
  if (!task) return []
  const authPath = authorityPath(task)
  const isFinishedNonAuthority = (branch: BranchState | undefined): boolean =>
    Boolean(branch && branch.parentBranchId !== null && !authPath.has(branch.branchId) && isTerminalStatus(branch.status))

  const roots: string[] = []
  for (const branchId of task.branchOrder) {
    const branch = task.branches[branchId]
    if (!isFinishedNonAuthority(branch)) continue
    const parent = branch.parentBranchId ? task.branches[branch.parentBranchId] : undefined
    if (isFinishedNonAuthority(parent)) continue
    roots.push(branchId)
  }
  return roots
}

export function pruneTreeFold(task: TaskState | null, fold: TreeFoldState): TreeFoldState {
  if (!task) return DEFAULT_TREE_FOLD
  if (fold.collapsedSubtrees.length === 0) return fold
  const authPath = authorityPath(task)
  const kept = fold.collapsedSubtrees.filter(
    id => Boolean(task.branches[id]) && task.branches[id].parentBranchId !== null && !authPath.has(id),
  )
  if (kept.length === fold.collapsedSubtrees.length) return fold
  return { collapsedSubtrees: kept }
}

export function computeFoldedTreeView(
  task: TaskState | null,
  fold: TreeFoldState = DEFAULT_TREE_FOLD,
): FoldedTreeView {
  const hiddenBranchIds = new Set<string>()
  const foldedByChance = new Map<string, FoldedChanceSummary>()
  if (!task) {
    return {
      hiddenBranchIds,
      foldedByChance,
      hiddenCount: 0,
      foldableFinishedCount: 0,
    }
  }

  const childrenByParent = buildChildrenMap(task)
  const authPath = authorityPath(task)

  for (const rootId of new Set(fold.collapsedSubtrees)) {
    const branch = task.branches[rootId]
    if (!branch || branch.parentBranchId === null) continue
    if (authPath.has(rootId)) continue
    if (hiddenBranchIds.has(rootId)) continue
    const subtree = collectSubtreeIds(rootId, childrenByParent)
    for (const id of subtree) hiddenBranchIds.add(id)
    if (branch.chanceId && !hiddenBranchIds.has(branch.parentBranchId)) {
      const existing = foldedByChance.get(branch.chanceId)
      if (existing) {
        existing.collapsedRootIds.push(rootId)
        existing.hiddenBranchCount += subtree.size
      } else {
        foldedByChance.set(branch.chanceId, {
          chanceId: branch.chanceId,
          collapsedRootIds: [rootId],
          hiddenBranchCount: subtree.size,
        })
      }
    }
  }

  const finishedRoots = collectFinishedNonAuthorityRoots(task)
  let foldableFinishedCount = 0
  for (const id of finishedRoots) {
    if (!hiddenBranchIds.has(id)) foldableFinishedCount++
  }

  return {
    hiddenBranchIds,
    foldedByChance,
    hiddenCount: hiddenBranchIds.size,
    foldableFinishedCount,
  }
}
