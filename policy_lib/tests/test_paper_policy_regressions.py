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
        rules = {rule['name']: rule for rule in self.cfg['rules']}
        self.assertEqual(rules['tool_runahead']['effect']['fs_write'], 'allow')
        self.assertEqual(rules['model_action_draft']['effect']['fs_write'], 'allow')

        for tool, arguments in (
            ('bash', {'command': 'pytest tests/test_core.py'}),
            ('bash', {'command': 'bin/test sympy/core/tests/test_basic.py'}),
            ('read', {'path': 'src/app.py'}),
            ('read', {'path': '/workspace/src/app.py'}),
            ('edit', {'path': 'src/app.py', 'oldText': 'a', 'newText': 'b'}),
            ('write', {'path': 'src/new.py', 'content': 'x = 1\n'}),
        ):
            eff = self.mod.effect_runahead(
                ap.EffectAction(kind='tool_execution', tool=tool, arguments=arguments),
                workspace='/workspace',
            )
            self.assertEqual(eff.mode, ap.EffectMode.ALLOW, (tool, arguments, eff))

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
            ('edit', {'path': '../escape.py', 'oldText': 'a', 'newText': 'b'}),
            ('read', {'path': '/etc/passwd'}),
        ):
            eff = self.mod.effect_runahead(
                ap.EffectAction(kind='tool_execution', tool=tool, arguments=arguments),
                workspace='/workspace',
            )
            self.assertEqual(eff.mode, ap.EffectMode.DENY, (tool, arguments, eff))

    def test_tool_runahead_high_latency_admission_and_no_promote_v_reuse_settlement(self):
        cfg = self.cfg['rules'][0]['admit']['policy_config']
        depth0 = ap.BranchView._from_raw({'branch_id': 'authority', 'is_candidate': False, 'assumption_depth': 0})

        # High-latency tools (weight >= 30) are admitted; fast shell/read tools are rejected.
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
        self.assertFalse(self.mod.admit_tool_runahead(ap.AdmitOp('read', 'read', {'path': 'src/a.py'}), depth0, cfg))

        # Boundary 1 (slow tool finished; authority has not decoded next model turn yet):
        # never Promote; park once via Yield when pass/fail polarity matches, Discard on polarity divergence.
        proposal = ap.ProposalView._from_raw({
            'id': 'p1',
            'payload': {'isError': False, 'content': [{'type': 'text', 'text': '5 passed in 0.4s'}]},
            'provenance': {'source': 'draft_model', 'label': self.mod.TOOL_RUNAHEAD},
        })
        cand_b1 = ap.CandidateFacts._from_raw({
            'speculation_kind': 'tool_execution',
            'full_acceptance_eligible': True,
            'tool_reuse_eligible': False,
            'yielded': False,
        })
        authority_b1 = ap.CandidateFacts._from_raw({})
        pre_tool = ap.ToolRecord._from_raw({
            'action_id': 'a1', 'kind': 'tool_execution', 'tool_name': 'read', 'status': 'succeeded',
            'arguments': {'path': 'src/a.py'},
            'result': {'is_error': False, 'content': [{'type': 'text', 'text': 'x = 1'}]},
        })
        fresh = ap.ActionFreshness(True, {'a1': 'fresh'})
        reads = ap.ActionReads._from_raw({})
        writes = ap.ActionWrites._from_raw({})
        suffix = ap.AuthoritySuffix._from_raw({})

        same_polarity = {'is_error': False, 'content': [{'type': 'text', 'text': '7 passed in 1.6s\n'}]}
        matched_b1 = self.mod.match_runahead(
            proposal, cand_b1, authority_b1, same_polarity, [pre_tool], reads, writes, fresh, suffix, '/workspace',
        )
        self.assertEqual(matched_b1.verdict, ap.MatchVerdict.INCOMPATIBLE)
        self.assertTrue((matched_b1.details or {}).get('park_for_next_turn'))
        disp_b1 = self.mod.dispose_runahead([ap.DisposeCandidate._from_raw({
            'branch_id': 'b1', 'chance_id': 'c1', 'is_finished': True, 'yielded': False,
            'match': matched_b1.to_dict(), 'candidate': {'full_acceptance_eligible': True},
            'candidate_results': [pre_tool],
        })])
        self.assertEqual(disp_b1.to_dict(), {'b1': {'intent': 'Yield'}})

        # Diverged polarity or tainted candidate tool must early-squash via Discard.
        for outcome, freshness in (
            ({'is_error': True, 'content': [{'type': 'text', 'text': '1 failed'}]}, fresh),
            (same_polarity, ap.ActionFreshness(True, {'a1': 'tainted'})),
        ):
            bad_b1 = self.mod.match_runahead(
                proposal, cand_b1, authority_b1, outcome, [pre_tool], reads, writes, freshness, suffix, '/workspace',
            )
            self.assertFalse((bad_b1.details or {}).get('park_for_next_turn'))
            disp_bad = self.mod.dispose_runahead([ap.DisposeCandidate._from_raw({
                'branch_id': 'b1', 'chance_id': 'c1', 'is_finished': True, 'yielded': False,
                'match': bad_b1.to_dict(), 'candidate': {'full_acceptance_eligible': True},
                'candidate_results': [pre_tool],
            })])
            self.assertEqual(disp_bad.to_dict(), {'b1': {'intent': 'Discard'}})

        # Boundary 2 (authority decoded next model turn): exact V_reuse -> Salvage, mismatch -> Discard (never re-Yield).
        cand_b2 = ap.CandidateFacts._from_raw({
            'speculation_kind': 'tool_execution',
            'full_acceptance_eligible': True,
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
            'match': hit_b2.to_dict(), 'candidate': {'tool_reuse_eligible': True},
            'candidate_results': [pre_tool],
        })])
        self.assertEqual(disp_hit.to_dict()['b1']['intent'], 'Salvage')

        auth_miss = ap.CandidateFacts._from_raw({
            'tool_calls': [{'id': 't_other', 'name': 'read', 'arguments': {'path': 'src/other.py'}}],
        })
        miss_b2 = self.mod.match_runahead(
            proposal, cand_b2, auth_miss, None, [pre_tool], reads, writes, fresh, suffix, '/workspace',
        )
        self.assertEqual(miss_b2.reusable_tools, ())
        disp_miss = self.mod.dispose_runahead([ap.DisposeCandidate._from_raw({
            'branch_id': 'b1', 'chance_id': 'c1', 'is_finished': True, 'yielded': True,
            'match': miss_b2.to_dict(), 'candidate': {'tool_reuse_eligible': True},
            'candidate_results': [pre_tool],
        })])
        self.assertEqual(disp_miss.to_dict(), {'b1': {'intent': 'Discard'}})

    def test_model_action_draft_exact_reuse_cd_norm_wait_and_strict_discard(self):
        self.assertTrue(self.cfg['rules'][1]['predict']['defaults'].get('candidate_guidance'))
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

        # 1b. Exact-matched COW edit transfers workspace write delta alongside ToolReuse.
        edit_args = {'path': 'src/app.py', 'oldText': 'old', 'newText': 'new'}
        edit_rec = ap.ToolRecord._from_raw({
            'action_id': 's_edit', 'kind': 'tool_execution', 'tool_name': 'edit', 'status': 'succeeded',
            'arguments': edit_args,
            'result': {'is_error': False, 'content': [{'type': 'text', 'text': 'Successfully replaced text'}]},
        })
        edit_writes = ap.ActionWrites._from_raw({
            'mounts': {'/workspace': {'paths': ['/workspace/src/app.py'], 'publish': True}},
            'by_action': [{'action_id': 's_edit', 'mounts': {'/workspace': {'paths': ['/workspace/src/app.py']}}}],
        })
        edit_auth = ap.CandidateFacts._from_raw({
            'tool_calls': [{'id': 't_edit', 'name': 'edit', 'arguments': edit_args}],
        })
        edit_match = self.mod.match_runahead(
            proposal, candidate, edit_auth, None, [edit_rec], reads, edit_writes,
            ap.ActionFreshness(True, {'s_edit': 'fresh'}), suffix, '/workspace',
        )
        self.assertEqual(list(edit_match.reusable_tools), [ap.ToolReuse((ap.ToolReuseSource('s_edit'),), 't_edit')])
        self.assertEqual(len(edit_match.salvageable_results), 1)
        self.assertEqual(edit_match.salvageable_results[0].files, ('/workspace/src/app.py',))
        edit_disp = self.mod.dispose_runahead([ap.DisposeCandidate._from_raw({
            'branch_id': 'b_edit', 'chance_id': 'c_edit', 'is_finished': True, 'yielded': False,
            'match': edit_match.to_dict(), 'candidate': {'tool_reuse_eligible': True},
            'candidate_results': [edit_rec],
        })])
        self.assertEqual(edit_disp.to_dict()['b_edit']['intent'], 'Salvage')
        self.assertEqual(edit_disp.to_dict()['b_edit']['results'][0]['files'], ['/workspace/src/app.py'])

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

