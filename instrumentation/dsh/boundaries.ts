import { randomUUID } from 'node:crypto';
import type { Context } from '@deepseek-ai/cordis';
import type { Agent } from '@deepseek-ai/dsh-agent';
import type { ContentBlock, ToolCallBlock, TokenUsage } from '@deepseek-ai/dsh-llm';
import type { SessionEvent } from '@deepseek-ai/dsh-session';
import type { ToolExecution, ToolExecutionResult } from '@deepseek-ai/dsh-tools';
import type { createHost } from '../core/index.ts';
import { withAction } from './execution.ts';

export type Checkpoint = {
    token: { kind: 'checkpoint'; adapter: 'dsh'; opaqueId: string };
    events: readonly SessionEvent[];
    prefix?: ToolExecutionResult;
};
export type Branch = {
    id: string;
    cwd: string;
    checkpoints: Map<string, Checkpoint>;
    continueStep: boolean;
    continuationAction?: string;
    predictedCalls?: ToolCallBlock[];
};

const text = (content: readonly ContentBlock[]) => content.flatMap(block => block.type === 'text' ? [block.text] : []).join('');
export function toolCalls(content: readonly ContentBlock[]) {
    return content.filter((block): block is ToolCallBlock => block.type === 'tool-call');
}

function argumentsOf(call: ToolCallBlock): unknown {
    try { return JSON.parse(call.arguments); } catch { return call.arguments; }
}

export function installBoundaries(ctx: Context, host: ReturnType<typeof createHost>, taskId: string,
    branchFor: (agent: Agent) => Branch | undefined, bySession: (id: string) => Branch | undefined,
    isAuthority: (branch: Branch) => boolean, collectYield: (branch: Branch) => boolean,
    placeholder: Parameters<Agent['followup']>[0]) {
    const { access, report } = host;
    const modelSignals = new WeakMap<AbortSignal, { agent: Agent; branch: Branch }>();
    const streams = new Map<string, string>();
    const splitCalls = new Set<string>();
    const splits = new WeakMap<ToolExecution['token'], { result: ToolExecutionResult; verification?: string }>();
    const checkpoint = (branch: Branch, agent: Agent, id: string, prefix?: ToolExecutionResult) => {
        const token = { kind: 'checkpoint', adapter: 'dsh', opaqueId: `${branch.id}:${id}` } as const;
        branch.checkpoints.set(id, { token, events: agent.session.snapshotEvents(), prefix });
        return token;
    };
    async function runSplit(exec: ToolExecution, command: string) {
        const id = `${exec.callId}-split-${randomUUID()}` as ToolCallBlock['id'];
        splitCalls.add(id);
        try {
            const batch = await ctx.get('tools')!.execute({ ...exec,
                calls: [{ id, type: 'tool-call', name: 'bash',
                    arguments: JSON.stringify({ ...(exec.arguments as object), command }) }] });
            return batch.results[0].result;
        } finally { splitCalls.delete(id); }
    }

    ctx.on('tools/pre-execute', async (exec, next) => {
        const agent = exec.agent;
        const branch = agent && branchFor(agent);
        if (!branch || !agent || splitCalls.has(exec.callId)) return next();
        const id = exec.callId;
        const args = exec.arguments as { command?: unknown; run_in_background?: boolean } | undefined;
        const assistant = exec.name === 'bash' ? agent.session.snapshotEvents().findLast(event => event.type === 'assistant/message') : undefined;
        const allowSplitPrefix = isAuthority(branch) && exec.name === 'bash' && !args?.run_in_background && !exec.parent
            && assistant?.type === 'assistant/message' && toolCalls(assistant.data.message.content).length === 1
            && typeof args?.command === 'string' && /[;\n]|&&/.test(args.command);
        const point = (effective: unknown, split = false, prefix?: ToolExecutionResult) => ({
            branch: branch.id, workspace: branch.cwd, actionId: id, actionKind: 'tool_execution', name: exec.name,
            arguments: effective, signal: exec.signal,
            isolated: !isAuthority(branch) && host.ascProxy.environmentId(branch.id) !== undefined,
            admit: true, allowSplitPrefix: split, checkpoint: () => checkpoint(branch, agent, id, prefix),
        });
        try {
            const decision = await access.beforeAction(point(args, allowSplitPrefix));
            if (decision.kind === 'split_execute') {
                access.actions.remove(branch.id, id);
                await access.gate.waitUntilClear(branch.id, exec.signal, 'tool');
                if (!allowSplitPrefix || !isAuthority(branch)) throw Error('Bash prefix is unavailable');
                const command = (args as { command: string }).command;
                if (![';', '\n', '&&'].includes(decision.separator)
                    || !decision.prefix.trim() || !decision.verification.trim()
                    || `${decision.prefix}${decision.separator}${decision.verification}` !== command) {
                    throw Error('Invalid bash prefix split');
                }
                const result = await withAction(branch.id, id, () => runSplit(exec, decision.prefix));
                const value = result.value as { exitCode?: number; timedOut?: boolean; aborted?: boolean } | undefined;
                const terminal = result.isError || value?.timedOut || value?.aborted
                    || decision.separator === '&&' && value?.exitCode !== 0;
                splits.set(exec.token, { result, verification: terminal ? undefined : decision.verification });
                if (!terminal) await access.beforeAction(point({ ...args, command: decision.verification }, false, result));
            }
            return await next();
        } finally { access.actions.remove(branch.id, id); }
    }, { prepend: true });

    ctx.on('tools/execute', async (exec, next) => {
        const branch = exec.agent && branchFor(exec.agent);
        if (!branch || splitCalls.has(exec.callId)) return next();
        await access.gate.waitUntilClear(branch.id, exec.signal, 'tool');
        const split = splits.get(exec.token);
        const arguments_ = split?.verification ? { ...(exec.arguments as object), command: split.verification } : exec.arguments;
        const fields = { task_id: taskId, branch_id: branch.id, action_id: exec.callId, action_kind: 'tool_execution' };
        const started = Date.now();
        await report({ ...fields, message: 'action_started', name: exec.name, arguments: arguments_,
            checkpoint: branch.checkpoints.get(exec.callId)?.token, timestamp_ms: started });
        let result: ToolExecutionResult | undefined;
        try {
            result = await withAction(branch.id, exec.callId, async () => {
                if (!split) return next();
                if (!split.verification) return split.result;
                const rest = await runSplit(exec, split.verification);
                return { ...rest, content: [...split.result.content, ...rest.content] };
            });
            return result;
        } finally {
            await report({ ...fields, message: 'action_finished', timestamp_ms: Date.now(),
                status: exec.signal.aborted ? 'cancelled' : result && !result.isError ? 'succeeded' : 'failed',
                result: result ? { role: 'toolResult', toolCallId: exec.callId, toolName: exec.name,
                    content: result.content, isError: result.isError, details: result.value } : null });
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
        try {
            await access.beforeAction({ branch: branch.id, workspace: branch.cwd, actionId: id,
                actionKind: 'model_inference', name: 'model', arguments: args, signal: request.signal,
                admit: branch.continuationAction === undefined, collectYield: () => collectYield(branch),
                checkpoint: () => checkpoint(branch, agent, id) });
            await access.gate.waitUntilClear(branch.id, request.signal, 'model');
        } finally { access.actions.remove(branch.id, id); }
        branch.continuationAction = undefined;
        const fields = { task_id: taskId, branch_id: branch.id, action_id: id, action_kind: 'model_inference' };
        const started = Date.now();
        await report({ ...fields, message: 'action_started', timestamp_ms: started, name: 'model', arguments: args });
        const content: ContentBlock[] = [];
        streams.set(branch.id, id);
        let usage: TokenUsage | undefined;
        let finished = false;
        try {
            for await (const chunk of next()) {
                if (chunk.type === 'usage') usage = chunk.usage;
                if (chunk.type === 'block-end') content[chunk.index] = chunk.block;
                yield chunk;
            }
            finished = true;
        } finally {
            streams.delete(branch.id);
            const ended = Math.max(started, Date.now());
            const tool_calls = toolCalls(content.filter(Boolean)).map(call => ({ name: call.name, arguments: argumentsOf(call) }));
            const status = request.signal?.aborted ? 'cancelled' : finished ? 'succeeded' : 'failed';
            await report({ ...fields, message: 'action_finished', timestamp_ms: ended, status,
                result: finished ? { content: text(content.filter(Boolean)), tool_calls, model } : null, evidence: { tool_calls } });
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
}
