import { randomUUID } from 'node:crypto';
import type { Context } from '@deepseek-ai/cordis';
import type { Agent } from '@deepseek-ai/dsh-agent';
import type { ContentBlock, ToolCallBlock, TokenUsage } from '@deepseek-ai/dsh-llm';
import type { SessionEvent } from '@deepseek-ai/dsh-session';
import type { ToolExecution, ToolExecutionResult } from '@deepseek-ai/dsh-tools';
import {
    formatToolActionResult,
    mergeReusedContent,
    reusedToolText,
    type createHost,
    type ToolReuseMapping,
} from '../core/index.ts';
import { executionEvidence, withAction, withReusedToolInput } from './execution.ts';

export type Checkpoint = {
    token: { kind: 'checkpoint'; adapter: 'dsh'; opaqueId: string };
    events: readonly SessionEvent[];
    toolCallId?: string;
    admitted?: boolean;
    speculationSkipped?: boolean;
    pipeInput?: string;
};
export type ReusedToolEntry = {
    source: ToolExecutionResult;
    remainder?: ToolReuseMapping;
    pipeInput?: string;
    origin: { command_id?: string; source_branch_id: string; sources: { action_id: string }[] };
};
export type Branch = {
    id: string;
    cwd: string;
    checkpoints: Map<string, Checkpoint>;
    continueStep: boolean;
    continuationAction?: string;
    predictedCalls?: ToolCallBlock[];
    pendingInputs: unknown[];
    parkedModel: boolean;
};

const text = (content: readonly ContentBlock[]) => content.flatMap(block => block.type === 'text' ? [block.text] : []).join('');
export function toolCalls(content: readonly ContentBlock[]) {
    return content.filter((block): block is ToolCallBlock => block.type === 'tool-call');
}

function argumentsOf(call: ToolCallBlock): unknown {
    try { return JSON.parse(call.arguments); } catch { return call.arguments; }
}

function simulationResult(raw: unknown): ToolExecutionResult {
    const obj = raw && typeof raw === 'object' ? raw as { content?: unknown; isError?: boolean } : undefined;
    const content = Array.isArray(obj?.content)
        ? obj.content as ContentBlock[]
        : [{ type: 'text' as const, text: typeof raw === 'string' ? raw : JSON.stringify(raw) }];
    return { content, isError: Boolean(obj?.isError), value: raw };
}

export function installBoundaries(ctx: Context, host: ReturnType<typeof createHost>, taskId: string,
    branchFor: (agent: Agent) => Branch | undefined, bySession: (id: string) => Branch | undefined,
    isAuthority: (branch: Branch) => boolean, collectYield: (branch: Branch) => boolean,
    placeholder: Parameters<Agent['followup']>[0]) {
    const { access, report } = host;
    const modelSignals = new WeakMap<AbortSignal, { agent: Agent; branch: Branch }>();
    const streams = new Map<string, string>();
    const bypassCalls = new Set<string>();
    const simulatedTools = new Map<string, { op_id: string; adapter_id: string; result: unknown }>();
    const pendingForkTriggers = new Map<string, unknown>();
    const reusedToolResults = new Map<string, ReusedToolEntry>();
    const actionKey = (branch: string, id: string) => `${branch}:${id}`;

    const checkpoint = (
        branch: Branch,
        agent: Agent,
        id: string,
        extra?: Pick<Checkpoint, 'toolCallId'>,
    ) => {
        const token = { kind: 'checkpoint', adapter: 'dsh', opaqueId: `${branch.id}:${id}` } as const;
        branch.checkpoints.set(id, { token, events: agent.session.snapshotEvents(), admitted: true, ...extra });
        return token;
    };
    async function runBypassed(exec: ToolExecution, name: string, args: unknown) {
        const id = `${exec.callId}-sub-${randomUUID()}` as ToolCallBlock['id'];
        bypassCalls.add(id);
        try {
            const batch = await ctx.get('tools')!.execute({ ...exec,
                calls: [{ id, type: 'tool-call', name, arguments: JSON.stringify(args) }] });
            return batch.results[0].result;
        } finally { bypassCalls.delete(id); }
    }

    ctx.on('tools/pre-execute', async (exec, next) => {
        const agent = exec.agent;
        const branch = agent && branchFor(agent);
        if (!branch || !agent || bypassCalls.has(exec.callId)) return next();
        const id = exec.callId;
        const key = actionKey(branch.id, id);
        let args = exec.arguments as { command?: unknown; run_in_background?: boolean } | undefined;
        const point = (actionId: string, effective: unknown) => ({
            branch: branch.id, workspace: branch.cwd, actionId, actionKind: 'tool_execution', name: exec.name,
            arguments: effective, signal: exec.signal,
            admit: () => !reusedToolResults.has(key) || reusedToolResults.get(key)?.remainder != null,
            checkpoint: () => checkpoint(branch, agent, actionId),
        });
        try {
            const decision = await access.beforeAction(point(id, args));
            if (decision.kind === 'allow' && decision.fork_trigger) {
                pendingForkTriggers.set(key, decision.fork_trigger);
            }
            if (decision.kind === 'simulated') {
                simulatedTools.set(key, decision.simulation);
            }
            return await next();
        } catch (error) {
            simulatedTools.delete(key);
            pendingForkTriggers.delete(key);
            executionEvidence.delete(branch.id, id);
            throw error;
        } finally { access.actions.remove(branch.id, id); }
    }, { prepend: true });

    ctx.on('tools/execute', async (exec, next) => {
        const branch = exec.agent && branchFor(exec.agent);
        if (!branch || bypassCalls.has(exec.callId)) return next();
        await access.gate.waitUntilClear(branch.id, exec.signal, 'tool');
        const key = actionKey(branch.id, exec.callId);
        const arguments_ = exec.arguments;
        const fields = { task_id: taskId, branch_id: branch.id, action_id: exec.callId, action_kind: 'tool_execution' };
        const started = Date.now();
        const entry = branch.checkpoints.get(exec.callId);
        await report({ ...fields, message: 'action_started', name: exec.name, arguments: arguments_,
            checkpoint: entry?.token, timestamp_ms: started });
        let result: ToolExecutionResult | undefined;
        try {
            const forkTrigger = pendingForkTriggers.get(key);
            pendingForkTriggers.delete(key);
            result = await withAction(branch.id, exec.callId, async () => {
                const simulation = simulatedTools.get(key);
                if (simulation) {
                    simulatedTools.delete(key);
                    exec.signal.throwIfAborted();
                    const { result: raw, adapter_id, op_id } = simulation;
                    executionEvidence.set(branch.id, exec.callId, {
                        result: raw, evidence: { simulated: true, adapter_id, op_id },
                    });
                    return simulationResult(raw);
                }

                const reuse = reusedToolResults.get(key);
                if (reuse) {
                    const { source, remainder, origin } = reuse;
                    const evidence = { reused_tool_result: true, reused_tool_origin: origin };
                    if (!remainder) {
                        executionEvidence.set(branch.id, exec.callId, { evidence });
                        return structuredClone(source);
                    }
                    if (remainder.output_position === 'pipe') {
                        const filter = remainder.arguments as { command: string };
                        if (reuse.pipeInput === undefined) return next();
                        const filtered = await withReusedToolInput(filter.command, Buffer.from(reuse.pipeInput),
                            () => runBypassed(exec, exec.name, { ...arguments_, ...filter }));
                        if (!filtered) return next();
                        executionEvidence.mergeEvidence(branch.id, exec.callId, evidence);
                        return filtered;
                    }
                    const rest = await runBypassed(exec, exec.name, remainder.arguments);
                    if (remainder.output_position === 'after' && rest.isError) return rest;
                    executionEvidence.mergeEvidence(branch.id, exec.callId, evidence);
                    const before = remainder.output_position === 'before';
                    const content = mergeReusedContent(
                        source.content as { type: string; text?: string }[],
                        rest.content as { type: string; text?: string }[],
                        remainder.output_position,
                    ) as ContentBlock[];
                    return {
                        ...rest,
                        content,
                        value: before ? rest.value : source.value,
                        isError: before ? rest.isError : source.isError,
                    };
                }
                return next();
            }, forkTrigger);
            return result;
        } finally {
            if (entry && result && exec.name === 'bash' && !isAuthority(branch)) {
                const output = result.value as { kind?: string; timedOut?: boolean; signal?: string | null;
                    stdout?: { text: string; truncated: boolean }; stderr?: { text: string; truncated: boolean } } | undefined;
                // DSH renders stderr and status separately. Only recover stdout when
                // there was no stderr, so we never invent a merged stream order.
                if (output?.kind === 'foreground' && !output.timedOut && !output.signal
                    && output.stdout?.truncated === false && output.stderr?.truncated === false && output.stderr.text === '') {
                    entry.pipeInput = output.stdout.text;
                } else if (!output && !result.isError) {
                    const rendered = reusedToolText(result.content as { type: string; text?: string }[]);
                    if (rendered && !/\[(?:stderr\]|exit code:|timed out|stopped:|killed by signal:|output truncated)/i.test(rendered)) {
                        entry.pipeInput = rendered === '(no output)' ? '' : rendered;
                    }
                }
            }
            simulatedTools.delete(key);
            reusedToolResults.delete(key);
            const execution = executionEvidence.take(branch.id, exec.callId);
            const status = exec.signal.aborted ? 'cancelled' : result && !result.isError ? 'succeeded' : 'failed';
            if (status !== 'cancelled' && entry?.admitted && !entry.speculationSkipped) {
                access.gate.block(branch.id, 'result_arbitration', exec.callId, 'model');
            }
            await report({ ...fields, message: 'action_finished', timestamp_ms: Date.now(), status,
                result: result ? formatToolActionResult({
                    toolName: exec.name,
                    args: arguments_,
                    content: result.content,
                    isError: result.isError,
                    details: result.value,
                    runtimeResult: execution?.result,
                }) : null,
                evidence: execution?.evidence });
        }
    }, { prepend: true });

    ctx.on('agent/pre-step', async ({ agent, signal }, next) => {
        const branch = branchFor(agent);
        if (branch) await access.gate.waitUntilClear(branch.id, signal, 'model', ['rebalanced', 'extent_reached']);
        const decision = await next();
        if (!branch?.continueStep) return decision;
        branch.continueStep = false;
        if (decision.kind !== 'enter') return decision;
        const admitted = decision.messages.filter(message => message.id !== placeholder.id);
        return { ...decision, messages: admitted.length ? admitted : [placeholder] };
    }, { prepend: true });
    ctx.on('agent/request', ({ agent, signal }, next) => {
        const branch = branchFor(agent);
        if (branch) modelSignals.set(signal, { agent, branch });
        return next();
    });
    ctx.on('llm/stream', async function* (request, next) {
        const pending = request.signal && modelSignals.get(request.signal);
        const branch = request.sessionId && bySession(request.sessionId);
        if (!pending || branch !== pending.branch) { yield* next(); return; }
        const { agent } = pending;
        if (branch.predictedCalls) {
            await access.gate.waitUntilClear(branch.id, request.signal, 'model');
            const calls = branch.predictedCalls;
            branch.predictedCalls = undefined;
            for (const [index, block] of calls.entries()) {
                yield { type: 'block-start', index, blockType: 'tool-call' };
                yield { type: 'block-end', index, block };
            }
            yield { type: 'finish', reason: { kind: 'tool-calls' } };
            return;
        }
        const id = branch.continuationAction ?? randomUUID();
        const model = `${request.provider}/${request.model}`;
        const args = { model, message_count: request.messages.length };
        branch.parkedModel = true;
        let disposition;
        try {
            disposition = await access.beforeAction({ branch: branch.id, workspace: branch.cwd, actionId: id,
                actionKind: 'model_inference', name: 'model', arguments: args, signal: request.signal,
                admit: branch.continuationAction === undefined, collectYield: () => collectYield(branch),
                checkpoint: () => checkpoint(branch, agent, id) });
            await access.gate.waitUntilClear(branch.id, request.signal, 'model');
        } finally {
            branch.parkedModel = false;
            access.actions.remove(branch.id, id);
        }
        if (branch.pendingInputs.length) {
            const extra = branch.pendingInputs.splice(0);
            (request as { messages: unknown[] }).messages = [...request.messages, ...extra];
        }
        branch.continuationAction = undefined;
        const modelCheckpoint = branch.checkpoints.get(id);
        const reusedModelOutput = disposition.kind === 'reuse_model_output' ? disposition.model_output : undefined;
        if (reusedModelOutput && modelCheckpoint) modelCheckpoint.speculationSkipped = true;
        const fields = { task_id: taskId, branch_id: branch.id, action_id: id, action_kind: 'model_inference' };
        const started = Date.now();
        await report({ ...fields, message: 'action_started', timestamp_ms: started, name: 'model', arguments: args });
        const content: ContentBlock[] = [];
        streams.set(branch.id, id);
        let usage: TokenUsage | undefined;
        let finished = false;
        try {
            if (reusedModelOutput?.kind === 'tool_calls') {
                for (const [index, call] of reusedModelOutput.tool_calls.entries()) {
                    const block: ToolCallBlock = { type: 'tool-call', id: `salvage-${id}-${index}` as ToolCallBlock['id'],
                        name: call.name, arguments: JSON.stringify(call.arguments) };
                    content[index] = block;
                    yield { type: 'block-start', index, blockType: 'tool-call' };
                    yield { type: 'block-end', index, block };
                }
                yield { type: 'finish', reason: { kind: 'tool-calls' } };
            } else if (reusedModelOutput?.kind === 'text') {
                const block: ContentBlock = { type: 'text', text: reusedModelOutput.text };
                content[0] = block;
                yield { type: 'block-start', index: 0, blockType: 'text' };
                yield { type: 'text-delta', index: 0, text: reusedModelOutput.text };
                yield { type: 'block-end', index: 0, block };
                yield { type: 'finish', reason: { kind: 'stop' } };
            } else {
                for await (const chunk of next()) {
                    if (chunk.type === 'usage') usage = chunk.usage;
                    if (chunk.type === 'block-end') content[chunk.index] = chunk.block;
                    yield chunk;
                }
            }
            finished = true;
        } finally {
            streams.delete(branch.id);
            const ended = Math.max(started, Date.now());
            const tool_calls = toolCalls(content.filter(Boolean)).map(call => ({ name: call.name, arguments: argumentsOf(call) }));
            const status = request.signal?.aborted ? 'cancelled' : finished ? 'succeeded' : 'failed';
            if (status !== 'cancelled' && modelCheckpoint?.admitted && !modelCheckpoint.speculationSkipped) {
                access.gate.block(branch.id, 'result_arbitration', id);
            }
            const evidence = reusedModelOutput ? { tool_calls, reused_model_output: true } : { tool_calls };
            await report({ ...fields, message: 'action_finished', timestamp_ms: ended, status,
                result: finished ? { content: text(content.filter(Boolean)), tool_calls, model } : null, evidence });
            const totalTokens = usage && (usage.totalTokens ?? usage.inputTokens + usage.outputTokens
                + (usage.cacheReadTokens ?? 0) + (usage.cacheWriteTokens ?? 0));
            if (usage) await report({ ...fields, message: 'usage', started_at_ms: started, finished_at_ms: ended,
                model: request.model, thinking_level: request.reasoningEffort, usage: { input: usage.inputTokens,
                    output: usage.outputTokens, cacheRead: usage.cacheReadTokens, cacheWrite: usage.cacheWriteTokens,
                    totalTokens } });
        }
    }, { prepend: true });
    ctx.on('agent/assistant-stream', ({ agent, frame }) => {
        const branch = branchFor(agent);
        if (branch && frame.type === 'chunk' && frame.chunk.type === 'text-delta') {
            host.track(report({ message: 'output', branch_id: branch.id, action_id: streams.get(branch.id), text: frame.chunk.text }));
        }
    });

    return {
        reusedToolResults,
        bypassCalls,
        clearBranch(branchId: string) {
            const prefix = `${branchId}:`;
            for (const map of [simulatedTools, pendingForkTriggers, reusedToolResults]) {
                for (const key of map.keys()) if (key.startsWith(prefix)) map.delete(key);
            }
        },
    };
}
