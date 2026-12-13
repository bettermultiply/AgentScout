import { controlApi, manageControl, readJsonl, tempRoot, testBinary } from './control-plane-fixture.mjs';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import fs from 'node:fs';
import http from 'node:http';
import { test } from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';

function fakeAnthropic(responder) {
    const server = http.createServer((req, res) => {
        let raw = '';
        req.on('data', c => { raw += c; });
        req.on('end', () => {
            if (req.method !== 'POST' || !req.url?.endsWith('/messages')) {
                res.writeHead(404).end();
                return;
            }
            const body = JSON.parse(raw);
            const text = responder(body);
            res.writeHead(200, { 'content-type': 'text/event-stream; charset=utf-8' });
            const send = (ev, data) => res.write(`event: ${ev}\ndata: ${JSON.stringify(data)}\n\n`);
            send('message_start', { type: 'message_start', message: { id: 'msg_1', type: 'message', role: 'assistant', model: body.model ?? 'deepseek-flash', content: [], stop_reason: null, usage: { input_tokens: 1, output_tokens: 0 } } });
            send('content_block_start', { type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } });
            send('content_block_delta', { type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text } });
            send('content_block_stop', { type: 'content_block_stop', index: 0 });
            send('message_delta', { type: 'message_delta', delta: { stop_reason: 'end_turn' }, usage: { output_tokens: 1 } });
            send('message_stop', { type: 'message_stop' });
            res.end();
        });
    });
    return new Promise((resolve, reject) => server.listen(0, '127.0.0.1', () => {
        resolve({ baseUrl: `http://127.0.0.1:${server.address().port}`, close: () => new Promise(done => server.close(done)) });
    }).on('error', reject));
}

test('dsh runs and resumes natively without legacy files', { timeout: 90000 }, async t => {
    const root = tempRoot('as-dsh-resume-');
    const controls = [];
    const turnRequests = [];
    const fake = await fakeAnthropic(body => {
        const s = JSON.stringify(body.messages ?? []);
        if (s.includes('second turn')) { turnRequests.push(body); return 'dsh resumed reply'; }
        if (s.includes('first turn')) { turnRequests.push(body); return 'dsh first reply'; }
        return 'aux';
    });
    t.after(async () => {
        try { for (const c of controls.reverse()) await c.shutdown(); }
        finally { try { await fake.close(); } finally { fs.rmSync(root, { recursive: true, force: true }); } }
    });

    for (const d of ['home/.config/ascout', 'policy/minimal', 'tmp', 'workspace']) fs.mkdirSync(`${root}/${d}`, { recursive: true });
    fs.writeFileSync(`${root}/home/.config/ascout/config.toml`, `runs_dir = "${root}/runs"\npolicy_dir = "${root}/policy"\nlog_path = "${root}/system.log"\n`);
    fs.writeFileSync(`${root}/policy/minimal/policy.yaml`, 'version: 1\nlanguage: python\nfiles: [decisions.py]\nselect:\n  max_active_candidates: 0\nrebalance: false\nrules: []\n');
    fs.writeFileSync(`${root}/policy/minimal/decisions.py`, '');

    const api = controlApi();
    const start = runId => {
        api.bind(0);
        const args = runId
            ? ['--resume', runId, '--web', api.address]
            : ['--agent', 'dsh', '--cwd', `${root}/workspace`, '--policy', 'minimal', '--model', 'deepseek-official/deepseek-flash', '--web', api.address];
        const child = spawn(testBinary, args, {
            env: { ...process.env, HOME: `${root}/home`, TMPDIR: `${root}/tmp`, DEEPSEEK_API_KEY: 'test-key', DEEPSEEK_BASE_URL: fake.baseUrl },
            stdio: ['ignore', 'ignore', 'pipe'],
        });
        child.log = '';
        child.stderr.on('data', chunk => { child.log += chunk; });
        controls.push(manageControl(child, api));
        return child;
    };
    const wait = async (child, pred, label) => {
        for (let i = 0; i < 300; i++) {
            assert.equal(child.exitCode, null, `${label} exited:\n${child.log}`);
            if (await pred()) return;
            await delay(25);
        }
        assert.fail(`Timed out waiting for ${label}\n${child.log}`);
    };
    const ready = child => wait(child, () => api.input().then(x => x.ready, () => false), 'input ready');
    const shutdown = async child => {
        const exited = once(child, 'exit');
        assert.equal((await api.post('shutdown', {})).status, 202);
        assert.deepEqual(await exited, [0, null], child.log);
    };

    let child = start();
    await ready(child);
    const [runId] = fs.readdirSync(`${root}/runs`);
    const runDir = `${root}/runs/${runId}`;
    const events = () => readJsonl(`${runDir}/events.jsonl`);

    assert.equal((await api.post('prompt', { prompt: 'hello dsh first turn' })).status, 202);
    await wait(child, () => events().filter(e => e.message === 'task_completed').length === 1, 'first turn');
    await shutdown(child);

    assert.equal(fs.existsSync(`${runDir}/session.jsonl`), false);
    assert.equal(fs.existsSync(`${runDir}/final-tree.json`), false);
    const released = events().findLast(e => e.message === 'agent_released');
    assert.equal(released?.session?.driver, 'dsh');
    assert.ok(released?.session?.file && fs.existsSync(released.session.file));

    child = start(runId);
    await ready(child);
    const listed = (await (await fetch(`http://${api.address}/api/runs`)).json()).runs.find(r => r.run_id === runId);
    assert.equal(listed?.tasks?.[0]?.title, 'hello dsh first turn');
    const authority = (await api.events()).findLast(e => e.event === 'authority_changed');
    assert.match(JSON.stringify((await api.conversation(authority.branch_id)).inherited), /hello dsh first turn.*dsh first reply/s);

    assert.equal((await api.post('prompt', { prompt: 'second turn after resume' })).status, 202);
    await wait(child, () => events().filter(e => e.message === 'task_completed').length === 2, 'second turn');
    await shutdown(child);

    const resumedReq = turnRequests.findLast(r => JSON.stringify(r.messages).includes('second turn'));
    assert.match(JSON.stringify(resumedReq?.messages), /hello dsh first turn.*dsh first reply.*second turn after resume/s);
});
