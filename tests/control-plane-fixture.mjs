import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import http from 'node:http';
import {once} from 'node:events';
import {spawn} from 'node:child_process';
import {setTimeout as delay} from 'node:timers/promises';

export const projectRoot = path.resolve(import.meta.dirname, '..');
export const testBinary = path.resolve(process.env.ASCOUT_TEST_BINARY ?? path.join(projectRoot, 'target/debug/ascout-control-plane'));
export const piRoot = path.resolve(process.env.PI_ROOT ?? process.env.ASCOUT_TEST_PI_ROOT ?? path.join(projectRoot, '..', 'pi'));

export async function freePort() {
  const server = http.createServer();
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const port = server.address().port;
  await new Promise(resolve => server.close(resolve));
  return port;
}

export async function fakeOpenAI(respond, {responses = false, models = ['agent']} = {}) {
  const requests = [], errors = [];
  const endpoint = responses ? '/v1/responses' : '/v1/chat/completions';
  const server = http.createServer(async (req, res) => {
    try {
      if (req.method !== 'POST' || req.url !== endpoint) throw Error(`unexpected model endpoint: ${req.method} ${req.url}`);
      const body = JSON.parse(await new Promise((resolve, reject) => {
        const chunks = []; req.on('data', chunk => chunks.push(chunk));
        req.on('end', () => resolve(Buffer.concat(chunks).toString())); req.on('error', reject);
      }));
      if (!models.includes(body.model)) throw Error(`unexpected model: ${body.model}`);
      const input = responses ? body.input.map(item => item.type === 'function_call_output'
        ? {role: 'tool', tool_call_id: item.call_id.split('_fc_')[0], content: item.output} : item) : body.messages;
      const id = `fixture_${requests.push({body, input})}`;
      const delta = await respond(input, body, callback => res.once('close', () => {
        if (!res.writableEnded) callback();
      }), req.headers);
      if (res.destroyed) return;
      res.writeHead(200, {'content-type': 'text/event-stream'});
      if (responses) {
        const items = delta.tool_calls?.map(({id: callId, function: call}) => ({type: 'function_call', id: `fc_${callId}`, call_id: callId, name: call.name, arguments: call.arguments, status: 'completed'})) ??
          [{type: 'message', id: `msg_${id}`, role: 'assistant', status: 'completed', content: [{type: 'output_text', text: delta.content ?? '', annotations: []}]}];
        const events = [{type: 'response.created', response: {id}}, ...items.flatMap((item, output_index) => [
          {type: 'response.output_item.added', output_index, item}, {type: 'response.output_item.done', output_index, item},
        ]), {type: 'response.completed', response: {id, status: 'completed'}}];
        res.end(events.map(event => `data: ${JSON.stringify(event)}\n\n`).join(''));
      } else {
        const chunk = (value, finish_reason) => ({id, object: 'chat.completion.chunk', created: 0, model: body.model, choices: [{index: 0, delta: value, finish_reason}]});
        res.end(`data: ${JSON.stringify(chunk(delta, null))}\n\ndata: ${JSON.stringify(chunk({}, delta.tool_calls ? 'tool_calls' : 'stop'))}\n\ndata: [DONE]\n\n`);
      }
    } catch (error) { errors.push(error); res.writeHead(500); res.end(String(error)); }
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return {port: server.address().port, requests, errors, close: () => new Promise(resolve => {
    server.close(resolve);
    server.closeAllConnections();
  })};
}

export function tempRoot(prefix = 'ascout-test-') {
  const base = os.tmpdir();
  // Leave room for run directories and Unix socket filenames beneath the fixture.
  if (Buffer.byteLength(base) > 40) {
    try {
      fs.accessSync('/tmp', fs.constants.W_OK | fs.constants.X_OK);
      return fs.mkdtempSync('/tmp/asc-');
    } catch (error) {
      if (!['EACCES', 'EPERM', 'ENOENT', 'ENOTDIR', 'EROFS'].includes(error.code)) throw error;
    }
  }
  return fs.mkdtempSync(path.join(base, prefix));
}

export function writeModels(file, port, {models = ['agent'], responses = false, reasoning = false, provider = 'fixture'} = {}) {
  fs.writeFileSync(file, JSON.stringify({providers: {[provider]: {
    baseUrl: `http://127.0.0.1:${port}/v1`, api: responses ? 'openai-responses' : 'openai-completions', apiKey: 'fake',
    compat: responses ? {sessionAffinityFormat: 'openai'} : {supportsReasoningEffort: true},
    models: models.map(id => ({id, reasoning, input: ['text'], contextWindow: 32768, maxTokens: 1024,
      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}})),
  }}}));
}

export function readJsonl(file) {
  if (!fs.existsSync(file)) return [];
  return fs.readFileSync(file, 'utf8').split('\n').slice(0, -1).filter(Boolean).map(JSON.parse);
}

export function controlApi(port = 0) {
  let boundPort = port;
  let cachedRunId = null;
  const requireWeb = () => {
    if (!boundPort) {
      const error = Error('Control plane web listener not bound yet');
      error.cause = {code: 'ECONNREFUSED'};
      throw error;
    }
    return `http://127.0.0.1:${boundPort}`;
  };
  const get = async route => {
    const web = requireWeb();
    const response = await fetch(`${web}${route}`, {signal: AbortSignal.timeout(1500)});
    if (!response.ok) throw Error(`${route}: HTTP ${response.status}`);
    return response.json();
  };
  const runId = async () => {
    if (cachedRunId) return cachedRunId;
    const list = await get('/api/runs');
    cachedRunId = list.default_run_id || list.runs?.[0]?.run_id;
    if (!cachedRunId) throw Error('No run_id returned by /api/runs');
    return cachedRunId;
  };
  const post = async (action, fields = {}) => {
    const web = requireWeb();
    if (action === 'shutdown') {
      return fetch(`${web}/api/shutdown`, {method: 'POST',
        headers: {origin: web, 'content-type': 'application/json'}, body: '{}', signal: AbortSignal.timeout(1500)});
    }
    const id = encodeURIComponent(await runId());
    return fetch(`${web}/api/runs/${id}/request`, {method: 'POST',
      headers: {origin: web, 'content-type': 'application/json'}, body: JSON.stringify({action, ...fields}), signal: AbortSignal.timeout(1500)});
  };
  return {
    get port() { return boundPort; },
    get address() { return `127.0.0.1:${boundPort}`; },
    bind(nextPort) {
      boundPort = nextPort;
      if (!nextPort) cachedRunId = null;
    },
    runId,
    post,
    input: async () => get(`/api/runs/${encodeURIComponent(await runId())}/input-status`),
    events: async () => (await get(`/api/runs/${encodeURIComponent(await runId())}/state-event-set`)).events,
    conversation: async branch => get(`/api/runs/${encodeURIComponent(await runId())}/branches/${encodeURIComponent(branch)}/conversation`),
  };
}

export async function waitFor(predicate, label, timeout = 15000) {
  for (const deadline = Date.now() + timeout; Date.now() < deadline;) {
    const match = await predicate();
    if (match) return match;
    await delay(25);
  }
  throw Error(`Timed out: ${label}`);
}

export function manageControl(child, api) {
  let logs = '';
  for (const stream of [child.stdout, child.stderr]) stream?.on('data', bytes => {
    logs += bytes;
    if (api && !api.port) {
      const match = /AScout browser UI: http:\/\/127\.0\.0\.1:(\d+)/.exec(logs);
      if (match) api.bind(Number(match[1]));
    }
  });
  const exit = once(child, 'exit');
  exit.catch(() => {});
  const shutdown = async () => {
    if (child.exitCode !== null || child.signalCode !== null || !child.pid) return exit;
    const timer = setTimeout(() => child.kill('SIGKILL'), 3000);
    try { try { await api.post('shutdown'); } catch {} return await exit; }
    finally { clearTimeout(timer); }
  };
  return {exit, shutdown, logs: () => logs};
}

export async function controlFixture(t, prepare, respond, {
  models = ['agent', 'candidate'], authorityModel = models[0], responses = false, reasoning = false,
  prompt = 'Verify the software and report the outcome.', runtime = {}, provider = 'fixture', nativeModels = false,
} = {}) {
  const root = tempRoot();
  let fake, control;
  t.after(async () => {
    try { await control?.shutdown(); } finally {
      try { await fake?.close(); } finally { fs.rmSync(root, {recursive: true, force: true}); }
    }
  });
  const workspace = path.join(root, 'workspace');
  for (const dir of [workspace, path.join(root, 'pi')]) fs.mkdirSync(dir);
  const write = (file, content, executable = false) => fs.writeFileSync(path.join(workspace, file), content, {mode: executable ? 0o755 : 0o644});
  const api = controlApi();
  const observation = async predicate => (await api.events()).findLast(predicate);
  const policy = await prepare(root, write);
  fake = await fakeOpenAI((messages, body, onAbort) => respond(messages, body.model, root,
    responses ? body.reasoning?.effort : body.reasoning_effort, onAbort, observation), {models, responses});
  const modelFile = path.join(root, ...(nativeModels ? ['pi'] : []), 'models.json'), runtimeFile = path.join(root, 'runtime.toml');
  writeModels(modelFile, fake.port, {models, responses, reasoning, provider});
  writeRuntime(runtimeFile, {adapter_instance: 'fixture', backends: [
    {id: 'filesystem', type: 'filesystem', config: {passthrough_rw: [root]}},
  ], ...runtime});
  const child = spawnControl(testBinary, [root, piRoot, policy, '--web', api.address, '--model', `${provider}/${authorityModel}`,
    ...(nativeModels ? [] : ['--models', modelFile]), '--thinking', reasoning ? 'medium' : 'off'], {
    env: {...process.env, PI_OFFLINE: '1', PI_CODING_AGENT_DIR: path.join(root, 'pi'), ASCOUT_RUNTIME_CONFIG: runtimeFile},
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  control = manageControl(child, api);
  const wait = (predicate, label) => waitFor(async () => {
    if (fake.errors.length) throw fake.errors[0];
    if (child.exitCode !== null || child.signalCode !== null) throw Error(control.logs());
    try { return await predicate(); } catch (error) {
      if (error.cause?.code !== 'ECONNREFUSED') throw error;
    }
  }, label, 22000);
  await wait(async () => (await api.input()).ready, 'initial input');
  const start = (await api.events()).at(-1)?.sequence ?? 0;
  const response = await api.post('prompt', {prompt});
  if (response.status !== 202) throw Error(`prompt: HTTP ${response.status}`);
  await wait(() => observation(event => event.event === 'run_status' && event.sequence > start && !event.running && event.ready), 'task completion');
  await wait(async () => (await api.input()).ready, 'workspace publication');
  return {root, api, observation, requests: fake.requests, ...control};
}

// Fixture values are limited to TOML strings, scalars, arrays and inline tables.
export function writeRuntime(file, config) {
  const value = data => Array.isArray(data) ? `[${data.map(value).join(', ')}]`
    : data && typeof data === 'object' ? `{${Object.entries(data).map(([k, v]) => `${k} = ${value(v)}`).join(', ')}}`
    : JSON.stringify(data);
  fs.writeFileSync(file, Object.entries(config).map(([k, v]) => `${k} = ${value(v)}\n`).join(''));
}

export function writeNleRuntime(file, config, filesystem) {
  const backends = [{id: 'nle', type: 'nle', config}];
  if (!filesystem) return writeRuntime(file, {backends});
  backends.push({id: 'filesystem', type: 'filesystem', config: filesystem});
  writeRuntime(file, {backends, policy: {
    default: ['nle', 'filesystem'],
    routes: [
      ...['establish', 'branch', 'suspend', 'resume', 'terminate'].map(operation => ({operation, backends: ['filesystem', 'nle']})),
      ...['environment_operation', 'mark_environment', 'release_mark'].map(operation => ({operation, backends: ['filesystem']})),
    ],
  }});
}

export function runPath(root, file) {
  const runs = path.join(root, 'runs');
  const ids = fs.existsSync(runs) ? fs.readdirSync(runs).filter(id => fs.statSync(path.join(runs,id)).isDirectory()) : [];
  if (ids.length > 1) throw Error('Fixture expected one run');
  if (file.startsWith('workspace')) return path.join(root,file);
  return path.join(runs, ids[0] ?? 'not-started', file);
}

export function nativeSessionPath(root) {
  const events = readJsonl(runPath(root, 'events.jsonl'));
  const ref = events.findLast(e => (e.message === 'agent_released' || e.message === 'agent_ready')
    && typeof e.session?.file === 'string' && e.session.file.length > 0);
  if (!ref) throw Error('Run ledger has no native session.file reference');
  return ref.session.file;
}

export function spawnControl(binary, fixtureArgs, options) {
  const [root, piRoot, policy, ...rest] = fixtureArgs;
  const home = path.join(root, 'ascout-home');
  fs.mkdirSync(path.join(home,'.config/ascout'), {recursive:true});
  fs.writeFileSync(path.join(home,'.config/ascout/config.toml'),
    `policy_dir = ${JSON.stringify(path.dirname(path.dirname(policy)))}\nruns_dir = ${JSON.stringify(path.join(root,'runs'))}\ndefault_policy = ${JSON.stringify(path.basename(path.dirname(policy)))}\n`);
  // Seed synchronously in the adapter launcher, before Runtime can observe the workspace.
  const launcher = path.join(root, 'runtime-launcher.cjs');
  const adapter = options.env.ASCOUT_RUNTIME_ADAPTER ?? path.join(path.dirname(binary), 'ascout-runtime-adapter');
  fs.writeFileSync(launcher, `#!/usr/bin/env node
const fs = require('node:fs'), path = require('node:path'), cp = require('node:child_process');
const root = ${JSON.stringify(root)};
const runs = path.join(root, 'runs');
const ids = fs.readdirSync(runs);
if (fs.existsSync(path.join(root, 'workspace'))) {
  if (ids.length !== 1) throw Error('Fixture expected one run');
  fs.cpSync(path.join(root, 'workspace'), path.join(runs, ids[0], 'workspace'), {recursive:true});
}
const child = cp.spawn(${JSON.stringify(adapter)}, process.argv.slice(2), {stdio:'inherit'});
for (const signal of ['SIGTERM','SIGINT']) process.on(signal, () => child.kill(signal));
child.on('exit', code => process.exit(code ?? 1));
`, {mode:0o755});
  return spawn(binary,[...(piRoot ? [piRoot] : []),'--cwd',path.join(root,'workspace'),...rest],{...options,env:{...options.env,HOME:home,ASCOUT_RUNTIME_ADAPTER:launcher}});
}
