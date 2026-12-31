import assert from 'node:assert/strict';
import { once } from 'node:events';
import { mkdtemp, rm, readFile, writeFile } from 'node:fs/promises';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { createHost } from '../core/host.ts';
import { SessionTree } from './session-tree.ts';
import { Notifications } from './notification.ts';

test('queued results and notifications append after the entire native tool batch', async t => {
    const dir = await mkdtemp(join(tmpdir(), 'ascout-delivery-'));
    t.after(() => rm(dir, {recursive: true, force: true}));
    const file = join(dir, 'session.jsonl');
    const header = {type:'session', id:'mock'};
    await writeFile(file, JSON.stringify(header) + '\n');
    const entries = [], messages = [];
    const append = (entry, message) => {
        entry.id = `entry-${entries.length}`;
        entry.parentId = entries.at(-1)?.id ?? null;
        entries.push(entry);
        messages.push(message);
        return entry.id;
    };
    const manager = {
        getEntries: () => entries,
        getHeader: () => header,
        getSessionFile: () => file,
        isPersisted: () => false,
        buildSessionContext: () => ({messages}),
        appendMessage: message => append({type:'message', message}, message),
        appendCustomMessageEntry: (customType, content, display, details) => {
            const message = {role:'custom', customType, content, display, details};
            return append({type:'custom_message', customType, content, display, details}, message);
        },
    };
    const session = {messages, sessionManager:manager};
    const nativeAssistant = {role:'assistant', content:['a', 'b'].map(id => ({type:'toolCall', id}))};
    manager.appendMessage(nativeAssistant);
    const notifications = new Notifications();
    const donorResult = {role:'toolResult', toolCallId:'c'};
    const queue = [{id:'c', source:'authority', commandId:'delivery', messages:[
        {role:'assistant', content:[{type:'toolCall', id:'c'}]}, donorResult,
    ]}];
    const command = {command_id:'notice', notification:'policy notification'};
    const enqueue = () => queue.push({commandId:command.command_id, notification:command.notification});
    await notifications.accept(session, command, enqueue);
    await notifications.accept(session, command, enqueue);
    assert.equal(queue.length, 2);
    assert.equal(SessionTree.appendPartialResults(session, queue), undefined);
    manager.appendMessage({role:'toolResult', toolCallId:'a'});
    assert.equal(SessionTree.appendPartialResults(session, queue), undefined);
    manager.appendMessage({role:'toolResult', toolCallId:'b'});
    const original = [...entries];
    const delivered = SessionTree.appendPartialResults(session, queue);
    assert.equal(delivered.length, 3);
    for (const [index, entry] of original.entries()) assert.equal(entries[index], entry);
    assert.equal(entries[3].parentId, original[2].id);
    assert.equal(messages[0], nativeAssistant);
    assert.equal(messages[4], donorResult);
    assert.equal(messages[5].content, command.notification);
    notifications.drain(session);
    const persisted = (await readFile(file, 'utf8')).trim().split('\n').map(JSON.parse);
    assert.deepEqual(persisted, [header, ...entries]);
});

test('replacement requires the live authority and keeps the winner native history', () => {
    const tree = new SessionTree({getEntries: () => []});
    tree.readOnlyUntilPrompt = true;
    tree.branches.set('winner', {manager: {getLeafId: () => 'winner-tail'}});
    tree.tails.set('winner', 'winner-tail');
    tree.captureRealTail = () => assert.fail('replacement must not splice in authority results');
    assert.throws(() => tree.accept('winner', 'retired-authority', true, true), /current Authority/);
    assert.equal(tree.authority, 'authority');
    tree.accept('winner', 'authority', true, true);
    assert.equal(tree.authority, 'winner');
    assert.equal(tree.tail('winner'), 'winner-tail');
    assert.equal(tree.accepted?.has('winner'), undefined);
});

test('host can discard an authority unbound by the Pi promotion handler', {timeout: 5000}, async t => {
    const dir = await mkdtemp(join(tmpdir(), 'ascout-replacement-'));
    t.after(() => rm(dir, {recursive:true, force:true}));
    const socketPath = join(dir, 'control');
    const server = createServer({allowHalfOpen:true}).listen(socketPath);
    await once(server, 'listening');
    const connected = once(server, 'connection');
    const host = createHost({socketPath, agentId:'pi', taskId:'test', serviceName:'test'});
    const handled = [];
    const running = host.run({
        models: async () => [], completeModel: async () => assert.fail('unexpected model call'),
        capabilities: {}, sessionReference: () => undefined,
        handle: async command => {
            handled.push(command.command);
            if (command.command === 'promote') host.ascProxy.unbind(command.parent_branch_id);
        },
        cancelPending() {}, abortSessions: async () => {}, branches: () => [],
        closeBranch: async () => {}, close() {},
    });
    const [socket] = await connected;
    const access = id => ({environment_id:id, transport:'unix-json-lines', address:join(dir, id)});
    try {
        for (const command of [
            {command:'start_branch', branch_id:'authority', execution_access:access('frozen')},
            {command:'start_candidate', branch_id:'winner', execution_access:access('winner')},
            {command:'promote', command_id:'promote', branch_id:'winner', parent_branch_id:'authority', replace:true},
            {command:'discard', command_id:'discard', branch_id:'authority'},
        ]) {
            const bytes = Buffer.from(JSON.stringify({kind:'command', payload:command}));
            const header = Buffer.alloc(4);
            header.writeUInt32BE(bytes.length);
            socket.write(Buffer.concat([header, bytes]));
        }
        let buffer = Buffer.alloc(0);
        const receipts = [];
        for await (const chunk of socket.iterator({destroyOnReturn:false})) {
            buffer = Buffer.concat([buffer, chunk]);
            while (buffer.length >= 4 && buffer.length >= 4 + buffer.readUInt32BE()) {
                const end = 4 + buffer.readUInt32BE();
                const {payload} = JSON.parse(buffer.subarray(4, end).toString());
                buffer = buffer.subarray(end);
                if (payload.command_id === 'discard') receipts.push(payload.status);
            }
            if (receipts.length === 3) break;
        }
        assert.deepEqual(receipts, ['accepted', 'started', 'applied']);
        assert.equal(host.ascProxy.environmentId('winner'), 'winner');
        assert.deepEqual(handled.slice(-2), ['promote', 'discard']);
    } finally {
        socket.end();
        await running;
        server.close();
    }
});

test('finishActions clears reportedActions so late tool completion cannot emit duplicate action_finished', {timeout: 5000}, async t => {
    const dir = await mkdtemp(join(tmpdir(), 'ascout-finish-actions-'));
    t.after(() => rm(dir, {recursive:true, force:true}));
    const socketPath = join(dir, 'control');
    const server = createServer({allowHalfOpen:true}).listen(socketPath);
    await once(server, 'listening');
    const connected = once(server, 'connection');
    const host = createHost({socketPath, agentId:'pi', taskId:'test', serviceName:'test'});
    let lateTakeResult;
    const running = host.run({
        models: async () => [], completeModel: async () => assert.fail('unexpected model call'),
        capabilities: {}, sessionReference: () => undefined,
        handle: async command => {
            if (command.command === 'discard') {
                await host.report({
                    message: 'action_started', task_id: 'test', branch_id: 'cand',
                    action_id: 'pred-cand-0', action_kind: 'tool_execution',
                    name: 'get_order_details', arguments: {}, timestamp_ms: Date.now(),
                });
                await host.finishActions('cand', 'cancelled');
                // Late tool completion must see takeReportedAction() === false.
                lateTakeResult = host.takeReportedAction('cand', 'pred-cand-0');
                if (lateTakeResult) {
                    await host.report({
                        message: 'action_finished', task_id: 'test', branch_id: 'cand',
                        action_id: 'pred-cand-0', action_kind: 'tool_execution',
                        status: 'succeeded', result: {}, timestamp_ms: Date.now(),
                    });
                }
            }
        },
        cancelPending() {}, abortSessions: async () => {}, branches: () => [],
        closeBranch: async () => {}, close() {},
    });
    const [socket] = await connected;
    try {
        const bytes = Buffer.from(JSON.stringify({
            kind: 'command', payload: {command: 'discard', command_id: 'disc-1', branch_id: 'cand'},
        }));
        const header = Buffer.alloc(4);
        header.writeUInt32BE(bytes.length);
        socket.write(Buffer.concat([header, bytes]));

        let buffer = Buffer.alloc(0);
        const finished = [];
        let applied = false;
        for await (const chunk of socket.iterator({destroyOnReturn:false})) {
            buffer = Buffer.concat([buffer, chunk]);
            while (buffer.length >= 4 && buffer.length >= 4 + buffer.readUInt32BE()) {
                const end = 4 + buffer.readUInt32BE();
                const {payload} = JSON.parse(buffer.subarray(4, end).toString());
                buffer = buffer.subarray(end);
                if (payload.message === 'action_finished' && payload.action_id === 'pred-cand-0') {
                    finished.push(payload.status);
                }
                if (payload.command_id === 'disc-1' && payload.status === 'applied') applied = true;
            }
            if (applied) break;
        }
        assert.equal(lateTakeResult, false);
        assert.deepEqual(finished, ['cancelled']);
    } finally {
        socket.end();
        await running;
        server.close();
    }
});
