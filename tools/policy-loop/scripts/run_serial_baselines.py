#!/usr/bin/env python3
"""Plan and summarize paired serial baseline runs."""
import argparse, json, random, statistics, subprocess, sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path


def matrix(models, modes, instances, repeats, seed):
    rows = []
    for repeat in range(repeats):
        for instance in sorted(set(instances)):
            for model_spec in models:
                model, _, thinking = model_spec.partition(':')
                for mode in modes:
                    rows.append(dict(index=len(rows), repeat=repeat, instance=instance,
                                     model=model, thinking=thinking or 'high', mode=mode))
    random.Random(seed).shuffle(rows)
    return rows


def output_dir(root, row):
    safe = lambda value: str(value).replace('/', '_')
    return root/f"{safe(row['model'])}-{safe(row['thinking'])}-{row['mode']}-{safe(row['instance'])}-r{row['repeat']:02d}"


def find_metrics(folder):
    candidates = sorted(folder.glob('*/metrics.json'))
    return json.loads(candidates[0].read_text()) if candidates else None


def summary(rows):
    grouped = {}
    for row in rows:
        key = (row['model'], row['thinking'], row['instance'], row['mode'])
        grouped.setdefault(key, []).append(row)
    by_workload = {}
    for (model, thinking, instance, mode), values in grouped.items():
        metrics = [v.get('metrics') or {} for v in values]
        durations = [m['duration_seconds'] for m in metrics if m.get('duration_seconds') is not None]
        costs = [m['total_cost_usd'] for m in metrics if m.get('total_cost_usd') is not None]
        strict_passed = [m for m in metrics if m.get('status') == 'succeeded' and m.get('acceptance_exit') == 0]
        acceptance_passed = [m for m in metrics if m.get('acceptance_exit') == 0]
        item = dict(mode=mode, repeats=len(values),
                    strict_pass_rate=len(strict_passed)/len(values),
                    acceptance_pass_rate=len(acceptance_passed)/len(values),
                    mean_duration_seconds=statistics.mean(durations) if durations else None,
                    median_duration_seconds=statistics.median(durations) if durations else None,
                    mean_total_cost_usd=statistics.mean(costs) if costs else None,
                    runs=values)
        by_workload.setdefault((model, thinking, instance), {})[mode] = item
    result = []
    for key, modes in sorted(by_workload.items()):
        native = modes.get('native', {}).get('mean_duration_seconds')
        ascout = modes.get('ascout', {}).get('mean_duration_seconds')
        result.append(dict(model=key[0], thinking=key[1], instance=key[2], modes=modes,
                           ascout_native_overhead_ratio=(ascout/native if native and ascout is not None else None)))
    return result


def render_summary_markdown(report):
    lines = ['# Serial baselines', '',
             '| model | thinking | instance | mode | strict pass | acceptance pass | mean s | median s | mean cost | AScout/native |',
             '|---|---|---|---|---:|---:|---:|---:|---:|---:|']
    for item in report:
        for mode, data in item['modes'].items():
            lines.append(
                f"| {item['model']} | {item['thinking']} | {item['instance']} | {mode} | "
                f"{data['strict_pass_rate']:.3f} | {data['acceptance_pass_rate']:.3f} | "
                f"{data['mean_duration_seconds'] if data['mean_duration_seconds'] is not None else '—'} | "
                f"{data['median_duration_seconds'] if data['median_duration_seconds'] is not None else '—'} | "
                f"{data['mean_total_cost_usd'] if data['mean_total_cost_usd'] is not None else '—'} | "
                f"{item['ascout_native_overhead_ratio'] if mode == 'ascout' else '—'} |"
            )
    return '\n'.join(lines) + '\n'


def main():
    p = argparse.ArgumentParser()
    p.add_argument('--remote', default='193'); p.add_argument('--image', default='ascout')
    p.add_argument('--models', nargs='+', required=True)
    p.add_argument('--modes', nargs='+', choices=('native', 'ascout'), default=['native', 'ascout'])
    p.add_argument('--instances', nargs='*', default=[]); p.add_argument('--instances-file', type=Path)
    p.add_argument('--repeats', type=int, default=1); p.add_argument('--parallel', type=int, default=1)
    p.add_argument('--timeout', type=float, default=900); p.add_argument('--seed', type=int, default=0)
    p.add_argument('--out-dir', type=Path, default=Path('.state/serial-baselines')); p.add_argument('--dry-run', action='store_true')
    a = p.parse_args()
    instances = list(a.instances)
    if a.instances_file: instances += [x.strip() for x in a.instances_file.read_text().splitlines() if x.strip()]
    if not instances or a.repeats < 1 or a.parallel < 1: p.error('invalid instances, repeats, or parallelism')
    planned = matrix(a.models, a.modes, instances, a.repeats, a.seed)
    a.out_dir.mkdir(parents=True, exist_ok=True)
    manifest = dict(remote=a.remote, image=a.image, seed=a.seed, timeout=a.timeout, parallel=a.parallel, runs=planned)
    (a.out_dir/'manifest.json').write_text(json.dumps(manifest, indent=2)+'\n')
    if a.dry_run:
        print(json.dumps(manifest, indent=2)); return 0
    def execute(row):
        dest = output_dir(a.out_dir, row)
        metrics = find_metrics(dest)
        if metrics is not None: return dict(row, output=str(dest), skipped=True, metrics=metrics)
        cmd = [sys.executable, 'tools/policy-loop/scripts/loop.py', 'run-live', '--remote', a.remote,
               '--image', a.image, '--execution-mode', row['mode'], '--thinking', row['thinking'], '--model', row['model'],
               '--policy', 'serial-baseline', '--timeout', str(a.timeout), '--out-dir', str(dest), row['instance']]
        subprocess.run(cmd, check=False)
        return dict(row, output=str(dest), skipped=False, metrics=find_metrics(dest))
    with ThreadPoolExecutor(max_workers=a.parallel) as workers:
        completed = list(workers.map(execute, planned))
    report = summary(completed)
    (a.out_dir/'summary.json').write_text(json.dumps(report, indent=2)+'\n')
    (a.out_dir/'summary.md').write_text(render_summary_markdown(report))
    return 0

if __name__ == '__main__': raise SystemExit(main())
