"""Offline regressions for the concert comparison. Uses only generated markers."""

import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
import types
import unittest
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location("concert", Path(__file__).with_name("compare-concert.py"))
concert = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(concert)

VALID_NATIVE = "\n".join([
    "ffmpeg version 8.1.2 Copyright (c) 2000-2026 the FFmpeg developers",
    "built with Apple clang version 17.0.0",
    "configuration: --prefix=/opt/homebrew",
])
VALID_GUEST = "\n".join([
    "ffmpeg version 9.0.2 Copyright (c) 2000-2026 the FFmpeg developers",
    "built with gcc 12",
    "configuration: " + " ".join(concert.EXPECTED_GUEST_FLAGS),
])


class Checks(unittest.TestCase):
    def test_verification_rejects_lost_duplicate_reordered_changed_and_retimed_packets(self):
        packets = [(str(i), i / 30, i / 30) for i in range(8)]
        reference = ({"h264": packets, "aac": packets}, "decoded")
        for codec in reference[0]:
            for changed in [packets[:-1], packets + packets[-1:], packets[::-1],
                            [("different", 0, 0)] + packets[1:],
                            [("0", 0, 0.002)] + packets[1:]]:
                actual = ({**reference[0], codec: changed}, "decoded")
                with self.subTest(codec=codec, changed=changed), patch.object(
                        concert, "inspect", return_value=actual), self.assertRaises(ValueError):
                    concert.verify(Path(__file__), reference)
        with patch.object(concert, "inspect", return_value=(reference[0], "bad PCM")):
            with self.assertRaisesRegex(ValueError, "decoded"):
                concert.verify(Path(__file__), reference)
        with patch.object(concert, "inspect", return_value=reference):
            self.assertEqual(concert.verify(Path(__file__), reference)["aac"]["packets"], 8)

    def test_reassemble_only_the_advertised_segments_in_playlist_order(self):
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            base = '#EXTM3U\n#EXT-X-MAP:URI="init.mp4"\n'
            for name, data in [("init.mp4", b"I"), ("b.m4s", b"B"), ("a.m4s", b"A")]:
                (work / name).write_bytes(data)
            playlist = work / "stream.m3u8"
            playlist.write_text(base + "b.m4s\na.m4s\n")
            self.assertEqual(concert.collect(work), (2, 0))
            self.assertEqual((work / "joined.mp4").read_bytes(), b"IBA")
            for bad in ["a.m4s\na.m4s", "a.m4s\n#EXT-X-GAP\nb.m4s", "../a.m4s",
                        "#EXT-X-DISCONTINUITY\na.m4s", "http://example.invalid/a.m4s"]:
                playlist.write_text(base + bad + "\n")
                with self.subTest(bad=bad), self.assertRaises(ValueError):
                    concert.collect(work)

    def test_identity_allows_image_and_tool_overrides_with_exact_version_and_flags_checks(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            sapflow = root / "sapflow"
            fake_ffmpeg = root / "custom-ffmpeg"
            sapflow.write_bytes(b"sapflow-bin")
            fake_ffmpeg.write_bytes(b"stock-ffmpeg-bin")
            os.chmod(fake_ffmpeg, 0o755)
            self.assertEqual(concert.resolve_tool(fake_ffmpeg, "ffmpeg"), fake_ffmpeg.resolve())
            with self.assertRaises(ValueError):
                concert.resolve_tool(root / "missing-tool", "ffmpeg")

            seen = []

            def make_cmd(img_out, nat_out, guest_out):
                def fake_command(args, timeout=20):
                    seen.append(list(args))
                    if args[1:3] == ["image", "inspect"]:
                        return img_out
                    if args[0] == str(fake_ffmpeg):
                        return nat_out
                    return guest_out
                return fake_command

            stdout = io.StringIO()
            with patch.object(
                concert, "command",
                side_effect=make_cmd("linux/amd64 sha256:abc", VALID_NATIVE, VALID_GUEST),
            ), contextlib.redirect_stdout(stdout):
                concert.identity(sapflow, image="custom-app:1234", ffmpeg=fake_ffmpeg, docker="/custom/docker")

            row = json.loads(stdout.getvalue())
            self.assertEqual(row["image_ref"], "custom-app:1234")
            self.assertEqual(row["stock_sha256"], concert.digest(fake_ffmpeg))
            self.assertEqual(seen[0][0], "/custom/docker")
            self.assertEqual(seen[0][-1], "custom-app:1234")
            self.assertEqual(seen[1], [str(fake_ffmpeg), "-version"])
            self.assertEqual(seen[2][0], "/custom/docker")
            self.assertIn("custom-app:1234", seen[2])

            for bad_image in ("", "-bad", "bad image"):
                with self.assertRaises(ValueError):
                    concert.validate_image(bad_image)

            bad_cases = [
                ("arm64 image", "linux/arm64 sha256:abc", VALID_NATIVE, VALID_GUEST),
                ("wrong stock version", "linux/amd64 sha256:abc", VALID_NATIVE.replace("8.1.2 ", "8.1.1 "), VALID_GUEST),
                ("wrong guest version", "linux/amd64 sha256:abc", VALID_NATIVE, VALID_GUEST.replace("9.0.2 ", "9.0.1 ")),
                ("missing flag", "linux/amd64 sha256:abc", VALID_NATIVE, VALID_GUEST.replace(" --enable-openssl", "")),
                ("extra flag", "linux/amd64 sha256:abc", VALID_NATIVE, VALID_GUEST + " --enable-extra"),
                ("reordered flags", "linux/amd64 sha256:abc", VALID_NATIVE,
                 "\n".join(VALID_GUEST.splitlines()[:2] + ["configuration: " + " ".join(reversed(concert.EXPECTED_GUEST_FLAGS))])),
                ("truncated version", "linux/amd64 sha256:abc", "ffmpeg version 8.1.2 ", VALID_GUEST),
            ]
            for label, img_out, nat_out, guest_out in bad_cases:
                with self.subTest(label=label), patch.object(
                    concert, "command", side_effect=make_cmd(img_out, nat_out, guest_out)
                ), self.assertRaises(ValueError):
                    concert.identity(sapflow, image="custom-app:1234", ffmpeg=fake_ffmpeg, docker="/custom/docker")

    def test_readiness_replaces_sleep_races_for_host_guest_and_sapflow_seal(self):
        self.assertEqual(concert.lsof_listening_ports("p123\nf3\nn127.0.0.1:8888\nf4\nn*:1935\n"), {8888, 1935})
        proc_tcp = (
            "  sl  local_address rem_address   st\n"
            "   0: 0100007F:078F 00000000:0000 0A 0:0\n"
            "   1: 0100007F:0790 00000000:0000 01 0:0\n"
            "   2: 0200007F:0791 00000000:0000 0A 0:0\n"
            "   3: 00000000:22B8 00000000:0000 0A 0:0\n"
        )
        self.assertEqual(concert.proc_net_tcp_listening_ports(proc_tcp), {0x078F, 0x22B8})

        live = types.SimpleNamespace(pid=42, returncode=None, poll=lambda: None)
        now = [0.0]
        lsof_outputs = iter([
            types.SimpleNamespace(returncode=1, stdout="", stderr=""),
            types.SimpleNamespace(returncode=0, stdout="p42\nf3\nn127.0.0.1:8888\n", stderr=""),
            types.SimpleNamespace(returncode=0, stdout="p42\nf3\nn127.0.0.1:8888\nf4\nn127.0.0.1:1935\n", stderr=""),
        ])
        concert.wait_host_listen(
            live, (8888, 1935), timeout=5.0,
            run=lambda *_a, **_kw: next(lsof_outputs),
            clock=lambda: now[0],
            sleep=lambda dt: now.__setitem__(0, now[0] + dt),
        )
        self.assertGreater(now[0], 0.0)

        dead = types.SimpleNamespace(pid=42, returncode=1, poll=lambda: 1)
        with self.assertRaises(RuntimeError):
            concert.wait_host_listen(dead, (1935,), run=lambda *_a, **_kw: None)

        now[0] = 0.0
        guest_calls = [0]

        def fake_guest_run(*_a, **_kw):
            guest_calls[0] += 1
            if guest_calls[0] == 1:
                return types.SimpleNamespace(returncode=1, stdout="", stderr="not running")
            if guest_calls[0] == 2:
                raise subprocess.TimeoutExpired(["docker"], 3)
            return types.SimpleNamespace(returncode=0, stdout=proc_tcp, stderr="")

        concert.wait_guest_listen(
            live, "/custom/docker", "concert-x", 0x078F, timeout=5.0,
            run=fake_guest_run, clock=lambda: now[0],
            sleep=lambda dt: now.__setitem__(0, now[0] + dt),
        )
        self.assertEqual(guest_calls[0], 3)

        with self.assertRaises(RuntimeError):
            concert.wait_guest_listen(
                live, "/custom/docker", "concert-x", 0x078F, timeout=5.0,
                run=lambda *_a, **_kw: types.SimpleNamespace(returncode=127, stdout="", stderr="cat not found"),
            )

        unsealed = "#EXTM3U\n#EXT-X-GAP\n#EXTINF:1.0,\ngap.mp4\n#EXTINF:1.0,\nseg0.mp4\n#EXTINF:1.0,\nseg1.mp4\n"
        sealed = unsealed + "#EXTINF:1.0,\nseg2.mp4\n"
        self.assertAlmostEqual(concert.playlist_media_duration(unsealed), 2.0)
        self.assertAlmostEqual(concert.playlist_media_duration(sealed), 3.0)
        with self.assertRaises(ValueError):
            concert.playlist_media_duration("#EXTINF:NaN,\nseg0.mp4\n")

        polls = iter([None, unsealed, sealed])
        now[0] = 0.0
        concert.wait_sapflow_sealed(
            live, "127.0.0.1:8888", 2.9, timeout=5.0,
            fetch=lambda: next(polls), clock=lambda: now[0],
            sleep=lambda dt: now.__setitem__(0, now[0] + dt),
        )
        self.assertGreater(now[0], 0.0)

    def test_trial_uses_overridden_tools_and_readiness_without_blind_sleeps(self):
        packets = [("0" * 64, i / 30.0, i / 30.0) for i in range(120)]
        reference = ({"h264": packets, "aac": packets}, "decoded")
        for engine in concert.ENGINES:
            events = []
            with tempfile.TemporaryDirectory() as directory:
                work = Path(directory)
                source = work / "source.flv"
                source.write_bytes(b"flv")
                if engine == "sapflow":
                    (work / "recordings").mkdir()
                    (work / "recordings" / "rec.mp4").write_bytes(b"mp4")
                else:
                    (work / "recording.mp4").write_bytes(b"mp4")
                (work / "joined.mp4").write_bytes(b"mp4")

                @contextlib.contextmanager
                def fake_receiver(cmd_args, work_dir, env=None):
                    events.append(("receiver", list(cmd_args)))
                    proc = types.SimpleNamespace(pid=777, returncode=None, poll=lambda: None)
                    tail = "bench: utime=0.10s stime=0.05s rtime=1.0s\nbench: maxrss=20480KiB\n"
                    yield proc, lambda: (dict(cpu_ms=10.0, peak_mib=12.0), tail)

                def fail_sleep(_dt):
                    raise AssertionError("unexpected blind sleep in trial")

                with self.subTest(engine=engine), \
                        patch.object(concert, "addresses", return_value={
                            "SAPFLOW_HTTP_ADDR": "127.0.0.1:28080",
                            "SAPFLOW_RTMP_ADDR": "127.0.0.1:21935",
                            "SAPFLOW_SRT_ADDR": "127.0.0.1:28890",
                        }), \
                        patch.object(concert, "receiver", side_effect=fake_receiver), \
                        patch.object(concert, "wait_host_listen", side_effect=lambda p, pts: events.append(("host_listen", tuple(pts)))), \
                        patch.object(concert, "wait_guest_listen", side_effect=lambda p, d, n, pt: events.append(("guest_listen", str(d), pt))), \
                        patch.object(concert, "wait_sapflow_sealed", side_effect=lambda p, a, t: events.append(("sealed", a, round(t, 2)))), \
                        patch.object(concert, "command", side_effect=lambda args, timeout=20: events.append(("pub", list(args))) or ""), \
                        patch.object(concert, "collect", return_value=(4, 0)), \
                        patch.object(concert, "verify", side_effect=lambda path, ref, **kw: events.append(("verify", kw)) or dict(bytes=3, decoded_match=True)), \
                        patch.object(concert.os, "kill", side_effect=lambda pid, sig: events.append(("kill", pid, sig))), \
                        patch.object(concert.subprocess, "run", side_effect=lambda args, **_kw: events.append(("rm", list(args)))), \
                        patch.object(concert.time, "sleep", side_effect=fail_sleep):
                    res = concert.trial(
                        engine, Path("/bin/sapflow"), source, work, reference,
                        image="custom-app:5678", ffmpeg="/opt/custom/ffmpeg",
                        ffprobe="/opt/custom/ffprobe", docker="/opt/custom/docker",
                    )

                self.assertEqual(res["engine"], engine)
                verify_calls = [e[1] for e in events if e[0] == "verify"]
                self.assertEqual(len(verify_calls), 2)
                self.assertTrue(all(v == {"ffmpeg": "/opt/custom/ffmpeg", "ffprobe": "/opt/custom/ffprobe"} for v in verify_calls))
                if engine == "sapflow":
                    self.assertIn(("host_listen", (28080, 21935)), events)
                    self.assertTrue(any(e[0] == "sealed" and e[1] == "127.0.0.1:28080" for e in events))
                elif engine == "stock":
                    self.assertIn(("host_listen", (21935,)), events)
                    self.assertEqual(events[0][1][0], "/opt/custom/ffmpeg")
                else:
                    self.assertIn(("guest_listen", "/opt/custom/docker", 21935), events)
                    self.assertEqual(events[0][1][0], "/opt/custom/docker")
                    self.assertIn("custom-app:5678", events[0][1])
                    rm_calls = [e[1] for e in events if e[0] == "rm"]
                    self.assertEqual(rm_calls[0][:3], ["/opt/custom/docker", "rm", "-f"])


if __name__ == "__main__":
    unittest.main()
