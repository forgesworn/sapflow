#!/usr/bin/env python3
"""Repeatable multi-codec interoperability suite (LQ3).

Exercises OBS-profile generated FFmpeg feeds against a real `sapflow` server:
  - Unencrypted SRT: H.264+AAC, HEVC+AAC, H.264+Opus
  - Encrypted SRT: AES-128-CTR and AES-256-CTR + wrong-passphrase refusal
  - Legacy RTMP (H.264+AAC) and Enhanced RTMP (HEVC+AAC, AV1+Opus)
  - Grace-window reconnect continuity + clean-close recording completion
  - Independent `ffmpeg -v error -xerror -f framemd5` decode of both live
    LL-HLS playlist outputs and recorded `.mp4` files.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request


def free_tcp_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def free_udp_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def http_get(url: str, timeout: float = 3.0) -> tuple[int, bytes]:
    try:
        with urllib.request.urlopen(urllib.request.Request(url, method="GET"), timeout=timeout) as resp:
            return int(resp.status), resp.read()
    except urllib.error.HTTPError as err:
        return int(err.code), err.read()


def wait_server(http_port: int, proc: subprocess.Popen[str]) -> None:
    deadline = time.monotonic() + 10.0
    url = f"http://127.0.0.1:{http_port}/live/none/index.m3u8"
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"sapflow exited early ({proc.returncode})")
        try:
            code, _ = http_get(url, timeout=1.0)
            if code in (200, 404):
                return
        except OSError:
            time.sleep(0.05)
    raise TimeoutError("server HTTP listener timed out")


def wait_hls_ready(http_port: int, event: str, expected_codecs: list[str], timeout: float = 20.0) -> tuple[str, str]:
    deadline = time.monotonic() + timeout
    mv_url = f"http://127.0.0.1:{http_port}/live/{event}/index.m3u8"
    media_url = f"http://127.0.0.1:{http_port}/live/{event}/stream.m3u8"
    while time.monotonic() < deadline:
        try:
            c1, b1 = http_get(mv_url, timeout=1.5)
            c2, b2 = http_get(media_url, timeout=1.5)
            if c1 == 200 and c2 == 200:
                mv = b1.decode("utf-8", errors="replace")
                media = b2.decode("utf-8", errors="replace")
                if any(
                    "_seg" in line.strip() and line.strip().endswith(".mp4") and not line.startswith("#")
                    for line in media.splitlines()
                ):
                    for tok in expected_codecs:
                        if tok not in mv:
                            raise RuntimeError(f"expected codec {tok!r} in multivariant:\n{mv}")
                    return mv, media
        except OSError:
            pass
        time.sleep(0.15)
    raise TimeoutError(f"timed out waiting for HLS readiness on {event}")


def framemd5_file(ffmpeg: str, path: Path) -> int:
    proc = subprocess.run(
        [ffmpeg, "-nostdin", "-v", "error", "-xerror", "-i", str(path), "-f", "framemd5", "-"],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"framemd5 failed on {path}: {proc.stderr.strip()}")
    frames = sum(1 for line in proc.stdout.splitlines() if line.strip() and not line.startswith("#"))
    if frames < 25:
        raise RuntimeError(f"too few frames ({frames}) in {path}")
    return frames


def framemd5_hls(ffmpeg: str, url: str) -> int:
    proc = subprocess.run(
        [ffmpeg, "-nostdin", "-v", "error", "-xerror", "-i", url, "-f", "framemd5", "-"],
        capture_output=True,
        text=True,
        timeout=25,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"HLS framemd5 failed on {url}: {proc.stderr.strip()}")
    frames = sum(1 for line in proc.stdout.splitlines() if line.strip() and not line.startswith("#"))
    if frames < 25:
        raise RuntimeError(f"too few HLS frames ({frames}) at {url}")
    return frames


def stop_proc(proc: subprocess.Popen, timeout: float = 8.0) -> None:
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)


def run_srt_case(
    sapflow: Path,
    ffmpeg: str,
    srt_tx: str,
    tmpdir: Path,
    name: str,
    v_args: list[str],
    a_args: list[str],
    expected_codecs: list[str],
    passphrase: str | None = None,
    pbkeylen: int | None = None,
) -> dict[str, object]:
    http_port, rtmp_port, srt_port = free_tcp_port(), free_tcp_port(), free_udp_port()
    rec_dir = tmpdir / f"rec-{name}"
    rec_dir.mkdir(parents=True, exist_ok=True)
    log_path = tmpdir / f"{name}.log"
    env = os.environ.copy()
    env.update(
        {
            "SAPFLOW_OPEN_PUBLISH": "1",
            "SAPFLOW_HTTP_ADDR": f"127.0.0.1:{http_port}",
            "SAPFLOW_RTMP_ADDR": f"127.0.0.1:{rtmp_port}",
            "SAPFLOW_SRT_ADDR": f"127.0.0.1:{srt_port}",
            "SAPFLOW_RECONNECT_GRACE": "0",
            "SAPFLOW_RECORDINGS": str(rec_dir),
            "SAPFLOW_RECORD_MIN_FREE_GB": "0",
        }
    )
    if passphrase:
        env["SAPFLOW_SRT_PASSPHRASE"] = passphrase
        env["SAPFLOW_SRT_PBKEYLEN"] = str(pbkeylen or 16)
        env["SAPFLOW_SRT_ENCRYPTION"] = "required"

    with log_path.open("w+", encoding="utf-8") as log_fh:
        srv = subprocess.Popen([str(sapflow)], env=env, stdout=subprocess.DEVNULL, stderr=log_fh, text=True)
        try:
            wait_server(http_port, srv)
            event = f"event-interop-{name}"
            if passphrase:
                bad_url = (
                    f"srt://127.0.0.1:{srt_port}?streamid=publish:live/{event}"
                    f"&passphrase=wrong-secret-000&pbkeylen={pbkeylen or 16}"
                )
                bad = subprocess.run(
                    [srt_tx, "-t", "3", "-q", "file:///dev/null", bad_url],
                    capture_output=True,
                    text=True,
                    timeout=10,
                    check=False,
                )
                if bad.returncode == 0:
                    raise RuntimeError(f"expected wrong passphrase refusal on {name}")

            udp_port = free_udp_port()
            srt_url = f"srt://127.0.0.1:{srt_port}?streamid=publish:live/{event}&latency=200"
            if passphrase:
                srt_url += f"&passphrase={passphrase}&pbkeylen={pbkeylen or 16}"
            tx = subprocess.Popen(
                [srt_tx, "-q", f"udp://127.0.0.1:{udp_port}", srt_url],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            time.sleep(0.25)
            ff = subprocess.Popen(
                [
                    ffmpeg, "-nostdin", "-loglevel", "error", "-re",
                    "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30:d=6",
                    "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:d=6",
                    *v_args, *a_args,
                    "-f", "mpegts", f"udp://127.0.0.1:{udp_port}?pkt_size=1316",
                ],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                wait_hls_ready(http_port, event, expected_codecs, timeout=20.0)
                hls_frames = framemd5_hls(ffmpeg, f"http://127.0.0.1:{http_port}/live/{event}/index.m3u8")
                out_err = ff.communicate(timeout=20)[1]
                if ff.returncode != 0:
                    raise RuntimeError(f"{name} publisher error: {out_err}")
                time.sleep(0.5)
            finally:
                stop_proc(ff)
                stop_proc(tx)
            time.sleep(0.4)
        finally:
            stop_proc(srv)

    mp4s = sorted((rec_dir / "live" / f"event-interop-{name}").glob("*.mp4"))
    if not mp4s:
        raise RuntimeError(f"missing recording for {name}")
    rec_frames = framemd5_file(ffmpeg, mp4s[-1])
    return {
        "case": name,
        "protocol": "srt-encrypted" if passphrase else "srt",
        "codecs": expected_codecs,
        "wrong_secret_refused": bool(passphrase),
        "hls_decoded_frames": hls_frames,
        "recording_decoded_frames": rec_frames,
    }


def run_rtmp_case(
    sapflow: Path,
    ffmpeg: str,
    tmpdir: Path,
    name: str,
    v_args: list[str],
    a_args: list[str],
    expected_codecs: list[str],
    reconnect_grace_test: bool = False,
) -> dict[str, object]:
    http_port, rtmp_port, srt_port = free_tcp_port(), free_tcp_port(), free_udp_port()
    rec_dir = tmpdir / f"rec-{name}"
    rec_dir.mkdir(parents=True, exist_ok=True)
    log_path = tmpdir / f"{name}.log"
    grace = "5" if reconnect_grace_test else "0"
    env = os.environ.copy()
    env.update(
        {
            "SAPFLOW_OPEN_PUBLISH": "1",
            "SAPFLOW_HTTP_ADDR": f"127.0.0.1:{http_port}",
            "SAPFLOW_RTMP_ADDR": f"127.0.0.1:{rtmp_port}",
            "SAPFLOW_SRT_ADDR": f"127.0.0.1:{srt_port}",
            "SAPFLOW_RECONNECT_GRACE": grace,
            "SAPFLOW_RECORDINGS": str(rec_dir),
            "SAPFLOW_RECORD_MIN_FREE_GB": "0",
        }
    )
    event = f"event-interop-{name}"
    url = f"rtmp://127.0.0.1:{rtmp_port}/live/{event}"
    with log_path.open("w+", encoding="utf-8") as log_fh:
        srv = subprocess.Popen([str(sapflow)], env=env, stdout=subprocess.DEVNULL, stderr=log_fh, text=True)
        try:
            wait_server(http_port, srv)
            cmd = [
                ffmpeg, "-nostdin", "-loglevel", "error", "-re",
                "-f", "lavfi", "-i", "testsrc2=size=320x240:rate=30:d=6",
                "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:d=6",
                *v_args, *a_args, "-f", "flv", url,
            ]
            pub1 = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
            wait_hls_ready(http_port, event, expected_codecs, timeout=20.0)
            hls_frames = framemd5_hls(ffmpeg, f"http://127.0.0.1:{http_port}/live/{event}/index.m3u8")
            err1 = pub1.communicate(timeout=20)[1]
            if pub1.returncode != 0:
                raise RuntimeError(f"{name} pub1 error: {err1}")

            discontinuity_seen = False
            if reconnect_grace_test:
                time.sleep(1.0)
                pub2 = subprocess.run(cmd, capture_output=True, text=True, timeout=20, check=False)
                if pub2.returncode != 0:
                    raise RuntimeError(f"{name} reconnect error: {pub2.stderr}")
                _, media_text = wait_hls_ready(http_port, event, expected_codecs, timeout=15.0)
                discontinuity_seen = "#EXT-X-DISCONTINUITY" in media_text
                if not discontinuity_seen:
                    raise RuntimeError("expected EXT-X-DISCONTINUITY after reconnect within grace")
                time.sleep(5.8)
            else:
                time.sleep(0.4)
        finally:
            stop_proc(srv)

    mp4s = sorted((rec_dir / "live" / event).glob("*.mp4"))
    if not mp4s:
        raise RuntimeError(f"missing recording for {name}")
    rec_frames = framemd5_file(ffmpeg, mp4s[-1])
    return {
        "case": name,
        "protocol": "rtmp",
        "codecs": expected_codecs,
        "reconnect_discontinuity": discontinuity_seen if reconnect_grace_test else None,
        "hls_decoded_frames": hls_frames,
        "recording_decoded_frames": rec_frames,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sapflow", type=Path, default=Path("target/release/sapflow"))
    parser.add_argument("--ffmpeg", default="ffmpeg")
    parser.add_argument("--srt-live-transmit", default="srt-live-transmit")
    parser.add_argument("--output", type=Path, default=None)
    args = parser.parse_args()

    sapflow = args.sapflow.resolve()
    ffmpeg = shutil.which(args.ffmpeg) or args.ffmpeg
    srt_tx = shutil.which(args.srt_live_transmit)
    if not sapflow.is_file():
        raise SystemExit(f"missing sapflow binary: {sapflow}")
    if not srt_tx:
        raise SystemExit("srt-live-transmit required on PATH")

    h264 = ["-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency", "-g", "30", "-bf", "0", "-pix_fmt", "yuv420p"]
    hevc = ["-c:v", "libx265", "-preset", "ultrafast", "-x265-params", "keyint=30:min-keyint=30:scenecut=0:bframes=0:open-gop=0:repeat-headers=1", "-pix_fmt", "yuv420p"]
    av1 = ["-c:v", "libsvtav1", "-preset", "12", "-g", "30", "-pix_fmt", "yuv420p"]
    aac = ["-c:a", "aac", "-ac", "2", "-b:a", "96k"]
    opus = ["-c:a", "libopus", "-ac", "2", "-b:a", "96k", "-frame_duration", "20"]

    with tempfile.TemporaryDirectory(prefix="sf-interop-") as td:
        tmp = Path(td)
        cases = [
            run_srt_case(sapflow, ffmpeg, srt_tx, tmp, "srt-h264-aac", h264, aac, ["avc1.", "mp4a.40.2"]),
            run_srt_case(sapflow, ffmpeg, srt_tx, tmp, "srt-hevc-aac", hevc, aac, ["hvc1.", "mp4a.40.2"]),
            run_srt_case(sapflow, ffmpeg, srt_tx, tmp, "srt-h264-opus", h264, opus, ["avc1.", "Opus"]),
            run_srt_case(sapflow, ffmpeg, srt_tx, tmp, "srt-aes128", h264, aac, ["avc1.", "mp4a.40.2"], passphrase="interop-aes128-secret", pbkeylen=16),
            run_srt_case(sapflow, ffmpeg, srt_tx, tmp, "srt-aes256", h264, aac, ["avc1.", "mp4a.40.2"], passphrase="interop-aes256-secret", pbkeylen=32),
            run_rtmp_case(sapflow, ffmpeg, tmp, "rtmp-h264-aac-reconnect", h264, aac, ["avc1.", "mp4a.40.2"], reconnect_grace_test=True),
            run_rtmp_case(sapflow, ffmpeg, tmp, "ertmp-hevc-aac", hevc, aac, ["hvc1.", "mp4a.40.2"]),
            run_rtmp_case(sapflow, ffmpeg, tmp, "ertmp-av1-opus", av1, opus, ["av01.", "Opus"]),
        ]

    payload = {
        "sapflow_sha256": hashlib.sha256(sapflow.read_bytes()).hexdigest(),
        "ffmpeg_version": subprocess.check_output([ffmpeg, "-version"], text=True).splitlines()[0],
        "cases": cases,
    }
    rendered = json.dumps(payload, indent=2) + "\n"
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(rendered, encoding="utf-8")
    print(rendered)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
