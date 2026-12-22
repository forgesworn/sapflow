//! The order of work for one session: decode, put back in presentation order,
//! encode. It holds the rules that span several frames and leaves the hardware
//! to a [`Backend`], so those rules can be tested without any.

use crate::reorder::{DecodedFrame, Released, ReorderQueue};
use crate::{SessionTelemetry, TranscodeError, TranscodedSample};
use std::time::{Duration, Instant};

/// The most one submit waits for encoders that have stopped taking frames.
const ENCODER_WAIT: Duration = Duration::from_secs(5);

/// The step between two timelines on the encoders' clock.
const TIMELINE_GAP_TICKS: i64 = 90_000 / 30;

/// The longest step between two pictures on the encoders' clock. At a minute each
/// it has room for over a trillion pictures. A longer one starts a new timeline.
const MAX_CLOCK_STEP: i64 = 90_000 * 60;

/// The furthest a presentation time can be from zero: 198 years, enough for clocks
/// that count from 1900. A time beyond that is corrupt or missing.
const MAX_PTS: u64 = 1 << 49;

/// A decoded picture on its way to the encoders.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))] // Nothing else encodes yet.
pub(crate) struct Picture {
    pub(crate) token: u64,
    pub(crate) pts_90khz: i64,
    /// Added to every time given to the encoders and taken off again from their
    /// output. See [`EncoderClock`].
    pub(crate) clock_offset: i64,
    pub(crate) force_keyframe: bool,
}

/// The platform's decoder and encoders.
pub(crate) trait Backend {
    /// Decodes one frame before returning, and says whether it gave a picture. A
    /// picture is kept under `token` until `encode` or `discard` takes it.
    fn decode(
        &mut self,
        frame: &[u8],
        pts_90khz: i64,
        dts_90khz: i64,
        token: u64,
    ) -> Result<bool, TranscodeError>;

    /// Queues a kept picture on every rendition and returns whether all of them
    /// took it. If not, the next `collect` or `flush` reports a failure. Without a
    /// `deadline` it waits for as long as the encoders take.
    fn encode(&mut self, picture: Picture, deadline: Option<Instant>) -> bool;

    /// Releases a kept picture without encoding it.
    fn discard(&mut self, token: u64);

    /// Takes the samples that are ready.
    fn collect(&mut self) -> Result<Vec<TranscodedSample>, TranscodeError>;

    /// Finishes every queued picture and takes the samples. An encoder that is not
    /// done by the `deadline` is reported as a failure.
    fn flush(&mut self, deadline: Option<Instant>)
    -> Result<Vec<TranscodedSample>, TranscodeError>;

    /// Reads the hardware counters.
    fn telemetry(&self) -> SessionTelemetry;
}

/// Keeps the encoders' times rising, which VideoToolbox needs for a whole session,
/// when the source's own times start again or leap ahead.
#[derive(Debug, Default)]
struct EncoderClock {
    offset: i64,
    newest: Option<i64>,
}

impl EncoderClock {
    /// Whether the offset has to change for a picture at `pts`, because the times
    /// start again or leap ahead.
    fn changes_at(&self, pts: i64) -> bool {
        self.newest
            .is_some_and(|newest| !(1..=MAX_CLOCK_STEP).contains(&(pts + self.offset - newest)))
    }

    /// The offset for the next picture.
    fn offset_for(&mut self, pts: i64) -> i64 {
        if let Some(newest) = self.newest
            && self.changes_at(pts)
        {
            self.offset = newest + TIMELINE_GAP_TICKS - pts;
        }
        self.newest = Some(pts + self.offset);
        self.offset
    }
}

/// Runs frames through a [`Backend`] in presentation order.
#[derive(Debug)]
pub(crate) struct Pipeline<B> {
    backend: B,
    reorder: ReorderQueue,
    next_token: u64,
    /// The next frame to reach the encoders has to be a keyframe.
    keyframe_owed: bool,
    clock: EncoderClock,
    /// The encoders may still hold pictures.
    encoding: bool,
    frames_dropped_late: u64,
    /// Samples finished by a new timeline and not yet returned.
    finished: Vec<TranscodedSample>,
}

impl<B: Backend> Pipeline<B> {
    pub(crate) fn new(backend: B) -> Self {
        Self {
            backend,
            reorder: ReorderQueue::default(),
            next_token: 0,
            keyframe_owed: false,
            clock: EncoderClock::default(),
            encoding: false,
            frames_dropped_late: 0,
            finished: Vec::new(),
        }
    }

    /// Makes the next frame that reaches the encoders a keyframe.
    pub(crate) fn owe_keyframe(&mut self) {
        self.keyframe_owed = true;
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn owes_keyframe(&self) -> bool {
        self.keyframe_owed
    }

    pub(crate) fn submit(
        &mut self,
        payload: &[u8],
        pts_90khz: i64,
        dts_90khz: i64,
        force_keyframe: bool,
    ) -> Result<Vec<TranscodedSample>, TranscodeError> {
        let deadline = Some(Instant::now() + ENCODER_WAIT);
        // A frame with an impossible time is only decoded. Its times must not end the
        // timeline or release the frames being held.
        let has_time = pts_90khz.unsigned_abs() <= MAX_PTS;
        // A failure here must not cost the new timeline its first frame, so it is
        // returned only after that frame has been queued.
        let restarted = if has_time && self.reorder.restarts_at(pts_90khz, dts_90khz) {
            self.finish(deadline).map(|done| self.finished.extend(done))
        } else {
            Ok(())
        };

        let token = self.next_token;
        self.next_token = self.next_token.wrapping_add(1);
        let has_picture = self.backend.decode(payload, pts_90khz, dts_90khz, token);
        if has_picture != Ok(true) {
            self.keyframe_owed |= force_keyframe;
        }
        let decoded = has_picture
            .map_err(|e| restarted.err().unwrap_or(e))?
            .then_some(DecodedFrame {
                token,
                pts: pts_90khz,
                force_keyframe,
            });

        let released = if has_time {
            self.reorder.accept(decoded, dts_90khz)
        } else {
            Released {
                late: decoded,
                ..Released::default()
            }
        };
        if let Some(late) = released.late {
            self.backend.discard(late.token);
            self.frames_dropped_late += 1;
            self.keyframe_owed |= late.force_keyframe;
        }
        let encoded = self.encode_in_order(released.ready, deadline);
        restarted.and(encoded)?;
        // A failure loses samples that later ones are predicted from.
        let ready = self
            .backend
            .collect()
            .inspect_err(|_| self.keyframe_owed = true)?;
        Ok(self.after_finished(ready))
    }

    pub(crate) fn flush(&mut self) -> Result<Vec<TranscodedSample>, TranscodeError> {
        let ready = self.finish(None)?;
        Ok(self.after_finished(ready))
    }

    pub(crate) fn telemetry(&self) -> SessionTelemetry {
        SessionTelemetry {
            frames_dropped_late: self.frames_dropped_late,
            ..self.backend.telemetry()
        }
    }

    /// Encodes everything held and ends the timeline. The next frame may have any
    /// timestamp, and players cannot carry a prediction across that, so the first
    /// one encoded has to be a keyframe.
    fn finish(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<Vec<TranscodedSample>, TranscodeError> {
        let held = self.reorder.finish();
        let encoded = self.encode_in_order(held, deadline);
        self.keyframe_owed = true;
        // These frames then stay in the encoders for the next call to return.
        encoded?;
        self.flush_encoders(deadline)
    }

    fn flush_encoders(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<Vec<TranscodedSample>, TranscodeError> {
        self.keyframe_owed = true;
        self.encoding = false;
        self.backend.flush(deadline)
    }

    /// Queues frames on every rendition. If the encoders stop taking them, the
    /// rest are dropped rather than waited for one by one, and the next collect
    /// or flush reports the failure.
    ///
    /// An error is from finishing an earlier timeline. The frames are still queued.
    fn encode_in_order(
        &mut self,
        frames: Vec<DecodedFrame>,
        deadline: Option<Instant>,
    ) -> Result<(), TranscodeError> {
        let mut finished = Ok(());
        let mut stalled = false;
        for frame in frames {
            if stalled {
                self.backend.discard(frame.token);
                continue;
            }
            // With B-frames an encoder takes a decode time from an earlier picture,
            // so pictures with different offsets must not be in it together.
            if self.encoding && self.clock.changes_at(frame.pts) {
                let done = self.flush_encoders(deadline);
                finished = finished.and(done.map(|done| self.finished.extend(done)));
            }
            let picture = Picture {
                token: frame.token,
                pts_90khz: frame.pts,
                clock_offset: self.clock.offset_for(frame.pts),
                force_keyframe: frame.force_keyframe || self.keyframe_owed,
            };
            self.encoding = true;
            stalled = !self.backend.encode(picture, deadline);
            self.keyframe_owed = stalled;
        }
        finished
    }

    fn after_finished(&mut self, ready: Vec<TranscodedSample>) -> Vec<TranscodedSample> {
        let mut samples = std::mem::take(&mut self.finished);
        samples.extend(ready);
        samples
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CodecKind;
    use std::collections::BTreeSet;

    /// Encodes each picture at once. A payload of `b"bad"` fails to decode and
    /// `b"none"` gives no picture. The samples hold their time on the encoders' clock.
    #[derive(Debug, Default)]
    struct Fake {
        kept: BTreeSet<u64>,
        pending: Vec<TranscodedSample>,
        /// `encode` refuses the picture with this presentation time.
        stalls_at: Option<i64>,
        fails_to_flush: bool,
        fails_to_collect: bool,
        /// The newest time on the encoders' clock.
        newest: Option<i64>,
        /// The clock offset of the pictures encoded since the last flush.
        offset: Option<i64>,
        /// How long each call was allowed to wait.
        deadlines: Vec<Option<Instant>>,
    }

    impl Backend for Fake {
        fn decode(
            &mut self,
            frame: &[u8],
            _pts: i64,
            _dts: i64,
            token: u64,
        ) -> Result<bool, TranscodeError> {
            match frame {
                b"bad" => Err(TranscodeError::BackendExecutionFailed),
                b"none" => Ok(false),
                _ => {
                    assert!(self.kept.insert(token));
                    Ok(true)
                }
            }
        }

        fn encode(&mut self, picture: Picture, deadline: Option<Instant>) -> bool {
            assert!(self.kept.remove(&picture.token));
            let at = picture.pts_90khz + picture.clock_offset;
            assert!(Some(at) > self.newest, "the encoders' clock has to rise");
            self.newest = Some(at);
            let offset = *self.offset.get_or_insert(picture.clock_offset);
            assert_eq!(offset, picture.clock_offset, "changed without a flush");
            self.deadlines.push(deadline);
            if self.stalls_at == Some(picture.pts_90khz) {
                return false;
            }
            self.pending.push(TranscodedSample {
                rendition_index: 0,
                codec: CodecKind::H264,
                config_record: None,
                sample_data: at.to_be_bytes().to_vec(),
                pts_90khz: picture.pts_90khz,
                dts_90khz: picture.pts_90khz,
                keyframe: picture.force_keyframe,
            });
            true
        }

        fn discard(&mut self, token: u64) {
            assert!(self.kept.remove(&token));
        }

        fn collect(&mut self) -> Result<Vec<TranscodedSample>, TranscodeError> {
            let ready = std::mem::take(&mut self.pending);
            if std::mem::take(&mut self.fails_to_collect) {
                return Err(TranscodeError::BackendExecutionFailed);
            }
            Ok(ready)
        }

        fn flush(
            &mut self,
            deadline: Option<Instant>,
        ) -> Result<Vec<TranscodedSample>, TranscodeError> {
            self.deadlines.push(deadline);
            self.offset = None;
            if self.fails_to_flush {
                self.pending.clear();
                return Err(TranscodeError::BackendExecutionFailed);
            }
            self.collect()
        }

        fn telemetry(&self) -> SessionTelemetry {
            SessionTelemetry::default()
        }
    }

    /// `(presentation time, forced keyframe)` of each sample.
    fn shown(samples: Vec<TranscodedSample>) -> Vec<(i64, bool)> {
        samples.iter().map(|s| (s.pts_90khz, s.keyframe)).collect()
    }

    fn send(p: &mut Pipeline<Fake>, pts: i64, dts: i64, force: bool) -> Vec<(i64, bool)> {
        shown(p.submit(b"ok", pts, dts, force).expect("submit"))
    }

    #[test]
    fn a_restart_finishes_the_old_timeline_and_starts_with_a_keyframe() {
        let mut p = Pipeline::new(Fake::default());
        assert_eq!(send(&mut p, 900_000, 900_000, false), [(900_000, false)]);
        assert_eq!(send(&mut p, 909_000, 903_000, false), []);
        assert_eq!(
            send(&mut p, 0, 0, false),
            [(909_000, false), (0, true)],
            "the held frame comes first"
        );
        assert_eq!(send(&mut p, 3_000, 3_000, false), [(3_000, false)]);
        assert!(p.backend.kept.is_empty());
    }

    #[test]
    fn a_leap_ahead_of_over_a_minute_starts_a_new_timeline() {
        for (step, leaps) in [(MAX_CLOCK_STEP, false), (MAX_CLOCK_STEP + 1, true)] {
            let mut p = Pipeline::new(Fake::default());
            assert_eq!(send(&mut p, 0, 0, false), [(0, false)]);
            assert_eq!(send(&mut p, 9_000, 3_000, false), []);
            let at = 9_000 + step;
            assert_eq!(send(&mut p, at, at, false), [(9_000, false), (at, leaps)]);
            assert_eq!(send(&mut p, at + 3_000, at + 3_000, false).len(), 1);
            // Two pictures, the end of their timeline, then two more.
            assert_eq!(p.backend.deadlines.len(), 4 + usize::from(leaps));
            assert!(p.backend.deadlines.iter().all(Option::is_some));
            assert_eq!(p.telemetry().frames_dropped_late, 0);
        }

        // The end of the old timeline fails, and the new frame is still encoded.
        let mut p = Pipeline::new(Fake::default());
        assert_eq!(send(&mut p, 0, 0, false), [(0, false)]);
        p.backend.fails_to_flush = true;
        let at = MAX_CLOCK_STEP * 2;
        assert_eq!(
            p.submit(b"ok", at, at, false),
            Err(TranscodeError::BackendExecutionFailed)
        );
        assert_eq!(
            send(&mut p, at + 3_000, at + 3_000, false),
            [(at, true), (at + 3_000, false)]
        );

        // The same failure in a flush leaves the new frame for the next one.
        let mut p = Pipeline::new(Fake::default());
        assert_eq!(send(&mut p, 0, 0, false), [(0, false)]);
        assert_eq!(send(&mut p, at + 3_000, at, false), []);
        p.backend.fails_to_flush = true;
        assert_eq!(p.flush(), Err(TranscodeError::BackendExecutionFailed));
        p.backend.fails_to_flush = false;
        assert_eq!(shown(p.flush().expect("flush")), [(at + 3_000, true)]);

        // The presentation time alone is corrupt.
        let mut p = Pipeline::new(Fake::default());
        assert_eq!(send(&mut p, 0, 0, false), [(0, false)]);
        assert_eq!(send(&mut p, at, 3_000, false), []);
        assert_eq!(send(&mut p, 6_000, 6_000, false), [(6_000, false)]);
        assert_eq!(p.telemetry().frames_dropped_late, 1);
    }

    /// The fake backend checks the encoders' clock on every picture.
    #[test]
    fn no_order_of_times_breaks_the_clock_or_loses_samples() {
        const BASES: [i64; 6] = [0, 0, 0, 5_400_001, 9_000_000, MAX_PTS as i64];
        let mut state = 1_u64;
        let mut next = |below: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) as usize % below
        };
        for _ in 0..2_000 {
            let mut p = Pipeline::new(Fake::default());
            let mut decoded = 0;
            let mut samples = Vec::new();
            for at in 0..40 {
                let pts = BASES[next(6)] - BASES[next(6)] + (at + next(4) as i64) * 3_000;
                let dts = BASES[next(6)] - BASES[next(6)] + at * 3_000;
                if next(8) == 0 {
                    assert!(p.submit(b"bad", pts, dts, false).is_err());
                } else {
                    decoded += 1;
                    samples.extend(p.submit(b"ok", pts, dts, false).expect("submit"));
                }
                if next(16) == 0 {
                    samples.extend(p.flush().expect("flush"));
                }
            }
            samples.extend(p.flush().expect("flush"));
            assert!(p.backend.kept.is_empty());
            let late = p.telemetry().frames_dropped_late;
            assert_eq!(samples.len() as u64 + late, decoded);
            let clock = |s: &TranscodedSample| {
                i64::from_be_bytes(s.sample_data.as_slice().try_into().expect("a time"))
            };
            assert!(samples.windows(2).all(|w| clock(&w[0]) < clock(&w[1])));
        }
    }

    #[test]
    fn a_new_timeline_starts_with_a_keyframe_when_it_is_shown_out_of_order() {
        // The first frame decoded is shown after the next two.
        for restart in [true, false] {
            let mut p = Pipeline::new(Fake::default());
            assert_eq!(send(&mut p, 900_000, 900_000, false), [(900_000, false)]);
            if !restart {
                p.flush().expect("flush");
            }
            assert_eq!(send(&mut p, 9_000, 0, false), []);
            assert_eq!(send(&mut p, 3_000, 3_000, false), [(3_000, true)]);
            assert_eq!(send(&mut p, 6_000, 6_000, false), [(6_000, false)]);
            assert_eq!(send(&mut p, 18_000, 9_000, false), [(9_000, false)]);
        }
    }

    #[test]
    fn one_submit_shares_one_deadline_and_a_flush_has_none() {
        let mut p = Pipeline::new(Fake::default());
        assert_eq!(send(&mut p, 909_000, 900_000, false), []);
        assert_eq!(send(&mut p, 0, 0, false), [(909_000, false), (0, true)]);
        // The held frame, the end of its timeline, then the new frame.
        let deadlines = std::mem::take(&mut p.backend.deadlines);
        assert_eq!(deadlines.len(), 3);
        assert!(deadlines[0].is_some());
        assert!(deadlines.iter().all(|d| *d == deadlines[0]));

        assert_eq!(send(&mut p, 9_000, 3_000, false), []);
        p.flush().expect("flush");
        assert_eq!(p.backend.deadlines, [None, None]);
    }

    #[test]
    fn the_clock_rises_across_timelines_and_survives_corrupt_times() {
        let mut clock = EncoderClock::default();
        assert_eq!(clock.offset_for(900_000), 0);
        assert_eq!(clock.offset_for(903_000), 0);
        assert_eq!(clock.offset_for(0), 903_000 + TIMELINE_GAP_TICKS);
        assert_eq!(clock.offset_for(3_000), 903_000 + TIMELINE_GAP_TICKS);
        assert_eq!(clock.offset_for(-9_000_000), 9_000_000 + 909_000 + 3_000);

        // The furthest times a picture can have, over and over.
        let furthest = MAX_PTS as i64;
        let mut clock = EncoderClock::default();
        let mut newest = None;
        for pts in [furthest, -furthest, 0].repeat(20_000) {
            let at = Some(pts + clock.offset_for(pts));
            assert!(at > newest);
            newest = at;
        }
    }

    #[test]
    fn an_impossible_time_costs_only_its_own_frame() {
        let furthest = MAX_PTS as i64;
        for corrupt in [i64::MAX, i64::MIN, furthest + 1, -furthest - 1] {
            for force in [false, true] {
                // It arrives while a frame is held, before the two shown ahead of it.
                let mut p = Pipeline::new(Fake::default());
                assert_eq!(send(&mut p, 3_000, 0, false), []);
                assert_eq!(send(&mut p, 12_000, 3_000, false), [(3_000, false)]);
                assert_eq!(send(&mut p, corrupt, corrupt, force), []);
                assert_eq!(send(&mut p, 6_000, 6_000, false), [(6_000, force)]);
                assert_eq!(send(&mut p, 9_000, 9_000, false), [(9_000, false)]);
                assert_eq!(send(&mut p, 15_000, 12_000, false), [(12_000, false)]);
                assert_eq!(p.telemetry().frames_dropped_late, 1);
                assert_eq!(p.backend.kept.len(), 1);
            }
        }
        for possible in [furthest, -furthest] {
            let mut p = Pipeline::new(Fake::default());
            assert_eq!(send(&mut p, possible, possible, false), [(possible, false)]);
        }
    }

    #[test]
    fn lost_samples_are_followed_by_a_keyframe() {
        let mut p = Pipeline::new(Fake::default());
        assert_eq!(send(&mut p, 0, 0, false), [(0, false)]);
        p.backend.fails_to_collect = true;
        assert_eq!(
            p.submit(b"ok", 3_000, 3_000, true),
            Err(TranscodeError::BackendExecutionFailed)
        );
        assert_eq!(send(&mut p, 6_000, 6_000, false), [(6_000, true)]);
        assert_eq!(send(&mut p, 9_000, 9_000, false), [(9_000, false)]);

        // An encoder that did not take a frame lost it for one size only.
        p.backend.stalls_at = Some(12_000);
        assert_eq!(send(&mut p, 12_000, 12_000, false), []);
        assert_eq!(send(&mut p, 15_000, 15_000, false), [(15_000, true)]);
    }

    #[test]
    fn a_frame_that_does_not_decode_costs_no_samples_and_no_keyframe() {
        let mut p = Pipeline::new(Fake::default());
        assert_eq!(send(&mut p, 0, 0, false), [(0, false)]);
        assert!(p.submit(b"bad", 3_000, 3_000, false).is_err());
        assert_eq!(send(&mut p, 6_000, 6_000, false), [(6_000, false)]);
    }

    #[test]
    fn the_first_frame_after_a_flush_is_a_keyframe() {
        let mut p = Pipeline::new(Fake::default());
        assert_eq!(send(&mut p, 9_000, 0, false), []);
        assert_eq!(shown(p.flush().expect("flush")), [(9_000, false)]);
        assert_eq!(send(&mut p, 0, 0, false), [(0, true)]);
    }

    #[test]
    fn samples_finished_by_a_restart_survive_a_failed_decode() {
        for flush_next in [false, true] {
            let mut p = Pipeline::new(Fake::default());
            assert_eq!(send(&mut p, 909_000, 900_000, false), []);
            assert_eq!(
                p.submit(b"bad", 0, 0, false),
                Err(TranscodeError::BackendExecutionFailed)
            );
            let next = if flush_next {
                shown(p.flush().expect("flush"))
            } else {
                send(&mut p, 3_000, 3_000, false)
            };
            assert_eq!(next[0], (909_000, false));
            assert_eq!(next.get(1), (!flush_next).then_some(&(3_000, true)));
        }
    }

    #[test]
    fn a_failed_restart_is_reported_without_losing_the_new_frame() {
        let mut p = Pipeline::new(Fake::default());
        assert_eq!(send(&mut p, 900_000, 900_000, false), [(900_000, false)]);
        p.backend.fails_to_flush = true;
        assert_eq!(
            p.submit(b"ok", 0, 0, false),
            Err(TranscodeError::BackendExecutionFailed)
        );
        p.backend.fails_to_flush = false;
        assert_eq!(
            send(&mut p, 3_000, 3_000, false),
            [(0, true), (3_000, false)]
        );
    }

    #[test]
    fn a_keyframe_request_waits_for_a_frame_that_can_carry_it() {
        // The frame does not decode, or gives no picture.
        for payload in [b"bad".as_slice(), b"none"] {
            let mut p = Pipeline::new(Fake::default());
            let _ = p.submit(payload, 0, 0, true);
            assert_eq!(send(&mut p, 3_000, 3_000, false), [(3_000, true)]);
            assert_eq!(send(&mut p, 6_000, 6_000, false), [(6_000, false)]);
        }

        // Its place has passed.
        let mut p = Pipeline::new(Fake::default());
        assert_eq!(send(&mut p, 6_000, 6_000, false), [(6_000, false)]);
        assert_eq!(send(&mut p, 3_000, 3_000, true), []);
        assert_eq!(p.telemetry().frames_dropped_late, 1);
        assert_eq!(send(&mut p, 9_000, 9_000, false), [(9_000, true)]);
        assert!(p.backend.kept.is_empty());

        // An encoder does not take it, or a frame before it.
        for stalls_at in [6_000, 9_000] {
            let mut p = Pipeline::new(Fake::default());
            p.backend.stalls_at = Some(stalls_at);
            assert_eq!(send(&mut p, 9_000, 0, true), []);
            assert_eq!(send(&mut p, 6_000, 3_000, false), []);
            let _ = p.submit(b"none", 12_000, 12_000, false);
            assert!(p.backend.kept.is_empty());
            assert_eq!(send(&mut p, 15_000, 15_000, false), [(15_000, true)]);
        }
    }
}
