import importlib.util
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import Mock, patch

import yaml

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


class TomasuLLMVanillaTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.mod = _decisions('tomasullm')
        cls.cfg = yaml.safe_load((POLICIES / 'tomasullm' / 'policy.yaml').read_text())

    def test_cow_allows_workspace_tools_and_enforces_network_and_workspace_barriers(self):
        self.assertIs(self.cfg['rebalance'], False)
        rules = {rule['name']: rule for rule in self.cfg['rules']}
        self.assertEqual(rules['tool_runahead']['effect']['fs_write'], 'allow')
        self.assertEqual(rules['model_action_draft']['effect']['fs_write'], 'allow')
        self.assertEqual(self.cfg['select']['max_active_candidates'], 6)

        for tool, arguments in (
            ('bash', {'command': 'pytest tests/test_core.py'}),
            ('bash', {'command': 'bin/test sympy/core/tests/test_basic.py'}),
            ('read', {'path': 'src/app.py'}),
            ('read', {'path': '/workspace/src/app.py'}),
            ('grep', {'pattern': 'foo', 'path': 'src'}),
            ('glob', {'pattern': '*.py'}),
            ('ls', {'path': 'src'}),
        ):
            eff = self.mod.effect_runahead(
                ap.EffectAction(kind='tool_execution', tool=tool, arguments=arguments),
                workspace='/workspace',
            )
            self.assertEqual(eff.mode, ap.EffectMode.ALLOW, (tool, arguments, eff))

        # §3.1 barrier: drafted edit/write must hit Effect.block('drafted_edit_barrier')
        # and cannot pass canonical key / V_reuse.
        for tool, arguments in (
            ('edit', {'path': 'src/app.py', 'oldText': 'a', 'newText': 'b'}),
            ('write', {'path': 'src/new.py', 'content': 'x = 1\n'}),
            ('edit', {'path': '../escape.py', 'oldText': 'a', 'newText': 'b'}),
        ):
            eff = self.mod.effect_runahead(
                ap.EffectAction(kind='tool_execution', tool=tool, arguments=arguments),
                workspace='/workspace',
            )
            self.assertEqual(eff.mode, ap.EffectMode.BLOCK, (tool, arguments, eff))
            self.assertEqual(eff.reason, 'drafted_edit_barrier', (tool, arguments, eff))
            self.assertIsNone(self.mod._canonical_tool_key(tool, arguments, '/workspace'))

        # Network domain and network shell commands must hit the serial barrier (BLOCK).
        net_domain = self.mod.effect_runahead(
            ap.EffectAction(kind='net_access', tool=None, arguments={}, domain='net_access'),
            workspace='/workspace',
        )
        self.assertEqual(net_domain.mode, ap.EffectMode.BLOCK)
        for cmd in ('curl https://example.com', 'git fetch origin', 'pip install requests', 'ssh host ls'):
            eff = self.mod.effect_runahead(
                ap.EffectAction(kind='tool_execution', tool='bash', arguments={'command': cmd}),
                workspace='/workspace',
            )
            self.assertEqual(eff.mode, ap.EffectMode.BLOCK, (cmd, eff))

        # Out-of-workspace shell/path escapes must be denied.
        for tool, arguments in (
            ('bash', {'command': 'cd .. && ls'}),
            ('bash', {'command': 'cat ../../etc/passwd'}),
            ('read', {'path': '/etc/passwd'}),
            ('read', {'path': '../escape.py'}),
        ):
            eff = self.mod.effect_runahead(
                ap.EffectAction(kind='tool_execution', tool=tool, arguments=arguments),
                workspace='/workspace',
            )
            self.assertEqual(eff.mode, ap.EffectMode.DENY, (tool, arguments, eff))

    def test_tool_runahead_high_latency_admission_and_gap_b_no_early_discard(self):
        cfg = self.cfg['rules'][0]['admit']['policy_config']
        self.assertEqual(cfg['chain_depth'], 4)
        depth0 = ap.BranchView._from_raw({'branch_id': 'authority', 'is_candidate': False, 'assumption_depth': 0})
        depth3 = ap.BranchView._from_raw({'branch_id': 'b3', 'is_candidate': True, 'assumption_depth': 3})
        depth4 = ap.BranchView._from_raw({'branch_id': 'b4', 'is_candidate': True, 'assumption_depth': 4})

        # High-latency tools (weight >= 30) are admitted up to depth K=4; fast shell/read tools are rejected.
        for cmd, allowed in (
            ('pytest tests/test_core.py', True),
            ('python -m pytest tests/test_core.py', True),
            ('bin/test sympy/core/tests/test_basic.py', True),
            ('cargo test --lib', True),
            ('make check', True),
            ('grep -rn foo src/', False),
            ('sed -n 1,20p src/a.py', False),
            ('ls -la', False),
            ('python -c "print(1)"', False),
        ):
            op = ap.AdmitOp('bash', 'bash', {'command': cmd})
            self.assertIs(self.mod.admit_tool_runahead(op, depth0, cfg), allowed, cmd)
        self.assertTrue(self.mod.admit_tool_runahead(ap.AdmitOp('bash', 'bash', {'command': 'pytest tests/b.py'}), depth3, cfg))
        self.assertFalse(self.mod.admit_tool_runahead(ap.AdmitOp('bash', 'bash', {'command': 'pytest tests/c.py'}), depth4, cfg))
        self.assertFalse(self.mod.admit_tool_runahead(ap.AdmitOp('read', 'read', {'path': 'src/a.py'}), depth0, cfg))

        # Gap B: At Authority's Boundary 1 (T1 completes), ô(T1) polarity mismatch MUST NOT early-discard B1 (T2).
        proposal = ap.ProposalView._from_raw({
            'id': 'p1',
            'payload': {'isError': False, 'content': [{'type': 'text', 'text': '5 passed in 0.4s'}]},
            'provenance': {'source': 'draft_model', 'label': self.mod.TOOL_RUNAHEAD},
        })
        cand_b1 = ap.CandidateFacts._from_raw({
            'branch': {'branch_id': 'b1', 'is_candidate': True, 'assumption_depth': 1},
            'speculation_kind': 'tool_execution',
            'full_acceptance_eligible': True,
            'tool_reuse_eligible': False,
            'yielded': False,
        })
        authority_b1 = ap.CandidateFacts._from_raw({
            'branch': {'branch_id': 'authority', 'is_candidate': False, 'assumption_depth': 0},
        })
        pre_tool = ap.ToolRecord._from_raw({
            'action_id': 'a1', 'kind': 'tool_execution', 'tool_name': 'read', 'status': 'succeeded',
            'arguments': {'path': 'src/a.py'},
            'result': {'is_error': False, 'content': [{'type': 'text', 'text': 'x = 1'}]},
        })
        fresh = ap.ActionFreshness(True, {'a1': 'fresh'})
        reads = ap.ActionReads._from_raw({})
        writes = ap.ActionWrites._from_raw({})
        suffix = ap.AuthoritySuffix._from_raw({})

        # Actual T1 failed (is_error=True) while draft predicted pass (isError=False) -> STILL park B1 via Yield!
        diverged_polarity = {'is_error': True, 'content': [{'type': 'text', 'text': '1 failed'}]}
        matched_b1 = self.mod.match_runahead(
            proposal, cand_b1, authority_b1, diverged_polarity, [pre_tool], reads, writes, fresh, suffix, '/workspace',
        )
        self.assertFalse((matched_b1.details or {}).get('v_pred_polarity'))
        self.assertTrue((matched_b1.details or {}).get('park_for_next_turn'))
        disp_b1 = self.mod.dispose_runahead([ap.DisposeCandidate._from_raw({
            'branch_id': 'b1', 'chance_id': 'c1', 'is_finished': True, 'yielded': False,
            'match': matched_b1.to_dict(), 'candidate': {'full_acceptance_eligible': True},
            'candidate_results': [pre_tool],
        })], parent_branch_id='authority')
        self.assertEqual(disp_b1.to_dict(), {'b1': {'intent': 'Yield'}})

        # Tainted candidate tool at Boundary 1 must still be discarded fail-closed.
        tainted_b1 = self.mod.match_runahead(
            proposal, cand_b1, authority_b1, diverged_polarity, [pre_tool], reads, writes,
            ap.ActionFreshness(True, {'a1': 'tainted'}), suffix, '/workspace',
        )
        self.assertFalse((tainted_b1.details or {}).get('park_for_next_turn'))

        # Boundary 2: Authority still emits T2 after seeing real õ(T1) -> B1 commits T2 via Salvage!
        cand_b2 = ap.CandidateFacts._from_raw({
            'branch': {'branch_id': 'b1', 'is_candidate': True, 'assumption_depth': 1},
            'speculation_kind': 'tool_execution',
            'tool_reuse_eligible': True,
            'yielded': True,
        })
        auth_hit = ap.CandidateFacts._from_raw({
            'tool_calls': [{'id': 't_next', 'name': 'read', 'arguments': {'path': '/workspace/src/a.py'}}],
        })
        hit_b2 = self.mod.match_runahead(
            proposal, cand_b2, auth_hit, None, [pre_tool], reads, writes, fresh, suffix, '/workspace',
        )
        self.assertEqual(list(hit_b2.reusable_tools), [ap.ToolReuse((ap.ToolReuseSource('a1'),), 't_next')])
        disp_hit = self.mod.dispose_runahead([ap.DisposeCandidate._from_raw({
            'branch_id': 'b1', 'chance_id': 'c1', 'is_finished': True, 'yielded': True,
            'match': hit_b2.to_dict(),
            'candidate': {'branch': {'branch_id': 'b1', 'policy_state': {}}, 'tool_reuse_eligible': True},
            'candidate_results': [pre_tool],
        })], parent_branch_id='authority')
        self.assertEqual(disp_hit.to_dict()['b1']['intent'], 'Salvage')

        # Mismatch at Boundary 2 strictly Discards (never re-Yields).
        auth_miss = ap.CandidateFacts._from_raw({
            'tool_calls': [{'id': 't_other', 'name': 'read', 'arguments': {'path': 'src/other.py'}}],
        })
        miss_b2 = self.mod.match_runahead(
            proposal, cand_b2, auth_miss, None, [pre_tool], reads, writes, fresh, suffix, '/workspace',
        )
        disp_miss = self.mod.dispose_runahead([ap.DisposeCandidate._from_raw({
            'branch_id': 'b1', 'chance_id': 'c1', 'is_finished': True, 'yielded': True,
            'match': miss_b2.to_dict(), 'candidate': {'tool_reuse_eligible': True},
            'candidate_results': [pre_tool],
        })], parent_branch_id='authority')
        self.assertEqual(disp_miss.to_dict(), {'b1': {'intent': 'Discard'}})

    def test_nested_chain_zero_remount_adoption_happy_and_squash_paths(self):
        reads = ap.ActionReads._from_raw({})
        writes = ap.ActionWrites._from_raw({})
        suffix = ap.AuthoritySuffix._from_raw({})

        # 1. B1 spawns nested B2 via predict_tool_runahead -> marks B1.policy_state['nested_child_owner'] = 'b1'.
        caps = Mock()
        caps.model_complete.return_value = {'text': '{"text": "1 passed", "is_error": false}'}
        runtime = ap.RuntimeView._from_raw({'capabilities': {'effect_protection': {'fs_cow': True}}})
        b1_view = ap.BranchView._from_raw({'branch_id': 'b1', 'is_candidate': True, 'assumption_depth': 1})
        pred = self.mod.predict_tool_runahead(
            ap.ChanceInfo._from_raw({'chance_id': 'c2', 'tool_name': 'bash', 'arguments': {'command': 'pytest tests/a.py'}}),
            b1_view, (), runtime, (), caps, {'max_live_candidates': 4, 'obs_drafter_model': 'deepseek/deepseek-flash'},
        )
        self.assertIsInstance(pred, ap.WithState)
        self.assertEqual(pred.patch, {self.mod.NESTED_CHILD_OWNER: 'b1'})

        b2_prop = ap.ProposalView._from_raw({
            'id': 'p2',
            'payload': {'isError': False, 'content': [{'type': 'text', 'text': '1 passed'}]},
            'provenance': {'source': 'draft_model', 'label': self.mod.TOOL_RUNAHEAD},
        })
        b1_as_parent = ap.CandidateFacts._from_raw({
            'branch': {'branch_id': 'b1', 'is_candidate': True, 'assumption_depth': 1},
        })
        b2_inner = ap.CandidateFacts._from_raw({
            'branch': {'branch_id': 'b2', 'is_candidate': True, 'assumption_depth': 2},
            'speculation_kind': 'tool_execution',
            'tool_reuse_eligible': False,
            'yielded': False,
        })
        t3_rec = ap.ToolRecord._from_raw({
            'action_id': 't3', 'kind': 'tool_execution', 'tool_name': 'bash', 'status': 'succeeded',
            'arguments': {'command': 'pytest tests/b.py'},
            'result': {'is_error': False, 'content': [{'type': 'text', 'text': '2 passed'}]},
        })
        t2_rec = ap.ToolRecord._from_raw({
            'action_id': 't2', 'kind': 'tool_execution', 'tool_name': 'bash', 'status': 'succeeded',
            'arguments': {'command': 'pytest tests/a.py'},
            'result': {'is_error': False, 'content': [{'type': 'text', 'text': '1 passed'}]},
        })

        # 2. Happy path: V_pred(T2) passes inside B1 -> B2 parks via Yield() & keeps nested_child_owner='b1'.
        inner_ok = self.mod.match_runahead(
            b2_prop, b2_inner, b1_as_parent, {'is_error': False, 'content': [{'type': 'text', 'text': '1 passed'}]},
            [t3_rec], reads, writes, ap.ActionFreshness(True, {'t3': 'fresh'}), suffix, '/workspace',
        )
        self.assertTrue((inner_ok.details or {}).get('is_nested'))
        self.assertTrue((inner_ok.details or {}).get('park_for_next_turn'))
        disp_inner_ok = self.mod.dispose_runahead([ap.DisposeCandidate._from_raw({
            'branch_id': 'b2', 'chance_id': 'c2', 'is_finished': True, 'yielded': False,
            'match': inner_ok.to_dict(), 'candidate': {}, 'candidate_results': [t3_rec],
        })], parent_branch_id='b1')
        self.assertIsInstance(disp_inner_ok, ap.WithState)
        self.assertEqual(disp_inner_ok.patch, {self.mod.NESTED_CHILD_OWNER: 'b1'})
        self.assertEqual(disp_inner_ok.result.to_dict(), {'b2': {'intent': 'Yield'}})

        # B1 settles on Authority with V_reuse(T2) and nested_child_owner=='b1' -> commits via Yield(reuse=[T2]).
        b1_prop = ap.ProposalView._from_raw({'id': 'p1', 'provenance': {'source': 'draft_model', 'label': self.mod.MODEL_ACTION_DRAFT}})
        b1_cand = ap.CandidateFacts._from_raw({
            'branch': {'branch_id': 'b1', 'is_candidate': True, 'assumption_depth': 1, 'policy_state': {'nested_child_owner': 'b1'}},
            'speculation_kind': 'model_inference', 'tool_reuse_eligible': True,
        })
        auth_t2 = ap.CandidateFacts._from_raw({
            'tool_calls': [{'id': 'auth-t2', 'name': 'bash', 'arguments': {'command': 'pytest tests/a.py'}}],
        })
        b1_match = self.mod.match_runahead(
            b1_prop, b1_cand, auth_t2, None, [t2_rec], reads, writes,
            ap.ActionFreshness(True, {'t2': 'fresh'}), suffix, '/workspace',
        )
        disp_b1_yield = self.mod.dispose_runahead([ap.DisposeCandidate._from_raw({
            'branch_id': 'b1', 'chance_id': 'c1', 'is_finished': True, 'yielded': False,
            'match': b1_match.to_dict(),
            'candidate': {'branch': {'branch_id': 'b1', 'policy_state': {'nested_child_owner': 'b1'}}, 'tool_reuse_eligible': True},
            'candidate_results': [t2_rec],
        })], parent_branch_id='authority')
        self.assertEqual(disp_b1_yield.to_dict()['b1']['intent'], 'Yield')
        self.assertEqual(disp_b1_yield.to_dict()['b1']['reuse_tool_result'], [{'sources': [{'action_id': 't2'}], 'target_action_id': 'auth-t2'}])

        # Adopted B2 (reattached=True, inherited nested_child_owner='b1' != 'b2') commits T3 on Authority via Salvage!
        b2_adopted = ap.CandidateFacts._from_raw({
            'branch': {'branch_id': 'b2', 'is_candidate': True, 'assumption_depth': 1, 'policy_state': {'nested_child_owner': 'b1'}},
            'speculation_kind': 'model_inference', 'reattached': True, 'yielded': False, 'tool_reuse_eligible': True,
        })
        auth_t3 = ap.CandidateFacts._from_raw({
            'tool_calls': [{'id': 'auth-t3', 'name': 'bash', 'arguments': {'command': 'cd /workspace && pytest tests/b.py'}}],
        })
        b2_match = self.mod.match_runahead(
            b2_prop, b2_adopted, auth_t3, None, [t3_rec], reads, writes,
            ap.ActionFreshness(True, {'t3': 'fresh'}), suffix, '/workspace',
        )
        self.assertEqual(list(b2_match.reusable_tools), [ap.ToolReuse((ap.ToolReuseSource('t3'),), 'auth-t3')])
        disp_b2_commit = self.mod.dispose_runahead([ap.DisposeCandidate._from_raw({
            'branch_id': 'b2', 'chance_id': 'c_next', 'is_finished': True, 'yielded': False,
            'match': b2_match.to_dict(),
            'candidate': {'branch': {'branch_id': 'b2', 'policy_state': {'nested_child_owner': 'b1'}}, 'reattached': True, 'tool_reuse_eligible': True},
            'candidate_results': [t3_rec],
        })], parent_branch_id='authority')
        self.assertEqual(disp_b2_commit.to_dict()['b2']['intent'], 'Salvage')

        # 3. Squash path: V_pred(T2) fails inside B1 -> B2 is squashed (Discard) & clears nested_child_owner;
        # B1 then commits T2 via Salvage (not Yield).
        inner_bad = self.mod.match_runahead(
            b2_prop, b2_inner, b1_as_parent, {'is_error': True, 'content': [{'type': 'text', 'text': '1 failed'}]},
            [t3_rec], reads, writes, ap.ActionFreshness(True, {'t3': 'fresh'}), suffix, '/workspace',
        )
        self.assertFalse((inner_bad.details or {}).get('park_for_next_turn'))
        disp_inner_bad = self.mod.dispose_runahead([ap.DisposeCandidate._from_raw({
            'branch_id': 'b2', 'chance_id': 'c2', 'is_finished': True, 'yielded': False,
            'match': inner_bad.to_dict(), 'candidate': {}, 'candidate_results': [t3_rec],
        })], parent_branch_id='b1')
        self.assertIsInstance(disp_inner_bad, ap.WithState)
        self.assertEqual(disp_inner_bad.patch, {self.mod.NESTED_CHILD_OWNER: None})
        self.assertEqual(disp_inner_bad.result.to_dict(), {'b2': {'intent': 'Discard'}})

        disp_b1_salvage = self.mod.dispose_runahead([ap.DisposeCandidate._from_raw({
            'branch_id': 'b1', 'chance_id': 'c1', 'is_finished': True, 'yielded': False,
            'match': b1_match.to_dict(),
            'candidate': {'branch': {'branch_id': 'b1', 'policy_state': {'nested_child_owner': None}}, 'tool_reuse_eligible': True},
            'candidate_results': [t2_rec],
        })], parent_branch_id='authority')
        self.assertEqual(disp_b1_salvage.to_dict()['b1']['intent'], 'Salvage')

    def test_model_action_draft_exact_reuse_cd_norm_wait_and_strict_discard(self):
        for rule in self.cfg['rules']:
            self.assertNotIn('candidate_guidance', rule['predict']['defaults'])
        proposal = ap.ProposalView._from_raw({
            'id': 'p2',
            'provenance': {'source': 'draft_model', 'label': self.mod.MODEL_ACTION_DRAFT},
        })
        reads = ap.ActionReads._from_raw({})
        writes = ap.ActionWrites._from_raw({
            'mounts': {'/workspace': {'paths': ['/workspace/.pytest_cache/v/cache'], 'publish': True}},
            'by_action': [{'action_id': 's1', 'mounts': {'/workspace': {'paths': ['/workspace/.pytest_cache/v/cache']}}}],
        })
        suffix = ap.AuthoritySuffix._from_raw({})
        fresh = ap.ActionFreshness(True, {'s1': 'fresh'})
        pytest_rec = ap.ToolRecord._from_raw({
            'action_id': 's1', 'kind': 'tool_execution', 'tool_name': 'bash', 'status': 'succeeded',
            'arguments': {'command': 'pytest tests/test_core.py'},
            'result': {'is_error': False, 'content': [{'type': 'text', 'text': '1 passed'}]},
        })

        # 1. Redundant leading `cd <workspace> &&` + unquoted whitespace canonicalize cleanly.
        authority = ap.CandidateFacts._from_raw({
            'tool_calls': [{'id': 't1', 'name': 'bash', 'arguments': {'command': 'cd /workspace && pytest  tests/test_core.py '}}],
        })
        candidate = ap.CandidateFacts._from_raw({
            'speculation_kind': 'model_inference', 'tool_reuse_eligible': True,
        })
        matched = self.mod.match_runahead(
            proposal, candidate, authority, None, [pytest_rec], reads, writes, fresh, suffix, '/workspace',
        )
        self.assertEqual(list(matched.reusable_tools), [ap.ToolReuse((ap.ToolReuseSource('s1'),), 't1')])
        disp = self.mod.dispose_runahead([ap.DisposeCandidate._from_raw({
            'branch_id': 'b2', 'chance_id': 'c2', 'is_finished': True, 'yielded': False,
            'match': matched.to_dict(), 'candidate': {'tool_reuse_eligible': True},
            'candidate_results': [pytest_rec],
        })])
        self.assertEqual(disp.to_dict()['b2']['intent'], 'Salvage')
        self.assertEqual(disp.to_dict()['b2']['reuse_tool_result'], [{'sources': [{'action_id': 's1'}], 'target_action_id': 't1'}])

        # Non-workspace `cd <subdir> &&` must NOT be stripped.
        sub_cd = ap.CandidateFacts._from_raw({
            'tool_calls': [{'id': 't_sub', 'name': 'bash', 'arguments': {'command': 'cd /workspace/sub && pytest tests/test_core.py'}}],
        })
        self.assertEqual(
            self.mod.match_runahead(proposal, candidate, sub_cd, None, [pytest_rec], reads, writes, fresh, suffix, '/workspace').reusable_tools,
            (),
        )

        # 1b. Exact-matched COW bash artifact write transfers workspace write delta alongside ToolReuse;
        # drafted edit/write are rejected by §3.1 barrier and cannot pass V_reuse.
        gen_args = {'command': 'python3 scripts/build_cache.py'}
        gen_rec = ap.ToolRecord._from_raw({
            'action_id': 's_gen', 'kind': 'tool_execution', 'tool_name': 'bash', 'status': 'succeeded',
            'arguments': gen_args,
            'result': {'is_error': False, 'content': [{'type': 'text', 'text': 'Built cache'}]},
        })
        gen_writes = ap.ActionWrites._from_raw({
            'mounts': {'/workspace': {'paths': ['/workspace/build/index.json'], 'publish': True}},
            'by_action': [{'action_id': 's_gen', 'mounts': {'/workspace': {'paths': ['/workspace/build/index.json']}}}],
        })
        gen_auth = ap.CandidateFacts._from_raw({
            'tool_calls': [{'id': 't_gen', 'name': 'bash', 'arguments': gen_args}],
        })
        gen_match = self.mod.match_runahead(
            proposal, candidate, gen_auth, None, [gen_rec], reads, gen_writes,
            ap.ActionFreshness(True, {'s_gen': 'fresh'}), suffix, '/workspace',
        )
        self.assertEqual(list(gen_match.reusable_tools), [ap.ToolReuse((ap.ToolReuseSource('s_gen'),), 't_gen')])
        self.assertEqual(len(gen_match.salvageable_results), 1)
        self.assertEqual(gen_match.salvageable_results[0].files, ('/workspace/build/index.json',))
        gen_disp = self.mod.dispose_runahead([ap.DisposeCandidate._from_raw({
            'branch_id': 'b_gen', 'chance_id': 'c_gen', 'is_finished': True, 'yielded': False,
            'match': gen_match.to_dict(), 'candidate': {'tool_reuse_eligible': True},
            'candidate_results': [gen_rec],
        })])
        self.assertEqual(gen_disp.to_dict()['b_gen']['intent'], 'Salvage')
        self.assertEqual(gen_disp.to_dict()['b_gen']['results'][0]['files'], ['/workspace/build/index.json'])

        edit_args = {'path': 'src/app.py', 'oldText': 'old', 'newText': 'new'}
        edit_rec = ap.ToolRecord._from_raw({
            'action_id': 's_edit', 'kind': 'tool_execution', 'tool_name': 'edit', 'status': 'succeeded',
            'arguments': edit_args,
            'result': {'is_error': False, 'content': [{'type': 'text', 'text': 'Successfully replaced text'}]},
        })
        edit_auth = ap.CandidateFacts._from_raw({
            'tool_calls': [{'id': 't_edit', 'name': 'edit', 'arguments': edit_args}],
        })
        edit_match = self.mod.match_runahead(
            proposal, candidate, edit_auth, None, [edit_rec], reads, writes,
            ap.ActionFreshness(True, {'s_edit': 'fresh'}), suffix, '/workspace',
        )
        self.assertEqual(edit_match.reusable_tools, ())
        self.assertEqual(edit_match.salvageable_results, ())

        # 2. Exact match still in flight in active_tools -> Wait.
        in_flight_cand = ap.CandidateFacts._from_raw({
            'speculation_kind': 'model_inference',
            'tool_reuse_eligible': True,
            'active_tools': [{'action_id': 's1', 'tool_name': 'bash', 'arguments': {'command': 'pytest tests/test_core.py'}}],
        })
        waiting = self.mod.match_runahead(
            proposal, in_flight_cand, authority, None, [], reads, ap.ActionWrites._from_raw({}), fresh, suffix, '/workspace',
        )
        self.assertTrue((waiting.details or {}).get('wait_for_tool'))
        disp_wait = self.mod.dispose_runahead([ap.DisposeCandidate._from_raw({
            'branch_id': 'b2', 'chance_id': 'c2', 'is_finished': False, 'yielded': False,
            'match': waiting.to_dict(), 'candidate': {'tool_reuse_eligible': True},
        })])
        self.assertEqual(disp_wait.to_dict(), {'b2': {'intent': 'Wait'}})

        # 2b. Empty active_tools MUST NOT Wait even if candidate.tool_calls is populated.
        no_active_cand = ap.CandidateFacts._from_raw({
            'speculation_kind': 'model_inference',
            'tool_reuse_eligible': True,
            'active_tools': [],
            'tool_calls': [{'id': 't1', 'name': 'bash', 'arguments': {'command': 'pytest tests/test_core.py'}}],
        })
        no_wait = self.mod.match_runahead(
            proposal, no_active_cand, authority, None, [], reads, ap.ActionWrites._from_raw({}), fresh, suffix, '/workspace',
        )
        self.assertFalse((no_wait.details or {}).get('wait_for_tool'))
        disp_no_wait = self.mod.dispose_runahead([ap.DisposeCandidate._from_raw({
            'branch_id': 'b2', 'chance_id': 'c2', 'is_finished': False, 'yielded': False,
            'match': no_wait.to_dict(), 'candidate': {'tool_reuse_eligible': True},
        })])
        self.assertEqual(disp_no_wait.to_dict(), {'b2': {'intent': 'Discard'}})

        # 3. Different flags / pipe suffix / different tool -> strictly Discard (no pipe rewrite, no Yield).
        for bad_call in (
            {'id': 't2', 'name': 'bash', 'arguments': {'command': 'pytest tests/test_core.py -q'}},
            {'id': 't3', 'name': 'bash', 'arguments': {'command': 'pytest tests/test_core.py | tail -n 5'}},
            {'id': 't4', 'name': 'read', 'arguments': {'path': 'src/other.py'}},
        ):
            mismatch = self.mod.match_runahead(
                proposal, candidate, ap.CandidateFacts._from_raw({'tool_calls': [bad_call]}),
                None, [pytest_rec], reads, writes, fresh, suffix, '/workspace',
            )
            self.assertEqual(mismatch.reusable_tools, (), bad_call)
            self.assertEqual(mismatch.salvageable_results, (), bad_call)
            disp_miss = self.mod.dispose_runahead([ap.DisposeCandidate._from_raw({
                'branch_id': 'b2', 'chance_id': 'c2', 'is_finished': True, 'yielded': False,
                'match': mismatch.to_dict(), 'candidate': {'tool_reuse_eligible': True},
                'candidate_results': [pytest_rec],
            })])
            self.assertEqual(disp_miss.to_dict(), {'b2': {'intent': 'Discard'}}, bad_call)

    def test_dual_path_top_k_prediction_and_env_state_digest(self):
        runtime = ap.RuntimeView._from_raw({'capabilities': {'effect_protection': {'fs_cow': True}}})
        dummy_branch = ap.CandidateSummary._from_raw({'branch_id': 'live'})
        model_cfg = self.cfg['rules'][1]['predict']['policy_config']
        tool_cfg = self.cfg['rules'][0]['predict']['policy_config']
        self.assertEqual(model_cfg['max_live_candidates'], 6)
        self.assertEqual(tool_cfg['max_live_candidates'], 6)

        # 1. Outer predict_model_action emits 2 proposals (rank 1 & 2, no candidate_guidance)
        # when >= 2 slots remain, degrades cleanly to 1 when 1 slot remains, and Abstains at 0.
        self.assertFalse(hasattr(self.mod, 'SECONDARY_ACTION_GUIDANCE'))
        batch2 = self.mod.predict_model_action(runtime, (), model_cfg)
        self.assertIsInstance(batch2, ap.PredictBatch)
        self.assertEqual(len(batch2.proposals), 2)
        self.assertEqual(batch2.proposals[0].provenance.extra, {'rank': 1})
        self.assertIsNone(batch2.proposals[0].candidate_guidance)
        self.assertEqual(batch2.proposals[1].provenance.extra, {'rank': 2})
        self.assertIsNone(batch2.proposals[1].candidate_guidance)

        batch1 = self.mod.predict_model_action(runtime, [dummy_branch] * 5, model_cfg)
        self.assertIsInstance(batch1, ap.PredictBatch)
        self.assertEqual(len(batch1.proposals), 1)
        self.assertEqual(batch1.proposals[0].provenance.extra, {'rank': 1})

        abstain = self.mod.predict_model_action(runtime, [dummy_branch] * 6, model_cfg)
        self.assertIsInstance(abstain, ap.Abstain)

        # 2. Outer predict_tool_runahead emits 2 distinct proposals + includes env state digest in prompt.
        caps = Mock()
        caps.model_complete.return_value = {'text': '{"text": "3 passed", "is_error": false}'}
        history = (
            ap.ToolRecord._from_raw({
                'action_id': 'h1', 'kind': 'tool_execution', 'tool_name': 'edit',
                'arguments': {'path': '/workspace/src/core.py', 'oldText': 'a', 'newText': 'b'},
                'exit_code': 0, 'output_text': 'ok',
            }),
            ap.ToolRecord._from_raw({
                'action_id': 'h2', 'kind': 'tool_execution', 'tool_name': 'bash',
                'arguments': {'command': 'cd /workspace && pytest tests/test_core.py'},
                'exit_code': 1, 'output_text': '1 failed',
            }),
        )
        chance = ap.ChanceInfo._from_raw({
            'chance_id': 'c1', 'tool_name': 'bash', 'arguments': {'command': 'pytest tests/test_core.py'},
        })
        outer_branch = ap.BranchView._from_raw({'branch_id': 'authority', 'is_candidate': False, 'assumption_depth': 0})
        outer_pred = self.mod.predict_tool_runahead(
            chance, outer_branch, history, runtime, (), caps, tool_cfg, workspace='/workspace',
        )
        self.assertIsInstance(outer_pred, ap.PredictBatch)
        self.assertEqual(len(outer_pred.proposals), 2)
        self.assertEqual(outer_pred.proposals[0].provenance.extra, {'rank': 1})
        self.assertIsNone(outer_pred.proposals[0].candidate_guidance)
        self.assertEqual(outer_pred.proposals[1].provenance.extra, {'rank': 2})
        self.assertIsNone(outer_pred.proposals[1].candidate_guidance)
        self.assertEqual(outer_pred.proposals[0].payload, outer_pred.proposals[1].payload)

        prompt = caps.model_complete.call_args[0][0]['prompt']
        self.assertIn('Environment state digest:', prompt)
        self.assertIn('Workspace (cwd): /workspace', prompt)
        self.assertIn('Recently modified files: src/core.py', prompt)
        self.assertIn('pytest tests/test_core.py', prompt)
        self.assertIn('edit/write are speculation barriers', prompt)

        # Degrades cleanly to 1 proposal when only 1 slot remains.
        outer_tight = self.mod.predict_tool_runahead(
            chance, outer_branch, history, runtime, [dummy_branch] * 5, caps, tool_cfg, workspace='/workspace',
        )
        self.assertIsInstance(outer_tight, ap.PredictBatch)
        self.assertEqual(len(outer_tight.proposals), 1)

        # 3. Inner nested predict_tool_runahead stays single-path (1 proposal) and tracks NESTED_CHILD_OWNER.
        nested_branch = ap.BranchView._from_raw({'branch_id': 'b1', 'is_candidate': True, 'assumption_depth': 1})
        nested_pred = self.mod.predict_tool_runahead(
            chance, nested_branch, history, runtime, (), caps, tool_cfg, workspace='/workspace',
        )
        self.assertIsInstance(nested_pred, ap.WithState)
        self.assertEqual(nested_pred.patch, {self.mod.NESTED_CHILD_OWNER: 'b1'})
        self.assertEqual(len(nested_pred.result.proposals), 1)
        self.assertEqual(nested_pred.result.proposals[0].provenance.extra, {'rank': 1})


class TestTransparentIsolationNoGuidance(unittest.TestCase):
    """COW/EEC/speculation isolation must remain transparent to draft models."""

    POLICY_FILES = (
        'specagent/ascout.yaml',
        'specagent/tau2_ascout.yaml',
        'composed_ascout/policy.yaml',
        'specagent/policy.yaml',
    )

    def test_no_candidate_guidance_in_specagent_and_composed_policies(self):
        for rel in self.POLICY_FILES:
            path = POLICIES / rel
            cfg = yaml.safe_load(path.read_text(encoding='utf-8'))
            for rule in cfg.get('rules') or ():
                predict = rule.get('predict') or {}
                self.assertNotIn('candidate_guidance', predict, rel)
                for block_name in ('draft', 'defaults'):
                    block = predict.get(block_name)
                    if isinstance(block, dict):
                        self.assertNotIn('candidate_guidance', block, f'{rel} ({block_name})')

    def test_tau2_live_stage_policy_does_not_inject_candidate_guidance(self):
        import tempfile

        mod_path = POLICIES.parents[1] / 'tools' / 'tau2-bench' / 'run_tau2_live.py'
        spec = importlib.util.spec_from_file_location('run_tau2_live_test', mod_path)
        assert spec and spec.loader
        run_tau2_live = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(run_tau2_live)

        with tempfile.TemporaryDirectory() as tmp:
            _, staged_root, _ = run_tau2_live.stage_policy(
                'specagent',
                Path(tmp),
                model='mock/strong',
                spec_model='mock/weak',
            )
            staged = yaml.safe_load((staged_root / 'specagent' / 'policy.yaml').read_text(encoding='utf-8'))
            for rule in staged.get('rules') or ():
                predict = rule.get('predict') or {}
                self.assertNotIn('candidate_guidance', predict)
                draft = predict.get('draft')
                if isinstance(draft, dict):
                    self.assertNotIn('candidate_guidance', draft)


class TestComposedNestedModelRunahead(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.policy_dir = POLICIES / 'composed_ascout'
        cls.cfg = yaml.safe_load((cls.policy_dir / 'policy.yaml').read_text())
        assets_policy = str(POLICIES)
        if assets_policy not in sys.path:
            sys.path.insert(0, assets_policy)
        cls.mod = _decisions('composed_ascout')
        cls.runahead = importlib.import_module('tomasullm.runahead')

    def test_yaml_declares_nested_model_runahead_rule(self):
        rules = {r['name']: r for r in self.cfg['rules']}
        self.assertIn('tomasullm_model_runahead', rules)
        rule = rules['tomasullm_model_runahead']
        self.assertEqual(rule['admit']['include'], [{'kind': 'model_inference', 'max_depth': 2}])
        self.assertEqual(rule['admit']['function'], 'admit_composed_model_runahead')
        self.assertEqual(rule['launch'], 'eager')
        self.assertEqual(rule['predict']['function'], 'predict_composed_model_runahead')
        self.assertTrue(rule['predict']['policy_config']['static_post_edit_only'])
        self.assertEqual(rule['extent']['max_steps'], 2)
        self.assertEqual(rule['effect']['fs_write'], 'allow')
        self.assertTrue(rule['match']['session_tool_reuse'])

    def test_admit_nested_model_runahead_strictly_depth_one_candidate(self):
        auth = ap.BranchView._from_raw({'branch_id': 'authority', 'is_candidate': False, 'assumption_depth': 0})
        cow_d1 = ap.BranchView._from_raw({'branch_id': 'cand-1', 'is_candidate': True, 'assumption_depth': 1})
        nested_d2 = ap.BranchView._from_raw({'branch_id': 'cand-2', 'is_candidate': True, 'assumption_depth': 2})
        self.assertFalse(self.mod.admit_nested_model_runahead(auth))
        self.assertTrue(self.mod.admit_nested_model_runahead(cow_d1))
        self.assertFalse(self.mod.admit_nested_model_runahead(nested_d2))

    def test_static_post_edit_test_fires_inside_cow_candidate(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / 'pkg').mkdir()
            (root / 'pkg' / 'math_ops.py').write_text('def add(a, b): return a + b\n')
            (root / 'pkg' / 'test_math_ops.py').write_text('def test_add(): assert True\n')
            history = (
                ap.ToolRecord._from_raw({
                    'action_id': 'edit-1',
                    'kind': 'tool_execution',
                    'tool_name': 'edit',
                    'arguments': {'path': 'pkg/math_ops.py', 'oldText': 'a + b', 'newText': 'a + b'},
                    'exit_code': 0,
                    'output_text': 'ok',
                }),
            )
            action_writes = ap.ActionWrites._from_raw({
                'truncated': False,
                'mounts': {'workspace': {'paths': ['pkg/math_ops.py'], 'publish': True}},
                'by_action': [{'action_id': 'edit-1', 'mounts': {'workspace': {'paths': ['pkg/math_ops.py'], 'publish': True}}}],
            })
            runtime = ap.RuntimeView._from_raw({'capabilities': {'effect_protection': {'fs_cow': True}}})
            nested_cfg = {'max_live_candidates': 6, 'static_post_edit_only': True}
            pred = self.runahead.runahead_predict_model_action(
                history, action_writes, runtime, (), ap.PolicyState({}), nested_cfg, workspace=tmp,
            )
            self.assertIsInstance(pred, ap.WithState)
            proposals = pred.result.proposals
            # Static post-edit only: emits zero-LLM-cost post_edit_test and NO LLM model_action_draft.
            self.assertEqual(len(proposals), 1)
            self.assertEqual(proposals[0].provenance.label, self.runahead.POST_EDIT_TEST)
            self.assertEqual(proposals[0].provenance.extra, {'rank': 1})
            self.assertIn('pkg/test_math_ops.py', proposals[0].payload['tool_calls'][0]['arguments']['command'])

            # Non-edit read turn in depth-1 candidate MUST Abstain (zero wasted LLM drafts).
            read_history = (
                ap.ToolRecord._from_raw({
                    'action_id': 'read-1',
                    'kind': 'tool_execution',
                    'tool_name': 'read',
                    'arguments': {'path': 'pkg/math_ops.py'},
                    'exit_code': 0,
                    'output_text': 'def add(a, b): return a + b',
                }),
            )
            no_writes = ap.ActionWrites._from_raw({'truncated': False, 'mounts': {}, 'by_action': []})
            abstain = self.runahead.runahead_predict_model_action(
                read_history, no_writes, runtime, (), ap.PolicyState({}), nested_cfg, workspace=tmp,
            )
            self.assertIsInstance(abstain, ap.Abstain)
            self.assertEqual(abstain.reason, 'no_post_edit_test')

            # Outer TomasuLLM (static_post_edit_only omitted) still emits both post_edit_test and LLM draft.
            outer_pred = self.runahead.runahead_predict_model_action(
                history, action_writes, runtime, (), ap.PolicyState({}), {'max_live_candidates': 6}, workspace=tmp,
            )
            self.assertIsInstance(outer_pred, ap.WithState)
            self.assertEqual(len(outer_pred.result.proposals), 2)
            self.assertEqual(outer_pred.result.proposals[1].provenance.label, self.runahead.MODEL_ACTION_DRAFT)

    def test_nested_model_runahead_is_preemptable_tier_below_specagent_cow(self):
        cow_branch = ap.CandidateSummary._from_raw({
            'branch_id': 'cand-cow',
            'assumption_depth': 1,
            'speculation_kind': 'model_inference',
            'proposal_provenance': {'source': 'draft_model', 'label': 'specagent_cow'},
        })
        post_edit_branch = ap.CandidateSummary._from_raw({
            'branch_id': 'cand-post-edit',
            'assumption_depth': 2,
            'speculation_kind': 'model_inference',
            'proposal_provenance': {'source': 'static_repo_profile', 'label': 'post_edit_test', 'extra': {'rank': 1}},
        })
        draft_branch = ap.CandidateSummary._from_raw({
            'branch_id': 'cand-model-draft',
            'assumption_depth': 2,
            'speculation_kind': 'model_inference',
            'proposal_provenance': {'source': 'draft_model', 'label': 'model_action_draft', 'extra': {'rank': 2}},
        })
        self.assertEqual(self.mod._branch_priority(cow_branch, None)[0], 3)
        self.assertLess(self.mod._branch_priority(post_edit_branch, None)[0], 3)
        self.assertLess(self.mod._branch_priority(draft_branch, None)[0], 3)
        # Rank-2 LLM draft preempts before Rank-1 zero-cost static post_edit_test.
        self.assertLess(
            self.mod._branch_priority(draft_branch, None),
            self.mod._branch_priority(post_edit_branch, None),
        )

        # Under slot saturation + waiting specagent_cow, rebalance preempts nested model_runahead, never specagent_cow.
        active = [cow_branch, post_edit_branch, draft_branch]
        scheduling = ap.SchedulingView._from_raw({
            'active_candidate_count': 3,
            'pending_chance_count': 1,
            'active_branches': [],
            'authority_active_tools': [],
        })
        actions = self.mod.rebalance_composed(
            active, [], scheduling, ap.PolicyState({self.mod.PENDING_CRITICAL_KEY: True}), {'max_active_candidates': 3},
        )
        self.assertEqual(len(actions), 1)
        self.assertEqual(actions[0].branch_id, 'cand-model-draft')
        self.assertEqual(actions[0].action, ap.RebalanceOp.PREEMPT)

        # select_composed prioritizes specagent_cow over nested tomasullm_model_runahead and does not mark nested as critical.
        chances = [
            ap.PendingChance._from_raw({
                'chance_id': 'ch-nested',
                'rule_name': 'tomasullm_model_runahead',
                'action_kind': 'model_inference',
                'assumption_depth': 1,
            }),
            ap.PendingChance._from_raw({
                'chance_id': 'ch-cow',
                'rule_name': 'specagent_cow',
                'action_kind': 'model_inference',
                'assumption_depth': 0,
            }),
        ]
        sched_sel = ap.SchedulingView._from_raw({'active_candidate_count': 5, 'authority_recent_actions': []})
        sel = self.mod.select_composed(
            chances, sched_sel, ap.PolicyState({}), {'max_active_candidates': 6, 'max_select_batch': 4},
        )
        selected = sel.result if isinstance(sel, ap.WithState) else sel
        self.assertEqual(selected, ['ch-cow'])
        # Since only ch-nested remains unselected, waiting_critical must stay False (no state flip to True).
        self.assertIsInstance(sel, list)

    def test_nested_model_runahead_observation_salvage_and_dispose(self):
        proposal = ap.ProposalView._from_raw({
            'rule_name': 'tomasullm_model_runahead',
            'provenance': {'source': 'static_repo_profile', 'label': 'post_edit_test', 'extra': {'rank': 1}},
        })
        candidate = ap.CandidateFacts._from_raw({
            'branch': {'branch_id': 'cand-d2', 'is_candidate': True, 'assumption_depth': 2},
            'tool_reuse_eligible': True,
        })
        authority = ap.CandidateFacts._from_raw({
            'branch': {'branch_id': 'cand-d1', 'is_candidate': True, 'assumption_depth': 1},
            'tool_calls': [{'id': 'c1-read', 'name': 'read', 'arguments': {'path': 'pkg/other.py'}}],
        })
        cand_res = (
            ap.ToolRecord._from_raw({
                'action_id': 'pred-test-0',
                'kind': 'tool_execution',
                'tool_name': 'bash',
                'arguments': {'command': 'python -m pytest -v -p no:cacheprovider pkg/test_math_ops.py'},
                'status': 'succeeded',
                'exit_code': 0,
                'output_text': '1 passed in 0.12s',
                'result': {'content': [{'type': 'text', 'text': '1 passed in 0.12s'}], 'is_error': False, 'exit_code': 0},
            }),
        )
        match = self.runahead.runahead_match(
            proposal, candidate, authority, None, cand_res,
            ap.ActionReads._from_raw({'truncated': False}),
            ap.ActionWrites._from_raw({'truncated': False, 'by_action': [{'action_id': 'pred-test-0'}]}),
            ap.ActionFreshness._from_raw({'available': True, 'statuses': {'pred-test-0': 'fresh'}}),
            ap.UnchangedOverlaps._from_raw({'files': [], 'dirs': []}),
            ap.AuthoritySuffix._from_raw({'truncated': False}),
            (), (), {}, '/workspace',
        )
        self.assertTrue(match.details.get('observation_salvage'))
        self.assertEqual(len(match.salvageable_results), 1)
        self.assertEqual(match.salvageable_results[0].files, ())
        disp_cand = ap.DisposeCandidate._from_raw({
            'branch_id': 'cand-d2',
            'rule_name': 'tomasullm_model_runahead',
            'is_finished': True,
            'candidate': {'tool_reuse_eligible': True},
            'match': {
                'verdict': 'incompatible',
                'details': match.details,
                'salvageable_results': [{'id': 'pred-test-0', 'notification': match.salvageable_results[0].notification, 'files': []}],
            },
            'action_writer_conflicts': {},
        })
        local = self.runahead.runahead_dispose([disp_cand], parent_branch_id='cand-d1', workspace='/workspace')
        local_disp = local.result if isinstance(local, ap.WithState) else local
        self.assertIsInstance(local_disp.by_branch['cand-d2'], ap.Salvage)
        self.assertEqual(len(local_disp.by_branch['cand-d2'].results), 1)


class TestAScoutSubstrateUpgrades(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.spec_actions = _decisions('spec_actions')
        directory = POLICIES / 'spec_actions'
        spec = importlib.util.spec_from_file_location('spec_actions_ascout_tests', directory / 'ascout.py')
        cls.ascout = importlib.util.module_from_spec(spec)
        with patch.object(sys, 'path', [str(directory), *sys.path]):
            spec.loader.exec_module(cls.ascout)
        assets = str(POLICIES)
        if assets not in sys.path:
            sys.path.insert(0, assets)
        cls.composed = _decisions('composed_ascout')
        cls.tomasu = importlib.import_module('tomasullm.runahead')
        cls.specagent = importlib.import_module('specagent.cow')

    def test_spec_actions_context_and_admission_grid(self):
        source = (POLICIES / 'spec_actions' / 'decisions.py').read_text()
        self.assertIn('[:800]', source)
        self.assertIn('[:3000]', source)
        op = ap.AdmitOp._from_raw({'kind': 'model_inference', 'action_id': 'a'})
        branch = ap.BranchView._from_raw({'assumption_depth': 0, 'is_candidate': False})
        content = ap.InFlightContent._from_raw({'thinking': 'x'})
        inf = ap.InFlightInference._from_raw({'action_id': 'a', 'approx_tokens': 2})
        result = self.ascout.ascout_admit(op, branch, {'depth': 1, 'actor_ms': 3000, 'speculator_ms': 1000, 'in_flight_grid': [1, 2]}, inf, content, {'spec_actions_grid': {'a': 1}})
        self.assertFalse(result)

    def test_spec_actions_yaml_admits_and_extracts_mutating_eec_call(self):
        rule = yaml.safe_load((POLICIES / 'spec_actions' / 'ascout.yaml').read_text())['rules'][0]
        config = rule['admit']['policy_config']
        self.assertGreater(config['speculator_ms'], 0)
        op = ap.AdmitOp._from_raw({'kind': 'model_inference', 'action_id': 'a'})
        branch = ap.BranchView._from_raw({'assumption_depth': 0})
        stream = ap.InFlightContent._from_raw({'thinking': 'Cancel reservation RES007.'})
        inference = ap.InFlightInference._from_raw({'action_id': 'a', 'approx_tokens': 100})
        state = {'delivered_results': []}
        admission = self.ascout.ascout_admit(op, branch, config, inference, stream, state)
        self.assertEqual(admission.result, ap.Admit.admit_and_recheck(300))
        self.assertEqual(admission.patch, {'spec_actions_grid': {'a': 0}})
        chance = ap.ChanceInfo._from_raw({'action_kind': 'model_inference', 'operation_id': 'a'})
        task = ap.UserTask._from_raw({})
        cap = Mock()
        cap.model_complete.return_value = {'text': '```json\n{"tool":"cancel_reservation","args":{"reservation_id":"RES007"},"confidence":0.85}\n```'}
        cfg = rule['predict']['policy_config']

        def predict(patch):
            return self.ascout.ascout_predict(chance, branch, (), task, cap, cfg, stream, policy_state=patch)

        result = predict(state)
        request = cap.model_complete.call_args.args[0]
        self.assertIn('Allowed tools', request['prompt'])
        self.assertIn('cancel_reservation', request['prompt'])
        self.assertIn('RES007', request['prompt'])
        self.assertEqual((request['thinking'], request['max_tokens']), ('low', 2048))
        self.assertEqual(set(result.patch), {'spec_actions_seen'})
        self.assertTrue(result.result.proposals[0].provenance.extra['eec_eligible'])
        self.assertEqual(predict(result.patch).reason, 'stream_duplicate')
        self._assert_stream_diagnostics(cap, predict, state, 'cancel_reservation')

    def test_tomasullm_stream_diagnostics_and_delta(self):
        runtime = ap.RuntimeView._from_raw({'capabilities': {'effect_protection': {'fs_cow': True}}})
        writes = ap.ActionWrites._from_raw({})
        stream = ap.InFlightContent._from_raw({'thinking': 'Read pkg/mod.py'})
        inference = ap.InFlightInference._from_raw({'action_id': 'a', 'approx_tokens': 150})
        state = {'delivered_results': []}
        cap = Mock()
        cap.model_complete.return_value = {'text': '{"tool":"read","args":{"path":"pkg/mod.py"},"confidence":0.85}'}

        def predict(patch):
            return self.tomasu.runahead_predict_model_action(
                (), writes, runtime, (), patch, {'max_live_candidates': 6},
                capabilities=cap, in_flight_content=stream, in_flight_inference=inference,
            )

        result = predict(state)
        request = cap.model_complete.call_args.args[0]
        self.assertIn('pytest tests/test_mod.py -k foo', request['prompt'])
        self.assertEqual((request['thinking'], request['max_tokens']), ('low', 2048))
        self.assertEqual(set(result.patch), {'tomasullm_stream_seen'})
        self.assertEqual(predict(result.patch).reason, 'stream_duplicate')
        self._assert_stream_diagnostics(cap, predict, state, 'read', {'path': 'pkg/mod.py'})

    def _assert_stream_diagnostics(self, cap, predict, state, eligible_tool, args=None):
        for text, reason in (
            ('', 'stream_empty_text'), ('[{', 'stream_parse_error'), ('[]', 'stream_empty_array'),
            ('{"name":"unsupported","arguments":{},"p":0.9}', 'stream_ineligible_tool'),
            (json.dumps({'name': eligible_tool, 'arguments': args or {}, 'p': 0.1}), 'stream_low_confidence'),
        ):
            with self.subTest(reason=reason):
                cap.model_complete.return_value = {'text': text}
                self.assertEqual(predict(state).reason, reason)
        cap.model_complete.side_effect = RuntimeError('mock failure')
        self.assertEqual(predict(state).reason, 'stream_call_error')

    def test_composed_signature_and_takeover(self):
        import inspect
        names = tuple(inspect.signature(self.composed.predict_composed_model_runahead).parameters)
        self.assertIn('branch', names)
        self.assertIn('in_flight_content', names)
        self.assertNotIn('args', names)
        self.assertNotIn('kwargs', names)
        op = ap.AdmitOp._from_raw({'kind': 'model_inference', 'action_id': 'a'})
        branch = ap.BranchView._from_raw({'is_candidate': False, 'assumption_depth': 0})
        self.assertIsNotNone(self.composed.admit_specagent_composed(op, branch))
        inf = ap.InFlightInference._from_raw({'action_id': 'a', 'approx_tokens': 1})
        self.assertFalse(self.composed.admit_specagent_composed(op, branch, inf))

    def test_tomasullm_t0_and_promote_parity(self):
        op = ap.AdmitOp._from_raw({'kind': 'model_inference', 'action_id': 'a'})
        branch = ap.BranchView._from_raw({'is_candidate': False, 'assumption_depth': 0})
        self.assertIsInstance(self.tomasu.runahead_admit_model_draft(op, branch, policy_config={'recheck_ms': 400}), ap.WithState)
        self.assertNotIn('ap.Promote()', (POLICIES / 'tomasullm' / 'runahead.py').read_text())

    def test_specagent_salvage_exposes_action_reads(self):
        import inspect
        self.assertIn('action_reads', inspect.signature(self.specagent._salvageable_readonly_prefix).parameters)


def test_cow_verified_prefix_salvages_latest_files_and_preserves_disposal_files():
    cow = importlib.import_module('specagent.cow')
    capabilities = Mock()
    capabilities.model_complete.return_value = {
        'text': json.dumps({'accepted_steps': 3, 'reason': 'step 4 rejected', 'replacement_action': None}),
    }
    def tool(aid, name, args):
        return ap.ToolRecord._from_raw({'action_id': aid, 'kind': 'tool_execution', 'tool_name': name,
                                        'status': 'succeeded', 'arguments': args})
    results = [tool('e1', 'edit', {'path': 'src/core.py'}),
               tool('t1', 'bash', {'command': 'pytest -q'}),
               tool('r1', 'read', {'path': 'src/core.py'}),
               tool('e2', 'edit', {'path': 'other.py'})]
    writes = ap.ActionWrites._from_raw({
        'mounts': {'/workspace': {'paths': ['/workspace/src/core.py', '/workspace/other.py'], 'publish': True}},
        'by_action': [
            {'action_id': 'e1', 'mounts': {'/workspace': {'paths': ['/workspace/src/core.py'], 'publish': True}}},
            {'action_id': 'e2', 'mounts': {'/workspace': {'paths': ['/workspace/other.py'], 'publish': True}}},
        ],
    })
    verdict = cow.specagent_match(ap.CandidateFacts._from_raw({}), results, writes, ap.ActionFreshness(False, {}), ap.ActionReads._from_raw({}),
                        {'max_steps': 8}, capabilities, workspace='/workspace')
    assert verdict.details['salvaged_files'] == ['/workspace/src/core.py']
    assert [(r.id, r.files) for r in verdict.salvageable_results] == [
        ('e1', ('/workspace/src/core.py',)), ('t1', ()), ('r1', ()),
    ]
    cand = ap.DisposeCandidate._from_raw({'branch_id': 'draft', 'match': verdict.to_dict(), 'candidate_results': results})
    disposed = cow.specagent_dispose([cand]).to_dict()['draft']
    assert disposed['results'][0]['files'] == ['/workspace/src/core.py']


def test_cow_verified_prefix_rejects_suffix_overlap_atomically():
    cow = importlib.import_module('specagent.cow')
    cap = Mock()
    cap.model_complete.return_value = {'text': '{"accepted_steps": 2, "reason": "bad", "replacement_action": null}'}
    def rec(aid):
        return ap.ToolRecord._from_raw({'action_id': aid, 'kind': 'tool_execution', 'tool_name': 'edit', 'status': 'succeeded', 'arguments': {}})
    results = [rec('a'), rec('b'), rec('c')]
    writes = ap.ActionWrites._from_raw({'by_action': [
        {'action_id': 'a', 'mounts': {'/workspace': {'paths': ['/workspace/a.py'], 'publish': True}}},
        {'action_id': 'b', 'mounts': {'/workspace': {'paths': ['/workspace/b.py'], 'publish': True}}},
        {'action_id': 'c', 'mounts': {'/workspace': {'paths': ['/workspace/b.py'], 'publish': True}}},
    ]})
    verdict = cow.specagent_match(ap.CandidateFacts._from_raw({}), results, writes, ap.ActionFreshness(False, {}), ap.ActionReads._from_raw({}), {}, cap, workspace='/workspace')
    assert verdict.details['salvaged_files'] == []


class TestVerifiedPrefixCowSalvage(unittest.TestCase):
    def test_files_and_disposal_preserved(self):
        test_cow_verified_prefix_salvages_latest_files_and_preserves_disposal_files()

    def test_suffix_overlap_is_atomic(self):
        test_cow_verified_prefix_rejects_suffix_overlap_atomically()

