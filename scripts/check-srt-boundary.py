#!/usr/bin/env python3
"""Locate missing or changed compressed packets in a clean SRT matrix trial.

Use the existing loopback loss harness with two receivers and a single generated
source. Normalise TS and MP4 framing, compare SHA-256 for each AAC access unit
and H.264 picture. The original unbounded video mode must omit exactly the
last H.264 packet on Sapflow. The bounded mode must preserve every packet.
Both must preserve every AAC packet. The command runs no builds.
"""

import argparse
import contextlib
from difflib import SequenceMatcher
import hashlib
import json
import os
from pathlib import Path
import random
import resource
import shutil
import signal
import socket
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
MIB = 1024 * 1024


def ports():
    for _ in range(32):
        base = random.SystemRandom().randrange(20000, 49000)
        try:
            with contextlib.ExitStack() as sockets:
                for offset in range(10):
                    kind = socket.SOCK_STREAM if offset % 5 == 3 else socket.SOCK_DGRAM
                    sock = sockets.enter_context(socket.socket(socket.AF_INET, kind))
                    sock.bind(("127.0.0.1", base + offset))
            return base
        except OSError:
            continue
    raise RuntimeError("no free loopback port block")


def limits():
    resource.setrlimit(resource.RLIMIT_FSIZE, (32 * MIB, 32 * MIB))


def run(argv):
    result = subprocess.run(argv, stdin=subprocess.DEVNULL, capture_output=True,
                            timeout=60, preexec_fn=limits)
    if result.returncode:
        raise RuntimeError(f"{argv[0]} failed: {result.stderr[-500:]!r}")
    return result.stdout


def video_pes_lengths(path):
    lengths = []
    with path.open("rb") as source:
        while packet := source.read(188):
            if len(packet) != 188 or packet[0] != 0x47:
                raise ValueError("misaligned TS")
            if not packet[1] & 0x40 or not packet[3] & 0x10:
                continue
            at = 5 + packet[4] if packet[3] & 0x20 else 4
            if at + 6 <= len(packet) and packet[at:at + 3] == b"\0\0\x01" and 0xe0 <= packet[at + 3] <= 0xef:
                lengths.append(int.from_bytes(packet[at + 4:at + 6], "big"))
    return lengths


def bound_remux(folder, env):
    # Keep the loss matrix unchanged. Add only one output option to the
    # trial encoder, and check the resulting wire framing at the receiver.
    folder.mkdir()
    executable = folder / "ffmpeg"
    env["FIXTURE_FFMPEG"] = str(Path(shutil.which("ffmpeg")).resolve(strict=True))
    env["PATH"] = str(folder) + os.pathsep + env["PATH"]
    executable.write_text("""#!/usr/bin/env python3
import os, sys
args = sys.argv[1:]
if "-re" in args and args[-1].startswith("udp://127.0.0.1:"):
    args[-1:-1] = ["-omit_video_pes_length", "0"]
binary = os.environ["FIXTURE_FFMPEG"]
os.execv(binary, [binary, *args])
""")
    executable.chmod(0o700)


def capture(binary, proxy, folder, seconds, latency, bounded):
    # Feed the same lavfi workload as srt-loss.sh. The encoder and receiver
    # measurements here concern only this local generated source.
    run(["ffmpeg", "-nostdin", "-v", "error", "-cpucount", "2", "-f", "lavfi",
         "-i", "testsrc2=size=1280x720:rate=30", "-f", "lavfi",
         "-i", "sine=frequency=440:sample_rate=48000", "-pix_fmt", "yuv420p",
         "-c:v", "libx264", "-preset", "veryfast", "-tune", "zerolatency",
         "-g", "30", "-b:v", "2500k", "-maxrate", "2500k", "-bufsize", "2500k",
         "-c:a", "aac", "-b:a", "128k", "-t", str(seconds), "-f", "mpegts", folder / "src.ts"])
    run(["python3", ROOT / "scripts/srt-loss-udp.py", "source", folder / "src.ts"])
    (folder / "trials").mkdir()
    env = dict(PATH=os.environ["PATH"], WORK=str(folder), OUT=str(folder), KEEP="1",
               SAPFLOW_BIN=str(binary), PROXY_BIN=str(proxy), DELAY_MS="30",
               PORT_BASE=str(ports()), CLIP_SECS=str(seconds))
    if bounded:
        bound_remux(folder / "bounded-remux", env)
    trials = []
    measurements = {}
    deadline = time.monotonic() + seconds + 70
    try:
        for index, name in enumerate(["sapflow", "libsrt"], 1):
            argv = [ROOT / "scripts/srt-loss.sh", "--trial", str(index), name, "none", str(latency), "0"]
            trials.append(subprocess.Popen(argv, stdin=subprocess.DEVNULL,
                                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                            env=env, preexec_fn=limits, start_new_session=True))
        for index, trial in enumerate(trials, 1):
            code = trial.wait(timeout=max(1, deadline - time.monotonic()))
            path = folder / "trials" / f"{index}.json"
            if code or not path.exists():
                raise RuntimeError(f"clean trial {index} failed, exit {code}")
            observed = json.loads(path.read_text())
            measurements[("sapflow", "libsrt")[index - 1]] = observed["metrics"]
            print(json.dumps({"trial": index, **observed}, sort_keys=True))
    finally:
        for trial in trials:
            if trial.poll() is None:
                with contextlib.suppress(ProcessLookupError):
                    os.killpg(trial.pid, signal.SIGKILL)
                trial.wait(timeout=5)
    recordings = list((folder / "t1/rec/live/event-loss").glob("*.mp4"))
    if len(recordings) != 1:
        raise RuntimeError(f"expected one MP4, got {len(recordings)}")
    reference = folder / "t2/out.ts"
    lengths = video_pes_lengths(reference)
    if len(lengths) != seconds * 30 or any((n > 0) != bounded for n in lengths):
        raise ValueError(f"unexpected TS video lengths: {len(lengths)}, {lengths.count(0)} zero")
    print(json.dumps(dict(video_pes=len(lengths), omitted_lengths=lengths.count(0),
                          maximum_pes_length=max(lengths))))
    return {"source": folder / "src.ts", "libsrt": reference, "sapflow": recordings[0]}, measurements


def packets(path, normal):
    # Remove transport delimiters and parameter sets, which MP4 carries in
    # avcC. Keep all slices and SEI. Remove ADTS framing, never re-encode.
    run(["ffmpeg", "-nostdin", "-v", "error", "-cpucount", "1", "-i", path,
         "-map", "0:v:0", "-map", "0:a:0", "-c", "copy", "-bsf:v",
         "filter_units=pass_types=1-6", "-bsf:a", "aac_adtstoasc", normal])
    raw = run(["ffprobe", "-v", "error", "-show_data_hash", "sha256",
               "-show_packets", "-show_entries", "packet=stream_index,data_hash,pts_time",
               "-of", "json", normal])
    tracks = {"h264": [], "aac": []}
    for item in json.loads(raw)["packets"]:
        tag = ("h264", "aac")[item["stream_index"]]
        digest = item["data_hash"]
        if not digest.startswith("SHA256:") or len(digest) != 71:
            raise ValueError("missing compressed packet hash")
        tracks[tag].append((digest, item["pts_time"]))
    if not all(tracks.values()):
        raise ValueError("missing track")
    return tracks


def compare(expected, actual):
    src = [h for h, _ in expected]
    out = [h for h, _ in actual]
    mismatches = []
    for action, start, end, a, b in SequenceMatcher(None, src, out, autojunk=False).get_opcodes():
        if action != "equal":
            mismatches.append(dict(change=action, source_range=[start, end],
                                   output_range=[a, b],
                                   source_pts=expected[start][1] if start < len(src) else None))
    return dict(expected=len(src), received=len(out), exact=src == out,
                missing_first_only=src[1:] == out, missing_last_only=src[:-1] == out,
                edits=len(mismatches), first_edits=mismatches[:6])


def verify_counts(results, measurements, seconds):
    # One AAC encoder priming unit plus 1024-sample blocks up to the end.
    generated = {"h264": seconds * 30, "aac": (seconds * 48000 + 1023) // 1024 + 1}
    for track, expected in generated.items():
        if len(results["source"][track]) != expected:
            raise ValueError(f"unexpected generated {track} packet count")
    for name, observed in measurements.items():
        for track, field in (("h264", "video"), ("aac", "audio")):
            if len(results[name][track]) != observed[field]:
                raise ValueError(f"normalisation changed {name} {track} packet count")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", type=Path, default=ROOT / "target/release/sapflow")
    parser.add_argument("--proxy", type=Path, default=ROOT / "target/release/srt-loss-proxy")
    parser.add_argument("--case", choices=("unbounded", "bounded", "both"), default="both")
    parser.add_argument("--seconds", type=int, choices=(5, 10, 30), default=30)
    parser.add_argument("--latency", type=int, choices=(200, 2000), default=200)
    args = parser.parse_args()
    server = args.server.resolve(strict=True)
    proxy = args.proxy.resolve(strict=True)
    digest = hashlib.sha256(server.read_bytes()).hexdigest()
    print(json.dumps(dict(server_sha256=digest, seconds=args.seconds, latency_ms=args.latency)), flush=True)
    passed = True
    for case in ("unbounded", "bounded") if args.case == "both" else (args.case,):
        print(json.dumps(dict(case=case)), flush=True)
        with tempfile.TemporaryDirectory(prefix="sapflow-boundary-") as scratch:
            folder = Path(scratch)
            captures, measurements = capture(server, proxy, folder, args.seconds, args.latency, case == "bounded")
            if hashlib.sha256(server.read_bytes()).hexdigest() != digest:
                raise RuntimeError("server binary changed during measurement")
            results = {name: packets(path, folder / f"{name}.mp4") for name, path in captures.items()}
            verify_counts(results, measurements, args.seconds)
            for name in ("libsrt", "sapflow"):
                for track in ("h264", "aac"):
                    result = compare(results["source"][track], results[name][track])
                    required = ("missing_last_only" if (case, name, track) ==
                                ("unbounded", "sapflow", "h264") else "exact")
                    print(json.dumps(dict(receiver=name, track=track, required=required,
                                          **result), sort_keys=True))
                    passed &= result[required]
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
