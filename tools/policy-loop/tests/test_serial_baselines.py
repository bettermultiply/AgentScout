import json, sys, tempfile, unittest
from pathlib import Path
from unittest.mock import patch
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'scripts'))
import loop
import run_live
import run_serial_baselines as serial

class NativeBaselineTest(unittest.TestCase):
    def test_pi_json_costs_calls_and_tools_are_summed(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / 'pi.jsonl'
            rows = [
                {'type':'message_end','message':{'role':'assistant','usage':{'cost':{'total':1.25},'model_seconds':2}}},
                {'type':'tool_execution_start','toolCallId':'a'},
                {'type':'message_end','message':{'role':'assistant','usage':{'cost':{'total':0.75},'model_seconds':3}}},
                {'type':'tool_execution_start','toolCallId':'b'},
            ]
            path.write_text(''.join(json.dumps(row)+'\n' for row in rows))
            result = run_live.parse_native_pi(path, 9, 'succeeded')
            self.assertEqual((result['model_calls'], result['tool_calls']), (2, 2))
            self.assertEqual(result['total_cost_usd'], 2.0)
            self.assertEqual(result['model_seconds'], 5.0)
            self.assertIsNone(result['tool_seconds'])

    def test_pi_json_duration_ms_fields_are_summed_and_rounded(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / 'pi.jsonl'
            rows = [
                {'type':'message_end','message':{'role':'user','durationMs':9999}},
                {'type':'message_end','message':{'role':'assistant','durationMs':1635,'usage':{'cost':{'total':0.1}}}},
                {'type':'tool_execution_start','toolCallId':'a'},
                {'type':'tool_execution_end','toolCallId':'a','durationMs':12},
                {'type':'message_end','message':{'role':'assistant','durationMs':2366,'usage':{'cost':{'total':0.2}}}},
                {'type':'tool_execution_start','toolCallId':'b'},
                {'type':'tool_execution_end','toolCallId':'b','durationMs':389},
            ]
            path.write_text(''.join(json.dumps(row)+'\n' for row in rows))
            result = run_live.parse_native_pi(path, 9.1234, 'succeeded')
            self.assertEqual(result['model_seconds'], 4.001)
            self.assertEqual(result['tool_seconds'], 0.401)
            self.assertEqual(result['duration_seconds'], 9.123)

    def test_pi_json_missing_duration_keeps_none(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / 'pi.jsonl'
            rows = [
                {'type':'message_end','message':{'role':'assistant','usage':{'cost':{'total':0.1}}}},
                {'type':'tool_execution_start','toolCallId':'a'},
                {'type':'tool_execution_end','toolCallId':'a'},
            ]
            path.write_text(''.join(json.dumps(row)+'\n' for row in rows))
            result = run_live.parse_native_pi(path, 3, 'succeeded')
            self.assertIsNone(result['model_seconds'])
            self.assertIsNone(result['tool_seconds'])

    def test_pi_json_timeout_keeps_error(self):
        with tempfile.TemporaryDirectory() as temp:
            result = run_live.parse_native_pi(Path(temp) / 'missing', 4, 'timeout', 'timed out')
            self.assertEqual((result['status'], result['error']), ('timeout', 'timed out'))
            self.assertIsNone(result['total_cost_usd'])

    def test_matrix_is_seeded_and_summary_keeps_repeats(self):
        rows = serial.matrix(['m:high'], ['native', 'ascout'], ['i'], 2, 4)
        self.assertEqual(rows, serial.matrix(['m:high'], ['native', 'ascout'], ['i'], 2, 4))
        for index, row in enumerate(rows):
            row['metrics'] = {'status': 'succeeded', 'acceptance_exit': 0,
                              'duration_seconds': index + 1, 'total_cost_usd': 1}
        report = serial.summary(rows)
        self.assertEqual(report[0]['modes']['native']['repeats'], 2)
        self.assertEqual(report[0]['modes']['native']['strict_pass_rate'], 1.0)
        self.assertEqual(report[0]['modes']['native']['acceptance_pass_rate'], 1.0)
        self.assertIn('mean_duration_seconds', report[0]['modes']['native'])

    def test_summary_distinguishes_strict_pass_from_timeout_acceptance_pass(self):
        rows = [
            {'model': 'm', 'thinking': 'high', 'instance': 'i', 'mode': 'native', 'repeat': 0,
             'metrics': {'status': 'timeout', 'acceptance_exit': 0, 'duration_seconds': 900, 'total_cost_usd': 0.5}},
            {'model': 'm', 'thinking': 'high', 'instance': 'i', 'mode': 'native', 'repeat': 1,
             'metrics': {'status': 'succeeded', 'acceptance_exit': 0, 'duration_seconds': 100, 'total_cost_usd': 0.2}},
        ]
        report = serial.summary(rows)
        native = report[0]['modes']['native']
        self.assertEqual(native['strict_pass_rate'], 0.5)
        self.assertEqual(native['acceptance_pass_rate'], 1.0)
        self.assertNotIn('pass_rate', native)
        md = serial.render_summary_markdown(report)
        self.assertIn('| strict pass | acceptance pass |', md)
        self.assertIn('| 0.500 | 1.000 |', md)

    def test_output_directory_is_stable(self):
        row = {'model':'m/x', 'thinking':'high', 'mode':'native', 'instance':'a__b-1', 'repeat':1}
        self.assertEqual(serial.output_dir(Path('/tmp/out'), row), Path('/tmp/out/m_x-high-native-a__b-1-r01'))

    def test_image_flag_plumbs_through_serial_and_loop(self):
        self.assertEqual(loop.parser().parse_args(['run-live', '--remote', '193', 'a__b-1']).image, 'ascout')
        self.assertEqual(
            loop.parser().parse_args(['run-live', '--remote', '193', '--image', 'ascout-9tasks', 'a__b-1']).image,
            'ascout-9tasks',
        )
        with tempfile.TemporaryDirectory() as temp:
            out_dir = Path(temp) / 'out'
            argv = ['run_serial_baselines.py', '--remote', '193', '--image', 'ascout-9tasks',
                    '--models', 'm:low', '--modes', 'native', '--instances', 'a__b-1',
                    '--out-dir', str(out_dir)]
            with patch.object(sys, 'argv', argv), patch.object(serial.subprocess, 'run') as sub:
                self.assertEqual(serial.main(), 0)
            manifest = json.loads((out_dir / 'manifest.json').read_text())
            self.assertEqual(manifest['image'], 'ascout-9tasks')
            cmd = sub.call_args.args[0]
            self.assertEqual(cmd[cmd.index('--image') + 1], 'ascout-9tasks')

if __name__ == '__main__': unittest.main()
