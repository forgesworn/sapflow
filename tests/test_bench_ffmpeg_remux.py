"""Unit tests for scripts/bench-ffmpeg-remux.py math, parsing and validation."""

import importlib.util
from pathlib import Path
import unittest


SPEC = importlib.util.spec_from_file_location(
    "bench_ffmpeg_remux",
    Path(__file__).resolve().parents[1] / "scripts/bench-ffmpeg-remux.py",
)
MOD = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MOD)


class BenchFfmpegRemuxTests(unittest.TestCase):
    def test_alternating_order_balances_ab_and_ba(self):
        order = MOD.alternating_order("sapflow", "ffmpeg", 6)
        self.assertEqual(
            order,
            [
                ("sapflow", "ffmpeg"),
                ("ffmpeg", "sapflow"),
                ("sapflow", "ffmpeg"),
                ("ffmpeg", "sapflow"),
                ("sapflow", "ffmpeg"),
                ("ffmpeg", "sapflow"),
            ],
        )
        with self.assertRaises(ValueError):
            MOD.alternating_order("sapflow", "ffmpeg", 3)
        with self.assertRaises(ValueError):
            MOD.alternating_order("sapflow", "ffmpeg", 0)

    def test_summarise_pairs_computes_median_p99_and_wins(self):
        pairs = [
            {"sapflow": {"cpu_pct": 10.0}, "ffmpeg": {"cpu_pct": 20.0}},
            {"sapflow": {"cpu_pct": 14.0}, "ffmpeg": {"cpu_pct": 18.0}},
            {"sapflow": {"cpu_pct": 22.0}, "ffmpeg": {"cpu_pct": 19.0}},
            {"sapflow": {"cpu_pct": 12.0}, "ffmpeg": {"cpu_pct": 24.0}},
        ]
        summary = MOD.summarise_pairs(pairs, "cpu_pct", "sapflow", "ffmpeg")
        self.assertEqual(summary["pairs"], 4)
        self.assertEqual(summary["sapflow"]["median"], 13.0)
        self.assertEqual(summary["sapflow"]["p99"], 22.0)
        self.assertEqual(summary["ffmpeg"]["median"], 19.5)
        self.assertEqual(summary["sapflow_lower_wins"], 3)

    def test_compute_alloc_delta_subtracts_startup_noise(self):
        delta = MOD.compute_alloc_delta(
            5,
            {"allocs": 1200, "bytes": 50_000},
            25,
            {"allocs": 5200, "bytes": 450_000},
            100,
        )
        self.assertEqual(delta["allocs_per_part"], 2.0)
        self.assertEqual(delta["bytes_per_part"], 200.0)
        with self.assertRaises(ValueError):
            MOD.compute_alloc_delta(25, {"allocs": 0, "bytes": 0}, 5, {"allocs": 0, "bytes": 0}, 10)

    def test_opus_packet_sample_duration_decoding(self):
        # Config 31 (CELT FB 20ms = 960 samples), code 0 (1 frame)
        self.assertEqual(MOD.opus_packet_samples_48k(bytes([31 << 3])), 960)
        # Config 31, code 1 (2 frames)
        self.assertEqual(MOD.opus_packet_samples_48k(bytes([(31 << 3) | 1])), 1920)
        # Config 31, code 3 (M=4 frames)
        self.assertEqual(MOD.opus_packet_samples_48k(bytes([(31 << 3) | 3, 4])), 3840)

    def test_parse_m3u8_next_seq(self):
        playlist = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:1.0,\nseg0.m4s\n#EXTINF:1.0,\nseg1.m4s\n"
        self.assertEqual(MOD.parse_m3u8_next_seq(playlist), 12)
        self.assertIsNone(MOD.parse_m3u8_next_seq("#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:7\n"))


if __name__ == "__main__":
    unittest.main()
