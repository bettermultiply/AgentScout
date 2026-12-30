import unittest

import ascout_policy as ap
from ascout_policy.schema import _disposition_from_raw


class ToolReuseProtocolTest(unittest.TestCase):
    def test_legacy_positional_and_multisource_round_trip(self):
        legacy = ap.ToolReuse(sources=[ap.ToolReuseSource('source')], target_action_id='target')
        self.assertEqual(legacy.to_dict(), {'sources': [{'action_id': 'source'}], 'target_action_id': 'target'})
        reuse = ap.ToolReuse(target_action_id='target', arguments={'command': 'wc -c'}, output_position='pipe',
                             sources=[ap.ToolReuseSource('a'), ap.ToolReuseSource('a', 'sibling')])
        wire = reuse.to_dict()
        self.assertEqual(wire['sources'], [{'action_id': 'a'}, {'action_id': 'a', 'branch_id': 'sibling'}])
        self.assertNotIn('source_' + 'action_id', wire)
        match = ap.MatchResult._from_raw({'reusable_tools': [legacy.to_dict(), wire]})
        self.assertEqual([item.to_dict() for item in match.reusable_tools], [legacy.to_dict(), wire])
        for disposition in (ap.Yield, ap.Salvage):
            raw = disposition(reuse_tool_result=[reuse]).to_dict()
            self.assertEqual(_disposition_from_raw(raw).to_dict(), raw)

    def test_wave_c_delivery_and_derived_output_round_trip(self):
        reuse = ap.ToolReuse(
            sources=(ap.ToolReuseSource('source'),), target_action_id='target',
            derived_output={'text': 'derived', 'is_error': True, 'exit_code': 7},
        )
        delivered = ap.DeliveredResult(
            id='source', notification='copied', files=(),
            include_assistant_text=True, include_thinking=True,
        )
        salvage = ap.Salvage(results=[delivered], reuse_tool_result=[reuse])
        self.assertEqual(_disposition_from_raw(salvage.to_dict()).to_dict(), salvage.to_dict())
        self.assertEqual(ap.Discard(notification='released').to_dict(), {
            'intent': 'Discard', 'notification': 'released',
        })

    def test_match_context_exposes_ready_sibling_summaries(self):
        raw = {'branch_id': 'sibling', 'action_id': 'a', 'status': 'succeeded'}
        facts = ap.CandidateFacts._from_raw({'sibling_reusable_tools': [raw]})
        self.assertEqual(facts.sibling_reusable_tools, (raw,))
        self.assertEqual(ap.CandidateFacts._from_raw({}).sibling_reusable_tools, ())
