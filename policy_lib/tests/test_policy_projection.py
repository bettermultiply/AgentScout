from dataclasses import FrozenInstanceError

import pytest

from ascout_policy import Admit, BlockedAction, BlockedReason, SiblingOutput, ToolRecord
from ascout_policy.schema import BranchStatusKind, CandidateFacts, _unpack_param


def test_match_blocked_action_is_typed_read_only_and_optional():
    assert CandidateFacts._from_raw({}).blocked_action is None
    candidate = CandidateFacts._from_raw({'blocked_action': {
        'action_id': 'edit-1', 'action_kind': 'tool_execution',
        'tool_name': 'edit', 'name': 'edit',
        'arguments': {'path': 'a.py', 'edits': [{'oldText': 'x', 'newText': 'y'}]},
        'reason': 'effect_gate', 'detail': 'specagent_pending_strong_review',
    }})
    blocked = candidate.blocked_action
    assert isinstance(blocked, BlockedAction)
    assert blocked.action_id == 'edit-1'
    assert blocked.tool_name == 'edit'
    assert blocked.reason is BlockedReason.EFFECT_GATE
    assert blocked.arguments['path'] == 'a.py'
    with pytest.raises(FrozenInstanceError):
        blocked.tool_name = 'read'
    with pytest.raises(TypeError):
        blocked.arguments['path'] = 'b.py'


def test_match_sibling_outputs_are_typed_read_only_and_optional():
    assert CandidateFacts._from_raw({}).sibling_outputs == ()
    candidate = CandidateFacts._from_raw({'sibling_outputs': [{
        'branch_id': 'branch-2', 'proposal_id': 'proposal-2', 'provenance': {'label': 'mock'},
        'status': 'finished', 'is_finished': True, 'output_text': 'answer',
        'source_truncated': False, 'preview_truncated': True, 'truncated': True,
    }]})
    (sibling,) = candidate.sibling_outputs
    assert isinstance(sibling, SiblingOutput)
    assert sibling.status is BranchStatusKind.FINISHED
    assert sibling.output_text == 'answer'
    assert sibling.is_finished and sibling.truncated and sibling.preview_truncated
    assert not sibling.source_truncated
    with pytest.raises(FrozenInstanceError):
        sibling.output_text = 'changed'
    with pytest.raises(TypeError):
        sibling.provenance['label'] = 'changed'


def test_predict_pool_and_action_history_preserve_timing_and_usage():
    context = {'session_reusable_tools': [{
        'branch_id': 'retired', 'action_id': 'read-1', 'started_at_ms': 73, 'output_text': 'cached',
    }]}
    (record,) = _unpack_param('predict', 'session_reusable_tools', {'context': context})
    assert isinstance(record, ToolRecord)
    assert record.branch_id == 'retired' and record.started_at_ms == 73
    assert record.output_text == 'cached'

    entry = ToolRecord._from_raw({'kind': 'model_inference', 'status': 'cancelled', 'usage': {'output_tokens': 5}})
    assert entry.usage['output_tokens'] == 5
    with pytest.raises(TypeError):
        entry.usage['output_tokens'] = 0
    assert ToolRecord._from_raw({}).usage is None
    assert Admit.admit_and_recheck(30) == {'admit': True, 'recheck_after_ms': 30}
