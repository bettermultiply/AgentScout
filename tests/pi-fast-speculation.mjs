import assert from 'node:assert/strict';
import fs from 'node:fs';
import { join } from 'node:path';
import { test } from 'node:test';
import { controlFixture, waitFor } from './control-plane-fixture.mjs';

const guess = 'predicted result';
const entry = name => ({function: name});
const rule = {
    name: 'bash',
    admit: {include: [{kind: 'tool', name: 'bash', max_depth: 1}]},
    ...Object.fromEntries(['extent', 'predict', 'launch', 'effect', 'match', 'dispose']
        .map(name => [name, entry(name)])),
};
const implementations = [
    "from __future__ import annotations",
    "import ascout_policy as ap",
    "",
    "def select(pending_chances: list[ap.PendingChance]) -> list[str]:",
    "    return [chance.chance_id for chance in pending_chances]",
    "",
    "def launch() -> bool:",
    "    return True",
    "",
    `def predict() -> ap.PredictBatch:
    return ap.PredictBatch([ap.Proposal(payload=${JSON.stringify(guess)})])`,
    "",
    "def extent() -> ap.Extent:",
    "    return ap.Extent.CONTINUE",
    "",
    "def effect() -> ap.Effect:",
    "    return ap.Effect.allow()",
    "",
    "def rebalance() -> list[ap.RebalanceAction]:",
    "    return []",
    "",
    "def match(authority_outcome) -> ap.Match:",
    "    return ap.Match.VERDICT()",
    "",
    "def dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:",
    "    return ap.Dispose({c.branch_id: ap.Promote() if (c.match.verdict == ap.MatchVerdict.COMPATIBLE and not c.yielded and c.candidate.full_acceptance_eligible) else ap.Discard() for c in candidates})",
].join('\n') + '\n';

for (const scenario of ['hit', 'miss', 'bind']) test('candidate environment ' + scenario, {timeout:30000}, async t => {
    const bind = scenario === 'bind', hit = scenario === 'hit';
    const file = (root, name) => join(root, 'workspace', name);
    let predicted = false, read = false;
    const {root, api} = await controlFixture(t, (root, write) => {
        const dir = join(root, 'policy');
        fs.mkdirSync(dir);
        write('a.txt', 'before\n');
        fs.writeFileSync(join(dir, 'decisions.py'), implementations.replace('VERDICT', hit ? 'compatible' : 'incompatible'));
        const policy = join(dir, 'policy.yaml');
        fs.writeFileSync(policy, JSON.stringify({version:1, language:'python', files:['decisions.py'], select:entry('select'), rebalance:entry('rebalance'), rules:[rule]}));
        return policy;
    }, async (messages, _model, root, _thinking, _onAbort, observe) => {
        const result = messages.findLast(message => message.role === 'tool');
        const call = (id, name, args) => ({tool_calls:[{index:0,id,type:'function',function:{name,arguments:JSON.stringify(args)}}]});
        if (!result) return call('write-1', 'bash', {command: bind
            ? "printf 'after\\n' > a.txt; for i in $(seq 1 180); do [ ! -f '" + join(root, 'release') + "' ] || break; sleep .05; done; printf parent"
            : 'sleep 0.5; printf parent'});
        if (result.content === guess) {
            predicted = true;
            if (bind) {
                await waitFor(() => observe(e => e.event === 'action_started' && e.branch_id === 'authority' && e.name === 'bash'), 'authority executes bash');
                return call('candidate-read', 'read', {path:'a.txt'});
            }
        }
        if (result.tool_call_id === 'candidate-read') {
            assert.equal(result.content.trim(), 'before');
            read = true;
            fs.writeFileSync(join(root, 'release'), '');
        }
        return {content:'done'};
    }, {models:['agent'], prompt:'Inspect the workspace'});
    const events = await api.events();
    const candidate = events.find(e => e.event === 'branch_created' && e.parent_branch_id === 'authority')?.branch_id;
    assert.ok(candidate && predicted);
    assert.equal(read, bind);
    assert.equal(events.some(e => e.event === 'environment_changed' && e.branch_id === candidate && e.independent_instance === true), bind);
    assert.equal(events.findLast(e => e.event === 'authority_changed').branch_id, hit ? candidate : 'authority');
    assert.equal(fs.readFileSync(file(root, 'a.txt'), 'utf8'), bind ? 'after\n' : 'before\n');
});
