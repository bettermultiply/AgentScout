import importlib.util
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

import ascout_policy as ap
import yaml


POLICY = Path(__file__).resolve().parents[2] / 'assets/policy/tool_only'
CHECK = 'python -m pytest tests/test_app.py -q'
PIPE = f'{CHECK} 2>&1 | tail -3; echo "exit=${{PIPESTATUS[0]}}"'
REUSED_RESULT = ap.DeliveredResult(id='source', notification='Reused fresh verification.', files=())


def load(filename):
    spec = importlib.util.spec_from_file_location(f'tool_only_{filename}', POLICY / f'{filename}.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


test_ahead = load('test_ahead')
with patch.dict(sys.modules, {'test_ahead': test_ahead}):
    decisions = load('decisions')


def bash(command):
    return {'name': 'bash', 'id': 'target', 'arguments': {'command': command}}


def resolve(command, *, code=0, running=False, reuse_eligible=True, promote_eligible=False, candidate_command=CHECK):
    source = bash(candidate_command)
    authority = ap.CandidateFacts._from_raw(
        {'status': 'succeeded', 'tool_calls': [bash(command)]} if command is not None else {},
    )
    candidate = ap.CandidateFacts._from_raw({
        'tool_reuse_eligible': reuse_eligible, 'full_acceptance_eligible': promote_eligible,
        'active_tools': [source] if running else [],
    })
    results = [] if running else [ap.ToolRecord._from_raw(dict(
        source, action_id='source', status='failed' if code else 'succeeded',
        result={'exit_code': code, 'content': '1 failed\n' if code else '1 passed\n'},
    ))]
    match = test_ahead.match(authority, ap.AuthoritySuffix._from_raw({}), candidate, results,
                             ap.ActionFreshness._from_raw(None), '/workspace', (), ())
    disposal = test_ahead.dispose([ap.DisposeCandidate._from_raw({
        'branch_id': 'branch', 'candidate': candidate, 'is_finished': not running, 'match': match.to_dict(),
    })])
    return match, disposal.by_branch['branch']


class ToolOnlyTest(unittest.TestCase):
    def test_manifest_and_probe_exports(self):
        manifest = yaml.safe_load((POLICY / 'policy.yaml').read_text())
        self.assertEqual(manifest['files'], ['decisions.py', 'test_ahead.py'])
        [rule] = manifest['rules']
        self.assertEqual(rule['name'], 'test_ahead')
        for phase in ('admit', 'predict', 'extent', 'effect', 'match', 'dispose'):
            binding = rule[phase]
            self.assertTrue(callable(getattr(decisions, binding if isinstance(binding, str) else binding['function'])))
        self.assertIs(test_ahead.ap, ap)
        for name in ('_candidate_verification', '_no_write_intent', 'covers_verification_statement',
                     'admit', 'predict', 'effect', 'extent', 'match', 'dispose'):
            self.assertTrue(callable(getattr(test_ahead, name)), name)

    def test_reuses_passing_and_failing_pipe_without_notification(self):
        for code in (0, 1):
            with self.subTest(code=code):
                match, disposition = resolve(PIPE, code=code, promote_eligible=True)
                reuse = ap.ToolReuse(source_action_id='source', target_action_id='target',
                                     arguments={'command': f'tail -3; echo "exit={code}"'}, output_position='pipe')
                self.assertIs(match.verdict, ap.MatchVerdict.INCOMPATIBLE)
                self.assertEqual(match.reusable_tools, [reuse])
                self.assertEqual(match.salvageable_results, [REUSED_RESULT])
                self.assertEqual(disposition, ap.Salvage(results=[REUSED_RESULT], reuse_tool_result=[reuse]))
                self.assertEqual(disposition.to_dict(), {
                    'intent': 'Salvage', 'results': [REUSED_RESULT.to_dict()], 'reuse_tool_result': [reuse.to_dict()],
                })

    def test_exact_unfiltered_match_can_promote_or_reuse(self):
        match, disposition = resolve(CHECK, promote_eligible=True)
        self.assertIs(match.verdict, ap.MatchVerdict.COMPATIBLE)
        self.assertEqual(disposition, ap.Promote())
        for code in (0, 1):
            with self.subTest(code=code):
                _, disposition = resolve(CHECK, code=code)
                self.assertEqual(disposition, ap.Salvage(results=[REUSED_RESULT],
                                                        reuse_tool_result=[ap.ToolReuse('source', 'target')]))
        filtered = f'{CHECK} 2>&1 | tail -3'
        match, _ = resolve(filtered, candidate_command=filtered, promote_eligible=True)
        self.assertIs(match.verdict, ap.MatchVerdict.INCOMPATIBLE)

    def test_waits_for_running_pipe_and_yields_without_notification(self):
        match, disposition = resolve(PIPE, running=True, promote_eligible=True)
        self.assertFalse(match.salvageable_results)
        self.assertEqual(disposition, ap.Wait())
        match, disposition = resolve(None)
        self.assertFalse(match.salvageable_results)
        self.assertEqual(disposition, ap.Yield())

    def test_discards_unmatched_and_reference_only_results(self):
        for command in ('git status', f'{CHECK}; git diff --check', CHECK):
            with self.subTest(command=command):
                match, disposition = resolve(command, reuse_eligible=False)
                self.assertFalse(match.salvageable_results)
                self.assertFalse(match.reusable_tools)
                self.assertEqual(disposition, ap.Discard())
        _, disposition = resolve('python -m pytest tests/test_other.py -q')
        self.assertEqual(disposition, ap.Discard())

    def test_global_dispose_keeps_one_promotion_per_chance_and_strips_text(self):
        text = [ap.DeliveredResult(id='unrelated', notification='Stray text', files=())]
        with_files = ap.DeliveredResult(id='source', notification='Files', files=('changed.py',))
        reuses = [ap.ToolReuse('source', 'target')]
        cases = [
            ('first', 'chance-1', ap.Promote(notification='Stray text'), ap.Promote()),
            ('second', 'chance-1', ap.Promote(), ap.Discard()),
            ('other', 'chance-2', ap.Promote(), ap.Promote()),
            ('text', 'chance-1', ap.Salvage(results=text), ap.Discard()),
            ('yield', 'chance-1', ap.Yield(results=text), ap.Yield()),
            ('reuse', 'chance-1', ap.Salvage(results=[*text, with_files, REUSED_RESULT], reuse_tool_result=reuses),
             ap.Salvage(results=[REUSED_RESULT], reuse_tool_result=reuses)),
            ('wait', 'chance-1', ap.Wait(), ap.Wait()),
            ('discard', 'chance-1', ap.Discard(), ap.Discard()),
        ]
        candidates = [ap.DisposeCandidate._from_raw({
            'branch_id': branch, 'chance_id': chance, 'local_disposition': local.to_dict(),
        }) for branch, chance, local, _ in cases]
        self.assertEqual(decisions.global_dispose(candidates).to_dict(),
                         {branch: expected.to_dict() for branch, _, _, expected in cases})
