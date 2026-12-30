# Fuzz targets

The nightly workflow fuzzes every Rust target for 20 minutes. For a longer
campaign on GitHub's runners rather than a shared machine, run it by hand
with a duration per target (60 to 19,800 seconds, within the six-hour job
limit) and, optionally, only some targets:

```sh
gh workflow run fuzz-nightly.yml -f seconds=18000 \
  -f targets="own_srt_packet own_srt_listener own_srt_caller"
```

Each target starts from a fresh corpus of its regressions and seeds, and a
crash uploads its input as an artifact. Record the run, revision, targets and
duration with the result; a campaign is evidence for that source only.

| Date | Run | Revision | Seconds per target | Targets and runs | Result |
|---|---|---|---|---|---|
| 29 Oct 2026 | [40873370439](https://github.com/forgesworn/sapflow/actions/runs/40873370439) | `19a2124` (source as main `7d31de0`) | 18,000 | `own_srt_packet` 1,362,704,098; `own_srt_listener` 53,596,793; `own_srt_caller` 2,938,459; `rtmp_session` 49,899,804; `http1_request` 205,234,322; `http_lite` 1,090,948,023; `ts_ingest` 2,521,953; `flv_ingest` 34,283,027 | No crash, leak or timeout |

Since that revision, main changed `Muxer::has_content`, which the ingest
targets reach, and the server's chunk prefix. The SRT, RTMP and HTTP parsers
are unchanged.

`recorded_prefix` runs the recording recovery scanner
(`sapflow_hls::fmp4::recorded_prefix`) over raw bytes and over a real
generated recording cut short with bytes flipped. It checks the prefix never
passes the bytes there, and that cutting the file where the prefix ends
finds the same prefix. It does not touch a filesystem or the outbox.

`recording_index` makes the index of a real generated recording with bytes
flipped and fragments dropped or repeated, and of raw bytes. Any index it
makes must turn the file into exactly `ftyp`, `mdat` and `moov`, with tables
that agree with each other and samples that lie inside the media. The
recording as it was must never be refused, and the tables must keep to their
memory limit.

The Python TV preview allowlist has a separate finite mutation target:
`python3 -B fuzz/tv_preview_fuzz.py 20000`. It exercises bounded hostile
manifests and resource/query paths without opening sockets or processing media.
`TestOneInput(bytes)` is available for external Python fuzz engines. The CI
smoke job runs the mutation campaign and privacy regressions. This campaign is
not coverage-guided and does not replace the Rust libFuzzer/ASan targets below.

`realtime_queue` exercises the opaque real-time frame scheduler, its scalar
limits, per-stream sequence/dependency recovery, audio priority, deadlines,
backwards clocks and ciphertext ownership release. It interprets at most 256
twenty-byte records from at most 8192 input bytes. The host model checks every
drop/pop/close releases an owned frame exactly once and retains at most 4096
claimed ciphertext bytes, 16 frames and eight stream lifetimes. Its generated
seeds are scheduling metadata, not encoded media or historical crashes. The
target does not decrypt media, parse codec payloads, use a browser or establish
network performance. CI discovers the target automatically. Run the finite
gate with the ordinary shared target and ASan/overflow options, retaining a
separate execution receipt from source preparation.

The native iOS metadata-only QuickTime AAC priming parser has a separate Swift
libFuzzer/AddressSanitizer target, `mobile/ios/Fuzz/QuickTimeAudioPrimingFuzz.swift`.
Run `bash mobile/ios/fuzz-quicktime-priming.sh` from the repository root for a
finite 20-second local run (1–60 seconds via `SAPFLOW_HEADER_FUZZ_SECONDS`). It
also covers `QuickTimeMovieLayout` through contiguous and sparse 64-bit virtual
file inputs. It checks that reads remain exactly eight bytes, total read count
stays bounded, payloads are skipped and the sole movie is final. Focused sparse
layout regressions run with `bash mobile/ios/test-quicktime-layout.sh`. The target
uses synthetic v0/v1/extended-header seeds, optionally accepts payload-free
headers from generated native fixtures, and checks bounded output, exact frame
accounting and refusal of double application. Scratch binaries and mutated
corpora are removed; scalar receipts, logs and any failing input remain under
`target/ios-quicktime-priming-fuzz/`. This launcher is not yet a hosted CI gate
or a production file-install/durability qualification. If Apple Swift rejects
`-sanitize=fuzzer`, the launcher tries Swift edge/counter/PC/compare SanitizerCoverage plus
AddressSanitizer, linked with an installed Clang or already-built worktree
libFuzzer archive (or `SAPFLOW_LIBFUZZER_ARCHIVE`). It verifies actual coverage
counter, PC and compare references and requires actual engine/corpus coverage
statistics. The fallback targets the running macOS major version, records the
runtime hash and retains any archive deployment-version linker warning; it does
not change the app's deployment target. It never builds Rust, downloads
a runtime or silently replaces coverage-guided fuzzing with random mutations;
an unavailable compiler/runtime leaves this gate failing explicitly.

The Android append-context binary parser has a separate JVM target,
`mobile/android/fuzz/RecordingAppendContextFuzz.kt`. Its Jazzer-compatible
`@JvmStatic fuzzerTestOneInput(ByteArray)` compiles in the same Kotlin module as
actual `RecordingAppendContext`, with no Jazzer API/dependency or SDK/FFI import.
It caps input at 265 bytes, exercises original bytes and a separately generated
valid envelope with bounded field mutations and a repaired checksum. Accepted
contexts must canonically re-encode exactly and refuse independently wrong
recording identity, descriptor identities or hardlinks. Only the parser's
expected `IllegalArgumentException` is caught; underflow/assertion/other failures
surface. Original input bytes remain unchanged.

`fuzz/seeds/android_append_context/` contains two synthetic 219-byte metadata
seeds using fixed fake IDs and signed stat extremes, not media or device facts.
The target's standalone `main` verifies and replays exactly those two generated
seed hashes. Run it with `java -cp "$APPEND_CONTEXT_CLASSPATH"
dev.forgesworn.sapflow.broadcaster.RecordingAppendContextFuzz` after compiling the
actual codec/source closure and target. This deterministic seed replay is not
coverage-guided fuzzing.

A separate local Jazzer 0.30.0 run instruments the actual parser and completes
1,779,234 coverage-guided executions in 61 reported seconds, with no findings
(`cov: 199`, `ft: 330`). The official macOS tool archive is digest-verified;
the tested source/JAR/dependencies and 23 protected inputs remain unchanged.
Its owned process exits successfully and closes without cleanup errors. Actual
logs, corpus and independent outcome review are retained privately under
`target/privacy-standby/append-context-jazzer-actual-v1/`.
This is a finite parser campaign. Longer campaigns and hosted CI integration
remain open; it establishes no native Android IO, codec, interop, recovery or
source-EOF qualification. No Rust build is involved.

| Target | What it feeds |
|--------|---------------|
| `ts_ingest` | Arbitrary MPEG-TS chunks, explicit terminal drain, playlist rules, repeated finish and post-EOF refusal (SRT publisher) |
| `flv_ingest` | Arbitrary FLV video/audio tag bodies, mixed AAC startup and final interrupt, with explicit track declarations in prefixed inputs (RTMP publisher) |
| `muxer_timing` | Arbitrary video or declared AAC-only timing into the LL-HLS muxer (steps, stalls, steps back, interruptions and codec epochs), plus opted-in native recording ledger/header/fragment metadata via `NREC`, and via `WIN1` and a byte of seconds a window bounded by time (`MuxerConfig::window`); rendered playlists must pass `playlist::RuleCheck` |
| `small_parsers` | Stream ids, RTMP keys, chunk names, HLS queries, ages, ASC, avcC, ADTS, Annex B, AVCC |
| `opus_packaging` | Opus packaging in `sapflow-hls`. Every input goes to both TOC and framing checks, `sapflow_hls::codec::opus_packet` and `sapflow_rtp::opus::parse_packet`, which must agree on validity, duration, frame count and stereo flag, so packaging never refuses a packet the receiver passed on. `OPT1` inputs then feed records of packet shapes, jitter, gaps, steps back, truncated packets and interrupts into an audio-only or video-led Opus muxer; rendered playlists must pass `playlist::RuleCheck`, and a refused packet must change nothing: neither what a viewer or recorder could observe (parts, segments, breaks, epoch and the rendered playlist) nor the muxer's internal state (`Muxer::internal_state`, behind sapflow-hls's `testing` feature). Seeded with real libopus packets from `crates/sapflow-hls/tests/fixtures` and generated `OPT1` streams |
| `own_srt_packet` | Our SRT packet codec (`sapflow_srt::packet`): parse, then encode, parse again and encode again; both must agree |
| `own_srt_listener` | Our SRT listener (`sapflow_srt::Listener`) as the server drives it: datagrams from three peers, time steps, accept or refuse, the application closing connections. Each peer echoes its SYN cookie and addresses the socket id it was given, so data, ACKACKs, drop requests and shutdowns reach open connections. Checks that everything sent parses and that a timer exists exactly while connections do. Seeded with recorded sessions (see below) |
| `own_srt_app_keys` | The listener with `Config::app_keys`, in `own_srt_listener`'s record format, as a server with one passphrase per stream drives it: each caller is checked with a fixed passphrase (`check_key`, twice, and sometimes a wrong one) and answered with `accept_with_key`, plain `accept` or a refusal. The listener has no global secret, or (first record's peer bits 3) a global secret with `allow_plaintext`, as the reference deployment runs during the migration. A check changes nothing and gives the same answer again, a wrong passphrase never passes, the strict accept admits exactly what the check passed and otherwise sends the check's code, and plain `accept` admits only what the listener's own settings allow. What a replay guard reads agrees with the check: `pending_key_material` is there exactly when key material was sent, its `bound_key_material` part whenever the check passed, and `caller_socket` while the caller waits or is open. Seeded with encrypting callers (see below) |
| `rtmp_session` | Our RTMP connection (`sapflow_rtmp`): from C0 on arbitrary bytes, or replaying the recorded ffmpeg session to its publish and continuing with arbitrary chunk bytes so media reaches `FlvIngest`. Seeded from `crates/sapflow-rtmp/tests/fixtures/ffmpeg-rtmp-publish.bin` (see below) |
| `amf0` | AMF0 decoding (every RTMP command and metadata message) and stable re-encoding |
| `rtmp_client` | Own publishing client before or after an original publish exchange, then fragmented hostile receiver bytes; cancellation clears pending output |
| `mobile_media` | SDK H264/AAC configuration and compressed sample admission with bounded hostile framing and timing |
| `own_srt_caller` | Own caller/sender, optional original encrypted negotiation, AES128/256 refresh, hostile data/KM replays and mutations, bounded admission, clocks and cancellation |
| `signet_auth` | Bounded cold-auth credential/URI and fixed kind-21236 contract parsers; no runtime, relay, signer or account |
| `publish_session` | Production scoped-session JSON and checksummed metadata parsers, plus bounded pure authority commands, durable snapshots, connection claims and stale lease/restart/terminal fences; no I/O |
| `http1_request` | HTTP/1.1 request framing for the viewer event loop (`own_http.rs`): arbitrary bytes taken one request at a time; progress, the head limit, refusal of bodies, and that later bytes never change an earlier request |
| `http_lite` | The private control API's request heads and the callback client's response heads and URLs (`http_lite.rs`): progress and the head, target and header limits, CRLF lines throughout, a head that never changes with later bytes, that the publish authorisation's `sapflow-srt-passphrase` header is one line's value from inside the head, and that every accepted callback URL is sent as exactly one request head the server side reads back as the same `POST` |
| `rtp_packet` | Our RTP packet view (`sapflow_rtp::rtp`): fixed header, CSRCs, padding and RFC 8285 one-byte and two-byte extensions; header, payload and padding must add up and lookup by ID must agree with iteration |
| `rtcp_compound` | Our RTCP compound and reduced-size parser (`sapflow_rtp::rtcp`); RR, NACK, PLI and FIR are rebuilt with `rtcp::build` and must read back the same |
| `srtp_unprotect` | SRTP unprotect for both profiles with fixed test keys: a mode byte, then `[u16 length, packet]` records into one context, so mutation reaches index estimation, the sequence wrap and the replay window; a mode bit makes records plaintext that must survive protect then unprotect |
| `srtcp_unprotect` | SRTCP unprotect in the same record format, with the E flag and 31-bit index |
| `h264_depacketise` | Our H.264 RTP depacketiser (`sapflow_rtp::h264`): records of a flag byte (marker, new timestamp, loss before) and a payload, under default or small limits; every access unit must re-parse within its limits, in timestamp order |
| `opus_depacketise` | The Opus TOC and framing parser on the whole input, then the Opus depacketiser on records with timestamp steps and losses; frames must parse, fills must come before the packet and within the limit, and the timeline may only have holes under 2.5 ms or at a reported discontinuity. A flag holds arrival time still, as a sender lying about its timestamps would; fill must stay within arrival time plus the allowance, per gap and in total, and frames within a constant per packet plus that fill |
| `reorder_nack` | Our receiver (`sapflow_rtp::receive`) with a video stream (RTX negotiated) and an audio stream: video, audio and RTX packets with explicit sequence numbers, clock steps forward and back, strangers. Buffers stay within their packet and byte bounds, every NACK reads back through the RTCP parser and names only missing packets, losses only move forward, and the next timer is always later than the one just run. Audio timestamps can be stepped at will; events generated (queued or dropped) must stay within 16 per input byte plus the 2.5 ms fill frames that elapsed time, the fill limit and the allowance account for |
| `rr_stats` | Our receiver report statistics (`sapflow_rtp::stats`, RFC 3550 A.3 and A.8): packets with arbitrary sequence numbers, timestamp steps and arrival times, taken as first arrivals, repeats, probes or confirmed restarts, with sender reports and reports between. Checked against a model that keeps every counted sequence number: the count, extended highest sequence number, cumulative and fractional loss and DLSR must match exactly, loss never goes negative, and every block survives the RR builder and parser (the 24-bit clamp included) |
| `twcc_feedback` | Our transport-cc recorder and encoder (`sapflow_rtp::twcc`): transport-wide sequence numbers from the input (wraps, far jumps, reordering, copies), malformed extensions, time steps of 100 us to seconds, and the feedback timer, under default or small packet and pending caps. Every feedback packet is read back by our own parser: each recorded packet is reported received exactly once, in order, at its exact arrival time in 250 us units with the 24-bit reference time, nothing else is, no packet exceeds its cap, the feedback count runs on, and nothing stays pending |
| `sr_timeline` | Our receiver with video, RTX, audio and transport-cc (`sapflow_rtp::receive`, `sapflow_rtp::timeline`): media with timestamps stepped forward or back, RTX, strangers, sender reports honest, skewed or arbitrary (NTP zero and the maximum included), other RTCP and clock steps, with or without the start hold. Frames come only after one `Aligned` event and the hold ends on time; each stream's `pts` strictly increases and stays within the timeline's stated bounds of each frame's own arrival time, above and below; every RTCP datagram parses, leads with a receiver report unless reduced-size, stays within its hard cap and reports no negative loss; queued events and pending transport-cc stay bounded; events and datagrams stay within a constant per record plus what elapsed time accounts for |
| `dtls_record` | One datagram through our DTLS record layer (`sapflow_dtls::record`): framing, handshake fragment framing, epoch 1 AES-GCM opening with a fixed key, a seal then open round trip and the replay window; records must add up within the datagram and fragments within their messages |
| `dtls_handshake_messages` | A selector byte, then one body for our ClientHello (with negotiation), Certificate (and the `x509-cert` leaf and its P-256 key), ClientKeyExchange (and the point), CertificateVerify (and the DER signature), Finished or SDP fingerprint parsers, or all of them; anything negotiated must be in the profile |
| `dtls_server` | Our DTLS server (`sapflow_dtls::Server`) in a scripted run against the test client: raw, mutated, dropped, replayed and duplicated datagrams, timers and sealed records, with the cookie exchange (only when built with this crate's `hello-verify` feature, which passes on sapflow-dtls's experimental one; CI runs it both ways), a small MTU, fragmentation, a wrong fingerprint or the OpenSSL interop server by mode. After every step: reassembly within its cap, at most 4 KB sent per input and a fixed bound per run, at most one signature, agreement and verification, a timer only while waiting for flight 5, one `Connected` at most, and equal keys when both sides connect |
| `stun_message` | One STUN message through our codec and ICE-lite agent (`sapflow_whip::stun`, `sapflow_whip::ice`): raw, or attribute bytes wrapped in an honest header, USERNAME, MESSAGE-INTEGRITY and FINGERPRINT so the authenticated paths run; an answer must parse, verify, never exceed the request, and validate its tuple only on success |
| `sdp_offer` | One SDP offer through `sapflow_whip::sdp`: parse within the limits, answer, and parse the answer back; an accepted offer has a stream and one to four fingerprints, and every accepted section is answered `recvonly` and `setup:passive` |
| `rfc4571_frames` | A byte stream through the RFC 4571 decoder, pushed in chunks of the first byte's size; frames stay within the cap, buffering within its bound, and the frames re-encoded equal the stream without empty frames |
| `whip_session` | Our WHIP session (`sapflow_whip::Session`) in a scripted run against the test publisher, with an ID cache of 16 so checks are forgotten and room for 3 validated tuples of the 6 used so tuples are evicted: raw bytes from two tuples, honest checks (several a step) with and without USE-CANDIDATE or ICE-CONTROLLED, the DTLS client's flights dropped, duplicated or mutated, SRTP and SRTCP, replays from the same tuple, and an observer's copies from any of five other tuples of captured checks and of fresh SRTP and SRTCP, ahead of or after their originals; time and close. After every datagram in and every one out: every tuple has been sent at most four times what it sent (STUN responses included); a tuple that never authenticated gets only a STUN error response to the authenticated request it just sent, no larger than it, and nothing for an unauthenticated one; a check re-sent from another tuple while its ID is remembered draws nothing; DTLS and RTCP go only to the send tuple; none is over 1500 bytes; and an evicted tuple had media no fresher than any kept tuple that was neither selected nor sent to (the earlier validated going first on a tie). After every step: at most 64 datagrams, the selected and send tuples are validated, and no timer once ended |
| `whip_router` | Two scripted publishers' sessions in one router (`sapflow_whip::Router`): honest checks with and without USE-CANDIDATE, from the publisher's tuple or the other publisher's, DTLS, audio and video, raw bytes from four strangers, copies of anything sent so far from a stranger or the other publisher's tuple, time and closes. After every datagram in and every one out: every tuple has been sent at most four times what it sent, across both sessions; a stranger that has sent only its own bytes gets nothing; none is over 1500 bytes; feedback to a publisher authenticates with its keys, unless a check or copy for the other publisher's session has come from its tuple (that session may then send its feedback there). After every step: the router's deadline index holds exactly each session's deadline, every owned tuple's owner is live, and a closed session is gone |
| `whip_request` | The WHIP listener's request rules (`whip_request.rs`) over the heads `http_lite.rs` parses: the route and method (404, or 405 with `Allow`), the offer's content type and single `content-length` against 16 KiB (415, 413, 400), CORS only for a configured origin, `X-Forwarded-For` believed only from the trusted proxy and then only its own last entry, and one bearer rule for the token's split and the token `DELETE` repeats. The seed replay test (`whip_request::tests::seeds_hold_the_fuzz_checks`) runs the same checks |
| `whip_tcp_front` | The ICE-TCP listener's view of one connection (`whip_tcp_front.rs`): a mode byte picks a direct connection or PROXY protocol v2 from the trusted proxy (as itself or IPv4-mapped) or from another peer, then the stream is pushed in two different cuts of at most 4096 bytes. Both cuts give the same frames, client address and close; another peer is refused before a byte is read; frames are non-empty and at most 1500 bytes; a direct connection's frames are exactly the RFC 4571 decoder's; behind the proxy, frames come only after a PROXY header, whose canonical source is the client, and LOCAL or a refused header yields none. The seed replay test (`whip_tcp_front::tests::seeds_hold_the_fuzz_checks`) runs the same checks |
| `fmp4_kit_init` | `fmp4_kit::read` initialisation segment parser (`ftyp` + `moov`/`trak`/`mdia`/`stsd`/`avcC`/`hvcC`/`av1C`/`esds`/`dOps` and `mvex`): checks `parse_init` / `parse_init_prefix` agreement, `MAX_TRACKS`, prefix slice re-parse idempotency, and H.264/HEVC/AV1/AAC/Opus codec field accessors |
| `fmp4_kit_fragment` | `fmp4_kit::read` fragment parser (`moof`/`mfhd`/`traf`/`tfhd`/`tfdt`/`trun` + `mdat`): checks `parse_fragment` / `parse_fragment_prefix` agreement, `MAX_TRAFS`, `MAX_TRUNS_PER_TRAF`, bounded `sample_slices`, and prefix re-parse idempotency |
| `mpegts_kit_demux` | `mpegts_kit::Demuxer` plus packet/PSI/PES parsers with arbitrary chunk cuts, `transport_gap()` injections, resource cap enforcement, both `defer_bounded_pes_flush` modes, and clean-close `finish()` |
| `mpegts_kit_mux` | `mpegts_kit` 188-byte packet writers (`write_null_packet`, `write_pat`, `write_pmt`, `write_pcr`, `write_pes_continuation`, `push_pes_continuation`, `write_pes_start`, `push_pes_start`) verified for parse round-trip, `push_pes_*` byte parity, and error immutability |
| `bitstream_kit_h264` | `bitstream_kit::annexb` and `bitstream_kit::h264` parsers (`parse_sps`, `parse_pps`, `write_avcc`, `parse_avcc`, `access_unit`, `avcc_to_annexb`): verifies round-trip bounds, idempotency, and arbitrary Annex-B/AVCC input safety |
| `bitstream_kit_hevc` | `bitstream_kit::hevc` parsers (`parse_vps`, `parse_sps`, `parse_pps`, `write_hvcc`, `parse_hvcc`, `access_unit`, `hvcc_to_annexb`): verifies `hvcC` build/parse round-trips, bounded `st_ref_pic_set` loops, and arbitrary NAL input safety |
| `bitstream_kit_av1` | `bitstream_kit::av1` OBU and `av1C` parsers (`obu_iter`, `parse_sequence_header`, `write_av1c`, `parse_av1c`, `access_unit`): verifies LEB128 bounds, `av1C` round-trips, TD stripping, and arbitrary OBU input safety |
| `bitstream_kit_audio` | `bitstream_kit::aac` and `bitstream_kit::opus` parsers (`parse_adts`, `adts_frames`, `parse_asc`, `write_asc`, `parse_packet`, `parse_opus_head`, `write_opus_head`): verifies ADTS/ASC round-trips, Opus TOC/frame invariants, and arbitrary audio input safety |

The pinned toolchain is newer than the installed nightly, so unlock nightly
features on it for these builds only. Builds share the repository's
`target/`.

`FBUD` inputs opt `ts_ingest`, `flv_ingest` and `muxer_timing` into a shared
fragment budget. The following little-endian u16 is the byte maximum. The
ingest targets then use their ordinary records/chunks and require zero final
charge after dropping ingest. Historical regression inputs keep their original
interpretation. The muxer target instead uses bounded eight-byte operations
for video, init/part response aliases, alias release, interrupt/reconnect and
codec replacement. It checks capacity, exact retained bytes, refusal without
installing a successor epoch, playlist rules and final release.

The three `fragment-budget-*` seeds are generated test inputs. The TS seed
uses a bounded prefix of the documented generated sine fixture
`audio-48k-mono.ts`; the FLV seed contains original structural AAC placeholders,
not a decoder/interoperability claim; the muxer seed contains original frame
placeholders and ownership operations. They contain no camera/microphone media,
private hosts or credentials. Run the usual finite campaigns with task-owned
copies of seeds so mutations never alter the committed inputs.

```bash
cd fuzz
RUSTC_BOOTSTRAP=1 cargo fuzz run -O own_srt_packet -- -max_total_time=300
```

`regressions/<target>/` holds inputs that crashed before a fix; replay one
with `cargo fuzz run -O <target> regressions/<target>/<file>`. The
`own_srt_packet` inputs are datagrams that crashed srt-protocol (removed
2026-10-21), kept as hostile input for ours. The two `rtmp_session` inputs
crashed `rml_rtmp`, which sapflow no longer uses; they stay as seeds.

To seed the RTMP targets: the first byte of an `rtmp_session` input picks
the mode (bit 0) and read size, so `0x40` followed by the fixture replays
the whole session, and `0x41` followed by the fixture from byte 3478 (just
after its publish command) continues after the replayed publish. The
`amf0` corpus can start from the command bodies in the fixture (search for
`02 00 07 connect` and the like).

Runs of the `own_srt_*` targets use `-a` too (overflow checks on), and the
listener target needs room for whole sessions:

```bash
RUSTC_BOOTSTRAP=1 cargo fuzz run -O -a own_srt_listener corpus/own_srt_listener -- -max_len=65536
```

Keep `-max_len=65536` when exercising the mobile publishing targets.
Their budget assertions cover retained media and immediate output; fuzz
runs are separate from sustained network or physical-device qualification.

`seeds/<target>/` contains deliberately valid native samples and original
publishing exchanges so mutation reaches the open state and sample parsers.
These are seed inputs, not historical crashes. CI and the nightly run copy
them into temporary corpora alongside any recorded regressions and retain
overflow checks. New targets still need actual local/CI execution receipts;
their inclusion in the workflow is not a passing fuzz result.

`seeds/small_parsers/` includes synthetic SRT attempt-correlation attributes:
valid and duplicate IDs, uppercase/malformed IDs, and exact/over-512-byte stream
IDs. The production parser's successful results are checked for bounded canonical
attempt IDs by the existing `small_parsers` target. These are regression seeds,
not historical crashes or a claim of completed fuzz-duration qualification.

`seeds/publish_session/` contains original synthetic PUT/revoke JSON, checksummed
empty/prepared/revoked/expired documents, and stateful command sequences. No
credential in these files grants access to a running service. The target feeds
raw bytes to the production parsers and shapes valid JSON to reach semantic
checks. It also starts four prepared rows and interprets up to 64 sixteen-byte
records as provision, refresh, revoke, reserve/commit/release, clock advance or
restore. Eight retained event rows bound memory; sixteen possible paths exercise
capacity refusal. Successful commands must retain monotonic generations,
revisions, connection epochs and terminal fences; restored admission stays
disabled. Mutated snapshots exercise structural rejection. For a finite run:

```bash
RUSTC_BOOTSTRAP=1 cargo fuzz run -O -a publish_session seeds/publish_session -- -runs=0 -max_len=65536
```

Use a temporary copy of these seeds for mutation runs so generated corpus files
do not become source fixtures. Actual local execution and CI remain separate
evidence from the presence of the target and seeds.

The AAC-only seeds use original scalar framing and synthetic sample placeholders;
they are parser/timing inputs, not independently decodable recordings. The two
`ts_ingest/aac-*` seeds are a framing byte followed by the first 150 packets of
the generated sine-wave fixtures documented in
[`tests/fixtures/README.md`](../crates/sapflow-hls/tests/fixtures/README.md).
They contain no camera or microphone recording. `rtmp_session/declared-aac`
adds explicit boolean metadata and AAC tag records after the existing synthetic
publish prefix; `rtmp_client/declared-audio` enables the actual client's cold
declaration before its existing peer fixture.

The three `ts_ingest/terminal-*` seeds contain a chunk byte, generated fixture
PAT/PMT and one original synthetic AAC start packet. They exercise complete
bounded terminal input, a raw stuffed-header overrun and a truncated declared
length. Their AAC payload placeholders establish parser/packaging behaviour,
not PCM playability. They contain no camera or microphone recording.

After the TS/PES resource-limit repair, all five generated `ts_ingest` seeds
replay successfully. A fresh local AddressSanitizer/overflow run completes
13,298 executions over 62 seconds. The focused wire tests separately exercise
the large payload/reservation thresholds and malformed-header accounting;
the small seeds and this finite run do not establish a process-RSS bound,
sustained performance, CI or native-device acceptance.

Historical FLV and video-timing regression formats remain unchanged. The `TRKS`
prefix selects four FLV record kinds: video, audio, legacy audio hint and a
nonempty explicit track set. The `AAC1` timing prefix selects 48 kHz mono or
44.1 kHz stereo, followed by the existing three-byte step/flag records; flags
also exercise interruption and codec changes. Real generated AAC decode,
server playback and native-device acceptance remain separate gates.

The `NREC` prefix in `muxer_timing` exercises the production native recording
timing ledger and the recording-only fMP4 header/fragment helpers. At most 64
32-byte records from at most 4096 bytes select valid generation EOF, mutated
generation facts, matching or conflicting final EOF, duplicate first-head,
reset, rational source conversion, hostile presentation metadata or original
fragment payload preservation. Every successful ledger fold checks the coded
extent; a rejected event must leave metadata unchanged. Known valid commands
reach final EOF and fixed initial/final header layouts without requiring random
mutation to guess an entire valid receipt. The three `native-recording-*` seeds
are original scalar controls, not media or historical crash inputs. Historical
non-prefixed and `AAC1` cases keep their prior paths.

The local recording-header gate compiled this target with AddressSanitizer and
overflow checks, replayed all six timing seeds, and completed 9,047 executions
in 61 seconds without a failure. This finite run does not exercise `sapflow-ffi`'s opaque checkpoint owner identity, native output
drain or actual file durability; the fuzz crate has no FFI dependency. Those
boundaries have separate direct recording tests, and native AAC decoder/seek
and B5 recovery qualification remain separate gates. Pure header snapshots here
only exercise the same covered-frame arithmetic, never stand in for actual
sealed SDK checkpoint receipts. No package/dependency change is required.

The own caller target uses a mode byte and records
`[operation, step_ms, len_hi, len_lo, bytes]`. Without the high mode bit, it
preserves the original plaintext handshake/admission format. With that bit,
it can negotiate AES128/256, select wrong/missing secrets, begin near sequence
wrap and send a bounded warmup through both key slots before mutation. Records
can replay or mutate captured data/KM packets, suppress replies, submit
oversized/stray datagrams, move time backwards or stop. Only setup admits a
connection and derives its key; hostile records cannot repeat PBKDF work.
See the target comments for bit assignments and fixed work/memory bounds.

Use `seeds/own_srt_caller/` for the published ACK and encrypted fixtures. These
are seed inputs, not historical core crashes. ASAN with overflow checks passed
all seven seeds and 20,980 executions over 61 seconds locally; this is not the
20-minute M6 gate or physical-network acceptance. To replay the seeds:

```bash
RUSTC_BOOTSTRAP=1 cargo fuzz run -O -a own_srt_caller seeds/own_srt_caller -- -runs=0 -max_len=65536
```

To seed `own_srt_listener`: each record is `[control, step in ms, len_hi,
len_lo, datagram]`, control 0 for the first peer with cookie and socket id
rewriting on. The caller's datagrams of
`crates/sapflow-srt/tests/fixtures/*.trace` (records `[u32 microseconds,
u16 length, datagram]`) convert directly; `own_srt_packet` can start from
the same datagrams one per file.

`seeds/own_srt_app_keys/` holds two sessions of our own `Caller`, AES-128
and AES-256, keyed with the target's passphrase, in the same record format,
so mutation starts from a check that passes and encrypted data on an open
connection; the `-optional` copies differ only in the first record's peer
bits (3), which select the second mode. `cargo test -p sapflow-srt --test app_keys` replays them and
fails if either stops reaching a successful check; `-- --ignored
write_fuzz_seeds` records them again, with fresh keys.

To recapture the SRT session seed: run sapflow on 127.0.0.1:8890, proxy a
`srt-live-transmit` publish through a UDP relay that writes each client
datagram as `[0, step, len_hi, len_lo, bytes]`, and save the result as
`regressions/own_srt_listener/real-session` (recorded for the srt-protocol
listener target, removed 2026-10-21; the format is the same).

`seeds/signet_auth/` contains generated-only fixed login fields, a synthetic
client credential and escaped duplicate keys. The target never creates a native
worker or connects to a relay. Use `-max_len=16384` for this cold-auth parser.

Native recording follow-on SOURCE CANDIDATE: four generated `native-final-duration-*` NREC seeds exercise container final-duration acceptance/refusal and unchanged original entries/payloads. The target also reads completed-generation coverage without mutation. Actual FFI lookbehind ownership/byte budgets are direct unit-test scope, not modelled as fuzzed runtime ownership. No new replay/sanitizer run has been claimed until this source is compiled and executed.


### RTP, RTCP and SRTP (`sapflow-rtp`)

The seven `sapflow-rtp` targets call the entry functions in
`crates/sapflow-rtp/src/fuzzing.rs` and `fuzzing/media.rs` (behind the
crate's `testing` feature),
and a unit test there replays every file in their `seeds/` directories
through the same functions, so the seeds are regressions wherever
cargo-fuzz is not installed (`cargo test -p sapflow-rtp`). That test also
requires every SRTP and SRTCP seed to get at least one packet past
authentication, so fuzzing starts beyond the tag check. The mode byte and
record format are described at the top of `fuzzing.rs`.

Seed provenance: the `ffmpeg-*` RTP and RTCP seeds are packets FFmpeg 8.1.2
sent, run as a black box by `crates/sapflow-rtp/tests/capture_ffmpeg.py` on
generated sources (`testsrc2` with libx264, a sine tone with libopus). The
`built-*` seeds come from our builders, for shapes FFmpeg does not send
(extensions, CSRCs, padding, feedback). The SRTP and SRTCP seeds are those
packets protected with our code under the fixed, public test keys in
`fuzzing.rs`. None contains camera or microphone media. To regenerate after
a fresh capture:

```bash
python3 crates/sapflow-rtp/tests/capture_ffmpeg.py <scratch dir>
SAPFLOW_RTP_CAPTURE=<scratch dir> cargo test -p sapflow-rtp --lib -- --ignored write_seeds
```

The media targets' seeds (`h264_depacketise`, `opus_depacketise`,
`reorder_nack`) are made from the committed A1.2 fixtures
(`crates/sapflow-rtp/tests/fixtures/README.md`) and builder shapes:
FFmpeg's H.264 whole, with losses and under small limits; hand-built STAP-A,
FU-A and refused types; FFmpeg's Opus with DTX gaps, a loss and a jump;
packets of every Opus code; and the two captures interleaved with drops,
RTX answers, reordering, a duplicate, clock steps and a stranger. The seed
test requires each to produce output (an access unit, a frame, feedback or
a valid packet). To regenerate:
`cargo test -p sapflow-rtp --lib -- --ignored write_media_seeds`.

The feedback targets' seeds (`rr_stats`, `twcc_feedback`, `sr_timeline`)
are made from the same fixtures: the H.264 capture's sequence numbers with
drops, copies, a probe and a restart, and the Opus capture with jitter; the
two captures interleaved as one transport with losses, reordering, a copy,
a long pause and a far jump; and the captures on one clock with honest
sender reports, skewed ones, none (under small bounds), hostile ones, and
video only over RTX. Each is within 256 records, so every record is read.
The seed test requires each to report, give feedback or make frames, and
each `sr_timeline` seed to align as its name says. To regenerate:
`cargo test -p sapflow-rtp --lib -- --ignored write_feedback_seeds`.
`mutation_smoke`, also ignored, runs mutated seeds through the three
targets (`SAPFLOW_FUZZ_SMOKE` inputs per target, `SAPFLOW_FUZZ_SEED`); it is
not coverage-guided and does not replace a cargo-fuzz run.

### DTLS (`sapflow-dtls`)

The three `sapflow-dtls` targets call the entry functions in
`crates/sapflow-dtls/src/fuzzing.rs` (behind the crate's `testing` feature),
and a unit test there replays every seed through the same functions
(`cargo test -p sapflow-dtls`). It requires every record seed to frame a
record, every message seed to be accepted by a parser, and every server seed
to reach its stage: past the hello for `w0-*` and `mismatch`, a completed
handshake on both sides for `connect-*`, and a completed server handshake
for `openssl-gcm`. A fixed-seed mutation pass over all the seeds runs with
the same tests; it is not coverage-guided and does not replace these
targets.

Seed provenance: the `w0-*` seeds are the ClientHello captures in
`fixtures/whip/w0/` (Chrome, Safari on macOS and iOS, Vanadium, OBS and
FFmpeg). The `openssl-*` seeds are datagrams from the black-box OpenSSL runs
in `crates/sapflow-dtls/tests/fixtures/openssl/`; `openssl-gcm` replays
OpenSSL's flights into the seeded interop server, which completes the
handshake. The `connect-*` and `mismatch` seeds script handshakes with the
test client. None contains media or real addresses. To regenerate:
`cargo test -p sapflow-dtls --lib -- --ignored write_seeds`.

No local cargo-fuzz run of these targets has been made; CI's 60 s per
target and the nightly run are their first fuzzing. After merge, a longer
campaign for them can be dispatched on GitHub's runners with
`fuzz-nightly.yml` (see the top of this file). The `built-lying-timestamps`
seeds are the review's Opus fill amplification case (tiny packets each 2 s
of timestamp apart, arriving together), on which both volume checks fail
without the arrival-time bound.

Still pending for the W1 gate A1.3 in `docs/whip-ingest.md`:

- **The coverage report** showing each target, the media ones included,
  reaches its parser past the length checks. It needs cargo-fuzz and a nightly toolchain, which are not
  installed on the build hosts used for W1a; CI's fuzz job does not produce
  one. Until it exists, the only evidence of depth is the seed test above
  (every SRTP and SRTCP seed authenticates at least once).
- **Seeds from the W0 browser captures.** The seeds here come from FFmpeg
  and our builders. The W0 fixtures (`fixtures/whip/w0/`) hold offers,
  ClientHellos and run summaries but no RTP or SRTP: no DTLS server existed
  to finish a handshake, so no browser sent media. Browser seeds follow once
  W2's DTLS completes a handshake and can record the exported keys.

### Portable recording checkpoints

`recording_checkpoint` exercises the shared bounded native-recording snapshot
parser, canonical roundtrip, metadata hash, media scalar semantics and exact
successor rules. It does not parse media atoms, touch files, validate a live FFI
handle, measure decoder output or certify write/fsync/recovery ownership.
Scalar-only seeds have no camera or private media provenance.

The V1 envelope is545..66080bytes with an opaque1..65536byte header. Existing
CI/nightly discover this target automatically. Their65536byte raw mutation
limit is retained: structured arms also build and mutate the full66080byte
valid envelope internally; direct unit controls exercise all size boundaries.
Local finite runs may select `-max_len=66081` to include oversized raw inputs.
Use the worktree target and the normal ASan/overflow flags; never set a fresh
CARGO_TARGET_DIR. Candidate source preparation is not a compiled/replayed or
fuzzed result. Record actual gates before claiming those outcomes.

The same `recording_checkpoint` target also exercises the separately typed
`recording_programme_checkpoint` SFCP0002 decoder and canonical encoder. It keeps
every V1 arm and adds structured V2 unknown-tail prefixes, complete submitted
window geometry, exact successors/terminal rejection and checksum-valid field
mutations. Source/coded/movie origins and queued input components remain scalar
claims, not native or storage proof. Both codecs reject the other version; V1
reserved bytes and wire semantics are unchanged. The V2 maximum remains66,080
bytes and structured arms reach it without changing the existing CI raw-input
cap or adding a target/dependency.

### Generated native recorder segment-file parser (JVM)

The qualification-only Android debug parser has a dependency-free Jazzer entry
`dev.forgesworn.sapflow.broadcaster.NativeAacRecorderFileAdmissionFuzz.fuzzerTestOneInput(byte[])`
in `app/src/testDebug/.../NativeAacRecorderFileAdmissionTest.kt`. Compile it with
the real debug parser and the existing JUnit test classpath; no Jazzer API import
is required. The target bounds input at 65,536 bytes, preserves the supplied
bytes and catches only expected `IllegalArgumentException` refusals. Seed with
the synthetic short/long fragment layout used by its ten JUnit controls; do not
use camera or private source identities. A coverage-guided campaign and replay
are pending. Parser/host checks do not qualify native codecs or presentation.

### TV complete-fragment playlists and channel rendezvous (JavaScript)

`node fuzz/tv_playlist_fuzz.mjs 20000` exercises the bounded Sapflow-only master
and media parsers used by the MIT browser engine and receiver mirror.
`node fuzz/tv_swarm_fuzz.mjs 20000` mutates JSON event/filter inputs to the
single-channel signalling validators after building the pinned sidecar with
`python3 tools/tv-relayswarm/fetch.py && node tools/tv-relayswarm/build.mjs`.
Both are finite deterministic mutation gates, not coverage-guided campaigns.
CI's smoke job runs them alongside the private preview policy mutation gate.

### `fmp4-kit` demux parser (`fmp4_kit_init` and `fmp4_kit_fragment`)

`seeds/fmp4_kit_init/` (10 files, 12 B to 1.3 KiB) and
`seeds/fmp4_kit_fragment/` (10 files, 116 B to 26 KiB) are generated solely from
Sapflow's synthetic builders and FFmpeg `lavfi` (`testsrc2` and `sine`)
fMP4 outputs, plus structural edge cases (`free`/`skip`/`styp`/`sidx` prefixes,
deep nesting, 64-bit `size = 1` headers, negative offsets, truncation). No
camera or microphone media is present. Regenerate with
`cargo test -p sapflow-hls --lib -- --ignored write_fmp4_read_fuzz_seeds`;
`fmp4_read_tests::replays_committed_fmp4_kit_fuzz_seeds` replays all seeds and
`regressions/fmp4_kit_init/dops-zero-channels` in default workspace tests.

Local AddressSanitizer + overflow campaigns (`RUSTC_BOOTSTRAP=1 cargo fuzz build -O -a`,
run against temporary corpus copies with `-max_total_time=1200 -max_len=65536`)
on `fmp4-kit` `e5e06a3`:

- `fmp4_kit_init`: `103,995,662` executions in `1,201` s (`86,590` exec/s, `cov: 870`, `ft: 2658`, peak RSS `640` MiB), `0` crashes, `0` leaks, `0` timeouts.
- `fmp4_kit_fragment`: `121,531,757` executions in `1,201` s (`101,192` exec/s, `cov: 443`, `ft: 1371`, peak RSS `439` MiB), `0` crashes, `0` leaks, `0` timeouts.

### `mpegts-kit` demuxer and packet writers (`mpegts_kit_demux` and `mpegts_kit_mux`)

`seeds/mpegts_kit_demux/` (2 files, `2,257` B and `3,761` B prefixes derived from
Sapflow's generated `testsrc` and AAC gap fixtures) and `seeds/mpegts_kit_mux/`
(6 files, `40` B each exercising modes 0..=5 across null, PAT, PMT, PCR,
continuation and PES-start writers) contain zero camera or microphone media.

Local AddressSanitizer + overflow campaigns (`RUSTC_BOOTSTRAP=1 cargo fuzz run -O -a`,
run against temporary corpus copies):

- `mpegts_kit_demux` (`mpegts-kit` `474deb3`, `-max_total_time=1200 -max_len=16384`):
  `10,597,260` executions in `1,201` s (`8,823` exec/s, `cov: 678`, `ft: 3832`, peak RSS `535` MiB), `0` crashes, `0` leaks, `0` timeouts.
- `ts_ingest` (`mpegts-kit` `474deb3`, `-max_total_time=60 -max_len=16384`):
  `20,711` executions in `61` s (`339` exec/s, `cov: 1925`, `ft: 7341`, peak RSS `419` MiB), `0` crashes, `0` leaks, `0` timeouts.
- `mpegts_kit_mux` (`mpegts-kit` `6f5ec15`, `-max_total_time=1200 -max_len=4096`):
  `110,273,227` executions in `1,201` s (`91,817` exec/s, `cov: 523`, `ft: 665`, peak RSS `198` MiB), `0` crashes, `0` leaks, `0` timeouts.

### Milestone 5 Enhanced RTMP and MPEG-TS ingest (`flv_ingest`, `ts_ingest`, `rtmp_session`)

Seeded with temporary synthetic Enhanced RTMP (`fourCcList`, `hvc1`+`mp4a`,
`av01`+`Opus`) and MPEG-TS (`HEVC`+`AAC`, `H.264`+`Opus`) inputs alongside all
existing seeds and historical regression inputs.

Local AddressSanitizer + overflow campaigns (`RUSTC_BOOTSTRAP=1 cargo fuzz build -O -a`,
run concurrently with `-max_total_time=1200 -max_len=65536` against temporary
seed copies on `db6fb52` + M5 changes):

- `flv_ingest`: `1,530,872` executions in `1,201` s (`1,274` exec/s, `cov: 6420`, `ft: 21005`, peak RSS `453` MiB), `0` crashes, `0` leaks, `0` timeouts.
- `ts_ingest`: `129,510` executions in `1,201` s (`107` exec/s, `cov: 2837`, `ft: 10614`, peak RSS `464` MiB), `0` crashes, `0` leaks, `0` timeouts.
- `rtmp_session`: `3,358,174` executions in `1,201` s (`2,796` exec/s, `cov: 3225`, `ft: 12518`, peak RSS `511` MiB), `0` crashes, `0` leaks, `0` timeouts.

### Hardware transcoding boundary (`transcode_config`)

`seeds/transcode_config/` holds four synthetic scalar/configuration seeds
(`h264_valid_wire`, `h264_avcc_raw`, `truncated_header`, `oversized_count`) with
zero camera or private media provenance.
`transcode_tests::replays_committed_transcode_config_fuzz_seeds` replays them in
default workspace tests.

Local AddressSanitizer + overflow campaign (`RUSTC_BOOTSTRAP=1 cargo fuzz run -O -a transcode_config`,
against a temporary seed copy with `-max_total_time=60 -max_len=4096`):

- `transcode_config`: `74,448` executions in `61` s (`1,220` exec/s, `cov: 1462`, `ft: 1881`, peak RSS `519` MiB), `0` crashes, `0` leaks, `0` timeouts.
