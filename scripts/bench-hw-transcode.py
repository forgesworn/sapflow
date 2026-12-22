#!/usr/bin/env python3
"""Paired AB/BA hardware ABR transcode benchmark: sapflow VideoToolbox+IOSurface vs FFmpeg VideoToolbox."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import shlex
import statistics
import subprocess
import sys
import tempfile
import time


def sha256_file(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        while True:
            chunk = f.read(1 << 20)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def run_timed(cmd: list[str]) -> dict:
    start = time.perf_counter()
    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    _, status, ru = os.wait4(proc.pid, 0)
    wall_ms = (time.perf_counter() - start) * 1000.0
    stdout = proc.stdout.read().decode("utf-8", errors="replace") if proc.stdout else ""
    stderr = proc.stderr.read().decode("utf-8", errors="replace") if proc.stderr else ""
    if proc.stdout:
        proc.stdout.close()
    if proc.stderr:
        proc.stderr.close()
    exit_code = os.waitstatus_to_exitcode(status)
    rss_kib = float(ru.ru_maxrss) / 1024.0 if sys.platform == "darwin" else float(ru.ru_maxrss)
    return {
        "exit_code": exit_code,
        "wall_ms": wall_ms,
        "user_ms": ru.ru_utime * 1000.0,
        "sys_ms": ru.ru_stime * 1000.0,
        "cpu_ms": (ru.ru_utime + ru.ru_stime) * 1000.0,
        "peak_rss_kib": rss_kib,
        "stdout": stdout,
        "stderr": stderr,
    }


def verify_framemd5(ffmpeg: str, path: str) -> int:
    res = subprocess.run(
        [ffmpeg, "-nostdin", "-v", "error", "-xerror", "-i", path, "-f", "framemd5", "-"],
        check=True,
        capture_output=True,
        text=True,
    )
    return sum(
        1
        for line in res.stdout.splitlines()
        if line.strip() and not line.startswith("#")
    )


def generate_source(ffmpeg: str, out_path: str, frames: int, fps: int) -> None:
    subprocess.run(
        [
            ffmpeg,
            "-nostdin",
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            f"testsrc2=size=1920x1080:rate={fps}",
            "-frames:v",
            str(frames),
            "-pix_fmt",
            "yuv420p",
            "-c:v",
            "libx264",
            "-profile:v",
            "high",
            "-preset",
            "ultrafast",
            "-g",
            str(fps),
            "-keyint_min",
            str(fps),
            "-bf",
            "0",
            "-movflags",
            "+frag_keyframe+empty_moov+default_base_moof",
            "-f",
            "mp4",
            out_path,
        ],
        check=True,
    )


def run_sapflow(bench_bin: str, src: str, out_720: str, out_480: str, fps: int) -> dict:
    res = run_timed(
        [
            bench_bin,
            "--input",
            src,
            "--out-720",
            out_720,
            "--out-480",
            out_480,
            "--fps",
            str(fps),
            "--kf",
            str(fps),
            "--bitrate-720",
            "2500000",
            "--bitrate-480",
            "1200000",
        ]
    )
    if res["exit_code"] != 0:
        raise RuntimeError(f"sapflow hw-transcode-bench failed: {res['stderr']}")
    res["meta"] = json.loads(res["stdout"].strip().splitlines()[-1])
    return res


def run_ffmpeg_vt(ffmpeg: str, src: str, out_720: str, out_480: str, fps: int) -> dict:
    res = run_timed(
        [
            ffmpeg,
            "-nostdin",
            "-y",
            "-v",
            "error",
            "-hwaccel",
            "videotoolbox",
            "-i",
            src,
            "-filter_complex",
            "[0:v]split=2[v0][v1];[v0]scale=1280:720[s0];[v1]scale=854:480[s1]",
            "-map",
            "[s0]",
            "-c:v",
            "h264_videotoolbox",
            "-allow_sw",
            "0",
            "-b:v",
            "2500k",
            "-g",
            str(fps),
            "-bf",
            "0",
            "-movflags",
            "+frag_keyframe+empty_moov+default_base_moof",
            "-f",
            "mp4",
            out_720,
            "-map",
            "[s1]",
            "-c:v",
            "h264_videotoolbox",
            "-allow_sw",
            "0",
            "-b:v",
            "1200k",
            "-g",
            str(fps),
            "-bf",
            "0",
            "-movflags",
            "+frag_keyframe+empty_moov+default_base_moof",
            "-f",
            "mp4",
            out_480,
        ]
    )
    if res["exit_code"] != 0:
        raise RuntimeError(f"ffmpeg videotoolbox failed: {res['stderr']}")
    return res


def median_summary(rows: list[dict]) -> dict:
    return {
        "wall_ms_median": round(statistics.median(r["wall_ms"] for r in rows), 2),
        "cpu_ms_median": round(statistics.median(r["cpu_ms"] for r in rows), 2),
        "peak_rss_kib_median": round(statistics.median(r["peak_rss_kib"] for r in rows), 1),
    }


def run_worker(args: argparse.Namespace) -> dict:
    ffmpeg = args.ffmpeg
    ver = subprocess.run([ffmpeg, "-version"], check=True, capture_output=True, text=True).stdout.splitlines()[0]
    hw_model = ""
    if sys.platform == "darwin":
        hw_model = subprocess.run(
            ["sysctl", "-n", "hw.model"], check=False, capture_output=True, text=True
        ).stdout.strip()
    load_start = os.getloadavg()

    with tempfile.TemporaryDirectory(prefix="sf-hw-bench-") as tmp:
        src = os.path.join(tmp, "source_1080p.mp4")
        generate_source(ffmpeg, src, args.frames, args.fps)
        src_frames = verify_framemd5(ffmpeg, src)

        cold: dict[str, dict] = {}
        for idx, engine in enumerate(("sapflow", "ffmpeg")):
            o720 = os.path.join(tmp, f"cold_{idx}_720.mp4")
            o480 = os.path.join(tmp, f"cold_{idx}_480.mp4")
            r = (
                run_sapflow(args.bin, src, o720, o480, args.fps)
                if engine == "sapflow"
                else run_ffmpeg_vt(ffmpeg, src, o720, o480, args.fps)
            )
            r["verified_frames_720"] = verify_framemd5(ffmpeg, o720)
            r["verified_frames_480"] = verify_framemd5(ffmpeg, o480)
            cold[engine] = {
                k: r[k]
                for k in (
                    "wall_ms",
                    "cpu_ms",
                    "peak_rss_kib",
                    "verified_frames_720",
                    "verified_frames_480",
                )
            }
            if "meta" in r:
                cold[engine]["meta"] = r["meta"]
            os.remove(o720)
            os.remove(o480)

        warm_pairs = []
        sap_rows = []
        ff_rows = []
        for pair_idx in range(args.pairs):
            order = ("sapflow", "ffmpeg") if pair_idx % 2 == 0 else ("ffmpeg", "sapflow")
            pair_entry = {"pair": pair_idx + 1, "order": list(order)}
            for engine in order:
                o720 = os.path.join(tmp, f"p{pair_idx}_{engine}_720.mp4")
                o480 = os.path.join(tmp, f"p{pair_idx}_{engine}_480.mp4")
                r = (
                    run_sapflow(args.bin, src, o720, o480, args.fps)
                    if engine == "sapflow"
                    else run_ffmpeg_vt(ffmpeg, src, o720, o480, args.fps)
                )
                v720 = verify_framemd5(ffmpeg, o720)
                v480 = verify_framemd5(ffmpeg, o480)
                os.remove(o720)
                os.remove(o480)
                row = {
                    "wall_ms": round(r["wall_ms"], 2),
                    "cpu_ms": round(r["cpu_ms"], 2),
                    "user_ms": round(r["user_ms"], 2),
                    "sys_ms": round(r["sys_ms"], 2),
                    "peak_rss_kib": round(r["peak_rss_kib"], 1),
                    "verified_frames_720": v720,
                    "verified_frames_480": v480,
                }
                if "meta" in r:
                    row["meta"] = r["meta"]
                pair_entry[engine] = row
                if engine == "sapflow":
                    sap_rows.append(row)
                else:
                    ff_rows.append(row)
            warm_pairs.append(pair_entry)

    load_end = os.getloadavg()
    return {
        "host_arch": platform.machine(),
        "hw_model": hw_model or platform.platform(),
        "cpu_count": os.cpu_count(),
        "load_avg_start": [round(x, 2) for x in load_start],
        "load_avg_end": [round(x, 2) for x in load_end],
        "ffmpeg_version": ver,
        "bench_bin_sha256": sha256_file(args.bin),
        "workload": {
            "source": "1920x1080 H.264 High fMP4 testsrc2",
            "frames": args.frames,
            "fps": args.fps,
            "source_verified_frames": src_frames,
            "outputs": ["1280x720 H.264 @ 2.5 Mbps", "854x480 H.264 @ 1.2 Mbps"],
        },
        "cold": cold,
        "warm_summary": {
            "sapflow": median_summary(sap_rows),
            "ffmpeg": median_summary(ff_rows),
        },
        "warm_pairs": warm_pairs,
    }


def run_remote(args: argparse.Namespace) -> dict:
    script_path = os.path.abspath(__file__)
    bin_path = os.path.abspath(args.bin)
    if not os.path.isfile(bin_path):
        raise FileNotFoundError(f"benchmark binary not found: {bin_path}")

    git_rev = subprocess.run(
        ["git", "rev-parse", "--short", "HEAD"], check=False, capture_output=True, text=True
    ).stdout.strip()
    local_sha = sha256_file(bin_path)

    remote_dir = subprocess.run(
        ["ssh", args.remote_host, "mktemp -d ~/sapflow-hw-bench-XXXXXX"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()
    try:
        subprocess.run(
            ["scp", "-q", bin_path, script_path, f"{args.remote_host}:{remote_dir}/"],
            check=True,
        )
        remote_bin = f"{remote_dir}/{os.path.basename(bin_path)}"
        remote_script = f"{remote_dir}/{os.path.basename(script_path)}"
        cmd = (
            'PATH="/opt/homebrew/bin:/usr/local/bin:$PATH" '
            f"python3 {shlex.quote(remote_script)} "
            f"--bin {shlex.quote(remote_bin)} "
            f"--ffmpeg {shlex.quote(args.ffmpeg)} "
            f"--frames {args.frames} --fps {args.fps} --pairs {args.pairs}"
        )
        proc = subprocess.run(
            ["ssh", args.remote_host, cmd],
            check=True,
            capture_output=True,
            text=True,
        )
        payload = json.loads(proc.stdout)
        payload["git_revision"] = git_rev
        assert payload["bench_bin_sha256"] == local_sha
        return payload
    finally:
        subprocess.run(
            ["ssh", args.remote_host, f"rm -rf {shlex.quote(remote_dir)}"],
            check=False,
        )


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin", required=True)
    parser.add_argument("--ffmpeg", default="ffmpeg")
    parser.add_argument("--remote-host", default="")
    parser.add_argument("--frames", type=int, default=300)
    parser.add_argument("--fps", type=int, default=30)
    parser.add_argument("--pairs", type=int, default=4)
    parser.add_argument("--json", default="")
    args = parser.parse_args()

    payload = run_remote(args) if args.remote_host else run_worker(args)
    rendered = json.dumps(payload, indent=2)
    if args.json:
        with open(args.json, "w", encoding="utf-8") as f:
            f.write(rendered + "\n")
    print(rendered)


if __name__ == "__main__":
    main()
