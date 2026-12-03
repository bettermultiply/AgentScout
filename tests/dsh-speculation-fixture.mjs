import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { createServer as httpServer } from 'node:http';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { zstdDecompressSync } from 'node:zlib';
import { waitFor } from './control-plane-fixture.mjs';
import { executionMessages, writeExecution } from '../instrumentation/core/execution-wire.ts';

const root = mkdtempSync(join(tmpdir(), 'as45-'));
const requests = [];
const fake = httpServer(async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const body = JSON.parse(Buffer.concat(chunks));
    requests.push(body);
    const history = JSON.stringify(body.messages);
    const call = body.tools?.length && history.includes('start-fixture') && !history.includes('prediction-fixture')
        && !history.includes('model-candidate-fixture');
    const block = call ? { type: 'tool_use', name: 'bash', id: 'bash-fixture', input: {} } : { type: 'text', text: '' };
    const delta = call ? { type: 'input_json_delta', partial_json: JSON.stringify({ command: 'printf prefix && printf verify', description: 'Fixture' }) }
        : { type: 'text_delta', text: history.includes('followup-fixture') ? 'followup-answer' : 'candidate-answer' };
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    for (const event of [
        { type: 'message_start', message: { id: `fixture-${requests.length}`, type: 'message', role: 'assistant', model: body.model, content: [], usage: { input_tokens: 3, output_tokens: 0 } } },
        { type: 'content_block_start', index: 0, content_block: block },
        { type: 'content_block_delta', index: 0, delta },
        { type: 'content_block_stop', index: 0 },
        { type: 'message_delta', delta: { stop_reason: call ? 'tool_use' : 'end_turn', stop_sequence: null }, usage: { output_tokens: 2 } },
        { type: 'message_stop' },
    ]) res.write(`event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`);
    res.end();
});
const executed = [];
const runtime = createServer(socket => {
    void (async () => {
        for await (const { metadata: request } of executionMessages(socket)) {
            if (request.command === 'confirm') await writeExecution(socket, { event: 'confirmed' });
            else {
                await writeExecution(socket, { event: 'accepted' });
                const path = request.arguments?.path ?? root;
                if (request.operation === 'exec') {
                    const command = request.arguments.command;
                    executed.push(command);
                    const output = command.includes('realpath') ? '/usr/bin/bash\n' : 'prefix-fixture';
                    await writeExecution(socket, { event: 'output', value: { stream: 'stdout' } }, [Buffer.from(output)]);
                    await writeExecution(socket, { event: 'terminal', status: 'succeeded', exit_code: 0 });
                    break;
                }
                const value = request.operation === 'resolve_path' ? { path: path === '.' ? root : path }
                    : request.operation === 'stat_path' && (path === '.' || path === root) ? { type: 'directory' }
                    : request.operation === 'list_directory' ? { entries: [] } : null;
                await writeExecution(socket, { event: 'terminal', status: 'succeeded', value });
            }
            break;
        }
    })().finally(() => socket.end());
});
const address = join(root, 'runtime.sock');
await new Promise(resolve => runtime.listen(address, resolve));
const execution = environment_id => ({ address, environment_id, transport: 'unix-json-lines' });
const control = createServer({ allowHalfOpen: true });
await new Promise(resolve => fake.listen(0, '127.0.0.1', resolve));
await new Promise(resolve => control.listen(join(root, 'control.sock'), resolve));
const peer = once(control, 'connection');
const child = spawn(process.execPath, ['instrumentation/dsh/main.ts', join(root, 'control.sock')], {
    env: { ...process.env, DSH_HOME: join(root, 'dsh'), DEEPSEEK_API_KEY: 'fixture-key',
        DEEPSEEK_BASE_URL: `http://127.0.0.1:${fake.address().port}/anthropic`, DSH_TELEMETRY_DISABLED: '1' },
    stdio: ['ignore', 'ignore', 'inherit'],
});
const exit = once(child, 'exit');
const events = [];
let socket;
try {
    [socket] = await Promise.race([peer, exit.then(code => { throw Error(`dsh exited: ${code}`); })]);
    const send = (branch_id, command, fields = {}) => {
        const body = Buffer.from(JSON.stringify({ kind: 'command', payload: { ...fields, branch_id, command } }));
        const header = Buffer.alloc(4);
        header.writeUInt32BE(body.length);
        socket.write(Buffer.concat([header, body]));
    };
    let buffer = Buffer.alloc(0);
    socket.on('data', chunk => {
        buffer = Buffer.concat([buffer, chunk]);
        while (buffer.length >= 4 && buffer.length >= buffer.readUInt32BE() + 4) {
            const end = buffer.readUInt32BE() + 4;
            events.push(JSON.parse(buffer.subarray(4, end)).payload);
            buffer = buffer.subarray(end);
        }
    });
    const event = (message, branch, filter = () => true) => waitFor(() => {
        const failure = events.find(e => e.message === 'branch_failed' || e.message === 'turn_failed' || e.status === 'failed');
        if (failure) throw Error(JSON.stringify(failure));
        return events.find(e => e.message === message && (!branch || e.branch_id === branch) && filter(e));
    }, `${message} ${branch ?? ''}`, 10000);
    await event('agent_ready');
    send('a', 'start_branch', { role: 'authority', workspace: root, execution_access: execution('a') });
    await event('branch_ready', 'a');
    send('a', 'local_policy', { policy_digest: 'fixture', rules: [
        { name: 'bash', admit: { include: [{ names: ['bash'] }], exclude: [] }, extent: {}, effect: {} },
        { name: 'model', admit: { include: [{ kind: 'model_inference' }], exclude: [] }, extent: {}, effect: {} },
    ] });
    send('a', 'prompt', { prompt: 'start-fixture' });
    const model = await event('before_action_request', 'a', e => e.action_kind === 'model_inference');
    send('m', 'start_candidate', { parent_branch_id: 'a', operation_id: model.action_id, workspace: root,
        rule_name: 'model', checkpoint: model.checkpoint, allow_promote: false, environment_id: 'm', execution_access: execution('m'),
        model_options: { candidate_guidance: 'model-candidate-fixture' } });
    const replayed = await event('action_started', 'm');
    assert.equal(replayed.action_id, model.action_id);
    await event('turn_completed', 'm');
    send('m', 'cleanup');
    await event('branch_released', 'm');
    send('a', 'resolve_pending', { operation_id: model.action_id, outcome: { phase: 'execute' } });
    const first = await event('before_action_request', 'a', e => e.action_kind === 'tool_execution');
    const initial = await event('action_started', 'a');
    assert.equal(first.action_kind, 'tool_execution');
    assert.equal(first.allow_split_prefix, true);
    send('a', 'resolve_pending', { operation_id: first.action_id,
        outcome: { phase: 'split_execute', prefix: 'printf prefix ', separator: '&&', verification: ' printf verify' } });
    const held = await event('before_action_request', 'a', e => e.arguments.command === ' printf verify');
    assert.ok(executed.some(command => command.includes('printf prefix')));
    assert.ok(executed.every(command => !command.includes('printf verify')));
    send('a', 'local_policy', { policy_digest: 'fixture', rules: [] });
    send('b', 'start_candidate', { parent_branch_id: 'a', operation_id: held.action_id, workspace: root,
        rule_name: 'bash', checkpoint: held.checkpoint, tool_name: 'bash', prediction: 'prediction-fixture',
        environment_id: 'b', execution_access: execution('b'),
        model_options: { model: `${initial.arguments.model.split('/')[0]}/deepseek-v4-pro` } });
    await event('output', 'b', e => e.text.includes('candidate-answer'));
    await event('turn_completed', 'b');
    const usage = await event('usage', 'b');
    assert.equal(usage.model, 'deepseek-v4-pro');
    assert.ok(usage.finished_at_ms >= usage.started_at_ms);
    const inferred = requests.find(r => JSON.stringify(r.messages).includes('prediction-fixture'));
    assert.ok(inferred);
    assert.ok(inferred.messages.every(m => m.role !== 'user' || m.content.length > 0));
    send('b', 'prepare_acceptance', { authority_branch_id: 'a', command_id: 'prepare' });
    await event('command_result', 'b', e => e.command_id === 'prepare' && e.status === 'applied');
    send('b', 'promote', { parent_branch_id: 'a', command_id: 'promote', execution_access: execution('a'), notification: 'notice-fixture' });
    await event('command_result', 'b', e => e.command_id === 'promote' && e.status === 'applied');
    send('b', 'cancel_acceptance');
    send('a', 'discard', { command_id: 'discard' });
    await event('command_result', 'a', e => e.command_id === 'discard' && e.status === 'applied');
    send('a', 'cleanup');
    await event('branch_released', 'a');
    send('b', 'prompt', { prompt: 'followup-fixture' });
    await event('output', 'b', e => e.text.includes('followup-answer'));
    assert.ok(requests.some(r => JSON.stringify(r.messages).includes('notice-fixture')));
    socket.end();
    assert.deepEqual(await exit, [0, null]);
    const released = await event('agent_released');
    assert.equal(released.session.driver, 'dsh');
    const bytes = readFileSync(released.session.file);
    const log = (released.session.file.endsWith('.zstd') ? zstdDecompressSync(bytes) : bytes).toString('utf8');
    assert.match(log, /prediction-fixture/);
    assert.doesNotMatch(log, /"type":"user\/message"[^\n]*"content":\[\]/);
    console.log('dsh model checkpoints, bash prefix, predicted tool result, alternate model, promotion and durable history passed');
} catch (error) {
    console.error(events.slice(-20));
    throw error;
} finally {
    socket?.destroy();
    if (child.exitCode === null) child.kill();
    control.close();
    runtime.close();
    fake.closeAllConnections();
    fake.close();
    await exit;
    rmSync(root, { recursive: true, force: true });
}
