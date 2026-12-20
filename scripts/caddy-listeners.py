#!/usr/bin/env python3
"""Exercise 250, 750 and 1,000 full LL-HLS listeners behind native Caddy on loopback.

Build with cargo build --release -p sapflow -p sapflow-bench. Run this script
with caddy and ffmpeg (libx264, AAC) on PATH. --smoke uses three listeners.
A gap means no advancing part was delivered for over five seconds, including
the window edges. There is no player, decoding or physical network here.
Server, proxy, generated RTMP publisher and clients share one machine.
Extra single-size runs at 875, 1125 and 1250 locate saturation either
side of the standard audiences with the same workload and thresholds.
"""
import argparse
import contextlib
import hashlib
import http.client
import json
import math
import os
from pathlib import Path
import re
import resource
import signal
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parents[1]
HOST = "127.0.0.1"
SIZES = (250, 750, 1000)
DIAGNOSTIC_SIZES = (875, 1125, 1250)
STREAM = "/live/event-listeners"
ROLES = ("origin", "proxy", "publisher", "listeners")
MIN_NOFILE = 4096
TAIL_LIMIT = 32768
SAMPLE_INTERVAL = 1.0
METRIC_LINE_LIMIT = 512
METRIC_LINES_LIMIT = 64
ERROR_LINES_LIMIT = 64
METRIC_PREFIXES = (
    "qualification ",
    "progress ",
    "viewers ",
    "collection ",
    "excluded ",
    "drained ",
    "requests ",
    "responses ",
    "playlist ",
    "segment ",
    "part fan-out ",
)
STRONGER_THRESHOLDS = {
    "min_part_reach_ratio": 0.95,
    "max_gap_ms": 2000.0,
    "playlist_p95_ms": 500.0,
    "playlist_p99_ms": 1000.0,
    "segment_p95_ms": 1000.0,
    "segment_p99_ms": 2000.0,
    "playlist_update_fanout_p95_ms": 1000.0,
    "part_fanout_p95_ms": 1000.0,
    "min_advancing_parts_per_listener_per_s": 0.5,
    "min_observed_parts_per_s": 0.5,
    "max_drain_s": 2.0,
    "min_playlist_samples": 3,
    "min_segment_samples": 3,
    "min_playlist_update_fanout_per_s": 0.5,
    "min_part_fanout_per_s": 0.5,
    "min_part_fanout_completeness": 0.85,
}
PROXY_DIAGNOSTICS = (
    "can't assign requested address",
    "cannot assign requested address",
    "connection reset",
    "too many open files",
    "i/o timeout",
    "eof",
    "connection refused",
    "broken pipe",
)
_CPU_SECONDS_RE = re.compile(r"^\d+(?:\.\d+)?$")
_WINDOW_MARKER_RE = re.compile(
    r"^qualification window_start_unix_ns (\d+) window_end_unix_ns (\d+)$"
)


class BoundedTail:
    """Thread-safe bounded byte buffer with UTF-8 decoding and optional metric capture."""

    def __init__(self, limit=TAIL_LIMIT, *, collect_metrics=False):
        if limit < 1:
            raise ValueError("tail limit must be positive")
        self._limit = limit
        self._lock = threading.Lock()
        self._buf = bytearray()
        self._truncated = False
        self._collect_metrics = collect_metrics
        self._pending = bytearray()
        self._discard_line = False
        self._metric_lines = []
        self._error_lines = []
        self._dropped_error_lines = 0
        self._metrics_overflow = False
        self._window_markers = []

    def _ingest_line(self, raw):
        line = raw.rstrip(b"\r").decode("utf-8", errors="replace")
        if line.startswith("qualification window_start_unix_ns "):
            if len(self._window_markers) < 2:
                match = _WINDOW_MARKER_RE.fullmatch(line)
                self._window_markers.append(
                    (int(match[1]), int(match[2])) if match else None
                )
        if line.startswith("  error "):
            if len(self._error_lines) < ERROR_LINES_LIMIT:
                self._error_lines.append(line)
            else:
                self._dropped_error_lines += 1
        elif line.startswith(METRIC_PREFIXES):
            if len(self._metric_lines) < METRIC_LINES_LIMIT:
                self._metric_lines.append(line)
            else:
                self._metrics_overflow = True

    def _feed_metrics(self, chunk):
        start = 0
        end = len(chunk)
        while start < end:
            nl = chunk.find(b"\n", start)
            if nl == -1:
                part = chunk[start:]
                if not self._discard_line:
                    if len(self._pending) + len(part) > METRIC_LINE_LIMIT:
                        self._pending.clear()
                        self._discard_line = True
                    else:
                        self._pending.extend(part)
                return
            part = chunk[start:nl]
            if self._discard_line:
                self._discard_line = False
            elif len(self._pending) + len(part) <= METRIC_LINE_LIMIT:
                self._pending.extend(part)
                self._ingest_line(bytes(self._pending))
                self._pending.clear()
            else:
                self._pending.clear()
            start = nl + 1

    def append(self, chunk):
        if not chunk:
            return
        with self._lock:
            if len(chunk) >= self._limit:
                if self._buf or len(chunk) > self._limit:
                    self._truncated = True
                self._buf[:] = chunk[-self._limit:]
            else:
                self._buf.extend(chunk)
                overflow = len(self._buf) - self._limit
                if overflow > 0:
                    del self._buf[:overflow]
                    self._truncated = True
            if self._collect_metrics:
                self._feed_metrics(chunk)

    def metrics_text(self):
        with self._lock:
            if not self._collect_metrics:
                collect = False
            else:
                collect = True
                if self._metrics_overflow:
                    raise ValueError("metric output exceeded bound")
                lines = list(self._metric_lines)
                errors = list(self._error_lines)
                if not self._discard_line and self._pending:
                    tail_line = bytes(self._pending).rstrip(b"\r").decode("utf-8", errors="replace")
                    if tail_line.startswith("  error "):
                        if len(errors) < ERROR_LINES_LIMIT:
                            errors.append(tail_line)
                    elif tail_line.startswith(METRIC_PREFIXES):
                        if len(lines) >= METRIC_LINES_LIMIT:
                            raise ValueError("metric output exceeded bound")
                        lines.append(tail_line)
        if not collect:
            return self.decode()
        combined = lines + errors
        return ("\n".join(combined) + "\n") if combined else ""

    def window_bounds(self):
        with self._lock:
            if not self._collect_metrics:
                collect = False
            else:
                collect = True
                markers = list(self._window_markers)
                if not self._discard_line and self._pending:
                    tail_line = bytes(self._pending).rstrip(b"\r").decode("utf-8", errors="replace")
                    if tail_line.startswith("qualification window_start_unix_ns "):
                        match = _WINDOW_MARKER_RE.fullmatch(tail_line)
                        markers.append((int(match[1]), int(match[2])) if match else None)
        if not collect:
            return parse_window_marker_text(self.decode())
        if not markers:
            return None
        if len(markers) > 1:
            raise ValueError("ambiguous report line for window_start_unix_ns")
        if markers[0] is None:
            raise ValueError("malformed window announcement")
        return markers[0]

    def snapshot(self, limit=None):
        if limit is not None and limit < 0:
            raise ValueError("snapshot limit must not be negative")
        with self._lock:
            if limit == 0:
                return b"", bool(self._buf) or self._truncated
            if limit is None:
                return bytes(self._buf), self._truncated
            data = bytes(self._buf[-limit:])
            truncated = self._truncated or len(self._buf) > limit
            return data, truncated

    def decode(self, limit=None):
        data, truncated = self.snapshot(limit)
        if truncated:
            # Skip up to three orphaned UTF-8 continuation bytes after a cut boundary.
            skip = 0
            max_skip = min(3, len(data))
            while skip < max_skip and (data[skip] & 0xC0) == 0x80:
                skip += 1
            data = data[skip:]
        return data.decode("utf-8", errors="replace")

    def __len__(self):
        with self._lock:
            return len(self._buf)

    def __bytes__(self):
        return self.snapshot()[0]

    def __getitem__(self, item):
        with self._lock:
            return bytes(self._buf[item]) if isinstance(item, slice) else self._buf[item]

    def endswith(self, suffix):
        return self.snapshot()[0].endswith(suffix)


def proxy_diagnostics(tail):
    text = (
        tail.decode().lower()
        if isinstance(tail, BoundedTail)
        else bytes(tail).decode("utf-8", errors="replace").lower()
    )
    return [label for label in PROXY_DIAGNOSTICS if label in text]


def parse_non_negative_float(text, label):
    try:
        value = float(text)
    except ValueError:
        raise ValueError(f"invalid {label}: {text!r}") from None
    if not math.isfinite(value) or value < 0:
        raise ValueError(f"invalid {label}: {text!r}")
    return value


def parse_window_marker_text(text):
    text = text.replace("\r\n", "\n")
    found = []
    for line in text.splitlines():
        if line.startswith("qualification window_start_unix_ns "):
            match = _WINDOW_MARKER_RE.fullmatch(line)
            if not match:
                raise ValueError("malformed window announcement")
            found.append((int(match[1]), int(match[2])))
    if len(found) > 1:
        raise ValueError("ambiguous report line for window_start_unix_ns")
    return found[0] if found else None


def wall_time_s():
    return time.time_ns() / 1e9 if hasattr(time, "time_ns") else time.time()


def evaluate_reach_latency(*, delivery_passed, listeners, observed_parts, mean_part_reach,
                           max_gap_ms, playlist_ms, segment_ms,
                           playlist_update_fanout_ms, part_fanout_ms,
                           seconds=None, advancing_parts=None,
                           drained_requests=None, max_drain_s=None,
                           thresholds=STRONGER_THRESHOLDS):
    """Evaluate a stronger reach and latency verdict with explicit missing telemetry."""
    limits = {**STRONGER_THRESHOLDS, **thresholds}
    missing = []
    failed = []
    if not delivery_passed:
        failed.append("delivery_passed")

    if observed_parts > 0 and listeners > 0:
        part_reach_ratio = mean_part_reach / listeners
        if part_reach_ratio < limits["min_part_reach_ratio"]:
            failed.append("min_part_reach_ratio")
    else:
        part_reach_ratio = None
        missing.append("part_reach_ratio")

    advancing_cadence = None
    if advancing_parts is not None and seconds is not None and listeners > 0 and seconds > 0:
        advancing_cadence = advancing_parts / (listeners * seconds)
        if advancing_cadence < limits["min_advancing_parts_per_listener_per_s"]:
            failed.append("min_advancing_parts_per_listener_per_s")

    observed_cadence = None
    if observed_parts > 0 and seconds is not None and seconds > 0:
        observed_cadence = observed_parts / seconds
        if observed_cadence < limits["min_observed_parts_per_s"]:
            failed.append("min_observed_parts_per_s")

    if max_gap_ms > limits["max_gap_ms"]:
        failed.append("max_gap_ms")

    if max_drain_s is not None and max_drain_s > limits["max_drain_s"]:
        failed.append("max_drain_s")

    if playlist_ms is None:
        missing.append("playlist_ms")
    else:
        if playlist_ms["samples"] < limits["min_playlist_samples"]:
            failed.append("min_playlist_samples")
        if playlist_ms["p95"] > limits["playlist_p95_ms"]:
            failed.append("playlist_p95_ms")
        if playlist_ms["p99"] > limits["playlist_p99_ms"]:
            failed.append("playlist_p99_ms")

    if segment_ms is None:
        missing.append("segment_ms")
    else:
        if segment_ms["samples"] < limits["min_segment_samples"]:
            failed.append("min_segment_samples")
        if segment_ms["p95"] > limits["segment_p95_ms"]:
            failed.append("segment_p95_ms")
        if segment_ms["p99"] > limits["segment_p99_ms"]:
            failed.append("segment_p99_ms")

    if playlist_update_fanout_ms is None:
        missing.append("playlist_update_fanout_ms")
    else:
        if seconds is not None and seconds > 0:
            floor = max(2, math.ceil(seconds * limits["min_playlist_update_fanout_per_s"]))
            if playlist_update_fanout_ms["samples"] < floor:
                failed.append("min_playlist_update_fanout_samples")
        if playlist_update_fanout_ms["p95"] > limits["playlist_update_fanout_p95_ms"]:
            failed.append("playlist_update_fanout_p95_ms")

    part_fanout_completeness = None
    if part_fanout_ms is None:
        missing.append("part_fanout_ms")
    else:
        if seconds is not None and seconds > 0:
            floor = max(2, math.ceil(seconds * limits["min_part_fanout_per_s"]))
            if part_fanout_ms["samples"] < floor:
                failed.append("min_part_fanout_samples")
        if observed_parts > 0:
            part_fanout_completeness = part_fanout_ms["samples"] / observed_parts
            if part_fanout_completeness < limits["min_part_fanout_completeness"]:
                failed.append("min_part_fanout_completeness")
        if part_fanout_ms["p95"] > limits["part_fanout_p95_ms"]:
            failed.append("part_fanout_p95_ms")

    passed = not failed and not missing
    if passed:
        status = "pass"
    elif failed:
        status = "fail"
    else:
        status = "incomplete"

    return dict(
        passed=passed,
        status=status,
        telemetry_complete=not missing,
        missing_telemetry=missing,
        failed_checks=failed,
        metrics=dict(
            part_reach_ratio=round(part_reach_ratio, 6) if part_reach_ratio is not None else None,
            advancing_parts_per_listener_per_s=(
                round(advancing_cadence, 6) if advancing_cadence is not None else None
            ),
            observed_parts_per_s=(
                round(observed_cadence, 6) if observed_cadence is not None else None
            ),
            max_gap_ms=max_gap_ms,
            drained_requests=drained_requests,
            max_drain_s=max_drain_s,
            playlist_samples=playlist_ms["samples"] if playlist_ms is not None else 0,
            playlist_p95_ms=playlist_ms["p95"] if playlist_ms is not None else None,
            playlist_p99_ms=playlist_ms["p99"] if playlist_ms is not None else None,
            segment_samples=segment_ms["samples"] if segment_ms is not None else 0,
            segment_p95_ms=segment_ms["p95"] if segment_ms is not None else None,
            segment_p99_ms=segment_ms["p99"] if segment_ms is not None else None,
            playlist_update_fanout_samples=(
                playlist_update_fanout_ms["samples"] if playlist_update_fanout_ms is not None else 0
            ),
            playlist_update_fanout_p95_ms=(
                playlist_update_fanout_ms["p95"] if playlist_update_fanout_ms is not None else None
            ),
            part_fanout_samples=part_fanout_ms["samples"] if part_fanout_ms is not None else 0,
            part_fanout_completeness=(
                round(part_fanout_completeness, 6) if part_fanout_completeness is not None else None
            ),
            part_fanout_p95_ms=part_fanout_ms["p95"] if part_fanout_ms is not None else None,
        ),
        thresholds=dict(limits),
    )


def report(text, listeners, seconds, ramp):
    """Reject missing evidence and a different workload, including an old client."""
    if listeners < 1 or seconds < 1 or ramp < 0:
        raise ValueError("workload parameters must be positive (ramp non-negative)")
    text = text.replace("\r\n", "\n")

    def fields(pattern):
        found = re.findall(f"^{pattern}$", text, re.M)
        if len(found) != 1:
            raise ValueError(f"missing or ambiguous report line for {pattern.split()[0]}")
        return found[0]

    def optional_fields(pattern, label):
        found = re.findall(f"^{pattern}$", text, re.M)
        if len(found) > 1:
            raise ValueError(f"ambiguous report line for {label}")
        return found[0] if found else None

    fields(f"viewers {listeners}  measured {seconds} s after a {ramp} s ramp")
    active, parts, stalled, gap = fields(
        rf"progress listeners (\d+)/{listeners} advancing_parts (\d+) listeners_over_5s (\d+) max_gap_ms ([\d.]+)")
    requests, errors = fields(r"requests (\d+)  errors (\d+)  received [\d.]+ MB")
    _, excluded = fields(r"excluded requests (\d+)  errors (\d+)")
    drain_row = optional_fields(r"drained requests (\d+) max (\S+) s", "drained requests")
    if drain_row is None:
        drained_requests, max_drain_s = None, None
    else:
        drained_requests = int(drain_row[0])
        max_drain_s = parse_non_negative_float(drain_row[1], "max_drain_s")
        if drained_requests == 0 and max_drain_s > 0:
            raise ValueError("drained requests is zero with positive max_drain_s")
    received, qual_pl_samples, qual_seg_samples, observed, reach = fields(
        r"qualification received_bytes (\d+) playlist_samples (\d+) segment_samples (\d+) observed_parts (\d+) mean_part_reach ([\d.]+)")
    protocol, connections = fields(r"responses (.+)  connections (\d+) \([\d.]+ per viewer\)")

    def latency(kind):
        count, p50, p95, p99, maximum = fields(
            kind + r"\s+n=(\d+)\s+p50 (\S+) ms  p95 (\S+) ms  p99 (\S+) ms  max (\S+) ms")
        if int(count) == 0:
            return None
        return dict(
            samples=int(count),
            p50=parse_non_negative_float(p50, f"{kind} p50"),
            p95=parse_non_negative_float(p95, f"{kind} p95"),
            p99=parse_non_negative_float(p99, f"{kind} p99"),
            maximum=parse_non_negative_float(maximum, f"{kind} max"),
        )

    playlist, segment = latency("playlist"), latency("segment")
    if playlist is not None and playlist["samples"] != int(qual_pl_samples):
        raise ValueError("playlist sample count does not match qualification")
    if segment is not None and segment["samples"] != int(qual_seg_samples):
        raise ValueError("segment sample count does not match qualification")

    playlist_fanout_row = optional_fields(
        r"playlist update fan-out \(first to last viewer\) updates=(\d+)\s+p50 (\S+) ms  p95 (\S+) ms  max (\S+) ms",
        "playlist update fan-out",
    )
    if playlist_fanout_row is None or int(playlist_fanout_row[0]) == 0:
        playlist_update_fanout = None
    else:
        updates, p50, p95, maximum = playlist_fanout_row
        playlist_update_fanout = dict(
            samples=int(updates),
            p50=parse_non_negative_float(p50, "playlist update fan-out p50"),
            p95=parse_non_negative_float(p95, "playlist update fan-out p95"),
            maximum=parse_non_negative_float(maximum, "playlist update fan-out max"),
        )

    part_fanout_row = optional_fields(
        r"part fan-out \(first to last viewer\) parts=(\d+) reach ([\d.]+)/(\d+)\s+p50 (\S+) ms  p95 (\S+) ms  max (\S+) ms",
        "part fan-out",
    )
    if part_fanout_row is None:
        part_fanout = None
    else:
        fanout_parts, fanout_reach, fanout_listeners, p50, p95, maximum = part_fanout_row
        if int(fanout_listeners) != listeners:
            raise ValueError(
                f"part fan-out viewer denominator {fanout_listeners} does not match {listeners}"
            )
        if int(fanout_parts) == 0:
            part_fanout = None
        else:
            fanout_reach_val = parse_non_negative_float(fanout_reach, "part fan-out reach")
            if fanout_reach_val <= 0 or fanout_reach_val > listeners:
                raise ValueError(
                    f"part fan-out reach {fanout_reach_val} out of range for {listeners} listeners"
                )
            part_fanout = dict(
                samples=int(fanout_parts),
                reach=fanout_reach_val,
                listeners=int(fanout_listeners),
                p50=parse_non_negative_float(p50, "part fan-out p50"),
                p95=parse_non_negative_float(p95, "part fan-out p95"),
                maximum=parse_non_negative_float(maximum, "part fan-out max"),
            )

    gap_ms = parse_non_negative_float(gap, "max_gap_ms")
    mean_reach = parse_non_negative_float(reach, "mean_part_reach")
    observed_parts = int(observed)
    passed = (int(active) == listeners and int(stalled) == 0 and gap_ms <= 5000
              and int(parts) >= listeners and observed_parts > 0 and int(received) > 0
              and int(errors) == int(excluded) == 0 and int(requests) > 0
              and protocol == f"HTTP/2 {requests}" and int(connections) >= listeners
              and playlist is not None and segment is not None)
    verdict = evaluate_reach_latency(
        delivery_passed=passed,
        listeners=listeners,
        observed_parts=observed_parts,
        mean_part_reach=mean_reach,
        max_gap_ms=gap_ms,
        playlist_ms=playlist,
        segment_ms=segment,
        playlist_update_fanout_ms=playlist_update_fanout,
        part_fanout_ms=part_fanout,
        seconds=seconds,
        advancing_parts=int(parts),
        drained_requests=drained_requests,
        max_drain_s=max_drain_s,
    )
    failures = {name: int(n) for name, n in re.findall(r"^  error (.+): (\d+)$", text, re.M)}
    return dict(
        passed=passed,
        reach_latency_verdict=verdict,
        error_kinds=failures,
        listeners=listeners,
        active=int(active),
        seconds=seconds,
        ramp_s=ramp,
        advancing_parts=int(parts),
        listeners_over_5s=int(stalled),
        max_gap_ms=gap_ms,
        requests=int(requests),
        errors=int(errors),
        ramp_errors=int(excluded),
        drained_requests=drained_requests,
        max_drain_s=max_drain_s,
        received_bytes=int(received),
        responses=protocol,
        connections=int(connections),
        observed_parts=observed_parts,
        mean_part_reach=mean_reach,
        playlist_ms=playlist,
        segment_ms=segment,
        playlist_update_fanout_ms=playlist_update_fanout,
        part_fanout_ms=part_fanout,
    )


def ports():
    with contextlib.ExitStack() as stack:
        result = []
        for kind in (socket.SOCK_STREAM,) * 3 + (socket.SOCK_DGRAM,):
            sock = stack.enter_context(socket.socket(socket.AF_INET, kind))
            sock.bind((HOST, 0))
            result.append(sock.getsockname()[1])
        return result


@contextlib.contextmanager
def child(work, args, *, collect_metrics=False, **settings):
    # Isolate Caddy storage and ignore any real publishing, recording or callback settings.
    env = dict(PATH=os.environ["PATH"], HOME=str(work), TMPDIR=str(work),
               XDG_DATA_HOME=str(work / "data"), XDG_CONFIG_HOME=str(work / "config"),
               **settings)
    proc = subprocess.Popen(args, cwd=work, env=env, stdin=subprocess.DEVNULL,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    tail = BoundedTail(TAIL_LIMIT, collect_metrics=collect_metrics)

    def drain():
        with proc.stdout:
            while chunk := proc.stdout.read1(8192):
                tail.append(chunk)

    reader = threading.Thread(target=drain, daemon=True)
    reader.start()
    try:
        yield proc, tail
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=4)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
        reader.join(timeout=2)


def alive(processes):
    for proc, tail in processes:
        if proc.poll() is not None:
            raise RuntimeError(f"{Path(proc.args[0]).name} exited {proc.returncode}: "
                               + tail.decode(1000))


def wait_for_ports(host, target_ports, processes, *, timeout=10,
                   connect=socket.create_connection, clock=time.monotonic, sleep=time.sleep):
    """Wait until every required TCP listener accepts connections."""
    remaining = list(target_ports)
    deadline = clock() + timeout
    while remaining:
        alive(processes)
        still_waiting = []
        for port in remaining:
            try:
                with contextlib.closing(connect((host, port), timeout=1)):
                    pass
            except OSError:
                still_waiting.append(port)
        remaining = still_waiting
        if remaining:
            if clock() >= deadline:
                raise RuntimeError(
                    "server did not start on ports " + ", ".join(map(str, remaining))
                ) from None
            sleep(0.1)


def ready(work, port, processes):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        alive(processes)
        for ca in work.rglob("root.crt"):
            try:
                context = ssl.create_default_context(cafile=str(ca))
                with contextlib.closing(http.client.HTTPSConnection(
                        HOST, port, timeout=1, context=context)) as conn:
                    conn.request("GET", "/live-hls" + STREAM + "/index.m3u8")
                    response = conn.getresponse()
                    if response.status == 200 and response.read(8192).startswith(b"#EXTM3U"):
                        return ca
            except (OSError, http.client.HTTPException):
                pass
        time.sleep(0.2)
    raise RuntimeError("no verified TLS playlist within 20 seconds")


def parse_cpu_time(text):
    """Parse cumulative process CPU time from ps (`[[dd-]hh:]mm:ss[.ff]`)."""
    value = text.strip()
    if not value:
        raise ValueError(f"invalid process CPU time: {text!r}")
    days_part, has_days, clock = value.partition("-")
    if has_days:
        if not days_part.isdigit():
            raise ValueError(f"invalid process CPU time: {text!r}")
        days = int(days_part)
        clock_parts = clock.split(":")
        if len(clock_parts) != 3:
            raise ValueError(f"invalid process CPU time: {text!r}")
    else:
        days = 0
        clock_parts = value.split(":")
        if len(clock_parts) not in (2, 3):
            raise ValueError(f"invalid process CPU time: {text!r}")
    if any(not part.isdigit() for part in clock_parts[:-1]):
        raise ValueError(f"invalid process CPU time: {text!r}")
    if not _CPU_SECONDS_RE.match(clock_parts[-1]):
        raise ValueError(f"invalid process CPU time: {text!r}")
    total = float(days * 86400)
    seconds = 0.0
    for part in clock_parts[:-1]:
        seconds = seconds * 60.0 + int(part)
    total += seconds * 60.0 + float(clock_parts[-1])
    if not math.isfinite(total) or total < 0:
        raise ValueError(f"invalid process CPU time: {text!r}")
    return total


def parse_proc_stat(text, clock_ticks):
    """Return CPU seconds (utime + stime) from /proc/<pid>/stat, or None for zombie/dead."""
    end = text.rfind(")")
    if end < 0:
        raise ValueError("unexpected /proc stat sample: missing command name")
    rest = text[end + 1:].split()
    if len(rest) < 13:
        raise ValueError("unexpected /proc stat sample: too few fields")
    if rest[0] in ("Z", "X", "x"):
        return None
    try:
        ticks = int(rest[11]) + int(rest[12])
    except ValueError:
        raise ValueError("unexpected /proc stat sample: non-integer CPU ticks") from None
    if ticks < 0 or clock_ticks <= 0:
        raise ValueError("unexpected /proc stat sample: invalid CPU ticks")
    return ticks / clock_ticks


def parse_proc_rss_kib(text):
    """Return VmRSS in KiB from /proc/<pid>/status, or None when absent."""
    for line in text.splitlines():
        stripped = line.strip()
        if not stripped or not stripped.startswith("VmRSS:"):
            continue
        fields = stripped.split()
        if len(fields) != 3 or fields[2] != "kB":
            raise ValueError(f"unexpected VmRSS line: {line!r}")
        rss_kib = int(fields[1])
        if rss_kib < 0:
            raise ValueError(f"negative VmRSS sample: {rss_kib}")
        return rss_kib
    return None


def read_proc_samples(pids, *, root="/proc", clock_ticks=None):
    if clock_ticks is None:
        clock_ticks = os.sysconf("SC_CLK_TCK")
    rows = []
    for pid in pids:
        base = Path(root) / str(pid)
        try:
            stat = (base / "stat").read_text()
            status = (base / "status").read_text()
        except (FileNotFoundError, ProcessLookupError):
            continue
        cpu_s = parse_proc_stat(stat, clock_ticks)
        rss_kib = parse_proc_rss_kib(status)
        if cpu_s is not None and rss_kib is not None:
            rows.append((pid, rss_kib, cpu_s))
    return rows


def record_sample(samples, role, timestamp, rss_kib, cpu_s):
    if not math.isfinite(timestamp) or not math.isfinite(cpu_s) or cpu_s < 0:
        raise ValueError(f"invalid resource sample for {role}")
    if rss_kib < 0:
        raise ValueError(f"negative RSS sample for {role}: {rss_kib}")
    entry = samples.get(role)
    if entry is None:
        samples[role] = dict(
            first_t=timestamp,
            last_t=timestamp,
            first_cpu_s=cpu_s,
            last_cpu_s=cpu_s,
            peak_rss_kib=rss_kib,
            peak_cpu_pct=0.0,
            samples=1,
        )
        return
    dt = timestamp - entry["last_t"]
    if dt <= 0:
        raise ValueError(f"non-advancing sample timestamp for {role}")
    dc = cpu_s - entry["last_cpu_s"]
    if dc < -1e-6:
        raise ValueError(f"decreasing process CPU time for {role}")
    dc = max(0.0, dc)
    interval_cpu_pct = 100.0 * dc / dt
    entry["last_t"] = timestamp
    entry["last_cpu_s"] = cpu_s
    entry["peak_rss_kib"] = max(entry["peak_rss_kib"], rss_kib)
    entry["peak_cpu_pct"] = max(entry["peak_cpu_pct"], interval_cpu_pct)
    entry["samples"] += 1


def observe(samples, roles, output, timestamp):
    """Record one timestamped `ps -o pid=,rss=,time=` snapshot, guarding blank lines."""
    if not math.isfinite(timestamp):
        raise ValueError("sample timestamp must be finite")
    matched = 0
    for line in output.splitlines():
        stripped = line.strip()
        if not stripped:
            continue
        fields = stripped.split()
        if len(fields) != 3:
            raise ValueError(f"unexpected process sample line: {line!r}")
        pid = int(fields[0])
        if pid not in roles:
            continue
        rss_kib = int(fields[1])
        cpu_s = parse_cpu_time(fields[2])
        record_sample(samples, roles[pid], timestamp, rss_kib, cpu_s)
        matched += 1
    return matched


def finalise_samples(samples, expected_roles=ROLES, *,
                     expected_window=None, sample_interval=SAMPLE_INTERVAL):
    """Summarise window-delta CPU and peak RSS/CPU metrics; fail closed on missing samples."""
    if not expected_roles:
        raise ValueError("expected_roles must not be empty")
    win_bounds = None
    if expected_window is not None:
        win_start, win_end = expected_window
        expected_s = win_end - win_start
        if expected_s <= 0:
            raise ValueError("expected_window must have positive duration")
        tol = max(2.0, expected_s * 0.15)
        win_bounds = (
            win_start,
            win_end,
            expected_s,
            tol,
            max(1.0, expected_s - tol),
            expected_s + tol,
            max(2, int(expected_s / sample_interval * 0.5)),
        )
    peaks = {}
    missing = []
    insufficient = []
    incomplete = []
    for role in expected_roles:
        entry = samples.get(role)
        if entry is None or entry["samples"] == 0:
            missing.append(role)
            continue
        window_s = entry["last_t"] - entry["first_t"]
        if entry["samples"] < 2 or window_s <= 0:
            insufficient.append(role)
            continue
        if win_bounds is not None:
            win_start, win_end, expected_s, tol, min_win_s, max_win_s, min_samples = win_bounds
            if (entry["samples"] < min_samples
                    or not (min_win_s <= window_s <= max_win_s)
                    or abs(entry["first_t"] - win_start) > tol
                    or abs(entry["last_t"] - win_end) > tol):
                incomplete.append(
                    f"{role} ({entry['samples']} samples over {window_s:.1f}s vs {expected_s:.1f}s)"
                )
                continue
        cpu_s = max(0.0, entry["last_cpu_s"] - entry["first_cpu_s"])
        window_cpu_pct = 100.0 * cpu_s / window_s
        peaks[role] = dict(
            rss_kib=entry["peak_rss_kib"],
            cpu_pct=round(window_cpu_pct, 2),
            peak_cpu_pct=round(entry["peak_cpu_pct"], 2),
            cpu_seconds=round(cpu_s, 3),
            window_seconds=round(window_s, 3),
            samples=entry["samples"],
        )
    if missing or insufficient or incomplete:
        reasons = []
        if missing:
            reasons.append("no samples for " + ", ".join(missing))
        if insufficient:
            reasons.append("fewer than two timed samples for " + ", ".join(insufficient))
        if incomplete:
            reasons.append("window coverage incomplete for " + ", ".join(incomplete))
        raise RuntimeError("resource sampling incomplete: " + "; ".join(reasons))
    return peaks


def sample_once(samples, pids, roles, live_roles_if_exited, bench_proc,
                *, platform=sys.platform, clock=time.monotonic, run_ps=subprocess.run):
    before = clock()
    if platform.startswith("linux"):
        rows = read_proc_samples(pids)
        after = clock()
        timestamp = (before + after) / 2
        active_roles = (
            live_roles_if_exited
            if (bench_proc is not None and bench_proc.poll() is not None)
            else roles
        )
        for pid, rss_kib, cpu_s in rows:
            if pid in active_roles:
                record_sample(samples, active_roles[pid], timestamp, rss_kib, cpu_s)
        return timestamp
    env = {"LC_ALL": "C"}
    if "PATH" in os.environ:
        env["PATH"] = os.environ["PATH"]
    result = run_ps(
        ["ps", "-o", "pid=,rss=,time=", "-p", ",".join(map(str, pids))],
        text=True, capture_output=True, timeout=3, env=env,
    )
    after = clock()
    timestamp = (before + after) / 2
    if result.returncode != 0 and result.stderr.strip():
        raise RuntimeError(f"ps failed ({result.returncode}): {result.stderr.strip()}")
    active_roles = (
        live_roles_if_exited
        if (bench_proc is not None and bench_proc.poll() is not None)
        else roles
    )
    observe(samples, active_roles, result.stdout, timestamp)
    return timestamp


def ensure_nofile_limit(minimum=MIN_NOFILE, *, getrlimit=resource.getrlimit,
                        setrlimit=resource.setrlimit):
    if minimum < 1:
        raise ValueError("minimum open-file limit must be positive")
    soft, hard = getrlimit(resource.RLIMIT_NOFILE)
    if soft == resource.RLIM_INFINITY or soft >= minimum:
        return soft
    if hard != resource.RLIM_INFINITY and hard < minimum:
        raise RuntimeError(f"hard open-file limit {hard} is below required {minimum}")
    try:
        setrlimit(resource.RLIMIT_NOFILE, (minimum, hard))
    except (OSError, ValueError) as error:
        raise RuntimeError(
            f"cannot raise open-file limit from {soft} to {minimum} (hard {hard}): {error}"
        ) from None
    actual_soft, actual_hard = getrlimit(resource.RLIMIT_NOFILE)
    if actual_soft != resource.RLIM_INFINITY and actual_soft < minimum:
        raise RuntimeError(
            f"open-file limit remained {actual_soft} (hard {actual_hard}), below required {minimum}"
        )
    return actual_soft


def run_size(args, work, caddyfile, size, seconds, ramp):
    """Run one isolated audience size with a fresh origin, proxy and publisher."""
    http, rtmp, https, srt = ports()
    config = work / "Caddyfile"
    config.write_text(caddyfile)
    with contextlib.ExitStack() as stack:
        processes = []

        def start(command, **env):
            processes.append(stack.enter_context(child(work, command, **env)))

        start([args.sapflow], SAPFLOW_OPEN_PUBLISH="1", SAPFLOW_HTTP_ADDR=f"{HOST}:{http}",
              SAPFLOW_RTMP_ADDR=f"{HOST}:{rtmp}", SAPFLOW_SRT_ADDR=f"{HOST}:{srt}")
        start(["caddy", "run", "--config", config], CADDY_HTTPS_PORT=str(https),
              CADDY_SITE=HOST, CADDY_PROTOCOLS="h1 h2", SAPFLOW_UPSTREAM=f"{HOST}:{http}",
              CADDY_SITE_EXTRA=f"bind {HOST}", CADDY_PROXY_EXTRA="")
        wait_for_ports(HOST, (http, rtmp), processes, timeout=10)
        duration = 30 + seconds + ramp + 35
        start(["ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error", "-re",
               "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30",
               "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
               "-c:v", "libx264", "-preset", "veryfast", "-tune", "zerolatency",
               "-g", "30", "-keyint_min", "30", "-sc_threshold", "0", "-b:v", "2500k",
               "-maxrate", "2500k", "-bufsize", "2500k", "-c:a", "aac", "-b:a", "128k",
               "-t", str(duration), "-f", "flv", f"rtmp://{HOST}:{rtmp}{STREAM}"])
        ca = ready(work, https, processes)
        url = f"https://{HOST}:{https}/live-hls{STREAM}/index.m3u8"
        with child(work, [args.bench, "--http2", "--ca", ca, "--url", url,
                          "--viewers", str(size), "--full", str(size),
                          "--secs", str(seconds), "--ramp", str(ramp)],
                   collect_metrics=True) as (proc, output):
            # Sample only the four processes we started. Align to announced
            # window timestamps when available and drop post-exit idle tails.
            samples = {}
            started = time.monotonic()
            deadline = started + seconds + ramp + 35
            next_sample = started + ramp
            server_roles = {
                processes[0][0].pid: "origin",
                processes[1][0].pid: "proxy",
                processes[2][0].pid: "publisher",
            }
            all_roles = {**server_roles, proc.pid: "listeners"}
            all_pids = list(all_roles)
            last_sample_t = None
            announced_window = None
            announced_unix_ns = None
            sampling_done = False

            def read_announced_window():
                marker = (
                    output.window_bounds()
                    if hasattr(output, "window_bounds")
                    else parse_window_marker_text(output.decode())
                )
                if marker is None:
                    return None
                start_ns, end_ns = marker
                duration_s = (end_ns - start_ns) / 1e9
                if abs(duration_s - seconds) > 0.05:
                    raise ValueError(
                        f"announced window {duration_s:.3f}s does not match planned {seconds}s"
                    )
                return start_ns, end_ns

            while proc.poll() is None:
                alive(processes)
                now = time.monotonic()
                if now >= deadline:
                    break
                if announced_window is None:
                    marker = read_announced_window()
                    if marker is not None:
                        start_ns, end_ns = marker
                        offset = now - wall_time_s()
                        win_start = start_ns / 1e9 + offset
                        win_end = end_ns / 1e9 + offset
                        announced_window = (win_start, win_end)
                        announced_unix_ns = (start_ns, end_ns)
                        if win_start > now:
                            samples.clear()
                            last_sample_t = None
                            next_sample = win_start
                        elif not samples:
                            next_sample = now
                        deadline = max(deadline, win_end + 35)
                if sampling_done:
                    wait_s = min(SAMPLE_INTERVAL, max(0.01, deadline - now))
                elif announced_window is not None:
                    _, win_end = announced_window
                    if now >= win_end:
                        if last_sample_t is None or (last_sample_t < win_end and now > last_sample_t):
                            last_sample_t = sample_once(samples, all_pids, all_roles, {}, proc)
                        sampling_done = True
                        continue
                    if now >= next_sample:
                        last_sample_t = sample_once(samples, all_pids, all_roles, {}, proc)
                        if last_sample_t >= win_end:
                            sampling_done = True
                        else:
                            next_sample = min(win_end, time.monotonic() + SAMPLE_INTERVAL)
                        continue
                    wait_s = min(SAMPLE_INTERVAL, next_sample - now, win_end - now, deadline - now)
                else:
                    if now >= next_sample:
                        last_sample_t = sample_once(samples, all_pids, all_roles, {}, proc)
                        next_sample = time.monotonic() + SAMPLE_INTERVAL
                        continue
                    poll_cap = 0.1 if not samples else SAMPLE_INTERVAL
                    wait_s = min(poll_cap, next_sample - now, deadline - now)
                try:
                    proc.wait(timeout=max(0.0, wait_s))
                except subprocess.TimeoutExpired:
                    pass
            status = proc.wait(timeout=1)
        alive(processes)
        if status:
            raise RuntimeError(f"viewer client exited {status}: " + output.decode(1000))
        if announced_window is None:
            read_announced_window()
        peaks = finalise_samples(samples, ROLES, expected_window=announced_window)
        metrics_text = output.metrics_text() if hasattr(output, "metrics_text") else output.decode()
        result = report(metrics_text, size, seconds, ramp)
        result["sampled_peaks"] = peaks
        result["sampling_window"] = (
            dict(
                aligned=True,
                window_start_unix_ns=announced_unix_ns[0],
                window_end_unix_ns=announced_unix_ns[1],
            )
            if announced_unix_ns is not None
            else dict(aligned=False)
        )
        if not result["passed"] or not result["reach_latency_verdict"]["passed"]:
            result["proxy_tail"] = proxy_diagnostics(processes[1][1])
        return result


def run(args, work):
    sizes, seconds, ramp = (
        ([3], 10, 2)
        if args.smoke
        else ([args.listeners] if args.listeners else SIZES, args.seconds, 10)
    )
    template = (ROOT / "scripts/behind-caddy.Caddyfile").read_text()
    if template.count("\tadmin off\n") != 1:
        raise ValueError("check Caddy template before starting the temporary CA")
    caddyfile = template.replace("\tadmin off\n", "\tadmin off\n\tskip_install_trust\n")
    passed = True
    for index, size in enumerate(sizes):
        run_work = work / f"run-{index}-{size}"
        run_work.mkdir()
        result = run_size(args, run_work, caddyfile, size, seconds, ramp)
        print(json.dumps(result, allow_nan=False), flush=True)
        passed &= bool(result["passed"] and result["reach_latency_verdict"]["passed"])
    return passed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--smoke", action="store_true")
    parser.add_argument("--listeners", type=int, choices=sorted(SIZES + DIAGNOSTIC_SIZES),
                        help="exercise just one audience for diagnosis")
    parser.add_argument("--seconds", type=int, default=60, help="10 to 120 measured seconds per audience")
    parser.add_argument("--sapflow", type=Path, default=ROOT / "target/release/sapflow")
    parser.add_argument("--bench", type=Path, default=ROOT / "target/release/sapflow-bench")
    args = parser.parse_args()
    if not 10 <= args.seconds <= 120:
        parser.error("--seconds must be 10 to 120")
    args.sapflow, args.bench = args.sapflow.resolve(strict=True), args.bench.resolve(strict=True)
    if not args.smoke:
        ensure_nofile_limit(MIN_NOFILE)

    def digest(path):
        with path.open("rb") as file:
            result = hashlib.sha256()
            while data := file.read(1024 * 1024):
                result.update(data)
            return result.hexdigest()

    print(json.dumps(dict(scope="shared-host loopback TLS HTTP/2 LL-HLS delivery only",
                          sapflow_sha256=digest(args.sapflow), bench_sha256=digest(args.bench),
                          workload="generated RTMP 720p30 H.264 2500k AAC 128k")),
          flush=True)
    with tempfile.TemporaryDirectory(prefix="sapflow-listeners-") as tmp:
        return 0 if run(args, Path(tmp).resolve()) else 1


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    try:
        raise SystemExit(main())
    except (OSError, RuntimeError, ValueError, subprocess.TimeoutExpired) as error:
        raise SystemExit(f"listener check failed: {error}") from None
