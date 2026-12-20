#!/usr/bin/env python3
"""Exercise 250 and 750 full LL-HLS listeners behind native Caddy on loopback.

Build with cargo build --release -p sapflow -p sapflow-bench. Run this script
with caddy and ffmpeg (libx264, AAC) on PATH. --smoke uses three listeners.
A gap means no advancing part was delivered for over five seconds, including
the window edges. There is no player, decoding or physical network here.
Server, proxy, generated RTMP publisher and clients share one machine.
"""
import argparse
import contextlib
import hashlib
import http.client
import json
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
STREAM = "/live/event-listeners"


def report(text, listeners, seconds, ramp):
    """Reject missing evidence and a different workload, including an old client."""
    def fields(pattern):
        found = re.findall(f"^{pattern}$", text, re.M)
        if len(found) != 1:
            raise ValueError(f"missing or ambiguous report line for {pattern.split()[0]}")
        return found[0]

    fields(f"viewers {listeners}  measured {seconds} s after a {ramp} s ramp")
    active, parts, stalled, gap = fields(
        rf"progress listeners (\d+)/{listeners} advancing_parts (\d+) listeners_over_5s (\d+) max_gap_ms ([\d.]+)")
    requests, errors = fields(r"requests (\d+)  errors (\d+)  received [\d.]+ MB")
    _, excluded = fields(r"excluded requests (\d+)  errors (\d+)")
    received, observed, reach = fields(
        r"qualification received_bytes (\d+) playlist_samples \d+ segment_samples \d+ observed_parts (\d+) mean_part_reach ([\d.]+)")
    protocol, connections = fields(r"responses (.+)  connections (\d+) \([\d.]+ per viewer\)")

    def latency(kind):
        count, p50, p95, p99, maximum = fields(
            kind + r"\s+n=(\d+)\s+p50 (\S+) ms  p95 (\S+) ms  p99 (\S+) ms  max (\S+) ms")
        if int(count) == 0:
            return None
        return dict(samples=int(count), p50=float(p50), p95=float(p95),
                    p99=float(p99), maximum=float(maximum))

    playlist, segment = latency("playlist"), latency("segment")
    passed = (int(active) == listeners and int(stalled) == 0 and float(gap) <= 5000
              and int(parts) >= listeners and int(observed) > 0 and int(received) > 0
              and int(errors) == int(excluded) == 0 and int(requests) > 0
              and protocol == f"HTTP/2 {requests}" and int(connections) >= listeners
              and playlist is not None and segment is not None)
    failures = {name: int(n) for name, n in re.findall(r"^  error (.+): (\d+)$", text, re.M)}
    return dict(passed=passed, error_kinds=failures, listeners=listeners, active=int(active), seconds=seconds,
                ramp_s=ramp, advancing_parts=int(parts), listeners_over_5s=int(stalled),
                max_gap_ms=float(gap), requests=int(requests), errors=int(errors),
                ramp_errors=int(excluded), received_bytes=int(received), responses=protocol,
                connections=int(connections), observed_parts=int(observed),
                mean_part_reach=float(reach), playlist_ms=playlist, segment_ms=segment)


def ports():
    with contextlib.ExitStack() as stack:
        result = []
        for kind in (socket.SOCK_STREAM,) * 3 + (socket.SOCK_DGRAM,):
            sock = stack.enter_context(socket.socket(socket.AF_INET, kind))
            sock.bind((HOST, 0))
            result.append(sock.getsockname()[1])
        return result


@contextlib.contextmanager
def child(work, args, **settings):
    # Isolate Caddy storage and ignore any real publishing, recording or callback settings.
    env = dict(PATH=os.environ["PATH"], HOME=str(work), TMPDIR=str(work),
               XDG_DATA_HOME=str(work / "data"), XDG_CONFIG_HOME=str(work / "config"),
               **settings)
    proc = subprocess.Popen(args, cwd=work, env=env, stdin=subprocess.DEVNULL,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    tail = bytearray()

    def drain():
        with proc.stdout:
            while chunk := proc.stdout.read1(8192):
                tail.extend(chunk)
                del tail[:-32768]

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
                               + tail[-1000:].decode(errors="replace"))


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


def run(args, work):
    sizes, seconds, ramp = ([3], 10, 2) if args.smoke else ([args.listeners] if args.listeners else [250, 750], args.seconds, 10)
    http, rtmp, https, srt = ports()
    template = (ROOT / "scripts/behind-caddy.Caddyfile").read_text()
    if template.count("\tadmin off\n") != 1:
        raise ValueError("check Caddy template before starting the temporary CA")
    config = work / "Caddyfile"
    config.write_text(template.replace("\tadmin off\n", "\tadmin off\n\tskip_install_trust\n"))
    with contextlib.ExitStack() as stack:
        processes = []

        def start(command, **env):
            processes.append(stack.enter_context(child(work, command, **env)))

        start([args.sapflow], SAPFLOW_OPEN_PUBLISH="1", SAPFLOW_HTTP_ADDR=f"{HOST}:{http}",
              SAPFLOW_RTMP_ADDR=f"{HOST}:{rtmp}", SAPFLOW_SRT_ADDR=f"{HOST}:{srt}")
        start(["caddy", "run", "--config", config], CADDY_HTTPS_PORT=str(https),
              CADDY_SITE=HOST, CADDY_PROTOCOLS="h1 h2", SAPFLOW_UPSTREAM=f"{HOST}:{http}",
              CADDY_SITE_EXTRA=f"bind {HOST}", CADDY_PROXY_EXTRA="")
        deadline = time.monotonic() + 10
        while True:
            alive(processes)
            try:
                socket.create_connection((HOST, http), timeout=1).close()
                break
            except OSError:
                if time.monotonic() >= deadline:
                    raise RuntimeError("server did not start") from None
                time.sleep(0.1)
        duration = 30 + len(sizes) * (seconds + ramp + 35)
        start(["ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error", "-re",
               "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30",
               "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
               "-c:v", "libx264", "-preset", "veryfast", "-tune", "zerolatency",
               "-g", "30", "-keyint_min", "30", "-sc_threshold", "0", "-b:v", "2500k",
               "-maxrate", "2500k", "-bufsize", "2500k", "-c:a", "aac", "-b:a", "128k",
               "-t", str(duration), "-f", "flv", f"rtmp://{HOST}:{rtmp}{STREAM}"])
        ca = ready(work, https, processes)
        url = f"https://{HOST}:{https}/live-hls{STREAM}/index.m3u8"
        passed = True
        for size in sizes:
            with child(work, [args.bench, "--http2", "--ca", ca, "--url", url,
                              "--viewers", str(size), "--full", str(size),
                              "--secs", str(seconds), "--ramp", str(ramp)]) as (proc, output):
                status = proc.wait(timeout=seconds + ramp + 35)
            alive(processes)
            if status:
                raise RuntimeError(f"viewer client exited {status}: " + output[-1000:].decode(errors="replace"))
            result = report(output.decode(), size, seconds, ramp)
            if not result["passed"]:
                diagnostics = bytes(processes[1][1]).lower()
                result["proxy_tail"] = [label for label in
                    ("can't assign requested address", "cannot assign requested address",
                     "connection reset", "too many open files", "i/o timeout", "eof",
                     "connection refused", "broken pipe")
                    if label.encode() in diagnostics]
            print(json.dumps(result, allow_nan=False), flush=True)
            passed &= result["passed"]
        return passed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--smoke", action="store_true")
    parser.add_argument("--listeners", type=int, choices=(250, 750),
                        help="exercise just one audience for diagnosis")
    parser.add_argument("--seconds", type=int, default=60, help="10 to 120 measured seconds per audience")
    parser.add_argument("--sapflow", type=Path, default=ROOT / "target/release/sapflow")
    parser.add_argument("--bench", type=Path, default=ROOT / "target/release/sapflow-bench")
    args = parser.parse_args()
    if not 10 <= args.seconds <= 120:
        parser.error("--seconds must be 10 to 120")
    args.sapflow, args.bench = args.sapflow.resolve(strict=True), args.bench.resolve(strict=True)
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    if not args.smoke and soft != resource.RLIM_INFINITY and soft < 4096:
        resource.setrlimit(resource.RLIMIT_NOFILE, (4096, hard))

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
