import unittest
import sys
from types import MappingProxyType
from pathlib import Path
from unittest.mock import patch

import ascout_policy as ap

with patch.object(sys, 'path', [str(Path(__file__).resolve().parents[2] / 'assets/policy/coding'), *sys.path]):
    import decisions
    import model_explore


class ModelExploreLifecycleTest(unittest.TestCase):
    def _candidate(self, model='fast/model'):
        return ap.CandidateFacts._from_raw({
            'branch': {'branch_id': 'candidate', 'is_candidate': True},
            'model': model,
        })

    def _read(self, action_id, tool='read', text='source'):
        return ap.ToolRecord._from_raw({
            'action_id': action_id, 'name': tool, 'status': 'succeeded',
            'arguments': {'path': 'src/main.py'} if tool == 'read' else {'command': 'ls src'},
            'content': text,
        })

    def test_bidirectional_read_only_delivery_includes_bash(self):
        authority = [self._read('authority-bash', 'bash')]
        out = model_explore.match(
            self._candidate(), [self._read('candidate-read')], [], authority,
            ap.ActionFreshness._from_raw({}), '/workspace', {}, {},
        )
        self.assertTrue(out.details['authority_results'])

    def test_workspace_write_stops_both_directions(self):
        out = model_explore.match(
            self._candidate(), [ap.ToolRecord._from_raw({'action_id': 'edit', 'name': 'edit',
                'status': 'succeeded', 'arguments': {'path': '/workspace/src/main.py'}})], [],
            [self._read('authority-read')], ap.ActionFreshness._from_raw({}), '/workspace', {}, {},
        authority_suffix=ap.AuthoritySuffix._from_raw({'action_writes': {'mounts': {'workspace': {'paths': ['src/main.py']}}}}),
        )
        self.assertEqual(out.salvageable_results, ())
        self.assertEqual(out.details.get('authority_results'), [])

    def test_authority_write_stops_sync_but_allows_independent_acceptance(self):
        authority = ap.CandidateFacts._from_raw({'model': 'strong/model'})
        authority_read = self._read('authority-read')
        authority_suffix = ap.AuthoritySuffix._from_raw({'action_writes': {'mounts': {
            'workspace': {'paths': ['/workspace/src/main.py']},
        }}})
        candidate_read = self._read('candidate-read')
        edit = ap.ToolRecord._from_raw({
            'action_id': 'edit', 'name': 'edit', 'status': 'succeeded',
            'arguments': {'path': '/workspace/src/main.py'},
        })
        check = ap.ToolRecord._from_raw({
            'action_id': 'check', 'name': 'bash', 'status': 'succeeded',
            'arguments': {'command': 'python -m pytest tests -q'},
            'result': {'exit_code': 0, 'content': '23 passed'},
        })
        trial = [candidate_read, edit, check]

        def match(results, state, model='fast/model'):
            return model_explore.match(
                self._candidate(model), results, [], [authority_read],
                ap.ActionFreshness._from_raw({}), '/workspace', {}, state,
                authority_suffix=authority_suffix, authority=authority,
            )

        def dispose(matched, results, state):
            candidate = ap.DisposeCandidate._from_raw({
                'branch_id': 'candidate', 'is_finished': True,
                'candidate': {'branch': {'status': 'finished'}},
                'match': matched.to_dict(),
                'candidate_results': [{'action_id': result.action_id} for result in results],
            })
            return model_explore.dispose([candidate], '/workspace', {}, state)

        readonly = match([candidate_read], {})
        self.assertEqual(readonly.details['authority_results'], [])
        self.assertFalse(readonly.salvageable_results)
        matched = match(trial, {})
        self.assertEqual(matched.details['authority_results'], [])
        self.assertTrue(matched.details.get('verified_pass'), matched.details)
        continuation = dispose(matched, trial, {})
        yielded = continuation.result.by_branch['candidate']
        self.assertIsInstance(yielded, ap.Yield)
        self.assertEqual(yielded.results, ())
        self.assertEqual(yielded.authority_results, ())
        self.assertEqual(yielded.model, 'strong/model')
        self.assertIn('Perform independent acceptance', yielded.candidate_guidance)
        self.assertEqual(continuation.patch['model_explore:candidate'], 'acceptance')

        verdict = ap.ToolRecord._from_raw({
            'action_id': 'acceptance', 'kind': 'model_inference', 'status': 'succeeded',
            'content': 'VERDICT: PASS',
        })
        accepted = match([*trial, verdict], continuation.patch, 'strong/model')
        self.assertEqual(accepted.details['authority_results'], [])
        self.assertIsInstance(
            dispose(accepted, [*trial, verdict], continuation.patch).result.by_branch['candidate'],
            ap.Promote,
        )

    def test_acceptance_read_only_python_command_is_not_an_extra_write(self):
        verdict = ap.ToolRecord._from_raw({
            'action_id': 'acceptance', 'kind': 'model_inference', 'status': 'succeeded',
            'content': 'VERDICT: PASS',
        })
        check = ap.ToolRecord._from_raw({
            'action_id': 'check', 'name': 'bash', 'status': 'succeeded',
            'arguments': {'command': "python -c \"print('read only')\""},
            'result': {'exit_code': 0, 'content': 'read only'},
        })
        writes = ap.ActionWrites._from_raw({'by_action': [
            {'action_id': 'check', 'mounts': {}, 'truncated': False},
            {'action_id': 'acceptance', 'mounts': {}, 'truncated': False},
        ]})
        trial = ap.ToolRecord._from_raw({
            'action_id': 'trial', 'name': 'edit', 'status': 'succeeded',
            'arguments': {'path': '/workspace/src/main.py'},
        })
        out = model_explore.match(
            self._candidate('strong/model'), [trial, check, verdict], [], [],
            ap.ActionFreshness._from_raw({}), '/workspace', {},
            ap.PolicyState({'model_explore:candidate': 'acceptance',
                            'model_explore:candidate:trial_last_action': 'trial'}),
            action_writes=writes, authority=self._candidate('strong/model'),
        )
        self.assertEqual(out.verdict, ap.MatchVerdict.COMPATIBLE)

    def test_acceptance_yield_requests_medium_thinking_and_strict_review(self):
        cand = ap.DisposeCandidate._from_raw({
            'branch_id': 'candidate', 'is_finished': True,
            'candidate': {'model': 'fast/model', 'branch': {'status': 'finished'}},
            'match': {'verdict': 'incompatible', 'details': {
                'verified_pass': True, 'authority_model': 'strong/model'}},
            'candidate_results': [{'action_id': 'edit'}],
        })
        task = ap.UserTask(('Keep existing fixtures working.', 'Hide only generated fixtures by default.'))
        out = decisions.model_explore_dispose([cand], '/workspace', {}, {}, user_task=task)
        yielded = out.result.by_branch['candidate']
        self.assertEqual(yielded.thinking, 'medium')
        for phrase in (*task.prompts, 'complete git diff', 'every requirement', 'boundary condition',
                       'other callers', 'related tests', 'Do not edit files or add tests'):
            self.assertIn(phrase, yielded.candidate_guidance)

    def test_trial_requests_authority_model_for_acceptance(self):
        cand = ap.DisposeCandidate._from_raw({
            'branch_id': 'candidate', 'is_finished': True, 'candidate': {'model': 'fast/model'},
            'match': {'verdict': 'incompatible', 'details': {'verified_pass': True, 'authority_model': 'strong/model'}},
            'candidate_results': [{'action_id': 'edit', 'name': 'edit'}],
        })
        state = {}
        out = model_explore.dispose([cand], '/workspace', {}, state)
        self.assertIsInstance(out, ap.WithState)
        self.assertEqual(out.result.by_branch['candidate'].model, 'strong/model')
        self.assertEqual(out.patch['model_explore:candidate'], 'acceptance')

    def test_acceptance_pass_promotes(self):
        cand = ap.DisposeCandidate._from_raw({
            'branch_id': 'candidate', 'is_finished': True,
            'candidate': {'model': 'strong/model'},
            'match': {'verdict': 'compatible'},
            'candidate_results': [],
        })
        out = model_explore.dispose([cand], '/workspace', {}, MappingProxyType({}))
        self.assertIsInstance(out, ap.WithState)
        self.assertIsInstance(out.result.by_branch['candidate'], ap.Promote)

    def test_global_dispose_preserves_yield_continuation_fields(self):
        authority_results = (ap.DeliveredResult('authority-read', 'authority', files=()),)
        original = ap.Yield(
            results=(ap.DeliveredResult('candidate-read', 'candidate', files=()),),
            model='zai-coding-cn/glm-5.3', thinking='high',
            candidate_guidance='accept only', authority_results=authority_results,
        )
        candidate = ap.DisposeCandidate._from_raw({
            'branch_id': 'candidate', 'chance_id': 'chance', 'is_finished': False,
            'rule_name': 'model_explore',
            'local_disposition': original.to_dict(),
            'match': {'verdict': 'incompatible'},
            'candidate_results': [],
        })
        result = decisions.global_dispose([candidate], '/workspace', {'max_batch_chars': 8000})
        yielded = result.by_branch['candidate']
        self.assertEqual(yielded.results[0].id, 'candidate-read')
        self.assertEqual(yielded.authority_results, authority_results)
        self.assertEqual(yielded.model, 'zai-coding-cn/glm-5.3')
        self.assertEqual(yielded.thinking, 'high')
        self.assertEqual(yielded.candidate_guidance, 'accept only')

    def test_running_candidate_cannot_enter_acceptance(self):
        cand = ap.DisposeCandidate._from_raw({
            'branch_id': 'candidate', 'candidate': {'branch': {'status': 'running'}},
            'match': {'verdict': 'incompatible', 'details': {
                'verified_pass': True, 'authority_model': 'strong/model'}},
        })
        out = decisions.model_explore_dispose([cand], '/workspace', {}, ap.PolicyState())
        self.assertEqual(out.result.by_branch['candidate'], ap.Yield(survive_promotion=True))
        self.assertEqual(out.patch, {})

    def test_acceptance_extent_ignores_trial_stop(self):
        edit = ap.ToolRecord._from_raw({'name': 'edit', 'status': 'succeeded',
                                       'arguments': {'path': 'src/main.py'}})
        facts = ap.ResultFacts(edit, [edit])
        semantic = ap.SemanticFacts._from_raw({'workspace': '/workspace'})
        branch = ap.BranchView._from_raw({'branch_id': 'candidate'})
        with patch.object(model_explore, 'sandbox_trial_extent', return_value=ap.Extent.STOP) as stop:
            self.assertEqual(decisions.model_explore_extent(
                facts, semantic, ap.ActionWrites(), branch, ap.PolicyState(),
            ), ap.Extent.STOP)
            stop.reset_mock()
            self.assertEqual(decisions.model_explore_extent(
                facts, semantic, ap.ActionWrites(), branch,
                ap.PolicyState({'model_explore:candidate': 'acceptance'}),
            ), ap.Extent.CONTINUE)
            stop.assert_not_called()

    def test_model_explore_yields_survive_promotion_during_trial_and_acceptance(self):
        trial = ap.DisposeCandidate._from_raw({
            'branch_id': 'candidate', 'is_finished': False,
            'candidate': {'branch': {'status': 'running'}},
            'match': {'verdict': 'incompatible'},
            'candidate_results': [],
        })
        yielded = model_explore.dispose([trial], '/workspace', {}, {}).result.by_branch['candidate']
        self.assertIsInstance(yielded, ap.Yield)
        self.assertTrue(yielded.survive_promotion)

        acceptance = ap.DisposeCandidate._from_raw({
            'branch_id': 'candidate', 'is_finished': True,
            'candidate': {'model': 'fast/model', 'branch': {'status': 'finished'}},
            'match': {'verdict': 'incompatible', 'details': {'verified_pass': True,
                                                               'authority_model': 'strong/model'}},
            'candidate_results': [{'action_id': 'edit'}],
        })
        yielded = model_explore.dispose([acceptance], '/workspace', {}, {}).result.by_branch['candidate']
        self.assertIsInstance(yielded, ap.Yield)
        self.assertTrue(yielded.survive_promotion)

    def test_global_dispose_preserves_survive_promotion(self):
        local = ap.Yield(
            results=(ap.DeliveredResult('read', 'read', files=()),),
            survive_promotion=True,
        )
        candidate = ap.DisposeCandidate._from_raw({
            'branch_id': 'candidate', 'chance_id': 'chance', 'is_finished': False,
            'rule_name': 'model_explore', 'local_disposition': local.to_dict(),
            'match': {'verdict': 'incompatible'}, 'candidate_results': [],
        })
        out = decisions.global_dispose([candidate], '/workspace', {'max_batch_chars': 8000})
        self.assertTrue(out.by_branch['candidate'].survive_promotion)

    def test_acceptance_fail_salvages_three_facts_without_files(self):
        failure = ap.DeliveredResult('fail', 'CHANGE: edit\nCHECK: test failed\nRULED_OUT: typo', files=())
        cand = ap.DisposeCandidate._from_raw({
            'branch_id': 'candidate', 'is_finished': True,
            'candidate': {'model': 'strong/model'},
            'match': {'verdict': 'incompatible', 'details': {'verification_fail': True},
                      'salvageable_results': [failure.to_dict()]},
            'candidate_results': [],
        })
        out = model_explore.dispose([cand], '/workspace', {}, {})
        self.assertIsInstance(out.result.by_branch['candidate'], ap.Salvage)
        self.assertEqual(out.result.by_branch['candidate'].results[0].files, ())


if __name__ == '__main__':
    unittest.main()
