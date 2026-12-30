# Library surface inventory (LQ1)

Inventory of standalone ForgeSworn live-media repositories and `sapflow`
workspace crates (`edition = "2024"`, Rust MSRV `1.94`, licence `MIT`). Normal
dependency counts below exclude `dev-dependencies`.

## Standalone zero-dependency core kits

| Crate | Version / Tag | `no_std` / `unsafe` | Runtime deps | Primary consumers | Fuzz targets | Release readiness |
| --- | --- | --- | ---: | --- | --- | --- |
| `bitstream-kit` | `0.1.0` (`v0.1.0`, `9125ddb`) | `no_std` + optional `alloc`; `#![forbid(unsafe_code)]` | 0 | `sapflow-hls`, `sapflow-client` (via `sync-bitstream-kit.py`) | `bitstream_kit_h264`, `bitstream_kit_hevc`, `bitstream_kit_av1`, `bitstream_kit_audio` | GitHub release + `crates-publish` workflow ready; awaits initial crates.io owner registration |
| `fmp4-kit` | `0.3.0` (`v0.3.0`, `d830efd`) | `no_std` + optional `alloc`; `#![forbid(unsafe_code)]` | 0 | `sapflow-hls` (via `sync-fmp4-kit.py`), `sapflow-studio` (`v0.2.0`) | `fmp4_kit_init`, `fmp4_kit_fragment` | GitHub releases (`v0.1.0` to `v0.3.0`) + `crates-publish` workflow ready; awaits initial crates.io owner registration |
| `mpegts-kit` | `0.1.1` (`v0.1.1`, `15ffce6`) | `no_std` + optional `alloc`; `#![forbid(unsafe_code)]` | 0 | `sapflow-hls`, `sapflow-client` (via `sync-mpegts-kit.py`) | `mpegts_kit_demux`, `mpegts_kit_mux` | GitHub releases (`v0.1.0`, `v0.1.1`) + `crates-publish` workflow ready; awaits initial crates.io owner registration |

## Sapflow workspace crates (`0.2.0-rc.1`)

| Crate | `publish` | `unsafe` policy | Key workspace role | Primary consumers | Fuzz targets |
| --- | --- | --- | --- | --- | --- |
| `sapflow-core` | `true` | `deny` | Stream paths, memory/recording limits, publish session types; zero async/net deps | `sapflow-hls`, `sapflow-rtmp`, `sapflow-server`, `sapflow-client`, standalone consumers | `proxy_protocol_v2` |
| `sapflow-hls` | `true` | `deny` (embeds `fmp4_kit` module exception only for pre-kit macros) | TS/FLV ingest (H.264, HEVC, AV1, AAC, Opus), LL-HLS muxing, playlists, Apple `RuleCheck` | `sapflow`, `sapflow-ffi`, `examples/standalone-remux-consumer` | `ts_ingest`, `flv_ingest`, `muxer_timing`, `recorded_prefix`, `recording_index`, `small_parsers` |
| `sapflow-rtmp` | `true` | `deny` | Sans-IO RTMP/Enhanced RTMP server session & client publisher (`fourCcList`, `hvc1`, `av01`, `Opus`) | `sapflow`, `sapflow-ffi` | `rtmp_session`, `rtmp_client`, `amf0` |
| `sapflow-srt` | `true` | `deny` | Sans-IO encrypted live SRT listener & caller/sender (AES-128/256-CTR) | `sapflow`, `sapflow-ffi` | `own_srt_packet`, `own_srt_listener`, `own_srt_caller`, `own_srt_app_keys` |
| `sapflow` (`crates/sapflow-server`) | `true` | `deny` | Origin server binary: SRT/RTMP/WHIP ingest, own Mio HTTP/1.1 viewer loop, recording, callbacks | V4V origin stage, standalone deployments | `http1_request`, `http_lite`, `publish_session`, `whip_request`, `whip_router` |
| `sapflow-dtls` | `false` | `deny` | Sans-IO DTLS 1.2 server & client state machine for WHIP | `sapflow-whip` | `dtls_server`, `dtls_record`, `dtls_handshake_messages` |
| `sapflow-rtp` | `false` | `deny` | Sans-IO SRTP/RTP/RTCP/TWCC framing & depacketisation | `sapflow-whip` | `rtp_packet`, `rtcp_compound`, `h264_depacketise`, `opus_depacketise`, `srtp_unprotect`, `srtcp_unprotect`, `reorder_nack`, `rr_stats`, `sr_timeline`, `twcc_feedback` |
| `sapflow-whip` | `false` | `deny` | Sans-IO ICE-lite, STUN, SDP offer/answer & WHIP ingest engine | `sapflow` | `whip_session`, `whip_tcp_front`, `sdp_offer`, `stun_message`, `rfc4571_frames` |
| `sapflow-client` | `false` | `deny` | Runtime-free compressed media validation (`bitstream-kit`), bounded queues, MPEG-TS muxer (`mpegts-kit`), recovery | `sapflow-ffi`, mobile SDK | `mobile_media`, `realtime_queue`, `recording_checkpoint` |
| `sapflow-ffi` | `false` | `deny` except reviewed `src/capi.rs` | C ABI + Swift/Kotlin packages for mobile broadcasting & recording | iOS & Android broadcaster apps (`mobile/`) | `capi` via host/AAR/XCTest gates |
| `sapflow-signet-ffi` | `false` | `deny` except reviewed `src/capi.rs` | C ABI + Swift/Kotlin native Signet/NIP-46 creator auth boundary | Mobile creator auth adapters | `signet_auth` |
| `sapflow-transcode-ffi` | `false` | `deny` except reviewed `src/capi.rs` (+ Objective-C `vt_metal_bridge.m` on macOS) | Hardware-first zero-copy ABR transcode boundary (`VideoToolbox` + `IOSurface` + `Metal`-compatible buffers) | Standalone example `hw-transcode-bench`, C ABI callers | `transcode_config` |
| `sapflow-realtime-wasm` | `false` | `deny` | WebAssembly browser real-time scheduler boundary (`tv-relayswarm`) | TV web player | `tv_playlist_fuzz`, `tv_swarm_fuzz` |
| `sapflow-bench` | `false` | `deny` | HTTP/1.1 & HTTP/2 simulated LL-HLS viewer load tool (`--slow`, `--http2`) | Benchmark & qualification scripts | n/a |

## Contract and release status notes

- `sapflow-core`, `sapflow-srt`, `sapflow-hls` and `sapflow-rtmp` pass
  `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps`, `cargo package --list` and
  multi-package `cargo publish --locked --dry-run`.
- `sapflow` (`crates/sapflow-server`) passes `cargo doc --no-deps` and
  `cargo package --list`; `cargo publish --dry-run` for `sapflow` itself is
  currently blocked until its WHIP dependencies (`sapflow-dtls`, `sapflow-rtp`,
  `sapflow-whip`, currently `publish = false` pending W4 review) are
  published to crates.io.
- `sapflow-client` remains `publish = false` while its mobile session API tracks
  device acceptance under Phase 1 and Phase 3 of [delivery-plan.md](delivery-plan.md).
- Every exposed parser crate (`sapflow-srt`, `sapflow-rtmp`, `sapflow-hls`,
  `sapflow-whip`, `sapflow-dtls`, `sapflow-rtp`, `sapflow-client` and all three
  standalone kits) has workspace `fuzz/` targets; see [fuzz/README.md](../fuzz/README.md).
