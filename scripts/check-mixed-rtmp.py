#!/usr/bin/env python3
"""Check generated mixed RTMP recording boundaries and optionally compare two writers.

Pass two release servers and --bench to run the same paced source in ABBA order.
Only loopback listeners and temporary generated media are used. Requires FFmpeg,
ffprobe and Python 3.9+ on Unix. All measurements include recording.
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
import socket
import subprocess
import tempfile
import time


def run(*cmd, timeout=60):
    return subprocess.check_output(cmd, stdin=subprocess.DEVNULL, timeout=timeout, text=True).strip()


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def fixture(path, seconds, rate):
    run("ffmpeg", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30",
        "-f", "lavfi", "-i", f"sine=frequency=440:sample_rate={rate}", "-t", str(seconds),
        "-pix_fmt", "yuv420p", "-c:v", "libx264", "-threads", "3", "-preset", "veryfast",
        "-tune", "zerolatency", "-g", "30", "-b:v", "2500k", "-maxrate", "2500k",
        "-bufsize", "2500k", "-c:a", "aac", "-b:a", "128k", "-f", "flv", path)


def packets(path, stream):
    return json.loads(run("ffprobe", "-v", "error", "-select_streams", stream,
                          "-show_packets", "-show_data_hash", "sha256", "-show_entries",
                          "packet=dts,duration,data_hash", "-of", "json", path))["packets"]


def pcm(path):
    return run("ffmpeg", "-v", "error", "-xerror", "-i", path, "-map", "0:a:0",
               "-c:a", "pcm_s16le", "-f", "hash", "-hash", "sha256", "-")


def verify(path, reference, audio_hash):
    run("ffmpeg", "-v", "error", "-xerror", "-i", path, "-map", "0:v:0",
        "-map", "0:a:0", "-f", "null", "-")
    result = {}
    for track, original in reference.items():
        recorded = packets(path, track)
        if not original or not recorded:
            raise ValueError(f"missing {track}")
        if [p["data_hash"] for p in recorded] != [p["data_hash"] for p in original]:
            raise ValueError(f"{track} packet mismatch, received {len(recorded)}/{len(original)}")
        if any(a["dts"] + a["duration"] != b["dts"] for a, b in zip(recorded, recorded[1:])):
            raise ValueError(f"non-contiguous {track}")
        result[track] = [len(recorded), recorded[0]["dts"], recorded[-1]["dts"]]
    if pcm(path) != audio_hash:
        raise ValueError("decoded audio differs")
    return result


def addresses():
    with contextlib.ExitStack() as stack:
        ports = {}
        for role in ("HTTP", "RTMP", "SRT"):
            kind = socket.SOCK_DGRAM if role == "SRT" else socket.SOCK_STREAM
            sock = stack.enter_context(socket.socket(socket.AF_INET, kind))
            sock.bind(("127.0.0.1", 0))
            ports[f"SAPFLOW_{role}_ADDR"] = "%s:%d" % sock.getsockname()
        return ports


@contextlib.contextmanager
def process(*cmd, env=None):
    child = subprocess.Popen(cmd, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
    try:
        yield child
    finally:
        if child.poll() is None:
            child.terminate()
            try:
                child.wait(timeout=8)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()


def viewers(bench, url, secs):
    output = run(bench, "--url", url, "--viewers", "64", "--secs", str(secs),
                 "--ramp", "2", timeout=secs + 20)
    print(output, flush=True)
    if not re.search(r"^requests [1-9]\d* +errors 0 ", output, re.M) or not re.search(
            r"^excluded requests \d+ +errors 0$", output, re.M):
        raise ValueError("viewer errors or empty window")
    if not re.search(r"part fan-out .* parts=[1-9]\d* reach 6[34]/64 ", output):
        raise ValueError("insufficient part delivery")


def server_sample(pid):
    # Cumulative user + system time, current resident KiB. No process-name matching.
    elapsed, rss = run("ps", "-p", str(pid), "-o", "time=", "-o", "rss=").split()
    cpu = 0.0
    for field in elapsed.split(":"):
        cpu = 60 * cpu + float(field)
    return time.monotonic(), cpu, int(rss)


def check_served_media(address):
    """Check one completed segment via separate part and whole-segment GETs."""
    def get(name):
        with contextlib.closing(http.client.HTTPConnection(address, timeout=3)) as conn:
            conn.request("GET", "/live/event-mixed/" + name)
            response = conn.getresponse()
            body = response.read(8 * 1024 * 1024 + 1)
            if response.status != 200 or not body or len(body) > 8 * 1024 * 1024:
                raise ValueError(f"bad response for {name}")
            if name.endswith(".mp4") and response.getheader("Content-Length") != str(len(body)):
                raise ValueError(f"bad media length for {name}")
            return body

    parts = []
    for line in get("stream.m3u8").decode().splitlines():
        if line.startswith("#EXT-X-PART:"):
            parts.append(line.split('URI="', 1)[1].split('"', 1)[0])
        elif line.endswith(".mp4") and parts and not line.startswith("#"):
            segment = get(line)
            bodies = [get(part) for part in parts]
            if segment != b"".join(bodies) or max(map(len, bodies)) < 16384:
                raise ValueError("part and segment bytes differ or fixture is too small")
            print("HTTP verified", len(parts), "parts,", len(segment), "bytes", flush=True)
            return segment
    raise ValueError("no complete segment with parts")


def trial(server, source, rec, bench, secs, backend):
    env = {k: v for k, v in os.environ.items() if not k.startswith("SAPFLOW_")}
    env.update(addresses(), SAPFLOW_OPEN_PUBLISH="1", SAPFLOW_HTTP_IMPL=backend,
               SAPFLOW_RECONNECT_GRACE="1",
               SAPFLOW_RECORDINGS=str(rec), RUST_LOG="warn")
    if backend == "own":
        env["SAPFLOW_HTTP_THREADS"] = "4"
    print("server", server.name, backend, "load", os.getloadavg()[0], flush=True)
    with process(server, env=env) as service:
        time.sleep(1)
        if service.poll() is not None:
            raise RuntimeError("server failed to start")
        publish = f"rtmp://{env['SAPFLOW_RTMP_ADDR']}/live/event-mixed"
        master = f"http://{env['SAPFLOW_HTTP_ADDR']}/live/event-mixed/index.m3u8"
        with process("ffmpeg", "-v", "error", "-xerror", "-re", "-i", source,
                     "-c", "copy", "-f", "flv", publish) as publisher:
            if bench:
                time.sleep(4)
                t0, cpu0, _ = server_sample(service.pid)
                viewers(bench, master, secs)
                t1, cpu1, rss = server_sample(service.pid)
                print(f"server incl ramp {(cpu1 - cpu0) * 100 / (t1 - t0):.2f}% CPU, "
                      f"final RSS {rss / 1024:.1f} MiB", flush=True)
            else:
                time.sleep(3)
            segment = check_served_media(env["SAPFLOW_HTTP_ADDR"])
            if publisher.wait(timeout=20):
                raise RuntimeError("publisher failed")
        time.sleep(2.5)
        if service.poll() is not None:
            raise RuntimeError("server exited early")
    recording, = rec.rglob("*.mp4")
    # The generated audio starts at zero, so file rebasing leaves tfdt intact.
    if segment not in recording.read_bytes():
        raise ValueError("served segment absent from recording")
    return recording


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("servers", nargs="+", type=Path)
    parser.add_argument("--bench", type=Path)
    parser.add_argument("--http", choices=["own", "hyper"], default="own")
    parser.add_argument("--secs", type=int, choices=range(10, 61), default=30, metavar="10..60")
    parser.add_argument("--rate", choices=[44100, 48000], type=int, default=48000)
    parser.add_argument("--repeat", type=int, choices=range(1, 4), default=1)
    args = parser.parse_args()
    if len(args.servers) not in (1, 2):
        parser.error("supply one server or a pair")
    servers = [path.resolve(strict=True) for path in args.servers]
    bench = args.bench.resolve(strict=True) if args.bench else None
    for binary in servers + ([bench] if bench else []):
        print(binary.name, digest(binary))
    if bench and resource.getrlimit(resource.RLIMIT_NOFILE)[0] in range(512):
        parser.error("raise the shell's file descriptor limit to at least 512")
    order = servers + servers[::-1] if len(servers) == 2 else servers
    with tempfile.TemporaryDirectory(prefix="mixed-rtmp-") as directory:
        source = Path(directory).resolve() / "source.flv"
        fixture(source, args.secs + 10 if bench else 4, args.rate)
        reference = {track: packets(source, track) for track in ("a:0", "v:0")}
        audio_hash = pcm(source)
        print("source", digest(source), "pcm", audio_hash, flush=True)
        first = None
        for index, server in enumerate(order * args.repeat):
            recording = trial(server, source, source.parent / str(index), bench, args.secs, args.http)
            result = verify(recording, reference, audio_hash)
            fingerprint = digest(recording)
            print("verified", result, fingerprint, flush=True)
            if first is not None and first != fingerprint:
                raise ValueError("recordings differ between trials")
            first = fingerprint
            recording.unlink()


if __name__ == "__main__":
    main()
