import assert from 'node:assert/strict';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { reconcile } from './reconcile.ts';
import { pairedStep } from './paired-step.ts';
import { reportResults, runSuite } from './paired-e2e.ts';
import type { Row } from './common.ts';

const obs = (event: string, fields: Row) => ({ message: 'observation', observation: { event, ...fields } });
const note = 'Read asset.txt already';
const result = { id: 'asset', files: [], notification: note };
const point = (command_id: string, part: Row = {}) => ({ command_id, target_branch_id: 'main', branch_id: 'candidate', disposition: 'Yield',
  part: { intent: 'Yield', results: [result], ...part } });
const asset = (command_id: string) => ({ channel: 'notification', command_id, action_id: 'asset', context_chars: note.length });
const request = (request_id: string, action_id: string, command: string, other: Row = {}) => ({ message: 'model_request', branch_id: 'main',
  request_id, action_id, synthetic: false, authority: true, assets: [asset(command)], ...other });
const ledger = (file: string, data: unknown[]) => writeFileSync(file, data.map(row => JSON.stringify(row)).join('\n'));
const cost = (branch_id: string, action_id: string, amount: number) => obs('model_usage', { branch_id, action_id, cost: amount, input_tokens: 100,
  output_tokens: 10, cache_read_tokens: 5, cache_write_tokens: 2, total_tokens: 117 });
const authority = obs('branch_created', { branch_id: 'main', role: 'authority' });

function fixture(t: { after: (callback: () => void) => void }) {
  const dir = mkdtempSync(path.join(tmpdir(), 'ascout-eval-test-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return { dir, events: (data: unknown[]) => ledger(path.join(dir, 'events.jsonl'), data) };
}

test('reconciliation joins exact receipt and request IDs, counts retries and separates settlement amounts', t => {
  const { dir, events } = fixture(t);
  ledger(path.join(dir, 'native.jsonl'), ['c1', 'c2'].map(command => ({ type: 'custom_message', customType: 'notification', id: command,
    details: { command_id: command, action_id: 'asset' }, content: note })));
  events([{ message: 'agent_ready', session: { file: 'native.jsonl', driver: 'pi' } }, authority,
    point('c1'), point('c2'), point('c3'), { message: 'command_result', command_id: 'c3', status: 'failed' },
    request('r1', 'm1', 'c1'), request('r2', 'm2', 'c2', { suppressed_assets: [asset('c1')] }), request('r3', 'm3', 'c2', { retry_of: 'r2' }),
    request('synthetic', 'not-a-call', 'c2', { synthetic: true }),
    cost('main', 'm1', 0.03), cost('main', 'm2', 0.005), cost('main', 'm3', 0.005), cost('candidate', 'm1', 0.02),
    { message: 'usage', branch_id: 'main', action_id: 'm1', usage: { input: 100, cost: { total: 0.03 } } },
    obs('action_started', { branch_id: 'other', action_id: 'm1', action_kind: 'model_inference' }),
    obs('model_finished', { branch_id: 'other', action_id: 'm1', status: 'cancelled' }),
    obs('settlement', { branch_id: 'candidate', disposition: 'Salvage', time_ms: { measured: -75, estimated: 200 }, money: {} }),
    { ...point('file', { results: [{ id: 'file', files: ['a'], notification: '' }] }), outcome: { part_results: { results: ['file'] } } },
    { ...point('reuse', { reuse_tool_result: [{ source_action_id: 'asset', target_action_id: 't1' }] }),
      outcome: { part_results: { results: ['asset'] } }, sent_reuse_tool_result: [{ source_action_id: 'asset', target_action_id: 't1' }] },
    { message: 'action_finished', branch_id: 'main', action_id: 't1', action_kind: 'tool_execution',
      evidence: { reused_tool_result: true, reused_tool_origin: { command_id: 'reuse', source_branch_id: 'candidate', source_action_id: 'asset' } } },
  ]);
  const report = reconcile(dir);
  const notification = report.channels.notification;
  assert.equal(notification.independent_deliveries, 1);
  assert.equal(notification.requests_carrying, 3);
  assert.equal(notification.known_context_chars, note.length * 3);
  assert.equal(notification.assets[0].requests[2].retry_of, 'r2');
  assert.deepEqual(notification.assets[0].suppressed_in_requests, [{ branch_id: 'main', request_id: 'r2' }]);
  assert.equal(notification.assets[0].attempts[2].receipt, 'rejected');
  assert.equal(notification.assets[0].downstream, 'unverifiable');
  assert.equal(report.channels.file_transfer.independent_deliveries, 1);
  assert.equal(report.channels.tool_reuse.assets[0].downstream, 'tool_substitution');
  assert.equal(report.channels.model_output.independent_deliveries, 0);
  assert.ok(Math.abs(report.bill.known_cost_usd - 0.06) < 1e-10);
  assert.equal(report.bill.by_role.authority.calls, 3);
  assert.equal(report.bill.by_role.hit_candidate.calls, 1);
  assert.equal(report.bill.by_role.discarded_candidate.missing_cost_calls, 1);
  assert.equal(report.bill.input_tokens, 400);
  assert.equal(report.bill.missing_cost_calls, 1);
  assert.equal(report.bill.cost_complete, false);
  assert.deepEqual(report.settlement_diagnostics[0].time_ms, { measured: -75, estimated: 200 });
});

test('paired step rejects all stateful paths and removes aliases without running tools', async t => {
  const { dir, events } = fixture(t);
  const cases = [{ run_dir: dir, command_id: 'c1', source_action_id: 'asset', branch_id: 'main', request_id: 'r1', repeats: 5 }];
  for (const part of [{ results: [{ ...result, files: ['a'] }] }, { model_output: { text: 'hi' } },
    { reuse_tool_result: [{ source_action_id: 'asset' }] }]) {
    events([point('c1', part)]);
    await assert.rejects(pairedStep(cases, { model: 'mock', mock: true }), /not a pure text/);
  }
  for (const endpoint of ['http://example.invalid', 'http://localhost', 'http://127.0.0.1', 'http://[::1]']) {
    await assert.rejects(pairedStep(cases, { model: 'mock', endpoint }), /allow-live-model/);
  }
  await assert.rejects(pairedStep(cases, { model: 'mock', endpoint: 'http://localhost', 'allow-live-model': true,
    'max-calls': 1, 'max-cost-usd': 1, 'reserve-cost-usd': 0, 'approval-note': 'test' }), /positive --reserve-cost-usd/);
  const custom = (command: string) => ({ origin: asset(command), message: { role: 'user', content: note } });
  const frozen = { messages: [{ message: { role: 'user', content: 'What next?' } }, custom('c2'), custom('c1')] };
  const aliases = [point('c1'), point('c2')];
  events([...aliases, request('synthetic', 'm0', 'c1', { ...frozen, synthetic: true }), request('r1', 'm1', 'c2', {messages:[custom('c2')]}),
    request('r3', 'm3', 'c1', frozen)]);
  await assert.rejects(pairedStep([{ ...cases[0], request_id: 'r3' }], { model: 'mock', mock: true }), /not the first/);
  events([point('c1'), point('c2', { model_output: { text: 'mixed' } }), request('r1', 'm1', 'c1', frozen)]);
  await assert.rejects(pairedStep(cases, { model: 'mock', mock: true }), /c2 is not a pure text/);
  events([...aliases, {message:'transcript', entry:{ascoutDelivery:{command_id:'c2', action_id:'other', channel:'native_message'}}},
    request('r1', 'm1', 'c1', frozen)]);
  await assert.rejects(pairedStep(cases, { model: 'mock', mock: true }), /non-notification delivery alias/);
  events([...aliases, request('r1', 'm1', 'c1', frozen)]);
  let requests = 0;
  const seen: number[] = [];
  const mock = async (payload: Row) => {
    const copies = (payload.messages as Row[]).filter(m => m.content === note).length;
    seen.push(copies);
    requests++;
    return { choices: [{ message: copies ? { content: 'Continue' } : { content: null,
      tool_calls: [{ function: { name: 'read', arguments: '{"path":"asset.txt"}' } }] } }],
      usage: { prompt_tokens: 10 + copies * 2, completion_tokens: 3 - copies, cost_usd: payload.model === 'unpriced' ? undefined : 0.125 } };
  };
  const flags = { model: 'mock', 'reserve-cost-usd': 0.125, 'max-cost-usd': 10, 'max-calls': 30, seed: 84 };
  const run = (overrides: Row = {}) => pairedStep(cases, { ...flags, ...overrides }, process.cwd(), mock);
  const a = await run();
  assert.equal(requests, 10);
  assert.equal(seen.filter(x => x === 0).length, 5);
  assert.equal(seen.filter(x => x === 1).length, 5);
  assert.equal(new Set(a.pairs.map(p => p.order)).size, 2);
  const b = await run();
  assert.deepEqual(a.pairs.map(p => p.order), b.pairs.map(p => p.order));
  assert.deepEqual(a.pairs[0].difference?.tools_only_without, [{ name: 'read', arguments: { path: 'asset.txt' } }]);
  assert.equal(a.pairs[0].difference?.input_tokens, 2);
  assert.equal(a.pairs[0].difference?.output_tokens, -1);
  const capped = await run({ 'max-calls': 1 });
  assert.equal(capped.budget.stop_reason, 'max_calls');
  assert.equal(capped.budget.calls.length, 1);
  assert.equal(capped.pairs[0].difference, null);
  const spent = await run({ 'max-cost-usd': 0.125 });
  assert.equal(spent.budget.stop_reason, 'max_cost_usd');
  assert.equal(spent.budget.calls.length, 1);
  const unknown = await run({ model: 'unpriced', 'max-cost-usd': 0.125 });
  assert.equal(unknown.budget.stop_reason, 'max_cost_usd');
  assert.equal(unknown.budget.missing_cost_calls, 1);
  assert.equal(unknown.budget.cost_complete, false);
  assert.equal(requests, 23);
});

test('billing keeps same-action requests separate and leaves cancelled zero usage unpriced', t => {
  const { dir, events } = fixture(t);
  const zero = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0, cost: { total: 0 } };
  events([authority, ...['cancelled', 'succeeded'].flatMap(status => {
    const fields = { branch_id: 'main', action_id: 'same', request_id: status, status };
    return [obs('model_usage', { ...fields, input_tokens: 0, cost: 0 }), { message: 'usage', ...fields, usage: zero }];
  })]);
  const { bill } = reconcile(dir);
  assert.equal(bill.bill_granularity, 'request');
  assert.equal(bill.calls, 2);
  assert.equal(bill.missing_cost_calls, 1);
  assert.equal(bill.cost_complete, false);
  assert.deepEqual(bill.call_details.map(call => [call.request_id, call.cost_usd]), [['cancelled', null], ['succeeded', 0]]);
  assert.equal(bill.missing[0].reason, 'aborted_zero_placeholder');
  events([cost('main', 'legacy-action', 0)]);
  assert.equal(reconcile(dir).bill.bill_granularity, 'action');
  events([]);
  assert.equal(reconcile(dir).bill.cost_complete, false);
  const arm = { status: 'passed', wall_s: 1, run_dir: dir };
  const report = reportResults({ pairs: [{ task_id: 'empty', family: 'empty', weight: 1, timeout_s: 2,
    repeat: 0, order: 'AB', control: arm, treatment: arm }] });
  assert.equal(report.control.bill.cost_complete, false);
  assert.deepEqual(report.control.bill.unobserved_runs, [{ task_id: 'empty', repeat: 0 }]);
});

test('reconciliation uses actual representations and restricts reuse to the sent and accepted mapping', t => {
  const { dir, events } = fixture(t);
  const mapped = { source_action_id: 'asset', target_action_id: 'tool' };
  const other = { ...mapped, source_action_id: 'not-selected' };
  const notSent = { ...mapped, source_action_id: 'not-sent' };
  const reuse = { ...point('reuse', { reuse_tool_result: [mapped, other, notSent] }),
    sent_reuse_tool_result: [mapped, other], outcome: { part_results: { results: ['asset', 'not-sent'] } } };
  const executed = { message: 'action_finished', branch_id: 'main', action_id: 'tool', evidence: { reused_tool_result: true,
    reused_tool_origin: { command_id: 'reuse', source_branch_id: 'candidate', source_action_id: 'asset' } } };
  const followup = { ...point('followup'), validation_id: 7, target_branch_id: 'winner' };
  const native = { ...asset('followup'), channel: 'native_message', source_branch_id: 'candidate' };
  const transcript = { message: 'transcript', branch_id: 'winner', session_entry_id: 'native-1', entry: { role: 'assistant', ascoutDelivery: native } };
  const captured = request('r1', 'm1', 'followup', { branch_id: 'winner', assets: [native] });
  const part = { model_action_id: 'source-model', model_output: { text: 'answer' } };
  const original = { ...point('promote', part), validation_id: 8 };
  const replacement = { ...point('replace', { ...part, results: [] }), validation_id: 8, promote_command_id: 'promote', target_action_id: 'held-model' };
  const modelFinished = { message: 'action_finished', branch_id: 'main', action_id: 'held-model', evidence: { reused_model_output: true } };
  events([reuse, executed, followup, transcript, captured, original, replacement, modelFinished]);
  const report = reconcile(dir).channels;
  assert.deepEqual(report.tool_reuse.assets.map(asset => asset.attempts[0].receipt), ['accepted', 'unverifiable', 'unverifiable']);
  assert.equal(report.notification.assets[0].attempts[0].receipt, 'unverifiable');
  const nativeAsset = report.native_message.assets[0];
  assert.deepEqual(nativeAsset.attempts[0].native_entry_ids, ['native-1']);
  assert.equal(nativeAsset.attempts[0].target_branch_id, 'winner');
  assert.equal(nativeAsset.attempts[0].validation_id, 7);
  assert.equal(nativeAsset.requests[0].request_id, 'r1');
  assert.equal(report.model_output.assets[0].source_action_id, 'source-model');
  assert.deepEqual(report.model_output.assets[0].attempts.map(a => [a.command_id, a.promote_command_id, a.receipt]),
    [['replace', 'promote', 'accepted']]);
  for (const terminal of [{ record: reuse, event: { message: 'command_result', command_id: 'reuse', status: 'failed' } },
    { record: { ...reuse, runtime_promote_error: 'runtime declined' } }]) {
    events([terminal.record, executed, ...(terminal.event ? [terminal.event] : [])]);
    const failure = reconcile(dir).channels.tool_reuse.assets[0].attempts[0];
    assert.equal(failure.receipt, 'rejected');
    assert.equal(failure.evidence_conflict, true);
  }
});

test('E2E penalty arithmetic, paired family bootstrap, and whole-pair exclusions', () => {
  const pair = (task_id: string, wall_s: number, status: string) => ({ task_id, family: task_id, weight: 1, timeout_s: 30,
    repeat: 0, order: 'AB', control: { status: 'passed', wall_s }, treatment: { status, wall_s: 8 } });
  const data = { pairs: [pair('t1', 10, 'passed'), pair('t2', 20, 'failed'), pair('t3', 1000, 'interrupted')], exclude_interrupted: true };
  const report = reportResults(data, 10_000, 27);
  assert.equal(report.control_pass_rate, 1);
  assert.equal(report.treatment_pass_rate, 0.5);
  assert.equal(report.control.weighted_mean_penalized_s, 15);
  assert.equal(report.treatment.weighted_mean_penalized_s, 19);
  assert.ok(Math.abs(report.S! - (-4 / 15)) < 1e-10);
  assert.equal(report.treatment.successful_wall_s.mean, 8);
  assert.equal(report.excluded_pairs.length, 1);
  assert.deepEqual(report.bootstrap, reportResults(data, 10_000, 27).bootstrap);
  assert.equal(reportResults({ pairs: [pair('t1', 0, 'failed')] }).S, null);
  assert.equal(reportResults({ pairs: [pair('t1', 0, 'failed')] }).bootstrap.reason, 'insufficient_families');
  const weighted = reportResults({ exclude_interrupted: true, pairs: [pair('t1', 10, 'passed'),
    { ...pair('t1', 20, 'passed'), repeat: 1 }, { ...pair('t2', 20, 'failed'), weight: 2 },
    { ...pair('t2', 20, 'interrupted'), repeat: 1, weight: 2 }] }, 0);
  assert.equal(weighted.control.weighted_mean_penalized_s, 55 / 3);
  assert.equal(weighted.treatment.weighted_mean_penalized_s, 68 / 3);
  assert.ok(Math.abs(weighted.S! - (-13 / 55)) < 1e-10);
});

test('E2E builds identical independent workspaces, respects verifier and reconciles mock fees', async t => {
  const { dir } = fixture(t);
  const task = { task_id: 'a', family: 'a', prompt: 'write answer', weight: 1, timeout_s: 2, workspace: { template: dir },
    verifier: [process.execPath, '-e', 'const fs=require("node:fs"); process.exit(fs.readFileSync("answer","utf8") === "ok" ? 0 : 1)'] };
  const data = await runSuite({ comparison: 'ablation', repeats: 4, tasks: [task],
    control: { name: 'control', driver: 'mock', mock: { files: { answer: 'ok' }, events: [authority, cost('main', 'm1', 0.04)] } },
    treatment: { name: 'treatment', driver: 'mock', mock: { files: { answer: 'wrong' }, events: [authority, cost('main', 'm1', 0.02)] } },
  }, { seed: 84 });
  t.after(() => rmSync(path.dirname(path.dirname(path.dirname(data.pairs[0].control.run_dir!))), { recursive: true, force: true }));
  assert.notEqual(data.pairs[0].order, data.pairs[1].order);
  assert.notEqual(data.pairs[2].order, data.pairs[3].order);
  assert.ok(data.pairs.every(p => p.control.status === 'passed' && p.treatment.status === 'failed'));
  const report = reportResults(data);
  assert.equal(report.control.bill.cache_read_tokens, 20);
  assert.equal(report.treatment.bill.known_cost_usd, 0.08);
  assert.equal(report.control.bill.cost_complete, true);
});