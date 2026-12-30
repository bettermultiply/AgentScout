import importlib.util
from pathlib import Path
import sys
from unittest.mock import Mock, patch

import ascout_policy as ap


POLICIES = Path(__file__).resolve().parents[2] / 'assets' / 'policy'


def _decisions(policy):
    directory = POLICIES / policy
    spec = importlib.util.spec_from_file_location(f'{policy}_decisions', directory / 'decisions.py')
    module = importlib.util.module_from_spec(spec)
    with patch.object(sys, 'path', [str(directory), *sys.path]):
        spec.loader.exec_module(module)
    return module


def _read(action_id, path):
    return ap.ToolRecord._from_raw({'action_id': action_id, 'kind': 'tool_execution',
                                    'tool_name': 'read', 'status': 'succeeded',
                                    'arguments': {'path': path}})


def test_specagent_salvages_accepted_prefix_and_counts_nested_settlements():
    specagent = _decisions('specagent')
    capabilities = Mock()
    capabilities.model_complete.return_value = {
        'text': '{"accepted_steps": 1, "reason": "wrong path", "replacement_action": null}',
    }
    results = [_read('first', 'a.py'), _read('second', 'b.py')]
    verdict = specagent.match(ap.CandidateFacts._from_raw({}), results, {}, capabilities)
    assert verdict.verdict == ap.MatchVerdict.INCOMPATIBLE
    assert verdict.salvageable_results == [ap.DeliveredResult('first', 'SpecAgent accepted step: read', files=())]
    candidate = ap.DisposeCandidate._from_raw({'branch_id': 'draft', 'match': verdict.to_dict(),
                                               'candidate_results': results})
    assert specagent.dispose([candidate]).to_dict() == {'draft': {'intent': 'Salvage', 'results': [
        {'id': 'first', 'notification': 'SpecAgent accepted step: read wrong path', 'files': []},
    ]}}

    specagent.on_task_end({}, [], [
        {'settlements': [{'disposition': 'Promote', 'rule_name': 'draft'}]},
        {'settlements': [{'disposition': 'Salvage', 'rule_name': 'draft'}, {'disposition': 'Discard'}]},
    ], None, capabilities)
    capabilities.record_write.assert_called_once_with('specagent/latest', {
        'accepted_steps': 1, 'review_calls': 3, 'repair_calls': 1,
        'settlements': {'Promote': 1, 'Salvage': 1, 'Discard': 1},
        'rules': {'draft': 2}, 'acceptance_rate': 1 / 3,
    })


def test_cost_aware_reuses_a_read_recorded_with_an_absolute_workspace_path():
    cost_aware = _decisions('cost_aware')
    proposal = ap.ProposalView._from_raw({
        'payload': {'tool_calls': [{'name': 'read', 'arguments': {'path': 'src/a.py'}}]},
        'provenance': {'extra': {'rule': cost_aware.MODEL, 'task': 'task', 'chance': 'chance'}},
    })
    authority = ap.CandidateFacts._from_raw({'status': 'succeeded', 'tool_calls': [
        {'id': 'target', 'name': 'read', 'arguments': {'path': 'src/a.py'}},
    ]})
    verdict = cost_aware.match_prediction(
        proposal, authority, ap.CandidateFacts._from_raw({'tool_reuse_eligible': True}),
        [_read('source', '/workspace/src/a.py')], ap.ActionFreshness(True, {'source': 'fresh'}),
        {cost_aware.LIVE: [['task', 'chance']]}, None, workspace='/workspace',
    )
    assert verdict.verdict == ap.MatchVerdict.COMPATIBLE
    assert verdict.reusable_tools == [ap.ToolReuse([ap.ToolReuseSource('source')], 'target')]


def test_readonly_policies_admit_tool_names_from_controller_and_offline_probes():
    swan = _decisions('swan')
    spec_memory = _decisions('spec_memory')
    for tool, arguments, allowed in (
        ('read', {'path': 'a.py'}, True),
        ('edit', {'path': 'a.py'}, False),
        ('bash', {'command': "sed -n '1p' a.py"}, True),
        ('bash', {'command': "sed '1p' a.py"}, False),
    ):
        for op in (ap.AdmitOp(tool, tool, arguments), ap.AdmitOp(tool, None, arguments),
                   ap.AdmitOp('tool_execution', tool, arguments)):
            assert swan.admit(op) is allowed, op
            assert spec_memory.admit(op, {}) is allowed, op
