from __future__ import annotations
from collections.abc import Mapping
from typing import Any

def _range(v:Any):
    return tuple(v) if isinstance(v,(list,tuple)) and len(v)>=2 else None

def contains(tool:str,n:Mapping[str,Any],w:Mapping[str,Any])->bool:
    if tool=='pytest':
        a,b=str(n.get('target','')),str(w.get('target','')); return a==b or a.startswith(b.rstrip('/')+'::') or (b.endswith('::') and a.startswith(b)) or (b and a.startswith(b+'/'))
    if tool=='read':
        if n.get('path')!=w.get('path'): return False
        nr,wr=_range(n.get('line_range')), _range(w.get('line_range')); return wr is None or (nr is not None and wr[0]<=nr[0] and nr[1]<=wr[1])
    if tool=='web':
        if n.get('url')!=w.get('url'): return False
        nw,ww=_range(n.get('window')),_range(w.get('window')); return ww is None or (nw is not None and ww[0]<=nw[0] and nw[1]<=ww[1])
    if tool=='sql': return n.get('relation')==w.get('relation') and set(w.get('predicates') or ())<=set(n.get('predicates') or ()) and n.get('order')==w.get('order')
    return n==w

def affordable(cost:Any,spec_cost:Any)->bool: return isinstance(cost,(int,float)) and isinstance(spec_cost,(int,float)) and cost<=max(10,4*spec_cost) and cost<=300

def choose_rung(rungs:list[Mapping[str,Any]],spec_cost:Any,confidence:float=1.0)->Mapping[str,Any]|None:
    if not rungs:return None
    eligible=[r for r in rungs if affordable(r.get('cost'),spec_cost)]
    return (eligible[-1] if confidence>=.9 else eligible[0]) if eligible else None

def narrow(tool:str,requested:Mapping[str,Any],source:Mapping[str,Any])->Any|None:
    if source.get('source_truncated') or not contains(tool,requested,source.get('region') or {}): return None
    result=source.get('result')
    if tool=='pytest' and isinstance(result,Mapping):
        wanted=str(requested.get('target','')); tests=[t for t in result.get('tests',()) if str(t.get('test_id','')).startswith(wanted)]
        return {**result,'tests':sorted(tests,key=lambda t:t.get('test_id',''))} if tests else None
    if tool=='read' and isinstance(result,str) and _range(requested.get('line_range')):
        lo,hi=requested['line_range']; return ''.join(result.splitlines(True)[lo-1:hi])
    if tool=='web' and isinstance(result,str) and _range(requested.get('window')):
        lo,hi=requested['window']; return result[lo:hi]
    if tool=='sql' and isinstance(result,Mapping):
        predicates=set(requested.get('predicates') or ())
        if predicates and result.get('rows'):
            return {**result,'rows':[r for r in result['rows'] if set(r.get('_predicates',())) >= predicates]}
        return result
    return result if requested==(source.get('region') or {}) else None

def command_region(tool:str,args:Mapping[str,Any])->Mapping[str,Any]:
    a=dict(args)
    if tool=='pytest':
        c=str(a.get('command','')); return {'target':c.split()[-1] if c.split() else ''}
    if tool=='read' and 'line_range' not in a and ('offset' in a or 'limit' in a):
        start=int(a.get('offset',1)); limit=int(a.get('limit',10**9)); a['line_range']=(start,start+limit-1)
    return a

def output_for(tool:str,requested:Mapping[str,Any],entries:Any,edited_at:int=0):
    for e in entries or ():
        if (e.started_at_ms or e.timestamp_ms)<edited_at: continue
        raw=e.result if isinstance(e.result,Mapping) else {}; v=narrow(tool,requested,{'region':raw.get('region',command_region(tool,e.arguments)),'result':raw.get('result',e.output_text or e.result),'source_truncated':e.source_truncated})
        if v is not None:return e.action_id,v
    return None
