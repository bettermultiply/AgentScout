import assert from 'node:assert/strict';
import {test} from 'node:test';
import {createInterposer} from '../instrumentation/core/index.ts';

const rule = (name, include, exclude = []) => ({
    name, admit:{include, exclude}, extent:{check_before_action:false, stop_at:null},
    effect:{tools:{},default:'block',custom:false},
});

test('adapter skips static misses and leaves the first matching rule to the controller', async () => {
    const reports = [];
    const access = createInterposer({taskId:'rules', report:async report => {
        reports.push(report);
        access.actions.release(report.branch_id, report.action_id);
    }});
    const read = {kind:'tool', names:['read', 'ls']};
    await access.control({command:'local_policy', branch_id:'authority', policy_digest:'fixture', effect:{tools:{},default:'allow',custom:false}, rules:[
        rule('empty', []), rule('excluded', [read], [{names:'read'}]),
        rule('checked', [read]), rule('explore', [{kind:'model_inference'}, read]),
    ]});
    const point = (name, actionKind) => ({branch:'authority', actionKind, name, actionId:name, admit:true});
    assert.deepEqual(await access.beforeAction(point('write', 'tool_execution')), {kind:'allow'});
    assert.equal(reports.length, 0);
    await access.beforeAction(point('model', 'model_inference'));
    await access.beforeAction(point('read', 'tool_execution'));
    assert.deepEqual(reports.map(report => report.action_id), ['model', 'read']);
    assert.ok(reports.every(report => report.policy_digest === 'fixture' && !Object.hasOwn(report, 'rule_name')));
});
