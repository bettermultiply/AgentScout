#!/usr/bin/env python3
"""Run one SWE-bench instance and save artifacts for policy-loop ingest."""
import argparse
from datetime import datetime, timedelta, timezone
import http.client
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import time
import tomllib

import yaml

from corpus import ROOT, dump, events, policy_dir_sha256, repo_git_commit

BENCH = Path(os.environ.get('ASCOUT_BENCH_ROOT', '/home/betmul/BETMUL/AgentScout-suit/ascout-swebench'))
PI = BENCH.with_name('pi')
PI_ENTRY = PI/'packages/coding-agent/src/cli.ts'
PI_RESOLVER = PI/'packages/coding-agent/src/experimental/source-resolver.ts'
MAIN_REPO = BENCH.with_name('AgentScout')


def request(port, path, payload=None):
    client = http.client.HTTPConnection('127.0.0.1', port, timeout=10)
    try:
        headers = {'Origin': f'http://127.0.0.1:{port}', 'Content-Type': 'application/json'}
        client.request('GET' if payload is None else 'POST', path,
                       None if payload is None else json.dumps(payload), headers)
        response = client.getresponse()
        body = response.read().decode(errors='replace')
        if not 200 <= response.status < 300:
            raise RuntimeError(f'{path}: HTTP {response.status}: {body}')
        return body
    finally:
        client.close()


def wait_for(process, seconds, description, probe):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if (result := probe()) is not None:
            return result
        if process.poll() is not None:
            raise RuntimeError(f'control plane exited {process.returncode} before {description}')
        time.sleep(0.25)
    raise TimeoutError(f'timed out waiting for {description}')


def shutdown(process, port):
    if process.poll() is None:
        try:
            request(port, '/api/shutdown', {})
        except (OSError, http.client.HTTPException, RuntimeError):
            process.terminate()
        try:
            process.wait(timeout=30)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
    return process.returncode == 0


def _failure_reason(event, observation=None):
    rows = [event, observation or {}]
    result = event.get('result')
    if isinstance(result, dict):
        rows.append(result)
    for row in rows:
        for key in ('reason', 'error', 'errorMessage', 'stopReason'):
            value = row.get(key)
            if value is not None and str(value):
                return str(value)[:500]
    return None


def task_status_detail(path):
    if path.is_file():
        # The writer may still be appending the last line.
        for line in path.read_bytes().split(b'\n')[:-1]:
            if not line:
                continue
            event = json.loads(line)
            message = event.get('message')
            if message == 'task_completed':
                return event['status'], None
            if (message in ('materialization_failed', 'turn_failed', 'task_failed')
                    and event.get('branch_id') in (None, 'authority')):
                return 'failed', _failure_reason(event)
            if message == 'branch_failed' and event.get('branch_id') == 'authority':
                return 'failed', _failure_reason(event)
            if message == 'observation':
                observation = event.get('observation') or {}
                if (observation.get('event') == 'run_status' and observation.get('error')
                        and observation.get('running') is False
                        and (observation.get('connected') is False
                             or observation.get('notice') in ('Stopped', 'Task ended'))):
                    return 'failed', _failure_reason(event, observation)
    return None


def task_status(path):
    detail = task_status_detail(path)
    return detail[0] if detail is not None else None


def prepare_workspace(source, workspace, meta):
    base = meta['base_commit']
    shutil.copytree(source, workspace, symlinks=True)
    remotes = subprocess.check_output(['git', 'remote'], cwd=workspace, text=True).splitlines()
    for remote in remotes:
        subprocess.run(['git', 'remote', 'remove', remote], cwd=workspace, check=True)
    subprocess.run(['git', 'checkout', '--quiet', '--force', '--detach', base], cwd=workspace, check=True)
    subprocess.run(['git', 'clean', '-fdx'], cwd=workspace, check=True, stdout=subprocess.DEVNULL)
    for path in meta.get('test_generated_files', []):
        dest = workspace / path
        if not dest.resolve().is_relative_to(workspace):
            raise ValueError(f'Generated path escapes workspace checkout: {path}')
        if not dest.exists():
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(source / path, dest)


def prepare(args, out):
    instance = BENCH / args.instance
    config = instance / ('public.json' if args.skip_acceptance else 'meta.json')
    meta = json.loads(config.read_text())
    base = meta['base_commit']
    workspace = out / 'workspace'
    prepare_workspace(instance / 'repo', workspace, meta)

    policy_dir = out / 'policy-staged'
    shutil.copytree(ROOT / 'assets/policy', policy_dir, ignore=shutil.ignore_patterns('__pycache__'))
    policy_name = getattr(args, 'policy', None) or 'coding'
    parts = policy_name.split('/')
    if not 1 <= len(parts) <= 2 or any(
        not part or part in ('.', '..') or '\\' in part or '\x00' in part
        for part in parts
    ):
        raise ValueError(f'invalid policy name: {policy_name!r}')
    policy_group, policy_variant = (parts[0], parts[1]) if len(parts) == 2 else (parts[0], 'policy')
    selected_policy_dir = (policy_dir / policy_group).resolve()
    if selected_policy_dir.parent != policy_dir.resolve():
        raise ValueError(f'invalid policy name: {policy_name!r}')
    if args.policy_dir is not None:
        if selected_policy_dir.is_dir() and not selected_policy_dir.is_symlink():
            shutil.rmtree(selected_policy_dir)
        else:
            selected_policy_dir.unlink(missing_ok=True)
        shutil.copytree(args.policy_dir, selected_policy_dir, ignore=shutil.ignore_patterns('__pycache__'))
    policy_file = (selected_policy_dir / f'{policy_variant}.yaml').resolve()
    if policy_file.parent != selected_policy_dir:
        raise ValueError(f'invalid policy name: {policy_name!r}')

    def replace_model(value):
        if isinstance(value, dict):
            return {key: replace_model(item) for key, item in value.items()}
        if isinstance(value, list):
            return [replace_model(item) for item in value]
        return args.spec_model if value == 'deepseek/deepseek-flash' else (
            args.model if value == 'zai-coding-cn/glm-5.4' else value
        )

    policy = replace_model(yaml.safe_load(policy_file.read_text()))
    policy_file.write_text(yaml.safe_dump(policy, sort_keys=False))
    prompt = (instance / 'problem_statement.txt').read_text().rstrip() + (
        '\n\nYou are at the repository root in a clean git checkout. The project test environment '
        'is on PATH, with PYTHONPATH configured for this checkout.\n')
    (out / 'prompt.txt').write_text(prompt)
    temp = out / 'tmp'
    temp.mkdir()

    agent = args.home / '.pi/agent'
    agent.mkdir(parents=True, exist_ok=True)
    for name in ('auth.json', 'models.json'):
        source = Path.home() / '.pi/agent' / name
        if source.is_file() and not os.path.lexists(agent / name):
            (agent / name).symlink_to(source)
    env = dict(os.environ, HOME=str(args.home), PATH=f'{instance / "venv/bin"}:{os.environ["PATH"]}',
               PYTHONPATH=os.pathsep.join(str(workspace / path) for path in ['', *meta.get('test_pythonpath', [])]),
               TMPDIR=str(temp), PYTHONDONTWRITEBYTECODE='1', ASCOUT_POLICY_DIR=str(policy_dir))
    if args.pi_agent_dir is not None:
        env['PI_CODING_AGENT_DIR'] = str(args.pi_agent_dir)
    else:
        env.pop('PI_CODING_AGENT_DIR', None)
    # Node's ESM resolver does not use NODE_PATH.
    for rel in ('instrumentation/core/node_modules', 'instrumentation/pi/node_modules'):
        if not (ROOT / rel).exists() and (MAIN_REPO / rel).is_dir():
            shutil.copytree(MAIN_REPO / rel, ROOT / rel, symlinks=True)
    return workspace, base, policy_dir, prompt, env


def record_acceptance(out, metrics, argv):
    with (out / 'acceptance.log').open('wb') as output:
        score = subprocess.run(argv, stdout=output, stderr=subprocess.STDOUT).returncode if argv else None
        if argv is None:
            output.write(b'Acceptance verification skipped.\n')
    (out / 'acceptance_exit').write_text(json.dumps(score) + '\n')
    metrics['acceptance_exit'] = score
    dump(out / 'metrics.json', metrics)
    return score


def parse_native_pi(path, duration_seconds, status, error=None, wall_start_utc=None):
    """Parse Pi's JSON event protocol, whose final message events carry usage."""
    model_calls = tool_calls = successful_turns = 0
    total_cost_usd = 0.0
    cost_seen = False
    model_seconds = tool_seconds = None
    last_error_message = None
    session_ts = None
    for line in path.read_text(errors='replace').splitlines() if path.is_file() else ():
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        if session_ts is None and event.get('type') == 'session' and event.get('timestamp'):
            try:
                session_ts = datetime.fromisoformat(event['timestamp'].replace('Z', '+00:00')).astimezone(timezone.utc)
            except (TypeError, ValueError):
                pass
        kind = event.get('type')
        if kind == 'message_end':
            message = event.get('message') or {}
            if message.get('role') == 'assistant':
                model_calls += 1
                if message.get('stopReason') == 'error':
                    msg_err = message.get('errorMessage') or event.get('errorMessage') or message.get('error')
                    if msg_err is not None and str(msg_err):
                        last_error_message = str(msg_err)[:500]
                else:
                    successful_turns += 1
                usage = message.get('usage') or event.get('usage') or {}
                cost = usage.get('cost')
                if isinstance(cost, dict): cost = cost.get('total')
                if cost is not None:
                    total_cost_usd += float(cost)
                    cost_seen = True
                if message.get('durationMs') is not None:
                    model_seconds = (model_seconds or 0.0) + float(message['durationMs']) / 1000.0
                else:
                    for key in ('duration_seconds', 'model_seconds'):
                        if usage.get(key) is not None:
                            model_seconds = (model_seconds or 0.0) + float(usage[key])
                            break
        elif kind == 'tool_execution_start':
            tool_calls += 1
        elif kind == 'tool_execution_end':
            if event.get('durationMs') is not None:
                tool_seconds = (tool_seconds or 0.0) + float(event['durationMs']) / 1000.0
            elif event.get('duration_seconds') is not None:
                tool_seconds = (tool_seconds or 0.0) + float(event['duration_seconds'])
    if status == 'succeeded' and model_calls > 0 and successful_turns == 0:
        status = 'failed'
        error = error or last_error_message or 'all assistant turns ended with stopReason=error'
    startup_seconds = None
    if wall_start_utc is not None and session_ts is not None:
        end = wall_start_utc + timedelta(seconds=duration_seconds)
        if wall_start_utc <= session_ts <= end:
            startup_seconds = round(max(0.0, (session_ts - wall_start_utc).total_seconds()), 3)
    task_wall_seconds = round(duration_seconds - startup_seconds, 3) if startup_seconds is not None else round(duration_seconds, 3)
    return dict(duration_seconds=round(duration_seconds, 3), startup_seconds=startup_seconds,
                task_wall_seconds=max(0.0, task_wall_seconds), model_calls=model_calls or None,
                tool_calls=tool_calls or None,
                model_seconds=round(model_seconds, 3) if model_seconds is not None else None,
                tool_seconds=round(tool_seconds, 3) if tool_seconds is not None else None,
                total_cost_usd=total_cost_usd if cost_seen else None,
                status=status, error=error)


def run_native(args, out, workspace, prompt, env, base):
    log = out/'native_pi.log'
    stream = out/'native_pi.jsonl'
    start = time.monotonic()
    wall_start_utc = datetime.now(timezone.utc)
    status, error = 'failed', None
    # In remote runs, remote_runner enforces equivalent outbound tool-egress blocking
    # for both modes: tool-network.sh in AScout mode and a per-UID firewall plus
    # local pinned model-gateway proxy in native mode.
    command = ['node', f'--import={PI_RESOLVER}', str(PI_ENTRY), '--print', '--mode', 'json', '--no-session',
               '--model', args.model, '--thinking', args.thinking]
    try:
        with stream.open('wb') as output, log.open('wb') as text:
            process = subprocess.run(command, input=prompt.encode(), cwd=workspace, env=env,
                                     stdout=output, stderr=text, timeout=args.timeout)
        status = 'succeeded' if process.returncode == 0 else 'failed'
        if process.returncode: error = f'Pi exited {process.returncode}'
    except subprocess.TimeoutExpired:
        status, error = 'timeout', f'timed out after {args.timeout:g}s'
    except OSError as exc:
        error = str(exc)
    metrics = parse_native_pi(stream, time.monotonic()-start, status, error, wall_start_utc)
    subprocess.run(['git', 'add', '--intent-to-add', '--all'], cwd=workspace, check=True)
    with (out/'workspace.diff').open('wb') as output:
        subprocess.run(['git', 'diff', '--binary', '--no-ext-diff', base, '--'], cwd=workspace,
                       stdout=output, check=True)
    metrics.update(instance=args.instance, execution_mode='native', policy=None,
                   policy_dir=None, model=args.model, thinking=args.thinking,
                   spec_model=args.spec_model, environment=args.environment, run_id=None,
                   run_dir=None, wall_seconds=metrics['duration_seconds'], startup_seconds=metrics['startup_seconds'],
                   task_wall_seconds=metrics['task_wall_seconds'], acceptance_exit=None)
    return metrics


def run(args, out):
    workspace, base, policy_dir, prompt, env = prepare(args, out)
    git_commit = getattr(args, 'git_commit', None)
    git_commit = repo_git_commit(ROOT) if git_commit is None else git_commit or None
    if getattr(args, 'execution_mode', 'ascout') == 'native':
        metrics = run_native(args, out, workspace, prompt, env, base)
        metrics.update(git_commit=git_commit, policy_sha256=None)
        if args.skip_acceptance:
            dump(out / 'metrics.json', metrics)
        else:
            argv = [sys.executable, str(BENCH / 'run-tests.py'), args.instance, '--repo', str(workspace)] 
            record_acceptance(out, metrics, argv)
        return int(metrics['status'] != 'succeeded' or metrics.get('acceptance_exit') not in (None, 0))
    policy_sha256 = getattr(args, 'policy_sha256', None)
    if policy_sha256 is None:
        # Identify the input policy, before prepare() substitutes model names in its copy.
        source = getattr(args, 'policy_dir', None) or ROOT/'assets/policy'/args.policy.partition('/')[0]
        policy_sha256 = policy_dir_sha256(source)
    config = args.home / '.config/ascout/config.toml'
    file_config = tomllib.loads(config.read_text()) if config.is_file() else {}
    configured_runs = file_config.get('runs_dir', '~/.local/share/ascout/runs')
    runs = (args.home / configured_runs[2:] if configured_runs.startswith('~/') else workspace / configured_runs)
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        port = sock.getsockname()[1]
    command = [str(args.ascout_bin), str(PI), '--cwd', str(workspace), '--policy', args.policy,
               '--web', f'127.0.0.1:{port}', '--model', args.model, '--thinking', args.thinking,
               '--runtime-endpoint', args.runtime_socket]
    log = out / 'control.log'
    run_id = run_dir = error = None
    status = 'failed'
    start = time.monotonic()
    prompt_start = None
    task_end = None
    with log.open('wb') as output:
        process = None
        try:
            process = subprocess.Popen(command, cwd=workspace, env=env, stdin=subprocess.DEVNULL,
                                       stdout=output, stderr=subprocess.STDOUT)
            banner = f'AScout browser UI: http://127.0.0.1:{port}'
            wait_for(process, 90, 'browser UI', lambda: (
                True if banner in log.read_text(errors='replace').splitlines() else None))
            run_id = json.loads(request(port, '/api/runs', {}))['run_id']
            run_dir = (runs / run_id).resolve()
            api = f'/api/runs/{run_id}'
            event_path = run_dir / 'events.jsonl'

            def ready():
                if task_status(event_path) == 'failed':
                    raise RuntimeError('authority failed before readiness')
                try:
                    state = json.loads(request(port, api + '/input-status'))
                except (OSError, http.client.HTTPException):
                    return None
                if state.get('error'):
                    raise RuntimeError(state['error'])
                return True if state.get('ready') else None

            wait_for(process, 90, 'authority readiness', ready)
            prompt_start = time.monotonic()
            request(port, api + '/request', {'action': 'prompt', 'prompt': prompt})
            result = wait_for(process, args.timeout, 'task completion',
                              lambda: task_status_detail(event_path))
            task_end = time.monotonic()
            if isinstance(result, tuple):
                status, error = result
            else:
                status = result
        except (OSError, http.client.HTTPException, RuntimeError, ValueError, KeyError) as exc:
            error = str(exc)
        finally:
            wall_seconds = time.monotonic() - start
            if prompt_start is None:
                startup_seconds, task_wall_seconds = wall_seconds, 0.0
            else:
                startup_seconds = prompt_start - start
                task_wall_seconds = (task_end or time.monotonic()) - prompt_start
            if process is not None and not shutdown(process, port):
                status = 'failed'
                error = error or f'control plane exited {process.returncode} at shutdown'

    event_log = out / 'events.jsonl'
    if run_dir is not None and (run_dir / event_log.name).is_file():
        shutil.copyfile(run_dir / event_log.name, event_log)
    else:
        event_log.touch()
    # Include new, non-ignored files in the diff without staging their content.
    subprocess.run(['git', 'add', '--intent-to-add', '--all'], cwd=workspace, check=True)
    with (out / 'workspace.diff').open('wb') as output:
        subprocess.run(['git', 'diff', '--binary', '--no-ext-diff', base, '--'], cwd=workspace,
                       stdout=output, check=True)

    observed = events(out)
    metrics = dict(instance=args.instance, execution_mode='ascout', policy=args.policy, policy_dir=str(policy_dir), model=args.model,
                   thinking=args.thinking, spec_model=args.spec_model, environment=args.environment,
                   run_id=run_id, run_dir=str(run_dir) if run_dir else None, wall_seconds=round(wall_seconds, 3),
                   duration_seconds=round(wall_seconds, 3), startup_seconds=round(startup_seconds, 3),
                   task_wall_seconds=round(max(0.0, task_wall_seconds), 3),
                   model_calls=observed['timing'].get('authority_model_count'),
                   tool_calls=observed['timing'].get('authority_tool_count'),
                   model_seconds=observed['timing'].get('authority_model_seconds'),
                   tool_seconds=observed['timing'].get('authority_tool_seconds'), total_cost_usd=observed['cost'],
                   status=status, cost=observed['cost'], candidate_branches=observed['candidate_starts'],
                   timing=observed['timing'], acceptance_exit=None, error=error,
                   git_commit=git_commit, policy_sha256=policy_sha256)
    acceptance_exit = None
    if args.skip_acceptance:
        dump(out / 'metrics.json', metrics)
    else:
        argv = ([sys.executable, str(BENCH / 'run-tests.py'), args.instance, '--repo', str(workspace)]
                if status == 'succeeded' and not args.no_verify else None)
        acceptance_exit = record_acceptance(out, metrics, argv)
    if error:
        print(error, file=sys.stderr)
    print(json.dumps(metrics, indent=2))
    return int(status != 'succeeded' or acceptance_exit not in (None, 0))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    instances = {path.parent.name for name in ('public.json', 'meta.json') for path in BENCH.glob(f'*/{name}')}
    parser.add_argument('instance', choices=sorted(instances))
    parser.add_argument('--out-dir', type=Path, required=True)
    parser.add_argument('--policy', default='coding')
    parser.add_argument('--policy-dir', type=Path)
    # Remote runs supply provenance from the checkout, which the guest cannot see.
    parser.add_argument('--git-commit', help=argparse.SUPPRESS)
    parser.add_argument('--policy-sha256', help=argparse.SUPPRESS)
    parser.add_argument('--pi-agent-dir', type=Path)
    parser.add_argument('--model', default='zai/glm-5.4')
    parser.add_argument('--execution-mode', choices=('ascout', 'native'), default='ascout')
    parser.add_argument('--thinking', default='high')
    parser.add_argument('--spec-model', default='zai/glm-5.3-flash')
    parser.add_argument('--ascout-bin', type=Path, default=ROOT / 'target/release/ascout-control-plane')
    parser.add_argument('--home', type=Path, default=Path('/var/tmp/ascout-bench-home'))
    parser.add_argument('--timeout', type=float, default=900)
    parser.add_argument('--environment', default='local-btrfs-loop', help='environment label recorded in metrics')
    parser.add_argument('--runtime-socket', default='unix:///run/ascout/runtime.sock')
    parser.add_argument('--no-verify', action='store_true')
    parser.add_argument('--skip-acceptance', action='store_true',
                        help='prepare using public.json only; leave acceptance to the caller')
    args = parser.parse_args()
    if args.execution_mode == 'ascout':
        sock_path = Path(args.runtime_socket.removeprefix('unix://'))
        if not sock_path.is_absolute() or not sock_path.is_socket():
            parser.error(f'Runtime adapter socket not found: {sock_path}. Start ascout-runtime-adapter first.')
        args.runtime_socket = f'unix://{sock_path}'

    args.home = args.home.resolve()
    args.ascout_bin = args.ascout_bin.resolve()
    out = args.out_dir.resolve()
    try:
        out.mkdir(parents=True, mode=0o700, exist_ok=False)
        return run(args, out)
    except (OSError, ValueError, subprocess.SubprocessError, yaml.YAMLError) as exc:
        parser.exit(1, f'Run failed: {exc}\n')


if __name__ == '__main__':
    raise SystemExit(main())
