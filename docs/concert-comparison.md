# Concert recording and packaging comparison

This check compares the compressed media that comes out of three RTMP
listeners. Each listener receives the same generated H.264/AAC source and
produces both a fragmented MP4 recording and a single-rendition fMP4 HLS
playlist. It does not test transport loss, viewer capacity, adaptive
transcoding or low-latency playback.

## Reproduce on Apple Silicon

Use an existing Sapflow release binary, Homebrew FFmpeg and ffprobe, and
the local Linux application image containing the in-house build. No image
is pulled. The script checks both FFmpeg versions and the full Linux
configure flags against the build recipe before running a trial.

```sh
python3 -B scripts/compare-concert.test.py
python3 -B scripts/compare-concert.py --seconds 12 --rounds 3
```

The script accepts 4 to 24 seconds and one to three rounds. A four-second,
one-round run is a smoke check. Use `--sapflow PATH` to select a different
release binary. Each run pins that executable in temporary storage, prints
its SHA-256 plus the stock executable and image identities, then removes
the copy and all media when finished. Each trial has its own output
directory and fresh loopback ports. The amd64 container uses no external
network, two CPU equivalents and 384 MiB of memory at most. Its local
publisher uses the FFmpeg binary inside that same container.

## Workload and evidence

- Generate a single 720p30 FLV with one-second closed GOPs, no B frames,
  H.264 at 2.5 Mb/s and stereo AAC-LC at 128 kb/s, 48 kHz. The stereo
  channels carry different synthetic tones at 440 and 880 Hz.
- Relay the compressed streams with `-c copy -readrate 2`. Each receiver
  handles one RTMP publisher at a time. The order rotates each round.
  FFmpeg listens with `-listen 1` and copies the same two streams into
  both muxers. Sapflow has one HTTP thread and one Tokio worker, with
  whole-segment HLS exposed. All outputs stay within one playlist window.
- Fetch every advertised Sapflow segment from its live HTTP server while
  it holds the completed show in reconnect grace. Then shut down to finish
  the recording. For FFmpeg, read the HLS files it wrote. Join the map and
  full segments in playlist order. Only the leading Sapflow placeholder
  gaps may be skipped. An internal gap or a repeated URI fails the check.
- Compare both outputs with the original FLV. For **each** track, FFprobe
  must return the same ordered list of SHA-256 packet digests, including
  the last packet. DTS must increase and both DTS and PTS must remain
  within one millisecond of the corresponding source packet, the input
  clock resolution. Decode with stock FFmpeg and compare SHA-256 digests
  for raw video and signed 16-bit stereo PCM separately. This also catches
  changes to decoding configuration outside packet bodies.
- The native macOS figures use `wait4` user plus system CPU for the full
  receiver process, including startup and shutdown, and peak RSS in bytes
  converted to MiB. Publishers, fixture generation and verification run in
  separate processes. FFmpeg additionally reports its own `-benchmark`
  interval, which can exclude initial input probing. Use macOS `wait4`
  for native RSS. Stock FFmpeg labels its macOS byte count as KiB.
- The in-house build runs under Linux amd64 emulation on an arm64 Mac.
  Its figures are FFmpeg's in-guest CPU interval and Linux RSS only.
  Docker, translation overhead outside that interval and host VM memory
  are unmeasured. These figures cannot rank native Linux performance.

Sapflow serves HLS from the in-memory window and also writes the
recording. FFmpeg writes both outputs to the filesystem. The host
publisher uses stock FFmpeg and the isolated guest publisher uses the
in-house version. The packet comparisons qualify the resulting media,
while transport chunking, scheduling, CPU accounting and storage work
can differ. The run is paced, so elapsed time is not a throughput test.

## M4 result, 20 December 2026

The three-round command above ran on a shared M4 with macOS 27.2.1.
The Sapflow release executable came from the concert worktree based on
`be30f17` with local continuity changes. Homebrew FFmpeg 8.1.2 used
Apple Clang 17.0.0. The application image supplied FFmpeg 9.0.2 built
with GCC 12. Its reported configure arguments matched the Linux recipe,
including x264, Opus, SRT and OpenSSL. This checks the build flags and
binary identities. It does not reconstruct or attest the image build.

Each of the nine trials produced one recording and twelve media segments.
**All 18 outputs** contained the same 360 H.264 packets and 564 AAC
packets in track order, and both decoded hashes matched throughout.
Sapflow included seven leading playlist gap markers and no internal gaps.
Neither FFmpeg output included gap markers. Both FFmpeg listeners reported
an RTMP input/output warning on publisher disconnect and exited zero.
The independent comparison confirmed the final packets in both outputs.

| Receiver | Recording bytes | Map + HLS media bytes | Max video PTS/DTS change | Max AAC PTS/DTS change |
|---|---:|---:|---:|---:|
| Native Sapflow | 4,096,415 | 4,096,395 | 0 ms | 0 ms |
| Stock FFmpeg 8.1.2 | 4,080,508 | 4,083,392 | 0 ms | 0.5 ms |
| In-house FFmpeg 9.0.2 | 4,080,507 | 4,083,391 | 0 ms | 0.5 ms |

Native whole-process measurements for 12 seconds of media per trial
are medians with the full observed range.

| macOS receiver | CPU ms | Peak RSS MiB |
|---|---:|---:|
| Sapflow | 30.24 (28.60 to 82.00) | 10.17 (10.11 to 10.22) |
| Stock FFmpeg | 133.88 (127.30 to 148.73) | 23.53 (23.48 to 25.47) |

FFmpeg's own shorter benchmark interval reported a median 95 ms CPU
(90 to 106) for native stock and 187 ms (170 to 228) inside the emulated
Linux guest. Guest-reported peak RSS was 38.97 MiB (38.96 to 39.09).
Sapflow used less native receiver CPU and peak memory in these trials,
with slightly larger output files. Three short runs on a shared host,
especially the variation in Sapflow CPU, limit extrapolation.

SHA-256 identities for this run

```text
sapflow     8091c2aa1ec4712fbd7f02821551eb53f310b720ef8279a1ff414175bdc4e1da
stock       329fa7360b28a067a0cd7281474bb18cd868932d5173646a674466bcb56d6e93
linux image f2b9c95f04c5fc719564f85fb0f758e127d9c7f6ca065ad948c9f04832960025
fixture FLV 7b7f1b32a718bf23681e49922f778582789ba004bae5a954d4d2f80f703db4b4
```
