import argparse, json, tempfile, unittest
from pathlib import Path
import sys
from unittest.mock import Mock, patch
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'scripts'))
import remote_runner as remote
import run_live

class NativeRemoteTest(unittest.TestCase):
    def test_parse_native_pi_records_two_layer_timing(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / 'native_pi.jsonl'
            path.write_text('{"type":"session","timestamp":"2027-01-01T00:00:02Z"}\n')
            result = run_live.parse_native_pi(path, 5.0, 'failed', wall_start_utc=run_live.datetime.fromisoformat('2027-01-01T00:00:00+00:00'))
            self.assertEqual(result['startup_seconds'], 2.0)
            self.assertEqual(result['task_wall_seconds'], 3.0)

    def test_parse_native_pi_missing_session_keeps_full_task_time(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / 'native_pi.jsonl'
            path.write_text('')
            result = run_live.parse_native_pi(path, 5.0, 'failed')
            self.assertIsNone(result['startup_seconds'])
            self.assertEqual(result['task_wall_seconds'], 5.0)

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
            def collect(_host, _session, _target, _label, local, *, policy_state=None):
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

    def test_native_guest_live_installs_firewall_rewrites_models_and_closes_proxy(self):
        from io import StringIO
        import os
        with tempfile.TemporaryDirectory() as temp:
            folder = Path(temp)
            credentials = folder/'credentials'
            credentials.mkdir()
            supplied = {'auth.json': '{"zai-coding-cn":{"type":"api_key","key":"k"}}'}
            remote.corpus.dump(folder/'live.json', dict(
                instance='a__b-1', smoke=False, execution_mode='native', policy='serial-baseline',
                model='zai-coding-cn/glm-5.4', spec_model='fake', timeout=60, remote='193', thinking='high',
            ))
            proxy_closed = []

            class FakeProxy:
                def __init__(self, upstream):
                    self.upstream_arg = upstream
                    self.proxy_base_url = 'http://127.0.0.1:45678/api/coding/paas/v4'

                def __enter__(self):
                    return self

                def __exit__(self, *_exc):
                    proxy_closed.append(self.upstream_arg)
                    return False

            def execute(argv, **_kwargs):
                if argv[0] == 'setpriv':
                    models = json.loads((credentials/'models.json').read_text())
                    self.assertEqual(
                        models['providers']['zai-coding-cn']['baseUrl'],
                        'http://127.0.0.1:45678/api/coding/paas/v4',
                    )
                return Mock(returncode=0)

            with (patch.multiple(remote, CREDENTIAL_DIR=str(credentials), PI_STATE_DIR=str(folder/'pi-state')),
                  patch.object(remote, 'assert_isolated'), patch.object(os, 'chown'),
                  patch.dict(os.environ, ASCOUT_CALLER='65534:65534'),
                  patch.object(remote.pwd, 'getpwuid', return_value=Mock(pw_name='nobody')),
                  patch.object(sys, 'stdin', StringIO(json.dumps(supplied))),
                  patch.object(remote.native_egress, 'install_egress_firewall') as install_fw,
                  patch.object(remote.native_egress, 'resolve_pi_model_upstream',
                               return_value=('zai-coding-cn', 'glm-5.4', 'https://open.bigmodel.cn/api/coding/paas/v4')) as resolve,
                  patch.object(remote.native_egress, 'UpstreamProxy', FakeProxy),
                  patch.object(remote.subprocess, 'run', side_effect=execute)):
                self.assertEqual(remote.guest_live(folder), 0)
            install_fw.assert_called_once_with(65534)
            resolve.assert_called_once()
            self.assertEqual(proxy_closed, ['https://open.bigmodel.cn/api/coding/paas/v4'])

    def test_native_guest_live_fails_closed_if_firewall_fails(self):
        from io import StringIO
        import os
        with tempfile.TemporaryDirectory() as temp:
            folder = Path(temp)
            credentials = folder/'credentials'
            credentials.mkdir()
            remote.corpus.dump(folder/'live.json', dict(
                instance='a__b-1', smoke=False, execution_mode='native', policy='serial-baseline',
                model='zai-coding-cn/glm-5.4', spec_model='fake', timeout=60, remote='193', thinking='high',
            ))
            with (patch.multiple(remote, CREDENTIAL_DIR=str(credentials), PI_STATE_DIR=str(folder/'pi-state')),
                  patch.object(remote, 'assert_isolated'), patch.object(os, 'chown'),
                  patch.dict(os.environ, ASCOUT_CALLER='65534:65534'),
                  patch.object(sys, 'stdin', StringIO('{"auth.json":"{}"}')),
                  patch.object(remote.native_egress, 'install_egress_firewall',
                               side_effect=RuntimeError('nft failed')),
                  patch.object(remote.subprocess, 'run', return_value=Mock(returncode=0)) as run):
                with self.assertRaisesRegex(RuntimeError, 'nft failed'):
                    remote.guest_live(folder)
            # Only the tmpfs mount ran; run_live.py was never invoked.
            self.assertEqual([call.args[0][0] for call in run.call_args_list], ['mount'])

    def test_parse_native_pi_marks_all_error_assistant_turns_failed(self):
        import run_live

        with tempfile.TemporaryDirectory() as temp:
            all_err = Path(temp) / 'all_err.jsonl'
            all_err.write_text('\n'.join(json.dumps(row) for row in [
                {'type': 'message_end', 'message': {'role': 'user', 'content': 'hi'}},
                {'type': 'message_end', 'message': {
                    'role': 'assistant', 'stopReason': 'error',
                    'errorMessage': '429 Too Many Requests (attempt 1)',
                    'usage': {'cost': {'total': 0.0}},
                }},
                {'type': 'message_end', 'message': {
                    'role': 'assistant', 'stopReason': 'error',
                    'errorMessage': '429 Too Many Requests (final)',
                    'usage': {'cost': {'total': 0.0}},
                }},
            ]) + '\n')
            result = run_live.parse_native_pi(all_err, 5.2, 'succeeded')
            self.assertEqual(result['status'], 'failed')
            self.assertEqual(result['error'], '429 Too Many Requests (final)')
            self.assertEqual(result['model_calls'], 2)

            recovered = Path(temp) / 'recovered.jsonl'
            recovered.write_text('\n'.join(json.dumps(row) for row in [
                {'type': 'message_end', 'message': {
                    'role': 'assistant', 'stopReason': 'error',
                    'errorMessage': '429 Too Many Requests (transient)',
                }},
                {'type': 'message_end', 'message': {
                    'role': 'assistant', 'stopReason': 'stop',
                    'usage': {'cost': {'total': 0.1}},
                }},
            ]) + '\n')
            ok = run_live.parse_native_pi(recovered, 6.0, 'succeeded')
            self.assertEqual(ok['status'], 'succeeded')
            self.assertIsNone(ok['error'])
            self.assertEqual(ok['model_calls'], 2)

if __name__ == '__main__': unittest.main()
