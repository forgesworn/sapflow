# Unreleased

Notes for the release after 0.2.0-rc.1.

## Concert continuity

- An admitted RTMP publisher can reconcile a limited AAC tail after a
  reconnect. On a graceful stop the server seals the last complete audio
  part before offering a final receipt. A new process starts a new epoch.
  Never infer successful recording or listener playback from a receipt.
  See [the V4V contract](../v4v-contract.md).
- For mixed H.264 and AAC over SRT, enable `SAPFLOW_TS_CONCERT_AUDIO=1`
  before starting a performance to favour intact music when video
  keyframes arrive late. Allow for the longer initial segment target.
  Keep the files either side of an audio-only interval. Check for a
  track change before declaring a missing recording. See the
  [limits and rehearsal procedure](../reference.md#concert-audio-over-ts).
- When testing an upgrade, retain the previous executable and a private
  copy of the recording and callback state. Replay a pending callback
  against a disposable endpoint and verify the first and last packet
  of an old recording, then make and decode a fresh take. Stop accepting
  new publications before rollback. Never run two instances against the
  same writable state.
- The [comparison procedure](../concert-comparison.md) measures native
  RTMP recording and HLS output against two separate FFmpeg builds.
  Qualify the actual proxy, player, adaptive encoder and replay worker
  separately before increasing a show's audience limit.

## Container image

- The image's server is now built with profile-guided optimisation: the
  build stage trains an instrumented server on generated SRT and RTMP
  traffic on loopback, then builds again with that profile
  (`scripts/build-pgo.sh`). On hosted Linux x86-64 runners the
  profile-guided server used 8% less CPU for SRT ingest (12 publishers at
  6 Mbit/s, four paired trials, ratios 0.911 to 0.933) and 2 to 11% less
  for HTTP serving, with peak RSS no higher. The server taken from the
  image itself measured 5% less SRT ingest CPU than the image built
  without it (median of four pairs, ratios 0.914 to 1.000), peak RSS
  unchanged. The image takes about three times as long to build. `docker build --build-arg PGO=0` builds the
  server once, as before.

## sapflow-client

- The MPEG-TS muxer that the SRT publishers use writes each PES
  continuation whose bytes lie in one piece straight into the output chunk,
  instead of building a packet for the `mpeg2ts` writer; first packets,
  tables, PCR packets and continuations across two pieces still go through
  the writer. The bytes are unchanged (the same hash over 5.6 GB of four
  benchmark workloads, and a test against the writer for every payload
  length and continuity counter, four PIDs and every flag). On the M4, time per sample
  fell to 0.76 of before for 320-byte AAC, 0.26 for 8.5 kB H.264 and 0.20
  for a 512 KiB keyframe.
- `MuxStats::packet_payload_copy_bytes` and `writer_payload_copy_bytes`,
  exported by sapflow-ffi among the SRT diagnostics, now count only the
  bytes that take the writer path, since the direct path does not copy
  them through the dependency.

## sapflow-hls

- The RTMP server passes owned AVC messages to `FlvIngest::video_owned`.
  Compact, correctly framed slices can keep their original memory until
  the part closes. The existing `video` entry point still accepts borrowed
  tags and reuses up to 128 KiB for large keyframes.

- [fmp4-kit](../fmp4-kit.md) writes live and recorded MP4. The muxer
  reuses sample storage and retains exact allocation accounting.
  The new opt-in `fmp4::encode_live_part` shares mixed payloads. The low-level
  writer refuses unknown and repeated active track IDs.
- Mixed RTMP keeps one recognised AAC-LC packet up to one frame before
  the initial keyframe, capped at 8 KiB. Audio arriving before the second
  picture and the first aligned sample after reconnect are preserved.

- `fmp4::recorded_prefix` reads a recording file as the recorder writes
  it and returns its decodable prefix: the whole `moof` + `mdat` fragments
  and where their media ends, by the writer's own rule. It reads only box
  headers and `moof` boxes, and stops at a partial fragment, a zero-filled
  tail or anything that is not one of ours. The `moof` parsing is shared
  with `rebase_part_for_file`, unchanged in behaviour. The new fuzz target
  `recorded_prefix` runs under ASan in CI; locally it ran 21.9 million
  inputs with debug assertions and without ASan, through a throwaway
  harness, with no failure.
- `RuleCheck::default()` now enforces the live window (RFC 8216bis 6.2.2's
  segment rule), so it rejects some renders that rc.1 accepted. It also
  accepts short `INDEPENDENT=YES` parts in a segment whose every part is
  independent, which rc.1 rejected. A muxer
  whose 64 MiB byte cap cut its window short says so through
  `Muxer::window_byte_capped()`; pass that to
  `RuleCheck::check_with_byte_cap`.
- The muxer keeps more than `MuxerConfig::segment_count` segments while
  removing one would leave the playlist lasting less than three target
  durations, up to `muxer::MAX_WINDOW_ENTRIES` (256) entries and 64 MiB
  beyond the count. AAC output changes only where the count alone fell
  short of that.
- With a retention pool (below), a part stays fetchable through
  `Muxer::part` for three target durations
  of published media after the playlist stops listing it (RFC 8216bis
  6.2.2's part rule), up to 64 MiB and `muxer::MAX_RETAINED_PARTS` parts
  beyond the window. Past either cap, or when the retention pool is full,
  the oldest go early; `Muxer::parts_released_early()` counts them.
  Playlists and segments are unchanged; where segments leave a short
  window, more parts and their codec epoch's init are served than in rc.1.
  `playlist::RetentionCheck` checks the rule.
- With a retention pool, a segment that leaves the window stays fetchable
  through `Muxer::segment`, with its init, until its Availability Duration (its
  duration plus the longest playlist that listed it) has passed since it
  first appeared (RFC 8216bis 6.2.2); rc.1 dropped it at once, one segment
  duration early. It shares the 64 MiB, which counts a segment and its
  parts once, and is capped at `muxer::MAX_RETAINED_SEGMENTS` (1,024)
  segments; `Muxer::segments_released_early()` counts any that go early.
  `playlist::RetentionCheck` checks this rule too.
- Retention for these rules needs a pool, and is off without one: media
  then leaves with the window, exactly as in rc.1. Turn it on with
  `Muxer::with_retention_pool`, or `EsIngest`, `TsIngest` and
  `FlvIngest::with_retention_pool` or `with_fragment_budget` (all new and
  additive). What a muxer keeps is charged to the pool, not to the
  fragment budget: the budget's use is rc.1's, so retention never refuses
  live media. The server always gives a pool.
- The server creates the pool beside its fragment budget:
  `SAPFLOW_MAX_RETAINED_BYTES` (`--max-retained-bytes`), default 128 MiB.
  Fragment memory is `SAPFLOW_MAX_FRAGMENT_BYTES` plus this pool.
- After a stream ends, kept media stays fetchable only while the server
  keeps the presentation: set `SAPFLOW_RECONNECT_GRACE` (default 90 s) to
  at least a segment's duration plus the longest playlist for the rules to
  hold past the end.
- Opus audio beside AAC (#66), with timeline slew carried in audio-only
  Opus and the refusal order tested (#68). See `docs/whip-ingest.md`.
- An interrupt no longer drops what the muxer holds. At a codec epoch
  change, a reconnect or the end of a stream, the held video frame and the
  held audio frame are written into the run, and audio at or past that
  frame's time is kept: the video frame lasts as long as the frame before
  it, or until the end of the audio received, and audio past a full part
  goes in one short final part. What cannot fit is dropped and reported as
  `media_loss`, where rc.1 dropped it silently. New and additive:
  `Muxer::reconfigure_with_audio_at` ends a run at the next keyframe on a
  clock that carries on, without moving output time; `EsIngest` uses it for
  a mid-stream parameter-set change. A run after a cut opens its first part
  at its keyframe, so its program date is that keyframe's arrival.
  Video-led output changes at every interrupt, including the end of each
  stream; audio-only output and output with no interrupt are unchanged.
  The fragment budget's use moves with it at an interrupt, where more
  media is now kept. A cut on a continuing clock ends the old segment with
  its media, so `EXTINF` is the sum of its parts and a video pause before
  the new keyframe falls at the discontinuity. `RuleCheck` and
  `scripts/check-playlist.py` now check that sum, and allow a longer
  segment only when one of its parts is exactly `PART-TARGET` (a clamped
  stall, whose hole the next part's time carries). Audio stamped before
  the new keyframe that has to be dropped belongs to the old epoch: it is
  not in the new run's `media_loss` but counted by the new
  `Muxer::take_late_audio_loss`, and `Muxer::late_audio_epoch` says while
  it may still come. A library caller that records should drain
  `take_late_audio_loss()` after every push and interrupt and mark the
  recording of each epoch it names, and should hold the outgoing
  recording open, not finish it, while `late_audio_epoch()` names that
  recording's epoch; sapflow's server does both, and marks the old file,
  not the next one, `media-loss`. `Muxer::late_audio_dropped` counts the
  frames, and WHIP's session-end loss counts include them
  (`late_audio=`). A break or interrupt right after a frame clamped to
  `PART-TARGET` (a stall) now ends the segment with its media and resumes
  the next run there, for SRT and RTMP as for WHIP, where `EXTINF` used to
  include the stall's hole before the discontinuity. A recording's length
  (`segmentDuration` and the file's header) now comes from its parts' own
  timestamps (`fmp4::rebase_part_for_file_timed`), not their spans, which
  over-reported a file by a clamped stall's hole at such a break. Parts
  are held one part target past their three target durations after their
  tag leaves, since one call can seal more media after the muxer stamps
  the removal (an interrupt's short final part of audio). The first
  segment whose part tags the playlist lists never goes back, so a part
  tag once removed is never listed again (RFC 8216bis 6.2.1), even where
  the edge steps back at such a run end; `RetentionCheck` now fails on a
  tag listed again.

- A keyframe within 10 ms of `MuxerConfig::segment_min` now ends a video
  segment. OBS over RTMP floors its millisecond timestamps, so at 30 fps
  its keyframe a second in is stamped 999 ms; the first segment ran on to
  the next keyframe, 1.999 s, and fixed a target duration of 3 for the
  whole stream where SRT from the same OBS got 2. Players that hold back
  three target durations were 3 s further behind on RTMP.
- `MuxerConfig::window` (new, default none) bounds the window by time as
  well as by `segment_count`. Segment length follows the encoder's keyframe
  interval, so 24 segments of a publisher sending a keyframe every 8 s held
  192 s of media, and memory grew with bitrate times keyframe interval. With
  a bound, the oldest segment goes while the rest still last at least the
  bound, but the window never lists fewer than `LEADING_GAPS` (7) entries
  or less than three target durations: an 8 s interval under a 48 s bound
  keeps seven segments, 56 s. A window that `segment_count` already keeps
  shorter is unchanged. `MuxerConfig` has public fields, so code that builds
  one with a struct literal needs `..MuxerConfig::default()`.
- `Muxer::held_window_bytes` (new) says what the live window and the open
  segment hold, and `Muxer::projected_window_bytes` (new) estimates what
  the window will hold once full, from the completed segments, for a
  server's admission decision (`None` until a segment completes).

- `recording_index::RecordingIndex` (new) turns a finished recording into an
  ordinary MP4 without copying its media: fed each fragment as it is written,
  it gives the bytes to append (a complete `moov`, hidden in a `free` box) and
  the 16 to write over the old `moov` header last. It refuses what it cannot
  index and leaves the file as it is. `fmp4` now refuses a track fragment with
  a second `trun`, which this writer never makes. New fuzz target:
  `recording_index`.

## sapflow-rtp

- The timeline's start hold (`TimelineConfig::start_hold`) now defaults to
  4 s, up from 1.5 s. Headless Chrome 157's sender reports for both streams
  came 3.4 to 3.5 s after it connected, so with 1.5 s every Chrome session
  was aligned by arrival time, and 3 of 20 had audio more than 40 ms early
  (A3.8). A publisher whose reports come with its first packets, as
  FFmpeg's do, is still aligned at once. One that sends none waits 4 s for
  its first media. One above about 8 Mbit/s whose reports come late fills
  `max_hold_bytes` (4 MiB) before 4 s and is aligned by arrival time, as
  before.
- Test builds only (`testing`): `FeedbackHooks` and
  `Receiver::set_feedback_hooks` make receiver reports claim loss and add
  REMB (`rtcp::build::remb`), for A3.10.

## sapflow

- Finished recordings are now ordinary MP4s with one index, so a browser
  starts a replay and skips through it without reading the whole file. In a
  test at 50 Mbit/s, a 25-minute, 572 MB recording showed its first picture in
  under half a second in Chrome and WebKit; one of about the same size without
  the index took over 90 s. Recording itself is unchanged: files are still
  fragmented until they finish, and stay so if sapflow is killed, or the index
  cannot be written or would take too much memory. Consumers must accept both.
  After packets are lost inside a connection that stays up, WebKit now plays
  the later sound early, by about the length of the hole, as Chrome already
  did. See the [v4v contract](../v4v-contract.md#recording).
- WHIP video with a one-second keyframe request interval can now close
  a segment on a slightly early keyframe, reducing waits for live viewers.
  The default two-second request interval is unchanged.

- The health callback gains `transportDropped` for an SRT publisher: the
  packets the receiver has given up on since the connection began. Until
  now that count was logged only when the connection closed, so an encoder
  discarding media its uplink could not carry was invisible while the
  stream ran. Other transports leave the field out; the rest of the body
  is unchanged.
- The health callback gains three figures on how players were served since
  the previous report: `players`, an estimate of how many players' worth of
  media was sent; `playersBehind`, how much of that went to players well
  behind live; and `partDelayMs`, the longest a waiting player waited for
  sapflow once new media was published. Each is left out when it cannot be
  told, and the rest of the body is unchanged. They are totals for a stream:
  no viewer is identified (`docs/v4v-contract.md`).
- An SRT caller refused for sending no key material where encryption is
  required is now reported to the publish-auth app, in a request carrying
  `"srtKey":"missing"`, at most once per address every 30 s. The listener
  refuses such a caller before the app is asked, so until now an encoder
  set up without the passphrase retried for ever and nobody was told.
  sapflow ignores the answer.
- The health callback reports `bitrateKbps` 0 when nothing was published
  since the previous report, and logs a warning. It used to repeat the
  figure measured over the last segments however old they were, so a
  stream whose video never recovered from loss looked healthy for as long
  as the encoder stayed connected.
- A live `recordSegmentComplete` no longer holds up the other callbacks.
  It used to be sent on the one live queue with five seconds an attempt,
  while v4v copies and hashes the whole file before it answers: a long
  recording timed out and was sent again, and until it was done with (up
  to four attempts) every stage's `publish`, `unpublish` and `health`
  waited behind it. It still waits its turn in that queue, so a stage's
  `unpublish` is sent first, and is then passed to a sender of its own
  with up to ten minutes an attempt, as a recovered completion has. A stop
  waits for it within its deadline as before, and what is unanswered by
  then stays owed. The app can now hear a stage's next `publish` before
  the `recordSegmentComplete` of the stream that ended
  ([the v4v contract](../v4v-contract.md#the-callback)).
- The live publisher's request that sapflow sends the app again, when a
  newer publisher's claim would be refused while it sends, now carries
  `"recheck":"holder"`, and no other request does. An app can then answer
  it without rate-limiting it, counting its refusal against the address or
  reporting a failed attempt to the broadcaster, since its credentials are
  ones the app admitted before. Without it, an app that reports refusals
  to its broadcasters reported one for the old encoder at every key
  rotation, though nobody had tried a wrong key.
- A live publisher still sending keeps its stage. Without scoped
  sessions, a second connection with the same credentials used to take a
  live stream over at once, so anyone who read a stream key off the
  network (plain RTMP sends it in clear) could take over a running show.
  It now takes over only once the current publisher has sent nothing for
  `SAPFLOW_TAKEOVER_SILENCE` (`--takeover-silence`; seconds, default 3, 0
  takes over at once as before, maximum 3600), as an encoder that changed
  network has. Until then it is refused as already live (RTMP
  `NetStream.Publish.BadName`, SRT `409`), which does not count against
  the failed-attempt throttle, and the encoder's retry gets in. A held
  stage (its publisher gone) resumes at once as before. For SRT the silence
  counts from when the old connection's packets last arrived
  (`Listener::last_received`), not from their delivery up to the latency
  later. With `SAPFLOW_PUBLISH_AUTH_URL`, an SRT or RTMP publisher the app
  admits while the live one still sends also settles, before its claim,
  whether the app still admits the live publisher: from the app's answer
  to it when it sent the same credentials from the same address, otherwise by sending the live
  publisher's request again (waiting up to 1 s). If the app now answers
  401 or 403 for it, or hands out an SRT passphrase other than the one it
  gave it, the live publisher is revoked and the new one takes the stage
  on its first try, so rotating a stream key hands the stage to the
  encoder with the new key before anyone who reads it off the network can.
  A different key the app also admits, or an app that cannot answer in
  time, changes nothing. WHIP never takes over, so it asks nothing.
  Under SRT app keys, a takeover the guard would refuse is refused before
  the replay guard remembers the caller's key material, so a refused
  reconnect spends no admitted entry and a resend after a lost refusal is
  not taken for a replay. **Behaviour change:** an encoder that reconnects
  faster than the silence is refused once and joins on a retry; set 0 for
  the old behaviour. Without an app, a publisher with the credentials who
  wins a gap keeps the stage until it stops.
- An SRT caller whose key material unwraps with the passphrase the app
  holds for its stream (`SAPFLOW_SRT_APP_KEYS`) takes the stream over
  after 300 ms of silence instead of `SAPFLOW_TAKEOVER_SILENCE`, so an
  encoder back on a new network no longer waits about 3 s (our Android app
  retries after 0.5 s, then 1 s, then 2 s, and each try was refused until
  the old connection had been quiet that long). A publisher still sending
  keeps its stage even from such a caller, since a replayed handshake
  passes the key check too. Plain RTMP, RTMPS, SRT without a passphrase
  and SRT with the deployment's shared passphrase keep the full silence.
- An SRT caller refused in the handshake for its encryption is now logged.
  Where encryption is required (`SAPFLOW_SRT_ENCRYPTION=required`, a
  `SAPFLOW_SRT_PASSPHRASE` without `optional`, or scoped control mode),
  the listener turns away a caller that sends no key material before the
  app is asked, which is right, but nothing was logged, so an encoder
  missing its passphrase failed with no trace on the server. It is now
  logged in the app key check's own words (`publish refused
  protocol="srt" reason="no key material, and encryption is
  required"`), rate-limited with the other refusals. A plaintext-only
  server likewise logs a caller that sends key material ("key material,
  but neither the app nor the server has a passphrase"). An encoder that
  gives up at induction, when the listener advertises a key length, never
  reaches this check and is still not logged.
- A stop on SIGTERM or ctrl-c, as at every `docker compose up` redeploy or
  Docker restart, told the app nothing: a file open at the stop never had
  its `recordSegmentComplete`, and a stage still live never had its
  `unpublish`, so v4v kept the stage live and refused its encoder's next
  connection. sapflow now ends every stream at once with no reconnect
  grace and closes its encoder listeners (HLS keeps serving until the
  exit); a publish request already under way is refused (RTMP
  `NetStream.Publish.Denied` "server stopping", WHIP 503), and an SRT
  caller still in its handshake gets no answer and times out. It then
  waits up to 7.5 s for its recordings to finish and its callbacks to be
  sent or fail, logs which happened, with counts, and exits; a second
  SIGTERM or ctrl-c exits at once. A live stage gets `unpublish` and a file marked `incomplete` with
  the new reason `server-stopped`; a stage held for a reconnect ends as at
  the end of its grace. The runtime then has half a second for blocking
  file work, so the exit fits Docker's default 10 s. A file or callback
  not finished by the deadline is reported at the next start (below).

- A recording the app never heard about (its writer killed by a SIGKILL,
  an OOM kill, a crash or a power cut, or still writing at the stop
  deadline, or its callback not delivered because v4v was down or the queue
  was full) was lost to the app, the gig's replay with it, though the file
  was on disk. With `SAPFLOW_RECORDINGS` and `SAPFLOW_CALLBACK_URL` set,
  each recording's owed `recordSegmentComplete` is now kept in
  `.sapflow-outbox` in the recordings directory, from before its file is
  written until v4v answers 2xx, and sent at the next start. A finished
  file gets the callback it had; one whose writer never finished gets
  `recordingState: "incomplete"`, the new reason `server-interrupted`, and
  the duration of its whole fragments. Files are never rewritten; gone or
  expired ones are not reported. The reports go from the background while
  encoders connect, one at a time and at least a second apart, on a sender
  of their own so a slow import (v4v copies the whole file first) never
  holds up a live `publish`, with attempts of up to ten minutes. A failure
  is retried in later rounds, 30 s apart and doubling to 10 minutes: while
  v4v cannot be reached at all, until it is up or the recording expires;
  once it answered and failed, three times in a run, then at the next
  start. A 4xx keeps the report for the next start. A live
  callback that fails while sapflow runs is sent at the next start. sapflow creates the directory (0700) itself, so no setup is
  needed; if it cannot be used, sapflow logs an error and records as before.
  A scoped recording reserves its completion's `eventSequence` when its file
  is created; the live completion uses it too, so a resend is the same
  body, and a completion can carry a sequence below telemetry already sent.
  Receivers must match completions by `recordingId`, never fence them by
  sequence. See
  the [v4v contract](../v4v-contract.md#recordings-reported-after-a-restart).
  v4v's reason messages do not yet name `server-interrupted`; it shows its
  generic recording-fault note until they do.

- The recording outbox now reads entries in format version 2 as well as the
  version 1 it writes. Version 2 is reserved for version 1 with fields added
  that a reader may leave out, so a later release can store more about a
  recording (what was lost, say) without stranding its reports on a
  rollback: a sapflow with this change reports a version 2 entry with the
  fields it knows and keeps the entry as written until v4v answers 2xx.
  Nothing writes version 2 yet. Until this release is the oldest one a host
  can be rolled back to, an older sapflow still leaves version 2 unsent
  ("written by a newer sapflow") for the newer one to send. Version 1 stays
  strict, and version 3 or later is still left for the sapflow that wrote it.

- Callbacks treated a 408 or 429 as a refusal and gave up at once. They are
  now retried, after as long as `Retry-After` or the JSON body's
  `retryAfterMs` (as v4v's rate limiter sends) asks: up to 10 s for a live
  callback, a minute for a recovered one. Only a callback's 408, 429 or 503
  body is read for that, at most 1 KiB within 1.5 s; publish authorisation
  still never reads a body.

- A recording refused its first part, for want of a writer or byte budget,
  stopped before it had a file, so its codec epoch was served and then lost
  with no file, no `recordSegmentComplete` and no mark on either side. The
  next file is now marked `epoch-unrecorded`, as the v4v contract says. It
  happened when an encoder changed its codec configuration faster than a
  file was synced to disk: the file just ended is held open for its late
  audio, and with two writers a path the one before it, still syncing, left
  none for the new epoch. A path now has three writers, one more for the
  file still syncing, which makes this rarer; a disk too slow to finish a
  file before the next epoch ends still loses epochs, each now marked (with
  writes capped at 6 a second and codec changes 120 ms apart, 8 to 12 of 20
  were still lost). Real encoders change configuration far less often, and
  the roll budget limits how often a file rolls. A show's last epoch
  refused this way still has no later file to carry the mark.

- `SAPFLOW_WINDOW_SECONDS` bounds each stream's playlist by time as well as
  by `SAPFLOW_SEGMENT_COUNT` (`MuxerConfig::window`, above). It defaults to
  2 s per segment, 48 s at the default count, so an encoder sending a
  keyframe every 2 s or more often keeps every segment it kept before, and
  v4v's 1 s keyframes keep 24. A longer interval keeps fewer, longer
  segments: 8 s keyframes keep seven segments, 56 s, where they kept 192 s,
  and a stream's memory fell with it. 0 turns the bound off.
- A new stream is refused when the live fragment budget would be too full
  for it, with SRT `402`, RTMP `NetStream.Publish.Denied` "media memory
  limit" and WHIP 503. Once the budget was full, the next part any stream
  sealed was refused, which in testing dropped 30 of 32 publishers within
  10 s, and encoders that reconnected into it kept being dropped. A stream
  fills its window over tens of seconds, so admission counts what the
  streams hold, plus the growth expected of each stream until its window is
  full (`Muxer::projected_window_bytes`, from its completed segments; a
  stream held for a reconnect too, since its publisher may come back), plus
  an assumed window for each stream still starting and for the newcomer:
  the median projection, but at least a ninth of the mark, so that eight
  unmeasured streams and a newcomer fill it on their own. The mark is 80%
  (`stream::NEW_STREAM_FRAGMENT_PERCENT`). While eight live streams have no
  completed segment (`stream::MAX_STARTING_STREAMS`, each for at most 20 s,
  `stream::STARTING_FOR`), a newcomer waits, so a crowd arriving at once is
  let in as its windows can be measured. A publisher reconnecting to a
  stream still held for it is not refused for memory. A publisher whose bitrate rises after admission
  can still fill the budget. The refusal does not count against the
  failed-attempt throttle, but a retrying encoder asks
  `SAPFLOW_PUBLISH_AUTH_URL` again each time. sapflow-core adds
  `FragmentQuota::maximum`.

- A stream's recording no longer rolls to a new file at every codec epoch
  without bound. Each stream has a budget of rolls
  (`SAPFLOW_RECORDING_ROLL_BURST`, default 8; 0 turns it off), regaining
  one per `SAPFLOW_RECORDING_ROLL_REFILL` seconds (default 60) passed in
  both media time and wall time, so timestamps spaced faster than real
  time cannot refill it; neither clock banks more than one period of lead,
  so in any window a stream starts at most the burst, one file per period
  and one more.
  Past it, epochs are still served but not recorded; recording resumes in
  the first epoch that lasts `SAPFLOW_RECORDING_ROLL_SETTLE` seconds
  (default 10) with a roll back, from that epoch's earliest retained part
  that begins a segment.
  The file that ran out and the resumed one are marked with the new reason
  `epoch-rate`. An encoder that changes its parameter sets at every
  keyframe used to make a file and a `recordSegmentComplete` callback a
  second, half of v4v's callback limit for every stage. sapflow-hls adds
  `Muxer::published_media`, the published media time the budget counts
  beside the wall clock.
- The RTMP listener and the scoped control API no longer stop on a failed
  accept (out of file descriptors, or a connection reset before it was
  taken): they log it and try again after 100 ms, as WHIP's listeners do.
- `--help` says the playlist can keep more than `SAPFLOW_SEGMENT_COUNT`
  segments, as above.
- The "SRT connection closed" log line also gives `reordered`,
  `duplicates`, `belated` and `naks_sent`. `reordered` counts missing
  packets that arrived as originals, not retransmissions, for a caller that
  flags its retransmissions as libsrt does: the path reordered them. Those
  whose NAK had gone out were resent for nothing.
- The SRT receiver now waits before its first NAK of a gap once it has
  seen the caller's path reorder packets, so a packet that is only late is
  no longer resent (see sapflow-srt below). `SAPFLOW_SRT_REORDER_WAIT_MAX_MS`
  (`--srt-reorder-wait-max-ms`) caps the wait: default 50, 0 to 1000, and 0
  sends every NAK at the first gap as before. The "SRT connection closed"
  log line also gives `nak_held`, the reordered packets whose NAK was still
  held when they came (so none was sent), and `max_reorder_wait_us`, the
  longest wait reached. Until a caller's path reorders, and for a caller
  that does not flag its retransmissions, nothing changes.
- WHIP logs at debug how each session's start was aligned, each keyframe
  request and arrival, and its receive counters once a second.
- A `test-feedback` feature, off in every other build, lets
  `SAPFLOW_TEST_WHIP_FEEDBACK` make WHIP sessions claim loss in their
  receiver reports or send REMB, for A3.10. Not for production use.

- A second RTMP listener for a TLS front that sends PROXY protocol v2,
  such as Caddy layer4 or HAProxy terminating RTMPS:
  `SAPFLOW_RTMP_PROXY_ADDR` (off by default) with
  `SAPFLOW_RTMP_TRUSTED_PROXY`, the front's address. Each connection on it
  must come from the front and start with the header, whose source is the
  publisher's address for the failed-attempt throttle and the app's publish
  check (`ip`). Anything else is closed unanswered, LOCAL (the front's own
  connection) once its header is in, and a refused peer's address is
  logged. Without it every RTMPS publisher had the front's address, so one
  encoder retrying a wrong key could throttle them all. The plain listener
  is unchanged and never reads a header, and now gives the throttle an
  IPv4-mapped peer as IPv4, as the proxied one does. Both share one cap on
  open connections (four per allowed publisher), so a flood on either can
  hold off the other until the 10 s setup deadline. Headers over 536 bytes
  are refused: send plain PROXY v2, without SSL, authority or unique-ID
  TLVs.

- A passphrase per SRT stream, held by the app: `SAPFLOW_SRT_APP_KEYS=1`
  (or `--srt-app-keys 1`, `--srt-app-keys=1`; off by default). It needs `SAPFLOW_PUBLISH_AUTH_URL`
  and is refused with scoped sessions. SRT publish authorisation requests
  then carry `"srtKey":"accepted"`, and a 2xx may return the stream's
  passphrase in one `sapflow-srt-passphrase` header (10 to 79 bytes). The
  caller's key material is checked against it, at key length 16 or 32,
  before the path is claimed, so a caller with no key or the wrong one is
  refused (`UNSECURE` or `BADSECRET`, counted by the failed-attempt
  throttle) and a live or held stage, its recording and its callbacks are
  untouched. A 2xx without the header admits by the server's own SRT
  settings, as before, but with app keys that too is decided before the
  claim, so a caller whose key or lack of one would be refused at accept
  no longer replaces a live publisher first; a repeated or out-of-bounds
  header refuses as an unusable answer does. RTMP and WHIP
  are unchanged, and with the switch off so is every request. The
  passphrase is never logged. See `docs/v4v-contract.md`.
- With `SAPFLOW_SRT_APP_KEYS`, a replayed SRT handshake is refused. A
  passing key check proves only that the key material was made with the
  passphrase, and it travels in clear. The first caller to connect with
  key material owns it, recorded before the throttle, the app or any
  limit; the same key material from any other address or caller socket is
  refused at once with `BADSECRET`, without asking the app or counting
  against the throttle, however the owner's attempt ends, and once a
  caller is admitted its key material is refused to everyone. sapflow keeps
  a SHA-256 digest of the part of the key material the check binds:
  16,384 owners in memory, oldest ended first; and 128 admitted per stream
  path in memory and on disk, the path's oldest ended first, with past
  4,096 in all the oldest ended entry of the path holding the most, so
  admissions on other streams never evict another stage's; never one whose
  connection is waiting or open; no time limit. It covers the app's passphrase and the
  global one, and spans stream paths. Real encoders make fresh key
  material per connection (sapflow's caller, libsrt 1.5.1 and OBS 32.0.4
  checked, reconnects included); one that reused it would be refused, so
  check Larix and hardware encoders before turning app keys on.
- `SAPFLOW_SRT_REPLAY_STORE` (new) is required with
  `SAPFLOW_SRT_APP_KEYS=1`; sapflow refuses to start without it. Replaying
  an admitted connection's handshake restores its keys, so its recorded
  media would decrypt onto the stage again; the store keeps admitted key
  material digests across restarts, and every deploy is one. It is an
  absolute file in an existing private (0700) directory owned by sapflow's
  user, on a persistent writable volume of its own (not the recordings
  directory, which v4v reads; recording expiry would leave it alone, but
  the directory must not be shared). It holds stage paths and digests of
  bytes sent in clear, nothing secret. Each admission writes it (a synced
  temporary file renamed over the old one, at most about 680 KB) off the
  SRT loop, and the stage is claimed only once it is written (a queued
  write a later one covered is skipped); a caller whose digest cannot be
  written is refused with `503` and nothing is claimed, so a full disk
  there stops every keyed SRT reconnect: monitor its free space. An
  unreadable or malformed store, or one removed once a store was written
  beside its `.lock`, stops sapflow at start with a message; moving both
  aside starts it empty, after which earlier captures can be replayed
  until the app rotates those streams' passphrases. A store from a newer
  sapflow stops it with its own message (upgrade, do not move it aside).
  With no file, sapflow writes an empty store and logs a warning, which
  after a first start means the path does not persist; a start that
  stopped before its first store landed starts again. Temporary files a
  crash left are removed at start. Create the directory before deploying,
  owned by sapflow's user with mode 0700, on a persistent mount of its own.
- Replay residuals: a copy that reaches sapflow before the original needs
  an attacker who can delay or drop the encoder's packets, a passive
  listener with a faster route, or one who times a copy while the shared
  handshake allowance (100 a second) is used up, and it only displaces the
  encoder, with no media; a restart forgets owners, so an attempt refused
  before it can be replayed after it, again with no media; an admitted
  entry evicted after 128 later admissions on its own stream, each needing
  that stream's passphrase, under an unrotated passphrase can be replayed,
  recorded media included; evicting an owner needs a long flood of ended
  connections; callers the listener refuses before the application hears
  of them (`BACKLOG`, the handshake rate limit) own
  nothing. With the switch off the guard does not apply (below).
- The "SRT publisher accepted" log line gives `encryption` (`none`,
  `deployment-key`, `app-key` or `session-key`) and `key_len`, so the
  logs show which publishers still connect without a passphrase, or with
  the global one. With `SAPFLOW_SRT_ENCRYPTION=optional` and a global
  passphrase, telling an encrypting caller apart costs one more key
  derivation per connection. The "SRT listening" line gives `app_keys`.
- With app keys off, an SRT caller is now checked against the global
  `SAPFLOW_SRT_PASSPHRASE` before its path is claimed, as with them on.
  The path used to be claimed as soon as the publish user and password or
  the app admitted the caller, and an SRT claim takes over: a caller with
  the stream id's credentials, which travel in clear, and the wrong
  passphrase or key length replaced a live RTMP, WHIP or SRT publisher,
  then failed to connect. It is now refused (`BADSECRET`, counted by the
  throttle) and the live or held stage, its recording and callbacks are
  untouched. Admitted callers see nothing new: the app's request, the
  answers and the takeover by a caller with the right key are as before.
  A caller refused for its key no longer logs "publisher connected" or
  resumes a held stage, is refused for the key ahead of a claim refusal
  (such as the memory limit), and is logged with its reason
  (`publish refused protocol="srt" reason=BadSecret`, or the key length)
  rather than "passphrase, key length or admission handshake refused". One that gives up before the app
  answers is no longer counted by the throttle, and claims nothing. The
  check costs one more key derivation per encrypting caller with a global
  passphrase, before the accept's own. The replay guard applies with app
  keys and with scoped sessions, not here.
- Scoped publish sessions now check an SRT caller's key material against
  the session's passphrase and key length as soon as its credentials
  match, before the claim is reserved. A caller with the session's
  credentials, which travel in clear in the stream id, and the wrong
  passphrase or key length used to reserve a claim, spend a connection
  epoch (saved to the session store), resume a stage held for reconnect
  and drop it again; it is now refused with `BADSECRET`, counted by the
  throttle, with nothing reserved, saved or resumed, and logged as
  `reason=BadSecret`. Against a live scoped stage it is now refused for
  its key (`BADSECRET`, counted) rather than as already live (409).
  Admitted callers see nothing new: grants, epochs, limits and callbacks
  are as before, and the accept is as strict. The check is one more key
  derivation per scoped admission, before the accept's own.
- The SRT replay guard now covers scoped publish sessions. A captured
  conclusion of an admitted scoped connection, replayed within its grant
  while the stage was held for a reconnect, passed the key check and
  resumed the stage, and its recorded media decrypted onto it. Scoped
  callers now get the owner check at Connect, and once the key passes and
  before the claim is reserved, key material that already admitted a
  connection is refused (`BADSECRET`, not counted by the throttle);
  otherwise it is remembered and written to the replay store first, and a
  failed write refuses the caller (`503`) with nothing reserved, saved or
  resumed. Bounds and eviction are as with app keys. In scoped mode the
  replay store defaults to `srt-replay` in `SAPFLOW_SESSION_STORE`'s
  directory, which already has to be private and persistent, so nothing
  new needs configuring; `SAPFLOW_SRT_REPLAY_STORE` names another file,
  and may not name the session store. The first start after upgrading
  writes it empty and logs a warning, as any first start does, so captures
  of scoped connections admitted before the upgrade can still be replayed
  after it, within their grant, while the stage is held. Live scoped
  stages were never open to takeover (409), and still are not.
- `SAPFLOW_SRT_ENCRYPTION=required` set explicitly without
  `SAPFLOW_SRT_PASSPHRASE` now stops startup unless app keys are on, where
  it refuses callers that send no key material. It used to start and
  admit plaintext callers, as if unset. Unset still means plaintext without
  a passphrase.

## sapflow-dtls

- Breaking for embedders: the DTLS cookie exchange is now behind the
  experimental `hello-verify` cargo feature, off by default. Without it,
  `Config` has no `hello_verify` field and the cookie and HelloVerifyRequest
  code is not compiled (reassembly's unordered hello mode stays, unreachable);
  code that names the field needs the feature. `Limit::HelloVerify` stays,
  produced only with the feature. WHIP never used the exchange and does not
  enable the feature. The feature is outside the A4.4 review and has two
  known open findings (13 and 14 in
  `docs/whip-evidence/a4.4-security-review-2026-11-12.md`).
- A connected server now refuses every renegotiation with one warning-level
  `no_renegotiation`. It used to answer only a ClientHello whose
  `message_seq` was above the last Finished's, but DTLS 1.2 starts each
  handshake's messages at 0 (RFC 6347 section 4.2.2), so a conforming
  peer's request was silently dropped.
- Unauthenticated (epoch 0) input no longer ends a handshake, or holds it
  until the deadline, in the ways rounds 2 and 3 of the A4.4 review found.
  Round 4 found four more that are still open, two of them single packets
  (see the crate README and
  `docs/whip-evidence/a4.4-security-review-2026-11-12.md`):
  - Every alert at epoch 0 is dropped.
  - Fragments are admitted by `message_seq`, type, epoch and a length the
    parser could accept before anything is kept, so a Finished is kept
    only at epoch 1.
  - A fragment over `max_message_len`, `max_buffered` or `max_fragments`,
    and an empty fragment of a non-empty message, allocate nothing.
  - A fragment that disagrees with bytes already received starts its own
    candidate instead of overwriting them.
  - Room in reassembly is reclaimed from stalled or younger unauthenticated
    candidates, paced by `initial_retransmit`. No limit changes.
  - A complete epoch 0 message that fails a check made before any ECDH or
    verification is refused without moving the handshake on.

  Each is counted in `Stats::records_dropped`.
- So these errors no longer come from `handle_datagram` for epoch 0 input,
  and no alert is sent for them: a hello outside the profile (`Version`,
  `NoCipherSuite` and the rest, or `Decode`), `Limit::HelloVerify`,
  `NoCertificate`, `FingerprintMismatch`, `BadKeyShare` before ECDH,
  `VerifyScheme`, `UnexpectedMessage`, `PeerAlert`, and the reassembly
  `Limit`s. A client that really sends one is ended by the caller's
  handshake deadline. The new `Server::refused` (additive) gives the reason
  for the last refused message. Errors under the read keys, from a
  certificate that matches the offer, and from a failed verification still
  end the handshake with their alert.
- In WHIP, a publisher whose certificate does not match its offer now ends
  at the 10 s handshake deadline, not at once. It still ends as
  `EndReason::Dtls(FingerprintMismatch)` and is counted as `dtls-failed`:
  at the deadline a session reports the reason `sapflow-dtls` last refused
  a message, and is `HandshakeTimeout` only when nothing was refused. The
  server's end log line now carries the DTLS error for a `dtls-failed`
  end.
- The public API changes only by the addition of `Server::refused`.

## sapflow-srt

- `Listener::poll_unkeyed` (new) returns the callers the listener refused
  for sending no key material where encryption is required, as
  `UnkeyedCaller` (address and stream ID). No event names them, and until
  now `ListenerStats::unsecure` only counted them. At most 32 wait; later
  ones are counted and not kept.
- `Listener::last_received` (new): when the last packet, data or control,
  arrived from an open connection's peer. Media is delivered up to the
  latency later, so this is when the peer was last heard. Backed by
  `Receiver::last_received` (new).
- `CryptoConfig::same_passphrase` (new): whether two configurations hold
  the same passphrase. Not constant time: it compares passphrases the
  caller already holds.
- `ListenerStats::unsecure` (new) counts callers the listener itself
  refused in the handshake for their encryption, before any
  `Event::Connect`: no key material where encryption is required, or key
  material with no passphrase to check it. They are also counted in
  `rejected`. A struct literal of `ListenerStats` needs the new field.
- The receiver splits a NAK that would not fit one datagram. A batch of
  loss ranges (up to 256 a tick; 8 bytes each unless a single number) could
  reach 2,064 bytes with the SRT header, over a 1,500-byte path, so under
  heavy scattered loss, or after a held burst of reordered gaps was
  reported together, the very NAK asking for retransmissions could be
  fragmented or dropped. Each NAK now carries at most the negotiated MTU
  (clamped to 576 to 1500) less 48 bytes of IPv6 and UDP headers (IPv4
  needs only 28) and the 16-byte SRT header: 1,436 bytes of loss list, 179
  ranges, at 1,500. A longer batch goes out as consecutive NAKs in the same
  tick, every range once and in order. A batch that fits is the same single
  packet, byte for byte. `Stats::naks_sent` still counts NAK packets sent,
  so one batch can now add more than 1.
- `receiver::Settings` gains `mtu`, the negotiated MTU with IP and UDP
  headers (the listener sets it from the caller's handshake, at most 1500).
  `Settings` is not `#[non_exhaustive]`, so a struct literal needs the new
  field.
- `receiver::Stats` gains `reordered`: packets reported missing that then
  arrived as originals, not retransmissions (counted correctly only when
  the caller sets the retransmission flag, as libsrt does). `Stats` is not
  `#[non_exhaustive]`, so code that builds one with a struct literal needs
  `..Default::default()`.
- Reorder tolerance in the receiver. It still sends a NAK at the first
  sequence gap, as libsrt does by default, until a missing packet arrives
  as an original rather than a retransmission. It then holds the first NAK
  of each new gap for 5/4 of the latest such packet's lateness plus 1 ms
  (the latest since the path last went a second without reordering), at most
  `Config::reorder_wait_max` (new, default 50 ms) and an eighth of the
  latency, and never into the last three round trips before the gap's
  delivery time; the wait halves after every second with no reordering,
  back to none. A held gap is reported from the timer when the wait ends,
  or at once if the loss list cannot keep it. The wait adapts only for a
  caller that set `REXMITFLG` in its handshake, since otherwise a
  retransmission that fills a gap looks like a late original. In the Linux
  lab with 0 to 20 ms of reordering jitter at 2000 ms latency,
  retransmissions fell from 66.5% of originals to 3.1% at 2% random loss
  and from 65.1% to 6.4% at 5% bursty loss, delivering everything as
  before. Without reordering nothing changed, and at 200 ms latency, where
  on that 60 ms path a gap almost never had room to be held, overhead and
  delivery were as before within the run-to-run spread
  (`docs/benchmarks.md`).
- `receiver::Settings` gains `retransmit_flag` and `reorder_wait_max`, and
  `listener::Config` gains `reorder_wait_max`; neither struct is
  `#[non_exhaustive]`, so a struct literal needs the new fields (or, for
  `Config`, `..Config::default()`).
- `receiver::Stats` gains `nak_held` (reordered packets whose first NAK was
  still held when they came) and `max_reorder_wait` (microseconds).
  `reordered` still counts every gap filled by an original, whether or not
  its NAK had gone out. As above, a struct literal needs
  `..Default::default()`.
- `loss::LossList` gains `hold`, which lists a loss with its first report
  held, and `take`, which says when a loss was found and whether it had
  been asked for, and bounds the hold of the part of a held loss before
  the packet that arrived by that packet's delivery time. `loss::Loss` gains
  `found`, and its `requests` is 0 while the first report is held. A held
  loss the list has to give up to stay within `MAX_RANGES` is reported at
  the next `due`, ahead of the rest; until then `next_due` returns `now`,
  and `is_empty` is false even when no range is listed.
- Keys the application holds, one passphrase per stream. With
  `Config::app_keys` (new, default off), a caller's key material waits for
  the application even when the listener has no `crypto` secret; off, such a
  caller is still refused in the handshake with `UNSECURE`, and nothing else
  changes. `Listener::check_key` (new) unwraps a waiting caller's key
  material with the application's passphrase without answering it, so it
  can be called again and the caller can still be refused for another
  reason. It takes AES-128 and AES-256, whichever the caller chose, and
  returns the key length or a `KeyCheckError` (new: `NotPending`,
  `NoKeyMaterial`, `BadSecret`, `UnsupportedKey`, `InvalidConfig`), whose
  `reject_code()` says how to refuse. `Listener::accept_with_key` (new)
  accepts only a matching key and never falls back to plaintext: a caller
  with no key material is refused with `UNSECURE` even with
  `allow_plaintext`, a wrong key with `BADSECRET`. `accept` and
  `accept_with_crypto` are unchanged. `listener::Config` is not
  `#[non_exhaustive]`, so a struct literal needs `..Config::default()`.
  A failed check must end in `reject`: `accept` and `accept_with_crypto`
  still admit what the listener's own settings allow. A passing check
  proves the key material was wrapped under the passphrase, not that its
  sender made it, so a replayed conclusion passes: the listener keeps no
  record of key material, and an application that admits by key guards
  against replay itself. For that, `Listener::pending_key_material` (new)
  returns a waiting caller's `KMREQ`, `Listener::caller_socket` (new) its
  own socket id while waiting or open, and `crypto::bound_key_material`
  (new) the part of a `KMREQ` the passphrase check binds (the last 8 salt
  bytes and the wrapped keys): edits anywhere else still pass the check,
  so compare that part, not the whole message.
  `examples/listen-app-key.rs` is a complete listener. The new fuzz target
  `own_srt_app_keys` drives `check_key`, `accept_with_key`, `accept`,
  `reject` and `close`, with no global secret or with a global secret and
  `allow_plaintext`; it does not call `accept_with_crypto` directly.
- `Listener::sent_key_material` (new) says whether a waiting caller sent
  key material, reading the handshake only, so an application can refuse
  before acting on its behalf what `accept` would refuse.
- `check_key_material` (new) is `Listener::check_key` for key material
  copied from a waiting caller (`Listener::pending_key_material`), so an
  application can check it away from the listener before reserving
  anything; `check_key` now calls it.

## Live remux engine M3 to M5 and packaging readiness

- **Zero third-party parser or container crates in normal runtime builds:**
  `sapflow-hls` and `sapflow-client` embed `forgesworn/mpegts-kit`,
  `forgesworn/bitstream-kit` (`v0.1.0`) and `forgesworn/fmp4-kit` (`v0.3.0`,
  `sapflow-hls`), removing `mpeg2ts`, `h264-reader` and `adts-reader` from all
  normal dependency trees (`THIRD_PARTY_LICENSES.txt` reduced accordingly).
- **`sapflow-hls` and `sapflow-rtmp` modern codecs:** `VideoConfig` expands from
  AVC-only parameters to `VideoConfig::{H264, Hevc, Av1}` (`HevcConfig`,
  `Av1Config`) alongside `AudioConfig::{Aac, Opus}`. `sapflow-rtmp` advertises
  Enhanced RTMP `fourCcList` (`avc1`, `hvc1`, `av01`, `mp4a`, `Opus`) when
  clients signal Enhanced RTMP capability and exposes
  `Publisher::send_ex_{video,audio}{_config_at,}`.
- **`SAPFLOW_H264_AAC_ONLY=1`** keeps the earlier codec contract over RTMP and
  SRT: HEVC and AV1 are refused, Opus is ignored and Enhanced RTMP clients are
  offered only `avc1` and `mp4a`. Off by default. Set it when upgrading a
  server whose viewers cannot all play the newer codecs.
- **Crate packaging check (`scripts/check-crate-packages.py`):**
  `sapflow-core`, `sapflow-srt`, `sapflow-hls` and `sapflow-rtmp` pass
  `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps`, `cargo package --list` and
  `cargo publish --locked --dry-run`. Publishing the `sapflow` server crate from
  crates.io remains blocked until its WHIP crates (`sapflow-dtls`,
  `sapflow-rtp`, `sapflow-whip`) complete W4 review and publish cleanly. Note
  also that `sapflow-srt`'s planned `0.2.0` API transition (`Stats::reordered`,
  `Stats::nak_held`, `Stats::max_reorder_wait`, `Settings::mtu`) precedes `1.0`.
