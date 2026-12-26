import test from 'node:test';
import assert from 'node:assert/strict';
import { RetainedToolResults } from './retained-tool-results.ts';

const result = (text: string) => ({role:'toolResult' as const, toolCallId:'action', toolName:'bash', content:[{type:'text' as const, text}], isError:false, timestamp:1});

test('retained results survive source branch release and evict FIFO at 64 entries', () => {
    const cache = new RetainedToolResults();
    cache.set(JSON.stringify(['released-branch','action']), result('kept'));
    cache.set(JSON.stringify(['new-branch','action']), result('new'));
    assert.equal(cache.get(JSON.stringify(['released-branch','action']))?.content[0].text, 'kept');
    for (let i = 0; i < 64; i++) cache.set(String(i), result(String(i)));
    assert.equal(cache.size, 64);
    assert.equal(cache.get(JSON.stringify(['released-branch','action'])), undefined);
    assert.equal(cache.get('63')?.content[0].text, '63');
});

test('retained results also evict FIFO at 64 MiB', () => {
    const cache = new RetainedToolResults();
    const large = result('x'.repeat(22 * 1024 * 1024));
    for (const key of ['first', 'second', 'third']) cache.set(key, large);
    assert.equal(cache.size, 2);
    assert.equal(cache.get('first'), undefined);
    assert.equal(cache.get('second'), large);
});
