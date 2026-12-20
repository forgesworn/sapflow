"""Bounded, offline checks for the native Caddy listener harness."""
from pathlib import Path
import runpy
import sys
import tempfile
import unittest

script = runpy.run_path(str(Path(__file__).with_name("caddy-listeners.py")))
SAMPLE = """qualification received_bytes 3200 playlist_samples 3 segment_samples 3 observed_parts 10 mean_part_reach 2.900000
progress listeners 3/3 advancing_parts 29 listeners_over_5s 0 max_gap_ms 270.1
viewers 3  measured 10 s after a 2 s ramp
excluded requests 11  errors 0
requests 45  errors 0  received 1.0 MB
responses HTTP/2 45  connections 3 (1.00 per viewer)
playlist  n=3    p50 1.0 ms  p95 2.0 ms  p99 4.0 ms  max 4.0 ms
segment   n=3    p50 2.0 ms  p95 3.0 ms  p99 5.0 ms  max 5.0 ms
"""


class ListenerChecks(unittest.TestCase):
    def test_delivery_requires_all_listeners_and_no_errors(self):
        report = script["report"]
        result = report(SAMPLE, 3, 10, 2)
        self.assertTrue(result["passed"])
        self.assertEqual(result["segment_ms"]["p99"], 5.0)
        for line, bad in [
            ("listeners 3", "listeners 2"), ("errors 0", "errors 1"),
            ("over_5s 0", "over_5s 1"), ("270.1", "5001.0"),
            ("HTTP/2", "HTTP/1.1"), ("connections 3", "connections 2"),
            ("n=3", "n=0"), ("HTTP/2 45", "HTTP/2 43"),
        ]:
            self.assertFalse(report(SAMPLE.replace(line, bad), 3, 10, 2)["passed"], line)
        for text in (SAMPLE * 2, SAMPLE.replace("progress", "missing"), SAMPLE.replace("3/3", "3/5")):
            with self.assertRaises(ValueError):
                report(text, 3, 10, 2)

    def test_output_is_bounded_and_parent_settings_are_not_inherited(self):
        command = "import os; print('x' * 60000); print('SAPFLOW_OPEN_PUBLISH' in os.environ)"
        with tempfile.TemporaryDirectory() as work:
            with script["child"](Path(work), [sys.executable, "-c", command]) as (proc, tail):
                self.assertEqual(proc.wait(timeout=5), 0)
            self.assertEqual(len(tail), 32768)
            self.assertTrue(tail.endswith(b"False\n"))


if __name__ == "__main__":
    unittest.main()
