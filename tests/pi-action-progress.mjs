import {test} from 'node:test';
import assert from 'node:assert/strict';
import {piAdapter} from './pi-adapter-fixture.mjs';

test('Pi reports structured model progress immediately on phase and tool name changes', async t => {
    const thinking = 'a'.repeat(128);
    const namedPartial = {content: [null, null, {type: 'toolCall', name: 'read'}]};
    const events = [
        {type: 'thinking_start', contentIndex: 0},
        {type: 'thinking_delta', contentIndex: 0, delta: thinking},
        {type: 'text_start', contentIndex: 1},
        {type: 'text_delta', contentIndex: 1, delta: 'Inspecting'},
        {type: 'toolcall_start', contentIndex: 2, partial: namedPartial},
        {type: 'toolcall_delta', contentIndex: 2, partial: namedPartial, delta: '{"path":'},
        {type: 'toolcall_delta', contentIndex: 2, partial: namedPartial, delta: '"a"}'},
        {type: 'toolcall_start', contentIndex: 3},
        {type: 'toolcall_delta', contentIndex: 3, partial: {content: [...namedPartial.content,
            {type: 'toolCall', name: 'grep'}]}, delta: '{}'},
        {type: 'toolcall_end', contentIndex: 3, toolCall: {name: 'grep'}},
        {type: 'toolcall_start', contentIndex: 4},
        {type: 'toolcall_delta', contentIndex: 4, delta: '{"path":"b"}'},
        {type: 'toolcall_end', contentIndex: 4, toolCall: {name: 'read'}},
    ];
    const adapter = await piAdapter(t, () => `
async function createFixtureSession(options) {
    const listeners = [];
    const messages = options.sessionManager.buildSessionContext().messages;
    const model = {api: 'fixture', provider: 'fixture', id: 'fixture'};
    const session = {
        model, messages, agent: {state: {messages, tools: []}},
        sessionManager: options.sessionManager,
        subscribe(fn) { listeners.push(fn); },
        dispose() {}, async abort() {}, async bindExtensions() {},
        async prompt() {
            const response = {role: 'assistant', ...model, model: model.id,
                content: [{type: 'text', text: 'Inspecting'}], stopReason: 'stop', timestamp: Date.now()};
            const stream = await session.agent.streamFunction(model, {messages, response,
                events: ${JSON.stringify(events)}}, {});
            const now = Date.now;
            const timestamp = now();
            // No elapsed time can trigger a report while these events are being consumed.
            Date.now = () => timestamp;
            try { for await (const event of stream) {} } finally { Date.now = now; }
            await stream.result();
            options.sessionManager.appendMessage(response);
            for (const type of ['message_start', 'message_end']) {
                for (const fn of listeners) fn({type, message: response});
            }
        },
    };
    return {session};
}
`, {execution: () => {}});
    const {root, executionPath, send, wait, messages, end, exited} = adapter;
    await wait(m => m.message === 'agent_ready');
    send({command: 'start_branch', branch_id: 'authority', workspace: root, prompt: '', environment_id: 'env',
        execution_access: {transport: 'unix-json-lines', address: executionPath, environment_id: 'env'}});
    await wait(m => m.message === 'branch_started');
    send({command: 'prompt', branch_id: 'authority', prompt: 'inspect'});
    const started = await wait(m => m.message === 'action_started' && m.action_kind === 'model_inference');
    await wait(m => m.message === 'action_finished' && m.action_id === started.action_id);

    const progress = messages.filter(m => m.message === 'action_progress');
    assert.ok(progress.every(m => m.action_id === started.action_id && m.timestamp_ms === progress[0].timestamp_ms));
    assert.deepEqual(progress.map(({phase, tool_names, thinking, text, toolcall, output_chars, approx_tokens}) =>
        [phase, tool_names, thinking, text, toolcall, output_chars, approx_tokens]), [
        ['thinking', [], undefined, undefined, undefined, 0, 0],
        ['thinking', [], thinking, undefined, undefined, 128, 32],
        ['text', [], thinking, undefined, undefined, 128, 32],
        ['toolcall', ['read'], thinking, 'Inspecting', undefined, 138, 35],
        ['toolcall', ['read', 'grep'], thinking, 'Inspecting', '{"path":"a"}\n{}', 152, 38],
        ['toolcall', ['read', 'grep', 'read'], thinking, 'Inspecting', '{"path":"a"}\n{}\n{"path":"b"}', 164, 41],
    ]);
    end();
    assert.equal((await exited).code, 0);
});
