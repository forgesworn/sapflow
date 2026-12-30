//! The live window as playlists and HTTP see it: its entries and numbering,
//! whether a request can be answered yet, looking up a segment or a part,
//! and the bandwidth figures.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use super::{
    Entry, Held, LEADING_GAPS, MAX_WINDOW_ENTRIES, Muxer, Part, PartLookup, Readiness, Segment,
    WELL_BEHIND_TARGETS,
};
use crate::{PartTiming, TargetDuration, TrackSet};

impl Muxer {
    /// The playlist window, oldest first: gaps and segments.
    pub fn entries(&self) -> &VecDeque<Entry> {
        &self.entries
    }

    /// `EXT-X-MEDIA-SEQUENCE`: the sequence number of the oldest entry.
    pub fn media_sequence(&self) -> u64 {
        self.media_sequence
    }

    /// `EXT-X-TARGETDURATION` in seconds; 1 until the first segment fixes it.
    pub fn target_duration(&self) -> u64 {
        self.target.map_or(1, TargetDuration::secs)
    }

    /// `EXT-X-DISCONTINUITY-SEQUENCE`.
    pub fn discontinuity_sequence(&self) -> u64 {
        self.discontinuity_sequence
    }

    /// Whether the segment being written follows a break.
    pub fn open_discontinuity(&self) -> bool {
        self.next_segment.as_ref().is_some_and(|s| s.discontinuity)
    }

    /// The published media time: every `EXTINF` the window has listed, once
    /// each, plus the open parts' spans. It runs on with the media, through
    /// reconnects and codec epochs, and can step back a little when a run
    /// ends with its media after a clamped part. A clock for budgets kept
    /// in media time.
    pub fn published_media(&self) -> Duration {
        self.edge()
    }

    /// `PART-TARGET`: zero until the first segment is complete, then fixed.
    pub fn part_target(&self) -> Duration {
        self.timing
            .map_or(Duration::ZERO, PartTiming::target_duration)
    }

    /// Parts of the segment still being written.
    pub fn open_parts(&self) -> &[Arc<Part>] {
        self.next_segment.as_ref().map_or(&[], |s| &s.parts)
    }

    /// The id of the part now being written, which `EXT-X-PRELOAD-HINT` names.
    pub fn next_part_id(&self) -> u64 {
        self.next_part_id
    }

    pub(super) fn next_segment_id(&self) -> u64 {
        self.media_sequence + self.entries.len() as u64
    }

    /// The bytes the live window's segments and the open segment hold now.
    pub fn held_window_bytes(&self) -> usize {
        let listed: usize = self
            .entries
            .iter()
            .map(|e| match e {
                Entry::Segment(s) => s.data.len(),
                Entry::Gap { .. } => 0,
            })
            .sum();
        listed.saturating_add(self.next_segment.as_ref().map_or(0, |s| s.bytes))
    }

    /// What the live window is expected to hold once it is full, in bytes,
    /// for admission: the average completed segment's size times the
    /// segments the window keeps at their average length (`segment_count`,
    /// fewer under `window`, never under [`LEADING_GAPS`] entries, more
    /// while three target durations need them), plus one open segment, and
    /// at least what it holds now. `None` until a segment completes (no
    /// part is sealed before then either). An estimate: a publisher whose
    /// bitrate or keyframe interval rises later holds more.
    pub fn projected_window_bytes(&self) -> Option<usize> {
        let (mut count, mut bytes, mut span) = (0usize, 0usize, Duration::ZERO);
        for e in &self.entries {
            if let Entry::Segment(s) = e {
                count += 1;
                bytes = bytes.saturating_add(s.data.len());
                span = span.saturating_add(s.duration);
            }
        }
        if count == 0 {
            return None;
        }
        let average = span.as_nanos() / count as u128;
        // The fewest segments whose all-but-oldest still last `keep`, as the
        // removal loops stop: one more than whole averages in it.
        let lasting = |keep: Duration| (keep.as_nanos() / average.max(1)) as usize + 1;
        let floor = Duration::from_secs(3 * self.target_duration());
        let mut kept = self.cfg.segment_count;
        if let Some(window) = self.cfg.window {
            kept = kept.min(lasting(window.max(floor)).max(LEADING_GAPS as usize));
        }
        kept = kept
            .max(lasting(floor))
            .min(MAX_WINDOW_ENTRIES.max(self.cfg.segment_count));
        let projected = (bytes / count).saturating_mul(kept + 1);
        Some(projected.max(self.held_window_bytes()))
    }

    /// True once the first segment exists: the stream is servable.
    ///
    /// Leading gaps only precede the first segment, so the newest entry is a
    /// segment from then on. Counting entries instead would never succeed
    /// with a seven-entry window, which evicts a gap to admit that segment.
    pub fn has_content(&self) -> bool {
        matches!(self.entries.back(), Some(Entry::Segment(_)))
    }

    /// Whether a media playlist request can be answered now
    /// (`_HLS_msn`, `_HLS_part` blocking reload).
    pub fn readiness(&self, msn: Option<u64>, part: Option<u64>) -> Readiness {
        let Some(msn) = msn else {
            if part.is_some() {
                return Readiness::BadRequest;
            }
            return if self.has_content() {
                Readiness::Ready
            } else {
                Readiness::Wait
            };
        };
        if msn > self.next_segment_id() + 1 {
            return Readiness::BadRequest;
        }
        if self.has_content() && msn < self.media_sequence {
            // RFC 8216bis 6.2.5.2: an evicted request still receives the
            // entire current playlist, allowing the client to catch up.
            return Readiness::Ready;
        }
        let available = match part {
            // Without _HLS_part, the requested parent must be complete.
            // Its first published part alone does not satisfy the request.
            None => msn < self.next_segment_id(),
            Some(part) => self.has_part(msn, part),
        };
        if self.has_content() && available {
            Readiness::Ready
        } else {
            Readiness::Wait
        }
    }

    fn has_part(&self, mut msn: u64, mut part: u64) -> bool {
        loop {
            let next = self.next_segment_id();
            if msn == next {
                return part < self.open_parts().len() as u64;
            }
            if msn > next {
                return false;
            }
            let Some(idx) = msn.checked_sub(self.media_sequence) else {
                return false;
            };
            match self.entries.get(idx as usize) {
                Some(Entry::Segment(seg)) => {
                    // A part index past the end means part 0 of the next one.
                    if part >= seg.parts.len() as u64 {
                        msn += 1;
                        part = 0;
                        continue;
                    }
                    return true;
                }
                Some(Entry::Gap { .. }) => return true,
                None => return false,
            }
        }
    }

    /// The real segment with media sequence number `id`, in the window or
    /// still kept for its Availability Duration after leaving it (RFC 8216bis
    /// 6.2.2); `None` for a gap or any other number.
    pub fn segment(&self, id: u64) -> Option<Arc<Segment>> {
        let Some(idx) = id.checked_sub(self.media_sequence) else {
            return self
                .tagged
                .iter()
                .find(|t| t.msn == id)
                .and_then(|t| t.segment.clone());
        };
        match self.entries.get(idx as usize)? {
            Entry::Segment(s) => Some(s.clone()),
            Entry::Gap { .. } => None,
        }
    }

    /// Whether a player fetching the segment with media sequence number `id`
    /// is well behind the live edge. Also true of a number with no segment.
    pub fn well_behind(&self, id: u64) -> bool {
        let far = Duration::from_secs(self.target_duration()) * WELL_BEHIND_TARGETS;
        // Only the newest few are looked at, however long the window is.
        let newest = self.tagged.iter().rev();
        let mut near = newest.take_while(|t| self.published.saturating_sub(t.appeared) <= far);
        !near.any(|t| t.msn == id)
    }

    fn held_part(&self, id: u64) -> Option<&Held> {
        let first = self.parts.front()?.part.id;
        self.parts
            .get(usize::try_from(id.checked_sub(first)?).ok()?)
            .filter(|h| h.part.id == id)
    }

    /// Tracks with actual media in this part. The init can declare more
    /// tracks than a particular fragment contains during an interruption.
    pub fn part_tracks(&self, id: u64) -> Option<TrackSet> {
        self.held_part(id).map(|h| h.tracks)
    }

    /// Looks up part `id`, parts of the segment still being written included.
    pub fn part(&self, id: u64) -> PartLookup {
        if id == self.next_part_id {
            return PartLookup::Next;
        }
        self.held_part(id)
            .map_or(PartLookup::Missing, |h| PartLookup::Found(h.part.clone()))
    }

    pub(crate) fn observe_concert_picture(&mut self, dts: i64, bytes: usize) {
        if !self.concert_audio || self.video.is_some() || self.init.id != 0 {
            return;
        }
        let (start, total, peak) = self.concert_pictures.get_or_insert((dts, 0, 0));
        let elapsed = dts.saturating_sub(*start);
        if !(0..45_000).contains(&elapsed) {
            if (45_000..=90_000).contains(&elapsed) {
                *peak = (*peak).max(total.saturating_mul(8 * 90_000) / elapsed as u64);
            }
            *start = dts;
            *total = 0;
        }
        *total = total.saturating_add(bytes as u64);
    }

    /// The first master can reach a player before the picture returns.
    /// Include the measured incoming video rate until actual mixed media
    /// replaces this provisional estimate. Never alter segment metrics.
    pub(crate) fn variant_bandwidth(&self) -> (u64, u64) {
        let (peak, average) = self.bandwidth();
        let video = self.concert_pictures.map_or(0, |(_, _, peak)| peak);
        (peak.saturating_add(video), average.saturating_add(video))
    }

    /// Peak and average bits per second over the real segments in the window.
    pub fn bandwidth(&self) -> (u64, u64) {
        let (mut peak, mut bytes, mut secs) = (0u64, 0u64, 0f64);
        for e in &self.entries {
            if let Entry::Segment(s) = e {
                let d = s.duration.as_secs_f64();
                if d > 0.0 {
                    let bps = (s.data.len() as f64 * 8.0 / d) as u64;
                    peak = peak.max(bps);
                }
                bytes += s.data.len() as u64;
                secs += d;
            }
        }
        let avg = if secs > 0.0 {
            (bytes as f64 * 8.0 / secs) as u64
        } else {
            0
        };
        (peak.max(1), avg.max(1))
    }

    /// Breaks in the media since the stream started.
    pub fn breaks(&self) -> u64 {
        self.breaks
    }

    /// Over the newest `n` segments: the average bitrate (bits per second)
    /// and the median segment length, which is the encoder's keyframe
    /// interval when that is at least the segment target. `None` before the
    /// first segment.
    pub fn recent(&self, n: usize) -> Option<(u64, Duration)> {
        let segs: Vec<&Segment> = self
            .entries
            .iter()
            .rev()
            .filter_map(|e| match e {
                Entry::Segment(s) if !s.duration.is_zero() => Some(s.as_ref()),
                _ => None,
            })
            .take(n.max(1))
            .collect();
        if segs.is_empty() {
            return None;
        }
        let bytes: u64 = segs.iter().map(|s| s.data.len() as u64).sum();
        let secs: f64 = segs.iter().map(|s| s.duration.as_secs_f64()).sum();
        let mut lens: Vec<Duration> = segs.iter().map(|s| s.duration).collect();
        lens.sort();
        Some(((bytes as f64 * 8.0 / secs) as u64, lens[lens.len() / 2]))
    }
}
