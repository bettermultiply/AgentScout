import { ActionHold, BranchGate } from './waits.ts';

export type ForkTrigger = {patterns: {program_basename: string; args_prefix?: string[]}[]};
type Allow = {kind: 'allow'; fork_trigger?: ForkTrigger};
const allowed: Allow = {kind: 'allow'};
type Split = {kind: 'split_execute'; segments: {op?: string | null; command: string}[]};
export type ModelOutput =
    | {kind: 'tool_calls'; tool_calls: {name: string; arguments: Record<string, unknown>}[]}
    | {kind: 'text'; text: string};
type ReuseModelOutput = {kind: 'reuse_model_output'; model_output: ModelOutput};
type Reply = Allow | Split | ReuseModelOutput | {kind: 'suspended' | 'simulate'};
type Simulation = {op_id: string; adapter_id: string; result: unknown};
type Disposition = Allow | Split | ReuseModelOutput | {kind: 'simulated'; simulation: Simulation};
type Filter = {kind?: string; names?: string | readonly string[]};
type Rule = {
    name: string;
    admit: {include: readonly Filter[]; exclude: readonly Filter[]};
    extent: {stop_at: string | null; check_before_action: boolean};
    effect: EffectRules;
};
type EffectMode = 'allow' | 'simulate' | 'block' | 'deny';
type EffectRules = {tools: Record<string, EffectMode>; default: EffectMode; custom: boolean; block_detail?: string | null};
type FilterTable = {digest: string; rules: readonly Rule[]};
type ControlCommand = {command: string; branch_id: string; [field: string]: unknown};
type ExecutionPoint = {
    branch: string;
    workspace?: string;
    actionId: string;
    actionKind: string;
    name: string;
    arguments?: unknown;
    admit: boolean | (() => boolean);
    collectYield?: () => boolean;
    checkpoint?: () => unknown;
    signal?: AbortSignal;
};

type Options = {
    taskId: string;
    report: (message: Record<string, unknown>) => Promise<void>;
    now?: () => number;
    simulate?: (point: ExecutionPoint) => Promise<Simulation>;
};

export function createInterposer({taskId, report, simulate, now = Date.now}: Options) {
    const tables = new Map<string, FilterTable>();
    // The control plane selects this binding in StartCandidate. It is not execution progress.
    const candidateRules = new Map<string, Rule | undefined>();
    const effects = new Map<string, EffectRules>();
    const gate = new BranchGate();
    const actions = new ActionHold<Reply>();

    return {
        gate,
        actions,
        async control(command: ControlCommand) {
            const branch = command.branch_id;
            switch (command.command) {
                case 'local_policy':
                    if (typeof command.policy_digest !== 'string' || !Array.isArray(command.rules)) {
                        throw Error('Invalid Policy filter table');
                    }
                    tables.set(branch, {digest: command.policy_digest, rules: command.rules});
                    effects.set(branch, command.effect as EffectRules);
                    return;
                case 'start_candidate': {
                    const table = tables.get(command.parent_branch_id as string);
                    if (table) tables.set(branch, table);
                    const rule = table?.rules.find(rule => rule.name === command.rule_name);
                    candidateRules.set(branch, rule);
                    effects.set(branch, rule?.effect ?? {tools: {}, default: 'block', custom: false});
                    return;
                }
                case 'pause':
                    gate.block(branch, 'rebalanced');
                    return;
                case 'resume':
                    gate.release(branch, 'rebalanced');
                    return;
                case 'resolve_pending': {
                    const outcome = command.outcome as (Omit<Split, 'kind'> & {phase: string; reason: string; model_output?: ModelOutput; fork_trigger?: ForkTrigger}) | undefined;
                    const id = command.operation_id as string;
                    switch (outcome?.phase) {
                        case 'execute':
                            if (outcome.fork_trigger) {
                                actions.release(branch, id, {kind: 'allow', fork_trigger: outcome.fork_trigger});
                            }
                            return;
                        case 'deny':
                            actions.deny(branch, id, Error(outcome.reason));
                            return;
                        case 'suspend':
                            if (outcome.reason === 'extent_reached' || outcome.reason === 'effect_gate') {
                                gate.block(branch, outcome.reason, undefined, outcome.reason === 'effect_gate' ? 'tool' : undefined);
                                actions.release(branch, id, {kind: 'suspended'});
                            }
                            return;
                        case 'simulate':
                            actions.release(branch, id, {kind: 'simulate'});
                            return;
                        case 'split_execute':
                            actions.release(branch, id, {kind: 'split_execute', segments: outcome.segments});
                            return;
                        case 'reuse_model_output':
                            if (outcome.model_output) {
                                actions.release(branch, id, {kind: 'reuse_model_output', model_output: outcome.model_output});
                            }
                            return;
                        default:
                            if (gate.release(branch, 'extent_reached') && outcome === undefined) {
                                await report({message: 'branch_resumed', branch_id: branch});
                            }
                            return;
                    }
                }
                case 'promote': {
                    if (command.part || typeof command.parent_branch_id !== 'string') return;
                    const parent = command.parent_branch_id;
                    const next = effects.get(parent);
                    if (next) effects.set(branch, next);
                    else if (tables.has(parent)) throw Error('Promotion target has no bound effect rules');
                    else effects.delete(branch);
                    if (candidateRules.has(parent)) candidateRules.set(branch, candidateRules.get(parent));
                    else candidateRules.delete(branch);
                    gate.release(branch, 'effect_gate');
                    gate.release(branch, 'extent_reached');
                    return;
                }
                case 'discard':
                case 'cleanup':
                    actions.cancel(branch);
                    candidateRules.delete(branch);
                    effects.delete(branch);
                    gate.clear(branch);
                    if (command.command === 'cleanup') tables.delete(branch);
            }
        },

        async beforeAction(point: ExecutionPoint): Promise<Disposition> {
            return beforeAction(point);
        },

        releaseAll() {
            actions.cancelAll();
            gate.releaseAll();
        },
    };

    async function beforeAction(point: ExecutionPoint): Promise<Disposition> {
            const {branch, actionId, actionKind, signal, name} = point;
            const tool = actionKind === 'tool_execution';
            const scope = tool ? 'tool' : 'model';
            const paused = gate.has(branch, 'rebalanced');
            if (paused) await report({message: 'branch_suspended', branch_id: branch, reason: 'rebalanced'});
            await gate.waitUntilClear(branch, signal, scope);
            if (paused) await report({message: 'branch_resumed', branch_id: branch});
            const previous = actions.has(branch, actionId);
            const candidate = candidateRules.get(branch);
            const table = tables.get(branch);
            const collectYield = point.collectYield?.() ?? false;
            const kind = tool ? name : actionKind;
            const matches = (filter: Filter) => (filter.kind === undefined || filter.kind === kind || tool && filter.kind === 'tool')
                && (filter.names === undefined || (typeof filter.names === 'string' ? filter.names === name : filter.names.includes(name)));
            const admit = (typeof point.admit === 'function' ? point.admit() : point.admit)
                && Boolean(table?.rules.some(rule => rule.admit.include.some(matches) && !rule.admit.exclude.some(matches)));
            const extent = candidate?.extent.check_before_action === true;
            const rule = effects.get(branch);
            const declared = rule && Object.hasOwn(rule.tools, name) ? rule.tools[name] : undefined;
            const effect = tool && rule !== undefined && Boolean(rule.block_detail || (declared ?? (rule.custom ? undefined : rule.default)) !== 'allow');
            const simulateAction = async (): Promise<Disposition> => {
                try {
                    if (!simulate) throw Error('Runtime simulation unavailable');
                    return {kind: 'simulated', simulation: await simulate(point)};
                } catch (error) {
                    signal?.throwIfAborted();
                    gate.block(branch, 'effect_gate', undefined, 'tool');
                    actions.remove(branch, actionId);
                    await report({message: 'branch_suspended', branch_id: branch, reason: 'effect_gate', detail: String(error)});
                    return beforeAction(point);
                }
            };
            if (!previous && !extent && !rule?.block_detail && tool && declared === 'simulate') return simulateAction();
            if (!previous && !admit && !collectYield && !extent && !effect) return allowed;
            const outcome = await actions.wait(branch, actionId, actionKind, signal, () => report({
                message: 'before_action_request', task_id: taskId, policy_digest: table?.digest,
                branch_id: branch, action_id: actionId, action_kind: actionKind, name,
                arguments: point.arguments, checkpoint: admit ? point.checkpoint?.() : undefined,
                workspace: point.workspace,
                collect_yield: collectYield, admit,
                timestamp_ms: now(),
            }));
            await gate.waitUntilClear(branch, signal, scope);
            if (outcome?.kind === 'simulate') return simulateAction();
            if (outcome && outcome.kind !== 'allow' && outcome.kind !== 'split_execute' && outcome.kind !== 'reuse_model_output') {
                actions.remove(branch, actionId);
                return beforeAction(point);
            }
            return outcome ?? allowed;
    }
}
