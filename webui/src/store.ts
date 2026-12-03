import { create } from 'zustand'
import { eventStreamUrl, fetchStateEventSet } from './api'
import { applyEvent, emptyRunState, foldEvents, type RunState, type TaskState } from './fold'
import type { ObservationEvent, UiPromptEvent, CommandsListedEvent, UiNotificationEvent } from './types'
import { buildTree, EMPTY_TREE_GRAPH, type TreeGraph } from './components/treeGraph'
import {
  collectFinishedNonAuthorityRoots,
  DEFAULT_TREE_FOLD,
  isBranchFoldable,
  pruneTreeFold,
  type TreeFoldState,
} from './tree/folding'
import { cachedLayoutTree, clearCachedTreeLayout } from './tree/geometry'
import { DEFAULT_TUNING, normalizeTuning, type TreeTuning } from './tree/tuning'

export type ConnectionState =
  | 'idle'
  | 'loading'
  | 'connecting'
  | 'open'
  | 'reconnecting'
  | 'closed'
  | 'error'

export interface DetailAnchor {
  kind: 'tool' | 'model'
  actionId: string | null
  sequences: number[]
}

interface AppStore {
  uiPrompts: Record<string, UiPromptEvent>
  agentCommands: CommandsListedEvent | null
  notification: UiNotificationEvent | null
  treeGraph: TreeGraph
  treeTuning: TreeTuning
  treeFoldByTask: Record<string, TreeFoldState>
  setTreeTuning: (tuning: TreeTuning) => void
  toggleBranchFold: (branchId: string) => void
  expandChanceSubtrees: (chanceId: string) => void
  foldFinishedSubtrees: () => void
  expandAllTreeBranches: () => void
  state: RunState
  connection: ConnectionState
  error: string | null
  selectedTaskId: string | null
  /** null means "follow the current authority window". */
  selectedAuthorityBranchId: string | null
  panelOpen: boolean
  panelView: 'tree' | 'detail'
  selectedBranchId: string | null
  detailAnchor: DetailAnchor | null
  conversationVersions: Record<string, number>
  ingestEvent: (event: ObservationEvent) => void
  start: () => Promise<void>
  stop: () => void
  resync: () => Promise<void>
  selectTask: (taskId: string) => void
  selectAuthorityWindow: (branchId: string | null) => void
  setPanelOpen: (open: boolean) => void
  openBranch: (branchId: string, anchor?: DetailAnchor | null) => void
  showTree: () => void
  dismissError: () => void
}

let source: EventSource | null = null
let generation = 0
let started = false

function foldInteraction(state: Pick<AppStore, 'uiPrompts' | 'agentCommands' | 'notification'>, event: ObservationEvent) {
  let { uiPrompts, agentCommands, notification } = state
  if (event.event === 'ui_prompt_requested') uiPrompts = { ...uiPrompts, [event.prompt_id]: event }
  if (event.event === 'ui_prompt_resolved') {
    uiPrompts = { ...uiPrompts }
    delete uiPrompts[event.prompt_id]
  }
  if (event.event === 'commands_listed') agentCommands = event
  if (event.event === 'ui_notification') notification = event
  if (event.event === 'authority_changed') uiPrompts = Object.fromEntries(Object.entries(uiPrompts).filter(([, prompt]) => prompt.branch_id === event.branch_id))
  if (event.event === 'run_status' && !event.connected) uiPrompts = {}
  return { uiPrompts, agentCommands, notification }
}

function readPanelOpen(): boolean {
  try {
    const stored = window.localStorage.getItem('ascout.panel')
    if (stored !== null) return stored !== 'closed'
  } catch {
  }
  return !window.matchMedia('(max-width: 1020px)').matches
}

function closeSource(): void {
  source?.close()
  source = null
}

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

function pickTask(state: RunState, current: string | null): string | null {
  if (current && state.tasks[current]) return current
  return state.taskOrder.at(-1) ?? null
}

function foldForTask(foldByTask: Record<string, TreeFoldState>, taskId: string | null): TreeFoldState {
  if (!taskId) return DEFAULT_TREE_FOLD
  return foldByTask[taskId] ?? DEFAULT_TREE_FOLD
}

export const useAppStore = create<AppStore>((set, get) => {
  let previousTask: TaskState | null = null
  let previousFold: TreeFoldState = DEFAULT_TREE_FOLD

  function graphFor(
    state: RunState,
    taskId: string | null,
    tuning = get().treeTuning,
    foldByTask = get().treeFoldByTask,
  ) {
    const task = taskId ? state.tasks[taskId] ?? null : null
    const fold = foldForTask(foldByTask, taskId)
    const { treeGraph, treeTuning } = get()
    const previous = previousTask
    const prevFold = previousFold
    previousTask = task
    previousFold = fold
    if (!task && previous) clearCachedTreeLayout()
    if (
      tuning === treeTuning &&
      fold === prevFold &&
      (task === previous || (
        task && previous &&
        task.taskId === previous.taskId &&
        task.branches === previous.branches &&
        task.branchOrder === previous.branchOrder &&
        task.chances === previous.chances &&
        task.authority === previous.authority
      ))
    ) {
      return treeGraph
    }
    return buildTree(task, tuning, cachedLayoutTree, task?.taskId === previous?.taskId ? treeGraph : undefined, fold)
  }

  function updateTaskFold(updater: (task: TaskState, current: TreeFoldState) => TreeFoldState): void {
    const { state, selectedTaskId, treeFoldByTask, treeTuning } = get()
    if (!selectedTaskId) return
    const task = state.tasks[selectedTaskId]
    if (!task) return
    const current = foldForTask(treeFoldByTask, selectedTaskId)
    const nextFold = pruneTreeFold(task, updater(task, current))
    if (
      nextFold === current ||
      (
        nextFold.collapsedSubtrees.length === current.collapsedSubtrees.length &&
        nextFold.collapsedSubtrees.every((id, i) => id === current.collapsedSubtrees[i])
      )
    ) {
      return
    }
    const nextFoldByTask = { ...treeFoldByTask, [selectedTaskId]: nextFold }
    set({
      treeFoldByTask: nextFoldByTask,
      treeGraph: graphFor(state, selectedTaskId, treeTuning, nextFoldByTask),
    })
  }

  function openSource(after: number, currentGeneration: number): void {
    closeSource()
    const stream = new EventSource(eventStreamUrl(after))
    source = stream
    let errors = 0

    stream.onopen = () => {
      if (currentGeneration !== generation) return
      if (errors > 0) { void get().resync(); return }
      errors = 0
      set({ connection: 'open', error: null })
    }

    stream.addEventListener('system-warning', (message) => {
      if (currentGeneration === generation) set({ error: JSON.parse((message as MessageEvent).data) as string })
    })

    stream.onmessage = (message) => {
      if (currentGeneration !== generation) return
      let event: ObservationEvent
      try {
        event = JSON.parse(message.data) as ObservationEvent
      } catch {
        set({ error: '收到无法解析的观察事件' })
        return
      }
      const last = get().state.sequence
      if (event.sequence <= last) return
      if (event.sequence !== last + 1) {
        void get().resync()
        return
      }
      get().ingestEvent(event)
      if (event.event === 'run_status' && !event.connected) {
        closeSource()
        set({ connection: 'closed' })
      }
    }

    stream.onerror = () => {
      if (currentGeneration !== generation) return
      errors += 1
      if (errors > 3) {
        void get().resync()
        return
      }
      set({ connection: 'reconnecting', uiPrompts: {} })
    }
  }

  function loadStateEventSet(events: ObservationEvent[]): void {
    let interaction = { uiPrompts: {} as Record<string, UiPromptEvent>, agentCommands: null as CommandsListedEvent | null, notification: null as UiNotificationEvent | null }
    for (const event of events) interaction = foldInteraction(interaction, event)
    const state = foldEvents(events)
    const selectedTaskId = pickTask(state, get().selectedTaskId)
    const task = selectedTaskId ? state.tasks[selectedTaskId] : null
    const explicit = get().selectedAuthorityBranchId
    const selectedAuthorityBranchId =
      explicit && task?.branches[explicit] ? explicit : null
    // Prune stale fold state for tasks/branches no longer present after resync.
    const existingFold = get().treeFoldByTask
    const prunedFoldByTask: Record<string, TreeFoldState> = {}
    for (const [id, fold] of Object.entries(existingFold)) {
      if (state.tasks[id]) prunedFoldByTask[id] = pruneTreeFold(state.tasks[id], fold)
    }
    set({
      ...interaction,
      state,
      selectedTaskId,
      selectedAuthorityBranchId,
      conversationVersions: {},
      treeFoldByTask: prunedFoldByTask,
      treeGraph: graphFor(state, selectedTaskId, get().treeTuning, prunedFoldByTask),
    })
  }

  return {
    uiPrompts: {}, agentCommands: null, notification: null,
    treeGraph: EMPTY_TREE_GRAPH,
    treeFoldByTask: {},
    treeTuning: (() => {
      try {
        const stored = window.localStorage.getItem('ascout-tree-tuning')
        return stored ? normalizeTuning(JSON.parse(stored)) : DEFAULT_TUNING
      } catch { return DEFAULT_TUNING }
    })(),
    setTreeTuning(tuning) {
      const { state, selectedTaskId, treeTuning } = get()
      if ((Object.keys(DEFAULT_TUNING) as Array<keyof TreeTuning>).every(key => Object.is(treeTuning[key], tuning[key]))) return
      set({ treeTuning: tuning, treeGraph: graphFor(state, selectedTaskId, tuning) })
    },
    toggleBranchFold(branchId) {
      updateTaskFold((task, current) => {
        const exists = current.collapsedSubtrees.includes(branchId)
        if (exists) {
          return { ...current, collapsedSubtrees: current.collapsedSubtrees.filter(id => id !== branchId) }
        }
        if (!isBranchFoldable(task, branchId)) return current
        return { ...current, collapsedSubtrees: [...current.collapsedSubtrees, branchId] }
      })
    },
    expandChanceSubtrees(chanceId) {
      updateTaskFold((task, current) => {
        const next = current.collapsedSubtrees.filter(id => task.branches[id]?.chanceId !== chanceId)
        return next.length === current.collapsedSubtrees.length ? current : { ...current, collapsedSubtrees: next }
      })
    },
    foldFinishedSubtrees() {
      updateTaskFold((task, current) => {
        const roots = collectFinishedNonAuthorityRoots(task)
        if (roots.length === 0) return current
        const merged = new Set(current.collapsedSubtrees)
        for (const id of roots) merged.add(id)
        return { ...current, collapsedSubtrees: [...merged] }
      })
    },
    expandAllTreeBranches() {
      updateTaskFold(() => DEFAULT_TREE_FOLD)
    },
    state: emptyRunState(),
    connection: 'idle',
    error: null,
    selectedTaskId: null,
    selectedAuthorityBranchId: null,
    panelOpen: readPanelOpen(),
    panelView: 'tree',
    selectedBranchId: null,
    detailAnchor: null,
    conversationVersions: {},

    async start() {
      if (started) return
      started = true
      await get().resync()
    },

    stop() {
      started = false
      generation += 1
      closeSource()
      previousTask = null
      previousFold = DEFAULT_TREE_FOLD
      clearCachedTreeLayout()
      set({
        treeGraph: EMPTY_TREE_GRAPH,
        treeFoldByTask: {},
        conversationVersions: {},
        connection: 'idle',
        uiPrompts: {},
      })
    },

    async resync() {
      const currentGeneration = ++generation
      closeSource()
      set({ connection: 'loading', error: null })
      try {
        const stateEventSet = await fetchStateEventSet()
        if (currentGeneration !== generation) return
        loadStateEventSet(stateEventSet.events)
        set({ connection: 'connecting' })
        openSource(stateEventSet.sequence, currentGeneration)
      } catch (error) {
        if (currentGeneration !== generation) return
        set({ connection: 'error', error: errorText(error) })
      }
    },

    ingestEvent(event) {
      const state = applyEvent(get().state, event)
      const selectedTaskId = pickTask(state, get().selectedTaskId)
      const task = selectedTaskId ? state.tasks[selectedTaskId] : null
      const explicit = get().selectedAuthorityBranchId
      const selectedAuthorityBranchId =
        explicit && task?.branches[explicit] ? explicit : null

      let conversationVersions = get().conversationVersions
      if (event.event === 'conversation_updated') {
        conversationVersions = {
          ...conversationVersions,
          [event.branch_id]: (conversationVersions[event.branch_id] ?? 0) + 1,
        }
      }
      if (event.event === 'authority_changed') {
        conversationVersions = {
          ...conversationVersions,
          [event.branch_id]: (conversationVersions[event.branch_id] ?? 0) + 1,
        }
        if (event.previous_authority) {
          conversationVersions[event.previous_authority] =
            (conversationVersions[event.previous_authority] ?? 0) + 1
        }
      }

      // If a folded candidate is promoted to authority, prune it out of collapsedSubtrees automatically.
      let treeFoldByTask = get().treeFoldByTask
      if (event.event === 'authority_changed' && selectedTaskId && treeFoldByTask[selectedTaskId]) {
        const pruned = pruneTreeFold(task, treeFoldByTask[selectedTaskId])
        if (pruned !== treeFoldByTask[selectedTaskId]) {
          treeFoldByTask = { ...treeFoldByTask, [selectedTaskId]: pruned }
        }
      }

      const skipTree =
        event.event === 'conversation_updated' &&
        selectedTaskId === event.task_id &&
        get().treeGraph.latestNodeId === `branch:${event.branch_id}`

      set({
        ...foldInteraction(get(), event),
        state,
        selectedTaskId,
        selectedAuthorityBranchId,
        conversationVersions,
        treeFoldByTask,
        treeGraph: skipTree ? get().treeGraph : graphFor(state, selectedTaskId, get().treeTuning, treeFoldByTask),
      })
    },

    selectTask(taskId) {
      set({ selectedTaskId: taskId, selectedAuthorityBranchId: null, treeGraph: graphFor(get().state, taskId) })
    },

    selectAuthorityWindow(branchId) {
      set({ selectedAuthorityBranchId: branchId })
    },

    setPanelOpen(open) {
      try {
        window.localStorage.setItem('ascout.panel', open ? 'open' : 'closed')
      } catch {
      }
      set(
        open
          ? { panelOpen: true }
          : {
              panelOpen: false,
              panelView: 'tree',
              selectedBranchId: null,
              detailAnchor: null,
            },
      )
    },

    openBranch(branchId, anchor = null) {
      try {
        window.localStorage.setItem('ascout.panel', 'open')
      } catch {
      }
      set({
        selectedBranchId: branchId,
        panelView: 'detail',
        panelOpen: true,
        detailAnchor: anchor,
      })
    },

    showTree() {
      set({ panelView: 'tree', selectedBranchId: null, detailAnchor: null })
    },

    dismissError() {
      set({ error: null })
    },
  }
})
