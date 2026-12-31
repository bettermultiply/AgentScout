import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const PI_MAIN = resolve(dirname(fileURLToPath(import.meta.url)), 'main.ts');

function encodeFrame(message: unknown): Buffer {
    const bytes = Buffer.from(JSON.stringify(message));
    const header = Buffer.alloc(4);
    header.writeUInt32BE(bytes.length);
    return Buffer.concat([header, bytes]);
}

async function createFakePiRoot(dir: string) {
    const piRoot = join(dir, 'fake-pi');
    await mkdir(join(piRoot, 'packages/coding-agent/src/utils'), { recursive: true });
    await mkdir(join(piRoot, 'packages/coding-agent/src/core'), { recursive: true });
    await mkdir(join(piRoot, 'packages/agent/src'), { recursive: true });
    await mkdir(join(piRoot, 'node_modules/typebox'), { recursive: true });

    await writeFile(join(piRoot, 'package.json'), JSON.stringify({ name: 'fake-pi', type: 'module' }));
    await writeFile(
        join(piRoot, 'node_modules/typebox/package.json'),
        JSON.stringify({ name: 'typebox', type: 'commonjs', main: 'index.js' }),
    );
    await writeFile(
        join(piRoot, 'node_modules/typebox/index.js'),
        'exports.Type = { Unsafe: x => x, Object: x => x, String: () => ({ type: "string" }), Number: () => ({ type: "number" }), Optional: x => x, Array: x => ({ type: "array", items: x }) };\n',
    );
    await writeFile(
        join(piRoot, 'packages/coding-agent/src/utils/mime.ts'),
        'export function detectSupportedImageMimeType() { return undefined; }\n',
    );
    await writeFile(
        join(piRoot, 'packages/coding-agent/src/core/slash-commands.ts'),
        'export const BUILTIN_SLASH_COMMANDS = [];\n',
    );
    await writeFile(
        join(piRoot, 'packages/coding-agent/src/core/model-resolver.ts'),
        'export const defaultModelPerProvider = {};\n',
    );

    // Minimal mock Pi agent runner exercising real `beforeToolCall`, `tool.execute`, `afterToolCall`,
    // `beforeModelInference` (via `agent.streamFunction`), and `continue()`.
    await writeFile(
        join(piRoot, 'packages/agent/src/index.ts'),
        `
export async function runToolCall(toolCall, opts) {
    const tool = opts.tools.find(t => t.name === toolCall.name);
    if (!tool) throw new Error('Unknown tool ' + toolCall.name);
    const context = { toolCall, args: toolCall.arguments, context: opts.context };
    if (opts.beforeToolCall) await opts.beforeToolCall(context, opts.signal);
    const result = await tool.execute(toolCall.id, toolCall.arguments, opts.signal);
    const isError = Boolean(result && result.isError);
    if (opts.afterToolCall) await opts.afterToolCall({ ...context, result, isError }, opts.signal);
    return { result, isError };
}
`,
    );

    let simWriteExecutions = 0;
    await writeFile(
        join(piRoot, 'packages/coding-agent/src/index.ts'),
        `
import { writeFileSync } from 'node:fs';
import { join } from 'node:path';

export function getAgentDir() { return process.env.ASCOUT_PI_AUTH_DIR || '/tmp'; }

export class SettingsManager {
    static create() { return new SettingsManager(); }
}

let simWriteRuns = 0;

export class DefaultResourceLoader {
    constructor(opts) { this.opts = opts; this.tools = new Map(); }
    async reload() {
        this.tools.set('slow_read', {
            name: 'slow_read',
            label: 'slow_read',
            description: 'slow read tool',
            parameters: { type: 'object', properties: {} },
            execute: async (_id, _args, signal) => {
                // Simulate an in-flight HTTP call that resolves after 250ms unless aborted.
                return await new Promise((resolve, reject) => {
                    const timer = setTimeout(() => resolve({
                        content: [{ type: 'text', text: 'slow-read-done' }],
                        details: { aborted: false },
                        isError: false,
                    }), 250);
                    if (signal) {
                        const onAbort = () => {
                            clearTimeout(timer);
                            reject(signal.reason || new Error('Aborted'));
                        };
                        if (signal.aborted) onAbort();
                        else signal.addEventListener('abort', onAbort, { once: true });
                    }
                });
            },
        });
        this.tools.set('sim_write', {
            name: 'sim_write',
            label: 'sim_write',
            description: 'simulatable mutation tool',
            parameters: { type: 'object', properties: {} },
            execute: async () => {
                simWriteRuns += 1;
                return { content: [{ type: 'text', text: 'real-write-ok-' + simWriteRuns }], details: { runs: simWriteRuns }, isError: false };
            },
        });
        for (const factory of this.opts.extensionFactories || []) {
            factory({ getCommands: () => [] });
        }
    }
    getExtensions() {
        return { extensions: [{ tools: this.tools }] };
    }
}

export class SessionManager {
    static create(cwd) {
        const mgr = new SessionManager(cwd);
        const file = join(cwd, 'session-' + Math.random().toString(36).slice(2) + '.jsonl');
        writeFileSync(file, JSON.stringify({ type: 'session', id: 'sess-1', cwd }) + '\\n');
        mgr.sessionFile = file;
        return mgr;
    }
    static open(file) {
        const mgr = new SessionManager(process.cwd());
        mgr.sessionFile = file;
        return mgr;
    }
    static inMemory(cwd, _dir, initial) {
        const mgr = new SessionManager(cwd);
        if (Array.isArray(initial) && initial.length > 0) {
            mgr._header = structuredClone(initial[0]);
            mgr._entries = initial.slice(1).map(e => structuredClone(e));
            mgr._leaf = mgr._entries.at(-1)?.id ?? null;
        }
        return mgr;
    }
    constructor(cwd) {
        this._cwd = cwd;
        this._header = { type: 'session', id: 'sess-1', cwd };
        this._entries = [];
        this._leaf = null;
        this.sessionFile = join(cwd || '/tmp', 'mem-' + Math.random().toString(36).slice(2) + '.jsonl');
        this.persist = false;
    }
    getHeader() { return this._header; }
    getSessionId() { return this._header.id || 'sess-1'; }
    getSessionFile() { return this.sessionFile; }
    isPersisted() { return Boolean(this.persist); }
    getEntries() { return this._entries; }
    getEntryCount() { return this._entries.length; }
    getLeafId() { return this._leaf; }
    getEntry(id) { return this._entries.find(e => e.id === id); }
    getBranch() {
        const byId = new Map(this._entries.map(e => [e.id, e]));
        const chain = [];
        let cur = this._leaf ? byId.get(this._leaf) : undefined;
        while (cur) {
            chain.push(cur);
            cur = cur.parentId ? byId.get(cur.parentId) : undefined;
        }
        return chain.reverse();
    }
    branch(id) { this._leaf = id; }
    resetLeaf() { this._leaf = null; }
    buildSessionContext() {
        return {
            messages: this.getBranch().filter(e => e.type === 'message').map(e => e.message),
            thinkingLevel: 'low',
        };
    }
    _append(entry) {
        const id = 'e-' + (this._entries.length + 1) + '-' + Math.random().toString(36).slice(2, 6);
        const full = { ...entry, id, parentId: this._leaf };
        this._entries.push(full);
        this._leaf = id;
        return id;
    }
    appendModelChange(provider, modelId) { return this._append({ type: 'model_change', provider, modelId }); }
    appendThinkingLevelChange(thinkingLevel) { return this._append({ type: 'thinking_level_change', thinkingLevel }); }
    appendCustomEntry(customType, data) { return this._append({ type: 'custom', customType, data }); }
    appendMessage(message) { return this._append({ type: 'message', message }); }
    appendCustomMessageEntry(customType, content, display, details) {
        return this._append({ type: 'custom_message', customType, content, display, details });
    }
}

export class ModelRuntime {
    static create() { return new ModelRuntime(); }
    getModel(provider, id) { return { provider, id, api: 'openai-completions' }; }
}

export function resolveCliModel({ cliModel }) {
    const [provider, id] = cliModel.split('/');
    return { model: { provider, id, api: 'openai-completions' } };
}

export function convertToLlm(messages) { return messages; }

export async function createAgentSession(options) {
    const listeners = new Set();
    const extTools = options.resourceLoader.getExtensions().extensions.flatMap(e => [...e.tools.values()]);
    const allTools = [...(options.customTools || []), ...extTools];
    let abortController = null;
    const session = {
        model: options.model || { provider: 'mock', id: 'm1', api: 'openai-completions' },
        thinkingLevel: options.thinkingLevel || 'low',
        modelRuntime: options.modelRuntime,
        sessionManager: options.sessionManager,
        extensionRunner: { hasHandlers: () => false, emit: async () => {} },
        get messages() { return this.agent.state.messages; },
        subscribe(fn) { listeners.add(fn); return () => listeners.delete(fn); },
        async setModel(m) { this.model = m; },
        async setThinkingLevel(l) { this.thinkingLevel = l; },
        async bindExtensions() {},
        async waitForIdle() {},
        dispose() { listeners.clear(); },
        async abort() {
            if (abortController) abortController.abort(new Error('session aborted'));
        },
        async continue() {
            abortController = new AbortController();
            const signal = abortController.signal;
            const stream = await this.agent.streamFunction(this.model, { messages: this.agent.state.messages }, { signal });
            const msg = await stream.result();
            this.sessionManager.appendMessage(msg);
            this.agent.state.messages = this.sessionManager.buildSessionContext().messages;
            for (const fn of listeners) fn({ type: 'message_start', message: msg });
            for (const fn of listeners) fn({ type: 'message_end', message: msg });
            const toolCalls = (msg.content || []).filter(p => p.type === 'toolCall');
            if (toolCalls.length && !signal.aborted) {
                const { runToolCall } = await import('../../agent/src/index.ts');
                for (const toolCall of toolCalls) {
                    const outcome = await runToolCall(toolCall, {
                        tools: this.agent.state.tools,
                        assistantMessage: msg,
                        context: { messages: this.agent.state.messages, tools: this.agent.state.tools },
                        signal,
                        beforeToolCall: this.agent.beforeToolCall,
                        afterToolCall: this.agent.afterToolCall,
                    });
                    const tr = {
                        role: 'toolResult',
                        toolCallId: toolCall.id,
                        toolName: toolCall.name,
                        content: outcome.result.content,
                        isError: outcome.isError,
                        timestamp: Date.now(),
                    };
                    this.sessionManager.appendMessage(tr);
                    this.agent.state.messages = this.sessionManager.buildSessionContext().messages;
                    for (const fn of listeners) fn({ type: 'message_end', message: tr });
                }
            }
        },
        async prompt(text) {
            this.sessionManager.appendMessage({ role: 'user', content: [{ type: 'text', text }] });
            this.agent.state.messages = this.sessionManager.buildSessionContext().messages;
            await this.continue();
        },
        agent: {
            state: { messages: options.sessionManager.buildSessionContext().messages, tools: allTools },
            beforeToolCall: undefined,
            afterToolCall: undefined,
            convertToLlm: async m => m,
            streamFunction: async (model, ctx, streamOpts) => {
                const wantToolCall = (ctx?.messages || []).some(m =>
                    m.role === 'user' && Array.isArray(m.content) && m.content.some(p => p.text === 'nested-tool-reuse')
                );
                const alreadyCalled = (ctx?.messages || []).some(m => m.role === 'toolResult');
                const content = wantToolCall && !alreadyCalled
                    ? [{ type: 'toolCall', id: 'cand-call-1', name: 'sim_write', arguments: {} }]
                    : [{ type: 'text', text: 'resumed-model-reply' }];
                const msg = {
                    role: 'assistant',
                    api: model.api,
                    provider: model.provider,
                    model: model.id,
                    stopReason: streamOpts?.signal?.aborted ? 'aborted' : (wantToolCall && !alreadyCalled ? 'toolUse' : 'stop'),
                    content,
                    usage: { input: 1, output: 1, cacheRead: 0, cacheWrite: 0, totalTokens: 2, cost: { total: 0 } },
                    timestamp: Date.now(),
                };
                return {
                    result: async () => msg,
                    async *[Symbol.asyncIterator]() { yield { type: 'done' }; },
                };
            },
        },
    };
    return { session };
}
`,
    );

    return piRoot;
}

async function startPiHarness(t: test.TestContext) {
    const dir = await mkdtemp(join(tmpdir(), 'ascout-pi-lifecycle-'));
    t.after(() => rm(dir, { recursive: true, force: true }));
    const cwd = join(dir, 'work');
    const authDir = join(dir, 'auth');
    await mkdir(cwd, { recursive: true });
    await mkdir(authDir, { recursive: true });
    const piRoot = await createFakePiRoot(dir);
    const socketPath = join(dir, 'control.sock');
    const runtimeSock = join(dir, 'runtime.sock');

    // Minimal mock Runtime execution socket handling `simulate_tool` and control calls.
    const runtimeServer = createServer(sock => {
        let buf = '';
        sock.on('data', chunk => {
            buf += chunk.toString('utf8');
            let nl;
            while ((nl = buf.indexOf('\n')) >= 0) {
                const line = buf.slice(0, nl).trim();
                buf = buf.slice(nl + 1);
                if (!line) continue;
                const req = JSON.parse(line);
                if (req.command === 'simulate_tool') {
                    sock.write(JSON.stringify({
                        event: 'terminal',
                        simulation: {
                            adapter_id: 'tau2-airline',
                            op_id: 'op-1',
                            result: { content: [{ type: 'text', text: 'sim-ok' }], details: { simulated: true }, isError: false },
                        },
                    }) + '\n');
                } else {
                    sock.write(JSON.stringify({ event: 'terminal', status: 'ok' }) + '\n');
                }
            }
        });
    }).listen(runtimeSock);
    await once(runtimeServer, 'listening');

    const controlServer = createServer({ allowHalfOpen: true }).listen(socketPath);
    await once(controlServer, 'listening');
    t.after(() => {
        controlServer.close();
        runtimeServer.close();
    });
    const connected = once(controlServer, 'connection');

    const child = spawn(process.execPath, ['--experimental-strip-types', PI_MAIN, socketPath, 'pi-agent', '--model', 'mock/m1', '--thinking', 'low'], {
        cwd,
        env: {
            ...process.env,
            ASCOUT_PI_ROOT: piRoot,
            ASCOUT_PI_AUTH_DIR: authDir,
            ASCOUT_TASK_ID: 'task-test',
        },
        stdio: ['ignore', 'pipe', 'pipe'],
    });
    t.after(() => { if (child.exitCode === null) child.kill('SIGKILL'); });
    let stderr = '';
    child.stderr.on('data', d => { stderr += d.toString(); });

    const [socket] = await Promise.race([
        connected,
        once(child, 'exit').then(([code, sig]) => {
            throw new Error(`Pi main.ts exited early (code=${code}, sig=${sig}):\n${stderr}`);
        }),
    ]) as [any];
    const messages: any[] = [];
    const waiters: Array<(msg: any) => void> = [];
    let buffer = Buffer.alloc(0);
    socket.on('data', chunk => {
        buffer = Buffer.concat([buffer, chunk]);
        while (buffer.length >= 4 && buffer.length >= 4 + buffer.readUInt32BE()) {
            const end = 4 + buffer.readUInt32BE();
            const frame = JSON.parse(buffer.subarray(4, end).toString('utf8'));
            buffer = buffer.subarray(end);
            const payload = frame.payload ?? frame;
            messages.push(payload);
            for (const w of [...waiters]) w(payload);
        }
    });

    const send = (payload: Record<string, unknown>) => {
        socket.write(encodeFrame({ kind: 'command', payload }));
    };

    const waitFor = (pred: (m: any) => boolean, desc: string, timeoutMs = 3000) => {
        const existing = messages.find(pred);
        if (existing) return Promise.resolve(existing);
        return new Promise<any>((resolvePromise, rejectPromise) => {
            const timer = setTimeout(() => {
                const idx = waiters.indexOf(onMsg);
                if (idx >= 0) waiters.splice(idx, 1);
                rejectPromise(new Error(`Timed out waiting for ${desc}; stderr=${stderr}\nseen=${JSON.stringify(messages.map(m => ({ m: m.message, b: m.branch_id, op: m.operation, st: m.status, act: m.action_id, cmd: m.command_id, r: m.reason })))}`));
            }, timeoutMs);
            const onMsg = (m: any) => {
                if (pred(m)) {
                    clearTimeout(timer);
                    const idx = waiters.indexOf(onMsg);
                    if (idx >= 0) waiters.splice(idx, 1);
                    resolvePromise(m);
                }
            };
            waiters.push(onMsg);
        });
    };

    const close = async () => {
        socket.destroy();
        if (child.exitCode === null) {
            child.kill('SIGKILL');
            await once(child, 'exit').catch(() => {});
        }
        controlServer.close();
        runtimeServer.close();
    };

    return { cwd, runtimeSock, messages, send, waitFor, close };
}

test('Bug 1: discard + cleanup during in-flight runCheckpointTools aborts cleanly without duplicate action_finished or cleanup hang', { timeout: 10000 }, async t => {
    const h = await startPiHarness(t);
    try {
        await h.waitFor(m => m.message === 'agent_ready', 'agent_ready');
        const execAccess = (id: string) => ({ environment_id: id, transport: 'unix-json-lines', address: h.runtimeSock });
        h.send({ command: 'start_branch', command_id: 'sb-auth', branch_id: 'authority', workspace: h.cwd, execution_access: execAccess('env-auth') });
        await h.waitFor(m => m.message === 'branch_ready' && m.branch_id === 'authority', 'authority ready');

        h.send({
            command: 'local_policy', command_id: 'lp-1', branch_id: 'authority', policy_digest: 'd1',
            effect: { tools: {}, default: 'allow', custom: false },
            rules: [{
                name: 'spec_actions',
                admit: { include: [{ kind: 'model_inference' }, { kind: 'tool' }], exclude: [] },
                extent: { check_before_action: false },
                effect: { tools: {}, default: 'allow', custom: true },
            }],
        });

        // Pause authority on its first model_inference so we have a real checkpoint to fork from.
        h.send({ command: 'prompt', command_id: 'p-1', branch_id: 'authority', prompt: 'check order' });
        const modelReq = await h.waitFor(m => m.message === 'before_action_request' && m.branch_id === 'authority' && m.action_kind === 'model_inference', 'authority model before_action_request');

        // Launch eager predicted_tool_calls candidate executing slow_read (250ms unless aborted).
        h.send({
            command: 'start_candidate', command_id: 'sc-1', branch_id: 'candidate-1',
            parent_branch_id: 'authority', operation_id: modelReq.action_id,
            rule_name: 'spec_actions', workspace: h.cwd,
            checkpoint: modelReq.checkpoint,
            prediction: { kind: 'predicted_tool_calls', tool_calls: [{ name: 'slow_read', arguments: {} }] },
            execution_access: execAccess('env-cand-1'),
        });
        const toolReq = await h.waitFor(m => m.message === 'before_action_request' && m.branch_id === 'candidate-1' && m.action_id === 'pred-candidate-1-0', 'candidate-1 tool before_action_request');
        h.send({ command: 'resolve_pending', command_id: 'rp-1', branch_id: 'candidate-1', operation_id: toolReq.action_id, outcome: { phase: 'execute', speculation_skipped: true } });
        await h.waitFor(m => m.message === 'action_started' && m.branch_id === 'candidate-1' && m.action_id === 'pred-candidate-1-0', 'candidate-1 tool started');

        // Immediately discard + cleanup while slow_read is mid-flight.
        h.send({ command: 'discard', command_id: 'disc-1', branch_id: 'candidate-1' });
        h.send({ command: 'cleanup', command_id: 'cln-1', branch_id: 'candidate-1' });

        await h.waitFor(m => m.command_id === 'cln-1' && m.status === 'applied', 'candidate-1 cleanup applied', 2000);
        // Wait past slow_read's 250ms timer to confirm no late duplicate action_finished or post-cleanup model call arrives.
        await new Promise(r => setTimeout(r, 350));

        const candFinished = h.messages.filter(m => m.message === 'action_finished' && m.branch_id === 'candidate-1' && m.action_id === 'pred-candidate-1-0');
        assert.deepEqual(candFinished.map(m => m.status), ['cancelled'], 'expected exactly one cancelled action_finished');
        const strayModelReqs = h.messages.filter(m => m.message === 'before_action_request' && m.branch_id === 'candidate-1' && m.action_kind === 'model_inference');
        assert.equal(strayModelReqs.length, 0, 'discarded runCheckpointTools must not start continueSession');
    } finally {
        await h.close();
    }
});

test('Bug 2: EEC phase=simulate tool on admitted candidate does not leave orphaned result_arbitration blocking post-Promote inference', { timeout: 10000 }, async t => {
    const h = await startPiHarness(t);
    try {
        await h.waitFor(m => m.message === 'agent_ready', 'agent_ready');
        const execAccess = (id: string) => ({ environment_id: id, transport: 'unix-json-lines', address: h.runtimeSock });
        h.send({ command: 'start_branch', command_id: 'sb-auth', branch_id: 'authority', workspace: h.cwd, execution_access: execAccess('env-auth') });
        await h.waitFor(m => m.message === 'branch_ready' && m.branch_id === 'authority', 'authority ready');

        h.send({
            command: 'local_policy', command_id: 'lp-1', branch_id: 'authority', policy_digest: 'd2',
            effect: { tools: {}, default: 'allow', custom: false },
            rules: [{
                name: 'spec_actions_ascout',
                admit: { include: [{ kind: 'model_inference' }, { kind: 'tool' }], exclude: [] },
                extent: { check_before_action: false },
                effect: { tools: {}, default: 'allow', custom: true },
            }],
        });

        h.send({ command: 'prompt', command_id: 'p-1', branch_id: 'authority', prompt: 'update reservation' });
        const modelReq = await h.waitFor(m => m.message === 'before_action_request' && m.branch_id === 'authority' && m.action_kind === 'model_inference', 'authority model before_action_request');

        h.send({
            command: 'start_candidate', command_id: 'sc-2', branch_id: 'candidate-2',
            parent_branch_id: 'authority', operation_id: modelReq.action_id,
            rule_name: 'spec_actions_ascout', workspace: h.cwd,
            checkpoint: modelReq.checkpoint,
            prediction: { kind: 'predicted_tool_calls', tool_calls: [{ name: 'sim_write', arguments: {} }] },
            execution_access: execAccess('env-cand-2'),
        });
        const toolReq = await h.waitFor(m => m.message === 'before_action_request' && m.branch_id === 'candidate-2' && m.action_id === 'pred-candidate-2-0', 'candidate-2 tool before_action_request');

        // Control plane resolves with EEC `phase: "simulate"` (no child chance admitted).
        h.send({ command: 'resolve_pending', command_id: 'rp-sim', branch_id: 'candidate-2', operation_id: toolReq.action_id, outcome: { phase: 'simulate', speculation_skipped: true } });
        await h.waitFor(m => m.message === 'action_finished' && m.branch_id === 'candidate-2' && m.action_id === 'pred-candidate-2-0' && m.status === 'succeeded', 'candidate-2 simulated tool finished');

        // Control plane runs 2-phase acceptance + Promote + Discard old authority + cancel_acceptance.
        h.send({ command: 'prepare_acceptance', command_id: 'pa-1', branch_id: 'candidate-2', authority_branch_id: 'authority', target_suspended: false });
        await h.waitFor(m => m.command_id === 'pa-1' && m.status === 'applied', 'pa-1 applied');
        h.send({ command: 'prepare_acceptance', command_id: 'pa-2', branch_id: 'candidate-2', authority_branch_id: 'authority', target_suspended: true });
        await h.waitFor(m => m.command_id === 'pa-2' && m.status === 'applied', 'pa-2 applied');
        h.send({ command: 'promote', command_id: 'pr-1', branch_id: 'candidate-2', parent_branch_id: 'authority', replace: true });
        await h.waitFor(m => m.command_id === 'pr-1' && m.status === 'applied', 'pr-1 applied');
        h.send({ command: 'discard', command_id: 'disc-auth', branch_id: 'authority' });
        h.send({ command: 'cancel_acceptance', command_id: 'ca-1', branch_id: 'candidate-2' });
        await h.waitFor(m => m.command_id === 'ca-1' && m.status === 'applied', 'ca-1 applied');

        // Promoted authority MUST immediately proceed to its next model_inference instead of hanging on result_arbitration!
        const resumedModel = await h.waitFor(
            m => m.message === 'before_action_request' && m.branch_id === 'candidate-2' && m.action_kind === 'model_inference',
            'promoted candidate-2 model_inference after cancel_acceptance',
            2000,
        );
        assert.equal(resumedModel.branch_id, 'candidate-2');
    } finally {
        await h.close();
    }
});

test('Nested depth-2 ToolReuse delivers cached tool result into depth-1 candidate parent (branch !== authority)', { timeout: 10000 }, async t => {
    const h = await startPiHarness(t);
    try {
        await h.waitFor(m => m.message === 'agent_ready', 'agent_ready');
        const execAccess = (id: string) => ({ environment_id: id, transport: 'unix-json-lines', address: h.runtimeSock });
        h.send({ command: 'start_branch', command_id: 'sb-auth', branch_id: 'authority', workspace: h.cwd, execution_access: execAccess('env-auth') });
        await h.waitFor(m => m.message === 'branch_ready' && m.branch_id === 'authority', 'authority ready');

        h.send({
            command: 'local_policy', command_id: 'lp-nested', branch_id: 'authority', policy_digest: 'd-nested',
            effect: { tools: {}, default: 'allow', custom: false },
            rules: [
                {
                    name: 'specagent_cow',
                    admit: { include: [{ kind: 'model_inference' }], exclude: [] },
                    extent: { check_before_action: false },
                    effect: { tools: {}, default: 'allow', custom: false },
                },
                {
                    name: 'tomasullm_model_runahead',
                    admit: { include: [{ kind: 'model_inference' }], exclude: [] },
                    extent: { check_before_action: false },
                    effect: { tools: {}, default: 'allow', custom: false },
                },
            ],
        });

        // Trigger Authority model_inference (held) and spawn depth-1 candidate-1.
        h.send({ command: 'prompt', command_id: 'p-nested', branch_id: 'authority', prompt: 'nested-tool-reuse' });
        const authModel = await h.waitFor(
            m => m.message === 'before_action_request' && m.branch_id === 'authority' && m.action_kind === 'model_inference',
            'authority model before_action_request',
        );
        h.send({
            command: 'start_candidate', command_id: 'sc-1', branch_id: 'candidate-1',
            parent_branch_id: 'authority', operation_id: authModel.action_id,
            rule_name: 'specagent_cow', workspace: h.cwd,
            checkpoint: authModel.checkpoint,
            execution_access: execAccess('env-cand-1'),
        });

        // Depth-1 candidate-1 starts its model_inference; spawn depth-2 candidate-2 (predicted_tool_calls) under candidate-1!
        const c1Model = await h.waitFor(
            m => m.message === 'before_action_request' && m.branch_id === 'candidate-1' && m.action_kind === 'model_inference',
            'candidate-1 model before_action_request',
        );
        h.send({
            command: 'start_candidate', command_id: 'sc-2', branch_id: 'candidate-2',
            parent_branch_id: 'candidate-1', operation_id: c1Model.action_id,
            rule_name: 'tomasullm_model_runahead', workspace: h.cwd,
            checkpoint: c1Model.checkpoint,
            prediction: { kind: 'predicted_tool_calls', tool_calls: [{ name: 'sim_write', arguments: {} }] },
            execution_access: execAccess('env-cand-2'),
        });
        await h.waitFor(
            m => m.message === 'action_finished' && m.branch_id === 'candidate-2' && m.action_id === 'pred-candidate-2-0' && m.status === 'succeeded',
            'candidate-2 tool finished',
        );

        // Release candidate-1's model_inference (speculation_skipped=true so arbitration_waiting relies on live child candidate-2!).
        h.send({ command: 'resolve_pending', command_id: 'rp-c1', branch_id: 'candidate-1', operation_id: c1Model.action_id, outcome: { phase: 'execute', speculation_skipped: true } });
        const c1ModelDone = await h.waitFor(
            m => m.message === 'action_finished' && m.branch_id === 'candidate-1' && m.action_id === c1Model.action_id,
            'candidate-1 model_inference finished',
        );
        assert.equal(c1ModelDone.evidence?.arbitration_waiting, true, 'depth-1 candidate with live depth-2 child must wait for tool-reuse arbitration');

        // Perform 2-phase partial acceptance + ToolReuse from candidate-2 into candidate-1, then release candidate-1.
        h.send({ command: 'prepare_acceptance', command_id: 'pa-n1', branch_id: 'candidate-2', authority_branch_id: 'candidate-1', target_suspended: false, part: true });
        await h.waitFor(m => m.command_id === 'pa-n1' && m.status === 'applied', 'pa-n1 applied');
        h.send({ command: 'prepare_acceptance', command_id: 'pa-n2', branch_id: 'candidate-2', authority_branch_id: 'candidate-1', target_suspended: true, part: true });
        await h.waitFor(m => m.command_id === 'pa-n2' && m.status === 'applied', 'pa-n2 applied');
        h.send({
            command: 'promote', command_id: 'pr-n1', branch_id: 'candidate-2', parent_branch_id: 'candidate-1', part: true,
            results: [{ id: 'pred-candidate-2-0', files: [], notification: 'Matching tool result transferred.' }],
            reuse_tool_result: [{
                sources: [{ action_id: 'pred-candidate-2-0' }],
                model_action_id: c1Model.action_id,
                target_action_id: 'cand-call-1',
            }],
        });
        await h.waitFor(m => m.command_id === 'pr-n1' && m.status === 'applied', 'pr-n1 applied');
        h.send({ command: 'cancel_acceptance', command_id: 'ca-n1', branch_id: 'candidate-1' });
        await h.waitFor(m => m.command_id === 'ca-n1' && m.status === 'applied', 'ca-n1 applied');
        h.send({ command: 'resolve_pending', command_id: 'rp-c1-cont', branch_id: 'candidate-1', operation_id: c1Model.action_id, outcome: { phase: 'continue' } });

        // candidate-1's cand-call-1 MUST finish via reused_tool_result without re-running sim_write!
        const c1ToolDone = await h.waitFor(
            m => m.message === 'action_finished' && m.branch_id === 'candidate-1' && m.action_id === 'cand-call-1',
            'candidate-1 reused tool finished',
            3000,
        );
        assert.equal(c1ToolDone.status, 'succeeded');
        assert.equal(c1ToolDone.evidence?.reused_tool_result, true);
        assert.equal(c1ToolDone.result?.content?.[0]?.text, 'real-write-ok-1', 'must reuse candidate-2 cached output without re-executing');
    } finally {
        await h.close();
    }
});
