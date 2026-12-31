"""Regression and safety tests for AScout's 3 upgraded policies:
  - assets/policy/specagent_ascout  (SpecAgent+AScout)
  - assets/policy/tomasullm_ascout  (TomasuLLM+AScout)
  - assets/policy/composed_ascout   ((TomasuLLM + SpecAgent)+AScout)
"""
from __future__ import annotations

import importlib.util
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

import yaml

import ascout_policy as ap


POLICIES = Path(__file__).resolve().parents[2] / 'assets' / 'policy'


def _load_module(policy: str, filename: str = 'decisions.py'):
    directory = POLICIES / policy
    mod_name = f'_test_{policy}_{filename[:-3]}'
    spec = importlib.util.spec_from_file_location(mod_name, directory / filename)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    with patch.object(sys, 'path', [str(directory), *sys.path]):
        spec.loader.exec_module(module)
    return module


def _load_yaml(policy: str) -> dict:
    return yaml.safe_load((POLICIES / policy / 'policy.yaml').read_text(encoding='utf-8'))


def _tool_record(
    action_id: str,
    tool_name: str,
    arguments: dict,
    *,
    output_text: str = 'ok',
    status: str = 'succeeded',
    exit_code: int | None = None,
    is_error: bool = False,
    result: dict | None = None,
    source_truncated: bool = False,
    evidence: dict | None = None,
    action_reads: dict | None = None,
) -> ap.ToolRecord:
    raw = {
        'action_id': action_id,
        'kind': 'tool_execution',
        'tool_name': tool_name,
        'status': status,
        'is_error': is_error,
        'output_text': output_text,
        'arguments': arguments,
        'result': result if result is not None else {'content': output_text, 'exit_code': exit_code, 'is_error': is_error},
        'source_truncated': source_truncated,
    }
    if exit_code is not None:
        raw['exit_code'] = exit_code
    if evidence is not None:
        raw['evidence'] = evidence
    if action_reads is not None:
        raw['action_reads'] = action_reads
    return ap.ToolRecord._from_raw(raw)


def _freshness(
    statuses: dict[str, str],
    *,
    available: bool = True,
    waw_conflicts: list[str] | None = None,
) -> ap.ActionFreshness:
    return ap.ActionFreshness._from_raw({
        'available': available,
        'statuses': statuses,
        'waw_conflicts': waw_conflicts or [],
    })


def _writes(
    by_action: list[dict] | None = None,
    *,
    published: list[str] | None = None,
    unpublished: list[str] | None = None,
    truncated: bool = False,
) -> ap.ActionWrites:
    mounts = {}
    if published is not None:
        mounts['workspace'] = {'paths': published, 'publish': True}
    if unpublished is not None:
        mounts['tmp'] = {'paths': unpublished, 'publish': False}
    return ap.ActionWrites._from_raw({
        'mounts': mounts,
        'by_action': by_action or [],
        'truncated': truncated,
    })


def _extract_prompt_payload(prompt: str) -> dict:
    return json.loads(prompt.rsplit('\n\n', 1)[1])


class SpecAgentAscoutTests(unittest.TestCase):
    def setUp(self) -> None:
        self.mod = _load_module('specagent_ascout')

    def test_yaml_and_cow_effect_barrier_bypass(self) -> None:
        cfg = _load_yaml('specagent_ascout')
        self.assertEqual(cfg['rules'][0]['launch'], 'lazy')
        self.assertEqual(cfg['rules'][0]['extent']['max_steps'], 8)
        self.assertEqual(cfg['rules'][0]['effect']['fs_write'], 'allow')
        self.assertEqual(cfg['rules'][0]['match']['policy_config']['verifier_model'], 'zai-coding-cn/glm-5.4')
        self.assertEqual(cfg['rules'][0]['predict']['draft']['model'], 'deepseek/deepseek-flash')

        ws = '/work/repo'
        for tool, args in [
            ('read', {'path': 'src/a.py'}),
            ('grep', {'pattern': 'foo', 'path': 'src'}),
            ('edit', {'path': 'src/a.py', 'edits': [{'oldText': 'a', 'newText': 'b'}]}),
            ('write', {'path': 'src/new.py', 'content': 'x = 1\n'}),
            ('bash', {'command': 'pytest -q tests/test_a.py 2>/dev/null'}),
            ('bash', {'command': 'git -C . diff && python3 -c "print(123)"'}),
            ('bash', {'command': "sed -i 's/a/b/' src/a.py"}),
        ]:
            res = self.mod.effect(ap.EffectAction('tool_execution', tool, args), ws)
            self.assertIs(res.mode, ap.EffectMode.ALLOW, (tool, args, res))

        self.assertIs(self.mod.effect(ap.EffectAction('tool_execution', 'edit', {'path': '../etc/passwd'}), ws).mode, ap.EffectMode.DENY)
        self.assertIs(self.mod.effect(ap.EffectAction('tool_execution', 'bash', {'command': 'cd /etc && cat hosts'}), ws).mode, ap.EffectMode.DENY)
        self.assertIs(self.mod.effect(ap.EffectAction('tool_execution', 'bash', {'command': 'curl https://example.com'}), ws).mode, ap.EffectMode.BLOCK)
        self.assertIs(self.mod.effect(ap.EffectAction('tool_execution', 'bash', {'command': 'git push origin main'}), ws).mode, ap.EffectMode.BLOCK)
        self.assertIs(self.mod.effect(ap.EffectAction('tool_execution', 'bash', {'command': 'systemctl restart nginx'}), ws).mode, ap.EffectMode.BLOCK)
        self.assertIs(self.mod.effect(ap.EffectAction('tool_execution', 'bash', {'command': 'pytest'}, domain='net_access'), ws).mode, ap.EffectMode.BLOCK)

    def test_ebpf_action_writes_readonly_commit_vs_strong_review(self) -> None:
        capabilities = Mock()
        eight_steps = [_tool_record(f'a{i}', 'bash', {'command': f'git -C . show HEAD~{i}'}) for i in range(8)]
        cand = ap.CandidateFacts._from_raw({'branch': {'status': 'blocked', 'blocked_reason': 'extent_reached'}})
        fresh = _freshness({f'a{i}': 'fresh' for i in range(8)})

        # 8 steps, 0 eBPF published writes, not truncated -> kernel-verified readonly_commit with 0 Strong calls!
        verdict = self.mod.match(cand, eight_steps, _writes(), fresh, {'max_steps': 8}, capabilities, workspace='/work')
        self.assertIs(verdict.verdict, ap.MatchVerdict.COMPATIBLE)
        self.assertTrue(verdict.details['readonly_commit'])
        capabilities.model_complete.assert_not_called()

        dc = ap.DisposeCandidate._from_raw({
            'branch_id': 'b1',
            'match': verdict.to_dict(),
            'candidate': {'full_acceptance_eligible': True},
            'candidate_results': eight_steps,
        })
        self.assertEqual(self.mod.dispose([dc]).to_dict(), {'b1': {'intent': 'Promote'}})

        # Published eBPF write forces Strong review with modified_files + adaptive commit max_tokens=4096 (thinking='low').
        capabilities.model_complete.return_value = {
            'text': '{"reason": null, "accepted_steps": 8, "replacement_action": null}',
        }
        writes_with_edit = _writes(
            by_action=[{'action_id': 'a3', 'mounts': {'workspace': {'paths': ['src/mod.py'], 'publish': True}}}],
            published=['src/mod.py'],
        )
        verdict_edit = self.mod.match(cand, eight_steps, writes_with_edit, fresh, {'max_steps': 8}, capabilities, workspace='/work')
        self.assertIs(verdict_edit.verdict, ap.MatchVerdict.COMPATIBLE)
        self.assertTrue(verdict_edit.details['strong_review'])
        self.assertEqual(verdict_edit.details['modified_files'], ['src/mod.py'])
        req = capabilities.model_complete.call_args.args[0]
        self.assertEqual(req['thinking'], 'low')
        self.assertEqual(req['max_tokens'], 4096)
        payload = _extract_prompt_payload(req['prompt'])
        self.assertEqual(payload['modified_files'], ['src/mod.py'])
        self.assertEqual(payload['proposed_trajectory'][3]['modified_files'], ['src/mod.py'])

        # Truncated action_writes fails closed and calls Strong Verifier (non-edit chunk uses low / 2048).
        capabilities.reset_mock()
        capabilities.model_complete.return_value = {
            'text': '{"reason": "truncated writes", "accepted_steps": 0, "replacement_action": null}',
        }
        verdict_trunc = self.mod.match(cand, eight_steps, _writes(truncated=True), fresh, {'max_steps': 8}, capabilities, workspace='/work')
        self.assertIs(verdict_trunc.verdict, ap.MatchVerdict.INCOMPATIBLE)
        self.assertTrue(verdict_trunc.details['writes_truncated'])
        capabilities.model_complete.assert_called_once()
        trunc_req = capabilities.model_complete.call_args.args[0]
        self.assertEqual(trunc_req['thinking'], 'low')
        self.assertEqual(trunc_req['max_tokens'], 2048)

    def test_workspace_only_modified_files_filter_and_adaptive_thinking(self) -> None:
        ws = '/var/tmp/ascout-live/work/output/workspace'
        capabilities = Mock()
        eight_steps = [_tool_record(f'a{i}', 'bash', {'command': f'git show HEAD~{i}'}) for i in range(8)]
        cand = ap.CandidateFacts._from_raw({'branch': {'status': 'blocked', 'blocked_reason': 'extent_reached'}})
        fresh = _freshness({f'a{i}': 'fresh' for i in range(8)})

        # Non-workspace /tmp and ~/.astropy published writes are ignored -> readonly_commit succeeds with 0 Strong calls!
        non_ws_writes = _writes(
            by_action=[{
                'action_id': 'a1',
                'mounts': {'other': {'paths': [
                    '/tmp/pytest-of-nobody/pytest-0/foo',
                    '/var/tmp/ascout-live/work/output/tmp/pytest-of-nobody/pytest-0',
                    '/var/tmp/ascout-live/work/home/.astropy/config',
                    f'{ws}/.pytest_cache/v/cache/nodeids',
                ], 'publish': True}},
            }],
            published=[
                '/tmp/pytest-of-nobody/pytest-0/foo',
                '/var/tmp/ascout-live/work/output/tmp/pytest-of-nobody/pytest-0',
                '/var/tmp/ascout-live/work/home/.astropy/config',
                f'{ws}/.pytest_cache/v/cache/nodeids',
            ],
        )
        verdict = self.mod.match(cand, eight_steps, non_ws_writes, fresh, {'max_steps': 8}, capabilities, workspace=ws)
        self.assertIs(verdict.verdict, ap.MatchVerdict.COMPATIBLE)
        self.assertTrue(verdict.details['readonly_commit'])
        self.assertEqual(verdict.details['modified_files'], [])
        capabilities.model_complete.assert_not_called()

        # Non-edit mid-trajectory review (e.g. held external bash tool) -> thinking='low', max_tokens=2048.
        capabilities.model_complete.return_value = {
            'text': '{"reason": "block curl", "accepted_steps": 1, "replacement_action": null}',
        }
        held_cand = ap.CandidateFacts._from_raw({
            'blocked_action': {
                'action_id': 'curl-1', 'action_kind': 'tool_execution',
                'tool_name': 'bash', 'name': 'bash',
                'arguments': {'command': 'curl https://example.com'},
                'reason': 'effect_gate',
            },
        })
        self.mod.match(held_cand, eight_steps[:1], non_ws_writes, fresh, {'max_steps': 8}, capabilities, workspace=ws)
        mid_req = capabilities.model_complete.call_args.args[0]
        self.assertEqual(mid_req['thinking'], 'low')
        self.assertEqual(mid_req['max_tokens'], 2048)

        # Mid-trajectory edit chunk -> still fast thinking='low', max_tokens=4096.
        capabilities.reset_mock()
        capabilities.model_complete.return_value = {
            'text': '{"reason": null, "accepted_steps": 1, "replacement_action": null}',
        }
        edit_step = [_tool_record('e1', 'edit', {'path': 'src/a.py', 'edits': [{'oldText': 'a', 'newText': 'b'}]}, output_text='ok')]
        edit_writes = _writes(
            by_action=[{'action_id': 'e1', 'mounts': {'ws': {'paths': [f'{ws}/src/a.py'], 'publish': True}}}],
            published=[f'{ws}/src/a.py'],
        )
        self.mod.match(cand, edit_step, edit_writes, _freshness({'e1': 'fresh'}), {'max_steps': 8}, capabilities, workspace=ws)
        edit_req = capabilities.model_complete.call_args.args[0]
        self.assertEqual(edit_req['thinking'], 'low')
        self.assertEqual(edit_req['max_tokens'], 4096)
        self.assertNotIn('FINAL PRE-SUBMISSION AUDIT', edit_req['prompt'])

        # Held final answer review (even with 0 edits in current chunk — e.g. edit promoted earlier)
        # -> defaults to fast thinking='low', max_tokens=4096 with FINAL PRE-SUBMISSION AUDIT,
        # while explicit config override to thinking='high' / max_tokens=16384 still works cleanly.
        capabilities.reset_mock()
        capabilities.model_complete.return_value = {
            'text': '{"reason": null, "accepted_steps": 2, "replacement_action": null}',
        }
        final_results = [
            _tool_record('r1', 'read', {'path': 'src/a.py'}, output_text='ok'),
            ap.ToolRecord._from_raw({
                'action_id': 'm1', 'kind': 'model_inference', 'status': 'succeeded',
                'output_text': 'Done', 'result': {'content': 'Done', 'tool_calls': []},
            }),
        ]
        fin_cand = ap.CandidateFacts._from_raw({'branch': {'status': 'finished'}})
        cfg_yaml = _load_yaml('specagent_ascout')
        self.assertEqual(cfg_yaml['policy_model_grant']['timeout_ms'], 120000)
        mcfg = cfg_yaml['rules'][0]['match']['policy_config']
        self.assertEqual(mcfg['verifier_final_thinking'], 'low')
        self.assertEqual(mcfg['verifier_final_max_tokens'], 4096)
        self.mod.match(fin_cand, final_results, _writes(), _freshness({'r1': 'fresh'}), mcfg, capabilities, workspace=ws)
        fin_req = capabilities.model_complete.call_args.args[0]
        self.assertEqual(fin_req['thinking'], 'low')
        self.assertEqual(fin_req['max_tokens'], 4096)
        self.assertIn('FINAL PRE-SUBMISSION AUDIT', fin_req['prompt'])

        # Explicit override to high/16384 still works cleanly!
        capabilities.reset_mock()
        capabilities.model_complete.return_value = {
            'text': '{"reason": null, "accepted_steps": 2, "replacement_action": null}',
        }
        hi_cfg = {**mcfg, 'verifier_final_thinking': 'high', 'verifier_final_max_tokens': 16384}
        self.mod.match(fin_cand, final_results, _writes(), _freshness({'r1': 'fresh'}), hi_cfg, capabilities, workspace=ws)
        hi_req = capabilities.model_complete.call_args.args[0]
        self.assertEqual(hi_req['thinking'], 'high')
        self.assertEqual(hi_req['max_tokens'], 16384)
        self.assertIn('FINAL PRE-SUBMISSION AUDIT', hi_req['prompt'])

        # Mirror check on composed_ascout/specagent_cow.py & policy.yaml
        comp_yaml = _load_yaml('composed_ascout')
        self.assertEqual(comp_yaml['policy_model_grant']['timeout_ms'], 120000)
        comp_mcfg = comp_yaml['rules'][0]['match']['policy_config']
        self.assertEqual(comp_mcfg['verifier_final_thinking'], 'low')
        self.assertEqual(comp_mcfg['verifier_final_max_tokens'], 4096)
        comp_mod = _load_module('composed_ascout', 'specagent_cow.py')
        capabilities.reset_mock()
        capabilities.model_complete.return_value = {
            'text': '{"reason": null, "accepted_steps": 2, "replacement_action": null}',
        }
        comp_mod.specagent_match(fin_cand, final_results, _writes(), _freshness({'r1': 'fresh'}), comp_mcfg, capabilities, workspace=ws)
        comp_fin_req = capabilities.model_complete.call_args.args[0]
        self.assertEqual(comp_fin_req['thinking'], 'low')
        self.assertEqual(comp_fin_req['max_tokens'], 4096)
        self.assertIn('FINAL PRE-SUBMISSION AUDIT', comp_fin_req['prompt'])

    def test_nonbinary_salvage_keeps_pre_edit_reads_and_drops_bad_cow_edits(self) -> None:
        capabilities = Mock()
        replacement = {'tool': 'edit', 'arguments': {'path': 'src/a.py', 'edits': [{'oldText': 'x', 'newText': 'good'}]}}
        capabilities.model_complete.return_value = {
            'text': json.dumps({
                'reason': 'Step 3 edit broke edge case seen in pytest',
                'accepted_steps': 3,
                'replacement_action': replacement,
            }),
        }
        results = [
            _tool_record('r1', 'read', {'path': 'src/a.py'}, output_text='x = 1'),
            _tool_record('r2', 'grep', {'pattern': 'foo', 'path': 'src'}, output_text='src/a.py:1'),
            _tool_record('e1', 'edit', {'path': 'src/a.py', 'edits': [{'oldText': 'x', 'newText': 'bad'}]}, output_text='edited'),
            _tool_record('t1', 'bash', {'command': 'pytest -q tests/test_a.py'}, output_text='1 failed', exit_code=1, is_error=True),
        ]
        writes = _writes(
            by_action=[{'action_id': 'e1', 'mounts': {'workspace': {'paths': ['src/a.py'], 'publish': True}}}],
            published=['src/a.py'],
        )
        fresh = _freshness({'r1': 'fresh', 'r2': 'fresh', 'e1': 'fresh', 't1': 'fresh'})
        cand = ap.CandidateFacts._from_raw({'branch': {'status': 'finished'}, 'model_output_eligible': True})

        verdict = self.mod.match(cand, results, writes, fresh, {'max_steps': 8}, capabilities, workspace='/work')
        self.assertIs(verdict.verdict, ap.MatchVerdict.INCOMPATIBLE)
        self.assertEqual([(r.id, r.files) for r in verdict.salvageable_results], [('r1', ()), ('r2', ())])

        dc = ap.DisposeCandidate._from_raw({
            'branch_id': 'cow-draft',
            'match': verdict.to_dict(),
            'candidate': {'model_output_eligible': True},
            'candidate_results': results,
        })
        disposed = self.mod.dispose([dc]).to_dict()['cow-draft']
        self.assertEqual(disposed['intent'], 'Salvage')
        self.assertEqual([(r['id'], r['files']) for r in disposed['results']], [('r1', []), ('r2', [])])
        self.assertEqual(disposed['model_output'], {
            'kind': 'tool_calls',
            'tool_calls': [{'name': 'edit', 'arguments': {'path': 'src/a.py', 'edits': [{'oldText': 'x', 'newText': 'good'}]}}],
        })

    def test_held_final_answer_and_on_task_end_telemetry(self) -> None:
        capabilities = Mock()
        capabilities.model_complete.return_value = {
            'text': '{"reason": "tests not run", "accepted_steps": 1, "replacement_action": null}',
        }
        results = [
            _tool_record('r1', 'read', {'path': 'src/a.py'}, output_text='bug'),
            ap.ToolRecord._from_raw({
                'action_id': 'm1', 'kind': 'model_inference', 'status': 'succeeded',
                'output_text': 'Done!', 'result': {'content': 'Done!', 'tool_calls': []},
            }),
        ]
        cand = ap.CandidateFacts._from_raw({'branch': {'status': 'finished'}})
        verdict = self.mod.match(cand, results, _writes(), _freshness({'r1': 'fresh'}), {'hold_final_answer': True}, capabilities)
        self.assertIs(verdict.verdict, ap.MatchVerdict.INCOMPATIBLE)
        self.assertTrue(verdict.details['has_held_final_answer'])
        payload = _extract_prompt_payload(capabilities.model_complete.call_args.args[0]['prompt'])
        self.assertEqual(payload['candidate_length'], 2)
        self.assertEqual(payload['proposed_trajectory'][1]['kind'], 'final_answer')

        self.mod.on_task_end({}, [], [
            {'settlements': [{'disposition': 'Promote', 'rule_name': 'specagent_cow'}, {'disposition': 'Salvage', 'rule_name': 'specagent_cow'}]},
        ], None, capabilities)
        capabilities.record_write.assert_called_once_with('specagent_ascout/latest', {
            'accepted_steps': 1, 'review_calls': 2, 'repair_calls': 1,
            'settlements': {'Promote': 1, 'Salvage': 1, 'Discard': 0},
            'rules': {'specagent_cow': 2}, 'acceptance_rate': 0.5,
        })

    def test_coding_verifier_observation_and_history_caps_with_budget_scaling(self) -> None:
        cfg_ascout = _load_yaml('specagent_ascout')['rules'][0]['match']['policy_config']
        cfg_composed = _load_yaml('composed_ascout')['rules'][0]['match']['policy_config']
        self.assertEqual(cfg_ascout['max_observation_chars'], 6000)
        self.assertEqual(cfg_ascout['max_history_text_chars'], 2000)
        self.assertEqual(cfg_composed['max_observation_chars'], 6000)
        self.assertEqual(cfg_composed['max_history_text_chars'], 2000)

        long_obs = 'O' * 5000
        long_hist = 'H' * 1800
        src = _tool_record('r1', 'read', {'path': 'src/a.py'}, output_text=long_obs)
        hist = [_tool_record('h1', 'read', {'path': 'src/prev.py'}, output_text=long_hist)]
        cand = ap.CandidateFacts._from_raw({'branch': {'status': 'finished'}})

        # SpecAgent+AScout keeps full 5000-char obs & 1800-char history under 262 KB budget.
        cap = Mock()
        cap.model_complete.return_value = {'text': '{"reason": null, "accepted_steps": 1, "replacement_action": null}'}
        self.mod.match(cand, [src], _writes(), _freshness({'r1': 'fresh'}), cfg_ascout, cap, history=hist)
        payload = _extract_prompt_payload(cap.model_complete.call_args.args[0]['prompt'])
        self.assertEqual(len(payload['proposed_trajectory'][0]['output_text']), 5000)
        self.assertEqual(len(payload['confirmed_history'][0]['text']), 1800)

        # Auto-scales smoothly when max_prompt_bytes is tight.
        cap_tight = Mock()
        cap_tight.model_complete.return_value = {'text': '{"reason": null, "accepted_steps": 1, "replacement_action": null}'}
        tight_cfg = {**cfg_ascout, 'max_prompt_bytes': 4500}
        self.mod.match(cand, [src], _writes(), _freshness({'r1': 'fresh'}), tight_cfg, cap_tight, history=hist)
        tight_payload = _extract_prompt_payload(cap_tight.model_complete.call_args.args[0]['prompt'])
        self.assertLessEqual(len(tight_payload['proposed_trajectory'][0]['output_text']), 800)

        # SpecAgent-Vanilla: adapter=='coding' gets 6000/2000 while adapter=='tau2' stays at 1600/600!
        vanilla = _load_module('specagent')
        cap_coding = Mock()
        cap_coding.model_complete.return_value = {'text': '{"reason": null, "accepted_steps": 1, "replacement_action": null}'}
        vanilla.match(cand, [src], {'adapter': 'coding'}, cap_coding, history=hist)
        p_coding = _extract_prompt_payload(cap_coding.model_complete.call_args.args[0]['prompt'])
        self.assertEqual(len(p_coding['proposed_trajectory'][0]['output_text']), 5000)
        self.assertEqual(len(p_coding['confirmed_history'][0]['text']), 1800)

        cap_tau2 = Mock()
        cap_tau2.model_complete.return_value = {'text': '{"reason": null, "accepted_steps": 1, "replacement_action": null}'}
        vanilla.match(cand, [src], {'adapter': 'tau2'}, cap_tau2, history=hist)
        p_tau2 = _extract_prompt_payload(cap_tau2.model_complete.call_args.args[0]['prompt'])
        self.assertLessEqual(len(p_tau2['proposed_trajectory'][0]['output_text']), 1600)
        self.assertLessEqual(len(p_tau2['confirmed_history'][0]['text']), 600)


class TomasuLLMAscoutTests(unittest.TestCase):
    def setUp(self) -> None:
        self.mod = _load_module('tomasullm_ascout')

    def test_cow_edit_transfer_and_main_agent_parity(self) -> None:
        cfg = _load_yaml('tomasullm_ascout')
        self.assertEqual(cfg['rebalance']['function'], 'rebalance_runahead')
        self.assertTrue(cfg['rules'][1]['match']['session_tool_reuse'])
        self.assertEqual(cfg['rules'][0]['effect']['fs_write'], 'allow')

        ws = '/work/repo'
        self.assertIs(self.mod.effect_runahead(ap.EffectAction('tool_execution', 'edit', {'path': 'src/a.py'}), ws).mode, ap.EffectMode.ALLOW)
        self.assertIs(self.mod.effect_runahead(ap.EffectAction('tool_execution', 'write', {'path': 'src/b.py', 'content': 'hi'}), ws).mode, ap.EffectMode.ALLOW)
        self.assertIs(self.mod.effect_runahead(ap.EffectAction('tool_execution', 'bash', {'command': 'curl https://x'}), ws).mode, ap.EffectMode.BLOCK)
        self.assertIs(self.mod.effect_runahead(ap.EffectAction('tool_execution', 'bash', {'command': 'cd /etc && ls'}), ws).mode, ap.EffectMode.DENY)

        edit_args = {'path': 'src/a.py', 'edits': [{'oldText': 'old', 'newText': 'new'}]}
        src = _tool_record('edit-src', 'edit', edit_args, output_text='Applied edit')
        proposal = ap.ProposalView._from_raw({'rule_name': 'model_action_draft', 'provenance': {'label': 'model_action_draft'}})
        candidate = ap.CandidateFacts._from_raw({'tool_reuse_eligible': True, 'speculation_kind': 'model_inference'})
        authority = ap.CandidateFacts._from_raw({'tool_calls': [{'id': 'edit-tgt', 'name': 'edit', 'arguments': edit_args}]})
        writes = _writes(
            by_action=[{'action_id': 'edit-src', 'mounts': {'workspace': {'paths': ['src/a.py'], 'publish': True}}}],
            published=['src/a.py'],
        )
        verdict = self.mod.match_runahead(
            proposal, candidate, authority, None, [src],
            ap.ActionReads(), writes, _freshness({'edit-src': 'fresh'}),
            ap.UnchangedOverlaps((), ()), ap.AuthoritySuffix._from_raw({}),
            (), (), {}, ws,
        )
        self.assertIs(verdict.verdict, ap.MatchVerdict.INCOMPATIBLE)
        self.assertEqual(len(verdict.reusable_tools), 1)
        self.assertEqual(verdict.reusable_tools[0].target_action_id, 'edit-tgt')
        self.assertEqual([(r.id, r.files) for r in verdict.salvageable_results], [('edit-src', ('src/a.py',))])

        dc = ap.DisposeCandidate._from_raw({
            'branch_id': 'b-edit',
            'match': verdict.to_dict(),
            'candidate': {'full_acceptance_eligible': True, 'tool_reuse_eligible': True, 'branch': {'policy_state': {}}},
            'candidate_results': [src],
        })
        disposed = self.mod.dispose_runahead([dc], workspace=ws).to_dict()['b-edit']
        self.assertEqual(disposed['intent'], 'Salvage')
        self.assertEqual(disposed['reuse_tool_result'][0]['target_action_id'], 'edit-tgt')
        self.assertEqual(disposed['results'][0]['files'], ['src/a.py'])

        # If target_action_id is already in candidate.claimed_targets (cross-cohort race),
        # dispose_runahead MUST skip ToolReuse AND drop COW files (Discard, zero duplicate file transfer)!
        dc_claimed = ap.DisposeCandidate._from_raw({
            'branch_id': 'b-edit-dup',
            'match': verdict.to_dict(),
            'candidate': {
                'full_acceptance_eligible': True,
                'tool_reuse_eligible': True,
                'claimed_targets': ['edit-tgt'],
                'branch': {'policy_state': {}},
            },
            'candidate_results': [src],
        })
        self.assertEqual(self.mod.dispose_runahead([dc_claimed], workspace=ws).to_dict()['b-edit-dup'], {'intent': 'Discard'})

        # If Authority's tool_reuse boundary already closed (tool_reuse_eligible=False),
        # dispose_runahead MUST Discard (never emit 'invalid tool reuse at the current Authority boundary')!
        dc_closed = ap.DisposeCandidate._from_raw({
            'branch_id': 'b-edit-closed',
            'match': verdict.to_dict(),
            'candidate': {
                'full_acceptance_eligible': True,
                'tool_reuse_eligible': False,
                'branch': {'policy_state': {}},
            },
            'candidate_results': [src],
        })
        self.assertEqual(self.mod.dispose_runahead([dc_closed], workspace=ws).to_dict()['b-edit-closed'], {'intent': 'Discard'})

    def test_lossless_timeout_pipe_and_verification_coverage_reuse(self) -> None:
        ws = '/work/repo'
        proposal = ap.ProposalView._from_raw({'rule_name': 'model_action_draft', 'provenance': {'label': 'model_action_draft'}})
        candidate = ap.CandidateFacts._from_raw({'tool_reuse_eligible': True, 'speculation_kind': 'model_inference'})

        # 1. Strips non-semantic timeout + matches trailing `2>&1 | tail -n 20` via output_position='pipe'.
        src_ok = _tool_record(
            'cmd-1', 'bash', {'command': 'git status', 'timeout': 120},
            output_text='On branch main\nnothing to commit\n', exit_code=0,
        )
        auth_pipe = ap.CandidateFacts._from_raw({
            'tool_calls': [{'id': 'tgt-pipe', 'name': 'bash', 'arguments': {'command': 'cd /work/repo && git status 2>&1 | tail -n 20', 'timeout': 30}}],
        })
        m_pipe = self.mod.match_runahead(
            proposal, candidate, auth_pipe, None, [src_ok],
            ap.ActionReads(), _writes(), _freshness({'cmd-1': 'fresh'}),
            ap.UnchangedOverlaps((), ()), ap.AuthoritySuffix._from_raw({}),
            (), (), {}, ws,
        )
        self.assertEqual(len(m_pipe.reusable_tools), 1)
        self.assertEqual(m_pipe.reusable_tools[0].output_position, 'pipe')
        self.assertEqual(m_pipe.reusable_tools[0].arguments, {'command': 'tail -n 20'})

        # 2. Timed-out candidate MUST be rejected.
        src_timeout = _tool_record(
            'cmd-to', 'bash', {'command': 'git status', 'timeout': 5},
            output_text='timed out', status='timed_out', is_error=True,
        )
        auth_exact = ap.CandidateFacts._from_raw({
            'tool_calls': [{'id': 'tgt-exact', 'name': 'bash', 'arguments': {'command': 'git status', 'timeout': 60}}],
        })
        m_to = self.mod.match_runahead(
            proposal, candidate, auth_exact, None, [src_timeout],
            ap.ActionReads(), _writes(), _freshness({'cmd-to': 'fresh'}),
            ap.UnchangedOverlaps((), ()), ap.AuthoritySuffix._from_raw({}),
            (), (), {}, ws,
        )
        self.assertEqual(m_to.reusable_tools, ())

        # 3. Static verification coverage reuse via verification_matcher (`-k downward` + `output_position='pipe'`).
        pytest_out = (
            '============================= test session starts ==============================\n'
            'rootdir: /work/repo\n'
            'collected 2 items\n\n'
            'tests/test_math.py::test_add PASSED                                      [ 50%]\n'
            'tests/test_math.py::test_sub PASSED                                      [100%]\n\n'
            '============================== 2 passed in 0.02s ===============================\n'
        )
        src_pytest = _tool_record(
            'py-1', 'bash', {'command': 'pytest -v tests/test_math.py'},
            output_text=pytest_out, exit_code=0,
            result={'content': pytest_out, 'exit_code': 0, 'is_error': False},
        )
        auth_subset = ap.CandidateFacts._from_raw({
            'tool_calls': [{'id': 'tgt-py', 'name': 'bash', 'arguments': {'command': 'pytest tests/test_math.py -k test_add 2>&1 | tail -20'}}],
        })
        m_verif = self.mod.match_runahead(
            proposal, candidate, auth_subset, None, [src_pytest],
            ap.ActionReads(), _writes(), _freshness({'py-1': 'fresh'}),
            ap.UnchangedOverlaps((), ()), ap.AuthoritySuffix._from_raw({}),
            (), (), {}, ws,
        )
        self.assertEqual(len(m_verif.reusable_tools), 1)
        self.assertEqual(m_verif.reusable_tools[0].target_action_id, 'tgt-py')
        self.assertEqual(m_verif.reusable_tools[0].output_position, 'pipe')

    def test_freshness_safety_probes_and_session_reusable_tools(self) -> None:
        ws = '/work/repo'
        proposal = ap.ProposalView._from_raw({'rule_name': 'model_action_draft', 'provenance': {'label': 'model_action_draft'}})
        src = _tool_record('r1', 'read', {'path': 'src/a.py'}, output_text='x = 1')
        authority = ap.CandidateFacts._from_raw({
            'tool_calls': [{'id': 'tgt-1', 'name': 'read', 'arguments': {'path': 'src/a.py'}}],
        })
        candidate = ap.CandidateFacts._from_raw({'tool_reuse_eligible': True, 'speculation_kind': 'model_inference'})

        # unknown and tainted MUST block both reuse and observation salvage!
        for bad_status in ('unknown', 'tainted'):
            m = self.mod.match_runahead(
                proposal, candidate, authority, None, [src],
                ap.ActionReads(), _writes(), _freshness({'r1': bad_status}),
                ap.UnchangedOverlaps((), ()), ap.AuthoritySuffix._from_raw({}),
                (), (), {}, ws,
            )
            self.assertEqual(m.reusable_tools, (), bad_status)
            self.assertEqual(m.salvageable_results, (), bad_status)

        # claimed_target blocks both reuse and redundant observation salvage!
        auth_claimed = ap.CandidateFacts._from_raw({
            'tool_calls': [{'id': 'tgt-1', 'name': 'read', 'arguments': {'path': 'src/a.py'}}],
            'claimed_targets': ['tgt-1'],
        })
        m_claimed = self.mod.match_runahead(
            proposal, candidate, auth_claimed, None, [src],
            ap.ActionReads(), _writes(), _freshness({'r1': 'fresh'}),
            ap.UnchangedOverlaps((), ()), ap.AuthoritySuffix._from_raw({}),
            (), (), {}, ws,
        )
        self.assertEqual(m_claimed.reusable_tools, ())
        self.assertEqual(m_claimed.salvageable_results, ())

        # session_reusable_tools + unchanged_overlaps (reverted write does not invalidate).
        pooled = {
            'branch_id': 'prev-branch',
            'action_id': 'prev-read',
            'tool_name': 'read',
            'arguments': {'path': 'src/a.py'},
            'status': 'succeeded',
            'is_error': False,
            'output_text': 'def f(): return 1',
            'action_reads': {'paths': ['/work/repo/src/a.py'], 'truncated': False},
        }
        cand_pool = ap.CandidateFacts._from_raw({
            'tool_reuse_eligible': True,
            'speculation_kind': 'model_inference',
            'session_reusable_tools': [pooled],
        })
        suffix = ap.AuthoritySuffix._from_raw({
            'action_writes': {'mounts': {'ws': {'paths': ['/work/repo/src/a.py'], 'publish': True}}, 'truncated': False},
        })
        m_reverted = self.mod.match_runahead(
            proposal, cand_pool, authority, None, [],
            ap.ActionReads(), _writes(), _freshness({}, available=False),
            ap.UnchangedOverlaps(files=('/work/repo/src/a.py',), dirs=()),
            suffix, (), (), {}, ws,
        )
        self.assertEqual(len(m_reverted.reusable_tools), 1)
        self.assertEqual(m_reverted.reusable_tools[0].sources[0], ap.ToolReuseSource(action_id='prev-read', branch_id='prev-branch'))

        m_stale = self.mod.match_runahead(
            proposal, cand_pool, authority, None, [],
            ap.ActionReads(), _writes(), _freshness({}, available=False),
            ap.UnchangedOverlaps(files=(), dirs=()),
            suffix, (), (), {}, ws,
        )
        self.assertEqual(m_stale.reusable_tools, ())

    def test_static_post_edit_test_proposal_via_ebpf_writes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / 'pkg').mkdir()
            (root / 'tests').mkdir()
            (root / 'pkg' / 'calc.py').write_text('def add(a, b): return a + b\n', encoding='utf-8')
            (root / 'tests' / 'test_calc.py').write_text('from pkg.calc import add\ndef test_add(): assert add(1, 2) == 3\n', encoding='utf-8')

            history = [_tool_record('edit-1', 'edit', {'path': 'pkg/calc.py'})]
            writes = _writes(
                by_action=[{'action_id': 'edit-1', 'mounts': {'ws': {'paths': ['pkg/calc.py'], 'publish': True}}}],
                published=['pkg/calc.py'],
            )
            runtime = ap.RuntimeView._from_raw({'capabilities': {'effect_protection': {'fs_cow': True}}})
            res = self.mod.predict_model_action(
                history, writes, runtime, (), ap.PolicyState({}), {'max_live_candidates': 6}, str(root),
            )
            self.assertIsInstance(res, ap.WithState)
            proposals = res.result.proposals
            self.assertEqual(len(proposals), 2)
            self.assertEqual(proposals[0].provenance.label, self.mod.POST_EDIT_TEST)
            self.assertIn('tests/test_calc.py', proposals[0].payload['tool_calls'][0]['arguments']['command'])
            self.assertEqual(proposals[1].provenance.label, self.mod.MODEL_ACTION_DRAFT)
            self.assertIsNone(proposals[1].candidate_guidance)

            # Same edit epoch does not re-dispatch the identical static target.
            res2 = self.mod.predict_model_action(
                history, writes, runtime, (), ap.PolicyState(res.patch), {'max_live_candidates': 6}, str(root),
            )
            self.assertIsInstance(res2, ap.PredictBatch)
            self.assertTrue(all(p.provenance.label == self.mod.MODEL_ACTION_DRAFT for p in res2.proposals))

    def test_observation_salvage_dedup_nested_adoption_and_rebalance_preemption(self) -> None:
        ws = '/work/repo'
        proposal = ap.ProposalView._from_raw({'rule_name': 'model_action_draft', 'provenance': {'label': 'model_action_draft'}})
        candidate = ap.CandidateFacts._from_raw({'tool_reuse_eligible': True, 'speculation_kind': 'model_inference'})
        authority = ap.CandidateFacts._from_raw({'tool_calls': [{'id': 'auth-1', 'name': 'read', 'arguments': {'path': 'src/other.py'}}]})
        src = _tool_record('spec-read', 'read', {'path': 'src/important.py'}, output_text='KEY = 42\n')

        m = self.mod.match_runahead(
            proposal, candidate, authority, None, [src],
            ap.ActionReads(), _writes(), _freshness({'spec-read': 'fresh'}),
            ap.UnchangedOverlaps((), ()), ap.AuthoritySuffix._from_raw({}),
            (), (), {}, ws,
        )
        self.assertEqual(m.reusable_tools, ())
        self.assertTrue(m.details.get('observation_salvage'))
        self.assertEqual(len(m.salvageable_results), 1)
        self.assertEqual(m.salvageable_results[0].files, ())

        dc1 = ap.DisposeCandidate._from_raw({'branch_id': 'b1', 'match': m.to_dict(), 'candidate_results': [src]})
        dc2 = ap.DisposeCandidate._from_raw({'branch_id': 'b2', 'match': m.to_dict(), 'candidate_results': [src]})
        disposed = self.mod.dispose_runahead([dc1, dc2], workspace=ws, policy_config={'max_batch_chars': 8000}).to_dict()
        self.assertEqual(disposed['b1']['intent'], 'Salvage')
        self.assertEqual(disposed['b2']['intent'], 'Discard')

        # Zero-Remount Adoption: Yield(reuse) when NESTED_CHILD_OWNER matches branch_id.
        reuse_match = ap.Match.incompatible(
            {'mode': self.mod.TOOL_RUNAHEAD},
            reusable_tools=[ap.ToolReuse(sources=(ap.ToolReuseSource('s1'),), target_action_id='t1')],
        )
        dc_adopt = ap.DisposeCandidate._from_raw({
            'branch_id': 'b-parent',
            'match': reuse_match.to_dict(),
            'candidate': {'tool_reuse_eligible': True, 'branch': {'policy_state': {self.mod.NESTED_CHILD_OWNER: 'b-parent'}}},
        })
        self.assertEqual(self.mod.dispose_runahead([dc_adopt], workspace=ws).to_dict()['b-parent']['intent'], 'Yield')

        # Rebalance preemption when slots saturated and high-latency tool_runahead is waiting.
        active = [
            ap.CandidateSummary._from_raw({'branch_id': 'tr-1', 'speculation_kind': 'tool_execution', 'assumption_depth': 1, 'proposal_provenance': {'label': 'tool_runahead', 'extra': {'rank': 1}}}),
            ap.CandidateSummary._from_raw({'branch_id': 'md-1', 'speculation_kind': 'model_inference', 'assumption_depth': 1, 'proposal_provenance': {'label': 'model_action_draft', 'extra': {'rank': 1}}}),
            ap.CandidateSummary._from_raw({'branch_id': 'md-2', 'speculation_kind': 'model_inference', 'assumption_depth': 1, 'proposal_provenance': {'label': 'model_action_draft', 'extra': {'rank': 2}}}),
        ]
        scheduling = ap.SchedulingView._from_raw({
            'active_candidate_count': 3,
            'blocked_candidate_count': 0,
            'pending_chance_count': 1,
            'active_branches': [
                {'branch_id': 'tr-1', 'speculation_kind': 'tool_execution', 'assumption_depth': 1, 'proposal_provenance': {'label': 'tool_runahead', 'extra': {'rank': 1}}},
                {'branch_id': 'md-1', 'speculation_kind': 'model_inference', 'assumption_depth': 1, 'proposal_provenance': {'label': 'model_action_draft', 'extra': {'rank': 1}}},
                {'branch_id': 'md-2', 'speculation_kind': 'model_inference', 'assumption_depth': 1, 'proposal_provenance': {'label': 'model_action_draft', 'extra': {'rank': 2}}},
            ],
        })
        rebal = self.mod.rebalance_runahead(
            active, (), scheduling, ap.PolicyState({self.mod.PENDING_HIGH_LATENCY_KEY: True}), {'max_active_candidates': 3},
        )
        self.assertEqual([(a.branch_id, a.action) for a in rebal], [('md-2', ap.RebalanceOp.PREEMPT)])

        # Resumes paused branch when slots free up and no pending chances remain.
        paused = [ap.CandidateSummary._from_raw({'branch_id': 'p-1', 'speculation_kind': 'model_inference', 'assumption_depth': 1})]
        sched_free = ap.SchedulingView._from_raw({'active_candidate_count': 1, 'pending_chance_count': 0})
        resumed = self.mod.rebalance_runahead(active[:1], paused, sched_free, ap.PolicyState({}), {'max_active_candidates': 3})
        self.assertEqual([(a.branch_id, a.action) for a in resumed], [('p-1', ap.RebalanceOp.RESUME)])

    def test_in_flight_wait_rejects_narrower_pipes_and_broad_suite_stalls(self) -> None:
        ws = '/work/repo'
        proposal = ap.ProposalView._from_raw({'rule_name': 'model_action_draft', 'provenance': {'label': 'model_action_draft'}})

        def check_wait(in_cmd: str, auth_cmd: str) -> bool:
            cand = ap.CandidateFacts._from_raw({
                'tool_reuse_eligible': True,
                'speculation_kind': 'model_inference',
                'active_tools': [{'tool_name': 'bash', 'arguments': {'command': in_cmd}}],
            })
            auth = ap.CandidateFacts._from_raw({
                'tool_calls': [{'id': 'tgt-w', 'name': 'bash', 'arguments': {'command': auth_cmd}}],
            })
            m = self.mod.match_runahead(
                proposal, cand, auth, None, [],
                ap.ActionReads(), _writes(), _freshness({}, available=False),
                ap.UnchangedOverlaps((), ()), ap.AuthoritySuffix._from_raw({}),
                (), (), {}, ws,
            )
            return bool(m.details.get('wait_for_tool'))

        # Narrowing pipe mismatch (`tail -4` cannot satisfy `tail -8`, and piped candidate cannot satisfy unfiltered).
        self.assertFalse(check_wait('pytest testing/test_a.py 2>&1 | tail -4', 'pytest testing/test_a.py 2>&1 | tail -8'))
        self.assertFalse(check_wait('pytest testing/test_a.py 2>&1 | tail -20', 'pytest testing/test_a.py'))
        self.assertFalse(check_wait('pytest testing/test_a.py 2>&1 | head -10', 'pytest testing/test_a.py 2>&1 | tail -5'))
        self.assertFalse(check_wait('pytest testing/test_a.py | tail -10', 'pytest testing/test_a.py 2>&1 | tail -5'))
        self.assertFalse(check_wait('pytest testing/test_a.py 2>&1 | grep FAILED', 'pytest testing/test_a.py 2>&1 | tail -5'))
        self.assertFalse(check_wait('echo prep && pytest testing/test_a.py', 'pytest testing/test_a.py'))

        # Wider pipe (`tail -8` satisfies `tail -4`), unfiltered -> piped, and exact match DO Wait().
        self.assertTrue(check_wait('pytest testing/test_a.py 2>&1 | tail -8', 'pytest testing/test_a.py 2>&1 | tail -4'))
        self.assertTrue(check_wait('pytest testing/test_a.py', 'pytest testing/test_a.py 2>&1 | tail -8'))
        self.assertTrue(check_wait('pytest testing/test_a.py 2>&1 | tail -4', 'pytest testing/test_a.py 2>&1 | tail -4'))

        # Symmetry: completed `tail -8` candidate settles as lossless `ToolReuse(output_position='pipe', 'tail -4')`.
        cand_done = ap.CandidateFacts._from_raw({'tool_reuse_eligible': True, 'speculation_kind': 'model_inference'})
        src_t8 = _tool_record('t8', 'bash', {'command': 'pytest testing/test_a.py 2>&1 | tail -8'}, output_text='8 lines\n', exit_code=0)
        auth_t4 = ap.CandidateFacts._from_raw({
            'tool_calls': [{'id': 'tgt-t4', 'name': 'bash', 'arguments': {'command': 'pytest testing/test_a.py 2>&1 | tail -4'}}],
        })
        m_slice = self.mod.match_runahead(
            proposal, cand_done, auth_t4, None, [src_t8],
            ap.ActionReads(), _writes(), _freshness({'t8': 'fresh'}),
            ap.UnchangedOverlaps((), ()), ap.AuthoritySuffix._from_raw({}),
            (), (), {}, ws,
        )
        self.assertEqual(len(m_slice.reusable_tools), 1)
        self.assertEqual(m_slice.reusable_tools[0].output_position, 'pipe')
        self.assertEqual(m_slice.reusable_tools[0].arguments, {'command': 'tail -4'})

        # Broad full-repo / directory sweeps MUST NOT stall narrow targeted Authority tests!
        self.assertFalse(check_wait('pytest testing/', 'pytest testing/test_foo.py'))
        self.assertFalse(check_wait('pytest', 'pytest testing/test_foo.py'))
        self.assertFalse(check_wait('pytest testing/', 'pytest testing/ -k test_bar'))
        self.assertFalse(check_wait('bin/test', 'bin/test sympy/core/tests/test_basic.py'))
        # Same-scope broad sweep or same-file narrowing DOES Wait().
        self.assertTrue(check_wait('pytest testing/', 'pytest testing/'))
        self.assertTrue(check_wait('pytest testing/test_foo.py', 'pytest testing/test_foo.py::test_bar'))

    def test_delivered_files_filters_non_workspace_and_prevents_self_branch_pooling(self) -> None:
        ws = '/var/tmp/ascout-live/work/output/workspace'
        proposal = ap.ProposalView._from_raw({'rule_name': 'model_action_draft', 'provenance': {'label': 'model_action_draft'}})

        # 1. Non-workspace .pyxbld / pytest-of-nobody / trailing-slash paths MUST be filtered out of DeliveredResult.files!
        cmd_args = {'command': 'pytest -q tests/test_doc.py'}
        src_test = _tool_record('t-1', 'bash', cmd_args, output_text='1 passed in 0.2s\n', exit_code=0)
        cand = ap.CandidateFacts._from_raw({
            'branch': {'branch_id': 'candidate-105'},
            'tool_reuse_eligible': True,
            'speculation_kind': 'model_inference',
        })
        auth = ap.CandidateFacts._from_raw({
            'tool_calls': [{'id': 'auth-t1', 'name': 'bash', 'arguments': cmd_args}],
        })
        dirty_writes = _writes(
            by_action=[{
                'action_id': 't-1',
                'mounts': {
                    'ws': {
                        'paths': [
                            '/var/tmp/ascout-live/work/home/.pyxbld/cython.so',
                            '/var/tmp/ascout-live/work/output/tmp/pytest-of-nobody/pytest-8/',
                            '/tmp/scratch.log',
                        ],
                        'publish': True,
                    },
                },
            }],
            published=[
                '/var/tmp/ascout-live/work/home/.pyxbld/cython.so',
                '/var/tmp/ascout-live/work/output/tmp/pytest-of-nobody/pytest-8/',
                '/tmp/scratch.log',
            ],
        )
        m_clean = self.mod.match_runahead(
            proposal, cand, auth, None, [src_test],
            ap.ActionReads(), dirty_writes, _freshness({'t-1': 'fresh'}),
            ap.UnchangedOverlaps((), ()), ap.AuthoritySuffix._from_raw({}),
            (), (), {}, ws,
        )
        self.assertEqual(len(m_clean.reusable_tools), 1)
        # Zero workspace files were modified -> no bogus non-workspace DeliveredResult.files!
        self.assertEqual(list(m_clean.salvageable_results), [])

        # 2. Self-branch entry in session_reusable_tools MUST NOT create duplicate self-sources
        #    and MUST NOT revive an already-reused own action!
        pytest_out = (
            '============================= test session starts ==============================\n'
            'rootdir: /var/tmp/ascout-live/work/output/workspace\n'
            'collected 1 item\n\n'
            'tests/test_doc.py::test_ok PASSED                                        [100%]\n\n'
            '============================== 1 passed in 0.02s ===============================\n'
        )
        src_py = _tool_record(
            'pred-candidate-44-0', 'bash', {'command': 'pytest -v tests/test_doc.py'},
            output_text=pytest_out, exit_code=0,
            result={'content': pytest_out, 'exit_code': 0, 'is_error': False},
        )
        self_pooled = {
            'branch_id': 'candidate-44',
            'action_id': 'pred-candidate-44-0',
            'tool_name': 'bash',
            'arguments': {'command': 'pytest -v tests/test_doc.py'},
            'status': 'succeeded',
            'is_error': False,
            'exit_code': 0,
            'output_text': pytest_out,
            'result': {'content': pytest_out, 'exit_code': 0, 'is_error': False},
        }
        cand_self_dup = ap.CandidateFacts._from_raw({
            'branch': {'branch_id': 'candidate-44'},
            'tool_reuse_eligible': True,
            'speculation_kind': 'model_inference',
            'session_reusable_tools': [self_pooled],
        })
        auth_compound = ap.CandidateFacts._from_raw({
            'tool_calls': [{'id': 'auth-c44', 'name': 'bash', 'arguments': {'command': 'echo ok && pytest -v tests/test_doc.py'}}],
        })
        m_nodup = self.mod.match_runahead(
            proposal, cand_self_dup, auth_compound, None, [src_py],
            ap.ActionReads(), _writes(), _freshness({'pred-candidate-44-0': 'fresh'}),
            ap.UnchangedOverlaps((), ()), ap.AuthoritySuffix._from_raw({}),
            (), (), {}, ws,
        )
        self.assertEqual(len(m_nodup.reusable_tools), 1)
        self.assertEqual(m_nodup.reusable_tools[0].sources, (ap.ToolReuseSource(action_id='pred-candidate-44-0', branch_id=None),))

        # When own action is already in reused_source_actions (stolen by a sibling), self-branch
        # entry in session_reusable_tools MUST NOT revive it!
        cand_revive = ap.CandidateFacts._from_raw({
            'branch': {'branch_id': 'candidate-9'},
            'tool_reuse_eligible': True,
            'speculation_kind': 'model_inference',
            'reused_source_actions': ['call-own'],
            'session_reusable_tools': [{
                'branch_id': 'candidate-9',
                'action_id': 'call-own',
                'tool_name': 'bash',
                'arguments': {'command': 'git status'},
                'status': 'succeeded',
                'is_error': False,
                'output_text': 'clean',
            }],
        })
        src_own = _tool_record('call-own', 'bash', {'command': 'git status'}, output_text='clean', exit_code=0)
        auth_git = ap.CandidateFacts._from_raw({
            'tool_calls': [{'id': 'auth-git', 'name': 'bash', 'arguments': {'command': 'git status'}}],
        })
        m_no_revive = self.mod.match_runahead(
            proposal, cand_revive, auth_git, None, [src_own],
            ap.ActionReads(), _writes(), _freshness({'call-own': 'fresh'}),
            ap.UnchangedOverlaps((), ()), ap.AuthoritySuffix._from_raw({}),
            (), (), {}, ws,
        )
        self.assertEqual(m_no_revive.reusable_tools, ())

        # Defense in depth: dispose_runahead drops invalid self-branch or already-reused ToolReuse!
        bad_reuse_match = ap.Match.incompatible(
            {'mode': self.mod.MODEL_ACTION_DRAFT},
            reusable_tools=[
                ap.ToolReuse(sources=(ap.ToolReuseSource('call-own', 'candidate-9'),), target_action_id='auth-git'),
            ],
        )
        dc_bad = ap.DisposeCandidate._from_raw({
            'branch_id': 'candidate-9',
            'match': bad_reuse_match.to_dict(),
            'candidate': {
                'tool_reuse_eligible': True,
                'reused_source_actions': ['call-own'],
                'branch': {'policy_state': {}},
            },
        })
        self.assertEqual(self.mod.dispose_runahead([dc_bad], workspace=ws).to_dict()['candidate-9'], {'intent': 'Discard'})


class ComposedAscoutTests(unittest.TestCase):
    def setUp(self) -> None:
        self.decisions = _load_module('composed_ascout', 'decisions.py')
        self.specagent = _load_module('composed_ascout', 'specagent_cow.py')
        self.runahead = _load_module('composed_ascout', 'tomasullm_runahead.py')

    def test_dual_paradigm_yaml_admit_select_and_rebalance(self) -> None:
        cfg = _load_yaml('composed_ascout')
        self.assertEqual([r['name'] for r in cfg['rules']], ['specagent_cow', 'tomasullm_runahead'])
        self.assertEqual(cfg['rules'][0]['launch'], 'lazy')
        self.assertEqual(cfg['rules'][1]['launch'], 'eager')
        self.assertEqual(cfg['dispose']['function'], 'global_dispose')
        self.assertEqual(set(cfg['policy_model_grant']['decisions']), {'predict', 'match'})

        pytest_op = ap.AdmitOp('tool_execution', 'bash', {'command': 'pytest -q tests/test_a.py'})
        auth_branch = ap.BranchView._from_raw({'branch_id': 'root', 'is_candidate': False, 'assumption_depth': 0})
        weak_branch = ap.BranchView._from_raw({'branch_id': 'weak-1', 'is_candidate': True, 'assumption_depth': 1})
        deep_branch = ap.BranchView._from_raw({'branch_id': 'deep-3', 'is_candidate': True, 'assumption_depth': 3})
        self.assertTrue(self.runahead.runahead_admit(pytest_op, auth_branch, {'chain_depth': 3}))
        self.assertTrue(self.runahead.runahead_admit(pytest_op, weak_branch, {'chain_depth': 3}))
        self.assertFalse(self.runahead.runahead_admit(pytest_op, deep_branch, {'chain_depth': 3}))

        chances = [
            ap.PendingChance._from_raw({'chance_id': 'c-run', 'rule_name': 'tomasullm_runahead', 'action_kind': 'tool_execution', 'tool_name': 'bash', 'arguments': {'command': 'pytest -q'}, 'assumption_depth': 0}),
            ap.PendingChance._from_raw({'chance_id': 'c-spec', 'rule_name': 'specagent_cow', 'action_kind': 'model_inference', 'assumption_depth': 0}),
        ]
        sched_open = ap.SchedulingView._from_raw({'active_candidate_count': 5, 'pending_chance_count': 2})
        sel = self.decisions.select_composed(chances, sched_open, ap.PolicyState({}), {'max_active_candidates': 6, 'max_select_batch': 4})
        selected_ids = sel.result if isinstance(sel, ap.WithState) else sel
        self.assertEqual(selected_ids, ['c-spec'])

        active = [
            ap.CandidateSummary._from_raw({'branch_id': 'spec-1', 'speculation_kind': 'model_inference', 'assumption_depth': 1, 'proposal_provenance': {'label': 'specagent_cow'}}),
            ap.CandidateSummary._from_raw({'branch_id': 'run-d1', 'speculation_kind': 'tool_execution', 'assumption_depth': 1, 'proposal_provenance': {'label': 'tomasullm_runahead', 'extra': {'rank': 1}}}),
            ap.CandidateSummary._from_raw({'branch_id': 'run-d2', 'speculation_kind': 'tool_execution', 'assumption_depth': 2, 'proposal_provenance': {'label': 'tomasullm_runahead', 'extra': {'rank': 1}}}),
        ]
        sched_full = ap.SchedulingView._from_raw({
            'active_candidate_count': 3,
            'pending_chance_count': 1,
            'active_branches': [
                {'branch_id': 'spec-1', 'speculation_kind': 'model_inference', 'assumption_depth': 1, 'proposal_provenance': {'label': 'specagent_cow'}},
                {'branch_id': 'run-d1', 'speculation_kind': 'tool_execution', 'assumption_depth': 1, 'proposal_provenance': {'label': 'tomasullm_runahead', 'extra': {'rank': 1}}},
                {'branch_id': 'run-d2', 'speculation_kind': 'tool_execution', 'assumption_depth': 2, 'proposal_provenance': {'label': 'tomasullm_runahead', 'extra': {'rank': 1}}},
            ],
        })
        rebal = self.decisions.rebalance_composed(
            active, (), sched_full, ap.PolicyState({self.decisions.PENDING_CRITICAL_KEY: True}), {'max_active_candidates': 3},
        )
        self.assertEqual([(a.branch_id, a.action) for a in rebal], [('run-d2', ap.RebalanceOp.PREEMPT)])

    def test_global_dispose_monotonic_promote_and_conflict_arbitration(self) -> None:
        # Case 1: specagent_cow Promote wins; competing mutating Salvage discarded; conflict-free RO preserved.
        c_promote = ap.DisposeCandidate._from_raw({
            'branch_id': 'spec-win',
            'rule_name': 'specagent_cow',
            'is_finished': True,
            'match': {'verdict': 'compatible'},
            'candidate': {'full_acceptance_eligible': True},
            'local_disposition': {'intent': 'Promote'},
        })
        c_mutating = ap.DisposeCandidate._from_raw({
            'branch_id': 'run-mut',
            'rule_name': 'tomasullm_runahead',
            'is_finished': True,
            'match': {
                'verdict': 'incompatible',
                'salvageable_results': [{'id': 'e1', 'notification': 'edit', 'files': ['a.py']}],
                'reusable_tools': [{'sources': [{'action_id': 'e1'}], 'target_action_id': 't1'}],
            },
            'local_disposition': {
                'intent': 'Salvage',
                'results': [{'id': 'e1', 'notification': 'edit', 'files': ['a.py']}],
                'reuse_tool_result': [{'sources': [{'action_id': 'e1'}], 'target_action_id': 't1'}],
            },
        })
        c_ro_note = ap.DisposeCandidate._from_raw({
            'branch_id': 'run-note',
            'rule_name': 'tomasullm_runahead',
            'is_finished': True,
            'match': {
                'verdict': 'incompatible',
                'salvageable_results': [{'id': 'r1', 'notification': 'Reference\npytest passed', 'files': []}],
            },
            'local_disposition': {
                'intent': 'Salvage',
                'results': [{'id': 'r1', 'notification': 'Reference\npytest passed', 'files': []}],
            },
        })
        g1 = self.decisions.global_dispose([c_promote, c_mutating, c_ro_note], workspace='/work').to_dict()
        self.assertEqual(g1['spec-win'], {'intent': 'Promote'})
        self.assertEqual(g1['run-mut'], {'intent': 'Discard'})
        self.assertEqual(g1['run-note'], {
            'intent': 'Salvage',
            'results': [{'id': 'r1', 'notification': 'Reference\npytest passed', 'files': []}],
        })

        # Case 2: No Promote -> duplicate target_action_id and competing file writers arbitrated cleanly!
        c_reuse_1 = ap.DisposeCandidate._from_raw({
            'branch_id': 'b-r1',
            'rule_name': 'tomasullm_runahead',
            'is_finished': True,
            'candidate': {'tool_reuse_eligible': True},
            'match': {'verdict': 'incompatible', 'reusable_tools': [{'sources': [{'action_id': 's1'}], 'target_action_id': 't1'}]},
            'local_disposition': {'intent': 'Salvage', 'reuse_tool_result': [{'sources': [{'action_id': 's1'}], 'target_action_id': 't1'}]},
        })
        c_reuse_2 = ap.DisposeCandidate._from_raw({
            'branch_id': 'b-r2',
            'rule_name': 'tomasullm_runahead',
            'is_finished': True,
            'candidate': {'tool_reuse_eligible': True},
            'match': {'verdict': 'incompatible', 'reusable_tools': [{'sources': [{'action_id': 's2'}], 'target_action_id': 't1'}]},
            'local_disposition': {'intent': 'Salvage', 'reuse_tool_result': [{'sources': [{'action_id': 's2'}], 'target_action_id': 't1'}]},
        })
        g2 = self.decisions.global_dispose([c_reuse_1, c_reuse_2], workspace='/work').to_dict()
        self.assertEqual(g2['b-r1']['intent'], 'Salvage')
        self.assertEqual(g2['b-r2']['intent'], 'Discard')

        # Case 3: Single-Writer across two file-writing Salvage branches without Promote.
        c_w1 = ap.DisposeCandidate._from_raw({
            'branch_id': 'w1',
            'rule_name': 'tomasullm_runahead',
            'is_finished': True,
            'match': {'verdict': 'incompatible', 'salvageable_results': [{'id': 'a1', 'notification': 'w1', 'files': ['x.py']}]},
            'local_disposition': {'intent': 'Salvage', 'results': [{'id': 'a1', 'notification': 'w1', 'files': ['x.py']}]},
        })
        c_w2 = ap.DisposeCandidate._from_raw({
            'branch_id': 'w2',
            'rule_name': 'tomasullm_runahead',
            'is_finished': True,
            'match': {'verdict': 'incompatible', 'salvageable_results': [{'id': 'a2', 'notification': 'w2', 'files': ['y.py']}]},
            'local_disposition': {'intent': 'Salvage', 'results': [{'id': 'a2', 'notification': 'w2', 'files': ['y.py']}]},
        })
        g3 = self.decisions.global_dispose([c_w1, c_w2], workspace='/work').to_dict()
        self.assertEqual(g3['w1']['intent'], 'Salvage')
        self.assertEqual(g3['w2']['intent'], 'Discard')

    def test_composed_runahead_wait_and_workspace_write_guards(self) -> None:
        ws = '/var/tmp/ascout-live/work/output/workspace'
        proposal = ap.ProposalView._from_raw({'rule_name': 'tomasullm_runahead', 'provenance': {'label': 'tomasullm_runahead'}})

        # Mirror check: narrower pipe & broad-suite stalls rejected in composed_ascout/tomasullm_runahead too.
        cand_t4 = ap.CandidateFacts._from_raw({
            'branch': {'branch_id': 'c-t4'},
            'yielded': True,
            'tool_reuse_eligible': True,
            'speculation_kind': 'tool_execution',
            'active_tools': [{'tool_name': 'bash', 'arguments': {'command': 'pytest testing/test_a.py 2>&1 | tail -4'}}],
        })
        auth_t8 = ap.CandidateFacts._from_raw({
            'tool_calls': [{'id': 'tgt-t8', 'name': 'bash', 'arguments': {'command': 'pytest testing/test_a.py 2>&1 | tail -8'}}],
        })
        m_t4 = self.runahead.runahead_match(
            proposal, cand_t4, auth_t8, None, [],
            ap.ActionReads(), _writes(), _freshness({}, available=False),
            ap.UnchangedOverlaps((), ()), ap.AuthoritySuffix._from_raw({}),
            (), (), {}, ws,
        )
        self.assertFalse(m_t4.details.get('wait_for_tool'))

        cand_broad = ap.CandidateFacts._from_raw({
            'branch': {'branch_id': 'c-broad'},
            'yielded': True,
            'tool_reuse_eligible': True,
            'speculation_kind': 'tool_execution',
            'active_tools': [{'tool_name': 'bash', 'arguments': {'command': 'pytest testing/'}}],
        })
        auth_narrow = ap.CandidateFacts._from_raw({
            'tool_calls': [{'id': 'tgt-narrow', 'name': 'bash', 'arguments': {'command': 'pytest testing/test_foo.py'}}],
        })
        m_broad = self.runahead.runahead_match(
            proposal, cand_broad, auth_narrow, None, [],
            ap.ActionReads(), _writes(), _freshness({}, available=False),
            ap.UnchangedOverlaps((), ()), ap.AuthoritySuffix._from_raw({}),
            (), (), {}, ws,
        )
        self.assertFalse(m_broad.details.get('wait_for_tool'))

        # Mirror check: global_dispose drops invalid self-branch ToolReuse.
        c_self = ap.DisposeCandidate._from_raw({
            'branch_id': 'c-97',
            'rule_name': 'tomasullm_runahead',
            'is_finished': True,
            'candidate': {'tool_reuse_eligible': True, 'reused_source_actions': ['a-97']},
            'match': {'verdict': 'incompatible', 'reusable_tools': [{'sources': [{'action_id': 'a-97', 'branch_id': 'c-97'}], 'target_action_id': 't-97'}]},
            'local_disposition': {'intent': 'Salvage', 'reuse_tool_result': [{'sources': [{'action_id': 'a-97', 'branch_id': 'c-97'}], 'target_action_id': 't-97'}]},
        })
        self.assertEqual(self.decisions.global_dispose([c_self], workspace=ws).to_dict()['c-97'], {'intent': 'Discard'})


if __name__ == '__main__':
    unittest.main()
