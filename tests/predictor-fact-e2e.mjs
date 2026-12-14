import {writeNleRuntime, controlApi, fakeOpenAI, freePort, manageControl, nativeSessionPath, piRoot, projectRoot, runPath, spawnControl, tempRoot, testBinary, waitFor, writeModels} from './control-plane-fixture.mjs';
import {test} from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import {setTimeout as delay} from 'node:timers/promises';
import {once} from 'node:events';

const nestedModes = ['nested-full-accept', 'nested-full-reject', 'nested-part-accept', 'nested-part-reject'];
for(const mode of ['single','advanced','full','part', ...(process.env.ASCOUT_TEST_ACCEPTANCE_FS==='1'?['selective']:[]), ...nestedModes])test(`NLE with a local model: ${mode}`,{timeout:60000},async t=>{
    const nested = nestedModes.includes(mode);
    const innerFull = mode.startsWith('nested-full');
    const outerAccepts = mode.endsWith('-accept');
    const multistep=mode!=='single';
    const selective=mode==='selective';
    const speculativeFirst=mode==='full'||mode==='part'||selective||nested;
    const project=projectRoot,root=tempRoot('predictor-fact-e2e-');
    let fake, control, finishCandidateInference;
    t.after(async()=>{try{
        if(selective)fs.writeFileSync(root+'/stop-writer','');
        finishCandidateInference?.();
        await control?.shutdown();
    }finally{try{await fake?.close()}finally{fs.rmSync(root,{force:true,recursive:true})}}});
    for(const dir of ['workspace','pi','policy'])fs.mkdirSync(`${root}/${dir}`);
    const policyDir = new URL('../assets/policy/nle/', import.meta.url);
    let definition = fs.readFileSync(new URL('policy.yaml', policyDir), 'utf8');
    if (nested) definition = definition.replace('include: [{kind: nle_action}]',
        'include: [{kind: nle_action, max_depth: 1}, {kind: tool, name: read, max_depth: 2}]\n      function: check_nested_admission');
    if (speculativeFirst) definition = definition.replace('launch: eager', 'launch: lazy')
        .replace('dispose: promote_or_discard', 'dispose: {}');
    if (nested || selective) definition = definition.replace('effect: block', 'effect: allow');
    if (mode === 'part' || mode === 'full') {
        definition = definition.replace('effect: block', 'effect: {}');
    }
    fs.writeFileSync(root+'/policy/policy.yaml',definition);
    for (const path of ['decisions.py']) {
        const original = fs.readFileSync(new URL(path, policyDir), 'utf8');
        let source=original;
        if(speculativeFirst&&path==='decisions.py') {
            if (!nested) source += `

def dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    out = {}
    for c in candidates:
        if c.match.verdict == ap.MatchVerdict.COMPATIBLE and not c.yielded and c.candidate.full_acceptance_eligible:
            out[c.branch_id] = ap.Promote()
        elif not c.is_finished and (c.match.details or {}).get('waiting'):
            out[c.branch_id] = ap.Wait()
        else:
            out[c.branch_id] = ap.Discard()
    return ap.Dispose(out)
`;
            source = source.replace(
                'def match_proposal(proposal: ap.ProposalView, evidence: Any, policy_config: dict[str, Any]) -> ap.Match:',
                'def match_proposal(proposal: ap.ProposalView, candidate: ap.CandidateFacts, candidate_results: list[ap.ToolRecord], operation_id: str, evidence: Any, policy_config: dict[str, Any]) -> ap.Match:',
            );
            source = source.replace(
                '    if evidence is None:\n        return ap.Match.incompatible()',
                '    if not evidence:\n        return ap.Match.compatible(salvageable_results=[ap.DeliveredResult(id=r.action_id, notification="ok") for r in candidate_results if r.action_id]) if operation_id == "first-tool" and proposal.payload == "moved" else ap.Match.incompatible()',
            );
            if (mode==='part' || mode==='full') {
                source += `

def effect(effect: ap.EffectAction) -> ap.Effect:
    command = effect.arguments.get('command')
    return ap.Effect.block() if command == 'echo after promote' else ap.Effect.allow()
`;
                source = source.replace(
                    '    if not evidence:',
                    `    if operation_id == 'first-tool' and proposal.payload == 'moved':
        done = any(r.action_id == 'part-report' for r in candidate_results)
        return ap.Match.compatible(salvageable_results=[ap.DeliveredResult(id=r.action_id, notification="moved") for r in candidate_results if r.action_id]) if done else ap.Match.incompatible({'waiting': True})
    if not evidence:`,
                );
                if (mode==='part') source = source.replace(
                    'out[c.branch_id] = ap.Promote()',
                    `out[c.branch_id] = ap.Salvage(results=[ap.DeliveredResult(id="part-report", files=[next(r.output_text.strip() for r in c.candidate_results if r.action_id == "part-report") + "/part-report.txt"], notification="moved")])`,
                );
            }
            if (nested) {
                source = source.replace(/^def (predict|match_proposal|dispose)\(/gm, 'def unused_$1(');
                source += `

def check_nested_admission(op: ap.AdmitOp, branch: ap.BranchView) -> bool:
    return op.kind == 'nle_action' or branch.is_candidate

def predict(chance: ap.ChanceInfo) -> ap.PredictBatch:
    payload = 'nested guess' if chance.tool_name == 'read' else 'moved'
    return ap.PredictBatch([ap.Proposal(payload=payload)])

def match_proposal(candidate: ap.CandidateFacts, candidate_results: list[ap.ToolRecord], operation_id: str) -> ap.Match:
    idx = (candidate.branch.execution_position or {}).get('transcript_index', 0)
    salvage = [ap.DeliveredResult(id=r.action_id, notification='nested part delivered') for r in candidate_results if r.action_id]
    if operation_id == 'first-tool':
        if idx < 7:
            return ap.Match.incompatible({'waiting': True})
        return ap.Match.${outerAccepts ? 'compatible' : 'incompatible'}(salvageable_results=salvage)
    if idx < 9:
        return ap.Match.incompatible({'waiting': True})
    return ap.Match.compatible(salvageable_results=salvage)

def dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    out = {}
    for c in candidates:
        if not c.is_finished and (c.match.details or {}).get('waiting'):
            out[c.branch_id] = ap.Wait()
        elif c.match.verdict != ap.MatchVerdict.COMPATIBLE:
            out[c.branch_id] = ap.Discard()
        elif c.operation_id != 'first-tool' and ${innerFull ? 'False' : 'True'}:
            directory = next(r.output_text.strip() for r in c.candidate_results if r.action_id == 'inner-write')
            out[c.branch_id] = ap.Salvage(results=[ap.DeliveredResult(id='inner-write', files=[directory + '/nested-report.txt'], notification='nested part delivered')])
        else:
            out[c.branch_id] = ap.Promote()
    return ap.Dispose(out)
`;
            }
            if(selective) {
                source = source.replace(
                    '    if not evidence:',
                    `    if (candidate.branch.execution_position or {}).get("transcript_index", 0) < 8:\n        return ap.Match.incompatible({'waiting': True})\n    if not evidence:`,
                );
                source = source.replace(
                    'out[c.branch_id] = ap.Promote()',
                    `out[c.branch_id] = ap.Salvage(results=[ap.DeliveredResult(id="candidate-files", files=[next(r.output_text.strip() for r in c.candidate_results if r.action_id == "candidate-files") + "/report.txt"], notification="selected report")])`,
                );
            }
        }
        fs.mkdirSync(root+'/policy/'+path.split('/').slice(0,-1).join('/'),{recursive:true});
        fs.writeFileSync(root+'/policy/'+path,source);
    }
    let requests=0;
    fake=await fakeOpenAI(async (_messages,request)=>{
            fs.appendFileSync(root+'/requests.jsonl',JSON.stringify(request)+'\n');
            const number=++requests;
            const steps=request.messages.filter(m=>m.role==='tool').length;
            const toolCall=(id,name,args)=>({tool_calls:[{index:0,id,type:'function',function:{name,arguments:JSON.stringify(args)}}]});
            const toolMessages=request.messages.filter(m=>m.role==='tool');
            const predicted=toolMessages.some(message=>message.tool_call_id==='first-tool'&&message.content==='moved');
            let delta;
            if (nested) {
                delta = steps === 0 ? toolCall('first-tool','nle_action',{action:4})
                    : predicted && steps === 1 ? toolCall('inner-tool','read',{path:'input.txt'})
                    : toolMessages.some(message=>message.tool_call_id==='inner-tool'&&message.content==='nested guess') && steps === 2
                        ? toolCall('inner-write','bash',{command:"printf 'nested report' > nested-report.txt; pwd"})
                        : {content:'parent completed'};
            } else if((mode==='part' || mode==='full') && predicted) {
                delta=steps===1 ? toolCall('part-report','bash',{command:"printf 'part report' > part-report.txt; pwd"})
                    : mode==='full' && steps===2 ? toolCall('after-promote','bash',{command:'echo after promote'})
                    : {content:'candidate report complete'};
            } else if(selective) {
                const shell=(id, command)=>toolCall(id,'bash',{command});
                if(steps===0) delta=shell('authority-files', `printf 'authority draft' > draft.txt; (while [ ! -e '${root}/stop-writer' ]; do if [ -e '${root}/candidate-wrote' ] && [ ! -e '${root}/conflict-ready' ]; then printf 'authority conflict' > conflict.txt; touch '${root}/conflict-ready'; fi; printf x >> '${root}/heartbeat'; sleep 0.02; done) >/dev/null 2>&1 &`);
                else if(steps===1) delta=toolCall('first-tool','nle_action',{action:4});
                else if(predicted&&steps===2) delta=shell('candidate-files', `printf 'report' > report.txt; printf 'candidate draft' > draft.txt; printf 'candidate conflict' > conflict.txt; touch '${root}/candidate-wrote'; while [ ! -e '${root}/conflict-ready' ]; do sleep 0.02; done; pwd`);
                else delta={content:'local fixture completed'};
            } else {
                const first=speculativeFirst?steps<2:multistep?steps<5:number===1;
                delta=first?toolCall(steps===0?'first-tool':`step-${steps+1}-${number}`,'nle_action',{action:4}):{content:'local fixture completed'};
            }
            if (nested && steps === 1) await delay(1200);
            else if(selective&&predicted&&steps===3) await new Promise(resolve=>{finishCandidateInference=resolve});
            else if(multistep&&!speculativeFirst) await delay(1600);
            return delta;
    },{models:['fixture']});
    writeModels(root+'/models.json',fake.port,{models:['fixture']});
    const filesystem=speculativeFirst
        ?{passthrough_rw:[root]}
        :undefined;
    writeNleRuntime(root+'/runtime.toml', {python:project+'/../.venv-nle/bin/python',bridge:project+'/examples/nle-runtime-bridge.py',guidebook:project+'/examples/nle/Guidebook.txt',seed:7,action_delay_seconds:1,env_id:'NetHackScore-v0'}, filesystem);
    const api=controlApi();
    const argv=[root,piRoot,root+'/policy/policy.yaml','--web',api.address,'--model','fixture/fixture','--models',root+'/models.json','--thinking','off'];
    const p=spawnControl(testBinary,argv,{env:{...process.env,ASCOUT_RUNTIME_CONFIG:root+'/runtime.toml',PI_CODING_AGENT_DIR:root+'/pi'},stdio:['ignore','pipe','pipe']});
    const post=({action,...fields})=>api.post(action,fields);
    control=manageControl(p,api);
    const events=()=>fs.existsSync(runPath(root, 'events.jsonl'))?fs.readFileSync(runPath(root, 'events.jsonl'),'utf8').split('\n').slice(0,-1).filter(Boolean).map(JSON.parse):[];
    const wait=(predicate,label)=>waitFor(()=>{if(fake.errors.length)throw fake.errors[0];assert.equal(p.exitCode,null,control.logs());return predicate()},label,30000);
    await wait(()=>events().some(e=>e.message==='branch_ready'),'Agent ready');
    const policyRecord = JSON.parse(fs.readFileSync(runPath(root, 'policy.json')));
    assert.deepEqual(policyRecord.parameters.select, {max_active_candidates: 4, order: 'fifo'});
    assert.deepEqual(policyRecord.parameters['movement/predict'].enum_values, ['moved', 'blocked']);
    if (nested) fs.writeFileSync(runPath(root,'workspace/input.txt'),'real nested outcome');
    assert.equal((await post({action:'prompt',prompt:'Execute one west nle_action, then finish.'})).status,202);
    if (nested) {
        await wait(()=>events().some(e=>e.operation==='promote'&&e.status==='applied'),'inner acceptance');
        const rows = events();
        const applied = rows.findIndex(e=>e.operation==='promote'&&e.status==='applied');
        const outer = rows.find(e=>e.message==='branch_started'&&e.branch_id!=='authority').branch_id;
        const inner = rows[applied].branch_id;
        const transfers = events=>events.filter(e=>e.event?.payload?.operation?.operation==='accept_environment').map(e=>e.event);
        const [local] = transfers(rows.slice(0, applied));
        assert.equal(transfers(rows.slice(0, applied)).length, 1);
        assert.ok(!rows.slice(0, applied).some(e=>e.observation?.event==='authority_changed'&&e.observation.branch_id!=='authority'));
        assert.ok(!fs.existsSync(runPath(root,'workspace/nested-report.txt')), 'inner transfer stays in the speculative environment');
        if (!innerFull) {
            await wait(()=>fs.readFileSync(root+'/requests.jsonl','utf8').includes('"tool_call_id":"inner-write"'),'part input delivered to B');
            const requests = fs.readFileSync(root+'/requests.jsonl','utf8').trim().split('\n').map(JSON.parse);
            assert.ok(requests.some(request=>request.messages.some(message=>message.tool_call_id==='first-tool'&&message.content==='moved') && request.messages.some(message=>message.role==='tool'&&message.tool_call_id==='inner-write')));
        }
        await wait(()=>events().some(e=>e.message==='task_completed'),'nested task completion');
        const done=once(p,'exit');
        assert.equal((await post({action:'shutdown'})).status,202);
        await done;
        assert.equal(p.exitCode,0);
        const finalTree=JSON.parse(fs.readFileSync(runPath(root,'final-tree.json'),'utf8'));
        const continuation=innerFull ? inner : outer;
        assert.equal(finalTree.authority_branch_id, outerAccepts ? continuation : 'authority');
        const allTransfers=transfers(events());
        assert.equal(allTransfers.length, outerAccepts ? 2 : 1);
        const binding = id => finalTree.branches[id]?.environment_id ?? events().find(e=>e.branch?.branch_id===id)?.branch.environment_id;
        const outerEnvironment=outerAccepts ? allTransfers[1].payload.operation.source_environment_id : binding(continuation);
        assert.equal(local.environment_id, outerEnvironment);
        assert.equal(local.payload.operation.source_environment_id, binding(innerFull ? outer : inner));
        const report = runPath(root,'workspace/nested-report.txt');
        if (outerAccepts) {
            assert.equal(finalTree.branches[continuation].environment_id, allTransfers[1].environment_id);
            assert.equal(fs.readFileSync(report,'utf8'), 'nested report');
        } else {
            assert.ok(!fs.existsSync(report), 'outer rejection discards locally accepted files');
        }
        return;
    }
    if(selective) {
        await wait(()=>finishCandidateInference,'candidate inference reached fake model');
        await wait(()=>events().some(e=>e.event?.payload?.operation?.operation==='suspend_environment'),'authority suspension');
        await wait(()=>events().filter(e=>e.operation==='prepare_acceptance'&&e.status==='started').length===2,'candidate drain started');
        const heartbeat=fs.statSync(root+'/heartbeat').size;
        await new Promise(r=>setTimeout(r,150));
        assert.equal(fs.statSync(root+'/heartbeat').size,heartbeat,'AuB writer frozen while inference is held');
        assert.equal(events().filter(e=>e.operation==='prepare_acceptance'&&e.status==='applied').length,1);
        assert.ok(!events().some(e=>e.event?.payload?.operation?.operation==='accept_environment'));
        finishCandidateInference();
        await wait(()=>events().some(e=>e.operation==='cancel_acceptance'&&e.status==='applied'),'acceptance release');
        await wait(()=>fs.statSync(root+'/heartbeat').size>heartbeat,'authority writer resumed');
        fs.writeFileSync(root+'/stop-writer','');
    }
    await wait(()=>events().some(e=>e.message==='task_completed'),'task completion');
    const rows=events(),started=rows.filter(e=>e.message==='action_started'),finished=rows.filter(e=>e.message==='action_finished');
    assert.ok(started.some(e=>e.action_kind==='model_inference'&&e.branch_id==='authority'));
    assert.ok(finished.some(e=>e.action_kind==='model_inference'&&e.status==='succeeded'));
    const tool=finished.find(e=>e.action_id==='first-tool'&&e.action_kind==='tool_execution');
    if(mode!=='full') {
        assert.equal(tool?.status,'succeeded');
        assert.match(tool.result.payload,/position=\(25,5\).*\nmap:/s,'tool received the real west-step public observation, not its predicted label');
        assert.equal(tool.evidence.is_error,false);
    }
    assert.ok(rows.some(e=>e.message==='before_action_request'&&e.action_kind==='tool_execution'&&e.admit));
    assert.equal(rows.find(e=>e.message==='task_completed').status,'succeeded');
    let acceptanceBinding;
    if(speculativeFirst) {
        const accepted=rows.find(e=>e.message==='command_result'&&e.operation==='promote'&&e.status==='applied');
        assert.ok(accepted,'Policy acceptance must reach the Agent');
        const receipt=rows.find(e=>e.disposition===(mode==='full'?'Promote':'Salvage'));
        assert.equal(receipt?.branch_id,accepted.branch_id);
        const transfer=rows.find(e=>e.event?.payload?.operation?.operation==='accept_environment')?.event;
        assert.ok(transfer,'acceptance uses the normal Runtime operation');
        acceptanceBinding={
            continuation:mode==='full'?accepted.branch_id:'authority',
            target:transfer.environment_id,
            source:transfer.payload.operation.source_environment_id,
        };
        const requests=fs.readFileSync(root+'/requests.jsonl','utf8');
        if(selective) {
            assert.match(requests,/"tool_call_id":"candidate-files"/);
            assert.doesNotMatch(requests,/rejected conflict/);
            assert.deepEqual(receipt.outcome,{part_results:{results:['candidate-files']}});
            for(const [file, content] of Object.entries({'report.txt':'report','draft.txt':'authority draft','conflict.txt':'authority conflict'})) {
                assert.equal(fs.readFileSync(runPath(root,`workspace/${file}`),'utf8'),content);
            }
        } else if(mode==='part') {
            assert.match(requests,/"tool_call_id":"part-report"/);
            assert.equal(fs.readFileSync(runPath(root,'workspace/part-report.txt'),'utf8'),'part report');
            assert.ok(!rows.some(e=>e.observation?.event==='authority_changed'&&e.observation.branch_id===accepted.branch_id));
        } else {
            assert.ok(started.some(e=>e.branch_id===accepted.branch_id&&e.t_ms>=accepted.t_ms),'winner continues after commit');
        }
    } else if(multistep){
        const promotions=rows.filter(e=>e.message==='command_result'&&e.operation==='promote'&&e.status==='applied');
        assert.ok(promotions.length,'the result hold preserves the parent boundary during validation');
        assert.equal(rows.find(e=>e.message==='task_completed').branch_id,promotions.at(-1).branch_id);
        for (const promotion of promotions) {
            const disposition = rows.find(e => e.branch_id === promotion.branch_id && e.disposition === 'Promote');
            assert.equal(disposition?.outcome, 'full');
            if (disposition.full === true) assert.ok(rows.some(e=>e.operation==='prepare_acceptance'&&e.status==='applied'));
        }
        assert.ok(!started.some(e=>e.branch_id==='authority'&&e.action_kind==='model_inference'
            && e.timestamp_ms>tool.timestamp_ms),'the old parent starts no inference after the tool result');
        const winners = new Set(promotions.map(e => e.branch_id));
        assert.ok(finished.some(e=>winners.has(e.branch_id)&&e.action_kind==='tool_execution'
            && e.status==='succeeded'),'a promoted branch executed a follow-up tool');
        const entries=fs.readFileSync(nativeSessionPath(root),'utf8').trim().split('\n').map(JSON.parse);
        assert.ok(entries.some(e=>e.message?.role==='assistant'&&e.message.stopReason==='stop'&&e.message.content.some(p=>p.text==='local fixture completed')),'native session persists the complete final reply');
    }
    const done=once(p,'exit');assert.equal((await post({action:'shutdown'})).status,202);await done;
    assert.equal(p.exitCode,0);
    if(acceptanceBinding) {
        const finalTree=JSON.parse(fs.readFileSync(runPath(root,'final-tree.json'),'utf8'));
        assert.equal(finalTree.authority_branch_id,acceptanceBinding.continuation);
        assert.equal(finalTree.branches[acceptanceBinding.continuation].environment_id,acceptanceBinding.target);
        if(mode==='full') {
            assert.equal(finalTree.branches.authority.environment_id,acceptanceBinding.source);
        }
    }
});
