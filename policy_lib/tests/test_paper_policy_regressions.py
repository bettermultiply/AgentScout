import importlib.util
import json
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


def _read(action_id, path, *, output_text='file contents', is_error=False, status='succeeded'):
    return ap.ToolRecord._from_raw({
        'action_id': action_id, 'kind': 'tool_execution',
        'tool_name': 'read', 'status': status, 'is_error': is_error,
        'output_text': output_text, 'arguments': {'path': path},
    })


def _extract_prompt_payload(prompt: str) -> dict:
    return json.loads(prompt.rsplit('\n\n', 1)[1])


def test_specagent_salvages_accepted_prefix_and_counts_nested_settlements():
    specagent = _decisions('specagent')
    capabilities = Mock()
    capabilities.model_complete.return_value = {
        'text': '{"accepted_steps": 1, "reason": "wrong path", "replacement_action": null}',
    }
    results = [_read('first', 'a.py', output_text='alpha'), _read('second', 'b.py', output_text='beta')]
    verdict = specagent.match(ap.CandidateFacts._from_raw({}), results, {}, capabilities)
    assert verdict.verdict == ap.MatchVerdict.INCOMPATIBLE
    assert verdict.salvageable_results == [ap.DeliveredResult('first', 'SpecAgent accepted step: read', files=())]
    # Finding 1 & 4: verifier receives real observations, thinking='low', max_tokens=2048
    req = capabilities.model_complete.call_args.args[0]
    assert req['thinking'] == 'low'
    assert req['max_tokens'] == 2048
    payload = _extract_prompt_payload(req['prompt'])
    assert payload['candidate_length'] == 2
    assert payload['proposed_trajectory'][0]['pending'] is False
    assert payload['proposed_trajectory'][0]['output_text'] == 'alpha'
    assert payload['proposed_trajectory'][0]['is_error'] is False
    assert payload['proposed_trajectory'][1]['output_text'] == 'beta'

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


def test_specagent_reviews_effect_gate_held_action_even_with_zero_reads():
    specagent = _decisions('specagent')
    capabilities = Mock()
    capabilities.model_complete.return_value = {
        'text': '{"reason": "safe edit", "accepted_steps": 1, "replacement_action": null}',
    }
    held = {
        'blocked_action': {
            'action_id': 'edit-1', 'action_kind': 'tool_execution',
            'tool_name': 'edit', 'name': 'edit',
            'arguments': {'path': 'a.py', 'edits': [{'oldText': 'x', 'newText': 'y'}]},
            'reason': 'effect_gate', 'detail': 'specagent_pending_strong_review',
        },
        'branch': {'status': 'blocked', 'blocked_reason': 'effect_gate'},
    }
    verdict = specagent.match(ap.CandidateFacts._from_raw(held), [], {'adapter': 'coding'}, capabilities)
    assert verdict.verdict == ap.MatchVerdict.COMPATIBLE
    assert verdict.details['candidate_length'] == 1
    assert verdict.details['reason'] is None
    payload = _extract_prompt_payload(capabilities.model_complete.call_args.args[0]['prompt'])
    assert payload['candidate_length'] == 1
    assert payload['proposed_trajectory'] == [{
        'index': 1, 'tool': 'edit',
        'arguments': {'path': 'a.py', 'edits': [{'oldText': 'x', 'newText': 'y'}]},
        'pending': True, 'observation': None,
    }]
    cand = ap.DisposeCandidate._from_raw({'branch_id': 'draft', 'match': verdict.to_dict(), 'candidate_results': []})
    assert specagent.dispose([cand]).to_dict() == {'draft': {'intent': 'Promote'}}


def test_specagent_partial_accept_before_held_write_salvages_only_executed_reads_and_fuses():
    specagent = _decisions('specagent')
    capabilities = Mock()
    replacement = {'tool': 'edit', 'arguments': {'path': 'a.py', 'edits': [{'oldText': 'old', 'newText': 'fixed'}]}}
    capabilities.model_complete.return_value = {
        'text': json.dumps({'reason': 'wrong replacement text', 'accepted_steps': 2, 'replacement_action': replacement}),
    }
    results = [_read('r1', 'a.py', output_text='old'), _read('r2', 'b.py', output_text='ctx')]
    held = {
        'blocked_action': {
            'action_id': 'edit-1', 'action_kind': 'tool_execution',
            'tool_name': 'edit', 'name': 'edit',
            'arguments': {'path': 'a.py', 'edits': [{'oldText': 'old', 'newText': 'broken'}]},
            'reason': 'effect_gate',
        },
        'model_output_eligible': True,
    }
    verdict = specagent.match(ap.CandidateFacts._from_raw(held), results, {'adapter': 'coding'}, capabilities)
    assert verdict.verdict == ap.MatchVerdict.INCOMPATIBLE
    assert [r.id for r in verdict.salvageable_results] == ['r1', 'r2']
    cand = ap.DisposeCandidate._from_raw({
        'branch_id': 'draft', 'match': verdict.to_dict(), 'candidate_results': results,
        'candidate': {'model_output_eligible': True},
    })
    disposed = specagent.dispose([cand]).to_dict()['draft']
    assert disposed['intent'] == 'Salvage'
    assert [r['id'] for r in disposed['results']] == ['r1', 'r2']
    assert disposed['model_output'] == {'kind': 'tool_calls', 'tool_calls': [
        {'name': 'edit', 'arguments': {'path': 'a.py', 'edits': [{'oldText': 'old', 'newText': 'fixed'}]}},
    ]}


def test_specagent_readonly_commit_only_when_full_chunk_has_no_held_actions():
    specagent = _decisions('specagent')
    capabilities = Mock()
    six_reads = [_read(f'r{i}', f'f{i}.py') for i in range(6)]

    # 6 executed reads, stopped by extent_reached -> readonly_commit without calling Strong
    ext_cand = ap.CandidateFacts._from_raw({'branch': {'status': 'blocked', 'blocked_reason': 'extent_reached'}})
    verdict = specagent.match(ext_cand, six_reads, {'max_steps': 6}, capabilities)
    assert verdict.verdict == ap.MatchVerdict.COMPATIBLE
    assert verdict.details['readonly_commit'] is True
    capabilities.model_complete.assert_not_called()

    # 6 executed reads + held edit -> MUST review with Strong (n=7), NOT readonly_commit
    capabilities.model_complete.return_value = {
        'text': '{"reason": "bad edit", "accepted_steps": 6, "replacement_action": null}',
    }
    held_cand = ap.CandidateFacts._from_raw({
        'blocked_action': {
            'action_id': 'e1', 'action_kind': 'tool_execution',
            'tool_name': 'edit', 'name': 'edit', 'arguments': {'path': 'f0.py'},
            'reason': 'effect_gate',
        },
    })
    verdict2 = specagent.match(held_cand, six_reads, {'max_steps': 6}, capabilities)
    assert verdict2.verdict == ap.MatchVerdict.INCOMPATIBLE
    assert verdict2.details.get('readonly_commit') is not True
    capabilities.model_complete.assert_called_once()


def test_specagent_holds_final_answer_for_coding_and_not_tau2():
    specagent = _decisions('specagent')
    capabilities = Mock()
    capabilities.model_complete.return_value = {
        'text': '{"reason": "missing fix edit", "accepted_steps": 1, "replacement_action": null}',
    }
    results = [
        _read('r1', 'a.py', output_text='bug here'),
        ap.ToolRecord._from_raw({
            'action_id': 'm2', 'kind': 'model_inference', 'status': 'succeeded',
            'output_text': 'All done, no changes needed.', 'result': {'content': 'All done, no changes needed.', 'tool_calls': []},
        }),
    ]
    cand = ap.CandidateFacts._from_raw({'branch': {'status': 'finished'}})
    verdict = specagent.match(cand, results, {'adapter': 'coding', 'hold_final_answer': True}, capabilities)
    assert verdict.verdict == ap.MatchVerdict.INCOMPATIBLE
    assert verdict.details['has_held_final_answer'] is True
    payload = _extract_prompt_payload(capabilities.model_complete.call_args.args[0]['prompt'])
    assert payload['candidate_length'] == 2
    assert payload['proposed_trajectory'][1]['kind'] == 'final_answer'
    assert payload['proposed_trajectory'][1]['pending'] is True
    assert payload['proposed_trajectory'][1]['text'] == 'All done, no changes needed.'
    # Dispose salvages read r1 + reason instead of letting Weak declare victory
    dc = ap.DisposeCandidate._from_raw({'branch_id': 'draft', 'match': verdict.to_dict(), 'candidate_results': results})
    assert specagent.dispose([dc]).to_dict()['draft']['intent'] == 'Salvage'
    assert [r['id'] for r in specagent.dispose([dc]).to_dict()['draft']['results']] == ['r1']

    # tau2 with hold_final_answer=False does NOT append final_answer step
    capabilities.reset_mock()
    capabilities.model_complete.return_value = {
        'text': '{"reason": null, "accepted_steps": 1, "replacement_action": null}',
    }
    verdict_tau2 = specagent.match(cand, results, {'adapter': 'tau2', 'hold_final_answer': False}, capabilities)
    assert verdict_tau2.verdict == ap.MatchVerdict.COMPATIBLE
    assert verdict_tau2.details['has_held_final_answer'] is False
    payload_tau2 = _extract_prompt_payload(capabilities.model_complete.call_args.args[0]['prompt'])
    assert payload_tau2['candidate_length'] == 1


def test_specagent_coding_effect_predict_and_replacement_validation():
    specagent = _decisions('specagent')
    coding_cfg = {'adapter': 'coding', 'readonly_tools': ['read', 'grep', 'glob', 'ls'], 'write_tools': ['edit', 'write']}

    # Finding 5: predict() does not override policy.yaml candidate_guidance
    batch = specagent.predict(ap.ChanceInfo._from_raw({}), (), coding_cfg)
    assert len(batch.proposals) == 1
    assert batch.proposals[0].candidate_guidance is None

    # Finding 3: effect allows readonly tools & readonly bash (including harmless redirections & chained reads),
    # blocks edit/write/mutating bash/file redirections
    assert specagent.effect(ap.EffectAction('tool', 'read', {'path': 'a.py'}), coding_cfg) == ap.Effect.allow()
    assert specagent.effect(ap.EffectAction('tool', 'bash', {'command': 'git status'}), coding_cfg) == ap.Effect.allow()
    assert specagent.effect(ap.EffectAction('tool', 'bash', {'command': 'grep -rn foo src/ 2>/dev/null | head -30; ls src/ 2>/dev/null'}), coding_cfg) == ap.Effect.allow()
    assert specagent.effect(ap.EffectAction('tool', 'bash', {'command': "sed -n '1,20p' a.py 2>&1 | head"}), coding_cfg) == ap.Effect.allow()
    assert specagent.effect(ap.EffectAction('tool', 'edit', {'path': 'a.py'}), coding_cfg) == ap.Effect.block('specagent_pending_strong_review')
    assert specagent.effect(ap.EffectAction('tool', 'write', {'path': 'a.py', 'content': 'x'}), coding_cfg) == ap.Effect.block('specagent_pending_strong_review')
    assert specagent.effect(ap.EffectAction('tool', 'bash', {'command': 'pytest -q'}), coding_cfg) == ap.Effect.block('specagent_pending_strong_review')
    assert specagent.effect(ap.EffectAction('tool', 'bash', {'command': 'grep foo a.py > out.txt'}), coding_cfg) == ap.Effect.block('specagent_pending_strong_review')
    assert specagent.effect(ap.EffectAction('tool', 'bash', {'command': "sed -i 's/a/b/' a.py"}), coding_cfg) == ap.Effect.block('specagent_pending_strong_review')

    # Finding 3: _valid_replacement checks coding tool schemas and tau2 compatibility
    assert specagent._valid_replacement({'tool': 'read', 'arguments': {'path': 'a.py'}}, coding_cfg) is True
    assert specagent._valid_replacement({'tool': 'read', 'arguments': {'path': ''}}, coding_cfg) is False
    assert specagent._valid_replacement({'tool': 'bash', 'arguments': {'command': 'pytest -q'}}, coding_cfg) is True
    assert specagent._valid_replacement({'tool': 'bash', 'arguments': {'command': '   '}}, coding_cfg) is False
    assert specagent._valid_replacement({'tool': 'edit', 'arguments': {'path': 'a.py', 'edits': [{'oldText': 'a', 'newText': 'b'}]}}, coding_cfg) is True
    assert specagent._valid_replacement({'tool': 'edit', 'arguments': {'path': 'a.py'}}, coding_cfg) is False
    assert specagent._valid_replacement({'tool': 'write', 'arguments': {'path': 'a.py', 'content': 'hi'}}, coding_cfg) is True
    assert specagent._valid_replacement({'tool': 'write', 'arguments': {'path': 'a.py'}}, coding_cfg) is False
    assert specagent._valid_replacement({'type': 'message', 'content': 'done'}, coding_cfg) is False
    assert specagent._valid_replacement({'tool': 'unknown_hallucinated_tool', 'arguments': {'x': 1}}, coding_cfg) is False
    tau2_cfg = {'adapter': 'tau2', 'readonly_prefixes': ['airline.get_'], 'write_tools': ['airline.change_flight']}
    assert specagent._valid_replacement({'tool': 'airline.change_flight', 'arguments': {'reservation_id': 'R1'}}, tau2_cfg) is True

    # Finding 4: _verdict salvages truncated trailing replacement_action
    salvaged = specagent._verdict('{"reason": "bad edit", "accepted_steps": 1, "replacement_action": {"tool": "edit", "arg', 2)
    assert salvaged == {'accepted_steps': 1, 'reason': 'bad edit', 'replacement_action': None}


def test_specagent_four_level_classifier_supports_tau2_and_mcp_tools():
    specagent = _decisions('specagent')
    cfg = {'adapter': 'tau2', 'tool_classes': {'custom_read': False, 'custom_write': True}}
    # Level 1: official tool_classes overrides
    assert specagent.effect(ap.EffectAction('tool', 'custom_read', {}), cfg) == ap.Effect.allow()
    assert specagent.effect(ap.EffectAction('tool', 'custom_write', {}), cfg) == ap.Effect.block('specagent_pending_strong_review')
    # Level 3: exact tables + api_fetch HTTP method check
    assert specagent.effect(ap.EffectAction('tool', 'notion__API-post-search', {}), cfg) == ap.Effect.allow()
    assert specagent.effect(ap.EffectAction('tool', 'check_in', {}), cfg) == ap.Effect.block('specagent_pending_strong_review')
    assert specagent.effect(ap.EffectAction('tool', 'api_fetch', {'method': 'GET', 'url': '/items'}), cfg) == ap.Effect.allow()
    assert specagent.effect(ap.EffectAction('tool', 'api_fetch', {'method': 'HEAD', 'url': '/items'}), cfg) == ap.Effect.allow()
    assert specagent.effect(ap.EffectAction('tool', 'api_fetch', {'method': 'OPTIONS', 'url': '/items'}), cfg) == ap.Effect.allow()
    assert specagent.effect(ap.EffectAction('tool', 'api_fetch', {'method': 'POST', 'url': '/items'}), cfg) == ap.Effect.block('specagent_pending_strong_review')
    assert specagent.effect(ap.EffectAction('tool', 'api_fetch', {'url': '/items'}), cfg) == ap.Effect.block('specagent_pending_strong_review')
    # Level 4: tau2 & MCP markers + conservative unknown default
    assert specagent.effect(ap.EffectAction('tool', 'get_reservation_details', {'reservation_id': 'R1'}), cfg) == ap.Effect.allow()
    assert specagent.effect(ap.EffectAction('tool', 'svc__API-list-orders', {}), cfg) == ap.Effect.allow()
    assert specagent.effect(ap.EffectAction('tool', 'svc__memory_get', {}), cfg) == ap.Effect.allow()
    assert specagent.effect(ap.EffectAction('tool', 'mark_read', {}), cfg) == ap.Effect.block('specagent_pending_strong_review')
    assert specagent.effect(ap.EffectAction('tool', 'cancel_reservation', {'reservation_id': 'R1'}), cfg) == ap.Effect.block('specagent_pending_strong_review')
    assert specagent.effect(ap.EffectAction('tool', 'modify_pending_order_items', {}), cfg) == ap.Effect.block('specagent_pending_strong_review')
    assert specagent.effect(ap.EffectAction('tool', 'totally_unknown_tool', {}), cfg) == ap.Effect.block('specagent_pending_strong_review')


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
