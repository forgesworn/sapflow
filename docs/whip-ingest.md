# WHIP ingest (design)

Status: design, 10 November 2026, updated 12 November 2026. The WHIP
libraries `sapflow-rtp`, `sapflow-dtls` and `sapflow-whip` are built and
wired into the server (W1 to W3), but WHIP stays off unless
`SAPFLOW_WHIP_ADDR` is set. It does not face the internet before the gates
in [Delivery and gates](#delivery-and-gates) pass. On 29 December 2026 the
open ones include publishing from physical phones (A4.3) and TCP 443 against a
public address (A0.3).

WHIP (RFC 9725) lets a publisher send live media over WebRTC after a single
HTTP exchange. A browser can publish with no app installed, and OBS 30 and
later has a WHIP output. Sapflow would accept WHIP as a third way in, next to
SRT and RTMP, and serve the same Low-Latency HLS, recording and callbacks.

Why it is worth having:

- **No app on the phone.** A broadcaster opens a page, allows the camera and
  microphone and goes live. Camera, encoder and network handling are the
  browser's.
- **Networks that block non-web ports.** RTMP on 1935 and SRT on 8890 are
  often blocked on public Wi-Fi. WHIP signalling is HTTPS. The media uses one
  fixed UDP port or, where clients support it, TCP 443 (see
  [Connectivity](#connectivity); client support is checked in A0.3).
- **A shorter ingest wait, expected.** The receiver waits a short bounded
  time for lost packets instead of SRT's latency window or RTMP's TCP
  buffering. W4 measures the effect. Viewers still watch LL-HLS, so most of
  the delay a viewer sees is unchanged (see [Delay budget](#delay-budget)).

## Decision and how it fits the goals

On 10 November 2026 the user decided that sapflow carries its own WHIP
implementation under MIT, written as sans-IO crates like `sapflow-srt` and
`sapflow-rtmp`, instead of adopting an existing WebRTC stack or running a
separate gateway.

This departs from two lines in [GOALS.md](../GOALS.md), which this design
amends:

- "No RTSP, WebRTC, ..." becomes "WebRTC only as receive-only WHIP ingest".
- "Do not hand-roll hostile-input parsers without a reason": for SRT and RTMP
  the reason was that no maintained Rust choice existed. Maintained Rust
  WebRTC stacks do exist. The reasons here are different:
  - **Shape.** Sapflow's protocol code has no sockets, threads or clocks of its
    own, so the same crates run in the server, in tests driven packet by
    packet and, later, in the phone SDK. Our own crates keep that shape and
    plug straight into Sapflow's existing ingest types, resource limits and
    loss reporting.
  - **Narrow scope.** Receive-only, ICE-lite, one DTLS profile, two codecs.
    That is a small fraction of a general WebRTC stack, and everything outside
    it is refused at the door.
  - **No C or system crypto in the server.** The server today uses only
    RustCrypto primitives and denies `unsafe`. The design keeps both.
  - **Measured performance.** As with SRT, our own receiver can be profiled and
    tuned against references instead of carried as a black box.

The conditions that came with SRT and RTMP apply, and are gates here:

- **Clean room.** Written from the RFCs and wire observation only. Never read
  or copy the source of another WebRTC, DTLS or SRTP implementation (for
  example str0m, webrtc-rs, Pion, libwebrtc, libdatachannel or OpenSSL). Run
  them only as black boxes.
- **Maintained crates where parsing is not the protocol.** Cryptographic
  primitives and X.509/DER parsing stay third-party. H.264 bitstream parsing
  is our own [bitstream-kit](bitstream-kit.md), which has its own fuzz target
  and is tested against `h264-reader`. [fmp4-kit](fmp4-kit.md) writes the MP4
  boxes.
- **A fuzz target for everything we parse**, before it faces the internet.
- **Differential tests against references**, run as black boxes (see W1 to W4).
- **An independent review of the DTLS and SRTP code**, by someone other than
  its author, before WHIP is enabled on a public deployment.

## Scope

In scope for the first version:

- Publish only (receive-only): one WHIP session feeds one stream path.
- ICE-lite (RFC 8445 section 2.5) with STUN (RFC 8489) and consent freshness
  (RFC 7675).
- One UDP port for every session, plus passive ICE-TCP candidates (RFC 6544,
  framed per RFC 4571) for a TCP listener that a front proxy can reach.
- DTLS 1.2 (RFC 6347) as the server only, in one cipher profile (see
  [The browser profile](#the-browser-profile)), with DTLS-SRTP key export
  (RFC 5764, RFC 5705).
- SRTP and SRTCP (RFC 3711) with AES-128-CM-HMAC-SHA1-80 and AEAD-AES-128-GCM
  (RFC 7714).
- RTP and RTCP (RFC 3550, RFC 4585): NACK with RTX (RFC 4588), PLI and FIR
  (RFC 5104), sender reports for timing, and transport-wide congestion control
  feedback if W0 shows it is needed (see [Congestion feedback](#congestion-feedback)).
- H.264 video (RFC 6184, packetisation mode 1) and Opus audio (RFC 7587).
  Video-and-audio, audio-only and video-only sessions, declared by the offer.
- WHIP `POST`, `DELETE` and `OPTIONS`.

Out of scope for the first version, and refused rather than half-supported:

- Playback over WebRTC (WHEP), simulcast, data channels.
- VP8, VP9, AV1, HEVC; any audio codec other than Opus.
- Trickle ICE and ICE restart: `PATCH` answers 405. A client that loses its
  path publishes again with a new `POST` (see [Reconnects](#reconnects)).
- TURN, full ICE, being the DTLS client, DTLS 1.3, RSA certificates.
- Transcoding. Sapflow packages what it receives.

## Architecture

```
publisher (browser, OBS)
  |  HTTPS POST offer / DELETE      front proxy (TLS)      SAPFLOW_WHIP_ADDR
  +-------------------------------->  ------------------>  signalling
  |                                                          | publish-auth (existing)
  |  UDP: STUN, DTLS, SRTP on one port                       v
  +---------------------------------------------------->  UDP owner task
  |  TCP 443: RFC 4571 frames                                |
  +--------------->  front proxy (layer 4) ------------>  TCP listener
                                                             |
                     session (sans-IO): ICE-lite -> DTLS -> SRTP -> RTP
                                                             |
                     depacketise -> EsIngest -> Muxer -> LL-HLS, recording
```

### Crates

| Crate | Holds | New or changed |
|---|---|---|
| `sapflow-rtp` | RTP and RTCP parsing and building, SRTP/SRTCP, H.264 and Opus depacketisers, RTX unwrapping, the reorder buffer, NACK, PLI/FIR and feedback generation, sender-report timing | New, sans-IO |
| `sapflow-dtls` | DTLS 1.2 server in the browser profile: records, handshake, retransmission, DTLS-SRTP key export, certificate fingerprints | New, sans-IO |
| `sapflow-whip` | ICE-lite and STUN, SDP offer parsing and answer building, the session that composes ICE, DTLS, SRTP and RTP, and the WHIP resource rules | New, sans-IO |
| `sapflow-hls` | An Opus audio track beside AAC (see [Opus](#opus)) | Changed |
| `sapflow-server` (package and binary `sapflow`) | `whip.rs`: signalling listener, UDP owner task; `whip_tcp.rs`: the ICE-TCP listener; wiring into `Publication` and `EsIngest`. `Protocol` in `publish_auth.rs` gains `Webrtc` | Changed |

`sapflow-core` is not expected to change: a WHIP request fills the existing
`PublishRequest` (path, user, password).

Crate names are checked against crates.io before any publication, as in
[crates-io-plan.md](crates-io-plan.md). Nothing here changes which crates are
published.

STUN is small, and Spry has a STUN codec, but Spry is not published. So
`sapflow-whip` carries the subset it needs (Binding requests and responses,
USERNAME, MESSAGE-INTEGRITY, FINGERPRINT, XOR-MAPPED-ADDRESS, PRIORITY,
USE-CANDIDATE, ICE-CONTROLLING) and is tested with the RFC 5769 vectors. If
Spry's codec is later published as its own crate, switching to it is a
separate decision.

The sans-IO crates build for `wasm32` like the rest of the core. No WebAssembly
build is planned, because a browser publishes through its own WebRTC.

### Cryptographic primitives

The server today uses RustCrypto (`aes`, `ctr`, `sha1`, `sha2`, `hmac`).
`ring` and `rustls` appear in the workspace lockfile only through
`sapflow-bench` and `sapflow-signet-ffi`, not the server. The design adds
RustCrypto crates for the new primitives:

| Need | Crate |
|---|---|
| ECDHE and ECDSA on P-256 | `p256` with `ecdsa` |
| AES-128-GCM (DTLS records, SRTP GCM) | `aes-gcm` |
| AES-128 counter mode and HMAC-SHA1 (SRTP CM) | `aes`, `ctr`, `hmac`, `sha1` (already used) |
| PRF, transcript hashes, fingerprints | `sha2`, `hmac` (already used) |
| Peer certificate parsing | `x509-cert` and `der` |
| Our self-signed certificate | Hand-encoded DER, signed with `p256` |
| Randomness | `getrandom` (already used) |

`ring` is the measured alternative if W4 shows AES-GCM or ECDSA cost matters.
Adopting it would add C and assembly to the server build, so it needs its own
decision.

## The browser profile

"The browser profile" means exactly what the target publishers offer, captured
from them in W0 and kept as fixtures, not recalled. The targets are Chrome on
desktop and Android, Safari on iOS and macOS, Firefox, and OBS's WHIP output.
Desktop Chrome 157 is captured
([evidence](whip-evidence/w0-chrome-desktop-2026-11-10.md), fixtures in
`fixtures/whip/w0/`). Safari on macOS and iOS, OBS, FFmpeg and Vanadium
(Chrome on Android) are captured too. Firefox's offer is captured but its
ClientHello is not.

What Chrome 157 sends:

- **A 1413-byte ClientHello in two handshake fragments**, in two datagrams of
  1200 and 263 bytes.
- **DTLS 1.3 and 1.2** in `supported_versions`, with a 1258-byte `key_share`.
- **Groups:** `X25519MLKEM768` first, then `x25519`, `secp256r1` and
  `secp384r1`.
- **14 cipher suites**, including `TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256`.
- **Signatures:** `ecdsa_secp256r1_sha256` first.
- **Extensions:** the extended master secret, `renegotiation_info`, and
  `use_srtp` with `SRTP_AES128_CM_HMAC_SHA1_80`, `SRTP_AEAD_AES_256_GCM` and
  `SRTP_AEAD_AES_128_GCM`, in that order.
- **Record version** `0xfeff` on the first flight.

What Sapflow does with it:

- **Reassembles handshake fragments** from the first message, within the
  handshake caps. A single-datagram ClientHello is not assumed.
- **Answers DTLS 1.2** to a ClientHello that also offers 1.3, as a 1.2 server
  does. It ignores `supported_versions` and `key_share`, and sends no TLS 1.3
  downgrade marker in its random.
- **Uses `TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256`** with P-256 key exchange
  (RFC 5289, RFC 8422), `ecdsa_secp256r1_sha256` signatures and the extended
  master secret (RFC 7627).
- **Picks `SRTP_AEAD_AES_128_GCM`** when the client lists it, and otherwise
  `SRTP_AES128_CM_HMAC_SHA1_80`. RFC 5764 lets the server choose from the
  client's list. `SRTP_AEAD_AES_256_GCM` is not in v1.
- **Refuses a non-empty `srtp_mki`** in the client's `use_srtp` extension.
  `sapflow-rtp` has no MKI support, so a peer that expects MKI fails at the
  handshake rather than on its first SRTP packet.

OBS 32.0.4 ([evidence](whip-evidence/w0-firefox-safari-obs-2026-11-10.md))
sends a 342-byte, single-datagram ClientHello. It differs from Chrome's in
these ways:

- DTLS 1.2 only.
- `use_srtp` offers only `SRTP_AES128_CM_HMAC_SHA1_80`.
- `ecdsa_secp256r1_sha256` is fifth of six signature algorithms.
- No `renegotiation_info` extension, only the
  `TLS_EMPTY_RENEGOTIATION_INFO_SCSV` value. Sapflow treats either as the
  RFC 5746 signal.

Firefox 160's offer is captured. Its ClientHello is not yet, because no ICE
check reached the test endpoint from the test host (see the evidence).

Safari 26.6 on macOS and Safari on iOS 27 send small single-datagram
ClientHellos: 153 and 216 bytes. Both are DTLS 1.2 only, with no hybrid
group. Safari on macOS lists the same `use_srtp` profiles as Chrome. Both
offer H.264 High (`640c1f`) first, and the iOS offer has no Baseline. Both
list video before audio, and their Opus offer has no `stereo=1`, which the
answer adds.

The FFmpeg 8.1 WHIP muxer, used only as a reference client, offers
`a=setup:passive` by default. Sapflow refuses that. With
`-whip_flags dtls_active` it offers `active` and fits.

For every target:

- A peer certificate with a P-256 key, accepted only if its SHA-256 matches
  the offer's `a=fingerprint` (RFC 8122). Certificate dates and issuers are
  not checked, as in WebRTC generally.
- Sapflow answers `a=setup:passive` (RFC 8842), as RFC 9725's example does,
  and acts as the DTLS server. RFC 9725 has clients offer `actpass`, or
  `active` if they implement only the DTLS client role. An offer that can only
  be `passive` is refused.
- One BUNDLE group (RFC 9143) with `rtcp-mux`; `a=ice-lite`, `a=recvonly`.

An offer that does not fit is refused at `POST` with a plain reason (see
[Signalling](#signalling)), never accepted and then failed silently. If a
target's capture does not fit this profile, the profile changes in this
document before W2 starts.

A browser can stop offering DTLS 1.2. Chrome 157 already offers 1.3 first. The
record layer and handshake code are kept separate so that adding DTLS 1.3
later does not mean rewriting SRTP key handling. W0 records which DTLS
versions each target offers. DTLS 1.3 support is a tracked risk, not v1
scope.

What `sapflow-dtls` does with the captures (W2, 11 November 2026):

- Each captured ClientHello gets a correct first flight: Chrome, Safari on
  macOS (both over UDP and TCP), Safari on iOS, Vanadium and OBS. So does
  FFmpeg with `dtls_active`. Chrome, Safari and Vanadium get
  `SRTP_AEAD_AES_128_GCM`; OBS and FFmpeg get `SRTP_AES128_CM_HMAC_SHA1_80`.
- OBS's SCSV-only hello is accepted.
- The hellos that offer DTLS 1.3 (Chrome, Vanadium, Safari on iOS) are
  answered with 1.2.
- Not yet covered: Firefox's ClientHello, which is still not captured.
  A browser's second flight was first covered in W3a: Chrome 157 completed
  the handshake with `sapflow-whip` on loopback (see W3a below).

## SDP answer and stream matching

The offer is accepted only if it has:

- one BUNDLE group covering every accepted media section. Other group
  semantics, such as OBS's `a=group:LS`, are ignored;
- `a=mid` on each section, `a=rtcp-mux`, `a=ice-ufrag` and `a=ice-pwd`, and
  a `sha-256` fingerprint;
- `a=setup:actpass` or `a=setup:active`;
- no `a=ice-lite` of its own, because two lite agents cannot connect.

Parsing rules:

- **Session level or per section.** ICE credentials, the fingerprint, the
  setup role and the direction may be given at session level, as OBS and
  Firefox do, or per section. A section's own value wins (RFC 8866).
- **Extension directions.** `a=extmap` lines may carry a direction suffix
  (`a=extmap:<id>/<direction>`), as Firefox's do.
- **No candidates needed.** An offer may carry no candidates at all, as
  OBS's does. Sapflow needs none (see [Connectivity](#connectivity)).

The answer is built as follows:

- **Sections.** At most one video and one audio section, each `sendonly` or
  `sendrecv`, is accepted and answered `recvonly`. Every other section (a
  second video, a data channel) is answered with port 0. An offer with
  neither video nor audio is refused.
- **Video payload.** The first H.264 payload type, in offer order, with
  `packetization-mode=1` and a `profile-level-id` whose profile is
  Constrained Baseline, Baseline, Main or High. The answer repeats that
  payload's `fmtp` line. The RTX payload whose `apt` names it is accepted.
  Every other video payload is left out.
- **Video feedback.** `nack`, `nack pli` and `ccm fir`, plus `transport-cc`
  if A0.4 puts it in v1.
- **Audio payload.** `opus/48000/2`, answered with `stereo=1`,
  `maxaveragebitrate` set from configuration (music needs more than a
  browser's speech default) and `usedtx=0`. Chrome 157 honours `stereo=1`
  (it sends mono without it) and `maxaveragebitrate`. DTX is off by default,
  so `usedtx=0` only states it. The other targets are pending (A0.7).
- **Header extensions.** Only `urn:ietf:params:rtp-hdrext:sdes:mid` is
  accepted, plus the transport-wide sequence number if `transport-cc` is
  used. Video orientation (`urn:3gpp:video-orientation`) is deliberately not
  accepted, because Sapflow has no way to carry a per-frame rotation into
  LL-HLS. A phone is then expected to rotate the pixels itself; A0.8 checks
  what each phone target does. Unknown extensions in received packets are skipped.
- **ICE and DTLS.** `a=ice-lite`, our credentials, the configured candidates,
  `a=setup:passive` and our fingerprint.

Packets are matched to sections:

- **By SSRC.** The offer's `a=ssrc` lines and its `ssrc-group:FID` lines pair
  each media SSRC with its RTX SSRC.
- **By MID.** When the offer names no SSRC, the MID header extension on the
  first packets maps SSRCs to sections.
- **By payload type**, which is unique per section under BUNDLE, as a last
  resort.

A packet that matches none is dropped and counted.

## Signalling

### Where WHIP HTTP ends

Two designs were compared:

- **A. A WHIP listener in sapflow** (`SAPFLOW_WHIP_ADDR`), plain HTTP behind
  a TLS front proxy, separate from the viewer loop and the control API.
  Admission uses the existing publish-auth callback.
- **B. The app ends WHIP HTTP** and asks sapflow for a session over the
  loopback control API, as [scoped publish sessions](scoped-publish-sessions.md)
  do for SRT.

Recommended: **A**. It gives any sapflow deployment a standard WHIP endpoint
that OBS and a browser can use directly, reuses the publish-auth contract an
app already serves, and leaves the viewer loop unchanged. B stays possible
later for deployments that want the app in the signalling path.

The viewer loop stays as it is: `GET`, `HEAD` and `OPTIONS`, no request
bodies, no control routes. WHIP gets its own listener because it needs request
bodies.

### Resources

| Request | Answer |
|---|---|
| `POST /whip/live/<eventId>` with `Content-Type: application/sdp`, `Authorization: Bearer <token>` | `201 Created`, `Content-Type: application/sdp`, the answer, and `Location: /whip/session/<id>` |
| `DELETE /whip/session/<id>` with the same token | `200 OK`; the publisher has left, handled as an encoder leaving is today (see [Reconnects](#reconnects)) |
| `OPTIONS` on either | CORS preflight for configured origins; `Accept-Post: application/sdp` |
| `PATCH /whip/session/<id>` | `405 Method Not Allowed` with `Allow: DELETE, OPTIONS`: no trickle ICE or ICE restart in v1 |

- `<id>` is 128 random bits. It is not a credential on its own: `DELETE` also
  needs the token, which RFC 9725 has clients send on every request.
- RFC 9725 makes trickle ICE and ICE restart optional. Its ICE sections (4.3
  and 4.3.1) require 422 only for a session that supports one of the two,
  and name no status for a session that supports neither. 405 is HTTP's
  answer for an unsupported method.
- `Location` is an absolute URL built from `SAPFLOW_WHIP_PUBLIC_URL`, the
  public base URL the front proxy serves. RFC 9725's examples use absolute
  URLs, and a client may not resolve a relative one.
- CORS, for configured origins only:
  - allowed methods `POST`, `DELETE` and `OPTIONS`;
  - allowed headers `Authorization` and `Content-Type`;
  - exposed header `Location`.

  Any other origin gets no CORS headers.
- The offer is at most 16 KiB. The head and the offer must both be in
  within 5 s of the connection; a request still arriving then gets `408`
  (W3c part 2b).
- Refusals, each with a short plain-text reason:
  - `415`: the content type is missing or not `application/sdp`.
  - `400`: the SDP does not parse.
  - `401`: no token, or the app answered 401.
  - `403`: the app answered 403.
  - `409`: the path is live with another publisher, is not held for a
    reconnect, and is not a stalled WHIP session (see [Reconnects](#reconnects)).
  - `422`: a well-formed offer outside the profile, for example no H.264.
  - `429`: throttled. The failed-attempt throttle (10 failed attempts a
    minute per address) is checked straight after the head, before the
    offer is read, parsed or answered (W3c part 2b).
  - `503`: the app did not answer usably, or a resource cap is reached:
    among them, 8 sessions not yet connected in all, or 4 from the
    publisher's address (W3c part 2b).
- A session that has not completed ICE and DTLS within 10 s of its `201` is
  removed. It never accepted media, so its path is simply released: no
  callback is sent and nothing is held (see [Reconnects](#reconnects)).

### Admission

Admission reuses the [publish authorisation](v4v-contract.md#publish-authorisation)
contract unchanged in shape:

```
{"user":"","password":"<bearer token>","ip":"<publisher address>","action":"publish",
 "path":"live/<eventId>","protocol":"webrtc","id":null,"query":""}
```

- `protocol` is `webrtc`, the name mediamtx uses for WHIP, so one app
  endpoint still serves both media servers. The
  [v4v contract](v4v-contract.md#publish-authorisation) lists `srt` or `rtmp`
  today; it gains `webrtc` in W5, when WHIP ships.
- The token carries the user and password in one string, because WHIP
  clients have a single token field:
  - if it contains a colon, the part before the first colon is the user and
    the rest is the password;
  - otherwise the user is empty and the whole token is the password.

  So with `SAPFLOW_PUBLISH_USER` and `SAPFLOW_PUBLISH_PASS`, the token is
  `<user>:<password>`, checked exactly as the shared publisher is today. An app
  using `SAPFLOW_PUBLISH_AUTH_URL` should issue colon-free tokens. With
  `SAPFLOW_OPEN_PUBLISH=1`, any token is accepted.
- The token is a secret like the password: never logged or kept.
- The path is claimed at `POST`, before the answer is returned, so a second
  publisher gets `409` at once. Takeover of a stream held for a reconnect
  works as it does for SRT and RTMP. A stalled WHIP session can also be
  superseded (see [Reconnects](#reconnects)).
- `ip` is the publisher's address. Behind a front proxy, it comes from
  `X-Forwarded-For` only when the request arrives from
  `SAPFLOW_WHIP_TRUSTED_PROXY`; otherwise it is the peer address. The
  existing throttle (10 failed attempts a minute per address) applies. It
  counts each address in full, an IPv6 address to its /128, and is shared
  with SRT and RTMP, so an IPv6 host with a /64 can spread failed
  attempts over many addresses. It is left as it is. WHIP's signalling
  and pending caps count an IPv6 address by its /64; ICE-TCP's
  per-address connection cap still counts the full address. Every
  link-local peer (`fe80::/64`) shares one signalling and one pending
  bucket, as the publishers on one NAT'd venue LAN share an IPv4
  address.

## Connectivity

Sapflow is ICE-lite. It sends no connectivity checks of its own. It answers
the publisher's checks and learns the publisher's address from them, so it
never needs the publisher's own candidates. Those are ignored and never
logged.

Candidates in the answer come from configuration, not from interface
discovery, because sapflow often runs in a container behind a published port:

```sh
SAPFLOW_WHIP_CANDIDATES="udp 203.0.113.5:8189, tcp 203.0.113.5:443"
```

- **UDP.** One socket (`SAPFLOW_WHIP_UDP_ADDR`) for every session. Packets
  are told apart by their first byte (RFC 7983, as updated by RFC 9443). A
  Binding request goes to the session its USERNAME names, from any tuple; a
  new 5-tuple is accepted only through one whose MESSAGE-INTEGRITY checks.
  Everything else goes to the session that owns its tuple. A tuple belongs
  to one session at a time: a session that a new check validates from it
  takes it, unless its owner has had fresh SRTP or SRTCP from it within the
  last 2 s or has not connected yet (W3c; see the notes below).
- **Unknown STUN attributes.** Comprehension-optional attributes (0x8000 and
  above) that Sapflow does not know are ignored. Chrome 157 sends `0xC057` in
  every check. An unknown comprehension-required attribute gets `420 Unknown
  Attribute` (RFC 8489).
- **TCP.** A passive candidate (`tcptype passive`) on a listener
  (`SAPFLOW_WHIP_TCP_ADDR`) that a layer-4 front proxy can forward to, so the
  media can use TCP 443 when UDP is blocked. RFC 4571 frames carry STUN,
  DTLS, SRTP and SRTCP exactly as datagrams do, at most 1500 bytes each, and
  feed the same router and sessions as the UDP socket (W3d):
  - Each connection is its own tuple: the publisher's address and the
    listener's number for the connection, never reused. A UDP path, or
    another connection, from the same address is another tuple. A
    session's rules are the same on TCP, the per-tuple budget included
    (see below), counting packets, not their two-byte length prefixes.
  - When the proxy sends PROXY protocol v2
    (`SAPFLOW_WHIP_TCP_PROXY_PROTOCOL=v2`), each connection must start with
    the header, and only from `SAPFLOW_WHIP_TRUSTED_PROXY`: any other peer
    is dropped before a byte is read. The header's source, in canonical
    form, is then the publisher's address: it keys the per-address cap and
    is what a check's XOR-MAPPED-ADDRESS reports. Admission and the
    failed-attempt throttle stay at the `POST`, with its own address rules.
    The trust check compares addresses, not ports, so any process on the
    proxy's host is trusted.
  - A LOCAL header is the proxy's own connection, such as a health check,
    with no publisher behind it: once its header is in, the connection is
    closed and no frame on it is read. Taking the proxy as the publisher
    would put every such connection on the proxy's address.
  Chrome 157 did not start ICE-TCP to a private address on a port below 1024
  (80, 443 and 1023 were tried). It did at 1024 and 8443, and it started
  checks to a public-range address on 443. A public deployment advertises a
  public address, so 443 is expected to work, but A0.3 stays open until a
  run against a public address on 443 succeeds. Local tests use a port of
  1024 or above. Safari on macOS also connected over ICE-TCP in W0.
  Vanadium, a hardened Chromium on Android, gathered no UDP candidates at
  all and connected only over TCP. For such a browser, TCP is the only
  route, not a fallback.
- **Roles.** A lite agent is always the controlled one (RFC 8445 section
  6.1.1) and cannot switch. A request carrying ICE-CONTROLLED is answered
  with `487 Role Conflict`, so the full agent takes the controlling role
  (section 7.3.1.1). W3 tests check that each browser target recovers from it.
- **Nomination.** A valid Binding request with USE-CANDIDATE from a new
  5-tuple moves the selected tuple there; nothing else moves it. Until SRTP
  or SRTCP has arrived, sapflow sends to the selected tuple; from then on
  it sends to the tuple of the latest fresh SRTP or SRTCP with current
  consent, and nomination no longer moves its sends. SRTP is taken from
  any tuple that has passed a check (decided in W3a, below).
- **Consent.** A session whose consent checks stop for 30 s ends, as an
  encoder timing out does today. A connected session also ends 30 s after
  its last fresh SRTP or SRTCP (W3a). A replayed check whose ID the
  session has forgotten renews consent. A copy of SRTP counts as fresh
  only if it arrives before its original or the original was lost, so
  once the publisher stops sending nothing new can count, and the session
  ends 30 s after the last packet, or copy of one, arrived.
- **Limits of TCP 443.** A network that only lets real TLS through on 443
  will block ICE-TCP framing. RTMPS remains the route for those networks.
  OBS 32 made no TCP connection to a passive candidate in W0, so OBS on a
  network that blocks UDP uses RTMPS.
  Media over TCP also stalls behind each lost segment, so it is the fallback,
  not the default.
- **No TURN.** Sapflow neither runs nor configures TURN. A deployment may
  offer its own, outside sapflow.

## Media

### H.264

- RTP packets are reordered per SSRC in a bounded buffer and depacketised
  (single NAL unit, STAP-A, FU-A). A frame ends at the marker bit.
- SPS and PPS arrive in band. They go to `EsIngest::parameter_sets`. Each
  access unit is rewritten with 4-byte length prefixes, which is what
  `EsIngest::video` takes.
- WebRTC senders do not use B-frames, so presentation and decode times are
  equal.

### Opus

Before W3b, `sapflow-hls` handled AAC only. `AacConfig` and
`AAC_FRAME_SAMPLES` appear in `codec.rs`, `ingest.rs`, `fmp4.rs`, `muxer.rs`
and `flv.rs`, in the server's `stream.rs`, and in `sapflow-client` and
`sapflow-ffi`. Opus support means (W3b built it; see
[Opus as built](#opus-as-built)):

- An audio configuration that is AAC or Opus (channels, 48 kHz) throughout
  `EsIngest`, the muxer and the init segments, with Opus frame durations read
  from each packet's TOC byte (RFC 6716 section 3.1) instead of a fixed 1024
  samples.
- An Opus sample entry with a `dOps` box in the fMP4 init segment, using
  `fmp4-kit`'s `Init::with_opus`, and `Opus` in
  the playlist's `CODECS`. RTP carries no Opus header, so the `dOps` fields
  are set by rule:
  - channel count 2 when stereo was negotiated or the first packet's TOC
    byte is stereo, otherwise 1. An Opus decoder set up for that count
    decodes both mono and stereo packets, so a later change in the TOC
    stereo flag is not a format change. A0.2 includes a stream that
    switches;
  - input sample rate 48 000;
  - output gain 0;
  - channel mapping family 0;
  - pre-skip 0 (provisional). Chrome's own recorder writes 0. In W0, a
    312 asset clicked twice at the start in Firefox with hls.js, in four of
    four runs, and the 0 assets never did. The cause is unknown. Safari gave
    no comparison (see below). W3b rechecked with sapflow's own packaging:
    0 played without a click in four of four Firefox runs from the start,
    and 312 clicked once in four of four (see
    [Opus as built](#opus-as-built)).
- No gaps in the audio track. A gap in RTP timestamps with no gap in sequence
  numbers is the sender's silence suppression (DTX). A gap in sequence
  numbers that NACK did not recover is loss. Both are filled with a constant
  encoded-silence Opus frame of matching channel layout, so players see a
  continuous track. Only the loss counts as media loss. W1 verifies the
  silence frame against a reference decoder run as a black box. The
  timestamp is the sender's to choose, so fill is bounded by arrival time:
  a gap is filled only up to the time between the two packets' arrivals
  plus the jitter allowance, and in total never runs ahead of arrival time
  by more than that allowance and the fill limit. A timestamp advance
  beyond the bound is a discontinuity, which re-anchors the track and is
  not filled.
- The same in the server's recordings. The recording checkpoint and
  programme modules (`recording_checkpoint.rs`, `recording_programme.rs` and
  `recording_timing.rs` in `sapflow-hls`) serve only the native SDK's AAC
  recordings in `sapflow-ffi`, with 1024-sample AAC arithmetic. The native
  SDK stays AAC, so they stay AAC too; the server's recorder does not use
  them.
- `sapflow-client` and `sapflow-ffi` keep AAC. The native SDK does not publish
  over WebRTC.

**Apple players do not decode it.** W0 played Opus in fMP4 HLS, packaged by
FFmpeg as a stand-in for sapflow, in every target player:

| Player | Opus in fMP4 HLS | Opus in plain fragmented MP4 |
|---|---|---|
| Chrome 157 and Firefox 160, hls.js 1.7.4 | Plays and decodes | Plays |
| Vanadium on Android, hls.js 1.7.4 | Plays and decodes | Plays |
| Safari 26.6 on macOS, native HLS | `MEDIA_ERR_DECODE` | Plays, both channels |
| Safari on iOS 27, native HLS | `MEDIA_ERR_DECODE` | Plays (muted, decode not shown) |
| Safari 26.6 on macOS, hls.js 1.7.4 | Time advances, audio not shown | |

Safari also reports `audio/mp4; codecs="opus"` as unsupported to Media
Source Extensions. The test did not separate Opus in HLS from FFmpeg's
playlist and init segment, so W3 repeats it with sapflow's own packaging.
W3b did so for Chrome and Firefox; Safari and the phones need the user's
go-ahead and have not been rerun. Until then, a WHIP stream's LL-HLS is
treated as unplayable on Apple's players.

**Decision (user, 10 November 2026): sapflow keeps Opus and does not
transcode.** Transcoding Opus to AAC inside sapflow was considered and
rejected again with this evidence. It would bring an Opus decoder and an AAC
encoder into the server, against the no-transcoding goal. A deployment with
Apple viewers converts the audio to AAC downstream, before players see it.
The README and [comparison.md](comparison.md) say so when WHIP ships. If WHIP
is wanted without a downstream converter, this decision is revisited.

#### Opus as built

W3b added Opus to `sapflow-hls` and to the server's recordings. Nothing
feeds it yet; W3c connects `sapflow-whip` to it.

- **API, additive only.** `codec::OpusConfig`, `codec::AudioConfig` (AAC or
  Opus), `codec::opus_packet` and `codec::OpusPacket`; `EsIngest::opus_config`,
  `opus_at`, `opus` and `known_audio_config`; `Muxer::with_audio_config`,
  `reconfigure_with_audio` and `audio_config`; and
  `fmp4::init_segment_for_audio_tracks`. No existing signature changed.
  `Muxer::audio()` and `EsIngest::known_audio()` still return only an AAC
  configuration, so they give `None` for an Opus track. A test hashes the
  AAC output of the TS, elementary video-led and audio-only paths, with and
  without a fragment quota and across codec epochs and reconnects (init
  segments, parts, segments and playlists), and of every init builder, and
  holds it to digests taken from the 0.2.0-rc.1 code before the Opus change.
- **Durations.** Each packet's duration comes from its TOC configuration
  (2.5 to 60 ms frames) and frame-count code (0 to 3). A packet that breaks
  the framing rules of RFC 6716 section 3.4, including one over 120 ms, is
  refused with `InvalidAudio` before anything changes, as an unsupported AAC
  configuration is. So is Opus on an ingest that carries AAC, and AAC on one
  that carries Opus. The check agrees with `sapflow_rtp::opus::parse_packet`
  on validity, duration, frame count and stereo flag (fuzz target
  `opus_packaging`).
- **`CODECS` says `Opus`**, the sample entry's four-character code, which
  RFC 6381 section 3.3 makes the first element of an ISO BMFF codecs value
  and calls case sensitive. Headless Chrome 157 and Firefox 160 report both
  `opus` and `Opus` supported to `MediaSource.isTypeSupported` and
  `canPlayType`, and play sapflow's stream with either.
- **Timescale 48 000.** The encapsulation calls it typical (section 4.4).
  Every Opus frame is a whole number of 48 kHz ticks, and of 90 kHz ticks
  (120 samples are 225), so sample durations and the conversion to the
  shared timeline are exact.
- **Video-led audio.** As for AAC, a sample lasts until the next packet's
  timestamp, jitter and slew included, not for its TOC duration: the
  timeline slews audio by up to 500 ppm to keep it with the video, and TOC
  durations would throw that away. With exact timestamps every sample is
  exactly its TOC duration, and slew alone (500 ppm either way) keeps each
  within that slew plus one sample (at most 4 samples for a 120 ms packet).
  Other timestamp steps move it further: a timeline hold or a step by
  arrival time can make it anything from nothing (a repeated timestamp) to
  three packets' worth. A gap of more than three of the packet's own
  durations (1024 samples for AAC) gives it its own duration instead.
- **Audio-only.** As for AAC, decode time is an exact count of samples and
  timestamps only find breaks. Unlike AAC, which measures each frame against
  the run's origin and sample count, each Opus packet is compared with the
  previous timestamp plus that packet's TOC duration: more than 2 ms (180
  ticks) off starts a discontinuous run reported as media loss. A missing,
  repeated or non-increasing packet is a break, and so is the packet after
  a refused one, whose duration is missing. A timeline's slew is carried
  step by step: timestamps drifting smoothly at up to 500 ppm either way
  give no discontinuity in 120 s with 2.5 to 120 ms packets, where the
  run-origin rule gave the first at 20.1 s at 100 ppm and at 4.0 s at
  500 ppm (five and 29 in 120 s). The part target is fixed from the first packet's duration, as AAC's comes
  from its frame: 20 ms packets make 200 ms parts under a 234 ms target. It
  is never under 120 ms, the longest valid packet, so every packet fits a
  part of its own; a `part_min` that would give less gives 120 ms parts. A
  target inherited from an earlier epoch cannot change, so one under 120 ms
  refuses the audio-only Opus epoch up front (`InvalidAudio`). A later,
  longer packet that the open part has no room for closes only that part,
  short but `INDEPENDENT=YES`, which RFC 8216bis draft 19 section 4.4.4.9
  exempts from the 85% floor (`RuleCheck` allows that only where every part
  is independent, as in audio-only); the segment carries on. (Closing the segment
  too, as W3b first did, collapsed the count-limited window: after a 20 ms
  first packet, 120 ms packets made 0.12 s segments and a 2.88 s window. Now
  they make 1.08 s segments and a 25.9 s window.) Every refusal is made
  before anything changes, and the packet is copied only once admitted.
- **Channels** follow the rule above: `EsIngest::opus_config(OpusConfig::STEREO)`
  when stereo was negotiated, otherwise the first packet's TOC.
  `opus_config(OpusConfig::MONO)` records nothing, since mono is what a
  stream without negotiated stereo is, and any count but 1 or 2 is refused
  with `InvalidAudio`. A later
  change of the stereo flag keeps the configuration and the init segment. A
  reconnect whose first packet gives another count starts a codec epoch, as
  a changed AAC configuration does.
- **Bounds.** Opus goes through AAC's admission: the 64 MiB charged-segment
  limit (pending packet included), the 16,384 live-sample limit, the shared
  fragment quota and the audio-only segment limit, each refused before any
  change.
- **Recordings.** The server's recorder writes Opus with
  `init_segment_for_audio_tracks` and rebases audio at 48 kHz. Its test
  checks the file byte for byte against that layout (the recording init,
  then each part rebased), which the FFmpeg check below decodes.
  `sapflow-client`, `sapflow-ffi` and `sapflow-rtmp` are unchanged.
- **Server flags.** The health callback's `audio` and a fresh part's
  `has_audio` read `Muxer::audio_config()`, so an Opus stream reports its
  audio.

**Departures from the encapsulation.** Read against "Encapsulation of Opus
in ISO Base Media File Format", version 0.6.8:

- Pre-skip is 0. Section 4.3.2 says it "shall be at least 80 milliseconds'
  worth of PCM samples", and also that it is informative only, discarding
  priming samples being the edit list's job. W3b follows this design's
  provisional rule and Chrome's recorder, and the measurement below.
- The init segment has no edit list (`edts`, `elst`), as for AAC. Section
  4.4 asks for one to trim priming and padding.
- There are no `roll` sample groups (`sgpd` in the init segment, `sbgp` in
  each fragment), which section 4.3.6.2 requires for the 80 ms pre-roll
  after random access. Adding `sbgp` would also need
  `fmp4::rebase_part_for_file` changed for recordings: it accepts only
  `tfhd`, `tfdt` and `trun` in a track fragment.

FFmpeg and both browsers decoded the output without them. Whether to add
them is open.

Video-led sample durations also depart from section 4.3.4, which makes a
sample's duration its frames' total: they follow the timestamps (see
Video-led audio above). Slew alone moves them off the TOC duration by up to
the slew plus a sample; a timeline hold or a step by arrival time can move
one from nothing to three packets' worth. No player has been tried on such
a stream.

**FFmpeg decode.** sapflow's own init segment and parts, built in a test
(`write_opus_evidence` in `opus_real_tests.rs`) from real Opus packets, as
one file per stream and in the recorder's layout, decoded by FFmpeg 8.1.2 as
a black box: no errors from any file, a 48 kHz Opus stream with
`initial_padding=0`, and decoded samples per channel equal to the sum of
the packets' TOC durations.

| Stream | Packets | Channels | Duration | Decoded samples |
|---|---|---|---|---|
| libopus, 20 ms stereo, audio only | 101 | 2 | 2.020 s | 96 960 |
| libopus, 60 ms SILK mono, audio only | 17 | 1 | 1.020 s | 48 960 |
| libopus, 120 ms multi-frame stereo, audio only | 9 | 2 | 1.080 s | 51 840 |
| mono 60 ms, then stereo 20 ms, then stereo 120 ms (the TOC stereo flag changes) | 127 | 1 | 4.120 s | 197 760 |
| Chrome `MediaRecorder` (60 ms stereo), audio only | 332 | 2 | 19.920 s | 956 160 |
| Chrome Opus with 1280x720 H.264, also as a recording | 332 | 2 | 19.967 s | 950 400, video without errors |

The libopus sources declare a pre-skip of 312 and trim their last packet by
granule position. sapflow reads neither, so its output decodes those 312
priming samples and the final padding. Video-led output stops at the last
video frame, so the A/V file holds 950 400 of the 956 160 samples, as with
AAC. The audio-only recording the server's recorder wrote in its test
decodes the same way: 96 960 samples and no errors. Its A/V test recording
carries placeholder video, which FFmpeg opens but cannot decode, by design;
its audio decodes (94 080 samples).

**Playback.** sapflow's LL-HLS of 1280x720 30 fps H.264 (libx264) with the
Chrome recording's Opus (60 ms stereo packets) played in headless Chrome
157 and Firefox 160 with hls.js 1.7.4, through W0's play page (Web Audio
analyser and click detector). `scripts/hls-opus/replay-run.js` serves the
playlists sapflow wrote after each change, each from the media time it
appeared. It holds a blocking reload until a playlist satisfies it, and a
part or segment until a playlist lists it. Every playlist and media byte is
sapflow's; the harness adds only that timing, a view from the start (the
last playlist with `EXT-X-ENDLIST`, which hls.js starts at the first real
segment, past the leading `EXT-X-GAP` entries), and a copy with the `dOps`
pre-skip patched to 312.

| Browser | Stream | Runs | Result |
|---|---|---|---|
| Chrome 157 | Live, audio and video | 6 | Played 13.5 to 14 s of 14 s; 228 to 236 kB of audio decoded (`webkitAudioDecodedByteCount`); 445 Hz left, 879 Hz right |
| Chrome 157 | Live, audio only | 2 | Played and decoded, both tones |
| Chrome 157 | From the start, audio and video | 1 | Played and decoded, no click |
| Firefox 160 | Live, audio and video | 8 | Played 13.5 s of 14 s; both tones in the analyser |
| Firefox 160 | Live, audio only | 1 | Played, both tones |
| Firefox 160 | From the start, audio and video | 8 | Played 13.5 s of 14 s; see pre-skip below |

hls.js reported no fatal error. The audio-only and from-the-start runs report
the leading gaps as non-fatal `fragGap`. One early Chrome run stalled once
for 5.5 s and recovered, while the page's own 500 ms timer was also held up
under other load on the host. Four reruns at lower load did not stall.

After the review fixes, the evidence files came out byte for byte as
before, and a rerun gave the same results: Chrome live with video 2 of 2,
live audio only 1 of 1, from the start 1 of 1 without a click; Firefox live
with video 4 of 4 (two at each pre-skip), from the start 4 of 4 (pre-skip 0
without a click, 312 with one, two runs each), live audio only 1 of 1. A
copy whose multivariant playlist said `Opus` instead of `opus` played in
both browsers, with video and audio only, one run each.

Joining live with video, the first audible block jumps by 0.27 to 0.29 in 13
of 14 runs, against the test tone's largest step of 0.035, at pre-skip 0
and 312 alike. Audio-only live joins do not. The likely cause, not
confirmed, is the players starting the audio at the video's first frame, in
the middle of a continuous tone. It is the same at either pre-skip, so it
comes from the join, not the pre-skip.

**Pre-skip, measured.** Firefox 160 with hls.js 1.7.4, from the start of
sapflow's packaging, judged from decoded samples by W0's click detector (a
step over 0.07):

| `dOps` pre-skip | Runs | Click |
|---|---|---|
| 0, as sapflow writes | 4 | None. Largest step 0.0347 at onset, 0.0349 steady |
| 312, the same files with that field patched | 4 | One in each run: a step of 0.273 about 1.1 s after playback began, inside the first segment |

Chrome from the start, at pre-skip 0, had no click either. W0 saw two
clicks at the start with FFmpeg's packaging at 312; the count and position
differ, but the result is the same: 0 plays cleanly and 312 clicks in
Firefox. The cause is still unknown, so pre-skip stays 0.

**Open after W3b.**

- Settled after W3b: audio-only Opus carries a timeline's slew (see
  Audio-only above), and video-led Opus keeps timestamp durations (see
  Video-led audio above).
- Settled after W3b, with the user's agreement: RFC 8216bis 6.2.2's
  segment rule. A segment is no longer removed if the playlist left would
  last less than three target durations, as printed, up to 256 entries and
  64 MiB of media beyond `segment_count`; past either cap, removal goes on.
  Count-only eviction broke it for AAC: with `segment_count` 8 the epoch
  regression fell to 5.40 s against 6 s (now 6.27 s, nine entries at most),
  and at the default 24, a publisher reconnecting every 10 AAC frames left
  5.12 s (now 6.19 s, 29 entries at most). `RuleCheck` and
  `check-playlist.py` check it by default, and so do the `ts_ingest`,
  `flv_ingest`, `muxer_timing` and `opus_packaging` fuzz targets. A render
  shows the entry cap but not the byte cap, so `Muxer::window_byte_capped()`
  says when the byte cap cut the window short; the fuzz targets pass it to
  `RuleCheck::check_with_byte_cap`, and `check-playlist.py` takes
  `--byte-capped`. The `epochs` golden digest changed with it: that
  scenario now keeps one more 1 s segment. Opus output is pinned at 4ab0c12
  by `real_opus_output_is_byte_identical_to_4ab0c12`, which still matches.
- Settled after W3b, with the user's agreement: RFC 8216bis 6.2.2's
  retention rules, which drafts 19 and 22 word the same. For parts:
  "Clients MUST be able to download the Partial Segment for at least three
  Target Durations after the EXT-X-PART tag is removed from the Playlist."
  For segments: "The Availability Duration of a Media Segment is the
  duration of the segment plus the duration of the longest-duration
  Playlist distributed by the server containing that segment. [...] If the
  server removes a Media Segment URI from a Playlist that does not contain
  an EXT-X-ENDLIST tag, clients MUST be able to download the segment until
  the time at which it first appeared in the Playlist plus the segment's
  Availability Duration." sapflow never writes `EXT-X-ENDLIST`.

  Parts and segments used to be freed when the segment left the window,
  so a window shorter than about six target durations broke the part rule
  and every removed segment went one segment duration early. Now, given a
  retention pool (below), `Muxer::part` and `Muxer::segment`, which the
  server answers chunk requests from, keep serving them: a part until three target durations
  past the render that dropped its tag, a segment until its Availability
  Duration has passed since it first appeared, with its codec epoch's init
  while either is served. Time is the published media, every `EXTINF` the
  window has listed plus the open parts' spans; a segment first appears at
  the end of its own `EXTINF`, and a playlist's duration is its `EXTINF`
  total. One function, `Muxer::part_tags_from`, decides both which part
  tags the playlist lists and when they left. A publisher sending faster
  than real time gets less wall-clock time, and a stall gets more.
  Playlists are unchanged.

  What is kept past the window is bounded at 64 MiB, counted once for a
  segment and its parts since they share their bytes, 4,096 parts
  (`muxer::MAX_RETAINED_PARTS`) and 1,024 segments
  (`muxer::MAX_RETAINED_SEGMENTS`). Over a count cap the oldest of that
  kind go early, parts leaving their segment and segments leaving later
  parts; over the byte cap the oldest segment and its parts go together,
  since freeing either alone frees no bytes. One byte cap rather than two:
  a second would count the same bytes twice or allow 128 MiB.

  Kept media never takes room from live media, this stream's or another's
  on the same fragment budget. When a segment leaves the window, the
  charges of its parts' allocations, and of an old epoch's init once only
  kept media uses it, move from the live budget to a retention pool: the
  pool's permit is taken first, then the live one returned, so nothing is
  ever uncharged. The live budget then holds exactly what it held before
  retention, the window and the open segment (`the_live_budget_holds_what_main_held`
  pins its use after every push against main in three scenarios), so no
  live allocation can be refused because of retention, and there is no
  release-and-retry to do on any allocation path, the epoch init
  included. If the pool is full, the stream's own oldest kept media goes
  first to make room, and whatever still does not fit goes too, counted,
  never back onto the live budget. The pool is explicit: the server
  creates one beside its fragment budget, `SAPFLOW_MAX_RETAINED_BYTES`
  (default 128 MiB, `muxer::RETENTION_POOL_BYTES`), and gives it to every
  muxer that shares the budget, through the ingests'
  `with_fragment_budget` constructors; fragment memory is then
  `SAPFLOW_MAX_FRAGMENT_BYTES` plus that pool, and each stream is held to
  its 64 MiB cap within it. 128 MiB fits the server's defaults: 16
  publishers on a 512 MiB budget, each keeping about 8 MiB (three target
  durations of parts past the window plus a segment, at 9 Mbit/s with a
  2 s target). Retention needs a pool and is otherwise off: a library user
  turns it on with `Muxer::with_retention_pool`, the ingests'
  `with_retention_pool`, or `with_fragment_budget`. Without one, media
  leaves with the window as in 0.2.0-rc.1, and the budget holds what rc.1
  held. With a pool and no budget there is nothing to charge, so only the
  per-stream caps bound what is kept. The server always gives its pool,
  so it always retains.

  A segment's charges move to the pool as it leaves the window, in the
  same step, so the live budget never holds more than main's even within
  a push. No test shows that step directly: the moment is inside one
  call on one thread, and only another thread allocating at that instant
  could observe it, which a test cannot schedule; the live budget's use
  is pinned to main's after every push instead.

  `Muxer::parts_released_early()` and `Muxer::segments_released_early()`
  count what went early, and `playlist::RetentionCheck` holds a muxer to
  both rules given those counts; the `muxer_timing` and `opus_packaging`
  fuzz targets run it after every push, and `muxer_timing` drives two
  muxers on one budget and checks that the budget and the pool both empty
  once they and every alias have gone. `RetentionCheck` measures time with
  the muxer's own published-media clock, so it is not independent of the
  muxer; `part_retention_tests` also measures on the input timestamps.

  The review's case (`kept_media_never_fences_another_stream_on_the_same_budget`):
  two 600 kB/s streams at `segment_count` 7 on one 10 MB budget, A
  starting 30 s after B. Before, retention held up to 7.83 MB of one
  stream's budget against main's 4.70 MB (15.54 MB against 14.94 MB at
  24), and A was refused at its frame 114 (the review saw frame 192 with
  its own feed). Now both run, the budget peaks at 9.40 MB as on main, and
  nothing goes early. A new epoch beside another stream's kept media
  (`a_new_epoch_is_admitted_beside_another_stream_s_kept_media`, 9.5 MB)
  was refused before and is admitted now.

  After a stream ends, kept parts and segments stay fetchable only while
  the server keeps the presentation: it answers 404 for everything once a
  presentation closes, so the rules hold past the end only if
  `SAPFLOW_RECONNECT_GRACE` (default 90 s) is at least the longest
  Availability Duration, a segment's duration plus the longest playlist.

  Measured by `part_retention_tests` (target 2 s, so the part rule asks
  for 6 s): the shortest time a part was still served after its tag left,
  and the least time a segment was still served past its Availability
  Duration (negative: gone early), at 9e684b7 and now:

  | Case | Part, before | Part, now | Segment, before | Segment, now |
  |---|---|---|---|---|
  | Steady A/V, 1.000 s segments, `segment_count` 7 | 0.8 s | 6.0 s | -1.0 s | 0 |
  | Steady A/V, 1.000 s segments, `segment_count` 12 | 5.8 s | 6.0 s | -1.0 s | 0 |
  | Steady A/V, 1.000 s segments, `segment_count` 24 | 17.8 s | 17.8 s | -1.0 s | 0 |
  | Steady AAC, 1.0027 s segments, `segment_count` 7 | 1.0027 s | 6.016 s | -1.0027 s | 0 |
  | Steady AAC, 1.0027 s segments, `segment_count` 12 | 6.016 s | 6.016 s | -1.0027 s | 0 |
  | Steady AAC, 1.0027 s segments, `segment_count` 24 | 18.048 s | 18.048 s | -1.0027 s | 0 |
  | AAC, default 24, reconnect every 10 frames | 0.0 s | 6.19 s | -0.21 s | 0 |
  | AAC, default 24, reconnect every 20 frames | 4.05 s | 6.19 s | -0.43 s | 0 |
  | TS epochs, `segment_count` 8 | 0.2 s | 6.2 s | -2.6 s | 0 |
  | Opus audio-only, 20 ms, `segment_count` 7 | 0.8 s | 6.0 s | -1.0 s | 0 |
  | Opus audio-only, 60 ms, `segment_count` 7 | 1.02 s | 6.0 s | -1.02 s | 0 |
  | Opus video-led, 20 ms, `segment_count` 7 | 0.8 s | 6.0 s | -1.0 s | 0 |

  The live-window review's probe measured 1.0, 6.02 and 18.05 s on steady
  AAC-only streams, whose 47-frame segments last 1.0027 s: the AAC rows.
  The A/V rows use exact 1.000 s segments, and at `segment_count` 12 they
  fell 0.2 s short where AAC did not. Its 0.000 and 4.05 s are the
  reconnect rows. The golden digests run without a pool, as an rc.1 caller
  would, so retention leaves them alone: the 13 AAC digests are those of
  the live-window change and the 6 Opus ones those of 4ab0c12. With a
  pool, the `epochs` scenario also serves, after the fourth epoch, the
  first epoch's parts 0 to 10 and its init; every playlist and segment is
  unchanged. Tested at `Muxer::part` and `Muxer::segment`, not
  through the server, whose chunk route answers from them
  (`own_http.rs`) and returns 404 for everything once a presentation
  closes.
- The departures from the encapsulation listed above, and the cause of the
  312 click.
- Safari, iOS and Android with sapflow's packaging, which need the user's
  go-ahead.
- `sapflow-hls` and `sapflow-rtp` each have an Opus framing check. The fuzz
  target holds them to the same answers; one could move to `sapflow-core`.

### One timeline

- Each SSRC's 32-bit RTP timestamps are unwrapped. Video uses a 90 kHz clock;
  Opus uses 48 kHz, converted to 90 kHz.
- RTCP sender reports map each stream's RTP clock to the sender's wall clock.
  At start, media is held until both streams' first sender reports arrive, for
  at most 4 s, 4 MiB of media or half the event queue. After
  that, or if the reports disagree with arrival times by more than 500 ms,
  the streams are aligned by arrival time. `sapflow-rtp` says which, and why,
  in an `Aligned` event before the first frame, which the server logs at
  debug (`WHIP timeline aligned`). The hold was 1.5 s until A3.8: headless
  Chrome 157's sender reports for both streams arrived only about 3.5 s
  after it connected, so all 20 of its runs were aligned by arrival time
  and 3 were outside the sync range. The owner raised it to about 4 s
  (12 November 2026), after which all 20 were aligned by the reports and
  within range. A publisher whose reports come with its first packets, as
  FFmpeg's do, is aligned at once. One above about 8 Mbit/s whose reports
  come late fills the 4 MiB bound before 4 s, and is aligned by arrival
  time
  ([status](#qualification-status-12-november-2026)).
- After start, timestamps advance by RTP deltas, strictly increasing, and
  stay within 500 ms (`max_lead`) of arrival time either way, plus 0.1% of
  elapsed time up to another 500 ms. A little above that bound a timestamp is
  held to it; a timestamp that does not advance continues by arrival time.
- Later sender reports are used only in agreeing pairs (same rate within
  0.1% and 1 ms) at least 500 ms apart, so forged or alternating reports are
  ignored. An error within 500 ms, or a stream ahead by any amount, is
  slewed at up to 500 ppm, never backwards and with no discontinuity; this
  follows a sender's audio clock drifting against its NTP clock. Video
  slews the part of its error audio does not share at up to 5%, so a video
  RTP jump of 900 ms is back in sync within 20 s. Only a step forward of
  more than 500 ms, or a timestamp that jumps back, jumps ahead of or falls
  behind arrival time by more than that, is treated as a discontinuity,
  the way a resumed encoder is today.
- A sender whose timestamps crawl can cause about one discontinuity a
  second, so the server merges or rate-limits discontinuity epochs rather
  than starting one per event.

### Keyframes

Browsers send a keyframe when asked, not on a schedule. `TargetDuration` and
`PartTiming` are fixed from the first segment. So:

- Sapflow sends a PLI as soon as SRTP is up, so the first keyframe comes at
  once. The server asks `sapflow-rtp`'s receiver for it then
  (`Receiver::request_keyframe`); the first media packet asks too, as a
  fallback, and so does any stream whose SSRC is not yet known.
- It then asks for a keyframe every `SAPFLOW_WHIP_KEYFRAME_INTERVAL`
  (proposed 2 s), sending PLI (or FIR where only FIR is negotiated). That keeps
  segments near the target that was fixed from the first one.
- With a one-second request interval, a new WHIP video muxer uses a
  900 ms segment minimum with the usual 10 ms tolerance. A browser keyframe
  just before one second can then close the segment instead of making
  viewers wait for the next keyframe. Audio-only sessions, resumed muxers
  and other request intervals keep their existing minimum.
- A sender may not act on keyframe requests. OBS 32 does not: in A3.10 its
  keyframes followed its own interval whether Sapflow asked every 2 s or
  not at all. OBS's offer has no `ccm fir`, so only PLI is used with it.
  So OBS guidance sets its own keyframe interval to match (2 s), which also
  bounds how long video waits after a loss NACKs cannot repair.

### Format changes

A sender may change resolution mid-stream under CPU or bandwidth pressure,
and a browser often starts low and ramps up (Chrome 157 went from 480x270 to
640x360 a few seconds in). A new SPS or PPS reaches `EsIngest` as an RTMP
sequence header or an SRT encoder's in-band sets do, and the same rule
applies to all three:

- At the next IDR whose parameter sets differ from the current epoch's (byte
  for byte, ignoring trailing zero bytes), the ingest starts a new codec
  epoch on the same muxer: a new init segment with the new avcC, after an
  `EXT-X-DISCONTINUITY` and a new `EXT-X-MAP`, with `TARGETDURATION` and
  `PART-TARGET` unchanged and the timeline carried straight on. The update
  says `restarted`, so the recording rolls to a new file there.
- A PPS change alone starts an epoch too, since samples carry no parameter
  sets of their own. Sets repeated unchanged at every IDR start nothing. A
  changed SPS that does not parse keeps the current epoch, and is logged once.
- Before the recording rolls, the old file takes its epoch's last parts,
  which the change sealed. Media that was served is recorded, or the
  recording is marked:
  - Once part timing is known, the change seals the open part, so even an
    epoch shorter than one part is served (its own `EXT-X-MAP` and a
    segment). Its recording never started; it is started at the roll, with
    the tracks the stream noted when the epoch began, and fed the epoch's
    parts.
  - An epoch that began and ended inside one ingest batch left no tracks to
    start a recording with; the next recording is then marked incomplete
    (`epoch-unrecorded`).
  - While part timing is still being learnt, at the start of a stream, the
    change seals nothing and that epoch is never served or recorded.
    Chrome 157 did this at the start of some runs: its first IDR at
    640x360, then 480x270 at once, then 640x360.
  - The log line gives the ended epoch's parts after the change sealed them
    (`previous_parts`); zero means it was never served.
- How often the recording rolls is bounded; how often HLS starts an epoch
  is not, since a decoder needs every new init. Each stream has a budget of
  rolls (`SAPFLOW_RECORDING_ROLL_BURST`, default 8), regaining one per
  `SAPFLOW_RECORDING_ROLL_REFILL` (default 60 s), so an encoder
  that changes its parameter sets at every keyframe cannot make a file and
  a `recordSegmentComplete` a second (v4v takes 120 callbacks a minute from
  one address, for every stage together). An epoch change with no roll
  left finishes the current file as usual, marked `epoch-rate`, and starts
  none: the epochs after it are served but not recorded. Recording resumes
  in the first epoch that lasts `SAPFLOW_RECORDING_ROLL_SETTLE` (default
  10 s) with a roll back, from the epoch's earliest retained part that
  begins a segment (so with a keyframe; when the roll comes back late the
  epoch's first parts have left retention), and that file is marked
  `epoch-rate` too. A file keeps its first reason only, so either file can
  read another code instead (a loss in the cut's batch marks the outgoing
  file first), but both are `incomplete`. A roll from a recording that
  never started (an epoch never served, as at a change while part timing
  is still learnt) makes no file and spends nothing. A roll is regained
  only when a refill period has passed both in media time (the muxer's
  published media time, `Muxer::published_media`) and in wall time: the
  first comes from the sender's timestamps, which a publisher can space
  out faster than real time (frames just under the 1 s break gap apart
  move media time by their whole spacing, and the bitrate cap counts
  bytes, not frames), and the second alone would refill during an outage.
  The storm below, with its timestamps spaced 8 times wider and fed in
  seconds, made 41 files on media time alone in the #82 review; on both
  clocks it stays at the burst
  (`stretched_timestamps_cannot_refill_the_budget_faster_than_real_time`).
  A full budget just follows both clocks, so its first refill comes a
  whole period after its first charged roll. Neither clock keeps more than
  one period of lead over the other: otherwise wall time banked while a
  publisher's timestamps ran slow would come back at media speed (an hour
  at half speed then gave 30 files in 10 s in the review), or media time
  banked before an outage would refill during it. So in any window of
  either clock a stream starts at most the burst, one file per refill
  period and one more (the property test checks every window), and an
  outage regains at most one roll
  (`wall_time_banked_while_media_is_slow_cannot_be_cashed_in`). The settle time is media
  time. The budget is kept across a reconnect with the stream and starts
  full with a new presentation; a burst of 0 turns it off. A burst of 8 covers Chrome's start-up ramp (up
  to five steps in W0), a couple of rotations and one network switch with
  every file recorded. An encoder that changes configuration every few
  seconds for the rest of a show is recorded only up to the burst and from
  the next epoch that settles; its viewers see every epoch, as before.
  Tests: `an_epoch_storm_rolls_the_recording_within_its_budget` (300
  epochs in ten minutes give 10 files and 10 callbacks),
  `a_start_up_resolution_ramp_stays_inside_the_burst`,
  `recording_resumes_from_the_first_part_of_a_settled_epoch`,
  `a_late_resume_starts_its_file_at_a_keyframe`,
  `the_roll_budget_survives_a_reconnect_and_resets_with_a_new_presentation`,
  `a_burst_of_zero_rolls_at_every_epoch`, the property test in
  `roll_budget.rs`, and `scripts/whip-e2e.js --resize-loop` (Chrome
  toggling its resolution every 5 s for a minute: 13 epochs served, 10
  files, two marked `epoch-rate`).

Before this, the first init stayed while frames of the new size were
written under it, so players failed to decode them (hls.js stalled after a
few frames) and the recording, though marked complete, did not decode past
the change.

The cut itself loses nothing the muxer holds:

- **On a change mid-stream the clock carries on.** The ingest passes the
  new keyframe's time (`Muxer::reconfigure_with_audio_at`). The held audio
  frame keeps its own duration and output time is not moved. The held
  video frame lasts until the keyframe as far as the open part's target
  and the segment's limit allow, and the old segment ends with its media,
  so its `EXTINF` is the sum of its parts' durations. A longer gap (a
  video pause before the new keyframe) falls at the `EXT-X-DISCONTINUITY`,
  where a player expects a jump. Audio past the old segment's end, and
  audio stamped past the keyframe that arrived before it, go to the new
  run's first part. A gap of more than a second, or one the segment cannot
  hold, is cut as at a reconnect.
- **The new run's first part opens at its keyframe,** so audio that
  arrives before its second frame, or stamped before the keyframe and
  arriving while that part is open, has a part to join. Whether a late
  frame joins is decided when the audio frame after it arrives (each
  frame is held until then for its duration). Audio stamped before the
  keyframe that is decided once the first part has closed fits no part
  (in a recording it would come before the file's first video): it is
  dropped, and so is the held frame at a cut if it is such a frame.
- **Late audio is the one loss marked by its timestamp.** Every other
  loss marks the recording current at the loss's place in stream order
  (Which recording a loss marks, below). Late audio the muxer drops after
  a cut is charged instead to the epoch its timestamp falls in, the one
  the cut ended, and marks that epoch's file, held open as the outgoing
  recording. The muxer counts it (`Muxer::take_late_audio_loss`), not in
  the new run's `media_loss`, and the server keeps the outgoing recording
  open, not yet finished, while its late audio may still come
  (`Muxer::late_audio_epoch`): until audio stamped at or after the
  keyframe arrives, two seconds of video after the keyframe, a change of
  audio configuration, or the next cut or the end of the connection. Only
  late-audio marks go to the held file; everything else still goes to the
  current recording. With audio lagging by more than a whole epoch, the
  second cut's window starts in the first epoch's time, so first-epoch
  audio dropped after it is charged to the second epoch: the first file
  is then marked as well, by the short audio at its own window's close.
- **When the window closes before audio has reached the keyframe,** with
  the audio received more than one audio frame short of it, the old file
  is marked too. That over-marks an encoder that simply stopped sending
  audio before the change, and asymmetrically: the file before the change
  is marked, while the file after it, which has no audio at all, is
  finalised, since a file is not marked for audio it never had.
- **At a reconnect or the end of a stream** no clock carries on. The held
  video frame lasts as long as the frame before it did (with no frame
  before it, the SPS frame rate's interval, else 1/30 s), or until the end
  of the audio already received if that is later, so the last picture
  holds while that audio plays. Audio past a full part goes in one short
  final part of the segment. What does not fit a part target and the
  segment limit is dropped, with `media_loss`.
- **Audio-only runs** already kept every frame, each with its known
  duration, and are unchanged.

Measured with the resolution-change fixture in time order, the change used
to lose 1 of its 60 video frames and 3 AAC frames (two stamped before the
new keyframe, one at it); with a 300 ms video pause before the new
keyframe, 1 video frame and 17 AAC frames; with audio 250 ms ahead of
video, 1 and 15; and the end of every video-led stream lost its last video
frame and AAC frame. None was marked. Now every frame comes out in each
case. With the fixture's audio arriving behind its video, through the
elementary-stream path (the server test
`late_audio_dropped_at_a_resolution_change_marks_the_outgoing_file`):

| Audio behind video | First file (video, AAC) | Second file | AAC dropped | First file marked |
| --- | --- | --- | --- | --- |
| 0 ms | 60, 94 | 60, 94 | 0 | no |
| 100 ms | 60, 91 | 60, 98 | 0 | no |
| 300 ms | 60, 81 | 60, 103 | 5 | `media-loss` |
| 500 ms | 60, 72 | 60, 102 | 15 | `media-loss` |
| 1000 ms | 60, 48 | 60, 103 | 38 | `media-loss` |

The epoch's 95 AAC frames from the first keyframe to the change lose one
at the stream's start in time order (the 0 ms row; below); with audio
behind, none is lost there. From 100 ms on, what the first file lacks is
late frames that joined the second file's first part, and the drops. The
second file holds its own 94 and those late frames; it is never marked
for late audio. In the fixture's TS order, whose AAC PES arrive up to
200 ms behind their video, one frame is dropped and the first file is
marked.

Left open:

- At the start of a stream, before the first part opens at its second
  video frame, audio that arrives is kept only as the frame held, so of
  two frames there the first is lost; and an interrupt before the first
  segment closes starts the stream over, serving and recording nothing of
  it. Neither is marked. Changing either would move outputs that no
  interrupt touches.
- A break inside a run (a timestamp jump or a segment about to outrun its
  target) still drops the frame before it without saying so.
- Late audio that joins the new run's first part is kept, in the new
  file, and is not counted as a loss: the old file's audio then ends short
  of its video by those frames, unmarked: by at most about the new run's
  first part (up to `PART-TARGET`, more at low frame rates, where the
  part target is longer). Marking it would mark the old file at nearly every
  resolution change from an FFmpeg TS source.
- Within a continuous run, a frame longer than the open part's room (a
  stall, or the held frame across a loss gap) is cut to `PART-TARGET` and
  the next part carries the true time, so that segment's `EXTINF` exceeds
  its parts' durations by the hole. Such a run cannot end its segment
  there (segments start at keyframes), and leaving the hole out of
  `EXTINF` would move the playlist off the media's time. `RuleCheck` and
  `scripts/check-playlist.py` allow exactly this: a segment longer than
  its parts only with a part at `PART-TARGET`. A render cannot tell that
  from a hole a run's end should not keep: a continuous run publishes a
  segment ending at the keyframe it expects, and a break can then drop
  that keyframe. So the muxer, under the `testing` feature, names the
  segments a run end closed (a break, an interrupt, a cut, a refusal;
  `Muxer::take_run_ends`), and `muxer_timing` checks that each ends with
  its media: its `EXTINF` is its parts' spans with the last part's
  duration. The interrupt tests check the same of every segment that a
  discontinuity follows. `muxer_timing`'s `CUT1` inputs also cut
  on a continuing clock (`reconfigure_with_audio_at`) with audio behind,
  and check that late audio is only charged to an epoch already left.
  A run that breaks or is interrupted right after a clamped part now ends
  its segment with its media and the next run resumes there; that part's
  span, set when it was sealed and already shared, still runs to the next
  frame, so a recording takes its length from its parts' own timestamps,
  not their spans. The regression files: in `fuzz/regressions/muxer_timing`,
  `clamped-part-before-a-break` guards the muxer (it fails the run-end
  check on the muxer before this change), and so does the seed
  `fuzz/seeds/muxer_timing/cut-after-a-pause` (a 300 ms pause before a
  continuing cut); the seeds `cut-with-audio-300ms-behind` and
  `cut-with-audio-1s-behind` drive late audio through the window; `clamped-part-inside-a-run-before-a-break`
  and `clamped-segment-then-a-break` guard the checker against being too
  strict, as does `fuzz/regressions/ts_ingest/audio-only-part-rounding`
  (each part is allowed two units of the fifth decimal for its tick
  rounding: an audio-only part's duration is rounded up from its samples).
  `cut-and-interrupt-in-one-record` keeps `CUT1` checking retention after
  every call into the muxer, as `RetentionCheck` requires: checked once
  for a cut, a frame and an interrupt together, it saw a part freed
  5.74 s after its tag left, because the muxer stamps a tag's removal
  when it happens inside the batch, not when the batch is rendered.
  `RetentionCheck` now follows the muxer's clock exactly, which steps
  back when a run ends with its media after a clamped part (the open
  parts' spans counted the hole); retention then runs longer in real
  time, not shorter.
- The muxer stamps a part tag's removal at the edge it has when the part
  that moves it out is sealed, which can be before a client next sees the
  playlist: one call can seal more after it (an interrupt's short final
  part of audio, found by `muxer_timing`, input
  `tag-listed-again-after-a-run-end`), and one ingest batch can hold
  several calls. Parts are now held a part target past the three target
  durations, which covers one call; a batch with more than a part
  target's media after the stamp still gives a client less. A batch is
  normally one frame (WHIP) or one SRT datagram's worth.
- While a clamped stall's part is open, the edge counts the hole in its
  span, so older part tags can leave the playlist; when the run then ends
  with its media, the edge steps back by the hole. RFC 8216bis 6.2.1
  (draft 22) lets a server only "Remove EXT-X-PART tags no longer at the
  live edge", never add them back, so the first parent whose part tags
  are listed never goes back (`Muxer::part_tags_from`): a parent whose
  tags have left stays out, and the stamp taken when they left stays
  valid (on the stepped-back clock retention only runs longer).
  `RetentionCheck` fails on a part tag listed again, and
  `part_tags_removed_before_a_run_end_are_never_listed_again` sweeps
  stalls of 50 to 900 ms before a 1.5 s break: on the muxer before this,
  128 of its 288 cases listed the first segment's parts again.
- A cut's own losses (the held frame, or audio past the part and segment
  limits at a reconnect-style cut) are still in the new run's
  `media_loss`, and the server still marks both files for them, as for
  any loss in the batch that begins an epoch.
- The old recording is held, finished up to two seconds of video later
  than before. Its writer is released at the latest at the next cut, so a
  short epoch's file and the next file still share the two writers a path
  has (below), but the first file now finishes at the second change, not
  the first.
- Two writers a path (`PATH_WRITERS`): epochs that change faster than a
  finished file can be written out leave a later recording without a
  writer, which fails it. A late-started file for a short epoch takes one
  of the two. In real time the short epoch and the next part give the
  writer that time; nothing bounds the epoch rate but the IDR cadence (for
  the bounds work in W3c part 2b). A recording refused a writer or byte
  budget for its first part, whether it started after a push or late at
  the roll, has no file and no callback, and marks the next file
  `epoch-unrecorded`.
- Unmarked losses that need several complete access units in one ingest
  batch, so in practice only crafted input: a short epoch, then an epoch
  with no part, then a third configuration, all in one batch, loses the
  short epoch with no mark; and an `epoch-unrecorded` mark is lost if the
  recording it was put on never starts, unless it was refused its first
  part, which marks the file after it in turn.
- The end-to-end script matches recordings to served epochs by count, not
  by each file's width.
- Observed stalls of hls.js 1.7.1 at the boundary in the end-to-end runs,
  before the cut kept what it held: 0.10 to 0.82 s, and 0.52 s in the
  review; once, in the diagnosis, about 7 s on a 0.37 s buffer hole, and
  once 7.10 s after #74 merged. Since, in 21 runs (UDP, TCP and the PROXY
  relay twice each, and fifteen forced changes over TCP) the longest stall
  was 0.00 s in 20 and 0.11 s in one. That is too few runs to show the long
  stall has gone, which was seen about once in twelve. At the 22 changes
  in those runs Chrome's new keyframe came 48 to 101 ms after the held
  frame; the audio received had run 20 to 109 ms past the held frame in 20
  cuts and ended 41 and 74 ms short of it in two; audio was carried into
  the new run four times. A new run's file can now start with audio up to
  about a tenth of a second before its first picture, where late audio
  joined it.

The cut's log line (`codec change cut`, at debug) gives the gap to the new
keyframe and how far the audio received ran past the held frame.

Pages that publish from a browser should still hold resolution and let frame
rate drop (`degradationPreference: "maintain-resolution"` where supported):
an epoch change costs viewers a discontinuity. In one run with it set,
Chrome held 640x360 throughout, but a run without it did not change
resolution either, so that is not proof that it prevents one.

### Loss

- Gaps trigger NACKs, repeated within a bounded wait (`SAPFLOW_WHIP_JITTER`,
  400 ms by default, the owner's A4.1 decision of 15 November 2026; 200 ms
  before). Packets that arrive in order are not held for it: only what
  follows a gap waits, up to 400 ms, about 200 ms more than before.
  Retransmissions arrive on the RTX stream and are unwrapped. A sender that
  negotiated no RTX, such as OBS, resends on the original SSRC and sequence
  number. The reorder buffer takes either. Round-trip time is estimated
  from NACK to retransmission, with 100 ms assumed until measured.
- A frame still incomplete after the wait is dropped, along with every frame
  until the next keyframe. A PLI is sent at once. The loss is reported through
  the existing `PublicationLoss` path, so recordings are marked incomplete as
  they are for SRT.
- A lost Opus packet is replaced by silence, as described under [Opus](#opus).
  Nothing else is concealed, since sapflow does not decode.
- **SRTP replay window (implementation note).** RFC 3711 requires a window
  of at least 64 packets. A sender without RTX, such as OBS, resends a NACKed
  packet on its original SSRC and index, up to the 400 ms wait later; at
  5 Mbit/s that is two hundred or more packets back. So `sapflow-rtp` keeps a
  configurable window per SSRC, 1024 packets by default, which covers the
  400 ms wait up to about 24 Mbit/s of 1200-byte packets (about 49 Mbit/s
  at the old 200 ms). An index never received inside the window is
  accepted; a duplicate of a received index is refused.
- **What the 400 ms wait changes (implementation note).** The reorder
  buffer's caps (1024 packets, 1 536 000 bytes a stream) are unchanged, so
  its bound per stream does not grow; what it holds behind a gap can be up to twice what it held at 200 ms
  (about 125 KB at 2.5 Mbit/s, against 62.5 KB), and the byte cap now
  covers the whole wait up to about 30 Mbit/s rather than 61. Opus fill's
  jitter allowance follows the default wait (400 ms, 19 200 samples), so a
  loss gap ended by a late retransmission is filled rather than read as a
  discontinuity; it is a fixed default and does not follow a non-default
  `SAPFLOW_WHIP_JITTER`. A frame completed by a retransmission up to
  400 ms late is that far behind arrival time, inside the timeline's
  500 ms bound (`max_lead`) but with about 100 ms of margin rather than
  300.

### Which recording a loss marks

The rule is: a loss is marked on the recording current at the loss's
place in stream order. That is usually the recording that would have held
the lost media, but not always: near a cut, a transport loss of audio
stamped in the old epoch but reported after the cut's keyframe was queued
lands on the new file. Late audio the muxer drops after a cut is the one
exception, marked by its timestamp (below).

- **Transport losses**: receiver loss, a full ingest queue, an abnormal
  end, and a panic in the UDP owner's code for the session. The recording
  is the one current at the loss's place in stream order, and the ingest
  queue gives that order (W3c part 2b):
  - the owner's marks travel in the queue behind the media queued before
    them (`Item::Marks`);
  - no item is queued while a mark waits for room, so none overtakes it;
  - marks the feed still holds when it goes are applied after the rest of
    the queue.

  So a loss reported behind a queued keyframe that rolls the recording (a
  codec epoch change) is the new file's, and one reported before it is
  the old file's.
- **Late audio the muxer drops after a cut** is the one loss marked by
  its timestamp, not its place in stream order: audio stamped before a
  codec change's new keyframe that arrives once the new run's first part
  has closed is charged to the epoch its timestamp falls in, the one the
  cut ended (`Muxer::take_late_audio_loss`), and marks that epoch's file.
  The server holds that file open as the outgoing recording while its
  late audio may still come (`Muxer::late_audio_epoch`; Format changes,
  above), and finishes it at the next roll once its window has closed.
  The held file gets only late-audio marks: the owner's queued marks
  (`Item::Marks`) and every other loss still go to `session.recorder`,
  the recording current in stream order.
- **Marks the ingest raises itself** (over the bitrate cap, a refused
  push, an ingest panic) are in stream order already.
- Where one ingest batch both rolls the recording and finds loss, with no
  sample-level attribution, both files are marked (#77), never neither.

### Congestion feedback

Sapflow sends RTCP receiver reports (RFC 3550) for each stream it receives,
every second, fixed rather than RFC 3550's randomised interval (a WHIP
session has one sender and one receiver, so there is nothing to fall into
step with), and in compound packets with its NACK, PLI and any other
feedback, at most 1200 bytes each. Senders use them for loss-based rate
control. Each sequence number counts once. Packets repaired over RTX still
count as lost, so the reports give loss before repair, as rate control needs
(RFC 4588 section 7) and as transport-cc does; OBS, which resends on the
original SSRC, gets loss after repair. RTX streams get no report blocks of
their own.

A browser sets its bitrate from the receiver's feedback. Without feedback it
may stay at a low starting rate. W0 measures, for each browser target, how
the sending rate ramps with no feedback and with transport-wide congestion
control feedback (`transport-cc`, draft-holmer-rmcat-transport-wide-cc-extensions-01):

- If any target needs it, sapflow negotiates `transport-cc` and sends feedback
  at a fixed cadence (proposed every 50 ms), recording each packet's arrival
  time. The sender runs the estimate, so sapflow does no rate estimation of
  its own.
- REMB is not planned unless a target needs it and cannot use
  `transport-cc`. OBS 32 offers REMB and not `transport-cc`, but A3.10
  found it changes its rate on neither REMB nor the loss in receiver
  reports, so sending REMB would not help it. A test build can send REMB
  and claim loss (`--features test-feedback`, `SAPFLOW_TEST_WHIP_FEEDBACK`);
  the server never does.

Provisional result: desktop Chrome 157, in-page loopback, with receiver
reports still present.

- With `transport-cc`, the target rate reached 5 Mbit/s in all three runs,
  after 1, 2 and 19 s.
- Without it, two of three runs were still near 2.6 Mbit/s after 30 s.

So `transport-cc` is planned for v1 unless the other targets contradict it.

The existing per-publisher cap (`SAPFLOW_MAX_PUBLISH_MBPS`) counts SRTP bytes.

### Reconnects

There is no ICE restart in v1.

- **A session that never accepted media** releases its path with no callback
  and nothing held. That covers a failed or timed-out handshake, and a
  `DELETE` before any media.
- **A session that has accepted media and then ends**, through `DELETE`,
  consent expiry or being superseded, leaves by the existing path for an
  encoder that goes (`publish.rs:481-486`). `unpublish` is sent at once and
  the stream is held for `SAPFLOW_RECONNECT_GRACE`. A new `POST` within the
  grace takes over the held stream.
- **A stalled session can be superseded.** When a phone moves from Wi-Fi to
  mobile data, its old session can look alive until consent expires, up to
  30 s. So a new admitted `POST` for a path whose publisher is a stalled WHIP
  session ends that session and takes over at once, as if it had left. A
  session is stalled when `SAPFLOW_WHIP_STALE` (proposed 2 s) has passed
  since its last accepted media packet.
- **A session that has accepted no media yet** is replaced by any new
  admitted `POST` for its path, at once. Nothing is live yet, so a retried or
  double-clicked `POST` simply wins.
- **Ending a gig.** A deliberate `DELETE` is handled like a drop, so the
  stream is held and an app may show "reconnecting" until the grace runs out.
  That is intended and matches encoders today. An app that knows the gig has
  ended says so from its own state. If the current
  WHIP session is still delivering media, or the current publisher is SRT or
  RTMP, the new `POST` gets `409`, so two encoders never fight over one
  stream.
- **Clients** recover by sending a new `POST`. A `DELETE` first is a
  courtesy, and is not needed when the old network is gone.

## Concurrency and resource bounds

- One task owns the UDP socket and every session's sans-IO state, in the
  pattern of `srt_own.rs`. Depacketised media goes to each publication's
  ingest task over a bounded queue. A full queue is media loss for that
  publisher, never back-pressure on the socket.
- The ICE-TCP listener (`whip_tcp.rs`) runs one task per connection. Their
  frames reach the UDP owner over one queue of 1024; a full queue makes the
  readers wait, which TCP's flow control carries back to the publishers.
  What a session sends to a TCP tuple goes into that connection's queue
  without waiting: a full queue drops the packet, as a lost datagram would
  be, and never holds up the owner.
- A panic while handling one session ends that session only. Each call
  into a session, each read of one between calls, the UDP owner's own code
  for it and its ingest task's steps run under `catch_unwind` (safe Rust
  under `panic = "unwind"`), and the session is then dropped. This is an
  acceptance check, not a hope.
- Every cap is stated, with its value, and has a refusal path:
  - pending (not yet connected) sessions in total (8) and per publisher
    address (4);
  - signalling connections in total (32) and per peer address (8, the
    trusted proxy excepted), and 5 s from the connection for the whole
    request;
  - offer size;
  - packet size (1500 bytes for UDP, 1500 per RFC 4571 frame);
  - reorder buffer packets and bytes per stream;
  - the start hold's bytes and time, and the event queue;
  - RTCP datagram size, and queued feedback (256 packets);
  - transport-cc packets awaiting feedback (1024) and feedback packet size
    (1000 bytes);
  - DTLS handshake message size and number of flights;
  - ICE-TCP connections in total (128) and per publisher address (32),
    the PROXY header's time (5 s), the time to a first frame sent back
    (10 s) and between frames sent back (30 s), and each connection's send
    queue (256 frames, 256 KiB);
  - and the existing publisher and presentation caps.
- Nothing is sent to an address before a STUN check from it passes
  MESSAGE-INTEGRITY, and STUN answers are no larger than the requests that
  caused them. MESSAGE-INTEGRITY does not prove the source address (RFC
  8445 section 19.2), so a check captured on the way and re-sent with a
  third party's address as its source verifies too. W3a limits what that
  gains:
  - a check whose transaction ID the session has seen (the last 512) is
    answered only from the address that first sent it, and changes
    nothing; from any other address it gets nothing;
  - SRTP authentication does not cover the source address either, so a
    copy of an SRTP or SRTCP packet that arrives before its original, or
    whose original was lost, is fresh too. Neither kind of proof lifts
    the limit below;
  - **the bound:** for each address, over the life of a session, sapflow
    sends at most four times the bytes it has received from that address,
    counting STUN, DTLS, SRTP and SRTCP and including its STUN responses.
    A STUN response to an address that has not passed a check (a 487 or
    a 420) is no larger than its request. A datagram over the limit is
    dropped and counted, and the session goes on;
  - DTLS and RTCP go to the selected address until SRTP or SRTCP has
    arrived, then to the address of the latest fresh SRTP or SRTCP with
    current consent;
  - a full table of validated addresses evicts one that is neither
    selected nor sent to: first one that has never delivered fresh media,
    then the one whose last fresh media is oldest;
  - a connected session ends 30 s after its last fresh SRTP or SRTCP.

  So a re-sent check that arrives after its original draws nothing while
  its ID is remembered, and any amount of re-sending, copying or racing
  draws at most four times what the attacker sent from that address. A
  full table evicts an address that is neither selected nor the send
  address: one that has never delivered fresh media first, then the one
  whose last fresh media is oldest, the earliest validated breaking ties.
  An address validated again starts with no media. So checks alone,
  replayed or not, push out an address that has delivered fresh media
  since it was validated only once every address that could go has
  delivered some. Pushing the publisher's address out takes
  `max_tuples` - 2 other addresses (6 by default) each with fresh media at
  least as new as the publisher's last, and a selected address other than
  the publisher's. An observer that copies and spoofs gets them from
  checks whose IDs are forgotten or whose originals were lost, one of them
  carrying USE-CANDIDATE, and that many
  of the publisher's packets that the session never received on their
  original index while each was inside the replay window (1024 packets per
  SSRC, about 20 s of Opus at 50 a second): packets lost after the
  observer saw them, or beaten by its copies. No race is needed: it can
  keep lost packets and send them, with one such check from a new
  address, in one burst between two of the publisher's packets, and RTX
  resends go on their own SSRC, leaving the original index open. Short of
  that, after a won race or a copy of a lost packet, the publisher loses
  no media and sends are back with it at its next packet that arrives
  before any copy of it. Once pushed out, the publisher's media is dropped
  until one of its own checks arrives before any copy of it (a check whose
  copy came first is refused as a replay). That check brings its address
  back with no media, below every address that has some, so one more
  such check from a new address that lands before the publisher's
  next packet pushes it out again: that needs no race, only the gap. The
  exception is a check of the publisher's that carries USE-CANDIDATE: its
  address becomes the selected one and is kept while it stays selected. An
  attacker who wins every race, or drops or delays the publisher's packets
  (RFC 8445 section 19.2), can also keep them from ever counting as fresh
  and keep sapflow's sends, PLIs and NACKs among them, away from the
  publisher. That disrupts delivery, though still not beyond four times
  what the attacker sends.
  This is shown in process (W3a); no real browser has yet been seen to
  move pairs mid-handshake.

## Privacy and security

- **Off by default.** WHIP runs only when `SAPFLOW_WHIP_ADDR` is set.
- **No new outbound contacts.** The only outbound calls are the existing
  publish-auth request and callback.
- **Not logged:**
  - Offers carry the publisher's addresses in their candidates. They are
    parsed in memory and never logged or stored.
  - The token is never logged, and neither are publisher addresses. A3.6
    checks both. The address is used only for the throttle, in memory, and
    on the ICE-TCP listener for the per-address cap and the check's
    XOR-MAPPED-ADDRESS. Behind PROXY protocol v2 that is the header's
    source; the ICE-TCP listener logs a connection only by its number.
- **One server certificate per process.** It is generated at start (ECDSA
  P-256) and its fingerprint is put in every answer. It identifies the server,
  not the publisher.
- **Authenticity comes from signalling.** The DTLS peer is accepted only when
  its certificate matches the fingerprint in the offer that came with the
  admitted token. A forged DTLS peer from another address never gets past the
  ICE check, and a different certificate fails the fingerprint check.

## Configuration

W3c built `SAPFLOW_WHIP_ADDR`, `SAPFLOW_WHIP_PUBLIC_URL`,
`SAPFLOW_WHIP_UDP_ADDR` and `SAPFLOW_WHIP_CANDIDATES` (required together),
and `SAPFLOW_WHIP_ALLOW_ORIGINS`, `SAPFLOW_WHIP_TRUSTED_PROXY`,
`SAPFLOW_WHIP_KEYFRAME_INTERVAL` (seconds, 0 for none) and
`SAPFLOW_WHIP_OPUS_MAX_BITRATE`. W3d built `SAPFLOW_WHIP_TCP_ADDR` and
`SAPFLOW_WHIP_TCP_PROXY_PROTOCOL`, and `tcp` candidates. W3c part 2a added
`SAPFLOW_WHIP_STALE` (seconds, 1 to 60, default 2). Refused at start: any
WHIP setting without `SAPFLOW_WHIP_ADDR`; WHIP with the scoped control
API; a `tcp` candidate without `SAPFLOW_WHIP_TCP_ADDR`, and
`SAPFLOW_WHIP_TCP_ADDR` with no `tcp` candidate or on the signalling
address; `SAPFLOW_WHIP_TCP_PROXY_PROTOCOL` other than `v2`, or `v2` without
`SAPFLOW_WHIP_TCP_ADDR` or `SAPFLOW_WHIP_TRUSTED_PROXY`. The UDP socket is
bound even when only `tcp` candidates are advertised.

**Loss wait and NACK repeat.** Two settings, added for A4.1's retest, let
the loss wait and the NACK repeat be chosen at start:

- `SAPFLOW_WHIP_JITTER`: the longest wait for a missing packet, in
  milliseconds, 20 to 1000. Unset: 400 ms, the owner's decision of
  15 November 2026 on [the A4.1 retest](whip-evidence/whip-a41-retest-2026-11-15.md)
  (200 ms before). Other values were not qualified; 200 ms was measured
  and left more frames unrecovered than SRT at 5% loss.
- `SAPFLOW_WHIP_NACK_REPEAT`: **experimental**, for measuring A4.1 only,
  not a recommended setting: a fixed time between NACKs for one packet, in
  milliseconds, 5 to 1000, in place of the RTT and a quarter. The cap of 4
  NACKs a packet and the 64 kbit/s NACK ceiling still apply. Unset: the RTT
  and a quarter, at least 5 ms, unchanged.

Anything else (a unit, a fraction, a value out of range) is refused at
start. The server logs the effective values with `WHIP listening`.

| Variable | Meaning |
|---|---|
| `SAPFLOW_WHIP_ADDR` | Signalling listener. Unset means WHIP is off |
| `SAPFLOW_WHIP_PUBLIC_URL` | Public base URL of the signalling listener, for `Location` |
| `SAPFLOW_WHIP_UDP_ADDR` | Media UDP bind address |
| `SAPFLOW_WHIP_TCP_ADDR` | Passive ICE-TCP listener, for a front proxy. Optional; needs a `tcp` candidate |
| `SAPFLOW_WHIP_TCP_PROXY_PROTOCOL` | `v2`: every ICE-TCP connection starts with a PROXY protocol v2 header from `SAPFLOW_WHIP_TRUSTED_PROXY`, whose source is the publisher; any other peer is dropped. Unset: no header, and the TCP peer is the publisher |
| `SAPFLOW_WHIP_CANDIDATES` | Advertised candidates, as above: `udp <ip>:<port>` and `tcp <ip>:<port>`, 1 to 8 |
| `SAPFLOW_WHIP_TRUSTED_PROXY` | Address whose `X-Forwarded-For` and PROXY headers are believed |
| `SAPFLOW_WHIP_ALLOW_ORIGINS` | Origins allowed by CORS for browser publishing |
| `SAPFLOW_WHIP_KEYFRAME_INTERVAL` | Keyframe request cadence, proposed 2 s |
| `SAPFLOW_WHIP_JITTER` | Longest wait for a lost packet, ms, 20 to 1000, default 400 |
| `SAPFLOW_WHIP_NACK_REPEAT` | Experimental: fixed time between NACKs for one packet, ms; default the RTT and a quarter |
| `SAPFLOW_WHIP_STALE` | Media silence after which a new `POST` may supersede a session, default 2 s |
| `SAPFLOW_WHIP_OPUS_MAX_BITRATE` | `maxaveragebitrate` offered for Opus |

## Delay budget

The first three rows are unmeasured for WHIP. The last two are shared with
SRT and RTMP. W4 measures the WHIP rows on the same method as
[benchmarks.md](benchmarks.md).

| Stage | Bound by | Status |
|---|---|---|
| Capture and encode | The sender | Unmeasured |
| Network to the ingest | The path | Unmeasured |
| Reorder and loss wait | `SAPFLOW_WHIP_JITTER` | Up to 400 ms behind a gap by default (200 ms before 15 November 2026); in-order packets are not held. End-to-end effect unmeasured |
| Packaging | One LL-HLS part | Unchanged from SRT and RTMP |
| Viewer | The player's hold-back and fetches | Unchanged; measured for SRT and RTMP in [benchmarks.md](benchmarks.md) |

A shorter loss wait means less recovery on a poor network. W4 measures both
sides of that trade before a default is chosen.

## Delivery and gates

Each acceptance check is an assertion with the evidence it needs. A worker's
report or a green run is a claim until that evidence exists.

### W0: evidence before code

W0 gathers facts. Each check fails if a target is skipped, tested only in
emulation where a device is named, or described from documentation or memory
instead of observed.

- **A0.1 Captured profile.** Capture offers and DTLS ClientHellos from every
  target in [The browser profile](#the-browser-profile) and keep them as
  fixtures, with addresses replaced. Evidence: the fixtures, and this
  document updated to match them.
- **A0.2 Opus playback.** Package a captured browser Opus stream, with the
  `dOps` values above, as fMP4 LL-HLS and as a recording. Play both on:
  - Safari for iOS on a physical iPhone, in the native player;
  - Safari for macOS;
  - Chrome and Firefox with hls.js;
  - Chrome on a physical Android phone.

  Evidence: a table per player for live and recording, with versions, noting
  any click at the start (pre-skip).
- **A0.3 TCP 443.** With UDP blocked, each browser target and OBS reaches a
  passive TCP candidate through a layer-4 proxy on 443. Evidence: the
  selected candidate pair from each client's statistics.
- **A0.4 Rate ramp.** Measure each browser target's sending rate over the
  first 30 s, with receiver reports only and with receiver reports plus
  `transport-cc`. Evidence: the rate
  series per target. This decides whether `transport-cc` is in v1.
- **A0.5 Missing H.264.** Record which targets, if any, offer no H.264.
  Evidence: their offers.
- **A0.6** moved to W3 as A3.10, because it needs a receiver that completes
  DTLS.
- **A0.7 Opus parameters.** Record whether each browser target honours
  `stereo=1`, `maxaveragebitrate` and `usedtx=0`. Evidence: the TOC stereo
  flag and bitrate of received packets.
- **A0.8 Rotation.** Rotate each phone target mid-stream, with video
  orientation not negotiated. Record whether it sends rotated pixels at new
  dimensions, or something else. Evidence: the SPS dimensions before and
  after, and a decoded frame from each.

### W1: `sapflow-rtp`

- **A1.1 Vectors.** SRTP and SRTCP protect and unprotect the RFC 3711 and
  RFC 7714 test vectors exactly.
- **A1.2 Recovery.** Feed the captured streams with packets reordered,
  duplicated and dropped, where every dropped packet's retransmission arrives
  within the wait. The depacketiser must emit exactly the access units of the
  lossless capture. With retransmissions withheld, it must report loss for
  exactly the withheld packets' frames. Fails if any access unit differs, or
  if loss is reported for a delivered packet.
- **A1.3 Fuzzing.** RTP, RTCP, SRTP unprotect, both depacketisers and the
  Opus TOC parser each have a fuzz target, as do the receiver
  (`reorder_nack`), its report statistics (`rr_stats`), transport-cc
  (`twcc_feedback`) and the timeline (`sr_timeline`). Each target:
  - starts from a seed corpus built from the W0 captures;
  - runs in CI under the existing 60 s and nightly regime;
  - has a coverage report showing it reaches the parser past its length
    checks.

  Fails if a target only ever rejects at the first byte.

### W2: `sapflow-dtls`

- **A2.1 Key export.** A handshake completes against a black-box OpenSSL DTLS
  1.2 client (`s_client -dtls1_2 -use_srtp ... -keymatexport
  EXTRACTOR-dtls_srtp`). Both sides export byte-identical SRTP keying
  material.
- **A2.2 Captures and abuse.** Every captured ClientHello, replayed, gets a
  correct first flight. A full handshake with each target needs a live peer
  and is part of A3.1. Firefox's ClientHello is not captured yet, so it is
  pending. Malformed, oversized, out-of-order and retransmitted flights are
  each refused or handled within the caps, with one test per case.
- **A2.3 Fingerprint.** A peer certificate that does not match the offer's
  fingerprint is refused. Fails if any build or test flag can skip the check.
  Since the third round of the A4.4 review, the refusal sends no alert, since
  at epoch 0 a forger could have sent the certificate. The handshake waits
  for one that matches, and the session ends at its handshake deadline as
  the DTLS failure it was (`dtls-failed`, `FingerprintMismatch`).
- **A2.4 Fuzzing.** Records and each handshake message have fuzz targets, held
  to A1.3's corpus and coverage rules.

Implementation notes (11 November 2026):

- **Crate.** `crates/sapflow-dtls`, sans-IO, with RustCrypto only: `p256`
  0.14, `ecdsa` 0.17, `aes-gcm` 0.11, `sha2` 0.11, `hmac` 0.13, `x509-cert`
  0.3 and `der` 0.8.
- **Our certificate.** It is DER written by sapflow and signed with `p256`.
  `x509-cert` parses only the peer's. Ours is valid from a day before
  process start to a year after it, and W3 makes a new one at each start.
- **Expected fingerprints.** `Server::new` takes one to four `sha-256`
  fingerprints from the offer (RFC 8122 allows several lines), and any one
  may match.
- **Bounds and defaults.** These are listed in the crate README.
  - HelloVerifyRequest is off by default, because ICE has already proved
    return routability. WHIP never turns it on (`SessionConfig::dtls` is
    `Config::default()` in `sapflow-whip`, and `sapflow-server` does not
    change it). Since 15 November 2026 it exists only behind
    `sapflow-dtls`'s experimental `hello-verify` cargo feature, off by
    default, which neither `sapflow-whip` nor `sapflow-server` enables;
    without it the cookie and HelloVerifyRequest code is not compiled
    (reassembly's unordered hello mode stays, unreachable).
  - Flights are re-recorded for every send.
  - A peer's retransmission triggers a resend only when it repeats the
    start of the hello we answered (the version and random included), or
    when an authenticated Finished arrives again after the handshake.
  - Epoch 0 input never ends a handshake by breaking a bound, as an alert,
    or as a message that fails a check made before any ECDH or
    verification: it is dropped and counted, and the genuine flight can
    still complete. Fragments are admitted by seq, type, epoch and length
    before anything is kept, and reassembly reclaims room from stalled
    forgeries once they are a retransmission interval old. Input under the
    read keys still fails the handshake. See Epoch 0 injection below and
    the crate README.
- **A2.1.** OpenSSL 4.0.3 `s_client` matched our exported keying material
  byte for byte in eight runs. Both profiles ran, with 300-byte MTUs, a
  dropped first flight, a dropped final flight and the cookie exchange
  (since 15 November 2026 on a `hello-verify` feature build). The
  datagrams and OpenSSL's key log are fixtures. Unit tests replay them offline, derive the exporter
  and record keys from OpenSSL's master secret, and feed both halves of the
  material to `sapflow-rtp`.
  - That last step runs `sapflow-rtp` on both sides. GCM SRTP stayed
    unchecked against a real peer's packets until W3a, where Chrome 157's
    SRTP and SRTCP under `SRTP_AEAD_AES_128_GCM` authenticated, live and in
    an offline replay (see W3a below). `SRTP_AES128_CM_HMAC_SHA1_80` has
    met a real peer only through FFmpeg in W1.
- **A2.4.** The fuzz targets are `dtls_record`, `dtls_handshake_messages`
  and `dtls_server`. Their seeds come from the W0 captures, the OpenSSL runs
  and scripted handshakes.
  - CI's 60 s runs and a coverage report are still to come.
  - A seed replay test and a fixed-seed mutation pass run with the unit
    tests.
- **Review.** On 11 November 2026 a review of this crate found no defect in
  the protocol or crypto code, and asked for fixes. Those fixes are made.
  That review was by an agent of the same session as the crate's author,
  which A4.4 excludes, so it does not count towards A4.4. The independent
  A4.4 review that followed is recorded in
  [the A4.4 record](whip-evidence/a4.4-security-review-2026-11-12.md).
- **For W3.**
  - **Handshake deadline.** W3 needs its own. With the defaults (a 1 s
    timer doubling to 60 s, six sends), an unanswered flight 4 runs to
    about 63 s before `Error::Timeout`. That expiry is fixed when flight 4
    is first sent; resends the peer triggers spend the six sends but do not
    move it.
  - **Epoch 0 injection.** Epoch 0 input is not authenticated. Rounds 2
    and 3 of the A4.4 review (12 November 2026) found that one forged packet
    could end a handshake or hold it until the deadline. Round 2: a 25-byte
    fragment declaring 8193 bytes, one over the buffer budget, or a 15-byte
    fatal alert, even after ChangeCipherSpec. Round 3: a 25-byte zero-length
    Certificate, an epoch 0 Finished (even one queued early), 52 bytes of
    fragments holding the whole buffer, four forged candidates holding a
    message's slots, and a forged fragment overwriting genuine bytes. Now:
    - every epoch 0 alert is dropped;
    - fragments are admitted by seq, type, epoch and a length the parser
      could accept, before anything is kept, so after CertificateVerify no
      epoch 0 handshake data is kept, and a Finished is kept only at
      epoch 1;
    - a complete epoch 0 message that fails a check made before any ECDH or
      verification is refused without moving the handshake on or dropping
      the other candidates. That covers a hello outside the profile, a
      certificate that does not match the offer, a bad key share and
      another verify scheme;
    - a fragment that disagrees with bytes already received starts its own
      candidate rather than overwriting them, and reassembly reclaims room
      from stalled or younger forged candidates, paced by the
      retransmission interval.

    Each is counted in `records_dropped`, `Server::refused` gives the reason
    for the last refused message, and the genuine flight still completes.
    A client that really aborts or sends such a message now ends at the
    handshake deadline, with no alert. A certificate that matches the offer
    but cannot be used, a failed signature verification and anything under
    the read keys still end the handshake at once.

    Forged epoch 0 input can still do two things. The owner accepted each
    as inherent in writing for A4.4 on 15 November 2026:
    - **Plausible substitution.** A plausible substituted ClientHello,
      ClientKeyExchange or CertificateVerify that reaches the state machine
      before the genuine one spends the one signature, ECDH or verification
      and fails the handshake. The smallest is a 37-byte CertificateVerify
      queued ahead. None can be told from the genuine message until the
      transcript is proved.
    - **Continuous injection or flooding.** This can keep refilling the
      slots and the buffer. Reclaiming bounds a finite burst, not a
      sustained one.

    Round 4 (on 89bd367) found four more: two complementary forged
    candidates that absorb every genuine retransmission without triggering
    reclamation; a CertificateVerify whose signature is not valid DER
    ending the handshake at once (a buggy peer can do this too); complete
    forged messages at a later seq blocking the expected Certificate when
    `max_buffered` is set below the default; and a ClientHello at the top
    of the record sequence space exhausting the server's outgoing sequence
    after it has signed (a buggy peer can do this too). The owner decided
    on 15 November 2026 that these four are to be fixed before WHIP faces
    users. They are fixed in `355e2ab`, `004282e`, `1204189` and `74513ab`, each with
    a test that failed before the fix, and round 5 (on `25ba46d`) found
    them closed. Round 5 found one more (finding 11): resends the peer
    triggers shared the timer's six-send budget, so five repeats of the
    accepted hello at 200 ms spacing made the timer fail the handshake at
    about 2 s, refusing a genuine client flight at 3 s (a buggy peer can do
    this too). It is fixed in `9bea2ac` with tests that failed before the
    fix, and round 6 (on `c3c66f2`) found it closed. Round 5 also
    re-confirmed the residuals and the dependency pins. Round 6 found one
    more (finding 12): with the cookie exchange on, which WHIP never turns
    on, a hello with a missing or wrong cookie moved the expected seq on
    after its HelloVerifyRequest, so an injected hello at the seq of the
    client's cookie-bearing hello, with its HelloVerifyRequest lost, kept
    the genuine one out until the deadline. It is fixed in `ad0d3ee` with
    tests that failed before the fix, and round 7 (on `cc3c154`) found it
    closed. Round 6 re-confirmed the residuals and the dependency pins, and
    independently recomputed the eight RFC 5705 exporter results; round 7
    re-confirmed the residuals and pins and recomputed the eight exporter
    results again. Round 7 found two more, both only with the cookie
    exchange on: finding 13 (P2), a lifetime cap on HelloVerifyRequests
    that forged empty-cookie hellos sent before the publisher's first can
    spend, so the genuine hello gets none; and finding 14 (P2,
    conformance), later HelloVerifyRequests and the first ServerHello after
    a cookie exchange not mirroring the triggering hello's record number.
    The owner then decided on 15 November 2026 to put the cookie exchange
    behind the experimental `hello-verify` feature and narrow A4.4 to
    `sapflow-dtls` as WHIP builds it, without that feature, plus SRTP. 13
    and 14 stay open against the feature. The crate README describes each
    fix and the feature.
    See [the A4.4 record](whip-evidence/a4.4-security-review-2026-11-12.md).

    W3 limits the damage:
    - each `Server` receives only datagrams from its selected ICE-validated
      5-tuple, so only an attacker who can spoof that tuple can do either;
    - handshake failures are counted by reason, without addresses;
    - the publisher recovers with a new WHIP `POST`.

### W3: `sapflow-whip` and the server

- **A3.1 End to end.** Headless Chrome with fake media publishes through
  `POST` to a local sapflow. The stream plays as LL-HLS in hls.js, and the
  recording opens. Evidence: the test log and a decoded frame. The DTLS
  handshake also completes with every target in
  [The browser profile](#the-browser-profile) (moved from A2.2), Firefox
  included once its ClientHello is captured.
- **A3.2 Leaving and returning.**
  - `DELETE` after media sends `unpublish` at once and holds the stream.
  - A new `POST` within the grace continues the same stream, and one after
    the grace starts a new one.
  - A `DELETE`, or a handshake timeout, before any media releases the path
    with no callback.
  - Every refusal in [Resources](#resources) is observed with its status and
    reason.
- **A3.3 Supersede.**
  - A second `POST` while the first session is still delivering media gets
    `409`.
  - Once the first session has delivered nothing for `SAPFLOW_WHIP_STALE`, a
    second `POST` takes over without waiting for consent expiry.
  - A second `POST` during the first session's handshake replaces it at once.
- **A3.4 Panic isolation.** A panic injected while handling one session ends
  only that session. A second live session keeps publishing without a gap.
- **A3.5 Fuzzing.** STUN, SDP and the WHIP request parser have fuzz targets,
  held to A1.3's rules.
- **A3.6 Privacy and default.**
  - With `SAPFLOW_WHIP_ADDR` unset, no WHIP socket is bound (checked with the
    process's open sockets).
  - With trace logging on, an A3.1 run's logs contain neither the token, nor
    any address from the offer, nor the publisher's address.
- **A3.7 Bounds and reflection.**
  - Each cap in [Concurrency and resource bounds](#concurrency-and-resource-bounds)
    refuses at its limit.
  - A session with no completed handshake is gone 10 s after its `201`, and
    one without consent checks is gone 30 s after the last.
  - Unauthenticated STUN, DTLS and random datagrams sent to the UDP port from
    a fresh address produce zero bytes in reply (packet capture).
  - A captured check re-sent from a fresh address draws zero bytes once
    its original has arrived, while its ID is remembered; any mix of
    re-sent checks and copied SRTP from an address draws at most four
    times what that address sent (packet capture).
- **A3.8 Audio and video sync.** A browser publishing from a test file with a
  click and a flash at known times produces HLS whose audio is no more than
  40 ms early or 60 ms late against the video (the EBU R37 range).
- **A3.9 Smoke.** `scripts/smoke.sh` covers WHIP alongside SRT and RTMP.
- **A3.10 OBS keyframes and rate.**
  - Record whether OBS's WHIP output answers PLI with a keyframe, and whether
    it changes its sending rate on REMB or receiver reports.
  - Evidence: keyframe arrival times after requests sent at known times, and
    the rate series.

Implementation notes (W3a, 11 November 2026):

- **Crate.** `crates/sapflow-whip`, sans-IO, with the same lints as W1
  and W2: STUN, the ICE-lite agent, SDP offer parsing and answer building,
  RFC 4571 framing, the WHIP resource rules (token split, 128-bit session
  IDs, refusal statuses, `Location`) and the session that composes ICE,
  `sapflow-dtls`, SRTP and the `sapflow-rtp` receiver. It adds no crate the
  workspace did not already pin: `hmac` 0.13.0 and `sha1` 0.11.0, as
  `sapflow-rtp` uses them, for MESSAGE-INTEGRITY; CRC-32 is our own table.
  The details and bounds are in the crate README.
- **Decided in W3a.**
  - Unauthenticated STUN gets no answer at all, not 400 or 401; 420 and
    487 go only to requests that passed MESSAGE-INTEGRITY. A response that
    would be larger than its request is not sent.
  - The selected tuple is first set, as well as moved, only by a
    successful check with USE-CANDIDATE. Up to four DTLS datagrams from a
    validated tuple are held until it is nominated. Chrome 157 sent its
    two ClientHello fragments that way in every gate 2 run.
  - SRTP and SRTCP are taken from any validated tuple, not only the
    selected one. RFC 8445 section 12.2 says an agent should be prepared
    to receive data on any candidate from the most recent exchange; a lite
    agent learns the publisher's only from its checks, so the validated
    tuples stand in for them. Consent (RFC 7675) governs sending only. Chrome 157 nominated a second pair in
    every gate 2 run and kept sending on the first for a moment. The two
    runs that took SRTP only from the selected tuple lost 3 Opus packets
    each (one counted 10 packets dropped); the three after the change lost
    none. DTLS input stays on the selected tuple.
  - After review, replayed checks (see Concurrency and resource bounds):
    - the agent remembers the transaction IDs of its last 512
      authenticated requests;
    - every tuple is held to four times what it sent, for the whole
      session; a second review showed that a copied SRTP packet, fresh
      if it beats its original, had lifted the limit in an earlier
      version that exempted tuples proven by SRTP (45384 bytes for 224
      over 60 s in a test, now 148). One check
      and the smallest ClientHello in the profile (about 120 bytes) must
      draw the check's 64-byte response and our 637-byte first flight. At
      one times, Safari's 153-byte hello would have waited for
      retransmissions. QUIC's limit is three (RFC 9000 section 8.1), but
      its clients pad their first datagrams to 1200 bytes. The DTLS cookie
      exchange would not help: it proves the address once, at the hello,
      and is not bound to the address;
    - sends follow the selected tuple until SRTP or SRTCP arrives, then the
      tuple of the latest fresh SRTP or SRTCP with current consent. Short
      of a push-out (see the eviction paragraph under Concurrency and
      resource bounds), after a won race they are back with the publisher
      at its next packet that arrives before any copy of it (20 ms of
      audio in the test). A push-out, or an attacker that wins every race,
      can keep sends away from the publisher, within the per-tuple bound;
    - eviction takes a tuple that has never delivered fresh media, then
      the one with the stalest, never the selected or send tuple. A third
      review showed that eviction by age alone let forgotten copies push
      the publisher's tuple out after one copied packet (2 s of its audio
      dropped in a test, now none);
    - consent is kept per tuple and read for the send tuple;
    - a connected session ends 30 s after its last fresh SRTP or SRTCP.
  - The answer puts the configured candidates in its tagged section and
    our credentials, fingerprint and `setup:passive` in every accepted
    section, as W0's answer did for every target. It does not negotiate
    `rtcp-rsize`. It answers `transport-cc` for Opus too when the offer
    lists it there.
  - The handshake deadline is the session's (10 s), so `sapflow-dtls`'s
    63 s timeout never runs. A DTLS failure ends the session with
    `EndReason::Dtls` and its reason, for W3c to count. An unauthenticated
    message that `sapflow-dtls` refuses, such as a certificate that does
    not match the offer, does not end it at once. At its deadline the
    session ends as `EndReason::Dtls` with the reason `Server::refused`
    holds, and as `HandshakeTimeout` only when nothing was refused.
- **Gate 1, in process.** For both SRTP profiles a scripted publisher (the
  test STUN client, the `sapflow-dtls` test client, `sapflow-rtp`'s SRTP
  protect) sends H.264 in STAP-A and FU-A and Opus. The session emits
  exactly the access units and audio sent. The client unprotects the PLI
  sent as SRTP comes up, receiver reports, SDES and transport-cc. Tests
  also cover DTLS from an unvalidated tuple, unauthenticated STUN (zero
  bytes), 487, USE-CANDIDATE moving the tuple, consent expiry, the
  handshake deadline, a fingerprint mismatch, MID matching and RTX repair.
- **Gate 2, a real browser.** This is not A3.1: no server, LL-HLS or
  recording is involved.
  - Headless Google Chrome 157 with fake media, on the test host, published
    through `POST` to `examples/whip_harness.rs` on loopback, in five
    runs. Every run reached every milestone:
    - ICE nominated at about 120 ms after the `201`;
    - DTLS connected 4 to 6 ms later, with `SRTP_AEAD_AES_128_GCM`;
    - first SRTP packet decrypted;
    - first Opus at about 1.65 s, after the start hold (then 1.5 s), and the
      first H.264 keyframe at 1.64 to 3.14 s. The hold ended by arrival
      time (`Fallback::Timeout`): not every stream had a sender report
      within it;
    - feedback sent.
  - Chrome's own statistics showed DTLS 1.2 as the client, 6 to 8 PLIs
    received and 5 to 7 keyframes encoded in 10 s, and its target rate
    rising from 30 kbit/s to between 455 kbit/s and 1.7 Mbit/s.
  - Chrome sends RTX while its rate ramps up. In the two runs that counted
    payload types, 43 of 182 and 33 of 196 video-section packets were RTX.
    10 and 9 of them repeated packets already delivered, which
    `sapflow-rtp` counts as late; the rest were padding only. Another run
    counted 628 of 819 video packets late. Bandwidth probing is the likely
    cause; it was not confirmed.
  - One run is kept in `crates/sapflow-whip/tests/fixtures/chrome-157/`:
    - the offer without candidates or addresses;
    - every DTLS datagram both ways;
    - the leaf certificate;
    - the first SRTP and SRTCP packets, from Chrome's built-in fake camera
      and microphone (generated, not a camera).

    A unit test replays it with the same seeded session. Our flights match
    byte for byte, the leaf matches the offer's fingerprint, and Chrome's
    GCM SRTP and SRTCP authenticate.
  - Firefox was not run. It is no longer installed on the test host, and
    W0 found that its ICE could not complete on that host. So Firefox's
    ClientHello is still not captured.
- **Fuzzing.** `stun_message`, `sdp_offer`, `rfc4571_frames` and
  `whip_session`. The session target scripts honest checks and DTLS
  flights so it reaches the authenticated paths. With an ID cache of 16 so
  that checks are forgotten, and room for 3 validated tuples of the 6 it
  uses so that tuples are evicted, it delivers copies of captured checks
  and of fresh SRTP and SRTCP from five other tuples, ahead of and after
  their originals. After every datagram in and every one out it checks
  that every tuple has been sent at most four times what it sent, STUN
  responses included, that a tuple that never authenticated gets only a
  STUN error response no larger than its request, that DTLS and RTCP go
  only to the send tuple, and that an evicted tuple had the stalest media
  of those that could go; after every step, that output is bounded and the
  selected and send tuples are validated. Seeds come from the RFC 5769
  vectors, the W0 offers and TCP captures, the recorded Chrome offer and
  scripted sessions; a seed replay test and a fixed-seed mutation pass run
  with the unit tests. CI's fuzz job picks the targets up from `cargo fuzz
  list`. A coverage report is still to come. These cover A3.5's STUN and
  SDP parsers; `whip_request` (W3c) covers the WHIP request rules.
Implementation notes (W3c part 1, 11 November 2026):

- **Shape.** `sapflow_whip::router::Router` is the UDP owner's sans-IO
  core: every session on one socket, checks routed by USERNAME, everything
  else by the tuple's owner, with a session cap
  (`SAPFLOW_MAX_PUBLISHERS`). In the server, `whip.rs` binds both sockets
  at start, serves signalling on tokio with `http_lite`, and runs one task
  for the media socket and the router. Each session's access units and
  Opus packets go to its own ingest task over a queue bounded at 1024
  items and 16 MiB; that task owns the `Publication` and feeds a new
  elementary-stream source (`EsIngest`, stereo Opus as answered), so the
  stream is packaged and recorded by the same code as SRT's and RTMP's. A
  full queue marks the recording, asks the publisher for a keyframe at
  once, and makes video wait for the next IDR. (Since part 2b the owner's
  marks travel in that queue, in order; see below.) Only SRTP and SRTCP that
  the session authenticated count against the bitrate cap, so bytes
  spoofed from a publisher's tuple cannot push it over. Health and publish
  callbacks go through the same `Publication`, untested for WHIP. A failed
  receive on the media socket, and a failed accept on the signalling
  listener (retried after 100 ms), are logged and passed over, as for SRT.
  The trusted proxy is compared by canonical address, so a dual-stack
  listener that sees it IPv4-mapped still believes it. The request rules
  are a pure module, `whip_request.rs`, which the `whip_request` fuzz
  target includes.
- **Tuple ownership.** The rule written for W3c, "the session whose check
  from it came last", fails: a valid check for session X, copied or
  spoofed from the tuple Y's publisher is sending media on, gave X that
  tuple, and every one of Y's packets after it went to X and was refused
  (50 of 100 in the test). So a session that a check it takes as new
  validates from a tuple takes that tuple unless its owner still has it
  validated and either has had fresh SRTP or SRTCP from it within 2 s or
  has not connected yet. A retransmission, a replayed ID or a request that
  fails authentication moves nothing. Left open:
  - after a publisher is silent from its tuple for more than 2 s, one
    valid check for another session from it, copied or spoofed, takes it,
    and the publisher's media is dropped. If the session that took it has
    connected, the publisher's own next check takes it back (that session
    has no fresh media from it). If it has not connected, it keeps the
    tuple while it checks or handshakes, and the publisher's media is
    dropped until it connects or ends at its handshake deadline, up to 10 s
    after it was created, and then until the publisher's next check from
    the tuple takes it back (once that session has ended, the tuple has no
    owner and the publisher's media from it goes nowhere until that
    check);
  - an admitted publisher that can spoof addresses can take a tuple
    whenever its owner may lose it: before the owner's first check from
    it, or after the owner has been silent from it for more than 2 s. If
    it then sends its own SRTP from the tuple, it keeps it for as long as
    it does, and the victim cannot connect on it, or its media from it is
    dropped.

  Letting the publisher's check take a tuple back from a session that has
  not connected would close the second case of the first item, but checks
  replayed for a session whose publisher has gone (with their IDs
  forgotten) could then break the handshake of a new publisher given the
  same port by a NAT, so the rule is unchanged.
- **Admission.** A `POST` goes through `Publication::admit` with protocol
  `webrtc` (the publish-auth request, the failed-attempt throttle and the
  global publisher, as for SRT and RTMP), then supersede (part 2a, below),
  then `Publication::claim_admitted`. A WHIP claim never takes over an
  attached publisher by itself.
- **`DELETE`** needs the bearer token again (compared as SHA-256 digests)
  and answers `200` once the publication has been released, so a `POST`
  that follows at once is admitted rather than refused `409`.
- **Loss.** A recording is marked incomplete from the `sapflow-rtp`
  receiver and the session, never from the muxer's own discontinuities: a
  lost Opus packet is filled with silence and the timeline can absorb its
  timestamp jump, so audio-only Opus can look continuous to the muxer.
  Every path by which media goes missing marks it:
  - `Lost`: sequence numbers never received within the jitter wait, after
    NACK and RTX repair;
  - `IncompleteFrame`, and `FrameSkipped` after loss: video frames dropped;
  - `Discontinuity` for a confirmed sequence restart (a jump of more than
    3000, reported with no `Lost`) or an Opus timestamp jump too big to
    fill;
  - `Refused`, and Opus silence filled for loss (`FrameKind::Loss`), which
    is how a refused Opus payload shows, with no sequence gap;
  - the session's `MediaDropped`: events the receiver's queue had no room
    for, and, when the session ends, packets still held behind a gap or in
    the start hold (`Receiver::unreleased`);
  - a full queue to the ingest task, by items or by bytes;
  - an end that is not orderly (consent or media timing out, DTLS
    failing, keys spent), since the last media may be missing with no
    later packet to show a gap.

  Frames skipped before the first IDR lose nothing and do not mark, nor
  does an orderly end (`DELETE`, our close, the publisher's
  `close_notify`); loss just before an orderly end cannot be seen. A run
  that loses nothing stays complete. Each session's lost packets are
  logged when it ends.
- **A re-anchor with no loss is not a mark.** When the `sapflow-rtp`
  timeline re-anchors on arrival time (`Discontinuity::Arrival`: the
  publisher's packets have fallen more than 500 ms behind their own RTP
  clock, as a delivery delay that ramps up does) or moves forward to a
  sender report, no media is missing. For an audio-only stream the server
  then ends the muxer's run deliberately (`Muxer::interrupt`, as a
  reconnect does) before the jumped packet, so the packet starts a new run
  after an HLS discontinuity, which keeps live latency bounded, and the
  recording stays complete. Fed straight to the muxer, the same jump reads
  as a break, which it reports as loss. A video-led stream's muxer takes
  the jump without reporting loss, and an interrupt there would drop its
  pending frame and wait for a keyframe, so it is left alone. Re-anchors
  are counted per session (`reanchors`) and logged at debug. A re-anchor
  after an outage that lost packets is still marked, by the loss.
- **Opus timing.** Audio-only Opus discontinuities under a slewed timeline
  (Open after W3b, above) belong to `sapflow-hls`; the server does not
  work around them. For an audio-only stream, `EXT-X-PROGRAM-DATE-TIME`
  drifts from wall-clock time by the sender's clock skew (about 0.36 s an
  hour at 100 ppm), as AAC from SRT and RTMP already does. That is
  expected, and the server leaves program dates alone.

| Claim | Test | Status |
|---|---|---|
| A3.1: Chrome publishes through `POST`, LL-HLS plays in hls.js, the recording opens | `scripts/whip-e2e.js` | Partial: headless Chrome 157 on the test host, the gate run: 10.1 s played at 640x360 (206 frames decoded, none dropped); the recording decoded 251 H.264 frames at 640x360 and 625 stereo Opus frames, and was finished complete, and a frame from each was saved. Other browsers, and the DTLS handshake with every target, are later gates |
| A3.1 in process: `POST`, ICE, DTLS, SRTP over UDP, media in the playlist | `whip::tests::a_publisher_reaches_the_stream_through_post_and_udp` | Met, with the scripted publisher |
| A3.2 (basic): `DELETE` needs the token, answers `200`, the session is gone, and an immediate `POST` for the path is admitted (`201`) | the same test | Met; the rest of A3.2 is in part 2a, below |
| Refusals before admission: 404, 405 with `Allow`, 401, 415, 413 by `content-length`, 400, 422; 401 from admission | `whip::tests::refusals_carry_their_statuses`, `whip_request::tests` | Met; the app's 403, 429 and 503, and 409, are in part 2a, below |
| `503` past `SAPFLOW_MAX_PUBLISHERS` sessions, its path released | `whip::tests::past_the_session_cap_a_post_gets_503` | Met |
| CORS only for configured origins, refusals included; preflight methods, headers and `Accept-Post` | `whip::tests::cors_only_for_configured_origins`, `whip_request::tests::cors_only_for_configured_origins` | Met |
| `X-Forwarded-For` only from the trusted proxy, its own entry | `whip_request::tests::forwarded_for_only_from_the_trusted_proxy` | Unit tests only |
| A3.5: the WHIP request parser has a fuzz target | `whip_request`; its six seeds replayed by `whip_request::tests::seeds_hold_the_fuzz_checks`, and 12,000 fixed-seed mutations of them by `whip_request::tests::mutated_seeds_hold_the_fuzz_checks` | Met for 60 s runs: on the test host, built with `-s none` and `RUSTFLAGS="-Clink-arg=-undefined -Clink-arg=dynamic_lookup"` (`sapflow-signet-ffi`'s library otherwise fails to link the coverage hooks), it ran 8,338,071 times in 60 s in the review and 7,172,707 times in 61 s in the final gate, with no crash. CI's fuzz job, which lists targets with `cargo fuzz list`, has not run it yet |
| A3.6: nothing bound with `SAPFLOW_WHIP_ADDR` unset, and the media address alone refused | `scripts/whip-e2e.js` (lsof on the process), `config::tests::whip_is_off_unless_its_address_is_set` | Met |
| A3.6: an A3.1 run's trace log holds no token, offer address, port or mDNS name, or publisher address | `scripts/whip-e2e.js` | Met for that run (44 literals); the check first finds a planted token |
| A check for another session from a media tuple does not cost its publisher media | `router::tests::a_check_for_another_session_cannot_take_a_media_tuple` (with and without USE-CANDIDATE) | Met |
| The first session keeps a tuple through its handshake | `router::tests::the_first_session_keeps_a_tuple_through_its_handshake` | Met |
| A silent tuple passes to the session that checks from it (NAT reuse) | `router::tests::a_silent_tuple_passes_to_the_session_that_checks_from_it` | Met in process |
| A replayed or forged check moves nothing | `router::tests::a_replayed_or_forged_check_moves_nothing` | Met |
| The two limits above | `router::tests::a_check_that_beats_the_first_one_owns_the_tuple`, `router::tests::a_publisher_back_after_a_gap_reclaims_its_tuple_at_its_next_check`, `router::tests::an_unconnected_session_keeps_a_taken_tuple_until_its_deadline`, `router::tests::spoofed_media_keeps_a_tuple_taken_after_a_silence` | Shown |
| Datagrams for no session draw nothing | `router::tests::unroutable_datagrams_draw_nothing` | Met in process; the packet-capture check is A3.7 |
| A full queue marks the recording, asks for a keyframe once, and video waits for an IDR | `whip::tests::a_full_queue_skips_video_to_the_next_idr` | Met |
| The queue is bounded in bytes (16 MiB a session) as well as items, and past it is a full queue | `whip::tests::the_queue_is_bounded_in_bytes` | Met |
| Only authenticated SRTP and SRTCP count against the bitrate cap | `whip::tests::only_authenticated_media_counts_against_the_cap` | Met |
| A lost packet marks the recording from the receiver; the muxer alone does not see it; a run without loss is not marked; lost packets are counted | `whip::tests::a_lost_packet_is_marked_from_the_receiver_not_the_muxer`, `whip::tests::a_lost_packet_marks_the_recording_from_the_receiver` (over UDP), `whip::tests::receiver_loss_is_counted_and_marks_the_recording` | Met |
| A confirmed sequence restart (no `Lost`) marks the recording | `whip::tests::a_sequence_restart_marks_the_recording` | Met |
| A refused Opus payload (silence filled for loss, no `Lost`) marks the recording | `whip::tests::a_refused_opus_payload_marks_the_recording` | Met |
| Packets held behind a gap when the session ends mark the recording | `whip::tests::media_held_when_the_session_ends_marks_the_recording` | Met |
| Receiver events dropped for want of queue room mark the recording | `whip::tests::receiver_events_dropped_for_room_mark_the_recording` | Met |
| The muxer alone, given the same access units and audio, marks none of the four paths above | the same four tests, through `marked_only_by_the_server` | Met |
| An end that is not orderly marks the recording; an orderly one does not | `whip::tests::an_abnormal_end_marks_the_recording` | Met |
| A run that loses nothing stays complete | `whip::tests::a_clean_close_leaves_the_recording_complete`; `whip::tests::a_clean_run_over_udp_stays_complete` (the test publisher paced by its media clock); `scripts/whip-e2e.js` (session ended with `lost=0`, recording finished complete) | Met. On the test host, the clean UDP run stayed complete in 100 of 100 runs of the whole server test binary under a 16-process CPU soak, and in 100 of 100 runs alone under a 32-process soak. Before the publisher was paced by its media clock, 61 of 100 whole-binary runs marked it: each time its packets had fallen more than 500 ms behind their RTP clock, the timeline re-anchored (+501 to +512 ms), and the muxer read the jump as a break |
| A re-anchor with no loss leaves the recording complete, gives one HLS discontinuity and is counted; the muxer alone would have marked it | `whip::tests::a_delay_ramp_with_no_loss_reanchors_without_marking` | Met in process (audio-only) |
| An outage that loses packets and then re-anchors is still marked | `whip::tests::an_outage_that_loses_packets_and_reanchors_is_marked` | Met in process |
| Each mark says which path set it | the session's loss counts (`LossCounts`), logged when it ends and given in the UDP tests' failure messages | Met |
| A full queue's keyframe request sends a PLI at once, with no keyframe interval | `tests::request_keyframe_sends_a_pli_at_once` (sapflow-whip) | Met at the session; the server's call is not tested end to end |
| A dual-stack listener believes `X-Forwarded-For` from an IPv4 proxy seen IPv4-mapped | `whip_request::tests::forwarded_for_only_from_the_trusted_proxy` | Unit tests only |
| WHIP settings | `config::tests::whip_is_off_unless_its_address_is_set` | Met |

Implementation notes (W3c part 2a, lifecycle):

- **Leaving and returning (A3.2).** A `DELETE` closes the session; its
  ingest task ends and drops the `Publication`, which sends `unpublish` at
  once if the stream had published and holds it for
  `SAPFLOW_RECONNECT_GRACE`, or releases the path with no callback if it
  never took media. A session that never completes its handshake ends at
  its deadline the same way. A `POST` within the grace takes the held
  stream over (the same stream carries on); one after it starts a new
  stream. The app's 403 is now its own verdict: WHIP answers it `403`,
  SRT and RTMP refuse it as they refuse a wrong key (SRT's 401), and it
  still counts against the throttle.
- **Supersede (A3.3).** After admission and before the claim, a `POST`
  looks up the WHIP session publishing to its event and asks the UDP owner
  when that session last took media (`Session::last_media`). If it has
  taken none yet (it is checking or handshaking), or none for
  `SAPFLOW_WHIP_STALE`, the server closes it as if it had left and waits
  for its publication's release, so the new session takes the stream over
  at once, without waiting for consent to expire. A session still taking
  media keeps the path, and the claim answers `409`.
- **SRT and RTMP over WHIP, kept.** In global-publisher and
  app-authorised mode an admitted SRT or RTMP publisher takes over any
  attached stream, a live WHIP session's included, once its publisher has
  sent nothing for `SAPFLOW_TAKEOVER_SILENCE` (default 3 s) or the app has
  withdrawn its credentials (`docs/reference.md`): that is the existing
  rule ("the one authorised publisher may replace its own stale
  connection"), and SRT and RTMP already take over each other under it. A
  WHIP session that loses its stream so ends on its next packet. Tested
  for SRT in global-publisher mode; RTMP and app-authorised mode follow
  the same claim, read from the code. The
  reverse is not allowed: a WHIP `POST` never closes an SRT or RTMP
  publisher, and gets `409`. Narrowing the rule for SRT and RTMP is a
  change to all three protocols and to the v4v contract, not to WHIP.
- **Panic isolation (A3.4).** A panic in anything done for one session
  ends that session only, counted as `panicked`. Its recording is marked
  (`ingest-error`) and its path is freed, held for a reconnect if it had
  published. Every other session goes on. Three layers each run under
  `catch_unwind` (`panic = "unwind"`):
  - **The router.** It guards every call into a session, and every read
    of one it makes: each session's deadline, read as each of its calls
    ends for the deadline index (part 2b; before it, in `poll_timeout`
    and `handle_timeout`), and the tuple owner's state when another
    session's check arrives from its tuple. A session whose call
    or read panics is dropped with its queued output, its ufrag and its
    tuples, and ends with `EndReason::Panicked`. The UDP owner reads
    sessions through `Router::inspect`, under the same guard.
  - **The UDP owner's own code for a session**, a block at a time: what it
    does with each of the session's events (the feed to the ingest task,
    and the reads it makes of the session for them) and with its end. A
    panic there drops the feed, marks the recording and closes the
    session.
  - **The ingest task's steps on the publication**: the ingest, the muxer
    and the recorder, with the stream's locks held. A panic there marks
    the recording, ends the publication as any end does, and has the owner
    close the session; it sets the session's `panics` count before its
    queue closes, so the end is named `panicked` whichever way the owner
    hears of it. The stream's locks take poisoned state as it was left.
  - **Left bare.** The routing of each datagram before it reaches a
    session: `classify` reads the first byte, and `stun::request_username`
    is `Message::parse`, which uses checked reads only and has the
    `stun_message` fuzz target. `Publication`'s own `Drop`, shared with SRT
    and RTMP: a panic in it is caught, so WHIP's cleanup still runs, but
    how far the stream got retired is up to that code. Saturating
    arithmetic and atomic loads in the owner.
  - **The held stream.** After an ingest panic the stream is held for the
    reconnect grace, as SRT and RTMP hold theirs after a panic in their
    connection task. A muxer that panicked mid-update is left as it was,
    and a publisher that comes back carries on from it, in a session of
    its own. Ending the stream at once instead is a change to
    `Publication`, which all three protocols share.
  - **ICE-TCP.** Frames from its connections enter through the owner's
    `receive`, as datagrams do, so the guards above cover a session on a
    TCP tuple too (`whip::tcp_tests::a_panic_in_a_tcp_session_ends_only_that_session`).
    A send to a TCP tuple is queued under `catch_unwind` in
    `Link::transmit`: a panic there drops that packet (counted in the
    listener's `queue_panics`), never the owner; that guard has no test of
    its own. Each connection's front and framing run in a task of their
    own, where tokio contains a panic and the connection's slot is freed.
  - **Hooks.** `sapflow-whip`'s `test-panic` feature compiles in a
    datagram that makes a session panic
    (`sapflow_whip::testing::PANIC_DATAGRAM`) and datagrams that arm one of
    five reads to panic (`testing::arm`: `poll_timeout`, `media_from`,
    `last_media`, `receiver` and `stats`). The server's own test build has
    two Opus payloads that make the feed or the ingest panic. What holds:
    - A build without test targets contains none of them: the release
      recipe, `cargo build --release -p sapflow` (the Dockerfile's), and a
      plain `cargo build -p sapflow`. `scripts/whip-e2e.js` searches the
      binary it runs for their markers. The fuzz targets never enable
      `test-panic`.
    - A build that includes the server's test targets (for example
      `cargo build -p sapflow --all-targets`) unifies the dev-dependency's
      `test-panic` into the `sapflow` binary too, so that binary contains
      `sapflow-whip`'s hooks. They stay inert there: each hook also needs a
      switch that only a test turns on at run time
      (`Router::enable_panic_hooks`, which passes it to each session, and
      the server's `Whip::panic_hooks` for the two payloads, which exist in
      test builds only). The server never turns it on, and every router
      starts with it off. With it off, the panic datagram and the arm
      datagrams are unknown datagrams to the session, and the payloads are
      only audio (`router::tests::the_panic_hooks_do_nothing_unless_a_test_turns_them_on`,
      `whip::tests::the_panic_hooks_do_nothing_unless_a_test_turns_them_on`,
      which drives the server's own `prepare` and `run` with the hooks
      compiled in and the switch off, as such a binary runs).
    - The switch is per router (and per server for the payloads), not
      process-wide, so the tests that turn it on and the ones that check it
      off run side by side in one test binary.
  - **Checked by mutation.** Each new guard was taken out in turn (the
    router's deadline read, its claim read and `inspect`; the owner's
    block guard; the ingest's step guard and its mark), and each time its
    test failed. Forcing each hook's switch on in turn (the session's, the
    feed's and the ingest's) fails the switch-off tests.
- **End reasons.** Every end is counted by name: the session's own
  (`handshake-timeout`, `consent-expired`, `dtls-failed`, `peer-closed`,
  `media-timeout`, `keys-exhausted`, `panicked`) or, when the server
  closed it, why (`deleted`, `superseded`, `ingest-ended`, and `panicked`
  for a panic in its feed or its ingest). A handshake that reaches its
  deadline after `sapflow-dtls` refused an unauthenticated message, such as
  a certificate that does not match the offer, is `dtls-failed`;
  `handshake-timeout` is one where nothing was refused. Each end is logged
  with its reason and that reason's count, and a `dtls-failed` end with
  the DTLS error, one of `sapflow-dtls`'s error variants. No address and
  no other peer data is logged.

| Claim | Test | Status |
|---|---|---|
| A3.2: a `DELETE` after media sends `unpublish` at once and holds the stream; a `POST` within the grace continues the same stream | `whip::tests::delete_after_media_unpublishes_and_a_post_in_the_grace_continues` | Met in process |
| A3.2: a `POST` after the grace starts a new stream | `whip::tests::a_post_after_the_grace_starts_a_new_stream` | Met in process |
| A3.2: a `DELETE` before any media releases the path with no callback | `whip::tests::a_delete_before_media_releases_with_no_callback` | Met in process |
| A3.2: a handshake timeout before any media releases the path with no callback | `whip::tests::a_handshake_timeout_releases_with_no_callback` | Met in process (the deadline shortened to 1 s) |
| A3.2: every refusal in Resources with its status and reason: 415, 400, 422, 401 (no token, and the app's 401), 403 (the app's 403), 409, 429 (the app's 429), 503 (the app's 500) | `whip::tests::every_refusal_has_its_status_and_reason`, `whip::tests::a_second_post_while_media_flows_gets_409` | Met in process; the 400 and 422 reasons are the SDP refusal's own, checked as present |
| A3.3: a second `POST` while the first session is still taking media gets `409` | `whip::tests::a_second_post_while_media_flows_gets_409` | Met in process |
| A3.3: after `SAPFLOW_WHIP_STALE` without media, a second `POST` takes over at once | `whip::tests::a_stalled_session_is_superseded` | Met in process (stale set to 1 s) |
| A3.3: a second `POST` during the first session's handshake replaces it at once | `whip::tests::a_post_during_the_first_handshake_replaces_it` | Met in process |
| SRT takes over a live WHIP stream in global-publisher mode, and a WHIP `POST` never takes over SRT | `whip::tests::srt_takes_over_a_live_whip_stream_and_whip_never_takes_over_srt` | Met in process, with the takeover silence off (the test registry's default); with it on, the SRT claim waits for the WHIP session's silence as any takeover does |
| A3.4: a panic in a call into a session, or in a read of one (its deadline, a tuple owner's state, the owner's reads), ends only that session; another keeps publishing with nothing lost; its recording is marked | `router::tests::a_panicking_session_is_dropped_and_the_others_go_on`, `a_session_whose_deadline_panics_is_dropped_and_the_others_go_on`, `a_tuple_owner_whose_read_panics_is_dropped_at_another_sessions_check`, `a_session_whose_inspected_read_panics_is_dropped` (sapflow-whip); `whip::tests::a_panic_in_one_session_ends_only_that_session`, `a_panic_in_a_session_deadline_ends_only_that_session`, `a_panic_in_the_owners_read_ends_only_that_session`, `a_panic_in_the_supersede_read_ends_only_that_session` | Met in process |
| A3.4: a panic in the UDP owner's feed for a session, or in its ingest inside the publication, ends only that session, as above | `whip::tests::a_panic_in_the_feed_ends_only_that_session`, `whip::tests::a_panic_in_the_ingest_ends_only_that_session` | Met in process. Each A3.4 server test checks that A ends as `panicked` and never as `ingest-ended`; that A's recording reads `ingest-error` (when nothing marked it before the panic); that A's entries are gone and its publication released; and that a new `POST` for A's path gets 201. B must show no marks, and its playlist must grow after A has gone |
| A3.4 over ICE-TCP: a panic in a session on a TCP tuple ends only that session; another on its own connection keeps publishing with nothing marked | `whip::tcp_tests::a_panic_in_a_tcp_session_ends_only_that_session` | Met in process |
| No build without test targets contains the panic hooks (`cargo build --release -p sapflow`, `cargo build -p sapflow`) | `scripts/whip-e2e.js` (the binary it runs is searched for their markers) | Met |
| A build with the test targets (`--all-targets`) contains `sapflow-whip`'s hooks, and they do nothing unless a test turns them on | `router::tests::the_panic_hooks_do_nothing_unless_a_test_turns_them_on` (sapflow-whip), `whip::tests::the_panic_hooks_do_nothing_unless_a_test_turns_them_on` | Met in process; the server never calls `Router::enable_panic_hooks` |
| End reasons are counted by name | `whip::tests::every_end_reason_has_a_name`, and the counts asserted in the A3.2, A3.3 and A3.4 tests | Met |
| A fingerprint mismatch ends at the handshake deadline as `dtls-failed` with `FingerprintMismatch`; a client that goes quiet ends as `handshake-timeout` | `whip::tests::a_fingerprint_mismatch_is_a_dtls_failure_at_the_deadline`, `whip::tests::a_handshake_timeout_releases_with_no_callback`; `tests::fingerprint_mismatch_ends_the_session_at_the_deadline`, `tests::handshake_deadline` (sapflow-whip) | Met in process (the server's deadline shortened to 1 s) |
| `SAPFLOW_WHIP_STALE` | `config::tests::whip_is_off_unless_its_address_is_set` | Met |

- **Left to W3c part 2b.** Done in part 2b, below, apart from what it
  leaves open.

Implementation notes (W3c part 2b, limits, 12 November 2026):

- **The signalling listener.** It holds at most 32 connections, and at
  most 8 from one peer address: one address holds at most a quarter of
  the slots, so four addresses or more are needed to hold them all, and
  each connection for at most 5 s and then its answer. An IPv6 address
  counts by its /64 (one host's usual share) and an IPv4 address whole,
  so it takes four /64s or four IPv4 addresses. Past either cap, a
  connection is closed as it arrives.
  - The trusted proxy is not limited, since every publisher behind it
    shares its address. With no per-client signalling cap behind it, one
    client could hold all 32 slots for about 5 s each, so the proxy must
    enforce its own per-client connection limit.
  - Behind a front proxy without `SAPFLOW_WHIP_TRUSTED_PROXY`, every
    connection is from the proxy, so both per-address caps (8 signalling
    connections, 4 pending sessions) fall on it.
  - The head and the offer share one deadline, 5 s from the connection,
    so a slow client holds a slot for 5 s and then the time to send its
    answer. Before, the head had 5 s and then the offer, admission and
    setup another 10 s, and a late offer got `503`; now it gets `408`.
  - The listener counts what it refuses, with no addresses.
- **The throttle** is its own refusal path. The failed-attempt throttle
  (10 failed attempts a minute per address, shared with SRT and RTMP) is
  checked straight after the head: a throttled address gets `429`
  before its offer is read, parsed or answered, whatever it sends.
  Admission still counts each failure. The throttle keys an IPv6 address
  in full (see [Admission](#admission)), and is left so.
- **Pending sessions.** At most 8 sessions that have not connected (ICE
  and DTLS) at once, and 4 from one publisher address (the
  `X-Forwarded-For` address behind the trusted proxy; an IPv6 address
  counts by its /64). A `POST` past
  either gets `503`. The place is taken after admission and supersede,
  which may free one, and before the claim; a session gives it back when
  it connects or ends, and one that never reached the router (a
  cancelled `POST`) gives it back as its ingest task ends. The two are
  half and a quarter of the default 16 publishers; neither is a setting,
  and neither follows `SAPFLOW_MAX_PUBLISHERS`, which still caps sessions
  in all.
- **The deadline index.** The router read every session's deadline for
  each datagram, to find the next one and what was due. A session's
  deadline changes only in its own calls, so the router now reads it as
  each call ends, under the same guard as the call, and keys the session
  by it in a sorted set. Finding the next deadline and what is due reads
  no session. `Router::poll_timeout` takes `&self` again.
- **Recording marks in order.** The UDP owner marked the recording at
  once for receiver loss, a full queue, an abnormal end and a feed
  panic, so a mark meant for the file a queued item was about to start
  (a codec epoch change, #77) landed on the one before it, and the new
  file finished complete. The marks now travel in the ingest queue
  (`Item::Marks`), and the ingest applies each to the recording current
  when it reaches it. A mark that finds no room waits in the feed and
  goes ahead of the next item that fits. Any the feed still holds when
  it goes are applied after the rest of the queue. While a mark waits,
  every item is refused as the queue being full, so none can go in ahead
  of it when the ingest frees a slot. Marks the ingest raises itself (over
  the rate cap, a refused push, a panic) were in order already. The rule
  is stated once, in
  [Which recording a loss marks](#which-recording-a-loss-marks).
- **Accept errors.** RTMP and the scoped control API ended on a failed
  accept, as WHIP did before part 1. Every tokio listener now takes
  connections through `accept::next`, which logs the error and tries
  again after 100 ms. A failure that lasts is logged once a second per
  listener at most, with how many were left out.
- **The log-capture flake.** The publish-auth log test sometimes missed
  its line with the server's tests running in parallel. Its subscriber
  was the thread's own (`set_default`); while that is the only
  dispatcher, tracing-core 0.1 caches a callsite's interest from
  whichever thread reaches it first, and another test's thread, with no
  subscriber, caches "never". Captures now go through one process-wide
  subscriber, installed once, that writes only for threads holding one
  (`log_capture`).
- **`SAPFLOW_SEGMENT_COUNT`** in `--help` now says the playlist keeps
  more while that many segments would last under three target
  durations: up to 256 entries, with at most 64 MiB of media past the
  count.
- **A3.7 as invariants.** The session harness sends checks that fail
  MESSAGE-INTEGRITY and holds that a tuple never validated gets nothing
  for an unauthenticated datagram, and that a check re-sent from another
  tuple while its ID is remembered draws nothing. A new router harness
  and fuzz target (`whip_router`) runs two publishers' sessions in one
  router with four strangers sending raw bytes, corrupted checks and
  copies, and holds: every tuple at most four times what it sent, across
  sessions; nothing to a stranger that has sent only its own bytes; the
  deadline index exact; every owned tuple's owner live; a closed session
  gone. Over real UDP, a fresh address sending unauthenticated STUN,
  DTLS, RTP and random bytes, and a copy of a live check, draws nothing.
  This is the packet-capture claim held in process, not a capture of the
  wire.
- **Checked by mutation.** With each change undone in turn, its test
  fails: the per-address and slow-offer checks, the throttle's place,
  the pending caps, a scanning `poll_timeout` (other sessions' deadline
  reads went from 40 to 2040), and, in ICE, answering a copied check or
  one that fails MESSAGE-INTEGRITY.

| Claim | Test | Status |
|---|---|---|
| RTMP and the control API go on after an accept error | `rtmp::tests::an_accept_error_does_not_end_the_listener`, `publish_control::tests::an_accept_error_does_not_end_the_listener` | Met in process (an injected accept failure, not a real one) |
| A test's log capture sees its thread's events whatever other threads reach first | `log_capture::tests::a_callsite_another_thread_reached_first_is_still_captured`; `publish_auth::tests::neither_the_password_nor_the_url_reaches_logs_or_refusals` | Met; the probe failed in 3 of 3 runs alone before the change |
| A3.7: past 32 signalling connections one is closed at once; one address holds at most 8 | `whip::tests::past_the_signalling_connection_cap_a_connection_is_closed`, `whip::tests::one_address_holds_at_most_its_share_of_the_signalling_slots` | Met in process (caps set small) |
| A request still arriving 5 s after the connection gets `408` | `whip::tests::an_offer_that_arrives_too_slowly_gets_408` | Met in process (1 s) |
| A throttled address gets `429` before its offer is read or parsed | `whip::tests::a_throttled_address_is_refused_before_its_offer_is_read` | Met in process |
| A3.7: pending sessions are capped in all and per publisher address; one that connects or ends gives its place back | `whip::tests::pending_sessions_are_capped_in_total_and_per_address`, `whip::tests::a_connected_session_no_longer_counts_as_pending` | Met in process (caps set small) |
| Finding the next deadline and what is due reads no session; `handle_timeout` runs only the sessions that are due | `router::tests::media_to_one_session_reads_no_other_sessions_deadline`, `router::tests::the_deadline_index_follows_every_session`, and the index checked after every step of the router tests and the router harness | Met |
| A mark raised behind a queued item that rolls the recording lands on the new file; one with no room at the end still lands | `whip::tests::a_mark_raised_behind_a_queued_roll_lands_on_the_new_recording`, `whip::tests::a_mark_with_no_room_at_the_end_still_reaches_the_recording`, and through the real ingest task `whip::tests::the_ingest_applies_held_marks_and_gives_back_the_place_as_it_ends` | Met in process |
| No item goes ahead of a mark waiting for room | `whip::tests::an_item_never_goes_ahead_of_a_held_mark` | Met in process |
| A `POST` cancelled before its session reached the router gives its pending place back | `whip::tests::the_ingest_applies_held_marks_and_gives_back_the_place_as_it_ends` | Met in process |
| The per-address caps count an IPv6 address by its /64 and an IPv4 address whole | `whip::tests::the_per_address_caps_count_ipv6_by_its_64`, `whip::tests::address_keys_are_an_ipv4_address_or_an_ipv6_64` | Met in process |
| A failed accept that lasts is logged once a second per listener | `accept::tests::failed_accepts_are_logged_once_a_second` | Met |
| A3.7: unauthenticated STUN, DTLS and random datagrams from a fresh address draw nothing | `whip::tests::a_fresh_address_draws_nothing` (real UDP), the session and router harnesses (`fuzzing::tests::unauthenticated_checks_draw_nothing`, `router_scripts_hold_the_invariants`) | Met in process; no packet capture |
| A3.7: a captured check re-sent from a fresh address draws nothing once its original has arrived, while its ID is remembered | `whip::tests::a_fresh_address_draws_nothing`; the session harness's oracle, over its seeds and mutations | Met in process |
| A3.7: any mix of re-sent checks and copied SRTP from an address draws at most four times what it sent | the session harness (per tuple) and the router harness (per tuple, across sessions) | Met in the harnesses and the fuzz targets |
| A3.7: a session with no completed handshake is gone 10 s after its `201`; one without consent checks 30 s after the last | `tests::handshake_deadline`, `tests::consent_expires_30_s_after_the_last_check` (sapflow-whip); `whip::tests::a_handshake_timeout_releases_with_no_callback` (server, 1 s) | Met in process |
| A3.7: each cap in [Concurrency and resource bounds](#concurrency-and-resource-bounds) refuses at its limit | Mapped here: signalling and pending caps (above), ICE-TCP's (`whip::tcp_tests`), the offer size (`whip_request::tests::routes_and_methods`, 413), RFC 4571 frame size (`framing::tests::too_long_frame_ends_the_stream`, `whip::tcp_tests::a_frame_over_the_cap_ends_the_connection`), the router's session cap (`router::tests::insert_refuses_past_the_cap_and_duplicates`), the receiver's event queue (`sapflow-rtp`'s `the_event_queue_is_bounded`), the H.264 depacketiser's buffers (`buffers_never_pass_their_bounds`), DTLS flight faults (`sapflow-dtls`'s `client_flight_faults_are_refused` and `unauthenticated_flight_faults_are_refused_silently`) | Partial: the reorder buffer, the start hold, RTCP size, queued feedback, transport-cc and DTLS message size are bounded in their crates but not mapped to a refusal test here |

- **Left open after W3c part 2b.**
  - The packet-capture form of A3.7, on the wire.
  - The bounds the table above leaves unmapped.
  - The end-to-end privacy check (`scripts/whip-e2e.js`) does not look for
    127.0.0.1 on its own, since the server's listeners log it; it checks
    the publisher's address with its port. A run from a non-loopback
    address would check the address alone.
  - WHIP's recording marks are reported under the SRT- and RTMP-named
    callback codes (`srt-unrecovered-loss` is not used, but
    `srt-ingest-queue-full`, `srt-timeout` and `rtmp-protocol-error` are,
    beside `media-loss`). The codes are part of the v4v contract, so they
    stay as they are until the v4v integration.
  - A cap on how often a publisher may change codec epoch, which belongs
    to the muxer.
  - Marks cost queue room. Each mark is one ingest queue item (it carries no
    bytes, and while the queue is full the held marks collapse to one per
    reason), so continuous Opus loss-fill adds an item a packet. While the
    ingest frees about one slot per push under saturation, each freed slot
    goes to a mark and the media is refused, so a saturated session drops
    more media while the queue drains, then resumes with it empty. That loss
    is counted and marked.
  - A muted video section draws a PLI every second: `sapflow-rtp` asks
    again every `keyframe_retry` while it waits for an IDR. That case has
    no test yet. The per-tuple bound holds whatever happens, since a send
    over budget is dropped; what the budget decides is whether each PLI
    goes out, which depends on the publisher's sender reports and checks
    keeping its tuple's budget up.
  - Eviction memory. A tuple validated again starts with no media, so a
    publisher that comes back after being pushed out is first in line to
    go again. Consider keeping a tuple's last media time across
    re-validation, in a small bounded memory of evicted tuples. No test
    yet covers an honest NAT rebinding or an honest pair move with the
    table full; add both.
  - A publisher's `close_notify` can be lost. DTLS is taken only from the
    selected tuple but sent to the send tuple, so once they differ a
    `close_notify` from the media tuple is dropped. A graceful end should
    rely on `DELETE` and the media timeout, not on it.
- **Left to W3d.** PROXY protocol v2 and the TCP listener: built in W3d,
  below, with the partial-header timeout, a decision on LOCAL, the note on
  ports, and `parse_trusted` on every connection.

Implementation notes (W3d, 11 November 2026):

- **Tuples.** `sapflow_whip::Tuple` gained `connection`: 0 for UDP, and for
  TCP the listener's number for the connection, never reused while the
  process runs. A TCP tuple is `Tuple::tcp(publisher address, number)`.
  The address alone could not name a connection: a PROXY header can repeat
  one, and a port is reused after a close. Tuples compare transport,
  address and number, so a TCP tuple never equals a UDP one.
- **Session and router unchanged.** TCP has its own handshake, so a source
  cannot be spoofed on it except through the trusted proxy; the rules are
  kept anyway, the 4x per-tuple budget included. A copy of a check or of
  SRTP sent on another connection lands on that connection's own tuple, so
  it cannot take or pollute the publisher's. The budget counts packets on
  both sides, not their length prefixes.
- **The listener** (`whip_tcp.rs`, with the sans-IO front in
  `whip_tcp_front.rs`):
  - one task accepts; past 128 connections a new one is closed at once;
  - one task per connection reads 4 KiB at a time. With PROXY protocol v2,
    a peer other than the trusted proxy is closed before a read, and
    `parse_trusted` reads the header within 5 s of accept. A PROXY header
    gives the publisher's address; LOCAL is closed. Then the per-address
    cap (32) applies, keyed on that address. Frames (at most 1500 bytes; a
    longer one ends the connection) go to the UDP owner as
    `Tuple::tcp(address, number)`;
  - the UDP owner takes them through `whip.rs`'s own receive path, so only
    authenticated SRTP and SRTCP count against the bitrate cap, as for UDP.
    Its sends to a TCP tuple go into that connection's queue (256 frames,
    256 KiB, framed) with `try_send`; a full queue, or a connection that
    has gone, drops the packet and counts it. A TCP tuple never falls
    through to the UDP socket;
  - a connection closes when nothing has been sent back to it within 10 s
    of its start, or within 30 s of the last frame sent back. Sapflow sends
    nothing to a tuple whose check has not passed MESSAGE-INTEGRITY, so
    these judge by what the session answered, not by what the peer sent.
    One write may take 5 s;
  - a failed accept is logged and retried after 100 ms, as on the
    signalling listener.

  The hook in `whip.rs` is one `select!` arm, the send dispatch and the
  bound listener in `Sockets`. The limits are constants (`whip_tcp::Limits`),
  not settings; tests set them small.
- **LOCAL.** Closed once its header is in, no frame read (see Connectivity).
- **Fuzzing.** `whip_tcp_front`: a mode byte picks a direct connection or
  PROXY v2 from the trusted proxy (as itself or IPv4-mapped) or another
  peer, and the stream is cut two ways in pushes of at most 4096 bytes.
  Both must give the same frames, address and close; another peer is
  refused unread; frames are non-empty and at most 1500 bytes; a direct
  connection's frames are exactly the RFC 4571 decoder's; behind the proxy,
  frames come only after a PROXY header, whose canonical source is the
  address, and LOCAL or a refused header gives none. Eight synthetic seeds;
  a seed replay test and a fixed-seed mutation pass run with the unit
  tests. On the test host, built with `-s none` and
  `RUSTFLAGS="-Clink-arg=-undefined -Clink-arg=dynamic_lookup"`, it ran
  7,474,458 times in 121 s from the seeds with no crash. Every fuzz
  target builds that way (38).
- **End to end** (`scripts/whip-e2e.js --transport tcp|proxy`, headless
  Google Chrome 157 on the test host, loopback, ports 47400 to 47447). The
  answer advertised only a TCP candidate, so ICE-TCP was the only way in:
  - **Direct** (`tcp 127.0.0.1:47406`): the nominated pair was Chrome's
    active TCP candidate (peer-reflexive) to our passive one. Chrome opened
    5 connections, one per local candidate. hls.js played 10.1 s at
    640x360 (206 frames decoded, none dropped). The recording decoded 246
    H.264 frames at 640x360 and 609 stereo Opus frames, and was finished
    complete; the session ended `Closed` with `lost=0`.
  - **Longer than the timeouts** (`--seconds 60`, direct): the session ran
    about 79 s (3,944 Opus frames recorded) and ended `Closed`, `lost=0`,
    complete. All 5 connections stayed open until Chrome closed them: none
    closed idle, so Chrome kept checking its spare pairs and they were
    answered. hls.js stalled in that run on the SPS change below.
  - **Through a PROXY v2 relay** (`tcp 127.0.0.1:47427`): a test-only Node
    relay, written from the specification, prefixed each connection with a
    PROXY v2 header and forwarded it from `::1` to the listener on
    `[::1]:47426`, which trusted only `::1`. The browser's `POST` came from
    127.0.0.1, so it was not taken as the proxy's. The pair was again
    active to passive TCP. 10.1 s played at 640x360 (205 decoded, none
    dropped); the recording decoded 247 H.264 frames at 640x360 and 613
    Opus frames, complete, `lost=0`.
  - **Privacy** in both: the trace log held none of 54 literals: the
    token, the offer's addresses, ports and mDNS names, and the
    publisher's 5 real TCP ends (address and source port, from `lsof` on
    sapflow or from the relay; the run fails without them, since the
    offer's active candidates say port 9). The check first caught a
    planted token.
  - **UDP** still passes after the change: 10.0 s at 640x360, 205 frames
    decoded, none dropped; recording 243 H.264 and 609 Opus frames.

  These figures are from the final build; earlier builds of the branch
  gave the same results.
  - **Runs that failed.** Chrome changed its SPS mid-stream to 480x270 in
    3 of 6 direct runs, 2 of 4 relay runs and 1 of 4 UDP runs, mostly
    while the test host's load average was up to 331 from other jobs, once
    at about 8. `sapflow-hls` keeps the first SPS (its warning says so),
    and hls.js decoded 4 frames and stalled. The recordings still decoded
    (249 to 584 frames at 480x270) and were complete. It happened over UDP
    too, so it is not the transport's, and it belongs to `sapflow-hls`;
    whether TCP makes Chrome lower its resolution more often is not
    settled by so few runs.
  - **Loopback artefact.** Over UDP on loopback, about 200 sends a run fail
    with `Can't assign requested address`: Chrome's checks from its
    non-loopback host candidates reach the socket bound to 127.0.0.1,
    which cannot answer them. This predates W3d; the debug line now gives
    the error.

| Claim | Test | Status |
|---|---|---|
| A TCP tuple names its connection: a UDP path or another connection from the same address is another tuple, is not validated, and its media reaches no session | `tcp_tests::a_session_over_framed_tcp_aead_aes_128_gcm` (sapflow-whip), `tcp_tests::a_second_connection_is_its_own_pair` | Met in process |
| A whole session over RFC 4571 frames cut at awkward offsets both ways, both SRTP profiles: exactly the access units and audio sent, feedback back over the connection, the check's XOR-MAPPED-ADDRESS the connection's address, the budget dropping nothing | `tcp_tests::a_session_over_framed_tcp_aead_aes_128_gcm`, `tcp_tests::a_session_over_framed_tcp_aes_cm_hmac_sha1_80` | Met |
| The server over ICE-TCP: `POST`, ICE, DTLS and SRTP on one connection, media in the playlist, `DELETE` 200, and nothing sent over UDP to the publisher's address | `whip::tcp_tests::a_publisher_reaches_the_stream_over_ice_tcp` | Met in process (GCM) |
| PROXY v2 from the trusted proxy: the header's source is the publisher's address, canonical, and the session connects | `whip::tcp_tests::a_proxy_v2_header_from_the_trusted_proxy_gives_the_publisher_address`, `whip_tcp_front::tests::the_header_source_is_the_client_and_frames_follow_it`, `whip_tcp_front::tests::an_ipv4_mapped_proxy_is_still_the_proxy_and_its_source_canonical` | Met |
| Any other peer is dropped before a byte is read | `whip::tcp_tests::any_other_peer_is_dropped_unread`, `whip_tcp_front::tests::any_other_peer_is_refused_unread`, the `whip_tcp_front` target | Met |
| LOCAL is closed and no frame on it read | `whip::tcp_tests::a_local_header_is_closed_without_reading_frames`, `whip_tcp_front::tests::local_is_refused_once_its_header_is_in` | Met |
| A partial header closes at the header timeout (5 s) | `whip::tcp_tests::a_partial_header_times_out` (at 300 ms) | Met |
| Past the connection cap (128) a connection is closed at accept, and a slot frees when one closes | `whip::tcp_tests::past_the_connection_cap_a_connection_is_closed` (at 2) | Met |
| Past the per-address cap (32), keyed on the PROXY header's source, a connection is closed; another address is not. A direct connection is keyed on its TCP peer by the same code, untested | `whip::tcp_tests::past_the_per_address_cap_a_connection_is_closed` (at 1) | Met |
| A connection never answered closes at 10 s, whatever it sends; one answered then left quiet, at 30 s | `whip::tcp_tests::unanswered_and_idle_connections_close` (at 300 ms each) | Met |
| A frame over 1500 bytes ends the connection | `whip::tcp_tests::a_frame_over_the_cap_ends_the_connection`, `whip_tcp_front::tests::a_frame_over_the_cap_ends_the_connection` | Met |
| A connection's send queue is bounded in frames (256) and bytes (256 KiB); past either, and for a connection that has gone or a packet over 1500 bytes, the packet is dropped and counted | `whip_tcp::tests::the_send_queue_is_bounded_in_bytes_and_frames` (at 4 frames, 3006 bytes) | Met. That the owner never waits on a connection follows from `try_send`; no test stalls a reader to show it |
| The front's outcome does not depend on how the stream is cut | the `whip_tcp_front` target; `whip_tcp_front::tests::seeds_hold_the_fuzz_checks` (6 inline seeds, 500 mutations each), `whip_tcp_front::tests::committed_seeds_hold_the_fuzz_checks` | Met for a 121 s run (7,474,458 inputs, no crash); CI's fuzz job has not run it yet |
| Configuration refusals and the TCP settings | `config::tests::whip_is_off_unless_its_address_is_set` | Met |
| A3.1 over ICE-TCP: headless Chrome publishes with only a TCP candidate, directly and through a PROXY v2 relay; hls.js plays; the recording opens | `scripts/whip-e2e.js --transport tcp`, `--transport proxy` | Partial: Chrome 157 on loopback, figures above. Other browsers, and A0.3 (a public address on 443, UDP blocked), are open |
| A3.6 over ICE-TCP: the trace log holds no token, offer address, port or mDNS name, or the publisher's real TCP ends | the same runs | Met for those runs (54 literals each) |

Not claimed, because nothing tests them: the 5 s write timeout, the retry
after a failed accept, the per-address cap on a direct connection, and
that the inbound queue's back-pressure stays with the slow reader.

- **Left after W3d.**
  - A0.3: a run against a public address on 443 with UDP blocked, for each
    browser target and OBS.
  - A closed connection is not reported to its session, which sees a path
    gone quiet and ends by consent or the media timeout (30 s) unless
    another path carries on. Ending, or failing over, at once when the
    session's send tuple closes would be quicker.
  - Without PROXY protocol, a proxy in front makes every connection the
    proxy's, under one per-address cap: use v2 behind a proxy.
  - The limits are constants. The total does not follow
    `SAPFLOW_MAX_PUBLISHERS`; at 5 connections a Chrome publisher, 128
    serve about 25 at once.
  - The `whip_session` target still uses UDP tuples. The session treats
    tuples as opaque, so it reaches no new state through TCP, but a TCP
    mix there would show it.
  - CI's fuzz job has not run `whip_tcp_front` yet.
  - The mid-stream SPS change above, in `sapflow-hls`.

### W4: qualification

- **A4.1 Loss.** Apply 1%, 5% and 10% random loss with added jitter, with
  the userspace loss proxy of [srt-loss-method.md](srt-loss-method.md)
  (`srt-loss-proxy`, which now has `--jitter-ms` and `--protocol whip`), the
  same seeded profile for both protocols. The owner decided on the proxy in
  place of Linux `netem` in writing on 12 November 2026: WHIP carries STUN,
  DTLS and SRTP on one port, and the proxy impairs only SRTP and SRTCP. At
  the chosen default `SAPFLOW_WHIP_JITTER`, WHIP must leave no
  more frames unrecovered than the SRT receiver with its latency set to the
  same value, on the same loss profile. Fails otherwise, unless the user
  accepts the difference in writing.
- **A4.2 Cost.** CPU and memory per WHIP publisher, measured at the bitrates
  in [benchmarks.md](benchmarks.md) beside the RTMP and SRT publishers on the
  same machine, must be no higher than the SRT publisher's. Fails otherwise,
  unless the user accepts the difference in writing. DTLS, SRTP and ICE add
  work that SRT does not do, so a failure here is a decision point, not
  necessarily a defect.
- **A4.3 Physical devices.** An iPhone (Safari) and an Android phone (Chrome)
  each publish for 30 minutes over Wi-Fi and mobile data, switching network
  at least twice. Fails on:
  - any stop the publisher did not ask for;
  - a switch that is not back live within `SAPFLOW_RECONNECT_GRACE`;
  - a recording missing anything other than marked loss.
- **A4.4 Review.** An independent review of `sapflow-dtls` and of SRTP in
  `sapflow-rtp` is recorded, with every finding resolved or accepted in
  writing. A review by the author, or by an agent of the same session, does
  not count.
  - Status, 15 November 2026: **met on the narrowed scope.** Round 8, on
    `35607aa`, found no in-scope issue. Reviewed in eight rounds,
    recorded in
    [the A4.4 record](whip-evidence/a4.4-security-review-2026-11-12.md).
    The findings of rounds 1 to 3 are fixed. Round 4's four
    handshake-availability findings, which the owner decided on 15
    November 2026 are to be fixed before WHIP faces users, are fixed in
    `355e2ab`, `004282e`, `1204189` and `74513ab`, and round 5 found them
    closed. Round 5's one finding (P2, a shared retransmission budget that
    brought the handshake timeout forward) is fixed in `9bea2ac`, and round
    6 found it closed. Round 6's one finding (P2, a hello without a valid
    cookie that moved the expected seq on, with the cookie exchange on) is
    fixed in `ad0d3ee`, and round 7 found it closed. Round 7 found two
    more P2s (13 and 14), both in the cookie exchange only. The owner
    decided on 15 November 2026 that A4.4 covers `sapflow-dtls` as WHIP
    builds it, without the experimental, off-by-default `hello-verify`
    feature that now holds the cookie exchange, plus SRTP; 13 and 14 stay
    open against that feature, outside A4.4. Round 8 reviewed that
    scope and found nothing.
    The owner accepted the residuals the record states as inherent in
    writing on 15 November 2026.

### Qualification status (12 November 2026)

Evidence: [whip-qualification-2026-11-12.md](whip-evidence/whip-qualification-2026-11-12.md)
(first round) and
[whip-qualification-2-2026-11-12.md](whip-evidence/whip-qualification-2-2026-11-12.md)
(second round, with the owner's written decisions of 12 and 15 November
2026), on the test
host (Apple M4, macOS 26.6.2), headless Chrome 157, OBS 32.0.4 and FFmpeg 8.1.
[The client retest](whip-evidence/whip-client-retest-2026-11-15.md) of 15
November 2026 reran Chrome, Firefox, Safari and OBS against main, and A4.1's
loss runs at the 400 ms default against SRT at 200 and 400 ms.

| Claim | Test | Status |
|---|---|---|
| A3.8: a browser's audio is within 40 ms early and 60 ms late of its video, in HLS | `scripts/whip-sync.js`: a canvas flash and a WebAudio click in the page (Chrome's file capture stalled after a few frames), 10 runs over UDP and 10 over ICE-TCP; FFmpeg 8.1 as the reference, 10 runs | **Met** with the 4 s start hold: Chrome 157 20 of 20 within, audio -0.6 to +17.5 ms, every run aligned by sender reports, 3.46 to 4.02 s after it connected; FFmpeg 0 to 0.5 ms, aligned at once. With the earlier 1.5 s hold, 17 of 20 (every Chrome run aligned by arrival time, the worst -49.3 ms), which the owner's decision to raise the hold settled. Time to ready: Chrome 5.6 to 7.6 s (5.6 to 6.8 before), FFmpeg 1.6 s, unchanged |
| A3.9: `scripts/smoke.sh` covers WHIP alongside SRT and RTMP | `scripts/smoke.sh` (`whip_smoke`): FFmpeg's WHIP muxer publishes; 401 for a missing and a wrong token, the token not logged; LL-HLS with H.264 and Opus decodes; publish callback; `DELETE` ends the session, unpublish callback, the recording decodes. CI installs a pinned static FFmpeg 8.1.3 for it (`SMOKE_WHIP_FFMPEG`) | **Met**, locally and in CI (PR #81, merged as `9a6092c`: the pinned FFmpeg passed its SHA-256 check and the three WHIP checks passed) |
| A3.10: whether OBS answers PLI with a keyframe | `scripts/whip-obs.js`, a dedicated OBS profile restored after each run; keyframe requests and arrivals from the server's debug log; OBS's own interval set to 10 s (7 s once), PLI every 2 s or none (control) | Recorded: **no**. OBS's keyframes followed its own interval (9.95 to 10.04 s apart, or 7.0) in every run, whether asked every 2 s or not. It answers NACKs, resending on the original SSRC (1495 repeats at 5% loss), so it does read Sapflow's RTCP. With 10 s keyframes and 5% loss, a frame NACKs could not repair cost up to 10 s of video |
| A3.10: whether OBS changes its sending rate on REMB or receiver reports | `scripts/whip-obs.js` with a server built `--features test-feedback` and armed by `SAPFLOW_TEST_WHIP_FEEDBACK`: reports claiming 25% loss, or REMB at 500 kbit/s (answering `goog-remb`), from 20 s; headless Chrome (`scripts/whip-rate.js`) as the control | Recorded: **no** on either. OBS stayed at 2.50 to 2.53 Mbit/s; the same stimuli took Chrome's target to 30 and to 416 kbit/s within 2 s |
| A4.1: no more frames unrecovered than SRT at the same wait and latency, on the same loss | `scripts/whip-loss.py` through `srt-loss-proxy` (the owner's decision): 1%, 5% and 10% random loss, 0 to 20 ms jitter, 30 ms each way, five seeds; SRT latency and WHIP's wait both 200 ms; Chrome 157 as the WHIP publisher, since FFmpeg's WHIP muxer does not retransmit | **Not met** at 5%: 83.0 frames unrecovered against SRT's 6.8 (t 9.73). At 1%, 9.4 against 2.0 (t 1.28, no difference worth claiming); at 10%, 50.8 against 130.8 by count but 19.8% against 14.5% of the frames each sent (Chrome cut its frame rate). WHIP was left with 3 to 9 packets its NACKs did not repair at 5%, SRT with 0 or 1. Not the jitter: without it, 48.0 against 6.0 (t 7.35), and with jitter that keeps order, 165.0 against 42.0 (t 8.34); the jitter's reordering is what made libsrt's 6700 retransmissions. Parked by the owner on 15 November 2026: NACK repeats sooner than every 1.25 round trips at the same wait, and a 400 ms wait, are to be measured at 5% loss before WHIP faces users. Measured in [the A4.1 retest](whip-evidence/whip-a41-retest-2026-11-15.md): with a 400 ms wait, 1.4 frames unrecovered against SRT's 27.0 at the 5% headline profile (t -2.72), and no difference worth claiming on the other two 5% profiles. **Accepted by the owner** on that evidence on 15 November 2026 ("Default 400 ms"), and the default is now 400 ms. Not a pass by the rule: SRT stayed at 200 ms latency, so WHIP had twice SRT's wait, and SRT at 400 ms was not measured. The cost is up to about 200 ms more ingest latency behind a gap |
| A4.2: CPU and memory per WHIP publisher no higher than SRT's | `scripts/whip-cost.py` (benchmarks.md section B for SRT, RTMP and WHIP; 1, 10 and 50 publishers, three rounds; the verdict rule fixed before the numbers), on macOS, then again in a Linux container (`scripts/whip-cost-linux.sh`) | Memory: the owner accepts WHIP's (about 1 MB a stream over SRT) in writing, 12 November 2026. CPU, in a Linux container (27 of 27 runs, none skipped): WHIP/SRT per stream 0.74 to 0.84 at 1 stream and 0.83 to 0.96 at 50, so **met** there; at 10 streams 0.75, 0.83 and 1.11, so the rounds disagree; the owner accepted it on 15 November 2026. WHIP was below SRT in 8 of 9 rounds |

### W5: documentation

The README's "When to choose mediamtx instead", [comparison.md](comparison.md)
and the [v4v contract](v4v-contract.md) change only when W4 passes. Until then
they describe what ships.

## Open decisions

| Decision | Settled by |
|---|---|
| `transport-cc` in v1 | Provisionally yes from desktop Chrome; A0.4 on the other targets |
| Whether ICE-TCP is worth carrying | A0.3 against a public address on 443 |
| Default `SAPFLOW_WHIP_JITTER` | **Decided** by the owner on 15 November 2026: "Default 400 ms", on [the A4.1 retest](whip-evidence/whip-a41-retest-2026-11-15.md) (at 200 ms WHIP left more frames unrecovered than SRT at 5% loss). SRT's latency stayed 200 ms in the comparison, and the wait adds up to about 200 ms of ingest latency behind a gap. The 30 ms NACK repeat stays an experimental setting; the default repeat (RTT and a quarter, at least 5 ms) is unchanged |
| RustCrypto or `ring` | A4.2, measured 12 November 2026 (CPU met at 1 and 50 streams in a Linux container and accepted by the owner at 10 on 15 November 2026; memory accepted). Not decided here |
| Accepting another video codec for phones without H.264 | A0.5, and would need transcoding downstream |
| Opus to AAC inside sapflow | Decided no (10 November 2026). Revisit if WHIP is used without a downstream converter |
| ICE restart via `PATCH` | Physical results in A4.3 |
| Defaults for `SAPFLOW_WHIP_STALE` and `SAPFLOW_WHIP_OPUS_MAX_BITRATE` | A3.3, A0.7 and A4.3 |
| A3.8: a longer start hold for WHIP, a correction to the first agreeing reports after an arrival start, or accepting the arrival offset | Decided 12 November 2026: the hold is 4 s |
