import assert from 'node:assert/strict';
import {execFileSync, spawnSync} from 'node:child_process';
import {chmodSync, mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import test from 'node:test';
import {fingerprintWorkspace, withWorkspaceFingerprint, workspaceFingerprintCommand, workspaceFingerprintOutput} from './workspace-fingerprint.ts';

function repo(t) {
    const cwd = mkdtempSync(join(tmpdir(), 'ascout-fingerprint-'));
    t.after(() => rmSync(cwd, {recursive: true, force: true}));
    const git = (...args: string[]) => execFileSync('git', args, {cwd, encoding: 'utf8'});
    const put = (path: string, text: string | Buffer) => writeFileSync(join(cwd, path), text);
    git('init', '-q');
    git('config', 'user.name', 'Test');
    git('config', 'user.email', 'test@example.test');
    put('a', 'base\n'); put('b', 'base\n'); put('.gitignore', 'ignored*\n');
    git('add', '.'); git('commit', '-qm', 'initial');
    const shell = (command: string) => spawnSync('bash', ['-c', command], {cwd, encoding: 'utf8'});
    const observed = async (command: string) => {
        let unchanged = false;
        const result = await withWorkspaceFingerprint(command, async () => {
            const sampled = shell(workspaceFingerprintCommand);
            return workspaceFingerprintOutput(sampled.stdout, sampled.status ?? -1);
        }, async () => shell(command), () => { unchanged = true; });
        assert.equal(result.status, 0, result.stderr);
        return unchanged;
    };
    return {cwd, git, put, observed};
}

test('stash round trip retains unstaged contents even though Git touched the index', async t => {
    const {put, observed} = repo(t);
    put('a', 'unstaged\n');
    assert.equal(await observed('git stash push -q -- a && test "$(cat a)" = base; git stash pop -q'), true);
});

test('stash pop without --index does not preserve staged state', async t => {
    const {git, put, observed} = repo(t);
    put('a', 'staged\n'); git('add', 'a');
    assert.match(git('status', '--porcelain'), /^M  a/m);
    assert.equal(await observed('git stash push -q && git stash pop -q'), false);
    assert.match(git('status', '--porcelain'), /^ M a/m);
});

test('ignored content is excluded from sampling', async t => {
    const {cwd, put, observed} = repo(t);
    put('a', 'unstaged\n'); put('ignored-config', Buffer.from([0, 1]));
    put('untracked', 'one');
    mkdirSync(join(cwd, '.pytest_cache'));
    assert.equal(await observed('git stash push -q && printf cache > .pytest_cache/test; git stash pop -q'), true);
    assert.equal(await observed('git stash push -q && printf "\\000\\002" > ignored-config; git stash pop -q'), true);
    assert.equal(await observed('git stash push -q && printf two > untracked; git stash pop -q'), false);
});

test('a no-op path stash followed by pop of an older stash changes the snapshot', async t => {
    const {git, put, observed} = repo(t);
    put('b', 'old stash\n'); git('stash', 'push', '-q', '--', 'b');
    assert.equal(await observed('git stash push -q -- a && git stash pop -q'), false);
});

test('unpaired stash and a checkout that changes HEAD are not unchanged', async t => {
    const {git, put, observed} = repo(t);
    git('branch', 'old');
    put('a', 'new commit\n'); git('add', 'a'); git('commit', '-qm', 'new commit');
    put('a', 'unstaged\n');
    assert.equal(await observed('git stash push -q'), false);
    assert.equal(await observed('git checkout -q old'), false);
});

test('probe trusts the Runtime-owned checkout without passing ambient Git overrides', t => {
    const {cwd} = repo(t);
    const bin = mkdtempSync(join(tmpdir(), 'ascout-probe-git-'));
    t.after(() => rmSync(bin, {recursive: true, force: true}));
    const wrapper = join(bin, 'git');
    const realGit = execFileSync('sh', ['-c', 'command -v git'], {encoding: 'utf8'}).trim();
    writeFileSync(wrapper, `#!/bin/sh
[ "$1" = -c ] && [ "$2" = 'safe.directory=*' ] || exit 128
[ -z "$GIT_DIR$GIT_CONFIG_COUNT" ] || exit 128
[ "$GIT_OPTIONAL_LOCKS:$GIT_CONFIG_NOSYSTEM:$GIT_CONFIG_GLOBAL" = '0:1:/dev/null' ] || exit 128
exec "$ASCOUT_TEST_GIT" "$@"
`);
    chmodSync(wrapper, 0o755);
    const result = spawnSync('bash', ['-c', workspaceFingerprintCommand], {cwd, encoding: 'utf8',
        env: {...process.env, PATH: `${bin}:${process.env.PATH}`, ASCOUT_TEST_GIT: realGit,
            GIT_DIR: '/nonexistent', GIT_CONFIG_COUNT: '1'}});
    assert.match(workspaceFingerprintOutput(result.stdout, result.status ?? -1) ?? '', /^[a-f0-9]{64}$/);
});

test('native tracked hashing detects raw byte changes that a Git diff normalizes', t => {
    const {cwd, git, put} = repo(t);
    put('.gitattributes', 'a text eol=lf\n');
    put('a', 'base\n');
    put('tracked with \nnewline', 'base\n');
    for (let i = 0; i < 512; i++) put(`tracked-${i}`, 'base\n');
    git('add', '.'); git('commit', '-qm', 'tracked files');
    const before = fingerprintWorkspace(cwd);
    assert.match(before ?? '', /^[a-f0-9]{64}$/);
    put('a', 'base\r\n');
    assert.equal(git('diff', '--binary', 'HEAD'), '');
    const after = fingerprintWorkspace(cwd);
    assert.match(after ?? '', /^[a-f0-9]{64}$/);
    assert.notEqual(after, before);
});

test('ignored files do not count towards limits or symlink checks, and normal commands do not sample', async t => {
    const {cwd, put} = repo(t);
    for (let i = 0; i < 257; i++) put(`ignored-${i}`, '');
    assert.match(fingerprintWorkspace(cwd) ?? '', /^[a-f0-9]{64}$/);
    rmSync(join(cwd, 'ignored-256'));
    assert.match(fingerprintWorkspace(cwd) ?? '', /^[a-f0-9]{64}$/);
    put('ignored-0', Buffer.alloc(8 * 1024 * 1024 + 1));
    assert.match(fingerprintWorkspace(cwd) ?? '', /^[a-f0-9]{64}$/);
    rmSync(join(cwd, 'ignored-0'));
    symlinkSync('a', join(cwd, 'ignored-symlink'));
    assert.match(fingerprintWorkspace(cwd) ?? '', /^[a-f0-9]{64}$/);
    assert.equal(await withWorkspaceFingerprint('git status', async () => { assert.fail('unexpected sample'); },
        async () => 42, () => assert.fail('unexpected evidence')), 42);
});
