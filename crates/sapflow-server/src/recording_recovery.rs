//! At start, the recordings the app never heard about: each outbox entry
//! ([`crate::recording_outbox`]) left by a run that ended before its
//! `recordSegmentComplete` was delivered.
//!
//! The entries are listed before any listener starts, so none that this
//! run's own recordings write is among them, and then sent from a background
//! task: publishers connect while it runs. Each goes through the callback
//! sender's recovered lane, apart from live events so that a slow import
//! never holds up a live `publish`, with two attempts of up to ten minutes
//! (the importer copies the whole file before it answers), one at a time and
//! at least
//! [`INTERVAL`] apart (60 a minute at most, half of the 120 a minute v4v
//! takes from one address, leaving the rest to live stages), and its entry is
//! removed only once the app has answered 2xx. A refusal (4xx) leaves the
//! entry for the next start. A failure is tried again in later rounds, the
//! first [`RETRY_FIRST`] after, doubling to [`RETRY_MAX`]:
//!
//! - one that reached the app (it answered 408, 429 or 5xx, or timed out
//!   once connected) counts: after [`RETRY_ROUNDS`] such retries in one
//!   run the entry waits for the next start, so a receiver that keeps
//!   failing (copying the file each time) is not asked without end;
//! - one that never connected (the app not yet up after a power cut that
//!   restarted it with sapflow) does not count, and is retried, up to every
//!   [`RETRY_MAX`], until the app comes back or the recording expires.
//!
//! After [`STOP_AFTER_FAILURES`] failures in a row a round ends, and the
//! entries not yet tried in it wait for the next round too.
//!
//! - A `finished` entry is sent as its live callback was, or would have
//!   been: the same state, reason, duration and, for a scoped recording,
//!   identity, with the sequence its recording reserved.
//! - An `open` entry, whose writer never finished, is sent `incomplete` with
//!   `server-interrupted` and the duration of the whole fragments in the
//!   file ([`sapflow_hls::fmp4::recorded_prefix`]). The file is never
//!   rewritten, truncated or copied: players stop at its partial last
//!   fragment, if it has one. A file with no whole fragment is not reported.
//!   A checkpoint can supply the gaps through a validated synced prefix.
//!   Any later whole fragments have an unknown source clock.
//! - An entry whose recording has gone, or is older than
//!   `SAPFLOW_RECORD_DELETE_AFTER`, is removed and not sent. One that cannot
//!   be read is left alone, with a warning, until expiry removes it.
//!
//! Recording files are written only by sapflow, in a directory only it can
//! write; they are still parsed as untrusted bytes, bounded, and a recording
//! is opened without following a symbolic link at its end.

use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use sapflow_core::{RecordingTracks, StreamPath};
use sapflow_hls::fmp4::{RecordedPrefix, recorded_prefix};
use tokio::time::Instant;

use crate::callback::{Callbacks, Delivery, completion_body};
use crate::recorder::{IncompleteReason, duration_ms, remember_gap};
use crate::recording_outbox::{Entry, Outbox, OutboxEntry, ReadError, RecordingGap};

/// The least time between two recovered callbacks.
pub const INTERVAL: Duration = Duration::from_secs(1);
/// Entries sent at one start, oldest first; the rest wait for the next.
pub const MAX_PER_START: usize = 4096;
/// Failed deliveries in a row after which a round ends.
pub const STOP_AFTER_FAILURES: usize = 3;
/// The wait before the first round that retries failed entries.
pub const RETRY_FIRST: Duration = Duration::from_secs(30);
/// The longest wait between retry rounds.
pub const RETRY_MAX: Duration = Duration::from_secs(600);
/// Retries of an entry in one run whose failure reached the app; then it
/// waits for the next start. Failures to connect do not count.
pub const RETRY_ROUNDS: usize = 3;

/// How fast recovery goes.
#[derive(Debug, Clone, Copy)]
pub struct Pacing {
    /// The least time between two recovered callbacks.
    pub interval: Duration,
    /// The wait before the first retry round, doubled each round.
    pub retry_first: Duration,
    /// The longest wait between retry rounds.
    pub retry_max: Duration,
}

impl Pacing {
    pub const PRODUCTION: Self = Self {
        interval: INTERVAL,
        retry_first: RETRY_FIRST,
        retry_max: RETRY_MAX,
    };
}

/// The outbox's entries at start, oldest first.
pub struct Pending {
    names: Vec<OsString>,
}

impl Pending {
    /// Lists the outbox. Call it before any listener starts. Blocks.
    pub fn list(outbox: &Outbox, limit: usize) -> Self {
        let names = match outbox.list(limit) {
            Ok((names, more)) => {
                if !names.is_empty() {
                    tracing::info!(
                        pending = names.len(),
                        more,
                        "recordings not reported before the last stop; reporting them"
                    );
                }
                if more > 0 {
                    tracing::warn!(
                        more,
                        "more unreported recordings than one start reports; the rest at the next start"
                    );
                }
                names
            }
            Err(error) => {
                tracing::error!(%error, "cannot list the recording outbox; no recording is recovered");
                Vec::new()
            }
        };
        Self { names }
    }

    pub fn len(&self) -> usize {
        self.names.len()
    }
}

/// What one start's recovery did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    pub delivered: usize,
    pub refused: usize,
    pub failed: usize,
    /// Entries removed unsent: the recording gone, expired or empty.
    pub dropped: usize,
    /// Entries left unsent: unreadable, or written by a newer sapflow in a
    /// format this one does not read.
    pub left: usize,
    /// Sends whose app could not be reached at all.
    pub unreachable: usize,
    /// Rounds that retried failed entries.
    pub retry_rounds: usize,
    /// Entries that still failed at the app after [`RETRY_ROUNDS`]
    /// retries, kept for the next start.
    pub deferred: usize,
    /// Whether a round ended after [`STOP_AFTER_FAILURES`] failures.
    pub stopped: bool,
}

enum Prepared {
    Send {
        path: StreamPath,
        body: Bytes,
        entry: Box<Entry>,
        interrupted: bool,
    },
    Drop {
        file: String,
        why: &'static str,
    },
    Leave {
        why: &'static str,
    },
}

/// Sends what `pending` owes, through `callbacks`, at most one every
/// `pacing.interval`, retrying failures in later rounds. Returns once every
/// entry has been delivered, refused, removed or left; a stop aborts it.
pub async fn run(
    outbox: Arc<Outbox>,
    pending: Pending,
    callbacks: Callbacks,
    max_age: Duration,
    pacing: Pacing,
) -> Summary {
    let mut summary = Summary::default();
    let mut round: std::collections::VecDeque<OsString> = pending.names.into();
    let mut backoff = pacing.retry_first;
    // Failures that reached the app, per entry, this run.
    let mut reached: std::collections::HashMap<OsString, usize> = Default::default();
    while !round.is_empty() {
        let mut failed = Vec::new();
        let mut failures = 0;
        while let Some(name) = round.pop_front() {
            match send_one(&outbox, &name, &callbacks, max_age, pacing.interval).await {
                Sent::Not(counted) => counted.count(&mut summary),
                Sent::Delivered => {
                    summary.delivered += 1;
                    failures = 0;
                }
                Sent::Refused => {
                    summary.refused += 1;
                    failures = 0;
                }
                sent @ (Sent::Failed | Sent::Unreachable) => {
                    if matches!(sent, Sent::Failed) {
                        summary.failed += 1;
                        let count = reached.entry(name.clone()).or_default();
                        *count += 1;
                        if *count > RETRY_ROUNDS {
                            summary.deferred += 1;
                            tracing::warn!(
                                failures = *count,
                                "recovered recording still not taken by the app; it waits for the next start"
                            );
                        } else {
                            failed.push(name);
                        }
                    } else {
                        summary.unreachable += 1;
                        failed.push(name);
                    }
                    failures += 1;
                    if failures >= STOP_AFTER_FAILURES && !round.is_empty() {
                        tracing::warn!(
                            failures,
                            waiting = round.len(),
                            "recovered recordings not delivered; the rest wait for the next round"
                        );
                        summary.stopped = true;
                        failed.extend(round.drain(..));
                    }
                }
            }
        }
        if failed.is_empty() {
            break;
        }
        tracing::warn!(
            entries = failed.len(),
            retry_in_secs = backoff.as_secs_f64(),
            "recovered recordings not delivered; retrying"
        );
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(pacing.retry_max);
        summary.retry_rounds += 1;
        round = failed.into();
    }
    if summary != Summary::default() {
        tracing::info!(
            delivered = summary.delivered,
            refused = summary.refused,
            failed_at_app = summary.failed,
            unreachable = summary.unreachable,
            removed = summary.dropped,
            left = summary.left,
            retry_rounds = summary.retry_rounds,
            deferred = summary.deferred,
            "recording recovery done"
        );
    }
    summary
}

enum Unsent {
    Dropped,
    Left,
}

impl Unsent {
    fn count(self, summary: &mut Summary) {
        match self {
            Self::Dropped => summary.dropped += 1,
            Self::Left => summary.left += 1,
        }
    }
}

enum Sent {
    Not(Unsent),
    Delivered,
    Refused,
    Failed,
    Unreachable,
}

/// Prepares and sends the entry `name`, then waits out what is left of
/// `interval` after a send.
async fn send_one(
    outbox: &Arc<Outbox>,
    name: &OsString,
    callbacks: &Callbacks,
    max_age: Duration,
    interval: Duration,
) -> Sent {
    let prepared = {
        let outbox = outbox.clone();
        let name = name.clone();
        tokio::task::spawn_blocking(move || prepare(&outbox, &name, max_age, SystemTime::now()))
            .await
    };
    let Ok(prepared) = prepared else {
        return Sent::Not(Unsent::Left);
    };
    let (path, body, entry, interrupted) = match prepared {
        Prepared::Leave { why } => {
            tracing::warn!(why, "recording outbox entry left unsent");
            return Sent::Not(Unsent::Left);
        }
        Prepared::Drop { file, why } => {
            tracing::info!(file, why, "recording outbox entry removed unsent");
            let outbox = outbox.clone();
            let _ = tokio::task::spawn_blocking(move || outbox.remove(&file)).await;
            return Sent::Not(Unsent::Dropped);
        }
        Prepared::Send {
            path,
            body,
            entry,
            interrupted,
        } => (path, body, *entry, interrupted),
    };
    let next = Instant::now() + interval;
    let file = entry.file.clone();
    if entry.written_by_newer() {
        tracing::info!(
            file,
            "recording outbox version 2 entry reported with the supported fields"
        );
    }
    let outcome =
        match callbacks.send_recovered(&path, body, OutboxEntry::new(outbox.clone(), entry)) {
            Some(done) => done.await.unwrap_or(Delivery::Failed),
            None => Delivery::Failed,
        };
    tracing::info!(file, interrupted, outcome = ?outcome, "recovered recording reported");
    tokio::time::sleep_until(next).await;
    match outcome {
        Delivery::Delivered => Sent::Delivered,
        Delivery::Refused => Sent::Refused,
        Delivery::Failed => Sent::Failed,
        Delivery::Unreachable => Sent::Unreachable,
    }
}

/// An older checkpoint remains useful when more whole fragments survived.
/// Check its exact boundary with the same bounded header scan. Never extend
/// a known source clock into the suffix, nor guess from a partial fragment.
fn interrupted_gaps(
    entry: &Entry,
    recording: &mut std::fs::File,
    meta: &std::fs::Metadata,
    prefix: RecordedPrefix,
) -> std::io::Result<Vec<RecordingGap>> {
    let Some(saved) = entry.timeline_checkpoint.as_deref() else {
        return Ok(Vec::new());
    };
    if saved.device != meta.dev()
        || saved.inode != meta.ino()
        || saved.bytes > prefix.bytes
        || saved.fragments > prefix.fragments
    {
        return Ok(Vec::new());
    }
    let covered = if saved.bytes == prefix.bytes {
        prefix
    } else {
        recorded_prefix(recording, saved.bytes, entry.audio_rate)?
    };
    if covered.bytes != saved.bytes
        || covered.fragments != saved.fragments
        || duration_ms(covered.media_end) != saved.duration_ms
    {
        return Ok(Vec::new());
    }
    let mut gaps = saved.recording_gaps.clone();
    if saved.duration_ms < duration_ms(prefix.media_end) {
        remember_gap(&mut gaps, RecordingGap::bounded(saved.duration_ms, None));
    }
    Ok(gaps)
}

fn prepare(
    outbox: &Outbox,
    name: &std::ffi::OsStr,
    max_age: Duration,
    now: SystemTime,
) -> Prepared {
    let (entry, _) = match outbox.read(name) {
        Ok(read) => read,
        Err(ReadError::Missing) => return Prepared::Leave { why: "gone" },
        Err(ReadError::Newer) => {
            return Prepared::Leave {
                why: "written by a newer sapflow",
            };
        }
        Err(_) => {
            return Prepared::Leave {
                why: "unreadable; expiry removes it",
            };
        }
    };
    let drop = |why| Prepared::Drop {
        file: entry.file.clone(),
        why,
    };
    let Some(path) = entry.stream_path() else {
        return Prepared::Leave {
            why: "unreadable; expiry removes it",
        };
    };
    let Some(tracks) = RecordingTracks::new(entry.has_video, entry.has_audio) else {
        return Prepared::Leave {
            why: "unreadable; expiry removes it",
        };
    };
    let mut recording = match outbox.open_recording(&entry.file) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return drop("recording gone");
        }
        Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {
            return drop("not a regular file");
        }
        Err(_) => {
            return Prepared::Leave {
                why: "recording cannot be opened",
            };
        }
    };
    let Ok(meta) = recording.metadata() else {
        return Prepared::Leave {
            why: "recording cannot be read",
        };
    };
    let expired = meta
        .modified()
        .ok()
        .and_then(|modified| now.duration_since(modified).ok())
        .is_some_and(|age| age > max_age);
    if expired {
        return drop("recording expired");
    }
    let interrupted = entry.finished.is_none();
    let recovered;
    let (complete, reason, duration, gaps) = match &entry.finished {
        Some(finished) => (
            finished.complete,
            finished.reason.clone(),
            finished.duration_ms,
            &finished.recording_gaps,
        ),
        None => {
            let prefix = match recorded_prefix(&mut recording, meta.len(), entry.audio_rate) {
                Ok(prefix) => prefix,
                Err(_) => {
                    return Prepared::Leave {
                        why: "recording cannot be read",
                    };
                }
            };
            if prefix.fragments == 0 {
                return drop("nothing decodable");
            }
            recovered = match interrupted_gaps(&entry, &mut recording, &meta, prefix) {
                Ok(gaps) => gaps,
                Err(_) => {
                    return Prepared::Leave {
                        why: "recording cannot be read",
                    };
                }
            };
            (
                false,
                Some(IncompleteReason::ServerInterrupted.as_str().to_owned()),
                duration_ms(prefix.media_end),
                &recovered,
            )
        }
    };
    let Some(body) = completion_body(
        &path,
        outbox.segment_path(&entry.file),
        duration as f64 / 1000.0,
        tracks,
        entry.scoped.as_ref(),
        complete,
        reason.as_deref(),
        gaps,
    ) else {
        return Prepared::Leave {
            why: "callback body refused",
        };
    };
    Prepared::Send {
        path,
        body,
        entry: Box::new(entry),
        interrupted,
    }
}
