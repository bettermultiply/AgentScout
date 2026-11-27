import { ActionHold, BranchGate, type GateReason } from './waits.ts';

export type PolicyArtifact = {
    readonly digest: string;
    readonly has_predictor?: boolean;
    /** Shared Python runner for every Decision; a single process runs the Python bindings. */
    readonly script: string;
    readonly opportunity_rules: readonly Readonly<Record<string, string | boolean>>[];
    readonly decision_inputs?: Readonly<Record<string, readonly string[]>>;
    readonly policy_model_grant?: {
        readonly decisions: readonly string[];
        readonly models: readonly string[];
        readonly max_requests: number;
        readonly timeout_ms: number;
    };
};

export type EvaluatePolicy = (
    artifact: PolicyArtifact,
    decision: string,
    data: unknown,
    signal?: AbortSignal,
) => Promise<unknown>;

export type ExecutionPoint = {
    branch: string;
    workspace?: string;
    /** Product action identity, used to pair repeated hooks of one action. */
    actionId: string;
    actionKind: string;
    name: string;
    arguments?: unknown;
    op: Record<string, unknown>;
    contractContext?: unknown;
    admit: boolean | (() => boolean);
    admissionFacts?: Record<string, unknown> | (() => Record<string, unknown>);
    collectYield?: () => boolean;
    signal?: AbortSignal;
    /** Reconnect an already admitted hook; do not count or admit it twice. */
    admitted?: boolean;
};

export type Disposition =
    | { kind: 'allow' }
    | { kind: 'admit'; policyDigest: string };

export type ControlCommand = {
    command: string;
    branch_id: string;
    [field: string]: unknown;
};

type ActionCompletion = {
    branch: string;
    actionId: string;
    actionKind: string;
    name: string;
    status: string;
    isError: boolean;
    arguments?: unknown;
    hasToolCalls?: boolean;
    startedAt?: number;
    finishedAt?: number;
    result?: unknown;
};

type ActionSummary = { kind: string; name: string; status: string; is_error: boolean };
type CompletedTool = ActionSummary & {
    tool_name: string;
    arguments?: unknown;
    result?: unknown;
    started_at_ms?: number;
    timestamp_ms?: number;
};
type BranchState = {
    is_candidate: boolean;
    assumption_depth: number;
    steps_completed: number;
    tool_counts: Record<string, { succeeded: number; failed: number }>;
    recent_actions: ActionSummary[];
};

type BranchProgress = {
    proposalProvenance?: unknown;
    workspaceBase?: unknown;
    state: BranchState;
    startedAt: number;
    hookCount: number;
    modelInferences: number;
    toolExecutions: number;
    failedTools?: number;
    speculationKind?: 'model_inference' | 'tool_execution';
    predictionKind?: 'predicted_tool_calls' | 'tool_result';
    lastAction?: ActionSummary;
    parentStepsCompleted?: number;
    completedTools?: CompletedTool[];
    roundOpen: boolean;
    yieldOnly?: boolean;
};

function closeRound(branch: BranchProgress) {
    if (branch.roundOpen) branch.state.steps_completed++;
    branch.roundOpen = false;
}

export type Interposer = {
    setPolicy(branch: string, artifact: PolicyArtifact): void;
    control(command: ControlCommand): Promise<void>;
    beforeAction(point: ExecutionPoint): Promise<Disposition>;
    afterAction(action: ActionCompletion): void;
    completeTurn(branch: string): void;
    gate: BranchGate;
    actions: ActionHold;
    releaseAll(): void;
    snapshot(): unknown;
    restore(record: any): void;
    hasPredictor(branch: string): Promise<boolean>;
};

type Options = {
    taskId: string;
    report: (message: Record<string, unknown>) => Promise<void>;
    reportPhase?: (message: Record<string, unknown>) => void;
    evaluate: EvaluatePolicy;
    awaitAdmission?: boolean;
    now?: () => number;
    traceEvaluation?: <T>(decision: string, path: string, run: () => T) => T;
};

export function createInterposer({ taskId, report, reportPhase, evaluate, awaitAdmission = false, now = Date.now, traceEvaluation = (_decision, _path, run) => run() }: Options): Interposer {
    const reportEvaluation = (branch: string, decision: string, actionId: string | undefined, startedAt: number) =>
        reportPhase?.({message: 'phase_timing', task_id: taskId, branch_id: branch, action_id: actionId,
            phase: 'policy_evaluation', decision, started_at_ms: startedAt, ended_at_ms: Math.max(startedAt, now())});
    const timed = async <T>(branch: string, decision: string, actionId: string | undefined, run: () => Promise<T>): Promise<T> => {
        const startedAt = now();
        try {
            return await run();
        } finally {
            reportEvaluation(branch, decision, actionId, startedAt);
        }
    };
    const timedSync = <T>(branch: string, decision: string, actionId: string | undefined, run: () => T): T => {
        const startedAt = now();
        try {
            return run();
        } finally {
            reportEvaluation(branch, decision, actionId, startedAt);
        }
    };
    const policies = new Map<string, PolicyArtifact>();
    const gate = new BranchGate();
    const actions = new ActionHold();
    const progress = new Map<string, BranchProgress>();
    const countedHooks = new Set<string>();

    function newProgress(parent?: BranchState, candidate = false): BranchProgress {
        return {
            state: {
                is_candidate: candidate,
                assumption_depth: candidate ? (parent?.assumption_depth ?? 0) + 1 : 0,
                steps_completed: 0,
                tool_counts: Object.assign(Object.create(null), structuredClone(parent?.tool_counts ?? {})),
                recent_actions: structuredClone(parent?.recent_actions ?? []),
            },
            startedAt: now(), hookCount: 0, modelInferences: 0, toolExecutions: 0,
            parentStepsCompleted: parent?.steps_completed ?? 0,
            completedTools: [], roundOpen: false,
        };
    }

    function branchProgress(branch: string) {
        let value = progress.get(branch);
        if (!value) progress.set(branch, value = newProgress());
        return value;
    }

    async function extentGate(point: ExecutionPoint, branch: BranchProgress) {
        const artifact = policies.get(point.branch);
        if (!artifact || !branch.state.is_candidate) return;
        const eventKey = `${point.branch}\u0000${point.actionId}`;
        if (!countedHooks.has(eventKey)) {
            countedHooks.add(eventKey);
            branch.hookCount++;
        }
        const process_state: Record<string, unknown> = {
            steps_completed: branch.state.steps_completed,
            phase: point.actionKind,
        };
        for (const input of artifact.decision_inputs?.extent ?? []) {
            switch (input) {
                case 'process_state.hook_count': process_state.hook_count = branch.hookCount; break;
                case 'process_state.active_time': process_state.active_time = Math.max(0, now() - branch.startedAt) / 1000; break;
                case 'process_state.resource_counters':
                    process_state.resource_counters = {model_inferences: branch.modelInferences,
                        tool_executions: branch.toolExecutions, failed_tools: branch.failedTools ?? 0};
                    break;
                case 'process_state.result_facts':
                    process_state.result_facts = {
                        last_action: branch.lastAction ?? {}, completed_tools: branch.completedTools ?? [],
                    };
                    break;
                case 'process_state.semantic_facts':
                    process_state.semantic_facts = {
                        workspace: point.workspace,
                        speculation_kind: branch.speculationKind,
                        yield_only: branch.yieldOnly === true,
                        prediction_kind: branch.predictionKind,
                        proposal_provenance: branch.proposalProvenance,
                        workspace_base: branch.workspaceBase,
                        parent_steps_completed: branch.parentStepsCompleted,
                        next_action: {kind: point.actionKind, name: point.name, arguments: point.arguments ?? {}},
                        next_action_kind: point.actionKind, next_action_name: point.name, arguments: point.arguments ?? {},
                    };
                    break;
            }
        }
        if (await timed(point.branch, 'extent', point.actionId, () => evaluate(artifact, 'extent', {process_state}, point.signal)) !== 'stop'
            || !branch.state.is_candidate || point.signal?.aborted || progress.get(point.branch) !== branch) return;
        if (gate.block(point.branch, 'extent_reached')) {
            await report({ message: 'branch_suspended', branch_id: point.branch, reason: 'extent_reached' });
        }
    }

    async function effectGate(point: ExecutionPoint) {
        if (!gate.has(point.branch, 'effect_gate')) return false;
        const artifact = policies.get(point.branch);
        let detail: string | undefined;
        if (artifact) {
            const plan = await timed(point.branch, 'effect', point.actionId, () => evaluate(
                artifact,
                'effect',
                {
                    effect_descriptor: {
                        kind: point.actionKind,
                        tool: point.name,
                        arguments: point.arguments,
                    },
                    context: { branch_id: point.branch, capabilities:point.contractContext },
                },
                point.signal,
            ));
            const effect = plan as {mode?: string; reason?: string} | null;
            if (effect?.mode === 'allow' && (point.contractContext as any)?.isolated === true) return false;
            if (effect?.mode === 'stage' || effect?.mode === 'simulate') {
                detail = `${effect.mode}: external effect coordinator unavailable`;
                if (effect.reason) detail += ` (${effect.reason})`;
            } else {
                detail = effect?.reason;
            }
            if (effect?.mode === 'deny') {
                throw Error('Effect denied by Policy');
            }
        }
        await report({ message: 'branch_suspended', branch_id: point.branch, reason: 'effect_gate', detail });
        return true;
    }

    async function localAdmission(point: ExecutionPoint) {
        const artifact = policies.get(point.branch);
        if (!artifact) return false;
        const opportunity = 'admit.opportunity_pass';
        if (!timedSync(point.branch, opportunity, point.actionId, () =>
            traceEvaluation(opportunity, 'rules', () => artifact.opportunity_rules.some(rule =>
                Object.entries(rule).every(([key, value]) => point.op[key] === value))))) return false;
        return await timed(point.branch, 'admit.feasibility_pass', point.actionId, () => evaluate(
            artifact, 'admit.feasibility_pass', {
                op:point.op, state:branchProgress(point.branch).state, contract_context:point.contractContext ?? {},
            }, point.signal)) === true;
    }

    function setPolicy(branch: string, artifact: PolicyArtifact) {
        if (typeof artifact.digest !== 'string' || typeof artifact.script !== 'string') {
            throw Error('Invalid local Policy artifact');
        }
        policies.set(branch, { ...artifact, has_predictor: artifact.has_predictor === true, opportunity_rules: artifact.opportunity_rules ?? [] });
    }

    return {
        gate,
        actions,
        setPolicy,
        async hasPredictor(branch) {
            return policies.get(branch)?.has_predictor === true;
        },

        snapshot() {
            return {policies:[...policies],gate:gate.snapshot(),actions:actions.snapshot(),
                progress:structuredClone([...progress]),countedHooks:[...countedHooks]};
        },

        restore(record) {
            for(const [branch,artifact] of record.policies)setPolicy(branch,artifact);
            gate.restore(record.gate ?? []);
            actions.restore(record.actions ?? []);
            // Migrate snapshots written before the shared gate.
            for (const branch of record.effectHolds ?? []) {
                gate.block(branch, 'effect_gate', undefined, 'tool');
                progress.set(branch, newProgress(undefined, true));
            }
            for (const branch of record.pauseHolds ?? []) gate.block(branch, 'rebalanced');
            for (const [branch, count] of record.hookCounts ?? []) branchProgress(branch).hookCount = count;
            for (const [branch, value] of record.progress ?? []) {
                value.state.tool_counts = Object.assign(Object.create(null), value.state.tool_counts);
                if (value.roundOpen === undefined) {
                    // Legacy snapshots stored action counts and only a bounded action history.
                    value.roundOpen = false;
                    value.state.steps_completed = value.modelInferences || Number(value.toolExecutions > 0);
                }
                progress.set(branch, value);
            }
            for (const branch of record.extentHolds ?? []) {
                if (progress.get(branch)?.state.is_candidate) gate.block(branch, 'extent_reached');
            }
            for(const key of record.countedHooks)countedHooks.add(key);
        },

        async control(command) {
            const branch = command.branch_id;
            switch (command.command) {
                case 'local_policy': {
                    setPolicy(branch, {
                        digest: command.policy_digest as string,
                        has_predictor: command.has_predictor === true,
                        script: command.script as string,
                        opportunity_rules: command.opportunity_rules as PolicyArtifact['opportunity_rules'],
                        decision_inputs: command.decision_inputs as PolicyArtifact['decision_inputs'],
                        policy_model_grant: command.policy_model_grant as PolicyArtifact['policy_model_grant'],
                    });
                    return;
                }
                case 'start_candidate': {
                    const parent = command.parent_branch_id as string;
                    const parentPolicy = policies.get(parent);
                    if (parentPolicy) policies.set(branch, parentPolicy);
                    if (!progress.has(branch)) {
                        const candidate = newProgress(progress.get(parent)?.state, true);
                        const prediction = command.prediction as {kind?: string} | undefined;
                        candidate.proposalProvenance = command.proposal_provenance;
                        candidate.workspaceBase = command.workspace_base;
                        candidate.yieldOnly = command.yield_only === true;
                        candidate.speculationKind = command.speculation_kind as BranchProgress["speculationKind"];
                        candidate.predictionKind = prediction == null ? undefined
                            : prediction.kind === 'predicted_tool_calls' ? 'predicted_tool_calls' : 'tool_result';
                        progress.set(branch, candidate);
                    }
                    gate.block(branch, 'effect_gate', undefined, 'tool');
                    return;
                }
                case 'pause':
                    gate.block(branch, 'rebalanced');
                    return;
                case 'resume':
                    gate.release(branch, 'rebalanced');
                    return;
                case 'resolve_pending': {
                    const candidate = (command.outcome as {yield_candidate?: string} | undefined)?.yield_candidate;
                    if (candidate) branchProgress(candidate).yieldOnly = true;
                    if (!gate.release(branch, 'extent_reached')) return;
                    if (command.outcome === undefined) {
                        await report({ message: 'branch_resumed', branch_id: branch });
                    }
                    return;
                }
                case 'promote':
                    branchProgress(branch).state.is_candidate = false;
                    branchProgress(branch).state.assumption_depth = 0;
                    gate.release(branch, 'effect_gate');
                    gate.release(branch, 'extent_reached');
                    return;
                case 'discard':
                    if (progress.has(branch)) progress.get(branch)!.state.is_candidate = false;
                    actions.cancel(branch);
                    gate.clear(branch);
                    return;
                case 'cleanup':
                    actions.cancel(branch);
                    gate.clear(branch);
                    policies.delete(branch);
                    progress.delete(branch);
                    for (const key of countedHooks) {
                        if (key.startsWith(`${branch}\u0000`)) countedHooks.delete(key);
                    }
                    return;
                default:
                    return;
            }
        },

        completeTurn(branch) {
            const value = progress.get(branch);
            if (value) closeRound(value);
        },

        afterAction({branch, actionId, actionKind, name, status, isError, arguments: args, hasToolCalls, startedAt, finishedAt, result}) {
            countedHooks.delete(`${branch}\u0000${actionId}`);
            const value = progress.get(branch);
            if (!value) return;
            const {state} = value;
            const summary = {kind: actionKind, name, status, is_error: isError};
            value.lastAction = summary;
            state.recent_actions.push(summary);
            if (state.recent_actions.length > 16) state.recent_actions.shift();
            if (actionKind === 'model_inference') value.modelInferences++;
            if (actionKind === 'tool_execution') {
                value.toolExecutions++;
                if (state.is_candidate) {
                    (value.completedTools ??= []).push({...summary, tool_name: name, arguments: args, result,
                        started_at_ms: startedAt, timestamp_ms: finishedAt});
                }
                const counts = state.tool_counts[name] ??= {succeeded: 0, failed: 0};
                if (status === 'succeeded' && !isError) counts.succeeded++;
                else if (status === 'failed' || isError) {
                    counts.failed++;
                    value.failedTools = (value.failedTools ?? 0) + 1;
                }
            }
            if (actionKind === 'model_inference' && status !== 'cancelled') {
                value.roundOpen = true;
                if (hasToolCalls === false) closeRound(value);
            }
            if (actionKind === 'tool_execution' && status !== 'cancelled') value.roundOpen = true;
        },

        async beforeAction(point) {
            const effectful = point.actionKind === 'tool_execution';
            const managed = effectful || point.actionKind === 'model_inference';
            const branch = branchProgress(point.branch);
            if (point.actionKind === 'model_inference') closeRound(branch);
            const scope = effectful ? 'tool' : 'model';
            const {actionId, signal} = point;
            const owner = point.branch;
            const rebalanced = gate.has(owner, 'rebalanced');
            if (rebalanced) await report({message:'branch_suspended', branch_id:owner, reason:'rebalanced'});
            const policyReasons: GateReason[] = ['effect_gate', 'extent_reached'];
            await gate.waitUntilClear(owner, signal, scope, policyReasons);
            if (rebalanced) await report({message:'branch_resumed', branch_id:owner});
            if (!point.admitted && managed && !gate.has(owner, 'extent_reached')) await extentGate(point, branch);
            await gate.waitUntilClear(owner, signal, scope, ['effect_gate']);
            const effectBlocked = effectful && await effectGate(point);
            if (effectBlocked) await gate.waitUntilClear(owner, signal, scope);
            if (effectBlocked) await report({message:'branch_resumed', branch_id:owner});
            if (actions.has(owner, actionId)) {
                await actions.wait(owner, actionId, point.actionKind, signal);
                return {kind:'allow'};
            }
            if (point.admitted || !managed) return { kind: 'allow' };

            const admit = typeof point.admit === 'function' ? point.admit() : point.admit;
            const artifact = policies.get(owner);
            const policyDigest = branch.yieldOnly !== true && admit && artifact && point.op.has_predictor !== false
                && await localAdmission(point) ? artifact.digest : undefined;
            if (policyDigest === undefined && !point.collectYield?.()) return { kind: 'allow' };
            const facts = policyDigest === undefined ? undefined : typeof point.admissionFacts === 'function'
                ? point.admissionFacts()
                : point.admissionFacts;
            const request = () => report({
                message: 'speculative_admission_request',
                task_id: taskId,
                policy_digest: policyDigest,
                branch_id: owner,
                action_id: actionId,
                action_kind: point.actionKind,
                name: point.name,
                arguments: point.arguments,
                ...facts,
                timestamp_ms: now(),
            });
            if (awaitAdmission) await actions.wait(owner, actionId, point.actionKind, signal, request);
            else await request();
            return policyDigest === undefined ? {kind:'allow'} : {kind:'admit', policyDigest};
        },

        releaseAll() {
            actions.cancelAll();
            gate.releaseAll();
        },
    };
}
