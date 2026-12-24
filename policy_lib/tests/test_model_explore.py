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
    def test_writes_outside_history_tail(self):
        history = [ap.ToolRecord._from_raw({'action_id': str(i), 'name': 'read', 'status': 'succeeded',
                                            'arguments': {'path': 'src/main.rs'}}) for i in range(64)]
        writes = ap.ActionWrites._from_raw({'by_action': [{'action_id': 'earlier', 'mounts': {
            'workspace': {'paths': ['src/main.rs'], 'publish': True},
        }}]})
        reads = ap.ActionReads._from_raw(None)
        self.assertFalse(model_explore.admit(history, writes, reads, '/repo', {}))
        config = {'reenter_on_read_shift': True}
        self.assertFalse(model_explore.admit(history, writes, reads, '/repo', config))
        history[0] = ap.ToolRecord._from_raw({'action_id': '0', 'name': 'read', 'status': 'succeeded',
                                             'arguments': {'path': 'README.md'}})
        self.assertTrue(model_explore.admit(history, writes, reads, '/repo', config))
        unknown = ap.ActionWrites._from_raw({'by_action': [{'action_id': 'earlier', 'truncated': True}]})
        self.assertFalse(model_explore.admit(history, unknown, reads, '/repo', {}))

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
