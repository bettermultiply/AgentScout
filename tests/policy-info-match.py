import copy
import enum
import inspect
import json
import runpy
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
POLICIES = ROOT / 'assets/policy'
sys.path.insert(0, str(ROOT / 'policy_lib'))

from ascout_policy import schema as schema_mod
from ascout_policy.info_match import is_readonly_action, match_cumulative_info, match_tool_calls
from ascout_policy.verification import match_verification_calls
from ascout_policy.shell_split import match_or_fork_trigger


def bash(command):
    return {'name': 'bash', 'arguments': {'command': command}}


def read(path, **args):
    return {'name': 'read', 'arguments': {'path': path, **args}}


def action(id, call, content='', status='succeeded', **fields):
    return {'action_id': id, 'tool_name': call['name'], 'arguments': call['arguments'],
            'status': status, 'result': {'content': content}, **fields}


EDIT = action('edit', {'name': 'edit', 'arguments': {'path': 'src.py'}}, timestamp_ms=50)
CHECK = 'pytest tests'
MODEL = {'kind': 'model_inference'}
CANDIDATE = {'speculation_kind': 'model_inference', 'full_acceptance_eligible': True}


class FakeModel:
    def __init__(self, reply):
        self.reply = reply

    def model_complete(self, request):
        if self.reply == 'known_check':
            return {'text': json.dumps(json.loads(request['prompt'].rsplit('\n', 1)[-1])['known_check'])}
        return {'text': self.reply}


def _serialize(value):
    if hasattr(value, 'to_dict') and callable(value.to_dict):
        return value.to_dict()
    if isinstance(value, enum.Enum):
        return value.value
    if isinstance(value, list):
        return [_serialize(item) for item in value]
    return value


def _invoke(decisions, decision, entry, data, *, config=None, capabilities=None):
    function = decisions[entry]
    kwargs = {}
    for name in inspect.signature(function).parameters:
        if name == 'policy_config':
            kwargs[name] = copy.deepcopy(config or {})
        elif name == 'capabilities':
            kwargs[name] = capabilities
        else:
            kwargs[name] = schema_mod._unpack_param(decision, name, data)
    return _serialize(function(**kwargs))


ENTRY_DECISIONS = {
    'verify_command': 'admit',
    'baseline_admit': 'admit',
    'predict': 'predict',
    'baseline_predict': 'predict',
    'extent': 'extent',
    'baseline_extent': 'extent',
    'effect': 'effect',
    'match_proposal': 'match',
    'baseline_match': 'match',
    'dispose': 'dispose',
    'baseline_dispose': 'dispose',
    'global_dispose': 'dispose',
    'rebalance': 'rebalance',
}


class InfoMatchTests(unittest.TestCase):
    def test_tool_call_matching_respects_coverage_and_context(self):
        for candidate, authority, expected in (
            ([read('${PWD}/./a//b')], [read('a/b')], 'exact'),
            ([bash("sed -n '1,4p' f")], [read('f', offset=2, limit=2)], 'info_equivalent'),
            ([read('f', limit=2)], [read('f', limit=4)], 'partial_info'),
            ([bash("rg -i 'a|b' .")], [bash('rg -i a src')], 'info_equivalent'),
            ([bash('rg a src')], [bash('rg -i a src')], 'mismatch'),
            ([bash('rg a src | head -5')], [bash('rg a src')], 'mismatch'),
            ([bash('git status')], [bash('git status --short')], 'info_equivalent'),
            ([bash('git status --short')], [bash('git status')], 'mismatch'),
            ([bash('cd src && git status')], [bash('git status --short')], 'mismatch'),
            ([bash(CHECK), read('f')], [read('f'), bash(CHECK)], 'mismatch'),
        ):
            with self.subTest(candidate=candidate, authority=authority):
                self.assertEqual(match_tool_calls(candidate, authority)['kind'], expected)

    def test_cumulative_reads_cover_only_requested_lines(self):
        completed = [read('f', limit=2), read('f', offset=3, limit=2)]
        for limit, matched in ((4, True), (5, False)):
            with self.subTest(limit=limit):
                self.assertEqual(match_cumulative_info(completed, [read('f', limit=limit)])['matched'], matched)

    def test_read_only_batch_rejects_side_effects(self):
        prefix = "rg token src/{first,second}.py; sed -n '1,2p' f; python -V; "
        for command, readonly in (
            ('git status --short', True), ('ls src | head -5', True),
            ('cat f > out', False), ("sed -n '1w out' f", False), ('cat f | tee out', False),
            ('find . -delete', False), ('git diff --output=out', False),
            ('rg --pre=script token src', False), ('echo "$(touch out)"', False),
            ("python -c 'print(1)'", False), ('git status || ls', False),
        ):
            with self.subTest(command=command):
                self.assertEqual(is_readonly_action('bash', {'command': prefix + command}), readonly)

    def test_verification_matching_requires_directional_coverage(self):
        for candidate, authority, matched in (
            (['TMPDIR="$PWD/.tmp" timeout 300 python -m pytest -q tests'], [CHECK], True),
            (['pytest tests/test_*.py'], ['pytest tests/test_a.py::test_one'], True),
            (['pytest tests/test_*.py'], ['pytest tests/sub/test_a.py'], False),
            (['pytest tests/test_a.py'], ['pytest tests/test_*.py'], False),
            (['pytest tests -k smoke'], [CHECK], False),
            ([CHECK], [CHECK + '; git diff --check'], False),
            ([CHECK, 'git diff --check'], [CHECK + '; git diff --check'], True),
            ([CHECK, 'git diff --check; touch f'], [CHECK + '; git diff --check'], False),
        ):
            with self.subTest(candidate=candidate, authority=authority):
                result = match_verification_calls(list(map(bash, candidate)), list(map(bash, authority)))
                self.assertEqual(result['matched'], matched)

    def test_fork_trigger_selects_original_source_offset(self):
        for prefix in (
            "sed -i 's/旧/新/' app.py && ",
            "bash -c 'pytest -q' && sed -i 's/a/b/' app.py && ",
            'pytest --version && ',
            'false && ',
        ):
            with self.subTest(prefix=prefix):
                result = match_or_fork_trigger(prefix + 'pytest -q', lambda stmt: stmt == 'pytest -q')
                self.assertEqual(result.to_dict(), {'statement_offset': len(prefix.encode('utf-8'))})
        self.assertFalse(match_or_fork_trigger('cd sub; pytest | tail', lambda stmt: stmt.startswith('pytest')))


class CodingPolicyTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.decisions = runpy.run_path(str(POLICIES / 'coding/decisions.py'))

    def decide(self, entry, data, *, config=None, capabilities=None):
        return _invoke(self.decisions, ENTRY_DECISIONS[entry], entry, data,
                       config=config, capabilities=capabilities)

    def predict(self, history=(), chance=MODEL, *, process=None, config=None, reply=None, state=None):
        return self.decide('predict', {'chance': chance, 'assumption_set': [],
                                      'context': {**(process or {}), 'history': history, 'policy_state': state or {}}},
                           config=config, capabilities=FakeModel(reply) if reply is not None else None)

    def extent(self, *, next_action=MODEL, completed=(), steps=1, **facts):
        return self.decide('extent', {
            'progress': {'steps_completed': steps, 'phase': next_action['kind']},
            'context': {
                'semantic_facts': {'next_action': next_action, **facts},
                'result_facts': {'completed_tools': completed},
            },
        })

    def match(self, proposal, outcome, *, capabilities=None, **context):
        return self.decide('match_proposal', {'proposal': proposal, 'evidence': {'outcome': outcome},
                                              'context': context}, capabilities=capabilities)

    def dispose(self, *, is_finished=False, config=None, branch_id='cand-1', **context):
        shared = dict(context)
        proposal = shared.pop('candidate_proposal', None) or {}
        candidate = shared.pop('candidate', None) or {}
        authority = shared.pop('authority', None) or {}
        matched = shared.pop('match', None)
        if matched is None:
            match_ctx = {
                'candidate': candidate,
                'authority': authority,
                **{k: v for k, v in shared.items() if k in (
                    'candidate_results', 'history', 'authority_observations',
                    'action_freshness', 'workspace', 'policy_state', 'authority_outcome',
                )},
            }
            matched = self.decide(
                'match_proposal',
                {'proposal': proposal, 'evidence': {'outcome': shared.get('authority_outcome')}, 'context': match_ctx},
                config=config,
            )
        entry = {
            'branch_id': branch_id,
            'chance_id': 'chance-1',
            'operation_id': 'op-1',
            'proposal': proposal,
            'match': matched,
            'is_finished': is_finished,
            'candidate': candidate,
            'yielded': bool(candidate.get('yielded', False)),
            'usage': {},
        }
        for key in ('candidate_results', 'action_writes', 'action_reads', 'unchanged_overlaps'):
            if key in shared:
                entry[key] = shared.pop(key)
        out = self.decide(
            'dispose',
            {'parent_branch_id': 'authority', 'candidates': [entry], 'context': shared},
            config=config,
        )
        return out[branch_id]

    def test_effect_enforces_directory_and_external_boundaries(self):
        for tool, arguments, mode in (
            ('bash', {'command': 'cd sub && cat ../file > ../result'}, 'allow'),
            ('bash', {'command': 'cd sub && cat ../../secret'}, 'deny'),
            ('bash', {'command': 'pytest > ../report.log'}, 'deny'),
            ('bash', {'command': 'cd "$TARGET" && cat ../file'}, 'deny'),
            ('read', {'path': '../file'}, 'deny'),
            ('bash', {'command': 'find /'}, 'deny'),
            ('bash', {'command': 'git push'}, 'block'),
        ):
            with self.subTest(tool=tool, arguments=arguments):
                result = self.decide('effect', {'effect': {'tool': tool, 'arguments': arguments}, 'context': {}})
                self.assertEqual(result['mode'], mode)

    def test_verification_admission(self):
        for command, admitted in (
            ('cargo test', True), ('./runtests.py', True), ('npm run build', True),
            ('TMPDIR="$PWD/.tmp" python -m pytest tests', True),
            ('pytest tests/a.py 2>&1 | tail -n 50', True),
            ('yes | pytest tests/a.py', True),
            ('pytest --basetemp="$OTHER/tmp"', True),
            ('jest --updateSnapshot', True),
            ('git diff', False),
            ('pytest --collect-only', False),
            ('pytest --help', False),
        ):
            with self.subTest(command=command):
                self.assertEqual(self.decide('verify_command', {'op': bash(command)}), admitted)
        for prefix in ("sed -i 's/a/b/' x && ", 'cd /tmp/sub || ',
                       "bash -c 'pytest tests' && sed -i 's/a/b/' x && ",
                       'pytest --version && '):
            with self.subTest(prefix=prefix):
                self.assertEqual(
                    self.decide('verify_command', {'op': bash(prefix + CHECK)}),
                    {'admit': True, 'fork_trigger': {'statement_offset': len(prefix)}},
                )
        self.assertEqual(self.decide('verify_command', {'op': bash(CHECK)}), True)
        self.assertEqual(
            self.decide('verify_command', {'op': bash('export X=$(pwd) && ' + CHECK + '; echo done')}),
            False,
        )

    def test_shell_history_exempts_only_reads_and_verification_from_mutation(self):
        for command, modifies in (
            ("rg token src/{first,second}.py; sed -n '1,2p' f; python -V; ls", False),
            ('pytest tests > test.log; tail test.log', False),
            ('echo hi >> src.py', True), ('sed -i s/x/y/ src.py', True),
            ('cat src.py | tee out', True), ("python -c 'print(1)'", True),
            ('git apply fix.patch', True),
        ):
            for status in ('succeeded', 'failed'):
                with self.subTest(command=command, status=status):
                    result = self.predict([action('shell', bash(command), status=status)])
                    self.assertEqual(result.get('reason') == 'modify_early', modifies)
                    self.assertEqual(result.get('generation') == 'batch', not modifies)

    def test_precheck_uses_latest_command_only_after_confirmation(self):
        latest = 'pytest tests/test_a.py::test_one'
        history = [action('wide', bash(CHECK)), action('focused', bash(latest)), EDIT]
        for reply in (None, 'null', '"ls"'):
            with self.subTest(reply=reply):
                self.assertEqual(self.predict(history, reply=reply)['reason'], 'verification_not_ready')
        proposal, = self.predict(history, reply='known_check')['proposals']
        self.assertEqual(proposal['payload']['tool_calls'], [bash(latest)])
        for process in ({'authority_active_tools': [action('running', bash(latest))]},
                        {'active_branches': [{'proposal_provenance': proposal['provenance']}]},):
            with self.subTest(process=process):
                self.assertEqual(self.predict(history, process=process, reply='known_check')['reason'], 'verification_running')

    def test_compound_check_keeps_possible_mutation_and_can_supply_a_followup(self):
        for prefix in ('patch -p1 < fix.diff; ', "python - <<'PY'\nprint('setup')\nPY\n"):
            with self.subTest(prefix=prefix):
                entry = action('compound', bash(prefix + CHECK), exit_code=0)
                proposal, = self.predict([entry], reply='known_check')['proposals']
                self.assertEqual(proposal['payload']['tool_calls'], [bash(CHECK)])
                invalid = {**entry, 'exit_code': 127, 'status': 'failed'}
                self.assertTrue(self.predict([invalid])['abstain'])

    def test_active_explorer_suppresses_only_exploration(self):
        process = {'active_branches': [CANDIDATE]}
        self.assertEqual(self.predict(process=process)['reason'], 'active_explore_branch')
        result = self.predict([action('check', bash(CHECK)), EDIT], process=process, reply='known_check')
        self.assertEqual(result['proposals'][0]['payload']['tool_calls'], [bash(CHECK)])
        draining = {'active_branches': [{**CANDIDATE, 'yielded': True}]}
        self.assertEqual(self.predict(process=draining)['generation'], 'batch')

    def test_verification_coverage_expires_on_edit_and_requires_a_real_run(self):
        baseline = action('baseline', bash(CHECK))
        failed = action('failed', bash(CHECK), '1 failed', 'failed', exit_code=1,
                        started_at_ms=60, timestamp_ms=70)
        notice = {'role': 'custom', 'custom_type': 'notification', 'content':
                  'Accepted result: Additional message for reference: bash pytest tests\n1 failed'}
        for entry, state, edit_time, covered in (
            (failed, {}, 50, True),
            (notice, {'delivered_results': [failed]}, 50, True),
            (notice, {'delivered_results': [failed]}, 80, False),
            (notice, {}, 50, False),
            ({**failed, 'exit_code': 127}, {}, 50, False),
        ):
            with self.subTest(entry=entry, state=state, edit_time=edit_time):
                history = [baseline, {**EDIT, 'timestamp_ms': edit_time}, entry]
                result = self.predict(history, state=state)
                self.assertEqual(result.get('generation') == 'batch', covered)

    def test_verification_bets_depend_on_unverified_edits(self):
        chance = {'kind': 'bash', **bash(CHECK)}
        write_test = action('write', {'name': 'write', 'arguments': {'path': 'tests/test_src.py'}})
        for history, config, outcomes in (
            ([], {}, [False]), ([EDIT], {}, [False, True]), ([write_test], {}, [False, True]),
            ([EDIT], {'adaptive_dual_tool_speculation': False}, [False]),
            ([EDIT, action('check', bash('python3 -m pytest tests'), result={'exit_code': 0})], {}, [False]),
        ):
            with self.subTest(history=history, config=config):
                proposals = self.predict(history, chance, config=config)['proposals']
                self.assertEqual([p['payload']['isError'] for p in proposals], outcomes)

    def test_dispose_preserves_a_check_only_if_authority_has_not_covered_its_baseline(self):
        focused = 'pytest tests/test_a.py::test_one'
        wide_baseline = action('wide', bash(CHECK), started_at_ms=9, timestamp_ms=10)
        focused_baseline = action('focused', bash(focused), started_at_ms=19, timestamp_ms=20)
        focused_run = action('after-edit', bash(focused), started_at_ms=60, timestamp_ms=65,
                             result={'exit_code': 0})
        report = action('candidate-check', bash(CHECK), started_at_ms=60,
                        result={'exit_code': 0, 'content': '3 passed'})
        for baselines, expected in (([wide_baseline], ['candidate-check']),
                                    ([wide_baseline, focused_baseline], [])):
            with self.subTest(baselines=baselines):
                plan = self.dispose(is_finished=True, candidate=CANDIDATE, candidate_results=[report],
                                    history=[*baselines, EDIT, focused_run])
                self.assertEqual([r['id'] for r in plan.get('results', [])], expected)

    def test_baseline_runs_in_initial_filesystem_without_inheriting_the_command(self):
        context = {'branch': {'is_candidate': False, 'assumption_depth': 0},
                   'user_task': {'prompts': ['fix bug']}, 'policy_state': {}}
        self.assertTrue(self.decide('baseline_admit', {'op': MODEL, 'context': context},
                                    config={'baseline_enabled': True}))
        result = self.decide('baseline_predict', {'chance': MODEL, 'context': context},
                             config={'baseline_enabled': True, 'model': 'deepseek/deepseek-flash'})
        baseline = result['result']['proposals'][-1]
        self.assertEqual(baseline['base_chance_id'], 'initial')
        self.assertNotIn('allow_promote', baseline)
        self.assertEqual(result['policy_state_patch'], {'baseline_prompt_count': 1})
        for command, code, steps, expected in (
            (CHECK, 0, 1, 'stop'), (CHECK, 1, 1, 'stop'), (CHECK, 2, 1, 'continue'),
            (CHECK + ' | tail -5', 0, 1, 'continue'), (CHECK, 2, 4, 'stop'),
        ):
            with self.subTest(command=command, code=code, steps=steps):
                completed = [action('check', bash(command), result={'exit_code': code})]
                data = {'progress': {'steps_completed': steps, 'phase': 'model_inference'},
                        'context': {'semantic_facts': {'workspace': '/workspace', 'proposal_provenance': baseline['provenance']},
                                    'result_facts': {'completed_tools': completed}}}
                self.assertEqual(self.decide('baseline_extent', data), expected)

    def test_extent_allows_only_missing_post_edit_verification(self):
        verification = {'kind': 'tool_execution', **bash(CHECK)}
        passed = action('pass', bash(CHECK), result={'exit_code': 0}, started_at_ms=60)
        for completed, expected in (([], 'stop'), ([EDIT], 'continue'),
                                    ([EDIT, passed], 'stop'), ([passed, {**EDIT, 'timestamp_ms': 70}], 'continue')):
            with self.subTest(completed=completed):
                self.assertEqual(self.extent(next_action=verification, completed=completed,
                                             speculation_kind='tool_execution'), expected)
        self.assertEqual(self.extent(next_action={'kind': 'tool_execution', 'name': 'write'},
                                     speculation_kind='tool_execution'), 'continue')
        self.assertEqual(self.extent(next_action=verification, prediction_kind='predicted_tool_calls',
                                     speculation_kind='model_inference'), 'continue')
        self.assertEqual(self.extent(completed=[passed], prediction_kind='predicted_tool_calls',
                                     speculation_kind='model_inference'), 'stop')
        self.assertEqual(self.extent(next_action={'kind': 'tool_execution', **read('./f')},
                                     completed=[action('read', read('f'))]), 'stop')

    def test_verification_verdict_requires_trustworthy_exit_code(self):
        for fields, winning_label in (
            ({'exit_code': 0, 'status': 'failed'}, 'verification_pass'),
            ({'details': {'exitCode': 1}, 'status': 'succeeded'}, 'expected_test_failure'),
            ({'status': 'succeeded', 'is_error': False}, None),
            ({'exit_code': 2}, None), ({'exit_code': 5}, None), ({'exit_code': 127}, None),
        ):
            for label in ('verification_pass', 'expected_test_failure'):
                for command, preserves_exit in (
                    (CHECK, True), (CHECK + ' | tail -20', False),
                    (CHECK + ' > out.log; tail out.log', False),
                    (CHECK + ' > out.log; rc=$?; tail out.log; exit "$rc"', False),
                ):
                    with self.subTest(fields=fields, label=label, command=command):
                        outcome = {'content': '3 passed\n1 failed', **fields}
                        result = self.match({'provenance': {'label': label}}, outcome,
                                            authority=bash(command))
                        expected = 'compatible' if label == winning_label and preserves_exit else 'incompatible'
                        self.assertEqual(result['verdict'], expected)
        for command, pipestatus, label, expected in (
            (CHECK + ' | tail -20', [1, 0], 'expected_test_failure', 'compatible'),
            (CHECK + ' | tail -20', [1, 0], 'verification_pass', 'incompatible'),
            ('yes | ' + CHECK, [0, 1], 'expected_test_failure', 'compatible'),
            ('yes | ' + CHECK, [0, 0], 'verification_pass', 'compatible'),
        ):
            with self.subTest(command=command, pipestatus=pipestatus, label=label):
                outcome = {'exit_code': 0, 'subcommands': [{'command': command.split(' | ')[0], 'pipeline_commands': command.split(' | '), 'pipestatus': pipestatus}]}
                self.assertEqual(
                    self.match({'provenance': {'label': label}}, outcome, authority=bash(command))['verdict'],
                    expected,
                )

    def test_verification_verdict_matches_executed_checks(self):
        command = 'false && echo skipped; pytest -q; pytest -q tests; echo done'
        records = [
            {'command': 'false', 'exit_code': 1, 'pipestatus': [1]},
            {'command': 'pytest -q', 'exit_code': 0, 'pipestatus': [0]},
            {'command': 'pytest -q tests', 'exit_code': 1, 'pipestatus': [1]},
            {'command': 'echo done', 'exit_code': 0, 'pipestatus': [0]},
        ]
        for observed, truncated, expected in (
            (records, False, 'expected_test_failure'),
            (records[:2] + records[3:], False, None),
            (records, True, None),
            ([{**record, 'exit_code': 0, 'pipestatus': [0]} for record in records], False, 'verification_pass'),
        ):
            for label in ('verification_pass', 'expected_test_failure'):
                with self.subTest(observed=observed, truncated=truncated, label=label):
                    result = self.match({'provenance': {'label': label}}, {
                        'exit_code': 0, 'subcommands': observed, 'subcommands_truncated': truncated,
                    }, authority=bash(command))
                    self.assertEqual(result['verdict'], 'compatible' if label == expected else 'incompatible')

    def test_proactive_verification_waits_promotes_or_discards(self):
        proposal = {'provenance': {'label': 'active_post_edit_test'}, 'payload': {'tool_calls': [bash(CHECK)]}}
        outcome = proposal['payload']
        report = action('check', bash(CHECK), result={'content': '1 passed', 'exit_code': 0})
        running = {**CANDIDATE, 'active_tools': [{**report, 'status': 'running'}]}
        for candidate, entries, is_finished, expected_verdict, disposition in (
            (running, [], False, 'incompatible', {'intent': 'Wait'}),
            (running, [], True, 'incompatible', {'intent': 'Discard'}),
            (CANDIDATE, [], False, 'incompatible', {'intent': 'Discard'}),
            (CANDIDATE, [report], False, 'compatible', {'intent': 'Promote'}),
            (CANDIDATE, [{**report, 'result': {'exit_code': 2}, 'status': 'failed'}], True, 'incompatible', {'intent': 'Discard'}),
            (CANDIDATE, [action('masked', bash(CHECK + ' | tail -20'),
                                result={'exit_code': 0, 'content': '1 passed'})], True, 'incompatible', {'intent': 'Discard'}),
        ):
            with self.subTest(candidate=candidate, entries=entries, is_finished=is_finished):
                matched = self.match(proposal, outcome, candidate=candidate, candidate_results=entries)
                self.assertEqual(matched['verdict'], expected_verdict)
                self.assertEqual(
                    self.dispose(
                        is_finished=is_finished,
                        candidate=candidate,
                        candidate_proposal=proposal,
                        candidate_results=entries,
                        authority_outcome=outcome,
                        match=matched,
                    ),
                    disposition,
                )

    def test_batch_reuse_rejects_verification_without_action_file_dependencies(self):
        source = bash('pytest tests/test_*.py')
        target = {**bash('pytest tests/test_a.py::test_one'), 'id': 'requested'}
        diff = {**bash('git diff --check'), 'id': 'diff'}
        proposal = {'provenance': {'label': 'active_post_edit_test'}, 'payload': {'tool_calls': [source]}}
        report = action('check', source, status='failed', started_at_ms=10,
                        result={'exit_code': 1, 'is_error': True})
        candidate = {**CANDIDATE, 'tool_reuse_eligible': True}
        outcome = {'tool_calls': [diff, target]}
        stable = {'completed_tools_since_fork': []}
        running = {**report, 'status': 'running', 'result': {}}
        for entries, state in (([report], candidate), ([], {**candidate, 'active_tools': [running]})):
            matched = self.match(proposal, outcome, candidate=state,
                                 candidate_results=entries, authority=stable)
            self.assertEqual(matched['verdict'], 'incompatible')

    def test_yield_and_salvage_deliver_only_novel_reads_before_mutation(self):
        shared = action('shared', read('a', limit=4), 'one\ntwo\nthree\nfour')
        authority_read = action('authority', read('a', offset=2, limit=2), 'two\nthree')
        novel = action('novel', read('b'), 'fresh')
        report = action('report', bash(CHECK), '3 passed')
        context = {'candidate_results': [shared, novel, report, EDIT, action('unsafe', read('c'), 'after edit')],
                   'authority_observations': [authority_read], 'authority_outcome': {'tool_calls': [read('a')]}}
        matched = self.match({}, context['authority_outcome'], candidate=CANDIDATE,
                             candidate_results=context['candidate_results'])
        self.assertEqual(self.dispose(is_finished=False, candidate=CANDIDATE, match=matched, **context),
                         {'intent': 'Yield'})
        retired = {**CANDIDATE, 'yielded': True}
        for is_finished, intent in ((False, 'Yield'), (True, 'Salvage')):
            with self.subTest(is_finished=is_finished):
                plan = self.dispose(is_finished=is_finished, candidate=retired, **context)
                self.assertEqual(plan['intent'], intent)
                results = plan['results']
                self.assertEqual([r['id'] for r in results], ['shared', 'novel'])
                notice = results[0]['notification']
                for text in ('one', 'four'):
                    self.assertIn(text, notice)
                for text in ('two', 'three'):
                    self.assertNotIn(text, notice)
        self.assertEqual(self.dispose(is_finished=False, candidate={**retired, 'yielded_action_ids': ['shared', 'novel']},
                                      **context), {'intent': 'Yield'})

    def test_fast_verification_failure_salvages_read_only_results(self):
        chance = {'kind': 'bash', **bash(CHECK)}
        outcome = {'exit_code': 1, 'content': 'AssertionError'}
        for model, entries, intent in (
            ('fixture/fast', [action('read', read('f'), 'diagnostic'), EDIT], 'Salvage'),
            ('fixture/fast', [], 'Discard'), ('', [], 'Promote'),
        ):
            with self.subTest(model=model, entries=entries):
                passed, failed = self.predict([EDIT], chance, config={'fail_candidate_model': model})['proposals']
                self.assertIsNone(passed.get('model'))
                self.assertEqual(failed.get('model'), model or None)
                matched = self.match(failed, outcome, authority=bash(CHECK), candidate_results=entries)
                self.assertEqual(matched['verdict'], 'compatible')
                result = self.dispose(
                    is_finished=True,
                    candidate={'speculation_kind': 'tool_execution', 'full_acceptance_eligible': True},
                    authority=bash(CHECK),
                    candidate_proposal=failed,
                    authority_outcome=outcome,
                    candidate_results=entries,
                    match=matched,
                )
                self.assertEqual(result['intent'], intent)
                if intent == 'Salvage':
                    self.assertEqual([(r['id'], r.get('files', [])) for r in result['results']], [('read', [])])

    def test_fixture_assertions_are_reference_output_only(self):
        edit = action('fixture', {'name': 'write', 'arguments': {'path': 'tests/fixture.py'}})
        candidate = {**CANDIDATE, 'yielded': True}
        for command, code, pipestatus, reportable in (
            (CHECK, 0, None, False), (CHECK, 1, None, True), (CHECK, 2, None, False),
            (CHECK, 5, None, False), (CHECK, 127, None, False), (CHECK, None, None, False),
            (CHECK + " 2>&1 | grep -E '^E ' | head -40", 0, [1, 0, 0], True),
        ):
            with self.subTest(command=command, code=code):
                check = action('check', bash(command), status='failed' if code else 'succeeded',
                               result={'details': {'exitCode': code}, 'content': 'AssertionError: fixture mismatch'})
                if pipestatus:
                    check['result']['subcommands'] = [{'command': CHECK + ' 2>&1', 'pipestatus': pipestatus}]
                plan = self.dispose(is_finished=False, candidate=candidate, candidate_results=[edit, check])
                self.assertEqual(plan['intent'], 'Yield')
                if reportable:
                    report, = plan['results']
                    self.assertEqual((report['id'], report.get('files', [])), ('check', []))
                    self.assertIn('AssertionError: fixture mismatch', report['notification'])
                    again = self.dispose(is_finished=False, candidate={**candidate, 'yielded_action_ids': ['check']},
                                         candidate_results=[edit, check])
                    self.assertEqual(again.get('results', []), [])
                else:
                    self.assertEqual(plan.get('results', []), [])

    def test_readonly_notifications_keep_head_and_tail_under_budget(self):
        entries = [action(str(i), read(f'src/{i}.py'), 'HEAD\n' + 'x' * 200 + '\nTAIL') for i in range(3)]
        plan = self.dispose(is_finished=True, candidate=CANDIDATE, candidate_results=entries,
                            config={'max_notification_chars': 160, 'max_batch_chars': 320})
        self.assertEqual([r['id'] for r in plan['results']], ['0', '1'])
        for result in plan['results']:
            notice = result['notification']
            self.assertLessEqual(len(notice), 160)
            self.assertIn('HEAD', notice)
            self.assertIn('TAIL', notice)

    def test_rebalance_preempts_stale_failed_or_excess_candidates(self):
        old = {'branch_id': 'old', 'started_at_ms': 40, 'yielded': True,
               'speculation_kind': 'model_inference', 'tool_counts': {'failed': 0}}
        recent = {**old, 'branch_id': 'recent', 'started_at_ms': 55}
        failed = {**recent, 'yielded': False, 'tool_counts': {'failed': 2}}
        for active, paused, context, expected in (
            ([recent, old], [], {'waiting_chance': True}, ['old']),
            ([recent], [old], {'authority_recent_actions': [EDIT]}, ['old']),
            ([recent, old], [], {'authority_recent_actions': [{**EDIT, 'status': 'failed'}]}, []),
            ([failed], [], {}, ['recent']),
        ):
            with self.subTest(active=active, paused=paused, context=context):
                result = self.decide('rebalance', {'active': active, 'paused': paused,
                                                     'context': {'scheduling': context}},
                                     config={'max_active_candidates': 2})
                self.assertEqual(result, [{'branch_id': branch, 'action': 'preempt'} for branch in expected])

    def test_candidate_configuration_normalizes_boolean_false_and_disables_zero_count(self):
        result = self.predict(config={'candidate_model': 'fixture/fake', 'candidate_thinking': False})
        self.assertEqual(result['proposals'][0]['thinking'], 'off')
        for count in (0, -1):
            with self.subTest(count=count):
                result = self.predict(config={'candidate_count': count})
                self.assertEqual(result, {'abstain': True, 'reason': 'candidate_count_disabled'})

    def test_manifest_thinking_defaults_are_strings(self):
        try:
            import yaml
        except ModuleNotFoundError as error:
            if error.name != 'yaml':
                raise
            self.skipTest('PyYAML is required to check the policy manifest')
        policy = yaml.safe_load((POLICIES / 'coding/policy.yaml').read_text(encoding='utf-8'))
        for rule in policy['rules']:
            with self.subTest(rule=rule['name']):
                self.assertIsInstance(rule['predict']['defaults']['thinking'], str)

    def test_global_dispose_coordinates_cross_rule_promote_and_deduplicates_notifications(self):
        dup_notice = 'Additional message for reference: read src.py\ndef f(): pass'
        unique_notice = 'Additional message for reference: read tests.py\ndef test_f(): pass'
        out = self.decide('global_dispose', {
            'parent_branch_id': 'authority',
            'candidates': [
                {
                    'branch_id': 'c1',
                    'chance_id': 'ch1',
                    'operation_id': 'op1',
                    'proposal': {},
                    'match': {'verdict': 'incompatible', 'salvageable_results': [{'id': 'a1', 'notification': dup_notice, 'files': []}]},
                    'is_finished': True,
                    'yielded': True,
                    'candidate': {},
                    'usage': {},
                    'local_disposition': {'intent': 'Salvage', 'results': [{'id': 'a1', 'notification': dup_notice, 'files': []}]},
                },
                {
                    'branch_id': 'c2',
                    'chance_id': 'ch2',
                    'operation_id': 'op2',
                    'proposal': {},
                    'match': {
                        'verdict': 'incompatible',
                        'salvageable_results': [
                            {'id': 'a2', 'notification': dup_notice, 'files': []},
                            {'id': 'a3', 'notification': unique_notice, 'files': []},
                        ],
                    },
                    'is_finished': True,
                    'yielded': True,
                    'candidate': {},
                    'usage': {},
                    'local_disposition': {
                        'intent': 'Salvage',
                        'results': [
                            {'id': 'a2', 'notification': dup_notice, 'files': []},
                            {'id': 'a3', 'notification': unique_notice, 'files': []},
                        ],
                    },
                },
            ],
            'context': {},
        })
        self.assertEqual([r['id'] for r in out['c1']['results']], ['a1'])
        self.assertEqual([r['id'] for r in out['c2']['results']], ['a3'])


class ReadonlyHandoffTests(unittest.TestCase):
    def test_handoff_promotes_at_blocked_boundaries_and_discards_finished_candidates(self):
        coding_dir = str(POLICIES / 'coding')
        if coding_dir not in sys.path:
            sys.path.insert(0, coding_dir)
        decisions = runpy.run_path(str(POLICIES / 'coding/specagent.py'))
        results = [action('read', read('src.py'), 'source', action_kind='tool_execution')]
        for status, blocked_reason, verdict, intent in (
            ('finished', None, 'incompatible', 'Discard'),
            ('blocked', 'extent_reached', 'compatible', 'Promote'),
            ('blocked', 'effect_gate', 'compatible', 'Promote'),
        ):
            with self.subTest(status=status, blocked_reason=blocked_reason):
                matched = _invoke(decisions, 'match', 'match_readonly_handoff', {'context': {
                    'candidate': {'branch': {'status': status, 'blocked_reason': blocked_reason}},
                    'candidate_results': results,
                }})
                self.assertEqual(matched['verdict'], verdict)
                plan = _invoke(decisions, 'dispose', 'dispose_readonly_handoff', {
                    'parent_branch_id': 'authority',
                    'candidates': [{
                        'branch_id': 'cand-1',
                        'match': matched,
                        'is_finished': True,
                        'yielded': False,
                        'candidate': {'full_acceptance_eligible': True},
                    }],
                    'context': {},
                })
                self.assertEqual(plan['cand-1']['intent'], intent)
        ordered = _invoke(decisions, 'dispose', 'dispose_readonly_handoff', {
            'parent_branch_id': 'authority',
            'candidates': [
                {
                    'branch_id': 'c1',
                    'match': {'verdict': 'incompatible'},
                    'is_finished': False,
                    'yielded': False,
                    'candidate': {'full_acceptance_eligible': True},
                },
                {
                    'branch_id': 'c2',
                    'match': {'verdict': 'compatible'},
                    'is_finished': True,
                    'yielded': False,
                    'candidate': {'full_acceptance_eligible': True},
                },
            ],
            'context': {},
        })
        self.assertEqual(ordered['c1']['intent'], 'Discard')
        self.assertEqual(ordered['c2']['intent'], 'Promote')


class MountPartitionedSchemaAndTomasuLLMTests(unittest.TestCase):
    def test_mount_partitioned_action_writes_and_reads_schema(self):
        import ascout_policy as ap
        writes = ap.ActionWrites._from_raw({
            'mounts': {
                '/workspace': {'publish': True, 'paths': ['/workspace/target/app']},
                '/tmp': {'publish': False, 'paths': ['/tmp/rustc_abc/rmeta']},
            },
            'by_action': [
                {
                    'action_id': 'act-1',
                    'mounts': {
                        '/workspace': {'paths': ['/workspace/target/app']},
                        '/tmp': {'paths': ['/tmp/rustc_abc/rmeta']},
                    },
                    'truncated': False,
                }
            ],
            'truncated': False,
        })
        self.assertEqual(set(writes.mounts.keys()), {'/workspace', '/tmp'})
        self.assertTrue(writes.mounts['/workspace'].publish)
        self.assertFalse(writes.mounts['/tmp'].publish)
        self.assertEqual(writes.paths, ('/tmp/rustc_abc/rmeta', '/workspace/target/app'))
        self.assertEqual(writes.published_paths, ('/workspace/target/app',))
        self.assertEqual(writes.unpublished_paths, ('/tmp/rustc_abc/rmeta',))
        rec_w = writes.by_action[0]
        self.assertEqual(rec_w.published_paths, ('/workspace/target/app',))
        self.assertEqual(rec_w.unpublished_paths, ('/tmp/rustc_abc/rmeta',))

        reads = ap.ActionReads._from_raw({
            'mounts': {
                '/workspace': {
                    'publish': True,
                    'paths': ['/workspace/src/main.rs'],
                    'dir_listings': ['/workspace/src'],
                },
                '/tmp': {
                    'publish': False,
                    'paths': ['/tmp/rustc_abc/rmeta'],
                },
            },
            'by_action': [
                {
                    'action_id': 'act-1',
                    'mounts': {
                        '/workspace': {
                            'paths': ['/workspace/src/main.rs'],
                            'dir_listings': ['/workspace/src'],
                        },
                        '/tmp': {'paths': ['/tmp/rustc_abc/rmeta']},
                    },
                    'truncated': False,
                }
            ],
            'truncated': False,
        })
        self.assertEqual(reads.mounts['/workspace'].dir_listings, ('/workspace/src',))
        self.assertEqual(reads.dir_listings, ('/workspace/src',))
        self.assertEqual(reads.published_paths, ('/workspace/src/main.rs',))
        self.assertEqual(reads.unpublished_paths, ('/tmp/rustc_abc/rmeta',))
        self.assertEqual(reads.by_action[0].dir_listings, ('/workspace/src',))

    def test_tomasullm_selects_published_non_cache_subset_and_zero_files_for_ephemeral_only(self):
        tomasu = runpy.run_path(str(POLICIES / 'tomasullm/decisions.py'))
        candidate_results = [
            {
                'action_id': 'build-mixed',
                'kind': 'tool_execution',
                'tool_name': 'bash',
                'status': 'succeeded',
                'arguments': {'command': 'cargo build'},
                'exit_code': 0,
                'result': {'is_error': False, 'content': 'Finished dev'},
            },
            {
                'action_id': 'test-tmp-only',
                'kind': 'tool_execution',
                'tool_name': 'bash',
                'status': 'succeeded',
                'arguments': {'command': 'pytest -q'},
                'exit_code': 0,
                'result': {'is_error': False, 'content': '4 passed'},
            },
        ]
        action_writes = {
            'mounts': {
                '/workspace': {
                    'publish': True,
                    'paths': [
                        '/workspace/.pytest_cache/v/cache/lastfailed',
                        '/workspace/target/report.json',
                    ],
                },
                '/tmp': {
                    'publish': False,
                    'paths': ['/tmp/pytest-1/out', '/tmp/rustc_abc/rmeta'],
                },
            },
            'by_action': [
                {
                    'action_id': 'build-mixed',
                    'mounts': {
                        '/workspace': {
                            'paths': [
                                '/workspace/.pytest_cache/v/cache/lastfailed',
                                '/workspace/target/report.json',
                            ],
                        },
                        '/tmp': {'paths': ['/tmp/rustc_abc/rmeta']},
                    },
                    'truncated': False,
                },
                {
                    'action_id': 'test-tmp-only',
                    'mounts': {
                        '/tmp': {'paths': ['/tmp/pytest-1/out']},
                    },
                    'truncated': False,
                },
            ],
            'truncated': False,
        }
        action_reads = {
            'mounts': {
                '/workspace': {'publish': True, 'paths': ['/workspace/src/lib.rs']},
            },
            'by_action': [
                {'action_id': 'build-mixed', 'mounts': {'/workspace': {'paths': ['/workspace/src/lib.rs']}}, 'truncated': False},
                {'action_id': 'test-tmp-only', 'mounts': {'/workspace': {'paths': ['/workspace/src/lib.rs']}}, 'truncated': False},
            ],
            'truncated': False,
        }
        authority_calls = [
            {'id': 'auth-call-1', 'name': 'bash', 'arguments': {'command': 'cargo build'}},
            {'id': 'auth-call-2', 'name': 'bash', 'arguments': {'command': 'pytest -q'}},
        ]
        match_out = _invoke(tomasu, 'match', 'match_runahead', {
            'proposal': {'provenance': {'label': 'tool_runahead'}},
            'evidence': {'outcome': {'is_error': False, 'content': 'ok'}},
            'context': {
                'candidate': {'reused_source_actions': [], 'yielded_action_ids': [], 'tool_reuse_eligible': True},
                'authority': {'tool_calls': authority_calls, 'claimed_targets': []},
                'authority_outcome': {'is_error': False, 'content': 'ok'},
                'candidate_results': candidate_results,
                'action_reads': action_reads,
                'action_writes': action_writes,
                'action_freshness': {'available': True, 'statuses': {'build-mixed': 'fresh', 'test-tmp-only': 'fresh'}},
                'authority_suffix': {'truncated': False, 'action_writes': {'mounts': {}, 'by_action': [], 'truncated': False}},
                'unchanged_overlaps': {'files': [], 'dirs': []},
                'workspace': '/workspace',
            },
        })
        self.assertEqual(match_out['verdict'], 'incompatible')
        self.assertEqual(len(match_out['reusable_tools']), 2)
        self.assertEqual(len(match_out['salvageable_results']), 2)
        disp = _invoke(tomasu, 'dispose', 'dispose_runahead', {
            'parent_branch_id': 'authority',
            'candidates': [{
                'branch_id': 'b1',
                'proposal': {'provenance': {'label': 'tool_runahead'}},
                'match': match_out,
                'is_finished': True,
                'yielded': False,
                'candidate': {'reused_source_actions': [], 'yielded_action_ids': [], 'tool_reuse_eligible': True, 'yielded': False},
                'candidate_results': candidate_results,
                'action_reads': action_reads,
                'action_writes': action_writes,
                'action_freshness': {'available': True, 'statuses': {'build-mixed': 'fresh', 'test-tmp-only': 'fresh'}},
                'unchanged_overlaps': {'files': [], 'dirs': []},
                'action_writer_conflicts': {},
            }],
            'context': {
                'authority_outcome': {'is_error': False, 'content': 'ok'},
                'authority_suffix': {'truncated': False, 'action_writes': {'mounts': {}, 'by_action': [], 'truncated': False}},
                'workspace': '/workspace',
                'policy_config': {},
            },
        })
        salvage = disp['b1']
        self.assertEqual(salvage['intent'], 'Salvage')
        by_id = {r['id']: r for r in salvage['results']}
        # Mixed write transfers ONLY published non-cache file, excluding /tmp and .pytest_cache!
        self.assertEqual(by_id['build-mixed']['files'], ['/workspace/target/report.json'])
        # Ephemeral-only /tmp write transfers zero files!
        self.assertEqual(by_id['test-tmp-only']['files'], [])


    def test_verification_tail_handles_unparseable_commands(self):
        from ascout_policy.verification import verification_tail

        self.assertIsNone(verification_tail("echo 'unterminated"))
        self.assertIsNone(verification_tail("echo ok\x00pytest"))
        self.assertEqual(verification_tail("sed -i 's/a/b/' f && pytest -q"), "pytest -q")



class ModelExplorePolicyTests(unittest.TestCase):
    def setUp(self):
        self.decisions = runpy.run_path(str(POLICIES / 'model_explore/decisions.py'))

    def test_admit_strict_and_read_shift_reentry(self):
        empty_writes = {'mounts': {}, 'by_action': [], 'truncated': False}
        empty_reads = {'mounts': {}, 'by_action': [], 'truncated': False}
        base_ctx = {'workspace': '/ws', 'action_writes': empty_writes, 'action_reads': empty_reads}

        before_edit = {'op': MODEL, 'context': {**base_ctx, 'history': [action('r1', read('src/a.py'), 'a', timestamp_ms=1)]}}
        self.assertIs(_invoke(self.decisions, 'admit', 'admit', before_edit, config={'reenter_on_read_shift': False}), True)
        self.assertIs(_invoke(self.decisions, 'admit', 'admit', before_edit, config={'reenter_on_read_shift': True}), True)

        reread_edited = {'op': MODEL, 'context': {**base_ctx, 'history': [
            action('e1', {'name': 'edit', 'arguments': {'path': 'src/a.py'}}, timestamp_ms=10),
            action('r2', read('src/a.py'), 'a', timestamp_ms=20),
        ]}}
        self.assertIs(_invoke(self.decisions, 'admit', 'admit', reread_edited, config={'reenter_on_read_shift': False}), False)
        self.assertIs(_invoke(self.decisions, 'admit', 'admit', reread_edited, config={'reenter_on_read_shift': True}), False)

        shifted = {'op': MODEL, 'context': {**base_ctx, 'history': [
            action('e1', {'name': 'edit', 'arguments': {'path': 'src/a.py'}}, timestamp_ms=10),
            action('r2', read('src/b.py'), 'b', timestamp_ms=20),
        ]}}
        self.assertIs(_invoke(self.decisions, 'admit', 'admit', shifted, config={'reenter_on_read_shift': False}), False)
        self.assertIs(_invoke(self.decisions, 'admit', 'admit', shifted, config={'reenter_on_read_shift': True}), True)

        edited_again = {'op': MODEL, 'context': {**base_ctx, 'history': [
            action('e1', {'name': 'edit', 'arguments': {'path': 'src/a.py'}}, timestamp_ms=10),
            action('r2', read('src/b.py'), 'b', timestamp_ms=20),
            action('e2', {'name': 'edit', 'arguments': {'path': 'src/b.py'}}, timestamp_ms=30),
        ]}}
        self.assertIs(_invoke(self.decisions, 'admit', 'admit', edited_again, config={'reenter_on_read_shift': True}), False)

    def test_effect_enforces_readonly_workspace_boundary(self):
        for tool, args, expected in (
            ('read', {'path': 'src/a.py'}, 'allow'),
            ('bash', {'command': 'rg token src'}, 'allow'),
            ('edit', {'path': 'src/a.py'}, 'deny'),
            ('write', {'path': 'src/a.py', 'content': 'x'}, 'deny'),
            ('bash', {'command': "sed -i 's/a/b/' src/a.py"}, 'deny'),
            ('read', {'path': '../secret'}, 'deny'),
        ):
            with self.subTest(tool=tool, args=args):
                out = _invoke(self.decisions, 'effect', 'effect', {'effect': {'kind': 'tool_execution', 'tool': tool, 'arguments': args}, 'context': {}})
                self.assertEqual(out['mode'], expected)

    def test_dispose_yields_novel_reads_then_salvages_or_discards(self):
        novel = action('c1', read('src/b.py'), 'def b(): pass', timestamp_ms=20)
        fresh = {'available': True, 'statuses': {'c1': 'fresh'}}
        match_ctx = {
            'candidate': {'speculation_kind': 'model_inference', 'yielded_action_ids': [], 'yielded': False},
            'candidate_results': [novel],
            'history': [],
            'authority_observations': [],
            'action_freshness': fresh,
            'workspace': '/ws',
        }
        match_out = _invoke(self.decisions, 'match', 'match', {
            'proposal': {'provenance': {'label': 'model_explore'}},
            'evidence': {'outcome': {'tool_calls': [read('src/a.py')]}},
            'context': match_ctx,
        })
        self.assertEqual(match_out['verdict'], 'incompatible')
        self.assertEqual([r['id'] for r in match_out['salvageable_results']], ['c1'])

        base_cand = {
            'branch_id': 'b1',
            'proposal': {'provenance': {'label': 'model_explore'}},
            'match': match_out,
            'candidate': {'speculation_kind': 'model_inference', 'yielded_action_ids': [], 'yielded': False},
            'candidate_results': [novel],
            'action_freshness': fresh,
        }

        yielding = _invoke(self.decisions, 'dispose', 'dispose', {
            'parent_branch_id': 'authority',
            'candidates': [{**base_cand, 'is_finished': False}],
            'context': {},
        })
        self.assertEqual(yielding['b1']['intent'], 'Yield')
        self.assertEqual([r['id'] for r in yielding['b1']['results']], ['c1'])

        salvaging = _invoke(self.decisions, 'dispose', 'dispose', {
            'parent_branch_id': 'authority',
            'candidates': [{**base_cand, 'is_finished': True}],
            'context': {},
        })
        self.assertEqual(salvaging['b1']['intent'], 'Salvage')
        self.assertEqual([r['id'] for r in salvaging['b1']['results']], ['c1'])

        yielded_match = _invoke(self.decisions, 'match', 'match', {
            'proposal': {'provenance': {'label': 'model_explore'}},
            'evidence': {'outcome': {'tool_calls': [read('src/a.py')]}},
            'context': {
                **match_ctx,
                'candidate': {'speculation_kind': 'model_inference', 'yielded_action_ids': ['c1'], 'yielded': True},
            },
        })
        self.assertEqual(yielded_match.get('salvageable_results', []), [])

        discarding = _invoke(self.decisions, 'dispose', 'dispose', {
            'parent_branch_id': 'authority',
            'candidates': [{
                **base_cand,
                'match': yielded_match,
                'is_finished': True,
                'candidate': {'speculation_kind': 'model_inference', 'yielded_action_ids': ['c1'], 'yielded': True},
            }],
            'context': {},
        })
        self.assertEqual(discarding['b1']['intent'], 'Discard')


if __name__ == '__main__':
    unittest.main()


class TomasullmPolicyAlignmentTests(unittest.TestCase):
    def setUp(self):
        self.tomasu = runpy.run_path(str(POLICIES / 'tomasullm/decisions.py'))
        self.base_writes = {
            'mounts': {'/workspace': {'publish': True, 'paths': []}},
            'by_action': [
                {'action_id': 'r1', 'mounts': {'/workspace': {'paths': []}}, 'truncated': False},
                {'action_id': 'r2', 'mounts': {'/workspace': {'paths': []}}, 'truncated': False},
            ],
            'truncated': False,
        }
        self.base_reads = {
            'mounts': {'/workspace': {'publish': True, 'paths': ['/workspace/a.py', '/workspace/b.py']}},
            'by_action': [
                {'action_id': 'r1', 'mounts': {'/workspace': {'paths': ['/workspace/a.py']}}, 'truncated': False},
                {'action_id': 'r2', 'mounts': {'/workspace': {'paths': ['/workspace/b.py']}}, 'truncated': False},
            ],
            'truncated': False,
        }
        self.two_reads = [
            {
                'action_id': 'r1',
                'kind': 'tool_execution',
                'tool_name': 'read',
                'status': 'succeeded',
                'arguments': {'path': 'a.py'},
                'result': {'is_error': False, 'content': 'a'},
            },
            {
                'action_id': 'r2',
                'kind': 'tool_execution',
                'tool_name': 'read',
                'status': 'succeeded',
                'arguments': {'path': 'b.py'},
                'result': {'is_error': False, 'content': 'b'},
            },
        ]

    def test_cross_boundary_model_inference_preserves_v_pred_and_keeps_multi_step_yield(self):
        proposal = {
            'provenance': {
                'label': 'tool_runahead',
                'extra': {
                    'pred_signature': {
                        'cmd_class': 'test_compile',
                        'is_error': True,
                        'is_empty': False,
                        'test_symbols': ['test_login'],
                        'source_files': ['auth.py'],
                        'error_codes': ['AssertionError'],
                    },
                },
            },
        }
        model_outcome = {
            'model_action_id': 'm2',
            'content': [{'type': 'text', 'text': 'Let me inspect a.py first.'}],
            'tool_calls': [{'id': 'auth-r1', 'name': 'read', 'arguments': {'path': 'a.py'}}],
        }
        match_out = _invoke(self.tomasu, 'match', 'match_runahead', {
            'proposal': proposal,
            'evidence': {'action_writes': {'paths': [], 'truncated': False}},
            'context': {
                'candidate': {
                    'branch': {'assumption_depth': 1},
                    'yielded': True,
                    'reused_source_actions': [],
                    'yielded_action_ids': [],
                    'tool_reuse_eligible': True,
                },
                'authority': {
                    'arguments': {'command': 'pytest -q'},
                    'tool_calls': model_outcome['tool_calls'],
                    'claimed_targets': [],
                },
                'authority_outcome': model_outcome,
                'candidate_results': self.two_reads,
                'action_reads': self.base_reads,
                'action_writes': self.base_writes,
                'action_freshness': {'available': True, 'statuses': {'r1': 'fresh', 'r2': 'fresh'}},
                'authority_suffix': {'truncated': False, 'action_writes': {'mounts': {}, 'by_action': [], 'truncated': False}},
                'unchanged_overlaps': {'files': [], 'dirs': []},
                'workspace': '/workspace',
            },
        })
        self.assertIsNot(match_out['details']['v_pred'], False)
        disp = _invoke(self.tomasu, 'dispose', 'dispose_runahead', {
            'parent_branch_id': 'authority',
            'candidates': [{
                'branch_id': 'b1',
                'proposal': proposal,
                'match': match_out,
                'is_finished': True,
                'yielded': True,
                'candidate': {
                    'branch': {'assumption_depth': 1},
                    'yielded': True,
                    'reused_source_actions': [],
                    'yielded_action_ids': [],
                    'tool_reuse_eligible': True,
                },
                'candidate_results': self.two_reads,
                'action_writer_conflicts': {},
            }],
            'context': {},
        })
        self.assertEqual(disp['b1']['intent'], 'Yield')
        self.assertEqual([p['source_action_id'] for p in disp['b1']['reuse_tool_result']], ['r1'])

    def test_nested_candidate_promotes_into_parent_while_root_never_promotes_into_authority(self):
        proposal = {
            'provenance': {
                'label': 'tool_runahead',
                'extra': {
                    'pred_signature': {
                        'cmd_class': 'test_compile',
                        'is_error': True,
                        'is_empty': False,
                        'test_symbols': ['test_login'],
                    },
                },
            },
        }
        pass_outcome = {'is_error': True, 'content': 'FAILED tests/test_auth.py::test_login - AssertionError'}

        def run_case(depth, outcome, results=None):
            res = self.two_reads if results is None else results
            cand_facts = {
                'branch': {'assumption_depth': depth},
                'yielded': False,
                'reattached': False,
                'full_acceptance_eligible': True,
                'tool_reuse_eligible': False,
                'reused_source_actions': [],
                'yielded_action_ids': [],
            }
            m_out = _invoke(self.tomasu, 'match', 'match_runahead', {
                'proposal': proposal,
                'evidence': {'outcome': outcome},
                'context': {
                    'candidate': cand_facts,
                    'authority': {'arguments': {'command': 'pytest -q'}, 'tool_calls': [], 'claimed_targets': []},
                    'authority_outcome': outcome,
                    'candidate_results': res,
                    'action_reads': self.base_reads,
                    'action_writes': self.base_writes,
                    'action_freshness': {'available': True, 'statuses': {'r1': 'fresh', 'r2': 'fresh'}},
                    'authority_suffix': {'truncated': False, 'action_writes': {'mounts': {}, 'by_action': [], 'truncated': False}},
                    'unchanged_overlaps': {'files': [], 'dirs': []},
                    'workspace': '/workspace',
                },
            })
            d_out = _invoke(self.tomasu, 'dispose', 'dispose_runahead', {
                'parent_branch_id': 'b1' if depth >= 2 else 'authority',
                'candidates': [{
                    'branch_id': 'cand',
                    'proposal': proposal,
                    'match': m_out,
                    'is_finished': True,
                    'yielded': False,
                    'candidate': cand_facts,
                    'candidate_results': res,
                    'action_writer_conflicts': {},
                }],
                'context': {},
            })
            return m_out, d_out['cand']

        m_nested, d_nested = run_case(2, pass_outcome)
        self.assertEqual(m_nested['verdict'], 'compatible')
        self.assertEqual(d_nested['intent'], 'Promote')

        m_root, d_root = run_case(1, pass_outcome)
        self.assertEqual(m_root['verdict'], 'incompatible')
        self.assertEqual(d_root['intent'], 'Yield')

        m_miss, d_miss = run_case(2, {'is_error': False, 'content': '4 passed'})
        self.assertEqual(m_miss['verdict'], 'incompatible')
        self.assertEqual(d_miss['intent'], 'Discard')

        tainted_results = [*self.two_reads, {
            'action_id': 'bad-edit',
            'kind': 'tool_execution',
            'tool_name': 'edit',
            'status': 'succeeded',
            'arguments': {'path': 'a.py'},
            'result': {'is_error': False, 'content': 'edited'},
        }]
        m_tainted, _ = run_case(2, pass_outcome, results=tainted_results)
        self.assertEqual(m_tainted['verdict'], 'incompatible')

    def test_select_weighted_ranks_by_command_class_and_tool_latency(self):
        est = self.tomasu['_estimate_weight']
        self.assertGreater(est('bash', {'command': 'python3 -m pytest -q'}, {}), est('bash', {'command': 'ls -la'}, {}))
        self.assertGreater(est('bash', {'command': 'ls -la'}, {}), est('bash', {'command': 'mypy src'}, {}))
        self.assertGreater(est('bash', {'command': 'mypy src'}, {}), est('bash', {'command': 'rg foo src'}, {}))

        # Even before PendingChance carries arguments, tool_runahead consults tool_latency['bash'] instead of ''.
        selected = _invoke(self.tomasu, 'select', 'select_weighted', {
            'pending_chances': [
                {'chance_id': 'c-model', 'assumption_depth': 0, 'rule_name': 'model_action_draft', 'speculation_kind': 'model_inference'},
                {'chance_id': 'c-bash', 'assumption_depth': 0, 'rule_name': 'tool_runahead', 'speculation_kind': 'tool_execution'},
            ],
            'context': {
                'scheduling': {'active_candidate_count': 5},
                'tool_latency': {
                    'bash': {'count': 4, 'p50_ms': 10000.0},
                    'model_inference': {'count': 4, 'p50_ms': 500.0},
                },
            },
        }, config={'max_active_candidates': 6})
        self.assertEqual(selected, ['c-bash'])

        selected_fast_bash = _invoke(self.tomasu, 'select', 'select_weighted', {
            'pending_chances': [
                {'chance_id': 'c-bash-fast', 'assumption_depth': 0, 'rule_name': 'tool_runahead', 'speculation_kind': 'tool_execution'},
                {'chance_id': 'c-model-slow', 'assumption_depth': 0, 'rule_name': 'model_action_draft', 'speculation_kind': 'model_inference'},
            ],
            'context': {
                'scheduling': {'active_candidate_count': 5},
                'tool_latency': {
                    'bash': {'count': 4, 'p50_ms': 50.0},
                    'model_inference': {'count': 4, 'p50_ms': 8000.0},
                },
            },
        }, config={'max_active_candidates': 6})
        self.assertEqual(selected_fast_bash, ['c-model-slow'])

    def test_fail_closed_when_freshness_or_read_write_tracking_missing_or_truncated(self):
        bash_res = [{
            'action_id': 'b-cmd',
            'kind': 'tool_execution',
            'tool_name': 'bash',
            'status': 'succeeded',
            'arguments': {'command': 'pytest -q'},
            'exit_code': 0,
            'result': {'is_error': False, 'content': '1 passed'},
        }]
        good_reads = {
            'mounts': {'/workspace': {'publish': True, 'paths': ['/workspace/a.py']}},
            'by_action': [{'action_id': 'b-cmd', 'mounts': {'/workspace': {'paths': ['/workspace/a.py']}}, 'truncated': False}],
            'truncated': False,
        }
        good_writes = {
            'mounts': {'/workspace': {'publish': True, 'paths': []}},
            'by_action': [{'action_id': 'b-cmd', 'mounts': {'/workspace': {'paths': []}}, 'truncated': False}],
            'truncated': False,
        }

        def match_with(*, freshness=None, reads=good_reads, writes=good_writes):
            return _invoke(self.tomasu, 'match', 'match_runahead', {
                'proposal': {'provenance': {'label': 'tool_runahead'}},
                'evidence': {'outcome': {'is_error': False, 'content': 'ok'}},
                'context': {
                    'candidate': {'reused_source_actions': [], 'yielded_action_ids': [], 'tool_reuse_eligible': True},
                    'authority': {'tool_calls': [{'id': 't1', 'name': 'bash', 'arguments': {'command': 'pytest -q'}}], 'claimed_targets': []},
                    'authority_outcome': {'is_error': False, 'content': 'ok'},
                    'candidate_results': bash_res,
                    'action_reads': reads,
                    'action_writes': writes,
                    'action_freshness': freshness or {'available': True, 'statuses': {'b-cmd': 'fresh'}},
                    'authority_suffix': {'truncated': False, 'action_writes': {'mounts': {}, 'by_action': [], 'truncated': False}},
                    'unchanged_overlaps': {'files': [], 'dirs': []},
                    'workspace': '/workspace',
                },
            })

        # 1. Freshness unavailable -> fail closed
        out_unavail = match_with(freshness={'available': False, 'statuses': {}})
        self.assertEqual(out_unavail.get('reusable_tools', []), [])
        self.assertEqual(out_unavail.get('salvageable_results', []), [])

        # 2. Read tracking truncated -> fail closed
        trunc_reads = {
            'mounts': {'/workspace': {'publish': True, 'paths': ['/workspace/a.py']}},
            'by_action': [{'action_id': 'b-cmd', 'mounts': {'/workspace': {'paths': ['/workspace/a.py']}}, 'truncated': True}],
            'truncated': True,
        }
        out_trunc_read = match_with(reads=trunc_reads)
        self.assertEqual(out_trunc_read.get('reusable_tools', []), [])

        # 3. Read tracking missing -> fail closed
        empty_reads = {'mounts': {}, 'by_action': [], 'truncated': False}
        out_no_read = match_with(reads=empty_reads)
        self.assertEqual(out_no_read.get('reusable_tools', []), [])

        # 4. Write tracking missing for bash -> fail closed
        empty_writes = {'mounts': {}, 'by_action': [], 'truncated': False}
        out_no_write = match_with(writes=empty_writes)
        self.assertEqual(out_no_write.get('reusable_tools', []), [])

    def test_quote_safe_canonical_args_streaming_barrier_and_unified_v_act(self):
        canon = self.tomasu['_canonical_arguments']
        self.assertNotEqual(canon({'command': 'rg "a  b" src'}), canon({'command': 'rg "a b" src'}))
        self.assertEqual(canon({'command': 'pytest   -q'}), canon({'command': 'pytest -q'}))

        # Streaming barrier rejects non-speculatable opaque tools (e.g., mcp_deploy)
        admit_opaque = _invoke(self.tomasu, 'admit', 'admit_model_draft', {
            'op': MODEL,
            'context': {
                'branch': {'is_candidate': False, 'assumption_depth': 0},
                'in_flight_inference': {'elapsed_ms': 300, 'output_chars': 80, 'tool_names': ['mcp_deploy']},
            },
        })
        self.assertIs(admit_opaque, False)

        # Error codes mismatch detected when test symbols are absent
        sig_consistent = self.tomasu['_signatures_consistent']
        self.assertFalse(sig_consistent(
            {'cmd_class': 'test_compile', 'is_error': True, 'error_codes': ['SyntaxError']},
            {'cmd_class': 'test_compile', 'is_error': True, 'error_codes': ['ImportError']},
        ))

        # Schema version mismatch rejected in V_record
        bad_schema_res = [{
            **self.two_reads[0],
            'result': {'is_error': False, 'content': 'a', 'schema_version': 999},
        }]
        out_schema = _invoke(self.tomasu, 'match', 'match_runahead', {
            'proposal': {'provenance': {'label': 'model_action_draft'}},
            'evidence': {},
            'context': {
                'candidate': {'reused_source_actions': [], 'yielded_action_ids': [], 'tool_reuse_eligible': True},
                'authority': {'tool_calls': [{'id': 't1', 'name': 'read', 'arguments': {'path': 'a.py'}}], 'claimed_targets': []},
                'authority_outcome': {},
                'candidate_results': bad_schema_res,
                'action_reads': self.base_reads,
                'action_writes': self.base_writes,
                'action_freshness': {'available': True, 'statuses': {'r1': 'fresh'}},
                'authority_suffix': {'truncated': False, 'action_writes': {'mounts': {}, 'by_action': [], 'truncated': False}},
                'unchanged_overlaps': {'files': [], 'dirs': []},
                'workspace': '/workspace',
            },
        })
        self.assertEqual(out_schema.get('reusable_tools', []), [])

        # model_action_draft reuses independent reads even when emitted in swapped order
        out_swapped = _invoke(self.tomasu, 'match', 'match_runahead', {
            'proposal': {'provenance': {'label': 'model_action_draft'}},
            'evidence': {},
            'context': {
                'candidate': {
                    'tool_calls': [
                        {'name': 'read', 'arguments': {'path': 'a.py'}},
                        {'name': 'read', 'arguments': {'path': 'b.py'}},
                    ],
                    'reused_source_actions': [],
                    'yielded_action_ids': [],
                    'tool_reuse_eligible': True,
                },
                'authority': {
                    'tool_calls': [
                        {'id': 'auth-b', 'name': 'read', 'arguments': {'path': 'b.py'}},
                        {'id': 'auth-a', 'name': 'read', 'arguments': {'path': 'a.py'}},
                    ],
                    'claimed_targets': [],
                },
                'authority_outcome': {},
                'candidate_results': self.two_reads,
                'action_reads': self.base_reads,
                'action_writes': self.base_writes,
                'action_freshness': {'available': True, 'statuses': {'r1': 'fresh', 'r2': 'fresh'}},
                'authority_suffix': {'truncated': False, 'action_writes': {'mounts': {}, 'by_action': [], 'truncated': False}},
                'unchanged_overlaps': {'files': [], 'dirs': []},
                'workspace': '/workspace',
            },
        })
        self.assertEqual(len(out_swapped['reusable_tools']), 2)
