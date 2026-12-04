import assert from 'node:assert/strict';
import {test} from 'node:test';
import {piAdapter, runtimeTool} from './pi-adapter-fixture.mjs';

const image = {type:'image', mimeType:'image/png', data:'AA=='};
const text = value => ({type:'text', text:value});
for (const [name, prediction, expected] of [
    ['plain string', 'guess', {content:[text('guess')], isError:false}],
    ['native blocks', [text('see'), image], {content:[text('see'), image], isError:false}],
    ['native result', {role:'toolResult', toolCallId:'stale', toolName:'stale', content:[image], isError:true, timestamp:42, details:{source:'fixture'}},
        {content:[image], isError:true, timestamp:42, details:{source:'fixture'}}],
]) test(`Pi exposes normalized prediction: ${name}`, {timeout:10000}, async t => {
    let executed = false;
    const {root, executionPath, send, wait} = await piAdapter(t, () => `
export async function createAgentSession(options) {
    const manager = options.sessionManager;
    let subscriber;
    const session = {
        agent:{state:{messages:manager.buildSessionContext().messages}}, sessionManager:manager,
        get messages(){return session.agent.state.messages;}, subscribe(fn){subscriber=fn;},
        async bindExtensions(){}, dispose(){}, async abort(){}, async continue(){},
        async prompt(){
            const toolCall={type:'toolCall',id:'op',name:'runtime_tool',arguments:{}};
            const message={role:'assistant',content:[toolCall],stopReason:'toolUse',timestamp:1};
            session.messages.push(message); manager.appendMessage(message);
            subscriber({type:'message_end',message});
            await session.agent.beforeToolCall({toolCall,args:{}}, new AbortController().signal);
        },
    };
    return {session};
}
`, {tools:[runtimeTool], execution(_request, socket) {executed = true; socket.end();}});
    await wait(message => message.message === 'agent_connected');
    const execution_access = {transport:'unix-json-lines', address:executionPath, environment_id:'fixture'};
    send({command:'local_policy',branch_id:'authority',policy_digest:'fixture',effect:{tools:{},default:'allow',custom:false},rules:[{
        name:'fixture',admit:{include:[{kind:'runtime_tool'}],exclude:[]},
        extent:{check_before_action:false,stop_at:null},effect:{tools:{},default:'block',custom:false},
    }]});
    send({command:'start_branch',branch_id:'authority',workspace:root,prompt:'',execution_access});
    await wait(message => message.message === 'branch_started');
    send({command:'prompt',branch_id:'authority',prompt:'one tool call'});
    const {checkpoint} = await wait(message => message.message === 'before_action_request');
    send({command:'start_candidate',branch_id:'candidate',parent_branch_id:'authority',rule_name:'fixture',
        workspace:root,operation_id:'op',tool_name:'runtime_tool',prediction,checkpoint,execution_access});
    const {entry} = await wait(message => message.message === 'transcript' && message.branch_id === 'candidate' && message.entry?.role === 'toolResult');
    assert.equal(entry.toolCallId, 'op');
    assert.equal(entry.toolName, 'runtime_tool');
    for (const [key, value] of Object.entries(expected)) assert.deepEqual(entry[key], value, key);
    assert.equal(executed, false);
});
