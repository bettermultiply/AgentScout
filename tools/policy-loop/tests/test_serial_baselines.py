import json, sys, tempfile, unittest
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'scripts'))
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

    def test_pi_json_timeout_keeps_error(self):
        with tempfile.TemporaryDirectory() as temp:
            result = run_live.parse_native_pi(Path(temp) / 'missing', 4, 'timeout', 'timed out')
            self.assertEqual((result['status'], result['error']), ('timeout', 'timed out'))
            self.assertIsNone(result['total_cost_usd'])

    def test_matrix_is_seeded_and_summary_keeps_repeats(self):
        rows = serial.matrix(['m:high'], ['native', 'ascout'], ['i'], 2, 4)
        self.assertEqual(rows, serial.matrix(['m:high'], ['native', 'ascout'], ['i'], 2, 4))
        for index, row in enumerate(rows):
            row['metrics'] = {'acceptance_exit': 0, 'duration_seconds': index + 1, 'total_cost_usd': 1}
        report = serial.summary(rows)
        self.assertEqual(report[0]['modes']['native']['repeats'], 2)
        self.assertIn('mean_duration_seconds', report[0]['modes']['native'])

    def test_output_directory_is_stable(self):
        row = {'model':'m/x', 'thinking':'high', 'mode':'native', 'instance':'a__b-1', 'repeat':1}
        self.assertEqual(serial.output_dir(Path('/tmp/out'), row), Path('/tmp/out/m_x-high-native-a__b-1-r01'))

if __name__ == '__main__': unittest.main()
