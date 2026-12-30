//! Concert audio: sound that carries on while the picture is away, and the
//! start of a stream whose sound and picture do not arrive together.

use std::collections::VecDeque;
use std::time::{Duration, SystemTime};

use bytes::Bytes;

use super::{
    AAC_FRAME, BREAK_GAP, ConcertFallback, Frame, MAX_OPEN_AUDIO_SAMPLES, MAX_SEGMENT_BYTES,
    MuxError, Muxer, Rebase, Update, concert_aac_tolerance,
};
use crate::PartTiming;
use crate::codec::AacConfig;
use crate::fmp4::VIDEO_TIMESCALE;
use crate::time::duration_to_ticks;

impl Muxer {
    /// Set only while the initial A/V target is still undecided. A
    /// reconnect must honour the original target and programme identity.
    pub(crate) fn enable_concert_audio(&mut self) {
        if self.target.is_none() && self.audio().is_some() {
            self.concert_audio = true;
        }
    }

    /// A damaged initial GOP has not established a public clock. Its
    /// complete AAC samples can still form a first, audio-only epoch.
    pub(crate) fn can_recover_concert_startup(&self) -> bool {
        self.concert_audio
            && self.timing.is_none()
            && !self.fragment_refused
            && self.video.is_some()
            && self.next_part_id == 0
            && self.audio.is_some()
    }

    pub(crate) fn concert_startup_break(&self, dts: i64) -> bool {
        self.can_recover_concert_startup()
            && self.pending_video.as_ref().is_some_and(|picture| {
                dts.saturating_add(self.offset).abs_diff(picture.dts) > BREAK_GAP as u64
            })
    }

    /// Transfer the bounded open samples without duplicating their
    /// backing storage. Restore source PTS prior to the pre-roll offset.
    pub(crate) fn into_startup_aac(
        mut self,
        origin: i64,
    ) -> impl DoubleEndedIterator<Item = (i64, Bytes)> {
        debug_assert!(self.can_recover_concert_startup());
        let base = origin.saturating_sub(self.offset);
        let last = self
            .pending_audio_frontier()
            .zip(self.pending_audio.take())
            .map(|(at, sample)| (at, sample.data));
        self.part
            .take()
            .into_iter()
            .flat_map(|part| {
                part.audio_times
                    .into_iter()
                    .zip(part.audio)
                    .map(|((at, _), sample)| (at, sample.data))
            })
            .chain(last)
            .map(move |(at, data)| (base.saturating_add(at), data))
    }

    /// Effective sample-clock frontier, including offset and backward-PTS
    /// clamp. The next video AU only supplies duration up to this point.
    pub(crate) fn startup_video_replayable(&self, dts: i64) -> bool {
        let at = dts.saturating_add(self.offset);
        dts >= 0
            && self
                .pending_video
                .as_ref()
                .is_some_and(|pending| at >= pending.dts)
            && self
                .pending_audio_frontier()
                .is_some_and(|frontier| at <= frontier)
    }

    /// Project the logical AAC payload/count before copying the next frame.
    /// The current pending frame becomes staged; its successor is pending.
    pub(crate) fn startup_audio_projection(&self, pts: i64, bytes: usize) -> (usize, usize) {
        if pts < 0 || pts.saturating_add(self.offset) < 0 {
            return (0, 0); // Existing pre-IDR policy drops this input outright.
        }
        let pending = self.pending_audio.as_ref();
        let part = self.part.as_ref();
        let retained = pending.map_or(0, |p| p.data.len())
            + part.map_or(0, |p| p.audio.iter().map(|a| a.data.len()).sum::<usize>());
        let frames = usize::from(pending.is_some()) + part.map_or(0, |p| p.audio.len());
        (retained.saturating_add(bytes), frames.saturating_add(1))
    }

    /// Retained effective AAC start span after one admission/replay step.
    pub(crate) fn startup_audio_span(&self) -> Option<i64> {
        self.pending_audio.as_ref()?;
        let Some(latest) = self.pending_audio_frontier() else {
            return Some(i64::MAX);
        };
        let first = self
            .part
            .as_ref()
            .and_then(|p| p.audio_times.first())
            .map_or(latest, |at| at.0);
        Some(latest.saturating_sub(first))
    }

    #[cfg(test)]
    pub(crate) fn staged_audio_for_test(&self) -> (usize, usize, Option<i64>) {
        // Logical AAC payload lower bound, frame count and effective span;
        // no allocator/capacity or RSS claim. Includes the pending AAC frame.
        let pending = self.pending_audio.as_ref();
        let part = self.part.as_ref();
        let bytes = pending.map_or(0, |p| p.data.len())
            + part.map_or(0, |p| p.audio.iter().map(|a| a.data.len()).sum::<usize>());
        let frames = usize::from(pending.is_some()) + part.map_or(0, |p| p.audio.len());
        let span = self.audio.and_then(|config| {
            let latest = pending?.dts * 90_000 / i64::from(config.sample_rate());
            let first = part
                .and_then(|p| p.audio_times.first())
                .map_or(latest, |a| a.0);
            Some(latest - first)
        });
        (bytes, frames, span)
    }

    /// Counts whole access units exactly once as audio moves from the
    /// held frame to the open part, across a cut, then into a sealed part.
    pub(crate) fn audio_units(&self) -> (u64, usize) {
        let staged = usize::from(self.pending_audio.is_some())
            + self.carried_audio.len()
            + self.part.as_ref().map_or(0, |p| p.audio.len());
        (self.sealed_audio, staged)
    }

    /// TS or RTMP startup has a real pending IDR and immutable A/V configuration,
    /// but must stage its first AAC batch before replay can close parts.
    /// This opens metadata only: the second video AU still supplies duration,
    /// and normal callers continue to open the run in push_video as before.
    pub(crate) fn prepare_startup_audio(&mut self, now: SystemTime) {
        if self.video.is_some()
            && self.audio.is_some()
            && let Some(dts) = self.pending_video.as_ref().map(|frame| frame.dts)
        {
            self.open_video_part(dts, now);
        }
    }

    /// RTMP and TS interleave by wire order. A short contiguous AAC run received
    /// before the first IDR may start before, at or *after* that picture.
    /// Only the duration preceding it shifts video. Discard distant stamps
    /// and leave room for a picture inside the first part.
    pub(crate) fn prepend_startup_audio(
        &mut self,
        idr: i64,
        lead: &mut VecDeque<(i64, Bytes)>,
        now: SystemTime,
    ) -> Result<(), MuxError> {
        self.prepend_lead(idr, lead, now, false)
    }

    /// TS lost a picture before the first segment. The ingress bound still
    /// applies and only contiguous AAC following the last gap is eligible.
    pub(crate) fn prepend_after_loss(
        &mut self,
        idr: i64,
        lead: &mut VecDeque<(i64, Bytes)>,
        now: SystemTime,
    ) -> Result<(), MuxError> {
        self.prepend_lead(idr, lead, now, true)
    }

    fn prepend_lead(
        &mut self,
        idr: i64,
        lead: &mut VecDeque<(i64, Bytes)>,
        now: SystemTime,
        transport_loss: bool,
    ) -> Result<(), MuxError> {
        let (Some(video), Some(config), Some(&(last, _))) =
            (&self.pending_video, self.audio(), lead.back())
        else {
            return Ok(());
        };
        if !video.sync
            || video.dts != self.offset
            || self.pending_audio.is_some()
            || !self.carried_audio.is_empty()
            || self.part.as_ref().is_some_and(|p| {
                p.start_dts != video.dts || !p.video.is_empty() || !p.audio.is_empty()
            })
        {
            return Ok(());
        }
        let rate = config.sample_rate;
        if rate == 0 {
            return Err(MuxError::InvalidAudio);
        }
        let frame_ms = (AAC_FRAME * 1000 + i64::from(rate) - 1) / i64::from(rate);
        let max_lead = if self.concert_audio {
            self.concert_aac_step().unwrap_or(0)
        } else {
            frame_ms * 90
        };
        if idr.saturating_sub(last) > max_lead {
            return Ok(()); // stale pre-roll across a clock gap
        }
        const MAX_SKEW: i64 = 160 * 90;
        let cut = self.timing.map_or_else(
            || duration_to_ticks(self.cfg.part_min, VIDEO_TIMESCALE),
            |timing| timing.cut,
        );
        // No frame interval from this connection exists yet. A stall just
        // before the previous disconnect must not consume the new lead.
        // For a fresh, damaged TS programme only, retain complete parts
        // before the first IDR. With 200 ms parts the 15% cutting window
        // fits at least one 32 kHz or faster AAC frame. A published run
        // keeps its previous first-picture contract and segment deadline.
        let available = if transport_loss
            && self.timing.is_none()
            && self.cfg.part_min >= Duration::from_millis(200)
            && rate >= 32_000
        {
            90_000
        } else {
            cut.saturating_sub(3000).clamp(0, MAX_SKEW)
        };
        let skip = lead
            .iter()
            .take_while(|(at, _)| idr.saturating_sub(*at) > available)
            .count();
        let count = lead
            .iter()
            .skip(skip)
            .take_while(|(at, _)| at.saturating_sub(idr) <= MAX_SKEW)
            .count();
        if count == 0 {
            return Ok(());
        }
        let start = idr.min(lead[skip].0);
        let next = self
            .offset
            .checked_add(idr - start)
            .ok_or(MuxError::Timestamp)?;

        // Admit the entire batch, including space for the pending IDR,
        // before opening the part, draining a packet or moving a clock.
        if count > MAX_OPEN_AUDIO_SAMPLES {
            return Err(MuxError::SegmentTooLarge);
        }
        let mut bytes = video.data.len();
        for (at, data) in lead.iter().skip(skip).take(count) {
            let pts = at.checked_sub(start).ok_or(MuxError::Timestamp)?;
            self.offset
                .checked_add(pts)
                .and_then(|t| t.checked_mul(i64::from(rate)))
                .ok_or(MuxError::Timestamp)?;
            bytes = bytes
                .checked_add(data.len())
                .ok_or(MuxError::SegmentTooLarge)?;
        }
        self.check_audio_admission(0, bytes)?;
        self.prepare_startup_audio(now);
        for (at, data) in lead.drain(skip..skip + count) {
            self.stage_admitted_audio(at - start + self.offset, rate, AAC_FRAME, data);
        }
        self.offset = next;
        self.pending_video.as_mut().expect("initial IDR").dts = next;
        Ok(())
    }

    /// An IDR rounded up to the next millisecond can precede an AAC
    /// packet rounded down on the wire. Only continue an already admitted
    /// prefix inside this open part, exactly one quantised frame later.
    pub(crate) fn push_rounded_lead_tail(&mut self, payload: &[u8]) -> Result<(), MuxError> {
        let (Some(video), Some(part), Some(prev), Some(config)) = (
            &self.pending_video,
            &self.part,
            &self.pending_audio,
            self.audio(),
        ) else {
            return Ok(());
        };
        let rate = config.sample_rate;
        let Some(at) = self.offset.checked_sub(90) else {
            return Ok(());
        };
        if rate == 0
            || !video.sync
            || video.dts != self.offset
            || part.start_dts > at
            || !part.video.is_empty()
            || at < 0
        {
            return Ok(());
        }
        let scale = i64::from(rate);
        at.checked_mul(scale).ok_or(MuxError::Timestamp)?;
        // Adjacent rounded timestamps can differ by either the floor
        // or ceiling of the interval. Check against the actual previous
        // sample, including any rebase of a published timeline.
        let lo = AAC_FRAME * 1000 / scale;
        let hi = (AAC_FRAME * 1000 + scale - 1) / scale;
        if !(lo..=hi).any(|step| {
            let last = at - step * 90;
            last >= part.start_dts && last * scale / i64::from(VIDEO_TIMESCALE) == prev.dts
        }) {
            return Ok(());
        }
        let bytes = payload
            .len()
            .checked_add(video.data.len())
            .ok_or(MuxError::SegmentTooLarge)?;
        self.check_audio_admission(0, bytes)?;
        let data = self.copy_sample(payload);
        self.stage_admitted_audio(at, rate, AAC_FRAME, data);
        Ok(())
    }

    pub(crate) fn awaiting_concert_idr(&self) -> bool {
        self.concert_audio
            && self.video.is_some()
            && self.pending_video.is_none()
            && self.rebase_to.is_some()
            && self.next_segment.is_none()
    }

    /// A returning IDR can also lead the sound. Let TS hold the picture
    /// on its existing bounded queue until the sound reaches it. Rebasing
    /// the IDR to an earlier sealed AAC edge would erase the audio in flight.
    pub(crate) fn wait_for_concert_audio(&self, dts: i64) -> bool {
        if !self.concert_audio || !self.hold_gap || self.video.is_none() {
            return false;
        }
        let at = dts.saturating_add(self.offset);
        let late = self
            .target
            .zip(self.next_segment.as_ref())
            .is_some_and(|(target, segment)| {
                at > segment.start_dts.saturating_add(target.limit_ticks())
            });
        (self.concert_pause || late)
            && self
                .pending_audio_frontier()
                .is_some_and(|last| (1..=BREAK_GAP).contains(&at.saturating_sub(last)))
    }

    pub(crate) fn stale_concert_idr(&self, dts: i64) -> bool {
        self.concert_pause
            && self.part.as_ref().is_some_and(|part| {
                let late = part
                    .start_dts
                    .saturating_sub(dts.saturating_add(self.offset));
                (1..=BREAK_GAP).contains(&late)
            })
    }

    /// If a pause is about to exhaust its fixed segment, or AAC itself
    /// breaks, move to a separate run before accepting the next sample.
    /// Only switch when a whole AAC part fits the inherited timing.
    pub(crate) fn concert_fallback(&self, pts: i64) -> Option<ConcertFallback> {
        if !self.concert_audio || !self.hold_gap || self.video.is_none() {
            return None;
        }
        let aac = self.audio()?;
        let segment = self.next_segment.as_ref()?;
        let target = self.target?;
        let frame = self.audio_ticks_up(AAC_FRAME)?;
        let at = pts.saturating_add(self.offset);
        let limit = segment.start_dts.saturating_add(target.limit_ticks());
        // Compare in the sample timescale used by stage_admitted_audio.
        // Converting the held sample back to ticks first can add several
        // ticks of rounding at 16 kHz, making a legal 2 ms step look lost.
        let sample = at.saturating_mul(i64::from(aac.sample_rate)) / i64::from(VIDEO_TIMESCALE);
        let gap = self.pending_audio.as_ref().is_some_and(|p| {
            sample.abs_diff(p.dts.saturating_add(AAC_FRAME))
                > concert_aac_tolerance(aac.sample_rate) as u64
        });
        let reason = if gap {
            ConcertFallback::AudioGap
        } else if at.saturating_add(frame) > limit {
            ConcertFallback::Deadline
        } else {
            return None;
        };
        self.check_audio_part_timing(*aac).ok().map(|_| reason)
    }

    /// A complete AAC successor proves the encoder clock has passed
    /// this part. Publish one part now, without waiting for the IDR.
    /// No synthetic video, new timing or unbounded batch of held parts.
    pub(crate) fn advance_concert_audio(&mut self) -> Result<Update, MuxError> {
        if !self.concert_audio || !self.hold_gap || self.video.is_none() || self.audio().is_none() {
            return Ok(Update::default());
        }
        let (Some(frontier), Some(timing), Some(target), Some(part), Some(segment)) = (
            self.pending_audio_frontier(),
            self.timing,
            self.target,
            &self.part,
            &self.next_segment,
        ) else {
            return Ok(Update::default());
        };
        let deadline = segment.start_dts.saturating_add(target.limit_ticks());
        let start = part.start_dts;
        let maximum = start.saturating_add(timing.target);
        // Keep two frames of interleave without adding a startup-sized
        // delay to every hold. Reject an already sealed IDR at ingest.
        let safe = frontier.saturating_sub(self.audio_ticks_up(2 * AAC_FRAME).unwrap_or(0));
        if maximum > deadline {
            return Ok(Update::default());
        }
        if !self.concert_pause {
            let Some(frame) = self.pending_video.as_ref() else {
                return Ok(Update::default());
            };
            if safe < maximum || frame.dts >= maximum {
                return Ok(Update::default());
            }
            // Start the first independent AAC part on its own sample.
            // A cut at the picture limit could leave almost a full AAC
            // frame playing from the mixed part and too little sound
            // in the next trun to satisfy the 85% rule.
            let boundary = part
                .audio_times
                .iter()
                .rev()
                .map(|&(at, _)| at)
                .find(|&at| at > frame.dts && (start + timing.cut..=maximum).contains(&at))
                .unwrap_or(maximum);
            // The real trailing picture covers the first complete part.
            // As for any clamped stall it can be displayed for longer.
            let bytes = segment
                .bytes
                .checked_add(frame.data.len())
                .filter(|bytes| {
                    bytes
                        .saturating_add(segment.audio_bytes)
                        .saturating_add(self.pending_audio.as_ref().map_or(0, |a| a.data.len()))
                        <= MAX_SEGMENT_BYTES
                })
                .ok_or(MuxError::SegmentTooLarge)?;
            self.next_segment.as_mut().expect("open segment").bytes = bytes;
            let frame = self.pending_video.take().expect("held picture");
            self.place_video(
                Frame {
                    dts: frame.dts,
                    next_dts: boundary,
                    cts: frame.cts,
                    sync: frame.sync,
                    data: frame.data,
                },
                true,
            )?;
            self.concert_pause = true;
        } else {
            if safe.saturating_sub(start) < timing.cut {
                return Ok(Update::default());
            }
            // Sound can start late. As for a clamped picture the hole
            // stays in the span, never in the advertised media duration.
            let Some(&(first, _)) = part.audio_times.first() else {
                return Ok(Update::default());
            };
            if first.saturating_sub(start) > self.concert_aac_step().unwrap_or(0) {
                return Ok(Update::default());
            }
            let media_start = start.max(first);
            let Some((cut, count)) = self.aac_tail_part(0, media_start, safe.min(deadline), timing)
            else {
                return Ok(Update::default());
            };
            if cut - media_start < timing.cut || !self.full_aac_part(count, timing) {
                return Ok(Update::default());
            }
            self.rotate_prefix(cut, cut, count)?;
        }
        Ok(Update {
            part: true,
            ..Update::default()
        })
    }

    /// A returning keyframe continues the original clock. An interrupt
    /// or a late keyframe seals only whole AAC that fits the fixed target.
    pub(super) fn end_concert_pause(
        &mut self,
        resume: Option<i64>,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        // Keep the same late-audio timing through the final rotation,
        // including when admission fails and the caller must recover.
        let result = self.finish_concert_pause(resume, now);
        self.concert_pause = false;
        result
    }

    fn finish_concert_pause(
        &mut self,
        resume: Option<i64>,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        let (Some(part), Some(segment), Some(timing), Some(target)) =
            (&self.part, &self.next_segment, self.timing, self.target)
        else {
            return Err(MuxError::InvalidTracks);
        };
        let limit = segment.start_dts.saturating_add(target.limit_ticks());
        let start = part.start_dts;
        if let Some(at) = resume.filter(|&at| (start..=limit).contains(&at))
            && self
                .pending_audio_frontier()
                .is_none_or(|last| at.saturating_sub(last) <= BREAK_GAP)
        {
            // Do not invent media between the last sealed part and an
            // early IDR. Close on whole AAC, keeping a straddling sample
            // and any late interleaved audio with the returning picture.
            if self.pending_audio_frontier().is_some_and(|p| {
                at.saturating_sub(p) >= timing.cut
                    && p.saturating_add(self.audio_ticks_up(AAC_FRAME).unwrap_or(0)) <= at
            }) && self.flush_held_audio()
            {
                return Err(MuxError::SegmentTooLarge);
            }
            let end = self.seal_aac_tail(start, at, timing)?;
            if at.saturating_sub(end) < timing.cut {
                self.rotate_segment(end, now, true)?;
                return Ok(Update {
                    part: true,
                    segment: true,
                    ..Update::default()
                });
            }
        }
        let start = self.part.as_ref().map_or(start, |p| p.start_dts);
        self.open_at_keyframe = true;
        let mut media_loss = self.flush_held_audio();
        // A returning picture outside the available AAC clock cannot
        // preserve the unobserved interval. Report the discontinuity.
        media_loss |= resume.is_some();
        let end = self.seal_aac_tail(start, limit, timing)?;
        media_loss |= self
            .part
            .as_ref()
            .is_some_and(|part| !part.audio.is_empty());
        self.close_late_audio(false);
        let (closed, end) = self.close_run(end, now)?;
        self.rebase_to = Some(Rebase {
            end,
            continuous_clock: resume.is_some(),
        });
        Ok(Update {
            part: closed,
            segment: closed,
            media_loss,
            ..Update::default()
        })
    }

    pub(super) fn concert_aac_step(&self) -> Option<i64> {
        self.audio_ticks_up(AAC_FRAME + concert_aac_tolerance(self.audio()?.sample_rate))
    }

    /// A concert programme can change from mixed to audio and back.
    /// Ensure the cutting window always contains an AAC boundary, even at
    /// 16 or 24 kHz. Keep the original picture cadence whenever it fits.
    pub(super) fn concert_timing(&self, timing: PartTiming) -> PartTiming {
        if !self.concert_audio {
            return timing;
        }
        let Some(frame) = self.concert_aac_step() else {
            return timing;
        };
        // Fifteen percent of 90 ticks per millisecond, with rounding
        // slack at both sample boundaries, rounded up to whole ms.
        let minimum_ms = ((frame + 2) * 100 + (15 * 90 - 1)) / (15 * 90);
        let target = timing.target.max(minimum_ms * 90);
        PartTiming {
            target,
            cut: (target * 85 + 99) / 100,
        }
    }

    pub(crate) fn can_begin_concert_audio(&self, config: AacConfig) -> bool {
        self.check_audio_part_timing(config).is_ok()
    }
}
