from inspect import signature
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

import ascout_policy as ap

with patch.object(sys, 'path', [str(Path(__file__).resolve().parents[2] / 'assets/policy/coding'), *sys.path]):
    import decisions
    import model_explore


def candidate(branch, offset, text, *, finished=True, rule='model_explore'):
    delivery = ap.DeliveredResult(id='read', notification=text, files=())
    return ap.DisposeCandidate._from_raw({
        'branch_id': branch, 'rule_name': rule, 'is_finished': finished,
        'match': ap.Match.incompatible({}, salvageable_results=[delivery]).to_dict(),
        'local_disposition': {'intent': 'Salvage' if finished else 'Yield',
                              'results': [{'id': 'read', 'notification': text, 'files': []}]},
        'candidate_results': [{'action_id': 'read', 'name': 'read', 'status': 'succeeded',
                               'arguments': {'path': 'src/main.rs', 'offset': offset, 'limit': 10}}],
    })


class ModelExploreTest(unittest.TestCase):
    def test_coding_admissions_distinguish_workspace_edits_from_temporary_writes(self):
        workspace = '/workspace'
        task = ap.UserTask(('Fix the issue',))
        state = ap.PolicyState()
        read = ap.ToolRecord._from_raw({
            'name': 'read', 'status': 'succeeded', 'arguments': {'path': 'src/other.py'},
        })
        for path, edited in (
            ('/var/tmp/ascout-live/work/output/tmp/repro.py', False),
            ('/home/agent/.cache/repro.py', False),
            ('/workspace/.pytest_cache/state', False),
            ('src/../../repro.py', False),
            ('/workspace/src/main.py', True),
            ('src/main.py', True),
        ):
            edit = ap.ToolRecord._from_raw({
                'action_id': 'write', 'name': 'edit', 'status': 'succeeded',
                'arguments': {'path': path},
            })
            history = [edit, read]
            writes = ap.ActionWrites._from_raw({'by_action': [{
                'action_id': 'write', 'mounts': {'workspace': {'paths': [path]}},
            }]})
            with self.subTest(path=path, rule='baseline_verification'):
                self.assertEqual(decisions.baseline_admit(task, state, history, writes, workspace), edited)
            with self.subTest(path=path, rule='test_ahead'):
                self.assertEqual(decisions.test_ahead_admit(history, writes, workspace, ap.PolicyState()), edited)
            for records in (writes, ap.ActionWrites()):
                with self.subTest(path=path, rule='model_explore', recorded=bool(records.by_action)):
                    self.assertEqual(decisions.model_explore_admit(history, records, workspace, {}), not edited)

    def test_select_reserves_remaining_slots_for_other_rules(self):
        rules = ['model_explore'] * 3 + ['baseline_verification', 'bash_verification', 'test_ahead']
        pending = [ap.PendingChance._from_raw({'chance_id': str(i), 'rule_name': rule})
                   for i, rule in enumerate(rules)]

        def select(active_rules, config):
            scheduling = ap.SchedulingView._from_raw({
                'active_candidate_count': len(active_rules),
                'active_branches': [{'proposal_provenance': {'label': rule}} for rule in active_rules],
            })
            # The runtime applies the YAML global cap after the Python function returns.
            return decisions.select(pending, scheduling, config)[:4 - len(active_rules)]

        self.assertEqual(select([], {}), ['0', '1', '3', '4'])
        self.assertEqual(select(['model_explore'], {}), ['0', '3', '4'])
        self.assertEqual(select(['model_explore', 'model_explore'], {}), ['3', '4'])
        self.assertEqual(select([], {'max_active_model_explore': 1}), ['0', '3', '4', '5'])

    def test_admit_sleeps_until_authority_explores_new_code(self):
        history = []
        writes = ap.ActionWrites._from_raw(None)
        reads = ap.ActionReads._from_raw(None)

        def admit():
            return model_explore.admit(history, writes, '/repo', {}, action_reads=reads)

        def turn(*calls):
            history.append(ap.ToolRecord._from_raw({'role': 'assistant'}))
            for name, args in calls:
                history.append(ap.ToolRecord._from_raw({
                    'action_id': str(len(history)), 'name': name, 'status': 'succeeded',
                    'arguments': args,
                }))

        turn()
        self.assertFalse(admit())
        turn(('read', {'path': 'src/main.py', 'offset': 1, 'limit': 10}),
             ('read', {'path': 'src/main.py', 'offset': 11, 'limit': 10}))
        self.assertTrue(admit())
        turn(('read', {'path': '/repo/src/main.py', 'offset': 5, 'limit': 12}))
        self.assertFalse(admit())
        turn(('bash', {'command': "python -c 'import main'"}))
        self.assertFalse(admit())
        turn(('bash', {'command': "python - <<'PY'\nimport main\nPY"}))
        self.assertFalse(admit())
        turn(('bash', {'command': 'git status --short && git log -1'}))
        self.assertFalse(admit())
        turn(('bash', {'command': 'pytest'}), ('read', {'path': 'src/other.py'}))
        self.assertTrue(admit())
        turn()
        self.assertFalse(admit())
        turn(('bash', {'command': 'rg new_symbol src | head -30'}))
        self.assertTrue(admit())
        turn(('bash', {'command': 'rg new_symbol src | head -30'}))
        self.assertFalse(admit())
        turn(('bash', {'command': 'rg newer_symbol src | head -30'}))
        self.assertTrue(admit())
        history.append(ap.ToolRecord._from_raw({
            'name': 'read', 'status': 'succeeded', 'source_branch_id': 'scout',
            'arguments': {'path': 'src/not_read_by_authority.py'},
        }))
        turn()
        self.assertFalse(admit())
        turn(('read', {'path': 'src/not_read_by_authority.py'}))
        self.assertTrue(admit())

    def test_post_edit_admit_requires_new_read_of_untouched_code_in_latest_turn(self):
        history = []

        def turn(*calls):
            history.append(ap.ToolRecord._from_raw({'kind': 'model_inference'}))
            for name, args in calls:
                history.append(ap.ToolRecord._from_raw({
                    'action_id': str(len(history)), 'name': name, 'status': 'succeeded',
                    'arguments': args,
                }))

        def admit():
            return model_explore.admit(history, ap.ActionWrites._from_raw(None), '/repo',
                                       {'reenter_on_read_shift': True})

        turn(('read', {'path': 'src/known.py'}), ('edit', {'path': 'src/a.py'}))
        self.assertFalse(admit())
        read_b = ('read', {'path': 'src/b.py', 'offset': 1, 'limit': 10})
        turn(read_b)
        self.assertTrue(admit())
        turn(read_b)
        self.assertFalse(admit())
        for command in ('pytest', "python -c 'import main'"):
            turn(('bash', {'command': command}))
            self.assertFalse(admit())
        turn(('read', {'path': 'src/a.py'}))
        self.assertFalse(admit())
        turn(('read', {'path': 'src/known.py'}))
        self.assertFalse(admit())
        turn(('read', {'path': 'tests/test_b.py'}))
        self.assertTrue(admit())
        turn(('read', {'path': 'src/c.py'}), ('edit', {'path': 'src/a.py'}))
        self.assertFalse(admit())
        turn(('bash', {'command': 'cat tests/test_b.py src/a.py'}))
        self.assertFalse(admit())
        turn(('bash', {'command': 'rg test_help src/a.py | head -30'}))
        self.assertFalse(admit())
        turn(('bash', {'command': 'rg test_help | head -30'}))
        self.assertTrue(admit())
        turn(('bash', {'command': 'rg test_help | head -30'}))
        self.assertFalse(admit())
        turn(('grep', {'path': 'src/a.py', 'pattern': 'new'}))
        self.assertFalse(admit())
        turn(('glob', {'path': 'tests', 'pattern': '*.py'}))
        self.assertTrue(admit())
        turn(('glob', {'path': '/repo/tests', 'pattern': '*.py'}))
        self.assertFalse(admit())

    def test_coding_admit_does_not_request_action_reads(self):
        self.assertNotIn('action_reads', signature(decisions.model_explore_admit).parameters)

    def test_read_shift_evidence_is_optional(self):
        history = [ap.ToolRecord._from_raw({'action_id': 'read', 'name': 'read', 'status': 'succeeded',
                                            'arguments': {'path': 'written.py'}})]
        writes = ap.ActionWrites._from_raw({'by_action': [{'action_id': 'earlier', 'mounts': {
            'workspace': {'paths': ['written.py'], 'publish': True},
        }}]})
        reads = ap.ActionReads._from_raw({'by_action': [{'action_id': 'read', 'mounts': {
            'workspace': {'paths': ['other.py'], 'publish': True},
        }}]})
        for reenter in (False, True):
            config = {'reenter_on_read_shift': reenter}
            with self.subTest(reenter=reenter):
                self.assertFalse(model_explore.admit(history, writes, workspace='/repo', policy_config=config))
                self.assertEqual(model_explore.admit(history, writes, action_reads=reads, workspace='/repo',
                                                     policy_config=config), reenter)

    def test_writes_outside_history_tail(self):
        history = [ap.ToolRecord._from_raw({'action_id': str(i), 'name': 'read', 'status': 'succeeded',
                                            'arguments': {'path': 'src/main.rs'}}) for i in range(64)]
        writes = ap.ActionWrites._from_raw({'by_action': [{'action_id': 'earlier', 'mounts': {
            'workspace': {'paths': ['src/main.rs'], 'publish': True},
        }}]})
        self.assertFalse(model_explore.admit(history, writes, '/repo', {}))
        config = {'reenter_on_read_shift': True}
        self.assertFalse(model_explore.admit(history, writes, '/repo', config))
        history[0] = ap.ToolRecord._from_raw({'action_id': '0', 'name': 'read', 'status': 'succeeded',
                                             'arguments': {'path': 'README.md'}})
        self.assertTrue(model_explore.admit(history, writes, '/repo', config))
        unknown = ap.ActionWrites._from_raw({'by_action': [{'action_id': 'earlier', 'truncated': True}]})
        self.assertFalse(model_explore.admit(history, unknown, '/repo', {}))

    def test_match_omits_previously_delivered_shell_reads(self):
        def record(command, output=None):
            raw = {'tool_name': 'bash', 'arguments': {'command': command},
                   'status': 'succeeded', 'exit_code': 0}
            if output is not None:
                raw.update(action_id='new', output_text=output)
            return raw

        state = ap.PolicyState({'delivered_results': [record(
            'sed -n 310,345p file; sed -n 480,530p file',
        )]})
        match = decisions.model_explore_match
        cases = (
            ('sed -n 320,345p file', False),
            ('sed -n 485,530p file && sed -n 320,352p file', False),
            ('sed -n 600,650p file', True),
            ('sed -n 320,345p file && sed -n 600,650p file', True),
        )
        for command, novel in cases:
            with self.subTest(command=command):
                result = match(
                    candidate=ap.CandidateFacts._from_raw({}),
                    candidate_results=[ap.ToolRecord._from_raw(record(command, 'source lines'))],
                    history=[], authority_observations=[],
                    action_freshness=ap.ActionFreshness._from_raw(None),
                    workspace='/repo', policy_config={}, policy_state=state,
                )
                self.assertEqual(bool(result.salvageable_results), novel)

    def test_match_omits_read_and_sed_ranges_previously_delivered_by_read(self):
        def read(offset, limit):
            return {'tool_name': 'read', 'status': 'succeeded',
                    'arguments': {'path': '/repo/file', 'offset': offset, 'limit': limit}}

        state = ap.PolicyState({'delivered_results': [read(310, 36)]})
        cases = (
            ({'tool_name': 'bash', 'arguments': {'command': 'sed -n 320,345p file'}}, False),
            (read(320, 26), False),
            (read(345, 2), True),
            (read(600, 10), True),
        )
        for call, novel in cases:
            with self.subTest(call=call):
                result = decisions.model_explore_match(
                    candidate=ap.CandidateFacts._from_raw({}),
                    candidate_results=[ap.ToolRecord._from_raw(dict(
                        call, status='succeeded', action_id='new', output_text='source lines'))],
                    history=[], authority_observations=[],
                    action_freshness=ap.ActionFreshness._from_raw(None),
                    workspace='/repo', policy_config={}, policy_state=state,
                )
                self.assertEqual(bool(result.salvageable_results), novel)

    def test_match_delivers_only_complete_tool_pairs_before_authority_edit(self):
        records = [
            {'action_id': 'good', 'name': 'read', 'arguments': {'path': 'good.py'},
             'status': 'succeeded', 'output_text': 'whole output'},
            {'action_id': 'pending', 'name': 'read', 'arguments': {'path': 'pending.py'}},
            {'action_id': 'shortened', 'name': 'read', 'arguments': {'path': 'large.py'},
             'status': 'succeeded', 'output_text': 'x' * 500},
            {'action_id': 'thinking', 'kind': 'model_inference', 'status': 'succeeded',
             'output_text': 'private model draft'},
        ]
        inputs = dict(candidate=ap.CandidateFacts._from_raw({}),
                      candidate_results=[ap.ToolRecord._from_raw(raw) for raw in records],
                      history=[], authority_observations=[], action_freshness=ap.ActionFreshness._from_raw(None),
                      workspace='/repo', policy_config={'max_notification_chars': 100}, policy_state=ap.PolicyState())
        result = decisions.model_explore_match(**inputs)
        self.assertEqual([item.id for item in result.salvageable_results], ['good'])
        edited = ap.AuthoritySuffix._from_raw({'action_writes': {'mounts': {'workspace': {'paths': ['other.py']}}}})
        result = decisions.model_explore_match(**inputs, authority_suffix=edited)
        self.assertFalse(result.salvageable_results)
        self.assertTrue(result.details['authority_already_edited'])

    def test_shared_dispose_filters_overlap_and_budget_without_rewriting(self):
        candidates = [candidate('first', 1, '123456'), candidate('overlap', 6, 'overlap'),
                      candidate('overflow', 31, 'abcdef', finished=False),
                      candidate('fits', 61, '7890'), candidate('dup', 91, '7890')]
        for dispose in (model_explore.dispose, decisions.global_dispose):
            with self.subTest(dispose=dispose.__module__):
                out = dispose(candidates, '/repo', {'max_batch_chars': 10}).by_branch
                self.assertEqual(out['first'].results[0].notification, '123456')
                self.assertEqual(out['overlap'], ap.Discard())
                self.assertIsInstance(out['overflow'], ap.Yield)
                self.assertFalse(out['overflow'].results)
                self.assertEqual(out['fits'].results[0].notification, '7890')
                self.assertEqual(out['dup'], ap.Discard())
                out = dispose(candidates, '/repo', {'max_batch_chars': 2}).by_branch
                self.assertEqual(out['first'].results[0].notification, '123456')
                self.assertEqual(out['fits'], ap.Discard())
