
export type BranchRole = 'authority' | 'candidate'

export type BlockedReason = 'extent_reached' | 'rebalanced' | 'effect_gate' | 'effect_write_held'

export type BranchStatus =
  | 'running'
  | { blocked: BlockedReason }
  | 'finished'
  | 'promoting'
  | 'promoted'
  | 'discarded'

export type DiscardedReason =
  | 'match_rejected'
  | 'not_selected'
  | 'ancestor_invalidated'
  | 'budget_exhausted'
  | 'failed'

export type ChanceStage =
  | 'pending'
  | 'running'
  | 'resolving'
  | { accepted: string }
  | { discarded: DiscardedReason }

export type AuthorityState =
  | 'not_requested'
  | 'fetching'
  | 'arrived'
  | 'unavailable'

export type ActionKind =
  | 'model_inference'
  | 'tool_execution'
  | 'start_subagent'
  | 'send_message'
  | 'wait'
  | 'finish'
  | 'other'

export type ActionStatus = 'succeeded' | 'failed' | 'cancelled' | 'timed_out'

export type RuntimeExecutionState =
  | 'unknown'
  | 'environment_requested'
  | 'ready'
  | 'promotion_requested'
  | 'promoted'
  | 'cleanup_requested'
  | 'cleaned'
  | 'failed'

export interface ObservationAmount {
  measured: number | null
  estimated: number | null
}

interface EventBase {
  sequence: number
  timestamp_ms: number
  task_id: string
}

export interface UiPromptEvent extends EventBase {
  event: 'ui_prompt_requested'
  branch_id: string
  prompt_id: string
  kind: 'confirm' | 'select' | 'input' | 'editor'
  title: string
  message_text: string | null
  options: string[]
  placeholder: string | null
  prefill: string | null
}
export interface UiPromptResolvedEvent extends EventBase {
  event: 'ui_prompt_resolved'
  branch_id: string
  prompt_id: string
  cancelled: boolean
  reason: string | null
}
export interface AgentSlashCommand {
  name: string
  description?: string
  source: string
  sourceInfo: unknown
}
export interface CommandsListedEvent extends EventBase {
  event: 'commands_listed'
  branch_id: string
  request_id: string
  commands: AgentSlashCommand[]
}
export interface UiNotificationEvent extends EventBase {
  event: 'ui_notification'
  branch_id: string
  text: string
  level: string
}

export interface BranchCreatedEvent extends EventBase {
  event: 'branch_created'
  branch_id: string
  parent_branch_id: string | null
  role: BranchRole
  chance_id: string | null
  speculation_kind: ActionKind | null
  speculation_started_at_ms: number | null
}

export interface ChanceCreatedEvent extends EventBase {
  event: 'chance_created'
  chance_id: string
  parent_branch_id: string
  parent_chance_id: string | null
  operation_id: string
  tool_name: string
  stage: ChanceStage
  authority_state: AuthorityState
  speculation_started_at_ms: number | null
}

export interface ChanceStageChangedEvent extends EventBase {
  event: 'chance_stage_changed'
  chance_id: string
  stage: ChanceStage
  reason: string | null
  validation_id: number | null
}

export interface ProposalValidatedEvent extends EventBase {
  event: 'proposal_validated'
  chance_id: string
  proposal_id: string
  validation_id: number
  validated_at_ms: number | null
}

export interface AuthorityStateChangedEvent extends EventBase {
  event: 'authority_state_changed'
  chance_id: string
  state: AuthorityState
}

export interface ProposalAddedEvent extends EventBase {
  event: 'proposal_added'
  chance_id: string
  proposal_id: string
  payload?: unknown
  base_chance_id?: string | null
  model_options?: unknown
  provenance?: { source?: string; label?: string; confidence?: number; extra?: Record<string, unknown> }
}

export interface AuthorityChangedEvent extends EventBase {
  event: 'authority_changed'
  branch_id: string
  previous_authority: string | null
}

export type CleanupState = 'not_needed' | 'pending' | 'done' | 'failed'

export interface CleanupStateChangedEvent extends EventBase {
  event: 'cleanup_state_changed'
  branch_id: string
  cleanup_state: CleanupState
  reason: string | null
}

export interface StatusChangedEvent extends EventBase {
  event: 'status_changed'
  branch_id: string
  status: BranchStatus
  reason: string | null
}

export interface EnvironmentChangedEvent extends EventBase {
  event: 'environment_changed'
  branch_id: string
  state: RuntimeExecutionState
  independent_instance: boolean | null
  parent_environment: string | null
  configuration: Record<string, unknown>
}

export interface EnvironmentCleanedEvent extends EventBase {
  event: 'environment_cleaned'
  branch_id: string
  succeeded: boolean
  reason: string | null
}

export interface ConversationUpdatedEvent extends EventBase {
  event: 'conversation_updated'
  branch_id: string
}

export interface ModelUsageEvent extends EventBase {
  event: 'model_usage'
  branch_id: string
  action_id: string | null
  model: string
  input_tokens: number | null
  output_tokens: number | null
  cache_read_tokens: number | null
  cache_write_tokens: number | null
  total_tokens: number | null
  cost: number | null
  started_at_ms: number | null
  finished_at_ms: number | null
  duration_ms: number | null
}

export interface ActionStartedEvent extends EventBase {
  event: 'action_started'
  branch_id: string
  action_id: string
  action_kind: ActionKind
  name: string
}

export interface ModelFinishedEvent extends EventBase {
  event: 'model_finished'
  branch_id: string
  action_id: string
  status: ActionStatus
}

export interface ToolFinishedEvent extends EventBase {
  event: 'tool_finished'
  branch_id: string
  action_id: string | null
  tool_name: string | null
  status: ActionStatus
  started_at_ms: number | null
  finished_at_ms: number | null
  duration_ms: number | null
}

export interface NleMapActionEvent extends EventBase {
  event: 'nle_map_action'
  branch_id: string
  action_id: string
  action: number
  before: NlePublicObservation
  after: NlePublicObservation
}

export interface NlePublicObservation {
  chars: string[]
  blstats: number[]
  message?: string
}

export interface SettlementEvent extends EventBase {
  event: 'settlement'
  branch_id: string
  disposition?: string | null
  hit: boolean
  time_ms: ObservationAmount
  money: ObservationAmount
  currency: string | null
  validation_duration_ms?: number | null
}

export interface MaterializationConflict {
  path: string
  reason: string
  overwritable: boolean
}

export type MaterializationResolution = 'overwrite' | 'skip' | 'discard'

export interface RunStatusEvent extends EventBase {
  event: 'run_status'
  ready: boolean
  running: boolean
  notice: string
  connected: boolean
  materialization_conflicts?: MaterializationConflict[]
}

export type BranchObservationEvent =
  | BranchCreatedEvent
  | AuthorityChangedEvent
  | StatusChangedEvent
  | CleanupStateChangedEvent
  | EnvironmentChangedEvent
  | EnvironmentCleanedEvent
  | ConversationUpdatedEvent
  | ModelUsageEvent
  | ActionStartedEvent
  | ModelFinishedEvent
  | ToolFinishedEvent
  | NleMapActionEvent
  | SettlementEvent

export type ChanceObservationEvent =
  | ChanceCreatedEvent
  | ChanceStageChangedEvent
  | AuthorityStateChangedEvent
  | ProposalAddedEvent
  | ProposalValidatedEvent

export type ObservationEvent =
  | UiPromptEvent
  | UiPromptResolvedEvent
  | CommandsListedEvent
  | UiNotificationEvent
  | BranchObservationEvent
  | ChanceObservationEvent
  | RunStatusEvent

export interface ObservedChance {
  chance_id: string
  parent_branch_id: string
  parent_chance_id: string | null
  operation_id: string
  tool_name: string
  stage: ChanceStage
  authority_state: AuthorityState
  speculation_started_at_ms: number | null
  validation_id: number | null
  proposal_ids: string[]
  branch_ids: string[]
}

export interface StateEventSet {
  sequence: number
  chances: ObservedChance[]
  events: ObservationEvent[]
}

export interface RunStatus {
  ready: boolean
  running: boolean
  notice: string
  connected: boolean
  materialization_conflicts?: MaterializationConflict[]
}

export type ConversationMessage = Record<string, unknown>

export interface Conversation {
  inherited: ConversationMessage[]
  messages: ConversationMessage[]
  streaming: string
  role: BranchRole
  status: BranchStatus
}

export type Request =
  | { action: 'ui_prompt_answer'; prompt_id: string; answer: unknown; cancelled?: boolean }
  | { action: 'get_commands'; request_id: string }
  | { action: 'model'; model: string; thinking?: string }
  | { action: 'prompt'; prompt: string }
  | { action: 'resolve_materialization'; resolution: MaterializationResolution }
  | { action: 'interrupt' }
  | { action: 'shutdown' }

export function isChanceEvent(event: ObservationEvent): event is ChanceObservationEvent {
  return (
    event.event === 'chance_created' ||
    event.event === 'chance_stage_changed' ||
    event.event === 'authority_state_changed' ||
    event.event === 'proposal_added' ||
    event.event === 'proposal_validated'
  )
}

export interface HistoryTaskSummary {
  task_id: string
  title: string | null
  status: string | null
  started_at_ms: number | null
  updated_at_ms: number | null
  branch_count: number
  chance_count: number
  hit_count: number
  miss_count: number
}

export interface HistoryRunSummary {
  run_id: string
  is_current: boolean
  active: boolean
  running: boolean
  ready: boolean
  resumable: boolean
  workspace_path: string | null
  policy_name: string | null
  started_at_ms: number | null
  updated_at_ms: number | null
  event_count: number
  tasks: HistoryTaskSummary[]
}

export interface HistoryRunsResponse {
  default_run_id: string
  current_run_id: string
  runs: HistoryRunSummary[]
}

export interface CreateRunPayload {
  workspace?: string
  policy?: string
  model?: string
  thinking?: string
}
