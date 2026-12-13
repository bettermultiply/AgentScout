import {tempRoot} from './control-plane-fixture.mjs';
import {test} from 'node:test';
import assert from 'node:assert/strict';
import {createServer} from 'node:net';
import {rm} from 'node:fs/promises';
import {AscProxy} from '../instrumentation/core/asc-proxy.ts';
import {createToolEvidenceTracker} from '../instrumentation/core/tool-lifecycle.ts';
import {createInterposer} from '../instrumentation/core/interposer.ts';
import {createHost} from '../instrumentation/core/host.ts';
import {environmentTools} from '../instrumentation/pi/tools.ts';

import {executionMessages, writeExecution} from '../instrumentation/core/execution-wire.ts';

test('Agent host completes a Policy model request with a 128 KiB prompt', {timeout: 5000}, async t => {
    const root = tempRoot('asc-host-');
    const socketPath = root + '/control.sock';
    const prompt = 'é'.repeat(65536);
    const request = {request_id: 1, provider: 'fixture', model: 'policy', prompt, max_tokens: 1024, timeout_ms: 300000};
    const body = Buffer.from(JSON.stringify({kind: 'model_complete', payload: request}));
    const header = Buffer.alloc(4);
    header.writeUInt32BE(body.length);
    const replies = [];
    let client;
    const server = createServer(socket => {
        client = socket;
        let buffer = Buffer.alloc(0);
        socket.on('data', chunk => {
            buffer = Buffer.concat([buffer, chunk]);
            while (buffer.length >= 4) {
                const end = 4 + buffer.readUInt32BE(0);
                if (buffer.length < end) break;
                const reply = JSON.parse(buffer.subarray(4, end));
                buffer = buffer.subarray(end);
                if (reply.payload?.message === 'agent_ready') socket.write(Buffer.concat([header, body]));
                if (reply.kind === 'model_result') {
                    replies.push(reply.payload);
                    socket.end();
                }
            }
        });
    });
    await new Promise(resolve => server.listen(socketPath, resolve));
    t.after(async () => {
        client?.destroy();
        await new Promise(resolve => server.close(resolve));
        await rm(root, {recursive: true, force: true});
    });
    const host = createHost({socketPath, agentId: 'agent', taskId: 'task'});
    const status = await host.run({
        capabilities: {},
        async models() { return ['fixture/policy']; },
        async completeModel(received) { return {text: received.prompt === prompt ? 'ok' : 'unexpected prompt'}; },
        sessionReference() {},
        cancelPending() {},
        async abortSessions() {},
        branches() { return []; },
        close() {},
    });
    assert.equal(status, 0);
    assert.deepEqual(replies, [{request_id: 1, text: 'ok'}]);
});

test('static simulation binds on demand and adapter miss parks without executing the tool', {timeout: 5000}, async t => {
    const root = tempRoot('asc-sim-');
    const path = root + '/execution.sock';
    const requests = [], events = [];
    const server = createServer(socket => {
        void receive(socket, async request => {
            requests.push(request);
            if (request.tool === 'missing') await writeExecution(socket, {event: 'rejected', reason: 'no adapter'});
            else await writeExecution(socket, {event: 'terminal', simulation: {adapter_id: 'fixture', op_id: 'op-1', result: {value: 42}}});
            socket.end();
        });
    });
    await new Promise(resolve => server.listen(path, resolve));
    t.after(async () => {
        await new Promise(resolve => server.close(resolve));
        await rm(root, {recursive: true, force: true});
    });
    let bindings = 0;
    const proxy = new AscProxy(async branch => {
        bindings++;
        proxy.completeBinding(branch, {address: path, environment_id: 'env', transport: 'unix-json-lines'});
    });
    proxy.start('candidate', undefined, true);
    const hook = createInterposer({taskId: 'task', report: async event => { events.push(event); },
        simulate: p => proxy.simulateTool(p.branch, p.actionId, p.name, p.arguments, p.signal)});
    await hook.control({command: 'local_policy', branch_id: 'candidate', policy_digest: 'fixture', rules: [],
        effect: {tools: {get: 'simulate', missing: 'simulate'}, default: 'deny', custom: false}});
    const point = {branch: 'candidate', actionKind: 'tool_execution', actionId: 'action', name: 'get', arguments: {id: 7}, admit: false};
    assert.deepEqual(await hook.beforeAction(point), {kind: 'simulated', simulation: {adapter_id: 'fixture', op_id: 'op-1', result: {value: 42}}});
    assert.equal(bindings, 1);
    assert.equal(events.length, 0);
    const controller = new AbortController();
    const denied = hook.beforeAction({...point, name: 'missing', signal: controller.signal});
    const rejection = assert.rejects(denied, /test complete/);
    while (!hook.gate.has('candidate', 'effect_gate')) await new Promise(resolve => setImmediate(resolve));
    assert.equal(events[0].reason, 'effect_gate');
    assert.deepEqual(requests.map(request => request.command), ['simulate_tool', 'simulate_tool']);
    controller.abort(Error('test complete'));
    await rejection;
});

async function receive(socket, callback){
    for await(const {metadata,body} of executionMessages(socket)) {
        await callback(metadata,body);
        return;
    }
}

test('one complete tool operation retains identity and terminal cancellation',async t=>{
    const root=tempRoot('asc-proxy-'),requests=[],sockets=new Set();
    let writeAccepted;
    const accepted=new Promise(resolve=>writeAccepted=resolve);
    let writer;
    const server=createServer(socket=>{
        sockets.add(socket);socket.on('close',()=>sockets.delete(socket));
        receive(socket,(request,body)=>{
            requests.push(request);
            if(request.operation==='write_file'){
                assert.deepEqual(body,Buffer.from('data'));
                assert.ok(!Object.hasOwn(request.arguments,'bytes'));
            }
            if(request.command==='execute') {
                socket.write('{"event":"accepted"}\n');
                if(request.operation==='write_file'){writer=socket;writeAccepted();}
                else assert.fail('unexpected operation');
            }else if(request.command==='cancel') {
                const terminal='{"event":"terminal","status":"cancelled","reason":"writer stopped"}\n';
                writer.end(terminal);socket.end(terminal);
            }else socket.end('{"event":"confirmed"}\n');
        });
    });
    await new Promise(resolve=>server.listen(root+'/command.sock',resolve));
    t.after(async()=>{for(const socket of sockets)socket.destroy();await new Promise(resolve=>server.close(resolve));await rm(root,{recursive:true,force:true})});
    const proxy=new AscProxy();proxy.bind('branch',{transport:'unix-json-lines',address:root+'/command.sock',environment_id:'env'});
    const tool=environmentTools(proxy,'branch',()=>null,'task').find(tool=>tool.name==='write');
    const controller=new AbortController();
    const running=tool.execute('original-call',{path:'file',content:'data'},controller.signal);
    const rejected=assert.rejects(running,/writer stopped/);
    await accepted;controller.abort();await rejected;
    const executions=requests.filter(request=>request.command==='execute');
    assert.deepEqual(executions.map(request=>request.operation),['write_file']);
    assert.equal(executions[0].arguments.path,'file');
    assert.deepEqual(executions.map(request=>request.request_id),['req-1']);
    assert.ok(executions.every(request=>request.context.tool_call_id==='original-call'&&request.context.task_id==='task'));
    assert.equal(requests.find(request=>request.command==='cancel').operation_id,executions[0].operation_id);
    assert.equal(requests.filter(request=>request.command==='confirm').length,1);
});

test('immediate cancellation waits for acceptance and backend terminal before confirming',async t=>{
    const root=tempRoot('asc-proxy-'),path=root+'/command.sock';
    const events=[];let execution,finish;
    const terminal=new Promise(resolve=>{finish=resolve});
    const server=createServer(socket=>{
        receive(socket,request=>{
            events.push(request.command);
            assert.equal(request.environment_id,'environment');assert.equal('branch_id' in request,false);assert.equal(request.operation_id,'operation');
            if(request.command==='execute'){
                execution=socket;
                setImmediate(()=>socket.write('{"event":"accepted"}\n'));
            }else if(request.command==='cancel'){
                assert.ok(execution);
                finish(()=>{
                    const result='{"event":"terminal","status":"cancelled","reason":"backend stopped"}\n';
                    execution.end(result);socket.end(result);
                });
            }else socket.end('{"event":"confirmed"}\n');
        });
    });
    await new Promise(resolve=>server.listen(path,resolve));
    t.after(async()=>{await new Promise(resolve=>server.close(resolve));await rm(root,{recursive:true,force:true})});
    const proxy=new AscProxy();proxy.bind('branch',{transport:'unix-json-lines',address:path,environment_id:'environment'});
    const controller=new AbortController();let settled=false;
    const result=proxy.execute('branch','operation','tool',{}, {},controller.signal);
    const rejected=assert.rejects(result,/backend stopped/).then(()=>{settled=true});
    controller.abort();
    const stop=await terminal;
    assert.equal(settled,false);
    assert.deepEqual(events,['execute','cancel']);
    stop();await rejected;
    assert.deepEqual(events,['execute','cancel','confirm']);
});

test('control framing and execution output use independent ASC-Proxy connections',async t=>{
    const root=tempRoot('asc-proxy-');
    const sockets=new Set(),servers=[];
    t.after(async()=>{for(const socket of sockets)socket.destroy();await Promise.all(servers.map(server=>new Promise(resolve=>server.close(resolve))));await rm(root,{recursive:true,force:true})});
    const listen=async(name,handler)=>{const server=createServer(socket=>{sockets.add(socket);socket.on('close',()=>sockets.delete(socket));handler(socket)});servers.push(server);await new Promise(resolve=>server.listen(root+'/'+name,resolve));return root+'/'+name};
    let received;
    const control=await listen('control.sock',socket=>{
        socket.once('data',bytes=>{received=JSON.parse(bytes.subarray(4).toString());const value=Buffer.from(JSON.stringify({kind:'command',value:'continue'})),header=Buffer.alloc(4);header.writeUInt32BE(value.length);socket.write(header.subarray(0,2));socket.end(Buffer.concat([header.subarray(2),value]));});
    });
    let cancelled=false;
    const execution=await listen('execution.sock',socket=>receive(socket,async request=>{
        if(request.command==='execute'){
            const stdout=Buffer.from('{"result":"done"}');
            await writeExecution(socket,{event:'accepted'});
            await writeExecution(socket,{event:'output',value:'partial'});
            await writeExecution(socket,{event:'terminal',status:'succeeded',body_kind:'business_output',stdout_length:stdout.length,exit_code:0},[stdout]);
            socket.end();
        }
        else if(request.command==='cancel_environment'){cancelled=true;socket.end('{"event":"terminal","status":"cancelled"}\n')}
        else socket.end('{"event":"confirmed"}\n');
    }));
    const proxy=new AscProxy();await proxy.open(control);
    proxy.bind('branch',{transport:'unix-json-lines',address:execution,environment_id:'environment'});
    await proxy.send({kind:'message',value:'ready'});
    const messages=[];for await(const value of proxy.messages())messages.push(value);
    assert.deepEqual(received,{kind:'message',value:'ready'});assert.deepEqual(messages,[{kind:'command',value:'continue'}]);
    const output=[];assert.deepEqual(await proxy.execute('branch','operation','tool',{}, {},undefined,value=>output.push(value)),{result:'done'});
    assert.deepEqual(output,['partial']);await proxy.cancel('branch');assert.equal(cancelled,true);await proxy.close();
});

test('write result stays buffered until promotion and discard drops it', {timeout: 3000}, async t=>{
    const root = tempRoot('asc-proxy-held-');
    const address = root + '/execution.sock';
    const requests = [];
    const server = createServer(socket=>void receive(socket, async (request, body)=>{
        requests.push({request, body});
        if (request.command === 'confirm') {
            await writeExecution(socket, {event:'confirmed'});
        } else {
            await writeExecution(socket, {event:'accepted'});
            await writeExecution(socket, {event:'output', value:'done'});
            await writeExecution(socket, {event:'terminal', status:'succeeded', exit_code:0,
                effect_write_held:{rule_epoch:1, domain:'fs_write'}, action_writes:{paths:['/app/file'], truncated:false}});
        }
        socket.end();
    }));
    await new Promise(resolve=>server.listen(address, resolve));
    t.after(async ()=>{
        await new Promise(resolve=>server.close(resolve));
        await rm(root, {recursive:true, force:true});
    });
    const proxy = new AscProxy();
    for (const branch of ['winner', 'loser']) {
        proxy.bind(branch, {transport:'unix-json-lines', address, environment_id:branch});
        let output = [];
        const reported = new Promise(resolve=>{ proxy.effectReport = async event=>resolve(event); });
        const result = proxy.operation(branch, 'tool', 'exec', {command:'cat', input:Buffer.from([0,255,10])}, {},
            undefined, value=>output.push(value));
        const report = await reported;
        assert.equal(report.message, 'effect_write_held');
        assert.equal(report.rule_epoch, 1);
        assert.deepEqual(output, []);
        assert.equal(requests.at(-1).request.command, 'execute');
        if (branch === 'winner') {
            proxy.bind(branch, {transport:'unix-json-lines', address, environment_id:'receiving'});
            proxy.releaseWriteResults(branch, 1);
            assert.deepEqual(await result, {exit_code:0, action_writes:{paths:['/app/file'], truncated:false}});
            assert.deepEqual(output, ['done']);
        } else {
            proxy.unbind(branch);
            await assert.rejects(result, /cancelled/);
            assert.deepEqual(output, []);
        }
    }
    assert.deepEqual(requests.map(({request})=>[request.environment_id, request.command]), [
        ['winner', 'execute'], ['winner', 'confirm'], ['loser', 'execute'], ['loser', 'confirm'],
    ]);
    assert.deepEqual(requests[0].body, Buffer.from([0,255,10]));
});

test('branch drain follows an active-operation cancel rejection',async t=>{
    const root=tempRoot('asc-proxy-'),commands=[];let active;
    const server=createServer(socket=>receive(socket,request=>{
        commands.push(request.command);
        if(request.command==='execute'){active=socket;socket.write('{"event":"accepted"}\n');}
        else if(request.command==='cancel'){active.end('{"event":"rejected","reason":"cancelled during admission"}\n');socket.end('{"event":"rejected","reason":"operation already removed"}\n');}
        else if(request.command==='cancel_environment')socket.end('{"event":"terminal","status":"cancelled","generation":1}\n');
        else socket.end('{"event":"terminal","status":"cancelled"}\n');
    }));
    await new Promise(resolve=>server.listen(root+'/execution.sock',resolve));
    t.after(async()=>{await new Promise(resolve=>server.close(resolve));await rm(root,{recursive:true,force:true})});
    const proxy=new AscProxy();proxy.bind('branch',{transport:'unix-json-lines',address:root+'/execution.sock',environment_id:'environment'});
    const execution=proxy.execute('branch','operation','tool',{},{});
    const rejected=assert.rejects(execution,/cancelled during admission/);
    await proxy.cancel('branch');
    await rejected;
    assert.deepEqual(commands,['execute','cancel','cancel_environment']);
});


test('network terminal waits for a matching action resolution after promotion', {timeout: 5000}, async t => {
    const root = tempRoot('asc-net-hold-');
    const address = root + '/command.sock';
    const reports = new Map();
    const output = [];
    const terminals = new Map();
    const server = createServer(socket => receive(socket, async request => {
        if (request.command === 'confirm') {
            await writeExecution(socket, {event:'confirmed'});
        } else {
            await writeExecution(socket, {event:'accepted'});
            await writeExecution(socket, {event:'output', value:request.operation_id});
            await new Promise(resolve => terminals.set(request.operation_id, resolve));
            await writeExecution(socket, {event:'terminal', status:'succeeded', exit_code:0,
                effect_net_blocked:{domain:'net_access', rule_epoch:1}});
        }
        socket.end();
    }));
    await new Promise(resolve => server.listen(address, resolve));
    t.after(async () => {
        await new Promise(resolve => server.close(resolve));
        await rm(root, {recursive:true, force:true});
    });
    const proxy = new AscProxy();
    proxy.bind('branch', {transport:'unix-json-lines', address, environment_id:'env'});
    const reported = Promise.withResolvers();
    proxy.effectReport = async report => {
        reports.set(report.action_id, report);
        if (reports.size === 2) reported.resolve();
    };
    const run = id => proxy.execute('branch', id, '', {}, {}, undefined, value => output.push(value), 'exec');
    const first = run('first');
    const second = run('second');
    while (terminals.size !== 2) await new Promise(resolve => setImmediate(resolve));
    proxy.releaseWriteResults('branch', 1);
    for (const finish of terminals.values()) finish();
    await reported.promise;
    proxy.resolveActionEffect('branch', 'first', 1, {decision:'deliver'});
    proxy.resolveActionEffect('branch', 'second', 0, {decision:'deliver', override_output:{exit_code:7}});
    assert.deepEqual(await second, {exit_code:7});
    assert.deepEqual(output, []);
    proxy.resolveActionEffect('branch', 'first', 0, {decision:'discard'});
    await assert.rejects(first, /discarded/);
    assert.deepEqual(output, []);
});

test('tool evidence tracker merges action_reads dir_listings across operations', () => {
    const tracker = createToolEvidenceTracker();
    tracker.recordOperation(
        'cand-1', 'act-1', true,
        {paths: ['/workspace/out.txt'], truncated: false},
        undefined, true,
        {paths: ['/workspace/src/a.rs'], dir_listings: ['/workspace/src'], truncated: false},
    );
    tracker.recordOperation(
        'cand-1', 'act-1', false,
        undefined,
        undefined, true,
        {paths: ['/tmp/meta'], dir_listings: ['/tmp', '/workspace/src'], truncated: false},
    );
    const taken = tracker.take('cand-1', 'act-1');
    assert.deepEqual(taken?.evidence?.action_writes, {
        paths: ['/workspace/out.txt'],
        truncated: false,
    });
    assert.deepEqual(taken?.evidence?.action_reads, {
        paths: ['/tmp/meta', '/workspace/src/a.rs'],
        dir_listings: ['/tmp', '/workspace/src'],
        truncated: false,
    });
});
