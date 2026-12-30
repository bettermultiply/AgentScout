from __future__ import annotations

import json, math, re
from collections.abc import Mapping, Sequence
from typing import Any
import ascout_policy as ap
from ascout_policy.guards import bash_commands, is_readonly_bash

MEMORY_KEY = 'spec_memory.json'
DEFAULT_READONLY = frozenset({'read','grep','glob','ls','search','get','list','fetch_readonly'})


def _plain(v: Any) -> Any:
    if isinstance(v, Mapping): return {str(k): _plain(x) for k,x in v.items()}
    if isinstance(v, (list,tuple)): return [_plain(x) for x in v]
    return v if isinstance(v,(str,int,float,bool)) or v is None else str(v)

def _action(t: Any, args: Any) -> dict[str,Any]:
    return {'type': str(t or ''), 'args': _plain(args if isinstance(args,Mapping) else {})}

def _action_type(tool: Any, args: Any) -> str:
    if tool != 'bash':
        return str(tool or '')
    fallback = 'bash'
    for words in bash_commands(args.get('command') if isinstance(args, Mapping) else None):
        if not words:
            continue
        binary, *operands = words
        binary = binary.rsplit('/', 1)[-1]
        if binary == 'cd':
            fallback = 'bash:cd'
            continue
        if binary == 'env':
            continue
        if binary == 'git':
            operands = iter(operands)
            for arg in operands:
                if arg in ('-C', '-c', '--git-dir', '--work-tree', '--namespace', '--config-env', '--super-prefix'):
                    next(operands, None)
                elif not arg.startswith('-'):
                    return f'bash:git_{arg}' if re.fullmatch(r'[A-Za-z0-9_-]+', arg) else 'bash:git'
            return 'bash:git'
        if binary in ('python', 'python3'):
            return 'bash:pytest' if ('-m', 'pytest') in zip(operands, operands[1:]) else 'bash:python'
        if binary in ('rg', 'grep', 'egrep', 'fgrep'):
            return 'bash:grep'
        return f'bash:{binary}' if re.fullmatch(r'[A-Za-z0-9_-]+', binary) else 'bash'
    return fallback


def _first_action_type(actions: Any) -> str:
    if isinstance(actions, Sequence) and actions and isinstance(actions[0], Mapping):
        action = actions[0]
        return _action_type(action.get('tool_name') or action.get('name') or action.get('type'),
                            action.get('arguments', action.get('args')))
    return ''


def _same(a: Mapping[str,Any], b: Mapping[str,Any]) -> bool:
    return str(a.get('type','')) == str(b.get('type','')) and _plain(a.get('args',{})) == _plain(b.get('args',{}))

def _text(x: Any) -> str | None:
    if isinstance(x,str): return x
    if isinstance(x,ap.ToolOutput): return x.text
    if isinstance(x,Mapping):
        value=x.get('output_text',x.get('content',x.get('result')))
    else:
        value=getattr(x,'output_text',None) or getattr(x,'content',None)
    if isinstance(value,list):
        parts=[part['text'] for part in value if isinstance(part,Mapping) and part.get('type')=='text' and isinstance(part.get('text'),str)]
        return '\n'.join(parts) if parts else None
    return value if isinstance(value,str) else None

def _tokens(s: str) -> dict[str,int]:
    out: dict[str,int] = {}
    for x in re.findall(r'[a-z0-9_]+', s.lower()): out[x] = out.get(x,0)+1
    return out

def _cosine(a: Any, b: Any) -> float:
    if isinstance(a, Sequence) and not isinstance(a,str) and isinstance(b,Sequence) and not isinstance(b,str):
        dot=sum(float(x)*float(y) for x,y in zip(a,b)); da=math.sqrt(sum(float(x)*float(x) for x in a)); db=math.sqrt(sum(float(x)*float(x) for x in b))
        return dot/(da*db) if da and db else 0.0
    ca,cb=_tokens(str(a)),_tokens(str(b)); dot=sum(v*cb.get(k,0) for k,v in ca.items()); den=math.sqrt(sum(v*v for v in ca.values())*sum(v*v for v in cb.values()))
    return dot/den if den else 0.0

def _empty() -> dict[str,Any]: return {'transitions':{},'episodes':[],'miss_episodes':[],'confusions':{}}

def _load(cap: ap.Capabilities|None) -> dict[str,Any]:
    if cap is None: return _empty()
    try:
        raw=cap.record_read(MEMORY_KEY, scope='all')
        rows=raw if isinstance(raw,list) else [raw]
        out=_empty()
        for item in rows:
            if isinstance(item,Mapping): item=item.get('value',item)
            if not isinstance(item,Mapping): continue
            for k,v in (item.get('transitions') or {}).items():
                dst=out['transitions'].setdefault(k,{'n_plus':0,'n_minus':0,'arg_sig':[]})
                dst['n_plus']+=int(v.get('n_plus',v.get('pos',0))); dst['n_minus']+=int(v.get('n_minus',v.get('neg',0))); dst['arg_sig']=sorted(set(dst['arg_sig'])|set(v.get('arg_sig',v.get('keys',[]))))
            for key in ('episodes','miss_episodes'):
                out[key].extend(item.get(key) or [])
            for k,v in (item.get('confusions') or {}).items(): out['confusions'][k]=out['confusions'].get(k,0)+int(v)
        return out
    except Exception: return _empty()

def _readonly(config: Mapping[str,Any]) -> set[str]:
    vals=config.get('readonly_tools', config.get('readonly_whitelist', DEFAULT_READONLY)); out=set(str(x) for x in (vals or ()))
    prefixes=config.get('readonly_prefixes') or ()
    return out | {str(x) for x in prefixes}

def _is_readonly(name: str, config: Mapping[str,Any], args: Mapping[str,Any] | None = None) -> bool:
    if name == 'bash':
        return bool(config.get('allow_readonly_bash', True) and is_readonly_bash((args or {}).get('command')))
    return name in _readonly(config) or any(name.startswith(p) for p in (config.get('readonly_prefixes') or ()))

def _arg_sources(actions: list[dict[str,Any]], observations: str, prompts: Sequence[str]) -> dict[str,str]:
    source=' '.join(str(x) for x in prompts)+' '+observations; out={}
    for act in actions:
        for k,v in act.get('args',{}).items():
            sv=str(v)
            if sv and sv in source: out[str(k)]='prior observation or user message substring '+sv
    return out

def _retrieved(history: ap.History, memory: Mapping[str,Any], cap: ap.Capabilities|None, limit: int, config: Mapping[str,Any]) -> list[tuple[float,Mapping[str,Any]]]:
    episodes=memory.get('episodes') or ()
    query='\n'.join((_text(x) or '') for x in list(history)[-8:]); vector=None
    embed_model=config.get('embed_model')
    provider,_,model=embed_model.partition('/') if isinstance(embed_model,str) else ('','','')
    if cap is not None and episodes and provider.strip() and model.strip():
        try:
            r=cap.model_embed({'provider':provider,'model':model,'input':query}); vector=(r or {}).get('embedding')
        except Exception: pass
    vals=[]
    for ep in episodes:
        score=_cosine(vector,ep.get('vector')) if vector is not None and ep.get('vector') is not None else _cosine(query,ep.get('observation',''))
        vals.append((score,ep))
    return sorted(vals,key=lambda x:-x[0])[:limit]

def _prompt(history: ap.History, memory: Mapping[str,Any], cap: ap.Capabilities|None, config: Mapping[str,Any], user_task: ap.UserTask | None = None, action_kind: str = '') -> str:
    current='\n'.join(f'{getattr(x,"tool_name",None) or getattr(x,"kind","")}: {(_text(x) or "")[:240]}' for x in list(history)[-8:]) or '(empty)'
    prompts=getattr(user_task, 'prompts', ()) if user_task is not None else ()
    task='\n'.join(str(x) for x in (prompts or ())) or '(empty)'
    lines=['You are a fast speculative predictor. Return JSON only.']
    if action_kind == 'model_inference':
        lines.append('At this model boundary, predict only a read-only tool action; do not return an observation.')
    elif action_kind == 'tool_execution':
        lines.append('At this tool boundary, predict the exact observation text returned by the tool.')
    lines.append('Schema: {mode:"type1"|"type2"|"type3", type:string, args:object, observation:string}.')
    lines.append('For bash sub-types like bash:grep or bash:git_diff, output {"type":"bash","args":{"command":"..."}}.')
    lines += ['Predict only actions permitted by the read-only whitelist. Use abstract action schemas and real paths only. ONLY use real file paths and symbols observed in Task/Context or retrieved examples; return {} if unsure.','Task:\n'+task,'Current context:\n'+current]
    for i,(score,ep) in enumerate(_retrieved(history,memory,cap,int(config.get('top_k',3)),config),1):
        lines += [f'--- Example {i} (similarity: {score:.2f}) ---',f'Situation: {ep.get("context","")}',f'Agent actions: {ep.get("actions",[])}',f'Argument sources: {ep.get("arg_sources",{})}',f'Outcome: {ep.get("outcome","")}',f'Takeaway: {ep.get("lesson","")}']
    for score,ep in _retrieved(history,{'episodes':memory.get('miss_episodes',[])},None,int(config.get('top_k',3)),config):
        lines += ['--- Speculation miss (similarity: %.2f) ---'%score, 'Pattern: Speculator predicted %s but agent actually used %s.'%(ep.get('predicted'),ep.get('actual')), 'Context: '+str(ep.get('context',''))]
    transitions=memory.get('transitions',{}); total=sum(int(v.get('n_plus',0))+int(v.get('n_minus',0)) for v in transitions.values())
    if transitions:
        lines.append(f'Historical patterns from {total} past transitions:'); groups={}
        for key,row in transitions.items(): groups[str(key).split('->')[0]]=groups.get(str(key).split('->')[0],0)+int(row.get('n_plus',0))+int(row.get('n_minus',0))
        avoid=[]
        for key,row in sorted(transitions.items(),key=lambda kv:-int(kv[1].get('n_plus',0))-int(kv[1].get('n_minus',0))):
            n=int(row.get('n_plus',0))+int(row.get('n_minus',0)); prev=str(key).split('->')[0]; rate=int(row.get('n_plus',0))/n if n else 0; lines.append(f'- {key} (confidence: {n/max(1,groups.get(prev,1)):.2f}, success rate: {rate:.2f}, typical args: {sorted(row.get("arg_sig",[]))})')
            if rate <= float(config.get('avoid_threshold',0.3)): avoid.append(str(key))
        if avoid: lines.append('Transitions to AVOID (high failure rate): '+ '; '.join(avoid))

    hard=[k.replace('|',' -> ') for k,n in memory.get('confusions',{}).items() if int(n)>=int(config.get('confusion_threshold',3))]
    if hard: lines.append('KNOWN PREDICTION ERRORS (avoid these): '+ '; '.join(hard))
    return '\n'.join(lines)[:120000]

def predict(chance: ap.ChanceInfo, history: ap.History, policy_state: ap.PolicyState, policy_config: Mapping[str,Any], capabilities: ap.Capabilities|None, user_task: ap.UserTask | None = None) -> ap.WithState[ap.PredictBatch|ap.Abstain]:
    memory=_load(capabilities); prompt=_prompt(history,memory,capabilities,policy_config,user_task, chance.action_kind); value={}
    if capabilities is not None:
        try:
            provider,_,model=str(policy_config.get('model','deepseek/deepseek-flash')).partition('/')
            raw=capabilities.model_complete({'provider':provider,'model':model,'prompt':prompt,'max_tokens':1024})
            text=str((raw or {}).get('text') or (raw or {}).get('content') or '')
            # Extract the object even when the response wraps it in a Markdown fence.
            a,b=text.find('{'),text.rfind('}')
            if a>=0 and b>a: value=json.loads(text[a:b+1])
        except Exception: pass
    if chance.action_kind not in ('tool_execution', 'model_inference'):
        return ap.WithState(ap.Abstain('unsupported action boundary'), {'spec_memory': {'prompt': prompt, 'predicted': {}}})
    kind = str(value.get('mode') or '')
    forced_kind = 'type2' if chance.action_kind == 'tool_execution' else (kind if kind in ('type1', 'type3') else 'type1')
    k=max(1,min(16,int(policy_config.get('k',3)))); proposals=[]; seen=set()
    candidates=value.get('candidates') if isinstance(value.get('candidates'),list) else [value]
    for item in candidates:
        if not isinstance(item,Mapping): continue
        typ=str(item.get('type') or '')
        if typ.startswith('bash:'):
            typ = 'bash'
        args=item.get('args') if isinstance(item.get('args'),Mapping) else {}; sig=json.dumps([typ,_plain(args)],sort_keys=True)
        if typ and _is_readonly(typ,policy_config,args) and sig not in seen and len(proposals)<k:
            seen.add(sig)
            if chance.action_kind == 'tool_execution':
                observation = str(item.get('observation', ''))
                if not observation:
                    continue
                payload = ap.ToolOutput(observation)
            else:
                payload = {'kind':'predicted_tool_calls','tool_calls':[{'name':typ,'arguments':dict(args)}]}
            proposals.append(ap.Proposal(payload=payload, provenance=ap.Provenance('spec_memory', forced_kind)))
    return ap.WithState(ap.PredictBatch(proposals) if proposals else ap.Abstain('no safe exact prediction'),{'spec_memory':{'prompt':prompt,'predicted':_plain(value)}})

def admit(op: ap.AdmitOp, policy_config: Mapping[str,Any]) -> bool:
    if op.kind == 'model_inference':
        return True
    if op.kind == 'tool_execution':
        return _is_readonly(op.name, policy_config, op.arguments)
    return False
def effect(effect: ap.EffectAction, policy_config: Mapping[str,Any]) -> ap.Effect:
    return ap.Effect.allow('spec_memory readonly whitelist') if _is_readonly(str(effect.tool or ''),policy_config,effect.arguments) else ap.Effect.block('spec_memory readonly whitelist')

def extent(progress: ap.Progress, semantic_facts: ap.SemanticFacts, resource_counters: ap.ResourceCounters) -> ap.Extent:
    if semantic_facts.prediction_kind == 'predicted_tool_calls':
        if progress.phase == ap.Phase.MODEL_INFERENCE or resource_counters.tool_executions >= 1:
            return ap.Extent.STOP
    elif semantic_facts.prediction_kind == 'tool_result':
        if resource_counters.model_inferences >= 1 or progress.phase == ap.Phase.TOOL_EXECUTION:
            return ap.Extent.STOP
    return ap.Extent.CONTINUE


def match(proposal: ap.ProposalView, candidate: ap.CandidateFacts, authority: ap.CandidateFacts, authority_outcome: Any, candidate_results: Sequence[ap.ToolRecord], history: ap.History, authority_observations: Sequence[ap.ToolRecord], action_freshness: ap.ActionFreshness, workspace: str, policy_config: Mapping[str,Any]) -> ap.Match:
    if authority.status is not ap.ActionStatus.SUCCEEDED and not (isinstance(authority_outcome,Mapping) and not authority_outcome.get('error')): return ap.Match.incompatible({'reason':'authority failed'})
    p=proposal.payload; calls=p.get('tool_calls',()) if isinstance(p,Mapping) else ()
    if isinstance(p,Mapping) and p.get('kind')=='predicted_tool_calls':
        if not calls or not authority.tool_calls: return ap.Match.incompatible({'reason':'missing tool call'})
        exp,act=calls[0],authority.tool_calls[0]; en=exp.get('name') or exp.get('tool_name'); an=act.get('name') or act.get('tool_name')
        exp_args, act_args = _plain(exp.get('arguments') or {}), _plain(act.get('arguments') or {})
        if en == an == 'read' and workspace:
            prefix = workspace.rstrip('/') + '/'
            for args in (exp_args, act_args):
                if isinstance(args, dict) and isinstance(args.get('path'), str):
                    args['path'] = args['path'].removeprefix(prefix)
        if str(en)!=str(an) or exp_args!=act_args: return ap.Match.incompatible({'reason':'exact action mismatch'})
        target=str(act.get('id') or '')
        if not target or target in authority.claimed_targets: return ap.Match.incompatible({'reason':'missing or claimed tool call'})
        safe=[r for r in candidate_results if (r.action_id==target or r.tool_name==str(an)) and r.status is ap.ActionStatus.SUCCEEDED and not r.source_truncated and action_freshness.is_fresh(r.action_id)]
        if not safe: return ap.Match.incompatible({'reason':'stale tool result'})
        reuse=ap.ToolReuse((ap.ToolReuseSource(safe[0].action_id,safe[0].source_branch_id),),target)
        return ap.Match.compatible({'mode':str(getattr(proposal,'label','type1/type3'))},reusable_tools=(reuse,))
    expected,actual=_text(p),_text(authority_outcome)
    return ap.Match.compatible({'mode':'type2'}) if actual is not None and actual==expected else ap.Match.incompatible({'reason':'exact observation mismatch'})

def dispose(candidates: Sequence[ap.DisposeCandidate]) -> ap.Dispose:
    out={}
    promoted=False
    claimed_targets=set()
    for c in candidates:
        reuses=[]
        for reuse in c.match.reusable_tools:
            if reuse.target_action_id not in claimed_targets:
                claimed_targets.add(reuse.target_action_id)
                reuses.append(reuse)
        if reuses: out[c.branch_id]=ap.Salvage(reuse_tool_result=reuses)
        elif not c.match.reusable_tools and not promoted and c.match.premise_compatible and c.candidate.full_acceptance_eligible:
            out[c.branch_id]=ap.Promote()
            promoted=True
        else: out[c.branch_id]=ap.Discard()
    return ap.Dispose(out)

def on_task_end(task: ap.TaskSummary, authority_actions: Sequence[Mapping[str,Any]], speculations: Sequence[Mapping[str,Any]], meta: ap.TaskEndMeta, capabilities: ap.Capabilities|None) -> None:
    delta=_empty(); acts=[_action(a.get('tool_name') or a.get('name') or a.get('kind') or a.get('type'),a.get('arguments',a.get('args'))) for a in authority_actions if isinstance(a,Mapping)]; success=str(task.outcome).lower() in {'success','succeeded','passed','ok'}
    for left,right in zip(acts,acts[1:]):
        key = '->'.join(_action_type(a['type'], a['args']) for a in (left, right))
        row=delta['transitions'].setdefault(key,{'n_plus':0,'n_minus':0,'arg_sig':[]}); row['n_plus' if success else 'n_minus']+=1; row['arg_sig']=sorted(set(row['arg_sig'])|set(right['args']))
    obs=' '.join(str(a.get('output_text','')) for a in authority_actions[-3:] if isinstance(a,Mapping))[:4000]; prompts=task.user_task.prompts
    delta['episodes'].append({'context':' '.join(prompts) or meta.workspace,'actions':acts,'observation':obs,'arg_sources':_arg_sources(acts,obs,prompts),'outcome':'success' if success else 'failure','lesson':'successful trajectory' if success else 'review failed trajectory'})
    for s in speculations:
        if not isinstance(s,Mapping): continue
        proposals=s.get('proposals') or ([s.get('prediction')] if s.get('prediction') else [])
        rr = s.get('real_result')
        rr = rr if isinstance(rr, Mapping) else {}
        actual = (_first_action_type(s.get('tool_calls')) or _first_action_type(rr.get('tool_calls'))
                  or _first_action_type(s.get('authority_actions')) or s.get('actual_action_type')
                  or rr.get('type') or rr.get('action_type'))
        predictions = []
        for p in proposals:
            if not isinstance(p, Mapping):
                continue
            payload = p.get('payload', p)
            calls = payload.get('tool_calls') if isinstance(payload, Mapping) else None
            pred = _first_action_type(calls) or p.get('type') or p.get('action_type')
            if pred:
                predictions.append(pred)
        if not predictions and s.get('predicted_action_type'):
            predictions.append(s['predicted_action_type'])
        confused = set()
        for pred in predictions:
            if actual and str(pred) != str(actual):
                delta['miss_episodes'].append({'predicted':pred,'actual':actual,'context':' '.join(prompts) or meta.workspace})
                confused.add(f'{pred}|{actual}')
        for key in sorted(confused): delta['confusions'][key]=delta['confusions'].get(key,0)+1
    if capabilities is not None:
        try: capabilities.record_write(MEMORY_KEY,_plain(delta))
        except Exception: pass
