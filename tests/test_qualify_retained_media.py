"""Unit tests for scripts/qualify-retained-media.py helpers and CLI."""

import importlib.util
from pathlib import Path
import unittest


def load_module():
    path = Path(__file__).resolve().parents[1] / "scripts/qualify-retained-media.py"
    spec = importlib.util.spec_from_file_location("qualify_retained_media", path)
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class QualifyRetainedMediaTests(unittest.TestCase):
    def setUp(self) -> None:
        self.mod = load_module()

    def test_parse_memory_budget_log(self) -> None:
        sample = (
            'INFO sapflow: memory budgets configured fragment_bytes=241591911 '
            'fragment_source="cgroup-reduced" retained_bytes=60397977 '
            'retained_source="cgroup-reduced" combined_bytes=301989888 '
            'memory_limit=402653184 safe_max_bytes=301989888'
        )
        parsed = self.mod.parse_memory_budget_log(sample)
        self.assertIsNotNone(parsed)
        self.assertEqual(parsed["fragment_bytes"], 241591911)
        self.assertEqual(parsed["fragment_source"], "cgroup-reduced")
        self.assertEqual(parsed["retained_source"], "cgroup-reduced")
        self.assertEqual(parsed["combined_bytes"], 301989888)

    def test_parse_sapflow_bench_output(self) -> None:
        sample = (
            "qualification window_start_unix_ns 1 window_end_unix_ns 2\n"
            "requests 410  errors 0  received 12.3 MB\n"
            "playlist  n=120    p50 1.2 ms  p95 2.4 ms  p99 3.1 ms  max 5.0 ms\n"
            "segment   n=14     p50 1.0 ms  p95 1.8 ms  p99 2.3 ms  max 4.0 ms\n"
            "part fan-out (first to last viewer) parts=40 reach 12/12  p50 0.4 ms  p95 1.1 ms  max 2.0 ms\n"
            "slow requests 32  errors 0  received 0.5 MB\n"
        )
        parsed = self.mod.parse_sapflow_bench_output(sample)
        self.assertEqual(parsed["requests"], 410)
        self.assertEqual(parsed["errors"], 0)
        self.assertEqual(parsed["slow_requests"], 32)
        self.assertAlmostEqual(parsed["playlist_p99_ms"], 3.1)
        self.assertAlmostEqual(parsed["segment_p99_ms"], 2.3)
        self.assertAlmostEqual(parsed["part_fanout_p95_ms"], 1.1)

    def test_parse_args_defaults(self) -> None:
        args = self.mod.parse_args([])
        self.assertEqual(args.checks, "all")
        self.assertEqual(args.viewers_per_path, 12)
        self.assertEqual(args.slow_per_path, 3)


if __name__ == "__main__":
    unittest.main()
