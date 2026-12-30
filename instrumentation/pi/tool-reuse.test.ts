import assert from 'node:assert/strict';
import { test } from 'node:test';
import { ActionHold, BranchGate } from '../core/waits.ts';
import { packReuseSources, reuseSourceIds, reuseTarget } from './tool-reuse.ts';

const target = {target_action_id:'target', model_action_id:'model'};

test('lazy tool reuse matches a held action ID and its tool name without the model gate', async () => {
    const actions = new ActionHold();
    const gate = new BranchGate();
    const waiting = actions.wait('parent', 'target', 'tool_execution', undefined);
    try {
        const pending = actions.find('parent', 'tool_execution');
        assert.equal(pending, 'target');
        const mapping = {...target, sources:[{action_id:'source'}], output_position:'pipe' as const};
        const arbitrating = gate.has('parent', 'result_arbitration', mapping.model_action_id);
        assert.equal(arbitrating, false);
        assert.equal(reuseTarget(mapping, undefined, pending, 'bash', arbitrating).name, 'bash');
        assert.throws(() => reuseTarget({...mapping, target_action_id:'other'}, undefined, pending, 'bash', arbitrating), /pairing unavailable/);
        assert.throws(() => reuseTarget(mapping, undefined, pending, undefined, arbitrating), /pairing unavailable/);
        assert.throws(() => reuseTarget(mapping, undefined, pending, 'read', arbitrating), /pairing unavailable/);
    } finally {
        actions.release('parent', 'target');
        await waiting;
    }
});

test('source identities are explicit and branch scoped', () => {
    assert.deepEqual(reuseSourceIds('local', {...target, sources:[{action_id:'a'}]}), [{branch_id:'local', action_id:'a'}]);
    assert.deepEqual(reuseSourceIds('local', {...target, sources:[{action_id:'a'},{branch_id:'donor',action_id:'a'}]}),
        [{branch_id:'local',action_id:'a'},{branch_id:'donor',action_id:'a'}]);
    assert.throws(() => reuseSourceIds('local', {...target, sources:[{action_id:'a'},{branch_id:'local',action_id:'a'}]}));
    assert.throws(() => reuseSourceIds('local', {...target, sources:[]}));
});

test('pipe input preserves ordering, real exit codes and the serialized byte limit', () => {
    const sources = [
        {branch_id:'local', action_id:'a', result:{content:[{type:'text',text:'é\n"'}], details:{exitCode:0, stdout:'é', stderr:'warn'}, isError:false}},
        {branch_id:'donor', action_id:'a', result:{content:[{type:'text',text:'error\n\nCommand exited with code 2'}], details:{exitCode:2}, isError:true}},
    ] as Parameters<typeof packReuseSources>[0];
    const packed = packReuseSources(sources)!;
    assert.deepEqual(JSON.parse(packed), {sources:[
        {branch_id:'local', action_id:'a', exit_code:0, is_error:false, text:'é\n"'},
        {branch_id:'donor', action_id:'a', exit_code:2, is_error:true, text:'error'},
    ]});
    assert.equal(packReuseSources(sources, Buffer.byteLength(packed)), packed);
    assert.equal(packReuseSources(sources, Buffer.byteLength(packed) - 1), undefined);
    sources[0].result.content[0].text = 'x'.repeat(32 * 1024 * 1024);
    assert.equal(packReuseSources(sources), undefined);
});
