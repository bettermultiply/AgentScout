import argparse
from io import StringIO
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]/'scripts'))
import remote_runner as remote
from run_live import prepare_workspace


class RemoteRunnerTest(unittest.TestCase):
    def test_live_workspace_preserves_ancestor_history_and_tags_without_remotes(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            source = root/'source'
            workspace = root/'workspace'
            source.mkdir()

            def git(repo, *args):
                return subprocess.check_output(['git', '-C', str(repo), *args], text=True).strip()

            git(source, 'init', '--quiet', '--template=')
            git(source, 'config', 'user.name', 'Test')
            git(source, 'config', 'user.email', 'test@example.invalid')
            (source/'.gitignore').write_text('generated\n')
            git(source, 'add', '.gitignore')
            git(source, 'commit', '--quiet', '-m', 'ancestor')
            git(source, 'tag', '-a', 'historical', '-m', 'historical')
            git(source, 'commit', '--quiet', '--allow-empty', '-m', 'base')
            base = git(source, 'rev-parse', 'HEAD')
            git(source, 'remote', 'add', 'origin', source.as_uri())
            (source/'generated').write_text('fixture')
            (source/'untracked').touch()
            (source/'.gitignore').write_text('dirty checkout')

            prepare_workspace(source, workspace, dict(base_commit=base, test_generated_files=['generated']))

            self.assertEqual(git(workspace, 'rev-parse', 'HEAD'), base)
            self.assertEqual(git(workspace, 'rev-list', '--count', 'HEAD'), '2')
            git(workspace, 'merge-base', '--is-ancestor', 'historical', 'HEAD')
            self.assertEqual(git(workspace, 'remote'), '')
            self.assertEqual(git(workspace, 'status', '--porcelain'), '')
            self.assertEqual((workspace/'generated').read_text(), 'fixture')
            self.assertEqual(git(source, 'remote'), 'origin')

    def test_snapshot_excludes_worktree_git_file_and_generated_dirs(self):
        patterns = (remote.corpus.ROOT/'.overstandignore').read_text().splitlines()
        self.assertIn('.git', patterns)  # In a linked worktree .git is a file, not a directory.
        self.assertTrue({'target/', '/tools/policy-loop/.state/', 'node_modules/', '/webui/dist/',
                         '__pycache__/', '.pytest_cache/'} <= set(patterns))

    def test_host_exec_and_up_use_overstand_v031_flags(self):
        config = {'hosts': [{'alias': '193', 'host': 'bm@example', 'remote_bin': '/opt/overstand-remote'}]}
        with patch.object(remote, 'command', return_value=Mock(stdout=json.dumps(config).encode())):
            host = remote.Host('193')
        with patch.object(remote, 'command', return_value=Mock(returncode=0)) as run:
            host.exec('sb-1', ['uname', '-a'], work_dir='/var/tmp/work', data=b'in', output=True)
        run.assert_called_once_with(
            ['overstand', 'exec', '-H', '193', '--name', 'sb-1', '--work-dir', '/var/tmp/work', '--', 'uname', '-a'],
            data=b'in', output=True,
        )
        self.assertEqual(
            host.host_exec('sb-1', ['tar', '-xf', '-'], work_dir='/var/tmp/work'),
            '/opt/overstand-remote exec --local --name sb-1 --work-dir /var/tmp/work -- tar -xf -',
        )
        with (patch.dict(os.environ, {'OVERSTAND_INSTANCE': 'stale-inst', 'KEEP': '1'}, clear=True),
              patch.object(remote.subprocess, 'run') as sub):
            host.up('verifier-193', 48, 49152, '30m', image='ascout-9tasks', work='none',
                    mounts=('corpus',), offline=True, force=True)
        argv = sub.call_args.args[0]
        env = sub.call_args.kwargs['env']
        self.assertEqual(
            argv,
            ['overstand', 'up', '--remote', '193', '--image', 'ascout-9tasks', '--cpus', '48', '--memory', '49152',
             '--idle-stop', '30m', '--timeout', '90s', '--name', 'verifier-193', '-q',
             '--work-dir', 'none', '--mount', 'corpus', '--net', 'none', '--force'],
        )
        self.assertNotIn('OVERSTAND_INSTANCE', env)
        self.assertEqual(env['OVERSTAND_SESSION'], 'verifier-193')
        self.assertEqual(env['KEEP'], '1')
        self.assertIs(sub.call_args.kwargs['stdout'], sys.stderr)

    def test_tmpfs_mount_and_swap_gate_fail_closed(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            for name, body in [('findmnt', 'test "$*" = "-n -o FSTYPE --mountpoint /run" || exit 1; '
                                           'printf "%s" "$MOCK_FS"'),
                               ('swapon', '[ "$MOCK_SWAP" != unavailable ] || exit 1; '
                                          'printf "%s" "$MOCK_SWAP"')]:
                shim = root/name
                shim.write_text('#!/bin/sh\n'+body+'\n')
                shim.chmod(0o700)
            for fs, swap, allowed in [('ext4', '', False), ('', '', False), ('tmpfs', 'disk', False),
                                      ('tmpfs', 'unavailable', False), ('tmpfs', '', True)]:
                with self.subTest(fs=fs, swap=swap):
                    proc = subprocess.run(['/bin/bash', '-ec', remote.TMPFS_GUARD+'\necho received'],
                                          env=dict(os.environ, PATH=temp, MOCK_FS=fs, MOCK_SWAP=swap),
                                          capture_output=True)
                    self.assertEqual(proc.returncode == 0, allowed)
                    self.assertEqual(proc.stdout, b'received\n' if allowed else b'')

    def test_live_installs_tool_network_wrapper_before_starting_adapter(self):
        body = remote.live_script('/tmp/run', 'label')
        wrapper_install = 'install -m 0755 tools/policy-loop/scripts/tool-network.sh ./ascout-fs-holder'
        self.assertLess(body.index('mv ./ascout-fs-holder ./ascout-fs-holder.real'), body.index(wrapper_install))
        self.assertLess(body.index(wrapper_install), body.index('./ascout-runtime-adapter --caller'))
        self.assertIn('\npython3 tools/policy-loop/scripts/remote_runner.py live /tmp/run\n', body)

    def test_tool_network_wrapper_preserves_holder_protocol_and_fails_closed(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            wrapper = root/'ascout-fs-holder'
            wrapper.write_bytes(Path(remote.__file__).with_name('tool-network.sh').read_bytes())
            for name, body in {
                'unshare': '[ "$1" = --net ] && [ "$2" = -- ] || exit 1\n'
                           'shift 2\n[ "$UNSHARE_ERROR" = 0 ] || exit 1\nexport ISOLATED=yes\nexec "$@"',
                'ip': '[ "$ISOLATED:$*" = "yes:link set lo up" ] && [ "$IP_ERROR" = 0 ]',
                'ascout-fs-holder.real': '[ "$ISOLATED" = yes ] || exit 1\n'
                                         'printf "%s\\n" "$@"\n/bin/cat',
            }.items():
                path = root/name
                path.write_text('#!/bin/sh\n'+body+'\n')
                path.chmod(0o700)
            for unshare_error, ip_error in [('0', '0'), ('1', '0'), ('0', '1')]:
                with self.subTest(unshare_error=unshare_error, ip_error=ip_error):
                    proc = subprocess.run(['/bin/sh', str(wrapper), '--overlay'], input=b'holder request\n',
                                          env=dict(PATH=temp, UNSHARE_ERROR=unshare_error, IP_ERROR=ip_error),
                                          capture_output=True)
                    allowed = unshare_error == ip_error == '0'
                    self.assertEqual(proc.returncode == 0, allowed)
                    self.assertEqual(proc.stdout, b'--overlay\nholder request\n' if allowed else b'')

    def test_pi_files_exclude_host_settings(self):
        self.assertEqual(remote.PI_FILES, ('auth.json', 'models.json'))

    def test_live_mounts_private_writable_tmpfs_before_writing_pi_files(self):
        with tempfile.TemporaryDirectory() as temp:
            folder = Path(temp)
            credentials = folder/'credentials'
            credentials.mkdir()
            for adapter in ('pi', 'core'):
                (folder/'instrumentation'/adapter).mkdir(parents=True)
            supplied = {'auth.json': '{}', 'models.json': '{"providers":{}}'}
            remote.corpus.dump(folder/'live.json', dict(instance='a__b-1', smoke=False, policy='serial-baseline',
                               model='fake', spec_model='fake', timeout=60, remote='193'))
            mount = ['mount', '-t', 'tmpfs', '-o', 'mode=0700,uid=123,gid=456,size=4M',
                     'tmpfs', str(credentials)]
            mounts = []

            def execute(argv, **kwargs):
                if argv[0] == 'mount':
                    self.assertEqual(list(credentials.iterdir()), [])
                    self.assertTrue(kwargs['check'])
                    mounts.append(argv)
                return Mock(returncode=0)

            with (patch.multiple(remote, CREDENTIAL_DIR=str(credentials), PI_STATE_DIR=str(folder/'pi-state')),
                  patch.object(remote, 'assert_isolated'), patch.object(os, 'chown') as chown,
                  patch.dict(os.environ, ASCOUT_CALLER='123:456', USER='root', LOGNAME='root'),
                  patch.object(remote.pwd, 'getpwuid', return_value=Mock(pw_name='nobody')) as lookup,
                  patch.object(sys, 'stdin', StringIO(json.dumps(supplied))),
                  patch.object(remote.subprocess, 'run', side_effect=execute) as run):
                self.assertEqual(remote.guest_live(folder), 0)
            argv = run.call_args.args[0]
            env = run.call_args.kwargs['env']
            self.assertEqual((env['USER'], env['LOGNAME']), ('nobody', 'nobody'))
            lookup.assert_called_once_with(123)
            self.assertEqual(argv[argv.index('--policy') + 1], 'serial-baseline')
            self.assertEqual(mounts, [mount])
            for name, text in supplied.items():
                path = credentials/name
                self.assertEqual(path.read_text(), text)
                self.assertEqual(path.stat().st_mode & 0o777, 0o600)
                chown.assert_any_call(path, 123, 456)

    def test_guest_live_rejects_host_settings(self):
        with tempfile.TemporaryDirectory() as temp:
            folder = Path(temp)
            credentials = folder/'credentials'
            credentials.mkdir()
            remote.corpus.dump(folder/'live.json', {'instance': 'a__b-1'})
            with (patch.object(remote, 'CREDENTIAL_DIR', str(credentials)), patch.object(remote, 'assert_isolated'),
                  patch.dict(os.environ, ASCOUT_CALLER='123:456'), patch.object(os, 'chown'),
                  patch.object(sys, 'stdin', StringIO('{"auth.json":"{}","settings.json":"{}"}')),
                  patch.object(remote.subprocess, 'run') as execute):
                with self.assertRaisesRegex(ValueError, 'invalid Pi credential payload'):
                    remote.guest_live(folder)
            execute.assert_not_called()
            self.assertEqual(list(credentials.iterdir()), [])

    def test_cache_fingerprint_changes_only_with_build_inputs(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            for name in ('Cargo.toml', 'Cargo.lock', 'build.rs', 'src/lib.rs', 'policy_lib/x.py',
                         'webui/src/index.ts', 'webui/dist/app.js'):
                file = root/name
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_text(name)
            key = remote.fingerprint(root)
            (root/'webui/dist/app.js').write_text('generated')
            self.assertEqual(key, remote.fingerprint(root))
            with patch.object(remote.corpus, 'ROOT', root):
                host = Mock(alias='193')
                host.run.return_value.returncode = 0
                self.assertTrue(remote.build(host)['cache_hit'])
                host.up.assert_not_called()
                self.assertIn(key, host.run.call_args.args[0])
                (root/'policy_lib/x.py').write_text('source edit')
                self.assertNotEqual(key, remote.fingerprint(root))
                host.run.return_value.returncode = 1
                expected_builder = f'ascout-builder-193-{remote.sha256(os.fsencode(root.resolve())).hexdigest()[:8]}'
                host.host_exec_script.return_value = f'overstand-remote exec --local --name {expected_builder} -- bash'
                report = remote.build(host)
                self.assertFalse(report['cache_hit'])
                host.up.assert_called_once_with(expected_builder, 32, 32768, '30m', force=True)
                self.assertIn('mv -T', host.run.call_args.args[0])

    def test_isolation_rejects_leftovers_and_removes_staged_metadata(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            bench = root/'ascout-swebench'
            instance = bench/'a__b-1'
            other = bench/'x__y-2'
            instance.mkdir(parents=True)
            other.mkdir()
            with self.assertRaisesRegex(RuntimeError, 'selected instance directory'):
                remote.assert_isolated(bench, instance, root)
            elsewhere = root/'meta.json'
            elsewhere.write_text('answer elsewhere in the VM')
            (instance/'meta.json').write_text('{"base_commit":"base","test_patch":"hidden"}')
            remote.isolate_benchmark(bench, instance, root)
            self.assertFalse(other.exists())
            self.assertFalse(elsewhere.exists())
            self.assertFalse((instance/'meta.json').exists())
            self.assertEqual(remote.corpus.load(instance/'public.json'), {'base_commit': 'base'})
            elsewhere.symlink_to('/missing')
            with self.assertRaisesRegex(RuntimeError, 'residual metadata'):
                remote.assert_isolated(bench, instance, root)

    def test_isolation_preserves_only_valid_pi_provider_catalogs(self):
        catalog = '{"openai-responses":{"chat:muse-spark-1.1":{"provider":"meta"}}}'
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            bench = root/'bench'
            instance = bench/'a__b-1'
            remote.corpus.dump(instance/'public.json', {'base_commit': 'base'})
            paths = [root/f'opt/ascout-suit/pi/packages/ai/{build}/providers/data/meta.json'
                     for build in ('src', 'dist')]
            for path in paths:
                path.parent.mkdir(parents=True)
                path.write_text(catalog)
            elsewhere = root/'meta.json'
            elsewhere.write_text(catalog)
            with self.assertRaisesRegex(RuntimeError, 'residual metadata'):
                remote.assert_isolated(bench, instance, root)
            remote.isolate_benchmark(bench, instance, root)
            self.assertFalse(elsewhere.exists())
            remote.assert_isolated(bench, instance, root)

            for path in paths:
                self.assertTrue(path.is_file())
                self.assertEqual(path.read_text(), catalog)
                path.unlink()
                for kind, content in [('symlink', catalog), ('directory', None),
                                      ('invalid JSON', '{'), ('wrong provider', catalog.replace('"meta"', '"other"')),
                                      ('benchmark metadata', '{"base_commit":"base","test_patch":"hidden"}'),
                                      ('nested benchmark metadata', catalog.replace('"provider"',
                                       '"nested":{"FAIL_TO_PASS":[]},"provider"'))]:
                    with self.subTest(path=path, kind=kind):
                        if kind == 'symlink':
                            target = root/'catalog.json'
                            target.write_text(content)
                            path.symlink_to(target)
                        elif kind == 'directory':
                            path.mkdir()
                        else:
                            path.write_text(content)
                        with self.assertRaisesRegex(RuntimeError, 'residual metadata'):
                            remote.assert_isolated(bench, instance, root)
                        remote.isolate_benchmark(bench, instance, root)
                        self.assertFalse(os.path.lexists(path))
                        if kind == 'symlink':
                            self.assertEqual(target.read_text(), catalog)
                path.write_text(catalog)

    def test_guest_export_optional_startup_logs(self):
        for state in ('present', 'absent', 'symlink', 'before run creation'):
            with self.subTest(state=state), tempfile.TemporaryDirectory() as temp:
                folder = Path(temp)
                run = folder/'run-1'
                run.mkdir()
                if state != 'before run creation':
                    remote.corpus.dump(folder/'work/output/metrics.json', dict(run_id=run.name, run_dir=str(run)))
                paths = (run/'agent.log', folder/'work/home/.local/share/ascout/ascout.log')
                for path in paths:
                    if state == 'before run creation' and path.name == 'agent.log':
                        continue
                    path.parent.mkdir(parents=True, exist_ok=True)
                    if state in ('present', 'before run creation'):
                        path.write_text(path.name)
                    elif state == 'symlink':
                        target = folder/'not-exported.log'
                        target.touch()
                        path.symlink_to(target)
                remote.guest_export(folder)
                for path in paths:
                    exported = folder/'export'/path.name
                    if state in ('present', 'before run creation') and path.is_file():
                        self.assertEqual(exported.read_text(), path.name)
                    else:
                        self.assertFalse(os.path.lexists(exported))

    def test_guest_export_keeps_only_current_policy_state_without_symlinks(self):
        with tempfile.TemporaryDirectory() as temp:
            folder = Path(temp).resolve()
            run = folder/'runs/run-now'
            run.mkdir(parents=True)
            remote.corpus.dump(folder/'work/output/metrics.json', dict(run_id=run.name, run_dir=str(run)))
            state = run.parent/'policy_state'
            records = state/'memory/runs'
            records.mkdir(parents=True)
            current = records/'run-now.json'
            current.write_text('current')
            (records/'run-old.json').write_text('old')
            (state/'linked-policy').symlink_to(records.parent)
            (state/'linked-runs').mkdir()
            (state/'linked-runs/runs').symlink_to(records)
            (state/'linked-file/runs').mkdir(parents=True)
            (state/'linked-file/runs/run-now.json').symlink_to(current)

            remote.guest_export(folder)

            exported = folder/'export/policy_state'
            self.assertEqual(list(p.relative_to(exported).as_posix() for p in exported.rglob('*.json')),
                             ['memory/runs/run-now.json'])
            self.assertEqual((exported/'memory/runs/run-now.json').read_text(), 'current')

    def test_postrun_metadata_install_and_official_score(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            bench = root/'bench'
            instance = bench/'a__b-1'
            instance.mkdir(parents=True)
            remote.corpus.dump(instance/'public.json', {'base_commit': 'base'})
            out = root/'work/output'
            (out/'workspace').mkdir(parents=True)
            remote.corpus.dump(root/'live.json', dict(instance=instance.name, smoke=False))
            remote.corpus.dump(out/'metrics.json', dict(status='succeeded', acceptance_exit=None))
            (bench/'run-tests.py').write_text(
                'import json, pathlib, sys\n'
                'assert sys.argv[2] == "--repo" and pathlib.Path(sys.argv[3]).is_dir()\n'
                'assert json.loads((pathlib.Path(__file__).parent / sys.argv[1] / "meta.json").read_text())'
                '["test_patch"] == "private"\n'
                'print("fixture scored")\nsys.exit(1)\n')
            guard = remote.assert_isolated
            with (patch.multiple(remote, BENCH=bench, LIVE_CGROUP=str(root/'cgroup'),
                                 CREDENTIAL_DIR=str(root/'credentials'), PI_STATE_DIR=str(root/'pi-state')),
                  patch.object(remote, 'assert_isolated', side_effect=lambda b, i, r: guard(b, i, root)),
                  patch.object(sys, 'stdin', StringIO('{"base_commit":"base","test_patch":"private"}'))):
                with self.assertRaisesRegex(RuntimeError, 'not confirmed gone'):
                    remote.guest_accept(root)
                self.assertFalse((instance/'meta.json').exists())
                for name in remote.LIFECYCLE_MARKERS:
                    (root/name).touch()
                (root/'credentials').mkdir()
                with self.assertRaisesRegex(RuntimeError, 'not confirmed gone'):
                    remote.guest_accept(root)
                (root/'credentials').rmdir()
                with patch.object(remote.subprocess, 'run') as launch, patch.object(os, 'chown'):
                    remote.guest_accept(root)
                self.assertIn('score', launch.call_args.args[0])
                remote.guest_score(root)
            self.assertEqual(remote.corpus.load(out/'metrics.json')['acceptance_exit'], 1)
            self.assertEqual(remote.corpus.load(out/'acceptance_exit'), 1)
            self.assertIn('fixture scored', (out/'acceptance.log').read_text())

    def test_guest_accept_uses_and_removes_dedicated_home(self):
        inherited = dict.fromkeys(('XDG_CACHE_HOME', 'XDG_CONFIG_HOME', 'XDG_DATA_HOME',
                                   'XDG_STATE_HOME', 'PYLINTHOME'), '/root/inherited')
        account = remote.pwd.getpwnam('nobody')
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            instance = root/'bench/a__b-1'
            remote.corpus.dump(instance/'public.json', {'base_commit': 'base'})
            remote.corpus.dump(root/'live.json', {'instance': instance.name})
            for name in remote.LIFECYCLE_MARKERS:
                (root/name).touch()
            work_home = root/'work/home'
            work_home.mkdir(parents=True)
            homes = []
            for fails in (False, True):
                with self.subTest(fails=fails):
                    def score(argv, *, check, env):
                        home = Path(env['HOME'])
                        self.assertNotIn(home, (Path('/nonexistent'), Path('/root'), work_home, *homes))
                        self.assertTrue(home.is_dir())
                        self.assertEqual(list(home.iterdir()), [])
                        chown.assert_called_once_with(str(home), account.pw_uid, account.pw_gid)
                        self.assertEqual(env['USER'], account.pw_name)
                        self.assertEqual(env['LOGNAME'], account.pw_name)
                        self.assertTrue(inherited.keys().isdisjoint(env))
                        homes.append(home)
                        (home/'score-created').touch()
                        if fails:
                            raise subprocess.CalledProcessError(1, argv)

                    with (patch.multiple(remote, BENCH=instance.parent, LIVE_CGROUP=root/'cgroup',
                                         CREDENTIAL_DIR=root/'credentials', PI_STATE_DIR=root/'pi-state'),
                          patch.object(remote, 'assert_isolated'), patch.object(os, 'chown') as chown,
                          patch.dict(os.environ, dict(inherited, HOME='/root', USER='root', LOGNAME='root')),
                          patch.object(sys, 'stdin', StringIO('{"base_commit":"base"}')),
                          patch.object(remote.subprocess, 'run', side_effect=score) as launch):
                        if fails:
                            with self.assertRaises(subprocess.CalledProcessError):
                                remote.guest_accept(root)
                        else:
                            remote.guest_accept(root)
                    launch.assert_called_once()
                    self.assertFalse(homes[-1].exists())
                (instance/'meta.json').unlink()

    def test_live_stages_selected_policy_and_only_overrides_when_requested(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            for rel in ('tools/policy-loop/scripts', 'instrumentation', 'assets/policy/coding',
                        'assets/policy/serial-baseline', 'override'):
                (root/rel).mkdir(parents=True)
            for name in ('coding', 'serial-baseline'):
                (root/'assets/policy'/name/'policy.yaml').write_text(name)
            (root/'override/policy.yaml').write_text('replacement')
            host = Mock(alias='193')
            for policy, override, expected in (
                ('serial-baseline', None, ('coding', 'serial-baseline')),
                ('serial-baseline', root/'override', ('coding', 'replacement')),
                ('coding', root/'override', ('replacement', 'serial-baseline')),
                ('custom', root/'override', ('coding', 'serial-baseline')),
            ):
                with self.subTest(policy=policy, override=override):
                    args = argparse.Namespace(policy=policy, policy_dir=override, policy_state=None, parallel=1,
                                              instances=['a__b-1'], timeout=60, smoke_no_model=True,
                                              model='fake', spec_model='fake', out_dir=root/'out')

                    def inspect_upload(_host, _session, staging, _target, **_kwargs):
                        self.assertEqual(remote.corpus.load(staging/'live.json')['policy'], policy)
                        staged = staging/'assets/policy'
                        self.assertEqual(tuple((staged/name/'policy.yaml').read_text()
                                               for name in ('coding', 'serial-baseline')), expected)
                        if policy == 'custom':
                            self.assertEqual((staged/'custom/policy.yaml').read_text(), 'replacement')
                        raise OSError('stop after staging')

                    with (patch.object(remote.corpus, 'ROOT', root),
                          patch.object(remote, 'build', return_value={'path': '/tmp/bin'}),
                          patch.object(remote, 'upload', side_effect=inspect_upload) as upload):
                        _, info = remote.run_live(host, args)
                    upload.assert_called_once()
                    self.assertEqual(info['runs'][0]['error'], 'stop after staging')

    def test_live_rejects_invalid_or_missing_policy_before_build(self):
        for policy, override in (('../coding', remote.corpus.ROOT/'assets/policy/coding'),
                                 ('missing-test-policy', None)):
            with (self.subTest(policy=policy), patch.object(remote, 'build') as build):
                args = argparse.Namespace(policy=policy, policy_dir=override, policy_state=None, parallel=1,
                                          timeout=60, instances=['a__b-1'], smoke_no_model=True)
                with self.assertRaisesRegex(ValueError, 'policy'):
                    remote.run_live(Mock(), args)
                build.assert_not_called()

    def test_live_rejects_invalid_policy_state_before_build(self):
        from loop import parser

        for name in ('../memory', '..', '/memory', 'other/name', 'white space'):
            with self.subTest(name=name), patch.object(remote, 'build') as build:
                args = parser().parse_args(['run-live', '--remote', '193', 'a__b-1', '--policy-state', name])
                with self.assertRaisesRegex(ValueError, 'invalid --policy-state name'):
                    remote.run_live(Mock(), args)
                build.assert_not_called()

    def test_live_copies_named_policy_state_after_creating_namespace(self):
        from loop import parser

        with tempfile.TemporaryDirectory() as temp:
            args = parser().parse_args(['run-live', '--remote', '193', 'a__b-1', '--smoke-no-model',
                                        '--out-dir', temp, '--policy-state', 'memory.astropy'])
            host = Mock(alias='193')
            state = remote.BASE/'corpus/policy_state/memory.astropy'

            def check_start(label, cpus, memory, idle, **kwargs):
                self.assertIn('umask 077', host.run.call_args.args[0])
                self.assertIn(f'mkdir -p {state}', host.run.call_args.args[0])
                self.assertEqual(kwargs['mounts'], ())

            def check_metadata(_host, _label, staging, _target, **kwargs):
                self.assertTrue((staging/'policy_state_in').is_dir())
                self.assertEqual(remote.corpus.load(staging/'live.json')['policy_state'], args.policy_state)

            host.up.side_effect = check_start
            host.host_exec.return_value = 'guest-receiver'
            host.exec.side_effect = OSError('stop after state transfer')
            with (patch.object(remote, 'build', return_value={'path': '/tmp/bin'}),
                  patch.object(remote, 'upload', side_effect=check_metadata) as upload):
                _, info = remote.run_live(host, args)
            host.up.assert_called_once()
            upload.assert_called_once()
            label = host.up.call_args.args[0]
            target = '/var/tmp/ascout-live/policy_state_in'
            self.assertEqual(host.host_exec.call_args_list[0].args,
                             (label, ['tar', '--no-same-owner', '-C', target, '-xf', '-']))
            host.run.assert_any_call(f'tar -C {state} -cf - . | guest-receiver')
            self.assertNotIn(f'mkdir -p {target} && ', [call.args[0] for call in host.run.call_args_list])
            self.assertEqual(info['runs'][0]['error'], 'stop after state transfer')

    def test_collect_live_returns_audit_ledgers_and_keeps_full_recording_on_host(self):
        with tempfile.TemporaryDirectory() as temp:
            base = Path(temp).resolve()
            local = base/'client'
            local.mkdir()
            for folder in ('runs', 'experiments'):
                (base/'corpus'/folder).mkdir(parents=True)
            staging = base/'tmp/fixture'
            events = b'{"message":"synthetic"}\n'
            records = b'{"record_id":"fixture"}\n'
            host = Mock()
            host.host_exec_script.return_value = 'unused-guest'

            def run(body, *, output=False, data=None):
                if not staging.exists():
                    # Stand in for the guest-to-host tar transfer, not the client download.
                    (staging/'run/policy_evidence').mkdir(parents=True)
                    (staging/'run/events.jsonl').write_bytes(events)
                    (staging/'run/policy_evidence/records.jsonl').write_bytes(records)
                    (staging/'run/native-session.jsonl').write_text('host only\n')
                    remote.corpus.dump(staging/'metrics.json', {'run_id': 'run-fixture', 'acceptance_exit': 0})
                    (staging/'acceptance_exit').write_text('0\n')
                    return None
                return subprocess.run(['bash', '-euo', 'pipefail', '-c', body], input=data,
                                      capture_output=output, check=True)

            host.run.side_effect = run
            with patch.object(remote, 'BASE', base):
                result = remote.collect_live(host, 'fixture', '/guest', 'fixture', local)
            self.assertEqual((local/'events.jsonl').read_bytes(), events)
            self.assertEqual((local/'policy_evidence/records.jsonl').read_bytes(), records)
            self.assertFalse((local/'native-session.jsonl').exists())
            self.assertTrue((Path(result['run_dir'])/'native-session.jsonl').is_file())
            self.assertFalse(staging.exists())

    def test_live_scores_after_lifecycle_check_then_collects_and_destroys(self):
        args = argparse.Namespace(parallel=1, instances=['a__b-1'], timeout=60, smoke_no_model=True,
                                  policy='coding', policy_dir=None, policy_state=None, model='fake', spec_model='fake')
        for transfer_ok in (True, False):
            with self.subTest(transfer_ok=transfer_ok), tempfile.TemporaryDirectory() as temp:
                args.out_dir = Path(temp)
                host = Mock(alias='193')
                host.host_exec.return_value = 'overstand-remote exec --local'
                host.exec.return_value = Mock(returncode=0, stderr=b'')
                calls = []
                host.down.side_effect = lambda _: calls.append('destroy')
                host.run.return_value.returncode = 0

                def collect(_host, _session, _target, _label, local, *, policy_state=None):
                    calls.append('collect')
                    if not transfer_ok:
                        raise OSError('transfer failed')
                    for name in remote.LIFECYCLE_MARKERS:
                        (local/name).touch()
                    remote.corpus.dump(local/'metrics.json', {'acceptance_exit': 0})
                    return dict(run_id='smoke', run_dir='/tmp/fake-run', experiment='/tmp/fake-experiment')

                with (patch.object(remote, 'collect_live', side_effect=collect), patch.object(remote, 'upload'),
                      patch.object(remote, 'accept_live', side_effect=lambda *args: calls.append('score')),
                      patch.object(remote, 'build', return_value={'path': '/tmp/bin'})):
                    code, info = remote.run_live(host, args)
                self.assertEqual(json.loads(host.exec.call_args.kwargs['data']), {'auth.json': '{}'})
                self.assertEqual(calls, ['score', 'collect', 'destroy'])
                self.assertIn('model-stopped', host.exec_script.call_args.args[1])
                self.assertEqual(code, 0 if transfer_ok else 2)
                self.assertTrue(info['runs'][0].get('destroyed'))

    def test_run_live_prepare_rewrites_selected_policy_models_and_override_dir(self):
        import run_live
        import yaml

        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            bench = root / 'bench'
            inst = bench / 'a__b-1'
            repo = inst / 'repo'
            repo.mkdir(parents=True)

            def git(*args):
                return subprocess.check_output(['git', '-C', str(repo), *args], text=True).strip()

            git('init', '--quiet', '--template=')
            git('config', 'user.name', 'Test')
            git('config', 'user.email', 'test@example.invalid')
            git('commit', '--quiet', '--allow-empty', '-m', 'base')
            base = git('rev-parse', 'HEAD')
            (inst / 'public.json').write_text(json.dumps({'base_commit': base}))
            (inst / 'problem_statement.txt').write_text('Fix the bug.\n')

            out = root / 'out'
            out.mkdir()
            args = argparse.Namespace(
                instance='a__b-1', policy='tomasullm', policy_dir=None, pi_agent_dir=None,
                model='zai/glm-5.4-custom', spec_model='zai-coding-cn/glm-5.3-flash',
                home=root / 'home', skip_acceptance=True,
            )
            with patch.object(run_live, 'BENCH', bench):
                _, _, staged_dir, _, _ = run_live.prepare(args, out)
            staged = yaml.safe_load((staged_dir / 'tomasullm' / 'policy.yaml').read_text())
            self.assertEqual(staged['requires']['models'], ['zai-coding-cn/glm-5.3-flash'])
            self.assertEqual(staged['policy_model_grant']['models'], ['zai-coding-cn/glm-5.3-flash'])
            self.assertEqual(staged['rules'][0]['predict']['defaults']['model'], 'zai-coding-cn/glm-5.3-flash')
            self.assertEqual(staged['rules'][0]['predict']['policy_config']['obs_drafter_model'],
                             'zai-coding-cn/glm-5.3-flash')
            self.assertEqual(staged['rules'][1]['predict']['defaults']['model'], 'zai-coding-cn/glm-5.3-flash')

            # Override --policy-dir replaces only the selected policy, not coding.
            override = root / 'override_tomasullm'
            override.mkdir()
            (override / 'policy.yaml').write_text(yaml.safe_dump({
                'version': 1, 'language': 'python', 'files': ['decisions.py'],
                'requires': {'models': ['deepseek/deepseek-flash', 'zai-coding-cn/glm-5.4']},
            }))
            (override / 'decisions.py').write_text('# override\n')
            out2 = root / 'out2'
            out2.mkdir()
            args.policy_dir = override
            with patch.object(run_live, 'BENCH', bench):
                _, _, staged_dir2, _, _ = run_live.prepare(args, out2)
            staged2 = yaml.safe_load((staged_dir2 / 'tomasullm' / 'policy.yaml').read_text())
            self.assertEqual(staged2['requires']['models'], ['zai-coding-cn/glm-5.3-flash', 'zai/glm-5.4-custom'])
            self.assertEqual((staged_dir2 / 'tomasullm' / 'decisions.py').read_text(), '# override\n')
            self.assertIn('baseline_verification', (staged_dir2 / 'coding' / 'policy.yaml').read_text())
            self.assertIn('deepseek/deepseek-flash', (staged_dir2 / 'coding' / 'policy.yaml').read_text())

    def test_live_plumbs_image_and_thinking_end_to_end(self):
        from loop import parser

        with tempfile.TemporaryDirectory() as temp:
            args = parser().parse_args([
                'run-live', '--remote', '193', '--image', 'ascout-9tasks',
                '--policy', 'tomasullm', '--model', 'zai/glm-5.4', '--spec-model', 'zai-coding-cn/glm-5.3-flash',
                '--thinking', 'medium', '--smoke-no-model', '--out-dir', temp, 'a__b-1',
            ])
            host = Mock(alias='193')
            seen_live_json = {}

            def inspect_upload(_host, _label, staging, _target, **_kwargs):
                seen_live_json.update(remote.corpus.load(staging / 'live.json'))
                raise OSError('stop after upload')

            with (patch.object(remote, 'build', return_value={'path': '/tmp/bin'}),
                  patch.object(remote, 'upload', side_effect=inspect_upload)):
                remote.run_live(host, args)
            self.assertEqual(host.up.call_args.kwargs['image'], 'ascout-9tasks')
            self.assertEqual(seen_live_json['image'], 'ascout-9tasks')
            self.assertEqual(seen_live_json['thinking'], 'medium')
            self.assertEqual(seen_live_json['policy'], 'tomasullm')
            self.assertEqual(seen_live_json['git_commit'], remote.corpus.repo_git_commit(remote.corpus.ROOT))
            self.assertEqual(seen_live_json['policy_sha256'],
                             remote.corpus.policy_dir_sha256(remote.corpus.ROOT/'assets/policy/tomasullm'))

        # Verify the guest forwards the host's run settings and provenance.
        with tempfile.TemporaryDirectory() as temp:
            folder = Path(temp)
            credentials = folder / 'credentials'
            credentials.mkdir()
            for adapter in ('pi', 'core'):
                (folder / 'instrumentation' / adapter).mkdir(parents=True)
            remote.corpus.dump(folder / 'live.json', dict(
                instance='a__b-1', smoke=False, policy='tomasullm', model='zai/glm-5.4',
                thinking='low', spec_model='zai-coding-cn/glm-5.3-flash', timeout=60, remote='193',
                git_commit='a'*40, policy_sha256='b'*64,
            ))
            with (patch.multiple(remote, CREDENTIAL_DIR=str(credentials), PI_STATE_DIR=str(folder / 'pi-state')),
                  patch.object(remote, 'assert_isolated'), patch.object(os, 'chown'),
                  patch.dict(os.environ, ASCOUT_CALLER='123:456', USER='root', LOGNAME='root'),
                  patch.object(remote.pwd, 'getpwuid', return_value=Mock(pw_name='nobody')),
                  patch.object(sys, 'stdin', StringIO('{"auth.json":"{}"}')),
                  patch.object(remote.subprocess, 'run', return_value=Mock(returncode=0)) as run):
                self.assertEqual(remote.guest_live(folder), 0)
            argv = run.call_args.args[0]
            self.assertEqual(argv[argv.index('--policy') + 1], 'tomasullm')
            self.assertEqual(argv[argv.index('--thinking') + 1], 'low')
            self.assertEqual(argv[argv.index('--git-commit') + 1], 'a'*40)
            self.assertEqual(argv[argv.index('--policy-sha256') + 1], 'b'*64)


if __name__ == '__main__':
    unittest.main()
