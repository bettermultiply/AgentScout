#!/usr/bin/env node
import { existsSync } from 'node:fs';
import { resolveRunLedger, readJsonLines } from '../replay/recording.ts';
import { key, num, obj, output, parseArgs, rows, str } from './common.ts';
import type { Row } from './common.ts';

const channels = ['tool_reuse', 'file_transfer', 'model_output', 'notification'] as const;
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
  if (part.model_output != null) assets.push({ channel: 'model_output', id: str(part.model_action_id) ?? 'model_output', detail: obj(part.model_output) });
  return assets;
}

interface Attempt {
  command_id?: string;
  validation_id?: number;
  disposition?: string;
  target_branch_id?: string;
  receipt: 'accepted' | 'rejected' | 'unverifiable';
  native_entry_ids: string[];
  reused_tool: boolean;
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
  const notifications = new Map<string, Row[]>();
  const addEntry = (candidate: unknown, branch?: string) => {
    const entry = obj(candidate), details = obj(entry.details);
    if (entry.customType !== 'notification' || !str(entry.id) || !str(details.command_id) || !str(details.action_id)) return;
    const id = key(details.command_id, details.action_id), list = notifications.get(id) ?? [];
    if (!list.some(x => x.id === entry.id)) list.push({ ...entry, branch_id: branch });
    notifications.set(id, list);
  };
  if (driver === 'pi') for (const file of nativeFiles) for (const entry of readJsonLines(file)) addEntry(entry);
  const deliveries = new Map<string, Delivery>();
  const commands = new Map<string, Row>();
  const requests = new Map<string, Row>();
  const syntheticActions = new Set<string>();
  const finished = new Map<string, Row>();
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
    if (message === 'transcript' && driver !== 'pi') addEntry(row.entry, branch);
    if (message === 'command_result' && command) commands.set(command, row);
    if (message === 'model_request' && branch && request) {
      requests.set(key(branch, request), row);
      if (action && row.synthetic === true) syntheticActions.add(id);
    }
    if (branch && action && message === 'action_finished') finished.set(id, row);
    if (message === 'policy_model_usage') {
      calls.set(key('policy', request ?? index), { branch_id: branch, action_id: action, request_id: request, role: 'policy_model', usage: usage(row), status: str(row.status) });
      continue;
    }
    const isUsage = message === 'model_usage' || message === 'usage';
    const isModelAction = message === 'model_finished' || ((message === 'action_started' || message === 'action_finished') && row.action_kind === 'model_inference');
    if (!isUsage && !isModelAction) continue;
    // Native usage and its observation mirror are one call. Without an action ID
    // use the native row if present (current writers always emit that row too).
    if (isUsage && !action && message === 'model_usage') continue;
    const callId = action ? id : key(branch, index);
    const existing = calls.get(callId);
    const call = existing ?? { branch_id: branch, action_id: action };
    if (!existing && branch === authority) call.role = 'authority';
    if (isUsage) call.usage = { ...call.usage, ...Object.fromEntries(Object.entries(message === 'usage' ? usage(row) : row).filter(([, v]) => v != null)) };
    call.status = str(row.status) ?? call.status;
    call.synthetic ||= obj(row.evidence).reused_model_output === true;
    calls.set(callId, call);
  }

  for (const event of events) {
    const row = obj(event), part = obj(row.part);
    const source = str(row.branch_id);
    if (!source || !['Yield', 'Salvage'].includes(String(part.intent ?? row.disposition))) continue;
    const command = str(row.command_id);
    const ack = command ? commands.get(command) : undefined;
    const target = str(row.target_branch_id);
    const runtime = obj(obj(row.outcome).part_results);
    for (const asset of partialAssets(part)) {
      const id = key(source, asset.id, asset.channel);
      const delivery = deliveries.get(id) ?? { source_branch_id: source, source_action_id: asset.id, channel: asset.channel,
        attempts: [], requests: [], suppressed_in_requests: [] };
      const native = asset.channel === 'notification' && command ? notifications.get(key(command, asset.id)) ?? [] : [];
      const reused = asset.channel === 'tool_reuse' && target != null &&
        obj(finished.get(key(target, asset.detail.target_action_id))?.evidence).reused_tool_result === true;
      const synthetic = asset.channel === 'model_output' && target != null && str(row.target_action_id) != null &&
        obj(finished.get(key(target, row.target_action_id))?.evidence).reused_model_output === true;
      const accepted = native.length > 0 || reused || synthetic || (asset.channel === 'file_transfer' &&
        Array.isArray(runtime.results) && runtime.results.includes(asset.id));
      const rejected = row.runtime_promote_error != null || ['failed', 'rejected'].includes(String(ack?.status));
      delivery.attempts.push({ command_id: command, validation_id: num(row.validation_id), disposition: str(part.intent ?? row.disposition),
        target_branch_id: target, receipt: accepted ? 'accepted' : rejected ? 'rejected' : 'unverifiable',
        native_entry_ids: native.map(e => String(e.id)), reused_tool: reused, status: str(ack?.status) });
      if (accepted) hits.add(source);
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
    if (request.authority !== true) continue;
    recordedAuthorityRequests++;
    const group = new Map<Delivery, Row[]>();
    for (const item of rows(request.suppressed_assets)) {
      const delivery = requestAssets.get(key(item.command_id, item.action_id, item.channel));
      delivery?.suppressed_in_requests.push({ branch_id: String(request.branch_id), request_id: String(request.request_id) });
    }
    for (const item of rows(request.assets)) {
      const delivery = requestAssets.get(key(item.command_id, item.action_id, item.channel));
      if (!delivery) continue;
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
  const missing = [];
  for (const call of calls.values()) {
    if (call.synthetic || syntheticActions.has(key(call.branch_id, call.action_id))) continue;
    const role = call.role ?? (call.branch_id && hits.has(call.branch_id) ? 'hit_candidate' :
      call.branch_id && (discarded.has(call.branch_id) || call.status === 'cancelled' || call.status === 'canceled') ? 'discarded_candidate' : 'unclassified');
    const bill = by_role[role];
    bill.calls++;
    for (const field of tokens) bill[field] += num(call.usage?.[field]) ?? 0;
    const cost = num(call.usage?.cost);
    if (cost !== undefined) bill.known_cost_usd += cost;
    else {
      bill.missing_cost_calls++;
      bill.cost_complete = false;
      missing.push({ branch_id: call.branch_id, action_id: call.action_id, request_id: call.request_id, role, status: call.status,
        reason: call.usage ? 'cost_not_reported' : 'usage_not_reported' });
    }
  }
  const total = emptyBill();
  for (const role of roles) addBill(total, by_role[role]);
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
    bill: { ...total, by_role, missing }, settlement_diagnostics: settlements };
}

if (import.meta.main) {
  const { positionals, values } = parseArgs({ allowPositionals: true, options: { json: { type: 'boolean' } } });
  if (!positionals.length) throw Error('usage: node tools/eval/reconcile.ts RUN_DIR [...] [--json]');
  const reports = positionals.map(reconcile);
  output(reports.length === 1 ? reports[0] : reports, values.json);
}
