import assert from 'node:assert/strict';
import fs from 'node:fs';
import {join} from 'node:path';
import {test} from 'node:test';
import {controlFixture, runPath} from './control-plane-fixture.mjs';

const bindings = {
    admit: { include: [{kind: 'tool', name: 'bash', max_depth: 1}], check: {file: 'decisions.py', function: 'check_admission'} },
    extent: { inputs: ['context.semantic_facts'] },
    predict: { inputs: ['context.history'] }, launch: {}, effect: {},
    match: { function: 'match_result', inputs: ['context.authority_outcome'] },
    dispose: { inputs: ['context.candidate_results'] },
};
const entry = name => ({file: 'decisions.py', function: name});
for (const [name, binding] of Object.entries(bindings)) {
    if (name !== 'admit') Object.assign(binding, entry(binding.function ?? name));
}
const policy = `
METRICS = False

def complete(capabilities, prompt):
    return capabilities.model_complete({'provider': 'fixture', 'model': 'policy', 'prompt': prompt, 'max_tokens': 16})['text']

def check_admission(data, *, policy_config, capabilities):
    ctx = data['context']
    state = ctx['branch']
    if METRICS:
        counts = ctx['action_counts']
        assert counts['read'] == 1 and counts['model_inference'] >= 2
        assert ctx['action_writes']['paths'] == []
    else:
        assert 'action_counts' not in ctx and 'action_writes' not in ctx
    return (not state['is_candidate'] and state['assumption_depth'] == 0
            and state['tool_counts'].get('read', {}).get('succeeded') == 1
            and any(a['kind'] == 'tool_execution' and a['name'] == 'read' for a in state['recent_actions']))

def select(data, *, policy_config, capabilities):
    context = data['context']['scheduling']
    assert context['pending_chance_count'] >= len(data['pending_chances'])
    assert context['active_candidate_count'] == len(context['active_branches'])
    assert context['blocked_candidate_count'] <= context['active_candidate_count']
    for branch in context['active_branches']:
        assert set(branch) == {'branch_id', 'chance_id', 'assumption_depth', 'status'}
    return [c['chance_id'] for c in data['pending_chances']]

def rebalance(data, *, policy_config, capabilities):
    return []

def extent(data, *, policy_config, capabilities):
    progress = data['progress']
    ctx = data['context']
    assert set(progress) == {'steps_completed', 'phase'}
    facts = ctx['semantic_facts']
    assert facts['next_action_kind'] == progress['phase']
    if METRICS:
        counts = ctx['action_counts']
        writes = ctx['action_writes']
        if progress['steps_completed'] == 0:
            assert counts['read'] == 0 and counts['write'] == 0 and writes['by_action'] == []
        if counts['write']:
            import posixpath
            path, = writes['paths']
            assert path.startswith('/') and path == posixpath.normpath(path) and path.endswith('/accepted.txt')
            assert writes == {'by_action': [{'action_id': 'candidate-write', 'paths': [path], 'truncated': False}],
                              'paths': [path], 'truncated': False}
    assert complete(capabilities, 'extent:' + str(progress['steps_completed']) + ':' + facts['next_action_name']) == 'ok'
    return 'continue'

def predict(data, *, policy_config, capabilities):
    history = data['context']['history']
    assert 0 < len(history) <= 30
    assert any(item.get('role') == 'user' for item in history)
    payload = complete(capabilities, 'predict:' + data['chance']['arguments']['command'])
    return {'proposals': [{'payload': payload}], 'generation': 'batch'}

def launch(data, *, policy_config, capabilities):
    authority = data['authority']
    assert set(authority) == {'branch_id', 'status', 'assumption_depth', 'turn_active', 'steps_completed'}
    assert authority['branch_id'] == 'authority' and authority['turn_active']
    for branch in data['candidates']:
        assert set(branch) == {'branch_id', 'chance_id', 'status', 'assumption_depth',
                               'speculation_kind', 'proposal_provenance', 'allow_promote', 'active_tools'}
    return True

def effect(data, *, policy_config, capabilities):
    assert 'user_task' in data['context']
    return {'mode': 'allow'}

def match_result(data, *, policy_config, capabilities):
    outcome = data['context']['authority_outcome']
    assert outcome['tool_name'] == 'bash' and 'details' in outcome
    assert 'command' in outcome['arguments']
    actual = outcome['content'][0]['text']
    # The second proposal is ready to accept after the candidate's next
    # inference sees its write result. Use reported progress as evidence.
    if actual == 'actual-2' and len(data['context']['candidate']['usage'] or []) < 3:
        return {'verdict': 'indeterminate'}
    assert complete(capabilities, 'match:' + actual) == 'ok'
    return {'verdict': 'compatible' if actual == 'actual-2' else 'incompatible'}

def dispose(data, *, policy_config, capabilities):
    for result in data['context']['candidate_results']:
        if result.get('tool_name') == 'read':
            assert result['arguments']['path'] == 'input.txt' and 'details' in result
    if data['resolution'] == 'accepted':
        assert any(result.get('tool_name') == 'write' for result in data['context']['candidate_results'])
        return {'actions': [{'intent': 'Promote', 'notification': 'Verified the candidate file write.'}]}
    if data['resolution'] == 'indeterminate':
        return {'actions': []}
    return {'actions': [{'intent': 'Discard'}]}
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
            .replace("    return {'proposals': [{'payload': payload}], 'generation': 'batch'}", `    step = payload[-1]
    payload = {'content': [{'type': 'text', 'text': 'actual-' + step + '\\n\\nCommand exited with code 1'}], 'isError': step == '2'}
    return {'proposals': [{'payload': payload}], 'generation': 'batch'}`)
            .replace("    actual = outcome['content'][0]['text']", `    actual = outcome['content'][0]['text'].split('\\n', 1)[0]
    predicted = data['proposal']['payload']
    assert outcome['details']['exitCode'] == 1 and outcome['is_error']
    assert predicted['content'] == outcome['content']`)
            .replace("actual == 'actual-2' and len(data['context']['candidate']['usage'] or []) < 3", "len(data['context']['candidate']['usage'] or []) < (3 if actual == 'actual-2' else 1)")
            .replace("'compatible' if actual == 'actual-2' else 'incompatible'", "'compatible' if predicted['isError'] == outcome['is_error'] else 'incompatible'")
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
