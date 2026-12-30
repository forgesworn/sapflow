#!/usr/bin/env python3
"""Generated UDP publisher, and checks of decoded cadence, A/V sync and recording layout."""

import argparse
from fractions import Fraction
import importlib.util
import json
from pathlib import Path
import re
import signal
import socket
import subprocess
import sys
import time

sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("srt_loss_udp", Path(__file__).with_name("srt-loss-udp.py"))
udp = importlib.util.module_from_spec(spec)
spec.loader.exec_module(udp)


def stop(child):
    if child is None:
        return
    if child.poll() is None:
        child.terminate()
    try:
        child.wait(timeout=2)
    except subprocess.TimeoutExpired:
        child.kill()
        child.wait(timeout=2)


def publish(uri, seconds, port, ffmpeg="ffmpeg", srt="srt-live-transmit", drain=2.1, source=None):
    if not 0 < seconds <= 60 or not 0 <= drain <= 3:
        raise ValueError("bounded generated publisher duration required")
    udp.check_free([port], [])
    cancelled = False

    def cancel(_signum, _frame):
        nonlocal cancelled
        cancelled = True

    handlers = {signum: signal.signal(signum, cancel) for signum in (signal.SIGINT, signal.SIGTERM)}
    sender = encoder = None
    try:
        sender = subprocess.Popen([srt, "-q", "-a:no", "-c:1316", f"udp://127.0.0.1:{port}", uri],
                                  stdin=subprocess.DEVNULL)
        deadline = time.monotonic() + 5
        while not cancelled and sender.poll() is None and time.monotonic() < deadline:
            if udp.owns_udp(sender.pid, port):
                break
            time.sleep(0.025)
        else:
            if cancelled:
                return 130
            raise ValueError("sender exited or did not own its UDP input before deadline")
        media_args = [
            "-f", "lavfi", "-i",
            "testsrc=size=1280x720:rate=30", "-f", "lavfi", "-i",
            "sine=frequency=440:sample_rate=48000", "-t", str(seconds), "-pix_fmt", "yuv420p",
            "-c:v", "libx264", "-preset", "veryfast", "-tune", "zerolatency", "-g", "30",
            "-b:v", "2500k", "-c:a", "aac", "-b:a", "128k",
        ]
        if source is not None:
            media_args = ["-copyts", "-i", str(source), "-map", "0", "-c", "copy", "-mpegts_copyts", "1"]
        command = [ffmpeg, "-hide_banner", "-loglevel", "error", "-re", *media_args, "-f", "mpegts",
                   f"udp://127.0.0.1:{port}?pkt_size=1316"]
        encoder = subprocess.Popen(command, stdin=subprocess.DEVNULL)
        deadline = time.monotonic() + seconds + 10
        while not cancelled and time.monotonic() < deadline:
            if sender.poll() is not None:
                return sender.returncode or 1
            if encoder.poll() is not None:
                if encoder.returncode:
                    return encoder.returncode
                # Allow the negotiated two-second TSBPD delay before shutdown.
                until = time.monotonic() + drain
                while not cancelled and sender.poll() is None and time.monotonic() < until:
                    time.sleep(0.025)
                if cancelled:
                    return 130
                return (sender.returncode or 1) if sender.poll() is not None else 0
            time.sleep(0.025)
        return 130 if cancelled else 1
    finally:
        stop(encoder)
        stop(sender)
        for signum, handler in handlers.items():
            signal.signal(signum, handler)


def cadence(framehash):
    timebase = None
    pts = []
    for line in framehash.splitlines():
        if line.startswith("#tb"):
            match = re.fullmatch(r"#tb\s+0:\s+(\d+)/(\d+)", line.strip())
            if match is None:
                raise ValueError("one decoded video stream required")
            timebase = Fraction(int(match[1]), int(match[2]))
        elif line.strip() and not line.startswith("#"):
            fields = [field.strip() for field in line.split(",")]
            if len(fields) != 6 or fields[0] != "0":
                raise ValueError("invalid decoded framehash row")
            pts.append(int(fields[2]))
    if timebase is None or timebase <= 0 or len(pts) < 30:
        raise ValueError("at least30 decoded video frames with a positive timebase required")
    steps = [(right - left) * timebase for left, right in zip(pts, pts[1:])]
    if any(step <= 0 or step > Fraction(2, 30) + Fraction(1, 90000) for step in steps):
        raise ValueError("decoded video PTS must advance by at most two30fps frames")
    span = (pts[-1] - pts[0]) * timebase
    fps = Fraction(len(pts) - 1, 1) / span
    if fps < 25:
        raise ValueError("decoded mean video cadence below25fps")
    return dict(decoded_video_frames=len(pts), first_pts=pts[0], last_pts=pts[-1],
                timebase=str(timebase), maximum_step_seconds=float(max(steps)), mean_fps=float(fps))


def check_media(media):
    result = subprocess.run([
        "ffmpeg", "-hide_banner", "-v", "error", "-xerror", "-i", str(media),
        "-map", "0:v:0", "-an", "-fps_mode", "passthrough", "-f", "framehash", "-",
    ], capture_output=True, text=True, timeout=30)
    if result.returncode or result.stderr.strip():
        raise ValueError("video decoding failed or emitted error messages")
    return cadence(result.stdout)


SYNC_FRAME = Fraction(1, 25)
SYNC_FLASHES = (1.4, 5.4, 6.4)


def make_sync_source(path, delay_ms):
    # Eight quiet seconds with white flashes and audible tone onsets. Leave
    # room at either end for the publisher and viewer to start and drain.
    def pulses(delay):
        return "+".join(f"between(t,{at + delay:.3f},{at + delay + 0.16:.3f})" for at in SYNC_FLASHES)

    subprocess.run([
        "ffmpeg", "-hide_banner", "-nostdin", "-loglevel", "error", "-y",
        "-f", "lavfi", "-i", "color=black:size=320x240:rate=25",
        "-f", "lavfi", "-i", f"aevalsrc='0.45*sin(2*PI*880*t)*({pulses(delay_ms / 1000)})':s=48000",
        "-t", "8", "-vf", f"drawbox=color=white:t=fill:enable='{pulses(0)}'",
        "-c:v", "libx264", "-preset", "veryfast", "-tune", "zerolatency",
        "-g", "25", "-sc_threshold", "0", "-c:a", "aac", "-f", "mpegts", str(path),
    ], check=True, timeout=30)


def marker_offsets(path):
    # Decode with a common timestamp origin. A packet-PTS or duration check
    # alone can miss a decodable recording that plays the wrong audio frame.
    def inspect(track, filters):
        flags = ["-fps_mode", "passthrough"] if track == "v" else []
        result = subprocess.run([
            "ffmpeg", "-hide_banner", "-nostdin", "-v", "error", "-xerror", "-copyts", "-i", str(path),
            "-map", f"0:{track}:0", f"-filter:{track}", filters, *flags, "-f", "null", "-",
        ], capture_output=True, text=True, timeout=30)
        if result.returncode:
            raise ValueError(f"{path}: {track} marker decoding failed: {result.stderr.strip()}")
        return result.stdout

    video = inspect("v", "scale=16:16,signalstats,metadata=print:key=lavfi.signalstats.YAVG:file=-")
    audio = inspect("a", "silencedetect=n=-32dB:d=0.1,ametadata=print:key=lavfi.silence_end:file=-")
    flashes = []
    was_bright = False
    for timestamp, luma in re.findall(r"pts_time:([^\s]+)\s+lavfi\.signalstats\.YAVG=([^\s]+)", video):
        bright = float(luma) > 160
        if bright and not was_bright:
            flashes.append(Fraction(timestamp))
        was_bright = bright
    tones = [Fraction(at) for at in re.findall(r"lavfi\.silence_end=([^\s]+)", audio)]
    if not flashes or len(flashes) != len(tones):
        raise ValueError(f"{path}: found {len(flashes)} flashes and {len(tones)} tones")
    return [tone - flash for flash, tone in zip(flashes, tones)]


def check_sync_offsets(actual, expected):
    if len(actual) != len(expected):
        raise ValueError(f"expected {len(expected)} marker pairs, found {len(actual)}")
    error = [received - sent for received, sent in zip(actual, expected)]
    if any(abs(delta) > SYNC_FRAME for delta in error):
        raise ValueError(f"A/V offset changed beyond one 25fps frame: {[round(float(d) * 1000, 1) for d in error]} ms")
    return [round(float(delta) * 1000, 1) for delta in error]


def check_sync(media, sources):
    expected = []
    for source in sources:
        offsets = marker_offsets(source)
        if len(offsets) != len(SYNC_FLASHES):
            raise ValueError(f"{source}: expected {len(SYNC_FLASHES)} source marker pairs, found {len(offsets)}")
        expected.extend(offsets)
    return check_sync_offsets(marker_offsets(media), expected)


def check_indexed(path):
    """A finished recording is an ordinary MP4: `ftyp`, one `mdat`, then the index."""
    kinds, at, size = [], 0, path.stat().st_size
    with path.open("rb") as recording:
        while at < size and len(kinds) < 4:
            recording.seek(at)
            header = recording.read(16)
            length = int.from_bytes(header[:4], "big")
            if length == 1:
                length = int.from_bytes(header[8:], "big")
            if len(header) < 8 or length < 8 or length > size - at:
                raise ValueError(f"{path.name}: a box at byte {at} does not fit the file")
            kinds.append(header[4:8].decode("latin-1"))
            at += length
    if kinds != ["ftyp", "mdat", "moov"]:
        raise ValueError(f"{path.name}: starts {', '.join(kinds)}, not ftyp, mdat, moov")


def check_tcp_ports(ports):
    # Match a restarting server: permit TIME_WAIT, refuse a live listener.
    owned = []
    try:
        for port in ports:
            probe = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            owned.append(probe)
            probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            probe.bind(("127.0.0.1", port))
            probe.listen(1)
    finally:
        for probe in owned:
            probe.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    publisher = commands.add_parser("publish")
    publisher.add_argument("--uri", required=True)
    publisher.add_argument("--seconds", type=float, required=True)
    publisher.add_argument("--port", type=udp.port_number, required=True)
    publisher.add_argument("--source", type=Path, help="play a generated H.264/AAC TS fixture")
    media = commands.add_parser("cadence")
    media.add_argument("media", type=Path)
    source = commands.add_parser("sync-source")
    source.add_argument("path", type=Path)
    source.add_argument("--delay-ms", type=int, choices=(0, 240), default=0)
    sync = commands.add_parser("sync")
    sync.add_argument("media", type=Path)
    sync.add_argument("sources", type=Path, nargs="+")
    indexed = commands.add_parser("indexed")
    indexed.add_argument("recordings", type=Path, nargs="+")
    ports = commands.add_parser("ports")
    ports.add_argument("--tcp", type=udp.port_number, nargs="+", required=True)
    args = parser.parse_args()
    if args.command == "publish":
        return publish(args.uri, args.seconds, args.port, source=args.source)
    if args.command == "ports":
        check_tcp_ports(args.tcp)
        return 0
    if args.command == "indexed":
        for recording in args.recordings:
            check_indexed(recording)
        return 0
    if args.command == "sync-source":
        make_sync_source(args.path, args.delay_ms)
        return 0
    if args.command == "sync":
        print(json.dumps({"av_offset_change_ms": check_sync(args.media, args.sources)}))
        return 0
    print(json.dumps(check_media(args.media), sort_keys=True))
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        print("Smoke media: " + str(error), file=sys.stderr)
        sys.exit(1)
