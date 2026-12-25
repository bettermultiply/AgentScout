"""Run policy-loop work on an Overstand host; corpus and binaries stay server-side."""
from argparse import Namespace
from concurrent.futures import ThreadPoolExecutor
from hashlib import sha256
import io
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
from time import monotonic
from uuid import uuid4

import yaml

import corpus
import verify

BASE = Path('/mnt/xfs/bm-ascout')
BINARIES = ('ascout-control-plane', 'ascout-runtime-adapter', 'ascout-fs-holder')
FILTERS = ('instance', 'model', 'spec_model', 'tag', 'run_id')
MODEL = '__ASCOUT_RECORDED_MODEL__'
PI_FILES = ('auth.json', 'models.json', 'settings.json')


def command(argv, *, data=None, output=False, check=True):
    proc = subprocess.run(argv, input=data, capture_output=output, check=False, cwd=corpus.ROOT)
    if check and proc.returncode:
        if output and proc.stderr:
            raise RuntimeError(proc.stderr.decode(errors='replace').strip())
        proc.check_returncode()
    return proc


def script(argv, body):
    shell = 'bash -c ' + shlex.quote('set -euo pipefail\n' + body)
    return f'{shlex.join(argv)} {shlex.quote(shell)}' if argv else shell


class Host:
    def __init__(self, alias):
        config = json.loads(command(['overstand', 'remote', 'show', '--json'], output=True).stdout)
        entry = next((h for h in config['hosts'] if h['alias'] == alias), None)
        if entry is None:
            raise ValueError(f'unknown Overstand remote: {alias}')
        if not re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9_-]*', alias):
            raise ValueError(f'invalid Overstand remote alias: {alias}')
        self.alias = alias
        self.bin = entry['remote_bin']
        self.ssh = ['ssh', '-o', 'BatchMode=yes', '-o', 'IdentitiesOnly=yes',
                    '-i', str(Path.home()/'.config/overstand/ssh/id_ed25519')]
        if port := entry.get('port'):
            self.ssh += ['-p', str(port)]
        self.ssh += ['--', entry['host']]

    def run(self, body, **kwargs):
        return command([*self.ssh, script([], body)], **kwargs)

    def guest(self, session, *, name=None):
        return ['env', f'OVERSTAND_HOME={BASE}/overstand', f'OVERSTAND_SESSION={session}',
                'ssh', '-o', 'BatchMode=yes', f'{name}.overstand' if name else 'overstand']

    def client_guest(self, name):
        dial = shlex.join([self.bin, 'dial', f'{name}.overstand', '--port', '2222'])
        proxy = shlex.join([*self.ssh, dial])
        return ['ssh', '-o', 'BatchMode=yes', '-o', 'ControlPath=none',
                '-o', f'ProxyCommand={proxy}', f'{name}.overstand']

    def vm(self, session, body, **kwargs):
        return self.run(script(self.guest(session), body), **kwargs)

    def up(self, session, cpus, memory, idle, *, work=None, offline=False, sync=False, name=None):
        args = ['--image', 'ascout', '--cpus', str(cpus), '--memory', str(memory),
                '--idle-stop', idle, '--timeout', '90s']
        if work is not None:
            args += ['--work-dir', str(work)]
        if offline:
            args += ['--net', 'none']
        if name is not None:
            args += ['--name', name]
        if sync:
            argv = ['env', '-u', 'OVERSTAND_INSTANCE', f'OVERSTAND_SESSION={session}',
                    'overstand', 'up', '--remote', self.alias, *args]
            # Boot output must not contaminate loop.py's JSON.
            subprocess.run(argv, cwd=corpus.ROOT, stdout=sys.stderr, check=True)
        else:
            result = self.run(shlex.join(['env', f'OVERSTAND_SESSION={session}', self.bin,
                                          'up', '--local', *args]), output=True)
            print(result.stdout.decode(), end='', file=sys.stderr)

    def down(self, session):
        subprocess.run(['overstand', 'remote', 'down', '-H', self.alias, session],
                       cwd=corpus.ROOT, stdout=sys.stderr, check=True)


def fingerprint(root):
    digest = sha256(('\0'.join(BINARIES)+'\0').encode())
    paths = [root/name for name in ('Cargo.toml', 'Cargo.lock', 'build.rs')]
    for directory in ('src', 'policy_lib', 'webui'):
        paths.extend(p for p in (root/directory).rglob('*') if p.is_file() and not
                     {'node_modules', 'dist', '__pycache__'}.intersection(p.relative_to(root).parts))
    for path in sorted(paths):
        if path.is_symlink():
            raise ValueError(f'build input is a symlink: {path}')
        data = path.read_bytes()
        digest.update(os.fsencode(path.relative_to(root)) + b'\0' + sha256(data).digest())
    return digest.hexdigest()


def binaries_ready(path):
    return ' && '.join(f'test -s {path}/{name} && test -x {path}/{name}' for name in BINARIES)


BUILD = '''
cd /workspace/webui
npm ci --offline >&2 || npm ci >&2
npm run build >&2
cd /workspace
export CARGO_TARGET_DIR=/var/cache/ascout-target
args=(--release --locked --bin ascout-control-plane --bin ascout-runtime-adapter --bin ascout-fs-holder)
# Force the workspace crate to rebuild even after switching to older source mtimes.
touch build.rs
log=$(mktemp)
trap 'rm -f "$log"' EXIT
if ! cargo build --offline "${args[@]}" 2>"$log"; then
    cat "$log" >&2
    grep -Eq 'no matching package named|attempting to make an HTTP request|failed to download' "$log" || exit 1
    cargo build "${args[@]}" >&2
else
    cat "$log" >&2
fi
'''


def build(host, cpus=32, memory=32768):
    start = monotonic()
    key = fingerprint(corpus.ROOT)
    path = BASE/'bins'/key
    probe = binaries_ready(path)
    cached = host.run(probe, check=False).returncode
    if cached not in (0, 1):
        raise RuntimeError(f'could not check remote binary cache (exit {cached})')
    if cached:
        session = f'ascout-builder-{host.alias}'
        host.up(session, cpus, memory, '30m', sync=True, name=session)
        # Check the exact snapshot used; do not publish a mixed or stale worktree.
        check = ('test "$(PYTHONDONTWRITEBYTECODE=1 python3 -c ' + shlex.quote(
            'import sys; sys.path.insert(0,"tools/policy-loop/scripts"); '
            'from remote_runner import fingerprint,Path; print(fingerprint(Path.cwd()))') + f')" = {key}')
        compile_cmd = script(host.guest(session, name=session), f'cd /workspace\n{check}\n{BUILD}\n{check}\n'
                             f'tar -C /var/cache/ascout-target/release -cf - {" ".join(BINARIES)}')
        host.run(f'''mkdir -p {path.parent}
exec 9>{path.parent}/.build-lock
flock 9
if ! ({probe}); then
    temp=$(mktemp -d {path.parent}/.build.XXXXXXXX)
    trap 'rm -rf "$temp"' EXIT
    {compile_cmd} | tar -xf - -C "$temp"
    {binaries_ready('"$temp"')}
    mv -T "$temp" {path}
fi''')
    return dict(fingerprint=key, path=str(path), cache_hit=not cached, duration_seconds=monotonic()-start)


def server_index(host):
    # corpus.py has no external dependencies. Do not install anything on the host.
    source = Path(corpus.__file__).read_bytes()
    helper = f'''from tempfile import TemporaryDirectory
with TemporaryDirectory() as temp:
    root = Path({str(BASE/'corpus')!r})
    ingest(root/'runs', root/'experiments', root/'runs', Path(temp))
    print((Path(temp)/'corpus.json').read_text())
'''
    result = host.run('python3 -', data=b'__file__ = "/tmp/ascout/scripts/corpus.py"\n'+source+b'\n'+helper.encode(),
                      output=True)
    return json.loads(result.stdout)


def ingest(host, state):
    index = server_index(host)
    corpus.dump(state/'corpus.json', index)
    return index['overview']


def upload(host, session, local, remote, *, name=None):
    with tempfile.TemporaryFile() as archive:
        subprocess.run(['tar', '-C', str(local), '-czf', '-', '.'], stdout=archive, check=True)
        archive.seek(0)
        subprocess.run([*host.ssh, script([], script(host.guest(session, name=name),
                       f'umask 077; mkdir {remote}; tar --no-same-owner -m -xzf - -C {remote}'))], stdin=archive, check=True)


def guest_verify(folder):
    state = folder/'state'
    spec = corpus.load(folder/'verify.json')
    standards = yaml.safe_load((corpus.HERE/'standards/v1.yaml').read_text())

    def materialize(_rev, dest, model, side):
        shutil.copytree(folder/side, dest)
        cfg = dest/'policy.yaml'

        def adapt(value):
            if isinstance(value, dict):
                return {key: adapt(item) for key, item in value.items()}
            if isinstance(value, list):
                return [adapt(item) for item in value]
            return model if value == MODEL else value

        cfg.write_text(yaml.safe_dump(adapt(yaml.safe_load(cfg.read_text())), sort_keys=False))
        return cfg

    code, report = verify.verify(Namespace(**spec['args'], ascout_bin=Path(spec['binary'])), state, standards,
                                 revisions=spec['revisions'], stage_policy=materialize,
                                 cache_dir=Path('/var/cache/ascout-verify-cache'))
    print(json.dumps(report))
    return code


def remote_verify(host, args):
    binary = build(host)['path']
    index = server_index(host)
    for row in index['runs']:
        for key in ('run_dir', 'evidence_dir', 'metadata_source'):
            if row.get(key):
                row[key] = str(Path('/workspace')/Path(row[key]).relative_to(BASE/'corpus'))
    revisions = verify.resolve_revisions(args)
    session = f'ascout-verifier-{host.alias}'
    host.up(session, 48, 49152, '30m', work=BASE/'corpus', offline=True)
    target = '/var/tmp/ascout-verify-' + uuid4().hex
    dest = '/var/cache/ascout-verify-bins/' + Path(binary).name
    with tempfile.TemporaryDirectory(prefix='ascout-verify-') as temp:
        local = Path(temp)
        for side, rev in revisions.items():
            verify.stage(rev, local/side, MODEL)
        for rel in ('tools/policy-loop/scripts', 'tools/policy-loop/standards'):
            shutil.copytree(corpus.ROOT/rel, local/rel, ignore=shutil.ignore_patterns('__pycache__'))
        offline = local/'src/control_plane/policy/offline.py'
        offline.parent.mkdir(parents=True)
        shutil.copyfile(verify.OFFLINE, offline)
        corpus.dump(local/'state/corpus.json', index)
        corpus.dump(local/'verify.json', dict(revisions=revisions, binary=f'{dest}/{BINARIES[0]}',
                    args={key: getattr(args, key) for key in (*FILTERS, 'quick', 'include_diagnostic', 'jobs')}))
        try:
            upload(host, session, local, target)
            receive = script(host.guest(session), f'''mkdir -p {dest}
exec 9>{dest}/.lock
flock 9
if ! test -x {dest}/{BINARIES[0]}; then
    cat >{dest}/.incoming
    test -s {dest}/.incoming
    chmod 755 {dest}/.incoming
    mv {dest}/.incoming {dest}/{BINARIES[0]}
else
    cat >/dev/null
fi''')
            host.run(f'{receive} < {binary}/{BINARIES[0]}')
            result = host.vm(session, f'''owner=$(stat -c '%u:%g' /workspace/runs)
[[ ${{owner%%:*}} != 0 ]]
mkdir -p /var/cache/ascout-verify-cache
chown "$owner" /var/cache/ascout-verify-cache
chown -R "$owner" {target}
setpriv --reuid "${{owner%%:*}}" --regid "${{owner##*:}}" --clear-groups \
    python3 {target}/tools/policy-loop/scripts/remote_runner.py verify {target}''',
                             output=True, check=False)
            try:
                report = json.loads(result.stdout)
                if result.returncode not in (0, 1, 2) or report['exit_code'] != result.returncode:
                    raise ValueError('inconsistent report status')
            except (ValueError, KeyError) as exc:
                raise RuntimeError(f'verifier exit {result.returncode}: {result.stderr.decode(errors="replace")}') from exc
            return result.returncode, report
        finally:
            host.vm(session, f'rm -rf {target}')


CREDENTIAL_DIR = '/run/ascout-pi-agent'
PI_STATE_DIR = '/run/ascout-pi-state'
TMPFS_GUARD = '''
[[ $(findmnt -n -o FSTYPE --mountpoint /run) == tmpfs ]] || {
    echo 'refusing credential injection: /run is not a tmpfs mount' >&2
    exit 2
}
swap=$(swapon --noheadings --show)
[[ -z $swap ]] || {
    echo 'refusing credential injection: guest swap is enabled' >&2
    exit 2
}
'''


def guest_live(folder):
    uid, gid = map(int, os.environ['ASCOUT_CALLER'].split(':'))
    work = folder/'work'
    work.mkdir()
    os.chown(work, uid, gid)
    out = work/'output'
    credentials = Path(CREDENTIAL_DIR)
    settings = credentials/'settings.json'
    supplied = json.load(sys.stdin)
    if not isinstance(supplied, dict) or supplied.keys() - set(PI_FILES):
        raise ValueError('invalid Pi credential payload')
    os.chown(credentials, 0, gid)
    credentials.chmod(0o710)
    for name, text in supplied.items():
        path = credentials/name
        path.write_text(text)
        os.chown(path, uid, gid)
    # Keep credential files out of the runtime's writable OverlayFS upper layer.
    subprocess.run(['mount', '--bind', CREDENTIAL_DIR, CREDENTIAL_DIR], check=True)
    subprocess.run(['mount', '-o', 'remount,bind,ro', CREDENTIAL_DIR], check=True)
    spec = corpus.load(folder/'live.json')
    if spec['smoke']:
        if (credentials/'auth.json').read_text() != '{}':
            raise ValueError('smoke expected synthetic credentials')
        out.mkdir()
        run = folder/spec['label']
        (run/'policy_evidence').mkdir(parents=True)
        (run/'events.jsonl').write_text('{"message":"remote_smoke_no_model"}\n')
        (run/'policy_evidence/records.jsonl').write_text('{}\n')
        corpus.dump(out/'metrics.json', dict(instance=spec['instance'], run_id=run.name,
                    run_dir=str(run), smoke_no_model=True, acceptance_exit=0))
        (out/'acceptance_exit').write_text('0\n')
        return 0
    home = work/'home'
    share = home/'.local/share/ascout'
    share.mkdir(parents=True)
    (share/'instrumentation').symlink_to(folder/'instrumentation')
    runtime_state = Path(PI_STATE_DIR)
    runtime_state.mkdir()
    os.chown(runtime_state, uid, gid)
    if settings.is_file():
        (runtime_state/'settings.json').symlink_to(settings)
    (share/'pi-agent').symlink_to(runtime_state)
    for name in ('pi', 'core'):
        (folder/'instrumentation'/name/'node_modules').symlink_to(
            Path('/opt/ascout-suit/instrumentation-deps')/name/'node_modules')
    # The adapter is privileged, but the control plane and its agent use the socket's caller identity.
    folder.chmod(0o755)
    subprocess.run(['chown', '-R', f'{uid}:{gid}', str(home)], check=True)
    command_line = ['setpriv', '--reuid', str(uid), '--regid', str(gid), '--clear-groups',
                    sys.executable, str(Path(__file__).with_name('run_live.py')), spec['instance'],
                    '--out-dir', str(out), '--home', str(home), '--pi-agent-dir', str(credentials),
                    '--ascout-bin', str(folder/BINARIES[0]), '--model', spec['model'],
                    '--spec-model', spec['spec_model'], '--timeout', str(spec['timeout']),
                    '--environment', 'overstand-'+spec['remote']]
    bench = Path('/opt/ascout-suit/ascout-swebench')
    return subprocess.run(command_line, env=dict(os.environ, HOME=str(home), ASCOUT_BENCH_ROOT=str(bench),
                          GIT_CONFIG_COUNT='1', GIT_CONFIG_KEY_0='safe.directory',
                          GIT_CONFIG_VALUE_0=str(bench/spec['instance']/'repo'))).returncode


def live_script(folder, label):
    return f'''cd {folder}
[[ $(cat .instance) == {label} ]]
umask 077
{TMPFS_GUARD}
mkdir -m 700 {CREDENTIAL_DIR}
adapter=
cleanup() {{
    rc=$?
    trap - EXIT HUP INT TERM
    if findmnt -n --mountpoint {CREDENTIAL_DIR} >/dev/null; then
        umount {CREDENTIAL_DIR} || rc=2
    fi
    rm -rf {CREDENTIAL_DIR} {PI_STATE_DIR} || rc=2
    [[ ! -e {CREDENTIAL_DIR} && ! -e {PI_STATE_DIR} ]] && touch credentials-erased || rc=2
    if [[ -n $adapter ]]; then
        kill -TERM "$adapter" 2>/dev/null || true
        for ((j=0; j<120; j++)); do
            if ! kill -0 "$adapter" 2>/dev/null; then break; fi
            sleep 0.25
        done
        if kill -0 "$adapter" 2>/dev/null; then kill -KILL "$adapter"; fi
        if wait "$adapter"; then touch adapter-stopped; else rc=2; fi
    fi
    exit "$rc"
}}
trap cleanup EXIT
trap 'exit 2' HUP INT TERM
touch tmpfs-verified
export ASCOUT_CALLER="$(id -u nobody):$(id -g nobody)"
install -d -m 0755 /run/ascout
./{BINARIES[1]} --caller "$ASCOUT_CALLER" --listen unix:///run/ascout/runtime.sock \
    --state-dir /var/lib/ascout/fs-state >adapter.log 2>&1 &
adapter=$!
for ((i=0; i<240; i++)); do
    kill -0 "$adapter"
    if grep -q '^LISTENING ' adapter.log && [[ -S /run/ascout/runtime.sock ]]; then break; fi
    sleep 0.25
done
grep -q '^LISTENING ' adapter.log
[[ -S /run/ascout/runtime.sock ]]
python3 tools/policy-loop/scripts/remote_runner.py live {folder}
'''


def guest_export(folder):
    out = folder/'work/output'
    if out.is_symlink() or (out/'metrics.json').is_symlink():
        raise ValueError('unexpected recording symlink')
    metrics = corpus.load(out/'metrics.json')
    export = folder/'export'
    export.mkdir()
    for name in ('adapter.log', 'adapter-stopped', 'tmpfs-verified', 'credentials-erased'):
        if (folder/name).is_file():
            shutil.copyfile(folder/name, export/name)
    for name in ('control.log', 'acceptance.log', 'metrics.json', 'acceptance_exit'):
        path = out/name
        if path.is_file() and not path.is_symlink():
            shutil.copyfile(path, export/name)
    if metrics and metrics.get('run_id'):
        run_id = metrics['run_id']
        run = Path(metrics['run_dir']).resolve()
        if not re.fullmatch(r'[A-Za-z0-9_.-]+', run_id) or run.name != run_id or not run.is_relative_to(folder):
            raise ValueError('unexpected recording directory')
        if ((run/'events.jsonl').is_file() and not (run/'events.jsonl').is_symlink()
                and (run/'policy_evidence').is_dir() and not (run/'policy_evidence').is_symlink()):
            (export/'run').symlink_to(run)


def collect_live(host, session, target, label, local):
    # Both tar endpoints are on the server/guest; the client only receives lightweight files.
    area = BASE/'corpus'
    tmp = BASE/'tmp'/label
    exporter = script(host.guest(session, name=label), f'''cd {target}
[[ ! -e {CREDENTIAL_DIR} && ! -e {PI_STATE_DIR} ]]
python3 tools/policy-loop/scripts/remote_runner.py export {target}
if [[ -L export/run ]]; then
    tar -C export/run -cf export/run.tar .
    rm export/run
fi
tar -C export -cf - .''')
    host.run(f'''umask 077
mkdir -p {tmp.parent}
mkdir {tmp}
{exporter} | tar -C {tmp} -xf -
if [[ -f {tmp}/run.tar ]]; then
    mkdir {tmp}/run
    tar -C {tmp}/run -xf {tmp}/run.tar
    rm {tmp}/run.tar
fi''')
    names = ('metrics.json', 'acceptance_exit', 'adapter.log', 'tmpfs-verified', 'credentials-erased',
             'adapter-stopped', 'control.log', 'acceptance.log')
    archive = host.run(f'''cd {tmp}
files=()
for name in {" ".join(names)}; do
    if [[ -f $name && ! -L $name ]]; then files+=("$name"); fi
done
tar -cf - --files-from /dev/null "${{files[@]}}"''', output=True).stdout
    with tarfile.open(fileobj=io.BytesIO(archive), mode='r:') as stream:
        for item in stream:
            if item.name not in names or not item.isfile():
                raise ValueError(f'unexpected result archive entry: {item.name}')
            (local/item.name).write_bytes(stream.extractfile(item).read())
    metrics = corpus.load(local/'metrics.json')
    if not metrics or not metrics.get('run_id'):
        return {'diagnostics': str(tmp)}
    run_id = metrics['run_id']
    if not re.fullmatch(r'[A-Za-z0-9_.-]+', run_id) or run_id in ('.', '..'):
        raise ValueError('invalid run ID')
    if json.loads((local/'acceptance_exit').read_text()) != metrics.get('acceptance_exit'):
        raise ValueError('inconsistent acceptance status')
    run = area/'runs'/run_id
    experiment = area/'experiments'/label
    metrics['run_dir'] = str(run)
    host.run(f'''umask 077
test -s {tmp}/run/events.jsonl
test -d {tmp}/run/policy_evidence
mkdir {tmp}/experiment
cp {tmp}/acceptance_exit {tmp}/experiment/
cat >{tmp}/experiment/metrics.json
exec 9>{BASE}/.corpus-lock
flock 9
test ! -e {run} && test ! -e {experiment}
mv -T {tmp}/run {run}
if ! mv -T {tmp}/experiment {experiment}; then
    mv -T {run} {tmp}/run
    exit 1
fi
test -s {run}/events.jsonl && test -d {run}/policy_evidence
test -s {experiment}/metrics.json && test -s {experiment}/acceptance_exit''',
             data=json.dumps(metrics).encode())
    corpus.dump(local/'metrics.json', metrics)
    host.run(f'rm -rf {tmp}')
    return {'run_dir': str(run), 'experiment': str(experiment), 'run_id': run_id}


def run_live(host, args):
    if args.parallel < 1 or not 0 < args.timeout < float('inf'):
        raise ValueError('--parallel and --timeout must be positive and finite')
    if any(not re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9_.-]*', instance) for instance in args.instances):
        raise ValueError('invalid instance name')
    if args.smoke_no_model:
        credentials = {'auth.json': '{}'}
    else:
        agent = Path.home()/'.pi/agent'
        credentials = {name: (agent/name).read_text() for name in PI_FILES if (agent/name).is_file()}
    binary = build(host)['path']

    def one(instance):
        started = monotonic()
        label = f'policy-loop-{host.alias}-{uuid4().hex}'
        session = label
        target = '/var/tmp/ascout-live'
        local = (args.out_dir/label).resolve()
        local.mkdir(parents=True, mode=0o700)
        active = launched = collected = False
        result = dict(instance=instance, output=str(local), session=session, exit_code=2)
        try:
            with tempfile.TemporaryDirectory(prefix='ascout-live-') as temp:
                staging = Path(temp)
                ignored = shutil.ignore_patterns('.git', '.pi', '.env', 'auth.json', 'node_modules',
                                                 '.state', '__pycache__')
                for rel in ('tools/policy-loop/scripts', 'assets/policy', 'instrumentation'):
                    shutil.copytree(corpus.ROOT/rel, staging/rel, ignore=ignored, symlinks=True)
                if args.policy_dir.resolve() != (corpus.ROOT/'assets/policy/coding').resolve():
                    shutil.rmtree(staging/'assets/policy/coding')
                    shutil.copytree(args.policy_dir, staging/'assets/policy/coding', ignore=ignored, symlinks=True)
                corpus.dump(staging/'live.json', dict(instance=instance, label=label, remote=host.alias,
                            smoke=args.smoke_no_model, model=args.model, spec_model=args.spec_model,
                            timeout=args.timeout))
                active = True
                host.up(session, 8, 16384, 'off', work='none', offline=args.smoke_no_model,
                        sync=True, name=label)
                (staging/'.instance').write_text(label+'\n')
                upload(host, session, staging, target, name=label)
                receiver = script(host.guest(session, name=label), f'tar --no-same-owner -C {target} -xf -')
                host.run(f'tar -C {binary} -cf - {" ".join(BINARIES)} | {receiver}')
                # End-to-end SSH from this client, not a shell or temporary file on the host.
                body = script([], live_script(target, label))
                cmd = [*host.client_guest(label), f'timeout --kill-after=60s {args.timeout + 600:g}s {body}']
                launched = True
                task = command(cmd, data=json.dumps(credentials).encode(), output=True, check=False)
                (local/'ssh-exit').write_text(str(task.returncode)+'\n')
                if args.smoke_no_model and task.returncode:
                    (local/'smoke-stderr.log').write_bytes(task.stderr)
                result.update(collect_live(host, session, target, label, local))
                collected = True
                markers = ('tmpfs-verified', 'credentials-erased', 'adapter-stopped')
                result.update({name.replace('-', '_'): (local/name).is_file() for name in markers})
                complete = all((local/name).is_file() for name in markers) and 'run_id' in result
                result['exit_code'] = (0 if task.returncode == 0 else 1) if complete else 2
        except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as exc:
            result['error'] = str(exc)
        finally:
            if active:
                if not launched:
                    # Nothing can have received credentials or started the adapter yet.
                    try:
                        logs = command(['overstand', 'remote', 'logs', '-H', host.alias, label],
                                       output=True, check=False)
                        (local/'boot.log').write_bytes(logs.stdout + logs.stderr)
                        collected = True
                    except OSError as exc:
                        result['cleanup_error'] = str(exc)
                if collected:
                    try:
                        host.down(session)
                        result['destroyed'] = True
                        if args.smoke_no_model and 'run_id' in result:
                            run, experiment = result['run_dir'], result['experiment']
                            host.run(f'rm -rf {run} {experiment}; test ! -e {run}; test ! -e {experiment}')
                            result['smoke_artifacts_removed'] = True
                    except (OSError, subprocess.SubprocessError) as exc:
                        result.update(exit_code=2, cleanup_error=str(exc))
                else:
                    result['retained'] = 'guest not destroyed: artifact collection was not confirmed'
        return dict(result, duration_seconds=monotonic()-started)

    with ThreadPoolExecutor(max_workers=args.parallel) as workers:
        results = list(workers.map(one, args.instances))
    code = max(result['exit_code'] for result in results)
    return code, dict(runs=results, exit_code=code)


if __name__ == '__main__':
    action, target = sys.argv[1:]
    handler = {'verify': guest_verify, 'live': guest_live, 'export': guest_export}
    sys.exit(handler[action](Path(target)))
