"""Differential verification for data-only test runner adapters."""

import json
import math
import os
from pathlib import Path
import re
import shlex
import shutil
import signal
import subprocess
import tempfile

from .verification_matcher import CachedRun, DeclarativeRunnerAdapter, RunnerSpec


def copy_checkout(root, destination):
    def ignore(directory, names):
        return [name for name in names if name in {'.git', '__pycache__'}
                or (Path(directory) / name).is_symlink()
                or not ((Path(directory) / name).is_file() or (Path(directory) / name).is_dir())]

    shutil.copytree(root, destination, ignore=ignore)


def run_probe(argv, checkout, home, timeout, stdin='', extra_env=None):
    home.mkdir()
    env = {k: v for k, v in os.environ.items() if k in {'PATH', 'LANG', 'SYSTEMROOT'}}
    env.update(HOME=str(home), USERPROFILE=str(home), TMPDIR=str(home), TEMP=str(home), TMP=str(home),
               PYTHONDONTWRITEBYTECODE='1')
    env.update(extra_env or {})
    with subprocess.Popen(argv, cwd=checkout, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE, text=True, start_new_session=True) as process:
        try:
            out, err = process.communicate(stdin, timeout=timeout)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            raise
    return subprocess.CompletedProcess(argv, process.returncode, out, err)


_TRACE = '''
import json, os, subprocess, sys
trace = os.environ.pop('ASCOUT_PROBE_TRACE')
with open(trace, 'x', encoding='utf-8') as stream:
    print('ready', file=stream)
os.environ.pop('PYTHONPATH', None)
run = subprocess.run

def record(argv, *args, **kwargs):
    result = run(argv, *args, **kwargs)
    with open(trace, 'a', encoding='utf-8') as stream:
        print(json.dumps([list(result.args), result.returncode, result.stdout, result.stderr or '']), file=stream)
    return result

def audit(event, args):
    if event == 'os.exec':
        raise RuntimeError('replay attempted a full fallback')

subprocess.run = record
sys.addaudithook(audit)
'''


def verify_runner_spec(spec: RunnerSpec, repo_root, probe_cases, *, timeout=30) -> bool:
    """Validate against trusted probes in disposable checkouts, not a security sandbox."""
    cases = probe_cases
    try:
        spec = RunnerSpec.from_dict(spec.to_dict())
        root = Path(repo_root).resolve(strict=True)
        if not cases.rejected or not math.isfinite(timeout) or timeout <= 0:
            return False
        with tempfile.TemporaryDirectory(prefix='ascout-runner-probe-') as directory:
            temp = Path(directory).resolve()
            if temp.is_relative_to(root):
                return False
            snapshot = temp / 'snapshot'
            copy_checkout(root, snapshot)
            adapter = DeclarativeRunnerAdapter(spec)
            cmd_a, cmd_full = map(shlex.join, (cases.a, cases.a_and_b))
            if not all(adapter.accepts(cmd, str(snapshot), source=True) for cmd in (cmd_a, cmd_full)):
                return False
            (temp / 'sitecustomize.py').write_text(_TRACE, encoding='utf-8')

            def run(label, argv, stdin='', trace=None):
                checkout = temp / label
                shutil.copytree(snapshot, checkout)
                env = {'PYTHONPATH': str(temp), 'ASCOUT_PROBE_TRACE': str(trace)} if trace else None
                return run_probe(argv, checkout, temp / f'home-{label}', timeout, stdin, env)

            def combined(result):
                return result.stdout + result.stderr

            def comparable(result):
                lines = (line for line in combined(result).splitlines() if line.strip())
                return [re.sub(r'^(Ran \d+ tests? in )\d+(?:\.\d+)?s$', r'\1<time>',
                               re.sub(r'^(  File ")' + re.escape(str(temp)) + r'/(?:native|replay)-[^/]+/',
                                      r'\1<checkout>/', line))
                        for line in lines if not (spec.report_preamble and re.fullmatch(spec.report_preamble, line))]

            def replay(label, command, partial):
                plan = adapter.match(cached, command, str(snapshot))
                if not plan or plan.partial_reuse != partial or plan.needs_collection or plan.used_indices != (0,):
                    raise ValueError('unexpected replay plan')
                trace = temp / f'{label}.jsonl'
                result = run(label, ('bash', '-o', 'pipefail', '-c', plan.command), cached.output_text, trace)
                ready, *entries = trace.read_text().splitlines()
                if ready != 'ready':
                    raise ValueError('probe was not observed')
                return result, [subprocess.CompletedProcess(*json.loads(line)) for line in entries]

            native_a = run('native-a', cases.a)
            covered = dict(cases.observe(native_a))
            if not covered or native_a.returncode < 0 or cases.combined_exit(covered) != native_a.returncode:
                return False
            cached = CachedRun(cmd_a, combined(native_a), native_a.returncode)
            exact, calls = replay('replay-a', cmd_a, False)
            if calls or exact.returncode != native_a.returncode or comparable(exact) != comparable(native_a) or dict(cases.observe(exact)) != covered:
                return False
            native = run('native-full', cases.a_and_b)
            full = dict(cases.observe(native))
            if not covered.keys() < full.keys() or native.returncode < 0:
                return False
            merged, calls = replay('replay-full', cmd_full, True)
            if len(calls) != 1 or calls[0].returncode < 0:
                return False
            supplement = calls[0]
            ran = dict(cases.observe(supplement))
            if (ran.keys() != full.keys() - covered.keys() or covered | ran != full or
                    cases.combined_exit(ran) != supplement.returncode or cases.combined_exit(full) != native.returncode or
                    merged.returncode != native.returncode or comparable(merged) != comparable(native) or dict(cases.observe(merged)) != full):
                return False
            for argv in cases.rejected:
                # Existing probe arguments are argv, not shell source. Recognize
                # explicit redirect tokens without unquoting the other operands.
                rejected = ' '.join(word if word in ('>', '>>', '2>&1', '|') else shlex.quote(word) for word in argv)
                if adapter.match(cached, rejected, str(snapshot)) is not None:
                    return False
            if spec.report == 'unittest' and spec.numeric_verbosity:
                quiet = run('native-quiet', (*cases.a, '-v', '1'))
                if quiet.returncode != native_a.returncode or not combined(quiet).strip():
                    return False
                low = CachedRun(shlex.join((*cases.a, '-v', '1')), combined(quiet), quiet.returncode)
                if adapter.match(low, cmd_a, str(snapshot)) is not None:
                    return False
            return True
    except Exception:
        return False
