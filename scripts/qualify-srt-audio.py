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
import collections
import contextlib
import hashlib
import json
import os
from pathlib import Path
import re
import selectors
import signal
import socket
import struct
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
HOST = "127.0.0.1"
NULL_TS = b"\x47\x1f\xff\x10" + bytes([255]) * 184
CASES = ("clean", "tail", "follow", "startup", "stall", "ending", "random", "libsrt")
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


def source(folder, seconds, distinct):
    # The original constant tone pins the six-unit tail. Stereo chirps give
    # distinct packet hashes for identifying individual mid-show omissions.
    clip = folder / "source.ts"
    tone = ("aevalsrc=0.125*sin(2*PI*t*(440+5*t))|0.1*sin(2*PI*t*(663+11*t)):s=48000"
            if distinct else "sine=frequency=440:sample_rate=48000")
    subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30",
                    "-f", "lavfi", "-i", tone, "-pix_fmt", "yuv420p", "-c:v", "libx264", "-threads:v", "2",
                    "-preset", "veryfast", "-tune", "zerolatency", "-g", "30", "-b:v", "2500k", "-maxrate", "2500k",
                    "-bufsize", "2500k", "-c:a", "aac", "-b:a", "128k", "-t", str(seconds), "-f", "mpegts", clip],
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
        if case in ("startup", "stall", "ending"):
            # Lose the inside of the IDR, away from PAT/PMT/audio in the
            # datagram that may also contain its PES header.
            for index in {"startup": keys[:3], "stall": keys[3:6], "ending": keys[-3:]}[case]:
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


def run_trial(folder, case, seed, base, seconds, sources, debug):
    reference = case == "libsrt"
    random_loss = case in ("random", "libsrt")
    distinct = case not in ("clean", "tail", "follow")
    latency = 200 if distinct else 2000
    if distinct not in sources:
        sources[distinct] = source(folder, seconds, distinct)
    wire = sources[distinct]
    trace = Trace(case, wire)
    target, first, proxy, second, http = range(base, base + 5)
    subprocess.run(["python3", "-B", ROOT / "scripts/srt-loss-udp.py", "free", "--udp", *map(str, range(base, base + 4)),
                    "--tcp", str(http)], check=True, timeout=3)
    env = {"PATH": os.environ["PATH"], "NO_COLOR": "1", "RUST_LOG": "warn,sapflow::srt_own=info",
           "SAPFLOW_OPEN_PUBLISH": "1", "SAPFLOW_SRT_ADDR": f"{HOST}:{target}", "SAPFLOW_RTMP_ADDR": "off",
           "SAPFLOW_HTTP_ADDR": f"{HOST}:{http}", "SAPFLOW_RECORDINGS": str(folder / "rec")}
    with contextlib.ExitStack() as stack:
        def launch(name, args, output=None):
            log = stack.enter_context((folder / (name + ".log")).open("wb"))
            channel = stack.enter_context(output.open("wb")) if output else log
            stdin = subprocess.PIPE if name == "sender" else subprocess.DEVNULL
            child = subprocess.Popen(args, cwd=folder, env=env, stdin=stdin, stdout=channel, stderr=log)
            stack.callback(stop, child)
            return child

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
        next_datagram = time.monotonic()
        interval = seconds * 1316 / len(wire)
        for pos in range(0, len(wire), 1316):
            relay(next_datagram - time.monotonic())
            next_datagram = max(next_datagram + interval, time.monotonic() - interval)
            require(os.write(pipe.fileno(), wire[pos:pos + 1316]) == 1316, "sender ingress stalled")
        require(relay(2, lambda: trace.tail in trace.sent), "generated media did not reach sender")
        relay(0.25)
        if case == "follow":
            require(os.write(pipe.fileno(), NULL_TS * 7) == 1316, "sender ingress stalled")
        relay(latency / 1000 + 2)
        pipe.close()
        stop(sender)
        relay(1)
        stop(impairment, signal.SIGINT)
        stop(listener, signal.SIGINT)
        require(all(child.returncode == 0 for child in (sender, listener, impairment)), "transport subprocess failed")
    require(len(trace.sent) == len(trace.payloads), f"{len(trace.payloads) - len(trace.sent)} payloads absent before impairment")
    return analyse(folder, trace, latency, seed, reference, distinct)


def analyse(folder, trace, latency, seed, reference, distinct):
    outputs = [folder / "receiver.ts"] if reference else list((folder / "rec/live/event-audio").glob("*.mp4"))
    require(len(outputs) == 1, "expected a single recording")
    path = outputs[0]
    probe = subprocess.check_output(["ffprobe", "-v", "quiet", "-select_streams", "a", "-show_packets",
                                     "-show_entries", "stream=channels:packet=data_hash,dts",
                                     "-show_data_hash", "sha256", "-of", "json", path],
                                    timeout=20)
    media = json.loads(probe)
    require(media["streams"][0]["channels"] == (2 if distinct else 1), "unexpected audio layout")
    packets = media["packets"]
    if not reference:
        require(all(a["dts"] < b["dts"] for a, b in zip(packets, packets[1:])), "non-increasing AAC decode time")
    received = [p["data_hash"].split(":")[-1] for p in packets]
    require(received, "no receiver audio")
    decoded = subprocess.run(["ffmpeg", "-v", "error", "-threads", "2", "-i", path, "-f", "null", "-"],
                             check=True, capture_output=True, timeout=30)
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
        if trace.case in ("startup", "stall", "ending"):
            require(not affected and len(absent) == 3 and absent == trace.blocked, "faults were not video only")
    missing = set(range(len(units))) - matched
    log = (folder / "receiver.log").read_text(errors="replace")
    stats = {k: int(v) for k, v in re.findall(r"\b(received|dropped|belated|lost|retransmitted)=(\d+)", log)}
    return dict(case=trace.case, seed=seed, latency_ms=latency, source_aac=len(units), output_aac=len(received),
                identical_aac=len(matched), missing_aac=len(missing), prefix=min(matched), suffix=len(units) - max(matched) - 1,
                source_datagrams=trace.tail + 1, first_seen_as_retry=len(trace.retry_first), absent=len(absent), arrived_after_latency=len(late),
                absent_pes_aac=len(affected), absent_pes_missing=len(missing & affected),
                late_pes_missing=len((missing - affected) & late_units),
                other_missing=len(missing - affected - late_units), tail_pes_aac=tail_units, tail_retries=trace.tail_retries,
                decode_messages=len(decoded.stderr.splitlines()), receiver=stats)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--case", nargs="+", choices=CASES, default=list(CASES))
    parser.add_argument("--port-base", type=int, default=31600)
    parser.add_argument("--seconds", type=int, choices=range(6, 31), default=30)
    parser.add_argument("--seed", type=int, choices=range(1, 101), default=3)
    build = parser.add_mutually_exclusive_group()
    build.add_argument("--compare", action="store_true", help="run release then debug on identical generated media")
    build.add_argument("--debug", action="store_true", help="use the debug Sapflow binary and release proxy")
    args = parser.parse_args()
    require(30500 < args.port_base <= 65000 and len(args.case) <= len(CASES), "invalid port block or case count")
    sources = {}
    base = args.port_base
    for case in args.case:
        for debug in ([False, True] if args.compare and case != "libsrt" else [args.debug]):
            with tempfile.TemporaryDirectory(prefix="sapflow-audio-") as name:
                result = run_trial(Path(name), case, args.seed, base, args.seconds, sources, debug)
                result["receiver_build"] = "libsrt" if case == "libsrt" else "debug" if debug else "release"
                print(json.dumps(result, sort_keys=True), flush=True)
                # Three consecutive IDRs are damaged. Check the bounded
                # recovery against the one-second startup queue and the
                # established 2.499 s segment deadline, with PES slack.
                if not args.compare or debug:
                    limit = {"startup": 112, "stall": 82, "ending": 82}.get(case)
                    if limit is not None:
                        require(result["missing_aac"] <= limit, "too much intact AAC lost with the picture")
                base += 5


if __name__ == "__main__":
    main()
