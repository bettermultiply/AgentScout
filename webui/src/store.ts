import { create } from 'zustand'
import {
  createRun,
  fetchPolicies,
  fetchRuns,
  fetchRunStateEventSet,
  runEventStreamUrl,
} from './api'
import { applyEvent, emptyRunState, foldEvents, type RunState, type TaskState } from './fold'
import type {
  CommandsListedEvent,
  CreateRunPayload,
  HistoryRunSummary,
  ObservationEvent,
  UiNotificationEvent,
  UiPromptEvent,
} from './types'
import { buildTree, EMPTY_TREE_GRAPH, type TreeGraph } from './components/treeGraph'
import {
  collectFinishedNonAuthorityRoots,
  DEFAULT_TREE_FOLD,
  isBranchFoldable,
  pruneTreeFold,
  type TreeFoldState,
} from './tree/folding'
import { cachedLayoutTree, clearCachedTreeLayout } from './tree/geometry'
import { DEFAULT_TUNING, normalizeTuning, removeTuningParams, type TreeTuning } from './tree/tuning'

type ConnectionState =
  | 'idle'
  | 'loading'
  | 'connecting'
  | 'open'
  | 'reconnecting'
  | 'dormant'
  | 'closed'
  | 'error'

type UiTheme = 'dark' | 'light'
type TreeStyle = 'schematic' | 'organic'

export interface DetailAnchor {
  kind: 'tool' | 'model'
  actionId: string | null
  sequences: number[]
}

interface AppStore {
  uiPrompts: Record<string, UiPromptEvent>
  agentCommands: CommandsListedEvent | null
  notification: UiNotificationEvent | null
  theme: UiTheme
  toggleTheme: () => void
  treeStyle: TreeStyle
  setTreeStyle: (style: TreeStyle) => void
  treeGraph: TreeGraph
  treeTuning: TreeTuning
  treeFoldByTask: Record<string, TreeFoldState>
  setTreeTuning: (tuning: TreeTuning) => void
  toggleBranchFold: (branchId: string) => void
  expandChanceSubtrees: (chanceId: string) => void
  foldFinishedSubtrees: () => void
  expandAllTreeBranches: () => void
  activeRunId: string | null
  activeRunLive: boolean
  activeRunResumable: boolean
  historyOpen: boolean
  historyLoading: boolean
  historyError: string | null
  runs: HistoryRunSummary[]
  policies: string[]
  defaultPolicy: string
  policiesLoading: boolean
  policiesError: string | null
  fetchPolicies: () => Promise<void>
  creatingRun: boolean
  setHistoryOpen: (open: boolean) => void
  refreshRuns: () => Promise<void>
  selectRun: (runId: string, taskId?: string | null) => Promise<void>
  createNewRun: (payload?: CreateRunPayload) => Promise<void>
  attachActiveRunStream: () => void
  state: RunState
  connection: ConnectionState
  error: string | null
  selectedTaskId: string | null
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
  setPanelOpen: (open: boolean) => void
  selectBranch: (branchId: string | null, anchor?: DetailAnchor | null) => void
  openBranch: (branchId: string, anchor?: DetailAnchor | null) => void
  showTree: () => void
  dismissError: () => void
}

let source: EventSource | null = null
let generation = 0
let started = false

function readTheme(): UiTheme {
  try {
    const stored = window.localStorage.getItem('ascout.theme')
    if (stored === 'light' || stored === 'dark') return stored
  } catch {
  }
  return 'dark'
}

function applyThemeToDocument(theme: UiTheme): void {
  if (typeof document === 'undefined') return
  document.documentElement.classList.remove('dark', 'light')
  document.documentElement.classList.add(theme)
}

function readTreeStyle(): TreeStyle {
  try {
    const stored = window.localStorage.getItem('ascout.treeStyle')
    if (stored === 'organic' || stored === 'schematic') return stored
  } catch {
  }
  return 'schematic'
}

function foldInteraction(
  state: Pick<AppStore, 'uiPrompts' | 'agentCommands' | 'notification'>,
  event: ObservationEvent,
) {
  let { uiPrompts, agentCommands, notification } = state
  if (event.event === 'ui_prompt_requested') uiPrompts = { ...uiPrompts, [event.prompt_id]: event }
  if (event.event === 'ui_prompt_resolved') {
    uiPrompts = { ...uiPrompts }
    delete uiPrompts[event.prompt_id]
  }
  if (event.event === 'commands_listed') agentCommands = event
  if (event.event === 'ui_notification') notification = event
  if (event.event === 'authority_changed') {
    uiPrompts = Object.fromEntries(
      Object.entries(uiPrompts).filter(([, prompt]) => prompt.branch_id === event.branch_id),
    )
  }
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

function foldKey(runId: string | null, taskId: string | null): string | null {
  if (!taskId) return null
  return runId ? `${runId}:${taskId}` : taskId
}

function foldForTask(
  foldByTask: Record<string, TreeFoldState>,
  runId: string | null,
  taskId: string | null,
): TreeFoldState {
  const key = foldKey(runId, taskId)
  if (!key) return DEFAULT_TREE_FOLD
  return foldByTask[key] ?? DEFAULT_TREE_FOLD
}

const initialTheme = readTheme()
applyThemeToDocument(initialTheme)

export const useAppStore = create<AppStore>((set, get) => {
  let previousTask: TaskState | null = null
  let previousRunId: string | null = null
  let previousFold: TreeFoldState = DEFAULT_TREE_FOLD

  function graphFor(
    state: RunState,
    taskId: string | null,
    tuning = get().treeTuning,
    foldByTask = get().treeFoldByTask,
    runId = get().activeRunId,
  ) {
    const task = taskId ? state.tasks[taskId] ?? null : null
    const fold = foldForTask(foldByTask, runId, taskId)
    const { treeGraph, treeTuning } = get()
    const previous = previousTask
    const prevRunId = previousRunId
    const prevFold = previousFold
    previousTask = task
    previousRunId = runId
    previousFold = fold
    if ((!task && previous) || runId !== prevRunId) clearCachedTreeLayout()
    if (
      runId === prevRunId &&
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
    const reusableGraph =
      runId === prevRunId && task?.taskId === previous?.taskId ? treeGraph : undefined
    return buildTree(task, tuning, cachedLayoutTree, reusableGraph, fold)
  }

  function updateTaskFold(updater: (task: TaskState, current: TreeFoldState) => TreeFoldState): void {
    const { state, selectedTaskId, activeRunId, treeFoldByTask, treeTuning } = get()
    const key = foldKey(activeRunId, selectedTaskId)
    if (!selectedTaskId || !key) return
    const task = state.tasks[selectedTaskId]
    if (!task) return
    const current = foldForTask(treeFoldByTask, activeRunId, selectedTaskId)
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
    const nextFoldByTask = { ...treeFoldByTask, [key]: nextFold }
    set({
      treeFoldByTask: nextFoldByTask,
      treeGraph: graphFor(state, selectedTaskId, treeTuning, nextFoldByTask, activeRunId),
    })
  }

  function openSource(runId: string, after: number, currentGeneration: number): void {
    closeSource()
    const stream = new EventSource(runEventStreamUrl(runId, after))
    source = stream
    let errors = 0

    stream.onopen = () => {
      if (currentGeneration !== generation) return
      if (errors > 0) { void get().resync(); return }
      errors = 0
      set({ connection: 'open', activeRunLive: true, error: null })
    }

    stream.addEventListener('system-warning', (message) => {
      if (currentGeneration === generation) {
        set({ error: JSON.parse((message as MessageEvent).data) as string })
      }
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
        set({ connection: 'dormant', activeRunLive: false })
        void get().refreshRuns()
      }
    }

    stream.onerror = () => {
      if (currentGeneration !== generation) return
      errors += 1
      if (errors > 3) {
        closeSource()
        void get().resync()
        return
      }
      set({ connection: 'reconnecting', uiPrompts: {} })
    }
  }

  function applyLoadedState(
    runId: string,
    events: ObservationEvent[],
    preferredTaskId: string | null,
    keepSelection: boolean,
  ): void {
    let interaction = {
      uiPrompts: {} as Record<string, UiPromptEvent>,
      agentCommands: null as CommandsListedEvent | null,
      notification: null as UiNotificationEvent | null,
    }
    for (const event of events) interaction = foldInteraction(interaction, event)
    const state = foldEvents(events)
    const selectedTaskId = pickTask(
      state,
      preferredTaskId ?? (keepSelection ? get().selectedTaskId : null),
    )
    const task = selectedTaskId ? state.tasks[selectedTaskId] : null
    const prevBranchId = keepSelection ? get().selectedBranchId : null
    const defaultBranchId =
      prevBranchId && task?.branches[prevBranchId]
        ? prevBranchId
        : task?.authority ?? task?.branchOrder.at(-1) ?? null

    set({
      ...interaction,
      state,
      selectedTaskId,
      conversationVersions: {},
      ...(keepSelection
        ? { selectedBranchId: defaultBranchId }
        : { panelView: 'tree' as const, selectedBranchId: defaultBranchId, detailAnchor: null }),
      treeGraph: graphFor(state, selectedTaskId, get().treeTuning, get().treeFoldByTask, runId),
    })
  }

  return {
    uiPrompts: {}, agentCommands: null, notification: null,
    theme: initialTheme,
    toggleTheme() {
      const next: UiTheme = get().theme === 'dark' ? 'light' : 'dark'
      try {
        window.localStorage.setItem('ascout.theme', next)
      } catch {
      }
      applyThemeToDocument(next)
      set({ theme: next })
    },
    treeStyle: readTreeStyle(),
    setTreeStyle(style) {
      try {
        window.localStorage.setItem('ascout.treeStyle', style)
      } catch {
      }
      set({ treeStyle: style })
    },
    treeGraph: EMPTY_TREE_GRAPH,
    treeFoldByTask: {},
    treeTuning: (() => {
      try {
        const url = new URL(window.location.href)
        if (removeTuningParams(url.searchParams)) {
          window.history.replaceState(window.history.state, '', url)
        }
      } catch {}
      try {
        const stored = window.localStorage.getItem('ascout-tree-tuning')
        return stored ? normalizeTuning(JSON.parse(stored)) : DEFAULT_TUNING
      } catch { return DEFAULT_TUNING }
    })(),
    setTreeTuning(tuning) {
      const { state, selectedTaskId, treeTuning, activeRunId } = get()
      if ((Object.keys(DEFAULT_TUNING) as Array<keyof TreeTuning>).every(key => Object.is(treeTuning[key], tuning[key]))) return
      try { window.localStorage.setItem('ascout-tree-tuning', JSON.stringify(tuning)) } catch {}
      set({ treeTuning: tuning, treeGraph: graphFor(state, selectedTaskId, tuning, get().treeFoldByTask, activeRunId) })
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
    activeRunId: null,
    activeRunLive: false,
    activeRunResumable: true,
    historyOpen: false,
    historyLoading: false,
    historyError: null,
    runs: [],
    creatingRun: false,
    state: emptyRunState(),
    connection: 'idle',
    error: null,
    selectedTaskId: null,
    panelOpen: readPanelOpen(),
    panelView: 'tree',
    selectedBranchId: null,
    detailAnchor: null,
    conversationVersions: {},

    setHistoryOpen(open) {
      set({ historyOpen: open })
      if (open) void get().refreshRuns()
    },

    async refreshRuns() {
      set({ historyLoading: true, historyError: null })
      try {
        const response = await fetchRuns()
        const activeId = get().activeRunId
        const activeSummary = activeId
          ? response.runs.find((run) => run.run_id === activeId) ?? null
          : null
        set({
          runs: response.runs,
          historyLoading: false,
          ...(activeSummary
            ? {
                activeRunResumable: activeSummary.resumable,
              }
            : {}),
        })
      } catch (error) {
        set({ historyLoading: false, historyError: errorText(error) })
      }
    },

    async selectRun(runId, taskId = null) {
      const sameRun = get().activeRunId === runId
      if (sameRun && taskId && get().state.tasks[taskId]) {
        get().selectTask(taskId)
        if (window.matchMedia('(max-width: 1020px)').matches) {
          set({ historyOpen: false })
        }
        return
      }
      const currentGeneration = ++generation
      closeSource()
      const known = get().runs.find((run) => run.run_id === runId) ?? null
      set({
        activeRunId: runId,
        activeRunLive: known?.active ?? false,
        activeRunResumable: known?.resumable ?? true,
        connection: 'loading',
        error: null,
      })
      try {
        const [runsResponse, stateEventSet] = await Promise.all([
          fetchRuns().catch(() => null),
          fetchRunStateEventSet(runId),
        ])
        if (currentGeneration !== generation) return
        const runs = runsResponse?.runs ?? get().runs
        const summary = runs.find((run) => run.run_id === runId) ?? known
        const isLive = summary?.active ?? false
        const isResumable = summary?.resumable ?? true
        const narrow = window.matchMedia('(max-width: 1020px)').matches
        applyLoadedState(runId, stateEventSet.events, taskId, sameRun)
        set({
          runs,
          activeRunLive: isLive,
          activeRunResumable: isResumable,
          historyOpen: narrow ? false : get().historyOpen,
          connection: isLive ? 'connecting' : 'dormant',
        })
        if (isLive) {
          openSource(runId, stateEventSet.sequence, currentGeneration)
        }
      } catch (error) {
        if (currentGeneration !== generation) return
        set({ connection: 'error', error: errorText(error) })
      }
    },

    policies: [],
    defaultPolicy: '',
    policiesLoading: false,
    policiesError: null,
    async fetchPolicies() {
      set({ policiesLoading: true, policiesError: null })
      try {
        const response = await fetchPolicies()
        set({
          policies: response.policies,
          defaultPolicy: response.default_policy,
          policiesLoading: false,
        })
      } catch (error) {
        set({ policiesLoading: false, policiesError: errorText(error) })
      }
    },

    async createNewRun(payload = {}) {
      if (get().creatingRun) return
      set({ creatingRun: true, error: null })
      try {
        const { run_id } = await createRun(payload)
        set({ creatingRun: false })
        await get().selectRun(run_id)
      } catch (error) {
        set({ creatingRun: false, error: errorText(error) })
      }
    },

    attachActiveRunStream() {
      const runId = get().activeRunId
      if (!runId) return
      const currentGeneration = ++generation
      set({ activeRunLive: true, activeRunResumable: true, connection: 'connecting', error: null })
      openSource(runId, get().state.sequence, currentGeneration)
      void get().refreshRuns()
    },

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
      previousRunId = null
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
        const runsResponse = await fetchRuns()
        if (currentGeneration !== generation) return
        const targetId =
          get().activeRunId && runsResponse.runs.some((r) => r.run_id === get().activeRunId)
            ? get().activeRunId!
            : runsResponse.default_run_id || null
        set({ runs: runsResponse.runs })
        if (!targetId) {
          set({
            activeRunId: null,
            activeRunLive: false,
            connection: 'idle',
            state: emptyRunState(),
            selectedTaskId: null,
            selectedBranchId: null,
            detailAnchor: null,
            treeGraph: EMPTY_TREE_GRAPH,
            uiPrompts: {},
          })
          return
        }
        const summary = runsResponse.runs.find((run) => run.run_id === targetId) ?? null
        const stateEventSet = await fetchRunStateEventSet(targetId)
        if (currentGeneration !== generation) return
        const sameRun = get().activeRunId === targetId
        const isLive = summary?.active ?? false
        const isResumable = summary?.resumable ?? true
        set({
          activeRunId: targetId,
          activeRunLive: isLive,
          activeRunResumable: isResumable,
        })
        applyLoadedState(targetId, stateEventSet.events, null, sameRun)
        if (isLive) {
          set({ connection: 'connecting' })
          openSource(targetId, stateEventSet.sequence, currentGeneration)
        } else {
          set({ connection: 'dormant' })
        }
      } catch (error) {
        if (currentGeneration !== generation) return
        set({ connection: 'error', error: errorText(error) })
      }
    },

    ingestEvent(event) {
      const state = applyEvent(get().state, event)
      const selectedTaskId = pickTask(state, get().selectedTaskId)
      const task = selectedTaskId ? state.tasks[selectedTaskId] : null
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

      const activeRunId = get().activeRunId
      let treeFoldByTask = get().treeFoldByTask
      const key = foldKey(activeRunId, selectedTaskId)
      if (event.event === 'authority_changed' && key && treeFoldByTask[key]) {
        const pruned = pruneTreeFold(task, treeFoldByTask[key])
        if (pruned !== treeFoldByTask[key]) {
          treeFoldByTask = { ...treeFoldByTask, [key]: pruned }
        }
      }

      const skipTree =
        event.event === 'conversation_updated' &&
        selectedTaskId === event.task_id &&
        get().treeGraph.latestNodeId === `branch:${event.branch_id}`

      const prevSelectedBranch = get().selectedBranchId
      const selectedBranchId =
        prevSelectedBranch && task?.branches[prevSelectedBranch]
          ? prevSelectedBranch
          : task?.authority ?? task?.branchOrder.at(-1) ?? null

      set({
        ...foldInteraction(get(), event),
        state,
        selectedTaskId,
        selectedBranchId,
        conversationVersions,
        treeFoldByTask,
        treeGraph: skipTree
          ? get().treeGraph
          : graphFor(state, selectedTaskId, get().treeTuning, treeFoldByTask, activeRunId),
      })
    },

    selectTask(taskId) {
      const { state, activeRunId } = get()
      const task = state.tasks[taskId] ?? null
      set({
        selectedTaskId: taskId,
        panelView: 'tree',
        selectedBranchId: task?.authority ?? task?.branchOrder.at(-1) ?? null,
        detailAnchor: null,
        treeGraph: graphFor(state, taskId, get().treeTuning, get().treeFoldByTask, activeRunId),
      })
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
              detailAnchor: null,
            },
      )
    },

    selectBranch(branchId, anchor = null) {
      set({
        selectedBranchId: branchId,
        detailAnchor: anchor,
      })
    },

    openBranch(branchId, anchor = null) {
      try {
        window.localStorage.setItem('ascout.panel', 'open')
      } catch {
      }
      set({
        selectedBranchId: branchId,
        panelOpen: true,
        detailAnchor: anchor,
      })
    },

    showTree() {
      set({ panelView: 'tree', detailAnchor: null })
    },

    dismissError() {
      set({ error: null })
    },
  }
})
