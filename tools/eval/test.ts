import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { once } from 'node:events';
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
    point('reuse', { reuse_tool_result: [{ source_action_id: 'asset', target_action_id: 't1' }] }),
    { message: 'action_finished', branch_id: 'main', action_id: 't1', action_kind: 'tool_execution', evidence: { reused_tool_result: true } },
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
    await assert.rejects(pairedStep(cases, { model: 'mock' }), /not a pure text/);
  }
  await assert.rejects(pairedStep(cases, { model: 'mock', endpoint: 'http://example.invalid' }), /allow-live-model/);
  const custom = (command: string) => ({ origin: asset(command), message: { role: 'user', content: note } });
  events([point('c1'), point('c2'), request('r1', 'm1', 'c1', { messages: [{ message: { role: 'user', content: 'What next?' } }, custom('c2'), custom('c1')] })]);
  let requests = 0;
  const seen: number[] = [];
  const server = createServer(async (req, res) => {
    let raw = '';
    for await (const chunk of req) raw += chunk;
    const payload = JSON.parse(raw);
    const copies = payload.messages.filter((m: Row) => m.content === note).length;
    seen.push(copies);
    requests++;
    res.setHeader('content-type', 'application/json');
    res.end(JSON.stringify({ choices: [{ message: copies ? { content: 'Continue' } : { content: null,
      tool_calls: [{ function: { name: 'read', arguments: '{"path":"asset.txt"}' } }] } }],
      usage: { prompt_tokens: 10 + copies * 2, completion_tokens: 3 - copies, cost_usd: payload.model === 'unpriced' ? undefined : 0.125 } }));
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(() => { server.closeAllConnections(); server.close(); });
  const address = server.address();
  assert.ok(address && typeof address === 'object');
  const flags = { endpoint: `http://127.0.0.1:${address.port}`, model: 'mock', 'reserve-cost-usd': 0.125,
    'max-cost-usd': 10, 'max-calls': 30, seed: 84 };
  const a = await pairedStep(cases, flags);
  assert.equal(requests, 10);
  assert.equal(seen.filter(x => x === 0).length, 5);
  assert.equal(seen.filter(x => x === 1).length, 5);
  assert.equal(new Set(a.pairs.map(p => p.order)).size, 2);
  const b = await pairedStep(cases, flags);
  assert.deepEqual(a.pairs.map(p => p.order), b.pairs.map(p => p.order));
  assert.deepEqual(a.pairs[0].difference?.tools_only_without, [{ name: 'read', arguments: { path: 'asset.txt' } }]);
  assert.equal(a.pairs[0].difference?.input_tokens, 2);
  assert.equal(a.pairs[0].difference?.output_tokens, -1);
  const capped = await pairedStep(cases, { ...flags, 'max-calls': 1 });
  assert.equal(capped.budget.stop_reason, 'max_calls');
  assert.equal(capped.budget.calls.length, 1);
  assert.equal(capped.pairs[0].difference, null);
  const spent = await pairedStep(cases, { ...flags, 'max-cost-usd': 0.125 });
  assert.equal(spent.budget.stop_reason, 'max_cost_usd');
  assert.equal(spent.budget.calls.length, 1);
  const unknown = await pairedStep(cases, { ...flags, model: 'unpriced', 'max-cost-usd': 0.125 });
  assert.equal(unknown.budget.stop_reason, 'max_cost_usd');
  assert.equal(unknown.budget.missing_cost_calls, 1);
  assert.equal(unknown.budget.cost_complete, false);
  assert.equal(requests, 23);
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
  assert.equal(new Set(data.pairs.map(p => p.order)).size, 2);
  assert.ok(data.pairs.every(p => p.control.status === 'passed' && p.treatment.status === 'failed'));
  const report = reportResults(data);
  assert.equal(report.control.bill.cache_read_tokens, 20);
  assert.equal(report.treatment.bill.known_cost_usd, 0.08);
  assert.equal(report.control.bill.cost_complete, true);
});