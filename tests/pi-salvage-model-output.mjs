import {test} from 'node:test';
import assert from 'node:assert/strict';
import {piAdapter} from './pi-adapter-fixture.mjs';

for (const kind of ['tool_calls', 'text']) test(`Pi fulfills lazy model_inference via reuse_model_output (${kind}) without invoking base stream`, async t => {
    const adapter = await piAdapter(t, () => `
let baseStreamCalls = 0;
let executedTool = null;
const editTool = {
    name: 'edit',
    parameters: {type: 'object', properties: {path: {type: 'string'}}},
    async execute(id, args) {
        executedTool = {id, args};
        return {content: [{type: 'text', text: 'edited:' + args.path}], details: {ok: true}};
    },
};
async function createFixtureSession(options) {
    const listeners = [];
    const emit = event => { for (const fn of listeners) fn(event); };
    const messages = options.sessionManager.buildSessionContext().messages;
    const context = {messages, tools: [editTool]};
    const session = {
        model: {api: 'fixture', provider: 'fixture', id: 'fixture'},
        agent: {
            state: context,
            async streamFunction() {
                baseStreamCalls += 1;
                throw Error('Base remote model stream should not be called');
            },
        },
        get messages() { return context.messages; },
        sessionManager: options.sessionManager,
        subscribe(fn) { listeners.push(fn); },
        dispose() {},
        async abort() {},
        async bindExtensions() {},
        async continue() {},
        async prompt() {
            const stream = await session.agent.streamFunction(session.model, context, {});
            const events = [];
            for await (const event of stream) events.push(event);
            const assistant = await stream.result();
            if (baseStreamCalls !== 0) throw Error('Remote model stream was invoked');
            options.sessionManager.appendMessage(assistant);
            context.messages = options.sessionManager.buildSessionContext().messages;
            emit({type: 'message_start', message: assistant});
            emit({type: 'message_end', message: assistant});
            for (const part of assistant.content) {
                if (part.type !== 'toolCall') continue;
                const point = {toolCall: part, args: part.arguments, assistantMessage: assistant, context};
                await session.agent.beforeToolCall(point);
                const result = await editTool.execute(part.id, part.arguments);
                await session.agent.afterToolCall({...point, result, isError: false});
                const toolMsg = {role: 'toolResult', toolCallId: part.id, toolName: part.name,
                    content: result.content, details: result.details, isError: false, timestamp: Date.now()};
                options.sessionManager.appendMessage(toolMsg);
                context.messages = options.sessionManager.buildSessionContext().messages;
                emit({type: 'message_end', message: toolMsg});
            }
        },
    };
    return {session};
}
`, {execution: () => {}});
    const {root, executionPath, send, wait, end, exited} = adapter;
    await wait(m => m.message === 'agent_ready');
    send({
        command: 'local_policy', branch_id: 'authority', policy_digest: 'fixture',
        rules: [{name: 'model', admit: {include: [{kind: 'model_inference'}], exclude: []},
            extent: {stop_at: null, check_before_action: false}, effect: {tools: {}, default: 'allow', custom: false}}],
        effect: {tools: {}, default: 'allow', custom: false},
    });
    send({
        command: 'start_branch', branch_id: 'authority', workspace: root, prompt: '', environment_id: 'env',
        execution_access: {transport: 'unix-json-lines', address: executionPath, environment_id: 'env'},
    });
    await wait(m => m.message === 'branch_started');
    send({command: 'prompt', branch_id: 'authority', prompt: 'repair step'});

    const modelReq = await wait(m => m.message === 'before_action_request' && m.action_kind === 'model_inference');
    const modelOutput = kind === 'tool_calls'
        ? {kind: 'tool_calls', tool_calls: [{name: 'edit', arguments: {path: 'a.rs'}}]}
        : {kind: 'text', text: 'Repaired final reply'};
    send({
        command: 'resolve_pending', branch_id: 'authority', operation_id: modelReq.action_id,
        command_id: 'resolve-model', generation: 1,
        outcome: {phase: 'reuse_model_output', model_output: modelOutput},
    });

    const modelDone = await wait(m => m.message === 'action_finished' && m.action_id === modelReq.action_id);
    assert.equal(modelDone.status, 'succeeded');
    assert.equal(modelDone.evidence.reused_model_output, true);
    if (kind === 'tool_calls') {
        assert.equal(modelDone.evidence.tool_calls.length, 1);
        assert.equal(modelDone.evidence.tool_calls[0].name, 'edit');
        const toolDone = await wait(m => m.message === 'action_finished' && m.action_kind === 'tool_execution');
        assert.equal(toolDone.status, 'succeeded');
        assert.equal(toolDone.result.tool_name, 'edit');
        assert.deepEqual(toolDone.result.arguments, {path: 'a.rs'});
    } else {
        assert.equal(modelDone.result.content[0].text, 'Repaired final reply');
    }
    const usage = await wait(m => m.message === 'usage' && m.action_id === modelReq.action_id);
    assert.equal(usage.usage.totalTokens, 0);
    await wait(m => m.message === 'turn_completed' && m.branch_id === 'authority');
    end();
    assert.equal((await exited).code, 0);
});
