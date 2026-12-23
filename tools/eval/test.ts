import assert from 'node:assert/strict';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { once } from 'node:events';
import { createServer } from 'node:http';
import type { AddressInfo } from 'node:net';
import type { RequestListener } from 'node:http';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { reconcile } from './reconcile.ts';
import { BudgetProxy } from './model-budget.ts';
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

const approved = { 'allow-live-model': true, 'max-calls': 8, 'max-cost-usd': 1,
  'reserve-cost-usd': 0.125, 'approval-note': 'local fixture only' };
const providers = (url: string, api_key_env?: string) => ({ local: { api: 'openai-completions', base_url: `${url}/v1`, api_key_env,
  models: [{ id: 'fixture', contextWindow: 4096, maxTokens: 256 }] } });

async function upstream(t: { after: (fn: () => void) => void }, handler: RequestListener) {
  const server = createServer(handler);
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(() => { server.close(); server.closeAllConnections(); });
  return `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
}

async function proxyFixture(t: { after: (fn: () => Promise<void>) => void }, url: string, flags: Row = {}) {
  const proxy = new BudgetProxy({ ...approved, ...flags }, providers(url));
  await proxy.start();
  t.after(() => proxy.close());
  const { env } = proxy.configure();
  const send = (stream = false, signal?: AbortSignal) => fetch(`${env.OPENAI_BASE_URL}/chat/completions`, {
    method: 'POST', headers: { authorization: `Bearer ${env.OPENAI_API_KEY}` }, body: JSON.stringify({ model: 'fixture', stream }), signal,
  });
  return { proxy, send, env };
}

test('budget proxy forwards JSON and streams complete SSE before settling', async t => {
  let tail: (() => void) | undefined;
  let received = 0;
  const url = await upstream(t, async (req, res) => {
    assert.equal(req.url, '/v1/chat/completions');
    assert.equal(req.headers.authorization, undefined);
    received++;
    const chunks: Buffer[] = [];
    for await (const chunk of req) chunks.push(chunk);
    const payload = JSON.parse(Buffer.concat(chunks).toString());
    if (!payload.stream) return res.writeHead(200, { 'content-type': 'application/json' }).end('{"usage":{"cost_usd":0.0625}}');
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.write('data: {"delta":"hi"}\r\n\r\n');
    tail = () => { res.write('data: {"usage":{"cost":'); res.end('{"total":0.125}}}\n\ndata: [DONE]\n\n'); };
  });
  const { proxy, send, env } = await proxyFixture(t, url);
  assert.equal((await fetch(`${env.OPENAI_BASE_URL}/chat/completions`, { method: 'POST' })).status, 401);
  assert.equal((await fetch(`${env.OPENAI_BASE_URL}/chat/completions`, { method: 'POST',
    headers: { authorization: `Bearer ${env.OPENAI_API_KEY}` }, body: '{"model":"other"}' })).status, 403);
  assert.deepEqual(await (await send()).json(), { usage: { cost_usd: 0.0625 } });
  const reader = (await send(true)).body!.getReader();
  assert.match(Buffer.from((await reader.read()).value!).toString(), /delta/);
  assert.equal(proxy.report().calls[1].status, 'in_flight');
  tail!();
  let rest = '';
  while (true) {
    const { done, value } = await reader.read();
    if (done) break;
    rest += Buffer.from(value).toString();
  }
  assert.equal(rest, 'data: {"usage":{"cost":{"total":0.125}}}\n\ndata: [DONE]\n\n');
  assert.equal(received, 2);
  assert.equal(proxy.report().settled_calls, 2);
  assert.equal(proxy.report().known_cost_usd, 0.1875);
});

for (const [cap, flags] of [['max_calls', { 'max-calls': 2 }], ['max_cost_usd', { 'max-cost-usd': 0.25 }]] as const) {
  test(`budget proxy rejects five concurrent requests above ${cap} before forwarding`, async t => {
    let received = 0;
    const url = await upstream(t, (_, res) => { received++; res.end('{}'); });
    const { proxy, send } = await proxyFixture(t, url, flags);
    const statuses = await Promise.all(Array.from({ length: 5 }, async () => (await send()).status));
    assert.equal(received, 2);
    assert.equal(statuses.filter(status => status === 429).length, 3);
    assert.equal(proxy.report().stop_reason, cap);
    assert.ok(proxy.signal.aborted);
  });
}

test('budget proxy keeps reservations for missing and cancelled costs and does not follow redirects', async t => {
  const { promise: disconnected, resolve } = Promise.withResolvers<void>();
  let received = 0;
  const url = await upstream(t, (_, res) => {
    switch (++received) {
      case 1: res.end('{}'); break;
      case 2: res.writeHead(307, { location: '/should-not-be-called' }).end(); break;
      case 3: res.once('close', resolve); res.writeHead(200, { 'content-type': 'text/event-stream' });
        res.write('data: {"usage":{"cost_usd":0}}\n\n'); break;
      default: res.end();
    }
  });
  const { proxy, send } = await proxyFixture(t, url, { 'max-cost-usd': 0.375 });
  await (await send()).text();
  assert.equal((await send()).status, 502);
  const abort = new AbortController();
  const reader = (await send(true, abort.signal)).body!.getReader();
  await reader.read();
  abort.abort();
  await disconnected;
  assert.equal((await send()).status, 429);
  await proxy.close();
  const report = proxy.report();
  assert.equal(received, 3);
  assert.equal(report.missing_cost_calls, 3);
  assert.equal(report.cost_complete, false);
  assert.ok(report.calls.every(call => call.status === 'unsettled' && call.cost_usd === undefined));
});

for (const [label, status, type, body] of [
  ['SSE error after completion', 200, 'text/event-stream', 'data: {"usage":{"cost_usd":0}}\n\ndata: [DONE]\n\nevent: error\ndata: {}\n\n'],
  ['SSE premature EOF', 200, 'text/event-stream', 'data: {"usage":{"cost_usd":0}}\n\n'],
  ['HTTP failure', 500, 'application/json', '{"usage":{"cost_usd":0}}'],
] as const) {
  test(`budget proxy retains the reservation on ${label}`, async t => {
    const url = await upstream(t, (_, res) => res.writeHead(status, { 'content-type': type }).end(body));
    const { proxy, send } = await proxyFixture(t, url, { 'max-cost-usd': 0.125 });
    const response = await send(true);
    assert.equal(response.status, status);
    assert.equal(await response.text(), body);
    assert.equal((await send()).status, 429);
    const report = proxy.report();
    assert.equal(report.calls[0].status, 'unsettled');
    assert.equal(report.calls[0].cost_usd, undefined);
    assert.equal(report.cost_complete, false);
    if (status !== 200) assert.match(report.calls[0].error!, /500/);
  });
}

test('budget proxy passes through a failed HTTP body while stopping for explicit overspend', async t => {
  const body = '{"error":{"usage":{"cost_usd":0.25}}}';
  const url = await upstream(t, (_, res) => res.writeHead(500, { 'content-type': 'application/json' }).end(body));
  const { proxy, send } = await proxyFixture(t, url);
  const response = await send();
  assert.equal(response.status, 500);
  assert.equal(await response.text(), body);
  assert.equal(proxy.signal.reason, 'provider_exceeded_reservation');
  assert.equal((await send()).status, 429);
  const report = proxy.report();
  assert.equal(report.known_cost_usd, 0.25);
  assert.equal(report.calls[0].status, 'unsettled');
  assert.equal(report.cost_complete, false);
});

for (const [api, route, terminal] of [
  ['openai-responses', '/responses', 'data: {"type":"response.completed"}\n\n'],
  ['anthropic-messages', '/v1/messages', 'event: message_stop\ndata: {}\n\n'],
]) {
  test(`budget proxy requires the completion event for ${api}`, async t => {
    let received = 0;
    const url = await upstream(t, (_, res) => {
      res.writeHead(200, { 'content-type': 'text/event-stream' });
      res.end('data: {"usage":{"cost_usd":0}}\n\n' + (received++ ? terminal : 'data: [DONE]\n\n'));
    });
    const config = providers(url);
    const proxy = new BudgetProxy(approved, { local: { ...config.local, api, base_url: url } });
    await proxy.start();
    t.after(() => proxy.close());
    const { baseUrl, apiKey } = proxy.configure().models.providers.local;
    for (const status of ['unsettled', 'settled']) {
      const response = await fetch(baseUrl + route, { method: 'POST',
        headers: { authorization: `Bearer ${apiKey}` }, body: '{"model":"fixture","stream":true}' });
      assert.equal(response.status, 200);
      await response.text();
      assert.equal(proxy.report().calls.at(-1)?.status, status);
    }
  });
}

test('budget proxy preserves overspend evidence when an open stream disconnects', { timeout: 5000 }, async t => {
  const { promise: disconnected, resolve } = Promise.withResolvers<void>();
  const url = await upstream(t, (_, res) => {
    res.once('close', resolve);
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.write('data: {"usage":{"cost_usd":0.25}}\n\n');
  });
  const { proxy, send } = await proxyFixture(t, url);
  const abort = new AbortController();
  const reader = (await send(true, abort.signal)).body!.getReader();
  await reader.read();
  const stopped = proxy.signal.aborted;
  const blocked = stopped ? (await send()).status : undefined;
  abort.abort();
  await disconnected;
  await proxy.close();
  assert.ok(stopped);
  assert.equal(blocked, 429);
  const report = proxy.report();
  assert.equal(report.forwarded_calls, 1);
  assert.equal(report.stop_reason, 'provider_exceeded_reservation');
  assert.equal(report.calls[0].status, 'unsettled');
  assert.equal(report.known_cost_usd, 0.25);
});

for (const incomplete of [false, true]) {
  test(`budget proxy parses UTF-8 SSE with mixed line endings (incomplete=${incomplete})`, async t => {
    const body = 'data: {"text":"中文",\r\ndata: "usage":{"cost_usd":0}}\r\n\r\n' +
      'data: {"choices":[{"finish_reason":"stop"}]}\r\r' + (incomplete ? 'event: message\r' : '');
    const url = await upstream(t, async (_, res) => {
      res.writeHead(200, { 'content-type': 'text/event-stream' });
      for (const byte of Buffer.from(body)) {
        res.write(Buffer.from([byte]));
        await new Promise<void>(resolve => setImmediate(resolve));
      }
      res.end();
    });
    const { proxy, send } = await proxyFixture(t, url);
    assert.equal(await (await send(true)).text(), body);
    assert.equal(proxy.report().calls[0].status, incomplete ? 'unsettled' : 'settled');
    assert.equal(proxy.report().cost_complete, !incomplete);
  });
}

test('live E2E writes Pi compatibility settings unchanged to proxy models.json', async t => {
  const { dir } = fixture(t);
  const { local } = providers('http://127.0.0.1:1');
  const compat = { maxTokensField: 'max_tokens', supportsDeveloperRole: false };
  const child = `
    const assert = require('node:assert/strict'), fs = require('node:fs');
    const [model] = JSON.parse(fs.readFileSync(process.env.ASCOUT_EVAL_MODELS)).providers.local.models;
    assert.deepEqual(model.compat, ${JSON.stringify(compat)});`;
  const { pairs } = await runSuite({ comparison: 'ablation',
    live_providers: { local: { ...local, models: [{ ...local.models[0], compat }] } },
    control: { name: 'control', driver: 'ascout', argv: [process.execPath, '-e', child, '--'] },
    treatment: { name: 'treatment', driver: 'mock', mock: { events: [] } },
    tasks: [{ task_id: 'compat', family: 'fixture', weight: 1, timeout_s: 4, prompt: 'fixture',
      workspace: { template: dir }, verifier: [process.execPath, '-e', '0'] }],
  }, approved);
  t.after(() => rmSync(path.resolve(pairs[0].treatment.run_dir!, '../../..'), { recursive: true, force: true }));
  assert.equal(pairs[0].control.status, 'passed');
});

for (const pricing of [undefined, { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 }]) {
  test(`live E2E distinguishes missing pricing from a known $0 price (priced=${!!pricing})`, async t => {
    const { dir } = fixture(t);
    const url = await upstream(t, (_, res) => res.end('{"usage":{"cost_usd":0}}'));
    const config = providers(url);
    const events = [authority, request('r1', 'm1', 'fixture'), { message: 'usage', branch_id: 'main',
      request_id: 'r1', action_id: 'm1', usage: { input: 1, cost: { total: 0 } } }];
    const child = `
      const assert = require('node:assert/strict'), fs = require('node:fs');
      const { ASCOUT_EVAL_MODELS, ASCOUT_EVAL_RUN_DIR } = process.env;
      const provider = JSON.parse(fs.readFileSync(ASCOUT_EVAL_MODELS)).providers.local;
      assert.deepEqual(provider.models[0].cost, ${JSON.stringify(pricing)});
      (async () => {
        const response = await fetch(provider.baseUrl + '/chat/completions', { method: 'POST',
          headers: { authorization: 'Bearer ' + provider.apiKey }, body: '{"model":"fixture"}' });
        assert.equal(response.status, 200);
        await response.json();
        fs.writeFileSync(ASCOUT_EVAL_RUN_DIR + '/events.jsonl', ${JSON.stringify(events.map(event => JSON.stringify(event)).join('\n'))});
      })().catch(error => { console.error(error); process.exit(1); });`;
    const data = await runSuite({ comparison: 'ablation',
      live_providers: { local: { ...config.local, models: [{ ...config.local.models[0], cost: pricing }] } },
      control: { name: 'control', driver: 'ascout', argv: [process.execPath, '-e', child, '--'] },
      treatment: { name: 'treatment', driver: 'mock', mock: { events } },
      tasks: [{ task_id: 'pricing', family: 'fixture', weight: 1, timeout_s: 4, prompt: 'fixture',
        workspace: { template: dir }, verifier: [process.execPath, '-e', '0'] }],
    }, approved);
    const pair = data.pairs[0];
    t.after(() => rmSync(path.resolve(pair.treatment.run_dir!, '../../..'), { recursive: true, force: true }));
    assert.equal(pair.control.status, 'passed');
    assert.equal(pair.control.uses_unpriced_proxy_models, pricing ? undefined : true);
    const report = reportResults(JSON.parse(JSON.stringify(data)));
    assert.equal(report.control.bill.uses_unpriced_proxy_models, pricing ? undefined : true);
    assert.equal(report.control.bill.known_cost_usd, 0);
    assert.equal(report.control.bill.cost_complete, !!pricing);
    assert.equal(report.control.bill.runs[0].bill.cost_complete, !!pricing);
    assert.equal(report.treatment.bill.cost_complete, true);
    assert.equal(data.budget?.cost_complete, true); // The upstream explicitly confirmed $0.
  });
}

test('live E2E isolates credentials, preserves AB/BA and stops whole suite at the shared cap', async t => {
  const { dir } = fixture(t);
  // Exercise a nested TMPDIR, where the old arm names exceeded the socket budget.
  const oldTmp = process.env.TMPDIR;
  process.env.TMPDIR = fixture(t).dir;
  t.after(() => { if (oldTmp === undefined) delete process.env.TMPDIR; else process.env.TMPDIR = oldTmp; });
  const keyEnv = 'EVAL_TEST_UPSTREAM_KEY';
  const secret = 'parent-only-test-key';
  process.env[keyEnv] = secret;
  t.after(() => delete process.env[keyEnv]);
  let received = 0;
  let responseCost = 0.0625;
  const url = await upstream(t, (req, res) => {
    assert.equal(req.headers.authorization, `Bearer ${secret}`);
    received++;
    res.end(JSON.stringify({ usage: { cost_usd: responseCost } }));
  });
  const child = `
    const assert = require('node:assert/strict'), fs = require('node:fs'), path = require('node:path');
    const env = process.env;
    assert.ok(Buffer.byteLength(path.join(env.HOME, '.local/share/ascout/runs/run-XXXXXX/agent.sock')) < 100);
    assert.equal(env.${keyEnv}, undefined);
    assert.equal(fs.existsSync(path.join(env.HOME, '.pi/agent/auth.json')), false);
    const model = JSON.parse(fs.readFileSync(env.ASCOUT_EVAL_MODELS)).providers.local;
    assert.equal(model.baseUrl, env.ASCOUT_EVAL_PROXY_URL + '/local');
    assert.equal(model.apiKey, env.ASCOUT_EVAL_PROXY_TOKEN);
    const args = process.argv.slice(1);
    if (args.length) {
      assert.deepEqual(args, ['--model', 'local/fixture', '--models', env.ASCOUT_EVAL_MODELS]);
      assert.equal(env.OPENAI_API_KEY, undefined);
      assert.equal(env.OPENAI_BASE_URL, undefined);
    } else {
      assert.equal(model.apiKey, env.OPENAI_API_KEY);
      assert.equal(model.baseUrl, env.OPENAI_BASE_URL);
    }
    assert.ok(model.apiKey.length >= 32);
    fs.writeFileSync(path.join(env.ASCOUT_EVAL_RUN_DIR, 'events.jsonl'), '');
    (async () => {
      const response = await fetch(model.baseUrl + '/chat/completions', { method: 'POST',
        headers: { authorization: 'Bearer ' + model.apiKey }, body: JSON.stringify({ model: 'fixture' }) });
      assert.equal(response.status, 200);
      await response.json();
      fs.writeFileSync('answer', 'ok');
    })().catch(() => process.exit(1));`;
  const arm = { driver: 'command', argv: [process.execPath, '-e', child] };
  const suite = { comparison: 'ablation', live_providers: providers(url, keyEnv), repeats: 2,
    control: { ...arm, name: 'control' }, treatment: { driver: 'ascout', name: 'treatment', argv: [...arm.argv, '--'] },
    tasks: [{ task_id: 'live', family: 'fixture', weight: 1, timeout_s: 4, prompt: 'Write the answer', workspace: { template: dir },
      verifier: ['grep', '-qx', 'ok', 'answer'] }] };
  for (const flag of Object.keys(approved)) {
    const flags: Row = { ...approved };
    delete flags[flag];
    await assert.rejects(runSuite(suite, flags), /require --allow-live-model/);
  }
  await assert.rejects(runSuite(suite, { ...approved, 'reserve-cost-usd': '0' }), /positive --reserve-cost-usd/);
  await assert.rejects(runSuite({ ...suite, live_providers: undefined }, approved), /live_providers/);
  assert.equal(received, 0);
  const successful = await runSuite(suite, approved);
  assert.equal(received, 4);
  assert.notEqual(successful.pairs[0].order, successful.pairs[1].order);
  assert.ok(successful.pairs.every(pair => pair.control.status === 'passed' && pair.treatment.status === 'passed'));
  const forget = (result: typeof successful) => {
    const run = result.pairs.flatMap(pair => [pair.control.run_dir, pair.treatment.run_dir]).find(Boolean);
    if (run) t.after(() => rmSync(path.resolve(run, '../../..'), { recursive: true, force: true }));
  };
  forget(successful);
  assert.equal(successful.budget?.approval_note, approved['approval-note']);
  assert.equal(successful.budget?.known_cost_usd, 0.25);
  assert.equal(successful.budget?.settled_calls, 4);
  assert.deepEqual(reportResults(successful).budget, successful.budget);
  const capped = await runSuite({ ...suite, repeats: 4 }, { ...approved, 'max-calls': 1 });
  forget(capped);
  assert.equal(received, 5);
  assert.equal(capped.pairs.length, 1);
  assert.ok(capped.interrupted);
  assert.deepEqual([capped.pairs[0].control.status, capped.pairs[0].treatment.status].sort(), ['interrupted', 'passed']);
  assert.equal(capped.budget?.stop_reason, 'max_calls');
  assert.equal(capped.budget?.blocked_calls, 1);
  responseCost = 0.25;
  const overspent = await runSuite(suite, approved);
  forget(overspent);
  assert.equal(received, 6);
  assert.equal(overspent.pairs.length, 1);
  assert.equal(overspent.pairs[0].control.status, 'interrupted');
  assert.equal(overspent.pairs[0].treatment.status, 'interrupted');
  assert.equal(overspent.budget?.stop_reason, 'provider_exceeded_reservation');
  assert.equal(overspent.budget?.known_cost_usd, 0.25);
});