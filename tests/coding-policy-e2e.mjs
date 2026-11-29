import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { once } from 'node:events';
import fs from 'node:fs';
import http from 'node:http';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { test } from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { runPath, spawnControl } from './control-plane-fixture.mjs';

const coding = resolve('assets/policy/coding');
const specagent = resolve('assets/policy/coding-specagent');
const binary = resolve(process.env.ASCOUT_TEST_BINARY ?? 'target/release/ascout-control-plane');

const tool = (id, name, args) => ({tool_calls: [{index: 0, id, type: 'function',
    function: {name, arguments: JSON.stringify(args)}}]});

async function listen(server) {
    server.listen(0, '127.0.0.1');
    await once(server, 'listening');
    return server.address().port;
}

async function freePort() {
    const server = http.createServer();
    const port = await listen(server);
    await new Promise(done => server.close(done));
    return port;
}

async function fixture(t, respond, prepare, {
    checkUiNotice = false, modelIds = ['agent'], reasoning = false, authorityModel = 'agent', responses = false, cliModel = true,
    extraIsolatedPaths = [], allowPassthrough = true,
} = {}) {
    const root = fs.mkdtempSync(join(tmpdir(), 'ascout-coding-'));
    for (const dir of ['workspace', 'pi']) fs.mkdirSync(join(root, dir));
    const write = (name, content, executable = false) => fs.writeFileSync(join(root, 'workspace', name), content,
        {mode: executable ? 0o755 : 0o644});
    const policy = prepare(root, write);
    const providerErrors = [], requests = [];
    const fake = http.createServer(async (req, res) => {
        try {
            const body = JSON.parse(Buffer.concat(await Array.fromAsync(req)).toString());
            assert.ok(modelIds.includes(body.model));
            if (responses) assert.equal(req.url, '/v1/responses');
            const messages = responses ? body.input.map(item => item.type === 'function_call_output'
                ? {role: 'tool', tool_call_id: item.call_id.split('_fc_')[0], content: item.output} : item) : body.messages;
            requests.push({model: body.model, toolId: lastTool(messages)?.tool_call_id?.split('|')[0],
                cacheKey: body.prompt_cache_key, sessionId: req.headers.session_id});
            const id = `resp_${requests.length}`;
            const delta = await respond(messages, body.model, root, responses ? body.reasoning?.effort : body.reasoning_effort,
                callback => res.once('close', () => { if (!res.writableEnded) callback(); }));
            if (res.destroyed) return;
            if (responses) {
                const items = delta.tool_calls?.map(({id, function: call}) => ({type: 'function_call',
                    id: `fc_${id}`, call_id: id, name: call.name, arguments: call.arguments, status: 'completed'})) ??
                    [{type: 'message', id: `msg_${id}`, role: 'assistant', status: 'completed',
                        content: [{type: 'output_text', text: delta.content, annotations: []}]}];
                const events = [{type: 'response.created', response: {id}}, ...items.flatMap((item, output_index) => [
                    {type: 'response.output_item.added', output_index, item},
                    {type: 'response.output_item.done', output_index, item},
                ]), {type: 'response.completed', response: {id, status: 'completed'}}];
                res.writeHead(200, {'content-type': 'text/event-stream'});
                res.end(events.map(event => `data: ${JSON.stringify(event)}\n\n`).join(''));
                return;
            }
            const chunk = (value, finish_reason) => ({id: 'fixture', object: 'chat.completion.chunk',
                created: 0, model: body.model, choices: [{index: 0, delta: value, finish_reason}]});
            res.writeHead(200, {'content-type': 'text/event-stream'});
            res.end(`data: ${JSON.stringify(chunk(delta, null))}\n\ndata: ${JSON.stringify(chunk({}, delta.tool_calls ? 'tool_calls' : 'stop'))}\n\ndata: [DONE]\n\n`);
        } catch (error) {
            providerErrors.push(error);
            res.writeHead(500);
            res.end(String(error));
        }
    });
    const [modelPort, port, runtimePort] = await Promise.all([listen(fake), freePort(), freePort()]);
    const address = `127.0.0.1:${port}`;
    const models = join(root, ...(cliModel ? [] : ['pi']), 'models.json'), runtime = join(root, 'runtime.json');
    if (!cliModel) fs.writeFileSync(join(root, 'pi', 'settings.json'), JSON.stringify({
        defaultProvider: 'fixture', defaultModel: authorityModel,
    }));
    fs.writeFileSync(models, JSON.stringify({providers: {fixture: {
        baseUrl: `http://127.0.0.1:${modelPort}/v1`, api: responses ? 'openai-responses' : 'openai-completions', apiKey: 'fake',
        compat: responses ? {sessionAffinityFormat: 'openai'} : {supportsReasoningEffort: true},
        models: [...new Set([...modelIds, 'candidate'])].map(id => ({id, reasoning, input: ['text'], contextWindow: 32768, maxTokens: 1024,
            cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}})),
    }}}));
    fs.writeFileSync(runtime, JSON.stringify({backend: 'filesystem', control_address: `127.0.0.1:${runtimePort}`,
        adapter_instance: 'coding-fixture', filesystem: {state_directory: join(root, 'fs'),
            isolated_paths: [join(root, 'workspace'), ...extraIsolatedPaths.map(path => join(root, path))],
            passthrough_rw: allowPassthrough ? [root] : []}}));
    const start = () => spawnControl(binary, [root, resolve(process.env.ASCOUT_TEST_PI_ROOT ?? '../pi'), policy,
        '--web', address, ...(cliModel ? ['--model', `fixture/${authorityModel}`, '--models', models] : []),
        '--thinking', reasoning ? 'medium' : 'off'], {
        env: {...process.env, PI_OFFLINE: '1', PI_CODING_AGENT_DIR: join(root, 'pi'), ASCOUT_RUNTIME_CONFIG: runtime},
        stdio: ['ignore', 'pipe', 'pipe'],
    });
    let logs = '', stderr = '';
    const collect = child => {
        child.stdout.on('data', data => { logs += data; });
        child.stderr.on('data', data => { logs += data; stderr += data; });
        return once(child, 'exit');
    };
    let child = start(), exit = collect(child);
    const post = (action, extra = {}) => fetch(`http://${address}/api/request`, {method: 'POST',
        headers: {origin: `http://${address}`, 'content-type': 'application/json'}, body: JSON.stringify({action, ...extra})});
    const rows = (file = 'events.jsonl') => {
        const path = runPath(root, file);
        if (!fs.existsSync(path)) return [];
        return fs.readFileSync(path, 'utf8').split('\n').slice(0, -1).filter(Boolean).map(JSON.parse);
    };
    const wait = async (predicate, label) => {
        for (const deadline = Date.now() + 22000; Date.now() < deadline && child.exitCode === null;) {
            if (providerErrors.length) throw providerErrors[0];
            const found = rows().find(predicate);
            if (found) return found;
            await delay(25);
        }
        assert.fail(`${label}: ${root}\n${logs}\n${JSON.stringify(rows().slice(-15))}`);
    };
    t.after(async () => {
        fake.closeAllConnections();
        fake.close();
        if (child.exitCode === null) {
            const timeout = setTimeout(() => child.kill('SIGKILL'), 3000);
            try { await post('shutdown'); } catch {}
            await exit;
            clearTimeout(timeout);
        }
        if (t.passed) fs.rmSync(root, {recursive: true, force: true});
    });
    await wait(event => event.message === 'branch_ready', 'Pi startup');
    assert.equal((await post('prompt', {prompt: 'Verify the software and report the outcome.'})).status, 202);
    const done = await wait(event => event.message === 'task_completed', 'task completion');
    if (checkUiNotice) {
        const urlNotices = stderr.split('\n').filter(line => line.includes(`http://${address}`));
        assert.deepEqual(urlNotices, [`AScout browser UI: http://${address}`]);
    }
    assert.deepEqual(providerErrors, []);
    assert.equal(done.status, 'succeeded', `${root}\n${logs}`);
    return {done, rows, root, requests, shutdown: async () => {
        assert.equal((await post('shutdown')).status, 202);
        assert.equal((await exit)[0], 0, logs);
    }};
}

const lastTool = messages => messages.findLast(message => message.role === 'tool');

function assertSharedCacheKey(root, requests, branchIds) {
    const rootFile = fs.realpathSync(runPath(root, 'session.jsonl'));
    const readSession = file => fs.readFileSync(file, 'utf8').trim().split('\n').map(JSON.parse);
    const rootId = readSession(rootFile)[0].id;
    for (const {model, toolId, cacheKey, sessionId} of requests) {
        assert.equal(cacheKey, rootId, `${model} after ${toolId} prompt_cache_key`);
        assert.equal(sessionId, rootId, `${model} after ${toolId} session_id`);
    }
    const sessionsDir = join(root, 'pi', 'sessions');
    const branchHeaders = new Map();
    for (const relative of fs.readdirSync(sessionsDir, {recursive: true})) {
        const file = join(sessionsDir, relative);
        if (file === rootFile || !file.endsWith('.jsonl')) continue;
        const [header, ...entries] = readSession(file);
        const branch = entries.findLast(e => e.customType === 'authority')?.data.branch_id;
        if (branch) branchHeaders.set(branch, {header, file});
    }
    const identities = new Set([rootId]);
    const files = new Set([rootFile]);
    for (const branch of branchIds) {
        assert.ok(branchHeaders.has(branch), `missing native session for ${branch}`);
        const {header, file} = branchHeaders.get(branch);
        assert.ok(header.id);
        identities.add(header.id);
        files.add(file);
    }
    assert.equal(identities.size, branchIds.length + 1);
    assert.equal(files.size, branchIds.length + 1);
}

function modelPolicy(root, write, {fast = true, tools = false, precheck = false, baseline = false, sourcePolicy = coding} = {}) {
    write('value.txt', 'one\ntwo\nthree\nfour\n');
    write('other.txt', 'different\n');
    const dir = join(root, 'policy');
    fs.cpSync(sourcePolicy, dir, {recursive: true});
    const manifest = join(dir, 'policy.yaml');
    const config = fs.readFileSync(manifest, 'utf8')
        .replaceAll('include: [{kind: model_inference, max_depth: 1}]', `include: ${fast ? '[{kind: model_inference, max_depth: 1}]' : '[]'}`)
        .replace('include: [{kind: tool, name: bash, max_depth: 1}]', `include: ${tools ? '[{kind: tool, name: bash, max_depth: 1}]' : '[]'}`)
        .replaceAll('baseline_enabled: true', `baseline_enabled: ${baseline}`)
        .replaceAll('deepseek/deepseek-flash', 'fixture/candidate')
        .replace(/policy_model_grant:\n(?:  [^\n]+\n)+/, precheck
            ? 'policy_model_grant:\n  decisions: [predict, dispose]\n  models: [fixture/precheck]\n  max_requests: 1\n  timeout_ms: 10000\n'
            : '');
    if (precheck) {
        const source = join(dir, 'decisions.py');
        fs.writeFileSync(source, fs.readFileSync(source, 'utf8')
            .replace("'provider': 'deepseek', 'model': 'deepseek-flash'", "'provider': 'fixture', 'model': 'precheck'"));
    }
    fs.writeFileSync(manifest, config);
    return manifest;
}

function withAdmissionCheck(config, entry) {
    return config.replace(/^      check: .*function: verify_command.*\n/m, '')
        .replace(/^(      include: .*)$/gm, `$1\n      check: {file: decisions.py, function: ${entry}}`);
}

async function waitFor(predicate, label) {
    for (const deadline = Date.now() + 10000; Date.now() < deadline;) {
        if (predicate()) return;
        await delay(25);
    }
    assert.fail(label);
}

for (const scenario of ['pass', 'fail']) test(`Verify ${scenario === 'fail' ? 'Fail salvages only the read'
    : 'Pass promotes with complete output'}`, {timeout: 45000}, async t => {
    const failure = scenario === 'fail';
    const command = failure ? './pytest > .pytest.log 2>&1; rc=$?; tail -500 .pytest.log; exit "$rc"' : './pytest';
    const realOutput = `START_OF_TEST\n${'test output line\n'.repeat(420)}END_OF_TEST${failure ? '\n1 failed' : ''}`;
    const expected = failure ? 'The command failed. Do not rerun it. Inspect the source code you think may have caused the test failure.' : 'All tests passed.';
    const {done, rows, root, shutdown} = await fixture(t, async (messages, model, root) => {
        const last = lastTool(messages);
        const id = last?.tool_call_id?.split('|')[0];
        const input = JSON.stringify(messages);
        assert.doesNotMatch(input, /Predicted verification result:/);
        if (!id) return failure ? tool('test-edit', 'write', {path: 'test_app.py', content: 'assert value == 1'})
            : {tool_calls: [...tool('verify', 'bash', {command}).tool_calls,
                {...tool('verify-sibling', 'read', {path: 'other.txt'}).tool_calls[0], index: 1}]};
        if (id === 'test-edit') return tool('verify', 'bash', {command});
        const verification = messages.find(message => message.role === 'tool' && message.tool_call_id?.split('|')[0] === 'verify');
        if (failure && id === 'verify' && verification?.content === 'All tests passed.') {
            return {content: 'Pass prediction finished'};
        }
        if (['verify', 'verify-sibling'].includes(id) && verification?.content === expected) {
            assert.equal(model, failure ? 'candidate' : 'agent');
            if (failure) assert.deepEqual(messages.at(-1), {role: 'user', content: expected});
            return tool('inspect', 'read', {path: 'app.py'});
        }
        if (id === 'inspect') return tool('candidate-edit', 'write', {path: 'app.py', content: 'value = 1\n'});
        if (id === 'candidate-edit') {
            fs.writeFileSync(join(root, 'candidate-ready'), '');
            return tool('candidate-retest', 'bash', {command: './pytest second'});
        }
        if (!failure && id === 'candidate-retest') {
            assert.equal(verification.content, `${realOutput}\n`);
            assert.equal(messages.filter(message => message.role === 'tool'
                && message.tool_call_id?.split('|')[0] === 'verify').length, 1);
            assert.match(messages.find(message => message.role === 'tool'
                && message.tool_call_id?.split('|')[0] === 'verify-sibling').content, /different/);
            assert.doesNotMatch(input, /Additional message for reference:|All tests passed\./);
        }
        if (id === 'candidate-retest') {
            assert.match(last.content, /CANDIDATE_VERIFIED/);
            return {content: 'Candidate verified the fix'};
        }
        if (failure) {
            assert.equal(id, 'verify');
            assert.equal(model, 'agent');
            assert.match(input, /read app\.py/);
            assert.match(input, /END_OF_TEST/);
            assert.ok(!input.includes(expected));
            assert.doesNotMatch(input, /Start with high-confidence checks/);
            assert.doesNotMatch(input, /CANDIDATE_VERIFIED/);
        } else {
            assert.fail(`unexpected continuation after ${id}`);
        }
        return {content: 'Done'};
    }, (root, write) => {
        write('app.py', 'value = 0\n');
        write('pytest', `#!/bin/sh\nif [ "$1" = second ]; then echo CANDIDATE_VERIFIED; touch '${join(root, 'candidate-verified')}'; exit 0; fi\nfor i in $(seq 1 100); do [ -f '${join(root, 'candidate-verified')}' ] && break; sleep .05; done\nsleep .4\nprintf '%s\\n' '${realOutput}'\nexit ${Number(failure)}\n`, true);
        const manifest = modelPolicy(root, write, {fast: false, tools: true});
        fs.appendFileSync(join(root, 'policy', 'decisions.py'), `

def initial_verification_only(data, *, policy_config, capabilities):
    return data['op'].get('arguments', {}).get('command') == ${JSON.stringify(command)}
`);
        fs.writeFileSync(manifest, withAdmissionCheck(fs.readFileSync(manifest, 'utf8'), 'initial_verification_only')
            .replaceAll('max_steps: 12', 'max_steps: 3'));
        return manifest;
    }, {modelIds: ['agent', 'candidate']});
    const events = rows();
    assert.ok(!events.some(e => e.policy_error || e.message === 'policy_error'));
    if (failure) {
        assert.equal(events.find(e => e.message === 'action_finished' && e.branch_id === 'authority'
            && e.action_id.startsWith('verify'))?.status, failure ? 'failed' : 'succeeded');
    }
    const settlement = events.find(e => e.observation?.event === 'settlement' && e.observation.hit)?.observation;
    assert.equal(settlement?.disposition, failure ? 'Salvage' : 'Promote');
    assert.equal(done.branch_id, failure ? 'authority' : settlement.branch_id);
    const edited = events.findIndex(e => e.action_id?.startsWith('candidate-edit') && e.message === 'action_finished');
    const retest = events.findIndex(e => e.action_id?.startsWith('candidate-retest') && e.message === 'action_finished');
    assert.ok(edited >= 0 && retest > edited);
    assert.equal(fs.readFileSync(runPath(root, 'workspace/app.py'), 'utf8'), failure ? 'value = 0\n' : 'value = 1\n');
    if (!failure) {
        const notices = rows('session.jsonl').filter(e => e.customType === 'notification');
        assert.equal(notices.length, 0);
    }
    await shutdown();
});

for (const [name, args, admitted] of [
    ['bash', {command: 'cat value.txt'}, true],
    ['bash', {command: 'cat value.txt > copy.txt'}, false],
    ['write', {path: 'copy.txt', content: 'written'}, false],
]) test(`coding-specagent admits a first round ending in ${name} ${JSON.stringify(args)}: ${admitted}`, {
    timeout: 45000,
}, async t => {
    const {requests, rows, shutdown} = await fixture(t, (messages, model) => {
        if (model === 'candidate') return {content: 'Scout finished'};
        return lastTool(messages) ? {content: 'Authority finished'} : tool('first-round', name, args);
    }, (root, write) => modelPolicy(root, write, {sourcePolicy: specagent}), {modelIds: ['agent', 'candidate']});
    assert.equal(requests[0].model, 'agent');
    assert.equal(requests.some(request => request.model === 'candidate'), admitted);
    const events = rows();
    const first = events.findIndex(event => event.message === 'action_finished' && event.action_id === 'first-round');
    assert.ok(first >= 0);
    const fork = events.findIndex(event => event.message === 'branch_created' && event.branch_id !== 'authority');
    assert.equal(fork >= 0, admitted);
    if (admitted) assert.ok(fork > first);
    await shutdown();
});

test('Explore yields novel reads before inference and retires after an Authority edit', {timeout: 45000}, async t => {
    let candidateWaiting = false;
    let aborted = false;
    const {rows, done, root, shutdown} = await fixture(t, async (messages, model, _root, _thinking, onAbort) => {
        const id = lastTool(messages)?.tool_call_id?.split('|')[0];
        if (model === 'candidate') {
            if (!id) {
                assert.ok(messages.some(message => message.role === 'user' &&
                    JSON.stringify(message.content).includes('Verify the software and report the outcome.')));
                assert.doesNotMatch(JSON.stringify(messages.at(-1).content), /Run a focused regression check/);
                return tool('candidate-read', 'read', {path: 'other.txt'});
            }
            if (id === 'candidate-read') return tool('candidate-write', 'write', {path: 'value.txt', content: 'candidate only'});
            assert.equal(id, 'candidate-write');
            candidateWaiting = true;
            onAbort(() => { aborted = true; });
            await delay(7000, undefined, {ref: false});
            return {content: 'Private reasoning'};
        }
        if (!id) {
            await waitFor(() => candidateWaiting, 'candidate write should run before Authority responds');
            return tool('authority-read', 'read', {path: 'value.txt'});
        }
        const input = JSON.stringify(messages);
        assert.match(input, /read other\.txt/);
        assert.doesNotMatch(input, /candidate only|Private reasoning/);
        if (id === 'authority-read') return tool('authority-edit', 'write', {path: 'value.txt', content: 'authority only'});
        await waitFor(() => aborted, 'Authority edit should preempt the running explorer');
        return {content: 'Done'};
    }, (root, write) => {
        const manifest = modelPolicy(root, write);
        fs.appendFileSync(join(root, 'policy', 'decisions.py'), `\n\ndef initial_only(data, *, policy_config, capabilities):\n    return data['state']['steps_completed'] == 0\n`);
        fs.writeFileSync(manifest, withAdmissionCheck(fs.readFileSync(manifest, 'utf8'), 'initial_only'));
        return manifest;
    }, {modelIds: ['agent', 'candidate']});
    assert.equal(done.branch_id, 'authority');
    const events = rows();
    const yielded = events.find(e => e.disposition === 'Yield' && e.part.results.length);
    assert.ok(yielded);
    assert.equal(yielded.part.results.length, 1);
    assert.ok(!events.some(e => e.disposition === 'Promote' || e.policy_error));
    assert.equal(fs.readFileSync(runPath(root, 'workspace/value.txt'), 'utf8'), 'authority only');
    await shutdown();
});

test('Yield withholds an intact shell result that includes an unrequested test', {timeout: 45000}, async t => {
    const command = "sed -n '1,2p' a.py; ./pytest > .pytest.log; tail .pytest.log; sed -n '1,2p' b.py";
    const {rows, root, shutdown} = await fixture(t, async (messages, model, root) => {
        const id = lastTool(messages)?.tool_call_id?.split('|')[0];
        if (model === 'candidate') {
            if (!id) return tool('compound-read', 'bash', {command});
            return {content: 'Candidate done'};
        }
        if (!id) {
            await waitFor(() => fs.readFileSync(runPath(root, 'events.jsonl'), 'utf8').split('\n').slice(0, -1)
                .map(JSON.parse).some(event => event.message === 'action_finished' && event.action_id === 'compound-read'),
            'candidate compound read completes');
            return tool('authority-a', 'read', {path: 'a.py', limit: 2});
        }
        assert.equal(id, 'authority-a');
        const notices = messages.filter(message => message.role === 'user' &&
            JSON.stringify(message.content).includes('Additional message for reference:'));
        assert.equal(notices.length, 0);
        assert.doesNotMatch(JSON.stringify(messages), /UNREQUESTED_TEST_RESULT/);
        return {content: 'Authority done'};
    }, (root, write) => {
        const manifest = modelPolicy(root, write);
        write('a.py', 'same\n');
        write('b.py', 'same\nunique to b\n');
        write('pytest', `#!/bin/sh\necho run >> '${join(root, 'compound-test-runs')}'\necho UNREQUESTED_TEST_RESULT\n`, true);
        return manifest;
    }, {modelIds: ['agent', 'candidate']});
    assert.equal(fs.readFileSync(join(root, 'compound-test-runs'), 'utf8'), 'run\n');
    const reads = rows().filter(event => event.branch_id === 'authority' && event.message === 'action_finished' &&
        event.result?.tool_name === 'read');
    assert.deepEqual(reads.map(event => event.action_id), ['authority-a']);
    assert.ok(!rows().some(event => event.disposition === 'Yield' &&
        event.part?.results?.some(result => result.id === 'compound-read')));
    await shutdown();
});

test('Authority accepts the sole matching verification from exploration', {timeout: 45000}, async t => {
    const command = './pytest';
    const {rows, root, shutdown} = await fixture(t, async (messages, model, root) => {
        const id = lastTool(messages)?.tool_call_id?.split('|')[0];
        if (model === 'candidate') {
            return id ? {content: 'No further candidate work'} : tool('explore-test', 'bash', {command});
        }
        if (!id) {
            await waitFor(() => fs.readFileSync(runPath(root, 'events.jsonl'), 'utf8').split('\n')
                .some(line => line.includes('"message":"branch_suspended"') && line.includes('"reason":"extent_reached"')),
            'exploration parks with the original result');
            return tool('authority-test', 'bash', {command});
        }
        assert.equal(id, 'explore-test');
        assert.equal(lastTool(messages).content, 'EXPLORE_RESULT\n');
        assert.equal(messages.filter(message => message.role === 'tool' && message.content === 'EXPLORE_RESULT\n').length, 1);
        return {content: 'Authority done'};
    }, (root, write) => {
        const manifest = modelPolicy(root, write);
        write('pytest', `#!/bin/sh\necho run >> '${join(root, 'explore-test-runs')}'\necho EXPLORE_RESULT\n`, true);
        return manifest;
    }, {modelIds: ['agent', 'candidate']});
    assert.equal(fs.readFileSync(join(root, 'explore-test-runs'), 'utf8'), 'run\n');
    assert.ok(rows().some(event => event.disposition === 'Promote'));
    assert.ok(!rows().some(event => event.message === 'action_started' && event.action_id === 'authority-test'));
    await shutdown();
});

test('delivers experiment commands and results verbatim to the provider', {
    timeout: 45000,
}, async t => {
    const replay = process.env.ASCOUT_EXPERIMENT_REPLAY;
    const facts = replay ? fs.readFileSync(replay, 'utf8').trimEnd().split('\n').map(JSON.parse)
        .filter(event => event.branch_id === 'candidate-9' && event.message === 'action_finished'
            && event.result?.tool_name === 'bash').map(event => ({action_id: event.action_id, result: event.result,
            arguments: event.result.arguments, tool_name: 'bash', status: event.status}))
        : [
            ['experiment-setup', 'printf fixture > fixture.py', ''],
            ['experiment-change', 'printf assertion >> fixture.py', ''],
            ['experiment-check', 'python tests/runtests.py auth', 'Ran 1 test. FAIL: expected 3, got 2.'],
        ].map(([action_id, command, text], index) => ({action_id, tool_name: 'bash', arguments: {command},
            status: index === 2 ? 'failed' : 'succeeded',
            result: {content: [{type: 'text', text}], details: {exitCode: index === 2 ? 1 : 0}}}));
    assert.equal(facts.length, 3);
    const expected = 'Reference\n' + facts.map(({arguments: args, result}) =>
        `Command:\n${args.command}\nOutput:\n${result.content[0].text}`).join('\n\n');
    let candidateDone = false, seen = 0;
    const {rows, done, shutdown} = await fixture(t, async (messages, model) => {
        const id = lastTool(messages)?.tool_call_id?.split('|')[0];
        if (model === 'candidate') {
            const next = id ? facts.findIndex(fact => fact.action_id === id) + 1 : 0;
            if (facts[next]) return tool(facts[next].action_id, 'bash', {command: 'true'});
            candidateDone = true;
            return {content: 'Candidate done'};
        }
        if (!id) {
            await waitFor(() => candidateDone, 'recorded candidate calls finished');
            return tool('experiment-authority-read', 'read', {path: 'value.txt'});
        }
        const notices = messages.filter(message => message.role === 'user').map(message =>
            typeof message.content === 'string' ? message.content : message.content.map(part => part.text).join('\n'))
            .filter(content => content.startsWith('Reference\n'));
        assert.deepEqual(notices, [expected]);
        ++seen;
        if (id === 'experiment-authority-read') return tool('experiment-authority-follow', 'read', {path: 'value.txt'});
        assert.equal(id, 'experiment-authority-follow');
        return {content: 'Authority done'};
    }, (root, write) => {
        const manifest = modelPolicy(root, write);
        // Replay the original tool facts at the Policy boundary. The carrier calls execute only true.
        fs.appendFileSync(join(root, 'policy', 'decisions.py'), `

def _replay_context(context):
    import json
    facts = {fact['action_id']: fact for fact in json.loads(${JSON.stringify(JSON.stringify(facts))})}
    entries = [{**entry, **facts.get(entry.get('action_id'), {})} for entry in context.get('candidate_results', [])]
    return {**context, 'candidate_results': entries}

def match_replay(data, *, policy_config, capabilities):
    return match_proposal({**data, 'match_context': _replay_context(data['match_context'])},
                          policy_config=policy_config, capabilities=capabilities)

def dispose_replay(data, *, policy_config, capabilities):
    return dispose({**data, 'context': _replay_context(data['context'])},
                   policy_config=policy_config, capabilities=capabilities)

def feasibility_initial_replay(data, *, policy_config, capabilities):
    return data['state']['steps_completed'] == 0

def extent_replay(data, *, policy_config, capabilities):
    return 'continue'
`);
        fs.writeFileSync(manifest, withAdmissionCheck(fs.readFileSync(manifest, 'utf8')
            .replaceAll('function: extent', 'function: extent_replay')
            .replaceAll('function: match_proposal', 'function: match_replay')
            .replaceAll('function: dispose', 'function: dispose_replay'), 'feasibility_initial_replay'));
        return manifest;
    }, {modelIds: ['agent', 'candidate']});
    assert.equal(done.status, 'succeeded');
    assert.equal(seen, 2);
    const finalId = facts.at(-1).action_id;
    const events = rows();
    const delivered = events.filter(event => event.part?.results?.some(result => result.id === finalId
        && result.notification === expected));
    assert.equal(delivered.length, 1);
    assert.equal(delivered[0].branch_id, events.find(event => event.message === 'action_finished' && event.action_id === finalId).branch_id);
    await shutdown();
});

for (const admit of [false, true]) test(`Yield batches results before ${admit ? 'a fresh' : 'a locally denied'} model opportunity`, {timeout: 45000}, async t => {
    let candidateWaiting = false, exploring = false;
    let authorityAdvanced = false;
    const workspace = 'Additional message for reference: read other.txt';
    const stopped = 'STOPPED_CANDIDATE_RESULT';
    const last = 'TOOL_COMPLETED_AFTER_BOUNDARY';
    const first = 'YIELD_FIRST_COMPLETED';
    const second = 'YIELD_SECOND_COMPLETED';
    let authorityReferences, candidateReferences;
    const references = messages => messages.filter(message => message.role === 'user' &&
        JSON.stringify(message.content).includes('Additional message for reference:')).map(message =>
        typeof message.content === 'string' ? message.content : message.content.map(part => part.text).join('\n'));
    const log = root => fs.readFileSync(runPath(root, 'events.jsonl'), 'utf8').split('\n').slice(0, -1).map(JSON.parse);
    const {rows, done, root, shutdown} = await fixture(t, async (messages, model, root) => {
        const id = lastTool(messages)?.tool_call_id?.split('|')[0];
        if (model === 'candidate' && !id) {
            if (exploring) return {tool_calls: [
                ...tool('yield-stopped', 'read', {path: 'stopped.txt'}).tool_calls,
                {...tool('yield-stopped-shared', 'read', {path: 'other.txt'}).tool_calls[0], index: 1},
            ]};
            exploring = true;
            return {tool_calls: [
                ...tool('yield-shared', 'read', {path: 'value.txt', limit: 2}).tool_calls,
                {...tool('yield-novel', 'read', {path: 'other.txt'}).tool_calls[0], index: 1},
            ]};
        }
        if (model === 'candidate' && id?.startsWith('yield-stopped')) return {content: 'Stopped after gathering evidence'};
        if (model === 'candidate' && id === 'yield-authority-read') return {content: 'Fresh exploration'};
        if (model === 'candidate' && id === 'yield-authority-work') {
            const input = JSON.stringify(messages);
            assert.ok(input.includes(workspace) && input.includes(first) && input.includes(second), input);
            assert.ok(input.includes(stopped) && !input.includes(last), input);
            candidateReferences = references(messages);
            return {content: 'Fresh exploration'};
        }
        if (model === 'candidate' && !id.startsWith('yield-late')) {
            candidateWaiting = true;
            await waitFor(() => authorityAdvanced, 'Authority should continue after the initial Yield');
            return {tool_calls: [
                ...tool('yield-late-first', 'read', {path: 'late-first.txt'}).tool_calls,
                {...tool('yield-late-second', 'read', {path: 'late-second.txt'}).tool_calls[0], index: 1},
                {...tool('yield-late-tool', 'bash', {command: `cat '${join(root, 'candidate-read-fifo')}'`}).tool_calls[0], index: 2},
            ]};
        }
        if (model === 'candidate') {
            // Stay running so only the authority boundary can trigger the second Yield.
            await delay(6000, undefined, {ref: false});
            return {content: 'Candidate finished.'};
        }
        if (!id) {
            await waitFor(() => candidateWaiting, 'candidate should be waiting in its second inference');
            if (admit) await waitFor(() => log(root).some(event => event.message === 'turn_completed'
                && log(root).some(read => read.action_id === 'yield-stopped' && read.branch_id === event.branch_id)),
            'the second candidate already stopped');
            return tool('yield-authority-read', 'read', {path: 'value.txt', limit: 4});
        }
        const input = JSON.stringify(messages);
        if (id === 'yield-authority-read') {
            assert.ok(input.includes(workspace), input);
            assert.ok(!input.includes(first), input);
            assert.equal(input.includes(stopped), admit);
            authorityAdvanced = true;
            void waitFor(() => ['yield-late-first', 'yield-late-second', 'yield-authority-side'].every(id =>
                log(root).some(event => event.message === 'action_finished' && event.action_id === id)),
            'the parallel reads should finish before the slow authority tool')
                .then(() => fs.promises.writeFile(join(root, 'authority-read-fifo'), 'ready'));
            return {tool_calls: [
                ...tool('yield-authority-side', 'read', {path: 'value.txt'}).tool_calls,
                {...tool('yield-authority-work', 'bash', {command: `cat '${join(root, 'authority-read-fifo')}'`}).tool_calls[0], index: 1},
            ]};
        }
        assert.equal(input.split(workspace).length - 1, 1, input);
        assert.equal(input.split(first).length - 1, 1, input);
        assert.equal(input.split(second).length - 1, 1, input);
        if (id === 'yield-authority-work') {
            authorityReferences = references(messages);
            assert.doesNotMatch(input, new RegExp(last));
            await fs.promises.writeFile(join(root, 'candidate-read-fifo'), last);
            await waitFor(() => log(root).some(event => event.message === 'action_finished' && event.action_id === 'yield-late-tool'),
                'the in-flight candidate tool should return without cancellation');
            return tool('yield-authority-follow', 'read', {path: 'value.txt'});
        }
        assert.equal(input.split(last).length - 1, 1);
        if (id === 'yield-authority-follow') return tool('yield-authority-edit', 'write', {path: 'value.txt', content: 'edited after Yield'});
        assert.equal(id, 'yield-authority-edit');
        return {content: 'Authority finished.'};
    }, (root, write) => {
        execFileSync('mkfifo', [join(root, 'authority-read-fifo'), join(root, 'candidate-read-fifo')]);
        write('late-first.txt', first);
        write('late-second.txt', second);
        write('stopped.txt', stopped);
        const manifest = modelPolicy(root, write);
        const dir = join(root, 'policy');
        fs.appendFileSync(join(dir, 'decisions.py'), `

def feasibility_initial_only(data, *, policy_config, capabilities):
    return data['state']['steps_completed'] == 0

def feasibility_next_explore(data, *, policy_config, capabilities):
    return data['state']['steps_completed'] < 3

def extent_keep_running(data, *, policy_config, capabilities):
    return 'continue'
`);
        let config = fs.readFileSync(manifest, 'utf8').replaceAll('function: extent', 'function: extent_keep_running');
        if (admit) config = config.replaceAll('candidate_count: 1', 'candidate_count: 2');
        fs.writeFileSync(manifest, withAdmissionCheck(config, admit ? 'feasibility_next_explore' : 'feasibility_initial_only'));
        return manifest;
    }, {modelIds: ['agent', 'candidate']});
    assert.ok(authorityAdvanced);
    assert.equal(done.status, 'succeeded');
    const events = rows();
    const candidate = events.find(event => event.action_id === 'yield-novel' && event.message === 'action_finished').branch_id;
    const yields = events.filter(event => event.disposition === 'Yield' && event.branch_id === candidate);
    const [initial] = yields;
    const firstYield = events.find(event => event.part?.results.some(result => ['yield-novel', 'yield-stopped-shared'].includes(result.id)));
    const lateYield = yields.find(event => event.part.results.some(result => result.id === 'yield-late-first'));
    const nextYield = yields.find(event => event.part.results.some(result => result.id === 'yield-late-tool'));
    assert.deepEqual(initial.part.results, []);
    const completed = events.filter(event => event.message === 'action_finished'
        && ['yield-late-first', 'yield-late-second'].includes(event.action_id));
    assert.deepEqual(completed.map(event => event.status), ['succeeded', 'succeeded']);
    const boundary = events.slice(events.indexOf(completed[1]) + 1).find(event =>
        event.message === 'speculative_admission_request' && event.action_kind === 'model_inference'
            && event.branch_id === 'authority');
    assert.ok(boundary, 'the next Authority boundary must settle Yield before inference');
    assert.equal(events.filter(event => event.message === 'speculative_admission_request'
        && event.branch_id === 'authority' && event.action_id === boundary.action_id).length, 1);
    const milestones = [boundary, lateYield];
    if (admit) {
        assert.deepEqual(candidateReferences, authorityReferences);
        for (const reference of candidateReferences) assert.doesNotMatch(reference, /\[source:.*action:/);
        const chance = events.find(event => event.observation?.event === 'chance_created'
            && event.observation.parent_branch_id === 'authority' && event.observation.operation_id === boundary.action_id);
        assert.ok(chance, 'the batched Yield boundary admits a Chance');
        const fresh = events.find(event => event.message === 'candidate_created'
            && event.chance_id === chance.observation.chance_id && event.branch_id !== candidate);
        const started = events.find(event => event.message === 'action_started' && event.action_id === boundary.action_id
            && event.branch_id === 'authority');
        const fork = events.find(event => event.message === 'branch_started' && event.branch_id === fresh?.branch_id);
        assert.ok(fresh && fork && started, 'the new opportunity starts prediction and Authority');
        assert.ok(events.indexOf(lateYield) < events.indexOf(fresh)
            && events.indexOf(fresh) < events.indexOf(fork) && events.indexOf(lateYield) < events.indexOf(started));
        milestones.push(fresh, fork, started);
    }
    if (!admit) assert.equal(events.filter(event => event.message === 'candidate_created').length, 1);
    assert.ok(events.indexOf(firstYield) < events.indexOf(completed[0]));
    assert.ok(!events.some(event => event.part?.results.some(result => result.id === 'yield-shared')));
    const slow = events.find(event => event.message === 'action_finished' && event.action_id === 'yield-authority-work');
    const parallel = events.find(event => event.message === 'action_finished' && event.action_id === 'yield-authority-side');
    assert.ok(events.indexOf(parallel) < events.indexOf(slow));
    assert.ok(events.indexOf(completed[1]) < events.indexOf(slow));
    assert.ok(events.indexOf(slow) < events.indexOf(boundary));
    assert.ok(events.indexOf(boundary) < events.indexOf(lateYield));
    assert.equal(lateYield.part.results.length, 2);
    const edit = events.find(event => event.message === 'action_finished' && event.action_id === 'yield-authority-edit');
    assert.equal(edit?.status, 'succeeded');
    const inference = events.find(event => event.message === 'action_finished' && event.branch_id === 'authority'
        && event.action_id === boundary.action_id);
    assert.equal(inference?.result.tool_calls?.[0]?.id, 'yield-authority-follow');
    const completedLateTool = events.find(event => event.message === 'action_finished' && event.action_id === 'yield-late-tool');
    assert.equal(completedLateTool?.status, 'succeeded');
    assert.deepEqual(nextYield.part.results.map(result => result.id), ['yield-late-tool']);
    assert.ok(events.indexOf(lateYield) < events.indexOf(completedLateTool));
    assert.ok(events.indexOf(inference) < events.indexOf(nextYield) && events.indexOf(nextYield) < events.indexOf(edit));
    assert.equal(fs.readFileSync(runPath(root, 'workspace/value.txt'), 'utf8'), 'edited after Yield');
    const cleaned = events.findIndex(event => event.message === 'command_result' && event.branch_id === candidate
        && event.operation === 'cleanup' && event.status === 'applied');
    assert.ok(cleaned > events.indexOf(lateYield) && cleaned < events.findIndex(event => event.message === 'materialization_started'));
    assert.ok(!events.some(event => event.policy_error));
    milestones.push(parallel, slow);
    if (admit) {
        const stoppedRead = events.find(event => event.action_id === 'yield-stopped' && event.message === 'action_finished');
        const stoppedBranch = stoppedRead.branch_id;
        const stoppedTurn = events.find(event => event.branch_id === stoppedBranch && event.message === 'turn_completed');
        const delivered = events.find(event => event.branch_id === stoppedBranch
            && event.part?.results.some(result => result.id === 'yield-stopped'));
        assert.ok(events.indexOf(stoppedRead) < events.indexOf(stoppedTurn)
            && events.indexOf(stoppedTurn) < events.indexOf(delivered));
        const shared = events.flatMap(event => event.part?.results ?? []).filter(result =>
            ['yield-novel', 'yield-stopped-shared'].includes(result.id));
        assert.equal(shared.length, 1);
        milestones.push(stoppedTurn, delivered);
    }
    milestones.push(inference, completedLateTool, nextYield);
    t.diagnostic(milestones.filter(Boolean).sort((a, b) => events.indexOf(a) - events.indexOf(b))
        .map(event => `${events.indexOf(event)} ${event.action_id ?? event.branch_id} ${event.message ?? event.disposition}`).join(' → '));
    await shutdown();
});

test('Authority can finish a tool round while the original candidate is still inferring', {timeout: 45000}, async t => {
    const pending = Promise.withResolvers();
    let candidateStarted = false, candidateAborted = false;
    const {rows, shutdown} = await fixture(t, async (messages, model, root, _thinking, onAbort) => {
        const id = lastTool(messages)?.tool_call_id;
        if (model === 'candidate') {
            if (id) return {content: 'Candidate completed'};
            candidateStarted = true;
            onAbort(() => { candidateAborted = true; pending.resolve(); });
            await pending.promise;
            return tool('late-original-read', 'read', {path: 'other.txt'});
        }
        if (!id) {
            await waitFor(() => candidateStarted, 'candidate first inference should be running');
            return tool('first-authority-read', 'read', {path: 'value.txt'});
        }
        if (id === 'first-authority-read') {
            assert.equal(candidateAborted, false);
            pending.resolve();
            await waitFor(() => fs.readFileSync(runPath(root, 'events.jsonl'), 'utf8').split('\n').slice(0, -1)
                .map(JSON.parse).some(event => event.action_id === 'late-original-read' && event.message === 'action_finished'),
            'the original candidate should still execute its read');
            return tool('second-authority-read', 'read', {path: 'value.txt'});
        }
        assert.match(JSON.stringify(messages), /Additional message for reference: read other\.txt.*different/);
        return {content: 'Authority completed'};
    }, (root, write) => {
        const manifest = modelPolicy(root, write);
        fs.appendFileSync(join(root, 'policy', 'decisions.py'), `

def first_round_only(data, *, policy_config, capabilities):
    return data['state']['steps_completed'] == 0
`);
        fs.writeFileSync(manifest, withAdmissionCheck(fs.readFileSync(manifest, 'utf8'), 'first_round_only'));
        return manifest;
    }, {modelIds: ['agent', 'candidate']});
    const events = rows();
    assert.equal(candidateAborted, false);
    assert.ok(events.some(event => event.part?.results.some(result => result.id === 'late-original-read')));
    assert.ok(!events.some(event => event.disposition === 'Promote'));
    await shutdown();
});

for (const conflict of [false, true]) test(`draining Yield discards candidate edits (${conflict ? 'authority writes' : 'authority preserves file'})`, {timeout: 45000}, async t => {
    const command = root => `cd ${join(root, 'workspace')} && timeout 15 ./pytest drain > .pytest.log 2>&1 && cat .pytest.log`;
    const waitForEvent = (root, predicate, label) => waitFor(() => fs.readFileSync(runPath(root, 'events.jsonl'), 'utf8')
        .split('\n').slice(0, -1).map(JSON.parse).some(predicate), label);
    let fresh = false, parked;
    const {done, rows, root, requests, shutdown} = await fixture(t, async (messages, model, root) => {
        const id = lastTool(messages)?.tool_call_id?.split('|')[0];
        const input = JSON.stringify(messages);
        if (model === 'candidate') {
            if (!id) return tool('drain-read', 'read', {path: 'other.txt'});
            if (id === 'drain-read') return tool('drain-edit', 'write', {path: 'value.txt', content: 'candidate fix'});
            if (id === 'drain-edit') return {tool_calls: [
                ...tool('drain-verify', 'bash', {command: command(root)}).tool_calls,
                {...tool('drain-last-tool', 'read', {path: 'last.txt'}).tool_calls[0], index: 1},
            ]};
            assert.equal(id, 'drain-authority-read', 'draining candidate must park before another inference');
            fresh = true;
            return {content: 'Fresh exploration finished'};
        }
        assert.doesNotMatch(input, /Avoid duplicating commands already running in other candidates/);
        if (!id) {
            await waitForEvent(root, event => event.message === 'action_started' && event.action_id === 'drain-verify',
                'first candidate verification in flight');
            return tool('drain-authority-read', 'read', {path: 'value.txt'});
        }
        if (id === 'drain-authority-read') {
            await waitFor(() => fresh, 'fresh exploration while the old candidate drains');
            assert.doesNotMatch(input, /candidate fix|VERIFIED_DRAIN/);
            parked = waitForEvent(root, event => event.message === 'branch_suspended' && event.reason === 'extent_reached',
                'draining candidate parks after both tools').then(() => fs.writeFileSync(join(root, 'parked'), ''));
            void parked.catch(() => {});
            return tool('drain-authority-work', 'bash', {command: './settle'});
        }
        assert.equal(id, 'drain-authority-work');
        assert.doesNotMatch(input, /candidate fix|VERIFIED_DRAIN/);
        return {content: 'Authority finished'};
    }, (root, write) => {
        write('last.txt', 'last tool output');
        write('pytest', `#!/bin/sh\nwhile [ ! -f '${join(root, 'release')}' ]; do sleep .025; done\n`
            + 'grep -qx "candidate fix" value.txt || exit 1\necho VERIFIED_DRAIN\n', true);
        write('settle', '#!/bin/sh\n' + (conflict ? "printf 'authority update' > value.txt\n" : '')
            + `touch '${join(root, 'release')}'\nwhile [ ! -f '${join(root, 'parked')}' ]; do sleep .025; done\n`, true);
        const manifest = modelPolicy(root, write);
        fs.appendFileSync(join(root, 'policy', 'decisions.py'), `

def first_two_rounds(data, *, policy_config, capabilities):
    return data['state']['steps_completed'] < 2
`);
        fs.writeFileSync(manifest, withAdmissionCheck(fs.readFileSync(manifest, 'utf8'), 'first_two_rounds'));
        return manifest;
    }, {modelIds: ['agent', 'candidate']});
    await parked;
    assert.equal(done.branch_id, 'authority');
    const events = rows();
    const yielded = events.find(e => e.disposition === 'Yield' && e.part.results.some(result => result.id === 'drain-read'));
    assert.ok(yielded);
    const branch = yielded.branch_id;
    const freshBranch = events.find(e => e.message === 'candidate_created' && e.branch_id !== branch);
    const blocked = events.find(e => e.branch_id === branch && e.message === 'branch_suspended' && e.reason === 'extent_reached');
    assert.ok(freshBranch && blocked);
    assert.ok(!events.some(e => e.branch_id === branch && e.disposition === 'Salvage'));
    assert.ok(events.indexOf(yielded) < events.indexOf(freshBranch) && events.indexOf(freshBranch) < events.indexOf(blocked));
    for (const id of ['drain-verify', 'drain-last-tool']) {
        const finished = events.find(e => e.action_id === id && e.message === 'action_finished');
        assert.equal(finished?.status, 'succeeded');
        assert.ok(events.indexOf(finished) < events.indexOf(blocked));
    }
    assert.ok(!events.some(e => e.branch_id === branch && e.disposition === 'Promote'));
    assert.ok(events.some(e => e.branch_id === branch && e.operation === 'cleanup' && e.status === 'applied'));
    assert.ok(!requests.some(request => request.model === 'candidate' && request.toolId === 'drain-verify'));
    assert.equal(fs.readFileSync(runPath(root, 'workspace/value.txt'), 'utf8'), conflict ? 'authority update' : 'one\ntwo\nthree\nfour\n');
    await shutdown();
});

test('tool Proposal selects candidate inference settings and restores Authority on Promote', {timeout: 45000}, async t => {
    let authorityPrefix;
    let sawCandidate = false;
    let sawRestored = false;
    const guide = 'Only the speculative model should receive this guidance.';
    const {done, rows, root, requests, shutdown} = await fixture(t, (messages, model, _, thinking) => {
        const last = lastTool(messages);
        if (!last) {
            authorityPrefix = messages;
            return tool('verify', 'bash', {command: './pytest'});
        }
        if (model === 'candidate') {
            assert.equal(thinking, 'low');
            assert.deepEqual(messages.slice(0, authorityPrefix.length), authorityPrefix);
            assert.equal(messages.at(-2), last);
            assert.equal(last.content, 'All tests passed.');
            assert.deepEqual(messages.at(-1), {role: 'user', content: [{type: 'input_text', text: guide}]});
            sawCandidate = true;
            return tool('after-promotion', 'read', {path: 'result.txt'});
        }
        assert.equal(thinking, 'medium');
        assert.ok(!JSON.stringify(messages).includes(guide));
        assert.match(last.tool_call_id, /after-promotion/);
        sawRestored = true;
        return {content: 'done'};
    }, (root, write) => {
        write('result.txt', 'restored model');
        write('pytest', '#!/bin/sh\nsleep 1.5\necho "1 passed"\n', true);
        const manifest = modelPolicy(root, write, {fast: false, tools: true});
        const dir = join(root, 'policy');
        fs.appendFileSync(join(dir, 'decisions.py'), `

def predict_with_settings(data, *, policy_config, capabilities):
    prediction = predict(data, policy_config=policy_config, capabilities=capabilities)
    for proposal in prediction.get('proposals', []):
        proposal.update(model='fixture/candidate', thinking='low', candidate_guidance=${JSON.stringify(guide)})
    return prediction

def dispose_with_promotion(data, *, policy_config, capabilities):
    # Exercise model restoration under a policy that explicitly allows this promotion.
    return {'actions': [{'intent': 'Promote'}]} if data['resolution'] == 'accepted' else dispose(data, policy_config=policy_config, capabilities=capabilities)
`);
        const config = fs.readFileSync(manifest, 'utf8').replaceAll(/function: predict\b/g, 'function: predict_with_settings')
            .replaceAll('function: dispose', 'function: dispose_with_promotion')
            .replaceAll('max_steps: 12', 'max_steps: 1');
        fs.writeFileSync(manifest, config);
        return manifest;
    }, {modelIds: ['agent', 'candidate'], reasoning: true, responses: true});
    assert.ok(sawCandidate && sawRestored);
    assert.ok(!JSON.stringify(rows('session.jsonl')).includes(guide));
    assert.ok(rows().some(event => event.disposition === 'Promote' && event.branch_id === done.branch_id));
    assertSharedCacheKey(root, requests, ['authority', done.branch_id]);
    await shutdown();
});

for (const style of ['heredoc', 'sed']) test(`compound Bash promotes after a ${style} edit`, {timeout: 45000}, async t => {
    const pytest = process.env.ASCOUT_TEST_PYTEST;
    const python = pytest ? resolve(pytest, '../python') : 'python';
    try { execFileSync(python, ['-m', 'pytest', '--version']); }
    catch { t.skip('Local pytest is required. Set ASCOUT_TEST_PYTEST to its executable.'); return; }
    const prefix = style === 'heredoc'
        ? "python - <<'PY'\nfrom pathlib import Path\nfor name in ('a.py', 'b.py'):\n    Path(name).write_text('value = 2\\n')\nprint('EDIT_COMPLETE')\nPY"
        : "sed -i 's/= 1/= 2/' a.py\nsed -i 's/= 1/= 2/' b.py\necho EDIT_COMPLETE";
    const verification = `PYTEST_DISABLE_PLUGIN_AUTOLOAD=1 ${python} -m pytest -q -s -p no:cacheprovider test_values.py`;
    const command = prefix + '\n' + verification;
    let sawPrediction = false;
    const {done, rows, root, shutdown} = await fixture(t, messages => {
        const last = lastTool(messages);
        if (!last) return tool('compound', 'bash', {command, timeout: 10});
        if (last.tool_call_id.startsWith('candidate-read')) {
            assert.match(last.content, /value = 2/);
            return {content: 'done'};
        }
        assert.match(last.content, /^EDIT_COMPLETE\n/);
        if (last.content.includes('All tests passed.')) {
            sawPrediction = true;
            return tool('candidate-read', 'bash', {command: 'echo PROBE; ./pytest'});
        }
        return {content: 'done'};
    }, (root, write) => {
        write('a.py', 'value = 1\n');
        write('b.py', 'value = 1\n');
        write('pytest', '#!/bin/sh\ncat a.py\n', true);
        write('test_values.py', 'import time\nimport a, b\ndef test_edited():\n    time.sleep(1.5)\n    assert a.value == b.value == 2\n');
        const manifest = modelPolicy(root, write, {fast: false, tools: true});
        fs.appendFileSync(join(root, 'policy', 'decisions.py'), `\ndef dispose_split(data, *, policy_config, capabilities):\n    if data['resolution'] == 'accepted':\n        return {'actions': [{'intent': 'Promote'}]}\n    return {'actions': []}\n`);
        fs.writeFileSync(manifest, fs.readFileSync(manifest, 'utf8').replaceAll('function: dispose', 'function: dispose_split')
            .replaceAll('max_steps: 12', 'max_steps: 1'));
        return manifest;
    }, {modelIds: ['agent', 'candidate']});
    assert.ok(sawPrediction);
    const events = rows();
    assert.ok(events.some(event => event.disposition === 'Promote' && event.branch_id === done.branch_id));
    const finished = events.find(event => event.message === 'action_finished' && event.action_id === 'compound');
    assert.equal(finished.result.arguments.command, verification);
    assert.equal(finished.result.details.exitCode, 0);
    assert.match(finished.result.content[0].text, /^EDIT_COMPLETE\n[\s\S]*1 passed/);
    const probe = events.find(event => event.message === 'action_finished' && event.action_id === 'candidate-read');
    assert.equal(probe.branch_id, done.branch_id);
    assert.equal(probe.result.arguments.command, 'echo PROBE; ./pytest');
    assert.match(probe.result.content[0].text, /^PROBE\nvalue = 2/);
    const runtimeRequests = id => events.filter(event => event.phase === 'runtime_request' && event.action_id === id);
    assert.equal(runtimeRequests('compound').length, 2);
    assert.equal(runtimeRequests('candidate-read').length, 1);
    const entries = rows('session.jsonl');
    const transcript = entries.find(entry => entry.message?.toolCallId === 'compound').message;
    assert.deepEqual(transcript.details.subcommands.slice(1 + Number(style === 'sed') * 2), finished.result.details.subcommands ?? []);
    assert.ok(transcript.details.subcommands.some(record => record.command.includes(style === 'heredoc' ? 'python -' : 'sed -i')));
    for (const file of ['a.py', 'b.py']) {
        assert.equal(fs.readFileSync(runPath(root, `workspace/${file}`), 'utf8'), 'value = 2\n');
    }
    await shutdown();
});

test('compound Bash preserves short circuit and shell state', {timeout: 45000}, async t => {
    const commands = ["echo BEFORE; false && ./pytest", 'cd sub; ./pytest', 'export FOO=exported; ./pytest',
        'FOO=bare\n./pytest', 'set -e; false; ./pytest', "trap 'echo TRAP' EXIT; ./pytest", 'false; ./pytest'];
    const expected = [/^BEFORE\n[\s\S]*exited with code 1/, /^SUB\n$/, /^exported\n$/, /^unset\n$/,
        /exited with code 1/, /^unset\nTRAP\n$/, /^unset\n$/];
    const {rows, shutdown} = await fixture(t, messages => {
        const results = messages.filter(message => message.role === 'tool');
        for (const [index, result] of results.entries()) assert.match(result.content, expected[index]);
        if (results.length < commands.length) return tool(`guard-${results.length}`, 'bash', {command: commands[results.length]});
        return {content: 'done'};
    }, (root, write) => {
        fs.mkdirSync(join(root, 'workspace/sub'));
        write('sub/pytest', '#!/bin/sh\necho SUB\n', true);
        write('pytest', '#!/bin/sh\necho "${FOO-unset}"\n', true);
        return modelPolicy(root, write, {fast:false, tools:true});
    });
    const actions = rows().filter(event => event.message === 'action_finished' && /^guard-/.test(event.action_id));
    assert.deepEqual(actions.map(event => event.result.arguments.command), [...commands.slice(0, -1), ' ./pytest']);
    assert.deepEqual(actions.map(event => event.result.details.exitCode), [1, 0, 0, 0, 1, 0, 0]);
    const counts = commands.map((_, index) => rows().filter(event =>
        event.phase === 'runtime_request' && event.action_id === `guard-${index}`).length);
    assert.deepEqual(counts, [1, 1, 1, 1, 1, 1, 2]);
    assert.ok(rows().every(event => event.message !== 'speculative_admission_request' || event.action_id === 'guard-6'));
    await shutdown();
});

test('compound Bash shares one timeout across both segments', {timeout: 45000}, async t => {
    const command = `python -c 'import time; print("EDIT", flush=True); time.sleep(.6)'\n./pytest`;
    const {rows, shutdown} = await fixture(t, messages => {
        if (!lastTool(messages)) return tool('timed-split', 'bash', {command, timeout: 1});
        return {content: 'done'};
    }, (root, write) => {
        write('pytest', '#!/bin/sh\necho VERIFY\nsleep .6\necho UNREACHABLE\n', true);
        return modelPolicy(root, write, {fast:false, tools:true});
    });
    const result = rows().find(event => event.message === 'action_finished' && event.action_id === 'timed-split').result;
    assert.equal(result.arguments.command, './pytest');
    assert.equal(result.is_error, true);
    assert.match(result.content[0].text, /^EDIT\nVERIFY\n[\s\S]*timed out/i);
    assert.ok(!result.content[0].text.includes('UNREACHABLE'));
    await shutdown();
});

for (const accepted of [true, false]) test(`Salvage (${accepted ? 'accepted' : 'rejected'}) transfers a file and preserves the authority session`, {timeout: 45000}, async t => {
    const {done, rows, root, shutdown} = await fixture(t, messages => {
        const last = lastTool(messages);
        if (!last) return tool('verify', 'bash', {command: './pytest'});
        if (last.content === 'All tests passed.') {
            return tool('candidate-write', 'write', {path: 'selected.txt', content: 'candidate result'});
        }
        return {content: 'done'};
    }, (root, write) => {
        write('pytest', `#!/bin/bash\nsleep 1.2\n${accepted ? "echo '1 passed'" : "echo 'SyntaxError'; exit 1"}\n`, true);
        const manifest = modelPolicy(root, write, {fast: false, tools: true});
        const dir = join(root, 'policy');
        fs.appendFileSync(join(dir, 'decisions.py'), `

def extent_partial(data, *, policy_config, capabilities):
    # This synthetic policy stages a candidate write to exercise artifact transfer.
    return 'continue'

def match_partial(data, *, policy_config, capabilities):
    result = match_proposal(data, policy_config=policy_config, capabilities=capabilities)
    result['details'] = {'partial': True}
    return result

def dispose_partial(data, *, policy_config, capabilities):
    assert data['context']['match']['details']['partial'] is True
    assert data['branch']['proposal']['provenance']['extra']['phase'] == 'pre_edit'
    result = next(item for item in data['context']['candidate_results'] if item.get('tool_name') == 'write')
    action = {'intent': 'Salvage', 'results': [{'id': result['action_id'], 'notification': 'Selected artifact transferred.'}]}
    return {'actions': [action${!accepted ? ", {'intent': 'Discard'}" : ''}]}
`);
        const config = fs.readFileSync(join(dir, 'policy.yaml'), 'utf8')
            .replaceAll('function: extent', 'function: extent_partial')
            .replaceAll('function: match_proposal', 'function: match_partial').replaceAll('function: dispose', 'function: dispose_partial');
        fs.writeFileSync(join(dir, 'policy.yaml'), config);
        return join(dir, 'policy.yaml');
    });
    assert.equal(done.branch_id, 'authority');
    const events = rows();
    const disposition = events.find(e => e.disposition === 'Salvage');
    assert.ok(disposition, JSON.stringify(events.filter(e => e.disposition || e.policy_error)));
    const settlements = events.filter(e => e.message === 'observation').map(e => e.observation)
        .filter(e => e.event === 'settlement' && e.branch_id === disposition.branch_id);
    assert.deepEqual(settlements.map(({disposition, hit}) => ({disposition, hit})), [{disposition: 'Salvage', hit: accepted}]);
    assert.equal(fs.readFileSync(runPath(root, 'workspace/selected.txt'), 'utf8'), 'candidate result');
    assert.equal(rows('session.jsonl').filter(e => e.customType === 'notification' && e.content.includes('Selected artifact transferred.')).length, 1);
    await shutdown();
});

test('a single fast prediction admits remaining edits without a known check', {timeout: 45000}, async t => {
    let predictions = 0;
    const {rows, root, shutdown} = await fixture(t, async (messages, model, root) => {
        const id = lastTool(messages)?.tool_call_id?.split('|')[0];
        if (model === 'precheck') {
            predictions += 1;
            assert.match(JSON.stringify(messages), /authority.txt/);
            return {content: '{"simple_remaining":true}'};
        }
        if (!id) return tool('source', 'write', {path: 'authority.txt', content: 'first edit'});
        if (model === 'candidate') {
            if (id === 'source') return tool('remaining-edit', 'write', {path: 'candidate.txt', content: 'remaining work'});
            return {content: 'Candidate done'};
        }
        await waitFor(() => fs.readFileSync(runPath(root, 'events.jsonl'), 'utf8').split('\n').slice(0, -1)
            .map(JSON.parse).some(event => event.action_id === 'remaining-edit' && event.status === 'succeeded'),
            'fast candidate completed a real write');
        return {content: 'Authority done'};
    }, (root, write) => {
        const manifest = modelPolicy(root, write, {precheck: true});
        fs.appendFileSync(join(root, 'policy', 'decisions.py'), `

def after_first_edit(data, *, policy_config, capabilities):
    return data['state']['steps_completed'] == 1
`);
        fs.writeFileSync(manifest, withAdmissionCheck(fs.readFileSync(manifest, 'utf8'), 'after_first_edit')
            .replace('candidate_count: 1', 'candidate_count: 1\n        speculate_early_modify: true'));
        return manifest;
    }, {modelIds: ['agent', 'candidate', 'precheck']});
    assert.equal(predictions, 1);
    assert.ok(rows().some(event => event.action_id === 'remaining-edit' && event.branch_id !== 'authority'
        && event.status === 'succeeded'));
    assert.equal(fs.existsSync(join(root, 'workspace', 'candidate.txt')), false);
    await shutdown();
});

for (const scenario of ['matching write', 'different arguments', 'unsupported file transfer']) test(`partial tool batch with ${scenario}`, {timeout: 45000}, async t => {
    const args = {path: 'selected.txt', content: 'candidate value'};
    const exact = scenario !== 'different arguments';
    const reused = scenario === 'matching write';
    let continuation;
    const {done, rows, shutdown} = await fixture(t, async (messages, model, root) => {
        assert.equal(model, 'agent');
        const id = lastTool(messages)?.tool_call_id?.split('|')[0];
        if (id === 'after-batch') {
            assert.equal(lastTool(messages).content.trim(), exact ? args.content : 'authority value');
            return {content: 'Authority continued'};
        }
        if (id) {
            const results = messages.filter(message => message.role === 'tool');
            assert.deepEqual(results.map(message => message.tool_call_id.split('|')[0]), ['batch-write', 'batch-read']);
            assert.match(results[0].content, /selected\.txt/);
            assert.equal(results[1].content.trim(), 'different');
            continuation = true;
            return tool('after-batch', 'read', {path: args.path});
        }
        await waitFor(() => {
            const path = runPath(root, 'events.jsonl');
            return fs.existsSync(path) && fs.readFileSync(path, 'utf8').includes('"reason":"extent_reached"');
        }, 'candidate stops after the predicted write');
        return {tool_calls: [tool('batch-write', 'write', exact ? args : {...args, content: 'authority value'}).tool_calls[0],
            {...tool('batch-read', 'read', {path: 'other.txt'}).tool_calls[0], index: 1}]};
    }, (root, write) => {
        const manifest = modelPolicy(root, write, {fast: true, tools: false});
        if (scenario === 'unsupported file transfer') fs.symlinkSync('value.txt', join(root, 'workspace', args.path));
        const source = join(root, 'policy', 'decisions.py');
        fs.appendFileSync(source, `\ndef predict_batch_fixture(data, *, policy_config, capabilities):\n    chance = data['chance_context']\n    if chance.get('kind') not in ('model_inference', 'modelinference') or any(entry.get('role') in ('toolResult', 'tool') for entry in data.get('history', [])):\n        return {'abstain': True}\n    return {'generation': 'batch', 'proposals': [{'payload': {'kind': 'predicted_tool_calls', 'tool_calls': [{'name': 'write', 'arguments': ${JSON.stringify(args)}}]}}]}\n`);
        fs.writeFileSync(manifest, fs.readFileSync(manifest, 'utf8').replaceAll(/function: predict(?:_from_history)?\b/g, 'function: predict_batch_fixture'));
        return manifest;
    });
    assert.ok(continuation);
    assert.equal(done.branch_id, 'authority');
    assert.ok(!rows().some(event => event.disposition === 'Promote'));
    const completed = rows().filter(event => event.message === 'action_finished' && event.status === 'succeeded');
    const executed = completed.filter(event => !event.evidence?.reused_tool_result);
    assert.equal(executed.filter(({result}) => result?.tool_name === 'write' && result.arguments.path === args.path).length, reused ? 1 : 2);
    assert.equal(executed.filter(({result}) => result?.tool_name === 'read' && result.arguments.path === 'other.txt').length, 1);
    const authorityWrite = completed.find(event => event.action_id === 'batch-write');
    assert.equal(authorityWrite.evidence?.reused_tool_result === true, reused);
    if (reused) {
        const candidateWrite = completed.find(event => event.action_id.startsWith('pred-'));
        assert.deepEqual(authorityWrite.result, candidateWrite.result);
    }
    assert.equal(rows().filter(event => event.disposition === 'Salvage' && event.accepted === true).length, reused ? 1 : 0);
    if (scenario === 'unsupported file transfer') assert.ok(rows().some(event => event.runtime_promote_error));
    assert.ok(rows().some(event => event.branch_id === 'authority' && event.action_id === 'after-batch' && event.status === 'succeeded'));
    await shutdown();
});

for (const scenario of ['success', 'test failure', 'multiple scopes', 'glob with preceding read']) test(`partial pytest batch with ${scenario}`, {timeout: 45000}, async t => {
    const failed = scenario === 'test failure';
    const multipleScopes = scenario === 'multiple scopes';
    const glob = scenario === 'glob with preceding read';
    const pytest = process.env.ASCOUT_TEST_PYTEST ?? 'pytest';
    try {
        execFileSync(pytest, ['--version']);
    } catch (error) {
        if (process.env.ASCOUT_TEST_PYTEST || error.code !== 'ENOENT') throw error;
        t.skip('Local pytest is required. Set ASCOUT_TEST_PYTEST to its executable.');
        return;
    }
    const a = {command: `${pytest} -q -s -p no:cacheprovider test_a.py`};
    const predicted = glob ? {command: `${pytest} -q -s -p no:cacheprovider test_a*.py`} : a;
    const target = glob ? {command: `${pytest} -p no:cacheprovider -s -q test_a.py::test_write_report`} : a;
    const b = {command: `${pytest} -q -s -p no:cacheprovider test_b.py`};
    const {done, rows, root, shutdown} = await fixture(t, async (messages, _model, root) => {
        const results = messages.filter(message => message.role === 'tool');
        if (results.length) {
            assert.deepEqual(results.map(message => message.tool_call_id.split('|')[0]), glob ? ['read', 'pytest-a'] : ['pytest-a', 'pytest-b']);
            assert.match(results[Number(glob)].content, failed ? /REPORT_WRITTEN[\s\S]*1 failed/ : /REPORT_WRITTEN[\s\S]*1 passed/);
            if (glob) assert.equal(results[0].content, 'old');
            else assert.match(results[1].content, /REPORT_READ[\s\S]*1 passed/);
            return {content: 'Both tests finished'};
        }
        await waitFor(() => {
            const path = runPath(root, 'events.jsonl');
            return fs.existsSync(path) && fs.readFileSync(path, 'utf8').includes('"reason":"extent_reached"');
        }, 'candidate stops after pytest A');
        if (glob) return {tool_calls: [tool('read', 'read', {path: 'value.txt'}).tool_calls[0],
            {...tool('pytest-a', 'bash', target).tool_calls[0], index: 1}]};
        return {tool_calls: [tool('pytest-a', 'bash', target).tool_calls[0],
            {...tool('pytest-b', 'bash', b).tool_calls[0], index: 1}]};
    }, (root, write) => {
        const manifest = modelPolicy(root, write);
        write('value.txt', 'old');
        write('old.txt', 'old');
        if (multipleScopes) fs.mkdirSync(join(root, 'scratch'));
        write('test_a.py', `from pathlib import Path\n\ndef test_write_report():\n    report = Path('reports/result.txt')\n    report.parent.mkdir()\n    report.write_text('report')\n    Path('old.txt').unlink()\n    print('REPORT_WRITTEN')\n${failed ? '    assert False, "expected failure"\n' : ''}${!multipleScopes ? '' : `    Path(${JSON.stringify(join(root, 'scratch/proof'))}).write_text('second mount')\n`}`);
        write('test_b.py', `from pathlib import Path\nfrom time import sleep\n\ndef test_read_report():\n    report = Path('reports/result.txt')\n${!multipleScopes ? '' : `    second = Path(${JSON.stringify(join(root, 'scratch/proof'))})\n    for _ in range(200):\n        if second.exists():\n            break\n        sleep(.01)\n    assert second.read_text() == 'second mount'\n`}    assert report.read_text() == 'report'\n    assert not Path('old.txt').exists()\n    print('REPORT_READ')\n`);
        fs.appendFileSync(join(root, 'policy', 'decisions.py'), `\ndef predict_pytest_batch(data, *, policy_config, capabilities):\n    if data['chance_context'].get('kind') not in ('model_inference', 'modelinference') or any(entry.get('role') in ('toolResult', 'tool') for entry in data.get('history', [])):\n        return {'abstain': True}\n    return {'generation': 'batch', 'proposals': [{'provenance': {'label': '${glob ? 'active_post_edit_test' : 'fixture'}'}, 'payload': {'kind': 'predicted_tool_calls', 'tool_calls': [{'name': 'bash', 'arguments': ${JSON.stringify(predicted)}}]}}]}\n`);
        fs.writeFileSync(manifest, fs.readFileSync(manifest, 'utf8').replaceAll(/function: predict(?:_from_history)?\b/g, 'function: predict_pytest_batch'));
        return manifest;
    }, {allowPassthrough: false, extraIsolatedPaths: multipleScopes ? ['scratch'] : []});
    assert.equal(done.branch_id, 'authority');
    assert.equal(fs.readFileSync(join(root, 'workspace/reports/result.txt'), 'utf8'), 'report');
    assert.equal(fs.existsSync(join(root, 'workspace/old.txt')), false);
    const executed = rows().filter(event => event.message === 'action_finished' && !event.evidence?.reused_tool_result);
    assert.equal(executed.filter(event => event.result?.arguments?.command === predicted.command).length, 1);
    assert.equal(executed.filter(event => event.result?.arguments?.command === b.command).length, Number(!glob));
    if (glob) assert.ok(!executed.some(event => event.result?.arguments?.command === target.command));
    const result = rows().find(event => event.message === 'action_finished' && event.action_id === 'pytest-a');
    assert.equal(result.evidence?.reused_tool_result === true, true);
    assert.equal(result.status, failed ? 'failed' : 'succeeded');
    assert.equal(result.result.is_error, failed);
    const sourceResult = executed.find(event => event.result?.arguments?.command === predicted.command).result;
    assert.deepEqual(result.result, {...sourceResult, arguments: target});
    const accepted = rows().filter(event => event.disposition === 'Salvage' && event.accepted === true);
    assert.equal(accepted.length, 1);
    assert.deepEqual(accepted[0].outcome, {part: {scopes: ['workspace', 'tmp']}});
    assert.ok(!rows().some(event => event.disposition === 'Promote'));
    await shutdown();
});

for (const [scenario, candidateCalls, authorityCalls, expected] of [
    ['prefix', ['echo PREFIX'], ['echo PREFIX && echo TAIL'], ['PREFIX\nTAIL']],
    ['short circuit', ['false'], ['false && echo UNREACHABLE'], ['Command exited with code 1']],
    ['suffix', ['echo TAIL'], ['echo PREFIX && echo TAIL'], ['PREFIX\nTAIL']],
    ['failed remainder', ['echo TAIL'], ['false && echo TAIL'], ['Command exited with code 1']],
    ['batch', ['echo ONE', 'echo TWO'], ['echo ONE', 'echo TWO', 'echo THREE', 'echo FOUR'], ['ONE', 'TWO', 'THREE', 'FOUR']],
]) test(`literal tool reuse ${scenario}`, {timeout: 45000}, async t => {
    const {rows, shutdown} = await fixture(t, async (messages, _model, root) => {
        const results = messages.filter(message => message.role === 'tool');
        if (results.length) {
            assert.deepEqual(results.map(result => result.content.trim()), expected);
            return {content: 'Authority completed'};
        }
        await waitFor(() => {
            const path = runPath(root, 'events.jsonl');
            return fs.existsSync(path) && fs.readFileSync(path, 'utf8').includes('"reason":"extent_reached"');
        }, 'candidate stops after the predicted commands');
        return {tool_calls: authorityCalls.map((command, index) => ({...tool(`literal-${index}`, 'bash', {command}).tool_calls[0], index}))};
    }, (root, write) => {
        const manifest = modelPolicy(root, write);
        const calls = candidateCalls.map(command => ({name: 'bash', arguments: {command}}));
        fs.appendFileSync(join(root, 'policy', 'decisions.py'), `

def predict_literal_fixture(data, *, policy_config, capabilities):
    if data['chance_context'].get('kind') not in ('model_inference', 'modelinference') or any(entry.get('role') in ('toolResult', 'tool') for entry in data.get('history', [])):
        return {'abstain': True}
    return {'generation': 'batch', 'proposals': [{'model': None, 'thinking': None, 'candidate_guidance': None,
        'payload': {'kind': 'predicted_tool_calls', 'tool_calls': ${JSON.stringify(calls)}}}]}
`);
        fs.writeFileSync(manifest, fs.readFileSync(manifest, 'utf8').replaceAll(/function: predict(?:_from_history)?\b/g, 'function: predict_literal_fixture'));
        return manifest;
    });
    const reused = rows().filter(event => event.branch_id === 'authority' && event.message === 'action_finished'
        && event.evidence?.reused_tool_result);
    assert.equal(reused.length, candidateCalls.length);
    if (['short circuit', 'failed remainder'].includes(scenario)) assert.equal(reused[0].status, 'failed');
    await shutdown();
});

test('concurrent verification requests execute once on the initial baseline', {timeout: 45000}, async t => {
    const first = './pytest first';
    const second = './pytest second';
    const baseline = './pytest independent';
    const retry = './pytest retry';
    const eventRows = root => fs.readFileSync(runPath(root, 'events.jsonl'), 'utf8')
        .split('\n').slice(0, -1).map(JSON.parse);
    const baselineProposal = event => event.observation?.event === 'proposal_added'
        && event.observation.environment_base === 'initial' && event.observation.allow_promote === false;
    let baselineBoundaries = 0;
    const {rows, root, shutdown} = await fixture(t, async (messages, model, root) => {
        const id = lastTool(messages)?.tool_call_id?.split('|')[0];
        if (model === 'candidate' && JSON.stringify(messages).includes('run baseline tests covering')) {
            assert.match(JSON.stringify(messages), /edit-source/);
            assert.doesNotMatch(JSON.stringify(messages.at(-1).content), /unmodified initial repository/);
            return id === 'independent-check' ? tool('baseline-retry', 'bash', {command: retry})
                : tool('independent-check', 'bash', {command: baseline});
        }
        if (!id) return tool('edit-source', 'write', {path: 'value.txt', content: 'edited'});
        if (id === 'edit-source') return {tool_calls: [
            ...tool('check-first', 'bash', {command: first}).tool_calls,
            {...tool('check-second', 'bash', {command: second}).tool_calls[0], index: 1},
        ]};
        if (id === 'check-second') {
            await waitFor(() => eventRows(root).some(baselineProposal),
                'baseline started during the edited authority turn');
            fs.writeFileSync(join(root, 'release-baseline'), '');
            return tool('check-isolation', 'bash', {command: 'test ! -e baseline-only && cat value.txt'});
        }
        if (id === 'check-isolation') {
            assert.equal(lastTool(messages).content.trim(), 'edited');
        }
        if (!JSON.stringify(messages).includes('Initial baseline verification')) {
            assert.ok(baselineBoundaries++ < 20, 'baseline verification must reach the Authority session');
            await delay(100);
            return tool(`await-baseline-${baselineBoundaries}`, 'read', {path: 'value.txt'});
        }
        const input = JSON.stringify(messages);
        assert.match(input, /Initial baseline verification:/);
        assert.match(input, /Exit code: 1/);
        assert.doesNotMatch(input, /Exit code: 2|BASELINE_COLLECTION_ERROR/);
        assert.match(input, /isolated unmodified initial-repository snapshot/);
        assert.match(input, /does not reflect your edits and does not touch your workspace/);
        assert.match(input, /Command: \.\/pytest retry/);
        assert.match(input, /BASELINE_STDOUT retry/);
        assert.match(input, /BASELINE_STDERR/);
        return {content: 'Baseline received'};
    }, (root, write) => {
        const manifest = modelPolicy(root, write, {fast: false, tools: true, baseline: true});
        write('pytest', `#!/bin/bash
if [[ $(<value.txt) == edited ]]; then
    for i in {1..200}; do
        if grep -qs '"environment_base":"initial"' ${JSON.stringify(join(root, 'runs'))}/*/events.jsonl; then
            break
        fi
        sleep .05
    done
    echo 'No tests collected'
    exit 5
fi
printf 'baseline side effect' > baseline-only
[[ $(<baseline-only) == 'baseline side effect' ]] || exit 8
for i in {1..200}; do
    [[ -f ${JSON.stringify(join(root, 'release-baseline'))} ]] && break
    sleep .05
done
if [[ $1 == independent ]]; then
    echo BASELINE_COLLECTION_ERROR >&2
    exit 2
fi
printf 'BASELINE_STDOUT %s\\n' "$1"
printf 'BASELINE_STDERR\\n' >&2
exit 1
`, true);
        return manifest;
    }, {modelIds: ['agent', 'candidate']});
    const events = rows();
    const proposals = events.filter(baselineProposal).map(event => event.observation);
    assert.equal(proposals.length, 1);
    const candidate = events.find(event => event.observation?.event === 'branch_created'
        && event.observation.chance_id === proposals[0].chance_id
        && `proposal-${event.observation.branch_id}` === proposals[0].proposal_id)?.observation.branch_id;
    assert.ok(candidate);
    assert.deepEqual(events.filter(event => event.message === 'action_finished' && event.branch_id === candidate
        && event.action_kind === 'tool_execution').map(event => event.result.details.exitCode), [2, 1]);
    assert.equal(events.some(event => event.branch_id === candidate && event.message === 'promoted'), false);
    assert.equal(fs.existsSync(join(root, 'workspace', 'baseline-only')), false);
    await shutdown();
});

for (const scenario of ['running', 'finished', 'failure', 'yield', 'salvage', 'changed', 'different-timeout', 'static-history']) {
    test(`post-edit verification ${scenario}`, {timeout: 45000}, async t => {
        const staticHistory = scenario === 'static-history';
        const salvage = scenario === 'salvage';
        const yielding = scenario === 'yield';
        const diverges = salvage || yielding || scenario === 'changed';
        const diagnostic = `DIAGNOSTIC_HEAD${'x'.repeat(16000)}DIAGNOSTIC_TAIL`;
        const running = scenario === 'running' || yielding;
        const fails = salvage || yielding || scenario === 'failure';
        const command = './pytest';
        const authorityModel = 'gpt-6.2-sol';
        const toolStarted = event => event.message === 'action_started' && event.action_id.startsWith('pred-candidate');
        const parked = event => event.message === 'branch_suspended' && event.reason === 'extent_reached';
        async function waitEvent(root, predicate, label) {
            let found;
            await waitFor(() => found = fs.readFileSync(runPath(root, 'events.jsonl'), 'utf8')
                .split('\n').slice(0, -1).map(JSON.parse).find(predicate), label);
            return found;
        }
        let continuation, predictedExecution, releasePolicy, policyStarted, runningRelease;
        const policyPending = new Promise(resolve => { releasePolicy = resolve; });
        const {done, rows, root, requests, shutdown} = await fixture(t, async (messages, model, root) => {
            if (model === 'precheck') {
                const prompt = messages.findLast(message => message.role === 'user').content;
                assert.match(JSON.stringify(prompt), /value\.txt/);
                policyStarted = true;
                await policyPending;
                return {content: JSON.stringify(command)};
            }
            const id = lastTool(messages)?.tool_call_id?.split('|')[0];
            if (model === 'candidate') return {content: 'No speculative work'};
            if (id?.startsWith('pred-')) {
                assert.equal(model, authorityModel);
                assert.equal(lastTool(messages).content, fails
                    ? 'POST_EDIT_RESULT\n\n\nCommand exited with code 1' : 'POST_EDIT_RESULT\n');
                assert.equal(messages.filter(message => message.role === 'tool' && message.content.includes('POST_EDIT_RESULT')).length, 1);
                assert.doesNotMatch(JSON.stringify(messages), /Additional message for reference:/);
                continuation = true;
                return {content: 'Candidate verification finished'};
            }
            if (!id) return tool('baseline', 'bash', {command});
            if (id === 'baseline') return tool('source-write', 'write', {path: 'value.txt', content: 'edited'});
            if (id === 'source-write') {
                if (!staticHistory) {
                    await waitFor(() => policyStarted, 'parallel Policy request');
                    releasePolicy();
                }
                predictedExecution = await waitEvent(root, toolStarted, 'predicted test overlaps Authority');
                if (scenario === 'running') {
                    // Release only after Authority submitted the same call and is waiting.
                    runningRelease = waitEvent(root, event => event.branch_id === predictedExecution.branch_id
                        && event.message === 'policy_audit' && JSON.stringify(event.audit).includes('waiting for matching candidate verification'),
                        'Authority waits for the running candidate verification')
                        .then(() => fs.writeFileSync(join(root, 'release-test'), ''));
                    runningRelease.catch(() => {});
                } else if (!yielding) {
                    await waitEvent(root, event => event.branch_id === predictedExecution.branch_id && parked(event),
                        'candidate parks after its verification');
                    assert.equal(continuation, undefined);
                }
                if (scenario === 'changed') return tool('authority-write', 'write', {path: 'value.txt', content: 'edited again'});
                if (salvage || yielding) return tool('authority-read', 'read', {path: 'other.txt'});
                return tool('authority-test', 'bash', {command, ...(scenario === 'different-timeout' ? {timeout: 8} : {})});
            }
            const input = JSON.stringify(messages);
            assert.doesNotMatch(input, /Candidate verification finished/);
            if (salvage) {
                const references = messages.filter(message => message.role === 'user')
                    .flatMap(message => typeof message.content === 'string' ? [message.content] : message.content.map(part => part.text))
                    .filter(text => text.includes('Additional message for reference:'));
                assert.equal(references.length, 1);
                assert.match(references[0], /bash \.\/pytest\nPOST_EDIT_RESULT\nDIAGNOSTIC_HEAD/);
                assert.match(references[0], /\n\.\.\. \[truncated \d+ chars\] \.\.\.\n/);
                assert.match(references[0], /DIAGNOSTIC_TAIL/);
            } else {
                assert.doesNotMatch(input, /Additional message for reference:|DIAGNOSTIC_HEAD/);
            }
            if (id === 'authority-write') {
                assert.doesNotMatch(input, /POST_EDIT_RESULT/);
                return tool('authority-test', 'bash', {command});
            }
            if (id === 'authority-test') {
                assert.equal(scenario, 'changed');
                assert.equal(lastTool(messages).content, 'UPDATED_RESULT\n');
            } else {
                assert.equal(id, 'authority-read');
                if (!salvage) assert.doesNotMatch(input, /POST_EDIT_RESULT/);
                if (yielding) fs.writeFileSync(join(root, 'release-test'), '');
            }
            return {content: 'Authority finished'};
        }, (root, write) => {
            const policy = modelPolicy(root, write, {precheck: !staticHistory});
            fs.appendFileSync(join(root, 'policy', 'decisions.py'), `

def after_source_edit_only(data, *, policy_config, capabilities):
    state = data['state']
    return state['steps_completed'] == 2
`);
            const config = withAdmissionCheck(fs.readFileSync(policy, 'utf8'), 'after_source_edit_only');
            fs.writeFileSync(policy, staticHistory ? config.replaceAll('function: predict\n', 'function: predict_from_history\n') : config);
            write('pytest', `#!/bin/sh\ncat value.txt >> '${join(root, 'test-executions')}'; echo >> '${join(root, 'test-executions')}'\n`
                + 'case "$(cat value.txt)" in edited) ;; "edited again") echo UPDATED_RESULT; exit ;; *) echo BASELINE; exit ;; esac\n'
                + (running ? `while [ ! -f '${join(root, 'release-test')}' ]; do sleep 0.05; done\n` : '')
                + 'printf accepted > test-artifact\necho POST_EDIT_RESULT\n'
                + (salvage ? `echo ${diagnostic}\n` : '')
                + (fails ? 'exit 1\n' : ''), true);
            return policy;
        }, {authorityModel, modelIds: [authorityModel, 'candidate', 'precheck'], responses: true});
        await runningRelease;
        const events = rows();
        const execution = events.find(toolStarted);
        assert.ok(execution);
        const candidate = execution.branch_id;
        const runs = fs.readFileSync(join(root, 'test-executions'), 'utf8').split('\n')
            .filter(line => line.startsWith('edited'));
        assert.deepEqual(runs, scenario === 'changed' ? ['edited', 'edited again'] : ['edited']);
        const candidateDispositions = events.filter(e => e.branch_id === candidate && e.disposition);
        if (diverges) {
            assert.equal(done.branch_id, 'authority');
            assert.ok(candidateDispositions.every(e => !['Yield', 'Promote'].includes(e.disposition)));
            const salvaged = candidateDispositions.filter(e => e.disposition === 'Salvage');
            assert.equal(salvaged.length, Number(salvage));
            if (salvage) {
                assert.deepEqual(salvaged[0].part.results.map(({id, files}) => ({id, files})),
                    [{id: execution.action_id, files: []}]);
                assert.equal(fs.existsSync(join(root, 'workspace', 'test-artifact')), false);
            }
            assert.equal(requests.filter(request => request.toolId === execution.action_id).length, 0);
        } else {
            const finished = events.find(e => e.message === 'action_finished' && e.action_id === execution.action_id);
            const promoted = candidateDispositions.find(e => e.disposition === 'Promote');
            assert.ok(finished && promoted && events.indexOf(finished) < events.indexOf(promoted));
            assert.equal(continuation, true);
            assert.equal(done.branch_id, candidate);
            assert.equal(fs.readFileSync(join(root, 'workspace', 'test-artifact'), 'utf8'), 'accepted');
            assert.ok(!events.some(e => e.message === 'action_started' && e.action_id.startsWith('authority-test')));
            const session = rows('session.jsonl');
            const call = session.find(e => e.message?.content?.some?.(p => p.id === execution.action_id));
            const result = session.find(e => e.message?.toolCallId === execution.action_id);
            assert.equal(result.parentId, call.id);
            assert.equal(requests.filter(request => request.toolId === execution.action_id).length, 1);
        }
        assertSharedCacheKey(root, requests.filter(request => request.model !== 'precheck'),
            diverges ? ['authority'] : ['authority', candidate]);
        await shutdown();
    });
}
