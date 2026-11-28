import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { once } from 'node:events';
import fs from 'node:fs';
import http from 'node:http';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { test } from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';

async function listen(server) {
    await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
    return server.address().port;
}
async function freePort() {
    const server = http.createServer();
    const port = await listen(server);
    await new Promise(resolve => server.close(resolve));
    return port;
}

test('normal CLI resumes finished Pi history with a fresh workspace and selectable Policy', {timeout: 90000}, async t => {
    const root = fs.mkdtempSync('/tmp/as-resume-');
    console.log('evidence', root);
    for (const dir of ['home/.config/ascout', 'pi', 'policy/policy', 'policy/override', 'tmp', 'workspace']) fs.mkdirSync(`${root}/${dir}`, {recursive:true});
    fs.writeFileSync(`${root}/home/.config/ascout/config.toml`, `runs_dir = "${root}/runs"\npolicy_dir = "${root}/policy"\nlog_path = "${root}/system.log"\n`);
    const coding = fs.readFileSync('assets/policy/coding/policy.yaml', 'utf8')
        .replace(/^(?:requires|policy_model_grant):\n(?:  [^\n]+\n)+/gm, '')
        .replaceAll(/^      include: .*$/gm, '      include: []')
        .replaceAll('deepseek/deepseek-flash', 'local/fake');
    const policyFile = `${root}/policy/policy/policy.yaml`;
    const recorded = coding
        .replace(/^rebalance:\n(?:  [^\n]+\n)+/m, 'rebalance: false\n')
        .replace(/    effect:\n(?:      [^\n]+\n)+/g, '    effect: {tools: {read: allow}, default: block}\n')
        .replace(/    match:\n(?:      [^\n]+\n)+/g, '    match: {exact: tool_calls}\n')
        .replace(/    dispose:\n(?:      [^\n]+\n)+/g, '    dispose: promote_or_discard\n');
    fs.writeFileSync(policyFile, recorded);
    fs.copyFileSync('assets/policy/coding/decisions.py', `${root}/policy/policy/decisions.py`);
    const override = coding.replace(/(name: bash_verification\n    admit:\n      include: )\[\]/, '$1[{kind: tool, name: bash, max_depth: 1}]')
        .replace('function: verify_command', 'function: allow')
        .replaceAll('function: predict\n', 'function: predict_output\n')
        .replaceAll('function: launch', 'function: allow')
        .replaceAll('function: match_proposal', 'function: never_match');
    fs.writeFileSync(`${root}/policy/override/policy.yaml`, override);
    fs.writeFileSync(`${root}/policy/override/decisions.py`,
        fs.readFileSync(`${root}/policy/policy/decisions.py`, 'utf8') + `

def allow(data, *, policy_config, capabilities):
    return True

def predict_output(data, *, policy_config, capabilities):
    return {'proposals': [{'payload': 'predicted result'}], 'generation': 'batch'}

def never_match(data, *, policy_config, capabilities):
    return {'verdict': 'incompatible'}
`);
    const requests = [], sessionIds = [];
    const fake = http.createServer(async (req, res) => {
        let body = '';
        for await (const chunk of req) body += chunk;
        requests.push(JSON.parse(body));
        sessionIds.push(req.headers.session_id);
        fs.appendFileSync(`${root}/requests.jsonl`, `${body}\n`);
        res.writeHead(200, {'content-type':'text/event-stream'});
        const send = event => res.write(`data: ${JSON.stringify(event)}\n\n`);
        const id = `resp_${requests.length}`;
        const input = requests.at(-1).input;
        const user = input.findLast(message => message.role === 'user');
        const isPrompt = input.at(-1) === user;
        const tool = isPrompt && ({
            'first prompt': ['original-tool', 'printf old-tool-output'],
            'second prompt': ['current-tool', 'cat changed.txt'],
            'third prompt': ['speculative-tool', 'sleep 1; printf actual-result'],
        })[user?.content?.[0]?.text ?? user?.content];
        const item = tool
            ? {type:'function_call', id:`fc_${id}`, call_id:tool[0], name:'bash',
                arguments:JSON.stringify({command:tool[1]}), status:'completed'}
            : {type:'message', id:`msg_${id}`, role:'assistant', status:'completed',
                content:[{type:'output_text', text:requests.length === 2 ? 'saved answer' : 'follow-up answer', annotations:[]}]};
        send({type:'response.created', response:{id}});
        send({type:'response.output_item.added', output_index:0, item});
        const complete = () => {
            send({type:'response.output_item.done', output_index:0, item});
            send({type:'response.completed', response:{id, status:'completed'}});
            res.end();
        };
        complete();
    });
    const fakePort = await listen(fake);
    t.after(() => {fake.closeAllConnections(); fake.close();});
    const modelFile = `${root}/additional.json`;
    fs.writeFileSync(modelFile, JSON.stringify({providers:{local:{baseUrl:`http://127.0.0.1:${fakePort}/v1`,api:'openai-responses',apiKey:'fake',compat:{sessionAffinityFormat:'openai'},models:[{id:'fake',reasoning:false,input:['text'],contextWindow:32768,maxTokens:256,cost:{input:0,output:0,cacheRead:0,cacheWrite:0}}]}}}));
    fs.writeFileSync(`${root}/runtime.json`, JSON.stringify({backend:'nle',control_address:`127.0.0.1:${await freePort()}`,adapter_instance:'fixture',python:resolve('../.venv-nle/bin/python'),bridge:resolve('examples/nle-runtime-bridge.py'),guidebook:resolve('examples/nle/Guidebook.txt'),seed:7,filesystem:{state_directory:`${root}/fs`,isolated_paths:[`${root}/runs`, `${root}/workspace`],passthrough_rw:[root]}}));
    const web = `http://127.0.0.1:${await freePort()}`;
    const children = [];
    t.after(() => {for (const child of children) if (child.exitCode === null && child.signalCode === null) child.kill('SIGKILL');});
    // The commands_listed Ledger record proves the controller handled earlier Pi frames.
    const gatedEntry = `${root}/hold-history.mjs`;
    const releaseHistory = `${root}/release-history`;
    const historyBarrier = 'fixture-hold-history';
    fs.writeFileSync(gatedEntry, `
        import { existsSync } from 'node:fs';
        import { setTimeout as delay } from 'node:timers/promises';
        import { AscProxy } from ${JSON.stringify(pathToFileURL(resolve('instrumentation/pi/asc-proxy.ts')).href)};
        const send = AscProxy.prototype.send;
        let held = false;
        AscProxy.prototype.send = async function(wire) {
            if (!held && wire.kind === 'message' && wire.payload.message === 'session_history') {
                held = true;
                await send.call(this, {kind:'message', payload:{source:'agent_adapter', message:'commands_listed',
                    branch_id:wire.payload.branch_id, request_id:${JSON.stringify(historyBarrier)}, commands:[]}});
                while (!existsSync(${JSON.stringify(releaseHistory)})) await delay(20);
            }
            return send.call(this, wire);
        };
        await import(${JSON.stringify(pathToFileURL(resolve('instrumentation/pi/main.ts')).href)});
    `);
    function start(runId, holdHistory = false, policy) {
        const entry = holdHistory ? {ASCOUT_AGENT_ENTRY:gatedEntry} : {};
        const child = spawn('target/debug/ascout-control-plane', [resolve(process.env.ASCOUT_TEST_PI_ROOT ?? '../pi'), '--web', web.slice(7), ...(runId ? ['--resume', runId, ...(policy ? ['--policy', policy] : [])] : ['--cwd', `${root}/workspace`, '--policy', 'policy', '--model', 'local/fake', '--models', modelFile])], {
            env:{...process.env, ...entry, PI_OFFLINE:'1', HOME:`${root}/home`, TMPDIR:`${root}/tmp`, PI_CODING_AGENT_DIR:`${root}/pi`, ASCOUT_RUNTIME_CONFIG:`${root}/runtime.json`}, stdio:['ignore','ignore','pipe'],
        });
        child.log = '';
        child.stderr.on('data', chunk => {child.log += chunk; fs.appendFileSync(`${root}/cli.log`, chunk);});
        children.push(child);
        return child;
    }
    async function wait(child, predicate, label) {
        for (let i = 0; i < 750; i++) {
            assert.equal(child.exitCode, null, child.log);
            if (await predicate()) return;
            await delay(20);
        }
        assert.fail(`${label}: ${root}`);
    }
    function post(action, prompt) {
        return fetch(`${web}/api/request`, {method:'POST',headers:{origin:web,'content-type':'application/json'},body:JSON.stringify({action,prompt})}).then(response => assert.equal(response.status, 202));
    }
    const inputStatus = async () => (await fetch(`${web}/api/input-status`)).json();
    async function ready(child) {
        await wait(child, async () => {
            try {return (await inputStatus()).ready;}
            catch {return false;}
        }, 'input ready');
    }
    async function currentAuthority() {
        const state = await (await fetch(`${web}/api/observation/state-event-set`)).json();
        const authority = state.events.findLast(event => event.event === 'authority_changed');
        assert.ok(authority, 'public state identifies the current authority');
        return authority.branch_id;
    }
    async function shutdown(child) {
        const exited = once(child, 'exit');
        await post('shutdown');
        assert.deepEqual(await exited, [0, null], child.log);
    }
    let child = start();
    await ready(child);
    const [runId] = fs.readdirSync(`${root}/runs`);
    const run = `${root}/runs/${runId}`;
    const events = () => fs.readFileSync(`${run}/events.jsonl`, 'utf8').trim().split('\n').map(JSON.parse);
    const count = message => events().filter(event => event.message === message).length;
    const history = () => fs.readFileSync(`${run}/session.jsonl`, 'utf8');
    await post('prompt', 'first prompt');
    await wait(child, () => count('task_completed') === 1, 'first task completed');
    await shutdown(child);
    const readPolicy = () => JSON.parse(fs.readFileSync(`${run}/policy.json`, 'utf8'));
    const originalPolicy = readPolicy();
    assert.deepEqual(Object.keys(originalPolicy).sort(), ['dispose_modes', 'effects', 'exact_matches', 'launch_modes', 'name', 'parameters', 'predict_defaults', 'rebalance_disabled', 'source']);
    assert.deepEqual(originalPolicy.dispose_modes, {model_explore:'promote_or_discard', bash_verification:'promote_or_discard'});
    assert.equal(originalPolicy.predict_defaults.model_explore.model, 'local/fake');
    assert.equal(originalPolicy.predict_defaults.bash_verification.thinking, 'low');
    assert.deepEqual(originalPolicy.effects.model_explore, {tools:{read:'allow'}, default:'block', custom:false});
    assert.deepEqual(originalPolicy.exact_matches, {model_explore:'tool_calls', bash_verification:'tool_calls'});
    assert.equal(originalPolicy.rebalance_disabled, true);
    assert.deepEqual(originalPolicy.launch_modes, {model_explore: 'eager', bash_verification: 'eager'});
    assert.equal(originalPolicy.name, 'policy');
    assert.deepEqual(originalPolicy.parameters.select, {max_active_candidates: 6, order: 'shallowest_first'});
    fs.writeFileSync(policyFile, coding.replace('max_active_candidates: 6', 'max_active_candidates: 1\n  order: fifo')
        .replaceAll('launch: eager', 'launch: lazy').replaceAll('thinking: "low"', 'thinking: "high"'));
    fs.writeFileSync(`${root}/workspace/changed.txt`, 'workspace changed after shutdown');
    const original = history();
    const originalFile = fs.realpathSync(`${run}/session.jsonl`);
    const rootSessionId = JSON.parse(original.split('\n')[0]).id;
    assert.match(original, /old-tool-output/);
    // Simulate legacy records with only final-tree bindings and a native session link.
    const ledgerPath = `${run}/events.jsonl`;
    const historicalLedger = fs.readFileSync(ledgerPath);
    fs.writeFileSync(ledgerPath, events().filter(event => event.message !== 'agent_released').map(event => {
        if (event.message === 'session_file') delete event.workspace_path;
        return JSON.stringify(event);
    }).join('\n') + '\n');
    child = start(runId, true);
    await wait(child, () => events().some(event => event.request_id === historyBarrier), 'Pi history held');
    const reopenedBranch = await currentAuthority();
    const conversationFor = async branch => (await fetch(`${web}/api/branches/${branch}/conversation`)).json();
    assert.deepEqual((await conversationFor(reopenedBranch)).inherited, [], 'current authority history is held');
    assert.equal((await inputStatus()).ready, false, 'input stays closed while inherited history is held');
    fs.writeFileSync(releaseHistory, '');
    await ready(child);
    assert.equal(await currentAuthority(), reopenedBranch);
    const conversation = await conversationFor(reopenedBranch);
    const originalMessages = original.trim().split('\n').map(JSON.parse)
        .filter(entry => entry.type === 'message').map(entry => entry.message);
    assert.deepEqual(conversation.inherited, originalMessages);
    assert.match(JSON.stringify(conversation.inherited), /first prompt.*old-tool-output.*saved answer/s);
    const competing = start(runId);
    assert.deepEqual(await once(competing, 'exit'), [1, null]);
    assert.match(competing.log, /Cannot lock run/);
    assert.equal(requests.length, 2);
    assert.equal(history(), original);
    await shutdown(child);
    assert.equal(history(), original);
    assert.equal(fs.realpathSync(`${run}/session.jsonl`), originalFile);
    fs.writeFileSync(ledgerPath, historicalLedger);
    fs.unlinkSync(`${run}/session.jsonl`);
    fs.symlinkSync(`${root}/missing-compatibility-link`, `${run}/session.jsonl`);
    child = start(runId);
    await ready(child);
    assert.equal(fs.realpathSync(`${run}/session.jsonl`), originalFile);
    assert.equal(requests.length, 2);
    await post('prompt', 'second prompt');
    await wait(child, () => count('task_completed') === 2, 'second task completed');
    assert.deepEqual(readPolicy(), originalPolicy, 'reuse recorded parameters with current sources');
    assert.match(JSON.stringify(requests[2].input), /first prompt.*old-tool-output.*saved answer.*second prompt/s);
    assert.match(history(), /workspace changed after shutdown/);
    assert.equal(JSON.parse(history().split('\n')[0]).id, rootSessionId);
    await shutdown(child);

    child = start(runId, false, 'override');
    await ready(child);
    assert.equal(readPolicy().name, 'override');
    assert.notEqual(await currentAuthority(), reopenedBranch);
    await post('prompt', 'third prompt');
    await wait(child, () => count('task_completed') === 3, 'third task completed');
    const completed = events().findLast(event => event.message === 'task_completed');
    assert.ok(events().some(event => event.task_id === completed.task_id &&
        event.message === 'branch_started' && event.branch_id?.startsWith('candidate-')),
        'an overridden Policy can launch speculation after resume');
    const roots = events().filter(event => event.message === 'runtime_event' &&
        event.event.request_id === 'req-1' && event.event.payload.event === 'operation_finished')
        .map(event => event.event.environment_id);
    assert.equal(roots.length, 3);
    assert.equal(new Set(roots).size, roots.length, 'each opening establishes a fresh root');
    assert.deepEqual(new Set(requests.map(request => request.prompt_cache_key)), new Set([rootSessionId]));
    assert.deepEqual(new Set(sessionIds), new Set([rootSessionId]));
    await shutdown(child);
    const listed = spawnSync('target/debug/ascout-control-plane', ['runs'], {
        env: {...process.env, HOME: `${root}/home`}, encoding: 'utf8',
    });
    assert.equal(listed.status, 0, listed.stderr);
    assert.equal(listed.stdout.trim(), runId);
    assert.equal(events().filter(e => e.message === 'action_started' && e.action_id?.split('|')[0] === 'original-tool').length, 1);
    const requestCount = requests.length;
    const last = events().filter(event => event.message === 'task_completed').at(-1);
    const ledgerBeforeFailure = events();
    const release = ledgerBeforeFailure.find(event => event.message === 'agent_released' && event.task_id === last.task_id);
    assert.ok(release);
    const beforeFailure = history();
    const invalid = ledgerBeforeFailure.map(event => event === release ? {...event, session:{...event.session,file:`${root}/missing-authority`}} : event);
    fs.writeFileSync(ledgerPath, invalid.map(event => JSON.stringify(event)).join('\n') + '\n');
    child = start(runId);
    assert.deepEqual(await once(child, 'exit'), [1, null]);
    assert.match(child.log, /Pi session reference is unavailable/);
    assert.equal(history(), beforeFailure);
    assert.equal(requests.length, requestCount);
});
