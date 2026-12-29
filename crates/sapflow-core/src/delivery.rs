//! What a stream's players are being sent, for the health callback.
//!
//! Players cannot be counted by connection: a proxy shares its connections
//! between them, and nothing here may tell one from another. So this counts
//! media time. A player that keeps up fetches each second of the stream once,
//! which makes the media time sent, over the media time published, the number
//! of players.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How many changes to remember the time of. An answer that is later than
/// this many is measured from the oldest of them.
const CHANGES_KEPT: usize = 64;

/// What a stream's players were sent since the last health report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Delivered {
    /// About how many players fetched the media, averaged over the time since
    /// the last report. A cache or a transcoder counts as one, however many
    /// watch through it. Absent when too little was published to tell.
    pub players: Option<u64>,
    /// How many of those were fetching media from well behind the live edge,
    /// usually because their connections are too slow to keep up. One that
    /// stays a long way back after a pause or a rewind counts too. Absent
    /// when `players` is.
    pub players_behind: Option<u64>,
    /// The longest that new media took to reach a player already waiting for
    /// it, in milliseconds rounded up, as far as handing the answer to its
    /// connection. Absent when no player waited.
    pub part_delay_ms: Option<u64>,
}

/// Counts what a stream's players are sent between two health reports.
#[derive(Debug, Default)]
pub struct Delivery {
    /// The stream's published media time when this count began.
    published: Duration,
    /// Media time sent, added up over every response.
    sent: Duration,
    /// The part of `sent` that was well behind the live edge.
    behind: Duration,
    /// The latest answer to a player that was waiting.
    part_delay: Option<Duration>,
    /// How many times the stream has changed.
    changes: u64,
    /// When the last of those changes were, oldest first.
    changed_at: VecDeque<Instant>,
}

impl Delivery {
    /// Begins the count at `published`, the stream's published media time when
    /// players could first fetch any of it.
    pub fn begin(&mut self, published: Duration) {
        self.published = published;
    }

    /// The stream changed at `now`: requests waiting for that are due.
    pub fn changed(&mut self, now: Instant) {
        if self.changed_at.len() == CHANGES_KEPT {
            self.changed_at.pop_front();
        }
        self.changed_at.push_back(now);
        self.changes += 1;
    }

    /// How many times the stream has changed. A request that must wait keeps
    /// this for [`Self::answered`].
    pub fn changes(&self) -> u64 {
        self.changes
    }

    /// A request is answered at `now`, having last been told to wait when the
    /// stream had changed `waited` times.
    pub fn answered(&mut self, waited: u64, now: Instant) {
        let since = usize::try_from(self.changes.saturating_sub(waited)).unwrap_or(usize::MAX);
        let first = self.changed_at.len().saturating_sub(since);
        if let Some(due) = self.changed_at.get(first) {
            let delay = now.saturating_duration_since(*due);
            self.part_delay = self.part_delay.max(Some(delay));
        }
    }

    /// A player was sent `media`, which was well `behind` the live edge or not.
    pub fn sent(&mut self, media: Duration, behind: bool) {
        self.sent = self.sent.saturating_add(media);
        if behind {
            self.behind = self.behind.saturating_add(media);
        }
    }

    /// The figures for this count, and begins the next. `published` is the
    /// stream's published media time now, and `elapsed` the time since the
    /// last report.
    pub fn report(&mut self, published: Duration, elapsed: Duration) -> Delivered {
        let media = published.saturating_sub(self.published);
        // When the encoder has nearly stopped, what players still fetch is
        // older media. Over the little that is new it would look like a crowd.
        let enough = !media.is_zero() && media >= elapsed / 2;
        let players = |sent: Duration| {
            enough.then(|| (sent.as_secs_f64() / media.as_secs_f64()).round() as u64)
        };
        let delivered = Delivered {
            players: players(self.sent),
            players_behind: players(self.behind),
            part_delay_ms: self
                .part_delay
                .map(|delay| delay.as_micros().div_ceil(1000) as u64),
        };
        self.published = published;
        self.sent = Duration::ZERO;
        self.behind = Duration::ZERO;
        self.part_delay = None;
        delivered
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn players_are_the_media_time_sent_over_the_media_time_published() {
        let mut d = Delivery::default();
        // Seven leading gaps and the first segment, before anyone could fetch.
        d.begin(ms(16_000));
        // Three players in whole segments and two in parts, over 30 s.
        for _ in 0..3 * 15 {
            d.sent(ms(2_000), false);
        }
        for _ in 0..2 * 60 {
            d.sent(ms(500), false);
        }
        assert_eq!(
            d.report(ms(46_000), ms(30_000)),
            Delivered {
                players: Some(5),
                players_behind: Some(0),
                part_delay_ms: None,
            }
        );
        // The next report covers only what came after.
        for _ in 0..15 {
            d.sent(ms(2_000), false);
        }
        assert_eq!(d.report(ms(76_000), ms(30_000)).players, Some(1));
        assert_eq!(d.report(ms(106_000), ms(30_000)).players, Some(0));
    }

    #[test]
    fn players_behind_are_a_share_of_the_players() {
        let mut d = Delivery::default();
        d.sent(ms(120_000), false);
        d.sent(ms(60_000), true);
        let delivered = d.report(ms(30_000), ms(30_000));
        assert_eq!(delivered.players, Some(6));
        assert_eq!(delivered.players_behind, Some(2));
        let next = d.report(ms(60_000), ms(30_000));
        assert_eq!(next.players_behind, Some(0), "counted once");
    }

    #[test]
    fn no_players_are_claimed_when_little_was_published() {
        let mut d = Delivery::default();
        d.sent(ms(60_000), true);
        // Two players catching up on older media while the encoder stalls.
        let stalled = d.report(ms(1_000), ms(30_000));
        assert_eq!((stalled.players, stalled.players_behind), (None, None));
        // What they fetched then does not count once it recovers.
        d.sent(ms(30_000), false);
        assert_eq!(d.report(ms(31_000), ms(30_000)).players, Some(1));
        // Nothing at all, and media time that steps back a little.
        assert_eq!(d.report(ms(31_000), ms(0)).players, None);
        assert_eq!(d.report(ms(30_900), ms(0)).players, None);
    }

    #[test]
    fn the_delay_runs_from_the_first_change_after_the_wait_began() {
        let start = Instant::now();
        let mut d = Delivery::default();
        d.changed(start);
        let waited = d.changes();
        d.changed(start + ms(500));
        d.answered(waited, start + ms(520));
        // Late by more than one part: the first change was the one due.
        let waited = d.changes();
        d.changed(start + ms(1_000));
        d.changed(start + ms(1_500));
        d.answered(waited, start + Duration::from_micros(1_730_001));
        // A quicker one does not hide it.
        let waited = d.changes();
        d.changed(start + ms(2_000));
        d.answered(waited, start + ms(2_001));
        assert_eq!(
            d.report(Duration::ZERO, Duration::ZERO).part_delay_ms,
            Some(731),
            "rounded up"
        );
        assert_eq!(
            d.report(Duration::ZERO, Duration::ZERO).part_delay_ms,
            None,
            "the next report starts again"
        );
    }

    #[test]
    fn the_delay_survives_odd_times_and_a_long_wait() {
        let start = Instant::now();
        let mut d = Delivery::default();
        d.answered(0, start);
        assert_eq!(d.report(Duration::ZERO, Duration::ZERO).part_delay_ms, None);
        // An answer timed just before the change it was for.
        d.changed(start + ms(5));
        d.answered(0, start);
        assert_eq!(
            d.report(Duration::ZERO, Duration::ZERO).part_delay_ms,
            Some(0)
        );
        // More changes than are kept: at least as late as the oldest kept.
        for n in 1..=100 {
            d.changed(start + ms(n * 1_000));
        }
        assert_eq!(d.changed_at.len(), CHANGES_KEPT);
        d.answered(0, start + ms(100_000));
        assert_eq!(
            d.report(Duration::ZERO, Duration::ZERO).part_delay_ms,
            Some(63_000)
        );
    }
}
