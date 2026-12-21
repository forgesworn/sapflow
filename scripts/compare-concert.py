#!/usr/bin/env python3
"""Bounded RTMP to fragmented MP4 + fMP4 HLS comparison on an Apple Silicon Mac.

Use an existing local amd64 image. No builds, downloads, external hosts or
recorded material. See docs/concert-comparison.md for measurement boundaries.
"""

import argparse
import contextlib
import hashlib
import http.client
import json
import math
import os
from pathlib import Path
import platform
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import uuid

ROOT = Path(__file__).resolve().parents[1]
HOST = "127.0.0.1"
STREAM = "/live/event-concert"
IMAGE = "pulsewire-app:81fd629a"
DOCKER = ["docker", "run", "--rm", "--pull", "never", "--platform", "linux/amd64",
          "--network", "none", "--entrypoint", "ffmpeg", "--cpus", "2", "--memory", "384m",
          "--pids-limit", "64", "--log-driver", "none", "--ulimit", "fsize=33554432"]
FFMPEG = "/opt/homebrew/bin/ffmpeg"
PROBE = "/opt/homebrew/bin/ffprobe"
DOCKER_BIN = "docker"
EXPECTED_GUEST_FLAGS = (
    "--disable-autodetect --disable-debug --disable-doc --disable-ffplay "
    "--enable-gpl --enable-version3 --enable-pthreads --enable-zlib --enable-libx264 "
    "--enable-libmp3lame --enable-libopus --enable-libfreetype --enable-libharfbuzz "
    "--enable-libsrt --enable-openssl"
).split()
QUIET = ["-nostdin", "-v", "error", "-cpucount", "1", "-threads", "1", "-filter_threads", "1"]
MIB = 1 << 20
ENGINES = ("sapflow", "stock", "in-house")


def validate_image(image):
    if not image or image.startswith("-") or any(ch.isspace() for ch in image):
        raise ValueError(f"invalid image reference: {image!r}")
    return image


def resolve_tool(value, label):
    found = shutil.which(str(value))
    if not found:
        raise ValueError(f"{label} not found: {value}")
    return Path(found).resolve(strict=True)


def docker_run(docker=DOCKER_BIN):
    return [str(docker), *DOCKER[1:]]


def emit(**values):
    print(json.dumps(values, allow_nan=False), flush=True)


def command(args, timeout=20):
    proc = subprocess.run(args, stdin=subprocess.DEVNULL, capture_output=True, timeout=timeout)
    if proc.returncode:
        raise RuntimeError(f"{args[0]} exited {proc.returncode}: {proc.stderr[-1024:].decode(errors='replace')}")
    return proc.stdout.decode().strip()


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def identity(binary, *, image=IMAGE, ffmpeg=FFMPEG, docker=DOCKER_BIN):
    image = validate_image(image)
    image_info = command([str(docker), "image", "inspect", "--format",
                          "{{.Os}}/{{.Architecture}} {{.Id}}", image])
    if not image_info.startswith("linux/amd64 "):
        raise ValueError("expected a local linux/amd64 image")
    native = command([str(ffmpeg), "-version"]).splitlines()
    guest = command([*docker_run(docker), image, "-version"]).splitlines()
    if (len(native) < 3 or len(guest) < 3
            or not native[0].startswith("ffmpeg version 8.1.2 ")
            or not guest[0].startswith("ffmpeg version 9.0.2 ")):
        raise ValueError("check the stock and in-house versions before comparing")
    if guest[2].split() != ["configuration:", *EXPECTED_GUEST_FLAGS]:
        raise ValueError("the in-house configure flags differ from the Linux build recipe")
    emit(host=platform.machine(), macos=platform.mac_ver()[0], image=image_info,
         image_ref=image, sapflow_sha256=digest(binary), stock_sha256=digest(Path(ffmpeg)),
         stock=native[:3], guest=guest[:3])


def fixture(path, seconds, *, ffmpeg=FFMPEG):
    # Compress just once. Neither receiver nor relay encodes any samples.
    command([str(ffmpeg), *QUIET, "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30",
             "-f", "lavfi", "-i", "aevalsrc=0.18*sin(2*PI*440*t)|0.18*sin(2*PI*880*t):s=48000",
             "-t", str(seconds), "-pix_fmt", "yuv420p", "-c:v", "libx264", "-threads:v", "1",
             "-preset", "veryfast", "-tune", "zerolatency", "-g", "30", "-bf", "0",
             "-sc_threshold", "0", "-b:v", "2500k", "-maxrate", "2500k", "-bufsize", "2500k",
             "-c:a", "aac", "-threads:a", "1", "-b:a", "128k", "-f", "flv", path], 60)
    if not 0 < path.stat().st_size <= 16 * MIB:
        raise ValueError("fixture outside its size budget")


def inspect(path, *, ffmpeg=FFMPEG, ffprobe=PROBE):
    data = json.loads(command([str(ffprobe), "-v", "error", "-cpucount", "1", "-threads", "1",
                               "-show_packets", "-show_streams", "-show_data_hash", "sha256",
                               "-show_entries", "stream=index,codec_name:packet=stream_index,dts_time,pts_time,data_hash",
                               "-of", "json", path]))
    codecs = {s["index"]: s["codec_name"] for s in data["streams"]}
    if sorted(codecs.values()) != ["aac", "h264"]:
        raise ValueError(f"unexpected tracks {codecs}")
    tracks = {name: [] for name in codecs.values()}
    for packet in data["packets"]:
        if not re.fullmatch(r"SHA256:[0-9a-f]{64}", packet["data_hash"]):
            raise ValueError("missing packet digest")
        tracks[codecs[packet["stream_index"]]].append(
            (packet["data_hash"], float(packet["dts_time"]), float(packet["pts_time"])))
    for codec, packets in tracks.items():
        if not packets or any(b[1] <= a[1] for a, b in zip(packets, packets[1:])):
            raise ValueError(f"empty or unordered {codec}")
    decoded = command([str(ffmpeg), *QUIET, "-xerror", "-i", path, "-map", "0:v:0", "-map", "0:a:0",
                       "-c:v", "rawvideo", "-threads:v", "1", "-c:a", "pcm_s16le", "-threads:a", "1",
                       "-f", "streamhash", "-hash", "sha256", "-"], 60)
    if len(decoded.splitlines()) != 2:
        raise ValueError("missing decoded track digest")
    return tracks, decoded


def verify(path, reference, *, ffmpeg=FFMPEG, ffprobe=PROBE):
    expected, decoded = reference
    tracks, actual = inspect(path, ffmpeg=ffmpeg, ffprobe=ffprobe)
    result = dict(bytes=path.stat().st_size, decoded_match=actual == decoded)
    for codec, packets in tracks.items():
        original = expected[codec]
        if [p[0] for p in packets] != [p[0] for p in original]:
            index = next((i for i, (a, b) in enumerate(zip(packets, original)) if a[0] != b[0]),
                         min(len(packets), len(original)))
            raise ValueError(f"{path.name} {codec} {len(packets)}/{len(original)} packets, "
                             f"first mismatch at index {index}")
        drift = max(abs(a[t] - b[t]) for a, b in zip(packets, original) for t in (1, 2))
        if drift > 0.001001:
            raise ValueError(f"{codec} timestamp differs by more than one RTMP millisecond")
        result[codec] = dict(packets=len(packets), max_timestamp_delta_ms=round(drift * 1000, 3))
    if not result["decoded_match"]:
        raise ValueError(f"{path.name} decoded video or stereo PCM changed")
    return result


def addresses():
    with contextlib.ExitStack() as stack:
        ports = {}
        for role in ("HTTP", "RTMP", "SRT"):
            kind = socket.SOCK_DGRAM if role == "SRT" else socket.SOCK_STREAM
            sock = stack.enter_context(socket.socket(socket.AF_INET, kind))
            sock.bind((HOST, 0))
            ports[f"SAPFLOW_{role}_ADDR"] = "%s:%d" % sock.getsockname()
        return ports


def collect(work, address=None):
    def read(name):
        if not re.fullmatch(r"[A-Za-z0-9_-]+\.(?:mp4|m4s|m3u8)", name):
            raise ValueError("unexpected local playlist reference")
        if address:
            with contextlib.closing(http.client.HTTPConnection(address, timeout=2)) as conn:
                conn.request("GET", f"{STREAM}/{name}")
                response = conn.getresponse()
                body = response.read(4 * MIB + 1)
                if response.status != 200:
                    raise ValueError(f"{name} HTTP {response.status}")
        else:
            body = (work / name).read_bytes()
        if not 0 < len(body) <= 4 * MIB:
            raise ValueError(f"empty or oversized {name}")
        return body

    playlist = read("stream.m3u8").decode()
    maps = re.findall(r'^#EXT-X-MAP:URI="([^"]+)"$', playlist, re.M)
    if len(maps) != 1 or "#EXT-X-DISCONTINUITY\n" in playlist:
        raise ValueError("one uninterrupted HLS timeline required")
    segments = []
    gaps = 0
    for line in playlist.splitlines():
        if not line or line.startswith("#"):
            continue
        if line == "gap.mp4" and address and not segments:
            gaps += 1
        else:
            segments.append(line)
    if (gaps != playlist.count("#EXT-X-GAP\n") or not 1 <= len(segments) <= 48 or
            len(set(segments)) != len(segments)):
        raise ValueError("unexpected HLS gaps, duplicates or segment count")
    with (work / "joined.mp4").open("wb") as output:
        for name in maps + segments:
            output.write(read(name))
            if output.tell() > 24 * MIB:
                raise ValueError("HLS output exceeds budget")
    return len(segments), gaps


def lsof_listening_ports(text):
    ports = set()
    for line in text.splitlines():
        if line.startswith("n") and ":" in line:
            port = line.rsplit(":", 1)[1]
            if port.isdigit():
                ports.add(int(port))
    return ports


def proc_net_tcp_listening_ports(text):
    ports = set()
    for line in text.splitlines():
        fields = line.split()
        if len(fields) >= 4 and fields[0].endswith(":") and fields[3].upper() == "0A" and ":" in fields[1]:
            addr_hex, port_hex = fields[1].split(":", 1)
            if addr_hex.upper() in ("0100007F", "7F000001", "00000000"):
                try:
                    ports.add(int(port_hex, 16))
                except ValueError:
                    pass
    return ports


def wait_host_listen(proc, target_ports, *, timeout=10.0, run=subprocess.run,
                     clock=time.monotonic, sleep=time.sleep):
    """Wait until a native process listens on all required TCP ports without probing."""
    required = set(target_ports)
    lsof = shutil.which("lsof") or "/usr/sbin/lsof"
    deadline = clock() + timeout
    while True:
        if proc.poll() is not None:
            raise RuntimeError(f"receiver exited {proc.returncode} before listening")
        res = run([lsof, "-nP", "-F", "n", "-a", "-p", str(proc.pid), "-iTCP", "-sTCP:LISTEN"],
                  stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=3)
        if proc.poll() is not None:
            raise RuntimeError(f"receiver exited {proc.returncode} before listening")
        if res.returncode not in (0, 1) or res.stderr.strip():
            raise RuntimeError(f"lsof readiness check failed ({res.returncode}): {res.stderr.strip()}")
        if required <= lsof_listening_ports(res.stdout):
            return
        if clock() >= deadline:
            raise TimeoutError(f"receiver did not listen on port(s) {sorted(required)}")
        sleep(0.05)


def wait_guest_listen(proc, docker, container, port, *, timeout=15.0, run=subprocess.run,
                      clock=time.monotonic, sleep=time.sleep):
    """Wait until the guest listener binds TCP `port` inside the container without probing."""
    deadline = clock() + timeout
    while True:
        if proc.poll() is not None:
            raise RuntimeError(f"receiver exited {proc.returncode} before listening")
        try:
            res = run([str(docker), "exec", container, "cat", "/proc/net/tcp"],
                      stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=3)
        except subprocess.TimeoutExpired:
            res = None
        if proc.poll() is not None:
            raise RuntimeError(f"receiver exited {proc.returncode} before listening")
        if res is not None:
            if res.returncode == 0 and port in proc_net_tcp_listening_ports(res.stdout):
                return
            if res.returncode in (126, 127):
                raise RuntimeError(f"guest readiness probe failed ({res.returncode}): {res.stderr.strip()}")
        if clock() >= deadline:
            raise TimeoutError(f"guest receiver did not listen on port {port}")
        sleep(0.05)


def playlist_media_duration(playlist):
    total = 0.0
    pending = None
    is_gap = False
    for line in playlist.splitlines():
        if line == "#EXT-X-GAP":
            is_gap = True
        elif line.startswith("#EXTINF:"):
            val = float(line[8:].split(",", 1)[0])
            if not math.isfinite(val) or val < 0:
                raise ValueError(f"invalid EXTINF duration: {line!r}")
            pending = val
        elif not line or line.startswith("#"):
            continue
        else:
            if pending is not None and not is_gap and line != "gap.mp4":
                total += pending
            pending = None
            is_gap = False
    return total


def wait_sapflow_sealed(proc, address, target_duration_s, *, timeout=10.0, fetch=None,
                        clock=time.monotonic, sleep=time.sleep):
    """Wait until sapflow's whole-segment playlist covers the sealed media span."""
    def default_fetch():
        with contextlib.closing(http.client.HTTPConnection(address, timeout=2)) as conn:
            conn.request("GET", f"{STREAM}/stream.m3u8")
            response = conn.getresponse()
            body = response.read(4 * MIB + 1)
            if response.status != 200 or not 0 < len(body) <= 4 * MIB:
                return None
            return body.decode()

    read_playlist = fetch or default_fetch
    deadline = clock() + timeout
    while True:
        if proc.poll() is not None:
            raise RuntimeError(f"receiver exited {proc.returncode} before sealing HLS playlist")
        try:
            playlist = read_playlist()
        except (OSError, http.client.HTTPException):
            playlist = None
        if playlist is not None:
            duration = playlist_media_duration(playlist)
            if duration > 0 and duration >= target_duration_s:
                return
        if clock() >= deadline:
            raise TimeoutError("sapflow did not seal final HLS segment before deadline")
        sleep(0.02)


@contextlib.contextmanager
def receiver(args, work, env=None):
    # Drain continuously with a fixed-size tail, including FFmpeg benchmark output.
    proc = subprocess.Popen(args, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                            stderr=subprocess.PIPE, cwd=work, env=env)
    tail = bytearray()
    lock = threading.Lock()

    def drain():
        with proc.stderr:
            while block := proc.stderr.read1(4096):
                with lock:
                    tail.extend(block)
                    del tail[:-16384]

    def snapshot(limit=None):
        with lock:
            data = bytes(tail[-limit:]) if limit else bytes(tail)
        return data.decode(errors="replace")

    reader = threading.Thread(target=drain, daemon=True)
    reader.start()

    def finish():
        deadline = time.monotonic() + 12
        while time.monotonic() < deadline:
            pid, status, usage = os.wait4(proc.pid, os.WNOHANG)
            if pid:
                proc.returncode = os.waitstatus_to_exitcode(status)
                reader.join(timeout=2)
                if proc.returncode:
                    raise RuntimeError(f"receiver exited {proc.returncode}")
                # macOS wait4 reports bytes. Never label Docker CLI usage as guest CPU.
                return dict(cpu_ms=round((usage.ru_utime + usage.ru_stime) * 1000, 2),
                            peak_mib=round(usage.ru_maxrss / MIB, 2)), snapshot()
            time.sleep(0.02)
        raise TimeoutError("receiver did not exit")

    try:
        yield proc, finish
    except Exception as exc:
        raise RuntimeError(f"{exc}\nreceiver tail: {snapshot(1000)}") from exc
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
        reader.join(timeout=2)


def trial(engine, binary, source, work, reference, *,
          image=IMAGE, ffmpeg=FFMPEG, ffprobe=PROBE, docker=DOCKER_BIN):
    image = validate_image(image)
    ports = addresses()
    http_port = int(ports["SAPFLOW_HTTP_ADDR"].rsplit(":", 1)[1])
    rtmp_port = int(ports["SAPFLOW_RTMP_ADDR"].rsplit(":", 1)[1])
    url = f"rtmp://{ports['SAPFLOW_RTMP_ADDR']}{STREAM}"
    publisher = [str(ffmpeg), *QUIET, "-xerror", "-readrate", "2", "-i", source,
                 "-map", "0:v", "-map", "0:a", "-c", "copy", "-f", "flv", url]
    env = None
    guest = engine == "in-house"
    if engine == "sapflow":
        args = [binary]
        env = dict(ports, SAPFLOW_OPEN_PUBLISH="1", SAPFLOW_RECONNECT_GRACE="30",
                   SAPFLOW_RECORDINGS=str(work / "recordings"), SAPFLOW_HLS_MODE="whole",
                   SAPFLOW_SEGMENT_COUNT="64", SAPFLOW_HTTP_THREADS="1", TOKIO_WORKER_THREADS="1",
                   RUST_LOG="warn")
    else:
        copy = ["-map", "0:v", "-map", "0:a", "-c", "copy"]
        args = [str(ffmpeg), "-nostdin", "-hide_banner", "-nostats", "-benchmark", "-cpucount", "1",
                "-threads", "1", "-listen", "1", "-timeout", "8", "-i", url,
                *copy, "-movflags", "+frag_keyframe+empty_moov+delay_moov+default_base_moof",
                "-f", "mp4", "recording.mp4", *copy, "-f", "hls", "-hls_time", "1",
                "-hls_list_size", "0", "-hls_segment_type", "fmp4", "-hls_segment_filename",
                "segment%03d.m4s", "stream.m3u8"]
    if guest:
        name = "concert-" + uuid.uuid4().hex
        args = [*docker_run(docker), "--name", name, "--user", f"{os.getuid()}:{os.getgid()}",
                "--mount", f"type=bind,source={work},target=/run-output",
                "--mount", f"type=bind,source={source},target=/source.flv,readonly",
                "--workdir", "/run-output", image, *args[1:]]
        publisher[publisher.index(source)] = "/source.flv"
        publisher = [str(docker), "exec", name, "ffmpeg", *publisher[1:]]
    try:
        with receiver(args, work, env) as (proc, finish):
            # Confirm listener bind via OS socket tables; never TCP-probe a -listen 1 receiver.
            if engine == "sapflow":
                wait_host_listen(proc, (http_port, rtmp_port))
            elif guest:
                wait_guest_listen(proc, docker, name, rtmp_port)
            else:
                wait_host_listen(proc, (rtmp_port,))
            started = time.monotonic()
            command(publisher, timeout=35)
            elapsed = round(time.monotonic() - started, 3)
            if engine == "sapflow":
                h264 = reference[0]["h264"]
                target_s = max(0.0, h264[-1][1] - h264[0][1] - 0.05)
                wait_sapflow_sealed(proc, ports["SAPFLOW_HTTP_ADDR"], target_s)
                segments, gaps = collect(work, ports["SAPFLOW_HTTP_ADDR"])
                os.kill(proc.pid, signal.SIGTERM)
            usage, tail = finish()
    finally:
        if guest:
            # Also remove a receiver left behind by a timed-out Docker CLI.
            subprocess.run([str(docker), "rm", "-f", name], stdout=subprocess.DEVNULL,
                           stderr=subprocess.DEVNULL, timeout=10)
    result = dict(engine=engine, publisher_elapsed_s=elapsed)
    if not guest:
        result["macos_wait4"] = usage
    if engine == "sapflow":
        recording, = (work / "recordings").rglob("*.mp4")
    else:
        recording = work / "recording.mp4"
        segments, gaps = collect(work)
        cpu = re.search(r"bench: utime=([\d.]+)s stime=([\d.]+)s rtime=([\d.]+)s", tail)
        rss = re.search(r"bench: maxrss=(\d+)(?:KiB|kB)", tail)
        if not cpu or not rss:
            raise ValueError(f"missing FFmpeg benchmark data: {tail[-500:]}")
        result["ffmpeg_benchmark"] = dict(cpu_ms=round((float(cpu[1]) + float(cpu[2])) * 1000, 2),
                                          elapsed_s=float(cpu[3]))
        if guest:
            result["ffmpeg_benchmark"]["peak_mib"] = round(int(rss[1]) / 1024, 2)
        result["rtmp_io_warning"] = "Input/output error" in tail
    result.update(segments=segments, leading_hls_gaps=gaps,
                  recording=verify(recording, reference, ffmpeg=ffmpeg, ffprobe=ffprobe),
                  hls=verify(work / "joined.mp4", reference, ffmpeg=ffmpeg, ffprobe=ffprobe))
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--seconds", type=int, choices=range(4, 25), default=12, metavar="4..24")
    parser.add_argument("--rounds", type=int, choices=range(1, 4), default=3)
    parser.add_argument("--sapflow", type=Path, default=ROOT / "target/release/sapflow")
    parser.add_argument("--image", default=IMAGE, help="local linux/amd64 image with in-house FFmpeg")
    parser.add_argument("--ffmpeg", default=FFMPEG, help="host stock FFmpeg executable")
    parser.add_argument("--ffprobe", default=PROBE, help="host ffprobe executable")
    parser.add_argument("--docker", default=DOCKER_BIN, help="docker CLI executable")
    args = parser.parse_args()
    if platform.system() != "Darwin" or platform.machine() != "arm64":
        parser.error("run on an Apple Silicon Mac for the recorded resource units")
    binary = args.sapflow.resolve(strict=True)
    image = validate_image(args.image)
    ffmpeg = resolve_tool(args.ffmpeg, "ffmpeg")
    ffprobe = resolve_tool(args.ffprobe, "ffprobe")
    docker = resolve_tool(args.docker, "docker")
    if shutil.disk_usage(ROOT).free < 3 * 1024 * MIB:
        raise ValueError("insufficient free space for recording")
    with tempfile.TemporaryDirectory(prefix=".concert-", dir=ROOT) as tmp:
        # A concurrent build can replace the release executable between runs.
        # Pin this one small executable in the same disposable workspace.
        binary = shutil.copy(binary, Path(tmp) / "sapflow")
        identity(binary, image=image, ffmpeg=ffmpeg, docker=docker)
        source = Path(tmp) / "source.flv"
        fixture(source, args.seconds, ffmpeg=ffmpeg)
        reference = inspect(source, ffmpeg=ffmpeg, ffprobe=ffprobe)
        emit(seconds=args.seconds, readrate=2, fixture_sha256=digest(source), decoded=reference[1],
             packets={name: len(packets) for name, packets in reference[0].items()})
        for index in range(args.rounds):
            for engine in ENGINES[index:] + ENGINES[:index]:
                with tempfile.TemporaryDirectory(dir=tmp) as work:
                    result = trial(engine, binary, source, Path(work), reference,
                                   image=image, ffmpeg=ffmpeg, ffprobe=ffprobe, docker=docker)
                    emit(round=index + 1, **result)


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    try:
        main()
    except (OSError, RuntimeError, ValueError, subprocess.TimeoutExpired) as error:
        raise SystemExit(f"concert comparison failed: {error}") from None
