import assert from 'node:assert/strict';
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

test('whole-session replacement rejects stale Authority before switching', () => {
    const tree = sessionTree();
    assert.throws(() => tree.accept('winner', 'retired-authority', true, true), /current Authority/);
    assert.equal(tree.authority, 'authority');
});
