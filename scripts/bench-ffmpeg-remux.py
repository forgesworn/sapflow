#!/usr/bin/env python3
"""Head-to-head live remux benchmark: Sapflow versus FFmpeg (Milestone 1).

Measures paired alternating trials across three workloads on generated H.264+AAC
and H.264+Opus streams:
  1. Single-stream live remux (SRT, RTMP, and H.264+Opus fMP4 batch throughput),
     with independent ffmpeg -v error -xerror -f framemd5 decode verification.
  2. Multi-stream server density (10 and 50 concurrent live RTMP streams).
  3. Isolated framing micro-benchmarks (remux-hotpath-bench, mpegts-mux-bench,
     FFmpeg -c copy TS/FLV->fMP4, and optional Linux LD_PRELOAD allocation counts).

Supports --remote-host <ssh-host> to transfer only compiled release binaries
and this script to a remote test host (such as the Apple M4 Max), run the
campaign, retrieve the compact JSON receipt, and delete all remote scratch.
"""

from __future__ import annotations

import argparse
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import resource
import shlex
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request


ALLOC_C_SOURCE = r"""
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <stdatomic.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static void *(*real_malloc)(size_t) = NULL;
static void *(*real_calloc)(size_t, size_t) = NULL;
static void *(*real_realloc)(void *, size_t) = NULL;
static int (*real_posix_memalign)(void **, size_t, size_t) = NULL;
static void *(*real_aligned_alloc)(size_t, size_t) = NULL;
static void (*real_free)(void *) = NULL;

static atomic_ulong g_allocs = 0;
static atomic_ulong g_bytes = 0;
static __thread int g_in_hook = 0;
static unsigned char g_boot[65536];
static atomic_size_t g_boot_pos = 0;

static void init_syms(void) {
    if (__builtin_expect(real_malloc != NULL, 1)) return;
    g_in_hook = 1;
    real_malloc = (void *(*)(size_t))dlsym(RTLD_NEXT, "malloc");
    real_calloc = (void *(*)(size_t, size_t))dlsym(RTLD_NEXT, "calloc");
    real_realloc = (void *(*)(void *, size_t))dlsym(RTLD_NEXT, "realloc");
    real_posix_memalign = (int (*)(void **, size_t, size_t))dlsym(RTLD_NEXT, "posix_memalign");
    real_aligned_alloc = (void *(*)(size_t, size_t))dlsym(RTLD_NEXT, "aligned_alloc");
    real_free = (void (*)(void *))dlsym(RTLD_NEXT, "free");
    g_in_hook = 0;
}

void *malloc(size_t size) {
    init_syms();
    if (g_in_hook || !real_malloc) {
        size_t off = atomic_fetch_add(&g_boot_pos, (size + 15) & ~(size_t)15);
        if (off + size <= sizeof(g_boot)) return g_boot + off;
        return NULL;
    }
    atomic_fetch_add(&g_allocs, 1);
    atomic_fetch_add(&g_bytes, size);
    return real_malloc(size);
}

void *calloc(size_t nmemb, size_t size) {
    if (!real_calloc) {
        size_t total = nmemb * size;
        size_t off = atomic_fetch_add(&g_boot_pos, (total + 15) & ~(size_t)15);
        if (off + total <= sizeof(g_boot)) {
            memset(g_boot + off, 0, total);
            return g_boot + off;
        }
        return NULL;
    }
    init_syms();
    if (g_in_hook) return real_calloc(nmemb, size);
    atomic_fetch_add(&g_allocs, 1);
    atomic_fetch_add(&g_bytes, nmemb * size);
    return real_calloc(nmemb, size);
}

void *realloc(void *ptr, size_t size) {
    init_syms();
    if (ptr >= (void *)g_boot && ptr < (void *)(g_boot + sizeof(g_boot))) {
        void *p = malloc(size);
        if (p) memcpy(p, ptr, size);
        return p;
    }
    if (g_in_hook || !real_realloc) return NULL;
    atomic_fetch_add(&g_allocs, 1);
    atomic_fetch_add(&g_bytes, size);
    return real_realloc(ptr, size);
}

int posix_memalign(void **memptr, size_t alignment, size_t size) {
    init_syms();
    if (g_in_hook || !real_posix_memalign) return 12;
    atomic_fetch_add(&g_allocs, 1);
    atomic_fetch_add(&g_bytes, size);
    return real_posix_memalign(memptr, alignment, size);
}

void *aligned_alloc(size_t alignment, size_t size) {
    init_syms();
    if (g_in_hook || !real_aligned_alloc) return NULL;
    atomic_fetch_add(&g_allocs, 1);
    atomic_fetch_add(&g_bytes, size);
    return real_aligned_alloc(alignment, size);
}

void free(void *ptr) {
    if (!ptr) return;
    if (ptr >= (void *)g_boot && ptr < (void *)(g_boot + sizeof(g_boot))) return;
    init_syms();
    if (real_free) real_free(ptr);
}

__attribute__((destructor)) static void dump_alloc_stats(void) {
    const char *path = getenv("SF_ALLOC_OUT");
    if (!path || !*path) return;
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    if (fd < 0) return;
    char buf[128];
    int n = snprintf(buf, sizeof(buf), "{\"allocs\":%lu,\"bytes\":%lu}\n",
                     atomic_load(&g_allocs), atomic_load(&g_bytes));
    if (n > 0) {
        ssize_t unused = write(fd, buf, (size_t)n);
        (void)unused;
    }
    close(fd);
}
"""


def raise_nofile(target: int = 16384) -> int:
    try:
        soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
        desired = min(target, hard) if hard != resource.RLIM_INFINITY else target
        if desired > soft:
            resource.setrlimit(resource.RLIMIT_NOFILE, (desired, hard))
        return resource.getrlimit(resource.RLIMIT_NOFILE)[0]
    except (OSError, ValueError):
        return 0


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        while True:
            chunk = fh.read(1 << 20)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def free_port(kind: int) -> int:
    with socket.socket(socket.AF_INET, kind) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def free_ports(kind: int, count: int) -> list[int]:
    sockets = []
    ports = []
    try:
        for _ in range(count):
            s = socket.socket(socket.AF_INET, kind)
            s.bind(("127.0.0.1", 0))
            sockets.append(s)
            ports.append(s.getsockname()[1])
    finally:
        for s in sockets:
            s.close()
    return ports


def cpu_seconds(pid: int) -> float:
    stat = Path(f"/proc/{pid}/stat")
    if stat.exists():
        fields = stat.read_text().rsplit(")", 1)[1].split()
        return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")
    value = subprocess.check_output(
        ["ps", "-o", "time=", "-p", str(pid)], text=True
    ).strip()
    total = 0.0
    for part in value.replace("-", ":").split(":"):
        total = total * 60.0 + float(part)
    return total


def rss_mib(pid: int) -> float:
    status = Path(f"/proc/{pid}/status")
    if status.exists():
        for line in status.read_text().splitlines():
            if line.startswith("VmRSS:"):
                return int(line.split()[1]) / 1024.0
    value = subprocess.check_output(
        ["ps", "-o", "rss=", "-p", str(pid)], text=True
    ).strip()
    return int(value) / 1024.0


def peak_rss_mib(pid: int) -> float:
    status = Path(f"/proc/{pid}/status")
    if status.exists():
        for line in status.read_text().splitlines():
            if line.startswith("VmHWM:"):
                return int(line.split()[1]) / 1024.0
    return rss_mib(pid)


def percentile_sorted(values: list[float], pct: float) -> float:
    if not values:
        return 0.0
    idx = max(0, min(len(values) - 1, int((len(values) * pct + 99.9999) // 100) - 1))
    return values[idx]


def summarise_pairs(pairs: list[dict], metric: str, left: str, right: str) -> dict:
    left_vals = [p[left][metric] for p in pairs]
    right_vals = [p[right][metric] for p in pairs]
    left_sorted = sorted(left_vals)
    right_sorted = sorted(right_vals)
    left_wins = sum(1 for a, b in zip(left_vals, right_vals) if a < b)
    return {
        "pairs": len(pairs),
        left: {
            "median": round(statistics.median(left_vals), 3),
            "p99": round(percentile_sorted(left_sorted, 99), 3),
            "min": round(min(left_vals), 3),
            "max": round(max(left_vals), 3),
        },
        right: {
            "median": round(statistics.median(right_vals), 3),
            "p99": round(percentile_sorted(right_sorted, 99), 3),
            "min": round(min(right_vals), 3),
            "max": round(max(right_vals), 3),
        },
        f"{left}_lower_wins": left_wins,
    }


def alternating_order(left: str, right: str, count: int) -> list[tuple[str, str]]:
    if count <= 0 or count % 2 != 0:
        raise ValueError("pair count must be a positive even integer for balanced AB/BA order")
    return [(left, right) if i % 2 == 0 else (right, left) for i in range(count)]


def compute_alloc_delta(
    small_rounds: int,
    small_stats: dict,
    large_rounds: int,
    large_stats: dict,
    parts_per_round: int,
) -> dict:
    delta_rounds = large_rounds - small_rounds
    if delta_rounds <= 0 or parts_per_round <= 0:
        raise ValueError("invalid round or part counts for allocation delta")
    delta_allocs = large_stats["allocs"] - small_stats["allocs"]
    delta_bytes = large_stats["bytes"] - small_stats["bytes"]
    denom = delta_rounds * parts_per_round
    return {
        "allocs_per_part": round(delta_allocs / denom, 3),
        "bytes_per_part": round(delta_bytes / denom, 1),
        "delta_allocs": delta_allocs,
        "delta_bytes": delta_bytes,
    }


def ffmpeg_has_srt(ffmpeg: str) -> bool:
    out = subprocess.check_output(
        [ffmpeg, "-hide_banner", "-protocols"], text=True, stderr=subprocess.STDOUT
    )
    in_input = False
    for line in out.splitlines():
        s = line.strip()
        if s == "Input:":
            in_input = True
            continue
        if s == "Output:":
            break
        if in_input and s == "srt":
            return True
    return False


def parse_ogg_opus_packets(ogg_bytes: bytes) -> list[bytes]:
    packets: list[bytes] = []
    current = bytearray()
    pos = 0
    while pos + 27 <= len(ogg_bytes):
        if ogg_bytes[pos : pos + 4] != b"OggS":
            raise ValueError("invalid OggS capture pattern")
        seg_count = ogg_bytes[pos + 26]
        table_end = pos + 27 + seg_count
        if table_end > len(ogg_bytes):
            raise ValueError("truncated Ogg segment table")
        table = ogg_bytes[pos + 27 : table_end]
        body_pos = table_end
        for lacing in table:
            if body_pos + lacing > len(ogg_bytes):
                raise ValueError("truncated Ogg segment body")
            current.extend(ogg_bytes[body_pos : body_pos + lacing])
            body_pos += lacing
            if lacing < 255:
                packets.append(bytes(current))
                current.clear()
        pos = body_pos
    if len(packets) < 3 or not packets[0].startswith(b"OpusHead") or not packets[1].startswith(b"OpusTags"):
        raise ValueError("missing OpusHead or OpusTags in generated Ogg stream")
    return packets


def opus_packet_samples_48k(packet: bytes) -> int:
    if not packet:
        raise ValueError("empty Opus packet")
    toc = packet[0]
    cfg = toc >> 3
    if cfg < 12:
        frame_samples = (480, 960, 1920, 2880)[cfg & 0x03]
    elif cfg < 16:
        frame_samples = (480, 960)[cfg & 0x01]
    else:
        frame_samples = (120, 240, 480, 960)[cfg & 0x03]
    code = toc & 0x03
    if code == 0:
        frames = 1
    elif code in (1, 2):
        frames = 2
    else:
        if len(packet) < 2:
            raise ValueError("truncated code-3 Opus packet")
        frames = packet[1] & 0x3f
    return frame_samples * frames


def generate_fixtures(work: Path, ffmpeg: str, ffprobe: str) -> dict:
    clips = work / "clips"
    clips.mkdir(parents=True, exist_ok=True)
    ts_path = clips / "clip-h264-aac.ts"
    flv_path = clips / "clip-h264-aac.flv"
    hevc_ts_path = clips / "clip-hevc-aac.ts"
    hevc_flv_path = clips / "clip-hevc-aac.flv"
    av1_flv_path = clips / "clip-av1-opus.flv"
    h264_opus_ts_path = clips / "clip-h264-opus.ts"
    mkv_opus = clips / "clip-h264-opus.mkv"
    opus_raw = clips / "clip-h264-opus.sfopraw1"

    subprocess.run(
        [
            ffmpeg, "-nostdin", "-loglevel", "error", "-y",
            "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30:d=30",
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:d=30",
            "-c:v", "libx264", "-preset", "veryfast", "-tune", "zerolatency",
            "-pix_fmt", "yuv420p", "-g", "30", "-keyint_min", "30",
            "-sc_threshold", "0", "-bf", "0",
            "-b:v", "2500k", "-maxrate", "2500k", "-bufsize", "5000k",
            "-c:a", "aac", "-ac", "2", "-b:a", "128k",
            "-f", "mpegts", str(ts_path),
        ],
        check=True,
    )
    subprocess.run(
        [
            ffmpeg, "-nostdin", "-loglevel", "error", "-y",
            "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30:d=30",
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:d=30",
            "-c:v", "libx264", "-preset", "veryfast", "-tune", "zerolatency",
            "-pix_fmt", "yuv420p", "-g", "30", "-keyint_min", "30",
            "-sc_threshold", "0", "-bf", "0",
            "-b:v", "2500k", "-maxrate", "2500k", "-bufsize", "5000k",
            "-c:a", "aac", "-ac", "2", "-b:a", "128k",
            "-f", "flv", str(flv_path),
        ],
        check=True,
    )
    subprocess.run(
        [
            ffmpeg, "-nostdin", "-loglevel", "error", "-y",
            "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30:d=30",
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:d=30",
            "-c:v", "libx264", "-preset", "veryfast", "-tune", "zerolatency",
            "-pix_fmt", "yuv420p", "-g", "30", "-keyint_min", "30",
            "-sc_threshold", "0", "-bf", "0",
            "-b:v", "2500k", "-maxrate", "2500k", "-bufsize", "5000k",
            "-c:a", "libopus", "-ac", "2", "-b:a", "128k", "-frame_duration", "20",
            "-f", "matroska", str(mkv_opus),
        ],
        check=True,
    )
    subprocess.run(
        [
            ffmpeg, "-nostdin", "-loglevel", "error", "-y",
            "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30:d=30",
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:d=30",
            "-c:v", "libx265", "-preset", "ultrafast",
            "-x265-params", "keyint=30:min-keyint=30:scenecut=0:bframes=0:open-gop=0:repeat-headers=1",
            "-pix_fmt", "yuv420p",
            "-b:v", "2500k", "-maxrate", "2500k", "-bufsize", "5000k",
            "-c:a", "aac", "-ac", "2", "-b:a", "128k",
            "-f", "mpegts", str(hevc_ts_path),
        ],
        check=True,
    )
    subprocess.run(
        [
            ffmpeg, "-nostdin", "-loglevel", "error", "-y",
            "-i", str(hevc_ts_path), "-c", "copy", "-bsf:a", "aac_adtstoasc",
            "-f", "flv", str(hevc_flv_path),
        ],
        check=True,
    )
    subprocess.run(
        [
            ffmpeg, "-nostdin", "-loglevel", "error", "-y",
            "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30:d=30",
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:d=30",
            "-c:v", "libsvtav1", "-preset", "12", "-g", "30", "-pix_fmt", "yuv420p",
            "-c:a", "libopus", "-ac", "2", "-b:a", "128k", "-frame_duration", "20",
            "-f", "flv", str(av1_flv_path),
        ],
        check=True,
    )
    subprocess.run(
        [
            ffmpeg, "-nostdin", "-loglevel", "error", "-y",
            "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30:d=30",
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:d=30",
            "-c:v", "libx264", "-preset", "veryfast", "-tune", "zerolatency",
            "-pix_fmt", "yuv420p", "-g", "30", "-keyint_min", "30",
            "-sc_threshold", "0", "-bf", "0",
            "-b:v", "2500k", "-maxrate", "2500k", "-bufsize", "5000k",
            "-c:a", "libopus", "-ac", "2", "-b:a", "128k", "-frame_duration", "20",
            "-f", "mpegts", str(h264_opus_ts_path),
        ],
        check=True,
    )

    h264_es = clips / "opus_v.h264"
    opus_ogg = clips / "opus_a.ogg"
    try:
        subprocess.run(
            [
                ffmpeg, "-nostdin", "-loglevel", "error", "-y",
                "-i", str(mkv_opus), "-c:v", "copy", "-an", "-f", "h264", str(h264_es),
            ],
            check=True,
        )
        subprocess.run(
            [
                ffmpeg, "-nostdin", "-loglevel", "error", "-y",
                "-i", str(mkv_opus), "-vn", "-c:a", "copy", "-f", "ogg", str(opus_ogg),
            ],
            check=True,
        )
        v_packets = json.loads(
            subprocess.check_output(
                [
                    ffprobe, "-v", "error", "-show_packets",
                    "-show_entries", "packet=pos,size", "-of", "json", str(h264_es),
                ],
                text=True,
            )
        )["packets"]
        v_bytes = h264_es.read_bytes()
        ogg_packets = parse_ogg_opus_packets(opus_ogg.read_bytes())
        head = ogg_packets[0]
        channels = head[9]
        audio_packets = ogg_packets[2:]

        records: list[tuple[int, int, int, bytes]] = []
        for idx, pkt in enumerate(v_packets):
            pos = int(pkt["pos"])
            size = int(pkt["size"])
            dts_90k = idx * 3000
            records.append((dts_90k, 0, dts_90k, v_bytes[pos : pos + size]))
        audio_samples = 0
        for pkt in audio_packets:
            pts_90k = audio_samples * 90000 // 48000
            records.append((pts_90k, 1, pts_90k, pkt))
            audio_samples += opus_packet_samples_48k(pkt)
        records.sort(key=lambda r: (r[0], r[1]))

        with opus_raw.open("wb") as fh:
            fh.write(b"SFOPRAW1")
            fh.write(bytes([channels]))
            fh.write(len(records).to_bytes(4, "big"))
            for dts_90k, kind, pts_90k, payload in records:
                fh.write(bytes([kind]))
                fh.write(int(dts_90k).to_bytes(8, "big", signed=True))
                fh.write(int(pts_90k).to_bytes(8, "big", signed=True))
                fh.write(len(payload).to_bytes(4, "big"))
                fh.write(payload)
    finally:
        h264_es.unlink(missing_ok=True)
        opus_ogg.unlink(missing_ok=True)

    return {
        "ts": ts_path,
        "flv": flv_path,
        "hevc_ts": hevc_ts_path,
        "hevc_flv": hevc_flv_path,
        "av1_flv": av1_flv_path,
        "h264_opus_ts": h264_opus_ts_path,
        "mkv_opus": mkv_opus,
        "opus_raw": opus_raw,
        "ts_bytes": ts_path.stat().st_size,
        "flv_bytes": flv_path.stat().st_size,
        "hevc_ts_bytes": hevc_ts_path.stat().st_size,
        "hevc_flv_bytes": hevc_flv_path.stat().st_size,
        "av1_flv_bytes": av1_flv_path.stat().st_size,
        "h264_opus_ts_bytes": h264_opus_ts_path.stat().st_size,
        "mkv_opus_bytes": mkv_opus.stat().st_size,
    }


def verify_ffmpeg_decode(ffmpeg: str, ffprobe: str, mp4_path: Path) -> dict:
    probe = json.loads(
        subprocess.check_output(
            [
                ffprobe, "-v", "error", "-show_streams",
                "-show_entries", "stream=codec_type,codec_name,nb_read_frames",
                "-count_frames", "-of", "json", str(mp4_path),
            ],
            text=True,
        )
    )
    out = subprocess.run(
        [ffmpeg, "-nostdin", "-v", "error", "-xerror", "-i", str(mp4_path), "-f", "framemd5", "-"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=True,
    )
    frame_lines = [line for line in out.stdout.splitlines() if line and not line.startswith("#")]
    if not frame_lines:
        raise RuntimeError(f"decoded zero frames from {mp4_path}")
    return {
        "file_bytes": mp4_path.stat().st_size,
        "decoded_frames": len(frame_lines),
        "streams": [
            {
                "codec_type": s.get("codec_type"),
                "codec_name": s.get("codec_name"),
                "nb_read_frames": s.get("nb_read_frames"),
            }
            for s in probe.get("streams", [])
        ],
    }


def parse_m3u8_next_seq(text: str) -> int | None:
    extinf = 0
    media_seq = 0
    for line in text.splitlines():
        if line.startswith("#EXT-X-MEDIA-SEQUENCE:"):
            try:
                media_seq = int(line.split(":", 1)[1].strip())
            except ValueError:
                return None
        elif line.startswith("#EXTINF:"):
            extinf += 1
    if extinf == 0:
        return None
    return media_seq + extinf


def run_w1_live_trial(
    treatment: str,
    protocol: str,
    sapflow_bin: Path,
    ffmpeg: str,
    srt_tx: str | None,
    has_srt: bool,
    clip: Path,
    secs: int,
    warmup_secs: int,
    verify_decode: bool,
    ffprobe: str,
    audio_codec: str = "aac",
) -> dict:
    with tempfile.TemporaryDirectory(prefix=f"sf-w1-{protocol}-{treatment}-") as td:
        work = Path(td)
        rec_dir = work / "rec"
        hls_dir = work / "hls"
        rec_dir.mkdir()
        hls_dir.mkdir()
        children: list[subprocess.Popen] = []
        logs: list = []

        def spawn(cmd: list[str], name: str, env=None, stdin=subprocess.DEVNULL, stdout=None):
            log_fh = (work / f"{name}.log").open("w+")
            logs.append(log_fh)
            p = subprocess.Popen(
                cmd,
                stdin=stdin,
                stdout=log_fh if stdout is None else stdout,
                stderr=log_fh,
                env=env,
            )
            children.append(p)
            return p, log_fh

        try:
            receivers: list[subprocess.Popen] = []
            http_port = free_port(socket.SOCK_STREAM)
            media_port = free_port(socket.SOCK_DGRAM if protocol == "srt" else socket.SOCK_STREAM)
            unused_udp = free_port(socket.SOCK_DGRAM)
            started = time.monotonic()

            if treatment == "sapflow":
                env = {k: v for k, v in os.environ.items() if not k.startswith("SAPFLOW_")}
                env.update(
                    SAPFLOW_OPEN_PUBLISH="1",
                    SAPFLOW_HTTP_ADDR=f"127.0.0.1:{http_port}",
                    SAPFLOW_SRT_ADDR=f"127.0.0.1:{media_port if protocol == 'srt' else unused_udp}",
                    SAPFLOW_RTMP_ADDR=f"127.0.0.1:{media_port}" if protocol == "rtmp" else "off",
                    SAPFLOW_RECORDINGS=str(rec_dir),
                    SAPFLOW_RECORD_MIN_FREE_GB="0",
                    SAPFLOW_RECONNECT_GRACE="0",
                    SAPFLOW_HEALTH_INTERVAL="0",
                    RUST_LOG="error",
                )
                srv, _ = spawn([str(sapflow_bin)], "sapflow", env=env)
                receivers.append(srv)
                deadline = time.monotonic() + 10.0
                while True:
                    if srv.poll() is not None:
                        raise RuntimeError("sapflow exited before listening")
                    try:
                        with socket.create_connection(("127.0.0.1", http_port), timeout=0.2):
                            break
                    except OSError:
                        if time.monotonic() > deadline:
                            raise RuntimeError("sapflow HTTP listen timeout")
                        time.sleep(0.05)
                time.sleep(0.1)
            else:
                if protocol == "srt":
                    bsf = ["-bsf:a", "aac_adtstoasc"] if audio_codec == "aac" else []
                    if has_srt:
                        srv, _ = spawn(
                            [
                                ffmpeg, "-nostdin", "-loglevel", "error",
                                "-i", f"srt://127.0.0.1:{media_port}?mode=listener&latency=200000",
                                "-c", "copy", *bsf,
                                "-f", "hls", "-hls_segment_type", "fmp4",
                                "-hls_time", "1", "-hls_list_size", "24",
                                "-hls_flags", "delete_segments+independent_segments+temp_file",
                                "-hls_segment_filename", str(hls_dir / "seg_%05d.m4s"),
                                "-hls_fmp4_init_filename", "init.mp4",
                                str(hls_dir / "stream.m3u8"),
                            ],
                            "ffmpeg-srt",
                        )
                        receivers.append(srv)
                    else:
                        if not srt_tx:
                            raise RuntimeError("srt-live-transmit missing for FFmpeg SRT listener")
                        pipe_r, pipe_w = os.pipe()
                        tx, _ = spawn(
                            [
                                srt_tx, "-q", "-c", "1316",
                                f"srt://:{media_port}?mode=listener&latency=200",
                                "file://con",
                            ],
                            "srt-rx",
                            stdout=pipe_w,
                        )
                        os.close(pipe_w)
                        srv, _ = spawn(
                            [
                                ffmpeg, "-nostdin", "-loglevel", "error",
                                "-f", "mpegts", "-i", "pipe:0",
                                "-c", "copy", *bsf,
                                "-f", "hls", "-hls_segment_type", "fmp4",
                                "-hls_time", "1", "-hls_list_size", "24",
                                "-hls_flags", "delete_segments+independent_segments+temp_file",
                                "-hls_segment_filename", str(hls_dir / "seg_%05d.m4s"),
                                "-hls_fmp4_init_filename", "init.mp4",
                                str(hls_dir / "stream.m3u8"),
                            ],
                            "ffmpeg-pipe",
                            stdin=pipe_r,
                        )
                        os.close(pipe_r)
                        receivers.extend([tx, srv])
                else:
                    srv, _ = spawn(
                        [
                            ffmpeg, "-nostdin", "-loglevel", "error",
                            "-listen", "1", "-f", "flv",
                            "-i", f"rtmp://127.0.0.1:{media_port}/live/event-bench",
                            "-c", "copy", "-f", "hls", "-hls_segment_type", "fmp4",
                            "-hls_time", "1", "-hls_list_size", "24",
                            "-hls_flags", "delete_segments+independent_segments+temp_file",
                            "-hls_segment_filename", str(hls_dir / "seg_%05d.m4s"),
                            "-hls_fmp4_init_filename", "init.mp4",
                            str(hls_dir / "stream.m3u8"),
                        ],
                        "ffmpeg-rtmp",
                    )
                    receivers.append(srv)
                time.sleep(0.3)

            pub_start = time.monotonic()
            if protocol == "srt":
                if not srt_tx:
                    raise RuntimeError("srt-live-transmit missing for SRT publisher")
                pub_udp = free_port(socket.SOCK_DGRAM)
                spawn(
                    [
                        srt_tx, "-q", f"udp://127.0.0.1:{pub_udp}",
                        f"srt://127.0.0.1:{media_port}?streamid=publish:live/event-bench",
                    ],
                    "pub-srt",
                )
                time.sleep(0.15)
                pub_start = time.monotonic()
                spawn(
                    [
                        ffmpeg, "-nostdin", "-loglevel", "error",
                        "-re", "-stream_loop", "-1", "-i", str(clip),
                        "-c", "copy", "-f", "mpegts",
                        f"udp://127.0.0.1:{pub_udp}?pkt_size=1316",
                    ],
                    "pub-ff",
                )
            else:
                spawn(
                    [
                        ffmpeg, "-nostdin", "-loglevel", "error",
                        "-re", "-stream_loop", "-1", "-i", str(clip),
                        "-c", "copy", "-f", "flv",
                        f"rtmp://127.0.0.1:{media_port}/live/event-bench",
                    ],
                    "pub-rtmp",
                )

            # Cold metric: time to first playable segment in the playlist.
            ready_deadline = pub_start + 15.0
            first_seg_s = None
            last_seq = 0
            seg_times: list[float] = []
            while time.monotonic() < ready_deadline:
                for r in receivers:
                    if r.poll() is not None:
                        raise RuntimeError(f"{treatment} receiver exited during cold startup")
                if treatment == "sapflow":
                    try:
                        with urllib.request.urlopen(
                            f"http://127.0.0.1:{http_port}/live/event-bench/stream.m3u8",
                            timeout=1.0,
                        ) as resp:
                            text = resp.read().decode()
                    except (urllib.error.URLError, OSError):
                        text = ""
                else:
                    m3u8 = hls_dir / "stream.m3u8"
                    text = m3u8.read_text() if m3u8.exists() else ""
                seq_first = parse_m3u8_next_seq(text)
                if seq_first is not None:
                    now = time.monotonic()
                    first_seg_s = now - pub_start
                    last_seq = seq_first
                    seg_times.append(now)
                    break
                time.sleep(0.05)

            if first_seg_s is None:
                tails = []
                for p in sorted(work.glob("*.log")):
                    t = p.read_text(errors="replace").strip()
                    if t:
                        tails.append(f"=== {p.name} ===\n" + "\n".join(t.splitlines()[-10:]))
                detail = ("\n" + "\n".join(tails)) if tails else ""
                raise RuntimeError(
                    f"{treatment} {protocol} timed out waiting for first segment ({clip.name}){detail}"
                )

            # Warm-up window before steady-state measurement.
            time.sleep(warmup_secs)

            # Steady-state warm window.
            w_start = time.monotonic()
            cpu_before = sum(cpu_seconds(r.pid) for r in receivers)
            peak_rss = sum(peak_rss_mib(r.pid) for r in receivers)
            w_end = w_start + secs
            while time.monotonic() < w_end:
                for r in receivers:
                    if r.poll() is not None:
                        raise RuntimeError(f"{treatment} receiver exited during steady window")
                peak_rss = max(peak_rss, sum(peak_rss_mib(r.pid) for r in receivers))
                if treatment == "sapflow":
                    try:
                        with urllib.request.urlopen(
                            f"http://127.0.0.1:{http_port}/live/event-bench/stream.m3u8",
                            timeout=1.0,
                        ) as resp:
                            text = resp.read().decode()
                    except (urllib.error.URLError, OSError):
                        text = ""
                else:
                    m3u8 = hls_dir / "stream.m3u8"
                    text = m3u8.read_text() if m3u8.exists() else ""
                seq_now = parse_m3u8_next_seq(text)
                if seq_now is not None and seq_now > last_seq:
                    last_seq = seq_now
                    seg_times.append(time.monotonic())
                time.sleep(0.1)

            elapsed = time.monotonic() - w_start
            cpu_after = sum(cpu_seconds(r.pid) for r in receivers)
            cpu_pct = (cpu_after - cpu_before) / elapsed * 100.0
            intervals_ms = sorted(
                (b - a) * 1000.0 for a, b in zip(seg_times, seg_times[1:])
            )

            # For FFmpeg, snapshot init.mp4 + committed HLS segments BEFORE stopping
            # the publisher so SIGTERM on the sender never flushes a half-frame tail.
            ff_cat_mp4 = None
            if verify_decode and treatment == "ffmpeg":
                init_mp4 = hls_dir / "init.mp4"
                m3u8_path = hls_dir / "stream.m3u8"
                segs = []
                if m3u8_path.exists():
                    for line in m3u8_path.read_text().splitlines():
                        s = line.strip()
                        if s and not s.startswith("#"):
                            p = hls_dir / s
                            if p.exists():
                                segs.append(p)
                if not init_mp4.exists() or not segs:
                    raise RuntimeError("ffmpeg produced no committed fMP4 HLS segments for decode verification")
                ff_cat_mp4 = work / "ffmpeg-cat.mp4"
                with ff_cat_mp4.open("wb") as out_fh:
                    out_fh.write(init_mp4.read_bytes())
                    for s in segs:
                        out_fh.write(s.read_bytes())

            # Stop publisher cleanly first so Sapflow finalises its recording.
            for c in children:
                if c not in receivers and c.poll() is None:
                    c.terminate()
            for c in children:
                if c not in receivers:
                    try:
                        c.wait(timeout=3)
                    except subprocess.TimeoutExpired:
                        c.kill()
                        c.wait(timeout=2)

            decode_receipt = None
            if verify_decode:
                if treatment == "sapflow":
                    # Wait briefly for SAPFLOW_RECONNECT_GRACE=0 to finalise the mp4.
                    rec_file = None
                    rec_deadline = time.monotonic() + 5.0
                    while time.monotonic() < rec_deadline:
                        mp4s = list(rec_dir.rglob("*.mp4"))
                        if mp4s:
                            rec_file = mp4s[0]
                            break
                        time.sleep(0.1)
                    # Stop Sapflow gracefully so it flushes any open writer.
                    for r in receivers:
                        if r.poll() is None:
                            r.terminate()
                            r.wait(timeout=5)
                    if rec_file is None:
                        raise RuntimeError("sapflow produced no recording for decode verification")
                    decode_receipt = verify_ffmpeg_decode(ffmpeg, ffprobe, rec_file)
                else:
                    for r in receivers:
                        if r.poll() is None:
                            r.terminate()
                            r.wait(timeout=5)
                    decode_receipt = verify_ffmpeg_decode(ffmpeg, ffprobe, ff_cat_mp4)

            return {
                "cold_first_segment_s": round(first_seg_s, 3),
                "cpu_pct": round(cpu_pct, 2),
                "peak_rss_mib": round(peak_rss, 2),
                "seg_interval_p50_ms": round(statistics.median(intervals_ms), 1) if intervals_ms else 0.0,
                "seg_interval_p99_ms": round(percentile_sorted(intervals_ms, 99), 1) if intervals_ms else 0.0,
                "total_wall_s": round(time.monotonic() - started, 2),
                "decode_verification": decode_receipt,
            }
        finally:
            for c in children:
                if c.poll() is None:
                    c.kill()
            for c in children:
                try:
                    c.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    pass
            for fh in logs:
                fh.close()


def run_w1_opus_batch(
    hotpath_bench: Path,
    ffmpeg: str,
    ffprobe: str,
    opus_raw: Path,
    mkv_opus: Path,
    pairs: int,
) -> dict:
    with tempfile.TemporaryDirectory(prefix="sf-w1-opus-") as td:
        work = Path(td)
        sap_mp4 = work / "sap-opus.mp4"
        ff_mp4 = work / "ff-opus.mp4"

        # Independent decode verification once for both outputs.
        subprocess.run(
            [
                str(hotpath_bench),
                "--opus-raw", str(opus_raw),
                "--stage", "opus-fmp4",
                "--warmup", "1",
                "--rounds", "1",
                "--dump-opus-fmp4", str(sap_mp4),
            ],
            check=True,
            stdout=subprocess.PIPE,
        )
        subprocess.run(
            [
                ffmpeg, "-nostdin", "-loglevel", "error", "-y",
                "-i", str(mkv_opus), "-c", "copy",
                "-movflags", "frag_keyframe+empty_moov+default_base_moof",
                "-f", "mp4", str(ff_mp4),
            ],
            check=True,
        )
        sap_decode = verify_ffmpeg_decode(ffmpeg, ffprobe, sap_mp4)
        ff_decode = verify_ffmpeg_decode(ffmpeg, ffprobe, ff_mp4)

        def measure_child(cmd: list[str]) -> dict:
            t0 = time.monotonic()
            proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            _, status, ru = os.wait4(proc.pid, 0)
            wall_ms = (time.monotonic() - t0) * 1000.0
            if os.WIFSIGNALED(status) or os.WEXITSTATUS(status) != 0:
                err = proc.stderr.read().decode() if proc.stderr else ""
                raise RuntimeError(f"opus batch child failed ({status}): {err}")
            if proc.stdout:
                proc.stdout.close()
            if proc.stderr:
                proc.stderr.close()
            cpu_ms = (ru.ru_utime + ru.ru_stime) * 1000.0
            # macOS ru_maxrss is bytes; Linux ru_maxrss is KiB.
            div = (1024.0 * 1024.0) if platform.system() == "Darwin" else 1024.0
            return {
                "wall_ms": round(wall_ms, 2),
                "cpu_ms": round(cpu_ms, 2),
                "peak_rss_mib": round(ru.ru_maxrss / div, 2),
            }

        pair_rows = []
        for first, second in alternating_order("sapflow", "ffmpeg", pairs):
            row = {}
            for tool in (first, second):
                if tool == "sapflow":
                    row["sapflow"] = measure_child(
                        [
                            str(hotpath_bench),
                            "--opus-raw", str(opus_raw),
                            "--stage", "opus-fmp4",
                            "--warmup", "1",
                            "--rounds", "10",
                        ]
                    )
                else:
                    # Run 10 FFmpeg remuxes inside one subshell? No: measure 1 invocation
                    # or 10 sequential invocations cleanly; time 10 invocations for parity
                    # with --rounds 10 (plus warm-up 1).
                    t_w = time.monotonic()
                    subprocess.run(
                        [
                            ffmpeg, "-nostdin", "-loglevel", "error", "-y",
                            "-i", str(mkv_opus), "-c", "copy",
                            "-movflags", "frag_keyframe+empty_moov+default_base_moof",
                            "-f", "mp4", str(ff_mp4),
                        ],
                        check=True,
                    )
                    _ = t_w
                    total_wall = 0.0
                    total_cpu = 0.0
                    max_rss = 0.0
                    for _ in range(10):
                        r = measure_child(
                            [
                                ffmpeg, "-nostdin", "-loglevel", "error", "-y",
                                "-i", str(mkv_opus), "-c", "copy",
                                "-movflags", "frag_keyframe+empty_moov+default_base_moof",
                                "-f", "mp4", str(ff_mp4),
                            ]
                        )
                        total_wall += r["wall_ms"]
                        total_cpu += r["cpu_ms"]
                        max_rss = max(max_rss, r["peak_rss_mib"])
                    row["ffmpeg"] = {
                        "wall_ms": round(total_wall, 2),
                        "cpu_ms": round(total_cpu, 2),
                        "peak_rss_mib": round(max_rss, 2),
                    }
            pair_rows.append(row)

        return {
            "pairs": pair_rows,
            "summary": {
                "wall_ms_10x": summarise_pairs(pair_rows, "wall_ms", "sapflow", "ffmpeg"),
                "cpu_ms_10x": summarise_pairs(pair_rows, "cpu_ms", "sapflow", "ffmpeg"),
                "peak_rss_mib": summarise_pairs(pair_rows, "peak_rss_mib", "sapflow", "ffmpeg"),
            },
            "decode_verification": {"sapflow": sap_decode, "ffmpeg": ff_decode},
        }


def run_w2_density_trial(
    treatment: str,
    streams: int,
    sapflow_bin: Path,
    ffmpeg: str,
    flv_clip: Path,
    secs: int,
) -> dict:
    with tempfile.TemporaryDirectory(prefix=f"sf-w2-{streams}-{treatment}-") as td:
        work = Path(td)
        rec_dir = work / "rec"
        rec_dir.mkdir()
        children: list[subprocess.Popen] = []
        logs: list = []

        def spawn(cmd: list[str], name: str, env=None):
            log_fh = (work / f"{name}.log").open("w+")
            logs.append(log_fh)
            p = subprocess.Popen(
                cmd,
                stdin=subprocess.DEVNULL,
                stdout=log_fh,
                stderr=log_fh,
                env=env,
            )
            children.append(p)
            return p

        try:
            receivers: list[subprocess.Popen] = []
            http_port = free_port(socket.SOCK_STREAM)
            hls_dirs: list[Path] = []
            if treatment == "sapflow":
                rtmp_port = free_port(socket.SOCK_STREAM)
                unused_udp = free_port(socket.SOCK_DGRAM)
                env = {k: v for k, v in os.environ.items() if not k.startswith("SAPFLOW_")}
                env.update(
                    SAPFLOW_OPEN_PUBLISH="1",
                    SAPFLOW_HTTP_ADDR=f"127.0.0.1:{http_port}",
                    SAPFLOW_SRT_ADDR=f"127.0.0.1:{unused_udp}",
                    SAPFLOW_RTMP_ADDR=f"127.0.0.1:{rtmp_port}",
                    SAPFLOW_MAX_PUBLISHERS=str(max(64, streams)),
                    SAPFLOW_MAX_PRESENTATIONS=str(max(256, 4 * streams)),
                    SAPFLOW_MAX_FRAGMENT_BYTES=str(4 << 30),
                    SAPFLOW_MAX_RETAINED_BYTES=str(1 << 30),
                    SAPFLOW_RECORDINGS=str(rec_dir),
                    SAPFLOW_RECORD_MIN_FREE_GB="0",
                    SAPFLOW_RECONNECT_GRACE="0",
                    SAPFLOW_HEALTH_INTERVAL="0",
                    RUST_LOG="error",
                )
                srv = spawn([str(sapflow_bin)], "sapflow", env=env)
                receivers.append(srv)
                deadline = time.monotonic() + 10.0
                while True:
                    if srv.poll() is not None:
                        raise RuntimeError("sapflow exited during W2 startup")
                    try:
                        with socket.create_connection(("127.0.0.1", http_port), timeout=0.2):
                            break
                    except OSError:
                        if time.monotonic() > deadline:
                            raise RuntimeError("sapflow W2 HTTP listen timeout")
                        time.sleep(0.05)
                ports = [rtmp_port] * streams
            else:
                ports = free_ports(socket.SOCK_STREAM, streams)
                for idx, port in enumerate(ports):
                    hdir = work / f"hls_{idx}"
                    hdir.mkdir()
                    hls_dirs.append(hdir)
                    srv = spawn(
                        [
                            ffmpeg, "-nostdin", "-loglevel", "error",
                            "-listen", "1", "-f", "flv",
                            "-i", f"rtmp://127.0.0.1:{port}/live/event-bench-{idx}",
                            "-c", "copy", "-f", "hls", "-hls_segment_type", "fmp4",
                            "-hls_time", "1", "-hls_list_size", "12",
                            "-hls_flags", "delete_segments+independent_segments+temp_file",
                            "-hls_segment_filename", str(hdir / "seg_%05d.m4s"),
                            "-hls_fmp4_init_filename", "init.mp4",
                            str(hdir / "stream.m3u8"),
                        ],
                        f"ff-rx-{idx}",
                    )
                    receivers.append(srv)
                time.sleep(0.5)

            # Stagger publisher launches (at most 4 unready streams in flight) so
            # both treatments ramp cleanly without tripping Sapflow's 8-stream
            # simultaneous-startup admission limit.
            ramp_start = time.monotonic()
            ready = [False] * streams
            launched = 0
            ready_deadline = ramp_start + max(35.0, streams * 1.5)
            while not all(ready):
                if time.monotonic() > ready_deadline:
                    raise RuntimeError(
                        f"W2 {treatment} {streams} streams readiness timeout "
                        f"({sum(ready)}/{streams} ready, {launched}/{streams} launched)"
                    )
                for r in receivers:
                    if r.poll() is not None:
                        raise RuntimeError(f"W2 {treatment} receiver exited during ramp")
                in_flight = sum(1 for i in range(launched) if not ready[i])
                while launched < streams and in_flight < 4:
                    port = ports[launched]
                    spawn(
                        [
                            ffmpeg, "-nostdin", "-loglevel", "error",
                            "-re", "-stream_loop", "-1", "-i", str(flv_clip),
                            "-c", "copy", "-f", "flv",
                            f"rtmp://127.0.0.1:{port}/live/event-bench-{launched}",
                        ],
                        f"pub-{launched}",
                    )
                    launched += 1
                    in_flight += 1
                for idx in range(launched):
                    if ready[idx]:
                        continue
                    if treatment == "sapflow":
                        try:
                            with urllib.request.urlopen(
                                f"http://127.0.0.1:{http_port}/live/event-bench-{idx}/stream.m3u8",
                                timeout=0.5,
                            ) as resp:
                                text = resp.read().decode()
                        except (urllib.error.URLError, OSError):
                            text = ""
                    else:
                        m3u8 = hls_dirs[idx] / "stream.m3u8"
                        text = m3u8.read_text() if m3u8.exists() else ""
                    if parse_m3u8_next_seq(text) is not None:
                        ready[idx] = True
                if not all(ready):
                    time.sleep(0.05)

            cold_ramp_s = time.monotonic() - ramp_start
            time.sleep(5.0)  # settle window

            w_start = time.monotonic()
            cpu_before = sum(cpu_seconds(r.pid) for r in receivers)
            peak_rss = sum(peak_rss_mib(r.pid) for r in receivers)
            w_end = w_start + secs
            while time.monotonic() < w_end:
                for r in receivers:
                    if r.poll() is not None:
                        raise RuntimeError(f"W2 {treatment} receiver exited during steady window")
                peak_rss = max(peak_rss, sum(peak_rss_mib(r.pid) for r in receivers))
                time.sleep(0.5)

            elapsed = time.monotonic() - w_start
            cpu_after = sum(cpu_seconds(r.pid) for r in receivers)
            cpu_pct = (cpu_after - cpu_before) / elapsed * 100.0
            return {
                "cold_all_ready_s": round(cold_ramp_s, 3),
                "cpu_pct": round(cpu_pct, 2),
                "peak_rss_mib": round(peak_rss, 2),
                "receiver_processes": len(receivers),
                "failed_streams": 0,
            }
        finally:
            for c in children:
                if c.poll() is None:
                    c.kill()
            for c in children:
                try:
                    c.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    pass
            for fh in logs:
                fh.close()


def compile_alloc_counter(work: Path) -> Path:
    cc = shutil.which("cc") or shutil.which("gcc") or shutil.which("clang")
    if not cc:
        raise RuntimeError("C compiler required for --count-allocs")
    src = work / "alloc_count.c"
    so = work / "liballoc_count.so"
    src.write_text(ALLOC_C_SOURCE)
    subprocess.run([cc, "-O2", "-shared", "-fPIC", str(src), "-o", str(so), "-ldl"], check=True)
    return so


def run_w3_micro(
    hotpath_bench: Path,
    mpegts_bench: Path,
    ffmpeg: str,
    ffprobe: str,
    fixtures: dict,
    rounds: int,
    count_allocs: bool,
) -> dict:
    with tempfile.TemporaryDirectory(prefix="sf-w3-") as td:
        work = Path(td)
        dump_ts = work / "ts-sap.mp4"
        dump_flv = work / "flv-sap.mp4"
        proc = subprocess.run(
            [
                str(hotpath_bench),
                "--ts", str(fixtures["ts"]),
                "--flv", str(fixtures["flv"]),
                "--opus-raw", str(fixtures["opus_raw"]),
                "--hevc-ts", str(fixtures["hevc_ts"]),
                "--av1-flv", str(fixtures["av1_flv"]),
                "--stage", "all",
                "--warmup", "2",
                "--rounds", str(rounds),
                "--dump-ts-fmp4", str(dump_ts),
                "--dump-flv-fmp4", str(dump_flv),
            ],
            check=True,
            capture_output=True,
            text=True,
        )
        stages = [json.loads(line) for line in proc.stdout.splitlines() if line.strip()]
        ts_decode = verify_ffmpeg_decode(ffmpeg, ffprobe, dump_ts)
        flv_decode = verify_ffmpeg_decode(ffmpeg, ffprobe, dump_flv)

        # Also measure FFmpeg file-to-file remux CPU/wall on the same clips.
        ff_remux = {}
        for kind, src_path, in_fmt, need_bsf in [
            ("ts_to_fmp4", fixtures["ts"], "mpegts", True),
            ("flv_to_fmp4", fixtures["flv"], "flv", False),
            ("hevc_ts_to_fmp4", fixtures["hevc_ts"], "mpegts", True),
            ("hevc_flv_to_fmp4", fixtures["hevc_flv"], "flv", False),
            ("av1_flv_to_fmp4", fixtures["av1_flv"], "flv", False),
            ("h264_opus_ts_to_fmp4", fixtures["h264_opus_ts"], "mpegts", False),
        ]:
            out_mp4 = work / f"ff-{kind}.mp4"
            samples_wall = []
            samples_cpu = []
            for _ in range(5):
                t0 = time.monotonic()
                extra = ["-bsf:a", "aac_adtstoasc"] if need_bsf else []
                p = subprocess.Popen(
                    [
                        ffmpeg, "-nostdin", "-loglevel", "error", "-y",
                        "-f", in_fmt, "-i", str(src_path), "-c", "copy", *extra,
                        "-movflags", "frag_keyframe+empty_moov+default_base_moof",
                        "-f", "mp4", str(out_mp4),
                    ],
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.PIPE,
                )
                _, status, ru = os.wait4(p.pid, 0)
                wall_ms = (time.monotonic() - t0) * 1000.0
                if status != 0:
                    raise RuntimeError(f"ffmpeg {kind} failed: {p.stderr.read().decode()}")
                if p.stderr:
                    p.stderr.close()
                samples_wall.append(wall_ms)
                samples_cpu.append((ru.ru_utime + ru.ru_stime) * 1000.0)
            ff_remux[kind] = {
                "median_wall_ms": round(statistics.median(samples_wall), 2),
                "median_cpu_ms": round(statistics.median(samples_cpu), 2),
                "decode": verify_ffmpeg_decode(ffmpeg, ffprobe, out_mp4),
            }

        # Existing mpegts-mux-bench receipt for reference.
        mux_proc = subprocess.run(
            [str(mpegts_bench), "--iterations", "4000"],
            check=True,
            capture_output=True,
            text=True,
        )
        mux_rows = [json.loads(line) for line in mux_proc.stdout.splitlines() if line.strip()]

        alloc_rows = None
        if count_allocs:
            so = compile_alloc_counter(work)
            alloc_rows = {}
            for st in stages:
                name = st["stage"]
                parts = st["parts_per_round"]
                counts = {}
                for r_n in (5, 25):
                    out_json = work / f"alloc-{name}-{r_n}.json"
                    env = dict(os.environ)
                    env["LD_PRELOAD"] = str(so)
                    env["SF_ALLOC_OUT"] = str(out_json)
                    subprocess.run(
                        [
                            str(hotpath_bench),
                            "--ts", str(fixtures["ts"]),
                            "--flv", str(fixtures["flv"]),
                            "--opus-raw", str(fixtures["opus_raw"]),
                            "--hevc-ts", str(fixtures["hevc_ts"]),
                            "--av1-flv", str(fixtures["av1_flv"]),
                            "--stage", name,
                            "--warmup", "1",
                            "--rounds", str(r_n),
                        ],
                        check=True,
                        env=env,
                        stdout=subprocess.DEVNULL,
                    )
                    counts[r_n] = json.loads(out_json.read_text())
                alloc_rows[name] = compute_alloc_delta(5, counts[5], 25, counts[25], parts)

        return {
            "hotpath_stages": stages,
            "allocs_per_part": alloc_rows,
            "decode_verification": {"ts_full": ts_decode, "flv_full": flv_decode},
            "ffmpeg_file_remux": ff_remux,
            "mpegts_mux_bench": mux_rows,
        }


def run_remote(args: argparse.Namespace) -> dict:
    run_id = f"{os.getpid()}-{int(time.time())}"
    remote_dir = f"sapflow-m1-bench-{run_id}"
    host = args.remote_host
    binaries = [args.sapflow, args.hotpath_bench, args.mpegts_mux_bench]
    for b in binaries:
        if not b.is_file():
            raise SystemExit(f"missing binary for remote transfer: {b}")
    script_path = Path(__file__).resolve()
    local_hashes = {b.name: sha256_file(b) for b in binaries}

    try:
        subprocess.run(["ssh", "-o", "BatchMode=yes", host, f"mkdir -p ~/{remote_dir}"], check=True)
        subprocess.run(
            [
                "scp", "-q", "-o", "BatchMode=yes",
                *(str(b) for b in binaries),
                str(script_path),
                f"{host}:~/{remote_dir}/",
            ],
            check=True,
        )
        remote_cmd = (
            f'export PATH="/opt/homebrew/bin:/usr/local/bin:$PATH" && '
            f'cd ~/{remote_dir} && '
            f'python3 -B {shlex.quote(script_path.name)} '
            f'--sapflow ./{shlex.quote(args.sapflow.name)} '
            f'--hotpath-bench ./{shlex.quote(args.hotpath_bench.name)} '
            f'--mpegts-mux-bench ./{shlex.quote(args.mpegts_mux_bench.name)} '
            f'--output ./out '
            f'--workloads {shlex.quote(args.workloads)} '
            f'--w1-pairs {args.w1_pairs} --w1-secs {args.w1_secs} '
            f'--w2-counts {shlex.quote(args.w2_counts)} '
            f'--w2-pairs {args.w2_pairs} --w2-secs {args.w2_secs} '
            f'--w3-rounds {args.w3_rounds}'
        )
        subprocess.run(["ssh", "-o", "BatchMode=yes", host, remote_cmd], check=True)
        out_dir = args.output
        out_dir.mkdir(parents=True, exist_ok=True)
        subprocess.run(
            [
                "scp", "-q", "-o", "BatchMode=yes",
                f"{host}:~/{remote_dir}/out/results.json",
                str(out_dir / "results.json"),
            ],
            check=True,
        )
        data = json.loads((out_dir / "results.json").read_text())
        data["transferred_binary_sha256"] = local_hashes
        (out_dir / "results.json").write_text(json.dumps(data, indent=2) + "\n")
        return data
    finally:
        subprocess.run(
            ["ssh", "-o", "BatchMode=yes", host, f"rm -rf ~/{remote_dir}"],
            check=False,
        )


def parse_args(argv=None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--sapflow", type=Path, default=Path("target/release/sapflow"))
    p.add_argument("--hotpath-bench", type=Path, default=Path("target/release/examples/remux-hotpath-bench"))
    p.add_argument("--mpegts-mux-bench", type=Path, default=Path("target/release/examples/mpegts-mux-bench"))
    p.add_argument("--ffmpeg", default="ffmpeg")
    p.add_argument("--ffprobe", default="ffprobe")
    p.add_argument("--srt-live-transmit", default="srt-live-transmit")
    p.add_argument("--output", type=Path, required=True)
    p.add_argument("--workloads", default="all", help="all or comma-separated subset of w1,w2,w3")
    p.add_argument("--w1-pairs", type=int, default=6)
    p.add_argument("--w1-secs", type=int, default=20)
    p.add_argument("--w2-counts", default="10,50")
    p.add_argument("--w2-pairs", type=int, default=4)
    p.add_argument("--w2-secs", type=int, default=15)
    p.add_argument("--w3-rounds", type=int, default=20)
    p.add_argument("--count-allocs", action="store_true")
    p.add_argument("--remote-host", default=None)
    return p.parse_args(argv)


def main() -> None:
    args = parse_args()
    if args.remote_host:
        data = run_remote(args)
        print(json.dumps(data["summary"], indent=2))
        return

    args.sapflow = args.sapflow.resolve()
    args.hotpath_bench = args.hotpath_bench.resolve()
    args.mpegts_mux_bench = args.mpegts_mux_bench.resolve()

    nofile = raise_nofile()
    ffmpeg = shutil.which(args.ffmpeg) or str(args.ffmpeg)
    ffprobe = shutil.which(args.ffprobe) or str(args.ffprobe)
    srt_tx = shutil.which(args.srt_live_transmit)
    has_srt = ffmpeg_has_srt(ffmpeg)
    ff_ver = subprocess.check_output([ffmpeg, "-version"], text=True).splitlines()[0]

    selected = {"w1", "w2", "w3"} if args.workloads == "all" else {
        w.strip() for w in args.workloads.split(",") if w.strip()
    }

    args.output.mkdir(parents=True, exist_ok=True)
    load_before = os.getloadavg() if hasattr(os, "getloadavg") else None

    with tempfile.TemporaryDirectory(prefix="sf-m1-fixtures-") as ftd:
        fixtures = generate_fixtures(Path(ftd), ffmpeg, ffprobe)
        results: dict = {
            "environment": {
                "os": platform.system(),
                "release": platform.release(),
                "arch": platform.machine(),
                "cpus": os.cpu_count(),
                "nofile_limit": nofile,
                "loadavg_before": load_before,
                "ffmpeg_version": ff_ver,
                "ffmpeg_native_srt": has_srt,
                "srt_receiver_mode": "ffmpeg-srt" if has_srt else "srt-live-transmit+ffmpeg",
                "binary_sha256": {
                    "sapflow": sha256_file(args.sapflow),
                    "remux_hotpath_bench": sha256_file(args.hotpath_bench),
                    "mpegts_mux_bench": sha256_file(args.mpegts_mux_bench),
                },
            },
            "workloads": {},
            "summary": {},
        }

        if "w1" in selected:
            w1_cases = [
                ("srt_live", "srt", "ts", "aac", "SRT H.264+AAC"),
                ("rtmp_live", "rtmp", "flv", "aac", "RTMP H.264+AAC"),
                ("hevc_srt_live", "srt", "hevc_ts", "aac", "SRT HEVC+AAC"),
                ("hevc_rtmp_live", "rtmp", "hevc_flv", "aac", "Enhanced RTMP HEVC+AAC"),
                ("av1_opus_rtmp_live", "rtmp", "av1_flv", "opus", "Enhanced RTMP AV1+Opus"),
                ("h264_opus_srt_live", "srt", "h264_opus_ts", "opus", "SRT H.264+Opus"),
            ]
            w1 = {}
            w1_summary = {}
            for key, proto, clip_key, acodec, label in w1_cases:
                print(f"[w1] running {label} live remux pairs...", file=sys.stderr, flush=True)
                pairs = []
                for idx, (first, second) in enumerate(alternating_order("sapflow", "ffmpeg", args.w1_pairs)):
                    pair = {}
                    for t in (first, second):
                        pair[t] = run_w1_live_trial(
                            t, proto, args.sapflow, ffmpeg, srt_tx, has_srt,
                            fixtures[clip_key], args.w1_secs, 6, idx == 0, ffprobe,
                            audio_codec=acodec,
                        )
                    pairs.append(pair)
                summary = {
                    "cold_first_segment_s": summarise_pairs(pairs, "cold_first_segment_s", "sapflow", "ffmpeg"),
                    "cpu_pct": summarise_pairs(pairs, "cpu_pct", "sapflow", "ffmpeg"),
                    "peak_rss_mib": summarise_pairs(pairs, "peak_rss_mib", "sapflow", "ffmpeg"),
                }
                w1[key] = {"pairs": pairs, "summary": summary}
                w1_summary[key] = summary

            print("[w1] running H.264+Opus fMP4 batch pairs...", file=sys.stderr, flush=True)
            opus_res = run_w1_opus_batch(
                args.hotpath_bench, ffmpeg, ffprobe,
                fixtures["opus_raw"], fixtures["mkv_opus"], args.w1_pairs,
            )
            w1["opus_batch"] = opus_res
            w1_summary["opus_batch"] = opus_res["summary"]
            results["workloads"]["w1"] = w1
            results["summary"]["w1"] = w1_summary

        if "w2" in selected:
            w2 = {}
            w2_summary = {}
            for count_str in args.w2_counts.split(","):
                n = int(count_str.strip())
                print(f"[w2] running {n}-stream RTMP density pairs...", file=sys.stderr, flush=True)
                pairs = []
                for first, second in alternating_order("sapflow", "ffmpeg", args.w2_pairs):
                    pair = {}
                    for t in (first, second):
                        pair[t] = run_w2_density_trial(
                            t, n, args.sapflow, ffmpeg, fixtures["flv"], args.w2_secs
                        )
                    pairs.append(pair)
                w2[str(n)] = {
                    "pairs": pairs,
                    "summary": {
                        "cold_all_ready_s": summarise_pairs(pairs, "cold_all_ready_s", "sapflow", "ffmpeg"),
                        "cpu_pct": summarise_pairs(pairs, "cpu_pct", "sapflow", "ffmpeg"),
                        "peak_rss_mib": summarise_pairs(pairs, "peak_rss_mib", "sapflow", "ffmpeg"),
                    },
                }
                w2_summary[str(n)] = w2[str(n)]["summary"]
            results["workloads"]["w2"] = w2
            results["summary"]["w2"] = w2_summary

        if "w3" in selected:
            print("[w3] running isolated framing micro-benchmarks...", file=sys.stderr, flush=True)
            w3 = run_w3_micro(
                args.hotpath_bench, args.mpegts_mux_bench,
                ffmpeg, ffprobe, fixtures, args.w3_rounds, args.count_allocs,
            )
            results["workloads"]["w3"] = w3
            results["summary"]["w3"] = {
                "hotpath_stages": w3["hotpath_stages"],
                "allocs_per_part": w3["allocs_per_part"],
                "ffmpeg_file_remux": {
                    k: {"median_wall_ms": v["median_wall_ms"], "median_cpu_ms": v["median_cpu_ms"]}
                    for k, v in w3["ffmpeg_file_remux"].items()
                },
            }

        results["environment"]["loadavg_after"] = (
            os.getloadavg() if hasattr(os, "getloadavg") else None
        )

    out_file = args.output / "results.json"
    out_file.write_text(json.dumps(results, indent=2) + "\n")
    print(f"Wrote {out_file}", file=sys.stderr)


if __name__ == "__main__":
    main()
