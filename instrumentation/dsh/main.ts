import { randomUUID } from 'node:crypto';
import { parseArgs } from 'node:util';
import type { Context } from '@deepseek-ai/cordis';
import type { Agent, AgentHandle, CreateAgentOptions, ModelSelection } from '@deepseek-ai/dsh-agent';
import type { ContentBlock, ToolCallBlock } from '@deepseek-ai/dsh-llm';
import type { SessionEvent } from '@deepseek-ai/dsh-session';
import type {} from '@deepseek-ai/dsh-agent-default-model';
import type {} from '@deepseek-ai/dsh-agent-loop';
import type { CommandDescriptor } from '@deepseek-ai/dsh-commands';
import type {} from '@deepseek-ai/dsh-user-approval';
import type {} from '@deepseek-ai/dsh-session-persistence';
import type { ToolExecutionResult } from '@deepseek-ai/dsh-tools';
import { createHost, pendingSiblingCalls, runTurnContinuation, type ProductDriver, type ToolReuseMapping } from '../core/index.ts';
import { recordPolicyModelUsage } from '../core/telemetry.ts';
import type { ExecutionAccess } from '../core/asc-proxy.ts';
import { dshModules } from './installation.ts';
import { executionEvidence, executionProfile, registerBranch } from './execution.ts';
import { installBoundaries, toolCalls, type Branch } from './boundaries.ts';
import { interaction } from './interaction.ts';

declare module '@deepseek-ai/dsh-llm' {
    interface MessageSourceMap {
        'plugin:ascout-notification': { kind: 'plugin:ascout-notification' };
    }
}

type ToolResult = Extract<SessionEvent, { type: 'tool/result' }>;
type AssistantEvent = Extract<SessionEvent, { type: 'assistant/message' }>;
type PartialDelivery = {
    id: string;
    notification?: unknown;
    pair?: { assistant: AssistantEvent['data']; tool?: ToolResult['data'] };
};
type LiveBranch = Branch & { sessionId: string; handle: AgentHandle; unregister(): void };
type Command = Parameters<ProductDriver['handle']>[0];

function modelSelection(value: string, reasoningEffort?: unknown): ModelSelection {
    const slash = value.indexOf('/');
    if (slash < 1 || slash === value.length - 1) throw Error('Model must use provider/model syntax');
    return { provider: value.slice(0, slash), model: value.slice(slash + 1),
        ...(typeof reasoningEffort === 'string' ? { reasoningEffort: reasoningEffort as ModelSelection['reasoningEffort'] } : {}) };
}

const { positionals: [socketPath, agentId = 'agent'], values } = parseArgs({
    allowPositionals: true, options: { model: { type: 'string' } },
});
if (!socketPath) throw Error('dsh instrumentation requires an Agent socket path');
const requestedModel = values.model === undefined ? undefined : modelSelection(values.model);
const taskId = process.env.ASCOUT_TASK_ID ?? '';
const nativeReference = JSON.parse(process.env.ASCOUT_OPEN_SESSION ?? 'null') as
    | { file?: string; id?: string; cwd?: string; driver?: string }
    | null;
const host = createHost({ socketPath, agentId, taskId, serviceName: 'ascout-dsh' });
const { ascProxy, access, report } = host;
const modules = dshModules();
const [{ runProfile }, { initProfile, resolveProfileDir, loadLayeredEnv }, messages, sessions] = await Promise.all([
    modules.profileBoot(), modules.load('@deepseek-ai/dsh-app-boot'),
    modules.load('@deepseek-ai/dsh-llm/message') as Promise<typeof import('@deepseek-ai/dsh-llm/message')>,
    modules.load('@deepseek-ai/dsh-session', '@deepseek-ai/dsh-agent') as Promise<typeof import('@deepseek-ai/dsh-session')>,
]);
const { createUserMessage, createToolResultMessage } = messages;
const { SessionId, SessionSeq, SessionLogOffset, buildForkSeed } = sessions;
const profile = 'ascout';
const environment = loadLayeredEnv('dsh');
initProfile(resolveProfileDir(profile), ['@deepseek-ai/dsh-base']);
const overlay = executionProfile(ascProxy, taskId, modules, host.toolContext, access.gate);
type Profile = { ctx: Context; shutdown: { shutdown(code: number): Promise<void> } };
const { ctx, shutdown }: Profile = await runProfile({ environment, profile, patchFiles: [overlay.path], args: [] })
    .catch((error: unknown) => { overlay.dispose(); throw error; });
const registry = ctx.get('agents')!;
const persistence = ctx.get('sessionPersistence')!;
const branches = new Map<string, LiveBranch>();
const bySession = new Map<string, LiveBranch>();
const setups = new Map<string, AbortController>();
const continuations = new Map<string, AbortController>();
const cancelled = new Set<string>();
const yieldCandidates = new Map<string, string>();
const partialDeliveries = new Map<string, PartialDelivery[]>();
let authority: LiveBranch | undefined;
let commandCatalog: readonly CommandDescriptor[] | undefined;
let reference: (NonNullable<ReturnType<ProductDriver['sessionReference']>> & { driver: 'dsh' }) | undefined;
const placeholder = createUserMessage({ content: [],
    source: { kind: 'runtime-context' } as unknown as Parameters<typeof createUserMessage>[0]['source'] });
const emit = (id: string, message: string, fields = {}) => report({ ...fields, branch_id: id, message });
const ui = interaction(report);

ctx.on('approval/request', (request, next) => {
    const branch = bySession.get(request.agent.session.id);
    if (!branch) return next();
    if (host.closing || cancelled.has(branch.id)) return Promise.resolve('cancelled');
    return ui.approve(branch.id, request.toolName, request.displayReason?.en ?? request.reason, request.signal);
}, { prepend: true });
ctx.on('user-questions/request', async (request, next) => {
    const branch = request.agent && bySession.get(request.agent.session.id);
    if (!branch) return next();
    const answer = !host.closing && !cancelled.has(branch.id)
        ? await ui.ask(branch.id, request.questions, request.signal) : undefined;
    if (!answer) throw Error('User question cancelled');
    return answer;
}, { prepend: true });

const boundaries = installBoundaries(ctx, host, taskId, agent => bySession.get(agent.session.id), id => bySession.get(id),
    branch => branch === authority, branch => branch === authority && [...yieldCandidates.values()].includes(branch.id), placeholder);

function appendNotification(branch: LiveBranch, notification: unknown) {
    if (typeof notification !== 'string' || !notification.trim()) throw Error('Invalid notification');
    const message = createUserMessage({ content: [{ type: 'text', text: notification }],
        source: { kind: 'plugin:ascout-notification' } });
    branch.handle.agent.session.append('user/message', message, { surfaceOp: 'append' });
    if (branch.parkedModel) branch.pendingInputs.push(message);
}

function reusedToolResult(sourceBranch: LiveBranch, parentBranch: LiveBranch, mapping: ToolReuseMapping): ToolExecutionResult {
    const { source_action_id, target_action_id, model_action_id } = mapping;
    const source = sourceBranch.handle.agent.session.snapshotEvents().findLast(
        (event): event is ToolResult => event.type === 'tool/result' && event.data.message.source.callId === source_action_id);
    const lastAssistant = parentBranch.handle.agent.session.snapshotEvents().findLast(
        (event): event is AssistantEvent => event.type === 'assistant/message');
    const target = lastAssistant && toolCalls(lastAssistant.data.message.content).find(call => call.id === target_action_id);
    if (!access.gate.has(parentBranch.id, 'result_arbitration', model_action_id)
        || !source || !target || (mapping.output_position === 'before' && source.data.message.isError)) {
        throw Error('Accepted tool result pairing unavailable');
    }
    return { content: structuredClone(source.data.message.content), isError: source.data.message.isError, value: undefined };
}

function partialPair(source: LiveBranch, actionId: string): PartialDelivery['pair'] {
    const events = source.handle.agent.session.snapshotEvents();
    const tool = events.findLast(
        (event): event is ToolResult => event.type === 'tool/result' && event.data.message.source.callId === actionId);
    if (tool) {
        const assistant = events.findLast((event): event is AssistantEvent => event.type === 'assistant/message'
            && toolCalls(event.data.message.content).some(call => call.id === actionId));
        const call = assistant && toolCalls(assistant.data.message.content).find(part => part.id === actionId);
        if (assistant && call) {
            return {
                assistant: structuredClone({ ...assistant.data, message: { ...assistant.data.message, content: [call] } }),
                tool: structuredClone(tool.data),
            };
        }
    }
    const assistant = events.findLast((event): event is AssistantEvent => event.type === 'assistant/message');
    const textParts = assistant?.data.message.content.filter(part => part.type === 'text' && part.text.trim());
    if (assistant && textParts?.length) {
        return { assistant: structuredClone({ ...assistant.data, message: { ...assistant.data.message, content: textParts } }) };
    }
    return undefined;
}

function appendPartialResults(parent: LiveBranch, command?: Command, source?: LiveBranch) {
    const queue = partialDeliveries.get(parent.id) ?? [];
    if (command && source) {
        const mappings = (command.reuse_tool_result as ToolReuseMapping[] | undefined) ?? [];
        const reused = new Set(mappings.map(mapping => mapping.source_action_id));
        const items = (command.results as { id: string; notification?: unknown }[] | undefined) ?? [];
        for (const item of items) {
            if (!reused.has(item.id)) {
                queue.push({ id: item.id, notification: item.notification, pair: partialPair(source, item.id) });
            }
        }
    }
    if (!queue.length) return;
    const events = parent.handle.agent.session.snapshotEvents();
    const calls = new Set<string>(), completed = new Set<string>();
    for (const event of events) {
        if (event.type === 'assistant/message') {
            for (const call of toolCalls(event.data.message.content)) calls.add(call.id);
        } else if (event.type === 'tool/result') {
            completed.add(event.data.message.source.callId);
        }
    }
    if ([...calls].some(id => !completed.has(id))) {
        partialDeliveries.set(parent.id, queue);
        return;
    }
    partialDeliveries.delete(parent.id);
    for (const item of queue) {
        if (item.pair) {
            const { assistant, tool } = item.pair;
            if (tool) {
                const call = assistant.message.content[0] as ToolCallBlock;
                if (calls.has(call.id)) {
                    let nextId = `ascout-${item.id}-${call.id}`;
                    while (calls.has(nextId)) nextId += '-';
                    call.id = nextId as ToolCallBlock['id'];
                    tool.message = createToolResultMessage({
                        callId: call.id, content: tool.message.content, isError: tool.message.isError,
                    });
                }
                calls.add(call.id);
            }
            parent.handle.agent.session.append('assistant/message', assistant, { surfaceOp: 'append' });
            if (parent.parkedModel) parent.pendingInputs.push(assistant.message);
            if (tool) {
                parent.handle.agent.session.append('tool/result', tool, { surfaceOp: 'append' });
                if (parent.parkedModel) parent.pendingInputs.push(tool.message);
            }
        } else if (typeof item.notification === 'string' && item.notification.trim()) {
            appendNotification(parent, item.notification);
        }
    }
}

ctx.on('session/event', (session, event) => {
    const branch = bySession.get(session.id);
    if (!branch) return;
    if (event.type === 'user/message' && event.data.source.kind === 'user') {
        host.track(emit(branch.id, 'transcript', { entry: event.data, session_entry_id: String(event.seq) }));
    } else if (event.type === 'assistant/message' || event.type === 'tool/result') {
        host.track(emit(branch.id, 'transcript', { entry: event.data.message, session_entry_id: String(event.seq) }));
        if (event.type === 'tool/result') appendPartialResults(branch);
    } else if (event.type === 'turn/end') {
        const { reason } = event.data;
        appendPartialResults(branch);
        branch.checkpoints.clear();
        host.track((async () => {
            // Runtime can suspend a workspace while dsh is still preparing its next step.
            // Publish the turn end after acceptance settles so the old writer cannot end the winner's task.
            if (access.gate.has(branch.id, 'acceptance')) {
                await access.gate.waitUntilClear(branch.id, undefined, undefined,
                    ['rebalanced', 'extent_reached', 'effect_gate', 'result_arbitration']);
            }
            if (reason.kind === 'error' || reason.kind === 'blocked') {
                await emit(branch.id, 'turn_failed', { reason: reason.kind === 'error' ? reason.error.message : reason.kind });
            }
            await emit(branch.id, 'turn_completed');
            if (branch === authority) await updateReference(branch);
        })());
    }
});

async function updateReference(branch: LiveBranch) {
    const file = (await persistence.stat(SessionId(branch.sessionId)))?.location?.path;
    if (file && branch === authority) reference = { file, id: branch.sessionId, cwd: branch.cwd, driver: 'dsh' };
}

function prompt(branchId: string, text: unknown) {
    if (authority?.id !== branchId || !branches.has(branchId)) throw Error('Only the authority accepts user input');
    if (typeof text !== 'string') throw Error('Expected a text prompt');
    authority.handle.agent.followup(createUserMessage({ content: [{ type: 'text', text }], source: { kind: 'user' } }));
}

async function createBranch(command: Command, options: Omit<CreateAgentOptions, 'sessionId' | 'meta'> & { resumeId?: string },
    state: Partial<Pick<Branch, 'continueStep' | 'continuationAction' | 'predictedCalls'>> = {}) {
    const id = command.branch_id;
    if (typeof command.workspace !== 'string' || branches.has(id)) throw Error('Branch requires a unique id and a workspace');
    const cwd = command.workspace;
    const { resumeId, ...createOptions } = options;
    const sessionId = SessionId(resumeId ?? randomUUID());
    if (resumeId && !(await persistence.stat(sessionId))?.location?.path) {
        throw Error(`Invalid dsh session reference: ${resumeId}`);
    }
    const unregister = registerBranch(sessionId, { id, cwd });
    try {
        const handle = resumeId
            ? await registry.resume({ resumeSessionId: sessionId, agentOptions: createOptions.agentOptions })
            : await registry.create({ ...createOptions, sessionId, meta: { cwd, isSeeded: createOptions.seed !== undefined } });
        if (host.closing || cancelled.has(id) || createOptions.signal?.aborted) {
            await handle.dispose();
            throw Error('Branch creation cancelled');
        }
        const branch: LiveBranch = { id, sessionId, cwd, handle, unregister,
            checkpoints: new Map(), continueStep: false, pendingInputs: [], parkedModel: false, ...state };
        branches.set(id, branch);
        bySession.set(sessionId, branch);
        return branch;
    } catch (error) { unregister(); throw error; }
}
async function started(branch: LiveBranch) {
    for (const message of ['branch_created', 'branch_started', 'branch_ready']) await emit(branch.id, message);
}

function predictedResult(prediction: unknown): { content: ContentBlock[]; isError: boolean } {
    const body = prediction as { content?: unknown; isError?: boolean } | null;
    const raw = body?.content ?? (Array.isArray(prediction) ? prediction : [prediction]);
    if (Array.isArray(raw) && raw.every(block => block?.type === 'text' && typeof block.text === 'string'
        || block?.type === 'image' && block.attachment)) return { content: raw, isError: body?.isError ?? false };
    return { content: [{ type: 'text', text: typeof prediction === 'string' ? prediction : JSON.stringify(prediction) }],
        isError: body?.isError ?? false };
}

async function startCandidate(command: Command) {
    const id = command.branch_id;
    const parent = command.parent_branch_id && branches.get(command.parent_branch_id);
    const operation = command.operation_id;
    const checkpoint = parent && operation ? parent.checkpoints.get(operation) : undefined;
    const token = command.checkpoint as Partial<NonNullable<typeof checkpoint>['token']> | undefined;
    if (!parent || !operation || !checkpoint || token?.adapter !== 'dsh' || token.kind !== 'checkpoint'
        || token.opaqueId !== checkpoint.token.opaqueId || cancelled.has(id) || host.closing) throw Error('Candidate checkpoint unavailable');
    checkpoint.speculationSkipped = false;
    const controller = new AbortController();
    setups.set(id, controller);
    await access.control(command);
    try {
        const log = [...checkpoint.events];
        const agent = parent.handle.agent;
        const prediction = command.prediction as { kind?: string; tool_calls?: { name: string; arguments: unknown }[] } | undefined;
        const predictedCalls = prediction?.kind === 'predicted_tool_calls' ? prediction.tool_calls?.map((call, index): ToolCallBlock => ({
            type: 'tool-call', name: call.name, id: `pred-${id}-${index}` as ToolCallBlock['id'], arguments: JSON.stringify(call.arguments),
        })) : undefined;
        if (prediction?.kind === 'predicted_tool_calls' && !predictedCalls?.length) throw Error('Missing predicted tool calls');
        const targetCallId = checkpoint.toolCallId ?? operation;
        let continuation: {
            turn: number;
            step: number;
            targetCall: ToolCallBlock;
            predicted: { content: ContentBlock[]; isError: boolean };
            hasRemainingSegments: boolean;
            pendingSiblings: ToolCallBlock[];
        } | undefined;
        if (prediction != null && !predictedCalls) {
            const assistant = log.findLast(event => event.type === 'assistant/message');
            if (!assistant) throw Error('Missing tool checkpoint');
            const calls = toolCalls(assistant.data.message.content);
            const targetCall = calls.find(call => call.id === targetCallId && call.name === command.tool_name);
            if (!targetCall) throw Error('Invalid tool checkpoint');
            const completedIds = new Set(
                log.filter((event): event is ToolResult => event.type === 'tool/result' && event.seq > assistant.seq)
                    .map(event => event.data.message.source.callId),
            );
            const pendingSiblings = pendingSiblingCalls(calls, targetCallId, call => call.id, completedIds);
            const predicted = predictedResult(prediction);
            const hasRemainingSegments = Boolean(checkpoint.remainingSegments?.length);
            if (!hasRemainingSegments && pendingSiblings.length === 0) {
                const data = {
                    turn: assistant.data.turn,
                    step: assistant.data.step,
                    message: createToolResultMessage({
                        ...predicted, callId: targetCall.id, content: [...checkpoint.prefix?.content ?? [], ...predicted.content],
                    }),
                };
                log.push({ type: 'tool/result', seq: SessionSeq(log.length), time: Date.now(), data, surfaceOp: 'append' });
            } else {
                continuation = {
                    turn: assistant.data.turn,
                    step: assistant.data.step,
                    targetCall,
                    predicted,
                    hasRemainingSegments,
                    pendingSiblings,
                };
            }
        }
        const seed = buildForkSeed(log, SessionSeq(log.length - 1));
        const selection = agent.model.current()!;
        const options = command.model_options as { model?: string; thinking?: string; candidate_guidance?: string } | undefined;
        const branch = await createBranch(command, { seed, inheritedEventCount: SessionLogOffset(log.length),
            agentOptions: selection, signal: controller.signal }, { continueStep: true,
            continuationAction: prediction == null ? operation : undefined, predictedCalls });
        if (options?.model || options?.thinking) {
            const next = modelSelection(options.model ?? `${selection.provider}/${selection.model}`,
                options.thinking ?? selection.reasoningEffort);
            const provider = options.model ? await resolveModelRoute(next.provider, next.model, controller.signal) : next.provider;
            if (!provider) throw Error(`dsh model unavailable: ${next.provider}/${next.model}`);
            branch.handle.agent.model.select({ ...next, provider });
        }
        if (!continuation && options?.candidate_guidance) appendNotification(branch, options.candidate_guidance);
        await started(branch);
        for (const event of log.slice(checkpoint.events.length)) if (event.type === 'tool/result') {
            await emit(id, 'transcript', { entry: event.data.message, session_entry_id: String(event.seq) });
        }
        if (continuation) {
            const contController = new AbortController();
            continuations.set(id, contController);
            const cont = continuation;
            host.track((async () => {
                try {
                    await runTurnContinuation<ToolCallBlock, Pick<ToolExecutionResult, 'content' | 'isError'>>({
                        targetCall: cont.targetCall,
                        hasRemainingSegments: cont.hasRemainingSegments,
                        pendingSiblings: cont.pendingSiblings,
                        signal: contController.signal,
                        runRemainingSegments: cont.hasRemainingSegments ? async () => {
                            const initialContent = [...checkpoint.prefix?.content ?? [], ...cont.predicted.content];
                            return boundaries.runCandidateSegments(
                                branch,
                                branch.handle.agent,
                                cont.targetCall.id,
                                initialContent,
                                cont.predicted.isError ? 1 : 0,
                                cont.predicted.isError,
                                checkpoint.statePreamble ?? '',
                                checkpoint.remainingSegments!,
                                checkpoint.bashArgs ?? {},
                                contController.signal,
                            );
                        } : undefined,
                        predictedResult: () => ({
                            content: [...checkpoint.prefix?.content ?? [], ...cont.predicted.content],
                            isError: cont.predicted.isError,
                        }),
                        runSiblingCall: async sibling => {
                            const tools = ctx.get('tools')!;
                            const batch = await tools.execute({
                                agent: branch.handle.agent,
                                signal: contController.signal,
                                calls: [sibling],
                            } as Parameters<typeof tools.execute>[0]);
                            return batch.results[0].result;
                        },
                        recordResult: (call, result) => {
                            branch.handle.agent.session.append({
                                type: 'tool/result',
                                data: {
                                    turn: cont.turn,
                                    step: cont.step,
                                    message: createToolResultMessage({
                                        content: result.content,
                                        isError: result.isError,
                                        callId: call.id,
                                    }),
                                },
                                surfaceOp: 'append',
                            });
                        },
                    });
                    if (!contController.signal.aborted && !cancelled.has(id) && !host.closing) {
                        if (options?.candidate_guidance) appendNotification(branch, options.candidate_guidance);
                        branch.handle.agent.followup(placeholder);
                    }
                } catch (error) {
                    if (!contController.signal.aborted && !cancelled.has(id) && !host.closing) {
                        await emit(id, 'branch_failed', { reason: String(error instanceof Error ? error.message : error) });
                    }
                } finally {
                    if (continuations.get(id) === contController) continuations.delete(id);
                }
            })());
        } else if (!controller.signal.aborted && !host.closing) {
            branch.handle.agent.followup(placeholder);
        }
    } catch (error) {
        await closeBranch(id);
        await access.control({ command: 'cleanup', branch_id: id });
        yieldCandidates.delete(id);
        if (!controller.signal.aborted) throw error;
    } finally { setups.delete(id); }
}

function cancelPending(id?: string, terminal = false) {
    if (id !== undefined && terminal) cancelled.add(id);
    for (const [branch, setup] of setups) if (id === undefined || id === branch) setup.abort();
    for (const [branch, cont] of continuations) if (id === undefined || id === branch) cont.abort();
    for (const branch of branches.values()) if (id === undefined || id === branch.id) {
        branch.handle.agent.cancel({ kind: 'user' });
        access.actions.cancel(branch.id);
        if (terminal) access.gate.clear(branch.id);
    }
    ui.cancel(id);
}

async function closeBranch(id: string) {
    const branch = branches.get(id);
    if (!branch) return;
    cancelled.add(id);
    continuations.get(id)?.abort();
    continuations.delete(id);
    ui.cancel(id);
    try {
        await branch.handle.dispose();
        if (branch === authority) await updateReference(branch);
    } finally {
        branch.unregister();
        bySession.delete(branch.sessionId);
        branches.delete(id);
        partialDeliveries.delete(id);
        boundaries.clearBranch(id);
        executionEvidence.clearBranch(id);
    }
}

const llm = ctx.get('llm')!;

async function resolveModelRoute(provider: string, model: string, signal?: AbortSignal) {
    // dsh's native DeepSeek integration exposes separate account and API-key routes.
    const routes = provider === 'deepseek' ? [provider, 'deepseek-account', 'deepseek-official'] : [provider];
    const registered = new Set(llm.listProviders().map(entry => entry.id));
    for (const route of routes) {
        signal?.throwIfAborted();
        if (!registered.has(route)) continue;
        const models = await llm.listModels(route).catch(() => []);
        signal?.throwIfAborted();
        if (models.some(entry => entry.id === model)) return route;
    }
}

const driver: ProductDriver = {
    async replayEffect(branchId, operation, toolName, args, signal) {
        const branch = branches.get(branchId);
        if (!branch) throw Error('Replay branch unavailable');
        signal.throwIfAborted();
        boundaries.bypassCalls.add(operation);
        try {
            const tools = ctx.get('tools')!;
            const batch = await tools.execute({
                agent: branch.handle.agent,
                signal,
                calls: [{ id: operation as ToolCallBlock['id'], type: 'tool-call', name: toolName, arguments: JSON.stringify(args ?? {}) }],
            } as Parameters<typeof tools.execute>[0]);
            signal.throwIfAborted();
            if (batch.results[0]?.result?.isError) throw Error('Host tool reported a replay error');
        } finally {
            boundaries.bypassCalls.delete(operation);
        }
    },
    async models(required) {
        const checks = await Promise.all(required.map(async id => {
            const {provider, model} = modelSelection(id);
            return await resolveModelRoute(provider, model) ? id : undefined;
        }));
        return checks.filter(id => id !== undefined);
    },
    async completeModel(request, signal) {
        const provider = await resolveModelRoute(request.provider, request.model, signal);
        signal.throwIfAborted();
        if (!provider) throw Error('Policy model unavailable');
        let text = '';
        let finished = false;
        let usage: Record<string, unknown> | undefined;
        for await (const chunk of llm.stream({provider, model: request.model, maxTokens: request.max_tokens, signal,
            messages: [{role: 'user', content: [{type: 'text', text: request.prompt}]}]})) {
            if (chunk.type === 'text-delta') text += chunk.text;
            if (chunk.type === 'usage') {
                const {inputTokens, outputTokens, cacheReadTokens, cacheWriteTokens, totalTokens} = chunk.usage;
                usage = {input: inputTokens, output: outputTokens, cacheRead: cacheReadTokens, cacheWrite: cacheWriteTokens, totalTokens};
                recordPolicyModelUsage(usage);
            }
            if (chunk.type === 'finish') finished = chunk.reason.kind === 'stop' || chunk.reason.kind === 'max-tokens';
        }
        return { text: finished ? text : null, usage };
    },
    capabilities: { preExecutionInterception: true, localDecisionEvaluation: true, modelInferencePreExecutionInterception: true,
        subagentPreExecutionInterception: false, checkpointContinuation: true, independentCandidateSession: true,
        cancelCompletion: true, toolResultInjection: true },
    sessionReference: () => reference,
    async handle(command) {
        const id = command.branch_id;
        const branch = branches.get(id);
        if (command.command !== 'start_candidate' && command.command !== 'promote') await access.control(command);
        switch (command.command) {
            case 'start_branch': {
                if (authority || command.role !== 'authority') throw Error('Expected initial authority');
                let selection = requestedModel;
                if (selection) {
                    const provider = await resolveModelRoute(selection.provider, selection.model);
                    if (!provider) throw Error(`dsh model unavailable: ${selection.provider}/${selection.model}`);
                    selection = { ...selection, provider };
                }
                authority = await createBranch(command, {
                    agentOptions: selection ?? ctx.get('agentDefaultModel')!.currentSelection(),
                    resumeId: nativeReference?.id,
                });
                await updateReference(authority);
                commandCatalog = ctx.get('commands')?.list(authority.handle.agent) ?? [];
                await emit(id, 'branch_created');
                if (nativeReference?.id) {
                    const restored = authority.handle.agent.session.snapshotEvents().flatMap(event => {
                        if (event.type === 'user/message' && event.data.source.kind === 'user') return [event.data];
                        if (event.type === 'assistant/message' || event.type === 'tool/result') return [event.data.message];
                        return [];
                    });
                    if (restored.length) await emit(id, 'session_history', { entries: restored });
                }
                await emit(id, 'branch_started');
                await emit(id, 'branch_ready');
                await emit(id, 'commands_listed', { request_id: 'startup', commands: commandCatalog });
                if (command.prompt && !host.closing) prompt(id, command.prompt);
                return;
            }
            case 'start_candidate': return startCandidate(command);
            case 'prompt': if (!host.closing) prompt(id, command.prompt); return;
            case 'pause': case 'resume': case 'local_policy': return;
            case 'resolve_pending': {
                const outcome = command.outcome as { phase: string; notification?: unknown; yield_candidate?: string; speculation_skipped?: boolean } | undefined;
                if (outcome?.phase === 'execute' && command.operation_id) {
                    const cp = branch?.checkpoints.get(command.operation_id);
                    if (cp && outcome.speculation_skipped) cp.speculationSkipped = true;
                    access.actions.release(id, command.operation_id);
                }
                if (branch && (outcome?.phase === 'continue' || outcome?.phase === 'notify')) {
                    if (outcome.yield_candidate) yieldCandidates.set(outcome.yield_candidate, id);
                    if (outcome.notification !== undefined) appendNotification(branch, outcome.notification);
                    if (outcome.phase === 'continue') access.gate.release(id, 'result_arbitration', command.operation_id);
                }
                return;
            }
            case 'prepare_acceptance': {
                const parent = command.authority_branch_id as string;
                const parentBranch = branches.get(parent);
                if (!branch || id === parent || !parentBranch || cancelled.has(id) || cancelled.has(parent)) throw Error('Acceptance sessions unavailable');
                if (command.reuse_tool_result) {
                    for (const mapping of command.reuse_tool_result as ToolReuseMapping[]) {
                        reusedToolResult(branch, parentBranch, mapping);
                    }
                }
                if (command.target_suspended) {
                    if (![parent, id].every(owner => access.gate.has(owner, 'acceptance'))) throw Error('Acceptance pause missing');
                    if (command.part && !command.keep_candidate && host.hasActiveAction(id, 'model_inference')) {
                        branch.handle.agent.cancel({ kind: 'user' });
                    }
                } else {
                    if ([parent, id].some(owner => access.gate.has(owner, 'acceptance'))) throw Error('Acceptance already pending');
                    for (const owner of [parent, id]) access.gate.block(owner, 'acceptance');
                }
                return;
            }
            case 'cancel_acceptance': access.gate.release(id, 'acceptance'); return;
            case 'promote': {
                const parent = branches.get(command.parent_branch_id ?? authority?.id ?? '');
                if (!branch || !parent || branch === parent || cancelled.has(id) || cancelled.has(parent.id)) {
                    throw Error('Promotion sessions unavailable');
                }
                if (command.part) {
                    if (!access.gate.has(parent.id, 'acceptance')) throw Error('Target acceptance pause missing');
                    const mappings = (command.reuse_tool_result as ToolReuseMapping[] | undefined) ?? [];
                    const reused = mappings.map(mapping => [
                        `${parent.id}:${mapping.target_action_id}`,
                        { source: reusedToolResult(branch, parent, mapping), remainder: mapping.arguments ? mapping : undefined },
                    ] as const);
                    for (const [key, entry] of reused) boundaries.reusedToolResults.set(key, entry);
                    appendPartialResults(parent, command, branch);
                    if (command.notification !== undefined) {
                        try { appendNotification(parent, command.notification); }
                        catch (error) { await emit(parent.id, 'adapter_capability_gap', { capability: 'notification', status: 'failed', reason: String(error) }); }
                    }
                    return;
                }
                if (yieldCandidates.has(id)) throw Error('Promotion sessions unavailable');
                if (command.reuse_parent_environment) {
                    if (parent !== authority) throw Error('Parent environment handoff unavailable');
                    ascProxy.transfer(parent.id, id);
                } else if (command.execution_access) {
                    const execution = command.execution_access as ExecutionAccess;
                    if (![parent.id, id].every(owner => access.gate.has(owner, 'acceptance'))
                        || ascProxy.environmentId(parent.id) !== execution.environment_id) throw Error('Full acceptance target mismatch');
                    ascProxy.unbind(parent.id);
                    ascProxy.bind(id, execution);
                }
                const replacesAuthority = parent === authority;
                if (replacesAuthority) {
                    authority = branch;
                    const selection = parent.handle.agent.model.current();
                    if (selection) branch.handle.agent.model.select(selection);
                }
                await access.control({ ...command, parent_branch_id: parent.id });
                host.promote(id, parent.id, replacesAuthority);
                if (command.notification !== undefined) {
                    try { appendNotification(branch, command.notification); }
                    catch (error) { await emit(id, 'adapter_capability_gap', { capability: 'notification', status: 'failed', reason: String(error) }); }
                }
                if (replacesAuthority) await updateReference(branch);
                return;
            }
            case 'abort':
                cancelPending(id);
                access.gate.clear(id, 'result_arbitration');
                await Promise.all([ascProxy.cancel(id), branch?.handle.agent.whenIdle()]);
                await host.finishActions(id, 'cancelled');
                return;
            case 'discard': case 'cleanup':
                cancelPending(id, true);
                yieldCandidates.delete(id);
                await host.waitForSetup(id);
                if (command.command === 'cleanup') await closeBranch(id);
                else await branch?.handle.agent.whenIdle();
                await host.finishActions(id, 'cancelled');
                if (command.command === 'cleanup') {
                    await emit(id, 'agent_session_released');
                    await emit(id, 'branch_released');
                }
                return;
            case 'ui_prompt_answer':
                if (command.cancelled || authority?.id === id) ui.answer(id, command.prompt_id, command.answer, command.cancelled);
                return;
            case 'get_commands':
                if (authority && commandCatalog) await emit(authority.id, 'commands_listed', { request_id: command.request_id,
                    commands: commandCatalog });
                return;
            default: throw Error(`Unsupported dsh command: ${command.command}`);
        }
    },
    cancelPending,
    abortSessions: () => Promise.allSettled([...branches.values()].map(branch => branch.handle.agent.whenIdle())),
    branches: () => branches.keys(),
    closeBranch,
    close() {},
};

let status = 1;
try { status = await host.run(driver); }
finally {
    try { await shutdown.shutdown(status); }
    finally { overlay.dispose(); }
}
