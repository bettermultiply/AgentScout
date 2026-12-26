from pathlib import Path
import sys
import unittest
from unittest.mock import patch

import ascout_policy as ap

with patch.object(sys, 'path', [str(Path(__file__).resolve().parents[2] / 'assets/policy/coding'), *sys.path]):
    import decisions


WORKSPACE = '/ws'
EDIT = ap.ToolRecord._from_raw({
    'action_id': 'edit', 'name': 'edit', 'status': 'succeeded', 'arguments': {'path': 'src/app.py'},
})
TURN = ap.ToolRecord._from_raw({'role': 'assistant'})


def writes(**by_action):
    return ap.ActionWrites._from_raw({'by_action': [
        {'action_id': action, 'mounts': {'workspace': {'paths': paths}}} for action, paths in by_action.items()
    ]})


def bash(command, code=0, *, action_id='check', result=None, output='', **extra):
    return ap.ToolRecord._from_raw({
        'action_id': action_id, 'name': 'bash', 'status': 'failed' if code else 'succeeded',
        'arguments': {'command': command}, 'exit_code': code, 'result': result, 'output_text': output,
        **extra,
    })


def compound(code, output=''):
    runner, pipe = 'pytest tests/a.py -q', 'tail -5'
    return bash(f'echo start; {runner} | {pipe}', result={'exit_code': 0, 'subcommands': [
        {'command': runner, 'pipeline_commands': [runner, pipe], 'pipestatus': [code, 0]},
    ]}, output=output)


class BaselineVerificationTest(unittest.TestCase):
    def inputs(self, *entries, state=None, prompts=1, action_writes=None):
        return (ap.UserTask(('Fix the issue',) * prompts), ap.PolicyState(state), [EDIT, TURN, *entries],
                writes(edit=['src/app.py']) if action_writes is None else action_writes, WORKSPACE)

    def test_first_edit_admits_once_per_prompt_with_default_guidance(self):
        # Candidate observations must not suppress the authority's first baseline.
        scout_check = bash('pytest', source_branch_id='scout')
        inputs = self.inputs(scout_check)
        self.assertTrue(decisions.baseline_admit(*inputs))
        prediction = decisions.baseline_predict(*inputs)
        self.assertEqual(prediction.patch, {'baseline_prompt_count': 1})
        [proposal] = prediction.result.proposals
        self.assertEqual(proposal.base_chance_id, 'initial')
        self.assertNotIn('candidate_guidance', proposal.to_dict())
        self.assertFalse(decisions.baseline_admit(*self.inputs(state=prediction.patch)))
        self.assertTrue(decisions.baseline_admit(*self.inputs(state=prediction.patch, prompts=2)))
        self.assertFalse(decisions.baseline_admit(*self.inputs(action_writes=ap.ActionWrites())))

    def test_single_and_compound_failures_get_focused_initial_baseline(self):
        output = 'old output' + ('x' * 1200) + '\x1b[31mAssertionError: wrong value\x1b[0m'
        for failure in (bash('pytest tests/a.py -q', 1, result={}, output=output), compound(1, output)):
            with self.subTest(command=failure.arguments['command']):
                inputs = self.inputs(failure, state={'baseline_prompt_count': 1})
                self.assertTrue(decisions.baseline_admit(*inputs))
                prediction = decisions.baseline_predict(*inputs)
                [proposal] = prediction.result.proposals
                self.assertEqual(proposal.base_chance_id, 'initial')
                self.assertEqual(proposal.provenance, ap.Provenance(source='rule', label='baseline_verification'))
                self.assertIn(failure.arguments['command'], proposal.candidate_guidance)
                self.assertIn('exit code: 1', proposal.candidate_guidance)
                self.assertIn('AssertionError: wrong value', proposal.candidate_guidance)
                self.assertNotIn('\x1b', proposal.candidate_guidance)
                self.assertNotIn('old output', proposal.candidate_guidance)
                self.assertEqual(prediction.patch['baseline_checked_prompt_count'], 1)
                self.assertEqual(len(prediction.patch['baseline_checked_keys']), 1)

    def test_masked_failure_starts_focused_baseline_and_deduplicates(self):
        command = 'timeout 600 python -m pytest tests/test_ext_autodoc.py -q 2>&1 | tail -3'
        for output in ('\x1b[31mFAILED tests/test_ext_autodoc.py::test_x\x1b[0m',
                       'ERROR tests/test_ext_autodoc.py', '1 failed, 50 passed', '2 errors in 1s',
                       'FAILED (failures=1)', 'FAIL: test_x', 'ERROR: test_x'):
            with self.subTest(output=output):
                inputs = self.inputs(bash(command, output=output), state={'baseline_prompt_count': 1})
                self.assertTrue(decisions.baseline_admit(*inputs))
                prediction = decisions.baseline_predict(*inputs)
                [proposal] = prediction.result.proposals
                self.assertIn('exit code: 1', proposal.candidate_guidance)
                self.assertIn('Never run the entire repository test suite', proposal.candidate_guidance)
                self.assertIn('failing test file(s) or node ID(s)', proposal.candidate_guidance)
                equivalent = bash('pytest tests/test_ext_autodoc.py | grep -E "^(FAILED|ERROR)"',
                                  output='FAILED tests/test_ext_autodoc.py::test_x')
                self.assertFalse(decisions.baseline_admit(*self.inputs(equivalent, state=prediction.patch)))

    def test_masked_failure_requires_verification_and_failure_output(self):
        check = 'python -m pytest tests/ 2>&1 | tail -3'
        for entry in (bash(check, output='0 failed, 50 passed'), bash(check, output='50 passed'),
                      bash('echo "FAILED test_x" | tail -3', output='FAILED test_x'),
                      bash('git stash && ' + check, output='FAILED test_x'),
                      bash(check, output='FAILED test_x', status='running'),
                      compound(0, output='FAILED test_x')):
            with self.subTest(entry=entry):
                self.assertFalse(decisions.baseline_admit(*self.inputs(entry, state={'baseline_prompt_count': 1})))

    def test_skips_ineligible_on_demand_failures(self):
        failure = bash('pytest tests/a.py', 1)
        for entries, evidence in (
            ((bash('pytest'),), None), ((compound(0),), None),
            ((bash('pytest', 126),), None), ((bash('pytest', 127),), None),
            ((bash('pytest', 137),), None), ((failure, bash('git stash')), None),
            ((bash('git stash'), failure), None), ((failure, TURN), None),
            ((failure, ap.ToolRecord._from_raw({'kind': 'model_inference'})), None),
            ((bash('pytest', 1, source_branch_id='scout'),), None),
            ((failure,), writes(edit=['.pytest_cache/state'])),
            ((failure,), ap.ActionWrites()),
        ):
            with self.subTest(entries=entries, evidence=evidence):
                inputs = self.inputs(*entries, state={'baseline_prompt_count': 1}, action_writes=evidence)
                self.assertFalse(decisions.baseline_admit(*inputs))
                self.assertFalse(decisions.baseline_predict(*inputs).result.proposals)

    def test_last_turn_and_most_recent_qualifying_authority_failure(self):
        entries = (
            bash('git stash'), TURN, bash('pytest tests/older.py', 1), bash('pytest tests/latest.py', 1),
            ap.ToolRecord._from_raw({'role': 'assistant', 'source_branch_id': 'scout'}),
            bash('git stash', source_branch_id='scout'), bash('pytest tests/pass.py'),
        )
        [proposal] = decisions.baseline_predict(*self.inputs(*entries)).result.proposals
        self.assertIn('pytest tests/latest.py', proposal.candidate_guidance)
        self.assertNotIn('pytest tests/older.py', proposal.candidate_guidance)

    def test_deduplication_cap_and_prompt_reset(self):
        failure = bash('pytest tests/a.py -q', 1)
        first = decisions.baseline_predict(*self.inputs(failure)).patch
        equivalent = bash('pytest tests/a.py -v --tb=short', 1)
        self.assertFalse(decisions.baseline_admit(*self.inputs(equivalent, state=first)))
        self.assertFalse(decisions.baseline_admit(*self.inputs(compound(1), state=first)))
        older_unchecked = bash('pytest tests/older.py', 1)
        self.assertFalse(decisions.baseline_admit(*self.inputs(older_unchecked, equivalent, state=first)))
        second = decisions.baseline_predict(*self.inputs(bash('pytest tests/b.py', 1), state=first)).patch
        self.assertEqual(len(second['baseline_checked_keys']), 2)
        self.assertFalse(decisions.baseline_admit(*self.inputs(bash('pytest tests/c.py', 1), state=second)))
        new_prompt = self.inputs(equivalent, state=second, prompts=2)
        self.assertTrue(decisions.baseline_admit(*new_prompt))
        self.assertEqual(decisions.baseline_predict(*new_prompt).patch, {**first, 'baseline_checked_prompt_count': 2})

    def test_effect_enforces_readonly_tools_git_and_boundary(self):
        for tool, args, expected in (
            ('edit', {'path': 'src/app.py'}, ap.EffectMode.DENY),
            ('write', {'path': 'src/app.py'}, ap.EffectMode.DENY),
            ('bash', {'command': 'git stash && pytest'}, ap.EffectMode.DENY),
            ('bash', {'command': 'cd .. && pytest'}, ap.EffectMode.DENY),
            ('read', {'path': '../elsewhere'}, ap.EffectMode.DENY),
            ('read', {'path': 'src/app.py'}, ap.EffectMode.ALLOW),
            ('bash', {'command': 'pytest tests/a.py'}, ap.EffectMode.ALLOW),
        ):
            with self.subTest(tool=tool, args=args):
                self.assertIs(decisions.baseline_effect(ap.EffectAction('tool_execution', tool, args)).mode, expected)

    def test_extent_stops_before_mutation_or_after_compound_verification(self):
        for tool, args, expected in (
            ('edit', {}, ap.Extent.STOP), ('write', {}, ap.Extent.STOP),
            ('bash', {'command': 'git stash && pytest'}, ap.Extent.STOP),
            ('bash', {'command': 'mkdir generated'}, ap.Extent.STOP),
            ('bash', {'command': 'test -f tests/new.py && pytest tests/new.py || pytest tests/old.py'},
             ap.Extent.CONTINUE),
            ('bash', {'command': 'if test -f tests/new.py; then pytest tests/new.py; else pytest tests/old.py; fi'},
             ap.Extent.CONTINUE),
            ('bash', {'command': 'echo start; pytest tests/a.py | tail -5'}, ap.Extent.CONTINUE),
            ('read', {'path': 'src/app.py'}, ap.Extent.CONTINUE),
        ):
            with self.subTest(tool=tool, args=args):
                semantic = ap.SemanticFacts._from_raw({'next_action': {'name': tool, 'arguments': args}})
                self.assertIs(decisions.baseline_extent(ap.Progress(1, ap.Phase.TOOL_EXECUTION),
                                                       ap.ResultFacts(EDIT, ()), semantic), expected)
        failure = compound(1)
        self.assertIs(decisions.baseline_extent(ap.Progress(1, ap.Phase.MODEL_INFERENCE),
                                               ap.ResultFacts(failure, (failure,)),
                                               ap.SemanticFacts._from_raw({})), ap.Extent.STOP)

    def test_match_salvages_only_verification_before_first_workspace_mutation(self):
        before = compound(1, '\x1b[31mAssertionError\x1b[0m')
        after = bash('pytest tests/b.py', action_id='after', output='post-mutation output')
        for mutation, evidence in (
            (EDIT, writes(check=[], edit=['src/app.py'])),
            (bash('git stash', action_id='stash'), writes(check=[], stash=[])),
            (bash('pytest tests/write.py', action_id='mutating_check'), writes(check=[], mutating_check=['app.py'])),
        ):
            with self.subTest(mutation=mutation):
                [delivery] = decisions.baseline_match((before, mutation, after), evidence, WORKSPACE).salvageable_results
                self.assertEqual(delivery.id, 'baseline_verification:check')
                self.assertEqual(delivery.files, ())
                self.assertIn('Exit code: 1', delivery.notification)
                self.assertIn('AssertionError', delivery.notification)
                self.assertNotIn('\x1b', delivery.notification)
                self.assertNotIn('post-mutation output', delivery.notification)
                self.assertFalse(decisions.baseline_match((mutation, before), evidence, WORKSPACE).salvageable_results)

    def test_dispose_delivers_while_running_and_deduplicates(self):
        match = decisions.baseline_match((bash('pytest'),), ap.ActionWrites(), WORKSPACE)
        candidates = [ap.DisposeCandidate._from_raw({
            'branch_id': branch, 'is_finished': finished, 'match': result.to_dict(),
        }) for branch, finished, result in (
            ('ready', False, match), ('duplicate', True, match),
            ('waiting', False, ap.Match.incompatible()), ('done', True, ap.Match.incompatible()),
        )]
        dispositions = decisions.baseline_dispose(candidates).by_branch
        self.assertIsInstance(dispositions['ready'], ap.Salvage)
        self.assertEqual(dispositions['ready'].results, match.salvageable_results)
        self.assertIsInstance(dispositions['duplicate'], ap.Discard)
        self.assertIsInstance(dispositions['waiting'], ap.Yield)
        self.assertIsInstance(dispositions['done'], ap.Discard)
