import assert from 'node:assert/strict';
import {test} from 'node:test';
import {createInterposer} from '../instrumentation/core/index.ts';

for (const phase of ['execute', 'deny', 'suspend', 'split_execute']) test(`before-action ${phase} reply`, async () => {
    const requested = Promise.withResolvers();
    const access = createInterposer({taskId: 'fixture', report: async event => requested.resolve(event)});
    await access.control({command:'local_policy', branch_id:'parent', policy_digest:'fixture', effect:{tools:{},default:'allow',custom:false}, rules:[{
        name:'rule', admit:{include:[{}], exclude:[]}, extent:{check_before_action:true, stop_at:null},
        effect:{tools:{read:'allow'},default:'block',custom:false,block_detail:phase === 'suspend' ? 'Runtime filesystem interception unavailable' : null},
    }]});
    await access.control({command:'start_candidate', branch_id:'child', parent_branch_id:'parent', rule_name:'rule'});
    const result = access.beforeAction({branch:'child', actionId:'op', actionKind:'tool_execution', name:'read', admit:false});
    const rejected = phase === 'deny' ? assert.rejects(result, /Effect denied by Policy/) : undefined;
    assert.equal((await requested.promise).message, 'before_action_request');
    const split = {prefix:'echo x', separator:';', verification:'echo y'};
    const outcome = {phase, ...split, reason: phase === 'deny' ? 'Effect denied by Policy' : 'effect_gate'};
    if (phase === 'execute') access.actions.release('child', 'op');
    else await access.control({command:'resolve_pending', branch_id:'child', operation_id:'op', outcome});
    if (phase === 'suspend') {
        assert.equal(access.gate.has('child', 'effect_gate'), true);
        await access.control({command:'promote', branch_id:'child', parent_branch_id:'parent'});
    }
    if (rejected) await rejected;
    else assert.deepEqual(await result, phase === 'split_execute' ? {kind:'split_execute', ...split} : {kind:'allow'});
});
