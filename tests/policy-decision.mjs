import assert from 'node:assert/strict';
import {test} from 'node:test';
import {createInterposer} from '../instrumentation/core/index.ts';

test('extent stops a candidate and clears on promotion', async () => {
    const inputs = [];
    let suspended = Promise.withResolvers();
    const options = {
        taskId: 'extent-fixture',
        report: async event => { if (event.reason === 'extent_reached') suspended.resolve(); },
        evaluate: async (_artifact, decision, data) => {
            assert.equal(decision, 'fixture/extent');
            inputs.push(data.process_state);
            return inputs.length === 1 ? 'continue' : 'stop';
        },
        now: () => 1000,
    };
    const access = createInterposer(options);
    access.setPolicy('authority', { digest: 'fixture', rules: [{name: 'fixture',
        admit: {include: [], exclude: [], check: false}, decision_inputs: {extent: [
            'process_state.hook_count', 'process_state.resource_counters', 'process_state.result_facts',
        ]},
    }] });
    await access.control({ command: 'start_candidate', branch_id: 'candidate', parent_branch_id: 'authority', rule_name: 'fixture' });
    const point = { branch: 'candidate', actionKind: 'model_inference', name: 'model', op: {}, admit: false };
    await access.beforeAction({ ...point, actionId: 'one' });
    access.afterAction({ ...point, actionId: 'one', status: 'succeeded', isError: false });
    const stopped = access.beforeAction({ ...point, actionId: 'two' });
    await suspended.promise;
    assert.deepEqual(inputs.map(state => [state.steps_completed, state.hook_count, state.resource_counters]), [
        [0, 1, { model_inferences: 0, tool_executions: 0, failed_tools: 0 }],
        [1, 2, { model_inferences: 1, tool_executions: 0, failed_tools: 0 }],
    ]);
    assert.equal(inputs[1].result_facts.last_action.name, 'model');
    await access.control({ command: 'promote', branch_id: 'candidate' });
    assert.deepEqual(await stopped, { kind: 'allow' });
    await access.beforeAction({ ...point, actionId: 'three' });
    assert.equal(inputs.length, 2);

});

for (const [label, tool, custom, isolated, mode, calls] of [
    ['tool override', 'read', true, true, 'allow', 0],
    ['custom fallback', 'other', true, true, 'deny', 1],
    ['default fallback', 'constructor', false, true, 'deny', 0],
    ['isolation contract', 'read', true, false, 'block', 0],
]) test(`effect: ${label}`, {timeout: 2000}, async () => {
    const suspended = Promise.withResolvers();
    const decisions = [];
    const access = createInterposer({taskId: 'effect-fixture', report: async event => {
        if (event.reason === 'effect_gate') suspended.resolve();
    }, evaluate: async (_, decision, data) => {
        decisions.push([decision, data.effect_descriptor.tool]);
        return {mode: 'deny'};
    }});
    access.setPolicy('authority', {digest: 'effect', rules: [{name: 'fixture',
        admit: {include: [], exclude: [], check: false}, decision_inputs: {},
        extent: {max_steps: 10, stop_at: null, custom: false},
        effect: {tools: {read: 'allow'}, custom, default: custom ? 'block' : 'deny'},
    }]});
    await access.control({command: 'start_candidate', branch_id: 'child', parent_branch_id: 'authority', rule_name: 'fixture'});
    const abort = new AbortController();
    const result = access.beforeAction({branch: 'child', actionId: 'op', actionKind: 'tool_execution', name: tool,
        op: {}, admit: false, contractContext: {isolated}, signal: abort.signal});
    if (mode === 'deny') await assert.rejects(result, /Effect denied by Policy/);
    else if (mode === 'allow') assert.deepEqual(await result, {kind: 'allow'});
    else {
        const aborted = assert.rejects(result, {name: 'AbortError'});
        await suspended.promise;
        abort.abort();
        await aborted;
    }
    assert.deepEqual(decisions, calls ? [['fixture/effect', tool]] : []);
});

