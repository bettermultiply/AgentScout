import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createServer as httpServer } from 'node:http';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { zstdDecompressSync } from 'node:zlib';
import { controlApi, freePort, manageControl, runPath, spawnControl, testBinary, waitFor } from './control-plane-fixture.mjs';
import { executionMessages, writeExecution } from '../instrumentation/core/execution-wire.ts';

const root = mkdtempSync(join(tmpdir(), 'as45-'));
const requests = [];
const fake = httpServer(async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const body = JSON.parse(Buffer.concat(chunks));
    requests.push(body);
    const history = JSON.stringify(body.messages);
    // Keep the original continuation in flight while Policy validates its Bash result.
    if (body.tools?.length && history.includes('policy-handshake-fixture') && history.includes('policy-bash')
        && !history.includes('policy-prediction-fixture')) return;
    const questionId = history.includes('prediction-fixture') ? 'q-promoted' : history.includes('model-candidate-fixture')
        ? 'q-discarded' : history.includes('authority-question-fixture') && !history.includes('start-fixture') ? 'q-authority' : undefined;
    const ask = body.tools?.length && questionId && !history.includes(questionId);
    const bash = body.tools?.length && history.includes('start-fixture') && !history.includes('prediction-fixture')
        && !history.includes('model-candidate-fixture');
    const policyBash = body.tools?.length && history.includes('policy-handshake-fixture') && !history.includes('policy-bash');
    const call = ask || bash || policyBash;
    if (ask) assert.ok(body.tools.some(tool => tool.name === 'ask_user_question'));
    const name = ask ? 'ask_user_question' : 'bash';
    const block = call ? { type: 'tool_use', name, id: ask ? questionId : policyBash ? 'policy-bash' : 'bash-fixture', input: {} }
        : { type: 'text', text: '' };
    const args = ask ? { questions: [{ id: questionId, question: questionId, options: [{ label: 'Yes' }, { label: 'No' }] }] }
        : { command: policyBash ? 'sleep 1.5' : 'printf prefix && printf verify', description: 'Fixture' };
    const delta = call ? { type: 'input_json_delta', partial_json: JSON.stringify(args) }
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
async function verifyPolicyHandshake() {
    const workspace = join(root, 'workspace');
    const policyDir = join(root, 'policy');
    mkdirSync(workspace);
    mkdirSync(policyDir);
    const dshHome = join(root, 'control-dsh');
    mkdirSync(dshHome);
    writeFileSync(join(dshHome, 'cordis.patch.yml'), JSON.stringify([{ id: 'llm-pi-ai', config: { providers: {
        teambuddy: { api: 'anthropic-messages', apiKeyEnv: 'DEEPSEEK_API_KEY',
            baseURL: `http://127.0.0.1:${fake.address().port}/anthropic`, models: [{ id: 'fixture-text' }] },
    } } }]));
    const entry = name => ({ file: 'decisions.py', function: name });
    const policy = join(policyDir, 'policy.yaml');
    writeFileSync(policy, JSON.stringify({ version: 1, language: 'python', files: ['decisions.py'], fidelity: 'Best-effort',
        requires: { models: ['deepseek/deepseek-flash', 'teambuddy/fixture-text'] },
        policy_model_grant: { models: ['deepseek/deepseek-flash', 'teambuddy/fixture-text'], decisions: ['predict'], max_requests: 2, timeout_ms: 5000 },
        select: entry('select'), rebalance: entry('rebalance'),
        rules: [{ name: 'bash', admit: { include: [{ kind: 'tool', name: 'bash', max_depth: 1 }] },
            launch: entry('launch'), predict: entry('predict'), effect: entry('effect'), extent: entry('extent'),
            match: { ...entry('match'), inputs: ['outcome'] }, dispose: entry('dispose') }] }));
    writeFileSync(join(policyDir, 'decisions.py'), `def select(data, *, policy_config, capabilities):
    return [chance['chance_id'] for chance in data['frontier_view']]

def rebalance(data, *, policy_config, capabilities):
    return []

def launch(data, *, policy_config, capabilities):
    return True

def effect(data, *, policy_config, capabilities):
    return {'mode': 'allow'}

def extent(data, *, policy_config, capabilities):
    return 'continue'

def predict(data, *, policy_config, capabilities):
    for provider, model in [('deepseek', 'deepseek-flash'), ('teambuddy', 'fixture-text')]:
        reply = capabilities.model_complete({'provider': provider, 'model': model, 'prompt': 'policy-model-only', 'max_tokens': 32})
        if reply['text'] != 'candidate-answer':
            raise ValueError('Unexpected Policy completion')
    return {'generation': 'batch', 'proposals': [{'payload': 'policy-prediction-fixture'}]}

def match(data, *, policy_config, capabilities):
    return {'verdict': 'compatible'}

def dispose(data, *, policy_config, capabilities):
    return {'actions': [{'intent': 'Promote' if data['resolution'] == 'accepted' else 'Discard'}]}
`);
    const runtimePath = join(root, 'runtime.json');
    writeFileSync(runtimePath, JSON.stringify({ backend: 'filesystem', control_address: `127.0.0.1:${await freePort()}`,
        adapter_instance: 'dsh-fixture', filesystem: { state_directory: join(root, 'fs'), isolated_paths: [workspace] } }));
    const api = controlApi(await freePort());
    const server = spawnControl(testBinary, [root, undefined, policy, '--web', api.address, '--agent', 'dsh'], {
        env: { ...process.env, ASCOUT_RUNTIME_CONFIG: runtimePath, DSH_HOME: dshHome,
            DEEPSEEK_API_KEY: 'fixture-key', DEEPSEEK_BASE_URL: `http://127.0.0.1:${fake.address().port}/anthropic`, DSH_TELEMETRY_DISABLED: '1' },
        stdio: ['ignore', 'pipe', 'pipe'],
    });
    const controlPlane = manageControl(server, api);
    const wait = (check, label) => waitFor(async () => {
        if (server.exitCode !== null) throw Error(controlPlane.logs());
        try { return await check(); }
        catch (error) { if (error.cause?.code !== 'ECONNREFUSED') throw error; }
    }, label);
    try {
        await wait(async () => (await api.input()).ready, 'control plane input');
        assert.equal((await api.post('prompt', { prompt: 'policy-handshake-fixture' })).status, 202);
        const ledger = () => readFileSync(runPath(root, 'events.jsonl'), 'utf8').trim().split('\n').map(line => JSON.parse(line));
        const pending = await wait(() => ledger().find(e => e.message === 'ui_prompt_requested' && e.title === 'q-promoted'),
            'candidate question at the adapter');
        assert.ok(!(await api.events()).some(e => e.event === 'ui_prompt_requested' && e.prompt_id === pending.prompt_id));
        assert.equal((await api.post('ui_prompt_answer', { prompt_id: pending.prompt_id, answer: 'No' })).status, 409);
        const winner = await wait(async () => (await api.events()).find(e => e.event === 'authority_changed' && e.branch_id !== 'authority'),
            'policy promotion');
        assert.equal(winner.branch_id, pending.branch_id);
        await wait(async () => (await api.events()).find(e => e.event === 'ui_prompt_requested' && e.prompt_id === pending.prompt_id),
            'candidate prompt revealed');
        const reply = await api.post('ui_prompt_answer', { prompt_id: pending.prompt_id, answer: 'Yes' });
        assert.equal(reply.status, 202, `${await reply.text()} ${JSON.stringify(ledger().filter(e => e.operation === 'prepare_acceptance' || e.message === 'turn_failed' || e.observation?.event === 'ui_prompt_resolved'))}`);
        await wait(() => ledger().some(e => e.branch_id === winner.branch_id && e.action_id === 'q-promoted' && e.status === 'succeeded'),
            'promoted answer delivered to dsh');
        await wait(async () => (await api.input()).ready, 'control plane turn completion');
        assert.ok(ledger().some(e => e.branch_id === winner.branch_id && e.operation === 'promote' && e.status === 'applied'));
        const policyRequests = requests.filter(r => JSON.stringify(r.messages).includes('policy-model-only'));
        assert.deepEqual(policyRequests.map(r => r.model), ['deepseek-flash', 'fixture-text']);
        assert.ok(policyRequests.every(r => r.max_tokens === 32 && !r.tools?.length));
        assert.ok(!ledger().some(e => e.message === 'transcript' && JSON.stringify(e).includes('policy-model-only')));
        assert.deepEqual(await controlPlane.shutdown(), [0, null]);
        console.log('dsh Policy handshake and candidate prompt visibility passed through the control plane');
    } catch (error) {
        console.error(controlPlane.logs());
        throw error;
    } finally {
        await controlPlane.shutdown();
    }
}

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
const child = spawn(process.execPath, ['instrumentation/dsh/main.ts', join(root, 'control.sock'), '--model', 'deepseek/deepseek-flash'], {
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
    const catalog = (await event('commands_listed', 'a', e => e.request_id === 'startup')).commands;
    assert.ok(catalog.length);
    send('a', 'get_commands', { request_id: 'initial-fetch' });
    assert.deepEqual((await event('commands_listed', 'a', e => e.request_id === 'initial-fetch')).commands, catalog);
    send('a', 'prompt', { prompt: 'authority-question-fixture' });
    const question = await event('ui_prompt_requested', 'a', e => e.title === 'q-authority');
    send('a', 'ui_prompt_answer', { prompt_id: question.prompt_id, answer: 'Yes' });
    await event('turn_completed', 'a');
    assert.ok(requests.some(r => JSON.stringify(r.messages).includes('\\"selected\\":[\\"Yes\\"]')));
    send('a', 'local_policy', { policy_digest: 'fixture', effect: { tools: {}, default: 'allow', custom: false }, rules: [
        { name: 'bash', admit: { include: [{ names: ['bash'] }], exclude: [] }, extent: {}, effect: { tools: {}, default: 'block', custom: false } },
        { name: 'model', admit: { include: [{ kind: 'model_inference' }], exclude: [] }, extent: {}, effect: { tools: {}, default: 'allow', custom: false } },
    ] });
    send('a', 'prompt', { prompt: 'start-fixture' });
    const model = await event('before_action_request', 'a', e => e.action_kind === 'model_inference');
    send('m', 'start_candidate', { parent_branch_id: 'a', operation_id: model.action_id, workspace: root,
        rule_name: 'model', checkpoint: model.checkpoint, allow_promote: false, environment_id: 'm', execution_access: execution('m'),
        model_options: { candidate_guidance: 'model-candidate-fixture' } });
    const replayed = await event('action_started', 'm');
    assert.equal(replayed.action_id, model.action_id);
    const discarded = await event('ui_prompt_requested', 'm', e => e.title === 'q-discarded');
    assert.ok(!events.some(e => e.branch_id === 'm' && e.message === 'turn_completed'));
    send('m', 'discard');
    await event('ui_prompt_cancelled', 'm', e => e.prompt_id === discarded.prompt_id);
    send('m', 'cleanup');
    await event('branch_released', 'm');
    send('a', 'resolve_pending', { operation_id: model.action_id, outcome: { phase: 'execute' } });
    const first = await event('before_action_request', 'a', e => e.action_kind === 'tool_execution');
    const initial = await event('action_started', 'a', e => e.action_id === model.action_id);
    assert.match(initial.arguments.model, /^deepseek-(account|official)\/deepseek-flash$/);
    assert.equal(first.action_kind, 'tool_execution');
    assert.equal(first.allow_split_prefix, true);
    send('a', 'resolve_pending', { operation_id: first.action_id,
        outcome: { phase: 'split_execute', prefix: 'printf prefix ', separator: '&&', verification: ' printf verify' } });
    const held = await event('before_action_request', 'a', e => e.arguments.command === ' printf verify');
    assert.ok(executed.some(command => command.includes('printf prefix')));
    assert.ok(executed.every(command => !command.includes('printf verify')));
    send('a', 'local_policy', { policy_digest: 'fixture', effect: { tools: {}, default: 'allow', custom: false }, rules: [] });
    send('b', 'start_candidate', { parent_branch_id: 'a', operation_id: held.action_id, workspace: root,
        rule_name: 'bash', checkpoint: held.checkpoint, tool_name: 'bash', prediction: 'prediction-fixture',
        model_options: { model: 'deepseek/deepseek-v4-pro' } });
    await event('branch_ready', 'b');
    await event('environment_requested', 'b');
    send('b', 'promote', { parent_branch_id: 'a', command_id: 'promote', reuse_parent_environment: true, notification: 'notice-fixture' });
    await event('command_result', 'b', e => e.command_id === 'promote' && e.status === 'applied');
    const promoted = await event('ui_prompt_requested', 'b', e => e.title === 'q-promoted');
    const usage = await event('usage', 'b');
    assert.equal(usage.model, 'deepseek-v4-pro');
    assert.ok(usage.finished_at_ms >= usage.started_at_ms);
    const inferred = requests.find(r => JSON.stringify(r.messages).includes('prediction-fixture'));
    assert.ok(inferred);
    assert.ok(inferred.messages.every(m => m.role !== 'user' || m.content.length > 0));
    send('b', 'get_commands', { request_id: 'after-promotion' });
    assert.deepEqual((await event('commands_listed', 'b', e => e.request_id === 'after-promotion')).commands, catalog);
    send('b', 'ui_prompt_answer', { prompt_id: promoted.prompt_id, answer: 'No' });
    await event('output', 'b', e => e.text.includes('candidate-answer'));
    await event('turn_completed', 'b');
    assert.ok(requests.some(r => JSON.stringify(r.messages).includes('\\"selected\\":[\\"No\\"]')));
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
    console.log('dsh checkpoints, prefix, prediction, alternate model, promotion, command catalog, questions and durable history passed');
    await verifyPolicyHandshake();
} catch (error) {
    if (child.exitCode === null) console.error(JSON.stringify(events.filter(e => e.message !== 'phase_timing').slice(-30), null, 2));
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
