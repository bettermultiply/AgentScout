import assert from 'node:assert/strict';
import {once} from 'node:events';
import fs from 'node:fs';
import {join} from 'node:path';
import {test} from 'node:test';
import {writeRuntime, piRoot, spawnControl, tempRoot, testBinary, writeModels} from './control-plane-fixture.mjs';

for (const [requirements, error] of [
    ['  models: [fixture/missing]', /Policy requires unavailable model: fixture\/missing/],
    ['  runtime_features: [tool_context]', /Policy requires unavailable Runtime feature: tool_context/],
]) test(`startup checks requires (${requirements.trim()})`, {timeout: 10000}, async () => {
    const root = tempRoot('ascout-policy-requires-');
    try {
        fs.mkdirSync(join(root, 'policy'));
        fs.mkdirSync(join(root, 'workspace'));
        const policy = join(root, 'policy/policy.yaml');
        const serial = new URL('../assets/policy/serial-baseline/', import.meta.url);
        fs.copyFileSync(new URL('decisions.py', serial), join(root, 'policy/decisions.py'));
        fs.writeFileSync(policy, `${fs.readFileSync(new URL('policy.yaml', serial), 'utf8')}requires:\n${requirements}\n`);
        const runtime = join(root, 'runtime.toml');
        writeRuntime(runtime, {backends: [{id: 'filesystem', type: 'filesystem'}]});
        const models = join(root, 'models.json');
        writeModels(models, 1);
        const child = spawnControl(testBinary,
            [root, piRoot, policy, '--models', models, '--model', 'fixture/agent'], {
                env: {...process.env, PI_OFFLINE: '1', PI_CODING_AGENT_DIR: join(root, 'pi'), ASCOUT_RUNTIME_CONFIG: runtime},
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
