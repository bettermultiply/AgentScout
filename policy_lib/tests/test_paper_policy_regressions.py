import importlib.util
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

