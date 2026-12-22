//! The order of work for one session: decode, put back in presentation order,
//! encode. It holds the rules that span several frames and leaves the hardware
//! to a [`Backend`], so those rules can be tested without any.

use crate::reorder::{DecodedFrame, ReorderQueue};
use crate::{SessionTelemetry, TranscodeError, TranscodedSample};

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
    /// took it. If not, the next `collect` or `flush` reports a failure.
    fn encode(&mut self, frame: &DecodedFrame) -> bool;

    /// Releases a kept picture without encoding it.
    fn discard(&mut self, token: u64);

    /// Takes the samples that are ready.
    fn collect(&mut self) -> Result<Vec<TranscodedSample>, TranscodeError>;

    /// Finishes every queued picture and takes the samples. With `bounded`, an
    /// encoder that has stopped is reported as a failure instead of waited for.
    fn flush(&mut self, bounded: bool) -> Result<Vec<TranscodedSample>, TranscodeError>;

    /// Reads the hardware counters.
    fn telemetry(&self) -> SessionTelemetry;
}

/// Runs frames through a [`Backend`] in presentation order.
#[derive(Debug)]
pub(crate) struct Pipeline<B> {
    backend: B,
    reorder: ReorderQueue,
    next_token: u64,
    /// A keyframe that the next frame to reach the encoders has to be.
    keyframe_owed: bool,
    frames_dropped_late: u64,
    /// Samples finished by a restart and not yet returned.
    finished: Vec<TranscodedSample>,
}

impl<B: Backend> Pipeline<B> {
    pub(crate) fn new(backend: B) -> Self {
        Self {
            backend,
            reorder: ReorderQueue::default(),
            next_token: 0,
            keyframe_owed: false,
            frames_dropped_late: 0,
            finished: Vec::new(),
        }
    }

    pub(crate) fn submit(
        &mut self,
        payload: &[u8],
        pts_90khz: i64,
        dts_90khz: i64,
        force_keyframe: bool,
    ) -> Result<Vec<TranscodedSample>, TranscodeError> {
        // A failure here must not cost the new timeline its first frame, so it is
        // returned only after that frame has been queued.
        let restarted = if self.reorder.restarts_at(pts_90khz, dts_90khz) {
            self.finish(true).map(|done| self.finished.extend(done))
        } else {
            Ok(())
        };

        self.keyframe_owed |= force_keyframe;
        let token = self.next_token;
        self.next_token = self.next_token.wrapping_add(1);
        let has_picture = self
            .backend
            .decode(payload, pts_90khz, dts_90khz, token)
            .map_err(|e| restarted.err().unwrap_or(e))?;
        let decoded = has_picture.then(|| DecodedFrame {
            token,
            pts: pts_90khz,
            force_keyframe: std::mem::take(&mut self.keyframe_owed),
        });

        let released = self.reorder.accept(decoded, dts_90khz);
        if let Some(late) = released.late {
            self.backend.discard(late.token);
            self.frames_dropped_late += 1;
            self.keyframe_owed |= late.force_keyframe;
        }
        self.encode_in_order(released.ready);
        restarted?;
        let ready = self.backend.collect()?;
        Ok(self.after_finished(ready))
    }

    pub(crate) fn flush(&mut self) -> Result<Vec<TranscodedSample>, TranscodeError> {
        let ready = self.finish(false)?;
        Ok(self.after_finished(ready))
    }

    pub(crate) fn telemetry(&self) -> SessionTelemetry {
        SessionTelemetry {
            frames_dropped_late: self.frames_dropped_late,
            ..self.backend.telemetry()
        }
    }

    /// Encodes everything held and ends the timeline. The next frame may have any
    /// timestamp, and players cannot carry a prediction across that, so it has to
    /// be a keyframe.
    fn finish(&mut self, bounded: bool) -> Result<Vec<TranscodedSample>, TranscodeError> {
        let held = self.reorder.finish();
        self.encode_in_order(held);
        self.keyframe_owed = true;
        self.backend.flush(bounded)
    }

    /// Queues frames on every rendition. If the encoders stop taking them, the
    /// rest are dropped rather than waited for one by one, and the next collect
    /// or flush reports the failure.
    fn encode_in_order(&mut self, frames: Vec<DecodedFrame>) {
        let mut stalled = false;
        for frame in frames {
            if stalled {
                self.backend.discard(frame.token);
            } else {
                stalled = !self.backend.encode(&frame);
            }
            if stalled {
                self.keyframe_owed |= frame.force_keyframe;
            }
        }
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
    /// `b"none"` gives no picture.
    #[derive(Debug, Default)]
    struct Fake {
        kept: BTreeSet<u64>,
        pending: Vec<TranscodedSample>,
        /// `encode` refuses the picture with this presentation time.
        stalls_at: Option<i64>,
        fails_to_flush: bool,
        flushes: Vec<bool>,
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

        fn encode(&mut self, frame: &DecodedFrame) -> bool {
            assert!(self.kept.remove(&frame.token));
            if self.stalls_at == Some(frame.pts) {
                return false;
            }
            self.pending.push(TranscodedSample {
                rendition_index: 0,
                codec: CodecKind::H264,
                config_record: None,
                sample_data: Vec::new(),
                pts_90khz: frame.pts,
                dts_90khz: frame.pts,
                keyframe: frame.force_keyframe,
            });
            true
        }

        fn discard(&mut self, token: u64) {
            assert!(self.kept.remove(&token));
        }

        fn collect(&mut self) -> Result<Vec<TranscodedSample>, TranscodeError> {
            Ok(std::mem::take(&mut self.pending))
        }

        fn flush(&mut self, bounded: bool) -> Result<Vec<TranscodedSample>, TranscodeError> {
            self.flushes.push(bounded);
            if self.fails_to_flush {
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
        // A restart happens inside a submit, so it may not wait for ever.
        assert_eq!(p.backend.flushes, [true]);
        assert!(p.backend.kept.is_empty());
    }

    #[test]
    fn the_first_frame_after_a_flush_is_a_keyframe() {
        let mut p = Pipeline::new(Fake::default());
        assert_eq!(send(&mut p, 9_000, 0, false), []);
        assert_eq!(shown(p.flush().expect("flush")), [(9_000, false)]);
        assert_eq!(p.backend.flushes, [false]);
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
