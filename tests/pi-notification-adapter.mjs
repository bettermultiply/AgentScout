import {piAdapter, runtimeTool} from './pi-adapter-fixture.mjs';
import {writeExecution} from '../instrumentation/core/execution-wire.ts';
import { test } from 'node:test';
import assert from 'node:assert/strict';
import {writeFile, readFile} from 'node:fs/promises';
import { join } from 'node:path';
import {piRoot} from './control-plane-fixture.mjs';

test('partial delivery notification reaches a parked model as an LLM message', {timeout: 15000}, async t => {
    const notification = 'Partial result from candidate';
    const adapter = await piAdapter(t, () => `
import assert from 'node:assert/strict';
import {convertToLlm} from '${piRoot}/packages/coding-agent/src/core/messages.ts';
import {estimateMessageTokens} from '${piRoot}/packages/ai/src/utils/estimate.ts';
async function createFixtureSession({sessionManager}) {
    const controller = new AbortController();
    const agent = {state: {messages: sessionManager.buildSessionContext().messages}};
    const session = {
        agent, sessionManager,
        get messages() { return agent.state.messages; },
        async bindExtensions() {}, subscribe() {}, dispose() {},
        async abort() { controller.abort(); },
        async prompt(content) {
            const user = {role: 'user', content, timestamp: Date.now()};
            sessionManager.appendMessage(user);
            agent.state.messages.push(user);
            const context = {messages: convertToLlm(agent.state.messages), response: {stopReason: 'stop'}};
            const stream = await agent.streamFunction({provider: 'fixture', id: 'fixture'}, context, {signal: controller.signal});
            for (const message of context.messages) estimateMessageTokens(message);
            const [notice] = agent.state.messages.filter(message => message.role === 'custom');
            assert.equal(notice?.content, ${JSON.stringify(notification)});
            assert.deepEqual(context.messages, convertToLlm(agent.state.messages));
            await stream.result();
        },
    };
    return {session};
}
`);
    const {root, send, wait, end, exited} = adapter;
    const branch = {branch_id: 'authority'};
    await wait(m => m.message === 'agent_ready');
    send({...branch, command: 'local_policy', policy_digest: 'fixture', rules: [{
        name: 'model', admit: {include: [{kind: 'model_inference'}], exclude: []},
        extent: {check_before_action: false, stop_at: null},
    }]});
    send({...branch, command: 'start_branch', role: 'authority', workspace: root, prompt: 'Run fixture'});
    const request = await wait(m => m.message === 'before_action_request' && m.action_kind === 'model_inference');
    send({...branch, command: 'resolve_pending', command_id: 'partial', generation: 1, operation_id: request.action_id,
        outcome: {phase: 'notify', results: [{id: 'candidate-result', notification}]}});
    await wait(m => m.message === 'transcript' && m.entry.role === 'custom' && m.entry.content === notification);
    send({...branch, command: 'resolve_pending', command_id: 'execute', generation: 1, operation_id: request.action_id,
        outcome: {phase: 'execute'}});
    const outcome = await wait(m => ['turn_completed', 'branch_failed'].includes(m.message));
    assert.equal(outcome.message, 'turn_completed', outcome.reason);
    end();
    assert.deepEqual(await exited, {code: 0, signal: null}, adapter.stderr());
    const entries = (await readFile(join(root, 'session.jsonl'), 'utf8')).trim().split('\n').map(JSON.parse);
    assert.deepEqual(entries.filter(entry => entry.type === 'custom_message').map(entry => entry.content), [notification]);
});
for(const mode of ['cleanup','eof','abort','turn_end','default','write_cleanup','write_eof','idle_write_cleanup','idle_write_eof']) {
test(`notification through main.ts: ${mode}`,{timeout:15000},async t=>{
    const failed=mode.includes('write'),idle=mode==='default'||mode.startsWith('idle_');
    let toolSocket;
    const adapter = await piAdapter(t, root => `
import {appendFileSync,existsSync} from 'node:fs';
async function createFixtureSession(options){
 const manager=options.sessionManager,controller=new AbortController();let subscriber=()=>{},running,queued=[];
 const audit=value=>appendFileSync(${JSON.stringify(join(root,'audit.jsonl'))},JSON.stringify(value)+'\\n');
 const persist=manager._persist.bind(manager);
 manager._persist=entry=>{if(entry.type==='custom_message'&&existsSync(${JSON.stringify(join(root,'fail'))}))throw Error('injected notification write failure');return persist(entry)};
 const append=message=>{manager.appendCustomMessageEntry(message.customType,message.content,message.display,message.details);session.messages=manager.buildSessionContext().messages;subscriber({type:'message_end',message:{role:'custom',...message}})};
 const flush=()=>{const pending=queued;queued=[];for(const message of pending)append(message)};
 const session={agent:{},sessionManager:manager,messages:manager.buildSessionContext().messages,async bindExtensions(){},
 subscribe(fn){subscriber=fn},dispose(){audit('dispose')},async waitForIdle(){await running},
 async abort(){audit('abort');controller.abort();await running},
 async sendCustomMessage(message,options){audit({send:message,options});if(running)queued.push(message);else append(message)},
 async prompt(){audit('model');running=(async()=>{
  const toolCall={id:'op',name:'runtime_tool'};
  const message={role:'assistant',content:[{type:'toolCall',...toolCall}],stopReason:'toolUse',model:'fixture',usage:{}};
  const stream=await streamMessage(session,message,controller.signal);
  subscriber({type:'message_start',message});session.messages.push(message);manager.appendMessage(message);subscriber({type:'message_end',message});await stream.result();
  await session.agent.beforeToolCall({toolCall,args:{}},controller.signal);
   try {const result=await options.customTools.find(t=>t.name==='runtime_tool').execute('op',{},controller.signal);await session.agent.afterToolCall({toolCall,result,isError:false});
   const message={role:'toolResult',toolCallId:'op',toolName:'runtime_tool',content:result.content};session.messages.push(message);manager.appendMessage(message);subscriber({type:'message_end',message});
  }catch(error){if(!controller.signal.aborted)throw error}
  flush();
 })();try{await running}finally{running=undefined}},
 };return {session};
}
`, {tools: [runtimeTool], execution(request, socket) {
        if (request.command === 'execute') { toolSocket = socket; socket.write(JSON.stringify({event:'accepted'})+'\n'); }
        else {
            if (request.command === 'cancel' && toolSocket) { toolSocket.end(JSON.stringify({event:'terminal',status:'cancelled'})+'\n'); toolSocket = undefined; }
            socket.end(JSON.stringify({event:request.command==='confirm'?'confirmed':'terminal',status:'cancelled',generation:1})+'\n');
        }
    }});
    const {root, messages, exited, end, wait, send} = adapter;
    const result=(id,status)=>wait(m=>m.message==='command_result'&&m.command_id===id&&m.status===status);
    await wait(m=>m.message==='agent_ready');
    send({command:'start_branch',branch_id:'authority',role:'authority',workspace:root,prompt:idle?'':'run',execution_access:{transport:'unix-json-lines',address:join(root,'execution.sock'),environment_id:'environment'}});
    await wait(m=>m.message==='branch_ready');
    if(!idle)await wait(m=>m.message==='action_started'&&m.action_kind==='tool_execution');
    const command={command:'promote',branch_id:'authority',command_id:'promote-notice',generation:1,...(mode==='default'?{}:{notification:'real authoritative result'})};
    if(failed)await writeFile(join(root,'fail'),'fail');
    const retransmit=failed||mode==='turn_end';
    send(command);
    if(retransmit)send(command);
    await result(command.command_id,'applied');
    if(retransmit){
        // Wait for both ACKs before checking the effect of retransmission.
        send({command:'resolve_pending',branch_id:'authority',command_id:'barrier',generation:1});await result('barrier','applied');
        assert.equal(messages.filter(m=>m.message==='command_result'&&m.command_id===command.command_id&&m.status==='applied').length,2);
    }
    const auditRows=async()=>(await readFile(join(root,'audit.jsonl'),'utf8').catch(()=>'' )).trim().split('\n').filter(Boolean).map(JSON.parse);
    const beforeStop=await auditRows();
    assert.ok(!beforeStop.includes('abort'),'Promote must not abort inference');
    if(failed)assert.equal(beforeStop.filter(e=>e.send).length,1,'retransmission does not retry a failed write');
    if(mode!=='default')assert.equal(messages.filter(m=>m.message==='transcript'&&m.entry.role==='custom').length,0,'queued is not delivered');
    if(mode==='turn_end'){
        const stdout=Buffer.from(JSON.stringify({result:'real'}));
        await writeExecution(toolSocket,{event:'terminal',status:'succeeded',body_kind:'business_output',stdout_length:stdout.length,exit_code:0},[stdout]);
        toolSocket.end();toolSocket=undefined;
        send({command:'resolve_pending',branch_id:'authority',command_id:'finish-tool',operation_id:'op',generation:1,outcome:'real'});await wait(m=>m.message==='turn_completed');
        send(command);send({command:'resolve_pending',branch_id:'authority',command_id:'after-delivery',generation:1});await result('after-delivery','applied');
        assert.equal(messages.filter(m=>m.message==='command_result'&&m.command_id===command.command_id&&m.status==='applied').length,3);
        send({...command,notification:'changed payload'});send({command:'resolve_pending',branch_id:'authority',command_id:'after-conflict',generation:1});await result('after-conflict','applied');
        assert.ok(messages.some(m=>m.message==='branch_failed'&&m.reason==='Command id reused with different payload'));
    }
    if(mode==='abort'){send({command:'abort',branch_id:'authority'});send({command:'resolve_pending',branch_id:'authority',command_id:'after-abort',generation:1});await result('after-abort','applied')}
    if(!mode.endsWith('eof')){
        send({command:'cleanup',branch_id:'authority',command_id:'cleanup',generation:1});await result('cleanup',failed?'failed':'applied');
        if(failed)assert.ok(!messages.some(m=>['branch_released','agent_session_released'].includes(m.message)));
    }
    end();const exit=await exited;
    assert.deepEqual(exit,{code:failed?1:0,signal:null},adapter.stderr());
    const records=(await readFile(join(root,'session.jsonl'),'utf8')).trim().split('\n').map(JSON.parse);
    const notices=records.filter(e=>e.customType==='notification');
    assert.equal(notices.length,mode==='default'||failed?0:1);
    if(notices.length){assert.equal(notices[0].details.command_id,command.command_id);assert.equal(notices[0].content,command.notification);assert.equal(notices[0].display,false)}
    const transcripts=messages.filter(m=>m.message==='transcript'&&m.entry.role==='custom');
    assert.equal(transcripts.length,notices.length);
    if(notices.length)assert.equal(transcripts[0].session_entry_id,notices[0].id);
    assert.ok(messages.find(message=>message.message==='agent_ready')?.session?.file,'native session reference is reported');
    if(failed){
        assert.match(adapter.stderr(),/injected notification write failure/);
        assert.ok(messages.some(m=>m.message==='agent_failed'));
        assert.ok(!messages.some(m=>m.message==='agent_released'));
        if(mode.startsWith('idle_'))assert.ok(messages.some(m=>m.message==='adapter_capability_gap'&&m.capability==='notification'&&m.status==='failed'));
    }
    const audit=await auditRows();
    assert.equal(audit.filter(e=>e==='model').length,idle?0:1,'delivery and shutdown do not request another model turn');
    const sends=audit.filter(e=>e.send);
    if(!failed)assert.equal(sends.length,mode==='default'?0:1,'Promote sends once across delivery and retransmission');
    for(const event of sends)assert.deepEqual(event.options,{triggerTurn:false});
});
}
