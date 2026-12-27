import {spawnSync} from 'node:child_process';

// Run in the Runtime workspace, not Pi's process cwd (candidate overlays may
// have exactly the same path but different bytes). Use the same probe in tests.
const probe = String.raw`
import hashlib, os, stat, struct, subprocess, tempfile, time

limit = time.monotonic() + 1.5
size_limit = 8 * 1024 * 1024
metadata = {b'.pytest_cache', b'__pycache__', b'.benchmarks', b'.mypy_cache', b'.ruff_cache', b'.coverage', b'.pyc'}

def artifact(name):
    return any(part in metadata or part.endswith(b'.pyc') for part in name.split(b'/'))
hash = hashlib.sha256()
env = {k: v for k, v in os.environ.items() if not k.startswith('GIT_')}
env.update(GIT_OPTIONAL_LOCKS='0', GIT_CONFIG_NOSYSTEM='1', GIT_CONFIG_GLOBAL=os.devnull, LC_ALL='C')

def remaining():
    left = limit - time.monotonic()
    if left <= 0:
        raise ValueError('deadline')
    return left

def field(value):
    hash.update(struct.pack('>Q', len(value)))
    hash.update(value)

def git(*args, allowed=(0,), paths=None):
    if paths is None:
        return run_git(args, allowed, subprocess.DEVNULL)
    with tempfile.TemporaryFile() as stdin:
        # hash-object --stdin-paths uses Git's C-quoted filename syntax.
        # Encode every byte so newlines and non-UTF-8 names are unambiguous.
        for path in paths:
            stdin.write(b'"' + b''.join(b'\\%03o' % byte for byte in path) + b'"\n')
        stdin.seek(0)
        return run_git(args, allowed, stdin)

def run_git(args, allowed, stdin):
    with subprocess.Popen(['git', '-c', 'safe.directory=*', '-c', 'core.fsmonitor=false',
                           '-c', 'core.untrackedCache=false', '-c', 'core.filemode=true', *args],
                          env=env, stdin=stdin, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL) as proc:
        try:
            # Cap even the transient output of Git, not just the final digest.
            import selectors
            data = bytearray()
            with selectors.DefaultSelector() as selector:
                selector.register(proc.stdout, selectors.EVENT_READ)
                while selector.select(remaining()):
                    chunk = os.read(proc.stdout.fileno(), 65536)
                    if not chunk:
                        break
                    data.extend(chunk)
                    if len(data) > 32 * 1024 * 1024:
                        raise ValueError('git output limit')
            if proc.wait(timeout=remaining()) not in allowed:
                raise ValueError('git failed')
            return bytes(data)
        finally:
            if proc.poll() is None:
                proc.kill()

def records(data):
    if data and not data.endswith(b'\0'):
        raise ValueError('incomplete listing')
    return data.split(b'\0')[:-1]

def signature(info):
    return (info.st_dev, info.st_ino, info.st_mode, info.st_size, info.st_mtime_ns, info.st_ctime_ns)

def fingerprint():
    # A subdirectory sample must cover the entire checkout, not a subtree.
    top = git('rev-parse', '--show-toplevel')
    if not top.endswith(b'\n') or b'\n' in top[:-1]:
        raise ValueError('invalid root')
    os.chdir(top[:-1])
    # A configured clean/process filter can execute programs during status/diff.
    if git('config', '--get-regexp', r'^filter\..*\.(clean|process)$', allowed=(0, 1)):
        raise ValueError('external filter')
    diff = ('diff', '--binary', '--no-ext-diff', '--no-textconv', '--no-renames', '--ignore-submodules=none')
    commands = [('rev-parse', '--verify', 'HEAD'), ('status', '--porcelain=v1', '-z', '-uall'),
                (*diff, 'HEAD', '--'), (*diff, '--cached', '--'),
                ('ls-files', '--stage', '-v', '-z'), ('ls-files', '--others', '-z')]
    values = [git(*args) for args in commands]
    field(values[0])
    # Porcelain -z uses two records for renamed/copied paths. Do not
    # confuse a rename operand beginning with '?? ' with an untracked row.
    status = iter(records(values[1]))
    deleted = set()
    for row in status:
        if len(row) < 4 or row[2:3] != b' ':
            raise ValueError('invalid status')
        if row[1:2] == b'T':
            raise ValueError('unsupported tracked worktree type')
        if row[1:2] == b'D':
            deleted.add(row[3:])
        if not (row.startswith(b'?? ') and artifact(row[3:])):
            field(row)
        if b'R' in row[:2] or b'C' in row[:2]:
            field(next(status))
    for value in values[2:-1]:
        field(value)
    tracked = []
    for row in records(values[-2]):
        meta, name = row.split(b'\t', 1)
        tag, mode, _, stage = meta.split()
        if tag != b'H' or mode not in (b'100644', b'100755') or stage != b'0':
            raise ValueError('unsupported index entry')
        if name not in deleted:
            tracked.append(name)
    # Git diffs preserve logical index/worktree changes but may normalize byte
    # changes (e.g. text eol attributes) or trust cached stat data. Use one
    # native no-filter pass rather than opening every tracked path in Python.
    field(git('hash-object', '--no-filters', '--stdin-paths', paths=tracked))
    others = [name for name in records(values[-1]) if not artifact(name)]
    if len(others) > 256:
        raise ValueError('file count limit')
    untracked_bytes = 0
    directories = {}
    sampled = {}
    for name in sorted(others):
        remaining()
        parts = name.split(b'/')
        if any(part in (b'', b'.', b'..') for part in parts):
            raise ValueError('invalid entry')
        for i in range(1, len(parts)):
            parent = b'/'.join(parts[:i])
            if parent not in directories:
                info = os.lstat(parent)
                if not stat.S_ISDIR(info.st_mode):
                    raise ValueError('not a directory')
                directories[parent] = signature(info)
        field(name)
        info = os.lstat(name)
        if not stat.S_ISREG(info.st_mode):
            raise ValueError('not a regular file')
        untracked_bytes += info.st_size
        if untracked_bytes > size_limit:
            raise ValueError('byte limit')
        expected = signature(info)
        with os.fdopen(os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), 'rb') as stream:
            if signature(os.fstat(stream.fileno())) != expected:
                raise ValueError('file changed')
            field(struct.pack('>QQ', info.st_mode, info.st_size))
            left = info.st_size
            while left:
                remaining()
                chunk = stream.read(min(left, 65536))
                if not chunk:
                    raise ValueError('short read')
                hash.update(chunk)
                left -= len(chunk)
            if signature(os.fstat(stream.fileno())) != expected:
                raise ValueError('file changed')
        sampled[name] = expected
    for name, expected in (*sampled.items(), *directories.items()):
        remaining()
        try:
            actual = signature(os.lstat(name))
        except FileNotFoundError:
            actual = None
        if actual != expected:
            raise ValueError('workspace changed during sample')
    for args, value in zip((commands[0], *commands[-2:]), (values[0], *values[-2:])):
        if git(*args) != value:
            raise ValueError('Git state changed during sample')
    remaining()
    return hash.hexdigest()

try:
    print(fingerprint())
except (OSError, ValueError, StopIteration, subprocess.SubprocessError):
    pass
`;

export const workspaceFingerprintCommand = `python3 -I -c '${probe.replaceAll("'", "'\\''")}'`;

export function workspaceFingerprintOutput(output: string, exitCode: number): string | null {
    return exitCode === 0 && /^[a-f0-9]{64}\n?$/.test(output) ? output.trimEnd() : null;
}

export function fingerprintWorkspace(cwd: string): string | null {
    const result = spawnSync('python3', ['-I', '-c', probe], {cwd, encoding: 'utf8', timeout: 1500, maxBuffer: 1024});
    return result.error || result.signal ? null : workspaceFingerprintOutput(result.stdout, result.status ?? -1);
}

export function needsWorkspaceFingerprint(command: unknown): boolean {
    return typeof command === 'string' && /\bgit[ \t]+(?:stash|checkout)\b/.test(command.replace(/\\\r?\n/g, ''));
}

export async function withWorkspaceFingerprint<T>(command: unknown, sample: () => Promise<string | null>,
    execute: () => Promise<T>, unchanged: () => void): Promise<T> {
    if (!needsWorkspaceFingerprint(command)) return execute();
    const before = await sample();
    const result = await execute();
    if (before !== null && before === await sample()) unchanged();
    return result;
}
