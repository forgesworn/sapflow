#!/usr/bin/env python3
"""Hardware transcode benchmark: Sapflow against both FFmpeg VideoToolbox paths.

Each engine turns one source into the same two H.264 renditions, in shuffled
rounds. FFmpeg runs twice, scaling on the GPU (`scale_vt`) and on the CPU
(`scale`). VideoToolbox does much of its work in helper processes that belong to
Apple, so CPU and memory cover the engine and every helper it starts. CPU time
depends on the clock speed macOS picks for each core; CPU cycles do so less.
"""

from __future__ import annotations

import argparse
import ctypes
import hashlib
import json
import os
import platform
import random
import shlex
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor

ENGINES = ("sapflow", "ffmpeg_gpu", "ffmpeg_cpu")
HELPERS = ("VTDecoderXPCService", "VTEncoderXPCService")
FRAGMENTED = ["-movflags", "+frag_keyframe+empty_moov+default_base_moof", "-f", "mp4"]
HD_RUNGS = (("1280x720", 2_500_000), ("854x480", 1_200_000))
UHD_RUNGS = (("1920x1080", 6_000_000), ("1280x720", 2_500_000))
# name: (source size, fps, source codec, source bitrate in Mbps, rungs)
WORKLOADS = {
    "1080p30": ("1920x1080", 30, "h264", 8, HD_RUNGS),
    "1080p60": ("1920x1080", 60, "h264", 12, HD_RUNGS),
    "4k30": ("3840x2160", 30, "h264", 35, UHD_RUNGS),
    "4k30-hevc": ("3840x2160", 30, "hevc", 25, UHD_RUNGS),
    "4k60-hevc": ("3840x2160", 60, "hevc", 40, UHD_RUNGS),
    "8k30-hevc": ("7680x4320", 30, "hevc", 80, UHD_RUNGS),
}


class ProcessTable:
    """CPU time and memory footprint of other processes, from libproc."""

    def __init__(self) -> None:
        self.lib = ctypes.CDLL("/usr/lib/libproc.dylib")
        timebase = (ctypes.c_uint32 * 2)()
        ctypes.CDLL(None).mach_timebase_info(timebase)
        self.ms_per_tick = timebase[0] / timebase[1] / 1e6
        self.older = self.live()
        self.older_helpers = {pid for pid in self.older if self.name(pid) in HELPERS}

    def live(self) -> set[int]:
        pids = (ctypes.c_int * 8192)()
        count = self.lib.proc_listallpids(pids, ctypes.sizeof(pids))
        return set(pids[:count])

    def name(self, pid: int) -> str:
        name = ctypes.create_string_buffer(256)
        self.lib.proc_name(pid, name, 256)
        return name.value.decode(errors="replace")

    def new_helpers(self) -> dict[int, str]:
        """Helpers started since this table was made.

        Names are read afresh each time: a helper is called `xpcproxy` at first.
        """
        named = {pid: self.name(pid) for pid in self.live() - self.older}
        return {pid: name for pid, name in named.items() if name in HELPERS}

    def usage(self, pid: int) -> tuple[float, int, int] | None:
        """Returns CPU milliseconds, footprint bytes and CPU cycles (`rusage_info_v4`)."""
        info = (ctypes.c_uint64 * 64)()
        if self.lib.proc_pid_rusage(pid, 4, ctypes.byref(info)) != 0:
            return None
        return (info[2] + info[3]) * self.ms_per_tick, info[9], info[32]


def measure(commands: list[list[str]]) -> dict:
    """Runs the commands at the same time and measures them with their helpers."""
    table = ProcessTable()
    older = {pid: table.usage(pid) for pid in table.older_helpers}
    helper_cpu: dict[int, float] = {}
    helper_names: dict[int, str] = {}
    cycles: dict[int, int] = {}
    peak = {"total": 0, "own": 0}
    lock = threading.Lock()
    done = threading.Event()
    procs: list[subprocess.Popen] = []

    def sample() -> set[int]:
        """Reads every program and helper still running, and returns the programs read."""
        read = set()
        with lock:
            own = helpers = 0
            for proc in procs:
                if proc.returncode is None and (u := table.usage(proc.pid)):
                    cycles[proc.pid] = u[2]
                    own += u[1]
                    read.add(proc.pid)
            for pid, name in table.new_helpers().items():
                if u := table.usage(pid):
                    helper_cpu[pid] = u[0]
                    helper_names[pid] = name
                    cycles[pid] = u[2]
                    helpers += u[1]
            peak["own"] = max(peak["own"], own)
            peak["total"] = max(peak["total"], own + helpers)
        return read

    def keep_sampling() -> None:
        while not done.wait(0.01):
            sample()

    sampler = threading.Thread(target=keep_sampling)
    own_cpu = 0.0
    missed_final_reads = 0
    outputs = []
    start = time.perf_counter()
    try:
        for command in commands:
            procs.append(
                subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            )
        sampler.start()
        for proc in procs:
            stdout, stderr = proc.stdout.read(), proc.stderr.read()
            # Read this program once more before it is gone. A helper can exit first; its
            # figures then end at its last regular reading, about 10 ms earlier at most.
            missed_final_reads += proc.pid not in sample()
            _, status, ru = os.wait4(proc.pid, 0)
            proc.returncode = os.waitstatus_to_exitcode(status)
            own_cpu += (ru.ru_utime + ru.ru_stime) * 1000.0
            if proc.returncode != 0:
                raise RuntimeError(f"{proc.args[0]} failed: {stderr[-500:]}")
            outputs.append(stdout)
        wall = (time.perf_counter() - start) * 1000.0
    finally:
        done.set()
        if sampler.ident:
            sampler.join()
        for proc in procs:
            if proc.returncode is None:
                proc.kill()
                proc.wait()
    # Work done meanwhile by helpers of other programs. It is not counted, but a
    # large value means something else was using the video hardware.
    others = 0.0
    for pid, before in older.items():
        after = table.usage(pid)
        if before and after:
            others += after[0] - before[0]
    return {
        "wall_ms": round(wall, 1),
        "cpu_ms": round(own_cpu + sum(helper_cpu.values()), 1),
        "own_cpu_ms": round(own_cpu, 1),
        "cpu_mcycles": round(sum(cycles.values()) / 1e6, 1),
        "peak_mib": round(peak["total"] / 2**20, 1),
        "own_peak_mib": round(peak["own"] / 2**20, 1),
        "helpers": {h: list(helper_names.values()).count(h) for h in HELPERS},
        "other_helpers_cpu_ms": round(others, 1),
        "missed_final_reads": missed_final_reads,
        "outputs": outputs,
    }


def decoded_frames(ffmpeg: str, path: str) -> int:
    res = subprocess.run(
        [ffmpeg, "-nostdin", "-v", "error", "-xerror", "-i", path, "-f", "framemd5", "-"],
        check=True,
        capture_output=True,
        text=True,
    )
    return sum(1 for line in res.stdout.splitlines() if line.strip() and line[0] != "#")


def generate_source(ffmpeg: str, path: str, workload: str, frames: int) -> None:
    size, fps, codec, mbps, _ = WORKLOADS[workload]
    if codec == "h264":
        encoder = ["libx264", "-preset", "ultrafast", "-profile:v", "high"]
        encoder += ["-keyint_min", str(fps), "-maxrate", f"{mbps}M", "-bufsize", f"{mbps}M"]
    else:
        encoder = ["hevc_videotoolbox", "-tag:v", "hvc1"]
    subprocess.run(
        [ffmpeg, "-nostdin", "-y", "-v", "error", "-f", "lavfi"]
        + ["-i", f"testsrc2=size={size}:rate={fps},noise=alls=14:allf=t"]
        + ["-frames:v", str(frames), "-pix_fmt", "yuv420p", "-c:v", *encoder]
        + ["-b:v", f"{mbps}M", "-g", str(fps), "-bf", "0", *FRAGMENTED, path],
        check=True,
    )


def engine_command(args: argparse.Namespace, engine: str, src: str, outs: list[str], workload: str) -> list[str]:
    _, fps, _, _, rungs = WORKLOADS[workload]
    if engine == "sapflow":
        cmd = [args.bin, "--input", src, "--mode", args.mode, "--fps", str(fps), "--kf", str(fps)]
        for (size, bitrate), out in zip(rungs, outs):
            cmd += ["--rung", f"{size}:{bitrate}:{out}"]
        return cmd
    gpu = engine == "ffmpeg_gpu"
    cmd = [args.ffmpeg, "-nostdin", "-y", "-v", "error", "-hwaccel", "videotoolbox"]
    if gpu:
        cmd += ["-hwaccel_output_format", "videotoolbox_vld"]
    scale = "scale_vt" if gpu else "scale"
    graph = f"[0:v]split={len(rungs)}" + "".join(f"[v{i}]" for i in range(len(rungs)))
    for i, (size, _) in enumerate(rungs):
        width, height = size.split("x")
        graph += f";[v{i}]{scale}=w={width}:h={height}[s{i}]"
    cmd += ["-i", src, "-filter_complex", graph]
    for i, ((_, bitrate), out) in enumerate(zip(rungs, outs)):
        cmd += ["-map", f"[s{i}]", "-c:v", "h264_videotoolbox", "-allow_sw", "0"]
        cmd += ["-profile:v", "high"]
        cmd += ["-realtime", "1" if args.mode == "live" else "0"]
        cmd += ["-b:v", str(bitrate), "-g", str(fps), "-bf", "0", *FRAGMENTED, out]
    return cmd


def run_engine(args: argparse.Namespace, engine: str, src: str, tmp: str, workload: str) -> dict:
    rungs = WORKLOADS[workload][4]
    outs = [
        [os.path.join(tmp, f"{engine}_{s}_{r}.mp4") for r in range(len(rungs))]
        for s in range(args.streams)
    ]
    row = measure([engine_command(args, engine, src, o, workload) for o in outs])
    outputs = row.pop("outputs")
    if min(row["helpers"].values()) != args.streams or max(row["helpers"].values()) != args.streams:
        raise RuntimeError(f"{engine} should start one of each helper per stream: {row['helpers']}")
    if engine == "sapflow":
        for text in outputs:
            meta = json.loads(text.strip().splitlines()[-1])
            expected = (args.frames, args.frames * len(rungs), args.mode == "live", True)
            keys = ("frames_decoded", "frames_encoded", "real_time_encoding", "hardware_accelerated")
            if tuple(meta[k] for k in keys) != expected:
                raise RuntimeError(f"incomplete Sapflow run: {meta}")
    paths = [p for o in outs for p in o]
    with ThreadPoolExecutor(4) as pool:
        row["verified_frames"] = list(pool.map(lambda p: decoded_frames(args.ffmpeg, p), paths))
    # Sapflow leaves the last LL-HLS part open, so its files may end up to one part early.
    part = WORKLOADS[workload][1] // 5 if engine == "sapflow" else 0
    if min(row["verified_frames"]) < args.frames - part:
        raise RuntimeError(f"{engine} output is missing frames: {row['verified_frames']}")
    for path in paths:
        os.remove(path)
    return row


def run_workload(args: argparse.Namespace, workload: str) -> dict:
    rows: dict[str, list[dict]] = {e: [] for e in ENGINES}
    load_start = os.getloadavg()
    with tempfile.TemporaryDirectory(prefix="sf-hw-bench-") as tmp:
        src = os.path.join(tmp, "source.mp4")
        generate_source(args.ffmpeg, src, workload, args.frames)
        if decoded_frames(args.ffmpeg, src) != args.frames:
            raise RuntimeError("generated source is missing frames")
        # The first round only warms caches and is reported apart from the rest.
        for _ in range(args.rounds + 1):
            for engine in random.sample(ENGINES, len(ENGINES)):
                rows[engine].append(run_engine(args, engine, src, tmp, workload))
    size, fps, codec, mbps, rungs = WORKLOADS[workload]
    summary = {}
    for engine, runs in rows.items():
        warm = runs[1:]
        summary[engine] = {
            f"{k}_median": statistics.median(r[k] for r in warm)
            for k in ("wall_ms", "cpu_ms", "own_cpu_ms", "cpu_mcycles", "peak_mib", "own_peak_mib")
        }
        walls = [r["wall_ms"] for r in warm]
        summary[engine]["wall_ms_range"] = [min(walls), max(walls)]
        # Programs that were gone before their last reading, so their cycles fall short.
        summary[engine]["missed_final_reads"] = sum(r["missed_final_reads"] for r in warm)
    return {
        "source": f"{size} {fps} fps {codec} {mbps} Mbps testsrc2 with noise",
        "outputs": [f"{s} H.264 {b} bps" for s, b in rungs],
        "load_avg": [round(load_start[0], 2), round(os.getloadavg()[0], 2)],
        "summary": summary,
        "warm_up": {engine: runs[0] for engine, runs in rows.items()},
        "runs": {engine: runs[1:] for engine, runs in rows.items()},
    }


def sha256_file(path: str) -> str:
    with open(path, "rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def run_worker(args: argparse.Namespace) -> dict:
    if sys.platform != "darwin":
        raise SystemExit("this benchmark measures VideoToolbox and needs macOS")
    version = subprocess.run([args.ffmpeg, "-version"], check=True, capture_output=True, text=True)
    model = subprocess.run(["sysctl", "-n", "hw.model"], check=True, capture_output=True, text=True)
    return {
        "host_arch": platform.machine(),
        "hw_model": model.stdout.strip(),
        "cpu_count": os.cpu_count(),
        "ffmpeg_version": version.stdout.splitlines()[0],
        "bench_bin_sha256": sha256_file(args.bin),
        "mode": args.mode,
        "streams": args.streams,
        "frames": args.frames,
        "rounds": args.rounds,
        "workloads": {w: run_workload(args, w) for w in args.workload},
    }


def run_remote(args: argparse.Namespace) -> dict:
    host = args.remote_host
    revision = subprocess.run(
        ["git", "describe", "--always", "--dirty"], check=False, capture_output=True, text=True
    ).stdout.strip()
    remote_dir = subprocess.run(
        ["ssh", host, "mktemp -d ~/sapflow-hw-bench-XXXXXX"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()
    try:
        script = os.path.abspath(__file__)
        subprocess.run(["scp", "-q", args.bin, script, f"{host}:{remote_dir}/"], check=True)
        cmd = [f"{remote_dir}/{os.path.basename(script)}"]
        cmd += ["--bin", f"{remote_dir}/{os.path.basename(args.bin)}", "--ffmpeg", args.ffmpeg]
        cmd += ["--mode", args.mode, "--streams", str(args.streams)]
        cmd += ["--frames", str(args.frames), "--rounds", str(args.rounds)]
        for workload in args.workload:
            cmd += ["--workload", workload]
        proc = subprocess.run(
            ["ssh", host, f'PATH="/opt/homebrew/bin:/usr/local/bin:$PATH" python3 {shlex.join(cmd)}'],
            check=True,
            stdout=subprocess.PIPE,
            text=True,
        )
        payload = json.loads(proc.stdout)
        payload["git_revision"] = revision
        assert payload["bench_bin_sha256"] == sha256_file(args.bin)
        return payload
    finally:
        subprocess.run(["ssh", host, f"rm -rf {shlex.quote(remote_dir)}"], check=False)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", required=True, help="built hw-transcode-bench example")
    parser.add_argument("--ffmpeg", default="ffmpeg")
    parser.add_argument("--remote-host", default="")
    parser.add_argument("--workload", action="append", choices=WORKLOADS, help="repeatable")
    parser.add_argument("--mode", choices=("file", "live"), default="file")
    parser.add_argument("--streams", type=int, default=1, help="copies run at the same time")
    parser.add_argument("--frames", type=int, default=300)
    parser.add_argument("--rounds", type=int, default=5, help="measured rounds after one warm-up")
    parser.add_argument("--json", default="")
    args = parser.parse_args()
    args.workload = args.workload or ["1080p30"]

    payload = run_remote(args) if args.remote_host else run_worker(args)
    rendered = json.dumps(payload, indent=2)
    if args.json:
        with open(args.json, "w", encoding="utf-8") as f:
            f.write(rendered + "\n")
    print(rendered)


if __name__ == "__main__":
    main()
