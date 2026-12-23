import { nonnegative, num, obj, required } from './common.ts';
import type { Row } from './common.ts';

export class ModelBudget {
  readonly maxCalls: number;
  readonly maxCost: number;
  readonly approvalNote?: string;
  readonly calls: { id: string; reserved_usd: number; status: 'in_flight' | 'settled' | 'unsettled'; cost_usd?: number; error?: string }[] = [];
  #committed = 0;
  stopReason?: string;

  readonly reserve: number;

  constructor(flags: Row, http: boolean) {
    if (http && (flags['allow-live-model'] !== true || !String(flags['approval-note'] ?? '').trim() ||
        ['max-calls', 'max-cost-usd', 'reserve-cost-usd'].some(flag => flags[flag] === undefined))) {
      throw Error('HTTP models require --allow-live-model, --max-calls, --max-cost-usd, --reserve-cost-usd, and --approval-note');
    }
    this.reserve = nonnegative(flags['reserve-cost-usd'] ?? 0, 'reserve-cost-usd');
    if (http && !this.reserve) throw Error('HTTP models require a positive --reserve-cost-usd');
    this.maxCalls = nonnegative(flags['max-calls'] ?? 100, 'max-calls', true);
    this.maxCost = nonnegative(flags['max-cost-usd'] ?? 0, 'max-cost-usd');
    this.approvalNote = typeof flags['approval-note'] === 'string' ? flags['approval-note'] : undefined;
  }

  async call(id: string, send: () => Promise<Row>) {
    const reserve = this.reserve;
    if (this.stopReason) return;
    if (this.calls.length >= this.maxCalls) { this.stopReason = 'max_calls'; return; }
    if (reserve > this.maxCost - this.#committed) { this.stopReason = 'max_cost_usd'; return; }
    this.#committed += reserve;
    const record: ModelBudget['calls'][number] = { id, reserved_usd: reserve, status: 'in_flight' };
    this.calls.push(record);
    try {
      const response = await send();
      const usage = obj(response.usage);
      const cost = num(usage.cost_usd ?? obj(usage.cost).total ?? usage.cost ?? response.cost_usd);
      if (cost !== undefined && cost >= 0) {
        record.status = 'settled';
        record.cost_usd = cost;
        this.#committed += cost - reserve;
        if (cost > reserve) this.stopReason = 'provider_exceeded_reservation';
      } else record.status = 'unsettled'; // Do not release a reservation without confirmed cost.
      return { response, cost_usd: record.cost_usd };
    } catch (err) {
      record.status = 'unsettled';
      record.error = String(err);
      this.stopReason = 'request_failed';
      return { error: record.error };
    }
  }

  report() {
    return { stop_reason: this.stopReason, calls: this.calls, approval_note: this.approvalNote,
      known_cost_usd: this.calls.reduce((sum, call) => sum + (call.cost_usd ?? 0), 0),
      missing_cost_calls: this.calls.filter(call => call.status !== 'settled').length,
      cost_complete: this.calls.every(call => call.status === 'settled') };
  }
}

export function modelEndpoint(raw: unknown) {
  const endpoint = new URL(required(raw, 'endpoint'));
  if (!['http:', 'https:'].includes(endpoint.protocol) || endpoint.username || endpoint.password) throw Error('Invalid HTTP model endpoint');
  return endpoint;
}

export async function postModel(endpoint: URL, body: Row, headers: Record<string, string>, signal: AbortSignal) {
  const response = await fetch(endpoint, { method: 'POST', headers: { 'content-type': 'application/json', ...headers },
    body: JSON.stringify(body), redirect: 'error', signal });
  if (!response.ok) throw Error(`Model endpoint returned HTTP ${response.status}`);
  const result: unknown = await response.json();
  if (!result || typeof result !== 'object' || Array.isArray(result)) throw Error('Invalid model response');
  return obj(result);
}
