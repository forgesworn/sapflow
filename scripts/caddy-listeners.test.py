"""Bounded, offline checks for the native Caddy listener harness."""
import contextlib
import io
import json
from pathlib import Path
import resource
import runpy
import sys
import tempfile
import threading
import types
import unittest
from unittest import mock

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

FULL_SAMPLE = (
    SAMPLE
    + "playlist update fan-out (first to last viewer) updates=10  p50 4.0 ms  p95 12.0 ms  max 18.0 ms\n"
    + "part fan-out (first to last viewer) parts=10 reach 3/3  p50 5.0 ms  p95 15.0 ms  max 22.0 ms\n"
)


def replace_once(text, old, new):
    count = text.count(old)
    if count != 1:
        raise AssertionError(f"expected single match for {old!r}, found {count}")
    return text.replace(old, new, 1)


def full_sample_for(listeners, seconds, ramp):
    requests = listeners * 15
    reach = f"{listeners * 0.98:.6f}"
    return (
        f"qualification received_bytes 3200 playlist_samples 3 segment_samples 3 "
        f"observed_parts 10 mean_part_reach {reach}\n"
        f"progress listeners {listeners}/{listeners} advancing_parts {listeners * 5} "
        f"listeners_over_5s 0 max_gap_ms 270.1\n"
        f"viewers {listeners}  measured {seconds} s after a {ramp} s ramp\n"
        f"excluded requests 11  errors 0\n"
        f"requests {requests}  errors 0  received 1.0 MB\n"
        f"responses HTTP/2 {requests}  connections {listeners} (1.00 per viewer)\n"
        f"playlist  n=3    p50 1.0 ms  p95 2.0 ms  p99 4.0 ms  max 4.0 ms\n"
        f"segment   n=3    p50 2.0 ms  p95 3.0 ms  p99 5.0 ms  max 5.0 ms\n"
        f"playlist update fan-out (first to last viewer) updates=10  p50 4.0 ms  p95 12.0 ms  max 18.0 ms\n"
        f"part fan-out (first to last viewer) parts=10 reach {listeners}/{listeners}  "
        f"p50 5.0 ms  p95 15.0 ms  max 22.0 ms\n"
    )


class AudienceSizes(unittest.TestCase):
    def test_diagnostics_are_opt_in_and_do_not_mask_a_failed_verdict(self):
        self.assertEqual(script["SIZES"], (250, 750, 1000))
        self.assertEqual(script["DIAGNOSTIC_SIZES"], (875, 1125, 1250))
        for size in [None, *script["DIAGNOSTIC_SIZES"]]:
            cases = []
            def exercise(_args, _work, _template, listeners, seconds, ramp):
                cases.append((listeners, seconds, ramp))
                return dict(passed=True, reach_latency_verdict=dict(passed=False))
            args = types.SimpleNamespace(smoke=False, listeners=size, seconds=60)
            with tempfile.TemporaryDirectory() as root, mock.patch.dict(
                    script["run"].__globals__, run_size=exercise), contextlib.redirect_stdout(io.StringIO()):
                self.assertFalse(script["run"](args, Path(root)))
            self.assertEqual(cases, [(n, 60, 10) for n in ([size] if size else script["SIZES"])])


class ListenerChecks(unittest.TestCase):
    def test_delivery_requires_all_listeners_and_no_errors_single_field(self):
        report = script["report"]
        result = report(SAMPLE, 3, 10, 2)
        self.assertTrue(result["passed"])
        self.assertEqual(result["segment_ms"]["p99"], 5.0)

        # Single-field negative checks: every mutation changes exactly one field.
        single_field_cases = [
            ("active listeners", "progress listeners 3/3", "progress listeners 2/3"),
            ("advancing parts", "advancing_parts 29", "advancing_parts 2"),
            ("stalled listeners", "listeners_over_5s 0", "listeners_over_5s 1"),
            ("max gap over 5s", "max_gap_ms 270.1", "max_gap_ms 5001.0"),
            ("measured errors only", "requests 45  errors 0", "requests 45  errors 1"),
            ("ramp errors only", "excluded requests 11  errors 0", "excluded requests 11  errors 1"),
            ("received bytes zero", "received_bytes 3200", "received_bytes 0"),
            ("observed parts zero", "observed_parts 10", "observed_parts 0"),
            ("protocol version", "responses HTTP/2 45", "responses HTTP/1.1 45"),
            ("protocol count", "responses HTTP/2 45", "responses HTTP/2 43"),
            ("connections", "connections 3", "connections 2"),
            (
                "playlist samples zero only",
                "playlist  n=3    p50 1.0 ms  p95 2.0 ms  p99 4.0 ms  max 4.0 ms",
                "playlist  n=0    p50 NaN ms  p95 NaN ms  p99 NaN ms  max NaN ms",
            ),
            (
                "segment samples zero only",
                "segment   n=3    p50 2.0 ms  p95 3.0 ms  p99 5.0 ms  max 5.0 ms",
                "segment   n=0    p50 NaN ms  p95 NaN ms  p99 NaN ms  max NaN ms",
            ),
        ]
        for label, old, bad in single_field_cases:
            mutated = report(replace_once(SAMPLE, old, bad), 3, 10, 2)
            self.assertFalse(mutated["passed"], label)
            if label == "measured errors only":
                self.assertEqual(mutated["errors"], 1)
                self.assertEqual(mutated["ramp_errors"], 0)
            elif label == "ramp errors only":
                self.assertEqual(mutated["errors"], 0)
                self.assertEqual(mutated["ramp_errors"], 1)
            elif label == "playlist samples zero only":
                self.assertIsNone(mutated["playlist_ms"])
                self.assertIsNotNone(mutated["segment_ms"])
            elif label == "segment samples zero only":
                self.assertIsNotNone(mutated["playlist_ms"])
                self.assertIsNone(mutated["segment_ms"])

        # Zero measured requests with matching HTTP/2 0 still fails requests > 0.
        zero_requests = replace_once(
            replace_once(SAMPLE, "requests 45  errors 0", "requests 0  errors 0"),
            "responses HTTP/2 45",
            "responses HTTP/2 0",
        )
        self.assertFalse(report(zero_requests, 3, 10, 2)["passed"])

        for text in (
            SAMPLE * 2,
            replace_once(SAMPLE, "progress", "missing"),
            replace_once(SAMPLE, "3/3", "3/5"),
            replace_once(FULL_SAMPLE, "reach 3/3", "reach 3/5"),
            FULL_SAMPLE + FULL_SAMPLE.splitlines()[-1] + "\n",
            replace_once(SAMPLE, "p95 2.0 ms", "p95 NaN ms"),
        ):
            with self.assertRaises(ValueError):
                report(text, 3, 10, 2)
        with self.assertRaises(ValueError):
            report(SAMPLE, 0, 10, 2)

    def test_stronger_reach_latency_verdict_and_missing_telemetry(self):
        report = script["report"]

        # Complete healthy telemetry passes both the old verdict and the stronger verdict.
        full = report(FULL_SAMPLE, 3, 10, 2)
        self.assertTrue(full["passed"])
        verdict = full["reach_latency_verdict"]
        self.assertTrue(verdict["passed"])
        self.assertEqual(verdict["status"], "pass")
        self.assertTrue(verdict["telemetry_complete"])
        self.assertEqual(verdict["missing_telemetry"], [])
        self.assertEqual(verdict["failed_checks"], [])
        json.dumps(full, allow_nan=False)

        # Missing fan-out lines preserve old passed=True while making missing telemetry explicit.
        legacy = report(SAMPLE, 3, 10, 2)
        self.assertTrue(legacy["passed"])
        legacy_verdict = legacy["reach_latency_verdict"]
        self.assertFalse(legacy_verdict["passed"])
        self.assertEqual(legacy_verdict["status"], "incomplete")
        self.assertFalse(legacy_verdict["telemetry_complete"])
        self.assertEqual(
            legacy_verdict["missing_telemetry"],
            ["playlist_update_fanout_ms", "part_fanout_ms"],
        )
        self.assertEqual(legacy_verdict["failed_checks"], [])

        # Single missing fan-out telemetry lines or zero-sample fan-out lines.
        no_pl_fanout = "\n".join(
            line for line in FULL_SAMPLE.splitlines() if not line.startswith("playlist update fan-out")
        ) + "\n"
        res = report(no_pl_fanout, 3, 10, 2)
        self.assertTrue(res["passed"])
        self.assertEqual(res["reach_latency_verdict"]["status"], "incomplete")
        self.assertEqual(res["reach_latency_verdict"]["missing_telemetry"], ["playlist_update_fanout_ms"])

        zero_pl_fanout = replace_once(
            FULL_SAMPLE,
            "updates=10  p50 4.0 ms  p95 12.0 ms  max 18.0 ms",
            "updates=0  p50 NaN ms  p95 NaN ms  max NaN ms",
        )
        res = report(zero_pl_fanout, 3, 10, 2)
        self.assertTrue(res["passed"])
        self.assertEqual(res["reach_latency_verdict"]["status"], "incomplete")
        self.assertEqual(res["reach_latency_verdict"]["missing_telemetry"], ["playlist_update_fanout_ms"])

        no_part_fanout = "\n".join(
            line for line in FULL_SAMPLE.splitlines() if not line.startswith("part fan-out")
        ) + "\n"
        res = report(no_part_fanout, 3, 10, 2)
        self.assertTrue(res["passed"])
        self.assertEqual(res["reach_latency_verdict"]["status"], "incomplete")
        self.assertEqual(res["reach_latency_verdict"]["missing_telemetry"], ["part_fanout_ms"])

        zero_part_fanout = replace_once(
            FULL_SAMPLE,
            "parts=10 reach 3/3  p50 5.0 ms  p95 15.0 ms  max 22.0 ms",
            "parts=0 reach 0/3  p50 NaN ms  p95 NaN ms  max NaN ms",
        )
        res = report(zero_part_fanout, 3, 10, 2)
        self.assertTrue(res["passed"])
        self.assertEqual(res["reach_latency_verdict"]["status"], "incomplete")
        self.assertEqual(res["reach_latency_verdict"]["missing_telemetry"], ["part_fanout_ms"])

        # Missing required telemetry also appears explicitly alongside delivery failure.
        missing_playlist = replace_once(
            FULL_SAMPLE,
            "playlist  n=3    p50 1.0 ms  p95 2.0 ms  p99 4.0 ms  max 4.0 ms",
            "playlist  n=0    p50 NaN ms  p95 NaN ms  p99 NaN ms  max NaN ms",
        )
        res = report(missing_playlist, 3, 10, 2)
        self.assertFalse(res["passed"])
        self.assertEqual(res["reach_latency_verdict"]["status"], "fail")
        self.assertEqual(res["reach_latency_verdict"]["missing_telemetry"], ["playlist_ms"])
        self.assertEqual(res["reach_latency_verdict"]["failed_checks"], ["delivery_passed"])

        zero_observed = replace_once(FULL_SAMPLE, "observed_parts 10", "observed_parts 0")
        res = report(zero_observed, 3, 10, 2)
        self.assertFalse(res["passed"])
        self.assertEqual(res["reach_latency_verdict"]["missing_telemetry"], ["part_reach_ratio"])
        self.assertEqual(res["reach_latency_verdict"]["failed_checks"], ["delivery_passed"])

        # Single-field stronger threshold breaches preserve old passed=True.
        stronger_cases = [
            ("min_part_reach_ratio", "mean_part_reach 2.900000", "mean_part_reach 2.800000"),
            ("max_gap_ms", "max_gap_ms 270.1", "max_gap_ms 2500.0"),
            (
                "playlist_p95_ms",
                "playlist  n=3    p50 1.0 ms  p95 2.0 ms  p99 4.0 ms  max 4.0 ms",
                "playlist  n=3    p50 1.0 ms  p95 550.0 ms  p99 900.0 ms  max 900.0 ms",
            ),
            (
                "playlist_p99_ms",
                "playlist  n=3    p50 1.0 ms  p95 2.0 ms  p99 4.0 ms  max 4.0 ms",
                "playlist  n=3    p50 1.0 ms  p95 2.0 ms  p99 1001.0 ms  max 1001.0 ms",
            ),
            (
                "segment_p95_ms",
                "segment   n=3    p50 2.0 ms  p95 3.0 ms  p99 5.0 ms  max 5.0 ms",
                "segment   n=3    p50 2.0 ms  p95 1100.0 ms  p99 1500.0 ms  max 1500.0 ms",
            ),
            (
                "segment_p99_ms",
                "segment   n=3    p50 2.0 ms  p95 3.0 ms  p99 5.0 ms  max 5.0 ms",
                "segment   n=3    p50 2.0 ms  p95 3.0 ms  p99 2001.0 ms  max 2001.0 ms",
            ),
            (
                "playlist_update_fanout_p95_ms",
                "updates=10  p50 4.0 ms  p95 12.0 ms  max 18.0 ms",
                "updates=10  p50 4.0 ms  p95 1001.0 ms  max 1050.0 ms",
            ),
            (
                "part_fanout_p95_ms",
                "parts=10 reach 3/3  p50 5.0 ms  p95 15.0 ms  max 22.0 ms",
                "parts=10 reach 3/3  p50 5.0 ms  p95 1001.0 ms  max 1050.0 ms",
            ),
        ]
        for expected_check, old, bad in stronger_cases:
            res = report(replace_once(FULL_SAMPLE, old, bad), 3, 10, 2)
            self.assertTrue(res["passed"], expected_check)
            rv = res["reach_latency_verdict"]
            self.assertFalse(rv["passed"], expected_check)
            self.assertEqual(rv["status"], "fail", expected_check)
            self.assertTrue(rv["telemetry_complete"], expected_check)
            self.assertEqual(rv["missing_telemetry"], [], expected_check)
            self.assertEqual(rv["failed_checks"], [expected_check], expected_check)

    def test_temporal_cpu_delta_peak_metrics_blank_lines_and_fail_closed(self):
        self.assertEqual(script["SIZES"], (250, 750, 1000))
        parse_cpu_time = script["parse_cpu_time"]
        self.assertAlmostEqual(parse_cpu_time("0:00.00"), 0.0)
        self.assertAlmostEqual(parse_cpu_time("0:50.25"), 50.25)
        self.assertAlmostEqual(parse_cpu_time("12:34.56"), 754.56)
        self.assertAlmostEqual(parse_cpu_time("01:02:03"), 3723.0)
        self.assertAlmostEqual(parse_cpu_time("01:02:03.45"), 3723.45)
        self.assertAlmostEqual(parse_cpu_time("2-03:04:05"), 183845.0)
        for bad_time in ("", "   ", "5", "-1:00", "0:NaN", "1-02:03", "1:2:3:4"):
            with self.assertRaises(ValueError):
                parse_cpu_time(bad_time)

        # Linux /proc parsers guard spaces/parens in comm, zombies and blank lines.
        stat_line = "42 (my (proc) 1) S 1 1 1 0 -1 0 0 0 0 0 150 50 0 0 20 0 1 0 0 0 0"
        self.assertAlmostEqual(script["parse_proc_stat"](stat_line, 100), 2.0)
        zombie_line = "42 (my proc) Z 1 1 1 0 -1 0 0 0 0 0 150 50 0 0 20 0 1 0 0 0 0"
        self.assertIsNone(script["parse_proc_stat"](zombie_line, 100))
        status_text = "\nName:\tproxy\n\nVmRSS:\t  2048 kB\n   \n"
        self.assertEqual(script["parse_proc_rss_kib"](status_text), 2048)

        # Temporal CPU delta over window ignores pre-window lifetime CPU (50s accumulated earlier).
        samples = {}
        snapshots = [
            (100.0, "\n   \n12 100 0:50.00\n\t\n13 999 5:00.00\n\n"),
            (102.0, "12 150 0:51.00\n"),
            (104.0, "\n12 120 0:51.20\n"),
        ]
        for timestamp, output in snapshots:
            matched = script["observe"](samples, {12: "proxy"}, output, timestamp)
            self.assertEqual(matched, 1)

        peaks = script["finalise_samples"](samples, ("proxy",))
        self.assertEqual(
            peaks,
            {
                "proxy": {
                    "rss_kib": 150,
                    "cpu_pct": 30.0,
                    "peak_cpu_pct": 50.0,
                    "cpu_seconds": 1.2,
                    "window_seconds": 4.0,
                    "samples": 3,
                }
            },
        )

        # Fail closed when no samples, blank-only samples, single sample, or missing role.
        with self.assertRaises(RuntimeError):
            script["finalise_samples"]({}, ("proxy",))

        blank_samples = {}
        self.assertEqual(script["observe"](blank_samples, {12: "proxy"}, "\n  \n\t\n", 10.0), 0)
        with self.assertRaises(RuntimeError):
            script["finalise_samples"](blank_samples, ("proxy",))

        one_sample = {}
        script["observe"](one_sample, {12: "proxy"}, "12 100 0:01.00\n", 10.0)
        with self.assertRaises(RuntimeError):
            script["finalise_samples"](one_sample, ("proxy",))

        with self.assertRaises(RuntimeError):
            script["finalise_samples"](samples, ("proxy", "origin"))

        # Reject non-advancing timestamps, decreasing CPU time and malformed lines.
        with self.assertRaises(ValueError):
            script["observe"](samples, {12: "proxy"}, "12 120 0:51.20\n", 104.0)
        with self.assertRaises(ValueError):
            script["observe"](samples, {12: "proxy"}, "12 120 0:50.00\n", 105.0)
        with self.assertRaises(ValueError):
            script["observe"](samples, {12: "proxy"}, "12 only_two\n", 106.0)

        # Zombie guard in sample_once drops exited listeners process while retaining live servers.
        live_samples = {}
        exited_bench = types.SimpleNamespace(poll=lambda: 0)
        clock_values = iter([20.0, 20.0, 22.0, 22.0])

        def fake_ps(*_a, **_kw):
            return types.SimpleNamespace(
                returncode=0,
                stdout="10 100 0:01.00\n99 0 0:00.00\n",
                stderr="",
            )

        script["sample_once"](
            live_samples,
            [10, 99],
            {10: "origin", 99: "listeners"},
            {10: "origin"},
            exited_bench,
            platform="darwin",
            clock=lambda: next(clock_values),
            run_ps=fake_ps,
        )
        self.assertIn("origin", live_samples)
        self.assertNotIn("listeners", live_samples)

        def failing_ps(*_a, **_kw):
            return types.SimpleNamespace(returncode=1, stdout="", stderr="ps: illegal option")

        with self.assertRaises(RuntimeError):
            script["sample_once"](
                {},
                [10],
                {10: "origin"},
                {10: "origin"},
                None,
                platform="darwin",
                clock=lambda: next(clock_values),
                run_ps=failing_ps,
            )

    def test_rtmp_bind_startup_race_wait_for_ports(self):
        wait_for_ports = script["wait_for_ports"]
        live_proc = types.SimpleNamespace(poll=lambda: None, args=["sapflow"], returncode=None)
        processes = [(live_proc, script["BoundedTail"]())]
        attempts = []
        now = [0.0]

        def fake_connect(addr, timeout=1):
            attempts.append(addr[1])
            if addr[1] == 1935 and attempts.count(1935) < 3:
                raise ConnectionRefusedError("rtmp not bound yet")
            return types.SimpleNamespace(close=lambda: None)

        def fake_sleep(dt):
            now[0] += dt

        wait_for_ports(
            "127.0.0.1",
            (8888, 1935),
            processes,
            timeout=5,
            connect=fake_connect,
            clock=lambda: now[0],
            sleep=fake_sleep,
        )
        # HTTP succeeded on attempt 1 and was not re-probed while RTMP finished binding.
        self.assertEqual(attempts, [8888, 1935, 1935, 1935])

        # Times out clearly when RTMP never binds.
        now[0] = 0.0
        with self.assertRaises(RuntimeError) as ctx:
            wait_for_ports(
                "127.0.0.1",
                (8888, 1935),
                processes,
                timeout=0.25,
                connect=lambda addr, timeout=1: (
                    types.SimpleNamespace(close=lambda: None)
                    if addr[1] == 8888
                    else (_ for _ in ()).throw(ConnectionRefusedError("refused"))
                ),
                clock=lambda: now[0],
                sleep=fake_sleep,
            )
        self.assertIn("1935", str(ctx.exception))

        # Exits immediately if origin dies while waiting.
        dead_tail = script["BoundedTail"]()
        dead_tail.append(b"bind error")
        dead_proc = types.SimpleNamespace(poll=lambda: 1, args=["sapflow"], returncode=1)
        with self.assertRaises(RuntimeError) as ctx:
            wait_for_ports(
                "127.0.0.1",
                (8888, 1935),
                [(dead_proc, dead_tail)],
                timeout=5,
                connect=lambda *_a, **_kw: (_ for _ in ()).throw(ConnectionRefusedError()),
                clock=lambda: 0.0,
                sleep=lambda _dt: None,
            )
        self.assertIn("bind error", str(ctx.exception))

    def test_hard_file_limit_guard(self):
        ensure = script["ensure_nofile_limit"]
        inf = resource.RLIM_INFINITY

        # Already sufficient soft limit: no setrlimit call.
        calls = []
        self.assertEqual(
            ensure(4096, getrlimit=lambda _r: (8192, 8192), setrlimit=lambda *a: calls.append(a)),
            8192,
        )
        self.assertEqual(calls, [])

        # Unlimited soft limit: no setrlimit call.
        self.assertEqual(
            ensure(4096, getrlimit=lambda _r: (inf, inf), setrlimit=lambda *a: calls.append(a)),
            inf,
        )
        self.assertEqual(calls, [])

        # Hard limit below 4096 fails closed before calling setrlimit.
        with self.assertRaises(RuntimeError) as ctx:
            ensure(4096, getrlimit=lambda _r: (256, 1024), setrlimit=lambda *a: calls.append(a))
        self.assertIn("hard open-file limit 1024", str(ctx.exception))
        self.assertEqual(calls, [])

        # Low soft with adequate hard raises soft to 4096 and verifies.
        limits = [256, 8192]

        def fake_set(_res, pair):
            calls.append(pair)
            limits[:] = list(pair)

        self.assertEqual(ensure(4096, getrlimit=lambda _r: tuple(limits), setrlimit=fake_set), 4096)
        self.assertEqual(calls, [(4096, 8192)])

        # Low soft with infinite hard raises soft to 4096.
        calls.clear()
        limits = [256, inf]
        self.assertEqual(ensure(4096, getrlimit=lambda _r: tuple(limits), setrlimit=fake_set), 4096)
        self.assertEqual(calls, [(4096, inf)])

        # setrlimit error raises clear RuntimeError.
        with self.assertRaises(RuntimeError):
            ensure(
                4096,
                getrlimit=lambda _r: (256, inf),
                setrlimit=lambda *_a: (_ for _ in ()).throw(ValueError("EINVAL")),
            )

        # Clamped post-check fails closed.
        with self.assertRaises(RuntimeError):
            ensure(4096, getrlimit=lambda _r: (256, 8192), setrlimit=lambda *_a: None)

    def test_thread_safe_bounded_tail_with_utf8_and_child_env(self):
        # Preserve child isolation and 32 KiB tail bound check.
        command = "import os; print('x' * 60000); print('SAPFLOW_OPEN_PUBLISH' in os.environ)"
        with tempfile.TemporaryDirectory() as work:
            with script["child"](Path(work), [sys.executable, "-c", command]) as (proc, tail):
                self.assertEqual(proc.wait(timeout=5), 0)
            self.assertEqual(len(tail), 32768)
            self.assertTrue(tail.endswith(b"False\n"))

        # Splitting 3-byte and 4-byte UTF-8 sequences at the tail boundary decodes cleanly.
        BoundedTail = script["BoundedTail"]
        for symbol in ("€", "🎵"):
            encoded = symbol.encode("utf-8")
            for cut_into in range(1, len(encoded)):
                tail = BoundedTail(limit=16)
                prefix = b"a" * (16 - (len(encoded) - cut_into))
                tail.append(b"z" * 10 + encoded + prefix)
                self.assertEqual(len(tail), 16)
                decoded = tail.decode()
                self.assertNotIn("\ufffd", decoded)
                self.assertTrue(decoded.endswith("a" * len(prefix)))

        # Snapshot truncation at a smaller limit also trims split UTF-8 cleanly.
        tail = BoundedTail(limit=64)
        tail.append(("€" * 20).encode("utf-8"))
        decoded_slice = tail.decode(limit=10)
        self.assertNotIn("\ufffd", decoded_slice)
        self.assertTrue(decoded_slice.endswith("€€€"))

        # Proxy diagnostics decode UTF-8 safely past the 32 KiB bound.
        proxy_tail = BoundedTail(limit=128)
        proxy_tail.append(("café " * 40 + "proxy: Connection Reset by peer € café").encode("utf-8"))
        self.assertEqual(script["proxy_diagnostics"](proxy_tail), ["connection reset"])

        # Concurrent writer and reader threads never raise or exceed the bound.
        shared = BoundedTail(limit=512)
        errors = []
        stop = threading.Event()

        def writer():
            try:
                chunk = ("stream € 🎵 connection reset\n").encode("utf-8") * 17
                for _ in range(200):
                    shared.append(chunk)
            except Exception as exc:  # pragma: no cover - asserted empty
                errors.append(exc)
            finally:
                stop.set()

        def reader():
            try:
                while not stop.is_set():
                    self.assertLessEqual(len(shared), 512)
                    text = shared.decode(200)
                    self.assertIsInstance(text, str)
                    script["proxy_diagnostics"](shared)
            except Exception as exc:  # pragma: no cover - asserted empty
                errors.append(exc)

        t_write = threading.Thread(target=writer)
        t_read = threading.Thread(target=reader)
        t_write.start()
        t_read.start()
        t_write.join(timeout=5)
        t_read.join(timeout=5)
        self.assertEqual(errors, [])
        self.assertLessEqual(len(shared), 512)

    def test_fresh_origin_proxy_publisher_per_audience_size(self):
        events = []
        active_daemons = set()
        next_pid = [1000]
        port_base = [20000]
        now = [0.0]

        def fake_ports():
            base = port_base[0]
            port_base[0] += 10
            return [base, base + 1, base + 2, base + 3]

        class FakeProc:
            def __init__(self, pid, cmd_args, is_bench=False, end_t=None):
                self.pid = pid
                self.args = cmd_args
                self.returncode = None
                self._is_bench = is_bench
                self._end_t = end_t

            def poll(self):
                return self.returncode

            def wait(self, timeout=None):
                if self.returncode is not None:
                    return self.returncode
                if self._is_bench:
                    now[0] += timeout if timeout is not None else 1.0
                    if now[0] >= self._end_t:
                        self.returncode = 0
                        return 0
                    raise script["subprocess"].TimeoutExpired(self.args, timeout)
                return self.returncode

        @contextlib.contextmanager
        def fake_child(work, cmd_args, **settings):
            pid = next_pid[0]
            next_pid[0] += 1
            first = str(cmd_args[0])
            if first.endswith("sapflow-bench"):
                kind = "listeners"
            elif first.endswith("sapflow"):
                kind = "origin"
            elif first == "caddy":
                kind = "proxy"
            elif first == "ffmpeg":
                kind = "publisher"
            else:
                kind = first

            tail = script["BoundedTail"]()
            if kind == "listeners":
                size = int(cmd_args[cmd_args.index("--viewers") + 1])
                secs = int(cmd_args[cmd_args.index("--secs") + 1])
                ramp = int(cmd_args[cmd_args.index("--ramp") + 1])
                proc = FakeProc(pid, cmd_args, is_bench=True, end_t=now[0] + ramp + 3.0)
                tail.append(full_sample_for(size, secs, ramp).encode("utf-8"))
            else:
                proc = FakeProc(pid, cmd_args, is_bench=False)
                active_daemons.add((kind, pid))
            events.append(("start", kind, pid, work.name, settings))
            try:
                yield proc, tail
            finally:
                if proc.returncode is None:
                    proc.returncode = 0
                if kind != "listeners":
                    active_daemons.discard((kind, pid))
                events.append(("stop", kind, pid, work.name))

        def fake_wait_for_ports(host, target_ports, processes, timeout=10):
            events.append(("wait_ports", host, tuple(target_ports), len(processes)))

        def fake_ready(work, https_port, processes):
            events.append(("ready", work.name, https_port, len(processes)))
            return work / "root.crt"

        cpu_tick = [0.0]

        def fake_sample_once(samples, pids, roles, live_roles_if_exited, bench_proc):
            now[0] += 1.0
            cpu_tick[0] += 0.25
            for pid, role in roles.items():
                script["record_sample"](samples, role, now[0], 1024 + pid, cpu_tick[0])
            return now[0]

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            (root / "scripts").mkdir(parents=True)
            (root / "scripts/behind-caddy.Caddyfile").write_text("{\n\tadmin off\n}\n")
            work = Path(tmp) / "work"
            work.mkdir()
            args = types.SimpleNamespace(
                smoke=False,
                listeners=None,
                seconds=10,
                sapflow=Path("/fake/sapflow"),
                bench=Path("/fake/sapflow-bench"),
            )
            fake_time = types.SimpleNamespace(monotonic=lambda: now[0], sleep=lambda dt: None)
            stdout = io.StringIO()
            with mock.patch.dict(
                script["run"].__globals__,
                {
                    "ROOT": root,
                    "ports": fake_ports,
                    "child": fake_child,
                    "wait_for_ports": fake_wait_for_ports,
                    "ready": fake_ready,
                    "sample_once": fake_sample_once,
                    "time": fake_time,
                },
            ), contextlib.redirect_stdout(stdout):
                ok = script["run"](args, work)

        self.assertTrue(ok)
        self.assertEqual(active_daemons, set())

        rows = [json.loads(line) for line in stdout.getvalue().splitlines()]
        self.assertEqual([row["listeners"] for row in rows], [250, 750, 1000])
        for row in rows:
            self.assertTrue(row["passed"])
            self.assertTrue(row["reach_latency_verdict"]["passed"])
            self.assertEqual(set(row["sampled_peaks"]), {"origin", "proxy", "publisher", "listeners"})

        # Verify each audience size got a fresh origin, proxy and publisher in its own work dir,
        # waited for both HTTP and RTMP ports before ffmpeg started, and tore down before the next.
        run_dirs = [e[3] for e in events if e[0] == "start" and e[1] == "origin"]
        self.assertEqual(len(run_dirs), 3)
        self.assertEqual(len(set(run_dirs)), 3)

        for role in ("origin", "proxy", "publisher"):
            pids = [e[2] for e in events if e[0] == "start" and e[1] == role]
            self.assertEqual(len(pids), 3, role)
            self.assertEqual(len(set(pids)), 3, role)

        # Before each new origin starts (after the first), the previous run's daemons must have stopped.
        running = set()
        for event in events:
            if event[0] == "start" and event[1] != "listeners":
                if event[1] == "origin":
                    self.assertEqual(running, set())
                running.add((event[1], event[2]))
            elif event[0] == "stop" and event[1] != "listeners":
                running.remove((event[1], event[2]))

        # Every wait_ports call waited for two TCP ports (HTTP and RTMP) before ffmpeg started.
        wait_events = [e for e in events if e[0] == "wait_ports"]
        self.assertEqual(len(wait_events), 3)
        for index, wait_event in enumerate(wait_events):
            self.assertEqual(len(wait_event[2]), 2)
            self.assertEqual(wait_event[3], 2)  # origin + proxy started, publisher not yet
            expected_base = 20000 + index * 10
            self.assertEqual(wait_event[2], (expected_base, expected_base + 1))

        # Fail closed when run_size collects zero resource samples.
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            args = types.SimpleNamespace(
                smoke=True,
                listeners=None,
                seconds=10,
                sapflow=Path("/fake/sapflow"),
                bench=Path("/fake/sapflow-bench"),
            )

            @contextlib.contextmanager
            def instant_bench_child(work_dir, cmd_args, **settings):
                pid = next_pid[0]
                next_pid[0] += 1
                is_bench = str(cmd_args[0]).endswith("sapflow-bench")
                proc = FakeProc(pid, cmd_args, is_bench=is_bench)
                if is_bench:
                    proc.returncode = 0
                tail = script["BoundedTail"]()
                if is_bench:
                    tail.append(full_sample_for(3, 10, 2).encode("utf-8"))
                yield proc, tail

            with mock.patch.dict(
                script["run_size"].__globals__,
                {
                    "ports": fake_ports,
                    "child": instant_bench_child,
                    "wait_for_ports": fake_wait_for_ports,
                    "ready": fake_ready,
                    "time": fake_time,
                },
            ):
                with self.assertRaises(RuntimeError) as ctx:
                    script["run_size"](args, work, "{\n\tadmin off\n\tskip_install_trust\n}\n", 3, 10, 2)
            self.assertIn("resource sampling incomplete", str(ctx.exception))

    def test_run_exits_failure_for_reach_latency_verdict(self):
        for label, report_text in (
            ("stronger threshold fail", replace_once(FULL_SAMPLE, "max_gap_ms 270.1", "max_gap_ms 2500.0")),
            ("incomplete telemetry", SAMPLE),
        ):
            parsed = script["report"](report_text, 3, 10, 2)
            self.assertTrue(parsed["passed"], label)
            self.assertFalse(parsed["reach_latency_verdict"]["passed"], label)
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp) / "repo"
                (root / "scripts").mkdir(parents=True)
                (root / "scripts/behind-caddy.Caddyfile").write_text("{\n\tadmin off\n}\n")
                work = Path(tmp) / "work"
                work.mkdir()
                fake_bin = Path(tmp) / "bin"
                fake_bin.write_bytes(b"fake")
                args = types.SimpleNamespace(
                    smoke=True, listeners=None, seconds=10, sapflow=fake_bin, bench=fake_bin,
                )
                stdout = io.StringIO()
                with mock.patch.dict(
                    script["run"].__globals__,
                    {"ROOT": root, "run_size": lambda *_a: parsed},
                ), contextlib.redirect_stdout(stdout):
                    self.assertFalse(script["run"](args, work), label)
                with mock.patch.dict(
                    script["main"].__globals__,
                    {"ROOT": root, "run_size": lambda *_a: parsed},
                ), mock.patch.object(
                    sys, "argv", ["caddy-listeners.py", "--smoke", "--sapflow", str(fake_bin), "--bench", str(fake_bin)],
                ), contextlib.redirect_stdout(io.StringIO()):
                    self.assertEqual(script["main"](), 1, label)

    def test_cadence_drain_fanout_floors_and_sample_completeness(self):
        report = script["report"]
        with_drain = FULL_SAMPLE + "drained requests 2 max 0.450000 s\n"
        ok = report(with_drain, 3, 10, 2)
        self.assertTrue(ok["reach_latency_verdict"]["passed"])
        self.assertEqual(ok["drained_requests"], 2)
        self.assertAlmostEqual(ok["max_drain_s"], 0.45)

        bad_drain = FULL_SAMPLE + "drained requests 2 max 2.500000 s\n"
        res = report(bad_drain, 3, 10, 2)
        self.assertTrue(res["passed"])
        self.assertFalse(res["reach_latency_verdict"]["passed"])
        self.assertEqual(res["reach_latency_verdict"]["failed_checks"], ["max_drain_s"])

        for bad in (
            FULL_SAMPLE + "drained requests 0 max 0.100000 s\n",
            with_drain + "drained requests 1 max 0.100000 s\n",
            replace_once(FULL_SAMPLE, "playlist_samples 3", "playlist_samples 5"),
            replace_once(FULL_SAMPLE, "segment_samples 3", "segment_samples 5"),
            replace_once(FULL_SAMPLE, "reach 3/3", "reach 4/3"),
            replace_once(FULL_SAMPLE, "reach 3/3", "reach 0/3"),
        ):
            with self.assertRaises(ValueError):
                report(bad, 3, 10, 2)

        floor_cases = [
            ("min_advancing_parts_per_listener_per_s", replace_once(FULL_SAMPLE, "advancing_parts 29", "advancing_parts 10")),
            (
                "min_observed_parts_per_s",
                replace_once(
                    replace_once(FULL_SAMPLE, "observed_parts 10", "observed_parts 4"),
                    "parts=10 reach 3/3",
                    "parts=4 reach 3/3",
                ),
            ),
            (
                "min_playlist_samples",
                replace_once(
                    replace_once(FULL_SAMPLE, "playlist_samples 3", "playlist_samples 2"),
                    "playlist  n=3",
                    "playlist  n=2",
                ),
            ),
            (
                "min_segment_samples",
                replace_once(
                    replace_once(FULL_SAMPLE, "segment_samples 3", "segment_samples 2"),
                    "segment   n=3",
                    "segment   n=2",
                ),
            ),
            (
                "min_playlist_update_fanout_samples",
                replace_once(FULL_SAMPLE, "updates=10", "updates=4"),
            ),
            (
                "min_part_fanout_completeness",
                replace_once(FULL_SAMPLE, "parts=10 reach 3/3", "parts=8 reach 3/3"),
            ),
        ]
        for expected_check, mutated in floor_cases:
            res = report(mutated, 3, 10, 2)
            self.assertTrue(res["passed"], expected_check)
            self.assertFalse(res["reach_latency_verdict"]["passed"], expected_check)
            self.assertIn(expected_check, res["reach_latency_verdict"]["failed_checks"], expected_check)

        # Low part fan-out sample count breaches both the rate floor and completeness.
        low_part_fanout = report(replace_once(FULL_SAMPLE, "parts=10 reach 3/3", "parts=4 reach 3/3"), 3, 10, 2)
        self.assertIn("min_part_fanout_samples", low_part_fanout["reach_latency_verdict"]["failed_checks"])
        self.assertIn("min_part_fanout_completeness", low_part_fanout["reach_latency_verdict"]["failed_checks"])

    def test_window_aligned_sampling_completeness_and_no_post_exit_trailing_zero(self):
        # Announced window starts 1.5s after launch+ramp and bench drains for 2.0s after window end.
        now = [100.0]
        wall_base = 1_700_000_000.0
        win_start_mono = 103.5
        win_end_mono = 113.5
        bench_exit_mono = 115.5
        start_ns = int((wall_base + win_start_mono) * 1e9)
        end_ns = int((wall_base + win_end_mono) * 1e9)
        recorded_times = []
        live_exit_roles_seen = []

        class AlignedBench:
            def __init__(self, pid, cmd_args, tail):
                self.pid = pid
                self.args = cmd_args
                self.returncode = None
                self._tail = tail
                self._announced = False

            def poll(self):
                return self.returncode

            def wait(self, timeout=None):
                if self.returncode is not None:
                    return self.returncode
                now[0] += timeout if timeout is not None else 1.0
                if not self._announced and now[0] >= 100.2:
                    self._announced = True
                    self._tail.append(
                        f"qualification window_start_unix_ns {start_ns} window_end_unix_ns {end_ns}\n".encode()
                    )
                if now[0] >= bench_exit_mono:
                    self.returncode = 0
                    self._tail.append((FULL_SAMPLE + "drained requests 1 max 0.300000 s\n").encode())
                    return 0
                raise script["subprocess"].TimeoutExpired(self.args, timeout)

        next_pid = [2000]

        @contextlib.contextmanager
        def fake_child(work_dir, cmd_args, *, collect_metrics=False, **settings):
            pid = next_pid[0]
            next_pid[0] += 1
            tail = script["BoundedTail"](collect_metrics=collect_metrics)
            if str(cmd_args[0]).endswith("sapflow-bench"):
                proc = AlignedBench(pid, cmd_args, tail)
            else:
                proc = types.SimpleNamespace(pid=pid, args=cmd_args, returncode=None, poll=lambda: None)
            yield proc, tail

        cpu = [0.0]

        def fake_sample_once(samples, pids, roles, live_roles_if_exited, bench_proc):
            recorded_times.append((now[0], bench_proc is not None and bench_proc.poll() is not None))
            live_exit_roles_seen.append(dict(live_roles_if_exited))
            cpu[0] += 0.2
            for pid, role in roles.items():
                script["record_sample"](samples, role, now[0], 1024, cpu[0])
            return now[0]

        fake_time = types.SimpleNamespace(
            monotonic=lambda: now[0],
            time_ns=lambda: int((wall_base + now[0]) * 1e9),
            sleep=lambda _dt: None,
        )
        with tempfile.TemporaryDirectory() as tmp:
            args = types.SimpleNamespace(
                smoke=True, listeners=None, seconds=10,
                sapflow=Path("/fake/sapflow"), bench=Path("/fake/sapflow-bench"),
            )
            with mock.patch.dict(
                script["run_size"].__globals__,
                {
                    "ports": lambda: [21000, 21001, 21002, 21003],
                    "child": fake_child,
                    "wait_for_ports": lambda *_a, **_kw: None,
                    "ready": lambda work_dir, *_a: work_dir / "root.crt",
                    "sample_once": fake_sample_once,
                    "time": fake_time,
                },
            ):
                result = script["run_size"](args, Path(tmp), "{\n\tadmin off\n\tskip_install_trust\n}\n", 3, 10, 2)

        self.assertTrue(result["sampling_window"]["aligned"])
        self.assertEqual(result["sampling_window"]["window_start_unix_ns"], start_ns)
        self.assertEqual(result["sampling_window"]["window_end_unix_ns"], end_ns)
        self.assertAlmostEqual(recorded_times[0][0], win_start_mono, places=2)
        self.assertAlmostEqual(recorded_times[-1][0], win_end_mono, places=2)
        self.assertTrue(all(not exited for _, exited in recorded_times))
        self.assertTrue(all(roles == {} for roles in live_exit_roles_seen))
        for role in script["ROLES"]:
            self.assertAlmostEqual(result["sampled_peaks"][role]["window_seconds"], 10.0, places=2)

        # Incomplete window coverage against an announced window fails closed.
        short_samples = {}
        script["record_sample"](short_samples, "origin", 10.0, 100, 1.0)
        script["record_sample"](short_samples, "origin", 12.0, 100, 1.5)
        with self.assertRaises(RuntimeError) as ctx:
            script["finalise_samples"](short_samples, ("origin",), expected_window=(10.0, 20.0))
        self.assertIn("window coverage incomplete", str(ctx.exception))

        # Shifted window coverage also fails closed even when duration matches.
        shifted = {}
        for step in range(11):
            script["record_sample"](shifted, "origin", 14.0 + step, 100, 1.0 + step * 0.2)
        with self.assertRaises(RuntimeError) as ctx:
            script["finalise_samples"](shifted, ("origin",), expected_window=(10.0, 20.0))
        self.assertIn("window coverage incomplete", str(ctx.exception))

        # Mismatched announced window duration in run_size fails closed.
        @contextlib.contextmanager
        def bad_window_child(work_dir, cmd_args, *, collect_metrics=False, **settings):
            pid = next_pid[0]
            next_pid[0] += 1
            tail = script["BoundedTail"](collect_metrics=collect_metrics)
            if str(cmd_args[0]).endswith("sapflow-bench"):
                tail.append(
                    f"qualification window_start_unix_ns {start_ns} window_end_unix_ns {start_ns + 5_000_000_000}\n".encode()
                )
            proc = types.SimpleNamespace(pid=pid, args=cmd_args, returncode=None, poll=lambda: None, wait=lambda timeout=None: 0)
            yield proc, tail

        with tempfile.TemporaryDirectory() as tmp:
            args = types.SimpleNamespace(
                smoke=True, listeners=None, seconds=10,
                sapflow=Path("/fake/sapflow"), bench=Path("/fake/sapflow-bench"),
            )
            with mock.patch.dict(
                script["run_size"].__globals__,
                {
                    "ports": lambda: [21000, 21001, 21002, 21003],
                    "child": bad_window_child,
                    "wait_for_ports": lambda *_a, **_kw: None,
                    "ready": lambda work_dir, *_a: work_dir / "root.crt",
                    "time": fake_time,
                },
            ):
                with self.assertRaises(ValueError) as ctx:
                    script["run_size"](args, Path(tmp), "{\n\tadmin off\n\tskip_install_trust\n}\n", 3, 10, 2)
        self.assertIn("does not match planned", str(ctx.exception))

    def test_bounded_metrics_extraction_survives_noise_and_error_flood(self):
        tail = script["BoundedTail"](limit=1024, collect_metrics=True)
        start_ns, end_ns = 1_700_000_010_000_000_000, 1_700_000_020_000_000_000
        # Split window announcement across chunks, then flood with noise and a huge newline-free line.
        tail.append(f"qualification window_start_unix_ns {start_ns} ".encode())
        tail.append(f"window_end_unix_ns {end_ns}\n".encode())
        tail.append(b"noise line\n" * 4000)
        tail.append(b"Z" * 10000 + b"\n")
        lines = (FULL_SAMPLE + "drained requests 1 max 0.200000 s\n").splitlines()
        tail.append(("\n".join(lines[:5]) + "\n").encode())
        for index in range(300):
            tail.append(f"  error err-{index}: 1\n".encode())
        # Omit trailing newline on final metric line to verify EOF pending-line capture.
        tail.append("\n".join(lines[5:]).encode())

        self.assertEqual(len(tail), 1024)
        self.assertEqual(tail.window_bounds(), (start_ns, end_ns))
        extracted = tail.metrics_text()
        parsed = script["report"](extracted, 3, 10, 2)
        self.assertTrue(parsed["passed"])
        self.assertTrue(parsed["reach_latency_verdict"]["passed"])
        self.assertEqual(parsed["drained_requests"], 1)
        self.assertEqual(len(parsed["error_kinds"]), script["ERROR_LINES_LIMIT"])

        # Metric-line overflow and ambiguous/malformed window announcements fail closed.
        overflow = script["BoundedTail"](limit=512, collect_metrics=True)
        for _ in range(script["METRIC_LINES_LIMIT"] + 1):
            overflow.append(b"viewers 3  measured 10 s after a 2 s ramp\n")
        with self.assertRaises(ValueError):
            overflow.metrics_text()

        dup_win = script["BoundedTail"](limit=512, collect_metrics=True)
        marker = f"qualification window_start_unix_ns {start_ns} window_end_unix_ns {end_ns}\n".encode()
        dup_win.append(marker + marker)
        with self.assertRaises(ValueError):
            dup_win.window_bounds()

        bad_win = script["BoundedTail"](limit=512, collect_metrics=True)
        bad_win.append(b"qualification window_start_unix_ns bad window_end_unix_ns 1\n")
        with self.assertRaises(ValueError):
            bad_win.window_bounds()


if __name__ == "__main__":
    unittest.main()
