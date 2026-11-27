import assert from 'node:assert/strict';
import { once } from 'node:events';
import fs from 'node:fs';
import http from 'node:http';
import { join, resolve } from 'node:path';
import { test } from 'node:test';
import { runPath, spawnControl } from './control-plane-fixture.mjs';

const guess = 'predicted result';
const decisions = {
    admit: {
        opportunity_pass: {file:'decisions.py', function:'opportunity_pass'},
        feasibility_pass: {file:'decisions.py', function:'feasibility_pass'},
    },
    ...Object.fromEntries(['select','rebalance','extent','predict','launch','effect','match','dispose']
        .map(name => [name, {file:'decisions.py', function:name, ...(name === 'match' ? {inputs:['outcome']} : {})}])),
};
const implementations = {
    opportunity_pass: "return data['op']['name'] == 'bash' and data['op']['authority']",
    feasibility_pass: 'return True',
    select: "return [chance['chance_id'] for chance in data['frontier_view']]",
    launch: 'return True',
    predict: `return {'generation':'batch','proposals':[{'payload':${JSON.stringify(guess)}}]}`,
    extent: "return 'continue'",
    effect: "return {'mode':'allow'}",
    rebalance: 'return []',
    match: "return {'verdict':'VERDICT'}",
    dispose: "return {'actions':[{'intent':'Promote'}]} if data['resolution'] == 'accepted' else {'actions':[{'intent':'Discard'}]}",
};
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

for (const scenario of ['hit','miss','bind']) test(`candidate environment ${scenario}`, {timeout:30000}, async t => {
    const bind = scenario === 'bind', hit = scenario === 'hit';
    const root = fs.mkdtempSync('/tmp/ascout-candidate-');
    for (const dir of ['workspace','pi','policy']) fs.mkdirSync(join(root, dir));
    fs.writeFileSync(join(root,'workspace/a.txt'), 'before\n');
    const score = hit ? 'compatible' : 'incompatible';
    fs.writeFileSync(join(root,'policy/decisions.py'), Object.entries(implementations)
        .map(([name, body]) => `def ${name}(data, *, policy_config, capabilities):\n    ${body.replace('VERDICT', score)}\n`).join('\n'));
    const policy = join(root,'policy/policy.yaml');
    fs.writeFileSync(policy, JSON.stringify({version:1, language:'python', files:['decisions.py'], fidelity:'Best-effort', decisions}));
    const requests = [];
    let failure;
    const fake = http.createServer(async (req,res) => {
        try {
            const body = JSON.parse(Buffer.concat(await Array.fromAsync(req)).toString());
            const result = body.messages.findLast(message => message.role === 'tool');
            requests.push(result?.content);
            const call = (id, name, args) => ({tool_calls:[{index:0,id,type:'function',function:{name,arguments:JSON.stringify(args)}}]});
            let delta = {content:'done'};
            if (!result) {
                delta = call('write-1', 'bash', {command: bind ? 'printf "after\\n" > a.txt; sleep 3; printf parent' : 'sleep 0.5; printf parent'});
            } else if (bind && result.content === guess) {
                await waitFor(e => e.message === 'action_started' && e.branch_id === 'authority' && e.action_kind === 'tool_execution');
                delta = call('candidate-read', 'read', {path:'a.txt'});
            }
            const chunk = (value, finish_reason) => ({id:'fixture', object:'chat.completion.chunk', created:0,
                model:body.model, choices:[{index:0,delta:value,finish_reason}]});
            res.writeHead(200, {'content-type':'text/event-stream'});
            res.end(`data: ${JSON.stringify(chunk(delta,null))}\n\ndata: ${JSON.stringify(chunk({},delta.tool_calls?'tool_calls':'stop'))}\n\ndata: [DONE]\n\n`);
        } catch (error) {
            failure = error;
            res.writeHead(500).end();
        }
    });
    const modelPort = await listen(fake);
    const [port,runtimePort] = await Promise.all([freePort(),freePort()]);
    const address = `127.0.0.1:${port}`;
    const models = join(root,'models.json'), runtime = join(root,'runtime.json');
    fs.writeFileSync(models, JSON.stringify({providers:{fixture:{baseUrl:`http://127.0.0.1:${modelPort}/v1`,api:'openai-completions',apiKey:'fake',
        models:[{id:'agent',reasoning:false,input:['text'],contextWindow:32768,maxTokens:256}]}}}));
    fs.writeFileSync(runtime, JSON.stringify({backend:'filesystem',control_address:`127.0.0.1:${runtimePort}`,adapter_instance:'candidate',
        filesystem:{state_directory:join(root,'fs'),isolated_paths:[join(root,'workspace')],passthrough_rw:[root]}}));
    const child = spawnControl(resolve('target/debug/ascout-control-plane'), [root,resolve(process.env.ASCOUT_TEST_PI_ROOT ?? '../pi'),policy,'--web',address,'--model','fixture/agent','--models',models,'--thinking','off'], {
        env:{...process.env, PI_CODING_AGENT_DIR:join(root,'pi'), ASCOUT_RUNTIME_CONFIG:runtime}, stdio:['ignore','pipe','pipe'],
    });
    let logs = '';
    for (const stream of [child.stdout,child.stderr]) stream.on('data', data => {logs += data;});
    const exit = once(child,'exit');
    const post = (action, extra = {}) => fetch(`http://${address}/api/request`, {method:'POST',
        headers:{origin:`http://${address}`,'content-type':'application/json'}, body:JSON.stringify({action,...extra})});
    t.after(async () => {
        fake.closeAllConnections(); fake.close();
        if (child.exitCode === null) {
            const timer = setTimeout(() => child.kill('SIGKILL'),3000);
            try {await post('shutdown');} catch {}
            await exit;
            clearTimeout(timer);
        }
        fs.rmSync(root,{recursive:true,force:true});
    });
    const events = () => {
        const path = runPath(root,'events.jsonl');
        return fs.existsSync(path) ? fs.readFileSync(path,'utf8').trim().split('\n').filter(Boolean).map(JSON.parse) : [];
    };
    async function waitFor(predicate) {
        for (let end = Date.now()+15000; Date.now()<end && child.exitCode === null;) {
            if (failure) throw failure;
            const event = events().find(predicate);
            if (event) return event;
            await new Promise(done => setTimeout(done,15));
        }
        const agentLog = runPath(root,'agent.log');
        assert.fail(`${root}\n${logs}\n${fs.existsSync(agentLog) ? fs.readFileSync(agentLog,'utf8') : ''}\n${JSON.stringify(events().slice(-18))}`);
    }
    await waitFor(e => e.message === 'branch_ready');
    assert.equal((await post('prompt',{prompt:'Inspect the workspace'})).status,202);
    const done = await waitFor(e => e.message === 'task_completed');
    assert.equal(done.status,'succeeded');
    const rows = events();
    const candidate = rows.find(e => e.message === 'candidate_created')?.branch_id;
    assert.ok(candidate);
    assert.ok(requests.includes(guess));
    const index = (branch, message, kind) => rows.findIndex(e => e.message === message && e.branch_id === branch && e.action_kind === kind);
    const model = index(candidate, 'action_started', 'model_inference');
    assert.ok(model >= 0);
    const operations = name => rows.findIndex(e => e.event?.payload?.operation?.operation === name);
    const mark = operations('filesystem_mark');
    const parentStart = index('authority', 'action_started', 'tool_execution');
    assert.ok(mark >= 0 && mark < parentStart);
    const branch = operations('branch_environment');
    if (bind) {
        const read = index(candidate, 'action_finished', 'tool_execution');
        const parentEnd = index('authority', 'action_finished', 'tool_execution');
        assert.ok(model < branch && branch < read && read < parentEnd);
        assert.match(JSON.stringify(rows[read].result), /before/);
    } else assert.equal(branch,-1);
    assert.equal(done.branch_id, hit ? candidate : 'authority');
    assert.equal(fs.readFileSync(runPath(root,'workspace/a.txt'),'utf8'), bind?'after\n':'before\n');
    assert.equal((await post('shutdown')).status,202);
    assert.equal((await exit)[0],0,logs);
});
