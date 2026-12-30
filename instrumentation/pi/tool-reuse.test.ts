import assert from 'node:assert/strict';
import { test } from 'node:test';
import { ActionHold, BranchGate } from '../core/waits.ts';
import { packReuseSources, prepareReusedToolResult, reuseSourceIds } from './tool-reuse.ts';

const target = {target_action_id:'target', model_action_id:'model'};

test('lazy tool reuse selects the second held tool by action ID without the model gate', async () => {
    const actions = new ActionHold();
    const gate = new BranchGate();
    const waiting = ['tool-1', 'tool-2'].map(id => actions.wait('parent', id, 'tool_execution', undefined));
    try {
        assert.equal(actions.find('parent', 'tool_execution'), 'tool-1');
        const mapping = {...target, target_action_id:'tool-2', sources:[{action_id:'source'}],
            output_position:'pipe' as const, derived_output:'reused output'};
        const boundary: Parameters<typeof prepareReusedToolResult>[4] = {
            actions, toolNames: new Map([['tool-1', 'read'], ['tool-2', 'bash']]),
            checkpointTarget: undefined, arbitrating: gate.has('parent', 'result_arbitration', mapping.model_action_id),
            result: () => ({role:'toolResult', toolCallId:'source', toolName:'read',
                content:[{type:'text', text:'original'}], timestamp:0, isError:false}),
        };
        assert.equal(boundary.arbitrating, false);
        const reuse = prepareReusedToolResult('candidate', 'parent', mapping, 'command', boundary);
        assert.equal(reuse.source?.toolCallId, 'tool-2');
        assert.equal(reuse.source?.toolName, 'bash');
        for (const target_action_id of ['other', 'tool-1']) {
            assert.throws(() => prepareReusedToolResult('candidate', 'parent', {...mapping, target_action_id},
                'command', boundary), /pairing unavailable/);
        }
        assert.throws(() => prepareReusedToolResult('candidate', 'parent', mapping, 'command',
            {...boundary, toolNames: undefined}), /pairing unavailable/);
    } finally {
        actions.release('parent', 'tool-1');
        actions.release('parent', 'tool-2');
        await Promise.all(waiting);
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
