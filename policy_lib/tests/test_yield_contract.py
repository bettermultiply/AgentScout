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
            'authority_results': [{'id': 'read-1', 'files': [], 'notification': 'Authority read'}],
        }
        action = ap.Yield(model='mock/strong', thinking='high',
                          candidate_guidance='Verify the existing change',
                          authority_results=(ap.DeliveredResult(id='read-1', files=(), notification='Authority read'),))
        self.assertEqual(action.to_dict(), expected)
        self.assertEqual(_disposition_from_raw(expected), action)
        self.assertEqual(ap.Promote(notification='Winner').to_dict(), {'intent': 'Promote', 'notification': 'Winner'})
