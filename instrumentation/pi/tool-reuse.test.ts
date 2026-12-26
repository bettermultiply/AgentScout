import assert from 'node:assert/strict';
import { test } from 'node:test';
import { packReuseSources, reuseSourceIds } from './tool-reuse.ts';

const target = {target_action_id:'target', model_action_id:'model'};

test('legacy source and explicit branch-scoped source identities', () => {
    assert.deepEqual(reuseSourceIds('local', {...target, source_action_id:'a'}), [{branch_id:'local', action_id:'a'}]);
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
        {branch_id:'local', action_id:'a', exit_code:0, is_error:false, text:'é\n"', stdout:'é', stderr:'warn'},
        {branch_id:'donor', action_id:'a', exit_code:2, is_error:true, text:'error'},
    ]});
    assert.equal(packReuseSources(sources, Buffer.byteLength(packed)), packed);
    assert.equal(packReuseSources(sources, Buffer.byteLength(packed) - 1), undefined);
    sources[0].result.content[0].text = 'x'.repeat(32 * 1024 * 1024);
    assert.equal(packReuseSources(sources), undefined);
});
