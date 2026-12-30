//! Audio input: admission, the part timing AAC and Opus fix, audio-only
//! streams, and the audio of a video-led stream.

use std::time::{Duration, SystemTime};

use bytes::Bytes;

use super::{
    AAC_FRAME, AudioRun, Entry, LEADING_GAPS, MAX_OPEN_AUDIO_SAMPLES, MAX_SEGMENT_BYTES, MuxError,
    Muxer, OPUS_MAX_PACKET_TICKS, OpenPart, OpenSegment, Pending, Update,
};
use crate::PartTiming;
use crate::codec::{AacConfig, AudioConfig, opus_packet};
use crate::fmp4::{Sample, VIDEO_TIMESCALE};
use crate::time::ticks_to_duration;

impl Muxer {
    /// Keep the learned target if a complete AAC part fits even after a
    /// frame straddling the longest picture part. A frame beginning at
    /// or after the cut can instead start the tail itself. Otherwise its
    /// maximum lead into that tail is one AAC frame less the cut window.
    /// Reserve rounding room at each boundary, as for audio-only input.
    pub(super) fn allow_aac_tail(&self, timing: PartTiming, durations: &[u32]) -> PartTiming {
        let Some(audio) = self.audio().filter(|a| a.sample_rate != 0) else {
            return timing;
        };
        let Some(step) = self.audio_ticks_up(AAC_FRAME) else {
            return timing;
        };
        let lead = (step + 2 - (timing.target - timing.cut)).max(0);
        let end = Self::aac_part_end(timing.cut, audio.sample_rate);
        if end + i128::from(lead) < i128::from(timing.target) {
            return timing;
        }
        // Before first publication only, select a whole picture group
        // whose 15% window spans an AAC frame. Preserve the same 1 ms
        // jitter allowance as PartTiming::new, including at 50 and 60 fps.
        let minimum_ms = ((step + 2) * 100 + (15 * 90 - 1)) / (15 * 90);
        let cut = (minimum_ms * 90 * 85 + 99) / 100;
        let frame = crate::typical_frame(durations).clamp(90, 200 * 90);
        let frames = (cut + crate::JITTER + frame - 1) / frame;
        PartTiming::new(
            ticks_to_duration(frames * frame, VIDEO_TIMESCALE),
            durations,
        )
    }

    fn aac_part_end(cut: i64, rate: u32) -> i128 {
        let frame_ticks = i128::from(AAC_FRAME) * i128::from(VIDEO_TIMESCALE);
        let rate = i128::from(rate);
        let count = (i128::from(cut) * rate + frame_ticks - 1) / frame_ticks;
        (count * frame_ticks + rate - 1) / rate
    }

    pub(super) fn check_audio_part_timing(&self, audio: AacConfig) -> Result<PartTiming, MuxError> {
        let rate = i64::from(audio.sample_rate);
        let frame = (AAC_FRAME * i64::from(VIDEO_TIMESCALE) + rate - 1) / rate;
        let timing = self.timing.unwrap_or_else(|| {
            if self.concert_audio {
                // With no picture yet use the default H.264 cadence. It
                // accommodates 15, 23.976, 24, 25, 30, 50 and 60 fps.
                self.concert_timing(PartTiming::new(self.cfg.part_min, &[]))
            } else {
                PartTiming::new(self.cfg.part_min, &[frame as u32])
            }
        });
        // AAC frames cannot be split or shortened to fit an inherited target.
        let end = Self::aac_part_end(timing.cut, audio.sample_rate);
        if end + 1 > i128::from(timing.target) {
            return Err(MuxError::InvalidAudio);
        }
        Ok(timing)
    }

    /// Audio-only Opus part timing: fixed, like AAC's, from the first packet's
    /// duration, so a stream of 20 ms packets gets the same parts as a 30 fps
    /// stream of five-frame multiples. A later packet must fit the fixed part
    /// target on its own. Opus frame sizes are whole multiples of 120 samples,
    /// 225 ticks at 90 kHz, so the conversion is exact.
    fn check_opus_part_timing(&self, samples: i64) -> Result<PartTiming, MuxError> {
        let ticks =
            samples * i64::from(VIDEO_TIMESCALE) / i64::from(crate::codec::OPUS_SAMPLE_RATE);
        let timing = self
            .timing
            .unwrap_or_else(|| Self::opus_part_timing(self.cfg.part_min, ticks));
        // Unreachable for a valid packet: a fresh target is at least 120 ms
        // and reconfiguration refuses a shorter inherited one.
        if ticks > timing.target {
            return Err(MuxError::InvalidAudio);
        }
        Ok(timing)
    }

    /// The part timing a first Opus packet of `ticks` fixes: as for any
    /// frame duration, but never a target under the longest valid packet
    /// (120 ms), so every later packet fits a part of its own. A
    /// `part_min` that would give less gives 120 ms parts.
    fn opus_part_timing(part_min: Duration, ticks: i64) -> PartTiming {
        let timing = PartTiming::new(part_min, &[ticks as u32]);
        if timing.target >= OPUS_MAX_PACKET_TICKS {
            return timing;
        }
        PartTiming {
            target: OPUS_MAX_PACKET_TICKS,
            cut: (OPUS_MAX_PACKET_TICKS * 85 + 99) / 100,
        }
    }

    /// Audio-only Opus, every refusal before any change: a malformed packet,
    /// a negative or unrepresentable timestamp, a packet the part target
    /// cannot hold, or one that would carry the segment past its byte limit
    /// leaves the muxer as it was, and `payload` is only called (to copy a
    /// borrowed packet) once the packet is admitted. Then a timestamp more
    /// than 2 ms from the previous one plus that packet's TOC duration (a
    /// missing, repeated or backward packet) starts a discontinuous run, and
    /// a packet the open part has no room for closes that part first.
    /// Comparing step by step carries a timeline's slew instead of measuring
    /// it against the whole run: decode time is the sample count either way,
    /// so the timestamps are only there to find breaks. A fragment budget
    /// failure while sealing is the one exception: it fences the muxer, as it
    /// does for AAC.
    fn push_opus_audio_only(
        &mut self,
        pts: i64,
        packet: &[u8],
        payload: impl FnOnce() -> Bytes,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        if pts < 0 || packet.is_empty() {
            return Err(MuxError::Timestamp);
        }
        let samples = i64::from(opus_packet(packet).ok_or(MuxError::InvalidAudio)?.samples());
        let timing = self.check_opus_part_timing(samples)?;
        let rate = i128::from(crate::codec::OPUS_SAMPLE_RATE);
        let scale = i128::from(VIDEO_TIMESCALE);
        let ticks = |n: i64| -> Result<i64, MuxError> {
            i64::try_from(i128::from(n) * scale / rate).map_err(|_| MuxError::Timestamp)
        };
        // Plan.
        let discontinuous = self
            .audio_run
            .as_ref()
            .and_then(|run| run.next_input)
            .is_some_and(|expected| (i128::from(pts) - i128::from(expected)).abs() > 180);
        let next_input = pts
            .checked_add(ticks(samples)?)
            .ok_or(MuxError::Timestamp)?;
        let (sample, run_samples) = match &self.audio_run {
            Some(run) if !discontinuous => (run.next_sample, run.samples),
            _ => {
                // A new run starts where the old one ended after a
                // discontinuity (interrupt rebases there), else where a
                // rebase or this timestamp puts it.
                let at = match (discontinuous, self.rebase_to) {
                    (true, _) => self.audio_end.ok_or(MuxError::Timestamp)?,
                    (false, Some(rebase)) => rebase.end,
                    (false, None) => pts.checked_add(self.offset).ok_or(MuxError::Timestamp)?,
                };
                if at < 0 {
                    return Err(MuxError::Timestamp);
                }
                let first = i64::try_from((i128::from(at) * rate + scale - 1) / scale)
                    .map_err(|_| MuxError::Timestamp)?;
                (first, 0)
            }
        };
        let next_sample = sample.checked_add(samples).ok_or(MuxError::Timestamp)?;
        let total = run_samples
            .checked_add(samples)
            .ok_or(MuxError::Timestamp)?;
        if sample < 0 {
            return Err(MuxError::Timestamp);
        }
        let at = ticks(sample)?;
        let end = ticks(next_sample)?;
        let open = if discontinuous {
            None
        } else {
            self.part.as_ref()
        };
        let early = open.is_some_and(|p| !p.audio.is_empty() && end - p.start_dts > timing.target);
        let part_start = match open {
            Some(p) if !early => p.start_dts,
            _ => at,
        };
        if end - part_start > timing.target {
            return Err(MuxError::InvalidAudio);
        }
        let segment_bytes = if discontinuous {
            0
        } else {
            self.next_segment.as_ref().map_or(0, |s| s.bytes)
        };
        let bytes = segment_bytes
            .checked_add(packet.len())
            .ok_or(MuxError::SegmentTooLarge)?;
        if bytes > MAX_SEGMENT_BYTES {
            return Err(MuxError::SegmentTooLarge);
        }
        // Admitted: apply.
        let data = payload();
        let mut update = Update::default();
        if discontinuous {
            update.merge(self.interrupt(now));
            update.media_loss = true;
            if self.fragment_refused {
                return Err(MuxError::FragmentLimit);
            }
        }
        if self.audio_run.is_none() {
            if self.rebase_to.take().is_some() {
                self.note_recording_cut(at, None);
            }
            self.audio_run = Some(AudioRun {
                input_origin: pts,
                samples: 0,
                next_sample: sample,
                next_input: None,
            });
        }
        if early {
            // Only the part: an INDEPENDENT=YES part is exempt from the 85%
            // floor (RFC 8216bis 4.4.4.9), and closing the segment too would
            // shrink the count-limited window to single-part segments.
            self.rotate_part(at, at)?;
            update.part = true;
        }
        if self.next_segment.is_none() {
            let id = if self.entries.is_empty() {
                LEADING_GAPS
            } else {
                self.next_segment_id()
            };
            let start = match self.entries.back() {
                Some(Entry::Segment(previous)) => now.max(previous.start + previous.duration),
                _ => now,
            };
            self.next_segment = Some(OpenSegment {
                initialization: self.init.clone(),
                id,
                start_dts: at,
                start,
                wall_origin: (at, start),
                parts: Vec::new(),
                bytes: 0,
                audio_bytes: 0,
                discontinuity: std::mem::take(&mut self.discontinuity_next),
                media_end: at,
            });
        }
        if self.part.is_none() {
            self.part = Some(OpenPart::new(self.next_part_id, at));
        }
        let seg = self.next_segment.as_mut().ok_or(MuxError::Timestamp)?;
        seg.bytes = bytes;
        let seg_start = seg.start_dts;
        let part = self.part.as_mut().ok_or(MuxError::Timestamp)?;
        let part_start = part.start_dts;
        part.independent = true;
        part.audio_times.push((at, sample as u64));
        part.audio.push(Sample {
            duration: samples as u32,
            cts: 0,
            sync: true,
            data,
        });
        self.timing = Some(timing);
        self.audio_end = Some(end);
        if let Some(run) = self.audio_run.as_mut() {
            run.next_sample = next_sample;
            run.samples = total;
            run.next_input = Some(next_input);
        }
        let end_segment =
            ticks_to_duration(end - seg_start, VIDEO_TIMESCALE) >= self.cfg.segment_min;
        if end_segment || end - part_start >= timing.cut {
            self.rotate_part(end, end)?;
            update.part = true;
        }
        if end_segment {
            self.rotate_segment(end, now, true)?;
            update.segment = true;
        }
        Ok(update)
    }

    /// [`Muxer::push_audio_at`] for an Opus packet the caller has borrowed:
    /// refused before it is copied, in both modes.
    pub(crate) fn push_opus_slice_at(
        &mut self,
        pts: i64,
        packet: &[u8],
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        self.push_opus_slice_at_with(pts, packet, now, Bytes::copy_from_slice)
    }

    /// [`Muxer::push_audio`] for an Opus packet the caller has borrowed:
    /// refused before it is copied, and not copied at all when it would only
    /// be dropped (no audio track, or a timestamp before the stream starts).
    pub(crate) fn push_opus_slice(&mut self, pts: i64, packet: &[u8]) -> Result<(), MuxError> {
        self.push_opus_slice_with(pts, packet, Bytes::copy_from_slice)
    }

    /// The one place a borrowed audio-only Opus packet is copied.
    pub(crate) fn push_opus_slice_at_with(
        &mut self,
        pts: i64,
        packet: &[u8],
        now: SystemTime,
        copy: impl FnOnce(&[u8]) -> Bytes,
    ) -> Result<Update, MuxError> {
        self.check_fragment_admission()?;
        if !matches!(self.audio, Some(AudioConfig::Opus(_))) {
            return Err(MuxError::InvalidAudio);
        }
        if self.video.is_some() {
            self.push_opus_slice_with(pts, packet, copy)?;
            return Ok(Update::default());
        }
        self.push_opus_audio_only(pts, packet, || copy(packet), now)
    }

    /// The one place a borrowed video-led Opus packet is copied: the same
    /// checks as [`Muxer::push_audio`], in the same order, first.
    pub(crate) fn push_opus_slice_with(
        &mut self,
        pts: i64,
        packet: &[u8],
        copy: impl FnOnce(&[u8]) -> Bytes,
    ) -> Result<(), MuxError> {
        self.check_fragment_admission()?;
        self.check_audio_admission(pts, packet.len())?;
        if self.video.is_none() {
            return Ok(());
        }
        match self.audio {
            None => return Ok(()),
            Some(AudioConfig::Opus(_)) => {}
            Some(AudioConfig::Aac(_)) => return Err(MuxError::InvalidAudio),
        }
        opus_packet(packet).ok_or(MuxError::InvalidAudio)?;
        if pts < 0 || pts.saturating_add(self.offset) < 0 {
            return Ok(());
        }
        self.push_audio(pts, copy(packet))
    }

    /// Explicit audio-only mode. Each accepted AAC-LC frame contributes exactly
    /// 1024 sample ticks, and each Opus packet its TOC duration; no rounded
    /// per-frame 90 kHz increment is accumulated. A malformed Opus packet is
    /// refused before anything changes. Opus packet durations may change
    /// mid-stream: a packet that would carry the open part past the fixed
    /// part target first closes that part, short but independent, which RFC
    /// 8216bis 4.4.4.9 exempts from the 85% floor. The segment carries on.
    /// The wall clock is supplied only for run anchoring, as on the video path.
    pub fn push_audio_at(
        &mut self,
        pts: i64,
        data: Bytes,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        self.check_fragment_admission()?;
        if self.video.is_some() {
            self.push_audio(pts, data)?;
            return Ok(Update::default());
        }
        let audio = self.audio.ok_or(MuxError::InvalidTracks)?;
        Self::validate_audio(audio)?;
        let AudioConfig::Aac(aac) = audio else {
            let packet = data.clone();
            return self.push_opus_audio_only(pts, &packet, move || data, now);
        };
        if pts < 0 || data.is_empty() {
            return Err(MuxError::Timestamp);
        }
        let rate = i64::from(aac.sample_rate);
        let frame_samples = AAC_FRAME;
        let timing = self.check_audio_part_timing(aac)?;
        let mut update = Update::default();
        if let Some(run) = &self.audio_run {
            let expected = i128::from(run.input_origin)
                + i128::from(run.samples) * i128::from(VIDEO_TIMESCALE) / i128::from(rate);
            // TS tick rounding and RTMP's millisecond timestamps are tolerated;
            // missing/repeated AAC frames start a discontinuous new run.
            if (i128::from(pts) - expected).abs() > 180 {
                update.merge(self.interrupt(now));
                update.media_loss = true;
            }
        }
        if self.audio_run.is_none() {
            let rebase = self.rebase_to.take();
            let at = rebase
                .map(|rebase| rebase.end)
                .unwrap_or(pts.checked_add(self.offset).ok_or(MuxError::Timestamp)?);
            if at < 0 {
                return Err(MuxError::Timestamp);
            }
            if rebase.is_some() {
                self.note_recording_cut(at, None);
            }
            let next_sample = i64::try_from(
                (i128::from(at) * i128::from(rate) + i128::from(VIDEO_TIMESCALE) - 1)
                    / i128::from(VIDEO_TIMESCALE),
            )
            .map_err(|_| MuxError::Timestamp)?;
            self.audio_run = Some(AudioRun {
                input_origin: pts,
                samples: 0,
                next_sample,
                next_input: None,
            });
        }
        let run = self.audio_run.as_ref().ok_or(MuxError::Timestamp)?;
        let sample = run.next_sample;
        let next_sample = sample
            .checked_add(frame_samples)
            .ok_or(MuxError::Timestamp)?;
        let samples = run
            .samples
            .checked_add(frame_samples)
            .ok_or(MuxError::Timestamp)?;
        let ticks = |n: i64| -> Result<i64, MuxError> {
            i64::try_from(i128::from(n) * i128::from(VIDEO_TIMESCALE) / i128::from(rate))
                .map_err(|_| MuxError::Timestamp)
        };
        let at = ticks(sample)?;
        let end = ticks(next_sample)?;
        if sample < 0 {
            return Err(MuxError::Timestamp);
        }
        if self.next_segment.is_none() {
            let id = if self.entries.is_empty() {
                LEADING_GAPS
            } else {
                self.next_segment_id()
            };
            let start = match self.entries.back() {
                Some(Entry::Segment(previous)) => now.max(previous.start + previous.duration),
                _ => now,
            };
            self.next_segment = Some(OpenSegment {
                initialization: self.init.clone(),
                id,
                start_dts: at,
                start,
                wall_origin: (at, start),
                parts: Vec::new(),
                bytes: 0,
                audio_bytes: 0,
                discontinuity: std::mem::take(&mut self.discontinuity_next),
                media_end: at,
            });
        }
        if self.part.is_none() {
            self.part = Some(OpenPart::new(self.next_part_id, at));
        }
        let seg = self.next_segment.as_mut().ok_or(MuxError::Timestamp)?;
        let bytes = seg
            .bytes
            .checked_add(data.len())
            .ok_or(MuxError::SegmentTooLarge)?;
        if bytes > MAX_SEGMENT_BYTES {
            return Err(MuxError::SegmentTooLarge);
        }
        let part = self.part.as_mut().ok_or(MuxError::Timestamp)?;
        if end - part.start_dts > timing.target {
            return Err(MuxError::InvalidAudio);
        }
        seg.bytes = bytes;
        part.independent = true;
        part.audio_times.push((at, sample as u64));
        part.audio.push(Sample {
            duration: frame_samples as u32,
            cts: 0,
            sync: true,
            data,
        });
        self.timing = Some(timing);
        self.audio_end = Some(end);
        let run = self.audio_run.as_mut().ok_or(MuxError::Timestamp)?;
        run.next_sample = next_sample;
        run.samples = samples;
        let end_segment =
            ticks_to_duration(end - seg.start_dts, VIDEO_TIMESCALE) >= self.cfg.segment_min;
        if end_segment || end - part.start_dts >= timing.cut {
            self.rotate_part(end, end)?;
            update.part = true;
        }
        if end_segment {
            self.rotate_segment(end, now, true)?;
            update.segment = true;
        }
        Ok(update)
    }

    /// Checks video-led AAC before a borrowed payload is copied by ingest.
    /// Pending video and payload backing capacity remain separately scoped.
    pub(crate) fn check_audio_admission(&self, pts: i64, bytes: usize) -> Result<(), MuxError> {
        self.check_fragment_admission()?;
        let Some(audio) = self.audio else {
            return Ok(());
        };
        if self.video.is_none() || pts < 0 || pts.saturating_add(self.offset) < 0 {
            return Ok(());
        }
        if audio.sample_rate() == 0 {
            return Err(MuxError::InvalidAudio);
        }
        let staged = self.pending_audio.as_ref().filter(|pending| {
            self.part.is_some()
                && i128::from(pending.dts) * i128::from(VIDEO_TIMESCALE)
                    / i128::from(audio.sample_rate())
                    >= i128::from(self.audio_floor)
        });
        let samples = self
            .part
            .as_ref()
            .map_or(0, |part| part.audio.len())
            .checked_add(usize::from(staged.is_some()))
            .and_then(|n| n.checked_add(1))
            .ok_or(MuxError::SegmentTooLarge)?;
        if samples > MAX_OPEN_AUDIO_SAMPLES {
            return Err(MuxError::SegmentTooLarge);
        }
        let total = self
            .next_segment
            .as_ref()
            .map_or(Some(0), |segment| {
                segment.bytes.checked_add(segment.audio_bytes)
            })
            .and_then(|n| n.checked_add(staged.map_or(0, |pending| pending.data.len())))
            .and_then(|n| n.checked_add(bytes))
            .ok_or(MuxError::SegmentTooLarge)?;
        if total > MAX_SEGMENT_BYTES {
            return Err(MuxError::SegmentTooLarge);
        }
        Ok(())
    }

    /// Feeds one audio frame: an AAC frame, or an Opus packet for an Opus
    /// track, which is refused if malformed. `pts` is 90 kHz on the same
    /// timeline as video. Each frame lasts until the next one's timestamp,
    /// unless that leaves a gap of more than three of its own durations (the
    /// audio stopped): then it keeps its own duration, 1024 samples for AAC
    /// or the packet's TOC duration for Opus.
    /// Refuses the new frame before mutation when payload or live AAC sample
    /// bounds are exhausted. This pre-release API now returns the refusal;
    /// callers must propagate it and mark any accepted recording incomplete.
    /// Use `push_audio_at` for an entry point that also supports audio-only.
    pub fn push_audio(&mut self, pts: i64, data: Bytes) -> Result<(), MuxError> {
        self.check_audio_admission(pts, data.len())?;
        self.push_admitted_audio(pts, data)
    }

    pub(crate) fn copy_sample(&mut self, payload: &[u8]) -> Bytes {
        self.buffers.copy(payload)
    }

    pub(crate) fn push_audio_slice(&mut self, pts: i64, payload: &[u8]) -> Result<(), MuxError> {
        self.check_audio_admission(pts, payload.len())?;
        let data = self.copy_sample(payload);
        self.push_admitted_audio(pts, data)
    }

    fn push_admitted_audio(&mut self, pts: i64, data: Bytes) -> Result<(), MuxError> {
        // This compatibility path needs video to supply cuts and wall time.
        // Audio-only callers must use the checked, updating `push_audio_at`.
        if self.video.is_none() {
            return Ok(());
        }
        let Some(audio) = self.audio else {
            return Ok(());
        };
        let samples = match audio {
            AudioConfig::Opus(_) => {
                i64::from(opus_packet(&data).ok_or(MuxError::InvalidAudio)?.samples())
            }
            AudioConfig::Aac(_) => AAC_FRAME,
        };
        if pts < 0 {
            return Ok(());
        }
        let rate = audio.sample_rate();
        let pts = pts.saturating_add(self.offset);
        if pts < 0 {
            return Ok(());
        }
        self.stage_admitted_audio(pts, rate, samples, data);
        Ok(())
    }

    pub(super) fn stage_admitted_audio(&mut self, pts: i64, rate: u32, samples: i64, data: Bytes) {
        let mut next = Pending {
            dts: pts.saturating_mul(i64::from(rate)) / i64::from(VIDEO_TIMESCALE),
            cts: 0,
            sync: true,
            data,
            samples,
        };
        let Some(cur) = self.pending_audio.take() else {
            self.pending_audio = Some(next);
            self.late_audio_caught_up();
            return;
        };
        if next.dts < cur.dts {
            next.dts = cur.dts;
        }
        // Timestamp jitter is kept; a gap (the audio stopped) is not.
        let mut duration = next.dts - cur.dts;
        if duration > 3 * cur.samples {
            duration = cur.samples;
        }
        self.pending_audio = Some(next);
        self.take_audio(cur, duration);
        self.late_audio_caught_up();
    }

    /// The video-led audio frame `cur`, lasting `duration` samples, into
    /// the open part, unless it is late audio with no part to join, from
    /// before the floor, or before the first part.
    fn take_audio(&mut self, cur: Pending, duration: i64) {
        let at = self
            .audio_ticks(cur.dts)
            .expect("nonnegative audio input converted within the 90 kHz input range");
        if self.drop_late(at) || at < self.audio_floor {
            return;
        }
        let end = self
            .audio_ticks_up(duration)
            .map_or(at, |ticks| at.saturating_add(ticks));
        // Audio waits for video to open the first part.
        let Some(part) = self.part.as_mut() else {
            return;
        };
        let segment = self
            .next_segment
            .as_mut()
            .expect("open video part has a segment");
        segment.audio_bytes = segment
            .audio_bytes
            .checked_add(cur.data.len())
            .expect("AAC byte projection checked before mutation");
        part.audio_times.push((at, cur.dts as u64));
        part.audio.push(Sample {
            duration: duration as u32,
            cts: 0,
            sync: true,
            data: cur.data,
        });
        self.took_audio(at, end);
    }

    /// Closes the late-audio window once the frame now held is stamped at
    /// or after the keyframe: the frame before it has been placed or
    /// dropped, and no later one can be late.
    fn late_audio_caught_up(&mut self) {
        let (Some(late), Some(held)) = (self.late_audio, self.pending_audio.as_ref()) else {
            return;
        };
        if self
            .audio_ticks(held.dts)
            .is_some_and(|at| at >= late.keyframe)
        {
            self.close_late_audio(true);
        }
    }
}
