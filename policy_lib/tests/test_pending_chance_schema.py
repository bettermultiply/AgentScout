import unittest

import ascout_policy as ap


class PendingChanceSchemaTest(unittest.TestCase):
    def test_from_raw_preserves_select_frontier_tool_and_arguments(self):
        chance = ap.PendingChance._from_raw({
            'chance_id': 'chance-7',
            'tool_name': 'read',
            'arguments': {'path': 'src/main.rs', 'offset': 10, 'limit': 20},
            'assumption_depth': 2,
            'rule_name': 'model_explore',
            'speculation_kind': 'tool_call',
        })

        self.assertEqual(chance.tool_name, 'read')
        self.assertEqual(chance.name, 'read')
        self.assertEqual(chance.arguments, {
            'path': 'src/main.rs', 'offset': 10, 'limit': 20,
        })

    def test_from_raw_accepts_legacy_name_without_arguments(self):
        chance = ap.PendingChance._from_raw({
            'chance_id': 'legacy',
            'name': 'read',
        })

        self.assertEqual(chance.tool_name, 'read')
        self.assertEqual(chance.name, 'read')
        self.assertEqual(chance.arguments, {})


if __name__ == '__main__':
    unittest.main()
