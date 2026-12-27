import assert from 'node:assert/strict';
import { once } from 'node:events';
import { mkdtemp, rm, readFile } from 'node:fs/promises';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createHost } from '../core/host.ts';
import test from 'node:test';
import { SessionTree } from './session-tree.ts';
import { Notifications } from './notification.ts';

function sessionTree() {
    const root = { getEntries: () => [] };
    const tree = new SessionTree(root);
    tree.readOnlyUntilPrompt = true;
    const winner = { getLeafId: () => 'winner-tail' };
    tree.branches.set('winner', {manager: winner});
    tree.tails.set('winner', 'winner-tail');
    tree.inputs.set('winner', {parent: 'authority', pairedTail: 'candidate-result'});
    return tree;
}

test('insertion before a tool batch preserves immutable entries and remaps child checkpoints', async t => {
    const dir = await mkdtemp(join(tmpdir(), 'ascout-insertion-'));
    t.after(() => rm(dir, {recursive:true, force:true}));
    const file = join(dir, 'session.jsonl');
    const user = {id:'user', parentId:null, type:'message', message:{role:'user'}};
    const assistant = {id:'call', parentId:'user', type:'message', message:{role:'assistant'}};
    const result = {id:'result', parentId:'call', type:'message', message:{role:'toolResult', toolCallId:'edit'}};
    const entries = [user, assistant, result];
    const manager = {
        leaf:'result', getLeafId() { return this.leaf; },
        getEntries:() => entries, getEntry:id => entries.find(e => e.id === id),
        getHeader:() => ({type:'session'}), getSessionFile:() => file, isPersisted:() => false,
        constructor:{open:() => manager},
        branch(id) { this.leaf = id; }, resetLeaf() { this.leaf = null; },
        _appendEntry(e) { entries.push(e); this.leaf = e.id; },
    };
    const tree = new SessionTree(manager);
    const input = {parent:'authority', checkpoint:'call', operations:['edit'], source:manager};
    tree.inputs.set('child', input);
    const reported = new Set();
    const notifications = new Notifications();
    const session = {sessionManager:manager};
    const command = {command_id:'notice', notification:'before the edit'};
    const queue = [
        () => manager._appendEntry({id:'yield', type:'message', parentId:manager.getLeafId()}),
        () => manager._appendEntry({id:'deliver', type:'message', parentId:manager.getLeafId()}),
    ];
    await notifications.accept(session, command, () => queue.push(() => manager._appendEntry({
        id:'notice', type:'custom_message', customType:'notification', parentId:manager.getLeafId(),
        details:{command_id:command.command_id}, content:command.notification,
    })));
    await notifications.accept(session, command, () => assert.fail('queued twice'));
    const ids = tree.insertBefore('authority', 'call', reported, () => {
        for (const append of queue) append();
    });
    notifications.drain(session);
    await notifications.accept(session, command, () => assert.fail('persisted notice queued again'));
    assert.deepEqual(tree.nativePath(manager.getLeafId(), manager).map(e => e.id),
        ['user', 'yield', 'deliver', 'notice', ids.get('call'), ids.get('result')]);
    assert.equal(assistant.parentId, 'user');
    assert.equal(result.parentId, 'call');
    assert.deepEqual([...reported], [...ids.values()]);
    assert.equal(tree.tail('authority'), ids.get('result'));
    tree.captureRealTail(input, manager);
    assert.equal(input.realTail, ids.get('result'));
    tree.branches.set('authority', {manager});
    tree.settle();
    const persisted = (await readFile(file, 'utf8')).trim().split('\n').map(JSON.parse);
    assert.equal(persisted.at(-1).parentId, ids.get('result'));
    assert.equal(persisted.find(e => e.id === 'call').parentId, 'user');
});

test('whole-session replacement does not adopt the loser result path', () => {
    const tree = sessionTree();
    tree.captureRealTail = () => assert.fail('replacement must not splice in Authority results');
    tree.accept('winner', 'authority', true, true);
    assert.equal(tree.authority, 'winner');
    assert.equal(tree.tail('winner'), 'winner-tail');
    assert.equal(tree.accepted?.has('winner'), undefined);
});

test('discard acknowledges the replaced Authority without contacting its frozen environment', {timeout: 5000}, async () => {
    const dir = await mkdtemp(join(tmpdir(), 'ascout-replacement-'));
    const socketPath = join(dir, 'control');
    const server = createServer({allowHalfOpen: true}).listen(socketPath);
    await once(server, 'listening');
    const connected = once(server, 'connection');
    const host = createHost({socketPath, agentId: 'pi', taskId: 'test', serviceName: 'test'});
    const handled: string[] = [];
    const running = host.run({
        models: async () => [], completeModel: async () => assert.fail('unexpected model call'),
        capabilities: {}, sessionReference: () => undefined,
        handle: async command => { handled.push(command.command); },
        cancelPending() {}, abortSessions: async () => {}, branches: () => [],
        closeBranch: async () => {}, close() {},
    });
    const [socket] = await connected;
    const access = (id: string) => ({environment_id: id, transport: 'unix-json-lines', address: join(dir, id)});
    try {
        for (const command of [
            {command: 'start_branch', branch_id: 'authority', execution_access: access('frozen')},
            {command: 'start_candidate', branch_id: 'winner', execution_access: access('winner')},
            {command: 'promote', command_id: 'command-1-promote', branch_id: 'winner', parent_branch_id: 'authority', replace: true},
            {command: 'discard', command_id: 'command-2-discard', branch_id: 'authority'},
        ]) {
            const bytes = Buffer.from(JSON.stringify({kind: 'command', payload: command}));
            const header = Buffer.alloc(4);
            header.writeUInt32BE(bytes.length);
            socket.write(Buffer.concat([header, bytes]));
        }
        let buffer = Buffer.alloc(0);
        const receipts = [];
        for await (const chunk of socket.iterator({destroyOnReturn: false})) {
            buffer = Buffer.concat([buffer, chunk]);
            while (buffer.length >= 4 && buffer.length >= 4 + buffer.readUInt32BE()) {
                const end = 4 + buffer.readUInt32BE();
                const {payload} = JSON.parse(buffer.subarray(4, end).toString());
                buffer = buffer.subarray(end);
                if (payload.command_id === 'command-2-discard') receipts.push(payload.status);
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
        await rm(dir, {recursive: true, force: true});
    }
});

test('whole-session replacement rejects stale Authority before switching', () => {
    const tree = sessionTree();
    assert.throws(() => tree.accept('winner', 'retired-authority', true, true), /current Authority/);
    assert.equal(tree.authority, 'authority');
});
