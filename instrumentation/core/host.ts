import { AscProxy, type ActionEffectResolution, type ExecutionAccess } from './asc-proxy.ts';
import { createInterposer } from './interposer.ts';
import * as telemetry from './telemetry.ts';

type Command = Parameters<ReturnType<typeof createInterposer>['control']>[0] & {
    command_id?: string;
    generation?: number;
    operation_id?: string;
    parent_branch_id?: string;
};
type Event = Record<string, unknown> & {
    message: string;
    branch_id?: string;
    action_id?: string;
    action_kind?: string;
    timestamp_ms?: number;
};
type SessionReference = { file: string; id: string; cwd: string };

export type ModelCompleteRequest = { provider: string; model: string; prompt: string; max_tokens: number };

export interface ProductDriver {
    models(required: readonly string[]): Promise<string[]>;
    completeModel(request: ModelCompleteRequest, signal: AbortSignal): Promise<{ text: string | null; usage?: unknown }>;
    replayEffect?(branch: string, operation: string, tool: string, args: unknown, signal: AbortSignal): Promise<void>;
    capabilities: Record<string, boolean>;
    sessionReference(): SessionReference | undefined;
    handle(command: Command): Promise<void>;
    // Cancellation must unblock any pending product input before the queue drains.
    cancelPending(branch?: string, terminal?: boolean): void;
    abortSessions(): Promise<unknown>;
    branches(): Iterable<string>;
    closeBranch(branch: string): Promise<void>;
    close(): void;
}

type Options = { socketPath: string; agentId: string; taskId: string; serviceName?: string };
type ReplayEntry<T> = { value: T; sequence?: number; settled: boolean };
const commandOperations = new Set(['abort', 'prepare_acceptance', 'cancel_acceptance', 'promote', 'resolve_pending', 'discard', 'cleanup']);
const immediateCommands = new Set(['ui_prompt_answer', 'prepare_acceptance']);
const cancellationCommands = new Set(['abort', 'discard', 'cleanup']);
const candidateTerminalEvents = new Set(['branch_failed', 'branch_released', 'agent_session_released']);
const replayHistory = 256, replayCapacity = 1024;

function positiveSequence(id: string) {
    const n = Number(id);
    return Number.isSafeInteger(n) && n > 0 && String(n) === id ? n : undefined;
}

// Keep the contiguous prefix even after retiring payloads so old IDs cannot execute again.
function replayWindow<T>() {
    const entries = new Map<string, ReplayEntry<T>>();
    const ahead = new Set<number>();
    let prefix = 0;
    function prune() {
        const floor = prefix - replayHistory;
        for (const [id, item] of entries) {
            if (item.settled && item.sequence !== undefined && item.sequence <= floor) entries.delete(id);
        }
    }
    return {
        get: (id: string) => entries.get(id)?.value,
        get full() { return entries.size >= replayCapacity; },
        seen(sequence: number) { return sequence <= prefix || ahead.has(sequence); },
        remember(id: string, value: T, sequence?: number, pending?: Promise<unknown>) {
            const entry = {value, sequence, settled: !pending};
            entries.set(id, entry);
            if (sequence !== undefined) {
                ahead.add(sequence);
                while (ahead.delete(prefix + 1)) prefix++;
            }
            if (pending) void pending.finally(() => {
                entry.settled = true;
                prune();
            }).catch(() => {});
            prune();
        },
    };
}

const actionKey = (branch: string | undefined, action: string | undefined) => JSON.stringify([branch, action]);
const errorReason = (error: unknown) => String(error instanceof Error ? error.message : error);

export function createHost({ socketPath, agentId, taskId, serviceName }: Options) {
    const ascProxy = new AscProxy(branch => report({message: 'environment_requested', branch_id: branch}));
    const activeActions = new Map<string, Event>();
    const reportedActions = new Set<string>();
    const candidatePhases = new Map<string, { phase: string; startedAt: number }>();
    const setupTasks = new Map<string, Promise<Event | undefined>>();
    const tasks = new Set<Promise<unknown>>();
    let closing = false;

    function reportPhase(payload: Record<string, unknown>) {
        void ascProxy.send({kind: 'message', payload: {...payload, message: 'phase_timing', task_id: taskId}});
    }
    ascProxy.phase = reportPhase;

    function report(payload: Record<string, unknown>): Promise<void> {
        const event = payload as Event;
        const { branch_id: branch, action_id: action } = event;
        let timing: Record<string, unknown> | undefined;
        if (event.message === 'action_started') {
            const id = actionKey(branch, action);
            activeActions.set(id, event);
            reportedActions.add(id);
        }
        if (event.message === 'action_finished') {
            const receivedAt = Date.now();
            activeActions.delete(actionKey(branch, action));
            timing = {branch_id: branch, action_id: action, phase: 'control_action_finished',
                started_at_ms: receivedAt, ended_at_ms: Math.max(receivedAt, Date.now())};
        }
        const candidate = branch === undefined ? undefined : candidatePhases.get(branch);
        if (candidate && branch !== undefined) {
            const next = event.message === 'branch_created' ? 'candidate_start'
                : event.message === 'branch_started' ? 'candidate_ready' : undefined;
            if (next || event.message === 'branch_ready') {
                const timestamp = Math.max(candidate.startedAt, event.timestamp_ms ?? Date.now());
                timing = {branch_id: branch, phase: candidate.phase,
                    started_at_ms: candidate.startedAt, ended_at_ms: timestamp};
                if (next) candidatePhases.set(branch, {phase: next, startedAt: timestamp});
                else candidatePhases.delete(branch);
            } else if (candidateTerminalEvents.has(event.message)) {
                candidatePhases.delete(branch);
            }
        }
        const envelope = {source: 'agent_adapter', ...payload};
        const sent = ascProxy.send({kind: 'message', payload: envelope, trace_context: telemetry.observe(envelope)});
        if (timing) reportPhase(timing);
        return sent;
    }

    const access = createInterposer({taskId, report, simulate: ({branch, actionId, name, arguments: args, signal}) =>
        ascProxy.simulateTool(branch, actionId, name, args, signal)});
    ascProxy.effectReport = async event => {
        if (event.message === 'effect_write_held') access.gate.block(event.branch_id as string, 'effect_write_held');
        if (event.message === 'action_effect_held') ascProxy.requireControl();
        await report(event);
        if (event.message === 'action_effect_held') ascProxy.requireControl();
    };

    async function finishActions(branch: string, status: string) {
        for (const action of [...activeActions.values()]) {
            if (action.branch_id === branch) await report({message: 'action_finished', task_id: taskId,
                branch_id: branch, action_id: action.action_id, action_kind: action.action_kind,
                status, result: null, timestamp_ms: Date.now()});
        }
    }

    function track(task: Promise<unknown>) {
        tasks.add(task);
        void task.finally(() => tasks.delete(task)).catch(() => ascProxy.destroy());
    }

    async function run(driver: ProductDriver) {
        const generations = new Map<string, number>();
        const deliveries = replayWindow<string>();
        const commands = replayWindow<{serialized: string; result: Promise<Event | undefined>}>();
        let commandQueue: Promise<unknown> = Promise.resolve();
        let transportError: unknown;
        const modelRequests = new Map<number, AbortController>();

        async function completeModel(request: ModelCompleteRequest & { request_id: number; timeout_ms: number; trace_context?: unknown }) {
            const {request_id, timeout_ms} = request;
            const controller = new AbortController();
            modelRequests.set(request_id, controller);
            const timeout = setTimeout(() => controller.abort(), timeout_ms);
            let text: string | null = null;
            let usage: unknown;
            try {
                const outcome = await telemetry.policyModel(request.trace_context, () => driver.completeModel(request, controller.signal));
                text = outcome.text;
                usage = outcome.usage;
            } catch {
                // Provider errors may include credentials; do not send or log them.
            } finally {
                clearTimeout(timeout);
                modelRequests.delete(request_id);
            }
            if (!controller.signal.aborted && Buffer.byteLength(text ?? '') > 1024 * 1024) text = null;
            const payload: Record<string, unknown> = {request_id, text: controller.signal.aborted ? null : text};
            if (usage !== undefined) payload.usage = usage;
            await ascProxy.send({kind: 'model_result', payload});
        }
        const stale = (command: Command) => {
            const generation = generations.get(command.branch_id);
            return generation !== undefined && command.generation !== undefined && generation !== command.generation;
        };

        async function apply(command: Command): Promise<Event | undefined> {
            const name = command.command;
            const branch = command.branch_id;
            const operation = commandOperations.has(name) ? name : undefined;
            const acknowledgement = (status: string): Event => ({message: 'command_result',
                command_id: command.command_id, branch_id: branch, operation, status, generation: command.generation ?? 0,
                ...(command.operation_id ? {operation_id: command.operation_id} : {})});
            let reason: string | undefined;
            let resumeBinding: (() => void) | undefined;
            try {
                if (stale(command)) throw Error('Stale command generation');
                if (command.generation !== undefined) generations.set(branch, command.generation);
                // A queued start can register a branch after cancellation was received.
                if (cancellationCommands.has(name)) resumeBinding = ascProxy.cancelBinding(branch, name !== 'abort');
                if (operation && command.command_id) {
                    await report(acknowledgement('accepted'));
                    await report(acknowledgement('started'));
                }
                const outcome = command.outcome as {phase?: string; execution_access?: ExecutionAccess | null} | undefined;
                if (name === 'start_branch' || name === 'start_candidate') {
                    ascProxy.start(branch, command.execution_access as ExecutionAccess | null | undefined,
                        name === 'start_candidate' && command.environment_id == null);
                }
                if (name === 'start_candidate') {
                    telemetry.startBranch(branch, 'candidate', command.parent_branch_id);
                    candidatePhases.set(branch, {phase: 'candidate_create', startedAt: Date.now()});
                } else if (name === 'prompt') {
                    telemetry.prompt(branch);
                }
                if (name === 'resolve_pending' && outcome?.phase === 'bind_environment') {
                    await access.control(command);
                    ascProxy.completeBinding(branch, outcome.execution_access);
                } else {
                    try {
                        if (name === 'discard') {
                            const results = await Promise.allSettled([driver.handle(command), ascProxy.cancel(branch)]);
                            for (const result of results) if (result.status === 'rejected') throw result.reason;
                        } else {
                            await driver.handle(command);
                        }
                    } catch (error) {
                        if (name === 'start_branch' || name === 'start_candidate') ascProxy.unbind(branch);
                        throw error;
                    } finally {
                        if (name === 'cleanup') ascProxy.unbind(branch);
                    }
                }
            } catch (error) {
                reason = errorReason(error);
            } finally {
                resumeBinding?.();
            }
            if (operation && command.command_id) {
                return {...acknowledgement(reason ? 'failed' : 'applied'), ...(reason ? {reason} : {})};
            }
            if (reason && name !== 'get_commands') return {message: 'branch_failed', branch_id: branch, reason};
        }

        try {
            await telemetry.initialize(serviceName);
            await ascProxy.open(socketPath);
            const required: string[] = JSON.parse(process.env.ASCOUT_POLICY_MODELS ?? '[]');
            const models = await driver.models(required);
            await report({message: 'agent_connected', agent_id: agentId, capabilities: driver.capabilities, models});
            await report({message: 'agent_ready', agent_id: agentId, session: driver.sessionReference()});
            // Keep the socket open for pending writes on clean EOF.
            for await (const wire of ascProxy.messages()) {
                if (wire.kind === 'replay_effect') {
                    const {request_id, branch_id, op_id, tool, arguments: args} = wire.payload;
                    track((async () => {
                        let error = null;
                        try {
                            if (!driver.replayEffect) throw Error('Host tool replay unsupported');
                            await driver.replayEffect(branch_id, op_id, tool, args, AbortSignal.timeout(29_000));
                        } catch (cause) { error = String(cause); }
                        await ascProxy.send({kind: 'replay_effect_result', payload: {request_id, error}});
                    })());
                    continue;
                }
                if (wire.kind === 'model_complete') {
                    const {request_id, provider, model, prompt, max_tokens, timeout_ms} = wire.payload;
                    if (!Number.isSafeInteger(request_id) || request_id <= 0 || typeof provider !== 'string'
                        || typeof model !== 'string' || typeof prompt !== 'string' || Buffer.byteLength(prompt) > 131072
                        || !Number.isSafeInteger(max_tokens) || max_tokens < 1 || max_tokens > 1024
                        || !Number.isSafeInteger(timeout_ms) || timeout_ms < 1 || timeout_ms > 300000) {
                        throw Error('Invalid Policy model request');
                    }
                    if (modelRequests.has(request_id)) throw Error('Duplicate Policy model request');
                    track(completeModel(wire.payload));
                    continue;
                }
                if (wire.kind === 'model_cancel') {
                    modelRequests.get(wire.payload.request_id)?.abort();
                    continue;
                }
                if (wire.kind !== 'command' && wire.kind !== 'delivery') throw Error('Unexpected message direction');
                const command: Command = wire.kind === 'delivery' ? wire.payload.command : wire.payload;
                const serialized = JSON.stringify(command);
                if (wire.kind === 'delivery') {
                    const deliveryId = String(wire.payload.id);
                    const previous = deliveries.get(deliveryId);
                    if (previous !== undefined && previous !== serialized) throw Error('delivery id reused with different command');
                    if (previous === undefined) {
                        const sequence = positiveSequence(deliveryId);
                        if (sequence !== undefined && deliveries.seen(sequence)) throw Error('identity expired; command was not executed');
                        if (deliveries.full) throw Error('identity window full; command was not accepted');
                        deliveries.remember(deliveryId, serialized, sequence);
                    }
                    await ascProxy.send({kind: 'received', payload: {id: wire.payload.id}});
                    if (previous !== undefined) continue;
                }

                if (command.command === 'action_effect_resolution') {
                    const {branch_id, action_id, generation, resolution} = command;
                    const decision = resolution as ActionEffectResolution | undefined;
                    if (typeof action_id !== 'string' || !Number.isSafeInteger(generation)
                        || (decision?.decision !== 'discard' && decision?.decision !== 'deliver')) {
                        throw Error('Invalid network action resolution');
                    }
                    ascProxy.resolveActionEffect(branch_id, action_id, generation!, decision);
                    continue;
                }
                if (command.command === 'release_write_results') {
                    access.gate.release(command.branch_id, 'effect_write_held');
                    ascProxy.releaseWriteResults(command.branch_id, Number(command.promotion));
                    continue;
                }
                const id = command.command_id;
                const old = id ? commands.get(id) : undefined;
                if (old && old.serialized !== serialized) {
                    await report({message: 'branch_failed', branch_id: command.branch_id, reason: 'Command id reused with different payload'});
                    continue;
                }
                const sequence = id ? positiveSequence(/^command-([1-9][0-9]*)-/.exec(id)?.[1] ?? '') : undefined;
                if (!old && id && (commands.full || (sequence !== undefined && commands.seen(sequence)))) {
                    await report({message: 'branch_failed', branch_id: command.branch_id,
                        reason: 'Command identity expired or window full; command was not executed'});
                    continue;
                }
                const cancels = !old && !stale(command) && cancellationCommands.has(command.command);
                // Release waits before draining work which may itself be waiting for them.
                const resume = cancels ? ascProxy.cancelBinding(command.branch_id, command.command !== 'abort') : undefined;
                if (cancels) {
                    ascProxy.cancelActions(command.branch_id);
                    access.gate.release(command.branch_id, 'effect_write_held');
                    driver.cancelPending(command.branch_id, command.command !== 'abort');
                }
                const dispatch = async () => {
                    try {
                        return await telemetry.command(command.command, wire.payload.trace_context, () => apply(command));
                    } finally {
                        resume?.();
                    }
                };
                let result = old?.result;
                if (!result) {
                    if (immediateCommands.has(command.command)) result = dispatch();
                    else {
                        result = commandQueue.then(dispatch);
                        // Candidate setup can await an event delivered by a later command.
                        if (command.command !== 'start_candidate') commandQueue = result;
                    }
                    if (command.command === 'start_candidate') {
                        const branch = command.branch_id;
                        const setup = result;
                        setupTasks.set(branch, setup);
                        void setup.finally(() => {
                            if (setupTasks.get(branch) === setup) setupTasks.delete(branch);
                        }).catch(() => {});
                    }
                    if (id) commands.remember(id, {serialized, result}, sequence, result);
                }
                track(result.then(reply => reply ? report(reply) : undefined));
            }
        } catch (error) {
            transportError = error;
        } finally {
            closing = true;
            for (const controller of modelRequests.values()) controller.abort();
            ascProxy.stopBindings();
            try {
                driver.cancelPending();
                access.releaseAll();
                await commandQueue.catch(() => {});
                await driver.abortSessions();
                await Promise.allSettled(tasks);
                for (const branch of [...driver.branches()]) {
                    try {
                        await driver.closeBranch(branch);
                        await finishActions(branch, 'cancelled');
                    } catch (error) {
                        transportError ??= error;
                        console.error(`Session shutdown failed for ${branch}:`, error);
                        await report({message: 'agent_failed', agent_id: agentId, reason: `Session shutdown failed for ${branch}: ${error}`});
                    } finally {
                        ascProxy.unbind(branch);
                    }
                }
                driver.close();
                if (!transportError && !ascProxy.error) await report({message: 'agent_released', agent_id: agentId, session: driver.sessionReference()});
            } catch (error) {
                transportError ??= error;
            } finally {
                try {
                    await ascProxy.close();
                } finally {
                    if (transportError) console.error('Agent control connection failed:', transportError);
                    await telemetry.shutdown();
                }
            }
        }
        return transportError || ascProxy.error ? 1 : 0;
    }

    return {
        run, access, ascProxy, report, finishActions, track,
        get closing() { return closing; },
        get hasPendingSetups() { return setupTasks.size > 0; },
        async waitForSetup(branch: string) { await setupTasks.get(branch)?.catch(() => {}); },
        takeReportedAction: (branch: string, action: string) => reportedActions.delete(actionKey(branch, action)),
        hasActiveAction(branch: string, kind: string) {
            for (const action of activeActions.values()) if (action.branch_id === branch && action.action_kind === kind) return true;
            return false;
        },
        toolContext: telemetry.toolContext,
        promote: telemetry.promote,
    };
}
