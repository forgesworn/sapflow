//! Where a run of media ends and the next begins: codec changes, breaks,
//! interrupts and cuts, late audio, and rebasing the output clock.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use bytes::Bytes;

use super::{
    AAC_FRAME, BREAK_GAP, Frame, Initialization, LateAudio, MAX_LATE_LOST, MAX_OPEN_AUDIO_SAMPLES,
    MAX_SEGMENT_BYTES, MuxError, Muxer, OPUS_MAX_PACKET_TICKS, PayloadBuffers, Pending, Rebase,
    RecordingCut, Update, concert_aac_tolerance,
};
use crate::PartTiming;
use crate::codec::{AacConfig, AudioConfig, H264Config, VideoConfig};
use crate::fmp4::{self, Sample, VIDEO_TIMESCALE};
use crate::time::ticks_to_duration;

impl Muxer {
    /// Reconfigure at a random-access boundary without resetting playlist or
    /// decode-time identities. Old initializations live only while referenced
    /// by the bounded segment/part window (or an in-flight response).
    pub fn reconfigure(&mut self, video: H264Config, audio: Option<AacConfig>, now: SystemTime) {
        // Keep the legacy infallible signature. Bounded callers should use
        // reconfigure_tracks for immediate refusal; failure also fences pushes
        // and is reported as media loss by interrupt until a new ingest resumes.
        let _ = self.reconfigure_tracks(Some(video), audio, now);
    }

    /// Replaces topology at a connection boundary, preserving playlist and
    /// decode-time identities while sealing accepted media under its old init.
    /// Audio-only configuration and part timing are checked before mutation;
    /// neither track may be absent simultaneously. Forward the returned update
    /// so recorders consume the sealed old parts before a new codec epoch.
    pub fn reconfigure_tracks(
        &mut self,
        video: Option<H264Config>,
        audio: Option<AacConfig>,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        self.reconfigure_with_audio(video, audio.map(AudioConfig::Aac), now)
    }

    /// [`Muxer::reconfigure_tracks`] for either audio codec. An audio-only
    /// Opus epoch is refused here if the part target it would inherit is
    /// under 120 ms, the longest valid packet; a fresh Opus part target is
    /// never under 120 ms.
    pub fn reconfigure_with_audio(
        &mut self,
        video: Option<H264Config>,
        audio: Option<AudioConfig>,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        self.reconfigure_cut(video.map(VideoConfig::H264), audio, None, now)
    }

    /// [`Muxer::reconfigure_with_audio`] for AVC, HEVC or AV1 video.
    pub fn reconfigure_with_configs(
        &mut self,
        video: Option<VideoConfig>,
        audio: Option<AudioConfig>,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        self.reconfigure_cut(video, audio, None, now)
    }

    /// [`Muxer::reconfigure_with_audio`] mid-stream, on a clock that carries
    /// on: `next_dts` is the new configuration's first keyframe, on the
    /// timeline [`Muxer::push_video`] takes, as its next call will give it.
    /// The held video frame lasts until that keyframe as far as the open
    /// part's target and the segment's limit allow, the segment ends with
    /// its media (a longer gap falls at the discontinuity), and output time
    /// is not moved. Audio past the old run's end, or arriving while the
    /// new run's first part is open with a time before the keyframe, joins
    /// that part; such audio arriving later is dropped and counted against
    /// the old epoch ([`Muxer::take_late_audio_loss`]). A gap of more than a
    /// second, or one the segment cannot hold, is cut as
    /// [`Muxer::reconfigure_with_audio`] cuts. An interrupt before the
    /// keyframe comes resumes the next run where this one ended.
    pub fn reconfigure_with_audio_at(
        &mut self,
        video: Option<H264Config>,
        audio: Option<AudioConfig>,
        next_dts: i64,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        self.reconfigure_cut(video.map(VideoConfig::H264), audio, Some(next_dts), now)
    }

    /// [`Muxer::reconfigure_with_audio_at`] for AVC, HEVC or AV1 video.
    pub fn reconfigure_with_configs_at(
        &mut self,
        video: Option<VideoConfig>,
        audio: Option<AudioConfig>,
        next_dts: i64,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        self.reconfigure_cut(video, audio, Some(next_dts), now)
    }

    fn reconfigure_cut(
        &mut self,
        video: Option<VideoConfig>,
        audio: Option<AudioConfig>,
        next_dts: Option<i64>,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        self.check_fragment_admission()?;
        if video.is_none() {
            let audio = audio.ok_or(MuxError::InvalidTracks)?;
            Self::validate_audio(audio)?;
            match audio {
                AudioConfig::Aac(aac) => {
                    self.check_audio_part_timing(aac)?;
                }
                // An inherited part target that cannot hold the longest
                // valid packet would make that packet fatal later.
                AudioConfig::Opus(_)
                    if self
                        .timing
                        .is_some_and(|t| t.target < OPUS_MAX_PACKET_TICKS) =>
                {
                    return Err(MuxError::InvalidAudio);
                }
                AudioConfig::Opus(_) => {}
            }
        } else if let Some(AudioConfig::Opus(opus)) = audio {
            Self::validate_opus(opus)?;
        }
        // What is kept past the window is charged to the retention pool,
        // not the live budget, so it cannot refuse this init.
        let (init, charge) = fmp4::init_charged_configs(
            video.as_ref(),
            audio.as_ref(),
            video.is_none().then_some(0),
            self.fragment_quota.as_ref(),
        )
        .map_err(|_| {
            self.fragment_refused = true;
            MuxError::FragmentLimit
        })?;
        if init.is_empty() {
            return Err(MuxError::InvalidTracks);
        }
        let update = self.replace_tracks(video, audio, init, next_dts, now)?;
        if let Some(charge) = charge {
            self.inits
                .push((Arc::downgrade(&self.init), Arc::downgrade(&charge)));
        }
        Ok(update)
    }

    fn replace_tracks(
        &mut self,
        video: Option<VideoConfig>,
        audio: Option<AudioConfig>,
        data: Bytes,
        next_dts: Option<i64>,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        let mut update = self.interrupt_run(next_dts, now, None);
        if audio != self.audio || video.is_none() {
            // Carried samples are of the old audio configuration, and late
            // audio will not come as such.
            if !self.carried_audio.is_empty() {
                self.carried_audio.clear();
                update.media_loss = true;
            }
            self.close_late_audio(false);
        }
        if self.fragment_refused {
            // The new init was admitted, but sealing the old tail was not.
            // Release the unused successor backing and keep the old epoch.
            return Err(MuxError::FragmentLimit);
        }
        self.pending_audio = None;
        self.audio_run = None;
        self.audio_end = None;
        self.epoch_first_part_id = self.next_part_id;
        self.init = Arc::new(Initialization {
            id: self.init.id.checked_add(1).expect("codec epoch exhausted"),
            data,
        });
        self.concert_pictures = None;
        self.video = video;
        self.audio = audio;
        Ok(update)
    }

    /// Before any segment is served, the provisional audio lead belongs
    /// solely to this attempt. Abandon the offset together with its data.
    pub(super) fn discard_unpublished_run(&mut self) {
        debug_assert!(self.timing.is_none());
        self.pending_video = None;
        self.pending_audio = None;
        self.placed_audio = None;
        self.last_frame_ticks = None;
        self.offset = 0;
        self.audio_floor = 0;
        self.learning.clear();
        self.next_segment = None;
        self.part = None;
    }

    /// Ends the stream's current run at `end` (output time), dropping the
    /// frame there unless a transport hold preserves its AAC tail.
    /// Called for a hole or jump of over `BREAK_GAP` before `next`, or a
    /// segment about to outrun the target duration. The open part and
    /// segment close at `end` (a segment's last part may be short), video
    /// waits for a keyframe, and that keyframe is moved to `end` so output
    /// time carries straight on; the playlist marks the new segment as a
    /// discontinuity, since media was lost. A segment cannot be cut on a
    /// frame that is not a keyframe: the multivariant playlist promises
    /// `EXT-X-INDEPENDENT-SEGMENTS`.
    pub(super) fn break_stream(
        &mut self,
        end: i64,
        next: Pending,
        now: SystemTime,
        continuous_clock: bool,
    ) -> Result<Update, MuxError> {
        let held_video = self.pending_video.take();
        if self.timing.is_none() {
            // Nothing is served before the first segment completes: start
            // over, so the targets come from a whole segment.
            tracing::warn!("timestamps broke before the first segment was complete; starting over");
            let mut next = next;
            next.dts = next.dts.saturating_sub(self.offset);
            let media_loss = self.audio_units().1 != 0;
            self.discard_unpublished_run();
            self.pending_video = (next.sync && next.dts >= 0).then_some(next);
            return Ok(Update {
                media_loss,
                ..Update::default()
            });
        }
        tracing::warn!(
            gap_ms = (next.dts - end) / 90,
            keyframe = next.sync,
            "media broke off (stall, late keyframe or jump in time); new segment from the next keyframe, marked as a discontinuity"
        );
        // An explicit transport hold means audio and the returning IDR
        // share the same clock. Keep whole AAC units up to the existing
        // segment deadline before rebasing. Never carry audio from a
        // stalled or reset clock into the next run.
        let (end, media_loss) = match held_video {
            Some(cur)
                if (continuous_clock || (self.concert_audio && next.dts >= end))
                    && self.audio().is_some() =>
            {
                self.flush_held(cur, now, true, None)?
            }
            _ => (end, false),
        };
        let (closed, end) = self.close_run(end, now)?;
        let rebase = Rebase {
            end,
            continuous_clock,
        };
        if next.sync {
            let mut next = next;
            next.dts = self.resume_video(rebase, next.dts, next.cts);
            self.pending_video = Some(next);
            self.prepare_startup_audio(now);
        } else {
            self.rebase_to = Some(rebase);
            self.open_at_keyframe = true;
        }
        Ok(Update {
            part: closed,
            segment: closed,
            media_loss,
            ..Update::default()
        })
    }

    /// Ingest found transport damage and is withholding video until the
    /// next keyframe. Its timestamps are still the encoder's, so when that
    /// keyframe moves forward by more than `BREAK_GAP` the last good frame is
    /// held across the gap, as a shorter stall is, and the gap's audio is
    /// kept, instead of breaking the run and dropping it. The segment length
    /// limit still applies, and before the part timing is fixed, or on a jump
    /// back, the gap breaks as before.
    pub fn hold_next_gap(&mut self) {
        self.hold_gap = true;
    }

    /// Whether a gap before `next_dts` is held rather than broken.
    pub(super) fn holds_gap(
        &self,
        hold: bool,
        current_dts: i64,
        next_dts: i64,
        sync: bool,
    ) -> bool {
        hold && sync && next_dts > current_dts && self.timing.is_some()
    }

    /// The encoder went away; another connection may carry on the stream.
    /// Ends the current run, keeping what it holds: the held audio frame
    /// with its own duration, and the held video frame, whose duration is
    /// unknown, for as long as the frame before it, or until the end of the
    /// audio received if that is later (the last picture holds). Audio past
    /// a full part goes in one short final part, with additional whole
    /// parts permitted for AAC during a transport hold. What cannot fit
    /// the part target and the segment limit is dropped, and then the
    /// update says `media_loss`. Whatever video arrives next, from any
    /// clock, waits for a keyframe, is moved to carry straight on in output
    /// time, opens its part at once, and starts a segment marked as a
    /// discontinuity. Audio-only seals every accepted frame, whose duration
    /// is known, then rebases the next run after a discontinuity. For a cut
    /// on a clock that carries on, see [`Muxer::reconfigure_with_audio_at`].
    pub fn interrupt(&mut self, now: SystemTime) -> Update {
        self.buffers = PayloadBuffers::default();
        self.interrupt_run(None, now, None)
    }

    /// A mixed RTMP disconnect. The last AAC unit has a known end but
    /// the last picture has no successor to give it a duration. Repeating
    /// the previous interval (possibly a skipped picture) can otherwise
    /// insert a hole in the next connection's continuous audio.
    pub(crate) fn finish_with_aac(&mut self, now: SystemTime) -> Update {
        let boundary = self.pending_audio.as_ref().and_then(|sample| {
            // A fragment carries one base time and sample durations. If
            // the source jumped inside this part the last wire timestamp
            // can be ahead of that stored clock. Keep the existing break.
            if let Some(part) = &self.part
                && !part.audio.is_empty()
            {
                let placed = part.audio_end(0..part.audio.len())?;
                if i64::try_from(placed).ok()? != sample.dts {
                    return None;
                }
            }
            self.audio_ticks_up(sample.dts.checked_add(sample.samples)?)
        });
        self.buffers = PayloadBuffers::default();
        self.interrupt_run(None, now, boundary)
    }

    /// [`Muxer::interrupt`], or with `next_dts` a cut on a continuing clock
    /// ([`Muxer::reconfigure_with_audio_at`]).
    fn interrupt_run(
        &mut self,
        next_dts: Option<i64>,
        now: SystemTime,
        aac_boundary: Option<i64>,
    ) -> Update {
        let held = std::mem::take(&mut self.hold_gap);
        if self.fragment_refused {
            self.concert_pause = false;
            return self.interrupt_refused(now);
        }
        if self.concert_pause {
            return self
                .end_concert_pause(None, now)
                .unwrap_or_else(|_| self.interrupt_refused(now));
        }
        if self.video.is_none() {
            self.close_late_audio(false);
            self.audio_run = None;
            let Some(end) = self.audio_end.take() else {
                return Update::default();
            };
            let (closed, end, media_loss) = match self.close_run(end, now) {
                Ok((closed, end)) => (closed, end, false),
                Err(_) if self.fragment_refused => return self.interrupt_refused(now),
                Err(_) => (false, end, true),
            };
            self.rebase_to = Some(Rebase::unknown(end));
            return Update {
                part: closed,
                segment: closed,
                media_loss,
                ..Update::default()
            };
        }
        if self.timing.is_none() {
            self.close_late_audio(false);
            let media_loss = self.audio_units().1 != 0;
            self.discard_unpublished_run();
            return Update {
                media_loss,
                ..Update::default()
            };
        }
        let Some(cur) = self.pending_video.take() else {
            self.close_late_audio(false);
            // Between a cut on a continuing clock and its keyframe: what
            // comes next resumes where the old run ended, as after any cut.
            // The audio carried for the keyframe's part has no part now.
            // A non-keyframe break closed the previous segment, but the
            // last audio frame can still be waiting for a successor. It
            // has no part now and belongs to the departing input clock.
            let mut media_loss = self.pending_audio.take().is_some();
            if let Some(end) = self.cut_end.take() {
                self.rebase_to = Some(Rebase::unknown(end));
                media_loss |= !self.carried_audio.is_empty();
                self.carried_audio.clear();
            }
            return Update {
                media_loss,
                ..Update::default()
            };
        };
        let continuing = next_dts
            .map(|next| next.saturating_add(self.offset))
            .filter(|&next| self.continues(cur.dts, next));
        if let Some(next) = continuing {
            return match self.cut_continuing(cur, next, now) {
                Ok(update) => update,
                Err(_) => self.interrupt_refused(now),
            };
        }
        self.open_at_keyframe = true;
        let (end, lost) = match self.flush_held(cur, now, held && next_dts.is_none(), aac_boundary)
        {
            Ok(flushed) => flushed,
            Err(_) => return self.interrupt_refused(now),
        };
        self.close_late_audio(false);
        let (closed, end, media_loss) = match self.close_run(end, now) {
            Ok((closed, end)) => (closed, end, lost),
            Err(_) if self.fragment_refused => return self.interrupt_refused(now),
            Err(_) => (false, end, true),
        };
        self.rebase_to = Some(Rebase::unknown(end));
        // A clock that carries on past a gap too long to hold: its audio
        // stamped before the next keyframe can still arrive, and has no
        // part to join once the next run is rebased. It is counted.
        if let Some(next) = next_dts.map(|next| next.saturating_add(self.offset)) {
            self.open_late_audio(next, true);
        }
        Update {
            part: closed,
            segment: closed,
            media_loss,
            ..Update::default()
        }
    }

    /// Whether a cut on a continuing clock can end the run at the next
    /// keyframe, `next` (output time): later than the held frame, by no
    /// more than a break, and inside the open segment's limit.
    fn continues(&self, held: i64, next: i64) -> bool {
        let start = self.next_segment.as_ref().map_or(held, |s| s.start_dts);
        next > held
            && next - held <= BREAK_GAP
            && self.target.is_none_or(|t| next - start <= t.limit_ticks())
    }

    /// A cut on a continuing clock: the held audio and video frames go into
    /// the run, the video frame lasting until the next keyframe at `next`
    /// as far as the open part's target and the segment's limit allow, and
    /// the segment ends with its media, so `EXTINF` is the sum of its parts.
    /// A longer gap falls at the discontinuity. Output time is not moved.
    /// Audio past the segment's end is carried to the next run's first
    /// part, and the late-audio window opens ([`Muxer::late_audio_epoch`]).
    fn cut_continuing(
        &mut self,
        cur: Pending,
        next: i64,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        let held = cur.dts;
        self.open_video_part(cur.dts, now);
        let mut lost = self.flush_held_audio();
        // A window an earlier cut left open ends here.
        self.close_late_audio(false);
        let audio = self.placed_audio;
        let mut end = next;
        if let (Some(timing), Some(part)) = (self.timing, self.part.as_ref()) {
            end = end.min(part.start_dts.saturating_add(timing.target));
        }
        if let (Some(target), Some(segment)) = (self.target, self.next_segment.as_ref()) {
            end = end.min(segment.start_dts.saturating_add(target.limit_ticks()));
        }
        let fits = end > cur.dts
            && self.next_segment.as_ref().is_some_and(|segment| {
                segment
                    .bytes
                    .checked_add(segment.audio_bytes)
                    .and_then(|n| n.checked_add(cur.data.len()))
                    .is_some_and(|n| n <= MAX_SEGMENT_BYTES)
            });
        if fits {
            if let Some(segment) = self.next_segment.as_mut() {
                segment.bytes += cur.data.len();
            }
            let frame = Frame {
                dts: cur.dts,
                next_dts: end,
                cts: cur.cts,
                sync: cur.sync,
                data: cur.data,
            };
            self.place_video(frame, true)?;
        } else {
            lost = true;
            if self.part.as_ref().is_some_and(|p| !p.video.is_empty()) {
                self.rotate_part(cur.dts, cur.dts)?;
            }
        }
        // The part after the cut holds only the audio past the old end.
        let leftover = self.part.take();
        let closed = self
            .next_segment
            .as_ref()
            .is_some_and(|s| !s.parts.is_empty());
        // The segment ends with its media.
        let end = match &self.next_segment {
            Some(segment) if closed => segment.media_end,
            _ => end,
        };
        if closed {
            self.note_run_end();
            self.rotate_segment(end, now, false)?;
        } else {
            self.next_segment = None;
        }
        if let Some(part) = leftover {
            self.carried_audio = part.audio_times.into_iter().zip(part.audio).collect();
        }
        tracing::debug!(
            gap_ms = (next - held) / 90,
            held_ms = (end - held) / 90,
            audio_past_ms = audio.map_or(0, |(_, a)| (a - held) / 90),
            carried = self.carried_audio.len(),
            "codec change cut: the old run ends with its media"
        );
        self.pending_video = None;
        self.discontinuity_next = true;
        self.breaks += 1;
        self.rebase_to = None;
        self.cut_end = Some(end);
        self.open_late_audio(next, false);
        self.open_at_keyframe = true;
        Ok(Update {
            part: fits || closed,
            segment: closed,
            media_loss: lost,
            ..Update::default()
        })
    }

    /// Opens the late-audio window of a cut whose next keyframe is at
    /// `keyframe` (output time), from half-way through the last audio frame
    /// taken: a repeat of that frame is refused, and the frame after it,
    /// whatever its rounding, is late audio. With no audio short of the
    /// keyframe, there is nothing to wait for. `closed`: the next run has
    /// no part late audio may join.
    fn open_late_audio(&mut self, keyframe: i64, closed: bool) {
        let Some((at, end)) = self.placed_audio.filter(|_| self.audio.is_some()) else {
            self.audio_floor = self.audio_floor.max(keyframe);
            return;
        };
        let floor = at + (end - at) / 2;
        self.audio_floor = floor;
        if floor >= keyframe {
            return;
        }
        self.late_audio = Some(LateAudio {
            epoch: self.init.id,
            floor,
            keyframe,
            closed,
            reached: end,
            frame: end - at,
            dropped: 0,
        });
    }

    /// Ends the late-audio window. `caught_up`: audio stamped at or after
    /// the keyframe has arrived, so no more is late. Otherwise (the next
    /// cut, video two seconds on, a change of audio) the epoch is also
    /// counted as lost if its audio ends more than one frame short of the
    /// keyframe, or the held frame is late and will be dropped. Anything
    /// stamped before the keyframe that arrives later is refused.
    pub(super) fn close_late_audio(&mut self, caught_up: bool) {
        let Some(late) = self.late_audio.take() else {
            return;
        };
        let held_late = self
            .pending_audio
            .as_ref()
            .and_then(|held| self.audio_ticks(held.dts))
            .is_some_and(|at| at >= late.floor && at < late.keyframe);
        let short = late.reached.saturating_add(late.frame) < late.keyframe;
        let lost = late.dropped > 0 || (!caught_up && (short || held_late));
        if lost {
            self.note_late_loss(late.epoch);
        }
        self.audio_floor = self.audio_floor.max(late.keyframe);
        tracing::debug!(
            epoch = late.epoch,
            dropped = late.dropped,
            caught_up,
            short_ms = (late.keyframe - late.reached) / 90,
            lost,
            "late audio window closed"
        );
    }

    fn note_late_loss(&mut self, epoch: u64) {
        if !self.late_lost.contains(&epoch) {
            // Bounded for a caller that never drains it: the oldest go.
            if self.late_lost.len() >= MAX_LATE_LOST {
                self.late_lost.remove(0);
            }
            self.late_lost.push(epoch);
        }
    }

    /// Whether audio at `at` (output time) is late audio with no part to
    /// join: stamped in the window, arriving after the new run's first
    /// part closed (or before it opened). It is counted against its epoch.
    pub(super) fn drop_late(&mut self, at: i64) -> bool {
        let no_part = self.part.is_none();
        let Some(late) = self.late_audio.as_mut() else {
            return false;
        };
        if !(late.closed || no_part) || at < late.floor || at >= late.keyframe {
            return false;
        }
        late.dropped += 1;
        self.late_dropped += 1;
        let epoch = late.epoch;
        self.note_late_loss(epoch);
        true
    }

    /// A run took the audio frame from `at` to `end` (output time).
    pub(super) fn took_audio(&mut self, at: i64, end: i64) {
        self.placed_audio = Some((at, end));
        if let Some(late) = self.late_audio.as_mut() {
            late.reached = late.reached.max(end);
        }
    }

    /// Before an interrupt cuts a video-led run: writes the held audio frame
    /// and the held video frame into it, so the cut loses nothing it has.
    /// Returns where the run now ends, and whether anything still had to go.
    ///
    /// - The held audio frame keeps its own duration (1024 samples for AAC,
    ///   the TOC duration for Opus), as a frame before a gap does.
    /// - The held video frame's duration is unknown, since no frame follows
    ///   it. It lasts as long as the frame before it did (or, with no frame
    ///   before it, the SPS frame rate's interval, else 1/30 s), and longer
    ///   if audio already received runs past that: then until the audio's
    ///   end, so the run ends with both tracks and the next run does not
    ///   overlap this one's audio. The last picture holds while that audio
    ///   plays.
    /// - Neither may carry the open part past the part target or the
    ///   segment past its limit, or `EXTINF` and `PART DURATION` would not
    ///   match the media. The video frame then ends at the part's target,
    ///   and audio past it goes in one short final part of the segment, as
    ///   long as that part fits within a part target and the segment limit.
    ///   After transport damage, consecutive AAC can instead fill several
    ///   complete parts before that final part, within the same segment.
    ///   What still cannot fit is dropped and reported as lost.
    fn flush_held(
        &mut self,
        cur: Pending,
        now: SystemTime,
        transport_hold: bool,
        aac_boundary: Option<i64>,
    ) -> Result<(i64, bool), MuxError> {
        let Some(timing) = self.timing else {
            return Ok((cur.dts, true));
        };
        self.open_video_part(cur.dts, now);
        let mut lost = self.flush_held_audio();
        let (Some(part), Some(segment)) = (self.part.as_ref(), self.next_segment.as_ref()) else {
            return Ok((cur.dts, true));
        };
        // Round the absolute end only once. Adding a rounded duration
        // to a floored start can end a separate 44.1 kHz tail part one
        // tick early and overlap the next connection by one AAC sample.
        let stored_end = |range| self.audio_ticks_up(i64::try_from(part.audio_end(range)?).ok()?);
        let units = part.audio.len();
        let audio_end = stored_end(0..units);
        let frame = self.last_frame_ticks.filter(|t| *t > 0).unwrap_or_else(|| {
            self.video
                .as_ref()
                .and_then(VideoConfig::fps)
                .filter(|fps| *fps >= 1.0)
                .map_or(3000, |fps| {
                    (f64::from(VIDEO_TIMESCALE) / fps).round() as i64
                })
        });
        // A terminal RTMP picture can end at the sealed AAC boundary.
        // Keep every real DTS/PTS, including reordering, and never treat
        // missing or stopped audio as a continuous tail. RTMP rounds each
        // timestamp to milliseconds, so a tie may be just under 1 ms
        // before the picture. It still needs one positive video tick.
        let wanted = match (aac_boundary, audio_end) {
            (Some(end), Some(placed))
                if !transport_hold
                    && !lost
                    && cur.cts == 0
                    && self.presented_end.is_none_or(|p| p <= cur.dts)
                    && end == placed
                    && end > cur.dts.saturating_sub(90) =>
            {
                end.max(cur.dts + 1)
            }
            _ => audio_end.map_or(cur.dts + frame, |a| a.max(cur.dts + frame)),
        };
        let part_limit = part.start_dts + timing.target;
        let segment_limit = self.target.map_or(i64::MAX, |t| {
            segment.start_dts.saturating_add(t.limit_ticks())
        });
        let limit = part_limit.min(segment_limit);
        let mut end = wanted.min(limit);
        if end <= cur.dts {
            return Ok((cur.dts, true));
        }
        // Decide membership separately from the rounded video cut.
        // A late wire stamp inside this part can follow the video end
        // while its entire encoded sample still fits. A new part has
        // its own base time, so measure each candidate run separately.
        let mut split = part.audio_times.partition_point(|&(at, _)| at < limit);
        let retain_aac = transport_hold && self.audio().is_some();
        let tail_end = |from: usize, start| {
            if part.audio_times.get(from)?.0 < start {
                return None;
            }
            stored_end(from..units)
                .filter(|&to| to > start && to <= segment_limit && to - start <= timing.target)
        };
        // A straddling unit can itself be the whole tail. Leave it
        // for that part if the picture can end on its real boundary.
        // Never shorten an interior part below the 85% cut.
        if let Some(index) = split.checked_sub(1)
            && stored_end(0..split).is_some_and(|to| to > end)
        {
            let (at, base) = part.audio_times[index];
            if at > cur.dts
                && at < end
                && at - part.start_dts >= timing.cut
                && end < segment_limit
                && (retain_aac || tail_end(index, at).is_some())
            {
                // A damaged tail may stop before even its first unit.
                // The preceding unit must still end before the resume.
                end = if retain_aac {
                    i64::try_from(base)
                        .ok()
                        .and_then(|n| self.audio_ticks_up(n))
                        .unwrap_or(at)
                } else {
                    at
                };
                split = index;
            } else {
                // The picture cannot end before this unit. Keep it only
                // if a following part moves the resume point beyond it.
                let follows = if retain_aac {
                    end - part.start_dts >= timing.cut
                        && self
                            .aac_tail_part(split, end, segment_limit, timing)
                            .is_some()
                } else {
                    tail_end(split, end).is_some()
                };
                if !follows {
                    split = index;
                }
            }
        }
        let can_append = split < units && end - part.start_dts >= timing.cut && end < segment_limit;
        let tail = tail_end(split, end);
        let total = segment
            .bytes
            .checked_add(segment.audio_bytes)
            .and_then(|n| n.checked_add(cur.data.len()));
        if total.is_none_or(|n| n > MAX_SEGMENT_BYTES) {
            return Ok((cur.dts, true));
        }
        if let Some(segment) = self.next_segment.as_mut() {
            segment.bytes += cur.data.len();
        }
        let frame = Frame {
            dts: cur.dts,
            next_dts: end,
            cts: cur.cts,
            sync: cur.sync,
            data: cur.data,
        };
        self.place_video_with_audio(frame, true, Some(split))?;
        if can_append {
            if retain_aac {
                end = self.seal_aac_tail(end, segment_limit, timing)?;
            } else if let Some(tail) = tail {
                self.rotate_prefix(tail, tail, units - split)?;
                end = tail;
            }
        }
        lost |= self.part.as_ref().is_some_and(|p| !p.audio.is_empty());
        Ok((end, lost))
    }

    /// Plan one legal AAC part before moving any samples. The picture
    /// cut and the actual tail writer must agree on whether a part follows.
    pub(super) fn aac_tail_part(
        &self,
        from: usize,
        end: i64,
        limit: i64,
        timing: PartTiming,
    ) -> Option<(i64, usize)> {
        let part = self.part.as_ref()?;
        let &(at, mut next) = part.audio_times.get(from)?;
        let first = next;
        let rate = self.audio()?.sample_rate;
        // As with AAC clock checks on input, allow up to two milliseconds
        // of timestamp quantisation, plus one sample for rounding.
        let tolerance = self
            .audio()
            .filter(|_| self.concert_audio)
            .map_or(2, |a| concert_aac_tolerance(a.sample_rate) as u64);
        let maximum_lead = if self.concert_audio {
            self.concert_aac_step()
        } else {
            self.audio_ticks_up(AAC_FRAME)
        }
        .unwrap_or(0);
        let rounded_start = i64::try_from(next)
            .ok()
            .and_then(|n| self.audio_ticks_up(n));
        if (at < end && rounded_start != Some(end)) || at - end > maximum_lead {
            return None;
        }
        // As during a live pause, a late first unit leaves a hole after
        // the clamped picture. Only actual audio spends the part target.
        let media_start = if self.concert_pause { end.max(at) } else { end };
        let deadline = media_start.saturating_add(timing.target).min(limit);
        let mut cut = end;
        let mut count = 0;
        for (index, (&(_, base), sample)) in part.audio_times[from..]
            .iter()
            .zip(&part.audio[from..])
            .enumerate()
        {
            if base != next || i64::from(sample.duration).abs_diff(AAC_FRAME) > tolerance {
                break;
            }
            next = base.saturating_add(u64::from(sample.duration));
            if i128::from(next - first) * i128::from(VIDEO_TIMESCALE)
                > i128::from(timing.target) * i128::from(rate)
            {
                break;
            }
            // The next wire timestamp is rounded down. The next
            // unit might not seal, so close after this exact sample.
            let boundary = i64::try_from(next)
                .ok()
                .and_then(|n| self.audio_ticks_up(n));
            let Some(at) = boundary.filter(|&at| at > cut && at <= deadline) else {
                break;
            };
            cut = at;
            count = index + 1;
        }
        (count != 0).then_some((cut, count))
    }

    /// A damaged picture does not invalidate the complete AAC after it.
    /// Cut only at real sample boundaries. Do not span a missing PES with
    /// one track run, invent frames or open a segment without a keyframe.
    pub(super) fn seal_aac_tail(
        &mut self,
        mut end: i64,
        limit: i64,
        timing: PartTiming,
    ) -> Result<i64, MuxError> {
        // Bound work even with a very long first segment or tiny parts.
        for _ in 0..64 {
            let Some((cut, count)) = self.aac_tail_part(0, end, limit, timing) else {
                break;
            };
            // A crossing AAC unit in the preceding picture part is not
            // part of this trun. Both clocks must meet the interior cut.
            let last = cut - end < timing.cut || !self.full_aac_part(count, timing);
            self.rotate_prefix(cut, cut, count)?;
            end = cut;
            if last {
                break;
            }
        }
        Ok(end)
    }

    pub(super) fn full_aac_part(&self, count: usize, timing: PartTiming) -> bool {
        let (Some(part), Some(audio)) = (&self.part, self.audio()) else {
            return false;
        };
        let samples: u64 = part.audio[..count]
            .iter()
            .map(|s| u64::from(s.duration))
            .sum();
        i128::from(samples) * i128::from(VIDEO_TIMESCALE) * 100
            >= i128::from(timing.target) * 85 * i128::from(audio.sample_rate)
    }

    /// The held audio frame into the open part, with its own duration.
    /// Returns whether it had to be dropped. A frame from before this run
    /// (under the floor a rebase set) is not this run's to keep, and late
    /// audio with no part to join is dropped as [`Muxer::push_audio`]
    /// drops it, counted against its own epoch.
    pub(super) fn flush_held_audio(&mut self) -> bool {
        let Some(held) = self.pending_audio.take() else {
            return false;
        };
        if self.audio.is_none() {
            return false;
        }
        let Some(at) = self.audio_ticks(held.dts) else {
            return true;
        };
        if self.drop_late(at) || at < self.audio_floor {
            return false;
        }
        let end = self
            .audio_ticks_up(held.samples)
            .map_or(at, |ticks| at.saturating_add(ticks));
        let (Some(part), Some(segment)) = (self.part.as_mut(), self.next_segment.as_mut()) else {
            return true;
        };
        let bytes = segment
            .bytes
            .checked_add(segment.audio_bytes)
            .and_then(|n| n.checked_add(held.data.len()));
        if part.audio.len() >= MAX_OPEN_AUDIO_SAMPLES || bytes.is_none_or(|n| n > MAX_SEGMENT_BYTES)
        {
            return true;
        }
        segment.audio_bytes += held.data.len();
        part.audio_times.push((at, held.dts as u64));
        part.audio.push(Sample {
            duration: held.samples as u32,
            cts: 0,
            sync: true,
            data: held.data,
        });
        self.took_audio(at, end);
        false
    }

    // A refused unsealed suffix must not extend the accepted prefix's duration.
    // Seal only already-admitted parts, then discard unencoded pending input.
    fn interrupt_refused(&mut self, now: SystemTime) -> Update {
        self.close_late_audio(false);
        self.cut_end = None;
        self.carried_audio.clear();
        let had_run =
            self.next_segment.is_some() || self.pending_video.is_some() || self.audio_run.is_some();
        self.part = None;
        self.pending_video = None;
        self.pending_audio = None;
        self.learning.clear();
        self.audio_run = None;
        self.audio_end = None;
        // A refused first part has no open segment media to close. The
        // last admitted part still owns the audio and presentation clocks,
        // even when a new segment or codec epoch has already opened.
        if let Some(clock) = self.sealed_clock {
            self.presented_end = clock.presented_end;
            self.rebase_to = Some(Rebase::unknown(clock.end));
            self.open_at_keyframe = true;
        } else {
            self.presented_end = None;
        }
        let end = self
            .next_segment
            .as_ref()
            .filter(|segment| !segment.parts.is_empty())
            .map(|segment| segment.media_end);
        let closed = if let Some(end) = end {
            self.note_run_end();
            self.rotate_segment(end, now, false).is_ok()
        } else {
            self.next_segment = None;
            false
        };
        self.discontinuity_next = true;
        if had_run {
            self.breaks += 1;
        }
        Update {
            segment: closed,
            media_loss: true,
            ..Update::default()
        }
    }

    /// Closes the open part and segment at `end`, drops the held frame,
    /// and marks the next segment as a discontinuity. Returns whether a
    /// segment was closed, and where it ends: with its media, so before
    /// `end` if the last part was a clamped frame's or the open part,
    /// with no video, is dropped. The next run resumes there.
    pub(super) fn close_run(&mut self, end: i64, now: SystemTime) -> Result<(bool, i64), MuxError> {
        if let Some(part) = self.part.as_ref().filter(|p| !p.video.is_empty()) {
            // A timestamp break can leave an unsealed picture shorter
            // than its final audio packet. Hold that last picture through
            // the packet where both targets permit, without bringing
            // another packet into this run or retiming reordered frames.
            let split = part.audio_before(end);
            let mut cut = end;
            if self.presented_end == Some(end)
                && let Some(at) = part.audio_end(0..split)
                && let Ok(sample) = i64::try_from(at)
                && let Some(at) = self.audio_ticks_up(sample)
                && at > end
                && self.timing.is_some_and(|t| at - part.start_dts <= t.target)
                && let (Some(target), Some(segment)) = (self.target, &self.next_segment)
                && at - segment.start_dts <= target.limit_ticks()
                && let Some(frame) = self.part.as_mut().and_then(|p| p.video.last_mut())
                && frame.cts == 0
            {
                frame.duration += (at - end) as u32;
                self.presented_end = Some(at);
                cut = at;
            }
            self.rotate_prefix(cut, cut, split)?;
        } else if self.video.is_none() && self.part.as_ref().is_some_and(|p| !p.audio.is_empty()) {
            self.rotate_part(end, end)?;
        }
        // An open part with no video (audio alone) is dropped.
        self.part = None;
        let closed = self
            .next_segment
            .as_ref()
            .is_some_and(|s| !s.parts.is_empty());
        let end = match &self.next_segment {
            Some(segment) if closed => segment.media_end,
            _ => end,
        };
        let result = if closed {
            self.note_run_end();
            self.rotate_segment(end, now, false)
        } else {
            self.next_segment = None;
            Ok(())
        };
        self.pending_video = None;
        self.discontinuity_next = true;
        self.breaks += 1;
        // EXTINF still describes just the admitted part spans. Resume
        // after both tracks if the final audio unit straddles a video cut.
        let resume = self.sealed_clock.map_or(end, |clock| clock.end.max(end));
        result.map(|()| (closed, resume))
    }

    /// Where a keyframe with composition offset `cts` resumes a run that
    /// ended at `end`: there, unless the old run's reordered frames are still
    /// presented past it. Then later, so display time never steps back; the
    /// decode-time hole this leaves is at most the old run's reorder delay.
    fn resume_at(&self, end: i64, cts: i32) -> i64 {
        self.presented_end
            .map_or(end, |presented| end.max(presented - i64::from(cts)))
    }

    pub(super) fn resume_video(&mut self, rebase: Rebase, from: i64, cts: i32) -> i64 {
        let to = self.resume_at(rebase.end, cts);
        let skipped = (rebase.continuous_clock && from >= to)
            .then(|| ticks_to_duration(from.saturating_sub(to), VIDEO_TIMESCALE));
        self.note_recording_cut(to.saturating_add(i64::from(cts)), skipped);
        self.rebase(from, to);
        to
    }

    pub(super) fn note_recording_cut(&mut self, pts: i64, skipped: Option<Duration>) {
        // If another cut happens before this run ever seals a part, keep
        // the next real resume position, but the missing span is uncertain.
        self.recording_cut = u64::try_from(pts).ok().map(|pts_90khz| RecordingCut {
            pts_90khz,
            skipped: if self.recording_cut.is_some() {
                None
            } else {
                skipped
            },
        });
    }

    /// Moves output time so that input now at output `from` lands at `to`.
    fn rebase(&mut self, from: i64, to: i64) {
        self.hold_gap = false;
        let shift = to.saturating_sub(from);
        self.offset = self.offset.saturating_add(shift);
        // The first aligned packet is timestamped in whole audio samples.
        // Compare it with the same round trip through the audio clock.
        self.audio_floor = match self.audio.map(|a| a.sample_rate()) {
            Some(rate) if rate > 0 => {
                let samples = to.saturating_mul(i64::from(rate)) / i64::from(VIDEO_TIMESCALE);
                self.audio_ticks(samples).unwrap_or(to)
            }
            _ => to,
        };
        if let Some(late) = self.late_audio.as_mut() {
            // Late audio is stamped on the input clock.
            late.floor = late.floor.saturating_add(shift);
            late.keyframe = late.keyframe.saturating_add(shift);
            late.reached = late.reached.saturating_add(shift);
        }
        // Its timestamp was taken with the old offset.
        self.pending_audio = None;
    }
}
