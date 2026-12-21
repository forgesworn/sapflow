#!/usr/bin/env python3
"""Trace generated AAC from the SRT sender to the recording on loopback.

Run from a checkout with release builds of sapflow and srt-loss-proxy.
Two local datagram relays observe both sides of the existing loss proxy.
This is a payload and fault-location check, not a performance comparison.
Use --compare for a release baseline and debug candidate on the same
source. Random drops and retries can still differ with wall-clock timing.
The fixtures are unencrypted and deleted on exit. No external inputs.
"""

import argparse
import bisect
import collections
import contextlib
import hashlib
import http.client
import json
import math
import os
from pathlib import Path
import re
import selectors
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parents[1]
HOST = "127.0.0.1"
NULL_TS = b"\x47\x1f\xff\x10" + bytes([255]) * 184
CASES = ("clean", "music", "tail", "follow", "startup", "stall", "ending", "series", "random", "libsrt")
PICTURE_LOSS = ("startup", "stall", "ending", "series", "overflow", "late", "capacity")
AUDIO = 257
VIDEO = 256


def require(condition, message):
    if not condition:
        raise ValueError(message)


def ts_packets(payload):
    require(len(payload) % 188 == 0 and len(payload) > 0, "unaligned generated MPEG-TS")
    for pos in range(0, len(payload), 188):
        packet = payload[pos:pos + 188]
        require(packet[0] == 0x47, "invalid generated TS sync")
        yield ((packet[1] & 31) << 8 | packet[2]), packet


def keyframe(pid, packet):
    return (pid == VIDEO and packet[1] & 64 and packet[3] & 32
            and packet[4] >= 1 and packet[5] & 64)


def audio_units(payloads, adts):
    """Map each generated AAC unit to all datagrams needed for its PES."""
    units = []
    data = bytearray()
    dependencies = set()

    def finish():
        if not data:
            return
        require(data[:3] == b"\0\0\1" and int.from_bytes(data[4:6], "big") + 6 == len(data),
                "incomplete source audio PES")
        pos = 9 + data[8]
        while pos < len(data):
            require(pos + 7 <= len(data) and data[pos] == 255 and data[pos + 1] & 241 == 241,
                    "expected generated ADTS with seven-byte header")
            size = (data[pos + 3] & 3) * 2048 + data[pos + 4] * 8 + (data[pos + 5] >> 5)
            require(7 < size <= len(data) - pos, "invalid generated ADTS duration")
            start = pos if adts else pos + 7
            digest = hashlib.sha256(data[start:pos + size]).hexdigest()
            units.append((digest, frozenset(dependencies)))
            pos += size
        dependencies.clear()
        data.clear()

    for index, payload in enumerate(payloads):
        for pid, packet in ts_packets(payload):
            if pid != AUDIO:
                continue
            if packet[1] & 64:
                finish()
            require(packet[3] & 16, "source audio TS has no payload")
            pos = 5 + packet[4] if packet[3] & 32 else 4
            data.extend(packet[pos:])
            dependencies.add(index)
    finish()
    require(units, "no generated audio")
    return units


def source(folder, seconds, distinct, rate):
    # The original constant tone pins the six-unit tail. Stereo chirps give
    # distinct packet hashes for identifying individual mid-show omissions.
    clip = folder / "source.ts"
    tone = ("aevalsrc=0.125*sin(2*PI*t*(440+5*t))|0.1*sin(2*PI*t*(663+11*t)):s=48000"
            if distinct else "sine=frequency=440:sample_rate=48000")
    subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30",
                    "-f", "lavfi", "-i", tone, "-pix_fmt", "yuv420p", "-c:v", "libx264", "-threads:v", "2",
                    "-preset", "veryfast", "-tune", "zerolatency", "-g", "30", "-b:v", "2500k", "-maxrate", "2500k",
                    "-bufsize", "2500k", "-c:a", "aac", "-b:a", rate, "-t", str(seconds), "-f", "mpegts", clip],
                   check=True, timeout=60)
    wire = subprocess.check_output(["ffmpeg", "-v", "error", "-i", clip, "-c", "copy", "-f", "mpegts", "-"], timeout=15)
    # The black-box sender reads fixed-size chunks from stdin. Stuff
    # the last one with valid TS null packets, never a new DATA sequence.
    return wire + NULL_TS * ((-len(wire) // 188) % 7)


class Trace:
    def __init__(self, case, wire):
        self.case = case
        self.payloads = [wire[pos:pos + 1316] for pos in range(0, len(wire), 1316)]
        self.tail = len(self.payloads) - 1
        if self.case == "follow":
            self.payloads.append(NULL_TS * 7)
        self.sent = {}
        self.initial = None
        self.blocked = set()
        self.arrived = {}
        self.tail_retries = 0
        self.retry_first = set()
        keys = [i for i, payload in enumerate(self.payloads)
                if any(keyframe(pid, ts) for pid, ts in ts_packets(payload))]
        if case in PICTURE_LOSS:
            # Lose the inside of the IDR, away from PAT/PMT/audio in the
            # datagram that may also contain its PES header.
            quarter = len(keys) // 4
            second = len(keys) - quarter - 1
            series = keys[quarter:quarter + 1] + keys[second:second + 2]
            for index in {"startup": keys[:3], "overflow": keys[:5], "stall": keys[3:6], "late": keys[3:8],
                          "capacity": keys[3:8],
                          "ending": keys[-3:], "series": series}[case]:
                require(all(pid == VIDEO and not packet[1] & 64
                            for pid, packet in ts_packets(self.payloads[index + 1])), "expected IDR interior")
                self.blocked.add(index + 1)

    def admit(self, data, before):
        if len(data) < 16 or data[0] & 128:
            return True
        seq, flags = struct.unpack_from(">II", data)
        if self.initial is None:
            self.initial = seq
        index = (seq - self.initial) & 0x7fffffff
        payload = data[16:]
        if index >= len(self.payloads) or self.payloads[index] != payload:
            pos = self.payloads.index(payload) if payload in self.payloads else None
            raise ValueError(f"source bytes differ in SRT DATA {index}, source {pos}, original={not flags & 0x04000000}")
        if before:
            original = not flags & 0x04000000
            if not original and index not in self.sent:
                self.retry_first.add(index)
            self.sent.setdefault(index, time.monotonic())
            if index == self.tail:
                if not original:
                    self.tail_retries += 1
                elif self.case in ("tail", "follow"):
                    return False  # Lose only the original. Always pass a retry.
            if index in self.blocked:
                return False
        else:
            self.arrived.setdefault(index, time.monotonic())
        return True


def stop(child, sig=signal.SIGTERM):
    if child.poll() is None:
        child.send_signal(sig)
        try:
            child.wait(timeout=5)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait(timeout=3)
            raise


def hls_get(port, name):
    require(re.fullmatch(r"(stream\.m3u8|[a-zA-Z0-9_-]+_(init[0-9]*|seg[0-9]+)\.mp4)", name), "unexpected HLS URI")
    conn = http.client.HTTPConnection(HOST, port, timeout=2)
    try:
        conn.request("GET", "/live/event-audio/" + name)
        answer = conn.getresponse()
        if answer.status != 200:
            return None
        data = answer.read(16 << 20)
        require(len(data) < 16 << 20, "oversized generated HLS response")
        return data
    finally:
        conn.close()


def watch_hls(port, stop, updates):
    previous = None
    while not stop.wait(0.1):
        try:
            playlist = hls_get(port, "stream.m3u8")
            if playlist and playlist != previous:
                updates.append(time.monotonic())
                previous = playlist
        except (OSError, http.client.HTTPException):
            pass


def capture_hls(folder, port, max_maps):
    playlist = hls_get(port, "stream.m3u8")
    require(playlist, "no held playlist")
    text = playlist.decode()
    epochs = []
    for line in text.splitlines():
        new = re.fullmatch(r'#EXT-X-MAP:URI="([^"]+)"', line)
        if new:
            epochs.append([new[1]])
        elif line and line[0] != "#" and line != "gap.mp4":
            require(epochs, "missing HLS initialisation")
            epochs[-1].append(line)
    segments = sum(len(epoch) - 1 for epoch in epochs)
    require(0 < len(epochs) <= max_maps and 0 < segments <= 64, "unexpected generated epochs")
    for i, names in enumerate(epochs):
        require(len(names) > 1, "empty codec epoch")
        directory = folder / f"epoch-{i}"
        directory.mkdir()
        with (directory / "hls.mp4").open("wb") as out:
            for name in names:
                data = hls_get(port, name)
                require(data and out.tell() + len(data) <= 32 << 20, "missing or oversized media")
                out.write(data)
    return dict(segments=segments, maps=len(epochs), discontinuities=text.count("#EXT-X-DISCONTINUITY\n"),
                target_s=int(re.search(r"#EXT-X-TARGETDURATION:(\d+)", text)[1]),
                part_ms=round(1000 * float(re.search(r"PART-TARGET=([0-9.]+)", text)[1])))


def part_lengths(path, expected):
    """AAC payload count per fragment of our generated 48 kHz stream."""
    samples = json.loads(subprocess.check_output(
        ["ffprobe", "-v", "error", "-select_streams", "a", "-show_packets",
         "-show_entries", "packet=pos,data_hash,dts,duration", "-show_data_hash", "sha256",
         "-of", "json", path], timeout=15))["packets"]
    require([p["data_hash"].split(":")[-1] for p in samples] == expected[:len(samples)],
            "joined HLS and receiver recording differ")
    ends = []
    with path.open("rb") as media:
        while header := media.read(8):
            size, kind = struct.unpack(">I4s", header)
            require(size >= 8, "unexpected generated MP4 box")
            media.seek(size - 8, 1)
            if kind == b"mdat":
                ends.append(media.tell())
    counts = collections.Counter(bisect.bisect_right(ends, int(sample["pos"])) for sample in samples)
    require(counts and max(counts) < len(ends), "missing media data")
    return dict(aac_frames=len(samples), max_aac_part_ms=round(max(counts.values()) * 1024 / 48),
                first_dts=samples[0]["dts"], end_dts=samples[-1]["dts"] + 1024)


def compare_decoders(folder):
    """Measure head trim on generated chirps without assuming a priming value."""
    raw = subprocess.check_output(["ffmpeg", "-v", "error", "-threads", "1", "-i", folder / "hls.mp4",
                                  "-map", "0:a:0", "-f", "s16le", "-"], timeout=30)
    ff = memoryview(raw).cast("h")
    apple = memoryview((folder / "apple.s16le").read_bytes()).cast("h")
    gap = (len(ff) - len(apple)) // 2
    require(0 <= gap <= 4096 and len(apple) > 8192, "unexpected difference between decoders")
    # Independent channel checks across the entire programme. The chirps
    # change pitch, so matching only one local period cannot pass.
    stride = max(1, len(apple) // 1024)
    def align(channel):
        points = []
        for n, start in enumerate(range(0, len(apple) // 2 - stride, stride)):
            # Jitter the sampling phase to avoid period locking with the
            # fixture. Normalise every shift, including the losing ones.
            i = (start + (n * 7919) % stride) * 2 + channel
            points.append((i, apple[i]))
        energy = sum(a * a for _, a in points)
        def score(offset):
            cross, power = 0, 0
            for i, a in points:
                b = ff[i + offset * 2]
                cross += a * b
                power += b * b
            return cross / max(1, math.sqrt(energy * power))
        offset = max(range(gap + 1), key=score)
        return offset, score(offset)
    left, right = align(0), align(1)
    return dict(ffmpeg_frames=len(ff) // 2, trim_l=left[0], trim_r=right[0],
                correlation=round(min(left[1], right[1]), 6))


@contextlib.contextmanager
def isolated_player(folder):
    """Disposable device set. The only extra trust lives in this simulator."""
    def run(*cmd, **options):
        return subprocess.check_output(cmd, text=True, timeout=options.pop("timeout", 45), **options).strip()

    sdk = run("xcrun", "--sdk", "iphonesimulator", "--show-sdk-path")
    player = folder / "player"
    run("xcrun", "--sdk", "iphonesimulator", "swiftc", "-parse-as-library",
        "-target", "arm64-apple-ios26.0-simulator", "-sdk", sdk, "-module-cache-path", folder / "cache",
        Path(__file__).with_suffix(".swift"), "-o", player, timeout=90)
    runtimes = json.loads(run("xcrun", "simctl", "list", "runtimes", "--json"))["runtimes"]
    runtime = max((r for r in runtimes if r["isAvailable"] and ".iOS-" in r["identifier"]),
                  key=lambda r: tuple(map(int, r["version"].split("."))))
    devices = folder / "devices"
    devices.mkdir()
    ctl = ["xcrun", "simctl", "--set", devices]
    device = run(*ctl, "create", "Generated audio probe", "com.apple.CoreSimulator.SimDeviceType.iPhone-16",
                 runtime["identifier"])
    try:
        run(*ctl, "bootstatus", device, "-b", timeout=150)
        yield ctl, device, player
    finally:
        with contextlib.suppress(subprocess.TimeoutExpired, subprocess.CalledProcessError):
            run(*ctl, "shutdown", device, timeout=30)
        run(*ctl, "delete", device)
        require(device not in run(*ctl, "list", "devices", "--json"), "disposable simulator still present")
        print("Deleted isolated iOS " + runtime["version"] + " simulator", file=sys.stderr, flush=True)


def run_trial(folder, case, seed, base, seconds, sources, debug, concert, apple, stereo_kbps=None, player=False, h2=False):
    reference = case == "libsrt"
    random_loss = case in ("random", "libsrt")
    distinct = case not in ("clean", "tail", "follow")
    latency = 200 if distinct else 2000
    rate = "192k" if case == "series" else "128k"
    if distinct and stereo_kbps:
        rate = f"{stereo_kbps}k"
    key = distinct, rate
    if key not in sources:
        sources[key] = source(folder, seconds, distinct, rate)
    wire = sources[key]
    trace = Trace(case, wire)
    target, first, proxy, second, http = range(base, base + 5)
    subprocess.run(["python3", "-B", ROOT / "scripts/srt-loss-udp.py", "free", "--udp", *map(str, range(base, base + 4)),
                    "--tcp", str(http)], check=True, timeout=3)
    env = {"PATH": os.environ["PATH"], "NO_COLOR": "1", "RUST_LOG": "warn,sapflow::srt_own=info",
           "SAPFLOW_OPEN_PUBLISH": "1", "SAPFLOW_SRT_ADDR": f"{HOST}:{target}", "SAPFLOW_RTMP_ADDR": "off",
           "SAPFLOW_HTTP_ADDR": f"{HOST}:{http}", "SAPFLOW_RECORDINGS": str(folder / "rec")}
    if concert:
        env["SAPFLOW_TS_CONCERT_AUDIO"] = "1"
    if case == "capacity":
        # The first fallback consumes one of two rolls. A new picture
        # must wait until both wall and media clocks restore that credit.
        env.update(SAPFLOW_RECORDING_ROLL_BURST="2", SAPFLOW_RECORDING_ROLL_REFILL="5")
    if apple:
        env["SAPFLOW_SEGMENT_COUNT"] = "64"
    with contextlib.ExitStack() as stack:
        def launch(name, args, output=None):
            log = stack.enter_context((folder / (name + ".log")).open("wb"))
            channel = stack.enter_context(output.open("wb")) if output else log
            stdin = subprocess.PIPE if name == "sender" else subprocess.DEVNULL
            child = subprocess.Popen(args, cwd=folder, env=env, stdin=stdin, stdout=channel, stderr=log)
            stack.callback(stop, child)
            return child

        player_port = http
        if h2:
            player_port += 1
            template = (ROOT / "scripts/behind-caddy.Caddyfile").read_text()
            config = template.replace("\tadmin off\n", "\tadmin off\n\tskip_install_trust\n")
            require("skip_install_trust" in config, "unrecognised Caddy template")
            config = config.replace("\ttls internal\n",
                "\ttls internal\n\tlog {\n\t\toutput stdout\n\t\tformat json\n\t}\n")
            (folder / "Caddyfile").write_text(config)
            isolated = dict(PATH=env["PATH"], HOME=str(folder), TMPDIR=str(folder),
                            XDG_DATA_HOME=str(folder / "data"), XDG_CONFIG_HOME=str(folder / "config"),
                            CADDY_HTTPS_PORT=str(player_port), CADDY_SITE=HOST, CADDY_PROTOCOLS="h1 h2",
                            CADDY_SITE_EXTRA=f"bind {HOST}", CADDY_PROXY_EXTRA="", SAPFLOW_UPSTREAM=f"{HOST}:{http}")
            log = stack.enter_context((folder / "caddy.log").open("wb"))
            caddy = subprocess.Popen(["caddy", "run", "--config", "Caddyfile"], cwd=folder, env=isolated,
                                     stdin=subprocess.DEVNULL, stdout=log, stderr=log)
            stack.callback(stop, caddy)
            until = time.monotonic() + 5
            while not (roots := list(folder.rglob("root.crt"))) and caddy.poll() is None and time.monotonic() < until:
                time.sleep(0.05)
            require(len(roots) == 1 and caddy.poll() is None, "missing isolated loopback trust root")
            ctl, device, probe = h2
            subprocess.run([*ctl, "keychain", device, "add-root-cert", roots[0]], timeout=30, check=True)

        listener = launch("receiver", ["srt-live-transmit", f"srt://{HOST}:{target}?mode=listener&latency={latency}",
                                       "file://con"], folder / "receiver.ts") if reference else launch(
            "receiver", [ROOT / "target" / ("debug" if debug else "release") / "sapflow"])
        selector = stack.enter_context(selectors.DefaultSelector())
        clients = {}
        for port, destination in [(first, proxy), (second, target)]:
            sock = stack.enter_context(socket.socket(socket.AF_INET, socket.SOCK_DGRAM))
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 1024 * 1024)
            sock.bind((HOST, port))
            selector.register(sock, selectors.EVENT_READ, (port == first, (HOST, destination)))

        def relay(duration, ready=lambda: False):
            deadline = time.monotonic() + duration
            while time.monotonic() < deadline:
                if ready():
                    return True
                for key, _ in selector.select(min(0.02, max(0, deadline - time.monotonic()))):
                    sock = key.fileobj
                    before, destination = key.data
                    packet, peer = sock.recvfrom(65535)
                    if peer == destination:
                        sock.sendto(packet, clients[sock])
                    else:
                        require(peer[0] == HOST and clients.setdefault(sock, peer) == peer, "unexpected peer")
                        if trace.admit(packet, before):
                            sock.sendto(packet, destination)
            return False

        impairment = launch("proxy", [ROOT / "target/release/srt-loss-proxy", "--listen", f"{HOST}:{proxy}",
                                      "--target", f"{HOST}:{second}", "--latency-ms", str(latency),
                                      "--loss", "random:20" if random_loss else "none", "--seed", str(seed),
                                      "--delay-ms", "30", "--jitter-ms", "15", "--jitter-order", "keep"])
        time.sleep(0.5)
        stream_id = "" if reference else "&streamid=publish:live/event-audio"
        sender = launch("sender", ["srt-live-transmit", "-a:no", "-c:1316", "file://con",
                                   f"srt://{HOST}:{first}?latency={latency}{stream_id}"])
        require(relay(6, lambda: b"SRT target connected" in (folder / "sender.log").read_bytes()), "connection timeout")
        # Pace complete datagrams to stdin. UDP ingress can itself drop
        # bytes before a sender assigns an SRT sequence under congestion.
        pipe = stack.enter_context(sender.stdin)
        os.set_blocking(pipe.fileno(), False)
        if apple:
            first_live = []
            done = threading.Event()
            watcher = threading.Thread(target=watch_hls, args=(http, done, first_live))
            watcher.start()
            stack.callback(watcher.join)
            stack.callback(done.set)
        playback = None
        next_datagram = time.monotonic()
        interval = seconds * 1316 / len(wire)
        for pos in range(0, len(wire), 1316):
            relay(next_datagram - time.monotonic())
            next_datagram = max(next_datagram + interval, time.monotonic() - interval)
            if player and first_live and playback is None:
                command = [*ctl, "spawn", device, probe, "--player-h2"] if h2 else [apple, "--player"]
                playback = launch("player", [*command, str(player_port), str(seconds - 2)], folder / "playback.json")
            require(os.write(pipe.fileno(), wire[pos:pos + 1316]) == 1316, "sender ingress stalled")
        require(relay(2, lambda: trace.tail in trace.sent), "generated media did not reach sender")
        relay(0.25)
        if case == "follow":
            require(os.write(pipe.fileno(), NULL_TS * 7) == 1316, "sender ingress stalled")
        relay(latency / 1000 + 2)
        if apple:
            done.set()
            watcher.join()
        pipe.close()
        stop(sender)
        relay(1)
        stop(impairment, signal.SIGINT)
        if apple:
            metadata = capture_hls(folder, http, 9 if random_loss and concert else 3)
            metadata["max_playlist_pause_ms"] = max((round((b - a) * 1000) for a, b in zip(first_live, first_live[1:])), default=0)
            if player:
                require(playback is not None, "playlist never started")
                status = playback.wait(timeout=5)
                report = (folder / "playback.json").read_text()
                require(status == 0, report[:220] or "muted AVPlayer rejected the live stream")
                metadata["player"] = json.loads(report)
                if h2:
                    requests = (folder / "caddy.log").read_bytes().count(b'"proto":"HTTP/2.0"')
                    require(requests > 0, "Caddy did not observe HTTP/2")
                    metadata["player"]["http2_requests"] = requests
        stop(listener, signal.SIGINT)
        require(all(child.returncode == 0 for child in (sender, listener, impairment)), "transport subprocess failed")
    require(len(trace.sent) == len(trace.payloads), f"{len(trace.payloads) - len(trace.sent)} payloads absent before impairment")
    result, received = analyse(folder, trace, latency, seed, reference, distinct, concert)
    result["audio_rate"] = rate
    if apple:
        epochs = []
        for i in range(metadata["maps"]):
            directory = folder / f"epoch-{i}"
            details = part_lengths(directory / "hls.mp4", received)
            received = received[details["aac_frames"]:]
            command = [apple]
            tracks = subprocess.check_output(["ffprobe", "-v", "error", "-show_entries", "stream=codec_type",
                                              "-of", "csv=p=0", directory / "hls.mp4"], text=True, timeout=10)
            if "video" not in tracks.splitlines():
                command.append("--audio-only")
            check = subprocess.run(command, cwd=directory, capture_output=True, text=True, timeout=45)
            require(check.returncode == 0, check.stdout[-1000:] or "AVFoundation decoder failed")
            details.update(json.loads(check.stdout))
            details.update(compare_decoders(directory))
            epochs.append(details)
        require(not received, "HLS and recording AAC counts differ")
        if len(epochs) == 1:
            metadata.update(epochs[0])
        else:
            metadata["epochs"] = epochs
        metadata["first_playlist_ms"] = round(1000 * (first_live[0] - trace.sent[0])) if first_live else None
        result["hls"] = metadata
    return result


def analyse(folder, trace, latency, seed, reference, distinct, concert):
    outputs = [folder / "receiver.ts"] if reference else list((folder / "rec/live/event-audio").glob("*.mp4"))
    # The diagnostic random-loss case can exercise repeated handovers.
    # At most eight charged rolls fit in the default one-minute burst.
    max_files = 9 if concert and trace.case == "random" else 3
    require(1 <= len(outputs) <= max_files, "unexpected recording file count")
    received, counts_by_file = [], []
    errors = 0
    for path in sorted(outputs):
        probe = subprocess.check_output(["ffprobe", "-v", "quiet", "-select_streams", "a", "-show_packets",
                                         "-show_entries", "stream=channels:packet=data_hash,dts",
                                         "-show_data_hash", "sha256", "-of", "json", path],
                                        timeout=20)
        media = json.loads(probe)
        require(media["streams"][0]["channels"] == (2 if distinct else 1), "unexpected audio layout")
        packets = media["packets"]
        require(packets, "no receiver audio")
        if not reference:
            require(all(a["dts"] < b["dts"] for a, b in zip(packets, packets[1:])), "non-increasing AAC decode time")
        received.extend(p["data_hash"].split(":")[-1] for p in packets)
        counts_by_file.append(len(packets))
        decoded = subprocess.run(["ffmpeg", "-v", "error", "-threads", "2", "-i", path, "-f", "null", "-"],
                                 check=True, capture_output=True, timeout=30)
        errors += len(decoded.stderr.splitlines())
        if not reference:
            require(not decoded.stderr, "Sapflow recording has decoder errors")
    units = audio_units(trace.payloads, reference)
    source_hashes = [digest for digest, _ in units]
    counts = collections.Counter(received)
    absent = set(range(trace.tail + 1)) - trace.arrived.keys()
    # Observer time is not the receiver's TSBPD deadline. A first
    # observation of a retry has no reliable original send timestamp.
    late = {i for i, at in trace.arrived.items() if i not in trace.retry_first and at - trace.sent[i] > latency / 1000}
    affected = {i for i, (_, deps) in enumerate(units) if deps & absent}
    late_units = {i for i, (_, deps) in enumerate(units) if deps & late}
    tail_units = sum(1 for _, deps in units if trace.tail in deps)
    if not distinct:
        require(received == source_hashes[:len(received)], "receiver output differs before tail")
        expected_loss = tail_units if trace.case == "tail" else 0
        require(len(received) == len(units) - expected_loss, "unexpected tail loss")
        require(absent == ({trace.tail} if trace.case == "tail" else set()), "unexpected wire loss")
        if trace.case == "follow":
            require(len(trace.payloads) == trace.tail + 2 and trace.tail_retries > 0, "tail was not recovered")
        matched = set(range(len(received)))
    else:
        require(len(set(source_hashes)) == len(units), "ambiguous generated audio hashes")
        matched = {i for i, digest in enumerate(source_hashes) if counts[digest]}
        require(matched and (reference or received == [source_hashes[i] for i in sorted(matched)]),
                "unrecognised or reordered Sapflow audio")
        if trace.case in PICTURE_LOSS:
            require(not affected and len(absent) == (5 if trace.case in ("overflow", "late", "capacity") else 3) and absent == trace.blocked, "faults were not video only")
    missing = set(range(len(units))) - matched
    log = (folder / "receiver.log").read_text(errors="replace")
    stats = {k: int(v) for k, v in re.findall(r"\b(received|dropped|belated|lost|retransmitted)=(\d+)", log)}
    fields = re.findall(r"\b(displaced_aac|displaced_bytes|first_pts_90k|last_pts_90k)=(-?\d+)", log)
    startup = {k: int(v) for k, v in fields}
    return dict(case=trace.case, seed=seed, latency_ms=latency, source_aac=len(units), output_aac=len(received),
                startup_loss=startup,
                identical_aac=len(matched), missing_aac=len(missing), prefix=min(matched), suffix=len(units) - max(matched) - 1,
                source_datagrams=trace.tail + 1, first_seen_as_retry=len(trace.retry_first), absent=len(absent), arrived_after_latency=len(late),
                absent_pes_aac=len(affected), absent_pes_missing=len(missing & affected),
                late_pes_missing=len((missing - affected) & late_units),
                other_missing=len(missing - affected - late_units), tail_pes_aac=tail_units, tail_retries=trace.tail_retries,
                decode_messages=errors, recordings=counts_by_file, receiver=stats), received


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--case", nargs="+", choices=(*CASES, "overflow", "late", "capacity"), default=list(CASES))
    parser.add_argument("--port-base", type=int, default=31600)
    parser.add_argument("--seconds", type=int, choices=range(6, 61), default=30, metavar="6..60")
    parser.add_argument("--seed", type=int, choices=range(1, 101), default=3, metavar="1..100")
    build = parser.add_mutually_exclusive_group()
    build.add_argument("--compare", action="store_true", help="run release then debug on identical generated media")
    build.add_argument("--debug", action="store_true", help="use the debug Sapflow binary and release proxy")
    parser.add_argument("--stereo-kbps", type=int, choices=(128, 192, 256, 320))
    parser.add_argument("--concert", action="store_true", help="enable the server's TS concert audio option")
    parser.add_argument("--player-h2", action="store_true", help="isolate Caddy and its ephemeral CA for AVPlayer")
    parser.add_argument("--player", action="store_true", help="measure live muted AVPlayer progression on loopback")
    parser.add_argument("--apple", action="store_true", help="decode stereo HLS fragments with AVFoundation on macOS")
    args = parser.parse_args()
    require(30500 < args.port_base <= 65000 and len(args.case) <= len(CASES) + 3, "invalid port block or case count")
    require("overflow" not in args.case or (args.concert and args.seconds >= 8 and not args.compare),
            "overflow requires --concert and at least 8 seconds on a single build")
    require("late" not in args.case or (args.concert and args.seconds >= 11 and not args.compare),
            "late requires --concert and at least 11 seconds on a single build")
    require("capacity" not in args.case or (args.concert and args.seconds >= 15 and not args.compare),
            "capacity requires --concert and at least 15 seconds on a single build")
    args.player |= args.player_h2
    require(not args.player or (args.apple and args.seconds >= 8), "player requires --apple and at least 8 seconds")
    require(not args.apple or set(args.case) <= {"music", *PICTURE_LOSS, "random"}, "choose stereo Sapflow cases")
    with tempfile.TemporaryDirectory(prefix="sapflow-decoder-") as name:
        apple = None
        if args.apple:
            apple = Path(name) / "decode"
            subprocess.run(["xcrun", "swiftc", "-parse-as-library", Path(__file__).with_suffix(".swift"),
                            "-o", apple], timeout=90, check=True)
        with isolated_player(Path(name)) if args.player_h2 else contextlib.nullcontext() as ios:
            qualify(args, apple, ios)


def qualify(args, apple, ios):
    sources = {}
    base = args.port_base
    for case in args.case:
        for debug in ([False, True] if args.compare and case != "libsrt" else [args.debug]):
            with tempfile.TemporaryDirectory(prefix="sapflow-audio-") as name:
                result = run_trial(Path(name), case, args.seed, base, args.seconds, sources, debug, args.concert, apple,
                                   args.stereo_kbps, args.player, ios)
                result["receiver_build"] = "libsrt" if case == "libsrt" else "debug" if debug else "release"
                print(json.dumps(result, sort_keys=True), flush=True)
                # Preserve the established control thresholds. Concert
                # recovery requires every AAC payload in order.
                if case == "music":
                    require(result["missing_aac"] == 0, "lost AAC without damage")
                if not args.compare or debug:
                    limit = {"startup": 112, "stall": 82, "ending": 82}.get(case)
                    if args.concert and case in PICTURE_LOSS:
                        limit = 0
                    if limit is not None:
                        require(result["missing_aac"] <= limit, "too much intact AAC lost with the picture")
                    if case == "capacity":
                        files = result["recordings"]
                        require(len(files) == 3 and files[1] * 1024 >= 5 * 48_000,
                                "unexpected picture return before recording credit recovered")
                    if apple and case != "random" and args.concert:
                        hls = result["hls"]
                        require(hls["target_s"] >= 4 and hls["discontinuities"] == hls["maps"] - 1,
                                "unexpected concert timeline")
                        epochs = hls.get("epochs", [hls])
                        expected_video = {"startup": [False, True], "overflow": [False, True],
                                          "late": [True, False, True],
                                          "capacity": [True, False, True]}.get(case, [True])
                        require([e["pictures"] > 0 for e in epochs] == expected_video,
                                "unexpected track changes during concert recovery")
                        if args.player_h2:
                            player = hls["player"]
                            require(player["played_ms"] > (args.seconds - 4) * 1000 and not player["stalls"]
                                    and not player["errors"], "AVPlayer did not sustain playback over HTTP/2")
                        require([e["aac_frames"] for e in epochs] == result["recordings"], "recording epoch mismatch")
                        require(sum(e["ffmpeg_frames"] for e in epochs) == result["source_aac"] * 1024,
                                "unexpected FFmpeg duration")
                        for previous, current in zip(epochs, epochs[1:]):
                            require(previous["end_dts"] == current["first_dts"], "AAC clock gap at promotion")
                        for epoch in epochs:
                            require(epoch["trim_l"] == epoch["trim_r"] == epoch["ffmpeg_frames"] - epoch["pcm_frames"]
                                    and epoch["correlation"] > 0.999, "unexplained decoder difference")
                base += 6


if __name__ == "__main__":
    main()
