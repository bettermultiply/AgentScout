import unittest

import ascout_policy as ap
from ascout_policy.schema import _disposition_from_raw


class YieldContractTests(unittest.TestCase):
    def test_continuation_and_authority_results_round_trip(self):
        expected = {
            'intent': 'Yield',
            'model': 'mock/strong',
            'thinking': 'high',
            'candidate_guidance': 'Verify the existing change',
            'candidate_policy_state': {'phase': 'acceptance'},
            'survive_promotion': True,
            'authority_results': [{'id': 'read-1', 'files': [], 'notification': 'Authority read'}],
        }
        action = ap.Yield(model='mock/strong', thinking='high',
                          candidate_guidance='Verify the existing change',
                          candidate_policy_state={'phase': 'acceptance'}, survive_promotion=True,
                          authority_results=(ap.DeliveredResult(id='read-1', files=(), notification='Authority read'),))
        self.assertEqual(action.to_dict(), expected)
        self.assertEqual(_disposition_from_raw(expected), action)
        self.assertEqual(ap.Yield(candidate_policy_state={}).to_dict(), {'intent': 'Yield'})

    def test_branch_view_parses_its_own_state(self):
        branch = ap.BranchView._from_raw({'branch_id': 'candidate', 'policy_state': {'phase': 'acceptance'}})
        self.assertEqual(dict(branch.policy_state), {'phase': 'acceptance'})
        self.assertFalse(ap.BranchView._from_raw({}).policy_state)
