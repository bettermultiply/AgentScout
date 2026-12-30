import json, tempfile, unittest
from pathlib import Path
import sys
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

if __name__ == '__main__': unittest.main()
