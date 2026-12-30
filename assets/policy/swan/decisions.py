from __future__ import annotations
import json
from collections.abc import Mapping, Sequence
from typing import Any
import ascout_policy as ap
from ascout_policy.guards import is_readonly_bash
from narrowing import command_region, narrow, choose_rung, affordable, contains
_GRID=(0,200,400,800); _RO={'read','pytest','web','sql','bash','grep','glob'}


def _allows_tool(name: str | None, args: Mapping[str, Any]) -> bool:
    if name == 'bash':
        return is_readonly_bash(args.get('command')) or command_region('bash', args).get('kind') == 'pytest'
    return name in _RO


def effect(effect: ap.EffectAction) -> ap.Effect:
    if _allows_tool(effect.tool, effect.arguments):
        return ap.Effect.allow()
    return ap.Effect.deny('swan_probe_requires_read_or_pytest')

def admit(op: ap.AdmitOp, in_flight_inference: ap.InFlightInference | None = None,
          policy_config: Mapping[str, Any] | None = None,
          policy_state: ap.PolicyState | None = None,
          in_flight_content: ap.InFlightContent | None = None) -> bool | dict[str, Any] | ap.WithState:
    if op.kind == 'tool_execution':
        return _allows_tool(op.name, op.arguments)
    if op.kind != 'model_inference' or not op.action_id:
        return False
    recheck_ms = int((policy_config or {}).get('recheck_ms', 300))
    approx = in_flight_inference.approx_tokens if in_flight_inference and in_flight_inference.action_id == op.action_id else 0
    grid = dict((policy_state or {}).get('swan_grid', {}))
    previous = grid.get(op.action_id, -1)
    index = sum(point <= approx for point in _GRID) - 1
    if index <= previous:
        return ap.Admit.recheck(recheck_ms) if previous < len(_GRID) - 1 else False
    if not in_flight_content or not any((in_flight_content.text, in_flight_content.thinking, in_flight_content.toolcall)):
        return ap.Admit.recheck(recheck_ms)
    grid[op.action_id] = index
    grid[op.action_id] = index
    grid = dict(list(grid.items())[-64:])
    result = True if index == len(_GRID) - 1 else ap.Admit.admit_and_recheck(recheck_ms)
    return ap.WithState(result, {'swan_grid': grid})

def predict(chance: ap.ChanceInfo, in_flight_content: ap.InFlightContent|None, in_flight_inference: ap.InFlightInference|None, session_reusable_tools: Sequence[ap.ToolRecord], capabilities: ap.Capabilities|None, policy_config: Mapping[str,Any], history: ap.History, user_task: ap.UserTask)->ap.PredictBatch|ap.Abstain:
    content=in_flight_content
    context=(content.text or content.thinking or content.toolcall) if content else ''
    recent='\n'.join(f'{getattr(x, "tool_name", None) or getattr(x, "kind", "")}: {getattr(x, "arguments", {})}' for x in list(history)[-12:])
    prompts=getattr(user_task, 'prompts', ()) or ()
    task='\n'.join(str(x) for x in prompts)
    calls=[]; provider,_,model=str(policy_config.get('model','deepseek/deepseek-flash')).partition('/')
    if capabilities and context:
        prompt = (
            'Predict one wider read-only probe for the next tool call using the real task and recent context. '
            'Use a whole file read/cat for a ranged read, or the whole test file for a single pytest target. '
            'Return only raw JSON: {"name":"read"|"bash","arguments":{...}}. Never write or use unrelated paths.\n'
            f'User task:\n{task[-4000:]}\nRecent history:\n{recent}\nIn-flight inference:\n{context[-12000:]}'
        )
        try:
            r=capabilities.model_complete({'provider':provider,'model':model,'prompt':prompt,'max_tokens':1024})
            if isinstance(r, Mapping) and isinstance(r.get('text'), str):
                text = r['text'].strip()
                if text.startswith('```') and text.endswith('```'):
                    text = text.partition('\n')[2][:-3]
                r = json.loads(text)
            if isinstance(r,Mapping):
                calls=[c for c in (r.get('tool_calls') or [r]) if isinstance(c,Mapping)
                       and (c.get('name') or c.get('tool_name')) in ('read','bash')
                       and isinstance(c.get('arguments'),Mapping)
                       and _allows_tool(c.get('name') or c.get('tool_name'), c['arguments'])][:1]
        except Exception: pass
    last_edit=int(policy_config.get('last_edit_ms',0)); requested=None
    if calls:
        c=calls[0]; requested=(str(c.get('name') or c.get('tool_name') or ''),c.get('arguments') or {})
    if requested is None: return ap.Abstain('no_wide_probe')
    name,args=requested
    requested_region=command_region(name,args)
    for rec in session_reusable_tools:
        if (rec.started_at_ms or rec.timestamp_ms) >= last_edit and rec.arguments and rec.tool_name == name:
            covered=command_region(name, rec.arguments)
            if contains(name, requested_region, covered):
                return ap.Abstain('already_covered')
    rungs=policy_config.get('rungs') or []
    rung=choose_rung(rungs,policy_config.get('spec_cost',1),float(policy_config.get('confidence',1))) if rungs else None
    if rung and affordable(rung.get('cost'),policy_config.get('spec_cost',1)): args=dict(rung.get('arguments',args))
    if not _allows_tool(name, args): return ap.Abstain('unsafe probe')
    return ap.PredictBatch([ap.Proposal({'kind':'predicted_tool_calls','tool_calls':[{'name':name,'arguments':dict(args)}]},ap.Provenance('swan','probe'))])

def extent(progress: ap.Progress,result_facts: ap.ResultFacts,semantic_facts: ap.SemanticFacts)->ap.Extent: return ap.Extent.CONTINUE if semantic_facts.next_action_name in _RO else ap.Extent.STOP

def match(authority: ap.CandidateFacts, authority_suffix: ap.AuthoritySuffix, candidate: ap.CandidateFacts, candidate_results: Sequence[ap.ToolRecord], action_freshness: ap.ActionFreshness, workspace: str, history: ap.History, authority_observations: Sequence[ap.ToolRecord])->ap.Match:
    calls=authority.tool_calls or ()
    if not calls: return ap.Match.incompatible({'derived':False})
    available=[c for c in calls if c.get('id') not in authority.claimed_targets]
    if not available: return ap.Match.incompatible({'derived':False,'reason':'claimed target'})
    target=available[0]; tool=str(target.get('name') or target.get('tool_name') or '')
    args=target.get('arguments') or {}
    if not _allows_tool(tool, args): return ap.Match.incompatible({'derived':False})
    requested=command_region(tool,args,workspace=workspace)
    for rec in tuple(candidate_results)+tuple(authority_observations):
        if rec.tool_name!=tool or rec.is_error or rec.source_truncated or rec.status is not ap.ActionStatus.SUCCEEDED or not action_freshness.is_fresh(rec.action_id): continue
        raw=rec.result if isinstance(rec.result,Mapping) else {}
        region=raw.get('region') if tool != 'bash' and isinstance(raw.get('region'),Mapping) else command_region(tool,rec.arguments,workspace=workspace)
        result = raw.get('result', raw if isinstance(raw.get('tests'), (list, tuple)) else rec.output_text or rec.result)
        if tool == 'bash' and region.get('kind') == 'pytest' and isinstance(result, str) and rec.arguments != args:
            continue
        value=narrow(tool,requested,{'region':region,'result':result,'source_truncated':rec.source_truncated})
        if value is not None and target.get('id'):
            reuse=ap.ToolReuse((ap.ToolReuseSource(rec.action_id,rec.source_branch_id),),str(target['id']),derived_output=value)
            return ap.Match.compatible({'derived':True},reusable_tools=(reuse,))
    return ap.Match.incompatible({'derived':False})

def dispose(candidates:list[ap.DisposeCandidate])->ap.Dispose:
    out={}
    claimed_targets=set()
    for c in candidates:
        reuses=[]
        for reuse in c.match.reusable_tools:
            if reuse.target_action_id not in claimed_targets:
                claimed_targets.add(reuse.target_action_id)
                reuses.append(reuse)
        out[c.branch_id]=ap.Salvage(reuse_tool_result=reuses) if reuses else (ap.Yield() if not c.is_finished else ap.Discard())
    return ap.Dispose(out)
