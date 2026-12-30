//! What stays fetchable after it leaves the playlist (RFC 8216bis 6.2.2),
//! and what is freed when.

use std::time::Duration;

use super::{Entry, MAX_RETAINED_BYTES, MAX_RETAINED_PARTS, MAX_RETAINED_SEGMENTS, Muxer};

impl Muxer {
    /// The published edge: every `EXTINF` the window has listed, plus the
    /// open parts' spans.
    pub(super) fn edge(&self) -> Duration {
        self.open_parts()
            .iter()
            .fold(self.published, |sum, part| sum.saturating_add(part.span))
    }

    fn part_window(&self) -> Duration {
        Duration::from_secs(self.target_duration().saturating_mul(3))
    }

    /// The index of the first entry whose parts the media playlist lists.
    /// RFC 8216bis 6.2.2 uses media duration, not a count of parents, for
    /// recent part tags: whole parent part sets are kept while their end
    /// lies within three target durations of the published edge
    /// (inclusive), counting published open-part spans, decode-time gaps
    /// included. The playlist and part retention both use this.
    /// Never before an entry whose tags an earlier render left out.
    pub(crate) fn part_tags_from(&self) -> usize {
        use std::sync::atomic::Ordering;
        let window = self.part_window();
        let mut age = self
            .open_parts()
            .iter()
            .fold(Duration::ZERO, |sum, part| sum.saturating_add(part.span));
        let mut from = self.entries.len();
        for (i, entry) in self.entries.iter().enumerate().rev() {
            if age > window {
                break;
            }
            from = i;
            age = age.saturating_add(entry.duration());
        }
        let msn = (self.media_sequence + from as u64).max(
            self.part_tags_floor
                .fetch_max(self.media_sequence + from as u64, Ordering::Relaxed),
        );
        usize::try_from(msn - self.media_sequence)
            .map_or(self.entries.len(), |from| from.min(self.entries.len()))
    }

    /// RFC 8216bis 6.2.2 (drafts 19 and 22): "Clients MUST be able to
    /// download the Partial Segment for at least three Target Durations
    /// after the EXT-X-PART tag is removed from the Playlist", and, for a
    /// playlist without `EXT-X-ENDLIST` (sapflow never writes one), "clients
    /// MUST be able to download the segment until the time at which it first
    /// appeared in the Playlist plus the segment's Availability Duration",
    /// "the duration of the segment plus the duration of the longest-duration
    /// Playlist distributed by the server containing that segment".
    ///
    /// Time is the published edge. Stamps each segment whose part tags the
    /// playlist has stopped listing; frees, in id order, the parts of
    /// segments out of the window once the edge is three target durations
    /// past that stamp; drops each segment out of the window once the edge
    /// is past its appearance plus its Availability Duration. Past
    /// [`MAX_RETAINED_BYTES`], [`MAX_RETAINED_PARTS`] or
    /// [`MAX_RETAINED_SEGMENTS`], the oldest go early.
    pub(super) fn retain_parts(&mut self) {
        let edge = self.edge();
        let listed_from = self.media_sequence + self.part_tags_from() as u64;
        for t in &mut self.tagged {
            if t.msn >= listed_from {
                break;
            }
            t.left.get_or_insert(edge);
        }
        self.keep_in_pool();
        // A stamp is taken as a part is sealed, and one call can seal
        // another after it (an interrupt's short final part of audio)
        // before any client sees the playlist: hold a part target more.
        let window = self.part_window().saturating_add(self.part_target());
        for i in 0..self.tagged.len() {
            let t = &self.tagged[i];
            if t.msn >= self.media_sequence {
                break;
            }
            if t.parts_freed {
                continue;
            }
            if t.left.is_none_or(|left| edge < left.saturating_add(window)) {
                break;
            }
            let (end_part, parts) = (t.end_part, t.parts);
            self.free_parts_before(end_part);
            self.tagged[i].parts_freed = true;
            self.retained.1 -= parts;
        }
        for t in &mut self.tagged {
            if t.msn >= self.media_sequence {
                break;
            }
            let available_until = t
                .appeared
                .saturating_add(t.duration)
                .saturating_add(t.longest);
            if t.segment.is_some() && edge >= available_until {
                t.segment = None;
                self.retained.2 -= 1;
            }
        }
        // Over a count cap, the oldest of that kind go early: parts in id
        // order, leaving their segment, or segments, leaving later parts.
        while self.retained.1 > MAX_RETAINED_PARTS {
            let Some(i) = self
                .tagged
                .iter()
                .position(|t| t.msn < self.media_sequence && !t.parts_freed)
            else {
                break;
            };
            let (end_part, parts) = (self.tagged[i].end_part, self.tagged[i].parts);
            self.free_parts_before(end_part);
            self.tagged[i].parts_freed = true;
            self.retained.1 -= parts;
            self.parts_released_early += parts as u64;
        }
        while self.retained.2 > MAX_RETAINED_SEGMENTS {
            let media_sequence = self.media_sequence;
            let Some(t) = self
                .tagged
                .iter_mut()
                .find(|t| t.msn < media_sequence && t.segment.is_some())
            else {
                break;
            };
            t.segment = None;
            self.retained.2 -= 1;
            self.segments_released_early += 1;
        }
        while self
            .tagged
            .front()
            .is_some_and(|t| t.msn < self.media_sequence && t.parts_freed && t.segment.is_none())
        {
            if let Some(t) = self.tagged.pop_front() {
                self.retained.0 -= t.bytes;
            }
        }
        // Over the byte cap, whole segments and their parts go: they share
        // their bytes, so freeing only one would free nothing.
        while self.retained.0 > MAX_RETAINED_BYTES && self.release_oldest() {}
    }

    /// Moves what has just left the window from the live budget to the
    /// retention pool: each new kept segment's parts, and each init that
    /// only kept media still uses. If the pool is full, this stream's own
    /// oldest kept media goes early to make room, and what still does not
    /// fit goes too, so nothing kept stays on the live budget.
    fn keep_in_pool(&mut self) {
        self.inits
            .retain(|(init, charge)| init.strong_count() > 0 && charge.strong_count() > 0);
        let Some(pool) = self.retention_pool.clone() else {
            return;
        };
        let mut i = 0;
        while i < self.tagged.len() && self.tagged[i].msn < self.media_sequence {
            if self.tagged[i].pooled || self.tagged[i].parts_freed {
                self.tagged[i].pooled = true;
                i += 1;
                continue;
            }
            let (end, count) = (self.tagged[i].end_part, self.tagged[i].parts as u64);
            let first = self.parts.front().map_or(end, |h| h.part.id);
            let lo = end.saturating_sub(count).saturating_sub(first) as usize;
            let hi = (end.saturating_sub(first) as usize).min(self.parts.len());
            let fits = self
                .parts
                .range(lo.min(hi)..hi)
                .all(|h| h.charge.as_ref().is_none_or(|c| c.keep_in(&pool)));
            if fits {
                self.tagged[i].pooled = true;
                i += 1;
            } else if !self.release_oldest() {
                break;
            } else {
                // The oldest went; this record is now one nearer the front.
                i = i.saturating_sub(1);
            }
        }
        let used: std::collections::BTreeSet<u64> = self
            .entries
            .iter()
            .filter_map(|e| match e {
                Entry::Segment(s) => Some(s.initialization.id),
                Entry::Gap { .. } => None,
            })
            .chain(self.next_segment.as_ref().map(|s| s.initialization.id))
            .chain(std::iter::once(self.init.id))
            .collect();
        let mut k = 0;
        while k < self.inits.len() {
            let (Some(id), Some(charge)) = (
                self.inits[k].0.upgrade().map(|init| init.id),
                self.inits[k].1.upgrade(),
            ) else {
                self.inits.swap_remove(k);
                continue;
            };
            if used.contains(&id) || charge.keep_in(&pool) {
                k += 1;
                continue;
            }
            drop(charge);
            // Only kept media holds this init, and the pool is full: that
            // media goes early, oldest first, and the init with it.
            while self.tagged.iter().any(|t| {
                t.msn < self.media_sequence
                    && t.epoch == id
                    && (t.segment.is_some() || !t.parts_freed)
            }) && self.release_oldest()
            {}
            if self.inits[k].0.strong_count() == 0 {
                self.inits.swap_remove(k);
            } else {
                k += 1;
            }
        }
    }

    /// Frees every part with an id below `end`. Parts left by a segment
    /// that never entered the window go with the next one.
    fn free_parts_before(&mut self, end: u64) {
        while self.parts.front().is_some_and(|h| h.part.id < end) {
            self.parts.pop_front();
        }
    }

    /// Frees the oldest segment kept past the window, and its parts, before
    /// their time, and counts what went early. Returns whether there was one.
    fn release_oldest(&mut self) -> bool {
        if self
            .tagged
            .front()
            .is_none_or(|t| t.msn >= self.media_sequence)
        {
            return false;
        }
        let Some(t) = self.tagged.pop_front() else {
            return false;
        };
        if !t.parts_freed {
            self.parts_released_early += t.parts as u64;
            self.retained.1 -= t.parts;
            self.free_parts_before(t.end_part);
        }
        if t.segment.is_some() {
            self.segments_released_early += 1;
            self.retained.2 -= 1;
        }
        self.retained.0 -= t.bytes;
        true
    }

    /// Removes the oldest window entry. A segment moves to the retention
    /// pool if there is one, or goes with its parts.
    pub(super) fn remove_oldest_entry(&mut self) {
        let removed = self.entries.pop_front();
        self.media_sequence += 1;
        if let Some(Entry::Segment(old)) = removed {
            if old.discontinuity {
                self.discontinuity_sequence += 1;
            }
            if let Some(i) = self.tagged.iter().position(|t| t.msn == old.id) {
                if self.retention_pool.is_some() {
                    // It and its parts stay until RFC 8216bis 6.2.2 lets
                    // them go (`retain_parts`). Their charges move to
                    // the pool now, as main freed them now, so the live
                    // budget never holds more than main's at any point.
                    let t = &mut self.tagged[i];
                    self.retained.0 += t.bytes;
                    self.retained.1 += t.parts;
                    self.retained.2 += 1;
                    t.segment = Some(old);
                    self.keep_in_pool();
                } else {
                    // No retention: it goes with the window, as in rc.1.
                    drop(old);
                    let end = self.tagged[i].end_part;
                    self.tagged.remove(i);
                    self.free_parts_before(end);
                }
            }
        }
    }
}
