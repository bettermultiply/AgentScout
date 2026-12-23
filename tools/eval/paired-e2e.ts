#!/usr/bin/env node
import { spawn } from 'node:child_process';
import { existsSync } from 'node:fs';
import { cp, mkdir, mkdtemp, readdir, readlink, realpath, stat, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { addBill, emptyBill, reconcile } from './reconcile.ts';
import { jsonFile, nonnegative, obj, options, output, parseArgs, random, required, rows, str } from './common.ts';
import type { Row } from './common.ts';

const statuses = ['passed', 'failed', 'timeout', 'cancelled', 'interrupted'] as const;
type Status = typeof statuses[number];
interface Run { status: Status; wall_s: number; run_dir?: string; detail?: string }
interface Pair { task_id: string; family: string; weight: number; timeout_s: number; repeat: number; order: 'AB' | 'BA'; control: Run; treatment: Run }

function command(args: unknown, cwd: string, env: NodeJS.ProcessEnv, seconds: number): Promise<Status> {
  if (!Array.isArray(args) || !args.length || args.some(x => typeof x !== 'string' || !x.length)) throw Error('Command must be a nonempty argv array');
  return new Promise(resolve => {
    const child = spawn(args[0], args.slice(1), { cwd, env, stdio: 'ignore', detached: true });
    let status: Status | undefined;
    const kill = () => {
      if (child.pid === undefined) return;
      try { process.kill(-child.pid, 'SIGKILL'); } catch (error) {
        if ((error as NodeJS.ErrnoException).code !== 'ESRCH') throw error;
      }
    };
    const finish = (result: Status) => {
      clearTimeout(timer);
      process.removeListener('SIGINT', interrupt);
      process.removeListener('SIGTERM', interrupt);
      kill();
      resolve(status ?? result);
    };
    const interrupt = () => { status ??= 'interrupted'; kill(); };
    const timer = setTimeout(() => { status ??= 'timeout'; kill(); }, Math.min(2_147_483_647, seconds * 1000));
    process.once('SIGINT', interrupt);
    process.once('SIGTERM', interrupt);
    child.once('error', () => finish('interrupted'));
    child.once('close', (code, signal) => finish(code === 0 ? 'passed' : signal ? 'cancelled' : 'failed'));
  });
}

async function checkWorkspace(root: string, dir = root): Promise<void> {
  for (const entry of await readdir(dir, { withFileTypes: true })) {
    const file = path.join(dir, entry.name);
    if (entry.isDirectory()) await checkWorkspace(root, file);
    else if (entry.isSymbolicLink()) {
      const target = await readlink(file);
      const resolved = await realpath(file);
      const within = (candidate: string) => candidate === root || candidate.startsWith(root + path.sep);
      if (path.isAbsolute(target) || !within(path.resolve(dir, target)) || !within(resolved)) throw Error(`Workspace symlink escapes snapshot: ${file}`);
    } else if (!entry.isFile()) throw Error(`Unsupported workspace entry: ${file}`);
  }
}

function taskFields(task: Row) {
  const timeout_s = nonnegative(task.timeout_s, 'timeout_s');
  const weight = nonnegative(task.weight, 'weight');
  if (!timeout_s || timeout_s > 2_147_483 || !weight) throw Error('timeout_s and weight must be positive and within timer range');
  return { task_id: required(task.task_id, 'task_id'), family: required(task.family, 'family'), weight, timeout_s };
}

export async function runSuite(input: unknown, flags: Row, base = process.cwd()) {
  const suite = obj(input);
  const comparison = required(suite.comparison, 'comparison');
  if (!['formal_vs_candidate', 'serial_vs_candidate', 'ablation'].includes(comparison)) throw Error('Unknown comparison');
  const control = obj(suite.control), treatment = obj(suite.treatment);
  const controlName = required(control.name, 'control.name'), treatmentName = required(treatment.name, 'treatment.name');
  if (controlName === treatmentName) throw Error('Arm names must differ');
  for (const arm of [control, treatment]) {
    if (!['command', 'ascout', 'mock'].includes(String(arm.driver))) throw Error('Unknown arm driver');
    // A subprocess can create requests out of band, irrespective of CLI flags.
    // Never turn a user-supplied quote or post-run usage into a false hard cap.
    if (arm.driver !== 'mock' && (arm.offline !== true || flags['allow-live-model'] === true)) {
      throw Error('Live command/AScout execution is not supported without a budget-enforcing model boundary; declare offline: true for trusted offline commands');
    }
  }
  const repeats = nonnegative(suite.repeats ?? 1, 'repeats', true);
  const seed = nonnegative(flags.seed ?? 1, 'seed', true);
  const rng = random(seed);
  const pairs: Pair[] = [];
  const tasks = rows(suite.tasks);
  if (!tasks.length || new Set(tasks.map(t => t.task_id)).size !== tasks.length || !repeats) throw Error('Expected unique tasks and positive repeats');
  const root = await mkdtemp(path.join(tmpdir(), 'ascout-eval-'));
  const env = { PATH: process.env.PATH, LANG: 'C.UTF-8' };
  let interrupted = false;
  for (const task of tasks) {
    const fields = taskFields(task);
    const prompt = required(task.prompt, 'prompt');
    if (!Array.isArray(task.verifier) || !task.verifier.length) throw Error('Missing verifier argv');
    const work = obj(task.workspace);
    if (work.template === undefined && work.prepare === undefined) throw Error('Expected a workspace template or prepare command');
    let order: Pair['order'] = 'AB';
    for (let repeat = 0; repeat < repeats && !interrupted; repeat++) {
      // Prepare once, then snapshot both arms before the first can mutate anything.
      const pairDir = await mkdtemp(path.join(root, 'pair-'));
      const baseline = path.join(pairDir, 'start');
      await mkdir(baseline);
      if (work.template !== undefined) {
        const template = await realpath(path.resolve(base, required(work.template, 'template')));
        await checkWorkspace(template);
        await cp(template, baseline, { recursive: true, verbatimSymlinks: true });
      }
      const prepared = work.prepare === undefined ? 'passed' : await command(work.prepare, baseline, env, fields.timeout_s);
      if (prepared === 'passed') await checkWorkspace(baseline);
      const armDirs = { control: path.join(pairDir, 'control'), treatment: path.join(pairDir, 'treatment') };
      if (prepared === 'passed') for (const dir of Object.values(armDirs)) {
        await cp(baseline, path.join(dir, 'workspace'), { recursive: true, verbatimSymlinks: true });
        await mkdir(path.join(dir, 'run'));
      }
      const run = async (arm: Row, dir: string): Promise<Run> => {
        if (prepared !== 'passed') return { status: 'interrupted', wall_s: 0, detail: `prepare: ${prepared}` };
        if (interrupted) return { status: 'interrupted', wall_s: 0, detail: 'pair interrupted' };
        const cwd = path.join(dir, 'workspace'), run_dir = path.join(dir, 'run');
        const start = process.hrtime.bigint();
        let status: Status;
        if (arm.driver === 'mock') {
          const params = { ...obj(arm.mock), ...obj(obj(arm.by_task)[fields.task_id]) };
          const elapsed = nonnegative(params.delay_ms ?? 0, 'mock.delay_ms');
          const mode = str(params.status) ?? 'passed';
          if (!statuses.includes(mode as Status)) throw Error('Invalid mock status');
          const timeout = mode === 'timeout' || elapsed >= fields.timeout_s * 1000;
          const abort = new AbortController();
          const stop = () => abort.abort();
          process.once('SIGINT', stop);
          process.once('SIGTERM', stop);
          try {
            await delay(timeout ? fields.timeout_s * 1000 : elapsed, undefined, { signal: abort.signal });
          } catch (err) {
            if (!abort.signal.aborted) throw err;
          } finally {
            process.removeListener('SIGINT', stop);
            process.removeListener('SIGTERM', stop);
          }
          status = abort.signal.aborted ? 'interrupted' : timeout ? 'timeout' : mode as Status;
          for (const [file, content] of Object.entries(obj(params.files))) {
            const target = path.resolve(cwd, file);
            if (!target.startsWith(cwd + path.sep)) throw Error('Mock file must be inside the workspace');
            await mkdir(path.dirname(target), { recursive: true });
            await writeFile(target, required(content, file));
          }
          if (Array.isArray(params.events)) await writeFile(path.join(run_dir, 'events.jsonl'), params.events.map(row => JSON.stringify(row)).join('\n'));
        } else {
          status = await command(arm.argv, cwd, { ...env, HOME: dir, ASCOUT_EVAL_PROMPT: prompt, ASCOUT_EVAL_RUN_DIR: run_dir }, fields.timeout_s);
        }
        const wall_s = Number(process.hrtime.bigint() - start) / 1e9;
        const verifier = status === 'passed' ? await command(task.verifier, cwd, env, fields.timeout_s) : undefined;
        if (verifier !== undefined && verifier !== 'passed') status = verifier === 'interrupted' ? 'interrupted' : 'failed';
        if (status === 'interrupted') interrupted = true;
        let ledger: string | undefined;
        try { if ((await stat(path.join(run_dir, 'events.jsonl'))).isFile()) ledger = run_dir; } catch (error) {
          if ((error as NodeJS.ErrnoException).code !== 'ENOENT') throw error;
        }
        return { status, wall_s, run_dir: ledger, detail: verifier === undefined ? undefined : `verifier: ${verifier}` };
      };
      order = repeat % 2 === 0 ? (rng() < 0.5 ? 'AB' : 'BA') : (order === 'AB' ? 'BA' : 'AB');
      const results = order === 'AB' ? { control: await run(control, armDirs.control), treatment: await run(treatment, armDirs.treatment) } :
        { treatment: await run(treatment, armDirs.treatment), control: await run(control, armDirs.control) };
      pairs.push({ ...fields, repeat, order, ...results });
      if (prepared === 'interrupted') interrupted = true;
    }
  }
  return { comparison, control_name: controlName, treatment_name: treatmentName, seed, exclude_interrupted: suite.exclude_interrupted === true,
    planned_pairs: tasks.length * repeats, interrupted, pairs };
}

function parseRun(raw: unknown): Run {
  const row = obj(raw);
  const status = row.status as Status;
  if (!statuses.includes(status)) throw Error('Invalid result status');
  return { status, wall_s: nonnegative(row.wall_s, 'wall_s'), run_dir: str(row.run_dir), detail: str(row.detail) };
}
function penalized(groups: Pair[][], arm: 'control' | 'treatment') {
  let sum = 0, weight = 0;
  // A sampled family contributes its tasks each time it is drawn.
  for (const pairs of groups) for (const task of Map.groupBy(pairs, pair => pair.task_id).values()) {
    const w = task[0].weight;
    sum += w * task.reduce((n, pair) => n + (pair[arm].status === 'passed' ? pair[arm].wall_s : pair.timeout_s), 0) / task.length;
    weight += w;
  }
  return weight ? sum / weight : null;
}
const speedup = (a: number | null, b: number | null) => a && b !== null ? 1 - b / a : null;

export function reportResults(input: unknown, bootstrap = 10_000, seed = 1, base = process.cwd()) {
  const raw = obj(input);
  if (!Array.isArray(raw.pairs)) throw Error('Expected paired results');
  const all: Pair[] = rows(raw.pairs).map(row => {
    if (row.order !== 'AB' && row.order !== 'BA') throw Error('Invalid pair order');
    return { ...taskFields(row), repeat: nonnegative(row.repeat, 'repeat', true), order: row.order,
      control: parseRun(row.control), treatment: parseRun(row.treatment) };
  });
  const excluded = raw.exclude_interrupted === true ? all.filter(p => p.control.status === 'interrupted' || p.treatment.status === 'interrupted') : [];
  const excludedSet = new Set(excluded);
  const pairs = all.filter(p => !excludedSet.has(p));
  const stats = (arm: 'control' | 'treatment') => {
    const durations = pairs.filter(p => p[arm].status === 'passed').map(p => p[arm].wall_s);
    const bill = emptyBill(), unobserved: { task_id: string; repeat: number }[] = [], runs = [];
    for (const pair of all) {
      const dir = pair[arm].run_dir;
      const ledger = dir && path.resolve(base, dir);
      if (!ledger || !existsSync(path.join(ledger, 'events.jsonl'))) {
        unobserved.push({ task_id: pair.task_id, repeat: pair.repeat });
        continue;
      }
      const report = reconcile(ledger);
      addBill(bill, report.bill);
      if (!report.bill.calls) unobserved.push({ task_id: pair.task_id, repeat: pair.repeat });
      runs.push({ task_id: pair.task_id, repeat: pair.repeat, excluded_from_timing: excludedSet.has(pair), bill: report.bill });
    }
    if (unobserved.length || !bill.calls) bill.cost_complete = false;
    return { pass_rate: pairs.length ? durations.length / pairs.length : null,
      successful_wall_s: { count: durations.length, mean: durations.length ? durations.reduce((a, b) => a + b, 0) / durations.length : null,
        min: durations.length ? Math.min(...durations) : null, max: durations.length ? Math.max(...durations) : null },
      weighted_mean_penalized_s: penalized([pairs], arm), bill: { ...bill, unobserved_runs: unobserved, runs } };
  };
  const control = stats('control'), treatment = stats('treatment');
  const families = new Map<string, Pair[]>();
  for (const pair of pairs) {
    const family = families.get(pair.family) ?? [];
    family.push(pair);
    families.set(pair.family, family);
  }
  const rng = random(seed), groups = [...families.values()], values: number[] = [];
  if (groups.length > 1) for (let i = 0; i < bootstrap; i++) {
    const sample = groups.map(() => groups[Math.floor(rng() * groups.length)]);
    const value = speedup(penalized(sample, 'control'), penalized(sample, 'treatment'));
    if (value !== null) values.push(value);
  }
  values.sort((a, b) => a - b);
  const percentile = (p: number) => values[Math.floor((values.length - 1) * p)];
  return { comparison: raw.comparison, control_name: raw.control_name, treatment_name: raw.treatment_name,
    planned_pairs: raw.planned_pairs ?? all.length, included_pairs: pairs.length, excluded_pairs: excluded,
    control_pass_rate: control.pass_rate, treatment_pass_rate: treatment.pass_rate, control, treatment,
    S: speedup(control.weighted_mean_penalized_s, treatment.weighted_mean_penalized_s),
    bootstrap: { families: groups.length, requested: bootstrap, valid: values.length, seed,
      interval_95: values.length ? [percentile(0.025), percentile(0.975)] : null,
      reason: !bootstrap ? 'disabled' : groups.length < 2 ? 'insufficient_families' : !values.length ? 'undefined_S' : undefined },
    differences: pairs };
}

if (import.meta.main) {
  const { positionals: [mode, file, ...extra], values } = parseArgs({ allowPositionals: true, options: {
    ...options, out: { type: 'string' }, bootstrap: { type: 'string', default: '10000' },
  } });
  if (!file || extra.length || !['run', 'report'].includes(mode)) throw Error('usage: node tools/eval/paired-e2e.ts run|report FILE [--json]');
  const base = path.dirname(path.resolve(file));
  const input = jsonFile(file);
  const result = mode === 'run' ? await runSuite(input, values, base) : input;
  if (mode === 'run' && values.out) await writeFile(values.out, JSON.stringify(result, null, 2));
  output(reportResults(result, nonnegative(values.bootstrap, 'bootstrap', true), nonnegative(values.seed, 'seed', true), base), values.json);
}
