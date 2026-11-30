import assert from 'node:assert/strict';
import {test} from 'node:test';
import {createInterposer} from '../instrumentation/core/index.ts';

const rule = (name, include, {exclude = [], check = false} = {}) => ({
    name, admit: {include, exclude, check}, decision_inputs: {},
});

test('admission reports the first static match without invoking a Policy decision', async () => {
    const reports = [], calls = [];
    const access = createInterposer({
        taskId: 'rules', report: async report => reports.push(report),
        evaluate: async (_, route, data) => {
            calls.push({route, data});
            assert.equal(route, 'checked/admit.check');
            return data.op.arguments.accept;
        },
    });
    const read = {kind: 'tool', names: ['read', 'ls']};
    const model = {kind: 'model_inference'};
    access.setPolicy('authority', {digest: 'fixture', rules: [
        rule('empty', []),
        rule('excluded', [read], {exclude: [{names: 'read'}, {names: 'ls'}], check: true}),
        rule('checked', [read], {check: true}),
        rule('explore', [model, read]),
    ]});
    const point = (name, actionKind, accept) => ({branch:'authority', actionKind, name, actionId:`${name}-${accept}`, admit:true,
        op:{kind:name, name, arguments:{accept}}, contractContext:{isolated:true}});
    const inference = point('model_inference', 'model_inference');
    const readYes = point('read', 'tool_execution', true), readNo = point('read', 'tool_execution', false);
    const admit = ruleName => ({kind:'admit', policyDigest:'fixture', ruleName});
    assert.deepEqual(await access.beforeAction(inference), admit('explore'));
    assert.deepEqual(await access.beforeAction(readYes), admit('checked'));
    assert.deepEqual(await access.beforeAction(readNo), admit('checked'));
    assert.deepEqual(calls, []);
    assert.deepEqual(reports.map(report => report.rule_name), ['explore', 'checked', 'checked']);
    await access.inspectAdmission(inference, 'explore');
    assert.deepEqual(calls, []);
});
