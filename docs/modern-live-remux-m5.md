# Milestone 5: Modern live ingest and remux parity

Milestone 5 extends `sapflow`, `sapflow-hls`, `sapflow-rtmp` and `sapflow-client`
end to end for HEVC (`hvc1`), AV1 (`av01`) and Opus alongside existing H.264
(`avc1`) and AAC-LC (`mp4a`), while preserving legacy ingest paths, origin
auth/throttling gates, LL-HLS rules and fragmented MP4 recording.

## Enhanced RTMP and MPEG-TS codec wiring

- **`sapflow-rtmp` (`session.rs`, `client.rs`):**
  - Advertises `fourCcList: ["avc1", "hvc1", "av01", "mp4a", "Opus"]` in the
    `connect` `_result` only when the client signals Enhanced RTMP support
    (`fourCcList`, `capsEx`, `videoFourCcInfoMap` or `audioFourCcInfoMap`).
    Legacy `connect` handshakes omit `fourCcList`.
  - `onMetaData` accepts FourCC video/audio codec IDs (`hvc1`, `hev1`, `av01`,
    `Opus`) alongside legacy numeric IDs.
  - `Publisher` adds `send_ex_video_config_at`, `send_ex_video`,
    `send_ex_audio_config_at` and `send_ex_audio` for Enhanced RTMP tests and
    client callers.
- **`sapflow-hls` (`codec.rs`, `fmp4.rs`, `flv.rs`, `ingest.rs`, `muxer.rs`, `playlist.rs`):**
  - Adds `HevcConfig`, `Av1Config`, `VideoConfig::{H264, Hevc, Av1}`,
    `HevcAccessUnit` and `Av1AccessUnit` backed by `bitstream-kit` and
    `fmp4-kit` v0.3.0 (`init_segment_for_configs`).
  - `FlvIngest` handles Enhanced RTMP video headers (`IsExHeader` bit `0x80`:
    `avc1`, `hvc1` with SI24 CTS on `PacketType = 1` and direct zero-copy
    path on `PacketType = 3` or regular `hvcC` frames, and `av01` raw OBUs
    with no CTS on `PacketType = 1 | 3`) and Enhanced RTMP audio headers
    (`SoundFormat = 9`: `Opus` `OpusHead` + raw packets, and `mp4a`).
    Command/metadata tags (`frame_type = 5`) and sequence markers
    (`PacketType = 2 | 4`) are ignored safely, and unsupported codecs fail
    closed with `IngestError::UnsupportedVideo`.
  - `TsIngest` handles `StreamType::Hevc` (`0x24`), `StreamType::Av1`
    (`0x06`/`0x15` with `AV01` registration descriptor `0x05`) and
    `StreamType::Opus` (`0x06` with `Opus` registration descriptor `0x05` on
    private stream `0xBD` via `OpusTsAus`).
  - `Muxer`, `playlist::multivariant` and `sapflow::stream::Tracks` propagate
    `VideoConfig` to emit RFC 6381 `CODECS` (`hvc1.*`, `av01.*`, `avc1.*`,
    `mp4a.40.2`, `Opus`) and handle mid-stream codec epoch transitions
    (verified with `HEVC -> AV1` rolling init segments and discontinuity tags).

## Server-side RTMPS vs reverse-proxy TLS termination

We evaluated adding native server-side RTMPS (`tokio-rustls` / `rustls`) inside
`crates/sapflow-server` against the existing reverse-proxy architecture
(`SAPFLOW_RTMP_PROXY_ADDR` + `SAPFLOW_RTMP_TRUSTED_PROXY`):

1. **Publisher-position and privacy impact:** In a typical operator deployment,
   the TLS front (such as Caddy layer4 or HAProxy) already owns domain keys,
   ACME certificates and OCSP stapling on the edge proxy. Moving TLS keys into
   the media process concentrates long-term private key material inside the
   packet-parsing process and expands the attack surface.
2. **Dependency and attack surface impact:** `crates/sapflow-server` has zero
   server-side TLS dependencies for HTTP/RTMP listeners. Adding in-process
   RTMPS would pull a TLS stack (`rustls`, `webpki`, ring/crypto backends) into
   the core server binary and require runtime key/reload plumbing.
3. **Existing preservation of client IP and throttling:** `sapflow::rtmp`
   already accepts connections on `SAPFLOW_RTMP_PROXY_ADDR` exclusively from
   `SAPFLOW_RTMP_TRUSTED_PROXY`, validates a PROXY protocol v2 header via
   `sapflow_core::proxy_protocol` before reading handshake bytes, and passes the
   real publisher IP to both `AuthThrottle` and `SAPFLOW_PUBLISH_AUTH_URL`.
4. **Scoped publish isolation:** When `SAPFLOW_CONTROL_ADDR` is active, both
   `SAPFLOW_RTMP_ADDR` and `SAPFLOW_RTMP_PROXY_ADDR` are refused so scoped
   sessions remain strictly per-session encrypted SRT only.

Decision: retain reverse-proxy TLS termination with PROXY protocol v2 as the
documented RTMPS path; keep `sapflow` free of a server-side RTMPS listener.

## Pull inputs and client readers

Inbound live publishing (SRT, RTMP/RTMPS-via-proxy, WHIP) and outbound LL-HLS
segment/init delivery plus fragmented MP4 recording remain the supported scope.
Outbound pull clients (for remote RTMP/SRT/HLS sources) and RTMP/SRT playback
servers are explicitly deferred until a concrete consumer requires them,
avoiding an unrequested outbound dial / SSRF surface inside the origin server.

## Verification summary

- **Ingest and end-to-end server parity:**
  `crates/sapflow-hls/src/modern_ingest_tests.rs` and
  `crates/sapflow-server/src/modern_end_to_end_tests.rs` verify real generated
  FFmpeg HEVC+AAC (SRT + Enhanced RTMP), AV1+Opus (Enhanced RTMP + constructed
  MPEG-TS), H.264+Opus (SRT), mid-stream `HEVC -> AV1` epoch switches, LL-HLS
  `RuleCheck`, RFC 6381 `CODECS`, fragmented MP4 recordings and
  `ffmpeg -v error -xerror -f framemd5` decode checks. Manual OBS GUI sessions and
  physical Apple/browser playback remain separate operator/device gates beyond
  these headless checks.
- **20-minute ASan fuzzing (`-max_total_time=1200 -max_len=65536`, 0 findings):**
  - `flv_ingest`: `1,530,872` runs (`1,201` s, `cov: 6420`, `ft: 21005`, peak RSS `453` MiB).
  - `ts_ingest`: `129,510` runs (`1,201` s, `cov: 2837`, `ft: 10614`, peak RSS `464` MiB).
  - `rtmp_session`: `3,358,174` runs (`1,201` s, `cov: 3225`, `ft: 12518`, peak RSS `511` MiB).
- **FFmpeg 8.1 head-to-head scorecard:** See
  [ffmpeg-remux-scorecard-2026-12-21.md](ffmpeg-remux-scorecard-2026-12-21.md).
- **Hosted Linux x86-64 CI (`scripts/smoke.sh` with FFmpeg `n8.1.3-27` WHIP):**
  [PR #159 CI run `50947464221`](https://github.com/forgesworn/sapflow/actions/runs/50947464221)
  (merged `686bf1b`) passed all jobs (`Format, clippy, tests`, `Smoke test`
  with FFmpeg 8.1.3 WHIP muxer, three parallel `Fuzz` shards at 60 s per target,
  `iOS SDK checkpoint tests`, `Android current SDK and app`, and
  `Opaque real-time browser scheduler`), closing the FFmpeg 8.1+ WHIP smoke
  gap left by local macOS Homebrew FFmpeg 8.0.1.
