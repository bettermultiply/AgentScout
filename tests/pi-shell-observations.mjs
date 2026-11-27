import assert from 'node:assert/strict';
import {spawnSync} from 'node:child_process';
import {mkdtempSync, mkdirSync, rmSync, writeFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {environmentTools} from '../instrumentation/pi/tools.ts';

const workspace = mkdtempSync(join(tmpdir(), 'ascout-shell-'));
try {
    mkdirSync(join(workspace, 'files'));
    for (const name of ['importer', 'inspect', 'other', 'next']) {
        writeFileSync(join(workspace, 'files', name),
            Array.from({length: 500}, (_, index) => `${name}-${index+1}\n`).join(''));
    }
    let calls = 0;
    const bash = environmentTools({async operation(_branch, _id, name, args, _context, _signal, update) {
        assert.equal(name, 'exec');
        calls++;
        const result = spawnSync('/bin/bash', ['-c', args.command], {cwd:workspace});
        for (const stream of ['stdout', 'stderr']) {
            const bytes = result[stream];
            for (let offset = 0; offset < bytes.length; offset += 17) {
                update({stream, bytes:bytes.subarray(offset, offset+17)});
            }
        }
        return {exit_code:result.status};
    }}, 'test', () => null, 'test').find(tool => tool.name === 'bash');

    const entries = [];
    async function run(command) {
        const normal = spawnSync('/bin/bash', ['-c', command], {cwd:workspace, encoding:'utf8'});
        const args = {command};
        const result = await bash.execute(String(entries.length), args);
        assert.equal(calls, entries.length+1);
        assert.deepEqual(result.details, {exitCode: normal.status});
        assert.equal(result.structuredContent, normal.stdout + normal.stderr +
            (normal.status ? `\n\nCommand exited with code ${normal.status}` : ''));
        entries.push({tool_name:'bash', action_id:String(entries.length), arguments:args,
            status:normal.status ? 'failed' : 'succeeded', result});
    }

    await run("cat files/importer; sed -n '310,455p' files/inspect; sed -n '75,110p;210,340p' files/other; grep -Hn next files/next | tail -5");
    await run('sed -n 1,120p files/importer; sed -n 230,300p files/importer; sed -n 370,420p files/inspect; sed -n 420,500p files/next');
    await run("cat > probe.py <<'PY'\nprint(type(property()).__name__)\nPY\npython3 probe.py; sed -n 200,235p files/importer");
    await run('sed -n 120,300p files/inspect; cat files/missing 2>/dev/null; cat files/other >/dev/null; ls files | head -2; sed -n 1,4p files/next');
    await run("x=held; cd files && false && printf nope || printf '%s:%s\\n' \"$?\" \"$x\"; printf '%s\\n' 'a;b' | cat; cat missing 2>/dev/null; head -2 next");
    await run('cd absent 2>/dev/null && cat files/importer || head -2 files/other; false');
    await run("printf '%s\\n' '中文'; printf '%s\\n' 'é' >&2; head -2 files/other");
    await run("printf '%s\\n' 'different' > files/importer; cat files/importer");
    writeFileSync(join(workspace, 'files', 'importer'), 'different\n');
    await run('cat files/importer; head -2 files/other; sed -n 2,3p files/importer');

    const check = spawnSync('python3', ['-c', `
import json
import sys
from ascout_policy.shell_observations import split_literal_and
import decisions

authority, duplicate, experiment, redirects, state, failure, unicode, mutated, conflict = json.load(sys.stdin)
def reference(entry, history=()):
    result, = decisions._readonly_results([entry], None, list(history))
    output, = decisions._safe_results([result], {}, set())
    assert output['files'] == []
    return output['notification']

output = reference(duplicate, [authority])
assert all(label in output for label in ('importer-1', 'importer-230', 'inspect-370', 'next-420', 'next-500'))
assert 'property' in reference(experiment) and 'importer-200' in reference(experiment)
assert 'other-1' in reference(failure)
assert 'different' in reference(mutated, [authority])
assert 'different' in reference(conflict, [authority])
notice = reference(duplicate)
prior = dict(duplicate, notification=notice, source_branch_id='candidate-1')
assert not decisions._readonly_results([duplicate], None, [authority, prior])
assert split_literal_and('head -n 1 files/importer && echo done && pwd') == ['head -n 1 files/importer', 'echo done', 'pwd']
for source in ('echo $PWD && pwd', 'echo $(pwd) && pwd', 'cd files && pwd', 'export X=1 && pwd',
               'echo x | cat && pwd', 'echo x > f && pwd', 'echo x || pwd', 'echo x; pwd && pwd', 'touch f && cat f'):
    assert split_literal_and(source) is None, source
secret = {'tool_name':'bash', 'arguments':{'command':'echo prefix; printenv EXAMPLE_TOKEN'},
          'result':{'content':'prefix\\nfixture-secret\\n','details':{'exitCode':0}}}
assert not decisions._readonly_results([secret], None, [])
`], {input:JSON.stringify(entries), encoding:'utf8',
        env:{...process.env, PYTHONPATH:'policy_lib:assets/policy/coding'}});
    assert.equal(check.status, 0, check.stderr);
    console.log('Bash candidate observation regressions passed');
} finally {
    rmSync(workspace, {recursive:true, force:true});
}
