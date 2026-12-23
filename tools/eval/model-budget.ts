import { once } from 'node:events';
import { randomBytes } from 'node:crypto';
import { createServer } from 'node:http';
import type { IncomingMessage, ServerResponse } from 'node:http';
import type { AddressInfo } from 'node:net';
import { nonnegative, num, obj, required, rows } from './common.ts';
import type { Row } from './common.ts';

// Keep decimal USD arithmetic exact, including when the CLI reserve is tiny
// relative to the amount already reserved. Finite JS numbers need at most
// 324 decimal places in their shortest round-tripping representation.
function usdUnits(amount: number) {
  const [decimal, exponent = '0'] = String(amount).split('e');
  const [whole, fraction = ''] = decimal.split('.');
  return BigInt(whole + fraction) * 10n ** BigInt(324 + Number(exponent) - fraction.length);
}

export class ModelBudget {
  readonly maxCalls: number;
  readonly maxCost: number;
  readonly approvalNote?: string;
  readonly calls: { id: string; reserved_usd: number; status: 'in_flight' | 'settled' | 'unsettled'; cost_usd?: number; error?: string }[] = [];
  #committed = 0n;
  readonly #maxUnits: bigint;
  readonly #reserveUnits: bigint;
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
    this.#maxUnits = usdUnits(this.maxCost);
    this.#reserveUnits = usdUnits(this.reserve);
    this.approvalNote = typeof flags['approval-note'] === 'string' ? flags['approval-note'] : undefined;
  }

  reserveCall(id: string) {
    const reserve = this.reserve;
    if (this.stopReason) return;
    if (this.calls.length >= this.maxCalls) { this.stopReason = 'max_calls'; return; }
    if (this.#reserveUnits > this.#maxUnits - this.#committed) { this.stopReason = 'max_cost_usd'; return; }
    this.#committed += this.#reserveUnits;
    const record: ModelBudget['calls'][number] = { id, reserved_usd: reserve, status: 'in_flight' };
    this.calls.push(record);
    return record;
  }

  observeExcess(record: ModelBudget['calls'][number], cost: number) {
    // Keep the highest excess even if the response later fails or reports a lower amount.
    if (cost <= (record.cost_usd ?? record.reserved_usd)) return false;
    this.#committed += usdUnits(cost) - usdUnits(record.cost_usd ?? record.reserved_usd);
    record.cost_usd = cost;
    this.stopReason = 'provider_exceeded_reservation';
    return true;
  }

  settle(record: ModelBudget['calls'][number], cost?: number) {
    if (cost === undefined) {
      record.status = 'unsettled'; // Do not release a reservation without confirmed cost.
      return;
    }
    this.observeExcess(record, cost);
    if (record.cost_usd === undefined) {
      record.cost_usd = cost;
      this.#committed += usdUnits(cost) - this.#reserveUnits;
    }
    record.status = 'settled';
  }

  async call(id: string, send: () => Promise<Row>) {
    const record = this.reserveCall(id);
    if (!record) return;
    try {
      const response = await send();
      this.settle(record, responseCost(response));
      return { response, cost_usd: record.cost_usd };
    } catch (err) {
      record.status = 'unsettled';
      record.error = String(err);
      this.stopReason ??= 'request_failed';
      return { error: record.error };
    }
  }

  report() {
    return { stop_reason: this.stopReason, calls: this.calls, approval_note: this.approvalNote,
      max_calls: this.maxCalls, max_cost_usd: this.maxCost, reserve_cost_usd: this.reserve,
      known_cost_usd: this.calls.reduce((sum, call) => sum + (call.cost_usd ?? 0), 0),
      missing_cost_calls: this.calls.filter(call => call.status !== 'settled').length,
      cost_complete: this.calls.every(call => call.status === 'settled') };
  }
}

function responseCost(response: Row) {
  for (const data of [response, obj(response.response), obj(response.message), obj(response.error)]) {
    const usage = obj(data.usage);
    const cost = num(usage.cost_usd ?? obj(usage.cost).total ?? usage.cost ?? data.cost_usd);
    if (cost !== undefined && cost >= 0) return cost;
  }
}

export function modelEndpoint(raw: unknown) {
  const endpoint = new URL(required(raw, 'endpoint'));
  if (!['http:', 'https:'].includes(endpoint.protocol) || endpoint.username || endpoint.password) throw Error('Invalid HTTP model endpoint');
  return endpoint;
}

const apiRoutes = {
  'openai-completions': '/chat/completions', 'openai-responses': '/responses', 'anthropic-messages': '/v1/messages',
} as const;

type ModelApi = keyof typeof apiRoutes;

async function forwardEvents(body: ReadableStream<Uint8Array>, api: ModelApi, res: ServerResponse,
    signal: AbortSignal, observe: (cost: number) => void) {
  const decoder = new TextDecoder();
  let partial = '', skipLF = false, event = '', pending = false;
  let data: string[] = [];
  let completed = false, failed = false;
  let cost: number | undefined;
  const parse = (text: string) => {
    if (!text) return;
    // A CR ends the line immediately; an LF in the next chunk may only finish CRLF.
    const input = partial + (skipLF && text.startsWith('\n') ? text.slice(1) : text);
    skipLF = text.endsWith('\r');
    let offset = 0;
    for (const match of input.matchAll(/\r\n?|\n/g)) {
      const line = input.slice(offset, match.index);
      offset = match.index + match[0].length;
      if (!line) {
        const payload = data.join('\n');
        let row: Row = {};
        if (payload && payload !== '[DONE]') {
          try { row = obj(JSON.parse(payload)); } catch { /* not a JSON event */ }
        }
        const observed = responseCost(row);
        if (observed !== undefined) { cost = observed; observe(observed); }
        const is = (type: string) => event === type || row.type === type;
        failed ||= is('error') || row.error != null || (api === 'openai-responses' &&
          (is('response.failed') || is('response.incomplete')));
        if (api === 'openai-completions') {
          completed ||= payload === '[DONE]' || rows(row.choices).some(choice =>
            typeof choice.finish_reason === 'string' && choice.finish_reason.length > 0);
        } else {
          completed ||= !!payload && is(api === 'openai-responses' ? 'response.completed' : 'message_stop');
        }
        data = [];
        event = '';
        pending = false;
      } else if (!line.startsWith(':')) {
        pending = true;
        if (line.startsWith('data:')) data.push(line.slice(5).replace(/^ /, ''));
        else if (line.startsWith('event:')) event = line.slice(6).replace(/^ /, '');
      }
    }
    partial = input.slice(offset);
  };
  const reader = body.getReader();
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      parse(decoder.decode(value, { stream: true }));
      if (!res.write(value)) await once(res, 'drain', { signal });
    }
    parse(decoder.decode());
  } finally {
    reader.releaseLock();
  }
  return { cost, complete: completed && !failed && !pending && !partial };
}

export class BudgetProxy {
  readonly #budget: ModelBudget;
  readonly #providers = new Map<string, { api: ModelApi; endpoint: URL; key?: string; models: Row[] }>();
  readonly #token = randomBytes(32).toString('hex');
  readonly #stop = new AbortController();
  readonly #pending = new Set<Promise<void>>();
  #blocked = 0;
  #rejected = 0;
  readonly #server = createServer((req, res) => {
    const pending = this.#forward(req, res).catch(() => {
      if (res.headersSent) res.destroy();
      else res.writeHead(502).end();
    });
    this.#pending.add(pending);
    void pending.then(() => this.#pending.delete(pending));
  });

  constructor(flags: Row, providers: unknown) {
    this.#budget = new ModelBudget(flags, true);
    for (const [id, raw] of Object.entries(obj(providers))) {
      if (!/^[a-zA-Z0-9][a-zA-Z0-9_-]*$/.test(id)) throw Error('Invalid live provider id');
      const config = obj(raw);
      const api = required(config.api, 'provider.api') as ModelApi;
      if (!Object.hasOwn(apiRoutes, api)) throw Error('Unsupported live provider API');
      const base = modelEndpoint(config.base_url);
      const local = base.hostname === '127.0.0.1';
      if (base.search || base.hash || (!local && base.protocol !== 'https:')) throw Error('Expected an HTTPS provider base_url or a loopback test service');
      const endpoint = new URL(base);
      endpoint.pathname = base.pathname.replace(/\/+$/, '') + apiRoutes[api];
      const key = config.api_key_env === undefined ? undefined : process.env[required(config.api_key_env, 'api_key_env')];
      if (!key && (!local || config.api_key_env !== undefined)) throw Error(`Missing upstream API key for ${id}`);
      const models = rows(config.models).map(model => ({ id: required(model.id, 'model.id'), name: model.name ?? model.id,
        reasoning: model.reasoning === true, input: model.input ?? ['text'], contextWindow: nonnegative(model.contextWindow, 'model.contextWindow', true),
        maxTokens: nonnegative(model.maxTokens, 'model.maxTokens', true),
        ...(model.cost === undefined ? {} : { cost: model.cost }),
        ...(model.compat === undefined ? {} : { compat: model.compat }),
      }));
      if (!models.length || new Set(models.map(model => model.id)).size !== models.length || models.some(m => !m.contextWindow || !m.maxTokens)) {
        throw Error(`Expected unique models with positive contextWindow and maxTokens for ${id}`);
      }
      this.#providers.set(id, { api, endpoint, key, models });
    }
    if (!this.#providers.size) throw Error('Expected authorized live_providers');
  }

  async start() {
    const ready = once(this.#server, 'listening');
    this.#server.listen(0, '127.0.0.1');
    await ready;
  }

  async close() {
    const closed = new Promise<void>(resolve => this.#server.close(() => resolve()));
    this.#server.closeAllConnections();
    await closed;
    await Promise.all(this.#pending);
  }

  get signal() { return this.#stop.signal; }

  get stopReason() { return this.#budget.stopReason; }

  configure() {
    const url = `http://127.0.0.1:${(this.#server.address() as AddressInfo).port}/proxy`;
    const connection = { ASCOUT_EVAL_PROXY_URL: url, ASCOUT_EVAL_PROXY_TOKEN: this.#token };
    const env: NodeJS.ProcessEnv = { ...connection };
    const providers = Object.fromEntries([...this.#providers].map(([id, { api, models }]) => {
      const baseUrl = `${url}/${id}`;
      const prefix = api === 'anthropic-messages' ? 'ANTHROPIC' : 'OPENAI';
      env[`${prefix}_BASE_URL`] ??= baseUrl;
      env[`${prefix}_API_KEY`] = this.#token;
      return [id, { api, models, baseUrl, apiKey: this.#token }];
    }));
    return { models: { providers }, connection, env };
  }

  report() {
    const report = this.#budget.report();
    return { ...report, intercepted_calls: report.calls.length + this.#blocked + this.#rejected,
      forwarded_calls: report.calls.length, blocked_calls: this.#blocked, rejected_calls: this.#rejected,
      settled_calls: report.calls.length - report.missing_cost_calls, unsettled_calls: report.missing_cost_calls };
  }

  async #forward(req: IncomingMessage, res: ServerResponse) {
    const reject = (code: number) => { this.#rejected++; res.writeHead(code).end(); };
    if (req.headers.authorization !== `Bearer ${this.#token}` && req.headers['x-api-key'] !== this.#token) return reject(401);
    const match = /^\/proxy\/([a-zA-Z0-9_-]+)(\/[^?]*)$/.exec(req.url ?? '');
    const provider = match && this.#providers.get(match[1]);
    if (req.method !== 'POST' || !provider || match[2] !== apiRoutes[provider.api]) return reject(404);
    const cancel = new AbortController();
    res.once('close', () => { if (!res.writableEnded) cancel.abort(); });
    let payload: Row;
    try {
      const chunks: Buffer[] = [];
      let bytes = 0;
      for await (const chunk of req.iterator({ destroyOnReturn: false })) {
        bytes += chunk.length;
        if (bytes > 16 * 1024 * 1024) { req.resume(); return reject(413); }
        chunks.push(chunk);
      }
      payload = obj(JSON.parse(Buffer.concat(chunks).toString()));
    } catch { return reject(400); }
    if (cancel.signal.aborted || res.destroyed) return reject(400);
    if (!provider.models.some(model => model.id === payload.model)) return reject(403);
    const record = this.#budget.reserveCall(`${match[1]}/${payload.model}/${this.#budget.calls.length + 1}`);
    if (!record) {
      this.#blocked++;
      res.writeHead(429).end();
      this.#stop.abort(this.stopReason);
      return;
    }
    const observe = (cost: number) => {
      if (this.#budget.observeExcess(record, cost)) this.#stop.abort(this.stopReason);
    };
    try {
      const headers: Record<string, string> = { 'content-type': 'application/json' };
      if (provider.api === 'anthropic-messages') {
        headers['anthropic-version'] = '2023-06-01';
        const beta = req.headers['anthropic-beta'];
        if (typeof beta === 'string') headers['anthropic-beta'] = beta;
        if (provider.key) headers['x-api-key'] = provider.key;
      } else if (provider.key) headers.authorization = `Bearer ${provider.key}`;
      const upstream = await fetch(provider.endpoint, { method: 'POST', headers, body: JSON.stringify(payload),
        redirect: 'error', signal: cancel.signal });
      const type = upstream.headers.get('content-type') ?? 'application/octet-stream';
      if (!upstream.ok) record.error = `upstream returned HTTP ${upstream.status}`;
      res.writeHead(upstream.status, { 'content-type': type });
      const settle = (cost?: number) => this.#budget.settle(record,
        upstream.ok && !cancel.signal.aborted && !res.destroyed ? cost : undefined);
      if (type.toLowerCase().startsWith('text/event-stream') && upstream.body) {
        const { cost, complete } = await forwardEvents(upstream.body, provider.api, res, cancel.signal, observe);
        if (!complete) record.error ??= 'upstream event stream did not complete normally';
        settle(complete ? cost : undefined);
        res.end();
      } else {
        const bytes = Buffer.from(await upstream.arrayBuffer());
        let cost: number | undefined;
        try { cost = responseCost(obj(JSON.parse(bytes.toString()))); } catch { /* no explicit cost */ }
        if (cost !== undefined) observe(cost);
        settle(cost);
        res.end(bytes);
      }
    } catch (error) {
      if (record.status === 'in_flight') this.#budget.settle(record);
      if (!cancel.signal.aborted) record.error ??= 'upstream request or response failed';
      throw error;
    }
  }
}

export async function postModel(endpoint: URL, body: Row, headers: Record<string, string>, signal: AbortSignal) {
  const response = await fetch(endpoint, { method: 'POST', headers: { 'content-type': 'application/json', ...headers },
    body: JSON.stringify(body), redirect: 'error', signal });
  if (!response.ok) throw Error(`Model endpoint returned HTTP ${response.status}`);
  const result: unknown = await response.json();
  if (!result || typeof result !== 'object' || Array.isArray(result)) throw Error('Invalid model response');
  return obj(result);
}
