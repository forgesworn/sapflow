//! MP4 recording per codec epoch. Scoped files include the callback
//! recording identity after their real Unix start second; legacy names remain.
//!
//! While it is written the file is the init segment followed by every LL-HLS
//! part, a valid fragmented MP4 whatever stops it. A browser must read all of
//! one before it can show a picture, so at the end the file is given the
//! index of an ordinary MP4 ([`sapflow_hls::recording_index`]), in place and
//! before anyone is told of it. Writes happen on their own task so a slow
//! disk never stalls ingest.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sapflow_core::memory::DEFAULT_RECORDING_INDEX_BYTES;
use sapflow_core::recording::{is_recording_name, recording_file, scoped_recording_file};
use sapflow_core::{RecordingTracks, StreamEvent, StreamPath};
#[cfg(test)]
use sapflow_hls::fmp4::init_segment_for_tracks;
use sapflow_hls::fmp4::{FileTimeBase, MAX_FILE_FRAGMENT_BYTES, rebase_part_for_file_timed};
use sapflow_hls::muxer::Part;
use sapflow_hls::recording_index::{IndexRefusal, RecordingIndex, RecordingTail};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

use crate::callback::Callbacks;
use crate::publish_observer::RecordingObservation;
use crate::recording_outbox::{
    Entry, Finished, MAX_RECORDING_GAPS, Outbox, OutboxEntry, RecordingGap, TimelineCheckpoint,
};
use crate::stream::Tracks;

/// Writes behind ingest by at most this many parts (about 50 s) before
/// recording gives up rather than buffer without bound.
const QUEUE: usize = 256;
/// Includes queued originals and active originals across every epoch and
/// connection generation of one path. File buffers are separate storage.
const RETAINED_PART_BYTES: usize = 64 * 1024 * 1024;
const GLOBAL_RETAINED_PART_BYTES: usize = 512 * 1024 * 1024;
/// A path's writers: the file being written, the one just ended and held
/// open for its late audio, and the one before it still finishing on disk.
/// At two, codec epochs that came faster than a file was synced left the
/// new epoch no writer more often; a disk slower than the epochs still runs
/// out, and the refused recording marks the next file.
const PATH_WRITERS: usize = 3;
const MAX_WRITERS: usize = 1024;
/// The sample tables of one recording, held in memory until the file ends.
/// All recordings also share a limit, which follows the memory limit. One that
/// passes either stays fragmented.
const INDEX_BYTES: usize = 32 * 1024 * 1024;
/// What a recording takes of the shared limit at a time.
const INDEX_STEP: usize = 64 * 1024;

/// Shared by the App, factories and draining writers. These limits count
/// retained part lengths, not allocations, cache storage or total process RSS.
pub struct RecordingLimits {
    bytes: Arc<Semaphore>,
    /// In steps of `INDEX_STEP`.
    index: Arc<Semaphore>,
    writers: Arc<Semaphore>,
    paths: Mutex<HashMap<String, Weak<PathLimits>>>,
    path_bytes: usize,
    path_writers: usize,
    /// All of `writers`: every permit is back once every writer has ended.
    writer_capacity: usize,
    #[cfg(test)]
    test_files: Mutex<Option<Arc<tests::GatedFiles>>>,
}

impl RecordingLimits {
    pub fn new(max_publishers: usize) -> Self {
        // SRT admits N publishers and RTMP admits up to 4N connections. Allow
        // one draining predecessor each, with an absolute file/task ceiling.
        let writers = max_publishers.saturating_mul(10).clamp(1, MAX_WRITERS);
        Self::with_capacities(
            GLOBAL_RETAINED_PART_BYTES,
            RETAINED_PART_BYTES,
            writers,
            PATH_WRITERS,
        )
    }

    /// `bytes` for the sample tables of all recordings together.
    pub fn with_index_bytes(mut self, bytes: u64) -> Self {
        self.index = Self::index_share(bytes);
        self
    }

    fn index_share(bytes: u64) -> Arc<Semaphore> {
        let steps = usize::try_from(bytes / INDEX_STEP as u64).unwrap_or(usize::MAX);
        Arc::new(Semaphore::new(steps.min(Semaphore::MAX_PERMITS)))
    }

    /// Default limits but `path_bytes` for each path's retained parts, for
    /// tests that need a recording's first part refused.
    #[cfg(test)]
    pub(crate) fn with_path_bytes(max_publishers: usize, path_bytes: usize) -> Self {
        let writers = max_publishers.saturating_mul(10).clamp(1, MAX_WRITERS);
        Self::with_capacities(
            GLOBAL_RETAINED_PART_BYTES,
            path_bytes,
            writers,
            PATH_WRITERS,
        )
    }

    /// Default limits but `path_writers` for each path, for tests that need
    /// a recording refused a writer.
    #[cfg(test)]
    pub(crate) fn with_path_writers(max_publishers: usize, path_writers: usize) -> Self {
        let writers = max_publishers.saturating_mul(10).clamp(1, MAX_WRITERS);
        Self::with_capacities(
            GLOBAL_RETAINED_PART_BYTES,
            RETAINED_PART_BYTES,
            writers,
            path_writers,
        )
    }

    /// How many of `path`'s writers are taken, by recordings and by files
    /// still finishing. Only meaningful while the path has a live factory.
    #[cfg(test)]
    pub(crate) fn path_writers_in_use(&self, path: &StreamPath) -> usize {
        self.path_writers - self.path(path).writers.available_permits()
    }

    /// Default limits whose recording files never finish writing, for tests
    /// of what waits on writers.
    #[cfg(test)]
    pub(crate) fn with_stalled_files(max_publishers: usize) -> Self {
        let limits = Self::new(max_publishers);
        *limits
            .test_files
            .lock()
            .unwrap_or_else(|error| error.into_inner()) =
            Some(Arc::new(tests::GatedFiles::default()));
        limits
    }

    /// Waits until every recording writer has ended: its file synced and its
    /// `recordSegmentComplete` queued, or the recording failed. A writer
    /// returns its permit only after both.
    pub async fn writers_finished(&self) {
        let capacity = u32::try_from(self.writer_capacity).unwrap_or(u32::MAX);
        let _all = self.writers.acquire_many(capacity).await;
    }

    /// How many recording writers have not ended yet.
    pub fn writers_running(&self) -> usize {
        self.writer_capacity
            .saturating_sub(self.writers.available_permits())
    }

    fn with_capacities(
        bytes: usize,
        path_bytes: usize,
        writers: usize,
        path_writers: usize,
    ) -> Self {
        let writers = writers.min(Semaphore::MAX_PERMITS);
        Self {
            // The ceiling remains valid when Semaphore's representable count
            // is smaller, notably for a 512 MiB byte count on 32-bit targets.
            bytes: Arc::new(Semaphore::new(bytes.min(Semaphore::MAX_PERMITS))),
            index: Self::index_share(DEFAULT_RECORDING_INDEX_BYTES),
            writers: Arc::new(Semaphore::new(writers)),
            paths: Mutex::new(HashMap::new()),
            path_bytes: path_bytes.min(Semaphore::MAX_PERMITS),
            path_writers: path_writers.min(Semaphore::MAX_PERMITS),
            writer_capacity: writers,
            #[cfg(test)]
            test_files: Mutex::new(None),
        }
    }

    fn path(&self, path: &StreamPath) -> Arc<PathLimits> {
        let canonical = path.as_path();
        let mut paths = self.paths.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(limits) = paths.get(canonical.as_str()).and_then(Weak::upgrade) {
            return limits;
        }
        // A succession of distinct, completed paths must not leave an
        // ever-growing index. Only live factories/writers keep a path alive.
        paths.retain(|_, limits| limits.strong_count() != 0);
        let limits = Arc::new(PathLimits {
            bytes: Arc::new(Semaphore::new(self.path_bytes)),
            writers: Arc::new(Semaphore::new(self.path_writers)),
        });
        paths.insert(canonical, Arc::downgrade(&limits));
        limits
    }
}

struct PathLimits {
    bytes: Arc<Semaphore>,
    writers: Arc<Semaphore>,
}

struct WriterReservation {
    _global: OwnedSemaphorePermit,
    _path: OwnedSemaphorePermit,
    // Keep the Weak index upgradeable until the old writer has dropped its
    // file and queue, even after the original factory/connection disappears.
    _limits: Arc<PathLimits>,
}

impl WriterReservation {
    fn acquire(global: &RecordingLimits, path: &Arc<PathLimits>) -> Option<Self> {
        let local = path.writers.clone().try_acquire_owned().ok()?;
        let global = global.writers.clone().try_acquire_owned().ok()?;
        Some(Self {
            _global: global,
            _path: local,
            _limits: path.clone(),
        })
    }
}

/// Why a recording no longer describes the whole show. The first reason is
/// kept: later ones follow from the same gap or add nothing a reader needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IncompleteReason {
    /// The SRT receiver dropped packets it could not recover.
    TransportDrop = 1,
    /// The SRT connection timed out rather than being closed by the publisher.
    TransportTimeout,
    /// Received SRT media did not fit the bounded ingest queue.
    IngestQueueFull,
    /// The RTMP wire parser rejected the connection.
    Protocol,
    /// The publisher exceeded the bitrate cap.
    OverRate,
    /// A scoped publication delivered media more than a second late.
    StaleMedia,
    /// The SRT listener stopped while the publisher was connected.
    ListenerStopped,
    /// Ingest discarded transport or PES packets during the stream.
    IngestDiscard,
    /// Ingest rejected the stream.
    IngestError,
    /// Ingest reported missing media during the stream.
    MediaLoss,
    /// Ingest found truncated or rejected media when the publisher's input ended.
    EndOfInput,
    /// The recording writer fell too far behind.
    WriterBehind,
    /// The recordings disk ran low.
    DiskLow,
    /// A codec epoch before this file was served but could not be recorded
    /// (it began and ended inside one ingest batch, or its recording's first
    /// part was refused a writer or byte budget).
    EpochUnrecorded,
    /// The encoder changed its codec configuration too often: codec epochs
    /// after this file, or before it, were served but not recorded
    /// (`SAPFLOW_RECORDING_ROLL_*`).
    EpochRate,
    /// sapflow was stopped (SIGTERM or ctrl-c) while the publisher was live.
    ServerStopped,
    /// sapflow ended before this file was finished (SIGKILL, OOM kill, a
    /// crash, a power cut, or a stop whose deadline passed first): reported
    /// at the next start with what of the file can be decoded. Only
    /// recovery ([`crate::recording_recovery`]) uses it.
    ServerInterrupted,
}

impl IncompleteReason {
    const ALL: [Self; 17] = [
        Self::TransportDrop,
        Self::TransportTimeout,
        Self::IngestQueueFull,
        Self::Protocol,
        Self::OverRate,
        Self::StaleMedia,
        Self::ListenerStopped,
        Self::IngestDiscard,
        Self::IngestError,
        Self::MediaLoss,
        Self::EndOfInput,
        Self::WriterBehind,
        Self::DiskLow,
        Self::EpochUnrecorded,
        Self::EpochRate,
        Self::ServerStopped,
        Self::ServerInterrupted,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::TransportDrop => "srt-unrecovered-loss",
            Self::TransportTimeout => "srt-timeout",
            Self::IngestQueueFull => "srt-ingest-queue-full",
            Self::Protocol => "rtmp-protocol-error",
            Self::OverRate => "over-bitrate",
            Self::StaleMedia => "stale-media",
            Self::ListenerStopped => "srt-listener-stopped",
            Self::IngestDiscard => "ingest-discarded-packets",
            Self::IngestError => "ingest-error",
            Self::MediaLoss => "media-loss",
            Self::EndOfInput => "end-of-input-loss",
            Self::WriterBehind => "writer-behind",
            Self::DiskLow => "disk-low",
            Self::EpochUnrecorded => "epoch-unrecorded",
            Self::EpochRate => "epoch-rate",
            Self::ServerStopped => "server-stopped",
            Self::ServerInterrupted => "server-interrupted",
        }
    }

    /// The reason whose [`as_str`](Self::as_str) is `name`.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|reason| reason.as_str() == name)
    }

    fn from_code(code: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|reason| *reason as u8 == code)
    }
}

#[derive(Default)]
pub(crate) struct RecordingStatus {
    state: AtomicU8,
    /// The first [`IncompleteReason`] as its code; zero while complete.
    reason: AtomicU8,
}

impl RecordingStatus {
    const INCOMPLETE: u8 = 1;
    const FATAL: u8 = 2;
    const COMMITTED: u8 = 4;

    fn mark(&self, flag: u8) -> bool {
        self.state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                (state & Self::COMMITTED == 0).then_some(state | flag)
            })
            .is_ok()
    }

    fn mark_incomplete(&self, reason: IncompleteReason) -> bool {
        let accepted = self.mark(Self::INCOMPLETE);
        if accepted {
            let _ =
                self.reason
                    .compare_exchange(0, reason as u8, Ordering::AcqRel, Ordering::Acquire);
        }
        accepted
    }

    /// The first reason this recording was marked incomplete.
    pub(crate) fn reason(&self) -> Option<IncompleteReason> {
        IncompleteReason::from_code(self.reason.load(Ordering::Acquire))
    }

    fn mark_fatal(&self) -> bool {
        self.mark(Self::FATAL)
    }

    fn is_fatal(&self) -> bool {
        self.state.load(Ordering::Acquire) & Self::FATAL != 0
    }

    fn accepts_input(&self) -> bool {
        self.state.load(Ordering::Acquire) & (Self::FATAL | Self::COMMITTED) == 0
    }

    /// The writer claims publication only after sync. This same CAS freezes
    /// incomplete/fatal input decisions, including when it closed the receiver
    /// itself (for example low disk) while the producer still has a sender.
    fn try_commit(&self) -> Option<bool> {
        self.state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                (state & (Self::FATAL | Self::COMMITTED) == 0).then_some(state | Self::COMMITTED)
            })
            .ok()
            .map(|state| state & Self::INCOMPLETE == 0)
    }
}

struct PartBudget {
    bytes: Arc<Semaphore>,
    global_bytes: Option<Arc<Semaphore>>,
    fragment_limit: usize,
}

impl PartBudget {
    #[cfg(test)]
    fn new(retained_bytes: usize, fragment_limit: usize) -> Self {
        Self {
            bytes: Arc::new(Semaphore::new(retained_bytes)),
            global_bytes: None,
            fragment_limit,
        }
    }

    fn retain(&self, part: Arc<Part>) -> Result<RetainedPart, PartRefusal> {
        if part.data.len() > self.fragment_limit {
            return Err(PartRefusal::Oversized);
        }
        let bytes = u32::try_from(part.data.len()).map_err(|_| PartRefusal::Oversized)?;
        let permit = self
            .bytes
            .clone()
            .try_acquire_many_owned(bytes)
            .map_err(|_| PartRefusal::Full)?;
        let global = self
            .global_bytes
            .as_ref()
            .map(|pool| pool.clone().try_acquire_many_owned(bytes))
            .transpose()
            .map_err(|_| PartRefusal::Full)?;
        Ok(RetainedPart {
            part,
            _bytes: permit,
            _global_bytes: global,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PartRefusal {
    Oversized,
    Full,
}

struct RetainedPart {
    // Fields drop in declaration order, returning credit after the original.
    part: Arc<Part>,
    _bytes: OwnedSemaphorePermit,
    _global_bytes: Option<OwnedSemaphorePermit>,
}

struct WritingPart {
    // Drop the rebased copy, then the original, then its byte reservation.
    output: bytes::Bytes,
    _retained: RetainedPart,
}

enum Msg {
    Init(Tracks),
    Part(RetainedPart),
}

/// Cold construction policy for the currently accepted connection. Keeping it
/// on the session lets terminal-only codec changes start the right scoped
/// recording without retaining an App or any elementary media.
pub struct RecorderFactory {
    dir: PathBuf,
    path: StreamPath,
    callbacks: Callbacks,
    min_free: u64,
    runtime: tokio::runtime::Handle,
    limits: Arc<RecordingLimits>,
    path_limits: Arc<PathLimits>,
}

impl RecorderFactory {
    pub fn new(
        dir: &Path,
        path: &StreamPath,
        callbacks: Callbacks,
        min_free: u64,
        limits: Arc<RecordingLimits>,
    ) -> Self {
        let path_limits = limits.path(path);
        Self {
            dir: dir.to_owned(),
            path: path.clone(),
            callbacks,
            min_free,
            runtime: tokio::runtime::Handle::current(),
            limits,
            path_limits,
        }
    }

    pub fn start(&self) -> Recorder {
        Recorder::from_plan(WriterPlan {
            runtime: self.runtime.clone(),
            dir: self.dir.clone(),
            path: self.path.clone(),
            callbacks: self.callbacks.clone(),
            min_free: self.min_free,
            limits: self.limits.clone(),
            path_limits: self.path_limits.clone(),
        })
    }
}

/// No task, file or elementary media exists until the first part is admitted.
struct WriterPlan {
    runtime: tokio::runtime::Handle,
    dir: PathBuf,
    path: StreamPath,
    callbacks: Callbacks,
    min_free: u64,
    limits: Arc<RecordingLimits>,
    path_limits: Arc<PathLimits>,
}

impl WriterPlan {
    fn spawn(
        self,
        rx: mpsc::Receiver<Msg>,
        observation: Option<RecordingObservation>,
        status: Arc<RecordingStatus>,
        reservation: WriterReservation,
    ) {
        // Terminal connection Drop can run outside an ambient Tokio context.
        // Keep using the originating runtime and hold the reservation until
        // run has dropped its queue, file and file buffer after finalisation.
        #[cfg(test)]
        let test_files = self
            .limits
            .test_files
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        #[cfg(test)]
        let task_files = test_files.clone();
        let runtime = self.runtime;
        let _task = runtime.spawn(async move {
            // The writer quiesces and drops its file before returning this
            // reservation. Production does not expose a per-writer abort;
            // runtime shutdown can still detach Tokio's blocking file work.
            let writer_guard = reservation;
            RecordingWriter {
                dir: self.dir,
                path: self.path,
                callbacks: self.callbacks,
                min_free: self.min_free,
                observation,
                status,
                index: self.limits.index.clone(),
                #[cfg(test)]
                test_files: test_files.clone(),
            }
            .run(rx)
            .await;
            drop(writer_guard);
            #[cfg(test)]
            if let Some(files) = test_files {
                files.writer_finished();
            }
        });
        #[cfg(test)]
        if let Some(files) = task_files {
            files.track(_task.abort_handle());
        }
    }
}

pub struct Recorder {
    tx: Option<mpsc::Sender<Msg>>,
    pending: Option<WriterPlan>,
    started: bool,
    initialization_id: Option<u64>,
    last_part: Option<u64>,
    observation: Option<RecordingObservation>,
    status: Arc<RecordingStatus>,
    budget: PartBudget,
    path: StreamPath,
}

impl Recorder {
    #[cfg(test)]
    pub fn start(dir: &Path, path: &StreamPath, callbacks: Callbacks, min_free: u64) -> Self {
        RecorderFactory::new(
            dir,
            path,
            callbacks,
            min_free,
            Arc::new(RecordingLimits::new(1)),
        )
        .start()
    }

    #[cfg(test)]
    fn start_on_with_budget(
        runtime: &tokio::runtime::Handle,
        dir: &Path,
        path: &StreamPath,
        callbacks: Callbacks,
        min_free: u64,
        budget: PartBudget,
    ) -> Self {
        let limits = Arc::new(RecordingLimits::new(1));
        let path_limits = limits.path(path);
        let mut recorder = Self::from_plan(WriterPlan {
            runtime: runtime.clone(),
            dir: dir.to_owned(),
            path: path.clone(),
            callbacks,
            min_free,
            limits,
            path_limits,
        });
        recorder.budget = budget;
        recorder
    }

    fn from_plan(mut plan: WriterPlan) -> Self {
        let budget = PartBudget {
            bytes: plan.path_limits.bytes.clone(),
            global_bytes: Some(plan.limits.bytes.clone()),
            fragment_limit: MAX_FILE_FRAGMENT_BYTES,
        };
        let status = Arc::new(RecordingStatus::default());
        let Ok((callbacks, observation)) = plan.callbacks.for_recording() else {
            return Self {
                tx: None,
                pending: None,
                started: false,
                initialization_id: None,
                last_part: None,
                observation: None,
                status,
                budget,
                path: plan.path,
            };
        };
        plan.callbacks = callbacks;
        Self {
            tx: None,
            path: plan.path.clone(),
            pending: Some(plan),
            started: false,
            initialization_id: None,
            last_part: None,
            observation,
            status,
            budget,
        }
    }

    pub fn last_part(&self) -> Option<u64> {
        self.last_part
    }

    /// Whether this recording stopped before it had a file: its first part
    /// was refused (no free writer, or the byte budget full), so nothing of
    /// its epoch is recorded and no callback will say so.
    pub fn refused_start(&self) -> bool {
        !self.started && self.status.is_fatal()
    }

    /// Whether another sealed part can attempt admission. An incomplete file
    /// can keep recording; a full queue is decided by feed, never silently skipped.
    pub fn is_accepting(&self) -> bool {
        self.status.accepts_input()
            && (self.pending.is_some()
                || self.tx.as_ref().is_some_and(|sender| !sender.is_closed()))
    }

    /// Preserve and sync the accepted prefix, but never describe it as a
    /// complete recording after a definite upstream media gap.
    pub fn mark_incomplete(&self, reason: IncompleteReason) {
        let first = self.status.reason().is_none();
        if !self.status.mark_incomplete(reason) {
            return;
        }
        // A rejected connection before its first Init creates no recording.
        if !self.started {
            return;
        }
        // A reason stored before the first Init is not logged here; the
        // "recording finished" line always carries it.
        if first {
            tracing::warn!(
                path = %self.path.as_path(),
                reason = reason.as_str(),
                "recording marked incomplete"
            );
        }
        if let Some(observation) = &self.observation {
            observation.incomplete();
        }
    }

    #[cfg(test)]
    pub(crate) fn status(&self) -> Arc<RecordingStatus> {
        self.status.clone()
    }

    /// Queues the init segment (once) and new parts.
    pub fn feed(&mut self, tracks: Tracks, parts: Vec<Arc<Part>>) {
        if !self.status.accepts_input() {
            self.tx = None;
            self.pending = None;
            return;
        }
        let mut parts = parts.into_iter();
        let Some(first) = parts.next() else {
            return;
        };
        let mut first = Some(first);
        if let Some(plan) = self.pending.take() {
            // Retain before Init/spawn. Refusing the first part must not
            // create an empty file or claim a synced incomplete recording.
            let retained = match self.budget.retain(first.take().expect("first part")) {
                Ok(retained) => retained,
                Err(_) => {
                    self.stop_accepting(true);
                    return;
                }
            };
            let Some(reservation) = WriterReservation::acquire(&plan.limits, &plan.path_limits)
            else {
                self.stop_accepting(true);
                return;
            };
            let id = retained.part.id;
            self.initialization_id = Some(retained.part.initialization.id);
            let (tx, rx) = mpsc::channel(QUEUE);
            if tx.try_send(Msg::Init(tracks.clone())).is_err()
                || tx.try_send(Msg::Part(retained)).is_err()
            {
                self.stop_accepting(true);
                return;
            }
            self.started = true;
            self.last_part = Some(id);
            self.tx = Some(tx);
            plan.spawn(
                rx,
                self.observation.clone(),
                self.status.clone(),
                reservation,
            );
        }
        let Some(tx) = &self.tx else { return };
        let mut ok = true;
        if !self.started {
            self.started = true;
            self.initialization_id = first.as_ref().map(|part| part.initialization.id);
            ok = tx.try_send(Msg::Init(tracks)).is_ok();
        }
        for p in first.into_iter().chain(parts) {
            // Ingest can seal a changed epoch and then fail later in the
            // same batch, before its restart update reaches Publication.
            // Never append that codec's samples under this file's old init.
            if self.initialization_id != Some(p.initialization.id) {
                ok = false;
                break;
            }
            let id = p.id;
            let retained = match self.budget.retain(p) {
                Ok(retained) => retained,
                Err(PartRefusal::Oversized) => {
                    // A separate flag cannot be refused by a full/closed queue.
                    // Preserve the writer's fatal/no-callback size semantics.
                    if self.status.mark_fatal()
                        && let Some(observation) = &self.observation
                    {
                        observation.failed();
                    }
                    ok = false;
                    break;
                }
                Err(PartRefusal::Full) => {
                    ok = false;
                    break;
                }
            };
            if !ok {
                break;
            }
            ok = tx.try_send(Msg::Part(retained)).is_ok();
            if ok {
                self.last_part = Some(id);
            }
        }
        if !ok {
            self.stop_accepting(false);
        }
    }

    fn stop_accepting(&mut self, fatal: bool) {
        if fatal {
            if self.status.mark_fatal()
                && let Some(observation) = &self.observation
            {
                observation.failed();
            }
        } else {
            self.mark_incomplete(IncompleteReason::WriterBehind);
        }
        tracing::error!("recording cannot accept another part; stopping this recording");
        self.tx = None;
        self.pending = None;
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // Channel closure requests finalisation; it never reports success.
        self.tx = None;
        if let Some(observation) = &self.observation {
            observation.finalising();
        }
    }
}

/// One recording's sample tables, counted against what all of them share.
struct BoundedIndex {
    tables: RecordingIndex,
    shared: Arc<Semaphore>,
    held: Option<OwnedSemaphorePermit>,
}

impl BoundedIndex {
    fn new(header_len: usize, audio_rate: Option<u32>, shared: Arc<Semaphore>) -> Self {
        Self {
            tables: RecordingIndex::new(header_len, audio_rate, INDEX_BYTES),
            shared,
            held: None,
        }
    }

    /// Takes in one fragment, as it was written. Past a limit the index is
    /// given up and the recording goes on.
    fn add(&mut self, fragment: &[u8]) {
        self.tables.add(fragment);
        let needed = self.tables.bytes().div_ceil(INDEX_STEP);
        let held = self
            .held
            .as_ref()
            .map_or(0, OwnedSemaphorePermit::num_permits);
        if needed > held {
            let more = u32::try_from(needed - held)
                .ok()
                .and_then(|more| self.shared.clone().try_acquire_many_owned(more).ok());
            match more {
                None => self.tables.refuse(IndexRefusal::TooLarge),
                Some(more) => match &mut self.held {
                    Some(held) => held.merge(more),
                    None => self.held = Some(more),
                },
            }
        }
        if self.tables.bytes() == 0 {
            self.held = None;
        }
    }

    /// The index for a file whose final header is `header`.
    fn finish(self, header: &[u8]) -> Result<HeldIndex, IndexRefusal> {
        Ok(HeldIndex {
            tail: self.tables.finish(header)?,
            _held: self.held,
        })
    }
}

/// An index ready to write, with its share of the limit until it is.
struct HeldIndex {
    tail: RecordingTail,
    _held: Option<OwnedSemaphorePermit>,
}

async fn write_part(
    file: &mut (impl tokio::io::AsyncWrite + Unpin),
    retained: RetainedPart,
    audio_rate: Option<u32>,
    origin: &mut Option<FileTimeBase>,
    index: &mut BoundedIndex,
) -> std::io::Result<Duration> {
    let (output, end) = rebase_part_for_file_timed(&retained.part.data, audio_rate, origin)
        .map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid recording part")
        })?;
    let part = WritingPart {
        output,
        _retained: retained,
    };
    file.write_all(&part.output).await?;
    index.add(&part.output);
    drop(part);
    // Where its media ends in the file, from its own timestamps: a run
    // that ended with its media may leave its last part's span (set when
    // the part was sealed and already shared) past that.
    Ok(end)
}

struct WriteReceipt {
    observation: Option<RecordingObservation>,
    completed: bool,
}
impl Drop for WriteReceipt {
    fn drop(&mut self) {
        if !self.completed
            && let Some(observation) = &self.observation
        {
            observation.failed();
        }
    }
}

/// Publishes a synced file's completion, once the file has its index if it
/// is to have one: from the callback on it never changes. With an outbox
/// entry, the body is decided first, with the sequence the recording
/// reserved: a refused body owes nothing later, so the entry is removed
/// before anything else; only a body that will be sent has its outcome
/// written into the entry, before the file is indexed and the body queued.
/// A stop in between is reported from that entry at the next start.
async fn publish_recording(
    file: &mut impl RecordingFile,
    written: Written,
    callbacks: &Callbacks,
    path: &StreamPath,
    file_path: &Path,
    entry: Option<OutboxEntry>,
) {
    let Written {
        mut receipt,
        complete,
        reason,
        duration,
        tracks,
        gaps,
        index,
    } = written;
    if let Some(observation) = &receipt.observation {
        observation.decided(complete);
    }
    let reason = reason.map(IncompleteReason::as_str);
    tracing::info!(
        file = %file_path.display(),
        secs = duration.as_secs_f64(),
        complete,
        reason,
        "recording finished"
    );
    // Both integrations must distinguish a finalised file from a synced prefix.
    let event = StreamEvent::RecordSegmentComplete {
        segment_path: file_path.display().to_string(),
        duration_secs: duration_ms(duration) as f64 / 1000.0,
        recording_tracks: tracks,
    };
    let completion = match entry {
        None => Completion::Unstored,
        Some(mut entry) => match callbacks.recording_body(
            path,
            &event,
            complete,
            reason,
            entry.reserved_sequence(),
            &gaps,
        ) {
            None => {
                entry.remove().await;
                Completion::Refused
            }
            Some(body) => {
                let durable = entry
                    .finish(Finished {
                        complete,
                        reason: if complete {
                            None
                        } else {
                            reason.map(str::to_owned)
                        },
                        duration_ms: duration_ms(duration),
                        recording_gaps: gaps.clone(),
                    })
                    .await;
                Completion::Stored {
                    body,
                    entry: Box::new(entry),
                    durable,
                }
            }
        },
    };
    // The next start measures a file by its fragments if its entry still
    // says `open`, so unless that is ruled out the file must keep them.
    let may_index = !matches!(completion, Completion::Stored { durable: false, .. });
    index_recording(file, index, may_index, file_path).await;
    if let Some(observation) = &receipt.observation {
        if complete {
            observation.finalised();
        } else {
            observation.synced_incomplete();
        }
    }
    receipt.completed = true;
    match completion {
        Completion::Unstored => callbacks.send_recording(path, event, complete, reason, &gaps),
        Completion::Refused => {}
        Completion::Stored { body, entry, .. } => callbacks.enqueue_recording(path, body, *entry),
    }
}

/// How a recording's completion will be sent.
enum Completion {
    /// It has no outbox entry.
    Unstored,
    /// Not at all: its body was refused.
    Refused,
    /// With its entry, whose outcome is `durable` or may still be `open`.
    Stored {
        body: bytes::Bytes,
        entry: Box<OutboxEntry>,
        durable: bool,
    },
}

/// Gives a synced recording its index, or says in the log why it keeps its
/// fragments. It plays either way.
async fn index_recording(
    file: &mut impl RecordingFile,
    index: Result<HeldIndex, IndexRefusal>,
    may_index: bool,
    file_path: &Path,
) {
    let refused = match index {
        Ok(index) if may_index => {
            match write_index(file, &index.tail).await {
                Ok(()) => tracing::info!(
                    file = %file_path.display(),
                    bytes = index.tail.append.len(),
                    "recording indexed"
                ),
                Err(error) => tracing::error!(
                    file = %file_path.display(),
                    %error,
                    "recording index write failed; a replay may start slowly"
                ),
            }
            return;
        }
        Ok(_) => "outbox",
        Err(refusal) => refusal.as_str(),
    };
    tracing::warn!(
        file = %file_path.display(),
        reason = refused,
        "recording not indexed; its replay starts slowly"
    );
}

/// Makes a synced fragmented recording an ordinary MP4, in place. The index
/// goes after the last fragment in a box that players skip, and is synced;
/// then one write of 16 bytes over the old header makes it the header and
/// everything before it media. Stopped anywhere, the file still plays.
async fn write_index(file: &mut impl RecordingFile, tail: &RecordingTail) -> std::io::Result<()> {
    if file.seek(std::io::SeekFrom::End(0)).await? != tail.end {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "recording is not the length that was written",
        ));
    }
    if let Err(error) = append_index(file, tail).await {
        // Nothing refers to what was appended.
        if let Err(error) = file.truncate_recording(tail.end).await {
            tracing::warn!(%error, "part of an index is left after a recording");
        }
        return Err(error);
    }
    // From here the file may have either header, and both need all of it.
    file.write_all(&tail.switch).await?;
    file.flush().await?;
    file.sync_recording().await
}

/// Everything that can fail while the file is still the one that was synced.
async fn append_index(file: &mut impl RecordingFile, tail: &RecordingTail) -> std::io::Result<()> {
    file.write_all(&tail.append).await?;
    file.flush().await?;
    file.sync_recording().await?;
    file.seek(std::io::SeekFrom::Start(tail.switch_at)).await?;
    Ok(())
}

/// What the writer decided to publish: a synced file.
struct Written {
    receipt: WriteReceipt,
    complete: bool,
    reason: Option<IncompleteReason>,
    duration: Duration,
    tracks: RecordingTracks,
    gaps: Vec<RecordingGap>,
    index: Result<HeldIndex, IndexRefusal>,
}

pub(crate) fn remember_gap(gaps: &mut Vec<RecordingGap>, mut gap: RecordingGap) {
    if gaps.last().is_some_and(|last| last.at_ms >= gap.at_ms) {
        gaps.retain(|last| last.at_ms < gap.at_ms);
        gap.skipped_ms = None;
    }
    // An unknown marker before the first omitted boundary prevents a
    // downstream reader from treating an untracked suffix as continuous.
    if gaps.len() == MAX_RECORDING_GAPS {
        if let Some(last) = gaps.last_mut() {
            last.skipped_ms = None;
        }
        return;
    }
    gaps.push(gap);
}

/// A callback's duration, in whole milliseconds as `segmentDuration` gives
/// it.
pub(crate) fn duration_ms(duration: Duration) -> u64 {
    (duration.as_secs_f64() * 1000.0).round() as u64
}

/// Never sync on every part, even under repeated loss or a failing outbox.
/// After the first cut, refresh coverage periodically so an interruption
/// need only leave the most recent media without a known timeline.
#[derive(Default)]
struct CheckpointPacing {
    last_attempt: Option<Instant>,
    dirty: bool,
}

impl CheckpointPacing {
    fn due(&mut self, now: Instant) -> bool {
        let interval = Duration::from_secs(if self.dirty { 2 } else { 30 });
        if self
            .last_attempt
            .is_some_and(|last| now.duration_since(last) < interval)
        {
            return false;
        }
        self.last_attempt = Some(now);
        true
    }
}

trait RecordingFile: tokio::io::AsyncWrite + tokio::io::AsyncSeek + Unpin + Send {
    fn recording_metadata(
        &mut self,
    ) -> impl std::future::Future<Output = std::io::Result<std::fs::Metadata>> + Send {
        // In-memory test writers have no recoverable file.
        std::future::ready(Err(std::io::ErrorKind::Unsupported.into()))
    }
    fn sync_recording(&mut self) -> impl std::future::Future<Output = std::io::Result<()>> + Send;
    /// Cuts the file back to `len` bytes, and syncs it.
    fn truncate_recording(
        &mut self,
        len: u64,
    ) -> impl std::future::Future<Output = std::io::Result<()>> + Send;
}
impl RecordingFile for tokio::fs::File {
    fn recording_metadata(
        &mut self,
    ) -> impl std::future::Future<Output = std::io::Result<std::fs::Metadata>> + Send {
        self.metadata()
    }
    fn sync_recording(&mut self) -> impl std::future::Future<Output = std::io::Result<()>> + Send {
        self.sync_all()
    }
    async fn truncate_recording(&mut self, len: u64) -> std::io::Result<()> {
        self.set_len(len).await?;
        self.sync_all().await
    }
}

/// A failed media write or sync is fatal, as at finalisation. An outbox
/// failure only costs coverage and leaves the previous checkpoint in place.
/// Await the atomic replacement before continuing so it can never overtake
/// a final entry or a callback acknowledgement.
async fn checkpoint_timeline(
    file: &mut impl RecordingFile,
    entry: &OutboxEntry,
    fragments: u64,
    duration_ms: u64,
    gaps: &[RecordingGap],
) -> std::io::Result<bool> {
    file.flush().await?;
    file.sync_recording().await?;
    let Ok(meta) = file.recording_metadata().await else {
        tracing::warn!("recording metadata unavailable; timeline checkpoint deferred");
        return Ok(false);
    };
    Ok(entry
        .checkpoint(TimelineCheckpoint {
            device: meta.dev(),
            inode: meta.ino(),
            bytes: meta.len(),
            fragments,
            duration_ms,
            recording_gaps: gaps.to_vec(),
        })
        .await)
}

async fn finalise_file(
    file: &mut impl RecordingFile,
    initial_len: usize,
    final_init: &[u8],
) -> std::io::Result<()> {
    if final_init.len() != initial_len {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "recording header size changed",
        ));
    }
    file.seek(std::io::SeekFrom::Start(0)).await?;
    file.write_all(final_init).await?;
    file.flush().await?;
    file.sync_recording().await
}

/// Whether the recordings disk has at least `min_free` bytes available.
async fn space_ok(dir: &Path, min_free: u64) -> bool {
    if min_free == 0 {
        return true;
    }
    let dir = dir.to_owned();
    match tokio::task::spawn_blocking(move || fs4::available_space(&dir)).await {
        Ok(Ok(free)) => free >= min_free,
        // A configured free-space floor cannot be established on an error.
        _ => false,
    }
}

#[cfg(test)]
async fn write(
    dir: PathBuf,
    path: StreamPath,
    rx: mpsc::Receiver<Msg>,
    callbacks: Callbacks,
    min_free: u64,
    observation: Option<RecordingObservation>,
    status: Arc<RecordingStatus>,
) {
    RecordingWriter {
        dir,
        path,
        callbacks,
        min_free,
        observation,
        status,
        index: RecordingLimits::new(1).index,
        test_files: None,
    }
    .run(rx)
    .await;
}

struct RecordingWriter {
    dir: PathBuf,
    path: StreamPath,
    callbacks: Callbacks,
    min_free: u64,
    observation: Option<RecordingObservation>,
    status: Arc<RecordingStatus>,
    /// `RecordingLimits::index`.
    index: Arc<Semaphore>,
    #[cfg(test)]
    test_files: Option<Arc<tests::GatedFiles>>,
}

impl RecordingWriter {
    async fn run(self, mut rx: mpsc::Receiver<Msg>) {
        // Wait for the first part before creating anything on disk.
        let Some(Msg::Init(tracks)) = rx.recv().await else {
            return;
        };
        let receipt = WriteReceipt {
            observation: self.observation.clone(),
            completed: false,
        };
        let Some(init) = tracks.recording_init(Duration::ZERO) else {
            return;
        };
        #[cfg(test)]
        if let Some(files) = &self.test_files {
            let (path, file) = files.open(&self.path, self.observation.as_ref().map(|o| o.id()));
            self.write_file(file, path, rx, tracks, init, receipt, None)
                .await;
            return;
        }
        let start = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if tokio::fs::create_dir_all(&self.dir).await.is_err() {
            return;
        }
        if !space_ok(&self.dir, self.min_free).await {
            tracing::error!(path = %self.path.as_path(), "not recording: recordings disk is nearly full");
            return;
        }
        let created = if let Some(observation) = &self.observation {
            create_scoped(&self.dir, &self.path, start, observation.id()).await
        } else {
            create(&self.dir, &self.path, start).await
        };
        let Some((file_path, file)) = created else {
            return;
        };
        // Durable before any of the file is written, so a crash from here
        // on leaves the file with its entry.
        let entry = self.open_entry(&file_path, &tracks).await;
        self.write_file(file, file_path, rx, tracks, init, receipt, entry)
            .await;
    }

    /// The recording's outbox entry, written `open`. None without an outbox,
    /// or if it cannot be written: the recording goes on regardless.
    async fn open_entry(&self, file_path: &Path, tracks: &Tracks) -> Option<OutboxEntry> {
        let outbox: Arc<Outbox> = self.callbacks.outbox()?.clone();
        let Some(file) = outbox.relative(file_path) else {
            tracing::error!(file = %file_path.display(), "recording is not in the outbox's directory");
            return None;
        };
        let recording_id = self.observation.as_ref().map_or("", |o| o.id());
        let Some(scoped) = self.callbacks.recovery_identity(recording_id) else {
            tracing::error!(
                file,
                "no callback sequence left to reserve; this recording has no outbox entry"
            );
            return None;
        };
        let entry = Entry::new(
            file,
            tracks.has_video(),
            tracks.audio_config().is_some(),
            tracks.audio_rate(),
            scoped,
        );
        Some(OutboxEntry::open(outbox, entry).await)
    }

    #[allow(clippy::too_many_arguments)]
    async fn write_file(
        self,
        mut file: impl RecordingFile,
        file_path: PathBuf,
        rx: mpsc::Receiver<Msg>,
        tracks: Tracks,
        init: bytes::Bytes,
        receipt: WriteReceipt,
        entry: Option<OutboxEntry>,
    ) {
        let written = self
            .write_open_file(
                &mut file,
                &file_path,
                rx,
                tracks,
                init,
                receipt,
                entry.as_ref(),
            )
            .await;
        match written {
            // A decided failure owes the app nothing: the one place an
            // entry is discarded. Any other end of this future (the runtime
            // dropping it at the stop deadline, say) leaves the entry for
            // the next start.
            None => discard(entry).await,
            Some(written) => {
                publish_recording(
                    &mut file,
                    written,
                    &self.callbacks,
                    &self.path,
                    &file_path,
                    entry,
                )
                .await
            }
        }
        // Tokio can return from write_all after copying into an owned buffer,
        // while blocking I/O still holds that buffer and the underlying file.
        // Every post-open exit, including fatal input and rebase/header errors,
        // must wait for that work before file drop and writer-credit refund.
        // This is an I/O barrier, not fsync or permission to publish a failure.
        if let Err(error) = file.flush().await {
            tracing::error!(file = %file_path.display(), %error, "recording pending write failed");
        }
    }

    /// Writes and syncs the file. None for a decided failure, which owes the
    /// app nothing.
    #[allow(clippy::too_many_arguments)]
    async fn write_open_file(
        &self,
        file: &mut impl RecordingFile,
        file_path: &Path,
        mut rx: mpsc::Receiver<Msg>,
        tracks: Tracks,
        init: bytes::Bytes,
        receipt: WriteReceipt,
        entry: Option<&OutboxEntry>,
    ) -> Option<Written> {
        let recording_tracks =
            RecordingTracks::new(tracks.has_video(), tracks.audio_config().is_some())?;
        if let Some(observation) = &self.observation {
            observation.active();
        }
        let mut duration = Duration::ZERO;
        let mut origin = None;
        let mut gaps = Vec::new();
        let mut checkpoints = CheckpointPacing::default();
        let mut index = BoundedIndex::new(init.len(), tracks.audio_rate(), self.index.clone());
        let mut failed = file.write_all(&init).await.is_err();
        let mut parts = 0u64;
        if failed {
            rx.close();
        }
        while let Some(msg) = rx.recv().await {
            if failed {
                break;
            }
            if let Msg::Part(p) = msg {
                // About every 10 s of media.
                parts += 1;
                if parts.is_multiple_of(50) && !space_ok(&self.dir, self.min_free).await {
                    tracing::error!(file = %file_path.display(), "recordings disk nearly full; recording stops here");
                    self.status.mark_incomplete(IncompleteReason::DiskLow);
                    if let Some(observation) = &self.observation {
                        observation.incomplete();
                    }
                    rx.close();
                    break;
                }
                let cut = p.part.recording_cut;
                match write_part(file, p, tracks.audio_rate(), &mut origin, &mut index).await {
                    Ok(end) => {
                        duration = duration.max(end);
                        if parts > 1
                            && let Some(cut) = cut
                            && let Some(at) =
                                origin.and_then(|base| base.recording_offset_90khz(cut.pts_90khz))
                            && duration_ms(at) > 0
                        {
                            checkpoints.dirty = true;
                            remember_gap(
                                &mut gaps,
                                RecordingGap::bounded(
                                    duration_ms(at),
                                    cut.skipped.map(duration_ms),
                                ),
                            );
                        }
                        if let Some(entry) = entry
                            && let Some(last) = gaps.last()
                            && last.at_ms < duration_ms(duration)
                            && checkpoints.due(Instant::now())
                        {
                            match checkpoint_timeline(
                                file,
                                entry,
                                parts,
                                duration_ms(duration),
                                &gaps,
                            )
                            .await
                            {
                                Ok(stored) => checkpoints.dirty = !stored,
                                Err(error) => {
                                    tracing::error!(%error, "recording checkpoint media sync failed");
                                    failed = true;
                                    rx.close();
                                    break;
                                }
                            }
                        }
                    }
                    Err(_) => {
                        failed = true;
                        rx.close();
                        break;
                    }
                }
            }
        }
        failed |= self.status.is_fatal();
        if let Some(observation) = &self.observation {
            observation.finalising();
        }
        // Now the length is known: rewrite the init in place (same size).
        let Some(final_init) = tracks.recording_init(duration) else {
            tracing::error!(file = %file_path.display(), "recording header is invalid");
            return None;
        };
        if failed || finalise_file(file, init.len(), &final_init).await.is_err() {
            tracing::error!(file = %file_path.display(), "recording write failed");
            return None;
        }
        let Some(complete) = self.status.try_commit() else {
            tracing::error!(file = %file_path.display(), "recording input failed");
            return None;
        };
        Some(Written {
            receipt,
            complete,
            reason: self.status.reason(),
            duration,
            tracks: recording_tracks,
            gaps: {
                gaps.retain(|gap| gap.at_ms < duration_ms(duration));
                gaps
            },
            index: index.finish(&final_init),
        })
    }
}

/// Removes the entry of a file the writer decided owes nothing.
async fn discard(entry: Option<OutboxEntry>) {
    if let Some(entry) = entry {
        entry.remove().await;
    }
}

async fn create(dir: &Path, path: &StreamPath, start: u64) -> Option<(PathBuf, tokio::fs::File)> {
    // A reconnect within the same second gets the next free second.
    for t in start..start + 60 {
        let file_path = dir.join(recording_file(path, t));
        if let Some(parent) = file_path.parent()
            && let Err(e) = tokio::fs::create_dir_all(parent).await
        {
            tracing::error!(error = %e, "cannot create recording directory");
            return None;
        }
        match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file_path)
            .await
        {
            Ok(f) => return Some((file_path, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                tracing::error!(error = %e, "cannot create recording");
                return None;
            }
        }
    }
    None
}

async fn create_scoped(
    dir: &Path,
    path: &StreamPath,
    start: u64,
    recording_id: &str,
) -> Option<(PathBuf, tokio::fs::File)> {
    let file_path = dir.join(scoped_recording_file(path, start, recording_id)?);
    if let Some(parent) = file_path.parent()
        && let Err(error) = tokio::fs::create_dir_all(parent).await
    {
        tracing::error!(%error, "cannot create recording directory");
        return None;
    }
    match tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&file_path)
        .await
    {
        Ok(file) => Some((file_path, file)),
        Err(error) => {
            // A duplicate identity must neither overwrite the existing file
            // nor invent a later wall-clock start to hide the collision.
            tracing::error!(%error, "cannot create scoped recording");
            None
        }
    }
}

/// Deletes recordings older than `max_age`, every ten minutes. Only files
/// named like ours, under `live/<eventId>/`, are touched. Then removes the
/// outbox entries of recordings that have gone or are as old.
pub async fn expire_forever(dir: PathBuf, max_age: Duration, outbox: Option<Arc<Outbox>>) {
    loop {
        let removed = expire(&dir, max_age, SystemTime::now()).await;
        if removed > 0 {
            tracing::info!(removed, "expired old recordings");
        }
        if let Some(outbox) = &outbox {
            let outbox = outbox.clone();
            let swept =
                tokio::task::spawn_blocking(move || outbox.sweep(max_age, SystemTime::now()))
                    .await
                    .unwrap_or(0);
            if swept > 0 {
                tracing::info!(removed = swept, "expired recording outbox entries");
            }
        }
        tokio::time::sleep(Duration::from_secs(600)).await;
    }
}

pub async fn expire(dir: &Path, max_age: Duration, now: SystemTime) -> usize {
    let mut removed = 0;
    let Ok(mut events) = tokio::fs::read_dir(dir.join("live")).await else {
        return 0;
    };
    while let Ok(Some(event)) = events.next_entry().await {
        let Ok(mut files) = tokio::fs::read_dir(event.path()).await else {
            continue;
        };
        while let Ok(Some(f)) = files.next_entry().await {
            let name = f.file_name();
            if !name.to_str().is_some_and(is_recording_name) {
                continue;
            }
            let Ok(meta) = f.metadata().await else {
                continue;
            };
            let old = meta
                .modified()
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .is_some_and(|age| age > max_age);
            if meta.is_file() && old && tokio::fs::remove_file(f.path()).await.is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use sapflow_hls::fmp4::rebase_part_for_file;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    #[derive(Default)]
    struct GatedState {
        data: std::io::Cursor<Vec<u8>>,
        write_blocked: bool,
        writes_released: bool,
        fail_write: bool,
        sync_blocked: bool,
        sync_released: bool,
        synced: bool,
        dropped: bool,
        buffered_writes: bool,
        pending_write: Option<Vec<u8>>,
        flush_blocked: bool,
        waker: Option<std::task::Waker>,
    }

    /// Only file creation is substituted. Admission, fragment writes, header
    /// rewrite, sync gating, receipts and writer reservations use the real path.
    #[derive(Default)]
    pub(super) struct GatedFiles {
        files: Mutex<Vec<Arc<Mutex<GatedState>>>>,
        live: Arc<AtomicUsize>,
        peak: AtomicUsize,
        changed: Arc<tokio::sync::Notify>,
        tasks: Mutex<Vec<tokio::task::AbortHandle>>,
        buffered_writes: AtomicBool,
    }

    impl GatedFiles {
        pub(super) fn track(&self, task: tokio::task::AbortHandle) {
            self.tasks.lock().expect("test writer tasks").push(task);
        }

        pub(super) fn writer_finished(&self) {
            self.changed.notify_one();
        }

        pub(super) fn open(&self, path: &StreamPath, id: Option<&str>) -> (PathBuf, GatedFile) {
            let state = Arc::new(Mutex::new(GatedState {
                buffered_writes: self.buffered_writes.load(Ordering::SeqCst),
                ..GatedState::default()
            }));
            let mut files = self.files.lock().expect("test file index");
            let index = files.len();
            files.push(state.clone());
            let live = self.live.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(live, Ordering::SeqCst);
            self.changed.notify_one();
            (
                PathBuf::from("generated-recording")
                    .join(path.as_path())
                    .join(format!("{}-{index}.mp4", id.unwrap_or("legacy"))),
                GatedFile {
                    state,
                    live: self.live.clone(),
                    changed: self.changed.clone(),
                    header_written: false,
                    prefix_written: false,
                },
            )
        }

        fn state(&self, index: usize) -> Arc<Mutex<GatedState>> {
            self.files.lock().expect("test file index")[index].clone()
        }

        fn release(&self, index: usize, sync: bool, fail_write: bool) {
            let state = self.state(index);
            let mut state = state.lock().expect("gated file state");
            state.writes_released = true;
            state.sync_released |= sync;
            state.fail_write = fail_write;
            if let Some(waker) = state.waker.take() {
                waker.wake();
            }
        }

        async fn until(&self, predicate: impl Fn() -> bool) {
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let changed = self.changed.notified();
                    if predicate() {
                        return;
                    }
                    changed.await;
                }
            })
            .await
            .expect("bounded real writer progress");
        }

        async fn blocked(&self, index: usize, sync: bool) {
            self.until(|| {
                let files = self.files.lock().expect("test file index");
                files.get(index).is_some_and(|state| {
                    let state = state.lock().expect("gated file state");
                    if sync {
                        state.sync_blocked
                    } else {
                        state.write_blocked
                    }
                })
            })
            .await;
        }
    }

    pub(super) struct GatedFile {
        state: Arc<Mutex<GatedState>>,
        live: Arc<AtomicUsize>,
        changed: Arc<tokio::sync::Notify>,
        header_written: bool,
        prefix_written: bool,
    }

    impl Drop for GatedFile {
        fn drop(&mut self) {
            self.state.lock().expect("gated file state").dropped = true;
            self.live.fetch_sub(1, Ordering::SeqCst);
            self.changed.notify_one();
        }
    }

    impl tokio::io::AsyncWrite for GatedFile {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            bytes: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let this = self.get_mut();
            let mut state = this.state.lock().expect("gated file state");
            if state.buffered_writes && this.header_written {
                if state.pending_write.is_some() {
                    if !state.writes_released {
                        state.write_blocked = true;
                        state.waker = Some(cx.waker().clone());
                        this.changed.notify_one();
                        return std::task::Poll::Pending;
                    }
                    let pending = state.pending_write.take().expect("pending owned write");
                    if let Err(error) = std::io::Write::write_all(&mut state.data, &pending) {
                        return std::task::Poll::Ready(Err(error));
                    }
                }
                if state.fail_write {
                    return std::task::Poll::Ready(Err(std::io::Error::other("gated write fault")));
                }
                // Match Tokio File: accepted bytes now belong to independent
                // pending I/O, even though write_all is allowed to finish.
                state.pending_write = Some(bytes.to_vec());
                this.prefix_written = true;
                this.changed.notify_one();
                return std::task::Poll::Ready(Ok(bytes.len()));
            }
            if this.header_written && this.prefix_written && !state.writes_released {
                state.write_blocked = true;
                state.waker = Some(cx.waker().clone());
                this.changed.notify_one();
                return std::task::Poll::Pending;
            }
            if state.fail_write {
                return std::task::Poll::Ready(Err(std::io::Error::other("gated write fault")));
            }
            let count = if !this.header_written {
                this.header_written = true;
                bytes.len()
            } else {
                this.prefix_written = true;
                bytes.len().min(17)
            };
            std::task::Poll::Ready(std::io::Write::write(&mut state.data, &bytes[..count]))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let this = self.get_mut();
            let mut state = this.state.lock().expect("gated file state");
            if state.pending_write.is_some() {
                if !state.writes_released {
                    state.flush_blocked = true;
                    state.waker = Some(cx.waker().clone());
                    this.changed.notify_one();
                    return std::task::Poll::Pending;
                }
                let pending = state.pending_write.take().expect("pending owned write");
                if let Err(error) = std::io::Write::write_all(&mut state.data, &pending) {
                    return std::task::Poll::Ready(Err(error));
                }
                this.changed.notify_one();
                if state.fail_write {
                    return std::task::Poll::Ready(Err(std::io::Error::other("gated write fault")));
                }
            }
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    impl tokio::io::AsyncSeek for GatedFile {
        fn start_seek(
            self: std::pin::Pin<&mut Self>,
            position: std::io::SeekFrom,
        ) -> std::io::Result<()> {
            std::io::Seek::seek(
                &mut self.state.lock().expect("gated file state").data,
                position,
            )
            .map(|_| ())
        }

        fn poll_complete(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<u64>> {
            std::task::Poll::Ready(Ok(self
                .state
                .lock()
                .expect("gated file state")
                .data
                .position()))
        }
    }

    impl RecordingFile for GatedFile {
        async fn truncate_recording(&mut self, len: u64) -> std::io::Result<()> {
            let len = usize::try_from(len).expect("test file length");
            let mut state = self.state.lock().expect("gated file state");
            state.data.get_mut().truncate(len);
            Ok(())
        }
        fn sync_recording(
            &mut self,
        ) -> impl std::future::Future<Output = std::io::Result<()>> + Send {
            std::future::poll_fn(|cx| {
                let mut state = self.state.lock().expect("gated file state");
                state.sync_blocked = true;
                if state.sync_released {
                    state.synced = true;
                    std::task::Poll::Ready(Ok(()))
                } else {
                    state.waker = Some(cx.waker().clone());
                    self.changed.notify_one();
                    std::task::Poll::Pending
                }
            })
        }
    }

    fn gated_limits(
        bytes: usize,
        path_bytes: usize,
        writers: usize,
    ) -> (Arc<RecordingLimits>, Arc<GatedFiles>) {
        let limits = Arc::new(RecordingLimits::with_capacities(
            bytes, path_bytes, writers, 2,
        ));
        let files = Arc::new(GatedFiles::default());
        *limits.test_files.lock().expect("test file factory") = Some(files.clone());
        (limits, files)
    }

    fn owned_part(part: &Part, epoch: u64) -> (Arc<Part>, Weak<[u8]>) {
        let payload: Arc<[u8]> = Arc::from(part.data.as_ref());
        let owner = Arc::downgrade(&payload);
        (
            Arc::new(Part {
                initialization: Arc::new(sapflow_hls::muxer::Initialization {
                    id: epoch,
                    data: part.initialization.data.clone(),
                }),
                id: part.id,
                duration: part.duration,
                span: part.span,
                independent: part.independent,
                recording_cut: part.recording_cut,
                data: bytes::Bytes::from_owner(payload),
            }),
            owner,
        )
    }

    /// The finished recording of these parts, byte for byte.
    pub(crate) fn expected_file(tracks: &Tracks, parts: &[Arc<Part>]) -> Vec<u8> {
        let duration = parts
            .iter()
            .fold(Duration::ZERO, |sum, part| sum + part.span);
        let bytes = init_segment_for_tracks(tracks.video(), tracks.audio(), duration)
            .expect("generated recording init")
            .to_vec();
        let (mut origin, mut fragments) = (None, Vec::new());
        for part in parts {
            fragments.push(
                rebase_part_for_file(
                    &part.data,
                    tracks.audio().map(|audio| audio.sample_rate),
                    &mut origin,
                )
                .expect("generated recording part"),
            );
        }
        indexed(bytes, &fragments, tracks.audio_rate())
    }

    /// The finished file of a header and its fragments.
    fn indexed(header: Vec<u8>, fragments: &[bytes::Bytes], audio_rate: Option<u32>) -> Vec<u8> {
        let mut tables = RecordingIndex::new(header.len(), audio_rate, INDEX_BYTES);
        let mut file = header.clone();
        for fragment in fragments {
            tables.add(fragment);
            file.extend_from_slice(fragment);
        }
        let tail = tables.finish(&header).expect("generated recording index");
        assert_eq!(tail.end, file.len() as u64);
        file.extend_from_slice(&tail.append);
        let at = usize::try_from(tail.switch_at).expect("header offset");
        file[at..at + tail.switch.len()].copy_from_slice(&tail.switch);
        file
    }

    /// An index for `header_len` bytes of header and 48 kHz sound.
    fn index(header_len: usize) -> BoundedIndex {
        BoundedIndex::new(header_len, Some(48_000), RecordingLimits::new(1).index)
    }

    /// The boxes that fill `bytes`: their kinds and what is in them.
    fn boxes(bytes: &[u8]) -> Vec<(String, &[u8])> {
        let (mut rest, mut boxes) = (bytes, Vec::new());
        while !rest.is_empty() {
            let word = u32::from_be_bytes(rest[..4].try_into().expect("size"));
            let (header, size) = match word {
                1 => (
                    16,
                    u64::from_be_bytes(rest[8..16].try_into().expect("long size")),
                ),
                size => (8, size.into()),
            };
            let kind = String::from_utf8_lossy(&rest[4..8]).into_owned();
            let (whole, next) = rest.split_at(usize::try_from(size).expect("box size"));
            boxes.push((kind, &whole[header..]));
            rest = next;
        }
        boxes
    }

    /// The kinds of a file's top-level boxes.
    pub(crate) fn kinds(file: &[u8]) -> Vec<String> {
        boxes(file).into_iter().map(|(kind, _)| kind).collect()
    }

    /// How many samples a finished recording's index lists, over all its
    /// tracks. Fails unless it is an ordinary MP4.
    pub(crate) fn indexed_samples(file: &[u8]) -> usize {
        fn listed(bytes: &[u8]) -> usize {
            boxes(bytes)
                .into_iter()
                .map(|(kind, body)| match kind.as_str() {
                    "moov" | "trak" | "mdia" | "minf" | "stbl" => listed(body),
                    "stsz" => {
                        u32::from_be_bytes(body[8..12].try_into().expect("sample count")) as usize
                    }
                    _ => 0,
                })
                .sum()
        }
        assert_eq!(kinds(file), ["ftyp", "mdat", "moov"], "an ordinary MP4");
        listed(file)
    }

    #[test]
    fn writer_capacity_saturates_and_all_semaphore_counts_are_representable() {
        for (publishers, writers) in [(0, 1), (16, 160), (1000, 1024), (usize::MAX, 1024)] {
            let limits = RecordingLimits::new(publishers);
            assert_eq!(limits.writers.available_permits(), writers);
            assert_eq!(
                limits.bytes.available_permits(),
                GLOBAL_RETAINED_PART_BYTES.min(Semaphore::MAX_PERMITS)
            );
            let path = limits.path(&StreamPath::parse("live/event-capacity").expect("path"));
            assert_eq!(path.writers.available_permits(), PATH_WRITERS);
            assert_eq!(
                path.bytes.available_permits(),
                RETAINED_PART_BYTES.min(Semaphore::MAX_PERMITS)
            );
        }
        let limits = RecordingLimits::new(1);
        assert_eq!(limits.index.available_permits(), 4096);
        let limits = limits.with_index_bytes(24 * 1024 * 1024);
        assert_eq!(limits.index.available_permits(), 384);
    }

    #[tokio::test]
    async fn stalled_epochs_and_new_connection_factories_share_path_limits_until_file_drop() {
        let scratch = ScopedScratch::new("shared-generations");
        let (tracks, source) = fixture_parts();
        let size = source[0].data.len();
        let (limits, files) = gated_limits(size * 6, size * 4, 4);
        let mut receivers = Vec::new();
        let mut scopes = Vec::new();
        let mut owners = Vec::new();
        let mut expected = Vec::new();
        let mut path_owner = None;
        for generation in 1..=2 {
            let scope =
                crate::publish_observer::fixture_scope("a", generation, generation, generation);
            let (callbacks, receiver) = crate::callback::test_queue(scope.clone(), 2);
            let factory =
                RecorderFactory::new(&scratch.0, &scope.key().path, callbacks, 0, limits.clone());
            if let Some(previous) = &path_owner {
                assert!(Arc::ptr_eq(
                    &Weak::upgrade(previous).expect("old writer retains path"),
                    &factory.path_limits
                ));
            }
            path_owner = Some(Arc::downgrade(&factory.path_limits));
            let (part, owner) = owned_part(&source[0], generation);
            expected.push(expected_file(&tracks, std::slice::from_ref(&part)));
            let mut recorder = factory.start();
            recorder.feed(tracks.clone(), vec![part]);
            if generation == 2 {
                recorder.mark_incomplete(IncompleteReason::MediaLoss);
            }
            drop(recorder);
            drop(factory);
            files.blocked(generation as usize - 1, false).await;
            assert!(
                owner.upgrade().is_some(),
                "active original survives connection Drop"
            );
            receivers.push(receiver);
            scopes.push(scope);
            owners.push(owner);
        }
        let path = path_owner
            .as_ref()
            .expect("path owner")
            .upgrade()
            .expect("draining path");
        assert_eq!(path.writers.available_permits(), 0);
        assert_eq!(path.bytes.available_permits(), size * 2);
        assert_eq!(limits.bytes.available_permits(), size * 4);
        assert_eq!(limits.writers.available_permits(), 2);

        // A cold epoch does not spend writer capacity or invent a failure,
        // even while both real writers are blocked and their factories gone.
        let unused = crate::publish_observer::fixture_scope("a", 3, 3, 3);
        let (callbacks, unused_events) = crate::callback::test_queue(unused.clone(), 2);
        let factory =
            RecorderFactory::new(&scratch.0, &unused.key().path, callbacks, 0, limits.clone());
        let mut cold = factory.start();
        assert!(cold.is_accepting());
        cold.feed(tracks.clone(), Vec::new());
        drop(cold);
        assert_eq!(unused.observations.recording_state(), "never-started");
        assert_eq!(unused_events.len(), 0);
        assert_eq!(files.tasks.lock().expect("test writer tasks").len(), 2);

        let (third, refused_owner) = owned_part(&source[0], 3);
        let mut refused = factory.start();
        refused.feed(tracks.clone(), vec![third]);
        assert!(!refused.is_accepting());
        assert!(refused.status.is_fatal());
        assert_eq!(refused.last_part(), None);
        assert!(refused_owner.upgrade().is_none());
        assert_eq!(unused.observations.recording_state(), "failed");
        assert_eq!(unused_events.len(), 0);
        assert_eq!(files.live.load(Ordering::SeqCst), 2);
        assert_eq!(files.peak.load(Ordering::SeqCst), 2);
        assert_eq!(
            path.bytes.available_permits(),
            size * 2,
            "refusal returns its byte reservation"
        );
        drop(refused);
        drop(factory);

        for index in 0..2 {
            files.release(index, false, false);
            files.blocked(index, true).await;
        }
        assert!(owners.iter().all(|owner| owner.upgrade().is_none()));
        assert_eq!(limits.bytes.available_permits(), size * 6);
        assert_eq!(path.bytes.available_permits(), size * 4);
        assert_eq!(
            path.writers.available_permits(),
            0,
            "sync still owns both file slots"
        );
        assert_eq!(limits.writers.available_permits(), 2);
        assert!(receivers.iter().all(|receiver| receiver.is_empty()));
        for index in 0..2 {
            files.release(index, true, false);
        }
        files
            .until(|| limits.writers.available_permits() == 4)
            .await;
        assert_eq!(files.live.load(Ordering::SeqCst), 0);
        assert_eq!(path.writers.available_permits(), 2);
        for index in 0..2 {
            let event = receivers[index]
                .try_recv()
                .expect("synced writer completion");
            let body: serde_json::Value = serde_json::from_slice(&event.body).expect("JSON");
            let state = if index == 0 {
                "finalised"
            } else {
                "incomplete"
            };
            assert_eq!(body["recordingState"], state);
            assert_eq!(body["eventGeneration"], index + 1);
            assert_eq!(scopes[index].observations.recording_state(), state);
            let file = files.state(index);
            let file = file.lock().expect("file state");
            assert!(file.synced && file.dropped);
            assert_eq!(file.data.get_ref(), &expected[index]);
        }
        drop(path);
        assert!(path_owner.expect("path owner").upgrade().is_none());
    }

    #[tokio::test]
    async fn global_admission_bounds_distinct_paths_and_releases_failed_or_cancelled_writers() {
        let scratch = ScopedScratch::new("global-writers");
        let (tracks, source) = fixture_parts();
        let size = source[0].data.len();
        for mode in ["bytes", "path-bytes", "writers", "cancel"] {
            let bytes = if mode == "bytes" { size } else { size * 4 };
            let path_bytes = if mode == "path-bytes" { size } else { size * 4 };
            let writers = if matches!(mode, "writers" | "cancel") {
                1
            } else {
                4
            };
            let (limits, files) = gated_limits(bytes, path_bytes, writers);
            let first = crate::publish_observer::fixture_scope("a", 1, 1, 1);
            let (callbacks, first_events) = crate::callback::test_queue(first.clone(), 2);
            let factory =
                RecorderFactory::new(&scratch.0, &first.key().path, callbacks, 0, limits.clone());
            let (part, owner) = owned_part(&source[0], 1);
            let mut recorder = factory.start();
            recorder.feed(tracks.clone(), vec![part]);
            drop(recorder);
            drop(factory);
            files.blocked(0, false).await;

            let event = if mode == "path-bytes" { "a" } else { "b" };
            let second = crate::publish_observer::fixture_scope(event, 2, 2, 2);
            let (callbacks, second_events) = crate::callback::test_queue(second.clone(), 2);
            let factory =
                RecorderFactory::new(&scratch.0, &second.key().path, callbacks, 0, limits.clone());
            let mut refused = factory.start();
            refused.feed(tracks.clone(), vec![source[0].clone()]);
            assert!(!refused.is_accepting());
            assert_eq!(second.observations.recording_state(), "failed");
            assert_eq!(second_events.len(), 0);
            assert_eq!(limits.bytes.available_permits(), bytes - size);
            assert_eq!(files.files.lock().expect("file index").len(), 1);
            assert_eq!(files.tasks.lock().expect("writer tasks").len(), 1);
            drop(refused);
            drop(factory);

            // Distinct empty connections neither spawn tasks nor leave an
            // ever-growing Weak index after their factories disappear.
            for index in 0..100 {
                let path = StreamPath::parse(&format!("live/event-unused-{index}")).expect("path");
                let factory = RecorderFactory::new(
                    &scratch.0,
                    &path,
                    Callbacks::start(None, None),
                    0,
                    limits.clone(),
                );
                let mut empty = factory.start();
                empty.feed(tracks.clone(), Vec::new());
                drop(empty);
                drop(factory);
            }
            assert!(limits.paths.lock().expect("path index").len() <= 2);
            assert_eq!(files.tasks.lock().expect("writer tasks").len(), 1);
            if mode == "cancel" {
                files.tasks.lock().expect("writer tasks")[0].abort();
            } else {
                files.release(0, false, true);
            }
            files.until(|| files.live.load(Ordering::SeqCst) == 0).await;
            assert_eq!(limits.bytes.available_permits(), bytes);
            assert_eq!(limits.writers.available_permits(), writers);
            assert!(owner.upgrade().is_none());
            assert_eq!(first_events.len(), 0);
            assert_eq!(first.observations.recording_state(), "failed");

            // A fresh generation can record after real failure/cancellation;
            // the refused generation itself remains failed and stopped.
            let (callbacks, mut events) = crate::callback::test_queue(second.clone(), 2);
            let factory =
                RecorderFactory::new(&scratch.0, &second.key().path, callbacks, 0, limits.clone());
            let mut next = factory.start();
            next.feed(tracks.clone(), vec![source[0].clone()]);
            drop(next);
            drop(factory);
            files.blocked(1, false).await;
            files.release(1, true, false);
            files
                .until(|| limits.writers.available_permits() == writers)
                .await;
            assert_eq!(limits.bytes.available_permits(), bytes);
            assert_eq!(files.live.load(Ordering::SeqCst), 0);
            let event = events.try_recv().expect("new writer completes");
            let body: serde_json::Value = serde_json::from_slice(&event.body).expect("JSON");
            assert_eq!(body["recordingState"], "finalised");
            assert_eq!(
                second.observations.counts().recordings_failed,
                1,
                "prior failure is retained"
            );
        }
    }

    #[tokio::test]
    async fn global_pool_admits_multiple_paths_and_bounds_syncing_file_count() {
        let scratch = ScopedScratch::new("concurrent-paths");
        let (tracks, parts) = fixture_parts();
        let size = parts[0].data.len();
        let (limits, files) = gated_limits(size * 8, size * 2, 4);
        let mut receivers = Vec::new();
        for index in 0..4 {
            let scope =
                crate::publish_observer::fixture_scope(&format!("parallel-{index}"), 1, 1, 1);
            let (callbacks, receiver) = crate::callback::test_queue(scope.clone(), 2);
            let factory =
                RecorderFactory::new(&scratch.0, &scope.key().path, callbacks, 0, limits.clone());
            let mut recorder = factory.start();
            recorder.feed(tracks.clone(), vec![parts[0].clone()]);
            drop(recorder);
            drop(factory);
            receivers.push(receiver);
            files.blocked(index, false).await;
        }
        assert_eq!(files.live.load(Ordering::SeqCst), 4);
        assert_eq!(limits.writers.available_permits(), 0);
        assert_eq!(limits.bytes.available_permits(), size * 4);
        for index in 0..4 {
            files.release(index, false, false);
            files.blocked(index, true).await;
        }
        assert_eq!(limits.bytes.available_permits(), size * 8);
        assert_eq!(limits.writers.available_permits(), 0);
        let refused = crate::publish_observer::fixture_scope("parallel-refused", 1, 1, 1);
        let (callbacks, events) = crate::callback::test_queue(refused.clone(), 2);
        let factory = RecorderFactory::new(
            &scratch.0,
            &refused.key().path,
            callbacks,
            0,
            limits.clone(),
        );
        let mut recorder = factory.start();
        recorder.feed(tracks, vec![parts[0].clone()]);
        assert_eq!(refused.observations.recording_state(), "failed");
        assert_eq!(events.len(), 0);
        assert_eq!(files.peak.load(Ordering::SeqCst), 4);
        assert_eq!(limits.bytes.available_permits(), size * 8);
        for index in 0..4 {
            files.release(index, true, false);
        }
        files
            .until(|| limits.writers.available_permits() == 4)
            .await;
        assert_eq!(files.live.load(Ordering::SeqCst), 0);
        assert!(receivers.iter().all(|receiver| receiver.len() == 1));
    }

    #[tokio::test]
    async fn waiting_for_writers_ends_only_when_the_last_writer_has_queued_its_callback() {
        let scratch = ScopedScratch::new("writers-finished");
        let (tracks, parts) = fixture_parts();
        let size = parts[0].data.len();
        let (limits, files) = gated_limits(size * 8, size * 2, 4);
        // Nothing has started a writer: there is nothing to wait for.
        tokio::time::timeout(Duration::from_millis(100), limits.writers_finished())
            .await
            .expect("no writer running");
        let scope = crate::publish_observer::fixture_scope("writers-finished", 1, 1, 1);
        let (callbacks, mut events) = crate::callback::test_queue(scope.clone(), 2);
        let factory =
            RecorderFactory::new(&scratch.0, &scope.key().path, callbacks, 0, limits.clone());
        let mut recorder = factory.start();
        recorder.feed(tracks, vec![parts[0].clone()]);
        drop(recorder);
        drop(factory);
        files.blocked(0, false).await;
        assert_eq!(limits.writers_running(), 1);
        // A writer that never finishes holds the wait until its caller's
        // deadline, which is what bounds a stop.
        assert!(
            tokio::time::timeout(Duration::from_millis(100), limits.writers_finished())
                .await
                .is_err()
        );
        assert_eq!(
            limits.writers_running(),
            1,
            "a timed-out wait holds no permit"
        );
        files.release(0, true, false);
        tokio::time::timeout(Duration::from_secs(3), limits.writers_finished())
            .await
            .expect("released writer ends");
        assert_eq!(limits.writers_running(), 0);
        let completion = events
            .try_recv()
            .expect("callback queued before the permit");
        let body: serde_json::Value = serde_json::from_slice(&completion.body).expect("JSON");
        assert_eq!(body["event"], "recordSegmentComplete");
    }

    #[tokio::test]
    async fn fatal_and_rebase_exits_keep_writer_slots_until_buffered_io_quiesces() {
        let scratch = ScopedScratch::new("buffered-failure");
        let (tracks, source) = fixture_parts();
        let size = source[0].data.len();
        for mode in ["fatal", "rebase"] {
            let limits = Arc::new(RecordingLimits::with_capacities(size * 8, size * 4, 2, 1));
            let files = Arc::new(GatedFiles::default());
            files.buffered_writes.store(true, Ordering::SeqCst);
            *limits.test_files.lock().expect("test file factory") = Some(files.clone());
            let mut paths = Vec::new();
            let mut scopes = Vec::new();
            let mut events = Vec::new();
            for index in 0..2 {
                let scope =
                    crate::publish_observer::fixture_scope(&format!("buffered-{index}"), 1, 1, 1);
                let (callbacks, receiver) = crate::callback::test_queue(scope.clone(), 2);
                let factory = RecorderFactory::new(
                    &scratch.0,
                    &scope.key().path,
                    callbacks,
                    0,
                    limits.clone(),
                );
                paths.push(factory.path_limits.clone());
                let mut recorder = factory.start();
                recorder.budget.fragment_limit = size;
                recorder.feed(tracks.clone(), vec![source[0].clone()]);
                files
                    .until(|| {
                        files
                            .files
                            .lock()
                            .expect("file index")
                            .get(index)
                            .is_some_and(|state| {
                                state.lock().expect("file state").pending_write.is_some()
                            })
                    })
                    .await;
                let bad = Arc::new(Part {
                    initialization: source[0].initialization.clone(),
                    id: source[0].id + 1,
                    duration: source[0].duration,
                    span: source[0].span,
                    independent: source[0].independent,
                    recording_cut: None,
                    data: if mode == "fatal" {
                        bytes::Bytes::from(vec![0; size + 1])
                    } else {
                        bytes::Bytes::from_static(b"invalid fragment")
                    },
                });
                recorder.feed(tracks.clone(), vec![bad]);
                drop(recorder);
                drop(factory);
                files
                    .until(|| files.state(index).lock().expect("file state").flush_blocked)
                    .await;
                scopes.push(scope);
                events.push(receiver);
            }
            assert_eq!(files.live.load(Ordering::SeqCst), 2);
            assert_eq!(limits.writers.available_permits(), 0);
            assert_eq!(limits.bytes.available_permits(), size * 8);
            for index in 0..2 {
                assert_eq!(paths[index].writers.available_permits(), 0);
                let state = files.state(index);
                let state = state.lock().expect("file state");
                assert!(
                    state
                        .pending_write
                        .as_ref()
                        .is_some_and(|data| !data.is_empty())
                );
                assert!(!state.dropped && !state.synced);
                assert_eq!(scopes[index].observations.recording_state(), "failed");
                assert_eq!(events[index].len(), 0, "fatal output is never published");
            }
            // Both a successor of an occupied path and a distinct path must
            // refuse admission while copied I/O still owns the original files.
            for event in ["buffered-0", "buffered-new"] {
                let scope = crate::publish_observer::fixture_scope(event, 2, 2, 2);
                let (callbacks, receiver) = crate::callback::test_queue(scope.clone(), 2);
                let factory = RecorderFactory::new(
                    &scratch.0,
                    &scope.key().path,
                    callbacks,
                    0,
                    limits.clone(),
                );
                let mut recorder = factory.start();
                recorder.feed(tracks.clone(), vec![source[0].clone()]);
                assert!(!recorder.is_accepting());
                assert_eq!(scope.observations.recording_state(), "failed");
                assert_eq!(receiver.len(), 0);
            }
            assert_eq!(files.files.lock().expect("file index").len(), 2);
            for index in 0..2 {
                // A failed completion of the copied write also has to settle
                // before its file and writer credits may be released.
                files.release(index, false, mode == "fatal");
            }
            files
                .until(|| limits.writers.available_permits() == 2)
                .await;
            assert_eq!(files.live.load(Ordering::SeqCst), 0);
            assert_eq!(files.peak.load(Ordering::SeqCst), 2);
            for index in 0..2 {
                assert_eq!(paths[index].writers.available_permits(), 1);
                let state = files.state(index);
                let state = state.lock().expect("file state");
                assert!(state.pending_write.is_none() && state.dropped && !state.synced);
                assert_eq!(scopes[index].observations.recording_state(), "failed");
                assert_eq!(events[index].len(), 0);
            }
        }
    }

    #[tokio::test]
    async fn header_refusal_keeps_writer_slots_until_buffered_io_quiesces() {
        let scratch = ScopedScratch::new("buffered-header-refusal");
        let (tracks, source) = fixture_parts();
        let size = source[0].data.len();
        let limits = Arc::new(RecordingLimits::with_capacities(size * 2, size * 2, 1, 1));
        let files = Arc::new(GatedFiles::default());
        files.buffered_writes.store(true, Ordering::SeqCst);
        let scope = crate::publish_observer::fixture_scope("buffered-header", 1, 1, 1);
        let (callbacks, receiver) = crate::callback::test_queue(scope.clone(), 2);
        let (callbacks, observation) = callbacks.for_recording().expect("recording");
        let path = limits.path(&scope.key().path);
        let reservation = WriterReservation::acquire(&limits, &path).expect("writer reservation");
        let budget = PartBudget {
            bytes: path.bytes.clone(),
            global_bytes: Some(limits.bytes.clone()),
            fragment_limit: MAX_FILE_FRAGMENT_BYTES,
        };
        let (sender, input) = mpsc::channel(1);
        assert!(
            sender
                .try_send(Msg::Part(
                    budget.retain(source[0].clone()).expect("retained part")
                ))
                .is_ok()
        );
        drop(sender);
        let (file_path, file) = files.open(&scope.key().path, observation.as_ref().map(|o| o.id()));
        // Force finalise_file's size-refusal branch after a real accepted part.
        // Normal header construction uses the same size for both generations.
        let mut init = init_segment_for_tracks(tracks.video(), tracks.audio(), Duration::ZERO)
            .expect("initial header")
            .to_vec();
        init.push(0);
        let writer = RecordingWriter {
            dir: scratch.0.clone(),
            path: scope.key().path.clone(),
            callbacks,
            min_free: 0,
            observation: observation.clone(),
            status: Arc::new(RecordingStatus::default()),
            index: limits.index.clone(),
            test_files: None,
        };
        let receipt = WriteReceipt {
            observation,
            completed: false,
        };
        let task = tokio::spawn(async move {
            let writer_guard = reservation;
            writer
                .write_file(file, file_path, input, tracks, init.into(), receipt, None)
                .await;
            drop(writer_guard);
        });
        files
            .until(|| files.state(0).lock().expect("file state").flush_blocked)
            .await;
        assert_eq!(limits.writers.available_permits(), 0);
        assert_eq!(path.writers.available_permits(), 0);
        assert_eq!(scope.observations.recording_state(), "failed");
        assert_eq!(receiver.len(), 0);
        {
            let state = files.state(0);
            let state = state.lock().expect("file state");
            assert!(
                state
                    .pending_write
                    .as_ref()
                    .is_some_and(|data| !data.is_empty())
            );
            assert!(!state.dropped && !state.synced);
        }
        files.release(0, false, false);
        tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("bounded I/O barrier")
            .expect("writer task");
        assert_eq!(limits.writers.available_permits(), 1);
        assert_eq!(path.writers.available_permits(), 1);
        assert_eq!(files.live.load(Ordering::SeqCst), 0);
        let state = files.state(0);
        let state = state.lock().expect("file state");
        assert!(state.pending_write.is_none() && state.dropped && !state.synced);
        assert_eq!(receiver.len(), 0);
    }

    #[tokio::test]
    async fn shared_global_byte_refusal_syncs_exactly_the_admitted_prefix() {
        let scratch = ScopedScratch::new("global-prefix");
        let (tracks, parts) = fixture_parts();
        let prefix = &parts[..2];
        let bytes = prefix.iter().map(|part| part.data.len()).sum();
        let (limits, files) = gated_limits(bytes, bytes * 2, 4);
        let scope = crate::publish_observer::fixture_scope("a", 1, 1, 1);
        let (callbacks, mut events) = crate::callback::test_queue(scope.clone(), 2);
        let factory =
            RecorderFactory::new(&scratch.0, &scope.key().path, callbacks, 0, limits.clone());
        let mut recorder = factory.start();
        // No await: all three admissions happen before the writer can run.
        recorder.feed(tracks.clone(), parts[..3].to_vec());
        assert_eq!(recorder.last_part(), Some(prefix[1].id));
        assert!(!recorder.is_accepting());
        assert!(!recorder.status.is_fatal());
        assert_eq!(scope.observations.recording_state(), "incomplete");
        assert_eq!(limits.bytes.available_permits(), 0);
        drop(recorder);
        drop(factory);
        files.blocked(0, false).await;
        files.release(0, false, false);
        files.blocked(0, true).await;
        assert_eq!(events.len(), 0, "no callback before sync");
        assert_eq!(limits.bytes.available_permits(), bytes);
        assert_eq!(limits.writers.available_permits(), 3);
        files.release(0, true, false);
        files
            .until(|| limits.writers.available_permits() == 4)
            .await;
        let event = events.try_recv().expect("synced prefix completion");
        let body: serde_json::Value = serde_json::from_slice(&event.body).expect("JSON");
        assert_eq!(body["recordingState"], "incomplete");
        assert_eq!(
            files.state(0).lock().expect("file state").data.get_ref(),
            &expected_file(&tracks, prefix)
        );
        assert_eq!(scope.observations.counts().recordings_finalised, 0);
    }

    fn recording_status(incomplete: bool) -> Arc<RecordingStatus> {
        let status = Arc::new(RecordingStatus::default());
        if incomplete {
            status.mark_incomplete(IncompleteReason::MediaLoss);
        }
        status
    }

    fn part_message(part: Arc<Part>) -> Msg {
        Msg::Part(
            PartBudget::new(RETAINED_PART_BYTES, MAX_FILE_FRAGMENT_BYTES)
                .retain(part)
                .expect("fixture part fits the recording budget"),
        )
    }

    struct ScopedScratch(PathBuf);
    impl ScopedScratch {
        fn new(label: &str) -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "sapflow-observer-{label}-{}-{nonce}",
                std::process::id()
            ));
            std::fs::create_dir(&path).expect("create unique owned scratch");
            Self(path)
        }
    }
    impl Drop for ScopedScratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn fixture_parts() -> (Tracks, Vec<Arc<Part>>) {
        parts_from_generated(include_bytes!(
            "../../sapflow-hls/tests/fixtures/testsrc-3s.ts"
        ))
    }
    fn parts_from_generated(data: &[u8]) -> (Tracks, Vec<Arc<Part>>) {
        let mut ingest = sapflow_hls::TsIngest::new(sapflow_hls::MuxerConfig::default());
        for bytes in data.chunks(1316) {
            ingest
                .push(bytes, SystemTime::UNIX_EPOCH)
                .expect("generated fixture");
        }
        let mut muxer = ingest.take_muxer().expect("muxer");
        muxer.interrupt(SystemTime::UNIX_EPOCH);
        let tracks = Tracks::new(muxer.video().cloned(), muxer.audio().copied())
            .expect("generated nonempty tracks");
        let parts = (0..muxer.next_part_id())
            .map(|id| match muxer.part(id) {
                sapflow_hls::PartLookup::Found(part) => part,
                _ => panic!("generated part retained"),
            })
            .collect();
        (tracks, parts)
    }

    #[test]
    fn recording_track_identity_refuses_an_empty_initialization() {
        assert!(Tracks::new(None, None).is_none());
    }

    #[test]
    fn incomplete_reason_keeps_the_first_cause_until_commit() {
        let status = RecordingStatus::default();
        assert_eq!(status.reason(), None);
        assert!(status.mark_incomplete(IncompleteReason::EndOfInput));
        assert!(status.mark_incomplete(IncompleteReason::TransportDrop));
        assert_eq!(status.reason(), Some(IncompleteReason::EndOfInput));
        assert_eq!(status.try_commit(), Some(false));

        let committed = RecordingStatus::default();
        assert_eq!(committed.try_commit(), Some(true));
        assert!(!committed.mark_incomplete(IncompleteReason::DiskLow));
        assert_eq!(committed.reason(), None, "a published decision is frozen");
    }

    #[test]
    fn incomplete_reason_codes_round_trip_with_distinct_names() {
        let mut names = std::collections::HashSet::new();
        for reason in IncompleteReason::ALL {
            assert_eq!(IncompleteReason::from_code(reason as u8), Some(reason));
            assert_eq!(IncompleteReason::from_name(reason.as_str()), Some(reason));
            assert!(names.insert(reason.as_str()), "{reason:?}");
        }
        assert_eq!(IncompleteReason::from_code(0), None);
        assert_eq!(IncompleteReason::from_name("server-crashed"), None);
    }

    #[test]
    fn publication_commit_freezes_complete_incomplete_and_fatal_decisions() {
        for incomplete in [false, true] {
            let status = recording_status(incomplete);
            assert_eq!(status.try_commit(), Some(!incomplete));
            assert!(!status.accepts_input());
            assert!(!status.mark_fatal());
            assert!(!status.mark_incomplete(IncompleteReason::MediaLoss));
            assert!(!status.is_fatal());
            assert_eq!(status.try_commit(), None, "publication is claimed once");
        }
        let fatal = recording_status(false);
        assert!(fatal.mark_fatal());
        assert!(fatal.is_fatal());
        assert!(!fatal.accepts_input());
        assert_eq!(fatal.try_commit(), None);
    }

    #[test]
    fn acceptance_guard_keeps_incomplete_recording_but_stops_closed_or_terminal_work() {
        let (tracks, parts) = fixture_parts();
        let part = parts[0].clone();
        let size = part.data.len();
        let make_recorder = |capacity, retained_bytes| {
            let (sender, receiver) = mpsc::channel(capacity);
            (
                Recorder {
                    tx: Some(sender),
                    pending: None,
                    started: false,
                    initialization_id: None,
                    last_part: None,
                    observation: None,
                    status: recording_status(false),
                    budget: PartBudget::new(retained_bytes, MAX_FILE_FRAGMENT_BYTES),
                    path: StreamPath::parse("live/event-a").expect("path"),
                },
                receiver,
            )
        };

        let (mut count_limited, count_rx) = make_recorder(2, size * 3);
        assert!(count_limited.is_accepting());
        count_limited.mark_incomplete(IncompleteReason::MediaLoss);
        assert!(
            count_limited.is_accepting(),
            "upstream gaps can keep recording"
        );
        count_limited.feed(tracks.clone(), vec![part.clone()]);
        assert_eq!(count_rx.len(), 2);
        assert!(
            count_limited.is_accepting(),
            "a full queue must fail explicitly in feed"
        );
        count_limited.feed(tracks.clone(), vec![part.clone()]);
        assert!(!count_limited.is_accepting());

        let (mut byte_limited, _byte_rx) = make_recorder(QUEUE, size);
        byte_limited.feed(tracks.clone(), vec![part.clone()]);
        assert!(byte_limited.is_accepting());
        byte_limited.feed(tracks.clone(), vec![part.clone()]);
        assert!(!byte_limited.is_accepting());

        let (closed, mut receiver) = make_recorder(2, size);
        receiver.close();
        assert!(!closed.is_accepting());

        for fatal in [false, true] {
            let (mut terminal, receiver) = make_recorder(2, size);
            if fatal {
                assert!(terminal.status.mark_fatal());
            } else {
                assert_eq!(terminal.status.try_commit(), Some(true));
            }
            assert!(!terminal.is_accepting());
            terminal.feed(tracks.clone(), vec![part.clone()]);
            assert_eq!(receiver.len(), 0, "terminal input is never queued");
        }
    }

    #[tokio::test]
    async fn audio_only_recordings_sync_without_video_and_preserve_incomplete_status() {
        const MONO: &[u8] = include_bytes!("../../sapflow-hls/tests/fixtures/audio-48k-mono.ts");
        const STEREO: &[u8] =
            include_bytes!("../../sapflow-hls/tests/fixtures/audio-44k1-stereo.ts");
        for (data, rate, channels) in [(MONO, 48_000, 1), (STEREO, 44_100, 2)] {
            for incomplete in [false, true] {
                let scratch = ScopedScratch::new("generated-audio");
                let scope = crate::publish_observer::fixture_scope("audio", 1, 1, 1);
                let (callbacks, mut receiver) = crate::callback::test_queue(scope.clone(), 2);
                let (tracks, parts) = parts_from_generated(data);
                assert!(tracks.video().is_none());
                let audio = tracks.audio().expect("AAC track");
                assert_eq!((audio.sample_rate, audio.channels), (rate, channels));
                assert!(parts.len() > 10, "real independently written audio parts");
                let duration = parts.iter().fold(Duration::ZERO, |d, part| d + part.span);
                assert!(duration > Duration::from_secs(5));
                let finished = expected_file(&tracks, &parts);
                let mut recorder = Recorder::start(&scratch.0, &scope.key().path, callbacks, 0);
                recorder.feed(tracks, parts);
                if incomplete {
                    recorder.mark_incomplete(IncompleteReason::MediaLoss);
                }
                drop(recorder);
                let queued = tokio::time::timeout(Duration::from_secs(3), receiver.recv())
                    .await
                    .expect("actual writer completion deadline")
                    .expect("completion callback");
                let body: serde_json::Value = serde_json::from_slice(&queued.body).expect("JSON");
                let expected = if incomplete {
                    "incomplete"
                } else {
                    "finalised"
                };
                assert_eq!(body["recordingState"], expected);
                assert_eq!(
                    body["recordingTracks"],
                    serde_json::json!({"hasVideo": false, "hasAudio": true})
                );
                assert_eq!(scope.observations.recording_state(), expected);
                let bytes = tokio::fs::read(body["segmentPath"].as_str().expect("file path"))
                    .await
                    .expect("synced generated file");
                assert!(bytes == finished, "the whole file, with its index");
                assert_eq!(receiver.len(), 0, "one completion per actual writer");
            }
        }
    }

    /// Opus packets from a single-stream Ogg file (RFC 3533 pages), after
    /// OpusHead and OpusTags. Test scaffolding only.
    fn ogg_opus_packets(mut data: &[u8]) -> Vec<Vec<u8>> {
        let (mut packets, mut current) = (Vec::new(), Vec::new());
        while data.len() >= 27 {
            assert_eq!(&data[..4], b"OggS");
            let count = usize::from(data[26]);
            let mut body = &data[27 + count..];
            let mut used = 0;
            for &lacing in &data[27..27 + count] {
                let (segment, rest) = body.split_at(usize::from(lacing));
                current.extend_from_slice(segment);
                body = rest;
                used += usize::from(lacing);
                if lacing < 255 {
                    packets.push(std::mem::take(&mut current));
                }
            }
            data = &data[27 + count + used..];
        }
        packets.split_off(2)
    }

    /// Opus parts through the public elementary API, audio-only or with
    /// synthetic H.264 access units, sealed by an interrupt.
    fn opus_parts(with_video: bool) -> (Tracks, Vec<Arc<Part>>) {
        let packets = ogg_opus_packets(include_bytes!(
            "../../sapflow-hls/tests/fixtures/opus-48k-stereo-20ms.ogg"
        ));
        let now = SystemTime::UNIX_EPOCH;
        let mut ingest = sapflow_hls::EsIngest::new(sapflow_hls::MuxerConfig::default());
        let declared = if with_video {
            sapflow_core::TrackSet::AudioVideo
        } else {
            sapflow_core::TrackSet::AudioOnly
        };
        ingest.declare_tracks(declared, now).expect("declaration");
        ingest.parameter_sets(
            Some(vec![
                0x67, 0x4d, 0x40, 0x0d, 0xec, 0xa0, 0xa0, 0xcf, 0xcf, 0x80, 0x88, 0x00, 0x00, 0x03,
                0x00, 0x08, 0x00, 0x00, 0x03, 0x01, 0xe0, 0x78, 0xa1, 0x4c, 0xb0,
            ]),
            Some(vec![0x68, 0xef, 0xbc, 0x80]),
        );
        let mut parts = Vec::new();
        let mut next = 0;
        for (i, packet) in packets.iter().enumerate() {
            let pts = i as i64 * 1800;
            ingest.opus_at(pts, packet, now).expect("real Opus packet");
            if with_video && i % 2 == 0 {
                let idr = i % 50 == 0;
                ingest
                    .video(
                        pts,
                        pts,
                        sapflow_hls::codec::AccessUnit {
                            data: vec![0, 0, 0, 2, if idr { 0x65 } else { 0x41 }, i as u8],
                            idr,
                            ..Default::default()
                        },
                        now,
                    )
                    .expect("video");
            }
            if let Some(m) = ingest.muxer() {
                while next < m.next_part_id() {
                    if let sapflow_hls::PartLookup::Found(part) = m.part(next) {
                        parts.push(part);
                    }
                    next += 1;
                }
            }
        }
        let mut muxer = ingest.take_muxer().expect("muxer");
        muxer.interrupt(now);
        while next < muxer.next_part_id() {
            if let sapflow_hls::PartLookup::Found(part) = muxer.part(next) {
                parts.push(part);
            }
            next += 1;
        }
        let tracks = Tracks::with_audio(muxer.video().cloned(), muxer.audio_config().copied())
            .expect("nonempty tracks");
        (tracks, parts)
    }

    #[tokio::test]
    async fn opus_recordings_are_written_with_an_opus_sample_entry() {
        for with_video in [false, true] {
            let scratch = ScopedScratch::new("opus");
            let scope = crate::publish_observer::fixture_scope("opus", 1, 1, 1);
            let (callbacks, mut receiver) = crate::callback::test_queue(scope.clone(), 2);
            let (tracks, parts) = opus_parts(with_video);
            assert_eq!(
                tracks.audio_config(),
                Some(&sapflow_hls::codec::AudioConfig::Opus(
                    sapflow_hls::codec::OpusConfig::STEREO
                ))
            );
            assert_eq!(tracks.audio(), None, "not AAC");
            assert_eq!(tracks.audio_rate(), Some(48_000));
            assert!(parts.len() > 5);
            let duration = parts.iter().fold(Duration::ZERO, |d, part| d + part.span);
            let expected = tracks.recording_init(duration).expect("Opus init").to_vec();
            let (mut origin, mut fragments) = (None, Vec::new());
            for part in &parts {
                fragments.push(
                    rebase_part_for_file(&part.data, Some(48_000), &mut origin)
                        .expect("own fragment"),
                );
            }
            let expected = indexed(expected, &fragments, Some(48_000));
            let mut recorder = Recorder::start(&scratch.0, &scope.key().path, callbacks, 0);
            recorder.feed(tracks, parts);
            drop(recorder);
            let queued = tokio::time::timeout(Duration::from_secs(3), receiver.recv())
                .await
                .expect("writer completion deadline")
                .expect("completion callback");
            let body: serde_json::Value = serde_json::from_slice(&queued.body).expect("JSON");
            assert_eq!(body["recordingState"], "finalised");
            assert_eq!(
                body["recordingTracks"],
                serde_json::json!({"hasVideo": with_video, "hasAudio": true})
            );
            let path = body["segmentPath"].as_str().expect("file path");
            let bytes = tokio::fs::read(path).await.expect("synced file");
            assert_eq!(bytes, expected, "the recorder's layout, byte for byte");
            for tag in [&b"Opus"[..], b"dOps"] {
                assert!(bytes.windows(4).any(|w| w == tag));
            }
            assert!(!bytes.windows(4).any(|w| w == b"mp4a"));
            // For the black-box decode: SAPFLOW_OPUS_EVIDENCE_OUT=<dir>.
            if let Ok(out) = std::env::var("SAPFLOW_OPUS_EVIDENCE_OUT") {
                let name = if with_video {
                    "server-recording-av-synthetic-video.mp4"
                } else {
                    "server-recording-audio.mp4"
                };
                std::fs::write(Path::new(&out).join(name), &bytes).expect("evidence copy");
            }
        }
    }

    async fn await_recording_state(scope: &crate::publish_observer::CallbackScope, expected: &str) {
        tokio::time::timeout(Duration::from_secs(3), async {
            while scope.observations.recording_state() != expected {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("bounded recording completion");
    }

    #[tokio::test]
    async fn unused_recorder_has_no_file_completion_or_failure_receipt() {
        let scratch = ScopedScratch::new("unused");
        let scope = crate::publish_observer::fixture_scope("a", 1, 1, 1);
        let (callbacks, receiver) = crate::callback::test_queue(scope.clone(), 1);
        let recorder = Recorder::start(&scratch.0, &scope.key().path, callbacks, 0);
        recorder.mark_incomplete(IncompleteReason::MediaLoss);
        drop(recorder);
        tokio::task::yield_now().await;
        assert_eq!(scope.observations.recording_state(), "never-started");
        assert_eq!(receiver.len(), 0);
        assert!(!scratch.0.join("live").exists());
    }

    #[tokio::test]
    async fn writer_refuses_missing_or_out_of_order_initialization_without_completion() {
        for part_before_init in [false, true] {
            let scratch = ScopedScratch::new("missing-init");
            let scope = crate::publish_observer::fixture_scope("a", 1, 1, 1);
            let (callbacks, receiver) = crate::callback::test_queue(scope.clone(), 1);
            let (callbacks, observation) = callbacks.for_recording().expect("writer");
            let (tx, rx) = mpsc::channel(2);
            if part_before_init {
                let (_, parts) = fixture_parts();
                tx.send(part_message(parts[0].clone()))
                    .await
                    .expect("first part");
            }
            drop(tx);
            write(
                scratch.0.clone(),
                scope.key().path.clone(),
                rx,
                callbacks,
                0,
                observation,
                recording_status(false),
            )
            .await;
            assert_eq!(receiver.len(), 0);
            assert_eq!(scope.observations.recording_state(), "never-started");
            assert!(!scratch.0.join("live").exists());
        }
    }

    #[tokio::test]
    async fn real_file_completion_is_synced_before_scoped_callback_and_keeps_old_identity() {
        let scratch = ScopedScratch::new("complete");
        let scope = crate::publish_observer::fixture_scope("a", 1, 11, 3);
        let (callbacks, mut receiver) = crate::callback::test_queue(scope.clone(), 4);
        let (tracks, parts) = fixture_parts();
        let expected = expected_file(&tracks, &parts);
        let mut recorder = Recorder::start(&scratch.0, &scope.key().path, callbacks.clone(), 0);
        recorder.feed(tracks, parts);
        assert_ne!(scope.observations.recording_state(), "finalised");
        drop(recorder); // Closes admission to the writer, not a success receipt.
        let replacement = crate::publish_observer::fixture_scope("a", 2, 22, 4);
        let _new_callbacks = callbacks.scoped(replacement);
        let queued = tokio::time::timeout(Duration::from_secs(3), receiver.recv())
            .await
            .expect("callback deadline")
            .expect("completion");
        let body: serde_json::Value = serde_json::from_slice(&queued.body).expect("JSON");
        assert_eq!(scope.observations.recording_state(), "finalised");
        assert_eq!(scope.observations.callback_state(), "pending");
        assert_eq!(body["event"], "recordSegmentComplete");
        assert_eq!(body["recordingState"], "finalised");
        assert_eq!(
            body["recordingTracks"],
            serde_json::json!({"hasVideo": true, "hasAudio": true})
        );
        assert_eq!(body["sessionId"], scope.key().session_id.as_str());
        assert_eq!(body["eventGeneration"], 1);
        assert_eq!(body["connectionEpoch"], 3);
        assert_eq!(body["recordingId"].as_str().expect("ID").len(), 32);
        let name = Path::new(body["segmentPath"].as_str().expect("path"))
            .file_name()
            .expect("recording name")
            .to_str()
            .expect("UTF-8");
        assert!(is_recording_name(name));
        assert!(name.ends_with(&format!(
            "-{}.mp4",
            body["recordingId"].as_str().expect("ID")
        )));
        let bytes = tokio::fs::read(body["segmentPath"].as_str().expect("path"))
            .await
            .expect("read synced file");
        assert!(bytes == expected, "the whole file, with its index");
        drop(queued); // Queue consumption alone is not HTTP acknowledgement.
        assert_eq!(scope.observations.callback_state(), "failed");
    }

    #[tokio::test]
    async fn real_low_space_and_create_failure_report_failure_without_file_publication() {
        for low_space in [true, false] {
            let scratch = ScopedScratch::new(if low_space {
                "low-space"
            } else {
                "create-failure"
            });
            let path = scratch.0.join("recordings");
            if !low_space {
                std::fs::write(&path, b"directory creation must fail").expect("file barrier");
            }
            let scope = crate::publish_observer::fixture_scope("a", 1, 1, 1);
            let (callbacks, receiver) = crate::callback::test_queue(scope.clone(), 2);
            let mut recorder = Recorder::start(
                &path,
                &scope.key().path,
                callbacks,
                if low_space { u64::MAX } else { 0 },
            );
            let (tracks, parts) = fixture_parts();
            recorder.feed(tracks, parts);
            drop(recorder);
            await_recording_state(&scope, "failed").await;
            assert_eq!(receiver.len(), 0);
            assert_eq!(scope.observations.counts().recordings_finalised, 0);
            assert!(!path.join("live/event-a").exists());
        }
    }

    #[test]
    fn actual_feed_queue_overflow_stops_admission_and_marks_incomplete() {
        let scope = crate::publish_observer::fixture_scope("a", 1, 1, 1);
        let (callbacks, _callbacks) = crate::callback::test_queue(scope.clone(), 2);
        let (_, observation) = callbacks.for_recording().expect("recording");
        let (sender, receiver) = mpsc::channel(2);
        let mut recorder = Recorder {
            tx: Some(sender),
            pending: None,
            started: false,
            initialization_id: None,
            last_part: None,
            observation,
            status: recording_status(false),
            budget: PartBudget::new(RETAINED_PART_BYTES, MAX_FILE_FRAGMENT_BYTES),
            path: scope.key().path.clone(),
        };
        let (tracks, parts) = fixture_parts();
        let first_id = parts[0].id;
        recorder.feed(tracks, parts);
        assert!(recorder.tx.is_none());
        assert!(recorder.status.state.load(Ordering::Acquire) & RecordingStatus::INCOMPLETE != 0);
        assert_eq!(receiver.len(), 2);
        assert_eq!(recorder.last_part(), Some(first_id));
        assert_eq!(scope.observations.recording_state(), "incomplete");
        assert_eq!(scope.observations.counts().recordings_finalised, 0);
    }

    #[test]
    fn byte_budget_counts_shared_references_through_dequeue_and_receiver_drop() {
        let (_, parts) = fixture_parts();
        let part = parts[0].clone();
        let size = part.data.len();
        let budget = PartBudget::new(size * 2, MAX_FILE_FRAGMENT_BYTES);
        let (sender, mut receiver) = mpsc::channel(2);
        for _ in 0..2 {
            let retained = budget.retain(part.clone()).expect("exact byte boundary");
            assert!(sender.try_send(Msg::Part(retained)).is_ok());
        }
        assert_eq!(budget.bytes.available_permits(), 0);
        assert!(matches!(budget.retain(part), Err(PartRefusal::Full)));
        let active = receiver.try_recv().expect("one active original");
        assert_eq!(
            budget.bytes.available_permits(),
            0,
            "dequeue keeps its charge"
        );
        drop(active);
        assert_eq!(budget.bytes.available_permits(), size);
        drop(receiver);
        assert_eq!(budget.bytes.available_permits(), size * 2);
    }

    #[test]
    fn failed_count_admission_returns_its_byte_reservation() {
        let (tracks, parts) = fixture_parts();
        let part = parts[0].clone();
        let size = part.data.len();
        for closed in [false, true] {
            let budget = PartBudget::new(size, MAX_FILE_FRAGMENT_BYTES);
            let (sender, receiver) = mpsc::channel(1);
            let mut receiver = Some(receiver);
            if closed {
                drop(receiver.take());
            } else {
                assert!(sender.try_send(Msg::Init(tracks.clone())).is_ok());
            }
            let retained = budget.retain(part.clone()).expect("reserved original");
            let refused = sender.try_send(Msg::Part(retained)).expect_err("refusal");
            assert_eq!(
                budget.bytes.available_permits(),
                0,
                "error still owns the part"
            );
            drop(refused);
            assert_eq!(budget.bytes.available_permits(), size);
        }
    }

    #[tokio::test]
    async fn active_write_keeps_byte_credit_until_completion_error_or_cancellation() {
        use tokio::io::AsyncReadExt;

        let (tracks, parts) = fixture_parts();
        let part = parts[0].clone();
        let size = part.data.len();
        assert!(size > 128);
        for mode in ["complete", "error", "cancel"] {
            let budget = PartBudget::new(size, MAX_FILE_FRAGMENT_BYTES);
            let (sender, mut receiver) = mpsc::channel(1);
            let retained = budget.retain(part.clone()).expect("retained original");
            assert!(sender.try_send(Msg::Part(retained)).is_ok());
            let Msg::Part(retained) = receiver.recv().await.expect("dequeued part") else {
                panic!("part");
            };
            assert_eq!(budget.bytes.available_permits(), 0);
            let (mut writer, mut reader) = tokio::io::duplex(64);
            let audio_rate = tracks.audio().map(|audio| audio.sample_rate);
            let task = tokio::spawn(async move {
                write_part(&mut writer, retained, audio_rate, &mut None, &mut index(0)).await
            });
            let mut first = [0; 1];
            tokio::time::timeout(Duration::from_secs(3), reader.read_exact(&mut first))
                .await
                .expect("writer enters real backpressure")
                .expect("first output byte");
            assert!(!task.is_finished());
            assert_eq!(
                budget.bytes.available_permits(),
                0,
                "active write stays charged"
            );
            match mode {
                "complete" => {
                    let mut rest = Vec::new();
                    tokio::time::timeout(Duration::from_secs(3), reader.read_to_end(&mut rest))
                        .await
                        .expect("bounded output drain")
                        .expect("output");
                    assert_eq!(rest.len() + 1, size);
                    assert_eq!(task.await.expect("writer task").expect("write"), part.span);
                }
                "error" => {
                    drop(reader);
                    assert!(task.await.expect("writer task").is_err());
                }
                "cancel" => {
                    task.abort();
                    assert!(task.await.expect_err("cancelled write").is_cancelled());
                }
                _ => unreachable!(),
            }
            assert_eq!(budget.bytes.available_permits(), size);
        }
    }

    #[tokio::test]
    async fn shared_backing_charge_follows_queued_and_active_writes_through_all_exits() {
        use tokio::io::AsyncReadExt;
        for mode in ["complete", "error", "cancel"] {
            let quota = Arc::new(sapflow_core::fragment::FragmentQuota::new(8 * 1024 * 1024));
            let mut ingest = sapflow_hls::TsIngest::with_fragment_quota(
                sapflow_hls::MuxerConfig::default(),
                quota.clone(),
            );
            for chunk in
                include_bytes!("../../sapflow-hls/tests/fixtures/testsrc-3s.ts").chunks(1316)
            {
                ingest
                    .push(chunk, SystemTime::UNIX_EPOCH)
                    .expect("generated bounded media");
            }
            let muxer = ingest.take_muxer().expect("bounded muxer");
            let audio_rate = muxer.audio().map(|audio| audio.sample_rate);
            let sapflow_hls::PartLookup::Found(part) = muxer.part(0) else {
                panic!("accepted part")
            };
            let size = part.data.len();
            let span = part.span;
            drop(muxer);
            drop(ingest);
            let charge = quota.used();
            assert!(
                charge >= size,
                "whole backing and initialization stay charged"
            );
            let budget = PartBudget::new(size, MAX_FILE_FRAGMENT_BYTES);
            let (sender, mut receiver) = mpsc::channel(1);
            assert!(
                sender
                    .try_send(Msg::Part(budget.retain(part).expect("recorder alias")))
                    .is_ok(),
                "queue part"
            );
            assert_eq!(quota.used(), charge, "queued original retains its charge");
            let Msg::Part(retained) = receiver.recv().await.expect("dequeue") else {
                panic!("part")
            };
            let (mut writer, mut reader) = tokio::io::duplex(64);
            let task = tokio::spawn(async move {
                write_part(&mut writer, retained, audio_rate, &mut None, &mut index(0)).await
            });
            let mut first = [0];
            tokio::time::timeout(Duration::from_secs(3), reader.read_exact(&mut first))
                .await
                .expect("writer backpressure")
                .expect("first byte");
            assert!(!task.is_finished());
            assert_eq!(
                quota.used(),
                charge,
                "active write retains original despite its rebased copy"
            );
            match mode {
                "complete" => {
                    let mut rest = Vec::new();
                    tokio::time::timeout(Duration::from_secs(3), reader.read_to_end(&mut rest))
                        .await
                        .expect("bounded drain")
                        .expect("remaining bytes");
                    assert_eq!(rest.len() + 1, size);
                    assert_eq!(task.await.expect("writer").expect("write"), span);
                }
                "error" => {
                    drop(reader);
                    assert!(task.await.expect("writer").is_err());
                }
                "cancel" => {
                    task.abort();
                    assert!(task.await.expect_err("cancelled").is_cancelled());
                }
                _ => unreachable!(),
            }
            assert_eq!(
                quota.used(),
                0,
                "final original owner releases once on {mode}"
            );
        }
    }

    #[tokio::test]
    async fn byte_refusal_drains_and_syncs_only_the_accepted_prefix() {
        for scoped in [false, true] {
            let scratch = ScopedScratch::new("byte-prefix");
            let scope = crate::publish_observer::fixture_scope("a", 1, 1, 1);
            let (callbacks, mut receiver) = if scoped {
                crate::callback::test_queue(scope.clone(), 2)
            } else {
                crate::callback::legacy_test_queue(2)
            };
            let (tracks, parts) = fixture_parts();
            let prefix = &parts[..2];
            let limit = prefix.iter().map(|part| part.data.len()).sum();
            let budget = PartBudget::new(limit, MAX_FILE_FRAGMENT_BYTES);
            let bytes = budget.bytes.clone();
            let mut recorder = Recorder::start_on_with_budget(
                &tokio::runtime::Handle::current(),
                &scratch.0,
                &scope.key().path,
                callbacks,
                0,
                budget,
            );
            // No await lets the producer fill the injected byte budget first.
            recorder.feed(tracks.clone(), parts[..3].to_vec());
            assert!(recorder.tx.is_none());
            assert_eq!(recorder.last_part(), Some(prefix[1].id));
            assert_eq!(bytes.available_permits(), 0);
            recorder.feed(tracks.clone(), vec![parts[2].clone()]);
            assert_eq!(recorder.last_part(), Some(prefix[1].id));
            drop(recorder);
            let queued = tokio::time::timeout(Duration::from_secs(3), receiver.recv())
                .await
                .expect("actual incomplete-prefix sync")
                .expect("one completion");
            let body: serde_json::Value = serde_json::from_slice(&queued.body).expect("JSON");
            if scoped {
                assert_eq!(body["recordingState"], "incomplete");
                assert_eq!(scope.observations.counts().recordings_finalised, 0);
            } else {
                assert_eq!(body["recordingState"], "incomplete");
            }
            let expected = expected_file(&tracks, prefix);
            let written = tokio::fs::read(body["segmentPath"].as_str().expect("path"))
                .await
                .expect("synced prefix");
            assert_eq!(written, expected);
            assert_eq!(bytes.available_permits(), limit);
            assert_eq!(receiver.len(), 0);
        }
    }

    #[tokio::test]
    async fn oversized_input_is_fatal_even_with_a_full_or_closed_count_queue() {
        for scoped in [false, true] {
            for closed in [false, true] {
                let scratch = ScopedScratch::new("fatal-size");
                let scope = crate::publish_observer::fixture_scope("a", 1, 1, 1);
                let (callbacks, callbacks_rx) = if scoped {
                    crate::callback::test_queue(scope.clone(), 2)
                } else {
                    crate::callback::legacy_test_queue(2)
                };
                let (callbacks, observation) = callbacks.for_recording().expect("writer");
                let (tracks, parts) = fixture_parts();
                let first = &parts[0];
                let size = first.data.len();
                let budget = PartBudget::new(size * 3, size);
                let bytes = budget.bytes.clone();
                let status = recording_status(false);
                let (sender, mut input) = mpsc::channel(2);
                let mut recorder = Recorder {
                    tx: Some(sender),
                    pending: None,
                    started: false,
                    initialization_id: None,
                    last_part: None,
                    observation: observation.clone(),
                    status: status.clone(),
                    budget,
                    path: scope.key().path.clone(),
                };
                recorder.feed(tracks.clone(), vec![first.clone()]);
                assert_eq!(input.len(), 2, "count queue is full");
                if closed {
                    input.close();
                }
                let oversized = Arc::new(Part {
                    initialization: first.initialization.clone(),
                    id: first.id + 1,
                    duration: first.duration,
                    span: first.span,
                    independent: first.independent,
                    recording_cut: None,
                    data: bytes::Bytes::from(vec![0; size + 1]),
                });
                recorder.feed(tracks, vec![oversized.clone()]);
                assert!(recorder.tx.is_none());
                assert!(status.is_fatal());
                assert_eq!(recorder.last_part(), Some(first.id));
                assert_eq!(
                    Arc::strong_count(&oversized),
                    1,
                    "oversized bytes are not retained"
                );
                assert_eq!(bytes.available_permits(), size * 2);
                drop(recorder);
                write(
                    scratch.0.clone(),
                    scope.key().path.clone(),
                    input,
                    callbacks,
                    0,
                    observation,
                    status,
                )
                .await;
                assert_eq!(bytes.available_permits(), size * 3);
                assert_eq!(callbacks_rx.len(), 0, "fatal files are never published");
                if scoped {
                    assert_eq!(scope.observations.recording_state(), "failed");
                    assert_eq!(scope.observations.counts().recordings_failed, 1);
                    assert_eq!(scope.observations.counts().recordings_finalised, 0);
                }
            }
        }
    }

    #[tokio::test]
    async fn a_legacy_recording_with_a_gap_reports_the_incomplete_reason() {
        let scratch = ScopedScratch::new("legacy-gap");
        let path = StreamPath::parse("live/event-a").expect("path");
        let (callbacks, mut receiver) = crate::callback::legacy_test_queue(2);
        let (sender, input) = mpsc::channel(2);
        let (tracks, mut parts) = fixture_parts();
        assert!(sender.try_send(Msg::Init(tracks)).is_ok());
        assert!(sender.try_send(part_message(parts.remove(0))).is_ok());
        drop(sender);
        // An SRT timeout or dropped packets mark the recording incomplete.
        let status = recording_status(true);
        write(scratch.0.clone(), path, input, callbacks, 0, None, status).await;
        let queued = receiver.try_recv().expect("recordSegmentComplete");
        let body: serde_json::Value = serde_json::from_slice(&queued.body).expect("JSON");
        assert_eq!(body["event"], "recordSegmentComplete");
        assert_eq!(body["recordingState"], "incomplete");
        assert_eq!(body["recordingReason"], "media-loss");
        assert!(
            std::fs::metadata(body["segmentPath"].as_str().expect("path"))
                .expect("file")
                .len()
                > 0
        );
    }

    #[tokio::test]
    async fn synced_incomplete_prefix_is_distinguished_and_rebase_failure_publishes_nothing() {
        for invalid in [false, true] {
            let scratch = ScopedScratch::new(if invalid {
                "bad-fragment"
            } else {
                "partial-prefix"
            });
            let scope = crate::publish_observer::fixture_scope("a", 1, 1, 1);
            let (callbacks, mut receiver) = crate::callback::test_queue(scope.clone(), 2);
            let (callbacks, observation) = callbacks.for_recording().expect("recording");
            let (sender, input) = mpsc::channel(2);
            let (tracks, mut parts) = fixture_parts();
            let part = parts.remove(0);
            let part = if invalid {
                Arc::new(Part {
                    initialization: part.initialization.clone(),
                    id: part.id,
                    duration: part.duration,
                    span: part.span,
                    independent: part.independent,
                    recording_cut: part.recording_cut,
                    data: bytes::Bytes::from_static(b"invalid-moof"),
                })
            } else {
                part
            };
            assert!(sender.try_send(Msg::Init(tracks)).is_ok());
            assert!(sender.try_send(part_message(part)).is_ok());
            drop(sender);
            let status = recording_status(!invalid);
            if !invalid {
                observation.as_ref().expect("observation").incomplete();
            }
            write(
                scratch.0.clone(),
                scope.key().path.clone(),
                input,
                callbacks,
                0,
                observation,
                status,
            )
            .await;
            if invalid {
                assert_eq!(scope.observations.recording_state(), "failed");
                assert!(receiver.try_recv().is_err());
            } else {
                let body: serde_json::Value =
                    serde_json::from_slice(&receiver.try_recv().expect("partial completion").body)
                        .expect("JSON");
                assert_eq!(
                    body["recordingTracks"],
                    serde_json::json!({"hasVideo": true, "hasAudio": true})
                );
                assert_eq!(body["recordingState"], "incomplete");
                assert_eq!(scope.observations.recording_state(), "incomplete");
                assert_eq!(scope.observations.counts().recordings_finalised, 0);
                assert!(
                    std::fs::metadata(body["segmentPath"].as_str().expect("path"))
                        .expect("synced prefix")
                        .len()
                        > 0
                );
            }
        }
    }

    #[derive(Default)]
    struct FaultFile {
        data: std::io::Cursor<Vec<u8>>,
        /// The kind of call that fails; for "hang", syncs never end.
        fault: &'static str,
        /// How many of those calls succeed first.
        passes: usize,
        calls: Vec<&'static str>,
    }
    impl FaultFile {
        /// Records a call, and whether it is to fail.
        fn fails(&mut self, call: &'static str) -> bool {
            self.calls.push(call);
            let made = self.calls.iter().filter(|made| **made == call).count();
            self.fault == call && made > self.passes
        }
    }
    impl tokio::io::AsyncWrite for FaultFile {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            bytes: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let this = self.get_mut();
            std::task::Poll::Ready(if this.fails("write") {
                Err(std::io::Error::other("write fault"))
            } else {
                std::io::Write::write(&mut this.data, bytes)
            })
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let this = self.get_mut();
            std::task::Poll::Ready(if this.fails("flush") {
                Err(std::io::Error::other("flush fault"))
            } else {
                Ok(())
            })
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }
    impl tokio::io::AsyncSeek for FaultFile {
        fn start_seek(
            self: std::pin::Pin<&mut Self>,
            position: std::io::SeekFrom,
        ) -> std::io::Result<()> {
            let this = self.get_mut();
            if this.fails("seek") {
                Err(std::io::Error::other("seek fault"))
            } else {
                std::io::Seek::seek(&mut this.data, position).map(|_| ())
            }
        }
        fn poll_complete(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<u64>> {
            std::task::Poll::Ready(Ok(self.get_mut().data.position()))
        }
    }
    impl RecordingFile for FaultFile {
        async fn truncate_recording(&mut self, len: u64) -> std::io::Result<()> {
            self.calls.push("truncate");
            let len = usize::try_from(len).expect("test file length");
            self.data.get_mut().truncate(len);
            Ok(())
        }
        async fn sync_recording(&mut self) -> std::io::Result<()> {
            if self.fails("sync") {
                return Err(std::io::Error::other("sync fault"));
            }
            if self.fault == "hang" {
                std::future::pending::<()>().await;
            }
            Ok(())
        }
    }

    #[test]
    fn checkpoint_attempts_coalesce_loss_bursts_and_refresh_coverage() {
        let start = Instant::now();
        let mut pacing = CheckpointPacing {
            dirty: true,
            ..Default::default()
        };
        assert!(pacing.due(start));
        // Repeated cuts and failed stores both leave dirty set.
        assert!(!pacing.due(start + Duration::from_millis(1999)));
        assert!(pacing.due(start + Duration::from_secs(2)));
        pacing.dirty = false;
        assert!(!pacing.due(start + Duration::from_secs(31)));
        assert!(pacing.due(start + Duration::from_secs(32)));
        pacing.dirty = true;
        assert!(!pacing.due(start + Duration::from_secs(33)));
        assert!(pacing.due(start + Duration::from_secs(34)));
    }

    #[tokio::test]
    async fn no_checkpoint_is_written_after_a_media_flush_or_sync_fault() {
        use crate::recording_outbox::tests::{Scratch, legacy};
        let scratch = Scratch::new("checkpoint-sync");
        let outbox = Arc::new(Outbox::open(&scratch.0).expect("outbox"));
        let initial = legacy("live/event-a/100.mp4");
        let handle = OutboxEntry::open(outbox.clone(), initial.clone()).await;
        for fault in ["flush", "sync"] {
            let mut file = FaultFile {
                data: std::io::Cursor::new(Vec::new()),
                fault,
                ..FaultFile::default()
            };
            let gaps = [RecordingGap::bounded(900, Some(200))];
            assert!(
                checkpoint_timeline(&mut file, &handle, 5, 1100, &gaps)
                    .await
                    .is_err()
            );
            assert_eq!(file.calls.first(), Some(&"flush"));
            assert_eq!(file.calls.last(), Some(&fault));
            let names = outbox.list(1).expect("list").0;
            assert_eq!(outbox.read(&names[0]).expect("entry").0, initial);
        }
    }

    #[tokio::test]
    async fn closed_receiver_orders_fatal_input_before_or_after_synced_publication() {
        for scoped in [false, true] {
            for fatal_first in [false, true] {
                let scope = crate::publish_observer::fixture_scope("a", 1, 1, 1);
                let (callbacks, mut callback_rx) = if scoped {
                    crate::callback::test_queue(scope.clone(), 2)
                } else {
                    crate::callback::legacy_test_queue(2)
                };
                let (callbacks, observation) = callbacks.for_recording().expect("writer");
                let (tracks, parts) = fixture_parts();
                let first = &parts[0];
                let size = first.data.len();
                let status = recording_status(false);
                let (sender, mut input) = mpsc::channel(2);
                let mut recorder = Recorder {
                    tx: Some(sender),
                    pending: None,
                    started: false,
                    initialization_id: None,
                    last_part: None,
                    observation: observation.clone(),
                    status: status.clone(),
                    budget: PartBudget::new(size * 3, size),
                    path: scope.key().path.clone(),
                };
                recorder.feed(tracks.clone(), vec![first.clone()]);
                assert!(matches!(input.try_recv(), Ok(Msg::Init(_))));
                let Ok(Msg::Part(retained)) = input.try_recv() else {
                    panic!("accepted prefix");
                };
                let init = init_segment_for_tracks(tracks.video(), tracks.audio(), Duration::ZERO)
                    .expect("init");
                let final_init =
                    init_segment_for_tracks(tracks.video(), tracks.audio(), first.span)
                        .expect("final init");
                let mut file = FaultFile {
                    data: std::io::Cursor::new(Vec::new()),
                    fault: "none",
                    ..FaultFile::default()
                };
                file.write_all(&init).await.expect("init write");
                let mut index = index(init.len());
                write_part(
                    &mut file,
                    retained,
                    tracks.audio().map(|audio| audio.sample_rate),
                    &mut None,
                    &mut index,
                )
                .await
                .expect("accepted prefix write");
                // Model low-space shutdown: the writer closes its receiver
                // while the producer can still hold a sender and call feed.
                input.close();
                assert!(status.mark_incomplete(IncompleteReason::DiskLow));
                if let Some(observation) = &observation {
                    observation.incomplete();
                }
                finalise_file(&mut file, init.len(), &final_init)
                    .await
                    .expect("header, flush and sync precede publication");
                assert!(file.calls.ends_with(&["seek", "write", "flush", "sync"]));
                let oversized = Arc::new(Part {
                    initialization: first.initialization.clone(),
                    id: first.id + 1,
                    duration: first.duration,
                    span: first.span,
                    independent: first.independent,
                    recording_cut: None,
                    data: bytes::Bytes::from(vec![0; size + 1]),
                });
                if fatal_first {
                    recorder.feed(tracks.clone(), vec![oversized.clone()]);
                }
                let decision = status.try_commit();
                if !fatal_first {
                    recorder.feed(tracks.clone(), vec![oversized]);
                    recorder.mark_incomplete(IncompleteReason::MediaLoss);
                    assert!(!status.is_fatal(), "committed input decisions are frozen");
                }
                let receipt = WriteReceipt {
                    observation,
                    completed: false,
                };
                if let Some(complete) = decision {
                    assert!(!complete, "the synced low-space prefix stays incomplete");
                    publish_recording(
                        &mut file,
                        Written {
                            receipt,
                            complete,
                            reason: status.reason(),
                            duration: first.span,
                            tracks: RecordingTracks::AudioVideo,
                            gaps: vec![],
                            index: index.finish(&final_init),
                        },
                        &callbacks,
                        &scope.key().path,
                        Path::new("recording.mp4"),
                        None,
                    )
                    .await;
                    assert_eq!(kinds(&file.data.into_inner()), ["ftyp", "mdat", "moov"]);
                } else {
                    drop(receipt);
                }
                if fatal_first {
                    assert_eq!(callback_rx.len(), 0);
                    if scoped {
                        assert_eq!(scope.observations.recording_state(), "failed");
                    }
                } else {
                    let queued = callback_rx.try_recv().expect("committed completion");
                    let body: serde_json::Value =
                        serde_json::from_slice(&queued.body).expect("JSON");
                    if scoped {
                        assert_eq!(body["recordingState"], "incomplete");
                        assert_eq!(scope.observations.recording_state(), "incomplete");
                        assert_eq!(scope.observations.counts().recordings_failed, 0);
                    } else {
                        assert_eq!(body["recordingState"], "incomplete");
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn finalisation_requires_header_write_flush_and_sync_and_faults_never_publish() {
        for fault in ["seek", "write", "flush", "sync", "header", "none"] {
            let scope = crate::publish_observer::fixture_scope("a", 1, 1, 1);
            let (callbacks, receiver) = crate::callback::test_queue(scope.clone(), 2);
            let (callbacks, observation) = callbacks.for_recording().expect("recording");
            let observation = observation.expect("scoped");
            observation.active();
            observation.finalising();
            let mut guard = WriteReceipt {
                observation: Some(observation.clone()),
                completed: false,
            };
            let mut file = FaultFile {
                data: std::io::Cursor::new(b"old-headmedia".to_vec()),
                fault,
                ..FaultFile::default()
            };
            let result = finalise_file(
                &mut file,
                if fault == "header" { 99 } else { 8 },
                b"new-head",
            )
            .await;
            if result.is_ok() {
                observation.finalised();
                guard.completed = true;
                assert_eq!(file.calls, ["seek", "write", "flush", "sync"]);
                assert_eq!(file.data.into_inner().as_slice(), b"new-headmedia");
            }
            drop(guard);
            callbacks.send(
                &scope.key().path,
                StreamEvent::RecordSegmentComplete {
                    segment_path: "/fixture/recording.mp4".into(),
                    duration_secs: 1.0,
                    recording_tracks: RecordingTracks::AudioVideo,
                },
            );
            if fault == "none" {
                assert_eq!(scope.observations.recording_state(), "finalised");
                assert_eq!(receiver.len(), 1);
            } else {
                assert!(result.is_err());
                assert_eq!(scope.observations.recording_state(), "failed");
                assert_eq!(scope.observations.counts().recordings_finalised, 0);
                assert_eq!(receiver.len(), 0);
            }
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sapflow-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[tokio::test]
    async fn expiry_only_touches_old_recordings() {
        let dir = scratch("expire");
        let ev = dir.join("live/event-a");
        std::fs::create_dir_all(&ev).expect("mkdir");
        let scoped = "100-0123456789abcdef0123456789abcdef.mp4";
        let near_match = "100-0123456789abcdef0123456789abcdeg.mp4";
        for f in ["100.mp4", scoped, near_match, "notes.txt", "200.mp4.tmp"] {
            std::fs::write(ev.join(f), b"x").expect("write");
        }
        let later = SystemTime::now() + Duration::from_secs(3600);
        assert_eq!(expire(&dir, Duration::from_secs(7200), later).await, 0);
        assert_eq!(expire(&dir, Duration::from_secs(60), later).await, 2);
        assert!(!ev.join("100.mp4").exists() && !ev.join(scoped).exists());
        assert!(ev.join(near_match).exists());
        assert!(ev.join("notes.txt").exists() && ev.join("200.mp4.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn space_check() {
        let dir = std::env::temp_dir();
        assert!(space_ok(&dir, 0).await);
        assert!(space_ok(&dir, 1).await);
        assert!(!space_ok(&dir, u64::MAX).await);
        let scratch = ScopedScratch::new("unknown-space");
        assert!(!space_ok(&scratch.0.join("missing"), 1).await);
    }

    #[tokio::test]
    async fn create_never_overwrites() {
        let dir = scratch("create");
        let p = StreamPath::parse("live/event-a").expect("path");
        let (a, _) = create(&dir, &p, 1000).await.expect("first");
        let (b, _) = create(&dir, &p, 1000).await.expect("second");
        assert!(a.ends_with("live/event-a/1000.mp4"));
        assert!(b.ends_with("live/event-a/1001.mp4"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn scoped_epochs_share_the_real_start_without_overwrite_or_sixty_file_limit() {
        let scratch = ScopedScratch::new("scoped-create");
        let path = StreamPath::parse("live/event-a").expect("path");
        let first_id = format!("{:032x}", 1);
        let (first, mut file) = create_scoped(&scratch.0, &path, 1000, &first_id)
            .await
            .expect("first recording");
        file.write_all(b"generated-prefix").await.expect("write");
        file.flush().await.expect("flush");
        drop(file);
        assert!(
            create_scoped(&scratch.0, &path, 1000, &first_id)
                .await
                .is_none(),
            "a repeated callback identity cannot replace its file"
        );
        assert_eq!(
            tokio::fs::read(&first).await.expect("existing bytes"),
            b"generated-prefix"
        );
        for value in 2..=64 {
            let id = format!("{value:032x}");
            let (file_path, file) = create_scoped(&scratch.0, &path, 1000, &id)
                .await
                .expect("distinct epoch in the same second");
            drop(file);
            assert!(file_path.ends_with(format!("live/event-a/1000-{id}.mp4")));
        }
        assert!(
            create_scoped(&scratch.0, &path, 1000, "../invalid")
                .await
                .is_none()
        );
    }

    /// A real writer with an outbox, ended by a decided failure: a part
    /// that does not rebase, or input marked fatal. Its entry, written
    /// `open` before the file, must go: such a file owes the app nothing,
    /// and a next start must not report it `server-interrupted`.
    #[tokio::test]
    async fn a_decided_writer_failure_removes_its_outbox_entry() {
        for fatal in [false, true] {
            let scratch = crate::recording_outbox::tests::Scratch::new("discard");
            let outbox = Arc::new(Outbox::open(&scratch.0).expect("outbox"));
            let (callbacks, mut queue) = crate::callback::legacy_test_queue(4);
            let callbacks = callbacks.with_outbox(outbox.clone());
            let (sender, input) = mpsc::channel(4);
            let (tracks, mut parts) = fixture_parts();
            let part = parts.remove(0);
            let part = if fatal {
                part
            } else {
                Arc::new(Part {
                    initialization: part.initialization.clone(),
                    id: part.id,
                    duration: part.duration,
                    span: part.span,
                    independent: part.independent,
                    recording_cut: part.recording_cut,
                    data: bytes::Bytes::from_static(b"invalid-moof"),
                })
            };
            assert!(sender.try_send(Msg::Init(tracks)).is_ok());
            assert!(sender.try_send(part_message(part)).is_ok());
            drop(sender);
            let status = recording_status(false);
            if fatal {
                assert!(status.mark_fatal());
            }
            let path = StreamPath::parse("live/event-a").expect("path");
            write(scratch.0.clone(), path, input, callbacks, 0, None, status).await;
            assert!(queue.try_recv().is_err(), "no completion");
            let file = std::fs::read_dir(scratch.0.join("live/event-a"))
                .expect("the file was created")
                .count();
            assert_eq!(file, 1, "the file stays; fatal={fatal}");
            assert!(
                outbox.list(10).expect("list").0.is_empty(),
                "the entry is removed; fatal={fatal}"
            );
        }
    }

    /// A scoped completion whose body is refused (here its path is not the
    /// scope's) removes its entry before the writer returns, and never
    /// writes it `finished`: nothing is owed for it later.
    /// A synced fragmented recording, and the index for it.
    fn synced(file: &mut FaultFile) -> (Vec<u8>, HeldIndex) {
        let (tracks, parts) = fixture_parts();
        let duration = parts.iter().map(|part| part.span).sum();
        let header = tracks.recording_init(duration).expect("recording header");
        let mut index = index(header.len());
        let mut data = header.to_vec();
        let mut origin = None;
        for part in &parts {
            let fragment = rebase_part_for_file(&part.data, tracks.audio_rate(), &mut origin)
                .expect("recording fragment");
            index.add(&fragment);
            data.extend_from_slice(&fragment);
        }
        file.data = std::io::Cursor::new(data.clone());
        (data, index.finish(&header).expect("recording index"))
    }

    #[tokio::test]
    async fn an_index_that_cannot_be_written_leaves_a_recording_that_plays() {
        // Until the header is switched, whatever fails gives the old file back.
        for (fault, passes) in [
            ("seek", 0),
            ("write", 0),
            ("flush", 0),
            ("sync", 0),
            ("seek", 1),
        ] {
            let mut file = FaultFile {
                fault,
                passes,
                ..FaultFile::default()
            };
            let (before, index) = synced(&mut file);
            write_index(&mut file, &index.tail)
                .await
                .expect_err("a faulty disk");
            assert!(
                file.data.get_ref() == &before,
                "{fault} after {passes}: the file as it was"
            );
        }
        // From the switch on either header may be there: both need the index
        // kept, so nothing is cut off.
        for (fault, switched) in [("write", false), ("flush", true), ("sync", true)] {
            let mut file = FaultFile {
                fault,
                passes: 1,
                ..FaultFile::default()
            };
            let (mut whole, index) = synced(&mut file);
            write_index(&mut file, &index.tail)
                .await
                .expect_err("a faulty disk");
            whole.extend_from_slice(&index.tail.append);
            if switched {
                let at = usize::try_from(index.tail.switch_at).expect("header offset");
                whole[at..at + 16].copy_from_slice(&index.tail.switch);
                assert_eq!(kinds(&whole), ["ftyp", "mdat", "moov"]);
            } else {
                assert_eq!(kinds(&whole)[..3], ["ftyp", "moov", "moof"]);
                assert_eq!(kinds(&whole).last().expect("a box"), "free");
            }
            assert!(!file.calls.contains(&"truncate"), "{fault}");
            assert!(file.data.get_ref() == &whole, "{fault}");
        }
    }

    #[tokio::test]
    async fn an_index_is_not_added_to_a_file_of_another_length() {
        for longer in [false, true] {
            let mut file = FaultFile::default();
            let (mut data, index) = synced(&mut file);
            if longer {
                data.push(0);
            } else {
                data.pop();
            }
            file.data = std::io::Cursor::new(data.clone());
            let error = write_index(&mut file, &index.tail)
                .await
                .expect_err("not the file that was written");
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
            assert!(file.data.get_ref() == &data, "untouched");
        }
    }

    /// Starts a recording of the fixture under `callbacks` and waits until
    /// its outbox entry is there. The fixture comes back with it.
    async fn recording_with_entry(
        dir: &Path,
        outbox: &Outbox,
        path: &StreamPath,
        callbacks: Callbacks,
    ) -> (Recorder, Tracks, Vec<Arc<Part>>) {
        let (tracks, parts) = fixture_parts();
        let mut recorder = Recorder::start(dir, path, callbacks, 0);
        recorder.feed(tracks.clone(), parts.clone());
        tokio::time::timeout(Duration::from_secs(3), async {
            while outbox.list(10).expect("list").0.is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("entry written");
        (recorder, tracks, parts)
    }

    #[tokio::test]
    async fn a_recording_is_indexed_only_once_its_outcome_is_certain_to_be_stored() {
        // A next start that found the entry still `open` would measure the
        // file by its fragments.
        for fault in ["none", "write", "directory"] {
            let scratch = crate::recording_outbox::tests::Scratch::new("index-order");
            let outbox = Arc::new(Outbox::open(&scratch.0).expect("outbox"));
            let scope = crate::publish_observer::fixture_scope("a", 1, 11, 3);
            let (callbacks, mut queue) = crate::callback::test_queue(scope.clone(), 4);
            let callbacks = callbacks.with_outbox(outbox.clone());
            let path = &scope.key().path;
            let (recorder, tracks, parts) =
                recording_with_entry(&scratch.0, &outbox, path, callbacks).await;
            outbox.fail_writes.store(fault == "write", Ordering::SeqCst);
            outbox
                .fail_directory_sync
                .store(fault == "directory", Ordering::SeqCst);
            drop(recorder);
            let queued = tokio::time::timeout(Duration::from_secs(3), queue.recv())
                .await
                .expect("callback deadline")
                .expect("completion");
            let body: serde_json::Value = serde_json::from_slice(&queued.body).expect("JSON");
            assert_eq!(body["recordingState"], "finalised", "{fault}");
            assert_eq!(scope.observations.recording_state(), "finalised");
            let file = std::fs::read(body["segmentPath"].as_str().expect("path"))
                .expect("finished recording");
            let (names, _) = outbox.list(10).expect("list");
            let finished = outbox.read(&names[0]).expect("entry").0.finished;
            if fault == "none" {
                assert!(finished.is_some());
                assert!(file == expected_file(&tracks, &parts), "indexed");
            } else {
                assert_eq!(finished.is_some(), fault == "directory");
                assert_eq!(kinds(&file)[..3], ["ftyp", "moov", "moof"], "{fault}");
                assert_eq!(kinds(&file).last().expect("a box"), "mdat", "{fault}");
            }
        }
    }

    #[tokio::test]
    async fn a_stop_while_indexing_leaves_the_outcome_stored_and_the_file_playable() {
        let scratch = crate::recording_outbox::tests::Scratch::new("index-stop");
        let outbox = Arc::new(Outbox::open(&scratch.0).expect("outbox"));
        let scope = crate::publish_observer::fixture_scope("a", 1, 11, 3);
        let (callbacks, mut queue) = crate::callback::test_queue(scope.clone(), 4);
        let callbacks = callbacks.with_outbox(outbox.clone());
        let (callbacks, observation) = callbacks.for_recording().expect("recording");
        let observation = observation.expect("scoped");
        observation.active();
        observation.finalising();
        let scoped = callbacks
            .recovery_identity(observation.id())
            .expect("a sequence to reserve");
        let name = format!("live/event-a/100-{}.mp4", observation.id());
        let entry = OutboxEntry::open(
            outbox.clone(),
            Entry::new(name, true, true, Some(48_000), scoped),
        )
        .await;
        let mut file = FaultFile {
            fault: "hang",
            ..FaultFile::default()
        };
        let (mut whole, index) = synced(&mut file);
        whole.extend_from_slice(&index.tail.append);
        let written = Written {
            receipt: WriteReceipt {
                observation: Some(observation),
                completed: false,
            },
            complete: true,
            reason: None,
            duration: Duration::from_secs(3),
            tracks: RecordingTracks::AudioVideo,
            gaps: vec![],
            index: Ok(index),
        };
        let (path, file_path) = (&scope.key().path, Path::new("recording.mp4"));
        tokio::time::timeout(
            Duration::from_millis(500),
            publish_recording(&mut file, written, &callbacks, path, file_path, Some(entry)),
        )
        .await
        .expect_err("the index never reaches the disk");
        assert_eq!(queue.len(), 0, "nobody is told of a file that may change");
        assert_ne!(scope.observations.recording_state(), "finalised");
        assert!(file.data.get_ref() == &whole, "the old header still stands");
        let (names, _) = outbox.list(10).expect("list");
        let stored = outbox.read(&names[0]).expect("entry").0;
        assert!(
            stored.finished.expect("the outcome").complete,
            "the next start reports it, without measuring the file"
        );
        assert!(queue.try_recv().is_err());
    }

    #[tokio::test]
    async fn an_index_past_the_shared_limit_is_given_up_and_the_recording_goes_on() {
        let (_, parts) = fixture_parts();
        let shared = Arc::new(Semaphore::new(1));
        let mut first = BoundedIndex::new(100, Some(48_000), shared.clone());
        let mut second = BoundedIndex::new(100, Some(48_000), shared.clone());
        first.add(&parts[0].data);
        assert_eq!(shared.available_permits(), 0, "one step is enough");
        second.add(&parts[0].data);
        assert_eq!(second.tables.bytes(), 0, "its tables are gone");
        assert_eq!(
            second.finish(&[]).err(),
            Some(IndexRefusal::TooLarge),
            "and it says why"
        );
        assert_eq!(shared.available_permits(), 0, "the first keeps its share");
        drop(first);
        assert_eq!(shared.available_permits(), 1);

        // The real writer gives its share back, and does without one.
        for shares in [1, 0] {
            let limits = Arc::new(RecordingLimits::new(1));
            let all = limits.index.available_permits();
            let taken = u32::try_from(all - shares).expect("limit");
            let others = limits.index.clone().try_acquire_many_owned(taken);
            let others = others.expect("the whole limit is free");
            let scratch = ScopedScratch::new("index-share");
            let scope = crate::publish_observer::fixture_scope("a", 1, 1, 1);
            let (callbacks, mut receiver) = crate::callback::test_queue(scope.clone(), 2);
            let path = &scope.key().path;
            let mut recorder =
                RecorderFactory::new(&scratch.0, path, callbacks, 0, limits.clone()).start();
            let (tracks, parts) = fixture_parts();
            recorder.feed(tracks.clone(), parts.clone());
            drop(recorder);
            let queued = tokio::time::timeout(Duration::from_secs(3), receiver.recv())
                .await
                .expect("callback deadline")
                .expect("completion");
            let body: serde_json::Value = serde_json::from_slice(&queued.body).expect("JSON");
            assert_eq!(body["recordingState"], "finalised");
            let file = std::fs::read(body["segmentPath"].as_str().expect("path"))
                .expect("finished recording");
            if shares == 1 {
                assert!(file == expected_file(&tracks, &parts), "indexed");
            } else {
                assert_eq!(kinds(&file)[..3], ["ftyp", "moov", "moof"]);
            }
            drop(others);
            assert_eq!(limits.index.available_permits(), all);
        }
    }

    #[tokio::test]
    async fn a_refused_completion_removes_its_entry_before_returning() {
        let scratch = crate::recording_outbox::tests::Scratch::new("refused-body");
        let outbox = Arc::new(Outbox::open(&scratch.0).expect("outbox"));
        let scope = crate::publish_observer::fixture_scope("a", 1, 11, 3);
        let (callbacks, mut queue) = crate::callback::test_queue(scope.clone(), 4);
        let callbacks = callbacks.with_outbox(outbox.clone());
        let (callbacks, observation) = callbacks.for_recording().expect("recording");
        let observation = observation.expect("scoped");
        observation.active();
        let scoped = callbacks
            .recovery_identity(observation.id())
            .expect("a sequence to reserve");
        let file = format!("live/event-a/100-{}.mp4", observation.id());
        let entry = OutboxEntry::open(
            outbox.clone(),
            Entry::new(file, true, true, Some(48_000), scoped),
        )
        .await;
        assert_eq!(outbox.list(10).expect("list").0.len(), 1);
        let mut file = FaultFile {
            data: std::io::Cursor::new(Vec::new()),
            fault: "none",
            ..FaultFile::default()
        };
        publish_recording(
            &mut file,
            Written {
                receipt: WriteReceipt {
                    observation: Some(observation),
                    completed: false,
                },
                complete: true,
                reason: None,
                duration: Duration::from_secs(1),
                tracks: RecordingTracks::AudioVideo,
                gaps: vec![],
                index: Err(IndexRefusal::EmptyTrack),
            },
            &callbacks,
            &StreamPath::parse("live/event-b").expect("another path"),
            Path::new("recording.mp4"),
            Some(entry),
        )
        .await;
        assert!(queue.try_recv().is_err(), "nothing queued");
        assert!(
            outbox.list(10).expect("list").0.is_empty(),
            "removed, and awaited, before the writer returns"
        );
        assert_eq!(scope.observations.callback_state(), "failed");
    }

    /// With an entry, the live completion carries the sequence reserved at
    /// the file's start, so a recovered resend is the same body.
    #[tokio::test]
    async fn a_live_completion_with_an_entry_uses_its_reserved_sequence() {
        let scratch = crate::recording_outbox::tests::Scratch::new("reserved");
        let outbox = Arc::new(Outbox::open(&scratch.0).expect("outbox"));
        let scope = crate::publish_observer::fixture_scope("a", 1, 11, 3);
        let (callbacks, mut queue) = crate::callback::test_queue(scope.clone(), 8);
        let callbacks = callbacks.with_outbox(outbox.clone());
        let (tracks, parts) = fixture_parts();
        let mut recorder = Recorder::start(&scratch.0, &scope.key().path, callbacks.clone(), 0);
        recorder.feed(tracks, parts);
        // Telemetry after the file's start takes later sequences.
        tokio::time::timeout(Duration::from_secs(3), async {
            while outbox.list(10).expect("list").0.is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("entry written");
        callbacks.send(&scope.key().path, StreamEvent::Unpublish);
        drop(recorder);
        let mut completion = None;
        let mut unpublish = None;
        for _ in 0..2 {
            let queued = tokio::time::timeout(Duration::from_secs(3), queue.recv())
                .await
                .expect("deadline")
                .expect("event");
            let body: serde_json::Value = serde_json::from_slice(&queued.body).expect("JSON");
            if body["event"] == "recordSegmentComplete" {
                completion = Some(body);
            } else {
                unpublish = Some(body);
            }
        }
        let (completion, unpublish) = (
            completion.expect("completion"),
            unpublish.expect("unpublish"),
        );
        assert_eq!(
            completion["eventSequence"], 1,
            "reserved at the file's start"
        );
        assert_eq!(
            unpublish["eventSequence"], 2,
            "no gap: live sequences go on"
        );
        let (names, _) = outbox.list(10).expect("list");
        let stored = outbox.read(&names[0]).expect("entry").0;
        assert_eq!(stored.scoped.expect("scoped").event_sequence, 1);
    }
}
