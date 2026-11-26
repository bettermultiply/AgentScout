import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { execFileSync } from 'node:child_process';
import { evaluatePolicyArtifact, disposePolicyWorker } from '../../pi/packages/pi-integration/src/local-policy.ts';

test('the read-only worker reuses its module and drops expired capability grants', async () => {
    const python = execFileSync('/usr/bin/python3', ['-c', 'import sys;print(sys.version,end="")'], { encoding: 'utf8' });
    const source = `import errno
import os

instance = os.urandom(16).hex()
saved = None
model_request = {"provider": "fixture", "model": "small", "prompt": "test", "max_tokens": 4}

def run(data, *, policy_config, capabilities):
    global saved # Deliberately violate the Policy contract to test host revocation.
    if data.get('save'):
        saved = capabilities
        assert capabilities.model_complete(model_request) == {'text': 'ok'}
    if data.get('reuse'):
        saved.model_complete(model_request)
    if data.get('block'):
        capabilities.model_complete(model_request)
    for path in ('/tmp/previous-grant', '/dev/shm/previous-grant'):
        try:
            with open(path, 'w'):
                raise AssertionError('writable sandbox: ' + path)
        except OSError as error:
            assert error.errno == errno.EROFS, error
    return {'instance': instance, 'saved': saved is not None}
`;
    const manifest = { version: 1, python, files: { 'policy.py': source }, decisions: { effect: { file: 'policy.py', function: 'run', policy_config: {} } } };
    const runner = readFileSync(new URL('../src/control_plane/policy/runner.py', import.meta.url), 'utf8');
    const artifact = { digest: 'isolation', script: `import os,json\nos.dup2(1,3)\nos.dup2(2,1)\nMANIFEST = json.loads(${JSON.stringify(JSON.stringify(manifest))})\n${runner}` };
    let completions = 0;
    const grant = {
        decision: 'effect', models: ['fixture/small'], requests: 1,
        complete: async () => { completions++; return { text: 'ok' }; },
    };
    try {
        const first = await evaluatePolicyArtifact(artifact, 'effect', { save: true }, undefined, grant);
        assert.equal(first.saved, true);
        assert.deepEqual(await evaluatePolicyArtifact(artifact, 'effect', {}), first);
        await assert.rejects(evaluatePolicyArtifact(artifact, 'effect', { reuse: true }), /request ID mismatch/);
        assert.equal(completions, 1);
        const rebuilt = await evaluatePolicyArtifact(artifact, 'effect', {});
        assert.notEqual(rebuilt.instance, first.instance);
        assert.equal(rebuilt.saved, false);

        const started = Promise.withResolvers();
        const controller = new AbortController();
        let providerSignal;
        const pending = evaluatePolicyArtifact(artifact, 'effect', { block: true }, controller.signal, {
            ...grant,
            complete: (_request, signal) => {
                providerSignal = signal;
                started.resolve();
                return new Promise((_, reject) => signal.addEventListener('abort', () => reject(signal.reason), { once: true }));
            },
        });
        await Promise.race([started.promise, pending]);
        controller.abort();
        await assert.rejects(pending, /cancelled/);
        assert.equal(providerSignal.aborted, true);
        const afterCancel = await evaluatePolicyArtifact(artifact, 'effect', {});
        assert.notEqual(afterCancel.instance, rebuilt.instance);
        assert.equal(afterCancel.saved, false);
    } finally {
        await disposePolicyWorker();
    }
});
