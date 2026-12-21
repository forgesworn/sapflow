#!/usr/bin/env python3
"""Local tests for deterministic server assembly and packet comparisons."""
import io
from pathlib import Path
import runpy
import tarfile
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
package = runpy.run_path(str(HERE / "package-server-macos.py"))
trial = runpy.run_path(str(HERE / "check-srt-boundary.py"))


class Candidate(unittest.TestCase):
    def test_order_independent_archive_with_exact_members_and_executable(self):
        files = {"sapflow": b"cli", "LICENSE": b"notice"}
        files["SHA256SUMS"] = package["checksums"](files)
        data = package["archive"](files)
        self.assertEqual(data, package["archive"](dict(reversed(list(files.items())))))
        with tarfile.open(fileobj=io.BytesIO(data)) as archive:
            items = archive.getmembers()
            self.assertEqual(len(items), 3)
            for item in items:
                self.assertEqual((item.uid, item.gid, item.mtime), (0, 0, 0))
                self.assertTrue(item.isfile())
                self.assertEqual(item.mode, 0o755 if item.name.endswith("/sapflow") else 0o644)
        with tempfile.TemporaryDirectory() as scratch:
            binary = package["unpack"](data, files, Path(scratch))
            self.assertEqual(binary.read_bytes(), b"cli")

    def test_refuses_unexpected_member_and_changed_payload(self):
        files = {"sapflow": b"cli"}
        for unexpected in ({"../escape": b"x"}, {"sapflow": b"wrong"}):
            with tempfile.TemporaryDirectory() as scratch, self.assertRaises(ValueError):
                package["unpack"](package["archive"](unexpected), files, Path(scratch))

    def test_compares_every_packet_in_order(self):
        source = [(name, i) for i, name in enumerate("ABCDE")]
        compare = trial["compare"]
        self.assertTrue(compare(source, source)["exact"])
        self.assertTrue(compare(source, source[1:])["missing_first_only"])
        self.assertTrue(compare(source, source[:-1])["missing_last_only"])
        for changed in (source[:2] + source[3:], source[:1] + source, source[::-1]):
            result = compare(source, changed)
            self.assertFalse(any(result[k] for k in ("exact", "missing_first_only", "missing_last_only")))

    def test_verifies_source_and_receiver_counts_separately(self):
        tracks = {"h264": [None] * 900, "aac": [None] * 1408}
        results = {"source": tracks, "sapflow": tracks}
        measured = {"sapflow": {"video": 900, "audio": 1408}}
        trial["verify_counts"](results, measured, 30)
        measured["sapflow"]["audio"] -= 1
        with self.assertRaises(ValueError):
            trial["verify_counts"](results, measured, 30)
        with self.assertRaises(ValueError):
            trial["verify_counts"](results, {}, 5)

    def test_verifies_video_pes_lengths_in_transport_not_requested_flags(self):
        with tempfile.TemporaryDirectory() as scratch:
            path = Path(scratch) / "generated.ts"
            # Payload-only video, audio, then video with an adaptation field.
            packets = [b"\x47\x41\x00\x10\0\0\1\xe0\0\0",
                       b"\x47\x41\x01\x10\0\0\1\xc0\0\4",
                       b"\x47\x41\x00\x31\1\0\0\0\1\xe0\x01\x23"]
            path.write_bytes(b"".join(body.ljust(188, b"\xff") for body in packets))
            self.assertEqual(trial["video_pes_lengths"](path), [0, 0x123])
            path.write_bytes(path.read_bytes()[:-1])
            with self.assertRaises(ValueError):
                trial["video_pes_lengths"](path)


if __name__ == "__main__":
    unittest.main()
