import assert from 'node:assert/strict';
import { once } from 'node:events';
import { mkdtemp, rm } from 'node:fs/promises';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createHost } from '../core/host.ts';
import test from 'node:test';
import { SessionTree } from './session-tree.ts';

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
