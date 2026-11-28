import assert from 'node:assert/strict';
import {once} from 'node:events';
import fs from 'node:fs';
import {tmpdir} from 'node:os';
import {join, resolve} from 'node:path';
import {test} from 'node:test';
import {createInterposer} from '../instrumentation/core/index.ts';
import {spawnControl} from './control-plane-fixture.mjs';

const rule = (name, include, {exclude = [], check = false} = {}) => ({
    name, admit: {include, exclude, check}, decision_inputs: {},
});

test('admission uses the first passing rule and skips optional Python checks', async () => {
    const reports = [], calls = [];
    const access = createInterposer({
        taskId: 'rules', report: async report => reports.push(report),
        evaluate: async (_, route, data) => {
            calls.push({route, data});
            if (route.endsWith('/extent')) return 'continue';
            if (route.endsWith('/effect')) return {mode: 'allow'};
            if (route === 'checked/admit.check') return data.op.arguments.accept;
            assert.fail(`Unexpected evaluation ${route}`);
        },
    });
    const model = {kind: 'model_inference', max_depth: 1};
    const read = {kind: 'tool', names: ['read', 'ls'], max_depth: 2};
    access.setPolicy('authority', {digest: 'fixture', script: 'unused', rules: [
        rule('empty', []),
        rule('disabled', [{max_depth: 0}], {check: true}),
        rule('excluded', [read], {exclude: [{names: 'read'}, {names: 'ls'}], check: true}),
        rule('checked', [read], {check: true}),
        rule('explore', [model, read]),
        rule('later', [model, read], {check: true}),
    ]});
    let id = 0;
    const before = (branch, kind, accept = false) => {
        const actionKind = kind === 'model_inference' ? kind : 'tool_execution';
        return access.beforeAction({branch, actionKind, name: kind, actionId: String(++id), admit: true,
            op: {kind, name: kind, arguments: {accept}}, contractContext: {isolated: true}});
    };
    const admit = ruleName => ({kind: 'admit', policyDigest: 'fixture', ruleName});
    assert.deepEqual(await before('authority', 'model_inference'), admit('explore'));
    assert.deepEqual(calls, []);
    assert.deepEqual(await before('authority', 'read', true), admit('checked'));
    assert.deepEqual(await before('authority', 'read'), admit('explore'));
    assert.deepEqual(calls.map(call => call.route), ['checked/admit.check', 'checked/admit.check']);
    assert.deepEqual(calls[0].data.contract_context, {isolated: true});
    assert.equal(calls[0].data.state.assumption_depth, 0);

    await access.control({command: 'start_candidate', branch_id: 'outer', parent_branch_id: 'authority', rule_name: 'explore'});
    assert.deepEqual(await before('outer', 'model_inference'), {kind: 'allow'});
    assert.deepEqual(await before('outer', 'read', true), admit('checked'));
    assert.deepEqual(calls.slice(-3).map(call => call.route), ['explore/extent', 'explore/effect', 'checked/admit.check']);
    assert.equal(calls.at(-1).data.state.assumption_depth, 1);
    await access.control({command: 'start_candidate', branch_id: 'inner', parent_branch_id: 'outer', rule_name: 'checked'});
    assert.deepEqual(await before('inner', 'read', true), {kind: 'allow'});
    assert.deepEqual(calls.slice(-2).map(call => call.route), ['checked/extent', 'checked/effect']);
    await access.control({command: 'promote', branch_id: 'inner', parent_branch_id: 'outer'});
    assert.deepEqual(await before('inner', 'model_inference'), {kind: 'allow'});
    assert.equal(calls.at(-1).route, 'explore/extent');
    assert.deepEqual(reports.map(report => report.rule_name), ['explore', 'checked', 'explore', 'checked']);
});

for (const [requirements, error] of [
    ['  models: [fixture/missing]', /Policy requires unavailable model: fixture\/missing/],
    ['  runtime_features: [tool_context]', /Policy requires unavailable Runtime feature: tool_context/],
]) test(`startup checks requires (${requirements.trim()})`, {timeout: 10000}, async () => {
    const root = fs.mkdtempSync(join(tmpdir(), 'ascout-policy-requires-'));
    try {
        fs.mkdirSync(join(root, 'policy'));
        fs.mkdirSync(join(root, 'workspace'));
        const policy = join(root, 'policy/policy.yaml');
        const serial = new URL('../assets/policy/serial-baseline/', import.meta.url);
        fs.copyFileSync(new URL('decisions.py', serial), join(root, 'policy/decisions.py'));
        fs.writeFileSync(policy, `${fs.readFileSync(new URL('policy.yaml', serial), 'utf8')}requires:\n${requirements}\n`);
        const runtime = join(root, 'runtime.json');
        fs.writeFileSync(runtime, JSON.stringify({backend: 'filesystem', control_address: '127.0.0.1:0',
            adapter_instance: 'requirements', filesystem: {state_directory: join(root, 'fs'), isolated_paths: [join(root, 'workspace')]}}));
        const child = spawnControl(resolve('target/debug/ascout-control-plane'),
            [root, resolve(process.env.ASCOUT_TEST_PI_ROOT ?? '../pi'), policy], {
                env: {...process.env, PI_CODING_AGENT_DIR: join(root, 'pi'), ASCOUT_RUNTIME_CONFIG: runtime},
                stdio: ['ignore', 'ignore', 'pipe'], signal: AbortSignal.timeout(8000),
            });
        let stderr = '';
        child.stderr.on('data', data => { stderr += data; });
        const [code] = await once(child, 'close');
        assert.equal(code, 1, stderr);
        assert.match(stderr, error);
    } finally {
        fs.rmSync(root, {recursive: true, force: true});
    }
});
