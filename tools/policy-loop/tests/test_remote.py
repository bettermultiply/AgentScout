import argparse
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


class RemoteRunnerTest(unittest.TestCase):
    def test_snapshot_excludes_worktree_git_file_and_generated_dirs(self):
        patterns = (remote.corpus.ROOT/'.overstandignore').read_text().splitlines()
        self.assertIn('.git', patterns)  # In a linked worktree .git is a file, not a directory.
        self.assertTrue({'target/', '/tools/policy-loop/.state/', 'node_modules/', '/webui/dist/',
                         '__pycache__/', '.pytest_cache/'} <= set(patterns))

    def test_nested_guest_command_preserves_shell_quoting_and_stdin(self):
        with tempfile.TemporaryDirectory() as temp:
            shim = Path(temp)/'ssh'
            shim.write_text('#!/bin/sh\nexec /bin/sh -c "$1"\n')
            shim.chmod(0o700)
            outer = remote.script([], remote.script([str(shim)], 'cat; printf "%s" "a\'b"'))
            proc = subprocess.run(['/bin/sh', '-c', outer], input=b'payload\n', capture_output=True, check=True)
            self.assertEqual(proc.stdout, b"payload\na'b")
            self.assertNotIn('payload', outer)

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
                host.guest.return_value = ['ssh', 'overstand']
                report = remote.build(host)
                self.assertFalse(report['cache_hit'])
                host.up.assert_called_once_with('ascout-builder-193', 32, 32768, '30m', sync=True,
                                                name='ascout-builder-193')
                self.assertIn('mv -T', host.run.call_args.args[0])

    def test_live_collect_must_precede_destroy_and_failed_transfer_keeps_guest(self):
        args = argparse.Namespace(parallel=1, instances=['a__b-1'], timeout=60, smoke_no_model=True,
                                  policy_dir=remote.corpus.ROOT/'assets/policy/coding', model='fake', spec_model='fake')
        for transfer_ok in (True, False):
            with self.subTest(transfer_ok=transfer_ok), tempfile.TemporaryDirectory() as temp:
                args.out_dir = Path(temp)
                host = Mock(alias='193')
                host.guest.return_value = ['ssh', 'overstand']
                host.client_guest.return_value = ['ssh', 'overstand']
                calls = []
                host.down.side_effect = lambda _: calls.append('destroy')

                def collect(_host, _session, _target, _label, local):
                    calls.append('collect')
                    if not transfer_ok:
                        raise OSError('transfer failed')
                    for name in ('tmpfs-verified', 'credentials-erased', 'adapter-stopped'):
                        (local/name).touch()
                    return dict(run_id='smoke', run_dir='/tmp/fake-run', experiment='/tmp/fake-experiment')

                with (patch.object(remote, 'collect_live', side_effect=collect), patch.object(remote, 'upload'),
                      patch.object(remote, 'build', return_value={'path': '/tmp/bin'}),
                      patch.object(remote, 'command', return_value=Mock(returncode=0)) as execute):
                    code, info = remote.run_live(host, args)
                self.assertEqual(json.loads(execute.call_args.kwargs['data']), {'auth.json': '{}'})
                self.assertEqual(calls, ['collect', 'destroy'] if transfer_ok else ['collect'])
                self.assertEqual(code, 0 if transfer_ok else 2)
                self.assertEqual(bool(info['runs'][0].get('destroyed')), transfer_ok)


if __name__ == '__main__':
    unittest.main()
