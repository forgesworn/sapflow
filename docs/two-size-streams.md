# Two sizes of one live stream

Design, 23 December 2026. Nothing here is built.

Sapflow serves one picture size per stream. A viewer whose connection cannot
carry it stalls. This document covers how Sapflow could accept a large and a
small picture of the same show and let each player choose.

## Recommendation

Do two smaller things first, and build this only when one of the reasons below
applies.

1. **Stop mixing two tracks of the same kind.** Sapflow does this today without
   reporting an error ([tests below](#what-happens-today)). Refuse a second video
   track. For a second audio track, use the first and log the other, so that a
   spare track does not cost the host the show. Refusing it is the stricter
   alternative.
2. **If an FFmpeg worker already makes smaller sizes from Sapflow's output, try
   one-second segments in it.** A player set to stay three segments behind aims
   for 6 s behind the end of the playlist on two-second segments, and 3 s on
   one-second segments. The worker's own fetching and encoding time comes on top
   of both. Test it against the direct Sapflow feed with a visible clock, keep the
   playlist the same length in seconds, and compare picture quality: twice as many
   keyframes cost quality at the same bitrate.

Reasons to build two sizes in Sapflow:

- the server has no processor time left for encoding smaller sizes;
- hosts need 50 or 60 frames a second, or B-frames, and the worker's profile or
  processor budget excludes them;
- viewers need less delay than one-second whole segments give, and their player
  is set to use the low-latency parts;
- FFmpeg has to come off the server.

Sapflow does not encode, so this feature needs a sender that supplies both
sizes. That costs the host upload bandwidth.

## What happens today

Each file was four seconds long, made with FFmpeg 8.0.1 and pushed through
`TsIngest` at `a4044e6`.

| Input | Errors reported | Result |
|---|---|---|
| One H.264, one AAC | none | 3 segments, 131 audio packets |
| Two H.264 sizes, one AAC | none | No segments; the muxer restarted 6 times |
| One H.264, two AAC | none | 3 segments, 264 audio packets: both tracks in one |

`TsIngest` picks the handler from the stream type and does not check which track
the data came from. RTMP with several tracks has not been tested.

## Design

### Input

One MPEG-TS connection carries two H.264 tracks and one audio track. The first
video track in the programme table is the main size. FFmpeg writes this layout,
and the keyframe timestamps of the two sizes matched exactly in the test file.

The first version requires both sizes to have the same frame rate and the same
keyframe timestamps. It refuses a third video track. The code should hold sizes
in a list with a limit of two, so that raising the limit later is a small change.

Separate connections would need a new pairing rule, because a second publisher
on a stream path is a takeover today. They would also reconnect separately.

### Keeping the sizes in step

The HLS draft (rfc8216bis-22, section 6.2.4) requires matching timestamps,
discontinuity numbers, target duration and server control values in every size.
Two independent muxers cannot promise that: each starts its timeline at its own
first keyframe and handles breaks alone.

So the main size owns the timeline: the starting offset, segment cuts, part
boundaries, discontinuities, target duration and wall-clock dates. The small size
follows those decisions and makes none of its own.

- **The main size never waits for the small one.**
- Both playlists are rendered under one lock and published as one update.
- The small size may trail by one part (200 ms by default), the draft's limit for
  low-latency playlists. If a small segment is still incomplete one part after
  the main segment closes, it becomes a gap.

### Playlists and addresses

- `index.m3u8` lists both sizes. `stream.m3u8` stays the main size.
- The small size gets its own playlist name and its own media prefix at the same
  path level, so existing caching rules apply. The prefix keeps today's
  twelve-digit form, which some players check.
- Each media playlist carries an `EXT-X-RENDITION-REPORT` for the other. hls.js
  1.7.4 reads it to ask for the right part when it switches.
- Two-size streams state `RESOLUTION`. Single-size streams still omit it.
- `index.m3u8` waits up to one segment for the small size's codec settings. If
  they have not arrived it lists the main size alone. The list then stays fixed
  for that show, because players are not required to load it again.

Anything in front of Sapflow must pass the new names through. A worker that makes
smaller sizes must leave a two-size stream alone.

### When a size drops out

| Event | Behaviour |
|---|---|
| Small size stops | Its playlist keeps advancing with `EXT-X-GAP`. The main size is unaffected. Viewers who cannot carry the main size will stall. |
| Small size returns | It rejoins at the main size's next segment cut. Players return to it as described below. |
| Main size stops, small continues | Treated as today's source interruption. |
| Connection drops | One interruption and one reconnect wait for both. |
| Sender returns with one size | The main size resumes and the small one stays as gaps. |

In the hls.js 1.7.4 source, a gap makes the player try another size that has no
gap at that point. It also counts as a load error against the size with the gap,
and automatic selection then avoids that size. With the default
`errorPenaltyExpireMs: 0` the penalty does not expire with time, so a viewer may
not get back to the small size after it returns. The player must set an expiry.
Safari is untested.

### Audio, recording and swarm

- The one audio track goes into both sizes, unchanged.
- The recording uses the main size only.
- RelaySwarm keeps following `stream.m3u8`. Sharing the small size between
  viewers would need its own signed commitments and is not included.

### Memory and upload

Calculated for 24 one-second segments and 160 kbit/s audio, before container
overhead:

| Size | Video bitrate | Memory per stream | Extra upload for the host |
|---|---:|---:|---:|
| Main, 1080p | 5 Mbit/s | 15.5 MB | |
| Small, 720p | 2.5 Mbit/s | 8.0 MB | 48% |
| Small, 480p | 0.9 Mbit/s | 3.2 MB | 17% |

Admission must count both sizes. If the media budget fills, Sapflow drops the
small size before it refuses any main-size media.

Start with 480p: it costs the least upload and helps the weakest connections.
The cost is that a viewer who could manage 720p gets 480p, which is worse than a
worker offering both.

### Who sends two sizes

The first sender would be a helper on the host's Mac. It takes the normal feed
from the streaming software, makes the small size with `sapflow-transcode-ffi`
and sends both. That crate runs only on Apple hardware, so it cannot do this on a
Linux server. `sapflow-client` writes one video track today and would need a
second. Phones can follow once heat and upload have been measured. Whether OBS
can send two sizes to a custom server has not been established.

### Rejected

- **A server worker that sends its smaller sizes back into Sapflow.** They would
  trail by the encoding time, so the main size would have to be held back. It
  also saves no processor time.
- **Making the sizes inside Sapflow.** `GOALS.md` rules out transcoding there.

## Build order

1. Handle duplicate video and audio tracks as recommended above, with a test for
   each and fuzz seeds. This is worth doing whatever happens to the rest.
2. The shared timeline and both playlists in `sapflow-hls`, with a fuzz target
   for two-track input.
3. Server routes, admission and the media budget.
4. The second track in `sapflow-client`, then the Mac helper.
5. Real players: hls.js and Safari on a phone with a throttled connection.

It passes when:

- single-size output is byte-identical to today's for every existing fixture;
- timestamps, discontinuities and target duration match in both sizes through a
  stall, a reconnect and a lost small size;
- losing the small size causes no stall for viewers on the main size;
- a throttled viewer can use the small size again after it returns;
- a throttled player starts to step down within 15 s, returns to the main size
  within 60 s of the connection recovering, and shows no gap over 2.5 s once
  settled;
- delay after a switch is no more than one segment longer than a single-size
  stream's in the same player.

## Still to settle

- How to end a small segment whose first parts were already published when the
  track stopped. Check the draft's rules for `GAP=YES` on parts.
- What to do when a phone rotates mid-show and `RESOLUTION` becomes wrong. The
  starting proposal is to rewrite `index.m3u8` and test both players.
- How Safari behaves on a gap and on a switch.

`GOALS.md` already places a second size after RelaySwarm playback in the phone
apps. This recommendation keeps that order.
