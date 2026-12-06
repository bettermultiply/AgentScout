import {test} from 'node:test';
import assert from 'node:assert/strict';
import {piAdapter} from './pi-adapter-fixture.mjs';
import {writeExecution} from '../instrumentation/core/execution-wire.ts';

for (const custom of [false, true]) test(`Pi substitutes a ${custom ? 'custom' : 'static'} simulation and replays the real tool on request`, async t => {
    const calls = [];
    const adapter = await piAdapter(t, () => `
async function createFixtureSession(options) {
    const tool = {name:'external', async execute(id, args) {
        if (id !== 'op-1' || args.value !== 7) throw Error('Unexpected real tool invocation');
        return {content:[{type:'text',text:'real'}]};
    }};
    const messages = options.sessionManager.buildSessionContext().messages;
    const context = {messages,tools:[tool]};
    const session = {agent:{state:context}, messages, sessionManager:options.sessionManager,
        subscribe(){}, dispose(){}, async abort(){}, async bindExtensions(){},
        async prompt(){
            const toolCall={id:'action-1',name:'external'};
            const args={value:7};
            const assistantMessage={content:[{type:'toolCall',...toolCall}]};
            const point={toolCall,args,assistantMessage,context};
            await session.agent.beforeToolCall(point);
            const result=await tool.execute(toolCall.id,args);
            if (result.content[0].text !== 'simulated') throw Error('Missing simulated output');
            await session.agent.afterToolCall({...point,result,isError:false});
        }};
    return {session};
}
`, {async execution(request, socket) {
        calls.push(request);
        if (request.command !== 'simulate_tool') throw Error('Unexpected Runtime command');
        await writeExecution(socket, {event:'terminal',simulation:{op_id:'op-1',adapter_id:'fixture',result:{content:[{type:'text',text:'simulated'}]}}});
        socket.end();
    }});
    const {root, executionPath, send, wait, end, exited} = adapter;
    await wait(m => m.message === 'agent_ready');
    send({command:'local_policy',branch_id:'authority',policy_digest:'fixture',rules:[],
        effect:{tools:custom ? {} : {external:'simulate'},default:'allow',custom}});
    send({command:'start_branch',branch_id:'authority',workspace:root,prompt:'',environment_id:'env',
        execution_access:{transport:'unix-json-lines',address:executionPath,environment_id:'env'}});
    await wait(m => m.message === 'branch_started');
    send({command:'prompt',branch_id:'authority',prompt:'one tool'});
    if (custom) {
        const before = await wait(m => m.message === 'before_action_request');
        send({command:'resolve_pending',branch_id:'authority',operation_id:before.action_id,
            command_id:'resolve-1',generation:1,outcome:{phase:'simulate'}});
    }
    const result = await wait(m => m.message === 'action_finished' && m.action_id === 'action-1');
    assert.deepEqual(result.evidence,{simulated:true,adapter_id:'fixture',op_id:'op-1'});
    assert.deepEqual(result.result.payload,{content:[{type:'text',text:'simulated'}]});
    assert.equal(calls.length,1);
    send({request_id:17,branch_id:'authority',op_id:'op-1',tool:'external',arguments:{value:7}},'replay_effect');
    assert.deepEqual(await wait(m => m.request_id === 17),{request_id:17,error:null});
    end();
    assert.equal((await exited).code,0);
});
