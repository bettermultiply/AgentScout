#!/usr/bin/env node
import { existsSync } from 'node:fs';
import { resolveRunLedger, readJsonLines } from '../replay/recording.ts';
import { key, num, obj, output, parseArgs, rows, str } from './common.ts';
import type { Row } from './common.ts';

const channels = ['tool_reuse', 'file_transfer', 'model_output', 'notification', 'native_message'] as const;
type Channel = typeof channels[number];
const roles = ['authority', 'hit_candidate', 'discarded_candidate', 'policy_model', 'unclassified'] as const;
type Role = typeof roles[number];
const tokens = ['input_tokens', 'output_tokens', 'cache_read_tokens', 'cache_write_tokens', 'total_tokens'] as const;
type Tokens = typeof tokens[number];
export interface Bill extends Record<Tokens, number> {
  calls: number;
  known_cost_usd: number;
  missing_cost_calls: number;
  cost_complete: boolean;
}
export const emptyBill = (): Bill => ({ calls: 0, input_tokens: 0, output_tokens: 0, cache_read_tokens: 0,
  cache_write_tokens: 0, total_tokens: 0, known_cost_usd: 0, missing_cost_calls: 0, cost_complete: true });
export function addBill(total: Bill, other: Bill) {
  for (const field of [...tokens, 'calls', 'known_cost_usd', 'missing_cost_calls'] as const) total[field] += other[field];
  total.cost_complete &&= other.cost_complete;
}
function usage(row: Row): Row {
  const raw = obj(row.usage);
  return {
    input_tokens: raw.input, output_tokens: raw.output, cache_read_tokens: raw.cacheRead,
    cache_write_tokens: raw.cacheWrite, total_tokens: raw.totalTokens, cost: obj(raw.cost).total,
  };
}

export function partialAssets(part: Row): { channel: Channel; id: string; detail: Row }[] {
  const assets: ReturnType<typeof partialAssets> = [];
  const reuse = rows(part.reuse_tool_result);
  for (const detail of reuse) {
    const id = str(detail.source_action_id);
    if (id) assets.push({ channel: 'tool_reuse', id, detail });
  }
  for (const detail of rows(part.results)) {
    const id = str(detail.id);
    if (!id) continue;
    if (Array.isArray(detail.files) && detail.files.length) assets.push({ channel: 'file_transfer', id, detail });
    if (str(detail.notification) && !reuse.some(r => r.source_action_id === id)) assets.push({ channel: 'notification', id, detail });
  }
  const modelAction = str(part.model_action_id);
  if (part.model_output != null && modelAction) assets.push({ channel: 'model_output', id: modelAction, detail: obj(part.model_output) });
  return assets;
}

interface Attempt {
  command_id?: string;
  validation_id?: number;
  disposition?: string;
  target_branch_id?: string;
  target_action_id?: string;
  receipt: 'accepted' | 'rejected' | 'unverifiable';
  native_entry_ids: string[];
  reused_tool: boolean;
  promote_command_id?: string;
  evidence_conflict?: boolean;
  status?: string;
}
interface Delivery {
  source_branch_id: string;
  source_action_id: string;
  channel: Channel;
  attempts: Attempt[];
  suppressed_in_requests: { branch_id: string; request_id: string }[];
  requests: { branch_id: string; action_id?: string; request_id: string; copies: number; context_chars: number | null;
    context_tokens: number | null; retry_of?: string; downstream: 'explicit_reference' | 'unverifiable' }[];
}

export function reconcile(runDir: string) {
  const { events, sessionFiles, driver } = resolveRunLedger(runDir, true);
  const nativeFiles = sessionFiles.filter(file => existsSync(file));
  const representations = new Map<string, Row[]>();
  const addEntry = (candidate: unknown, entryId?: string) => {
    const entry = obj(candidate), details = obj(entry.details);
    const origin = obj(entry.ascoutDelivery ?? details.ascoutDelivery ?? (entry.customType === 'notification'
      ? { ...details, channel: 'notification' } : undefined));
    const nativeId = entryId ?? str(entry.id);
    if (!nativeId || !str(origin.command_id) || !str(origin.action_id) ||
        !['notification', 'native_message'].includes(String(origin.channel))) return;
    const id = key(origin.command_id, origin.action_id), list = representations.get(id) ?? [];
    if (!list.some(x => x.id === nativeId)) list.push({ ...origin, id: nativeId });
    representations.set(id, list);
  };
  if (driver === 'pi') for (const file of nativeFiles) for (const entry of readJsonLines(file)) addEntry(entry);
  const unmatched_model_outputs = new Set<string>();
  const deliveries = new Map<string, Delivery>();
  const commands = new Map<string, Row>();
  const requests = new Map<string, Row>();
  const finished = new Map<string, Row[]>();
  const indexedRequests = new Map<string, Set<string>>();
  for (const event of events) {
    const row = obj(event.observation ?? event);
    if (!['model_request', 'model_usage', 'usage', 'model_finished', 'action_started', 'action_finished'].includes(String(row.event ?? row.message)) ||
        !str(row.request_id) || !str(row.action_id)) continue;
    const id = key(row.branch_id, row.action_id), ids = indexedRequests.get(id) ?? new Set<string>();
    ids.add(String(row.request_id));
    indexedRequests.set(id, ids);
  }
  const settlements: Row[] = [];
  const hits = new Set<string>();
  const discarded = new Set<string>();
  const calls = new Map<string, { branch_id: string | undefined; action_id: string | undefined; request_id?: string;
    role?: Role; usage?: Row; status?: string; synthetic?: boolean }>();
  let authority: string | undefined;

  for (const [index, event] of events.entries()) {
    const row = obj(event.observation ?? event);
    const message = row.event ?? row.message;
    const branch = str(row.branch_id);
    const action = str(row.action_id);
    const request = str(row.request_id);
    const command = str(row.command_id);
    const id = key(branch, action);
    if (branch && (message === 'authority_changed' || (message === 'branch_created' && row.role === 'authority'))) authority = branch;
    if (branch && message === 'status_changed' && ['discarded', 'cancelled', 'failed', 'preempted'].includes(String(row.status))) discarded.add(branch);
    if (message === 'settlement') {
      const amount = (value: unknown) => ({ measured: num(obj(value).measured) ?? null, estimated: num(obj(value).estimated) ?? null });
      settlements.push({ branch_id: branch, disposition: row.disposition, hit: row.hit,
        time_ms: amount(row.time_ms), money: amount(row.money), currency: row.currency });
      if (branch && row.disposition !== 'NotSelected') {
        if (row.hit === true) hits.add(branch);
        else if (row.disposition === 'Discard') discarded.add(branch);
      }
    }
    if (message === 'transcript') addEntry(row.entry, str(row.session_entry_id));
    if (message === 'command_result' && command) commands.set(command, row);
    if (message === 'model_request' && branch && request) requests.set(key(branch, request), row);
    if (branch && action && message === 'action_finished') {
      const entries = finished.get(id) ?? [];
      entries.push(row);
      finished.set(id, entries);
    }
    if (message === 'policy_model_usage') {
      calls.set(key('policy', branch, request ?? index), { branch_id: branch, action_id: action, request_id: request, role: 'policy_model', usage: usage(row), status: str(row.status) });
      continue;
    }
    const isUsage = message === 'model_usage' || message === 'usage';
    const isModelAction = message === 'model_finished' || ((message === 'action_started' || message === 'action_finished') && row.action_kind === 'model_inference');
    if (!isUsage && !isModelAction && message !== 'model_request') continue;
    const identified = indexedRequests.get(id);
    // Unkeyed lifecycle observations can describe one known call, but cannot
    // identify which retry they describe. Never collapse identified retries.
    if (!request && identified && identified.size > 1) continue;
    const requestId = request ?? identified?.values().next().value;
    const callId = requestId ? key('request', branch, requestId) : action ? key('action', branch, action) :
      key('usage', branch, row.started_at_ms ?? index, row.finished_at_ms);
    const existing = calls.get(callId);
    const call = existing ?? { branch_id: branch, action_id: action, request_id: requestId };
    if (row.authority === true || (!existing && branch && branch === authority)) call.role = 'authority';
    if (isUsage) {
      const normalized = message === 'usage' ? usage(row) : row;
      call.usage = { ...call.usage, ...Object.fromEntries([...tokens, 'cost'].flatMap(k => normalized[k] == null ? [] : [[k, normalized[k]]])) };
    }
    call.status = str(row.status) ?? call.status;
    call.synthetic ||= row.synthetic === true || obj(row.evidence).reused_model_output === true;
    calls.set(callId, call);
  }

  const secondStages = new Set(events.flatMap(event => str(obj(event).promote_command_id) ?? []));
  for (const event of events) {
    const row = obj(event), part = obj(row.part);
    const source = str(row.branch_id);
    if (!source || !['Yield', 'Salvage'].includes(String(part.intent ?? row.disposition))) continue;
    const command = str(row.command_id);
    const ack = command ? commands.get(command) : undefined;
    const target = str(row.target_branch_id);
    const runtime = obj(obj(row.outcome).part_results);
    const selected = new Set(Array.isArray(runtime.results) ? runtime.results : []);
    const sent = rows(row.sent_reuse_tool_result);
    const entries = (id: string) => command ? (representations.get(key(command, id)) ?? [])
      .filter(entry => entry.source_branch_id == null || entry.source_branch_id === source) : [];
    if (part.model_output != null && !str(part.model_action_id)) unmatched_model_outputs.add(key(source, row.validation_id, command));
    const assets = partialAssets(part);
    for (const result of rows(part.results)) {
      const id = str(result.id);
      if (id && entries(id).some(entry => entry.channel === 'native_message')) assets.push({channel:'native_message', id, detail:result});
    }
    for (const asset of assets) {
      if (asset.channel === 'model_output' && command && secondStages.has(command)) continue;
      const id = key(source, asset.id, asset.channel);
      const delivery = deliveries.get(id) ?? { source_branch_id: source, source_action_id: asset.id, channel: asset.channel,
        attempts: [], requests: [], suppressed_in_requests: [] };
      const native = entries(asset.id).filter(entry => entry.channel === asset.channel);
      const reused = asset.channel === 'tool_reuse' && command && target != null && selected.has(asset.id) &&
        sent.some(mapping => mapping.source_action_id === asset.id && mapping.target_action_id === asset.detail.target_action_id &&
          mapping.model_action_id === asset.detail.model_action_id) &&
        finished.get(key(target, asset.detail.target_action_id))?.some(fact => {
          const evidence = obj(fact.evidence), origin = obj(evidence.reused_tool_origin);
          return evidence.reused_tool_result === true && origin.command_id === command &&
            origin.source_branch_id === source && origin.source_action_id === asset.id;
        }) === true;
      const synthetic = asset.channel === 'model_output' && target != null && str(row.target_action_id) != null &&
        finished.get(key(target, row.target_action_id))?.some(fact => obj(fact.evidence).reused_model_output === true) === true;
      const accepted = native.length > 0 || reused === true || synthetic || (asset.channel === 'file_transfer' && selected.has(asset.id));
      const rejected = Object.hasOwn(row, 'runtime_promote_error') ||
        ['failed', 'rejected', 'timeout', 'cancelled', 'canceled', 'aborted'].includes(String(ack?.status));
      delivery.attempts.push({ command_id: command, validation_id: num(row.validation_id), disposition: str(part.intent ?? row.disposition),
        target_branch_id: target, target_action_id: str(row.target_action_id ?? asset.detail.target_action_id),
        receipt: rejected ? 'rejected' : accepted ? 'accepted' : 'unverifiable',
        native_entry_ids: native.map(e => String(e.id)), reused_tool: !rejected && reused === true, status: str(ack?.status),
        promote_command_id: str(row.promote_command_id), evidence_conflict: rejected && accepted || undefined });
      if (accepted && !rejected) hits.add(source);
      deliveries.set(id, delivery);
    }
  }

  const requestAssets = new Map<string, Delivery>();
  for (const delivery of deliveries.values()) for (const attempt of delivery.attempts) {
    if (attempt.command_id) requestAssets.set(key(attempt.command_id, delivery.source_action_id, delivery.channel), delivery);
  }
  let recordedAuthorityRequests = 0;
  const syntheticRequests: Row[] = [];
  for (const request of requests.values()) {
    if (request.synthetic === true) { syntheticRequests.push(request); continue; }
    if (request.authority !== true || !(Array.isArray(request.messages) || rows(request.assets).length || rows(request.suppressed_assets).length)) continue;
    recordedAuthorityRequests++;
    const group = new Map<Delivery, Row[]>();
    for (const item of rows(request.suppressed_assets)) {
      const delivery = requestAssets.get(key(item.command_id, item.action_id, item.channel));
      if (delivery && (item.source_branch_id == null || item.source_branch_id === delivery.source_branch_id)) {
        delivery.suppressed_in_requests.push({ branch_id: String(request.branch_id), request_id: String(request.request_id) });
      }
    }
    for (const item of rows(request.assets)) {
      const delivery = requestAssets.get(key(item.command_id, item.action_id, item.channel));
      if (!delivery || item.source_branch_id != null && item.source_branch_id !== delivery.source_branch_id) continue;
      const values = group.get(delivery) ?? [];
      values.push(item);
      group.set(delivery, values);
    }
    const measure = (items: Row[], field: string) => items.every(x => num(x[field]) !== undefined)
      ? items.reduce((sum, x) => sum + num(x[field])!, 0) : null;
    for (const [delivery, items] of group) delivery.requests.push({ branch_id: String(request.branch_id), action_id: str(request.action_id),
      request_id: String(request.request_id), copies: items.length, retry_of: str(request.retry_of),
      context_chars: measure(items, 'context_chars'), context_tokens: measure(items, 'context_tokens'),
      downstream: items.some(x => x.explicit_reference === true) ? 'explicit_reference' : 'unverifiable' });
  }

  const by_role = Object.fromEntries(roles.map(role => [role, emptyBill()])) as Record<Role, Bill>;
  const missing = [], billedCalls = [];
  const granularity = new Set<string>();
  for (const call of calls.values()) {
    if (call.synthetic) continue;
    granularity.add(call.request_id ? 'request' : call.action_id ? 'action' : 'unidentified');
    const role = call.role ?? (call.branch_id && hits.has(call.branch_id) ? 'hit_candidate' :
      call.branch_id && (discarded.has(call.branch_id) || call.status === 'cancelled' || call.status === 'canceled') ? 'discarded_candidate' : 'unclassified');
    const bill = by_role[role];
    bill.calls++;
    for (const field of tokens) bill[field] += num(call.usage?.[field]) ?? 0;
    const cost = num(call.usage?.cost);
    const zeroPlaceholder = cost === 0 && ['cancelled', 'canceled', 'aborted', 'failed'].includes(call.status ?? '') &&
      tokens.every(field => (num(call.usage?.[field]) ?? 0) === 0);
    const knownCost = cost !== undefined && cost >= 0 && !zeroPlaceholder ? cost : null;
    const identity = {branch_id:call.branch_id, action_id:call.action_id, request_id:call.request_id, role, status:call.status};
    billedCalls.push({ ...identity, cost_usd: knownCost });
    if (knownCost !== null) bill.known_cost_usd += knownCost;
    else {
      bill.missing_cost_calls++;
      bill.cost_complete = false;
      missing.push({ ...identity,
        reason: zeroPlaceholder ? 'aborted_zero_placeholder' : call.usage ? 'cost_not_reported' : 'usage_not_reported' });
    }
  }
  const total = emptyBill();
  for (const role of roles) addBill(total, by_role[role]);
  if (!total.calls) total.cost_complete = false;
  const channels_report = Object.fromEntries(channels.map(channel => {
    const assets = [...deliveries.values()].filter(d => d.channel === channel);
    return [channel, { intended: assets.length, independent_deliveries: assets.filter(d => d.attempts.some(a => a.receipt === 'accepted')).length,
      requests_carrying: new Set(assets.flatMap(d => d.requests.map(r => key(r.branch_id, r.request_id)))).size,
      asset_request_occurrences: assets.reduce((n, d) => n + d.requests.length, 0),
      captured_context_copies: assets.reduce((n, d) => n + d.requests.reduce((sum, r) => sum + r.copies, 0), 0),
      known_context_chars: assets.reduce((n, d) => n + d.requests.reduce((sum, r) => sum + (r.context_chars ?? 0), 0), 0),
      known_context_tokens: assets.reduce((n, d) => n + d.requests.reduce((sum, r) => sum + (r.context_tokens ?? 0), 0), 0),
      missing_context_token_occurrences: assets.reduce((n, d) => n + d.requests.filter(r => r.context_tokens === null).length, 0),
      assets: assets.map(d => ({ ...d, downstream: d.attempts.some(a => a.reused_tool) ? 'tool_substitution'
        : d.requests.some(r => r.downstream === 'explicit_reference') ? 'explicit_reference' : 'unverifiable' })) }];
  }));
  return { run_dir: runDir, driver, native_session_available: nativeFiles.length > 0, native_sessions_missing: sessionFiles.filter(file => !nativeFiles.includes(file)),
    recorded_authority_requests: recordedAuthorityRequests,
    synthetic_requests: syntheticRequests.length, visibility_coverage: recordedAuthorityRequests ? 'recorded_requests_only' : 'unverifiable', channels: channels_report,
    unmatched_model_outputs: { count: unmatched_model_outputs.size, receipt: 'unverifiable' },
    bill: { ...total, bill_granularity: granularity.size > 1 ? 'mixed' : [...granularity][0] ?? 'unobserved', by_role, call_details: billedCalls, missing },
    settlement_diagnostics: settlements };
}

if (import.meta.main) {
  const { positionals, values } = parseArgs({ allowPositionals: true, options: { json: { type: 'boolean' } } });
  if (!positionals.length) throw Error('usage: node tools/eval/reconcile.ts RUN_DIR [...] [--json]');
  const reports = positionals.map(reconcile);
  output(reports.length === 1 ? reports[0] : reports, values.json);
}
