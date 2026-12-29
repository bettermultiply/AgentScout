from pathlib import Path
from dataclasses import replace
import sys
import unittest
from unittest.mock import patch

import ascout_policy as ap

CODING = Path(__file__).resolve().parents[2] / 'assets/policy/coding'
with patch.object(sys, 'path', [str(CODING), *sys.path]):
    import decisions
    import model_explore

WORKSPACE = '/repo'


def tool(action_id, name, arguments, output='', status='succeeded', **result):
    return ap.ToolRecord._from_raw({'action_id': action_id, 'tool_name': name, 'arguments': arguments,
                                    'status': status, 'result': {'content': output, **result}})


SCOUT_READ = tool('scout-read', 'bash', {'command': 'sed -n 1,8p src/main.py'}, 'unique scout evidence')
AUTHORITY_READ = tool('authority-read', 'read', {'path': 'src/helper.py'}, 'unique authority evidence')
EDIT = tool('edit', 'edit', {'path': 'src/main.py'})
PASS = tool('check', 'bash', {'command': 'python -m pytest tests/test_main.py'}, '1 passed', exit_code=0)


def facts(phase='explore', status='running', **kwargs):
    return ap.CandidateFacts._from_raw({'model': 'mock/model', 'branch': {
        'branch_id': 'scout', 'status': status, 'policy_state': {'phase': phase},
        'blocked_reason': 'extent_reached' if status == 'blocked' else None,
        'execution_state': {'turn_active': status != 'finished'},
    }, **kwargs})


def evaluate(candidate, results, *, authority=None, observations=(), suffix=None):
    return model_explore.match(candidate, results, (), observations,
        ap.ActionFreshness._from_raw({}), WORKSPACE, {}, ap.PolicyState(),
        authority=authority, authority_suffix=suffix)


def dispose(candidate, match, *, observations=()):
    raw = {'branch_id': 'scout', 'match': match.to_dict(),
           'is_finished': candidate.branch.status is ap.BranchStatusKind.FINISHED}
    entry = replace(ap.DisposeCandidate._from_raw(raw), candidate=candidate)
    return decisions.model_explore_dispose([entry], WORKSPACE, {}, observations,
                                           ap.UserTask(('Preserve empty input behavior.',))).by_branch['scout']


class ModelExploreLifecycleTest(unittest.TestCase):
    def test_read_only_evidence_flows_in_both_directions(self):
        candidate = facts()
        match = evaluate(candidate, [SCOUT_READ], observations=[AUTHORITY_READ])
        action = dispose(candidate, match, observations=[AUTHORITY_READ])
        self.assertIsInstance(action, ap.Yield)
        self.assertEqual([result.id for result in action.results], ['scout-read'])
        self.assertEqual([result.id for result in action.authority_results], ['authority-read'])
        self.assertNotIn('authority_results', match.details or {})
        self.assertTrue(action.survive_promotion)

    def test_authority_deliveries_keep_latest_duplicate_in_chronological_order(self):
        middle = tool('middle-read', 'read', {'path': 'src/middle.py'}, 'middle evidence')
        latest = replace(AUTHORITY_READ, action_id='latest-read')
        last = tool('last-read', 'read', {'path': 'src/last.py'}, 'last evidence')
        results = model_explore._authority_deliveries([AUTHORITY_READ, middle, latest, last], {})
        self.assertEqual([result.id for result in results], ['middle-read', 'latest-read', 'last-read'])

    def test_authority_writes_and_pending_mutations_stop_read_sync(self):
        candidate = facts()
        suffix = ap.AuthoritySuffix._from_raw({'action_writes': {'mounts': {'workspace': {
            'paths': ['/repo/src/main.py'],
        }}}})
        pending = [
            {'name': 'edit', 'arguments': {'path': 'src/main.py'}},
            {'name': 'write', 'arguments': {'path': 'src/main.py'}},
            {'name': 'bash', 'arguments': {'command': 'sed -i s/old/new/ src/main.py'}},
        ]
        for authority, writes in [(None, suffix), *((facts(tool_calls=[call]), None) for call in pending)]:
            with self.subTest(authority=authority, writes=writes):
                match = evaluate(candidate, [SCOUT_READ], authority=authority, suffix=writes)
                action = dispose(candidate, match, observations=[AUTHORITY_READ])
                self.assertTrue(match.details['authority_wrote'])
                self.assertFalse(action.results)
                self.assertFalse(action.authority_results)

    def test_same_model_still_trials_and_resumes_with_candidate_owned_state(self):
        for status in ('running', 'finished', 'blocked'):
            with self.subTest(status=status):
                candidate = facts(status=status)
                match = evaluate(candidate, [EDIT, PASS], authority=facts())
                self.assertTrue(match.details['verified_pass'])
                self.assertFalse(match.salvageable_results)
                action = dispose(candidate, match, observations=[AUTHORITY_READ, EDIT, PASS])
                self.assertTrue(action.survive_promotion)
                if status == 'running':
                    self.assertEqual(action, ap.Yield(survive_promotion=True))
                else:
                    self.assertEqual([result.id for result in action.authority_results], ['authority-read'])
                    self.assertEqual(action.model, 'mock/model')
                    self.assertEqual(action.thinking, 'medium')
                    self.assertEqual(action.candidate_policy_state, {'phase': 'acceptance', 'acceptance_tool_calls': 0})
                    for fragment in ('Original task:\nPreserve empty input behavior.', 'sibling code paths',
                                     'attached authority findings', 'at most 2 quick read-only checks',
                                     'FAIL only if you identify a concrete defect',
                                     'Do not fail solely because broader test suites were not run',
                                     'VERDICT: PASS', 'VERDICT: FAIL', 'CHANGE:', 'CHECK:', 'RULED_OUT:'):
                        self.assertIn(fragment, action.candidate_guidance)

    def test_acceptance_effect_allows_at_most_two_readonly_checks(self):
        state = facts('acceptance').branch.policy_state
        for name, arguments in (
            ('edit', {'path': 'src/main.py'}),
            ('write', {'path': 'src/main.py'}),
            ('bash', {'command': 'sed -i s/old/new/ src/main.py'}),
            ('bash', {'command': 'python -m pytest tests/test_main.py'}),
        ):
            with self.subTest(tool=name, arguments=arguments):
                self.assertEqual(decisions.model_explore_effect(ap.EffectAction('tool', name, arguments), state),
                                 ap.Effect.deny('acceptance_readonly_only'))
        checks = [ap.EffectAction('tool', 'read', {'path': 'src/main.py'}),
                  ap.EffectAction('tool', 'bash', {'command': 'rg -n pattern src'}),
                  ap.EffectAction('tool', 'grep', {'pattern': 'pattern', 'path': 'src'})]
        for count, check in enumerate(checks[:2], 1):
            result = decisions.model_explore_effect(check, state)
            self.assertEqual(result.to_dict(), {
                'result': ap.Effect.allow().to_dict(), 'policy_state_patch': {'acceptance_tool_calls': count},
            })
            state = ap.PolicyState({**state, **result.patch})
        self.assertEqual(decisions.model_explore_effect(checks[2], state), ap.Effect.deny('acceptance_tool_limit'))

    def test_acceptance_extent_keeps_verdict_turn_available(self):
        state = ap.PolicyState({'phase': 'acceptance', 'acceptance_tool_calls': 2})
        with patch.object(model_explore, 'sandbox_trial_extent', return_value=ap.Extent.STOP) as stop:
            next_model = ap.SemanticFacts._from_raw({'workspace': WORKSPACE, 'next_action_kind': 'model_inference'})
            args = (ap.ResultFacts(EDIT, (EDIT, PASS)), next_model, ap.ActionWrites())
            self.assertIs(decisions.model_explore_extent(*args, state), ap.Extent.CONTINUE)
            stop.assert_not_called()
            self.assertIs(decisions.model_explore_extent(*args, ap.PolicyState()), ap.Extent.STOP)

    def test_acceptance_verdicts_promote_or_salvage(self):
        candidate = facts('acceptance', status='finished')
        checking = ap.ToolRecord._from_raw({'action_id': 'checking', 'kind': 'model_inference', 'content': ''})
        running = facts('acceptance', tool_calls=[{'name': 'read', 'arguments': {'path': 'src/helper.py'}}])
        trial_answer = ap.ToolRecord._from_raw({'action_id': 'trial-answer', 'kind': 'model_inference',
                                                'content': 'VERDICT: PASS'})
        results = [EDIT, PASS, trial_answer, checking]
        self.assertEqual(dispose(running, evaluate(running, results)).to_dict(),
                         ap.Yield(survive_promotion=True).to_dict())
        self.assertEqual(dispose(candidate, evaluate(candidate, results)), ap.Discard())
        results.append(SCOUT_READ)
        failure = 'CHANGE: added a guard\nCHECK: empty input test failed\nRULED_OUT: this condition'
        cases = [
            ('VERDICT: PASS', ap.Promote),
            ('VERDICT: FAIL\n' + failure, ap.Salvage),
            ('I reviewed the diff.\nVERDICT: PASS — checks passed.', ap.Promote),
            ('I reviewed the diff.\n**VERDICT: PASS**', ap.Promote),
            ('I reviewed the diff.\nVERDICT: PASS was tentative.\nVERDICT: FAIL\n'
             '**CHANGE:** added a guard\n**CHECK: empty input test failed**\n**RULED_OUT:** this condition',
             ap.Salvage),
        ]
        for content, expected in cases:
            with self.subTest(content=content):
                answer = ap.ToolRecord._from_raw({'action_id': 'acceptance-model', 'kind': 'model_inference', 'content': content})
                action = dispose(candidate, evaluate(candidate, [*results, answer]))
                self.assertIsInstance(action, expected)
                if isinstance(action, ap.Salvage):
                    result, = action.results
                    self.assertEqual(result.files, ())
                    self.assertEqual(result.notification, failure)

    def test_global_dispose_preserves_yield_options_and_does_not_veto_promotion(self):
        local = ap.Yield(model='mock/model', thinking='high', candidate_guidance='Verify.',
                         candidate_policy_state={'phase': 'acceptance'}, survive_promotion=True,
                         authority_results=(ap.DeliveredResult('authority-read', 'Read evidence', files=()),))
        scout = ap.DisposeCandidate._from_raw({'branch_id': 'scout', 'chance_id': 'chance',
                                              'local_disposition': local.to_dict()})
        winner = ap.DisposeCandidate._from_raw({'branch_id': 'winner', 'chance_id': 'chance',
                                               'local_disposition': {'intent': 'Promote'}})
        output = decisions.global_dispose([scout, winner], WORKSPACE, {}).by_branch
        self.assertEqual(output['scout'].to_dict(), local.to_dict())
        self.assertEqual(output['winner'], ap.Promote())
