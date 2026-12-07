import { isChanceEvent } from './types'
import type {
  ActionKind,
  ActionStatus,
  AuthorityState,
  BlockedReason,
  BranchObservationEvent,
  BranchRole,
  BranchStatus,
  CleanupState,
  ChanceStage,
  DiscardedReason,
  EnvironmentChangedEvent,
  ObservationEvent,
  RunStatus,
  RuntimeExecutionState,
  SettlementEvent,
} from './types'

export type SpeculationReason = 'tool' | 'model' | 'other'
export type BranchCallEvent = Extract<BranchObservationEvent, { event: 'model_usage' | 'tool_finished' }>

export interface EnvironmentState {
  state: RuntimeExecutionState
  independentInstance: boolean | null
  parentEnvironment: string | null
  configuration: Record<string, unknown>
  sequence: number
  timestampMs: number
}

export interface EnvironmentCleanState {
  succeeded: boolean
  reason: string | null
  sequence: number
}

export interface ChanceState {
  chanceId: string
  parentBranchId: string
  parentChanceId: string | null
  operationId: string
  toolName: string
  stage: ChanceStage
  stageReason: string | null
  authorityState: AuthorityState
  proposalIds: string[]
  branchIds: string[]
  lastEventSequence: number
  createdSequence: number | null
  createdTimestampMs: number | null
  speculationStartedAtMs: number | null
  validationId: number | null
  validations: Record<number, { proposalId: string; validatedAtMs: number | null }>
}

export interface BranchState {
  branchId: string
  parentBranchId: string | null
  role: BranchRole
  status: BranchStatus
  cleanupState: CleanupState
  cleanupReason: string | null
  statusReason: string | null
  chanceId: string | null
  speculationKind: ActionKind | null
  speculationStartedAtMs: number | null
  createdAtSequence: number
  createdTimestampMs: number
  environment: EnvironmentState | null
  environmentCleaned: EnvironmentCleanState | null
  latestAction: Extract<BranchObservationEvent, { event: 'action_started' }> | null
  lastActionStarted: Extract<BranchObservationEvent, { event: 'action_started' }> | null
  lastModelFinished: Extract<BranchObservationEvent, { event: 'model_finished' }> | null
  modelUsages: Array<Extract<BranchObservationEvent, { event: 'model_usage' }>>
  tools: Array<Extract<BranchObservationEvent, { event: 'tool_finished' }>>
  /** Only call-producing events (model_usage / tool_finished) are retained in arrival order to keep long-run memory bounded. */
  callEvents: BranchCallEvent[]
  settlements: SettlementEvent[]
  lastEventSequence: number
  lastTimestampMs: number
  conversationUpdatedSequence: number | null
  authorityChangedAtMs: number | null
  terminalAtMs: number | null
}

export interface TaskState {
  taskId: string
  branches: Record<string, BranchState>
  branchOrder: string[]
  chances: Record<string, ChanceState>
  chanceOrder: string[]
  authority: string | null
  authorityHistory: string[]
  lastSequence: number
  lastTimestampMs: number
}

export interface RunState {
  sequence: number
  tasks: Record<string, TaskState>
  taskOrder: string[]
  runStatus: RunStatus | null
  runStatusSequence: number
}

export function emptyRunState(): RunState {
  return {
    sequence: 0,
    tasks: {},
    taskOrder: [],
    runStatus: null,
    runStatusSequence: 0,
  }
}

function newTask(taskId: string, sequence: number, timestampMs: number): TaskState {
  return {
    taskId,
    branches: {},
    branchOrder: [],
    chances: {},
    chanceOrder: [],
    authority: null,
    authorityHistory: [],
    lastSequence: sequence,
    lastTimestampMs: timestampMs,
  }
}

function newBranch(
  branchId: string,
  sequence: number,
  timestampMs: number,
): BranchState {
  return {
    branchId,
    parentBranchId: null,
    role: 'candidate',
    status: 'running',
    cleanupState: 'not_needed',
    cleanupReason: null,
    statusReason: null,
    chanceId: null,
    speculationKind: null,
    speculationStartedAtMs: null,
    createdAtSequence: sequence,
    createdTimestampMs: timestampMs,
    environment: null,
    environmentCleaned: null,
    modelUsages: [],
    latestAction: null,
    lastActionStarted: null,
    lastModelFinished: null,
    tools: [],
    callEvents: [],
    settlements: [],
    lastEventSequence: sequence,
    lastTimestampMs: timestampMs,
    conversationUpdatedSequence: null,
    authorityChangedAtMs: null,
    terminalAtMs: null,
  }
}

function newChance(chanceId: string, sequence: number): ChanceState {
  return {
    chanceId,
    parentBranchId: '',
    parentChanceId: null,
    operationId: '',
    toolName: '',
    stage: 'pending',
    stageReason: null,
    authorityState: 'not_requested',
    proposalIds: [],
    branchIds: [],
    lastEventSequence: sequence,
    createdSequence: null,
    createdTimestampMs: null,
    speculationStartedAtMs: null,
    validationId: null,
    validations: {},
  }
}

function environmentFromEvent(event: EnvironmentChangedEvent): EnvironmentState {
  return {
    state: event.state,
    independentInstance: event.independent_instance,
    parentEnvironment: event.parent_environment,
    configuration: event.configuration,
    sequence: event.sequence,
    timestampMs: event.timestamp_ms,
  }
}

function appendUnique(values: string[], value: string): string[] {
  return values.includes(value) ? values : [...values, value]
}

export function foldEvents(
  events: readonly ObservationEvent[],
  upToSequence = Number.POSITIVE_INFINITY,
): RunState {
  let state = emptyRunState()
  for (const event of events) {
    if (event.sequence > upToSequence) break
    state = applyEvent(state, event)
  }
  return state
}

export function applyEvent(state: RunState, event: ObservationEvent): RunState {
  if (event.event === 'ui_prompt_requested' || event.event === 'ui_prompt_resolved' || event.event === 'commands_listed' || event.event === 'ui_notification') {
    return { ...state, sequence: Math.max(state.sequence, event.sequence) }
  }
  const taskExists = state.tasks[event.task_id] !== undefined
  const task: TaskState = taskExists
    ? { ...state.tasks[event.task_id] }
    : newTask(event.task_id, event.sequence, event.timestamp_ms)
  task.lastSequence = Math.max(task.lastSequence, event.sequence)
  task.lastTimestampMs = Math.max(task.lastTimestampMs, event.timestamp_ms)

  let runStatus = state.runStatus
  let runStatusSequence = state.runStatusSequence

  if (event.event === 'run_status') {
    runStatus = {
      ready: event.ready,
      running: event.running,
      notice: event.notice,
      connected: event.connected,
    }
    runStatusSequence = event.sequence
  } else if (isChanceEvent(event)) {
    const chances = { ...task.chances }
    const chance: ChanceState =
      chances[event.chance_id] !== undefined
        ? { ...chances[event.chance_id] }
        : newChance(event.chance_id, event.sequence)
    if (chances[event.chance_id] === undefined) {
      task.chanceOrder = [...task.chanceOrder, event.chance_id]
    }
    chance.lastEventSequence = event.sequence
    switch (event.event) {
      case 'chance_created':
        chance.parentBranchId = event.parent_branch_id
        chance.parentChanceId = event.parent_chance_id
        chance.operationId = event.operation_id
        chance.toolName = event.tool_name
        chance.stage = event.stage
        chance.authorityState = event.authority_state
        chance.createdSequence = event.sequence
        chance.createdTimestampMs = event.timestamp_ms
        chance.speculationStartedAtMs = event.speculation_started_at_ms ?? null
        break
      case 'chance_stage_changed':
        chance.stage = event.stage
        chance.stageReason = event.reason ?? null
        chance.validationId = event.validation_id ?? null
        break
      case 'proposal_validated':
        chance.validations = { ...chance.validations, [event.validation_id]: {
          proposalId: event.proposal_id, validatedAtMs: event.validated_at_ms ?? null,
        } }
        break
      case 'authority_state_changed':
        chance.authorityState = event.state
        break
      case 'proposal_added':
        chance.proposalIds = appendUnique(chance.proposalIds, event.proposal_id)
        break
    }
    chances[event.chance_id] = chance
    task.chances = chances
  } else {
    const branches = { ...task.branches }
    const branch: BranchState =
      branches[event.branch_id] !== undefined
        ? { ...branches[event.branch_id] }
        : newBranch(event.branch_id, event.sequence, event.timestamp_ms)
    if (branches[event.branch_id] === undefined) {
      task.branchOrder = [...task.branchOrder, event.branch_id]
    }

    branch.lastEventSequence = event.sequence
    branch.lastTimestampMs = event.timestamp_ms

    switch (event.event) {
      case 'branch_created':
        branch.parentBranchId = event.parent_branch_id
        branch.role = event.role
        branch.chanceId = event.chance_id
        branch.speculationKind = event.speculation_kind
        branch.speculationStartedAtMs = event.speculation_started_at_ms
        branch.createdAtSequence = event.sequence
        branch.createdTimestampMs = event.timestamp_ms
        if (event.role === 'authority') {
          if (task.authority === null) task.authority = event.branch_id
          task.authorityHistory = appendUnique(task.authorityHistory, event.branch_id)
        }
        if (event.chance_id && task.chances[event.chance_id]) {
          const chance = { ...task.chances[event.chance_id] }
          chance.branchIds = appendUnique(chance.branchIds, event.branch_id)
          task.chances = { ...task.chances, [event.chance_id]: chance }
        }
        break
      case 'authority_changed':
        if (event.previous_authority && branches[event.previous_authority]) {
          const previous = { ...branches[event.previous_authority] }
          previous.role = 'candidate'
          branches[event.previous_authority] = previous
        }
        branch.role = 'authority'
        branch.authorityChangedAtMs = event.timestamp_ms
        task.authority = event.branch_id
        task.authorityHistory = appendUnique(task.authorityHistory, event.branch_id)
        break
      case 'status_changed':
        branch.status = event.status
        branch.statusReason = event.reason
        if (
          branch.terminalAtMs === null &&
          isTerminalStatus(event.status)
        ) {
          branch.terminalAtMs = event.timestamp_ms
        }
        break
      case 'cleanup_state_changed':
        branch.cleanupState = event.cleanup_state
        branch.cleanupReason = event.reason
        break
      case 'environment_changed':
        branch.environment = environmentFromEvent(event)
        break
      case 'environment_cleaned':
        branch.environmentCleaned = {
          succeeded: event.succeeded,
          reason: event.reason,
          sequence: event.sequence,
        }
        break
      case 'conversation_updated':
        branch.conversationUpdatedSequence = event.sequence
        break
      case 'action_started':
        branch.latestAction = event
        branch.lastActionStarted = event
        break
      case 'model_finished':
        if (branch.latestAction?.action_id === event.action_id) branch.latestAction = null
        branch.lastModelFinished = event
        break
      case 'model_usage':
        branch.modelUsages = [...branch.modelUsages, event]
        branch.callEvents = [...branch.callEvents, event]
        break
      case 'tool_finished':
        if (branch.latestAction?.action_id === event.action_id) branch.latestAction = null
        branch.tools = [...branch.tools, event]
        branch.callEvents = [...branch.callEvents, event]
        break
      case 'nle_map_action':
        break
      case 'settlement':
        branch.settlements = [...branch.settlements, event]
        break
    }

    branches[event.branch_id] = branch
    task.branches = branches
  }

  const tasks = { ...state.tasks }
  tasks[event.task_id] = task
  const taskOrder = taskExists ? state.taskOrder : [...state.taskOrder, event.task_id]

  return {
    sequence: Math.max(state.sequence, event.sequence),
    tasks,
    taskOrder,
    runStatus,
    runStatusSequence,
  }
}

export function currentAuthority(task: TaskState | null): BranchState | null {
  if (!task || !task.authority) return null
  return task.branches[task.authority] ?? null
}

export function authorityPath(task: TaskState | null): Set<string> {
  const path = new Set<string>()
  if (!task) return path
  let branch = currentAuthority(task)
  while (branch) {
    if (path.has(branch.branchId)) break
    path.add(branch.branchId)
    branch = branch.parentBranchId ? task.branches[branch.parentBranchId] ?? null : null
  }
  return path
}

export function authorityWindows(task: TaskState | null): BranchState[] {
  if (!task) return []
  const ids = task.authorityHistory.length
    ? task.authorityHistory
    : task.branchOrder.filter((id) => task.branches[id]?.role === 'authority')
  return ids
    .map((id) => task.branches[id])
    .filter((branch): branch is BranchState => Boolean(branch))
}

export function isSalvageAccepted(chance: ChanceState): boolean {
  return (
    typeof chance.stage === 'object' &&
    'accepted' in chance.stage &&
    Boolean(chance.stageReason && /salvage/i.test(chance.stageReason))
  )
}

export function isPromotionAccepted(chance: ChanceState): boolean {
  return (
    typeof chance.stage === 'object' &&
    'accepted' in chance.stage &&
    !isSalvageAccepted(chance)
  )
}

export function isBranchSalvaged(branch: BranchState): boolean {
  return branch.settlements.some((s) => s.disposition === 'Salvage' && s.hit)
}

export function isTerminalStatus(status: BranchStatus): boolean {
  return status === 'promoted' || status === 'discarded'
}

export function isBlockedStatus(
  status: BranchStatus,
): status is { blocked: BlockedReason } {
  return typeof status === 'object' && 'blocked' in status
}

export function isActiveCandidate(branch: BranchState): boolean {
  return branch.role === 'candidate' && !isTerminalStatus(branch.status)
}

export function latestModel(branch: BranchState): string | null {
  return branch.modelUsages.at(-1)?.model ?? null
}

export function branchTokenTotal(branch: BranchState): {
  value: number
  complete: boolean
  known: boolean
} {
  let value = 0
  let complete = true
  let known = false
  for (const usage of branch.modelUsages) {
    if (usage.total_tokens !== null) {
      value += usage.total_tokens
      known = true
    } else if (usage.input_tokens !== null || usage.output_tokens !== null) {
      value += (usage.input_tokens ?? 0) + (usage.output_tokens ?? 0)
      known = true
      complete = false
    } else {
      complete = false
    }
  }
  return { value, complete: complete && known, known }
}

export function blockedReasonLabel(reason: BlockedReason): string {
  switch (reason) {
    case 'extent_reached':
      return '达到 extent'
    case 'rebalanced':
      return '被 rebalance 暂停'
    case 'effect_write_held':
    case 'effect_gate':
      return 'effect 未放行'
  }
}

export function statusLabel(status: BranchStatus): string {
  if (isBlockedStatus(status)) return `已阻塞：${blockedReasonLabel(status.blocked)}`
  switch (status) {
    case 'running':
      return '运行中'
    case 'finished':
      return '已跑完，等待裁决'
    case 'promoting':
      return '正在晋级'
    case 'promoted':
      return '已晋级'
    case 'discarded':
      return '未采纳'
  }
}

export function cleanupStateLabel(state: CleanupState): string {
  switch (state) {
    case 'not_needed': return '无需清理'
    case 'pending': return '清理待完成'
    case 'done': return '已清理'
    case 'failed': return '清理失败'
  }
}

export function chanceStageLabel(stage: ChanceStage): string {
  if (typeof stage === 'object') {
    if ('accepted' in stage) return `已接受 ${stage.accepted}`
    return `未采纳：${discardedReasonLabel(stage.discarded)}`
  }
  switch (stage) {
    case 'pending':
      return '待选'
    case 'running':
      return '运行中'
    case 'resolving':
      return '核实中'
  }
}

export function discardedReasonLabel(reason: DiscardedReason): string {
  switch (reason) {
    case 'match_rejected':
      return '匹配失败'
    case 'not_selected':
      return '未被选中'
    case 'ancestor_invalidated':
      return '祖先失效'
    case 'budget_exhausted':
      return '预算耗尽'
    case 'failed':
      return '执行失败'
  }
}

export function authorityStateLabel(state: AuthorityState): string {
  switch (state) {
    case 'not_requested':
      return '未请求'
    case 'fetching':
      return '正在取得'
    case 'arrived':
      return '已到达'
    case 'unavailable':
      return '不可用'
  }
}

export function roleLabel(role: BranchRole): string {
  return role === 'authority' ? '权威' : '候选'
}

export function actionStatusLabel(status: ActionStatus): string {
  switch (status) {
    case 'succeeded':
      return '成功'
    case 'failed':
      return '失败'
    case 'cancelled':
      return '取消'
    case 'timed_out':
      return '超时'
  }
}

export function runtimeStateLabel(state: RuntimeExecutionState): string {
  switch (state) {
    case 'unknown':
      return '未知'
    case 'environment_requested':
      return '已请求环境'
    case 'ready':
      return '环境就绪'
    case 'promotion_requested':
      return '已请求晋级'
    case 'promoted':
      return '环境已晋级'
    case 'termination_requested':
      return '已请求终止'
    case 'terminated':
      return '已终止'
    case 'cleaned':
      return '已结束'
    case 'failed':
      return '失败'
  }
}

export function speculationKindLabel(kind: ActionKind | null): string {
  switch (kind) {
    case 'tool_execution':
      return '工具执行'
    case 'model_inference':
      return '模型推理'
    case 'start_subagent':
      return '启动 sub-agent'
    case 'send_message':
      return '发送消息'
    case 'wait':
      return '等待'
    case 'finish':
      return '结束'
    case 'other':
      return '其他'
    default:
      return '未上报'
  }
}
