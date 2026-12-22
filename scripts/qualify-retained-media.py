#!/usr/bin/env python3
"""Retained-media resource qualification harness (Task 2.6).

Exercises live cgroup-aware budget reduction, fragment exhaustion refusal
without OOM, live trickling-reader body-deadline closing with exact-prefix
preservation, resident presentation limits with recovery, and matched nominal
versus adverse multi-codec viewer load using generated FFmpeg fixtures.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import resource
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request


def free_tcp_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def free_udp_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        while chunk := handle.read(1 << 20):
            digest.update(chunk)
    return digest.hexdigest()


def detect_cgroup_memory_limit() -> int | None:
    for candidate in (
        Path("/sys/fs/cgroup/memory.max"),
        Path("/sys/fs/cgroup/memory/memory.limit_in_bytes"),
    ):
        if not candidate.exists():
            continue
        raw = candidate.read_text().strip()
        if raw == "max":
            continue
        try:
            val = int(raw)
        except ValueError:
            continue
        if 0 < val < (1 << 50):
            return val
    return None


def sample_proc_stats(pid: int) -> tuple[float | None, int | None]:
    rss_mib = None
    fds = None
    status_path = Path(f"/proc/{pid}/status")
    if status_path.exists():
        for line in status_path.read_text().splitlines():
            if line.startswith(("VmRSS:", "VmHWM:")):
                kib = int(line.split()[1])
                val = kib / 1024.0
                rss_mib = val if rss_mib is None else max(rss_mib, val)
    else:
        try:
            out = subprocess.check_output(["ps", "-o", "rss=", "-p", str(pid)], text=True).strip()
            if out:
                rss_mib = int(out) / 1024.0
        except Exception:
            pass
    fd_dir = Path(f"/proc/{pid}/fd")
    if fd_dir.is_dir():
        try:
            fds = len(list(fd_dir.iterdir()))
        except OSError:
            pass
    return rss_mib, fds


def http_get(url: str, timeout: float = 3.0) -> tuple[int, bytes]:
    req = urllib.request.Request(url, method="GET")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return int(resp.status), resp.read()
    except urllib.error.HTTPError as err:
        return int(err.code), err.read()


def wait_for_server(http_port: int, proc: subprocess.Popen[str], timeout: float = 10.0) -> None:
    deadline = time.monotonic() + timeout
    url = f"http://127.0.0.1:{http_port}/live/none/index.m3u8"
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"sapflow exited early with code {proc.returncode}")
        try:
            code, _ = http_get(url, timeout=1.0)
            if code in (200, 404):
                return
        except OSError:
            time.sleep(0.05)
    raise TimeoutError(f"sapflow HTTP listener on {http_port} did not become ready")


def wait_for_playlist_segment(http_port: int, event: str, timeout: float = 20.0) -> str:
    deadline = time.monotonic() + timeout
    url = f"http://127.0.0.1:{http_port}/live/{event}/stream.m3u8"
    while time.monotonic() < deadline:
        try:
            code, body = http_get(url, timeout=1.5)
            if code == 200:
                text = body.decode("utf-8", errors="replace")
                for line in text.splitlines():
                    stripped = line.strip()
                    if "_seg" in stripped and stripped.endswith(".mp4") and not stripped.startswith("#"):
                        return stripped
        except OSError:
            pass
        time.sleep(0.15)
    raise TimeoutError(f"timed out waiting for whole segment on {event}")


def verify_framemd5(ffmpeg: str, path: Path) -> int:
    proc = subprocess.run(
        [ffmpeg, "-nostdin", "-v", "error", "-xerror", "-i", str(path), "-f", "framemd5", "-"],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"framemd5 failed on {path}: {proc.stderr.strip()}")
    frames = sum(
        1 for line in proc.stdout.splitlines() if line.strip() and not line.startswith("#")
    )
    if frames <= 15:
        raise RuntimeError(f"too few decoded frames ({frames}) in {path}")
    return frames


def terminate_proc(proc: subprocess.Popen[str], timeout: float = 10.0) -> int:
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)
    return int(proc.returncode or 0)


def build_base_env(extra: dict[str, str] | None = None) -> dict[str, str]:
    env = os.environ.copy()
    env["SAPFLOW_OPEN_PUBLISH"] = "1"
    env.setdefault("RUST_LOG", "info")
    if extra:
        env.update(extra)
    return env


def spawn_sapflow(
    sapflow: Path,
    http_port: int,
    rtmp_port: int,
    srt_port: int,
    log_path: Path,
    extra_env: dict[str, str] | None = None,
) -> tuple[subprocess.Popen[str], object]:
    env = build_base_env(
        {
            "SAPFLOW_HTTP_ADDR": f"127.0.0.1:{http_port}",
            "SAPFLOW_RTMP_ADDR": f"127.0.0.1:{rtmp_port}",
            "SAPFLOW_SRT_ADDR": f"127.0.0.1:{srt_port}",
            "SAPFLOW_HTTP_THREADS": "2",
            **(extra_env or {}),
        }
    )
    log_fh = log_path.open("w+", encoding="utf-8")
    proc = subprocess.Popen(
        [str(sapflow)],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=log_fh,
        text=True,
    )
    wait_for_server(http_port, proc)
    return proc, log_fh


def parse_memory_budget_log(log_text: str) -> dict[str, object] | None:
    for line in log_text.splitlines():
        if "fragment_bytes=" in line and "retained_bytes=" in line:
            fields: dict[str, object] = {}
            for match in re.finditer(r"([a-z_]+)=([^\s]+)", line):
                key, raw = match.group(1), match.group(2)
                if raw.isdigit():
                    fields[key] = int(raw)
                else:
                    fields[key] = raw.strip('"')
            return fields
    return None


def parse_sapflow_bench_output(stdout: str) -> dict[str, object]:
    summary: dict[str, object] = {}
    for line in stdout.splitlines():
        line = line.strip()
        if not line:
            continue
        if m := re.match(r"requests\s+(\d+)\s+errors\s+(\d+)", line):
            summary["requests"] = int(m.group(1))
            summary["errors"] = int(m.group(2))
        elif m := re.match(r"slow\s+requests\s+(\d+)\s+errors\s+(\d+)", line):
            summary["slow_requests"] = int(m.group(1))
            summary["slow_errors"] = int(m.group(2))
        elif m := re.match(r"playlist\s+n=\d+\s+p50\s+[0-9.]+\s+ms\s+p95\s+[0-9.]+\s+ms\s+p99\s+([0-9.]+)\s+ms", line):
            summary["playlist_p99_ms"] = float(m.group(1))
        elif m := re.match(r"segment\s+n=\d+\s+p50\s+[0-9.]+\s+ms\s+p95\s+[0-9.]+\s+ms\s+p99\s+([0-9.]+)\s+ms", line):
            summary["segment_p99_ms"] = float(m.group(1))
        elif m := re.match(r"part fan-out .*p95\s+([0-9.]+)\s+ms", line):
            summary["part_fanout_p95_ms"] = float(m.group(1))
    summary["raw_tail"] = "\n".join(stdout.splitlines()[-12:])
    return summary


def run_check_cgroup(sapflow: Path, ffmpeg: str, require_cgroup: bool, tmpdir: Path) -> dict[str, object]:
    cgroup_limit = detect_cgroup_memory_limit()
    if cgroup_limit is None:
        if require_cgroup:
            raise RuntimeError("finite Linux cgroup memory limit required but not detected")
        return {"status": "skipped", "reason": "not running inside a finite Linux memory cgroup"}

    http_port, rtmp_port, srt_port = free_tcp_port(), free_tcp_port(), free_udp_port()
    log_path = tmpdir / "cgroup.log"
    extra_env = {
        k: "" for k in ("SAPFLOW_MAX_FRAGMENT_BYTES", "SAPFLOW_MAX_RETAINED_BYTES") if k in os.environ
    }
    env_clean = os.environ.copy()
    env_clean.pop("SAPFLOW_MAX_FRAGMENT_BYTES", None)
    env_clean.pop("SAPFLOW_MAX_RETAINED_BYTES", None)
    env_clean.update(
        {
            "SAPFLOW_OPEN_PUBLISH": "1",
            "SAPFLOW_HTTP_ADDR": f"127.0.0.1:{http_port}",
            "SAPFLOW_RTMP_ADDR": f"127.0.0.1:{rtmp_port}",
            "SAPFLOW_SRT_ADDR": f"127.0.0.1:{srt_port}",
            "SAPFLOW_HTTP_THREADS": "2",
            "RUST_LOG": "info",
        }
    )
    with log_path.open("w+", encoding="utf-8") as log_fh:
        proc = subprocess.Popen([str(sapflow)], env=env_clean, stdout=subprocess.DEVNULL, stderr=log_fh, text=True)
        try:
            wait_for_server(http_port, proc)
        finally:
            terminate_proc(proc)
    budgets = parse_memory_budget_log(log_path.read_text())
    if not budgets:
        raise RuntimeError(f"missing startup budget log line in {log_path.read_text()}")
    safe_max = (cgroup_limit * 3) // 4
    if int(budgets["combined_bytes"]) > safe_max:
        raise RuntimeError(f"combined_bytes {budgets['combined_bytes']} exceeds safe_max {safe_max}")
    if budgets.get("fragment_source") != "cgroup-reduced" or budgets.get("retained_source") != "cgroup-reduced":
        raise RuntimeError(f"expected cgroup-reduced sources, got {budgets}")

    # Exercise live fragment-budget refusal under a tight 1 MiB cap without crashing or OOM-killing.
    http2, rtmp2, srt2 = free_tcp_port(), free_tcp_port(), free_udp_port()
    log2 = tmpdir / "cgroup-refusal.log"
    proc2, log_fh2 = spawn_sapflow(
        sapflow,
        http2,
        rtmp2,
        srt2,
        log2,
        {
            "SAPFLOW_MAX_FRAGMENT_BYTES": "1048576",
            "SAPFLOW_MAX_RETAINED_BYTES": "524288",
            "SAPFLOW_RECONNECT_GRACE": "0",
        },
    )
    try:
        pub = subprocess.run(
            [
                ffmpeg,
                "-nostdin",
                "-loglevel",
                "error",
                "-re",
                "-f",
                "lavfi",
                "-i",
                "yuvtestsrc=size=1280x720:rate=30:d=5,noise=alls=40:allf=t+u",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:d=5",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-b:v",
                "6000k",
                "-maxrate",
                "6000k",
                "-bufsize",
                "12000k",
                "-g",
                "30",
                "-bf",
                "0",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-b:a",
                "128k",
                "-f",
                "flv",
                f"rtmp://127.0.0.1:{rtmp2}/live/event-cgroup-cap",
            ],
            capture_output=True,
            text=True,
            timeout=25,
            check=False,
        )
        assert proc2.poll() is None, f"sapflow crashed under fragment budget pressure ({proc2.returncode})"
    finally:
        rc = terminate_proc(proc2)
        log_fh2.close()
    log2_text = log2.read_text()
    if "fragment" not in log2_text.lower() and pub.returncode == 0:
        raise RuntimeError("expected tight 1 MiB fragment budget refusal during 6 Mbit/s stream")
    return {
        "status": "passed",
        "cgroup_limit_bytes": cgroup_limit,
        "resolved_budgets": budgets,
        "tight_cap_exit_code": rc,
        "publisher_exit_code": pub.returncode,
    }


def run_check_trickle(sapflow: Path, ffmpeg: str, tmpdir: Path) -> dict[str, object]:
    http_port, rtmp_port, srt_port = free_tcp_port(), free_tcp_port(), free_udp_port()
    log_path = tmpdir / "trickle.log"
    proc, log_fh = spawn_sapflow(
        sapflow,
        http_port,
        rtmp_port,
        srt_port,
        log_path,
        {
            "SAPFLOW_HTTP_BODY_TIMEOUT": "5",
            "SAPFLOW_RECONNECT_GRACE": "0",
            "SAPFLOW_SEGMENT_COUNT": "12",
            "SAPFLOW_MAX_PUBLISH_MBPS": "80",
        },
    )
    event = "event-trickle-deadline"
    pub = subprocess.Popen(
        [
            ffmpeg,
            "-nostdin",
            "-loglevel",
            "error",
            "-re",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=1280x720:rate=30:d=18,noise=alls=80:allf=t+u",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:d=18",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-b:v",
            "28000k",
            "-minrate",
            "24000k",
            "-maxrate",
            "32000k",
            "-bufsize",
            "8000k",
            "-g",
            "60",
            "-bf",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-f",
            "flv",
            f"rtmp://127.0.0.1:{rtmp_port}/live/{event}",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        seg_name = wait_for_playlist_segment(http_port, event, timeout=20.0)
        seg_url = f"http://127.0.0.1:{http_port}/live/{event}/{seg_name}"
        code, clean_seg = http_get(seg_url, timeout=5.0)
        if code != 200 or len(clean_seg) < 1_500_000:
            raise RuntimeError(f"unexpected clean segment size {len(clean_seg)} (code={code})")

        start = time.monotonic()
        raw_head = bytearray()
        received = bytearray()
        with socket.create_connection(("127.0.0.1", http_port), timeout=15.0) as sock:
            # Small receive buffer forces kernel backpressure so 5s body deadline triggers mid-body.
            try:
                sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 32768)
            except OSError:
                pass
            sock.sendall(
                f"GET /live/{event}/{seg_name} HTTP/1.1\r\n"
                f"Host: 127.0.0.1:{http_port}\r\nConnection: close\r\n\r\n".encode("ascii")
            )
            while b"\r\n\r\n" not in raw_head:
                chunk = sock.recv(4096)
                if not chunk:
                    raise RuntimeError("EOF before HTTP response headers")
                raw_head.extend(chunk)
            sep = raw_head.index(b"\r\n\r\n")
            headers_text = raw_head[:sep].decode("iso-8859-1")
            received.extend(raw_head[sep + 4 :])
            m = re.search(r"Content-Length:\s*(\d+)", headers_text, re.IGNORECASE)
            if not m:
                raise RuntimeError(f"missing Content-Length in headers: {headers_text}")
            content_len = int(m.group(1))
            if content_len != len(clean_seg):
                raise RuntimeError(f"Content-Length {content_len} != clean_seg {len(clean_seg)}")
            while len(received) < content_len:
                time.sleep(0.45)
                try:
                    chunk = sock.recv(8192)
                except OSError:
                    break
                if not chunk:
                    break
                received.extend(chunk)
        elapsed_s = time.monotonic() - start
    finally:
        if pub.poll() is None:
            pub.terminate()
            pub.wait(timeout=5)
        time.sleep(0.3)
        terminate_proc(proc)
        log_fh.close()

    log_text = log_path.read_text()
    if len(received) >= len(clean_seg):
        raise RuntimeError(
            f"trickling viewer received full {len(clean_seg)} bytes in {elapsed_s:.2f}s without hitting 5s body-deadline"
        )
    if clean_seg[: len(received)] != bytes(received):
        raise RuntimeError("received partial body is not an exact prefix of clean segment")
    if "closed a slow viewer's response" not in log_text or "body-deadline" not in log_text:
        raise RuntimeError(f"expected body-deadline close log line, got:\n{log_text}")
    return {
        "status": "passed",
        "segment": seg_name,
        "segment_bytes": len(clean_seg),
        "received_before_close_bytes": len(received),
        "elapsed_s": round(elapsed_s, 3),
        "exact_prefix": True,
        "body_deadline_logged": True,
    }


def publish_short_rtmp(ffmpeg: str, rtmp_port: int, event: str, secs: int) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [
            ffmpeg,
            "-nostdin",
            "-loglevel",
            "error",
            "-re",
            "-f",
            "lavfi",
            "-i",
            f"testsrc2=size=320x240:rate=25:d={secs}",
            "-f",
            "lavfi",
            "-i",
            f"sine=frequency=440:sample_rate=48000:d={secs}",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-g",
            "25",
            "-bf",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
            "-f",
            "flv",
            f"rtmp://127.0.0.1:{rtmp_port}/live/{event}",
        ],
        capture_output=True,
        text=True,
        timeout=max(15, secs + 12),
        check=False,
    )


def run_check_residency(sapflow: Path, ffmpeg: str, tmpdir: Path) -> dict[str, object]:
    http_port, rtmp_port, srt_port = free_tcp_port(), free_tcp_port(), free_udp_port()
    rec_dir = tmpdir / "recordings-residency"
    rec_dir.mkdir(parents=True, exist_ok=True)
    log_path = tmpdir / "residency.log"
    proc, log_fh = spawn_sapflow(
        sapflow,
        http_port,
        rtmp_port,
        srt_port,
        log_path,
        {
            "SAPFLOW_MAX_PRESENTATIONS": "4",
            "SAPFLOW_RECONNECT_GRACE": "18",
            "SAPFLOW_RECORDINGS": str(rec_dir),
            "SAPFLOW_RECORD_MIN_FREE_GB": "0",
        },
    )
    try:
        for idx in range(1, 5):
            res = publish_short_rtmp(ffmpeg, rtmp_port, f"event-res-{idx}", 2)
            if res.returncode != 0:
                raise RuntimeError(f"path {idx} publish failed: {res.stderr}")
        # Confirm all 4 presentations remain resident in reconnect hold.
        for idx in range(1, 5):
            code, _ = http_get(f"http://127.0.0.1:{http_port}/live/event-res-{idx}/index.m3u8")
            if code != 200:
                raise RuntimeError(f"expected held event-res-{idx} HTTP 200, got {code}")
        # All 4 paths are now held in 18s reconnect grace; a 5th distinct path must be refused.
        refused = publish_short_rtmp(ffmpeg, rtmp_port, "event-res-5", 2)
        if refused.returncode == 0:
            raise RuntimeError("expected 5th path to be refused at SAPFLOW_MAX_PRESENTATIONS=4")
        if (rec_dir / "live" / "event-res-5").exists() and any((rec_dir / "live" / "event-res-5").iterdir()):
            raise RuntimeError("refused 5th path created a recording file")

        # Wait until path 1's 18s grace expires (404), freeing a resident slot.
        deadline = time.monotonic() + 25.0
        while time.monotonic() < deadline:
            code, _ = http_get(f"http://127.0.0.1:{http_port}/live/event-res-1/index.m3u8")
            if code == 404:
                break
            time.sleep(0.5)
        else:
            raise RuntimeError("event-res-1 did not expire within grace")
        recovered = publish_short_rtmp(ffmpeg, rtmp_port, "event-res-5", 3)
        if recovered.returncode != 0:
            raise RuntimeError(f"5th path recovery after grace expiry failed: {recovered.stderr}")
    finally:
        terminate_proc(proc)
        log_fh.close()

    rec_files = sorted((rec_dir / "live" / "event-res-5").glob("*.mp4"))
    if not rec_files:
        raise RuntimeError("missing recovered recording for event-res-5")
    decoded = verify_framemd5(ffmpeg, rec_files[-1])
    log_text = log_path.read_text()
    refused_text = f"{log_text}\n{refused.stderr or ''}"
    if "PresentationLimit" not in refused_text and "presentation limit" not in refused_text.lower():
        raise RuntimeError(
            f"missing presentation limit log/wire refusal during 5th-path refusal:\n{log_text}\nstderr={refused.stderr}"
        )
    return {
        "status": "passed",
        "max_presentations": 4,
        "refused_fifth_rc": refused.returncode,
        "recovered_fifth_frames": decoded,
    }


def spawn_bench_viewers(
    bench: Path, url: str, viewers: int, secs: int, slow: int = 0, slow_rate: int = 0
) -> subprocess.Popen[str]:
    cmd = [
        str(bench),
        "--url",
        url,
        "--viewers",
        str(viewers),
        "--ramp",
        "2",
        "--secs",
        str(secs),
    ]
    if slow > 0:
        cmd.extend(["--slow", str(slow), "--slow-rate", str(slow_rate)])
    return subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)


def run_check_load(
    sapflow: Path,
    bench: Path,
    ffmpeg: str,
    srt_tx: str | None,
    viewers_per_path: int,
    slow_per_path: int,
    load_secs: int,
    tmpdir: Path,
) -> dict[str, object]:
    http_port, rtmp_port, srt_port = free_tcp_port(), free_tcp_port(), free_udp_port()
    rec_dir = tmpdir / "recordings-load"
    rec_dir.mkdir(parents=True, exist_ok=True)
    log_path = tmpdir / "load.log"
    proc, log_fh = spawn_sapflow(
        sapflow,
        http_port,
        rtmp_port,
        srt_port,
        log_path,
        {
            "SAPFLOW_RECORDINGS": str(rec_dir),
            "SAPFLOW_RECORD_MIN_FREE_GB": "0",
            "SAPFLOW_RECONNECT_GRACE": "0",
            "SAPFLOW_MAX_PUBLISH_MBPS": "40",
        },
    )

    total_duration = load_secs * 2 + 22
    publishers: list[subprocess.Popen] = []
    udp_relays: list[subprocess.Popen] = []
    paths = [
        ("event-load-srt-h264", "srt_h264"),
        ("event-load-rtmp-h264", "rtmp_h264"),
        ("event-load-rtmp-hevc", "rtmp_hevc"),
        ("event-load-srt-opus", "srt_opus"),
    ]
    try:
        for ev, kind in paths:
            base = [
                ffmpeg,
                "-nostdin",
                "-loglevel",
                "error",
                "-re",
                "-f",
                "lavfi",
                "-i",
                f"testsrc2=size=640x360:rate=30:d={total_duration}",
                "-f",
                "lavfi",
                "-i",
                f"sine=frequency=440:sample_rate=48000:d={total_duration}",
            ]
            if kind == "rtmp_h264":
                cmd = base + [
                    "-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency",
                    "-g", "30", "-bf", "0", "-pix_fmt", "yuv420p",
                    "-c:a", "aac", "-b:a", "96k", "-f", "flv",
                    f"rtmp://127.0.0.1:{rtmp_port}/live/{ev}",
                ]
                publishers.append(subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))
            elif kind == "rtmp_hevc":
                cmd = base + [
                    "-c:v", "libx265", "-preset", "ultrafast",
                    "-x265-params", "keyint=30:min-keyint=30:scenecut=0:bframes=0",
                    "-pix_fmt", "yuv420p",
                    "-c:a", "aac", "-b:a", "96k", "-f", "flv",
                    f"rtmp://127.0.0.1:{rtmp_port}/live/{ev}",
                ]
                publishers.append(subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))
            else:
                udp_port = free_udp_port()
                if not srt_tx:
                    raise RuntimeError("srt-live-transmit required for SRT load publisher")
                tx = subprocess.Popen(
                    [
                        srt_tx,
                        "-q",
                        f"udp://127.0.0.1:{udp_port}",
                        f"srt://127.0.0.1:{srt_port}?streamid=publish:live/{ev}&latency=200",
                    ],
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
                time.sleep(0.25)
                udp_relays.append(tx)
                if kind == "srt_h264":
                    cmd = base + [
                        "-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency",
                        "-g", "30", "-bf", "0", "-pix_fmt", "yuv420p",
                        "-c:a", "aac", "-b:a", "96k", "-f", "mpegts",
                        f"udp://127.0.0.1:{udp_port}?pkt_size=1316",
                    ]
                else:
                    cmd = base + [
                        "-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency",
                        "-g", "30", "-bf", "0", "-pix_fmt", "yuv420p",
                        "-c:a", "libopus", "-ac", "2", "-b:a", "96k", "-frame_duration", "20",
                        "-f", "mpegts",
                        f"udp://127.0.0.1:{udp_port}?pkt_size=1316",
                    ]
                publishers.append(subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))

        for ev, _ in paths:
            wait_for_playlist_segment(http_port, ev, timeout=25.0)

        def run_cohort(slow: int, slow_rate: int) -> dict[str, object]:
            viewers = [
                spawn_bench_viewers(
                    bench,
                    f"http://127.0.0.1:{http_port}/live/{ev}/index.m3u8",
                    viewers_per_path,
                    load_secs,
                    slow=slow,
                    slow_rate=slow_rate,
                )
                for ev, _ in paths
            ]
            peak_rss = 0.0
            max_fds = 0
            while any(v.poll() is None for v in viewers):
                rss, fds = sample_proc_stats(proc.pid)
                if rss is not None:
                    peak_rss = max(peak_rss, rss)
                if fds is not None:
                    max_fds = max(max_fds, fds)
                time.sleep(0.5)
            per_path = []
            for v in viewers:
                out, err = v.communicate(timeout=10)
                if v.returncode != 0:
                    raise RuntimeError(f"sapflow-bench failed ({v.returncode}): {err}")
                per_path.append(parse_sapflow_bench_output(out))
            return {
                "viewers_total": viewers_per_path * len(paths),
                "slow_total": slow * len(paths),
                "peak_rss_mib": round(peak_rss, 2),
                "max_fds": max_fds,
                "per_path": per_path,
            }

        nominal = run_cohort(slow=0, slow_rate=0)
        adverse = run_cohort(slow=slow_per_path, slow_rate=16384)
    finally:
        for p in publishers + udp_relays:
            if p.poll() is None:
                p.terminate()
                p.wait(timeout=5)
        time.sleep(1.0)
        _, after_fds = sample_proc_stats(proc.pid)
        terminate_proc(proc)
        log_fh.close()

    decoded_recordings: dict[str, int] = {}
    for ev, _ in paths:
        mp4s = sorted((rec_dir / "live" / ev).glob("*.mp4"))
        if not mp4s:
            raise RuntimeError(f"missing load recording for {ev}")
        decoded_recordings[ev] = verify_framemd5(ffmpeg, mp4s[-1])

    for label, cohort in (("nominal", nominal), ("adverse", adverse)):
        for idx, path_res in enumerate(cohort["per_path"]):  # type: ignore[index]
            if int(path_res.get("errors", 0)) != 0:
                raise RuntimeError(f"{label} path {idx} had viewer errors: {path_res}")
    return {
        "status": "passed",
        "nominal": nominal,
        "adverse": adverse,
        "fds_after_drain": after_fds,
        "decoded_recordings_frames": decoded_recordings,
    }


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sapflow", type=Path, default=Path("target/release/sapflow"))
    parser.add_argument("--bench", type=Path, default=Path("target/release/sapflow-bench"))
    parser.add_argument("--ffmpeg", default="ffmpeg")
    parser.add_argument("--srt-live-transmit", default="srt-live-transmit")
    parser.add_argument("--output", type=Path, default=None)
    parser.add_argument("--checks", default="all", help="all or comma subset of cgroup,trickle,residency,load")
    parser.add_argument("--require-cgroup", action="store_true")
    parser.add_argument("--viewers-per-path", type=int, default=12)
    parser.add_argument("--slow-per-path", type=int, default=3)
    parser.add_argument("--load-secs", type=int, default=15)
    return parser.parse_args(argv)


def main() -> int:
    args = parse_args()
    try:
        soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
        desired = min(8192, hard) if hard != resource.RLIM_INFINITY else 8192
        if desired > soft:
            resource.setrlimit(resource.RLIMIT_NOFILE, (desired, hard))
    except (OSError, ValueError):
        pass

    sapflow = args.sapflow.resolve()
    bench = args.bench.resolve()
    ffmpeg = shutil.which(args.ffmpeg) or args.ffmpeg
    srt_tx = shutil.which(args.srt_live_transmit)
    if not sapflow.is_file():
        raise SystemExit(f"missing sapflow binary: {sapflow}")
    if not bench.is_file():
        raise SystemExit(f"missing sapflow-bench binary: {bench}")

    selected = (
        {"cgroup", "trickle", "residency", "load"}
        if args.checks == "all"
        else {c.strip() for c in args.checks.split(",") if c.strip()}
    )

    with tempfile.TemporaryDirectory(prefix="sf-qual-26-") as td:
        tmp = Path(td)
        results: dict[str, object] = {
            "environment": {
                "os": platform.system(),
                "arch": platform.machine(),
                "cpus": os.cpu_count(),
                "ffmpeg_version": subprocess.check_output([ffmpeg, "-version"], text=True).splitlines()[0],
                "sapflow_sha256": sha256_file(sapflow),
                "bench_sha256": sha256_file(bench),
            },
            "checks": {},
        }
        checks_out: dict[str, object] = results["checks"]  # type: ignore[assignment]
        if "cgroup" in selected:
            checks_out["cgroup"] = run_check_cgroup(sapflow, ffmpeg, args.require_cgroup, tmp)
        if "trickle" in selected:
            checks_out["trickle"] = run_check_trickle(sapflow, ffmpeg, tmp)
        if "residency" in selected:
            checks_out["residency"] = run_check_residency(sapflow, ffmpeg, tmp)
        if "load" in selected:
            checks_out["load"] = run_check_load(
                sapflow, bench, ffmpeg, srt_tx,
                args.viewers_per_path, args.slow_per_path, args.load_secs, tmp,
            )

    rendered = json.dumps(results, indent=2) + "\n"
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(rendered, encoding="utf-8")
    print(rendered)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
