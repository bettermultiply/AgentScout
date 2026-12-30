import argparse, json, tempfile, unittest
from pathlib import Path
import sys
from unittest.mock import Mock, patch
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'scripts'))
import remote_runner as remote

class NativeRemoteTest(unittest.TestCase):
    def test_native_live_script_uses_subshell_before_cgroup_assignment(self):
        body = remote.live_script('/tmp/run', 'label')
        start = body.index('== native')
        branch = body[start:body.index('\nelse', start)]
        self.assertIn('(\n    echo "$BASHPID" > "$cgroup/cgroup.procs"', branch)

    def test_native_export_copies_artifacts_without_run_id(self):
        with tempfile.TemporaryDirectory() as temp:
            folder = Path(temp); out = folder/'work/output'; out.mkdir(parents=True)
            remote.corpus.dump(out/'metrics.json', {'execution_mode':'native', 'run_id':None})
            for name, content in [('native_pi.log','help\n'), ('native_pi.jsonl','{}\n'),
                                  ('acceptance.log','ok\n'), ('acceptance_exit','0\n')]:
                (out/name).write_text(content)
            remote.guest_export(folder)
            for name in ('metrics.json','native_pi.log','native_pi.jsonl','acceptance.log','acceptance_exit'):
                self.assertTrue((folder/'export'/name).is_file(), name)

    def test_host_up_and_run_live_pass_custom_image(self):
        config = {'hosts': [{'alias': '193', 'host': 'bm@example', 'remote_bin': '/opt/overstand-remote'}]}
        with patch.object(remote, 'command', return_value=Mock(stdout=json.dumps(config).encode())):
            host = remote.Host('193')
        with patch.object(remote.subprocess, 'run') as sub:
            host.up('sb-9', 8, 16384, 'off', image='ascout-9tasks', work='none')
        argv = sub.call_args.args[0]
        self.assertEqual(argv[argv.index('--image') + 1], 'ascout-9tasks')

        with tempfile.TemporaryDirectory() as temp:
            args = argparse.Namespace(parallel=1, instances=['a__b-1'], timeout=60, smoke_no_model=True,
                                      policy='coding', policy_dir=None, model='fake', spec_model='fake',
                                      execution_mode='native', thinking='low', image='ascout-9tasks',
                                      out_dir=Path(temp))
            mock_host = Mock(alias='193')
            mock_host.exec.return_value = Mock(returncode=0, stderr=b'')
            def collect(_host, _session, _target, _label, local):
                for name in remote.LIFECYCLE_MARKERS:
                    (local/name).touch()
                remote.corpus.dump(local/'metrics.json', {'acceptance_exit': 0})
                (local/'acceptance_exit').write_text('0\n')
                return {'native_artifacts': True}
            with (patch.object(remote, 'collect_live', side_effect=collect),
                  patch.object(remote, 'upload'),
                  patch.object(remote, 'accept_live')):
                code, _ = remote.run_live(mock_host, args)
            self.assertEqual(code, 0)
            self.assertEqual(mock_host.up.call_args.kwargs['image'], 'ascout-9tasks')

if __name__ == '__main__': unittest.main()
