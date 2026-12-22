//! Presentation-order release of decoded frames.
//!
//! A decoder returns frames in decode order. Sources with B-frames show them in
//! a different order, and encoders need each timestamp to be later than the
//! last. [`ReorderQueue`] holds decoded frames until nothing still to come can
//! be shown before them. It tracks frames by token, so it never touches pixels.

/// Most frames held at once. H.264 and HEVC allow no more than 16 frames of
/// reordering, so holding more means the source timestamps are wrong.
pub(crate) const MAX_HELD_FRAMES: usize = 16;

/// How far times must jump back, on the 90 kHz clock, to mean a new timeline
/// rather than jitter.
const RESTART_TICKS: i64 = 90_000 / 2;

/// How far ahead a presentation time can be. At one frame a second a full queue
/// spans 16 seconds, so a time much further ahead is corrupt.
const MAX_HELD_TICKS: i64 = 90_000 * 60;

/// The furthest a presentation time can be from zero, about a century. It leaves
/// the encoders' clock room for every restart a stream could have.
pub(crate) const MAX_PTS: u64 = 1 << 48;

/// Whether `time` is far enough behind `newest` to mean a new timeline.
fn jumps_back(newest: Option<i64>, time: i64) -> bool {
    newest.is_some_and(|newest| newest.saturating_sub(time) > RESTART_TICKS)
}

/// One decoded frame, identified by the token given to the decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DecodedFrame {
    pub(crate) token: u64,
    pub(crate) pts: i64,
    pub(crate) force_keyframe: bool,
}

/// What to do after one submitted frame.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Released {
    /// Frames to encode now, in presentation order.
    pub(crate) ready: Vec<DecodedFrame>,
    /// A frame that missed its place or can never reach it. It must not be encoded.
    pub(crate) late: Option<DecodedFrame>,
}

/// Holds decoded frames until they can be encoded in presentation order.
///
/// Decode times rise and no frame is shown before it is decoded, so a held frame
/// is safe to release once its presentation time is at or before the newest
/// decode time. A source without B-frames presents each frame at its decode
/// time, so its frames are never held.
#[derive(Debug, Default)]
pub(crate) struct ReorderQueue {
    /// Held frames, earliest presentation time first.
    held: Vec<DecodedFrame>,
    last_released: Option<i64>,
    newest_dts: Option<i64>,
}

impl ReorderQueue {
    /// Whether a frame belongs to a new timeline, so everything already held must
    /// be encoded and [`finish`](Self::finish)ed before it.
    ///
    /// Its presentation time has to jump back, and its decode time has to agree:
    /// either by jumping back too, or by being no later than the presentation
    /// time. The second case is a normal frame after a corrupt one far in the
    /// future. Without it, every later frame would count as late. It does not
    /// apply until something has been released, because at a low frame rate the
    /// frames shown before the first one can be more than half a second earlier.
    pub(crate) fn restarts_at(&self, pts: i64, dts: i64) -> bool {
        let decode_jumps = jumps_back(self.newest_dts, dts);
        match self.last_released {
            Some(last) => jumps_back(Some(last), pts) && (dts <= pts || decode_jumps),
            None => jumps_back(self.held.first().map(|h| h.pts), pts) && decode_jumps,
        }
    }

    /// Records a frame submitted with decode time `dts`.
    ///
    /// `decoded` is `None` when the decoder produced no picture for it.
    pub(crate) fn accept(&mut self, decoded: Option<DecodedFrame>, dts: i64) -> Released {
        let mut released = Released::default();
        // A small slip back is jitter. After a large one the old time was wrong.
        let newest = match self.newest_dts {
            Some(newest) if !jumps_back(Some(newest), dts) => newest.max(dts),
            _ => dts,
        };
        self.newest_dts = Some(newest);

        if let Some(frame) = decoded {
            if frame.pts.unsigned_abs() > MAX_PTS
                || self.last_released.is_some_and(|last| frame.pts <= last)
                || self.held.iter().any(|h| h.pts == frame.pts)
            {
                released.late = Some(frame);
            } else {
                let at = self.held.partition_point(|h| h.pts < frame.pts);
                self.held.insert(at, frame);
            }
        }

        // Some sources present everything long after they decode it, so a time is
        // corrupt only if it is also far ahead of the frames around it.
        let shown = self.last_released.or(self.held.first().map(|h| h.pts));
        let latest = shown.map_or(newest, |shown| shown.max(newest));
        if released.late.is_none()
            && let Some(last) = self.held.last()
            && last.pts.saturating_sub(latest) > MAX_HELD_TICKS
        {
            released.late = self.held.pop();
        }

        let mut count = self.held.partition_point(|h| h.pts <= newest);
        if self.held.len() - count > MAX_HELD_FRAMES {
            count += 1;
        }
        if let Some(last) = self.held[..count].last() {
            self.last_released = Some(last.pts);
        }
        released.ready = self.held.drain(..count).collect();
        released
    }

    /// Releases everything held and forgets the timeline, so the next frame may
    /// start again from any time.
    pub(crate) fn finish(&mut self) -> Vec<DecodedFrame> {
        self.last_released = None;
        self.newest_dts = None;
        std::mem::take(&mut self.held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(token: u64, pts: i64) -> DecodedFrame {
        DecodedFrame {
            token,
            pts,
            force_keyframe: false,
        }
    }

    /// Feeds `(pts, dts)` pairs and returns the presentation times released by
    /// each, then by a final flush.
    fn run(frames: &[(i64, i64)]) -> (Vec<Vec<i64>>, Vec<i64>) {
        let mut queue = ReorderQueue::default();
        let steps = frames
            .iter()
            .enumerate()
            .map(|(i, &(pts, dts))| {
                let out = queue.accept(Some(frame(i as u64, pts)), dts);
                assert_eq!(out.late, None, "frame {i} was late");
                out.ready.iter().map(|f| f.pts).collect()
            })
            .collect();
        let rest = queue.finish().iter().map(|f| f.pts).collect();
        (steps, rest)
    }

    #[test]
    fn frames_without_reordering_are_never_held() {
        let (steps, rest) = run(&[(0, 0), (3_000, 3_000), (6_000, 6_000)]);
        assert_eq!(steps, [vec![0], vec![3_000], vec![6_000]]);
        assert!(rest.is_empty());
    }

    #[test]
    fn b_frames_come_out_in_presentation_order() {
        // I P B B P B B, one frame of reordering.
        let (steps, rest) = run(&[(1, 0), (4, 1), (2, 2), (3, 3), (7, 4), (5, 5), (6, 6)]);
        assert_eq!(
            steps,
            [vec![], vec![1], vec![2], vec![3], vec![4], vec![5], vec![6]]
        );
        assert_eq!(rest, [7]);
    }

    #[test]
    fn b_pyramids_come_out_in_presentation_order() {
        // I P B(ref) b b, two frames of reordering.
        let (steps, rest) = run(&[(2, 0), (6, 1), (4, 2), (3, 3), (5, 4), (10, 5), (8, 6)]);
        let mut all: Vec<i64> = steps.concat();
        all.extend(rest);
        assert_eq!(all, [2, 3, 4, 5, 6, 8, 10]);
    }

    #[test]
    fn a_frame_after_its_place_is_reported_late_and_not_released() {
        let mut queue = ReorderQueue::default();
        assert_eq!(queue.accept(Some(frame(0, 10)), 10).ready.len(), 1);
        let out = queue.accept(Some(frame(1, 9)), 11);
        assert_eq!(out.late, Some(frame(1, 9)));
        assert!(out.ready.is_empty());
        // A repeated time is late too, whether released or still held.
        assert_eq!(
            queue.accept(Some(frame(2, 10)), 12).late,
            Some(frame(2, 10))
        );
        assert_eq!(queue.accept(Some(frame(3, 20)), 13).late, None);
        assert_eq!(
            queue.accept(Some(frame(4, 20)), 14).late,
            Some(frame(4, 20))
        );
        assert_eq!(queue.finish(), [frame(3, 20)]);
    }

    #[test]
    fn a_missing_picture_still_moves_time_forward() {
        let mut queue = ReorderQueue::default();
        assert!(queue.accept(Some(frame(0, 2)), 0).ready.is_empty());
        assert!(queue.accept(None, 1).ready.is_empty());
        assert_eq!(queue.accept(None, 2).ready, [frame(0, 2)]);
    }

    /// Feeds `(pts, dts)` pairs in frames at 30 fps, restarting where told to, and
    /// returns the presentation times in the order they come out.
    fn run_with_restarts(frames: &[(i64, i64)]) -> Vec<i64> {
        let mut queue = ReorderQueue::default();
        let mut out = Vec::new();
        for (token, &(pts, dts)) in frames.iter().enumerate() {
            let (pts, dts) = (pts * 3_000, dts * 3_000);
            if queue.restarts_at(pts, dts) {
                out.extend(queue.finish());
            }
            out.extend(queue.accept(Some(frame(token as u64, pts)), dts).ready);
        }
        out.extend(queue.finish());
        out.iter().map(|f| f.pts / 3_000).collect()
    }

    #[test]
    fn times_that_jump_back_start_a_new_timeline() {
        let mut queue = ReorderQueue::default();
        assert!(!queue.restarts_at(900_000, 900_000));
        assert_eq!(
            queue.accept(Some(frame(0, 900_000)), 900_000).ready.len(),
            1
        );
        assert!(queue.restarts_at(0, 0));
        assert!(!queue.restarts_at(903_000, 903_000));
        assert!(!queue.restarts_at(855_000, 855_000), "half a second");
        assert!(queue.restarts_at(854_999, 854_999));
        // Presentation before decode is wrong by itself, but not when both jump.
        assert!(!queue.restarts_at(0, 900_000));
        assert!(queue.restarts_at(0, 3_000));
        assert!(queue.finish().is_empty());
        assert_eq!(queue.accept(Some(frame(1, 0)), 0).ready, [frame(1, 0)]);
    }

    #[test]
    fn a_timeline_can_restart_before_anything_was_released() {
        assert_eq!(
            run_with_restarts(&[(1_002, 1_000), (2, 0), (6, 1), (4, 2), (3, 3)]),
            [1_002, 2, 3, 4, 6]
        );
        // Nothing decoded at all: only the decode time has to be forgotten.
        let mut queue = ReorderQueue::default();
        assert!(queue.accept(None, 3_000_000).ready.is_empty());
        assert!(queue.accept(Some(frame(0, 6_000)), 0).ready.is_empty());
    }

    #[test]
    fn a_low_frame_rate_does_not_look_like_a_new_timeline() {
        // Three frames a second, with two frames shown before the first.
        let mut queue = ReorderQueue::default();
        let mut out = Vec::new();
        for (token, (pts, dts)) in [(3, 0), (1, 1), (2, 2), (6, 3)].into_iter().enumerate() {
            let (pts, dts) = (pts * 30_000, dts * 30_000);
            assert!(!queue.restarts_at(pts, dts));
            let released = queue.accept(Some(frame(token as u64, pts)), dts);
            out.extend(released.ready.iter().map(|f| f.pts / 30_000));
        }
        assert_eq!(out, [1, 2, 3]);
    }

    #[test]
    fn a_small_slip_drops_the_late_frame_and_keeps_the_order() {
        assert_eq!(
            run_with_restarts(&[(2, 0), (6, 1), (4, 4), (3, 3), (5, 5)]),
            [2, 4, 5, 6]
        );
        assert_eq!(run_with_restarts(&[(0, 0), (3, 3), (2, 2)]), [0, 3]);
    }

    #[test]
    fn one_corrupt_decode_time_does_not_spoil_the_rest() {
        // The second frame's decode time is far ahead, so one B-frame is lost.
        assert_eq!(
            run_with_restarts(&[
                (1, 0),
                (4, 9_000),
                (2, 2),
                (3, 3),
                (7, 4),
                (5, 5),
                (6, 6),
                (8, 7),
            ]),
            [1, 4, 5, 6, 7, 8]
        );
    }

    #[test]
    fn corrupt_presentation_times_do_not_stop_the_output() {
        // Every tenth frame of an I P B B stream claims to be days ahead.
        let mut frames = Vec::new();
        let mut good = Vec::new();
        for group in 0..100 {
            let at = group * 3;
            for (pts, dts) in [(at + 3, at), (at + 1, at + 1), (at + 2, at + 2)] {
                if frames.len() % 10 == 9 {
                    frames.push((100_000_000 + 1_000_000 * pts, dts));
                } else {
                    frames.push((pts, dts));
                    good.push(pts);
                }
            }
        }
        good.sort_unstable();
        assert_eq!(run_with_restarts(&frames), good);
    }

    #[test]
    fn a_corrupt_presentation_time_is_dropped_at_once() {
        // Nothing here is held for order, so the queue never fills up.
        let far = 90_000 * 60 * 60;
        let mut queue = ReorderQueue::default();
        assert_eq!(queue.accept(Some(frame(0, 0)), 0).ready, [frame(0, 0)]);
        let out = queue.accept(Some(frame(1, far)), 3_000);
        assert_eq!(out.late, Some(frame(1, far)));
        assert_eq!(
            queue.accept(Some(frame(2, 6_000)), 6_000).ready,
            [frame(2, 6_000)]
        );

        // The first frame has nothing to be compared with until the next arrives.
        let mut queue = ReorderQueue::default();
        assert_eq!(queue.accept(Some(frame(0, far)), 0).late, None);
        assert!(!queue.restarts_at(3_000, 3_000));
        let out = queue.accept(Some(frame(1, 3_000)), 3_000);
        assert_eq!(out.late, Some(frame(0, far)));
        assert_eq!(out.ready, [frame(1, 3_000)]);

        // A frame rate this low is unusual but possible.
        let mut queue = ReorderQueue::default();
        for (pts, dts) in [(2, 0), (6, 1), (4, 2), (3, 3), (5, 4)] {
            let out = queue.accept(Some(frame(0, pts * 180_000)), dts * 180_000);
            assert_eq!(out.late, None);
        }
    }

    #[test]
    fn output_recovers_after_a_corrupt_time_was_released() {
        // Both times of one frame are far ahead, so it is released at once.
        assert_eq!(
            run_with_restarts(&[(0, 0), (90_000, 90_000), (2, 2), (3, 3)]),
            [0, 90_000, 2, 3]
        );
    }

    #[test]
    fn a_decode_time_that_slips_back_keeps_b_frames_in_order() {
        // The last B-frame carries a decode time one tick behind the one before.
        let mut queue = ReorderQueue::default();
        let mut out = Vec::new();
        for (token, (pts, dts)) in [(10, 0), (40, 10), (20, 20), (30, 19), (50, 50)]
            .into_iter()
            .enumerate()
        {
            assert!(!queue.restarts_at(pts, dts));
            let released = queue.accept(Some(frame(token as u64, pts)), dts);
            assert_eq!(released.late, None);
            out.extend(released.ready.iter().map(|f| f.pts));
        }
        assert_eq!(out, [10, 20, 30, 40, 50]);
    }

    #[test]
    fn flushing_allows_the_same_times_again() {
        let mut queue = ReorderQueue::default();
        for _ in 0..2 {
            let out = queue.accept(Some(frame(0, 5)), 5);
            assert_eq!(out.ready, [frame(0, 5)]);
            assert!(queue.finish().is_empty());
        }
    }

    #[test]
    fn held_frames_are_bounded_when_decode_times_are_far_behind() {
        let mut queue = ReorderQueue::default();
        let mut out = Vec::new();
        for i in 0..100 {
            out.extend(
                queue
                    .accept(Some(frame(i, 1_000_000 + i as i64)), i as i64)
                    .ready,
            );
            assert!(queue.held.len() <= MAX_HELD_FRAMES);
        }
        assert_eq!(out.len(), 100 - MAX_HELD_FRAMES);
        out.extend(queue.finish());
        assert!(out.windows(2).all(|w| w[0].pts < w[1].pts));
        assert_eq!(out.len(), 100);
    }

    #[test]
    fn extreme_times_do_not_overflow() {
        let mut queue = ReorderQueue::default();
        for (token, pts, dts) in [(0, i64::MAX, i64::MIN), (1, i64::MIN, i64::MAX)] {
            let released = queue.accept(Some(frame(token, pts)), dts);
            assert_eq!(released.ready, []);
            assert_eq!(released.late, Some(frame(token, pts)));
        }
        // The furthest times that are still accepted.
        let furthest = MAX_PTS as i64;
        let mut queue = ReorderQueue::default();
        let first = queue.accept(Some(frame(0, furthest)), i64::MIN);
        assert_eq!(first, Released::default());
        let second = queue.accept(Some(frame(1, -furthest)), i64::MAX);
        assert_eq!(second.ready, [frame(1, -furthest), frame(0, furthest)]);
    }
}
