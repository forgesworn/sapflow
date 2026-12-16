# sapflow-hls

Version 0.2.0-rc.1 is an experimental, opt-in prerelease. Physical show-length
and wider library acceptance remain open. Read the [migration and release notes](https://github.com/forgesworn/sapflow/blob/v0.2.0-rc.1/docs/releases/0.2.0-rc.1.md)
before upgrading from 0.1.0.

Low-Latency HLS packaging in pure Rust, and the ingest that feeds it: FLV
tags, MPEG-TS and H.264 elementary streams with AAC or Opus audio in,
fragmented MP4 parts, segments and playlists out.
It is the packaging core of the [sapflow](https://github.com/forgesworn/sapflow)
live media server. MIT.

## What it does

- **Fragmented MP4.** Includes the MIT [fmp4-kit](https://github.com/forgesworn/fmp4-kit)
  writer. The muxer retains charged contiguous parts. For independent
  scatter/gather output, `fmp4::encode_live_part` can share the original
  mixed sample buffers. See the [integration notes](https://github.com/forgesworn/sapflow/blob/main/docs/fmp4-kit.md).

- **LL-HLS muxer.** Cuts H.264 and AAC into fragmented MP4 parts and
  segments, and writes media and multivariant playlists with `EXT-X-PART`,
  `EXT-X-PRELOAD-HINT`, `EXT-X-SERVER-CONTROL` and blocking playlist reload
  (`_HLS_msn`, `_HLS_part`). It follows Apple's rules, including the ones
  that look arbitrary (a target duration that never changes, parts within
  the part target); each is traced to its source in the repository's
  `docs/reference.md`. Encoder reconnects and codec changes continue the
  same presentation with a discontinuity. Segments leave the playlist by
  count (`MuxerConfig::segment_count`), but not while the playlist left
  would last less than three target durations (RFC 8216bis 6.2.2's segment
  rule), up to `muxer::MAX_WINDOW_ENTRIES` (256) entries and 64 MiB of
  media beyond the count. Past either cap removal goes on, so a publisher
  making tiny segments cannot grow the window without bound. 6.2.2's part
  rule holds in media time: `Muxer::part` keeps serving a part for three
  target durations of published media after the playlist stops listing it,
  up to 64 MiB and `muxer::MAX_RETAINED_PARTS` (4,096) parts beyond the
  window; past either, or when the retention pool is full, the oldest go
  early and `Muxer::parts_released_early` counts them. A removed
  segment, with its init, stays fetchable through `Muxer::segment` until
  its Availability Duration (its own duration plus the longest playlist
  that listed it) has passed since it first appeared, as 6.2.2 asks,
  within the same 64 MiB, which counts a segment and its parts once, and
  `muxer::MAX_RETAINED_SEGMENTS` (1,024); `Muxer::segments_released_early`
  counts any that go early. Retention needs a pool: pass one to every
  muxer on a budget with `Muxer::with_retention_pool`, the ingests'
  `with_retention_pool` or `with_fragment_budget`
  (`muxer::RETENTION_POOL_BYTES`, 128 MiB, is the server's default size).
  What is kept is charged to the pool, not to the fragment budget, so it
  never refuses live media. Without a pool, media leaves with the window,
  as in 0.2.0-rc.1, so these two rules hold only at windows of about six
  target durations. The server always gives a pool. Past a stream's end,
  kept media stays fetchable only while the server keeps the presentation
  (`SAPFLOW_RECONNECT_GRACE`).
- **Ingest.** `TsIngest` takes MPEG-TS (what SRT carries), `FlvIngest`
  takes FLV tag bodies (what RTMP carries), `EsIngest` takes H.264 access
  units and AAC frames or Opus packets directly.
- **Opus.** `EsIngest::opus_at` (and `opus` for video-led streams) takes
  one Opus packet per call, as RTP carries them (RFC 7587). Audio-only, each
  packet lasts its TOC duration (RFC 6716 section 3.1), and a timestamp more
  than 2 ms from the previous one plus that duration is a break, so a
  slewing timeline is not; beside video, as with AAC, a packet lasts until
  the next one's timestamp. A malformed packet or one over 120 ms is refused
  with `IngestError::InvalidAudio`.
  The init segment has an `Opus` sample entry and a `dOps` box at a 48 kHz
  timescale, and `CODECS` says `Opus`, the sample entry's case-sensitive
  four-character code (RFC 6381 section 3.3). RTP carries no Opus header, so the
  channel count is 2 when stereo was negotiated (`EsIngest::opus_config`
  with `OpusConfig::STEREO`; `MONO` records nothing, and other counts are
  refused) or the first packet is stereo, otherwise 1;
  pre-skip, output gain and mapping family are 0. Nothing is transcoded,
  and Apple's players do not decode Opus in HLS: convert to AAC downstream
  for them. The AAC entry points, signatures and output are unchanged;
  `Muxer::audio()` still returns the AAC configuration only, and
  `Muxer::audio_config()` returns either codec.

For declared A/V TS startup, video can wait for AAC configuration and catch up
in timestamp order. The retained video prefix has limits of 64 access units,
1 MiB of summed video/parameter capacities and one second of DTS span. During
catch-up, retained AAC has separate limits of 64 KiB of logical payload and
64 frames; its retained effective timestamp span is at most one second after
each synchronous admission/replay step. Byte/count checks precede copying;
one real AAC successor can advance replay before the span check. Input/PES
buffers, metadata and the HLS cache are additional storage, so these figures
are not a total RSS limit.

Exhausting an optional startup budget reports media loss, releases the held
prefix and waits for a fresh IDR. The transport remains open. Transport/PES
input-limit failures still refuse further input. Startup preparation assigns
no guessed video duration: a real successor supplies it. Ordinary TS EOF
conservatively excludes uncertain final PES/sample data; a decodable recording
alone does not prove that every source sample was retained.

Video-led AAC retention has two explicit admission limits: 64 MiB for charged
open-segment video plus retained AAC (including its pending frame), and 16,384
live AAC samples across the pending frame and current unsealed part. The latter
bounds entries even for one-byte payloads and repeated timestamps. Pending video,
Bytes backing allocations, encoded HLS windows, TS/PES buffers and allocator
overhead are separate; these are not whole-process RSS limits. No new wall-clock,
media-time or EOF duration policy is introduced.

Video has a separate 16,384 live-entry limit across its pending frame,
duration-known learning queue and current open part. Empty samples and
repeated DTS still consume entries; their existing below-limit behaviour
is unchanged. Admission returns `MuxError::SegmentTooLarge` before mutation
when another retained entry would exceed the limit. Existing ignored
input and real timestamp/target-break recovery remain available. Real
part rotation, interruption and reconfiguration release entry credit
through their existing owners; there is no new clock, audio-timed cut or
terminal duration. Encoded windows, backing capacity, allocation transients
and whole-process memory remain outside this entry-count claim.

For RTMP itself, see [`sapflow-rtmp`](https://crates.io/crates/sapflow-rtmp);
its events feed `FlvIngest` directly. For SRT, see
[`sapflow-srt`](https://crates.io/crates/sapflow-srt); it carries MPEG-TS for
`TsIngest`.

Encoded init/fragment backings can share a byte budget through
`sapflow_core::fragment::FragmentQuota`. Pass the same `Arc` to
`Muxer::with_fragment_quota`, `EsIngest::with_fragment_quota`,
`TsIngest::with_fragment_quota` or `FlvIngest::with_fragment_quota` for all
presentations in one admission domain. The server opts in on both protocols.
Existing `new` and `audio_only` constructors retain their unmetered encoded
storage policy; their input/sample limits above still apply.

Each immutable encoded Vec is charged for its whole capacity, including box
headers and spare space, before publishing it. `Bytes` clones and slices,
parts, segment chunks, responses and recorder aliases share that charge until
the final payload owner releases it. Cache removal is not final release.
`FragmentQuota::used()` measures logical charged capacity, not RSS. Input
buffers, encoding temporaries, metadata, recorder output copies and kernel
buffers need their own bounds and measurements.

Exhaustion reports the new `MuxError::FragmentLimit` or
`IngestError::FragmentLimit` case; exhaustive error matches must handle it.
Stop the failed input and drain its accepted prefix as incomplete. Once an
existing muxer refuses backing, its further pushes remain refused until a new
ingest resumes the presentation. Resume
carries the same quota through codec changes and reconnects; it still needs
available capacity. Use fallible `reconfigure_tracks` for immediate refusal.
The legacy infallible `reconfigure` preserves its signature but fences media
after refusal, which subsequent pushes and `interrupt` report. Reconfiguration
keeps the old epoch if sealing its tail cannot be admitted. No release or
native recorder-default change is implied by these source APIs.

Sans-IO throughout: no sockets, no async runtime, no `unsafe`. You own the
connections, the clock and the HTTP server.

## Use

```toml
[dependencies]
sapflow-hls = "=0.2.0-rc.1"
```

MPEG-TS in, a playlist out:

```rust
use std::time::SystemTime;
use sapflow_hls::{MuxerConfig, TsIngest, playlist};

let mut ingest = TsIngest::new(MuxerConfig::default());
// For each chunk of MPEG-TS from the encoder (any size):
let update = ingest.push(&ts_bytes, SystemTime::now())?;
if update.any() {
    // A part or segment finished: wake any blocked playlist requests.
}
if let Some(muxer) = ingest.muxer() {
    let m3u8 = playlist::media(muxer, "");
    // Serve m3u8, and the init section, parts and segments the muxer holds
    // (muxer.init(), muxer.part(id), muxer.segment(id)).
}
```

The sapflow server (`crates/sapflow-server` in the repository) shows the
whole path from socket to HTTP.

Completed segments share their existing part buffers. `Segment.data` is now
`muxer::SegmentData`, rather than a joined `Bytes`: use `len()` for the full
Content-Length and stream `chunks()` in order. Cloning shares immutable chunk
metadata and copies no media. Empty chunks are permitted. `Part.data` remains
an independent `Bytes` buffer, so holding one part does not pin the other
parts of its segment. This is an explicit change to the pre-release Rust API;
the segment's wire bytes and chunk order remain the same.

The pre-release `Muxer::push_audio`, `EsIngest::audio` and `FlvIngest::audio`
entry points now return `Result<(), _>` instead of `()`. Handle and propagate
refusal; do not mark a recording complete after a refused frame. The existing
`push_audio_at`/`audio_at` APIs retain `Result<Update, _>` and propagate the same
video-led admission errors. Production ingest already uses these checked
updating APIs. A caller can interrupt the accepted prefix and resume at a fresh
IDR using the existing reconnect policy; a refusal does not invent a held video
duration or silently cut on audio timestamps.

The generated cache-storage model compares shared fragments with the former
joined copy while retaining the same original part indexes. Build once, then
measure each variant in a fresh process to avoid allocator-cache carryover:

```sh
cargo build --release -p sapflow-hls --example hls-cache-memory
/usr/bin/time -l target/release/examples/hls-cache-memory --variant shared --streams 50 --segments 24 --parts 5 --part-bytes 65536
/usr/bin/time -l target/release/examples/hls-cache-memory --variant joined --streams 50 --segments 24 --parts 5 --part-bytes 65536
```

These explicit dimensions retain about 375 MiB of generated original bytes,
plus about 375 MiB for the joined variant, before metadata. Defaults are tiny.
Both variants check every body byte/order against deterministic pseudo-random
word streams and emit matching content checksums. Each part has a distinct
seed; periodic byte patterns could otherwise favour memory compression on
macOS. These are synthetic storage bytes, not real compressed media or
cryptographic randomness. The model caps joined logical payload at
2 GiB and bounds part metadata counts. It does not run a muxer, server, sockets,
recording or codecs; process RSS describes this cache model only.

## Status

Pre-1.0: the API may change. It has run against OBS, Larix, ffmpeg and
Safari on iPhone, and its parsers are fuzzed; see the repository's
`docs/interop.md` and `fuzz/`. H.264 video; AAC or Opus audio. Opus output
has been decoded by FFmpeg and played by hls.js in Chrome and Firefox, not
yet fed by a live WebRTC publisher; see the repository's
`docs/whip-ingest.md`.
