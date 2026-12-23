#!/usr/bin/env node
import path from 'node:path';
import { resolveRunLedger } from '../replay/recording.ts';
import { stable } from '../replay/normalize.ts';
import { jsonFile, key, nonnegative, num, obj, options, output, parseArgs, random, required, rows, str } from './common.ts';
import type { Row } from './common.ts';
import { ModelBudget, modelEndpoint, postModel } from './model-budget.ts';

function freezeCase(input: Row, base: string) {
  const run = path.resolve(base, required(input.run_dir, 'run_dir'));
  const command = required(input.command_id, 'command_id');
  const action = required(input.source_action_id, 'source_action_id');
  const branch = required(input.branch_id, 'branch_id');
  const requestId = required(input.request_id, 'request_id');
  const ledger = resolveRunLedger(run, true).events.map(obj);
  const points = ledger.filter(row => row.command_id === command && row.part != null);
  if (!points.length) throw Error(`No partial disposition for ${command}`);
  const point = points[0];
  const source = required(point.branch_id, 'source branch');
  const text = required(rows(obj(point.part).results).find(r => r.id === action)?.notification, 'notification');
  const aliases = new Set(ledger.filter(row => row.branch_id === source && rows(obj(row.part).results).some(r => r.id === action))
    .flatMap(row => str(row.command_id) ?? []));
  for (const row of ledger.filter(row => aliases.has(String(row.command_id)) && row.part != null)) {
    const part = obj(row.part);
    if (row.branch_id !== source || !['Salvage', 'Yield'].includes(String(part.intent)) || part.model_output != null ||
        rows(part.reuse_tool_result).length || rows(part.results).some(r => !Array.isArray(r.files) || r.files.length)) {
      throw Error(`${row.command_id} is not a pure text Salvage/Yield delivery`);
    }
  }
  const aliasOrigin = (origin: Row) => aliases.has(String(origin.command_id)) &&
    (origin.source_branch_id == null || origin.source_branch_id === source);
  const sameOrigin = (origin: Row) => aliasOrigin(origin) && origin.action_id === action;
  const carries = (origin: Row) => sameOrigin(origin) && origin.channel === 'notification';
  const authorityRequests = ledger.filter(row => row.message === 'model_request' && row.authority === true && row.synthetic === false);
  const origins = (row: Row) => [...rows(row.assets), ...rows(row.messages).map(entry => obj(entry.origin))];
  const nonNotification = (origin: Row) => aliasOrigin(origin) && origin.channel !== 'notification';
  if (ledger.some(row => nonNotification(obj(obj(row.entry).ascoutDelivery))) ||
      authorityRequests.some(row => origins(row).some(nonNotification))) {
    throw Error(`${command} has a non-notification delivery alias`);
  }
  const request = authorityRequests.find(row => origins(row).some(carries));
  if (request && (request.branch_id !== branch || request.request_id !== requestId)) {
    throw Error(`${requestId} is not the first real authority request carrying this notification`);
  }
  if (!request || !Array.isArray(request.messages)) {
    throw Error(`${requestId} requires a frozen, real authority request with message provenance`);
  }
  const withNotification: Row[] = [], withoutNotification: Row[] = [];
  let seen = false, selected = false;
  for (const entry of rows(request.messages)) {
    const message = obj(entry.message), origin = obj(entry.origin);
    required(message.role, 'frozen message role');
    const tagged = carries(origin);
    const parts = rows(message.content);
    const content = typeof message.content === 'string' ? message.content : parts.map(p => p.text).join('');
    if (tagged) {
      if (content !== text || message.role !== 'user' || parts.some(part => part.type !== 'text')) {
        throw Error(`Unsupported notification representation in ${requestId}`);
      }
      if (!seen) withNotification.push(message);
      seen = true;
      selected ||= origin.command_id === command;
    } else {
      // Never delete unrelated messages by text (including a compacted summary).
      // A literal ambiguous copy is reason to reject, not guess provenance.
      if (content.includes(text) || JSON.stringify(message).includes(JSON.stringify(text).slice(1, -1))) throw Error(`Untagged notification copy in ${requestId}`);
      withNotification.push(message);
      withoutNotification.push(message);
    }
  }
  if (!selected) throw Error(`No provenance-matched selected notification in ${requestId}`);
  return { id: str(input.id) ?? key(run, branch, requestId, command, action), withNotification, withoutNotification,
    request: obj(request.parameters), repeats: nonnegative(input.repeats ?? 1, 'repeats', true) };
}

function requestPayload(messages: Row[], parameters: Row, dialect: string): Row {
  if (parameters.format !== 'pi') return { messages, ...(parameters.system !== undefined ? { system: parameters.system } : {}),
    ...(parameters.tools !== undefined ? { tools: parameters.tools } : {}),
    ...(parameters.tool_choice !== undefined ? { tool_choice: parameters.tool_choice } : {}) };
  const result: Row[] = [];
  const system = str(parameters.system);
  if (system && dialect === 'openai') result.push({ role: 'system', content: system });
  for (const message of messages) {
    const role = message.role;
    const parts = typeof message.content === 'string' ? [{ type: 'text', text: message.content }] : rows(message.content);
    if (parts.some(p => !['text', 'toolCall'].includes(String(p.type)))) throw Error('Unsupported message content in frozen Pi context');
    const text = parts.filter(p => p.type === 'text');
    const tools = parts.filter(p => p.type === 'toolCall');
    if (role === 'toolResult') {
      const id = required(message.toolCallId, 'toolCallId');
      if (dialect === 'openai') result.push({ role: 'tool', tool_call_id: id, content: text.map(p => p.text).join('') });
      else result.push({ role: 'user', content: [{ type: 'tool_result', tool_use_id: id, content: text, is_error: message.isError === true }] });
    } else if (role === 'system' && dialect === 'anthropic') throw Error('Unsupported inline system message in frozen Anthropic context');
    else if (role === 'user' || role === 'assistant' || role === 'system') {
      if (dialect === 'anthropic') result.push({ role, content: parts.map(p => p.type === 'toolCall' ?
        { type: 'tool_use', id: p.id, name: p.name, input: p.arguments } : p) });
      else result.push({ role, content: text.map(p => p.text).join(''), ...(tools.length ? { tool_calls: tools.map(p => ({
        type: 'function', id: p.id, function: { name: p.name, arguments: JSON.stringify(p.arguments) },
      })) } : {}) });
    } else throw Error(`Unsupported Pi message role: ${String(role)}`);
  }
  const tools = rows(parameters.tools).map(tool => dialect === 'anthropic'
    ? { name: tool.name, description: tool.description, input_schema: tool.parameters }
    : { type: 'function', function: { name: tool.name, description: tool.description, parameters: tool.parameters } });
  return { messages: result, ...(dialect === 'anthropic' && system ? { system } : {}), ...(tools.length ? { tools } : {}) };
}

function summarize(response: Row, dialect: string) {
  const usage = obj(response.usage);
  const chat = obj(obj((rows(response.choices))[0]).message);
  const content = rows(response.content);
  return {
    reply: dialect === 'anthropic' ? content.filter(p => p.type === 'text').map(p => p.text).join('') : chat.content ?? null,
    tool_calls: dialect === 'anthropic' ? content.filter(p => p.type === 'tool_use').map(p => ({ name: p.name, arguments: p.input })) :
      rows(chat.tool_calls).map(p => {
        const fn = obj(p.function);
        let args = fn.arguments;
        if (typeof args === 'string') { try { args = JSON.parse(args); } catch { /* retain malformed provider output */ } }
        return { name: fn.name, arguments: args };
      }),
    input_tokens: num(usage.prompt_tokens ?? usage.input_tokens) ?? null,
    output_tokens: num(usage.completion_tokens ?? usage.output_tokens) ?? null,
  };
}

export async function pairedStep(cases: unknown, flags: Row, base = process.cwd(), mock?: (payload: Row) => Promise<Row>) {
  if ((mock || flags.mock === true) && flags.endpoint !== undefined) throw Error('Choose either a mock or an HTTP endpoint');
  const fake = mock ?? (flags.mock === true ? async () => ({ usage: { cost_usd: 0 } }) : undefined);
  const budget = new ModelBudget(flags, !fake);
  const endpoint = fake ? undefined : modelEndpoint(flags.endpoint);
  const model = required(flags.model, 'model');
  const dialect = flags.api ?? 'openai';
  if (dialect !== 'openai' && dialect !== 'anthropic') throw Error('api must be openai or anthropic');
  const maxTokens = nonnegative(flags['max-output-tokens'] ?? 1024, 'max-output-tokens', true);
  if (maxTokens === 0) throw Error('max-output-tokens must be positive');
  const rng = random(nonnegative(flags.seed ?? 1, 'seed', true));
  if (!Array.isArray(cases) || !cases.length) throw Error('Expected a nonempty case list');
  const samples = cases.map(item => freezeCase(obj(item), base)).map(sample => ({ ...sample,
    a: requestPayload(sample.withNotification, sample.request, dialect), b: requestPayload(sample.withoutNotification, sample.request, dialect),
  }));
  const temperature = nonnegative(flags.temperature ?? 0, 'temperature');
  const pairs = [];
  const auth: Record<string, string> = {};
  const token = process.env.EVAL_MODEL_API_KEY;
  if (dialect === 'anthropic') auth['anthropic-version'] = '2023-06-01';
  if (token) auth[dialect === 'anthropic' ? 'x-api-key' : 'authorization'] = dialect === 'anthropic' ? token : `Bearer ${token}`;
  type Arm = 'with_notification' | 'without_notification';
  type ArmResult = Partial<ReturnType<typeof summarize>> & { latency_ms: number; cost_usd?: number; error?: string };
  for (const sample of samples) for (let repeat = 0; repeat < sample.repeats && !budget.stopReason; repeat++) {
    const ab = rng() < 0.5;
    const order: Arm[] = ab ? ['with_notification', 'without_notification'] : ['without_notification', 'with_notification'];
    const arms: Partial<Record<Arm, ArmResult>> = {};
    for (const arm of order) {
      const start = process.hrtime.bigint();
      const payload = { ...(arm === 'with_notification' ? sample.a : sample.b), model, temperature, max_tokens: maxTokens, stream: false };
      const result = await budget.call(key(sample.id, repeat, arm),
        () => fake ? fake(payload) : postModel(endpoint!, payload, auth, AbortSignal.timeout(60_000)));
      if (!result) break;
      arms[arm] = { ...(result.response ? summarize(result.response, dialect) : {}), cost_usd: result.cost_usd,
        error: result.error, latency_ms: Number(process.hrtime.bigint() - start) / 1e6 };
      if (budget.stopReason) break;
    }
    const a = arms.with_notification, b = arms.without_notification;
    const difference = (x: unknown, y: unknown) => typeof x === 'number' && typeof y === 'number' ? x - y : null;
    const tools = (x: ArmResult, y: ArmResult) => {
      const remaining = [...(y.tool_calls ?? [])].map(call => stable(call));
      return (x.tool_calls ?? []).filter(call => {
        const i = remaining.indexOf(stable(call));
        if (i < 0) return true;
        remaining.splice(i, 1);
        return false;
      });
    };
    pairs.push({ id: sample.id, repeat, order: ab ? 'AB' : 'BA', arms, difference: a && b && !a.error && !b.error ? {
      tools_only_with: tools(a, b), tools_only_without: tools(b, a), reply_changed: stable(a.reply) !== stable(b.reply),
      input_tokens: difference(a.input_tokens, b.input_tokens), output_tokens: difference(a.output_tokens, b.output_tokens),
      latency_ms: a.latency_ms - b.latency_ms, cost_usd: difference(a.cost_usd, b.cost_usd),
    } : null });
  }
  return { model, pairs, budget: budget.report(), scope: '单步差异仅验证局部通知效应，不直接等同于整任务净加速' };
}

if (import.meta.main) {
  const { positionals: [file, ...extra], values } = parseArgs({ allowPositionals: true, options: {
    ...options, mock: { type: 'boolean' }, endpoint: { type: 'string' }, model: { type: 'string' }, api: { type: 'string' },
    'reserve-cost-usd': { type: 'string' }, 'max-output-tokens': { type: 'string' }, temperature: { type: 'string' },
  } });
  if (!file || extra.length) throw Error('usage: node tools/eval/paired-step.ts CASES --model MODEL (--mock | --endpoint URL) [--json]');
  output(await pairedStep(jsonFile(file), values, path.dirname(path.resolve(file))), values.json);
}
