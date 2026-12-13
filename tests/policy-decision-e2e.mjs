import assert from 'node:assert/strict';
import fs from 'node:fs';
import {join} from 'node:path';
import {test} from 'node:test';
import {controlFixture, runPath} from './control-plane-fixture.mjs';

const bindings = {
    admit: { include: [{kind: 'tool', name: 'bash', max_depth: 1}], function: 'check_admission' },
    extent: {},
    predict: { history: { mode: 'transcript_tail', max_entries: 30 } }, launch: {}, effect: {},
    match: { function: 'match_result' },
    dispose: {},
};
const entry = name => ({function: name});
for (const [name, binding] of Object.entries(bindings)) {
    if (name !== 'admit') Object.assign(binding, entry(binding.function ?? name));
}
const policy = `
from __future__ import annotations
from collections.abc import Mapping
from typing import Any
import ascout_policy as ap

METRICS = False

def complete(capabilities: ap.Capabilities | None, prompt: str) -> str:
    return capabilities.model_complete({'provider': 'fixture', 'model': 'policy', 'prompt': prompt, 'max_tokens': 16})['text']

def check_admission(
    branch: ap.BranchView,
    action_counts: Mapping[str, Any],
    action_writes: ap.ActionWrites,
) -> bool:
    if METRICS:
        assert action_counts['read'] == 1 and action_counts['model_inference'] >= 2
        assert action_writes.paths == () and len(action_writes.mounts) == 0
    return (not branch.is_candidate and branch.assumption_depth == 0
            and branch.tool_counts.get('read', {}).get('succeeded') == 1
            and any(a.kind == 'tool_execution' and a.tool_name == 'read' for a in branch.recent_actions))

def select(pending_chances: list[ap.PendingChance], scheduling: ap.SchedulingView) -> list[str]:
    assert scheduling.pending_chance_count >= len(pending_chances)
    assert scheduling.active_candidate_count == len(scheduling.active_branches)
    assert scheduling.blocked_candidate_count <= scheduling.active_candidate_count
    return [c.chance_id for c in pending_chances]

def rebalance() -> list[ap.RebalanceAction]:
    return []

def extent(
    progress: ap.Progress,
    semantic_facts: ap.SemanticFacts,
    action_counts: Mapping[str, Any],
    action_writes: ap.ActionWrites,
    capabilities: ap.Capabilities | None,
) -> ap.Extent:
    phase = progress.phase.value if isinstance(progress.phase, ap.Phase) else progress.phase
    assert semantic_facts.next_action_kind == phase
    if METRICS:
        if progress.steps_completed == 0:
            assert action_counts['read'] == 0 and action_counts['write'] == 0 and action_writes.by_action == ()
        if action_counts['write']:
            import posixpath
            path, = action_writes.paths
            assert path.startswith('/') and path == posixpath.normpath(path) and path.endswith('/accepted.txt')
            assert action_writes.published_paths == (path,) and action_writes.unpublished_paths == ()
            assert len(action_writes.mounts) == 1
            mount_target, mount_bucket = next(iter(action_writes.mounts.items()))
            assert mount_bucket.publish is True and mount_bucket.paths == (path,)
            assert len(action_writes.by_action) == 1
            assert action_writes.by_action[0].action_id == 'candidate-write'
            assert action_writes.by_action[0].paths == (path,)
            assert action_writes.by_action[0].mounts[mount_target].paths == (path,)
            assert action_writes.by_action[0].truncated is False
            assert action_writes.truncated is False
    assert complete(capabilities, 'extent:' + str(progress.steps_completed) + ':' + str(semantic_facts.next_action_name)) == 'ok'
    return ap.Extent.CONTINUE

def predict(chance: ap.ChanceInfo, history: ap.History, capabilities: ap.Capabilities | None) -> ap.PredictBatch:
    assert 0 < len(history) <= 30
    assert any(item.role == 'user' for item in history)
    payload = complete(capabilities, 'predict:' + chance.arguments['command'])
    return ap.PredictBatch([ap.Proposal(payload=payload)])

def launch(authority: Mapping[str, Any], candidates: list[ap.CandidateSummary]) -> bool:
    assert authority['branch_id'] == 'authority' and authority['turn_active']
    for branch in candidates:
        assert isinstance(branch.branch_id, str)
    return True

def effect(user_task: ap.UserTask) -> ap.Effect:
    assert user_task is not None
    return ap.Effect.allow()

def match_result(
    proposal: ap.ProposalView,
    candidate: ap.CandidateFacts,
    authority_outcome,
    capabilities: ap.Capabilities | None,
) -> ap.Match:
    outcome = authority_outcome
    assert outcome['tool_name'] == 'bash' and 'details' in outcome
    assert 'command' in outcome['arguments']
    actual = outcome['content'][0]['text']
    # The second proposal is ready to accept after the candidate's next
    # inference sees its write result. Use reported progress as evidence.
    if actual == 'actual-2' and len(candidate.usage or ()) < 3:
        return ap.Match.incompatible({'waiting_progress': True})
    assert complete(capabilities, 'match:' + actual) == 'ok'
    return ap.Match.compatible() if actual == 'actual-2' else ap.Match.incompatible()

def dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    out = {}
    for entry in candidates:
        for result in entry.candidate_results:
            if result.tool_name == 'read':
                assert result.arguments['path'] == 'input.txt' and 'details' in (result.result or {})
        if entry.match.verdict == ap.MatchVerdict.COMPATIBLE and not entry.yielded and entry.candidate.full_acceptance_eligible:
            assert any(result.tool_name == 'write' for result in entry.candidate_results)
            out[entry.branch_id] = ap.Promote(notification='Verified the candidate file write.')
        elif not entry.is_finished and (entry.match.details or {}).get('waiting_progress'):
            out[entry.branch_id] = ap.Wait()
        else:
            out[entry.branch_id] = ap.Discard()
    return ap.Dispose(out)
`;

const tool = (id, name, args) => ({ tool_calls: [{ index: 0, id, type: 'function',
    function: { name, arguments: JSON.stringify(args) } }] });

for (const [failingTools, nativeModels] of [[false, false], [true, false], [false, true]]) test(nativeModels
    ? 'ordinary startup uses the Pi openai override for Agent and Policy requests'
    : failingTools ? 'failed bash results resolve against successful and failed predictions'
    : 'compiled Decision grants and facts reach real control plane, Pi and Filesystem Runtime', { timeout: 45000 }, async t => {
    const provider = nativeModels ? 'openai' : 'fixture';
    const prompts = [], agentRequests = [], firstPrediction = new Set();
    const {root, api, shutdown, logs} = await controlFixture(t, (root, write) => {
        fs.mkdirSync(join(root, 'policy'));
        write('input.txt', 'fixture input');
        const config = {
            version: 1, language: 'python', files: ['decisions.py'], select: entry('select'), rebalance: entry('rebalance'), rules: [{name: 'bash', ...bindings}],
            ...(nativeModels ? {metrics: ['action_counts', 'action_writes']} : {}),
            policy_model_grant: { decisions: ['predict', 'match', 'extent'], models: [`${provider}/policy`], max_requests: 1, timeout_ms: 10000 },
        };
        const policyPath = join(root, 'policy/policy.yaml');
        fs.writeFileSync(policyPath, JSON.stringify(config));
        const source = failingTools ? policy
            .replace("    return ap.PredictBatch([ap.Proposal(payload=payload)])", `    step = payload[-1]
    payload = ap.ToolOutput('actual-' + step + '\\n\\nCommand exited with code 1', is_error=step == '2')
    return ap.PredictBatch([ap.Proposal(payload=payload)])`)
            .replace("    actual = outcome['content'][0]['text']", `    actual = outcome['content'][0]['text'].split('\\n', 1)[0]
    predicted = proposal.payload
    assert outcome['details']['exitCode'] == 1 and outcome['is_error']
    assert predicted['content'] == outcome['content']`)
            .replace("actual == 'actual-2' and len(candidate.usage or ()) < 3", "len(candidate.usage or ()) < (3 if actual == 'actual-2' else 1)")
            .replace("ap.Match.compatible() if actual == 'actual-2' else ap.Match.incompatible()", "ap.Match.compatible() if predicted['isError'] == outcome['is_error'] else ap.Match.incompatible()")
            : policy;
        fs.writeFileSync(join(root, 'policy/decisions.py'), source.replace("'provider': 'fixture'", `'provider': '${provider}'`)
            .replace('METRICS = False', `METRICS = ${nativeModels ? 'True' : 'False'}`));
        return policyPath;
    }, (messages, model) => {
        let delta;
        if (model === 'policy') {
            const prompt = messages.at(-1).content;
            prompts.push(prompt);
            delta = { content: prompt.startsWith('predict:') ? `guess-${prompt.match(/actual-([12])/)[1]}` : 'ok' };
        } else {
            const toolResults = messages.filter(m => m.role === 'tool');
            const guess = failingTools ? toolResults.findLast(r => /^actual-[12]\n\nCommand exited with code 1$/.test(r.content)
                && (!firstPrediction.has(r.tool_call_id) || toolResults.some(result => result.tool_call_id.startsWith('candidate-'))))
                : toolResults.find(r => /^guess-[12]$/.test(r.content));
            if (guess) firstPrediction.add(guess.tool_call_id);
            agentRequests.push({ candidate: Boolean(guess), toolCallIds: toolResults.map(r => r.tool_call_id) });
            if (guess) {
                if (toolResults.at(-1) === guess) delta = tool('candidate-read', 'read', { path: 'input.txt' });
                else if (toolResults.at(-1).tool_call_id === 'candidate-read' && guess.content.startsWith(failingTools ? 'actual-2' : 'guess-2')) {
                    delta = tool('candidate-write', 'write', { path: 'accepted.txt', content: 'candidate content' });
                } else delta = { content: 'candidate done' };
            } else if (!toolResults.length) delta = tool('initial-read', 'read', { path: 'input.txt' });
            else if (toolResults.length <= 2) {
                const step = toolResults.length;
                delta = tool(`authority-${step}`, 'bash', { command: `printf actual-${step}${failingTools ? '; exit 1' : ''}` });
            } else delta = { content: 'authority done' };
        }
        return delta;
    }, {models:['agent','policy'], provider, nativeModels, prompt:'Read a file and run two commands.'});
    if (nativeModels) assert.equal(fs.existsSync(runPath(root, 'models.json')), false);
    const events = await api.events();
    for (const step of [1, 2]) {
        assert.ok(prompts.includes(`predict:printf actual-${step}${failingTools ? '; exit 1' : ''}`), JSON.stringify(prompts) + logs());
        assert.ok(prompts.includes(`match:actual-${step}`), JSON.stringify(prompts));
    }
    // Tool calls stay in the current round until the next model inference.
    for (const prompt of ['extent:0:model', 'extent:0:read', 'extent:1:model', 'extent:1:write', 'extent:2:model']) {
        assert.ok(prompts.includes(prompt), JSON.stringify(prompts));
    }
    const winner = events.find(e => e.event === 'settlement' && e.disposition === 'Promote' && e.hit);
    assert.ok(winner, JSON.stringify(prompts));
    assert.equal(events.findLast(e => e.event === 'authority_changed').branch_id, winner.branch_id);
    assert.deepEqual(await shutdown(), [0, null], logs());
    const session = fs.readFileSync(runPath(root, 'session.jsonl'), 'utf8').trim().split('\n').map(JSON.parse);
    assert.equal(session.filter(e => e.customType === 'notification' && e.content === 'Verified the candidate file write.').length, 1);
    assert.equal(agentRequests.filter(request => !request.candidate).length, 3, JSON.stringify(agentRequests));
    assert.equal(fs.readFileSync(runPath(root, 'workspace/accepted.txt'), 'utf8'), 'candidate content');
});
