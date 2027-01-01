"""Run policy-loop work on an Overstand host; corpus and binaries stay server-side."""
from argparse import Namespace
from concurrent.futures import ThreadPoolExecutor
from hashlib import sha256
import io
import json
import os
from pathlib import Path
import pwd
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
import native_egress
import verify

BASE = Path('/mnt/xfs/bm-ascout')
SUIT = Path('/opt/ascout-suit')
BENCH = SUIT/'ascout-swebench'
LOCAL_BENCH = Path('/home/betmul/BETMUL/AgentScout-suit/ascout-swebench')
LIVE_CGROUP = '/sys/fs/cgroup/ascout-policy-live'
LIFECYCLE_MARKERS = ('tmpfs-verified', 'credentials-erased', 'adapter-stopped', 'model-stopped')
BINARIES = ('ascout-control-plane', 'ascout-runtime-adapter', 'ascout-fs-holder')
FILTERS = ('instance', 'model', 'spec_model', 'tag', 'run_id')
MODEL = '__ASCOUT_RECORDED_MODEL__'
PI_FILES = ('auth.json', 'models.json')
NAME_PATTERN = r'[A-Za-z0-9][A-Za-z0-9_.-]*'
POLICY_PATTERN = rf'{NAME_PATTERN}(?:/{NAME_PATTERN})?'
POLICY_STATE_MOUNT = Path('/data/policy_state')


def command(argv, *, data=None, stdin=None, output=False, check=True):
    proc = subprocess.run(argv, input=data, stdin=stdin, capture_output=output, check=False, cwd=corpus.ROOT)
    if check and proc.returncode:
        if output and proc.stderr:
            raise RuntimeError(proc.stderr.decode(errors='replace').strip())
        proc.check_returncode()
    return proc


def bash_argv(body):
    return ['bash', '-c', 'set -euo pipefail\n' + body]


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
        return command([*self.ssh, shlex.join(bash_argv(body))], **kwargs)

    def exec(self, name, argv, *, work_dir=None, **kwargs):
        cmd = ['overstand', 'exec', '-H', self.alias, '--name', name]
        if work_dir is not None:
            cmd += ['--work-dir', str(work_dir)]
        return command([*cmd, '--', *argv], **kwargs)

    def exec_script(self, name, body, *, work_dir=None, **kwargs):
        return self.exec(name, bash_argv(body), work_dir=work_dir, **kwargs)

    def host_exec(self, name, argv, *, work_dir=None):
        cmd = [self.bin, 'exec', '--local', '--name', name]
        if work_dir is not None:
            cmd += ['--work-dir', str(work_dir)]
        return shlex.join([*cmd, '--', *argv])

    def host_exec_script(self, name, body, *, work_dir=None):
        return self.host_exec(name, bash_argv(body), work_dir=work_dir)

    def up(self, name, cpus, memory, idle, *, image='ascout', work=None, mounts=(), offline=False, force=False):
        args = ['--image', image, '--cpus', str(cpus), '--memory', str(memory),
                '--idle-stop', idle, '--timeout', '90s', '--name', name, '-q']
        if work is not None:
            args += ['--work-dir', str(work)]
        for mount in mounts:
            args += ['--mount', mount]
        if offline:
            args += ['--net', 'none']
        if force:
            args.append('--force')
        env = {key: value for key, value in os.environ.items() if key != 'OVERSTAND_INSTANCE'}
        env['OVERSTAND_SESSION'] = name
        # Keep stdout clean for loop.py's JSON even if an older binary prints banners.
        subprocess.run(['overstand', 'up', '--remote', self.alias, *args],
                       cwd=corpus.ROOT, env=env, stdout=sys.stderr, check=True)

    def down(self, name):
        subprocess.run(['overstand', 'remote', 'down', '-H', self.alias, name],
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
        worktree = sha256(os.fsencode(corpus.ROOT.resolve())).hexdigest()[:8]
        name = f'ascout-builder-{host.alias}-{worktree}'
        host.up(name, cpus, memory, '30m', force=True)
        # Check the exact snapshot used; do not publish a mixed or stale worktree.
        check = ('test "$(PYTHONDONTWRITEBYTECODE=1 python3 -c ' + shlex.quote(
            'import sys; sys.path.insert(0,"tools/policy-loop/scripts"); '
            'from remote_runner import fingerprint,Path; print(fingerprint(Path.cwd()))') + f')" = {key}')
        compile_cmd = host.host_exec_script(
            name,
            f'{check}\n{BUILD}\n{check}\n'
            f'tar -C /var/cache/ascout-target/release -cf - {" ".join(BINARIES)}',
            work_dir='/workspace',
        )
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


def upload(host, name, local, remote):
    with tempfile.TemporaryFile() as archive:
        subprocess.run(['tar', '-C', str(local), '-czf', '-', '.'], stdout=archive, check=True)
        archive.seek(0)
        host.exec(name, ['bash', '-ec', 'umask 077; mkdir "$1"; tar --no-same-owner -m -xzf - -C "$1"',
                         '_', remote], stdin=archive)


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
                row[key] = str(Path('/data/corpus')/Path(row[key]).relative_to(BASE/'corpus'))
    revisions = verify.resolve_revisions(args)
    name = f'ascout-verifier-{host.alias}'
    host.up(name, 48, 49152, '30m', work='none', mounts=('corpus',), offline=True)
    target = '/var/tmp/ascout-verify-' + uuid4().hex
    dest = '/var/cache/ascout-verify-bins/' + Path(binary).name
    with tempfile.TemporaryDirectory(prefix='ascout-verify-') as temp:
        local = Path(temp)
        policy = getattr(args, 'policy', 'coding') or 'coding'
        for side, rev in revisions.items():
            verify.stage(rev, local/side, MODEL, policy)
        for rel in ('tools/policy-loop/scripts', 'tools/policy-loop/standards'):
            shutil.copytree(corpus.ROOT/rel, local/rel, ignore=shutil.ignore_patterns('__pycache__'))
        offline = local/'src/control_plane/policy/offline.py'
        offline.parent.mkdir(parents=True)
        shutil.copyfile(verify.OFFLINE, offline)
        corpus.dump(local/'state/corpus.json', index)
        spec_args = {key: getattr(args, key) for key in (*FILTERS, 'quick', 'include_diagnostic', 'jobs')}
        spec_args['policy'] = policy
        corpus.dump(local/'verify.json', dict(revisions=revisions, binary=f'{dest}/{BINARIES[0]}',
                    args=spec_args))
        try:
            upload(host, name, local, target)
            receive = host.host_exec_script(name, f'''mkdir -p {dest}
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
            result = host.exec_script(name, f'''owner=$(stat -c '%u:%g' /data/corpus/runs)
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
            host.exec(name, ['rm', '-rf', target])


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


def _is_pi_provider_catalog(path, root):
    if path.relative_to(root).as_posix() not in (
            'opt/ascout-suit/pi/packages/ai/src/providers/data/meta.json',
            'opt/ascout-suit/pi/packages/ai/dist/providers/data/meta.json',
    ) or path.is_symlink() or not path.is_file():
        return False

    benchmark_keys = {'test_patch', 'FAIL_TO_PASS', 'PASS_TO_PASS', 'base_commit', 'instance_id'}

    def check_keys(pairs):
        obj = dict(pairs)
        if len(obj) != len(pairs) or benchmark_keys.intersection(obj):
            raise ValueError('unexpected provider catalog keys')
        return obj

    try:
        data = json.loads(path.read_text(), object_pairs_hook=check_keys)
    except (OSError, ValueError, RecursionError):
        return False
    return isinstance(data, dict) and bool(data) and all(
        isinstance(models, dict) and models and all(
            isinstance(model, dict) and model.get('provider') == 'meta' for model in models.values()
        ) for models in data.values()
    )


def metadata_paths(root):
    def fail(error):
        raise error

    for parent, dirs, files in os.walk(root, onerror=fail):
        if parent == '/':
            dirs[:] = [name for name in dirs if name not in ('proc', 'sys')]
        if 'meta.json' in dirs or 'meta.json' in files:
            candidate = Path(parent)/'meta.json'
            if not _is_pi_provider_catalog(candidate, root):
                yield candidate
        if 'meta.json' in dirs:
            dirs.remove('meta.json')


def instance_dirs(bench):
    return {path for path in bench.iterdir() if path.is_dir() or path.is_symlink()}


def assert_isolated(bench, instance, root):
    if bench.is_symlink() or instance.is_symlink() or instance_dirs(bench) != {instance}:
        raise RuntimeError('benchmark isolation failed: expected only the selected instance directory')
    if leftover := next(metadata_paths(root), None):
        raise RuntimeError(f'benchmark isolation failed: residual metadata at {leftover}')


def remove_path(path):
    if path.is_dir() and not path.is_symlink():
        shutil.rmtree(path)
    else:
        path.unlink()


def isolate_benchmark(bench, instance, root):
    if bench.is_symlink() or instance.is_symlink() or not instance.is_dir():
        raise ValueError('unexpected benchmark instance directory')
    public = instance/'public.json'
    private = instance/'meta.json'
    if public.is_symlink() or private.is_symlink():
        raise ValueError('unexpected benchmark metadata symlink')
    config = corpus.load(public) if public.exists() else corpus.load(private)
    # Even in transition, do not forward test commands, patches, or expected results.
    safe = {key: config[key] for key in ('test_generated_files', 'test_pythonpath') if key in config}
    safe['base_commit'] = config['base_commit']
    private.unlink(missing_ok=True)
    corpus.dump(public, safe)
    public.chmod(0o644)
    for path in instance_dirs(bench) - {instance}:
        remove_path(path)
    for path in list(metadata_paths(root)):
        remove_path(path)
    assert_isolated(bench, instance, root)


def guest_isolate(folder):
    spec = corpus.load(folder/'live.json')
    isolate_benchmark(BENCH, BENCH/spec['instance'], Path('/'))


def _smoke_verify_native_egress(credentials, uid, gid):
    import http.server
    import threading

    class DummyUpstream(http.server.BaseHTTPRequestHandler):
        protocol_version = 'HTTP/1.1'

        def do_GET(self):
            if self.path != '/v1/stream':
                self.send_response(404)
                self.send_header('Content-Length', '0')
                self.send_header('Connection', 'close')
                self.end_headers()
                return
            chunk = b'data: smoke-ok\n\n'
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.send_header('Transfer-Encoding', 'chunked')
            self.send_header('Connection', 'close')
            self.end_headers()
            self.wfile.write(f'{len(chunk):x}\r\n'.encode('ascii') + chunk + b'\r\n0\r\n\r\n')
            self.wfile.flush()

        def log_message(self, *_args):
            return

    upstream = http.server.ThreadingHTTPServer(('127.0.0.1', 0), DummyUpstream)
    upstream.daemon_threads = True
    upstream_thread = threading.Thread(target=upstream.serve_forever, kwargs={'poll_interval': 0.1}, daemon=True)
    upstream_thread.start()
    try:
        upstream_url = f'http://127.0.0.1:{upstream.server_address[1]}/v1'
        with native_egress.UpstreamProxy(upstream_url) as proxy:
            native_egress.configure_credentials_proxy(
                credentials, 'smoke-local', 'smoke-model', proxy.proxy_base_url, uid, gid,
            )
            probe = (
                'import json, socket, sys, urllib.error, urllib.request\n'
                'base_url = json.loads(open(sys.argv[1]).read())["providers"]["smoke-local"]["baseUrl"]\n'
                'body = urllib.request.urlopen(base_url + "/stream", timeout=5).read()\n'
                'assert body == b"data: smoke-ok\\n\\n", repr(body)\n'
                'try:\n'
                '    socket.create_connection(("1.1.1.1", 443), timeout=2).close()\n'
                '    raise SystemExit("unexpected external TCP success")\n'
                'except OSError:\n'
                '    pass\n'
                'try:\n'
                '    socket.getaddrinfo("example.com", 443)\n'
                '    raise SystemExit("unexpected external DNS success")\n'
                'except OSError:\n'
                '    pass\n'
            )
            subprocess.run(
                ['setpriv', '--reuid', str(uid), '--regid', str(gid), '--clear-groups',
                 sys.executable, '-c', probe, str(credentials / 'models.json')],
                check=True,
            )
    finally:
        upstream.shutdown()
        upstream.server_close()
        upstream_thread.join(timeout=5)


def guest_live(folder):
    spec = corpus.load(folder/'live.json')
    assert_isolated(BENCH, BENCH/spec['instance'], Path('/'))
    uid, gid = map(int, os.environ['ASCOUT_CALLER'].split(':'))
    work = folder/'work'
    work.mkdir()
    os.chown(work, uid, gid)
    out = work/'output'
    credentials = Path(CREDENTIAL_DIR)
    supplied = json.load(sys.stdin)
    if not isinstance(supplied, dict) or supplied.keys() - set(PI_FILES):
        raise ValueError('invalid Pi credential payload')
    # Keep credentials in RAM while allowing Pi to create auth.json.lock.
    subprocess.run(['mount', '-t', 'tmpfs', '-o', f'mode=0700,uid={uid},gid={gid},size=4M',
                    'tmpfs', CREDENTIAL_DIR], check=True)
    for name, text in supplied.items():
        path = credentials/name
        path.write_text(text)
        path.chmod(0o600)
        os.chown(path, uid, gid)
    folder.chmod(0o755)
    is_native = spec.get('execution_mode', 'ascout') == 'native'
    if is_native:
        native_egress.install_egress_firewall(uid)
    if spec['smoke']:
        from run_live import prepare_workspace

        if (credentials/'auth.json').read_text() != '{}':
            raise ValueError('smoke expected synthetic credentials')
        out.mkdir()
        os.chown(out, uid, gid)
        instance = BENCH/spec['instance']
        meta = corpus.load(instance/'public.json')
        workspace = out/'workspace'
        prepare_workspace(instance/'repo', workspace, meta)
        git = ['git', '-C', str(workspace)]
        commits = int(subprocess.check_output([*git, 'rev-list', '--count', 'HEAD']))
        if commits <= 100 or subprocess.check_output([*git, 'remote']).strip():
            raise RuntimeError('smoke workspace must retain its history and have no remotes')
        if spec['instance'] == 'astropy__astropy-14995':
            subprocess.run([*git, 'merge-base', '--is-ancestor', 'v5.2.dev', 'HEAD'], check=True)
            subprocess.run([*git, 'show', 'v5.2.dev:astropy/nddata/mixins/ndarithmetic.py'],
                           check=True, stdout=subprocess.DEVNULL)
        if is_native:
            _smoke_verify_native_egress(credentials, uid, gid)
            username = pwd.getpwuid(uid).pw_name
            with (out/'native_pi.log').open('wb') as log:
                subprocess.run(['setpriv', '--reuid', str(uid), '--regid', str(gid), '--clear-groups',
                                'node', f'--import={SUIT}/pi/packages/coding-agent/src/experimental/source-resolver.ts',
                                f'{SUIT}/pi/packages/coding-agent/src/cli.ts', '--help'],
                               cwd=workspace, stdout=log, stderr=subprocess.STDOUT, check=True,
                               env=dict(os.environ, HOME=str(work), USER=username, LOGNAME=username,
                                        PI_CODING_AGENT_DIR=str(credentials)))
        run = folder/spec['label']
        (run/'policy_evidence').mkdir(parents=True)
        (run/'events.jsonl').write_text('{"message":"remote_smoke_no_model"}\n')
        (run/'policy_evidence/records.jsonl').write_text('{}\n')
        metric_path = out/'metrics.json'
        corpus.dump(metric_path, dict(instance=spec['instance'], execution_mode=spec.get('execution_mode', 'ascout'),
                    model=spec.get('model'), thinking=spec.get('thinking'), policy=spec.get('policy'),
                    run_id=run.name, run_dir=str(run), smoke_no_model=True, workspace_commits=commits,
                    duration_seconds=0, model_calls=None, tool_calls=None, model_seconds=None,
                    tool_seconds=None, total_cost_usd=None, acceptance_exit=None, git_commit=spec.get('git_commit'),
                    policy_sha256=None if is_native else spec.get('policy_sha256')))
        os.chown(metric_path, uid, gid)
        return 0
    home = work/'home'
    share = home/'.local/share/ascout'
    share.mkdir(parents=True)
    (share/'instrumentation').symlink_to(folder/'instrumentation')
    if spec.get('policy_state'):
        policy_state_in = folder/'policy_state_in'
        if policy_state_in.is_dir() and not policy_state_in.is_symlink():
            def ignore_nonregular(directory, names):
                paths = (Path(directory)/name for name in names)
                return [p.name for p in paths if p.is_symlink() or not (p.is_dir() or p.is_file())]
            shutil.copytree(policy_state_in, share/'policy_state', ignore=ignore_nonregular)
    runtime_state = Path(PI_STATE_DIR)
    runtime_state.mkdir()
    os.chown(runtime_state, uid, gid)
    (share/'pi-agent').symlink_to(runtime_state)
    for name in ('pi', 'core'):
        deps = SUIT/'instrumentation-deps'/name/'node_modules'
        if deps.is_dir():
            (folder/'instrumentation'/name/'node_modules').symlink_to(deps)
    # The adapter is privileged, but the control plane and its agent use the socket's caller identity.
    subprocess.run(['chown', '-R', f'{uid}:{gid}', str(home)], check=True)
    command_line = ['setpriv', '--reuid', str(uid), '--regid', str(gid), '--clear-groups',
                    sys.executable, str(Path(__file__).with_name('run_live.py')), spec['instance'],
                    '--policy', spec.get('policy', 'coding'),
                    '--out-dir', str(out), '--home', str(home), '--pi-agent-dir', str(credentials),
                    '--ascout-bin', str(folder/BINARIES[0]), '--model', spec['model'],
                    '--spec-model', spec['spec_model'], '--timeout', str(spec['timeout']),
                    '--environment', 'overstand-'+spec['remote'], '--skip-acceptance',
                    '--execution-mode', spec.get('execution_mode', 'ascout'), '--thinking', spec.get('thinking', 'high')]
    if 'git_commit' in spec:
        command_line.extend(['--git-commit', spec['git_commit'] or ''])
    if spec.get('policy_sha256') is not None:
        command_line.extend(['--policy-sha256', spec['policy_sha256']])
    assert_isolated(BENCH, BENCH/spec['instance'], Path('/'))
    username = pwd.getpwuid(uid).pw_name
    run_env = dict(os.environ, HOME=str(home), USER=username, LOGNAME=username,
                   ASCOUT_BENCH_ROOT=str(BENCH), GIT_CONFIG_COUNT='1', GIT_CONFIG_KEY_0='safe.directory',
                   GIT_CONFIG_VALUE_0=str(BENCH/spec['instance']/'repo'))
    if is_native:
        provider, model_id, upstream_base_url = native_egress.resolve_pi_model_upstream(
            SUIT/'pi', credentials, spec['model'], uid=uid, gid=gid,
        )
        with native_egress.UpstreamProxy(upstream_base_url) as proxy:
            native_egress.configure_credentials_proxy(
                credentials, provider, model_id, proxy.proxy_base_url, uid, gid,
            )
            return subprocess.run(command_line, env=run_env).returncode
    return subprocess.run(command_line, env=run_env).returncode


def live_script(folder, label):
    return f'''cd {folder}
[[ $(cat .instance) == {label} ]]
umask 077
{TMPFS_GUARD}
python3 tools/policy-loop/scripts/remote_runner.py isolate {folder}
cgroup={LIVE_CGROUP}
mkdir "$cgroup"
cleanup() {{
    rc=$?
    trap - EXIT HUP INT TERM
    if (echo 1 > "$cgroup/cgroup.kill"); then
        for ((j=0; j<120; j++)); do
            if grep -qx 'populated 0' "$cgroup/cgroup.events" &&
                find "$cgroup" -depth -type d -exec rmdir {{}} + 2>/dev/null; then
                touch model-stopped adapter-stopped
                break
            fi
            sleep 0.25
        done
    fi
    [[ ! -e $cgroup ]] || rc=2
    if findmnt -n --mountpoint {CREDENTIAL_DIR} >/dev/null; then
        umount {CREDENTIAL_DIR} || rc=2
    fi
    rm -rf {CREDENTIAL_DIR} {PI_STATE_DIR} || rc=2
    [[ ! -e {CREDENTIAL_DIR} && ! -e {PI_STATE_DIR} ]] && touch credentials-erased || rc=2
    exit "$rc"
}}
trap cleanup EXIT
trap 'exit 2' HUP INT TERM
[[ -w $cgroup/cgroup.kill ]]
mkdir -m 700 {CREDENTIAL_DIR}
touch tmpfs-verified
export ASCOUT_CALLER="$(id -u nobody):$(id -g nobody)"
install -d -m 0755 /run/ascout
if [[ $(python3 -c 'import json; print(json.load(open("live.json"))["execution_mode"])') == native ]]; then
    (
    echo "$BASHPID" > "$cgroup/cgroup.procs"
    python3 tools/policy-loop/scripts/remote_runner.py live {folder}
    )
else
    # AScout mode wraps tools and starts the adapter; native mode has neither.
    mv ./{BINARIES[2]} ./{BINARIES[2]}.real
    install -m 0755 tools/policy-loop/scripts/tool-network.sh ./{BINARIES[2]}
    (
    echo "$BASHPID" > "$cgroup/cgroup.procs"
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
    )
fi
'''


def guest_accept(folder):
    if any(os.path.lexists(path) for path in (LIVE_CGROUP, CREDENTIAL_DIR, PI_STATE_DIR)) or not all(
            (folder/name).is_file() for name in LIFECYCLE_MARKERS):
        raise RuntimeError('refusing private metadata: live processes or credentials not confirmed gone')
    spec = corpus.load(folder/'live.json')
    instance = BENCH/spec['instance']
    assert_isolated(BENCH, instance, Path('/'))
    meta = json.load(sys.stdin)
    if (meta['base_commit'] != corpus.load(instance/'public.json')['base_commit']
            or meta.get('instance_id', spec['instance']) != spec['instance']):
        raise ValueError('acceptance metadata does not match the prepared instance')
    with (instance/'meta.json').open('x') as output:
        json.dump(meta, output)
    (instance/'meta.json').chmod(0o644)
    account = pwd.getpwnam('nobody')
    with tempfile.TemporaryDirectory(prefix='ascout-accept-home-') as accept_home:
        os.chown(accept_home, account.pw_uid, account.pw_gid)
        accept_env = dict(os.environ, HOME=accept_home, USER=account.pw_name, LOGNAME=account.pw_name)
        for name in ('XDG_CACHE_HOME', 'XDG_CONFIG_HOME', 'XDG_DATA_HOME', 'XDG_STATE_HOME', 'PYLINTHOME'):
            accept_env.pop(name, None)
        subprocess.run(['unshare', '--net', 'setpriv', '--reuid', str(account.pw_uid), '--regid', str(account.pw_gid),
                        '--clear-groups',
                        sys.executable, str(__file__), 'score', str(folder)], check=True, env=accept_env)


def guest_score(folder):
    from run_live import record_acceptance

    out = folder/'work/output'
    spec = corpus.load(folder/'live.json')
    metrics = corpus.load(out/'metrics.json')
    if metrics is None:
        return
    mode = ['--base-check'] if spec['smoke'] else ['--repo', str(out/'workspace')]
    argv = [sys.executable, str(BENCH/'run-tests.py'), spec['instance'], *mode]
    record_acceptance(out, metrics, argv if spec['smoke'] or (out/'workspace').is_dir() else None)


def accept_live(host, name, target, instance):
    argv = ['python3', 'tools/policy-loop/scripts/remote_runner.py', 'accept', target]
    source = shlex.quote(str(BASE/'swebench-meta'/instance/'meta.json'))
    source_state = host.run(f'test -e {source}', check=False).returncode
    if source_state == 1:
        with (LOCAL_BENCH/instance/'meta.json').open('rb') as meta:
            return host.exec(name, argv, work_dir=target, stdin=meta)
    if source_state:
        raise RuntimeError(f'metadata source check failed on {host.alias}: exit {source_state}')
    return host.run(f'{host.host_exec(name, argv, work_dir=target)} < {source}')


def guest_export(folder):
    out = folder/'work/output'
    if out.is_symlink() or (out/'metrics.json').is_symlink():
        raise ValueError('unexpected recording symlink')
    metrics = corpus.load(out/'metrics.json')
    export = folder/'export'
    export.mkdir()
    for name in ('adapter.log', *LIFECYCLE_MARKERS):
        if (folder/name).is_file():
            shutil.copyfile(folder/name, export/name)
    for name in ('control.log', 'native_pi.log', 'native_pi.jsonl', 'workspace.diff', 'acceptance.log', 'metrics.json', 'acceptance_exit'):
        path = out/name
        if path.is_file() and not path.is_symlink():
            shutil.copyfile(path, export/name)
    ascout_log = folder/'work/home/.local/share/ascout/ascout.log'
    if (ascout_log.is_file() and not ascout_log.is_symlink()
            and ascout_log.resolve().is_relative_to(folder.resolve())):
        shutil.copyfile(ascout_log, export/'ascout.log')
    if metrics and metrics.get('run_id'):
        run_id = metrics['run_id']
        run = Path(metrics['run_dir']).resolve()
        if not re.fullmatch(r'[A-Za-z0-9_.-]+', run_id) or run.name != run_id or not run.is_relative_to(folder):
            raise ValueError('unexpected recording directory')
        agent_log = run/'agent.log'
        if agent_log.is_file() and not agent_log.is_symlink():
            shutil.copyfile(agent_log, export/'agent.log')
        if ((run/'events.jsonl').is_file() and not (run/'events.jsonl').is_symlink()
                and (run/'policy_evidence').is_dir() and not (run/'policy_evidence').is_symlink()):
            (export/'run').symlink_to(run)
        state = run.parent/'policy_state'
        if state.is_dir() and not state.is_symlink():
            for policy in state.iterdir():
                source = policy/'runs'/f'{run_id}.json'
                if (re.fullmatch(NAME_PATTERN, policy.name) and not policy.is_symlink()
                        and not source.parent.is_symlink() and not source.is_symlink()
                        and source.is_file() and source.resolve().is_relative_to(folder.resolve())):
                    dest = export/'policy_state'/source.relative_to(state)
                    dest.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copyfile(source, dest)


# Executed on the corpus host under its lock. Never extract guest-provided paths directly.
ARCHIVE_POLICY_STATE = r'''import os, re, shutil, sys, tarfile, tempfile
from pathlib import Path

archive, state = map(Path, sys.argv[1:3])
run_file, pattern = sys.argv[3:]
if archive.is_symlink() or not archive.is_file():
    raise ValueError('invalid policy state archive')
if state.is_symlink() or state.parent.is_symlink() or not state.is_dir():
    raise ValueError('invalid policy state directory')
with tarfile.open(archive, 'r:') as stream, tempfile.TemporaryDirectory(dir=state) as temp:
    pending = {}
    seen = set()
    for member in stream:
        parts = tuple(member.name.removeprefix('./').rstrip('/').split('/'))
        if (not parts or any(part in ('', '.', '..') for part in parts)
                or member.issym() or member.islnk() or member.isdev()):
            raise ValueError(f'invalid policy state entry: {member.name!r}')
        if parts in seen:
            raise ValueError(f'duplicate policy state entry: {member.name!r}')
        seen.add(parts)
        if member.isdir() and parts == ('.',):
            continue
        valid = re.fullmatch(pattern, parts[0]) and (len(parts) == 1 or parts[1] == 'runs')
        if valid and member.isdir() and len(parts) <= 2:
            continue
        if not (valid and len(parts) == 3 and parts[2] == run_file and member.isfile()):
            raise ValueError(f'unexpected policy state entry: {member.name!r}')
        destination = state.joinpath(*parts)
        if (destination.is_symlink() or destination.parent.is_symlink()
                or destination.parent.parent.is_symlink()
                or (destination.exists() and not destination.is_file())):
            raise ValueError(f'invalid policy state destination: {destination}')
        staged = Path(temp)/str(len(pending))
        with stream.extractfile(member) as source, staged.open('xb') as output:
            shutil.copyfileobj(source, output)
        pending[destination] = staged
    for destination, staged in pending.items():
        destination.parent.mkdir(parents=True, exist_ok=True)
        os.replace(staged, destination)
'''


def collect_live(host, name, target, label, local, policy_state=None):
    # Keep the full recording in the server corpus and return the two audit ledgers locally.
    area = BASE/'corpus'
    tmp = BASE/'tmp'/label
    exporter = host.host_exec_script(name, f'''[[ ! -e {CREDENTIAL_DIR} && ! -e {PI_STATE_DIR} ]]
python3 tools/policy-loop/scripts/remote_runner.py export {target}
if [[ -L export/run ]]; then
    tar -C export/run -cf export/run.tar .
    rm export/run
fi
if [[ -d export/policy_state ]]; then
    tar -C export/policy_state -cf export/policy_state.tar . && rm -rf export/policy_state
fi
tar -C export -cf - .''', work_dir=target)
    host.run(f'''umask 077
mkdir -p {tmp.parent}
mkdir {tmp}
{exporter} | tar -C {tmp} -xf -
if [[ -f {tmp}/run.tar ]]; then
    mkdir {tmp}/run
    tar -C {tmp}/run -xf {tmp}/run.tar
    rm {tmp}/run.tar
fi''')
    names = ('metrics.json', 'acceptance_exit', 'workspace.diff', 'adapter.log', 'native_pi.log', 'native_pi.jsonl', *LIFECYCLE_MARKERS,
             'control.log', 'acceptance.log', 'agent.log', 'ascout.log')
    archive_paths = {name: name for name in names}
    archive_paths.update({
        'run/events.jsonl': 'events.jsonl',
        'run/policy_evidence/records.jsonl': 'policy_evidence/records.jsonl',
    })
    archive = host.run(f'''cd {tmp}
files=()
for name in {" ".join(archive_paths)}; do
    if [[ -f $name && ! -L $name ]]; then files+=("$name"); fi
done
tar -cf - --files-from /dev/null "${{files[@]}}"''', output=True).stdout
    with tarfile.open(fileobj=io.BytesIO(archive), mode='r:') as stream:
        for item in stream:
            if item.name not in archive_paths or not item.isfile():
                raise ValueError(f'unexpected result archive entry: {item.name}')
            dest = local/archive_paths[item.name]
            dest.parent.mkdir(parents=True, mode=0o700, exist_ok=True)
            with stream.extractfile(item) as source, dest.open('wb') as output:
                shutil.copyfileobj(source, output)
    metrics = corpus.load(local/'metrics.json')
    if not metrics or not metrics.get('run_id'):
        host.run(f'rm -rf {tmp}')
        return {'diagnostics': str(tmp), 'native_artifacts': True}
    run_id = metrics['run_id']
    if not re.fullmatch(r'[A-Za-z0-9_.-]+', run_id) or run_id in ('.', '..'):
        raise ValueError('invalid run ID')
    if json.loads((local/'acceptance_exit').read_text()) != metrics.get('acceptance_exit'):
        raise ValueError('inconsistent acceptance status')
    run = area/'runs'/run_id
    experiment = area/'experiments'/label
    metrics['run_dir'] = str(run)
    state_write = ''
    state_dir = None
    if policy_state and not metrics.get('smoke_no_model'):
        if not re.fullmatch(NAME_PATTERN, policy_state):
            raise ValueError(f'invalid --policy-state name: {policy_state!r}')
        state_dir = area/'policy_state'/policy_state
        state_argv = shlex.join(['python3', '-', str(tmp/'policy_state.tar'), str(state_dir),
                                 f'{run_id}.json', NAME_PATTERN])
        state_write = f'''if [[ -e {tmp}/policy_state.tar || -L {tmp}/policy_state.tar ]]; then
{state_argv} <<'PYTHON'
{ARCHIVE_POLICY_STATE}PYTHON
fi'''
    host.run(f'''umask 077
test -s {tmp}/run/events.jsonl
test -d {tmp}/run/policy_evidence
mkdir {tmp}/experiment
cp {tmp}/acceptance_exit {tmp}/experiment/
cat >{tmp}/experiment/metrics.json
exec 9>{BASE}/.corpus-lock
flock 9
test ! -e {run} && test ! -e {experiment}
{state_write}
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
    result = {'run_dir': str(run), 'experiment': str(experiment), 'run_id': run_id}
    if state_dir is not None:
        result['policy_state_dir'] = str(state_dir)
    return result


def run_live(host, args):
    if args.parallel < 1 or not 0 < args.timeout < float('inf'):
        raise ValueError('--parallel and --timeout must be positive and finite')
    if any(not re.fullmatch(NAME_PATTERN, instance) for instance in args.instances):
        raise ValueError('invalid instance name')
    if not re.fullmatch(POLICY_PATTERN, args.policy):
        raise ValueError(f'invalid policy name: {args.policy!r}')
    policy_state = getattr(args, 'policy_state', None)
    if policy_state and not re.fullmatch(NAME_PATTERN, policy_state):
        raise ValueError(f'invalid --policy-state name: {policy_state!r}')
    image = getattr(args, 'image', None) or 'ascout'
    if not re.fullmatch(NAME_PATTERN, image):
        raise ValueError(f'invalid image name: {image!r}')
    thinking = getattr(args, 'thinking', None) or 'high'
    if not re.fullmatch(r'[A-Za-z0-9_-]+', thinking):
        raise ValueError(f'invalid --thinking level: {thinking!r}')
    policy_group, _, policy_variant = args.policy.partition('/')
    policy_dir = args.policy_dir if args.policy_dir is not None else corpus.ROOT/'assets/policy'/policy_group
    if not policy_dir.is_dir():
        raise ValueError(f'policy directory does not exist: {policy_dir}')
    policy_yaml = policy_dir / (f'{policy_variant}.yaml' if policy_variant else 'policy.yaml')
    if not policy_yaml.is_file():
        raise ValueError(f'policy definition does not exist: {policy_yaml}')
    if args.smoke_no_model:
        credentials = {'auth.json': '{}'}
    else:
        agent = Path.home()/'.pi/agent'
        credentials = {name: (agent/name).read_text() for name in PI_FILES if (agent/name).is_file()}
    execution_mode = getattr(args, 'execution_mode', 'ascout')
    git_commit = corpus.repo_git_commit(corpus.ROOT)
    policy_sha256 = corpus.policy_dir_sha256(policy_dir) if execution_mode == 'ascout' else None
    binary = build(host)['path'] if execution_mode == 'ascout' else None
    mounts = ()
    if policy_state:
        state_dir = BASE/'corpus/policy_state'/policy_state
        host.run(f'umask 077\ntest ! -L {state_dir.parent}\ntest ! -L {state_dir}\nmkdir -p {state_dir}')

    def one(instance):
        started = monotonic()
        label = f'policy-loop-{host.alias}-{uuid4().hex}'
        target = '/var/tmp/ascout-live'
        local = (args.out_dir/label).resolve()
        local.mkdir(parents=True, mode=0o700)
        active = False
        result = dict(instance=instance, output=str(local), session=label, exit_code=2)
        try:
            with tempfile.TemporaryDirectory(prefix='ascout-live-') as temp:
                staging = Path(temp)
                ignored = shutil.ignore_patterns('.git', '.pi', '.env', 'auth.json', 'node_modules',
                                                 '.state', '__pycache__', 'meta.json')
                for rel in ('tools/policy-loop/scripts', 'assets/policy', 'instrumentation'):
                    shutil.copytree(corpus.ROOT/rel, staging/rel, ignore=ignored, symlinks=True)
                if args.policy_dir is not None:
                    destination = staging/'assets/policy'/policy_group
                    if destination.is_dir() and not destination.is_symlink():
                        shutil.rmtree(destination)
                    else:
                        destination.unlink(missing_ok=True)
                    shutil.copytree(policy_dir, destination, ignore=ignored, symlinks=True)
                corpus.dump(staging/'live.json', dict(instance=instance, label=label, remote=host.alias,
                            smoke=args.smoke_no_model, policy=args.policy, image=image, model=args.model,
                            thinking=thinking, execution_mode=execution_mode, git_commit=git_commit,
                            policy_sha256=policy_sha256, spec_model=args.spec_model, timeout=args.timeout,
                            policy_state=policy_state))
                (staging/'live.json').chmod(0o644)
                active = True
                host.up(label, 8, 16384, 'off', image=image, work='none', mounts=mounts, offline=args.smoke_no_model)
                (staging/'.instance').write_text(label+'\n')
                if policy_state:
                    (staging/'policy_state_in').mkdir()
                upload(host, label, staging, target)
                if policy_state:
                    receiver = host.host_exec(label, ['tar', '--no-same-owner', '-C', f'{target}/policy_state_in', '-xf', '-'])
                    host.run(f'tar -C {state_dir} -cf - . | {receiver}')
                receiver = host.host_exec(label, ['tar', '--no-same-owner', '-C', target, '-xf', '-'])
                if binary is not None:
                    host.run(f'tar -C {binary} -cf - {" ".join(BINARIES)} | {receiver}')
                # End-to-end SSH from this client, not a shell or temporary file on the host.
                task = host.exec(
                    label,
                    ['timeout', '--kill-after=60s', f'{args.timeout + 600:g}s',
                     *bash_argv(live_script(target, label))],
                    work_dir=target,
                    data=json.dumps(credentials).encode(),
                    output=True,
                    check=False,
                )
                (local/'ssh-exit').write_text(str(task.returncode)+'\n')
                if task.returncode:
                    (local/'live-stderr.log').write_bytes(task.stderr)
                lifecycle_check = '\n'.join([
                    f'[[ ! -e {LIVE_CGROUP} && ! -e {CREDENTIAL_DIR} && ! -e {PI_STATE_DIR} ]]',
                    *(f'test -f {name}' for name in LIFECYCLE_MARKERS),
                ])
                host.exec_script(label, lifecycle_check, work_dir=target)
                accept_live(host, label, target, instance)
                result.update(collect_live(host, label, target, label, local,
                                           policy_state=policy_state if not args.smoke_no_model else None))
                result.update({name.replace('-', '_'): (local/name).is_file() for name in LIFECYCLE_MARKERS})
                native = execution_mode == 'native'
                complete = all((local/name).is_file() for name in LIFECYCLE_MARKERS)
                if native:
                    complete = complete and (local/'metrics.json').is_file() and (local/'acceptance_exit').is_file()
                else:
                    complete = complete and 'run_id' in result
                if complete:
                    score = corpus.load(local/'metrics.json')['acceptance_exit']
                    result['exit_code'] = int(task.returncode != 0 or score != 0)
        except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as exc:
            result['error'] = str(exc)
        finally:
            if active:
                try:
                    host.down(label)
                    result['destroyed'] = True
                    if args.smoke_no_model and 'run_id' in result:
                        run, experiment = result['run_dir'], result['experiment']
                        host.run(f'rm -rf {run} {experiment}; test ! -e {run}; test ! -e {experiment}')
                        result['smoke_artifacts_removed'] = True
                except (OSError, subprocess.SubprocessError) as exc:
                    result.update(exit_code=2, cleanup_error=str(exc))
        return dict(result, duration_seconds=monotonic()-started)

    with ThreadPoolExecutor(max_workers=args.parallel) as workers:
        results = list(workers.map(one, args.instances))
    code = max(result['exit_code'] for result in results)
    return code, dict(runs=results, exit_code=code)


if __name__ == '__main__':
    action, target = sys.argv[1:]
    handler = {'verify': guest_verify, 'isolate': guest_isolate, 'live': guest_live,
               'accept': guest_accept, 'score': guest_score, 'export': guest_export}
    sys.exit(handler[action](Path(target)))
