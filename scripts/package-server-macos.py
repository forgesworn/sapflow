#!/usr/bin/env python3
"""Pack an existing Apple Silicon server and prove a loopback in-place upgrade.

For a checked-out release, build with cargo build --release --locked -p sapflow
first. Use Python 3.11+, FFmpeg, ffprobe, codesign and the local Cargo cache.
--check-srt adds both clean 30 s matrix trials on the unpacked executable.
Without --output this runs all selected checks and leaves no package.
"""

import argparse
import contextlib
import gzip
import hashlib
import http.server
import io
import json
import os
from pathlib import Path
import platform
import queue
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import tomllib

ROOT = Path(__file__).resolve().parents[1]
NAME = "sapflow-macos-arm64"
ARCHIVE = NAME + ".tar.gz"
HOST = "127.0.0.1"


def sha(data):
    return hashlib.sha256(data).hexdigest()


def serialise(obj):
    return (json.dumps(obj, indent=2, sort_keys=True) + "\n").encode()


def checksums(files):
    return "".join(f"{sha(data)}  {name}\n" for name, data in sorted(files.items())).encode()


def run(args, timeout=30, *, read_stderr=False):
    env = {k: v for k, v in os.environ.items() if not k.startswith("SAPFLOW_")}
    env["CARGO_NET_OFFLINE"] = "true"
    result = subprocess.run(args, stdin=subprocess.DEVNULL, capture_output=True,
                            cwd=ROOT, timeout=timeout, env=env)
    if result.returncode:
        raise RuntimeError(f"{args[0]} exited {result.returncode}: {result.stderr[-500:]!r}")
    return result.stderr if read_stderr else result.stdout


def source_digest():
    selected = [ROOT / p for p in ("Cargo.toml", "Cargo.lock", ".cargo/config.toml")]
    for pattern in ("*/Cargo.toml", "*/src/**/*.rs", "*/build.rs"):
        selected.extend((ROOT / "crates").glob(pattern))
    hashes = {str(path.relative_to(ROOT)): sha(path.read_bytes()) for path in selected}
    return sha(serialise(hashes))


def contents(binary, scratch):
    if platform.system() != "Darwin" or platform.machine() != "arm64":
        raise ValueError("assemble and check on an Apple Silicon Mac")
    if run(["lipo", "-archs", binary]).strip() != b"arm64":
        raise ValueError("require a thin Apple Silicon executable")
    run(["codesign", "--verify", "--strict", binary])
    identity = run(["codesign", "-d", "--verbose=2", binary], read_stderr=True)
    if b"Signature=adhoc" not in identity.splitlines():
        raise ValueError("this private candidate expects an ad hoc signature")
    libraries = [row.split()[0] for row in run(["otool", "-L", binary]).decode().splitlines()[1:]]
    if not libraries or any(not p.startswith(("/usr/lib/", "/System/Library/")) for p in libraries):
        raise ValueError("the server has a non-system runtime dependency")
    notices = scratch / "inventory.txt"
    run([sys.executable, "-B", "scripts/third-party-licences.py", "--output", notices])
    if notices.read_bytes() != (ROOT / "THIRD_PARTY_LICENSES.txt").read_bytes():
        raise ValueError("checked-in server licence inventory is stale")
    lock = (ROOT / "Cargo.lock").read_bytes()
    version = next(item["version"] for item in tomllib.loads(lock.decode())["package"]
                   if item["name"] == "sapflow")
    data = binary.read_bytes()
    if not 0 < len(data) < 64 * 1024 * 1024:
        raise ValueError("unexpected candidate size")
    manifest = {"package": "sapflow", "cargo_version": version,
                "target": "aarch64-apple-darwin", "binary_sha256": sha(data),
                "assembly_rustc": run(["rustc", "--version"]).decode().strip(),
                "assembly_source_sha256": source_digest(), "cargo_lock_sha256": sha(lock),
                "runtime_dependencies": libraries, "distribution": "private candidate"}
    files = {"sapflow": data, "BUILD.json": serialise(manifest),
             "README.md": (ROOT / "scripts/server-candidate-README.md").read_bytes(),
             "LICENSE": (ROOT / "LICENSE").read_bytes(),
             "THIRD_PARTY_LICENSES.txt": notices.read_bytes()}
    files["SHA256SUMS"] = checksums(files)
    return files


def archive(files):
    output = io.BytesIO()
    with gzip.GzipFile(filename="", fileobj=output, mode="wb", mtime=0) as zipped:
        with tarfile.open(fileobj=zipped, mode="w", format=tarfile.USTAR_FORMAT) as tar:
            for name, data in sorted(files.items()):
                entry = tarfile.TarInfo(f"{NAME}/{name}")
                entry.size = len(data)
                entry.mode = 0o755 if name == "sapflow" else 0o644
                entry.mtime = entry.uid = entry.gid = 0
                tar.addfile(entry, io.BytesIO(data))
    return output.getvalue()


def unpack(data, files, scratch):
    directory = scratch / NAME
    directory.mkdir(mode=0o700)
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as tar:
        if tar.getnames() != [f"{NAME}/{name}" for name in sorted(files)]:
            raise ValueError("unexpected archive members")
        for item in tar:
            name = Path(item.name).name
            if not item.isfile() or tar.extractfile(item).read() != files[name]:
                raise ValueError("unexpected file in archive")
            target = directory / name
            target.write_bytes(files[name])
            target.chmod(item.mode)
    subprocess.run(["shasum", "-a", "256", "-c", "SHA256SUMS"], cwd=directory,
                   stdout=subprocess.DEVNULL, check=True, timeout=10)
    return directory / "sapflow"


class Callback(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        self.connection.settimeout(2)
        size = int(self.headers.get("Content-Length", 0))
        if not 0 < size <= 65536 or self.path != self.server.hook:
            self.send_error(400)
            return
        item = json.loads(self.rfile.read(size))
        status = 204
        if item["event"] == "recordSegmentComplete":
            self.server.events.put_nowait(item)
            if not self.server.acknowledge:
                status = 403
        self.send_response(status)
        self.send_header("Content-Length", "0")
        self.end_headers()


@contextlib.contextmanager
def callback():
    with http.server.HTTPServer((HOST, 0), Callback) as receiver:
        receiver.events = queue.Queue(16)
        receiver.hook = "/test/" + os.urandom(16).hex()
        receiver.acknowledge = False
        thread = threading.Thread(target=receiver.serve_forever, daemon=True)
        thread.start()
        try:
            yield receiver
        finally:
            receiver.shutdown()
            thread.join(3)


def free_ports():
    with contextlib.ExitStack() as closer:
        result = []
        for kind in [socket.SOCK_STREAM, socket.SOCK_STREAM, socket.SOCK_DGRAM]:
            sock = closer.enter_context(socket.socket(socket.AF_INET, kind))
            sock.bind((HOST, 0))
            result.append(f"{HOST}:{sock.getsockname()[1]}")
        return result


@contextlib.contextmanager
def serve(binary, root, receiver):
    rtmp, http_addr, srt = free_ports()
    url = f"http://{HOST}:{receiver.server_port}{receiver.hook}"
    env = dict(PATH=os.environ["PATH"], SAPFLOW_OPEN_PUBLISH="1", SAPFLOW_HTTP_THREADS="1",
               SAPFLOW_RTMP_ADDR=rtmp, SAPFLOW_SRT_ADDR=srt, SAPFLOW_HTTP_ADDR=http_addr,
               SAPFLOW_CALLBACK_URL=url, SAPFLOW_RECORDINGS=str(root), SAPFLOW_RECONNECT_GRACE="0")
    with subprocess.Popen([binary], env=env, stdin=subprocess.DEVNULL,
                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as proc:
        try:
            deadline = time.monotonic() + 6
            while True:
                if proc.poll() is not None or time.monotonic() >= deadline:
                    raise RuntimeError("server did not bind the private RTMP listener")
                try:
                    with socket.create_connection((HOST, int(rtmp.split(":")[1])), timeout=0.3):
                        break
                except OSError:
                    time.sleep(0.05)
            yield f"rtmp://{rtmp}/live"
        finally:
            if proc.poll() is None:
                proc.terminate()
            try:
                proc.wait(timeout=11)
            except subprocess.TimeoutExpired:
                proc.kill()
                raise
            if proc.returncode:
                raise RuntimeError(f"server exited {proc.returncode}")


def probe(path):
    info = json.loads(run(["ffprobe", "-v", "error", "-count_packets", "-show_entries",
                          "stream=codec_name,nb_read_packets", "-of", "json", path]))
    tracks = {s["codec_name"]: int(s["nb_read_packets"]) for s in info["streams"]}
    if len(info["streams"]) != 2 or set(tracks) != {"h264", "aac"}:
        raise ValueError("missing recording tracks")
    run(["ffmpeg", "-nostdin", "-v", "error", "-xerror", "-threads", "1",
         "-i", path, "-f", "null", "-"])
    return tracks


def record(url, event, media, receiver, root):
    run(["ffmpeg", "-nostdin", "-v", "error", "-i", media, "-c", "copy", "-f", "flv",
         f"{url}/{event}"], timeout=15)
    body = receiver.events.get(timeout=8)
    if body["path"] != f"live/{event}" or body["recordingState"] != "finalised":
        raise ValueError(f"unexpected recording outcome for {event}: {body.get('recordingReason')}")
    path = Path(body["segmentPath"]).resolve(strict=True)
    if not path.is_relative_to(root.resolve()) or path.stat().st_size > 8 * 1024 * 1024:
        raise ValueError("recording outside the proof directory or budget")
    return body, path, probe(path)


def upgrade(prior, candidate, scratch):
    root = scratch / "recordings"
    root.mkdir(mode=0o700)
    outbox = root / ".sapflow-outbox"
    media = scratch / "generated.flv"
    run(["ffmpeg", "-nostdin", "-v", "error", "-cpucount", "1", "-f", "lavfi",
         "-i", "testsrc2=size=320x180:rate=30", "-f", "lavfi",
         "-i", "sine=frequency=997:sample_rate=48000", "-t", "3", "-c:v", "libx264",
         "-preset", "veryfast", "-tune", "zerolatency", "-g", "30",
         "-c:a", "aac", "-b:a", "128k", "-f", "flv", media])
    generated = probe(media)
    installed = scratch / "sapflow"
    shutil.copyfile(prior, installed)
    installed.chmod(0o700)
    prior_hash = sha(installed.read_bytes())
    with callback() as receiver:
        with serve(installed, root, receiver) as url:
            refused, old, before = record(url, "event-before", media, receiver, root)
        if len(list(outbox.glob("*.json"))) != 1 or not receiver.events.empty():
            raise RuntimeError("parent did not leave exactly one pending completion")
        old_hash = sha(old.read_bytes())
        receiver.acknowledge = True
        # Replace the test installation only. Neither supplied binary changes.
        replacement = scratch / "replacement"
        shutil.copyfile(candidate, replacement)
        replacement.chmod(0o700)
        os.replace(replacement, installed)
        with serve(installed, root, receiver) as url:
            recovered = receiver.events.get(timeout=8)
            if recovered != refused:
                raise ValueError("recovered completion changed its payload")
            _, new, after = record(url, "event-after", media, receiver, root)
        if (not receiver.events.empty() or list(outbox.glob("*.json"))
                or new == old or sha(old.read_bytes()) != old_hash):
            raise ValueError("outbox not drained exactly once or parent media modified")
        if before != generated or after != generated or generated != {"h264": 90, "aac": 142}:
            raise ValueError(f"parent {before}, candidate {after}, generated {generated}")
    return dict(parent_sha256=prior_hash, candidate_sha256=sha(installed.read_bytes()),
                source_packets=generated, parent_packets=before, candidate_packets=after,
                previous_file_unchanged=True, identical_recovered_callback=True,
                cleared_outbox=True, decoded_both=True)


def deliver(destination, package, report):
    # A fresh private directory only, with no replacement of existing proofs.
    destination.mkdir(mode=0o700, parents=True, exist_ok=False)
    files = {ARCHIVE: package, "UPGRADE.json": serialise(report)}
    files["SHA256SUMS"] = checksums(files)
    for name, data in files.items():
        (destination / name).write_bytes(data)
    subprocess.run(["shasum", "-a", "256", "-c", "SHA256SUMS"], cwd=destination,
                   check=True, timeout=10)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", type=Path, default=ROOT / "target/release/sapflow")
    parser.add_argument("--parent", type=Path, required=True, help="previous server for upgrade proof")
    parser.add_argument("--output", type=Path, help="new private directory, omitted for a dry run")
    parser.add_argument("--check-srt", action="store_true", help="also run both 30 s SRT trials")
    args = parser.parse_args()
    os.umask(0o077)
    if args.output and (args.output.exists() or args.output.is_symlink()):
        parser.error("use a new private output directory")
    if sha(args.parent.read_bytes()) == sha(args.server.read_bytes()):
        parser.error("upgrade proof requires two different binaries")
    with tempfile.TemporaryDirectory(prefix="sapflow-candidate-") as work:
        scratch = Path(work)
        files = contents(args.server.resolve(strict=True), scratch)
        package = archive(files)
        if package != archive(dict(reversed(list(files.items())))):
            raise RuntimeError("archive changed when reassembled")
        binary = unpack(package, files, scratch)
        run(["codesign", "--verify", "--strict", binary])
        if b"SAPFLOW_RTMP_ADDR" not in run([binary, "--help"]):
            raise RuntimeError("unexpected command-line help")
        report = upgrade(args.parent.resolve(strict=True), binary, scratch)
        report.update(archive_sha256=sha(package), reproducible_archive=True,
                      verified_licence_inventory=True, verified_adhoc_signature=True)
        if args.check_srt:
            check = ROOT / "scripts/check-srt-boundary.py"
            result = subprocess.run([sys.executable, "-B", check, "--server", binary],
                                    stdout=subprocess.PIPE, text=True)
            print(result.stdout, end="")
            result.check_returncode()
            report["srt"] = [json.loads(row) for row in result.stdout.splitlines()]
        print(serialise({k: v for k, v in report.items() if k != "srt"}).decode(), flush=True)
        if args.output:
            deliver(args.output, package, report)


if __name__ == "__main__":
    main()
