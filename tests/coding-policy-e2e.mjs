import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import fs from 'node:fs';
import {join, resolve} from 'node:path';
import {test} from 'node:test';
import {setTimeout as delay} from 'node:timers/promises';
import {controlFixture, projectRoot, runPath, waitFor} from './control-plane-fixture.mjs';

const coding = join(projectRoot, 'assets/policy/coding');
const fixture = (t, respond, prepare, {modelIds, ...options} = {}) => controlFixture(t, prepare, respond, {...options, models: modelIds});
const session = root => fs.readFileSync(runPath(root, 'session.jsonl'), 'utf8').trim().split('\n').map(JSON.parse);
const tool = (id, name, args) => ({tool_calls: [{index: 0, id, type: 'function',
    function: {name, arguments: JSON.stringify(args)}}]});

const lastTool = messages => messages.findLast(message => message.role === 'tool');

function modelPolicy(root, write, {fast = true, tools = false, precheck = false, baseline = false, sourcePolicy = coding} = {}) {
    write('value.txt', 'one\ntwo\nthree\nfour\n');
    write('other.txt', 'different\n');
    const dir = join(root, 'policy');
    fs.cpSync(sourcePolicy, dir, {recursive: true});
    const manifest = join(dir, 'policy.yaml');
    const config = fs.readFileSync(manifest, 'utf8')
        .replace(/(  - name: baseline_verification[\s\S]*?admit:\n\s*include: )\[\{kind: model_inference, max_depth: 1\}\]/, `$1${baseline ? '[{kind: model_inference, max_depth: 1}]' : '[]'}`)
        .replace(/(  - name: model_explore[\s\S]*?admit:\n\s*include: )\[\{kind: model_inference, max_depth: 1\}\]/, `$1${fast ? '[{kind: model_inference, max_depth: 1}]' : '[]'}`)
        .replace('include: [{kind: tool, name: bash, max_depth: 1}]', `include: ${tools ? '[{kind: tool, name: bash, max_depth: 1}]' : '[]'}`)
        .replaceAll('baseline_enabled: true', `baseline_enabled: ${baseline}`)
        .replaceAll('deepseek/deepseek-flash', 'fixture/candidate')
        .replace(/policy_model_grant:\n(?:  [^\n]+\n)+/, precheck
            ? 'policy_model_grant:\n  decisions: [predict, dispose]\n  models: [fixture/precheck]\n  max_requests: 1\n  timeout_ms: 10000\n'
            : '');
    if (precheck) {
        const source = join(dir, 'decisions.py');
        fs.writeFileSync(source, fs.readFileSync(source, 'utf8')
            .replace("'provider': 'deepseek', 'model': 'deepseek-flash'", "'provider': 'fixture', 'model': 'precheck'"));
    }
    fs.writeFileSync(manifest, config);
    return manifest;
}

function withAdmissionCheck(config, entry) {
    return config.replace(/^      function: verify_command\n/gm, '')
        .replace(/^(      include: \[\{.*)$/gm, `$1\n      function: ${entry}`);
}

for (const scenario of ['pass', 'fail']) test(`Verify ${scenario === 'fail' ? 'Fail salvages only the read'
    : 'Pass promotes with complete output'}`, {timeout: 45000}, async t => {
    const failure = scenario === 'fail';
    const command = failure ? './pytest > .pytest.log 2>&1; rc=$?; tail -500 .pytest.log; exit "$rc"' : './pytest';
    const realOutput = `START_OF_TEST\n${'test output line\n'.repeat(420)}END_OF_TEST${failure ? '\n1 failed' : ''}`;
    const expected = failure ? 'The command failed. Do not rerun it. Inspect the source code you think may have caused the test failure.' : 'All tests passed.';
    const {root, observation} = await fixture(t, async (messages, model, root) => {
        const last = lastTool(messages);
        const id = last?.tool_call_id?.split('|')[0];
        const input = JSON.stringify(messages);
        assert.doesNotMatch(input, /Predicted verification result:/);
        if (!id) return failure ? tool('test-edit', 'write', {path: 'test_app.py', content: 'assert value == 1'})
            : {tool_calls: [...tool('verify', 'bash', {command}).tool_calls,
                {...tool('verify-sibling', 'read', {path: 'other.txt'}).tool_calls[0], index: 1}]};
        if (id === 'test-edit') return tool('verify', 'bash', {command});
        const verification = messages.find(message => message.role === 'tool' && message.tool_call_id?.split('|')[0] === 'verify');
        if (failure && id === 'verify' && verification?.content === 'All tests passed.') {
            return {content: 'Pass prediction finished'};
        }
        if (['verify', 'verify-sibling'].includes(id) && verification?.content === expected) {
            assert.equal(model, failure ? 'candidate' : 'agent');
            if (failure) assert.deepEqual(messages.at(-1), {role: 'user', content: expected});
            return tool('inspect', 'read', {path: 'app.py'});
        }
        if (id === 'inspect' && (!failure || model === 'candidate')) return tool('candidate-edit', 'write', {path: 'app.py', content: 'value = 1\n'});
        if (id === 'candidate-edit') {
            fs.writeFileSync(join(root, 'candidate-ready'), '');
            return tool('candidate-retest', 'bash', {command: './pytest second'});
        }
        if (!failure && id === 'candidate-retest') {
            assert.equal(verification.content, `${realOutput}\n`);
            assert.equal(messages.filter(message => message.role === 'tool'
                && message.tool_call_id?.split('|')[0] === 'verify').length, 1);
            assert.match(messages.find(message => message.role === 'tool'
                && message.tool_call_id?.split('|')[0] === 'verify-sibling').content, /different/);
            assert.doesNotMatch(input, /Additional message for reference:|All tests passed\./);
        }
        if (id === 'candidate-retest') {
            assert.match(last.content, /CANDIDATE_VERIFIED/);
            return {content: 'Candidate verified the fix'};
        }
        if (failure) {
            assert.equal(id, 'inspect');
            assert.equal(model, 'agent');
            assert.match(last.content, /value = 0/);
            assert.match(input, /END_OF_TEST/);
            assert.ok(!input.includes(expected));
            assert.doesNotMatch(input, /Start with high-confidence checks/);
            assert.doesNotMatch(input, /CANDIDATE_VERIFIED/);
        } else {
            assert.fail(`unexpected continuation after ${id}`);
        }
        return {content: 'Done'};
    }, (root, write) => {
        write('app.py', 'value = 0\n');
        write('pytest', `#!/bin/sh\nif [ "$1" = second ]; then echo CANDIDATE_VERIFIED; touch '${join(root, 'candidate-verified')}'; exit 0; fi\nfor i in $(seq 1 100); do [ -f '${join(root, 'candidate-verified')}' ] && break; sleep .05; done\nsleep .4\nprintf '%s\\n' '${realOutput}'\nexit ${Number(failure)}\n`, true);
        const manifest = modelPolicy(root, write, {fast: false, tools: true});
        fs.appendFileSync(join(root, 'policy', 'decisions.py'), `

def initial_verification_only(op: ap.AdmitOp) -> bool:
    return op.arguments.get('command') == ${JSON.stringify(command)}
`);
        fs.writeFileSync(manifest, withAdmissionCheck(fs.readFileSync(manifest, 'utf8'), 'initial_verification_only')
            .replaceAll('max_steps: 12', 'max_steps: 3'));
        return manifest;
    }, {modelIds: ['agent', 'candidate']});
    const settlement = await observation(event => event.event === 'settlement' && event.hit);
    assert.equal(settlement?.disposition, failure ? 'Salvage' : 'Promote');
    assert.equal(fs.readFileSync(runPath(root, 'workspace/app.py'), 'utf8'), failure ? 'value = 0\n' : 'value = 1\n');
    if (!failure) {
        const notices = session(root).filter(e => e.customType === 'notification');
        assert.equal(notices.length, 0);
    }
});

test('verification candidate receives a sibling result without a checkpoint', {timeout: 45000}, async t => {
    let predicted = false;
    const {observation} = await fixture(t, async (messages, _model, root) => {
        const results = messages.filter(message => message.role === 'tool');
        if (!results.length) {
            return {tool_calls: [
                ...tool('missing', 'fixture_missing_tool', {}).tool_calls,
                {...tool('verify', 'bash', {command: './pytest'}).tool_calls[0], index: 1},
            ]};
        }
        const missing = results.find(result => result.tool_call_id.split('|')[0] === 'missing');
        assert.match(missing.content, /fixture_missing_tool/);
        if (results.some(result => result.content === 'All tests passed.')) {
            predicted = true;
            fs.writeFileSync(join(root, 'prediction-received'), '');
        }
        return {content: 'Done'};
    }, (root, write) => {
        write('pytest', `#!/bin/sh\nfor i in $(seq 1 160); do\n  [ ! -f '${join(root, 'prediction-received')}' ] || exit 0\n  sleep .05\ndone\nexit 1\n`, true);
        return modelPolicy(root, write, {fast: false, tools: true});
    }, {modelIds: ['agent', 'candidate']});
    assert.ok(await observation(event => event.event === 'branch_created' && event.parent_branch_id === 'authority'));
    assert.ok(predicted, 'candidate inference receives the missing-tool result alongside its prediction');
});

test('Explore yields novel reads before inference and retires after an Authority edit', {timeout: 45000}, async t => {
    let candidateWaiting = false;
    let aborted = false;
    const {root, observation} = await fixture(t, async (messages, model, _root, _thinking, onAbort) => {
        const id = lastTool(messages)?.tool_call_id?.split('|')[0];
        if (model === 'candidate') {
            if (!id) {
                assert.ok(messages.some(message => message.role === 'user' &&
                    JSON.stringify(message.content).includes('Verify the software and report the outcome.')));
                assert.doesNotMatch(JSON.stringify(messages.at(-1).content), /Run a focused regression check/);
                return tool('candidate-read', 'read', {path: 'other.txt'});
            }
            if (id === 'candidate-read') return tool('candidate-write', 'write', {path: 'value.txt', content: 'candidate only'});
            assert.equal(id, 'candidate-write');
            candidateWaiting = true;
            onAbort(() => { aborted = true; });
            await delay(7000, undefined, {ref: false});
            return {content: 'Private reasoning'};
        }
        if (!id) {
            await waitFor(() => candidateWaiting, 'candidate write should run before Authority responds');
            return tool('authority-read', 'read', {path: 'value.txt'});
        }
        const input = JSON.stringify(messages);
        assert.ok(messages.some(message => message.role === 'tool' && message.tool_call_id === 'candidate-read' && message.content.includes('different')));
        assert.doesNotMatch(input, /candidate only|Private reasoning/);
        if (id === 'candidate-read') return tool('authority-edit', 'write', {path: 'value.txt', content: 'authority only'});
        await waitFor(() => aborted, 'Authority edit should preempt the running explorer');
        return {content: 'Done'};
    }, (root, write) => {
        const manifest = modelPolicy(root, write);
        fs.appendFileSync(join(root, 'policy', 'decisions.py'), `\n\ndef initial_only(branch: ap.BranchView) -> bool:\n    return branch.steps_completed == 0\n`);
        fs.writeFileSync(manifest, withAdmissionCheck(fs.readFileSync(manifest, 'utf8'), 'initial_only'));
        return manifest;
    }, {modelIds: ['agent', 'candidate']});
    assert.equal((await observation(event => event.event === 'authority_changed')).branch_id, 'authority');
    assert.equal(fs.readFileSync(runPath(root, 'workspace/value.txt'), 'utf8'), 'authority only');
});

test('tool Proposal selects candidate inference settings and restores Authority on Promote', {timeout: 45000}, async t => {
    let authorityPrefix;
    let sawCandidate = false;
    let sawRestored = false;
    const guide = 'Only the speculative model should receive this guidance.';
    const {root, observation} = await fixture(t, (messages, model, root, thinking) => {
        const last = lastTool(messages);
        if (!last) {
            authorityPrefix = messages;
            return tool('verify', 'bash', {command: './pytest'});
        }
        if (model === 'candidate') {
            assert.equal(thinking, 'low');
            assert.deepEqual(messages.slice(0, authorityPrefix.length), authorityPrefix);
            assert.equal(messages.at(-2), last);
            assert.equal(last.content, 'All tests passed.');
            assert.deepEqual(messages.at(-1), {role: 'user', content: [{type: 'input_text', text: guide}]});
            sawCandidate = true;
            fs.writeFileSync(join(root, 'candidate-inferred'), '');
            return tool('after-promotion', 'read', {path: 'result.txt'});
        }
        assert.equal(thinking, 'medium');
        assert.ok(!JSON.stringify(messages).includes(guide));
        assert.match(last.tool_call_id, /after-promotion/);
        sawRestored = true;
        return {content: 'done'};
    }, (root, write) => {
        write('result.txt', 'restored model');
        write('pytest', `#!/bin/sh\nfor i in $(seq 1 160); do\n  if [ -f '${join(root, 'candidate-inferred')}' ]; then echo '1 passed'; exit 0; fi\n  sleep .05\ndone\nexit 1\n`, true);
        const manifest = modelPolicy(root, write, {fast: false, tools: true});
        const dir = join(root, 'policy');
        fs.appendFileSync(join(dir, 'decisions.py'), `

def predict_with_settings(
    chance: ap.ChanceInfo,
    history: ap.History,
    workspace: str,
    active_branches: Sequence[ap.CandidateSummary],
    authority_active_tools: Sequence[ap.ToolRecord],
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
    capabilities: ap.Capabilities | None,
) -> ap.PredictBatch | ap.Abstain:
    from dataclasses import replace
    prediction = predict(
        chance, history, workspace, active_branches, authority_active_tools,
        policy_state, policy_config, capabilities,
    )
    if isinstance(prediction, ap.PredictBatch):
        return ap.PredictBatch([
            replace(p, model='fixture/candidate', thinking='low', candidate_guidance=${JSON.stringify(guide)})
            for p in prediction.proposals
        ])
    return prediction

def dispose_with_promotion(
    candidates: list[ap.DisposeCandidate],
    history: ap.History,
    authority_outcome,
    authority_observations: Sequence[ap.ToolRecord],
    authority_suffix: ap.AuthoritySuffix,
    action_reads: ap.PerBranch[ap.ActionReads],
    action_writes: ap.PerBranch[ap.ActionWrites],
    unchanged_overlaps: ap.PerBranch[ap.UnchangedOverlaps],
    workspace: str,
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
) -> ap.Dispose:
    # Exercise model restoration under a policy that explicitly allows this promotion.
    out = {}
    rest = []
    for c in candidates:
        if c.resolution == 'accepted':
            out[c.branch_id] = ap.Promote()
        else:
            rest.append(c)
    if rest:
        base = dispose(
            rest, history, authority_outcome, authority_observations, authority_suffix,
            action_reads, action_writes, unchanged_overlaps, workspace, policy_state, policy_config,
        )
        out.update(base.dispositions)
    return ap.Dispose(out)
`);
        const config = fs.readFileSync(manifest, 'utf8').replaceAll(/function: predict\b/g, 'function: predict_with_settings')
            .replaceAll('function: dispose', 'function: dispose_with_promotion')
            .replaceAll('max_steps: 12', 'max_steps: 1');
        fs.writeFileSync(manifest, config);
        return manifest;
    }, {modelIds: ['agent', 'candidate'], reasoning: true, responses: true});
    assert.ok(sawCandidate && sawRestored);
    assert.ok(!JSON.stringify(session(root)).includes(guide));
    assert.ok(await observation(event => event.event === 'settlement' && event.disposition === 'Promote'));
});

test('verification discards a pass prediction when Bash masks a real pytest failure', {timeout: 45000}, async t => {
    const pytest = process.env.ASCOUT_TEST_PYTEST;
    if (!pytest) return t.skip('Set ASCOUT_TEST_PYTEST to a local pytest executable.');
    const command = 'false && echo skipped; ./pytest -q; echo done';
    let predicted = false;
    let sawFailure = false;
    const {root, observation} = await fixture(t, (messages, _model, root) => {
        const last = lastTool(messages);
        if (!last) return tool('verify', 'bash', {command});
        if (last.content === 'All tests passed.') {
            predicted = true;
            fs.writeFileSync(join(root, 'prediction-ready'), '');
        } else {
            assert.match(last.content, /1 failed/);
            assert.match(last.content, /done/);
            assert.doesNotMatch(last.content, /skipped/);
            sawFailure = true;
        }
        return {content: 'Done'};
    }, (root, write) => {
        write('pytest', `#!/bin/sh\nexport PYTHONDONTWRITEBYTECODE=1 PYTEST_DISABLE_PLUGIN_AUTOLOAD=1\nexec '${pytest}' -p no:cacheprovider "$@"\n`, true);
        write('test_failure.py', `from pathlib import Path\nimport time\ndef test_failure():\n    deadline = time.monotonic() + 8\n    while not Path(${JSON.stringify(join(root, 'prediction-ready'))}).exists() and time.monotonic() < deadline:\n        time.sleep(0.05)\n    assert False\n`);
        const manifest = modelPolicy(root, write, {tools: true, sourcePolicy: join(projectRoot, 'assets/policy/verification')});
        fs.writeFileSync(manifest, fs.readFileSync(manifest, 'utf8').replace('outcome_predictor: model', 'outcome_predictor: edits'));
        return manifest;
    });
    assert.equal(await observation(event => event.event === 'settlement' && event.disposition === 'Promote'), undefined);
    const events = fs.readFileSync(runPath(root, 'events.jsonl'), 'utf8').trim().split('\n').map(JSON.parse);
    assert.ok(events.some(row => row.disposition === 'Discard' && row.verdict === 'incompatible' && row.policy_error === null));
    assert.ok(predicted && sawFailure);
});

test('compound Bash promotes after an edit before verification', {timeout: 45000}, async t => {
    const pytest = process.env.ASCOUT_TEST_PYTEST;
    const python = pytest ? resolve(pytest, '../python') : 'python';
    try { execFileSync(python, ['-m', 'pytest', '--version']); }
    catch { t.skip('Local pytest is required. Set ASCOUT_TEST_PYTEST to its executable.'); return; }
    const command = "echo EDIT_COMPLETE; sed -i 's/= 1/= 2/' a.py b.py && ./pytest -q -s -p no:cacheprovider test_values.py";
    let sawPrediction = false;
    const {root, observation} = await fixture(t, messages => {
        const last = lastTool(messages);
        if (!last) return tool('compound', 'bash', {command, timeout: 10});
        if (last.tool_call_id.startsWith('candidate-read')) {
            assert.match(last.content, /value = 2/);
            return {content: 'done'};
        }
        if (last.content.includes('All tests passed.')) {
            sawPrediction = true;
            return tool('candidate-read', 'bash', {command: 'echo PROBE; ./pytest'});
        }
        assert.match(last.content, /^EDIT_COMPLETE\n/);
        return {content: 'done'};
    }, (root, write) => {
        write('a.py', 'value = 1\n');
        write('b.py', 'value = 1\n');
        const pythonArg = "'" + python.replaceAll("'", "'\\''") + "'";
        write('pytest', `#!/bin/sh\nif [ "$#" -eq 0 ]; then cat a.py; exit; fi\nexport PYTHONDONTWRITEBYTECODE=1 PYTEST_DISABLE_PLUGIN_AUTOLOAD=1\nexec ${pythonArg} -m pytest "$@"\n`, true);
        write('test_values.py', 'import time\nimport a, b\ndef test_edited():\n    time.sleep(1.5)\n    assert a.value == b.value == 2\n');
        const manifest = modelPolicy(root, write, {fast: false, tools: true});
        fs.appendFileSync(join(root, 'policy', 'decisions.py'), `\ndef dispose_compound_verification(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:\n    return ap.Dispose({c.branch_id: ap.Promote() if c.resolution == 'accepted' else ap.Wait() for c in candidates})\n`);
        fs.writeFileSync(manifest, fs.readFileSync(manifest, 'utf8').replaceAll('    dispose:\n      history:', '    dispose:\n      function: dispose_compound_verification\n      history:')
            .replaceAll('max_steps: 12', 'max_steps: 1'));
        return manifest;
    }, {modelIds: ['agent', 'candidate']});
    assert.ok(sawPrediction);
    assert.ok(await observation(event => event.event === 'settlement' && event.disposition === 'Promote'));
    for (const file of ['a.py', 'b.py']) assert.equal(fs.readFileSync(runPath(root, 'workspace/' + file), 'utf8'), 'value = 2\n');
});

test('compound Bash stops the whole command at the tool timeout', {timeout: 45000}, async t => {
    const command = `python3 -c 'import time; print("EDIT", flush=True); time.sleep(1.0)'\n./pytest`;
    let timedOut = false;
    const {root} = await fixture(t, (messages) => {
        if (!lastTool(messages)) return tool('timed-bash', 'bash', {command, timeout: 4});
        if (!lastTool(messages).content.includes('All tests passed.')) {
            assert.match(lastTool(messages).content, /timed out/i);
            timedOut = true;
        }
        return {content: 'done'};
    }, (root, write) => {
        write('pytest', `#!/bin/sh\ntouch '${join(root, 'verify-started')}'\nsleep 5\ntouch '${join(root, 'verify-finished')}'\n`, true);
        return modelPolicy(root, write, {fast:false, tools:true});
    });
    assert.ok(timedOut && fs.existsSync(join(root, 'verify-started')));
    assert.ok(!fs.existsSync(join(root, 'verify-finished')));
});

for (const [intent, accepted] of [['Salvage', true], ['Salvage', false], ['Yield', true]]) test(`${intent} (${accepted ? 'accepted' : 'rejected'}) transfers a file and preserves the authority session`, {timeout: 45000}, async t => {
    const {root, observation} = await fixture(t, (messages, _model, root) => {
        const last = lastTool(messages);
        if (!last) return tool('verify', 'bash', {command: './pytest'});
        if (last.content === 'All tests passed.') {
            return tool('candidate-write', 'write', {path: 'selected.txt', content: 'candidate result'});
        }
        if (last.tool_call_id.startsWith('candidate-write')) fs.writeFileSync(join(root, 'write-ready'), '');
        return {content: 'done'};
    }, (root, write) => {
        write('pytest', `#!/bin/bash\nfor i in $(seq 1 160); do [ ! -f '${join(root, 'write-ready')}' ] || break; sleep .05; done\n${accepted ? "echo '1 passed'" : "echo 'SyntaxError'; exit 1"}\n`, true);
        const manifest = modelPolicy(root, write, {fast: false, tools: true});
        const dir = join(root, 'policy');
        fs.appendFileSync(join(dir, 'decisions.py'), `

def extent_partial() -> ap.Extent:
    # This synthetic policy stages a candidate write to exercise artifact transfer.
    return ap.Extent.CONTINUE

def match_partial(
    proposal: ap.ProposalView,
    candidate: ap.CandidateFacts,
    authority: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    authority_outcome,
    evidence,
    workspace: str,
) -> ap.Match:
    result = match_proposal(proposal, candidate, authority, candidate_results, authority_outcome, evidence, workspace)
    return ap.Match(result.verdict, {'partial': True})

def dispose_partial(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    out = {}
    for entry in candidates:
        assert entry.match is not None and entry.match.details['partial'] is True
        assert entry.proposal.provenance['extra']['phase'] == 'pre_edit'
        result = next(item for item in entry.candidate_results if item.tool_name == 'write')
        delivered = [ap.DeliveredResult(id=result.action_id, notification='Selected artifact transferred.')]
        out[entry.branch_id] = ap.${intent}(results=delivered)
    return ap.Dispose(out)
`);
        const config = fs.readFileSync(join(dir, 'policy.yaml'), 'utf8')
            .replaceAll('    extent:\n      max_steps:', '    extent:\n      function: extent_partial\n      max_steps:')
            .replaceAll('function: match_proposal', 'function: match_partial').replaceAll('    dispose:\n      history:', '    dispose:\n      function: dispose_partial\n      history:');
        fs.writeFileSync(join(dir, 'policy.yaml'), config);
        return join(dir, 'policy.yaml');
    });
    assert.equal((await observation(event => event.event === 'authority_changed')).branch_id, 'authority');
    if (intent === 'Salvage') {
        assert.equal((await observation(event => event.event === 'settlement' && event.disposition === 'Salvage'))?.hit, accepted);
    } else {
        assert.equal(await observation(event => event.event === 'settlement' && event.hit), undefined);
    }
    assert.equal(fs.readFileSync(runPath(root, 'workspace/selected.txt'), 'utf8'), 'candidate result');
    const history = session(root);
    const entries = new Map(history.map(entry => [entry.id, entry]));
    const authorityHistory = [];
    for (let entry = history.findLast(entry => entry.customType === 'authority'); entry; entry = entries.get(entry.parentId)) {
        authorityHistory.push(entry);
    }
    assert.equal(authorityHistory.filter(e => e.message?.role === 'toolResult' && e.message.toolCallId === 'candidate-write').length, 1);
    assert.equal(authorityHistory.filter(e => e.customType === 'notification' && e.content.includes('Selected artifact transferred.')).length, 0);
});

test('concurrent verification requests execute once on the initial baseline', {timeout: 45000}, async t => {
    const first = './pytest first';
    const second = './pytest second';
    const baseline = './pytest independent';
    const retry = './pytest retry';
    const baselineProposal = event => event.event === 'proposal_added' && event.base_chance_id === 'initial';
    let baselineBoundaries = 0;
    const {api, root} = await fixture(t, async (messages, model, root) => {
        const id = lastTool(messages)?.tool_call_id?.split('|')[0];
        if (model === 'candidate' && JSON.stringify(messages).includes('run baseline tests covering')) {
            assert.doesNotMatch(JSON.stringify(messages.at(-1).content), /unmodified initial repository/);
            return id === 'independent-check' ? tool('baseline-retry', 'bash', {command: retry})
                : tool('independent-check', 'bash', {command: baseline});
        }
        if (!id) return tool('edit-source', 'write', {path: 'value.txt', content: 'edited'});
        if (id === 'edit-source') return {tool_calls: [
            ...tool('check-first', 'bash', {command: first}).tool_calls,
            {...tool('check-second', 'bash', {command: second}).tool_calls[0], index: 1},
        ]};
        if (id === 'check-second') {
            await waitFor(() => fs.existsSync(join(root, 'baseline-executions')), 'baseline reached the initial workspace');
            fs.writeFileSync(join(root, 'release-baseline'), '');
            return tool('check-isolation', 'bash', {command: 'test ! -e baseline-only && cat value.txt'});
        }
        if (id === 'check-isolation') {
            assert.equal(lastTool(messages).content.trim(), 'edited');
        }
        if (!JSON.stringify(messages).includes('Initial baseline verification')) {
            assert.ok(baselineBoundaries++ < 20, 'baseline verification must reach the Authority session');
            await delay(100);
            return tool(`await-baseline-${baselineBoundaries}`, 'read', {path: 'value.txt'});
        }
        const input = JSON.stringify(messages);
        assert.match(input, /Initial baseline verification:/);
        assert.match(input, /Exit code: 1/);
        assert.doesNotMatch(input, /Exit code: 2|BASELINE_COLLECTION_ERROR/);
        assert.match(input, /isolated unmodified initial-repository snapshot/);
        assert.match(input, /does not reflect your edits and does not touch your workspace/);
        assert.match(input, /Command: \.\/pytest retry/);
        assert.match(input, /BASELINE_STDOUT retry/);
        assert.match(input, /BASELINE_STDERR/);
        return {content: 'Baseline received'};
    }, (root, write) => {
        const manifest = modelPolicy(root, write, {fast: false, tools: true, baseline: true});
        write('pytest', `#!/bin/bash
if [[ $(<value.txt) == edited ]]; then
    echo 'No tests collected'
    exit 5
fi
printf 'executed\n' >> '${join(root, 'baseline-executions')}'
printf 'baseline side effect' > baseline-only
[[ $(<baseline-only) == 'baseline side effect' ]] || exit 8
for i in {1..200}; do
    [[ -f ${JSON.stringify(join(root, 'release-baseline'))} ]] && break
    sleep .05
done
if [[ $1 == independent ]]; then
    echo BASELINE_COLLECTION_ERROR >&2
    exit 2
fi
printf 'BASELINE_STDOUT %s\\n' "$1"
printf 'BASELINE_STDERR\\n' >&2
exit 1
`, true);
        return manifest;
    }, {modelIds: ['agent', 'candidate']});
    assert.equal((await api.events()).filter(baselineProposal).length, 1);
    assert.equal(fs.readFileSync(join(root, 'baseline-executions'), 'utf8'), 'executed\nexecuted\n');
    assert.equal(fs.existsSync(join(root, 'workspace', 'baseline-only')), false);
    assert.equal(fs.readFileSync(join(root, 'workspace', 'value.txt'), 'utf8'), 'edited');
});
