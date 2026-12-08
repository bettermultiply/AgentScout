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

test('Pi reuses candidate result for a shared non-custom extension tool without re-executing it', async t => {
    const adapter = await piAdapter(t, () => `
let realExecutions = 0;
const sharedExtensionTool = {
    name: 'ext_search',
    parameters: {type: 'object', properties: {q: {type: 'string'}}},
    async execute(id, args) {
        realExecutions += 1;
        if (realExecutions > 1) throw Error('Authority re-executed reused extension tool: ' + id);
        return {content: [{type: 'text', text: 'result:' + args.q}], details: {hits: 1}};
    },
};
async function createFixtureSession(options) {
    const listeners = [];
    const emit = event => { for (const fn of listeners) fn(event); };
    const messages = options.sessionManager.buildSessionContext().messages;
    const context = {messages, tools: [sharedExtensionTool]};
    const session = {
        model: {api: 'fixture', provider: 'fixture', id: 'fixture'},
        agent: {state: context},
        get messages() { return context.messages; },
        sessionManager: options.sessionManager,
        subscribe(fn) { listeners.push(fn); },
        dispose() {},
        async abort() {},
        async bindExtensions() {},
        async continue() {},
        async prompt() {
            const assistant = {
                role: 'assistant', provider: 'fixture', model: 'fixture', stopReason: 'toolUse', timestamp: Date.now(),
                content: [{type: 'toolCall', id: 'auth-call-1', name: 'ext_search', arguments: {q: 'ascout'}}],
            };
            const stream = await streamMessage(session, assistant);
            await stream.result();
            options.sessionManager.appendMessage(assistant);
            context.messages = options.sessionManager.buildSessionContext().messages;
            emit({type: 'message_start', message: assistant});
            emit({type: 'message_end', message: assistant});
            const toolCall = assistant.content[0];
            const point = {toolCall, args: toolCall.arguments, assistantMessage: assistant, context};
            await session.agent.beforeToolCall(point);
            const result = await sharedExtensionTool.execute(toolCall.id, toolCall.arguments);
            await session.agent.afterToolCall({...point, result, isError: Boolean(result.isError)});
            const toolMsg = {role: 'toolResult', toolCallId: toolCall.id, toolName: toolCall.name,
                content: result.content, details: result.details, isError: Boolean(result.isError), timestamp: Date.now()};
            options.sessionManager.appendMessage(toolMsg);
            context.messages = options.sessionManager.buildSessionContext().messages;
            emit({type: 'message_end', message: toolMsg});
        },
    };
    return {session};
}
`, {execution: () => {}});
    const {root, executionPath, send, wait, end, exited} = adapter;
    await wait(m => m.message === 'agent_ready');
    send({
        command: 'local_policy', branch_id: 'authority', policy_digest: 'fixture',
        rules: [{
            name: 'predict',
            admit: {include: [{kind: 'model_inference'}], exclude: []},
            extent: {stop_at: null, check_before_action: false},
            effect: {tools: {}, default: 'allow', custom: false},
        }],
        effect: {tools: {}, default: 'allow', custom: false},
    });
    send({command: 'start_branch', branch_id: 'authority', workspace: root, prompt: '', environment_id: 'env-auth', execution_access: {transport: 'unix-json-lines', address: executionPath, environment_id: 'env-auth'}});
    await wait(m => m.message === 'branch_started');
    send({command: 'prompt', branch_id: 'authority', prompt: 'search ascout'});

    const modelBefore = await wait(m => m.message === 'before_action_request' && m.action_kind === 'model_inference');
    send({
        command: 'start_candidate', branch_id: 'cand-1', parent_branch_id: 'authority',
        operation_id: modelBefore.action_id, checkpoint: modelBefore.checkpoint,
        workspace: root, rule_name: 'predict', environment_id: 'env-cand', execution_access: {transport: 'unix-json-lines', address: executionPath, environment_id: 'env-cand'},
        prediction: {kind: 'predicted_tool_calls', tool_calls: [{name: 'ext_search', arguments: {q: 'ascout'}}]},
    });
    send({command: 'resolve_pending', branch_id: 'authority', operation_id: modelBefore.action_id,
        command_id: 'res-model', generation: 1, outcome: {phase: 'execute'}});

    const candToolDone = await wait(m => m.message === 'action_finished' && m.branch_id === 'cand-1' && m.action_kind === 'tool_execution');
    assert.equal(candToolDone.status, 'succeeded');
    assert.equal(candToolDone.result.content[0].text, 'result:ascout');

    await wait(m => m.message === 'action_finished' && m.branch_id === 'authority' && m.action_kind === 'model_inference');

    const reuseMapping = [{
        source_action_id: candToolDone.action_id,
        target_action_id: 'auth-call-1',
        model_action_id: modelBefore.action_id,
    }];
    send({command: 'prepare_acceptance', branch_id: 'cand-1', authority_branch_id: 'authority',
        part: true, reuse_tool_result: reuseMapping, target_suspended: false});
    send({command: 'prepare_acceptance', branch_id: 'cand-1', authority_branch_id: 'authority',
        part: true, reuse_tool_result: reuseMapping, target_suspended: true});
    send({command: 'promote', branch_id: 'cand-1', parent_branch_id: 'authority',
        part: true, reuse_tool_result: reuseMapping, results: [{id: candToolDone.action_id}]});
    send({command: 'cancel_acceptance', branch_id: 'authority'});
    send({command: 'resolve_pending', branch_id: 'authority', operation_id: modelBefore.action_id,
        command_id: 'res-arb', generation: 1, outcome: {phase: 'continue'}});

    const authToolDone = await wait(m => m.message === 'action_finished' && m.branch_id === 'authority' && m.action_id === 'auth-call-1');
    assert.equal(authToolDone.status, 'succeeded');
    assert.equal(authToolDone.result.content[0].text, 'result:ascout');
    assert.deepEqual(authToolDone.evidence, {reused_tool_result: true});

    end();
    assert.equal((await exited).code, 0);
});
