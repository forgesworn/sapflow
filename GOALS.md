# Goals

sapflow is a small, purpose-built live media server in Rust: SRT and RTMP in,
Low-Latency HLS out, with recording and a stream-health callback.
It exists to replace mediamtx behind the v4v live stage with something that
does only what the stage needs, and to give native iOS and Android apps a
shared Rust core and native SDK.

As of 29 December 2026 the v4v live stage runs on sapflow. No show with an
audience is recorded here yet, nor the wired Linux run at 250 and 750 viewers;
both are still in the [remaining work](#remaining-work).

**Current review (2026-10-28, source `3c7e1aa`):** the own HTTP viewer loop,
Hyper/Axum removal, private TV publishing and receiver player are merged.
Current-main CI passed. Physical TV playback, sustained network and resource
qualification, mobile recording recovery and published releases remain separate
gates. The [remaining work](#remaining-work) and [delivery plan](docs/delivery-plan.md)
are the current queue. Dated milestone receipts below retain their original
scope; a historical failure or missing measurement is not a current verdict.

## Principles

- **Only what the stage needs.** One way in, one way out, recording, one
  callback. No RTSP, transcoding, playback API or config file the size
  of mediamtx's. WebRTC only as receive-only WHIP ingest, which is built, off
  by default and not for the internet until its gates pass
  ([whip-ingest.md](docs/whip-ingest.md)).
- **Do not hand-roll hostile-input parsers** without a reason. The ingest
  protocols are one exception: no maintained Rust choice exists for RTMP or
  SRT, so sapflow carries its own, narrow to what the stage needs (see
  Decisions), and proves each against the reference implementation before it
  ships. MPEG-TS and bitstream parsing are another: they moved from maintained
  crates to our own `mpegts-kit` and `bitstream-kit`
  ([bitstream-kit.md](docs/bitstream-kit.md)), and the tests compare ours with
  those crates.
  WHIP ingest is a deliberate further exception: maintained Rust WebRTC
  stacks exist, and the reasons and gates for our own are in
  [whip-ingest.md](docs/whip-ingest.md#decision-and-how-it-fits-the-goals). Our other code is glue,
  policy and the LL-HLS playlist logic. Anything we parse ourselves gets a
  fuzz target before it faces the internet.
- **Private by default.** No outbound calls except the configured callback and,
  if set, the request that asks the app about each publisher. Do not log viewer
  IPs unless asked. One shared viewer session, so playlists and
  chunk URLs are identical for everyone (cacheable, swarm-friendly), the way
  mediamtx's `hlsCDNSecret` mode behaves.
- **`unsafe` denied** across the workspace. Only the reviewed `capi.rs` C ABI
  modules have an exception; the remaining modules retain the deny.
- **Phone-ready core.** `sapflow-core` has no networking or async runtime, so it
  can be built for iOS and Android. The native SDK now uses a direct C ABI
  with Swift and Kotlin wrappers; platform adapters own codecs and networking.
- **Measure, do not assert.** "Faster" and "smaller" are claims milestone 4
  checks against mediamtx 1.19.1.
- **Prefer our existing libraries.** Where we have our own implementation,
  it takes priority. Use measured delivery quality, CPU and memory results to
  improve it. Third-party implementations are comparison references or supply
  capabilities we have not implemented.

## Milestones

### M0 Skeleton (done)

Workspace, three crates, the v4v contract written down, the iOS rules found in
gohlslib written down, build hygiene.

### M1 SRT in, LL-HLS out, callback (done)

- SRT listener (caller mode from the encoder), `streamid=publish:live/<eventId>`;
  publisher credentials checked before any media is accepted.
- MPEG-TS demux to H.264 + AAC.
- fMP4 LL-HLS: 1 s segments, 200 ms parts, blocking playlist reload
  (`_HLS_msn`, `_HLS_part`), served at `/live/<eventId>/index.m3u8` with the
  multivariant playlist, init file, segments and parts. Keep 24 segments.
- iOS rules from `docs/reference.md`: target duration only rises, part
  durations within 85%, the seven leading gap segments, no cookie dance.
- `publish` callback once the first segment is servable, `unpublish` when the
  encoder leaves.
- Refuse a second publisher on a path that is already live.

**Done when:** v4v's ingest gate passes in SRT mode against sapflow instead of
mediamtx (`PULSEWIRE_LIVE_SMOKE_PROTOCOL=srt npm run e2e:ingest`; the smoke
currently starts the mediamtx image and writes its config, so it needs a
media-server switch, which is a separate v4v PR), and the stream plays in
Safari on iPhone and in hls.js.

**Status (2026-10-20):** v4v's ingest gate passes in SRT mode against
sapflow (`npm run e2e:ingest-srt-sapflow`, on the v4v branch
`feat/ingest-gate-sapflow`, under review): credentials, the app's own
playback check, the fan-out relay, a dropped encoder held and resumed, and
the replay. Also verified with `scripts/smoke.sh`, in hls.js 1.5 in Chrome,
in Safari's native player on the iOS 18.3 simulator (2.5 minutes), and in
Safari on a physical iPhone over the local network: 1280x720, 72 s of
reported playback, no stalls or errors.

### M2 RTMP in (done)

OBS's default and Larix's. Same path, credential and callback rules as SRT.
**Done when:** the ingest gate passes in RTMP mode.

**Status (2026-10-20):** done. v4v's ingest gate passes in RTMP mode against
sapflow (`npm run e2e:ingest-sapflow`, same v4v branch), including Studio's
built-in test signal started and stopped twice. RTMP is publish only.

### M3 Recording (done)

Fragmented MP4 to `<recordings>/<path>/<unix-start>.mp4`, one file per show,
`recordSegmentComplete` callback with `segmentPath` and `segmentDuration`,
recording switchable off per path (the looped-videos case), old files expired
after a configured age. **Done when:** a recorded show becomes the gig's replay
in v4v end to end.

**Status (2026-10-20):** implemented. `SAPFLOW_RECORDINGS` turns it on,
`SAPFLOW_RECORD_SKIP` lists paths not to record, `SAPFLOW_RECORD_DELETE_AFTER`
(default 7d) expires old files. The file is the init segment plus every
part, with its total duration written into `mehd` when the show ends; it
plays and seeks in Chrome's `<video>` from 0:00 (served with Range support).
`recordSegmentComplete` carries the path as sapflow sees it and the duration.
In both v4v gates the gig's replay is sapflow's own recording: imported by
v4v from the shared recording directory, byte-for-byte a file sapflow wrote,
then verified, re-fetched and offered on the public stage.

### M4 Measure against mediamtx 1.19.1 (done: keep experimenting)

Same machine, same encoder input. Record: binary and image size, idle and
loaded memory, CPU per stream, glass-to-glass delay, and playlist and chunk
response times at 250 and 750 simulated viewers. Write the numbers to
`docs/benchmarks.md`. **Decision point for the user:** replace, keep
experimenting, or stop.

**Status (2026-10-20):** both servers measured on one machine with
`scripts/bench.sh` and `crates/sapflow-bench`; numbers in
`docs/benchmarks.md`. sapflow used about a third of mediamtx's CPU and
memory under load, with lower median response times. Failed requests seen
in early runs were traced to idle keep-alive connections closing after
10 s and fixed. Not measured: glass-to-glass
(needs a camera and a phone). **Decision (user, 2026-10-20): keep
experimenting**; v4v's gate, an iPhone check and a separate-machine test
come before any switch.

### M5 Harden (done; follow-ups in the threat model)

Fuzz targets for every parser we own, connection and size limits, slow-client
handling, publisher rate limits, a threat model, container image.

**Status (2026-10-20):** seven fuzz targets in `fuzz/` cover every parser we
own (RTMP and AMF0 included, since RTMP became ours), both ingest paths, and
the SRT packet parser and listener we depend on. Fuzzing found that one unauthenticated UDP datagram
crashed the server (`srt-protocol`) and that crafted RTMP bytes panicked
`rml_rtmp`; both were fixed in vendored copies (RTMP has since been replaced
by our own), and release builds unwind so a panic ends one connection. Limits: publishers per protocol, bitrate per
publisher, failed-login throttling, HTTP connection cap and header timeout,
buffer and segment caps, free disk for recording, rate-limited refusal logs.
`docs/threat-model.md` covers each threat and lists follow-ups (longer
fuzzing, SRT after the handshake). The `Dockerfile` builds a
38.5 MB arm64 image that runs and serves a stream.

**Resource follow-up (2026-10-24):** active connection limits do not bound
reconnect-held HLS paths or fragments retained by slow responses. C9 now adds
the separate `N` RTMP publication gate alongside its `4N` connection cap,
with takeover, retirement and recording regressions. The
[retained-media contract](docs/retained-media-contract.md) records the current
owners, proposed admission limits and executable acceptance cases. These
global-retention gates remain open; recorder and muxer bounds do not establish
a whole-process memory limit.

### M6 Our own SRT (MIT)

srt-rs is unmaintained (last release 2024-05; its authors say they do not
support it and it never tracked the spec). Sapflow previously maintained a
patched copy; M6 replaced it with `sapflow-srt`, our own MIT implementation of
what the stage uses, written from the SRT specification
(draft-sharabayko-srt) and observed wire behaviour. No code is copied from
srt-rs (Apache-2.0) or libsrt (MPL-2.0).

Original receive milestone scope: live mode, listener, one publisher per
connection, receiving;
handshake v5 (and v4 if an encoder needs it), stream id, loss reports
and periodic NAKs, too-late packet drop, TSBPD delivery, ACK/ACKACK and RTT,
keepalive and shutdown. Sans-IO (bytes and time in, packets and events
out), no async runtime, `unsafe` forbidden, so it builds for iOS and Android.
File mode, rendezvous, groups and bonding, and packet filters (FEC) remain
out of scope. Caller/sender support and native bindings were added separately
for the mobile plan below; their implementation and device/release acceptance
are separate from the historical receive results recorded here.

- **M6a, receive (historical):** initially unencrypted, behind a switch
  (`SAPFLOW_SRT_IMPL`), with `srt-protocol` then the default. The M6a status
  below records that earlier implementation; M6b and M6c supersede it.
- **M6b, encryption:** SRT passphrase (AES key wrap, AES-CTR) protects media
  payloads. SRT control packets, including stream IDs, remain visible; never
  assume encryption hides credentials placed in a stream ID. Provision
  session-scoped secrets through an authenticated destination channel.
- **M6c, switch:** make it the default, remove `vendor/srt-protocol`,
  `srt-tokio` and their dependencies. **Done 2026-10-21:** ours became the
  default, then, once OBS had published to it and OBS and Larix had
  published with a passphrase (`docs/interop.md`), srt-rs was removed.
  `SAPFLOW_SRT_IMPL=srt-rs` is now refused with a message saying so. The
  differential test keeps srt-protocol's recorded output as fixtures; the
  datagrams that crashed it are regression inputs for our parser.

**Done when** (all measured, not asserted):
- fuzz targets for the packet parser and the connection, clean for 20
  minutes each, regressions committed;
- `scripts/smoke.sh` and v4v's SRT gate (`e2e:ingest-srt-sapflow`) pass;
- ffmpeg, `srt-live-transmit` (libsrt 1.5), OBS and Larix publish, with
  and without a passphrase;
- `scripts/srt-loss.sh` over at least 6 seeds: unrecovered packets and
  retransmission overhead within run-to-run spread of libsrt, or better, at
  every condition; no worse than the patched `srt-protocol`;
- CPU and memory per stream no worse than `srt-protocol` (the profiling
  harness);
- `srt-protocol`'s known faults absent by design: no panic on any input, a
  per-process SYN cookie key (T16), no per-packet `getsockname`, no idle
  timer tick.

**Status (2026-10-20): M6a done.** `crates/sapflow-srt` serves SRT with
`SAPFLOW_SRT_IMPL=own` (in `--help`); `srt-tokio` stays the default. Live
mode, listener, receive: version 5 handshake with SYN cookies keyed per
process, stream id, latency negotiation, TSBPD with drift handling and
too-late drop, ACK/ACKACK/RTT, light ACKs, immediate and repeated NAKs,
keepalive, shutdown, idle timeout, connection, buffer, loss-list and
handshake-rate limits; encrypted callers refused (`REJ_UNSECURE`). The
server shares admission and media code with the `srt-tokio` path. Each
proof:

- Unit tests per layer (54 in the crate) and a differential test: three
  recorded publishes (`srt-live-transmit`; ffmpeg 8.1.2 with libsrt 1.5.3;
  `srt-live-transmit` at 200 ms under 20% loss) replayed through
  `srt-protocol`, as a black box, and through ours. Identical payloads
  without loss; under loss ours delivers exactly what libsrt's receiver
  delivered in the recorded session, and `srt-protocol` two packets fewer
  (it discards the in-time packet after one it skips as too late; a fault
  in the default path, recorded in `docs/reference.md`).
- Fuzzing, 20 minutes each with overflow checks: `own_srt_packet` 207
  million inputs and `own_srt_listener` 4.2 million (whole sessions, after
  handshakes too); no crash, so no regressions to commit. Earlier
  5-minute runs (45 million and 1.8 million) were clean too.
- `SRT_IMPLS="srt-rs own" scripts/smoke.sh` passes with both; v4v's SRT
  gate (`npm run e2e:ingest-srt-sapflow`) passes with
  `SAPFLOW_SRT_IMPL=own` set in the environment (no v4v change needed).
- `scripts/srt-loss.sh`, 6 seeds, 8 conditions: within run-to-run spread
  of libsrt or better at every condition (lower overhead at 10% and 20%
  random loss at 2000 ms, fewer packets unrecovered at 10% and 20% at
  200 ms) and no worse than `srt-protocol` at any. The first run was 2
  points worse than `srt-protocol` on overhead at 2000 ms; the cause
  (re-requests racing retransmissions) and the fix are in
  `docs/interop.md`.
- CPU and memory per 720p stream level with `srt-protocol` within the noise
  (0.76% against 0.95% of a core, 4 runs each); idle, no timer and no
  context switches at all in 300 s (`docs/profiling.md`).
- By design: no panicking constructs outside tests (denied by lint), the
  per-process cookie key (T16), one `recv_from` socket with no per-packet
  `getsockname`, no timer without a connection.

**M6b implementation (2026-10-21):** the own caller/sender and listener now
support optional AES-128/256-CTR with bounded key negotiation and refresh,
wrong-secret rejection and no configured plaintext downgrade. The listener
supports selecting a session secret after bounded stream-ID admission; see
[the supported crypto profile](crates/sapflow-srt/src/crypto.rs). The
server takes `SAPFLOW_SRT_PASSPHRASE` and `SAPFLOW_SRT_PBKEYLEN` (16 or 32)
with `SAPFLOW_SRT_IMPL=own`: a caller without encryption is refused in the
handshake, and one with a wrong passphrase or key length is refused
(`BADSECRET`) and counted as a failed login; a stream held by the reconnect
grace goes back to its hold. `scripts/smoke.sh` publishes with
`srt-live-transmit` (libsrt 1.5.4) using a passphrase, decodes the result,
and checks that no passphrase and a wrong one are refused. An independent
review of the crypto found no defects; its hardening suggestions are in
`docs/threat-model.md`. OBS and Larix published with a passphrase on
2026-10-21, and were refused with a wrong one (`docs/interop.md`).
Independent executable tests cover both directions with libsrt, key rotation,
clean/impaired loopback delivery and wrong/missing secrets. These are finite
implementation checks, not completion of the full M6 qualification matrix.
CTR does not authenticate media. The native branch configuration and limits
are also documented in [the own-origin encryption contract](docs/own-origin-encryption.md).

Still open for M6 as a whole: the full encrypted qualification matrix, and
the version 4 handshake, which no encoder tested so far needed (every one
used version 5). OBS and Larix have published to our own receiver, with
and without a passphrase (2026-10-21).

### M7 Stage resilience and production readiness

**Status (2026-10-21):** the grace period and the health callback are done;
CI's first run on GitHub passed (2026-10-21: format, clippy and tests;
the smoke test with both SRT implementations; fuzz regressions and 60 s
per target). The Linux and Caddy measurements are not done.
- `SAPFLOW_RECONNECT_GRACE` (default 90 s, equal to v4v's
  `PULSEWIRE_LIVE_RECONNECT_GRACE_SECONDS`): a dropped publisher's stream,
  playlist and recording are held; a reconnect on either protocol carries
  them on after `EXT-X-DISCONTINUITY`. The split with v4v: sapflow sends
  `unpublish` at the drop and `publish` on the return (v4v shows
  "reconnecting" and holds the gig); sapflow keeps the media continuous.
  Proven by unit tests, `scripts/smoke.sh` (both SRT implementations: same
  chunk names, a discontinuity, playlist rules across it, one recording),
  v4v's `e2e:ingest-srt-sapflow` (with `SAPFLOW_SRT_IMPL=own`) and
  `e2e:ingest-sapflow` with `SAPFLOW_RECONNECT_GRACE=10` to match the
  gate's window, and hls.js in Chrome across a stall and a reconnect
  (`docs/reference.md`). Safari kept playing across seven Larix RTMP
  reconnects, but fell further behind with each (`docs/interop.md`); OBS
  restarted 62 s later resumed its held stream.
- The `health` callback every `SAPFLOW_HEALTH_INTERVAL` (default 30 s):
  bitrate, keyframe interval, audio, breaks, dropped packets and how players
  were served (`docs/v4v-contract.md`). v4v reads the bitrate and the dropped
  packets today; it reads the keyframe interval from the playlist.

- An encoder that drops (phone locked, network switch) and returns within a
  grace period continues the same stream with `EXT-X-DISCONTINUITY`, and
  hls.js and Safari keep playing; agree the split with v4v's own hold.
- The stream-health callback reports keyframe interval, bitrate and audio,
  so v4v Studio can tell a performer to set 1 s keyframes.
- Measured on Linux behind Caddy: the wired 250 and 750 full-viewer run,
  and glass-to-glass delay.
- CI on the public repo: tests, clippy, fmt, short fuzz runs, nightly long
  fuzzing (`.github/workflows/ci.yml`, `fuzz-nightly.yml`). `ci.yml` passed
  on its first run on GitHub, and `fuzz-nightly.yml` (run by hand on
  2026-10-21) fuzzed the targets present in that run for 20 minutes with no
  crash. That historical receipt does not qualify targets or source added
  later, including the mobile publishing targets.

### Later

The [mobile broadcaster and SDK delivery plan](docs/mobile-streaming-plan.md)
sets out the standalone iOS/Android app, shared SDK and origin-first release,
followed by native RelaySwarm playback. Existing server milestones and gates
still apply.

The [reusable library and OBS plan](docs/library-quality-plan.md) records the
owner's wider library ambition and the LQ1 to LQ8 work queue. Public APIs,
independent consumers, packaging, interoperability and performance evidence
are deliverables alongside the apps. OBS adapters and a later desktop studio
remain explicitly scoped proposals until their product decisions are made.

The [live remux engine goal](docs/live-remux-engine-goal.md) sequences the
head-to-head FFmpeg benchmark and standalone zero-dependency MIT container and
bitstream kits (`fmp4-kit` read side, `mpegts-kit`, `bitstream-kit`, Enhanced
RTMP and HEVC/AV1/Opus parity) without altering existing origin, recording or
mobile gates.

The linked [competition and distribution review](docs/mobile-competitive-review.md)
adds our own SRT/RTMP client requirement, measured native-performance targets,
open-source/free Android distribution and always-free V4V broadcasting.

The origin [readiness assessment](docs/readiness.md) retains the separate
trial and production-switch decision and its open Linux, wired Caddy/load,
show-length and player checks. The native [delivery status](docs/mobile-delivery-status.md)
tracks mobile implementation, physical-device, end-to-end V4V and installed
release gates separately. Origin encoder or CI evidence does not complete
those mobile gates. V4V broadcasting remains unlimited, free and watermark-free
in every official build.

- Native RelaySwarm chunk verification and a swarm peer through shared Rust
  bindings for iOS and Android. The receiver TV player already has a peer path;
  that does not qualify native app playback or separate-network peers.
- Qualify origin signed segment commitments with the native playback path;
  the TV integration already produces and verifies commitments.
- A second rendition.

<a id="remaining-work-2026-10-23"></a>

## Remaining work

Reviewed 2026-10-28 against `3c7e1aa`. The old dated anchor remains for existing
links. Source, CI, physical acceptance, deployed behaviour and release are
separate evidence. Each unchecked item names the evidence still needed.
Start with the [next-work checklist](docs/delivery-plan.md#next-work) for the
immediate priorities; the delivery tables name owners and dependencies.

### 1. TV playback and private publishing qualification

Implemented: onion-only publishing, private Tor preview, the receiver's own
complete-fragment player, signed peer assistance and bounded retry handling.
[TV player qualification](docs/tv-player-qualification.md) records successful
Chrome loops of about 13.5 minutes. These do not complete the following:

- [ ] Actual Safari/iPhone playback through track changes, a full programme
  loop, Stop and recovery after an interruption.
- [ ] Long-duration public playback and private Tor preview, with measured
  stalls, reconnects and end-to-end delay. Qualify the current retry revision.
- [ ] Sustained higher-rate publishing on the actual Tor route. The earlier
  higher-rate run fell behind; keep the measured lower-rate profile until a
  new run passes. Full packet-capture verification also remains open.
- [ ] Real devices on separate networks for RelaySwarm, including corrupt
  media refusal, peer departure, origin fallback, consent and measured savings.

The [private-publishing record](docs/private-tv-qualification.md) retains its
own network and privacy limits. TV delivery does not complete native B6.

### 2. Server resource bounds and production qualification

Implemented: RTMP publication admission, recorder bounds, reconnect grace and
the own HTTP viewer loop. Hyper and Axum have been removed.

Task 2.6 implementation, merged in PR #30 (`348bdf8`): resident presentation admission counts
through the final stream owner; close releases cached ingest and playlists
after draining accepted input. Shared encoded init/fragment capacities are
charged once through their final payload owner, and ready HTTP responses have
an absolute deadline independent of progress. Selected defaults are 64
presentations at 16 publishers, 512 MiB of shared backing and a 120-second
response deadline. Generated local correctness checks pass; matched load
qualification remains open in the resource contract below.

- [ ] Qualify the implemented resident HLS path/fragment admission,
  final-owner accounting and slow-viewer reclamation with matched nominal and
  adverse-load measurements in the
  [retained-media contract](docs/retained-media-contract.md).
- [ ] Run wired Linux behind Caddy/HTTP2 with 250 and 750 full viewers,
  slow consumers, multiple publishers and sustained load. Record memory,
  descriptors, failures, latency and recording integrity on the named build.
- [ ] Complete the encrypted SRT qualification matrix and source-specific long
  fuzz runs. Keep the version 4 handshake unsupported unless a tested encoder
  justifies it; all historical encoder checks used version 5.
- [ ] Measure Safari delay through the actual Caddy route against mediamtx.
- [ ] Revalidate rollout and viewer recovery, then complete one real V4V show
  with mediamtx ready. The production decision is
  [recorded below](#decisions-made).

Performance evidence PR #14 and harness PR #15 merged on 29 October, with
current-main CI passing. Screening runs do not establish the wired deployment result.
The [readiness assessment](docs/readiness.md) and
[trial plan](docs/trial-plan.md) set out the rollout checks.

### 3. Native recording and recovery

Implemented: optional SDK recording, programme-window metadata, native AAC
observations and checkpoint storage foundations. Generated host and package
checks do not qualify capture or change the legacy recorder defaults.

- [ ] Qualify native AAC leading/tail facts, exact programme presentation,
  complete EOF, seeks and paired independent decoding on both platforms.
- [ ] Complete durable checkpoint installation and recover-to-new-file
  transactions, preserving originals through refusal and interrupted writes.
- [ ] Prove the aggregate two-second source-presentation loss bound, including
  native pending work, queues, muxing and durable audio/video progress.
- [ ] Qualify physical capture, Stop, process termination, storage/power-loss
  behaviour and installed recovery/export before adopting a new default.

The [recording recovery record](docs/recording-recovery.md) defines the
implementation order and retains historical failed verdicts.

### 4. Broadcaster apps and the complete V4V journey

Source already includes RTMP/RTMPS and SRT adapters, audio-only controls,
external-input routing, standby and reviewed destination/profile import. Their
presence does not close B3R to B5 in the [mobile plan](docs/mobile-streaming-plan.md).

Earlier Android evidence (23 October): `fafbd0d` corrected a keyframe after a
dropped backlog and `132a910` added age-based SRT media expiry. A five-minute
Pixel run with about 10% retransmissions held one connection; after a 15 s
Wi-Fi drop it resumed the same stream 7.6 s after Wi-Fi returned. These bounded
observations remain short of the sustained gates below.

- [ ] Qualify trusted RTMPS, certificate refusal, encrypted SRT, bounded link
  adaptation and current failure reporting on the physical devices. Compare
  old diagnostic patches with current behaviour before applying them; retain
  the historical unexplained audio failure until evidence resolves it.
- [ ] Complete two-hour Android and iOS runs with scheduled Wi-Fi/mobile
  changes and outages. Keep one logical stream, recover within the grace,
  and verify complete recordings on the phone and origin.
- [ ] Qualify the supported audio-only background/lock-screen mode, external
  microphones, camera controls, mute/standby, profiles and QR/deep-link import.
  Video lock/background must follow the documented foreground-camera policy.
- [ ] Prove current-attempt V4V authentication, Prepare/Start/End, actual viewer
  media and replay with the reviewed destination profile on both phones.
- [ ] Measure capture-to-screen latency, power/thermal behaviour and matched
  competitor performance against the registered native budgets.

Use the [mobile status record](docs/mobile-delivery-status.md) for scoped
receipts. Reserve each phone for one session at a time.

### 5. Libraries and releases

SDK contracts, Swift/Kotlin wrappers and development package consumers already
exist. Current-main CI checks the direct native bindings. Public package and
installed-release acceptance remain open under [LQ1 to LQ8](docs/library-quality-plan.md).

- [ ] Finish API stability, ownership/thread/cancellation contracts and the
  supported toolchain matrix; verify fresh external package installs.
- [ ] Prepare versioned crate and SDK releases with migration guidance,
  including the planned `sapflow-srt` 0.2.0 API break from added statistics.
- [ ] Complete repeatable interoperability and the full performance scorecard;
  prove a second independently built real library consumer.
- [ ] Verify recipient-facing notices and covered-source access in each actual
  APK, SDK and container distribution.
- [ ] Publish signed Android/Zapstore and app-store builds, verify installation,
  upgrades and release readback, and preserve free unlimited V4V broadcasting.
- [ ] After app and origin acceptance, update V4V's encoder guidance.

### 6. Later work and maintainer actions

- [ ] Native RelaySwarm playback (B6), then a second rendition and wider
  formats (B7), under their own acceptance gates.
- [ ] Decide on an OBS adapter and any scenes, mixing or desktop studio work.
- [ ] Add server capabilities only when a show needs them: RTMPS ingest, delta
  playlists, metrics, configuration and release binaries.
- [ ] Maintainer: verify completion of the publisher-credential rotation
  previously requested. No current host audit was performed for this review.
  Coordinate affected servers, V4V templates, restarts and saved encoders in a
  quiet window; keep credentials and host details outside committed files.

## Decisions made

- **2026-10-20, M4:** keep experimenting; separate-machine testing before any
  production use (first pass across Wi-Fi in `docs/benchmarks.md`).
- **2026-10-20, protocol libraries:** no SRT implementation of our own: keep
  the patched `srt-protocol` under fuzzing, with bindings to libsrt as the
  fallback. Since then its handshake flags and re-requests are patched and
  it matches libsrt under loss over several seeds (`docs/interop.md`).
- **2026-10-20, RTMP is our own, publish only** (user's decision): rather
  than carry a patched `rml_rtmp` (last release 2023-04, two panics on
  unauthenticated input), sapflow has its own sans-IO implementation in
  `sapflow_hls::rtmp` (since 2026-10-22 its own crate, `sapflow-rtmp`): handshake (original and digest forms), chunk stream,
  AMF0 and the publish commands; playback is refused. It matched `rml_rtmp`
  event for event on a recorded ffmpeg publish before `rml_rtmp` was
  removed, passes the smoke test, and is fuzzed (`rtmp_session`, `amf0`).

- **2026-10-20, publishing:** public as `forgesworn/sapflow`, MIT, starting
  from a single initial commit.
- **2026-10-20, delivery:** the user treats M0 to M5 as delivered. Their
  follow-ups: a wired two-machine run at 250 and 750 full viewers, review of
  the v4v PR, and any move to production.
- **2026-10-20, upstream:** no reports to `srt-rs` or `rml_rtmp`; our
  fixes live in `vendor/srt-protocol` and our own RTMP.

- **2026-10-20, own SRT:** the user decided to replace srt-rs with our own
  MIT implementation (M6), developed inside sapflow first, unencrypted
  receive first and encryption before it becomes the default. This
  supersedes "no SRT implementation of our own" above.

- **2026-11-10, WHIP ingest is our own** (user's decision): receive-only
  WHIP (RFC 9725) as new sans-IO crates under MIT, written from the RFCs and
  wire observation only, with other WebRTC, DTLS and SRTP implementations run
  only as black boxes. It stays off by default until its fuzz, interoperability
  and independent-review gates pass. Design and gates:
  [whip-ingest.md](docs/whip-ingest.md). WHIP audio stays Opus and sapflow
  does not transcode it. Apple's native HLS players did not decode Opus in
  W0, so a deployment with Apple viewers converts the audio to AAC
  downstream (user's decision, the same day).

- **2026-12-29, production:** the maintainer keeps the v4v live stage on
  sapflow. A show with an audience and the wired run at 250 and 750 viewers are
  still to come.

## Decisions owed by the user

No new decision is needed to continue local implementation and qualification
preparation. Production changes, credentials, signing/publication and the later
OBS/desktop product choices retain their explicit maintainer gates in the
[delivery plan](docs/delivery-plan.md).
