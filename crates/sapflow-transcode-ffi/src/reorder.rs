//! Presentation-order release of decoded frames.
//!
//! A decoder returns frames in decode order. Sources with B-frames show them in
//! a different order, and encoders need each timestamp to be later than the
//! last. [`ReorderQueue`] holds decoded frames until nothing still to come can
//! be shown before them. It tracks frames by token, so it never touches pixels.

/// Most frames held at once. H.264 and HEVC allow no more than 16 frames of
/// reordering, so holding more means the source timestamps are wrong.
pub(crate) const MAX_HELD_FRAMES: usize = 16;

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
    /// A frame that arrived after its place had passed. It must not be encoded.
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
    /// Both times have to go backwards. A decode time that only slips behind the
    /// last one is jitter, and restarting there would split a group of B-frames.
    pub(crate) fn restarts_at(&self, pts: i64, dts: i64) -> bool {
        self.newest_dts.is_some_and(|newest| dts < newest)
            && self.last_released.is_some_and(|last| pts <= last)
    }

    /// Records a frame submitted with decode time `dts`.
    ///
    /// `decoded` is `None` when the decoder produced no picture for it.
    pub(crate) fn accept(&mut self, decoded: Option<DecodedFrame>, dts: i64) -> Released {
        let mut released = Released::default();
        let newest = self.newest_dts.map_or(dts, |newest| newest.max(dts));
        self.newest_dts = Some(newest);

        if let Some(frame) = decoded {
            if self.last_released.is_some_and(|last| frame.pts <= last)
                || self.held.iter().any(|h| h.pts == frame.pts)
            {
                released.late = Some(frame);
            } else {
                let at = self.held.partition_point(|h| h.pts < frame.pts);
                self.held.insert(at, frame);
            }
        }

        let due = self.held.partition_point(|h| h.pts <= newest);
        let over = self.held.len().saturating_sub(MAX_HELD_FRAMES);
        let count = due.max(over);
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

    #[test]
    fn times_that_both_go_back_start_a_new_timeline() {
        let mut queue = ReorderQueue::default();
        assert!(!queue.restarts_at(1_000, 1_000));
        assert_eq!(queue.accept(Some(frame(0, 1_000)), 1_000).ready.len(), 1);
        assert!(queue.restarts_at(0, 0));
        assert!(!queue.restarts_at(1_001, 1_001));
        assert!(queue.finish().is_empty());
        assert_eq!(queue.accept(Some(frame(1, 0)), 0).ready, [frame(1, 0)]);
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
        assert!(
            queue
                .accept(Some(frame(0, i64::MAX)), i64::MIN)
                .ready
                .is_empty()
        );
        assert_eq!(
            queue.accept(Some(frame(1, i64::MIN)), i64::MAX).ready.len(),
            2
        );
    }
}
