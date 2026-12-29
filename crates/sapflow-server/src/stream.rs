//! Live streams: one per publishing encoder, shared by ingest and HTTP.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use sapflow_core::StreamPath;
use sapflow_core::delivery::Delivery;
use sapflow_core::limits::{PublicationPermit, PublicationQuota};
use sapflow_core::residency::{PresentationPermit, PresentationQuota, default_presentation_limit};
use sapflow_hls::muxer::{Entry, Part};
use sapflow_hls::{
    EsIngest, FlvIngest, IngestError, Muxer, MuxerConfig, PartLookup, TsIngest, Update, playlist,
};

use crate::callback::Callbacks;
use crate::recorder::{IncompleteReason, Recorder, RecorderFactory};
use crate::roll_budget::{Roll, RollBudget, RollLimit};
use tokio::sync::watch;

pub struct LiveStream {
    pub path: StreamPath,
    cfg: MuxerConfig,
    state: Mutex<State>,
    session: Mutex<Session>,
    #[cfg(test)]
    pub(crate) panic_on_finish: AtomicBool,
    #[cfg(test)]
    pub(crate) panic_on_roll: AtomicBool,
    version: watch::Sender<u64>,
    fragments: Budget,
    /// When the stream was first claimed, for [`STARTING_FOR`].
    claimed: Instant,
    // Drop after cached state and session: reservation follows the final stream
    // owner, including publications, grace tasks and parked viewer requests.
    _presentation_permit: PresentationPermit,
}

/// Frozen nonempty track configs for one recorder initialization epoch.
/// Video is AVC, HEVC or AV1; audio is AAC or Opus.
#[derive(Clone)]
pub struct Tracks {
    video: Option<sapflow_hls::codec::VideoConfig>,
    audio: Option<sapflow_hls::codec::AudioConfig>,
}

impl Tracks {
    /// AAC-only constructor kept for the existing recorder tests.
    #[cfg(test)]
    pub fn new(
        video: Option<sapflow_hls::codec::H264Config>,
        audio: Option<sapflow_hls::codec::AacConfig>,
    ) -> Option<Self> {
        Self::with_audio(video, audio.map(sapflow_hls::codec::AudioConfig::Aac))
    }

    pub fn with_audio(
        video: Option<sapflow_hls::codec::H264Config>,
        audio: Option<sapflow_hls::codec::AudioConfig>,
    ) -> Option<Self> {
        Self::with_configs(video.map(sapflow_hls::codec::VideoConfig::H264), audio)
    }

    pub fn with_configs(
        video: Option<sapflow_hls::codec::VideoConfig>,
        audio: Option<sapflow_hls::codec::AudioConfig>,
    ) -> Option<Self> {
        (video.is_some() || audio.is_some()).then_some(Self { video, audio })
    }

    pub fn has_video(&self) -> bool {
        self.video.is_some()
    }

    #[cfg(test)]
    pub fn video(&self) -> Option<&sapflow_hls::codec::H264Config> {
        self.video
            .as_ref()
            .and_then(sapflow_hls::codec::VideoConfig::h264)
    }

    pub fn video_config(&self) -> Option<&sapflow_hls::codec::VideoConfig> {
        self.video.as_ref()
    }

    /// The AAC track, for the existing recorder tests; `None` for Opus.
    #[cfg(test)]
    pub fn audio(&self) -> Option<&sapflow_hls::codec::AacConfig> {
        self.audio
            .as_ref()
            .and_then(sapflow_hls::codec::AudioConfig::aac)
    }

    pub fn audio_config(&self) -> Option<&sapflow_hls::codec::AudioConfig> {
        self.audio.as_ref()
    }

    /// The audio track's timescale, which recording rebases its fragments in.
    pub fn audio_rate(&self) -> Option<u32> {
        self.audio
            .as_ref()
            .map(sapflow_hls::codec::AudioConfig::sample_rate)
    }

    /// The recording init segment for these tracks.
    pub fn recording_init(&self, duration: Duration) -> Option<Bytes> {
        sapflow_hls::fmp4::init_segment_for_configs(
            self.video_config(),
            self.audio_config(),
            duration,
        )
    }
}

/// Where the media comes from.
pub enum Source {
    /// SRT carries MPEG-TS.
    Ts(Box<TsIngest>),
    /// RTMP carries FLV tags.
    Flv(Box<FlvIngest>),
    /// WHIP carries H.264 access units and Opus packets, already
    /// depacketised by `sapflow-whip`.
    Es(Box<EsIngest>),
}

#[derive(Clone, Copy, Debug)]
pub enum SourceKind {
    Ts,
    Flv,
    Es,
}

impl Source {
    fn new(kind: SourceKind, cfg: MuxerConfig, budget: &Budget) -> Self {
        let (live, kept) = (budget.fragments.clone(), budget.retained.clone());
        match kind {
            SourceKind::Ts => Self::Ts(Box::new(
                TsIngest::with_fragment_budget(cfg, live, kept)
                    .with_audio_lead()
                    .with_concert_audio(budget.ts_concert_audio)
                    .with_h264_aac_only(budget.h264_aac_only),
            )),
            SourceKind::Flv => Self::Flv(Box::new(
                FlvIngest::with_fragment_budget(cfg, live, kept)
                    .with_h264_aac_only(budget.h264_aac_only),
            )),
            SourceKind::Es => Self::Es(Box::new(EsIngest::with_fragment_budget(cfg, live, kept))),
        }
    }

    /// A new connection's ingest, carrying on `muxer` if there is one.
    fn resume(kind: SourceKind, cfg: MuxerConfig, muxer: Option<Muxer>, budget: &Budget) -> Self {
        match (kind, muxer) {
            (_, None) => Self::new(kind, cfg, budget),
            (SourceKind::Ts, Some(m)) => Self::Ts(Box::new(
                TsIngest::resume(cfg, m)
                    .with_audio_lead()
                    .with_concert_audio(budget.ts_concert_audio)
                    .with_h264_aac_only(budget.h264_aac_only),
            )),
            (SourceKind::Flv, Some(m)) => Self::Flv(Box::new(
                FlvIngest::resume(cfg, m).with_h264_aac_only(budget.h264_aac_only),
            )),
            (SourceKind::Es, Some(m)) => Self::Es(Box::new(EsIngest::resume(cfg, m))),
        }
    }

    pub fn dropped_packets(&self) -> u64 {
        match self {
            Self::Ts(ingest) => ingest.dropped_packets(),
            Self::Flv(_) | Self::Es(_) => 0,
        }
    }

    pub fn muxer(&self) -> Option<&Muxer> {
        match self {
            Self::Ts(t) => t.muxer(),
            Self::Flv(f) => f.muxer(),
            Self::Es(e) => e.muxer(),
        }
    }

    fn take_muxer(&mut self) -> Option<Muxer> {
        match self {
            Self::Ts(t) => t.take_muxer(),
            Self::Flv(f) => f.take_muxer(),
            Self::Es(e) => e.take_muxer(),
        }
    }

    /// Drain only input already accepted by this connection. This is not a
    /// media admission path and must also run after a scoped gate is revoked.
    /// `clean_close` lets TS trim a final audio PES the sender cut short.
    fn finish(&mut self, now: SystemTime, clean_close: bool) -> Result<Update, IngestError> {
        match self {
            Self::Ts(ts) if clean_close => ts.finish_after_clean_close(now),
            Self::Ts(ts) => ts.finish(now),
            Self::Flv(flv) => Ok(flv.finish(now)),
            Self::Es(es) => Ok(es
                .muxer_mut()
                .map_or_else(Update::default, |m| m.interrupt(now))),
        }
    }

    fn muxer_mut(&mut self) -> Option<&mut Muxer> {
        match self {
            Self::Ts(t) => t.muxer_mut(),
            Self::Flv(f) => f.muxer_mut(),
            Self::Es(e) => e.muxer_mut(),
        }
    }

    fn trimmed_audio_tail(&self) -> bool {
        matches!(self, Self::Ts(ts) if ts.trimmed_audio_tail())
    }
}

pub struct State {
    pub ingest: Source,
    /// Chunk-name prefix, unique per presentation so a new
    /// stream never collides with chunks a cache still holds from the last.
    pub prefix: String,
    pub closed: bool,
    pub media: Option<Bytes>,
    /// Rendered only on demand, then shared until the next media update.
    conventional_media: Option<Bytes>,
    pub multivariant: Option<Bytes>,
    /// The tracks of the current codec epoch and the one before, as the
    /// muxer had them after a push, so an epoch's recording can still be
    /// started once the muxer has moved on (`Stream::feed_outgoing`).
    epoch_tracks: Vec<(u64, Tracks)>,
    /// What players are sent, for the health callback.
    pub delivery: Delivery,
}

/// Who owns the stream: the connected publisher, or nobody while it is
/// held for a reconnect. Locked before `state` when both are needed.
pub struct Session {
    /// Bumped by each publisher that attaches, so a late detach or expiry
    /// from an earlier one changes nothing.
    generation: u64,
    attached: bool,
    /// When the attached publisher last sent anything, or attached. A
    /// takeover waits until this is [`Registry::with_takeover_silence`] old.
    last_input: Instant,
    /// What the app admitted the attached publisher with, to ask it again
    /// ([`Registry::sending_holder`]); `None` when no app admitted it.
    holder: Option<Arc<crate::publish_auth::Recheck>>,
    /// The app no longer admits the attached publisher's credentials: the
    /// next claim may take over at once ([`Registry::revoke`]). Cleared only
    /// when another publisher attaches.
    revoked: bool,
    /// One opaque epoch and sealed AAC count per admitted RTMP owner. Both
    /// follow the session through reconnects and codec changes. On entropy
    /// failure or overflow, omit the optional hint for the entire stream.
    rtmp_progress: Option<([u8; 16], u64)>,
    /// Set only by stop_all on a live owner after the terminal drain.
    /// The registry is now closed, so this generation cannot advance.
    stopped_live: bool,
    /// Credit belongs to this exact attached RTMP generation, not its TCP task.
    publication_permit: Option<PublicationPermit>,
    /// All completed parts below this floor belong to the previous connection.
    /// detach seals its pending run before claim can advance this floor.
    fresh_part_floor: u64,
    /// Kept across a reconnect: one recording per show.
    pub recorder: Option<Recorder>,
    /// The recording of the codec epoch before the current one, with that
    /// epoch's id, while audio stamped before the cut may still arrive and
    /// be dropped ([`LiveStream::roll_recording`]). Finished after.
    outgoing: Option<(u64, Recorder)>,
    /// How often the recording may still roll to a new file at a codec
    /// epoch ([`LiveStream::roll_recording`]). Kept across reconnects, like
    /// the recording; set from the configuration when the stream is claimed
    /// fresh.
    pub rolls: RollBudget,
    pub recorder_factory: Option<RecorderFactory>,
    outage_deadline: Option<Instant>,
    /// The generation whose transport reported an orderly, lossless close.
    clean_close: Option<u64>,
    /// A failed transport can leave a codec change in the media queue
    /// or the terminal drain. Preserve its first fault across those rolls.
    terminal_loss: Option<(u64, IncompleteReason)>,
    /// The last ready connection's callback scope. An attached takeover
    /// keeps the stage live. Until the successor publishes, the predecessor's
    /// scope is still owed one `unpublish` when that stage goes quiet.
    unpublish: Option<Callbacks>,
}

impl Session {
    /// Whether an outgoing recording is held for its late audio.
    #[cfg(test)]
    pub(crate) fn holds_outgoing(&self) -> bool {
        self.outgoing.is_some()
    }

    /// The current generation, and whether a publisher is attached to it.
    #[cfg(test)]
    pub(crate) fn owner(&self) -> (u64, bool) {
        (self.generation, self.attached)
    }

    /// When a stream held for a reconnect ends, if it is held.
    #[cfg(test)]
    pub(crate) fn outage_deadline(&self) -> Option<Instant> {
        self.outage_deadline
    }

    pub fn owns_connection(&self, generation: u64) -> bool {
        self.generation == generation && self.attached
    }

    /// Only the current admitted owner may learn this stream's progress.
    pub(crate) fn rtmp_progress(&self, generation: u64) -> Option<([u8; 16], u64)> {
        if self.owns_connection(generation) && !self.revoked {
            self.rtmp_progress
        } else {
            None
        }
    }

    fn new_progress(kind: SourceKind) -> Option<([u8; 16], u64)> {
        if !matches!(kind, SourceKind::Flv) {
            return None;
        }
        let mut epoch = [0; 16];
        getrandom::fill(&mut epoch).ok().map(|()| (epoch, 0))
    }

    /// A hole makes any suffix ambiguous until the next epoch.
    pub(crate) fn accepted_rtmp_aac(&mut self, count: Option<u64>) {
        if let Some((epoch, units)) = self.rtmp_progress {
            self.rtmp_progress = count.and_then(|n| units.checked_add(n)).map(|n| (epoch, n));
        }
    }

    /// The attached publisher sent something: a takeover waits again.
    pub fn note_input(&mut self) {
        self.last_input = Instant::now();
    }

    /// The attached publisher was last heard at `at` (an SRT packet's
    /// arrival, before its latency); never moves the time back.
    pub fn note_input_at(&mut self, at: Instant) {
        self.last_input = self.last_input.max(at);
    }

    /// What the app admitted the publisher now attaching with, if any.
    pub(crate) fn set_holder(&mut self, holder: Option<Arc<crate::publish_auth::Recheck>>) {
        self.holder = holder;
    }

    /// Whether a takeover must wait: the attached publisher was heard within
    /// `silence` and the app has not withdrawn its credentials.
    fn keeps_stage(&self, silence: Duration) -> bool {
        self.attached && !self.revoked && self.last_input.elapsed() < silence
    }

    /// Pretend the attached publisher has been silent for `by`.
    #[cfg(test)]
    pub(crate) fn backdate_input(&mut self, by: Duration) {
        self.last_input = Instant::now() - by;
    }

    /// Ignore delayed notices from an older connection after replacement.
    pub fn mark_recording_incomplete(&self, generation: u64, reason: IncompleteReason) {
        if self.generation == generation
            && let Some(recorder) = &self.recorder
        {
            recorder.mark_incomplete(reason);
        }
    }

    pub(crate) fn transport_loss(&mut self, generation: u64, reason: IncompleteReason) {
        if self.owns_connection(generation)
            && self
                .terminal_loss
                .is_none_or(|(owner, _)| owner != generation)
        {
            self.terminal_loss = Some((generation, reason));
        }
        self.mark_recording_incomplete(generation, reason);
    }

    /// The transport of `generation` closed in order with nothing dropped.
    /// This marks nothing complete by itself: it only lets the terminal drain
    /// trim a final audio PES that the sender cut short.
    pub fn mark_clean_close(&mut self, generation: u64) {
        if self.generation == generation {
            self.clean_close = Some(generation);
        }
    }

    pub fn closed_cleanly(&self) -> bool {
        self.clean_close == Some(self.generation)
    }

    pub fn hold_remaining(&mut self, grace: Duration, now: Instant) -> Duration {
        if grace.is_zero() {
            return Duration::ZERO;
        }
        let deadline = *self.outage_deadline.get_or_insert(now + grace);
        deadline.saturating_duration_since(now)
    }

    pub fn recovered(&mut self) {
        self.outage_deadline = None;
    }

    /// Called under the same ownership check as the accepted media.
    pub fn publish(&mut self, path: &StreamPath, callbacks: &Callbacks) {
        callbacks.send(path, sapflow_core::StreamEvent::Publish);
        self.unpublish = Some(callbacks.clone());
    }

    /// Only the registry may end the current publication, after checking
    /// ownership under map -> session. Enqueue before terminal parsing can
    /// roll the recording or a new claim can publish. No callback IO here.
    fn unpublish(&mut self, path: &StreamPath) {
        if let Some(callbacks) = self.unpublish.take() {
            callbacks.send(path, sapflow_core::StreamEvent::Unpublish);
        }
    }

    /// A panic may straddle a codec change. Both writers must see the
    /// failure before either channel can close and commit its status.
    fn invalidate_ingest(&mut self) {
        self.rtmp_progress = None;
        self.stopped_live = false;
        self.mark_recording_incomplete(self.generation, IncompleteReason::IngestError);
        if let Some((_, outgoing)) = &self.outgoing {
            outgoing.mark_incomplete(IncompleteReason::IngestError);
        }
    }
}

/// Encoded availability only: neither fetching nor decoding has occurred.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FreshMediaPart {
    pub part_id: u64,
    pub initialization_id: u64,
    pub init_path: String,
    pub part_path: String,
    pub has_video: bool,
    pub has_audio: bool,
}

/// One matching attached connection, with optional fresh encoded availability.
pub struct ConnectionMediaSnapshot {
    pub fresh_media: Option<FreshMediaPart>,
}

/// What a push did.
#[derive(Debug, Clone, Copy, Default)]
pub struct Applied {
    /// The stream is servable.
    pub ready: bool,
    /// A new codec initialization epoch: the HLS timeline continues, and a
    /// new recording begins at the epoch's first part.
    pub restarted: bool,
    /// Accepted media crossed a definite input loss or repetition. This must
    /// taint the matching recording before any newly sealed parts are fed.
    pub media_loss: bool,
}

fn fresh_prefix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    prefix_from_nanos(nanos)
}

/// Twelve lowercase hex digits from the clock's low 48 bits. Zero-padded:
/// for about five hours in every 78 the leading digit is zero, and players
/// that accept exactly twelve digits (the TV player and receiver) refused
/// every chunk of a stream started then.
fn prefix_from_nanos(nanos: u128) -> String {
    format!("{:012x}", nanos & 0xffff_ffff_ffff)
}

impl State {
    pub(crate) fn conventional_playlist(&mut self) -> Option<Bytes> {
        if self.conventional_media.is_none() {
            let muxer = self.ingest.muxer()?;
            self.conventional_media = Some(Bytes::from(playlist::media_with_mode(
                muxer,
                &self.prefix,
                false,
            )));
        }
        self.conventional_media.clone()
    }
}

impl LiveStream {
    fn new(
        path: StreamPath,
        cfg: MuxerConfig,
        kind: SourceKind,
        publication_permit: Option<PublicationPermit>,
        presentation_permit: PresentationPermit,
        fragments: Budget,
    ) -> Self {
        Self {
            path,
            cfg,
            state: Mutex::new(State {
                ingest: Source::new(kind, cfg, &fragments),
                prefix: fresh_prefix(),
                closed: false,
                media: None,
                conventional_media: None,
                multivariant: None,
                epoch_tracks: Vec::new(),
                delivery: Delivery::default(),
            }),
            session: Mutex::new(Session {
                generation: 0,
                attached: true,
                last_input: Instant::now(),
                holder: None,
                revoked: false,
                rtmp_progress: Session::new_progress(kind),
                stopped_live: false,
                publication_permit,
                fresh_part_floor: 0,
                recorder: None,
                outgoing: None,
                rolls: RollBudget::new(RollLimit {
                    burst: 0,
                    ..RollLimit::default()
                }),
                recorder_factory: None,
                outage_deadline: None,
                clean_close: None,
                terminal_loss: None,
                unpublish: None,
            }),
            #[cfg(test)]
            panic_on_finish: AtomicBool::new(false),
            #[cfg(test)]
            panic_on_roll: AtomicBool::new(false),
            version: watch::Sender::new(0),
            fragments,
            claimed: Instant::now(),
            _presentation_permit: presentation_permit,
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, State> {
        // Recover access for teardown. Never resume a poisoned presentation.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn session(&self) -> MutexGuard<'_, Session> {
        self.session.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Check under session ownership. A transport can catch a panic before
    /// retiring its publication, or a competing claim can get there first.
    pub(crate) fn poisoned(&self) -> bool {
        self.session.is_poisoned() || self.state.is_poisoned()
    }

    /// Snapshot one independently decodable completed part from this exact
    /// connection's run. Retained old media and pending first IDRs do not qualify.
    pub fn connection_media(&self, generation: u64) -> Option<ConnectionMediaSnapshot> {
        let session = self.session();
        if session.generation != generation || !session.attached || self.poisoned() {
            return None;
        }
        let state = self.lock();
        if state.closed {
            return None;
        }
        Some(ConnectionMediaSnapshot {
            fresh_media: self.fresh_media_from_state(&session, &state),
        })
    }

    pub fn fresh_media_locked(&self, session: &Session, generation: u64) -> Option<FreshMediaPart> {
        if session.generation != generation || !session.attached {
            return None;
        }
        let state = self.lock();
        if state.closed {
            return None;
        }
        self.fresh_media_from_state(session, &state)
    }

    fn fresh_media_from_state(&self, session: &Session, state: &State) -> Option<FreshMediaPart> {
        let muxer = state.ingest.muxer()?;
        let init_id = muxer.current_initialization_id();
        const JS_MAX: u64 = (1 << 53) - 1;
        if init_id > JS_MAX {
            return None;
        }
        // Search newest first, stopping at the retained window. No media Arc is
        // stored in a receipt/owner, so status cannot extend media retention.
        for id in (session.fresh_part_floor..muxer.next_part_id()).rev() {
            let part = match muxer.part(id) {
                PartLookup::Found(part) => part,
                _ => break,
            };
            if part.initialization.id != init_id {
                break;
            }
            if part.independent && id <= JS_MAX {
                let tracks = muxer.part_tracks(id)?;
                let root = self.path.as_path();
                return Some(FreshMediaPart {
                    part_id: id,
                    initialization_id: init_id,
                    init_path: format!(
                        "/{root}/{}",
                        playlist::epoch_init_name(&state.prefix, init_id)
                    ),
                    part_path: format!("/{root}/{}", playlist::part_name(&state.prefix, id)),
                    has_video: tracks.has_video(),
                    has_audio: tracks.has_audio(),
                });
            }
        }
        None
    }

    /// A counter that rises on every change a viewer could be waiting for.
    pub fn version(&self) -> u64 {
        *self.version.borrow()
    }

    /// Subscribe before checking state, then wait on `changed()`.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.version.subscribe()
    }

    /// Whether anything has been served (so a reconnect is worth waiting for).
    pub fn has_content(&self) -> bool {
        self.lock().ingest.muxer().is_some_and(|m| m.has_content())
    }

    /// Feeds media through `f`.
    pub fn apply(
        &self,
        f: impl FnOnce(&mut Source, SystemTime) -> Result<Update, IngestError>,
    ) -> Result<Applied, IngestError> {
        let mut st = self.lock();
        if st.closed {
            return Err(IngestError::PresentationExpired);
        }
        let update = match f(&mut st.ingest, SystemTime::now()) {
            Ok(mut update) => {
                // A failed batch may have changed the immutable init
                // before returning its restart flag. Recover the roll even
                // if the caller reaches another push before draining.
                if Self::note_epoch(&mut st) && !update.restarted {
                    update.restarted = true;
                    update.media_loss = true;
                }
                update
            }
            Err(error) => {
                // A rejected input can still retire accepted muxer state.
                // Conventional requests previously rendered that state live.
                st.conventional_media = None;
                return Err(error);
            }
        };
        if !update.any() {
            return Ok(Applied::default());
        }
        // Codec epochs retain this presentation's prefix and all media IDs.
        // Per-segment immutable initialization identities select each MAP.
        let ready = Self::render(&mut st);
        drop(st);
        self.version.send_modify(|v| *v += 1);
        crate::own_http::notify();
        Ok(Applied {
            ready,
            restarted: update.restarted,
            media_loss: update.media_loss,
        })
    }

    /// Remembers the current epoch's tracks (and keeps the one before).
    /// Reports a transition from a previously known init, including one
    /// whose ingest update was lost to a later error in the same batch.
    fn note_epoch(st: &mut State) -> bool {
        let Some(m) = st.ingest.muxer() else {
            return false;
        };
        let id = m.current_initialization_id();
        let Some(tracks) =
            Tracks::with_configs(m.video_config().cloned(), m.audio_config().copied())
        else {
            return false;
        };
        if let Some((last, current)) = st.epoch_tracks.last_mut()
            && *last == id
        {
            *current = tracks;
            return false;
        }
        let changed = !st.epoch_tracks.is_empty();
        if st.epoch_tracks.len() >= 2 {
            st.epoch_tracks.remove(0);
        }
        st.epoch_tracks.push((id, tracks));
        changed
    }

    fn render(st: &mut State) -> bool {
        st.conventional_media = None;
        let rendered = st.ingest.muxer().filter(|m| m.has_content()).map(|m| {
            (
                Bytes::from(playlist::media(m, &st.prefix)),
                Bytes::from(playlist::multivariant(m)),
            )
        });
        let ready = rendered.is_some();
        if let Some((media, mv)) = rendered {
            if st.media.is_none()
                && let Some(m) = st.ingest.muxer()
            {
                // A new playlist opens with gaps, which no player can fetch.
                let gaps = m.entries().iter();
                let gaps = gaps.filter(|e| matches!(e, Entry::Gap { .. }));
                st.delivery.begin(gaps.map(Entry::duration).sum());
            }
            st.media = Some(media);
            st.multivariant = Some(mv);
        }
        st.delivery.changed(Instant::now());
        ready
    }

    /// Finalise only this session's accepted parser input, while its caller
    /// holds the session (and registry) lock. No successor can change source or
    /// recording policy before loss attribution, codec rollover and tail feed.
    /// A panicking drain cannot be retried or resumed. This runs from Drop
    /// too, potentially during an unrelated unwind. Invalidate the receipt
    /// and mark all open writers before the registry releases the path.
    fn finish_connection(&self, session: &mut Session) -> bool {
        if self.poisoned() {
            // The parser or writer could be halfway through a mutation.
            // Preserve what was queued, without attempting another push.
            session.unpublish(&self.path);
            session.invalidate_ingest();
            return false;
        }
        let unwinding = std::thread::panicking();
        if unwinding {
            // The connection task failed outside these locks. We can still
            // drain accepted media, but a roll may release a writer first.
            session.invalidate_ingest();
        }
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.drain_connection(session);
        }))
        .is_err()
        {
            tracing::error!(path = %self.path.as_path(), "terminal ingest panicked, closing stream");
        } else if !unwinding {
            return true;
        }
        session.unpublish(&self.path);
        session.invalidate_ingest();
        false
    }

    fn drain_connection(&self, session: &mut Session) {
        let (result, changed) = {
            let mut state = self.lock();
            if state.closed {
                return;
            }
            #[cfg(test)]
            if self.panic_on_finish.swap(false, Ordering::Relaxed) {
                panic!("synthetic terminal ingest failure");
            }
            // Repeated finishes return early; log the trim only once.
            let trimmed_before = state.ingest.trimmed_audio_tail();
            let result = state
                .ingest
                .finish(SystemTime::now(), session.closed_cleanly());
            if let Source::Flv(flv) = &mut state.ingest {
                session.accepted_rtmp_aac(flv.take_aac_receipts());
            }
            let changed = Self::note_epoch(&mut state);
            if !trimmed_before && state.ingest.trimmed_audio_tail() {
                tracing::info!(
                    path = %self.path.as_path(),
                    "trimmed a final audio packet the sender cut short at a clean close"
                );
            }
            // finish can seal an accepted prefix before returning a semantic
            // error. Its immutable media still needs rendering and feeding.
            Self::render(&mut state);
            (result, changed)
        };
        let loss = match &result {
            Ok(update) => update.media_loss,
            Err(_) => true,
        };
        if loss {
            session.mark_recording_incomplete(session.generation, IncompleteReason::EndOfInput);
        }
        let reported = result.is_ok_and(|update| update.restarted);
        let restarted = changed || reported;
        let unrecorded = self.roll_recording(session, restarted);
        if restarted {
            if !reported {
                // Ingest failed after an epoch switch. The outgoing file
                // already has its reason. Mark its successor independently.
                session
                    .mark_recording_incomplete(session.generation, IncompleteReason::IngestError);
            }
            if unrecorded {
                session.mark_recording_incomplete(
                    session.generation,
                    IncompleteReason::EpochUnrecorded,
                );
            }
            if loss {
                session.mark_recording_incomplete(session.generation, IncompleteReason::EndOfInput);
            }
        }
        if let Some(recorder) = &mut session.recorder
            && recorder.is_accepting()
            && let Some((tracks, parts)) = self.parts_after(recorder.last_part())
        {
            // Recorder additionally pins the immutable init identity. A
            // failed epoch change cannot append AAC under an old video init.
            recorder.feed(tracks, parts);
        }
        self.version.send_modify(|v| *v += 1);
        crate::own_http::notify();
    }

    /// After every push or finish, with the session held: rolls the
    /// recording to a new codec epoch if the push began one (`restarted`),
    /// and settles late audio. Returns whether the old epoch's served media
    /// went unrecorded ([`LiveStream::feed_outgoing`]); the caller marks the
    /// new recording for that, and for any loss the push reported.
    ///
    /// - On a roll, the old recording is fed the rest of its epoch and a new
    ///   one starts.
    /// - Audio stamped before a cut's keyframe can arrive after the cut
    ///   (FFmpeg's TS muxing leaves it up to 200 ms behind its video in
    ///   file order). What the muxer had to drop of it is the one loss
    ///   marked by its timestamp, not its place in stream order: it is
    ///   charged to the epoch the cut ended ([`Muxer::take_late_audio_loss`])
    ///   and marks that epoch's recording. With audio more than a whole
    ///   epoch behind, the later epoch can be charged with an earlier one's
    ///   audio; the earlier file is then marked as well, as its window
    ///   closed short.
    /// - So a recording whose epoch may still lose late audio
    ///   ([`Muxer::late_audio_epoch`]) is held, not finished, until that
    ///   window closes: at the latest two seconds of video after the cut,
    ///   or at the next cut or the end of the connection.
    pub fn roll_recording(&self, session: &mut Session, restarted: bool) -> bool {
        let (lost, open, now) = {
            let mut st = self.lock();
            st.ingest.muxer_mut().map_or_else(Default::default, |m| {
                (
                    m.take_late_audio_loss(),
                    m.late_audio_epoch(),
                    m.published_media(),
                )
            })
        };
        if let Some((epoch, held)) = &session.outgoing
            && lost.contains(epoch)
        {
            held.mark_incomplete(IncompleteReason::MediaLoss);
        }
        if session
            .outgoing
            .as_ref()
            .is_some_and(|(epoch, _)| open != Some(*epoch))
        {
            // Finished: nothing more of its epoch can come.
            session.outgoing = None;
        }
        if !restarted {
            self.resume_recording(session, now);
            return false;
        }
        // Keep the old writer in the session through feed, epoch lookup and
        // creating its successor. If any of those unwinds, retirement still
        // owns the writer and can mark it before channel closure.
        let unrecorded = session
            .recorder
            .as_mut()
            .is_some_and(|recorder| !self.feed_outgoing(recorder));
        // A roll from a recording that never started (an epoch never
        // served, as at a start-up change while part timing is learnt)
        // makes no more files: it spends nothing.
        let started = session
            .recorder
            .as_ref()
            .is_some_and(|recorder| recorder.last_part().is_some());
        let roll = if session.recorder_factory.is_some() {
            session.rolls.epoch(now, started)
        } else {
            Roll::Record
        };
        let epoch = session
            .recorder
            .as_ref()
            .and_then(|recorder| self.recorded_epoch(recorder));
        if let (Some(recorder), Some(epoch)) = (&session.recorder, epoch)
            && lost.contains(&epoch)
        {
            recorder.mark_incomplete(IncompleteReason::MediaLoss);
        }
        #[cfg(test)]
        if self.panic_on_roll.swap(false, Ordering::Relaxed) {
            panic!("synthetic recorder rollover failure");
        }
        let successor = match roll {
            Roll::Record => session
                .recorder_factory
                .as_ref()
                .map(RecorderFactory::start),
            Roll::RanOut => {
                // The file that ran out: epochs after it are not recorded.
                if let Some(recorder) = &session.recorder {
                    recorder.mark_incomplete(IncompleteReason::EpochRate);
                }
                tracing::warn!(
                    path = %self.path.as_path(),
                    "the encoder changes its codec configuration too often: codec epochs are served but not recorded until one lasts {} s",
                    session.rolls.settle().as_secs()
                );
                None
            }
            Roll::Skip => None,
        };
        let outgoing = std::mem::replace(&mut session.recorder, successor);
        if let Some((generation, reason)) = session.terminal_loss {
            session.mark_recording_incomplete(generation, reason);
        }
        if let (Some(recorder), Some(epoch)) = (outgoing, epoch)
            && open == Some(epoch)
        {
            session.outgoing = Some((epoch, recorder));
        }
        unrecorded
    }

    /// While the recording's budget is spent: once the current epoch has
    /// lasted the settle time and a roll is back, start its file from the
    /// epoch's first retained part, marked `epoch-rate` (codec epochs
    /// before it were served but not recorded). A file must begin with an
    /// independent part, so leading parts that are not are skipped, and
    /// with none yet the resume waits.
    fn resume_recording(&self, session: &mut Session, now: Duration) {
        if session.recorder.is_some() || !session.rolls.may_resume(now) {
            return;
        }
        let Some(factory) = session.recorder_factory.as_ref() else {
            return;
        };
        let Some((tracks, parts)) = self.parts_after(None) else {
            return;
        };
        let Some(from) = self.first_segment_part(&parts) else {
            return;
        };
        session.rolls.resume();
        let recorder = session.recorder.insert(factory.start());
        recorder.mark_incomplete(IncompleteReason::EpochRate);
        let skipped = session.rolls.skipped();
        recorder.feed(tracks, parts.into_iter().filter(|p| p.id >= from).collect());
        tracing::info!(
            path = %self.path.as_path(),
            skipped,
            "recording resumes after codec changes that came too often"
        );
    }

    /// Of the current epoch's retained `parts`, the earliest that begins a
    /// segment, so begins with a keyframe (`EXT-X-INDEPENDENT-SEGMENTS`): a
    /// part marked independent may begin mid-GOP with its keyframe later.
    fn first_segment_part(&self, parts: &[Arc<Part>]) -> Option<u64> {
        let st = self.lock();
        let m = st.ingest.muxer()?;
        let starts: Vec<u64> = m
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                sapflow_hls::muxer::Entry::Segment(segment) => {
                    segment.parts.first().map(|part| part.id)
                }
                sapflow_hls::muxer::Entry::Gap { .. } => None,
            })
            .chain(m.open_parts().first().map(|part| part.id))
            .collect();
        parts
            .iter()
            .map(|part| part.id)
            .find(|id| starts.contains(id))
    }

    /// The codec epoch of the parts `recorder` has had, if any.
    fn recorded_epoch(&self, recorder: &Recorder) -> Option<u64> {
        let last = recorder.last_part()?;
        match self.lock().ingest.muxer()?.part(last) {
            PartLookup::Found(part) => Some(part.initialization.id),
            _ => None,
        }
    }

    /// Before a recording rolls to a new codec epoch: gives the outgoing
    /// recorder every part of its epoch that it has not had, so media that
    /// was served is recorded. Returns `false` when some of it cannot be:
    /// mark the next recording incomplete ([`IncompleteReason::EpochUnrecorded`]).
    ///
    /// - The push that starts an epoch also seals the old epoch's last parts
    ///   (the muxer's interrupt), and `Stream::parts_after` gives only the
    ///   current epoch's. A recorder that has started is fed the rest of
    ///   its own epoch; it keeps its own init.
    /// - An epoch shorter than one part, once part timing is known, is still
    ///   served: the interrupt seals its open part. Its recorder never
    ///   started, so it is started now with that epoch's tracks, as noted
    ///   after the push that began it, and fed the epoch's parts.
    /// - An epoch begun and ended inside one push left no tracks to start
    ///   its recording with: `false`. So does a recording whose first part
    ///   was refused (no free writer, or the byte budget full), whether it
    ///   started after a push or late, here.
    pub fn feed_outgoing(&self, recorder: &mut Recorder) -> bool {
        if !recorder.is_accepting() {
            // Stopped: it has marked itself, unless it stopped before it had
            // a file, so its epoch was served but has no file or callback.
            return !recorder.refused_start();
        }
        let fed = {
            let st = self.lock();
            let Some(m) = st.ingest.muxer() else {
                return true;
            };
            let first = m.epoch_first_part_id();
            // The outgoing epoch, and the part to feed after.
            let (epoch, after) = match recorder.last_part() {
                Some(last) => match m.part(last) {
                    PartLookup::Found(p) => (p.initialization.id, Some(last)),
                    _ => return true,
                },
                None => match m.current_initialization_id().checked_sub(1) {
                    Some(previous) => (previous, None),
                    None => return true,
                },
            };
            let found = |id: u64| match m.part(id) {
                PartLookup::Found(p) if p.initialization.id == epoch => Some(p),
                _ => None,
            };
            let parts: Vec<Arc<Part>> = match after {
                // Upwards from the last part fed: the file's own tail, even
                // when later epochs sealed parts in the same push.
                Some(last) => (last + 1..first).map_while(found).collect(),
                // Never started: the epoch just before the current one,
                // newest first, back to its start or out of the window.
                None => {
                    let mut parts: Vec<Arc<Part>> = (0..first).rev().map_while(found).collect();
                    parts.reverse();
                    parts
                }
            };
            // An epoch between this one and the current one began and ended
            // inside one push: any parts it left have no recording.
            let current = m.current_initialization_id();
            let skipped = current > epoch + 1
                && (0..first)
                    .rev()
                    .map_while(|id| match m.part(id) {
                        PartLookup::Found(p) => Some(p.initialization.id),
                        _ => None,
                    })
                    .any(|e| e > epoch && e < current);
            if parts.is_empty() {
                return !skipped;
            }
            let tracks = if after.is_some() {
                // Not read by a recorder that has started.
                Tracks::with_configs(m.video_config().cloned(), m.audio_config().copied())
            } else {
                st.epoch_tracks
                    .iter()
                    .find(|(id, _)| *id == epoch)
                    .map(|(_, tracks)| tracks.clone())
            };
            match tracks {
                Some(tracks) => (tracks, parts, skipped),
                None => return false,
            }
        };
        let (tracks, parts, skipped) = fed;
        recorder.feed(tracks, parts);
        // A late start whose first part was refused (no free writer, or the
        // byte budget full) recorded nothing of the epoch.
        !skipped && recorder.last_part().is_some()
    }

    /// The init segment and every finished part of the current codec epoch
    /// after `after`, for the recorder. Parts are never skipped as long as
    /// this is called after every push and, before a recording rolls to a
    /// new epoch, `Stream::feed_outgoing` has fed the old one.
    pub fn parts_after(&self, after: Option<u64>) -> Option<(Tracks, Vec<Arc<Part>>)> {
        let st = self.lock();
        let m = st.ingest.muxer()?;
        let mut id = after.map_or(0, |a| a + 1).max(m.epoch_first_part_id());
        let mut parts = Vec::new();
        while id < m.next_part_id() {
            if let PartLookup::Found(p) = m.part(id) {
                parts.push(p);
            }
            id += 1;
        }
        Some((
            Tracks::with_configs(m.video_config().cloned(), m.audio_config().copied())?,
            parts,
        ))
    }

    pub fn close(&self) {
        {
            let mut state = self.lock();
            state.closed = true;
            // Terminal drain and recorder feed precede close. Existing response
            // and recorder aliases retain their own immutable accepted bytes.
            let kind = match state.ingest {
                Source::Ts(_) => SourceKind::Ts,
                Source::Flv(_) => SourceKind::Flv,
                Source::Es(_) => SourceKind::Es,
            };
            state.ingest = Source::new(kind, self.cfg, &self.fragments);
            state.media = None;
            state.conventional_media = None;
            state.multivariant = None;
        }
        self.version.send_modify(|v| *v += 1);
        crate::own_http::notify();
    }
}

/// How a publisher came by its stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claim {
    Fresh,
    /// Taken over from a publisher that dropped within the grace period.
    Resumed,
}

/// Admission and its optional RTMP starting point are one decision. By the
/// time a socket writes its response, shutdown may already have sealed it.
pub(crate) struct Claimed {
    pub stream: Arc<LiveStream>,
    pub generation: u64,
    pub claim: Claim,
    pub initial_progress: Option<([u8; 16], u64)>,
}

/// An atomic end-of-connection decision, captured before a successor claim.
pub enum Retirement {
    Stale,
    Ended,
    Held(Duration),
}

/// Whether a claim may take over a stream whose publisher is attached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TakeOver {
    /// Refused as already live: scoped sessions and WHIP.
    Never,
    /// Once the attached publisher has sent nothing for
    /// [`Registry::with_takeover_silence`], or the app has withdrawn its
    /// credentials ([`Registry::revoke`]).
    AfterSilence,
    /// Once the attached publisher has sent nothing for the much shorter
    /// [`Registry::with_proven_silence`] (or was revoked): a caller whose SRT
    /// key material unwrapped with the passphrase the app holds for this
    /// stream alone. Its encoder, back on a new network, finds the old
    /// connection already quiet, so it is not made to wait; but the check
    /// proves only that the key material was made with the passphrase, so a
    /// replayed handshake the replay guard has forgotten would pass it too,
    /// and a second encoder with the same address would take the stage in
    /// turn. Both are refused while the publisher is still sending.
    Proven,
}

/// [`Registry::with_proven_silence`]'s default: shorter than any real
/// reconnect (the old connection falls silent when the network goes, and
/// an encoder notices and retries after that, our Android app after a
/// further 0.5 s), and longer than the gaps between a sending encoder's data
/// at video bitrates. Only data moves a publisher's clock, so a very
/// low-bitrate audio-only stream (about 32 kbit/s, a payload every 330 ms)
/// or a stalled uplink can leave a gap this long, in which another caller
/// with the stream's passphrase (a backup encoder, a replay) may take over.
pub const PROVEN_TAKEOVER_SILENCE: Duration = Duration::from_millis(300);

impl From<bool> for TakeOver {
    /// `true` is [`TakeOver::AfterSilence`], `false` [`TakeOver::Never`].
    fn from(take_over: bool) -> Self {
        if take_over {
            Self::AfterSilence
        } else {
            Self::Never
        }
    }
}

/// A claim refused before ownership, media or recorder policy changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimError {
    AlreadyLive,
    /// A takeover refused because the live publisher is still sending
    /// ([`Registry::with_takeover_silence`]). Refused as already live.
    Sending,
    PublisherLimit,
    PresentationLimit,
    /// The live fragment budget would be too full for a new stream (see
    /// `Registry::admits_new_stream`), or [`MAX_STARTING_STREAMS`] are
    /// still starting: it would take the room the streams already live need
    /// to fill and slide their windows.
    MemoryLimit,
    /// sapflow is stopping ([`Registry::stop_all`]).
    Stopping,
}

/// The share of the live fragment budget, in percent, that the streams'
/// expected windows may fill before a new stream is refused. Once the
/// budget is full the next part any stream seals is refused, which drops
/// nearly every publisher at once; refusing new streams first leaves the
/// live ones room. A publisher reconnecting to a stream still held for it
/// is not new and is not refused for this.
pub const NEW_STREAM_FRAGMENT_PERCENT: usize = 80;

/// Live streams that may be starting at once (no segment complete yet, so
/// no projection of their window): beyond these a new stream waits, so a
/// crowd of encoders arriving together, as after a restart, is admitted as
/// their windows can be measured rather than all at once.
pub const MAX_STARTING_STREAMS: usize = 8;

/// The longest a live stream counts as starting. One that has sent nothing
/// a window can be projected from by then, such as video with no keyframe,
/// no longer holds a place among [`MAX_STARTING_STREAMS`].
pub const STARTING_FOR: Duration = Duration::from_secs(20);

/// The live streams, by event id, and current RTMP publication admission.
pub struct Registry {
    streams: Mutex<HashMap<String, Arc<LiveStream>>>,
    rtmp_publications: Arc<PublicationQuota>,
    presentations: Arc<PresentationQuota>,
    fragments: Arc<sapflow_core::fragment::FragmentQuota>,
    /// What muxers keep past their windows for RFC 8216bis 6.2.2, charged
    /// apart from `fragments` so that it never refuses live media.
    retained: Arc<sapflow_core::fragment::FragmentQuota>,
    ts_concert_audio: bool,
    h264_aac_only: bool,
    /// Set by [`Registry::stop_all`] with the map locked: no claim after it.
    stopping: AtomicBool,
    /// Wake idle RTMP sockets once every live stream has drained. The
    /// watch carries no payload and doubles as a count of outstanding tasks.
    rtmp_stop: watch::Sender<()>,
    /// How long a live publisher must have sent nothing before a takeover
    /// may replace it; zero takes over at once.
    takeover_silence: Duration,
    /// The same for a [`TakeOver::Proven`] caller, at most
    /// `takeover_silence`.
    proven_silence: Duration,
}

/// What [`Registry::stop_all`] ended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stopped {
    /// Streams with a publisher connected.
    pub live: usize,
    /// Streams held for a reconnect, their publisher already gone.
    pub held: usize,
}

/// The fragment budget and retention pool every stream shares.
#[derive(Clone)]
struct Budget {
    fragments: Arc<sapflow_core::fragment::FragmentQuota>,
    retained: Arc<sapflow_core::fragment::FragmentQuota>,
    ts_concert_audio: bool,
    h264_aac_only: bool,
}

impl Default for Registry {
    fn default() -> Self {
        Self::new(default_presentation_limit(16))
    }
}

impl Registry {
    pub fn new(maximum_presentations: usize) -> Self {
        Self::with_limits(maximum_presentations, 512 * 1024 * 1024)
    }

    pub fn with_limits(maximum_presentations: usize, fragment_bytes: usize) -> Self {
        Self::with_budgets(
            maximum_presentations,
            fragment_bytes,
            sapflow_hls::muxer::RETENTION_POOL_BYTES,
        )
    }

    /// With a fragment budget and, beside it, the retention pool every
    /// stream's muxer charges kept media to: fragment memory is the two
    /// together.
    pub fn with_budgets(
        maximum_presentations: usize,
        fragment_bytes: usize,
        retained_bytes: usize,
    ) -> Self {
        Self {
            streams: Mutex::new(HashMap::new()),
            rtmp_publications: Arc::new(PublicationQuota::new()),
            presentations: Arc::new(PresentationQuota::new(maximum_presentations)),
            fragments: Arc::new(sapflow_core::fragment::FragmentQuota::new(fragment_bytes)),
            retained: Arc::new(sapflow_core::fragment::FragmentQuota::new(retained_bytes)),
            ts_concert_audio: false,
            h264_aac_only: false,
            stopping: AtomicBool::new(false),
            rtmp_stop: watch::Sender::new(()),
            takeover_silence: Duration::ZERO,
            proven_silence: PROVEN_TAKEOVER_SILENCE,
        }
    }

    pub fn with_ts_concert_audio(mut self, enabled: bool) -> Self {
        self.ts_concert_audio = enabled;
        self
    }

    /// RTMP and SRT publishers may send only H.264 and AAC.
    pub fn with_h264_aac_only(mut self, enabled: bool) -> Self {
        self.h264_aac_only = enabled;
        self
    }

    /// A takeover (`Registry::claim` / `Registry::claim_with` with `take_over`) replaces
    /// a live publisher only once it has sent nothing for `silence`, as an
    /// encoder that changed network has; until then the new connection is
    /// refused ([`ClaimError::Sending`]) and may retry. A publisher still
    /// sending keeps its stage, so credentials read off the network cannot
    /// take a show over while it is running; once the app withdraws them
    /// ([`Registry::revoke`]) the stage is open again. Zero takes over at once.
    pub fn with_takeover_silence(mut self, silence: Duration) -> Self {
        self.takeover_silence = silence;
        self
    }

    /// The silence a [`TakeOver::Proven`] caller waits for instead
    /// ([`PROVEN_TAKEOVER_SILENCE`] by default), never longer than
    /// [`Registry::with_takeover_silence`]'s.
    pub fn with_proven_silence(mut self, silence: Duration) -> Self {
        self.proven_silence = silence;
        self
    }

    /// How long the live publisher must have been quiet for a takeover of
    /// this kind; `None` when it never takes over.
    fn silence_for(&self, take_over: TakeOver) -> Option<Duration> {
        match take_over {
            TakeOver::Never => None,
            TakeOver::AfterSilence => Some(self.takeover_silence),
            TakeOver::Proven => Some(self.proven_silence.min(self.takeover_silence)),
        }
    }

    /// How many more bytes the live fragment budget may hold before a new
    /// stream is refused; 0 refuses. A stream fills its window over tens of
    /// seconds, so what is in use now says little. The mark,
    /// [`NEW_STREAM_FRAGMENT_PERCENT`] of the budget, must cover what is in
    /// use, plus what each stream with a projection
    /// ([`Muxer::projected_window_bytes`]) is expected to add before its
    /// window is full (a held one too, since its publisher may come back),
    /// plus an assumed window for each stream still starting and for the
    /// newcomer: the median projection, but at least a ninth of the mark, so
    /// that [`MAX_STARTING_STREAMS`] unmeasured streams and a newcomer fill
    /// it on their own. A stream starts until it has a projection, for at
    /// most [`STARTING_FOR`]. Takes each stream's session and media locks
    /// under the map's.
    fn admission_headroom(&self, map: &HashMap<String, Arc<LiveStream>>) -> u128 {
        let mut growth = 0u128;
        let mut projections = Vec::new();
        let mut starting = 0usize;
        for stream in map.values() {
            let attached = stream.session().attached;
            let state = stream.lock();
            let muxer = state.ingest.muxer();
            match muxer.and_then(Muxer::projected_window_bytes) {
                Some(projected) => {
                    projections.push(projected);
                    let held = muxer.map_or(0, Muxer::held_window_bytes);
                    growth += projected.saturating_sub(held) as u128;
                }
                None => {
                    starting += usize::from(attached && stream.claimed.elapsed() < STARTING_FOR);
                }
            }
        }
        if starting >= MAX_STARTING_STREAMS {
            return 0;
        }
        // Wide enough that a 32-bit usize cannot saturate.
        let mark = self.fragments.maximum() as u128 * NEW_STREAM_FRAGMENT_PERCENT as u128 / 100;
        projections.sort_unstable();
        let median = projections.get(projections.len() / 2).copied().unwrap_or(0) as u128;
        let assumed = median.max(mark / (MAX_STARTING_STREAMS as u128 + 1));
        let committed = self.fragments.used() as u128 + growth + assumed * (starting as u128 + 1);
        mark.saturating_sub(committed)
    }

    fn admits_new_stream(&self, map: &HashMap<String, Arc<LiveStream>>) -> bool {
        self.admission_headroom(map) > 0
    }

    /// [`Registry::admission_headroom`] now.
    #[cfg(test)]
    pub(crate) fn headroom(&self) -> u128 {
        self.admission_headroom(&self.map())
    }

    fn budget(&self) -> Budget {
        Budget {
            fragments: self.fragments.clone(),
            retained: self.retained.clone(),
            ts_concert_audio: self.ts_concert_audio,
            h264_aac_only: self.h264_aac_only,
        }
    }
    #[cfg(test)]
    pub(crate) fn active_rtmp_publishers(&self) -> usize {
        self.rtmp_publications.active()
    }

    #[cfg(test)]
    pub(crate) fn fragment_quota(&self) -> Arc<sapflow_core::fragment::FragmentQuota> {
        self.fragments.clone()
    }

    fn map(&self) -> MutexGuard<'_, HashMap<String, Arc<LiveStream>>> {
        self.streams.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Claims a path for a new publisher, with its generation. `None` if a
    /// publisher is connected to it. A stream held for a reconnect is taken
    /// over: same playlist, same recording.
    #[cfg(test)]
    pub fn claim(
        &self,
        path: &StreamPath,
        cfg: MuxerConfig,
        kind: SourceKind,
    ) -> Option<(Arc<LiveStream>, u64, Claim)> {
        self.claim_configured(path, cfg, kind, false, 16, |_, _| {})
            .ok()
    }

    /// As [`Registry::claim`], but a stream with a publisher attached is taken
    /// over rather than refused once that publisher has gone quiet
    /// ([`Registry::with_takeover_silence`]; at once with no silence, as
    /// mediamtx's `overridePublisher` does). An encoder that changes network
    /// reconnects before its old connection times out; refusing it until then
    /// would stall viewers. The old run is closed as a drop would close it,
    /// and the old connection's next push is refused
    /// ([`crate::publish::PushError::Superseded`]).
    #[cfg(test)]
    pub fn claim_or_take_over(
        &self,
        path: &StreamPath,
        cfg: MuxerConfig,
        kind: SourceKind,
    ) -> Option<(Arc<LiveStream>, u64, Claim)> {
        self.claim_configured(path, cfg, kind, true, 16, |_, _| {})
            .ok()
    }

    #[cfg(test)]
    pub fn claim_configured(
        &self,
        path: &StreamPath,
        cfg: MuxerConfig,
        kind: SourceKind,
        take_over: impl Into<TakeOver>,
        max_rtmp_publishers: usize,
        configure: impl FnOnce(&mut Session, Claim),
    ) -> Result<(Arc<LiveStream>, u64, Claim), ClaimError> {
        self.claim_with_progress(path, cfg, kind, take_over, max_rtmp_publishers, configure)
            .map(|c| (c.stream, c.generation, c.claim))
    }

    /// Configure the accepted connection before another claim can observe it.
    /// The cold setup runs under map -> session ownership; it must not re-enter
    /// the registry or perform file IO. Ingest never calls this callback.
    pub(crate) fn claim_with_progress(
        &self,
        path: &StreamPath,
        cfg: MuxerConfig,
        kind: SourceKind,
        take_over: impl Into<TakeOver>,
        max_rtmp_publishers: usize,
        configure: impl FnOnce(&mut Session, Claim),
    ) -> Result<Claimed, ClaimError> {
        let take_over = take_over.into();
        let mut map = self.map();
        // Read under the map lock that stop_all sets it under.
        if self.stopping.load(Ordering::Acquire) {
            return Err(ClaimError::Stopping);
        }
        let mut publication_permit = None;
        if let Some(stream) = map.get(path.event_id()).cloned() {
            let mut session = stream.session();
            // A live publisher still sending keeps its stage, whoever else
            // holds its credentials; one that has gone quiet, as an encoder
            // that changed network has, may be replaced, after a much shorter
            // silence for a caller holding the stream's own passphrase.
            match self.silence_for(take_over) {
                None if session.attached => return Err(ClaimError::AlreadyLive),
                Some(silence) if session.keeps_stage(silence) => {
                    return Err(ClaimError::Sending);
                }
                _ => {}
            }
            // Admission precedes any terminal parsing, generation change or
            // recorder configuration. A refused cross-protocol takeover must
            // leave its current SRT owner completely unchanged.
            if matches!(kind, SourceKind::Flv) {
                publication_permit = Some(match session.publication_permit.take() {
                    Some(permit) => permit,
                    None => self
                        .rtmp_publications
                        .try_acquire(max_rtmp_publishers)
                        .map_err(|_| ClaimError::PublisherLimit)?,
                });
            }
            let mut drained = !stream.poisoned();
            if session.attached {
                // Preserve accepted terminal parser input and recorder loss
                // attribution before replacing the source under this owner.
                // An attached RTMP socket has not retired cleanly. Its
                // eventual EOF notice will be stale after the generation
                // changes. Mark both sides of a possible terminal roll.
                let interrupted_rtmp = drained
                    && !session.closed_cleanly()
                    && matches!(&stream.lock().ingest, Source::Flv(_));
                if interrupted_rtmp {
                    session.mark_recording_incomplete(
                        session.generation,
                        IncompleteReason::EndOfInput,
                    );
                }
                drained = stream.finish_connection(&mut session);
                if interrupted_rtmp {
                    session.mark_recording_incomplete(
                        session.generation,
                        IncompleteReason::EndOfInput,
                    );
                }
                session.attached = false;
                tracing::info!(path = %path.as_path(), "publisher replaced by a new connection");
            }
            // RTMP-to-SRT replacement retires the old RTMP credit now. A
            // same-protocol replacement moved it above, without a transient N+1.
            session.publication_permit = None;
            // Even if this claim needs a fresh stream after expiry,
            // the replaced connection no longer owns the old generation.
            session.generation += 1;
            // Never reuse a damaged parser. A delayed expiry task cannot
            // extend the original outage window either.
            if !drained
                || session
                    .outage_deadline
                    .is_some_and(|deadline| Instant::now() >= deadline)
            {
                Self::end(&mut map, &stream, session);
            } else {
                session.attached = true;
                session.last_input = Instant::now();
                let previous_holder = session.holder.take();
                let revoked = session.revoked;
                session.revoked = false;
                session.publication_permit = publication_permit;
                let mut st = stream.lock();
                let was_rtmp = matches!(st.ingest, Source::Flv(_));
                let muxer = st.ingest.take_muxer();
                // detach() held the same map/session locks while interrupting
                // the old run. Its final pending part is already below this
                // floor, and cannot be completed by this connection's first IDR.
                session.fresh_part_floor = muxer.as_ref().map_or(0, Muxer::next_part_id);
                st.ingest = Source::resume(kind, stream.cfg, muxer, &self.budget());
                drop(st);
                configure(&mut session, Claim::Resumed);
                let same_owner = match (previous_holder, &session.holder) {
                    (Some(old), Some(new)) => old.same_request(new),
                    (None, None) => true,
                    _ => false,
                };
                if revoked || !same_owner || !was_rtmp || !matches!(kind, SourceKind::Flv) {
                    session.rtmp_progress = Session::new_progress(kind);
                }
                return Ok(Claimed {
                    stream: stream.clone(),
                    generation: session.generation,
                    claim: Claim::Resumed,
                    initial_progress: session.rtmp_progress(session.generation),
                });
            }
        }
        if !self.admits_new_stream(&map) {
            return Err(ClaimError::MemoryLimit);
        }
        if matches!(kind, SourceKind::Flv) && publication_permit.is_none() {
            publication_permit = Some(
                self.rtmp_publications
                    .try_acquire(max_rtmp_publishers)
                    .map_err(|_| ClaimError::PublisherLimit)?,
            );
        }
        let presentation_permit = self
            .presentations
            .try_acquire()
            .map_err(|_| ClaimError::PresentationLimit)?;
        let stream = Arc::new(LiveStream::new(
            path.clone(),
            cfg,
            kind,
            publication_permit,
            presentation_permit,
            self.budget(),
        ));
        let initial_progress = {
            let mut session = stream.session();
            configure(&mut session, Claim::Fresh);
            session.rtmp_progress(0)
        };
        map.insert(path.event_id().to_owned(), stream.clone());
        Ok(Claimed {
            stream,
            generation: 0,
            claim: Claim::Fresh,
            initial_progress,
        })
    }

    pub fn get(&self, event_id: &str) -> Option<Arc<LiveStream>> {
        self.map().get(event_id).cloned()
    }

    /// Whether a takeover of `path` would be refused now because its live
    /// publisher is still sending. Read only; a claim checks again.
    pub fn takeover_waits(&self, path: &StreamPath) -> bool {
        self.takeover_waits_for(path, TakeOver::AfterSilence)
    }

    /// [`Registry::takeover_waits`] for a takeover of this kind.
    pub fn takeover_waits_for(&self, path: &StreamPath, take_over: TakeOver) -> bool {
        let Some(silence) = self.silence_for(take_over) else {
            return false;
        };
        let map = self.map();
        map.get(path.event_id())
            .is_some_and(|stream| stream.session().keeps_stage(silence))
    }

    /// The admission of `path`'s live publisher while a takeover of this
    /// kind would be refused for it ([`Registry::takeover_waits_for`]), to ask
    /// the app whether it still admits it: `None` when the stage would be
    /// taken over anyway, or no app admitted its publisher. Read only.
    pub(crate) fn sending_holder(
        &self,
        path: &StreamPath,
        take_over: TakeOver,
    ) -> Option<(Arc<LiveStream>, u64, Arc<crate::publish_auth::Recheck>)> {
        let silence = self.silence_for(take_over)?;
        let map = self.map();
        let stream = map.get(path.event_id())?.clone();
        drop(map);
        let (generation, holder) = {
            let session = stream.session();
            if !session.keeps_stage(silence) {
                return None;
            }
            (session.generation, session.holder.clone()?)
        };
        Some((stream, generation, holder))
    }

    /// The app no longer admits `generation`'s credentials: the next claim
    /// may take the stream over at once, and the old connection is closed on
    /// its next packet as after any takeover. False if `generation` no longer
    /// holds the stream.
    pub(crate) fn revoke(&self, stream: &Arc<LiveStream>, generation: u64) -> bool {
        let mut session = stream.session();
        if session.generation != generation || !session.attached {
            return false;
        }
        session.revoked = true;
        true
    }

    /// The publisher of `generation` left. With `hold`, the stream stays up
    /// for a reconnect and this returns true: the caller then calls
    /// [`Registry::expire`] when the grace period is over. Otherwise the
    /// stream ends now. Nothing happens if a newer publisher has taken over.
    #[cfg(test)]
    pub fn detach(&self, stream: &Arc<LiveStream>, generation: u64, hold: bool) -> bool {
        let mut map = self.map();
        if !map
            .get(stream.path.event_id())
            .is_some_and(|s| Arc::ptr_eq(s, stream))
        {
            return false;
        }
        let mut session = stream.session();
        if session.generation != generation || !session.attached {
            return false;
        }
        session.unpublish(&stream.path);
        session.attached = false;
        let drained = stream.finish_connection(&mut session);
        session.publication_permit = None;
        if drained && hold {
            // Keep claim() excluded until the previous run and recording tail
            // are closed. A new publisher must not race this interruption.
            return true;
        }
        Self::end(&mut map, stream, session);
        false
    }

    /// Retire one accepted publisher under map -> session -> media order.
    /// A repeated or stale retirement cannot emit callbacks or mutate a
    /// successor's grace.
    #[cfg(test)]
    pub fn retire(
        &self,
        stream: &Arc<LiveStream>,
        generation: u64,
        grace: Duration,
        can_hold: bool,
    ) -> Retirement {
        self.retire_with_receipt(stream, generation, grace, can_hold, false)
            .0
    }

    /// Capture the reply while successor claims are still excluded.
    /// After releasing the registry, a generation lookup could lose an
    /// earned reply or accidentally acknowledge a superseded socket.
    pub(crate) fn retire_with_receipt(
        &self,
        stream: &Arc<LiveStream>,
        generation: u64,
        grace: Duration,
        can_hold: bool,
        client_finished: bool,
    ) -> (Retirement, Option<([u8; 16], u64)>) {
        let mut map = self.map();
        let mapped = map.get(stream.path.event_id());
        let different = mapped.is_some_and(|current| !Arc::ptr_eq(current, stream));
        let absent = mapped.is_none();
        let mut session = stream.session();
        if different || session.generation != generation {
            return (Retirement::Stale, None);
        }
        let closed = stream.lock().closed;
        if absent && !closed {
            return (Retirement::Stale, None);
        }
        session.unpublish(&stream.path);
        if !session.attached || closed {
            session.attached = false;
            session.publication_permit = None;
            // Only stop_all may seal a still-current owner before its socket retires.
            let receipt = if std::mem::take(&mut session.stopped_live)
                && !session.revoked
                && !stream.poisoned()
                && !std::thread::panicking()
            {
                session.rtmp_progress
            } else {
                None
            };
            return (Retirement::Ended, receipt);
        }
        session.hold_remaining(grace, Instant::now());
        session.attached = false;
        let drained = stream.finish_connection(&mut session);
        session.publication_permit = None;
        let receipt = if client_finished && !session.revoked {
            session.rtmp_progress
        } else {
            None
        };
        // Terminal parsing cannot extend the original reconnect deadline.
        let remaining = session.hold_remaining(grace, Instant::now());
        if drained && can_hold && !remaining.is_zero() && stream.has_content() {
            return (Retirement::Held(remaining), receipt);
        }
        Self::end(&mut map, stream, session);
        (Retirement::Ended, receipt)
    }

    /// The grace period for `generation`'s drop is over: ends the stream
    /// unless a publisher has taken it over since. Returns whether it ended.
    pub fn expire(&self, stream: &Arc<LiveStream>, generation: u64) -> bool {
        // The map stays locked from the check to the removal, so a
        // reconnect cannot take the stream over in between.
        let mut map = self.map();
        let session = stream.session();
        if session.generation != generation || session.attached || stream.lock().closed {
            return false;
        }
        Self::end(&mut map, stream, session);
        true
    }

    /// An explicit scoped revocation has no reconnect grace. Flush only media
    /// already accepted before the authority gate closed, then finalise its
    /// recorder. A delayed old owner cannot terminate a replacement stream.
    pub fn terminate(&self, stream: &Arc<LiveStream>, generation: u64) -> bool {
        self.terminate_scoped(stream, generation, false)
    }

    /// Losing the control plane can cut a recording short, even for a
    /// healthy publisher. Only the still-bound live generation is affected.
    pub(crate) fn interrupt_scoped(&self, stream: &Arc<LiveStream>, generation: u64) -> bool {
        self.terminate_scoped(stream, generation, true)
    }

    fn terminate_scoped(
        &self,
        stream: &Arc<LiveStream>,
        generation: u64,
        interrupted: bool,
    ) -> bool {
        let mut map = self.map();
        if !map
            .get(stream.path.event_id())
            .is_some_and(|s| Arc::ptr_eq(s, stream))
        {
            return false;
        }
        let mut session = stream.session();
        if session.generation != generation || stream.lock().closed {
            return false;
        }
        if interrupted && session.attached {
            session.unpublish(&stream.path);
            // The drain can close one epoch and start another. Mark both
            // while the session lock excludes retirement and a new claim.
            session.invalidate_ingest();
            stream.finish_connection(&mut session);
            session.invalidate_ingest();
            session.attached = false;
        }
        Self::end(&mut map, stream, session);
        true
    }

    /// Subscribe before claiming a stream so a stop cannot miss its socket.
    pub(crate) fn rtmp_stop(&self) -> watch::Receiver<()> {
        self.rtmp_stop.subscribe()
    }

    /// The caller bounds this wait within the shared shutdown deadline.
    pub(crate) async fn rtmp_finished(&self) {
        self.rtmp_stop.closed().await;
    }

    /// sapflow is stopping: refuses every claim from now on and ends every
    /// stream at once, with no reconnect grace, under one map lock, so no
    /// publisher can claim a path in between.
    ///
    /// - A live publisher's recording is marked [`IncompleteReason::ServerStopped`]
    ///   (unless it already has a reason).
    /// - A held stream ends as if its grace had passed.
    /// - Any `unpublish` still owed is sent, whichever generation owes it: a
    ///   connection that took the stream over and has not yet published
    ///   leaves its predecessor's `publish` standing, and the stage is ending.
    ///
    /// Each stream's `unpublish` is queued before its recording is released,
    /// so it goes ahead of `recordSegmentComplete`. A connection still running
    /// finds its stream closed; its `Publication` then owes nothing.
    pub fn stop_all(&self) -> Stopped {
        let mut map = self.map();
        self.stopping.store(true, Ordering::Release);
        let streams: Vec<_> = map.values().cloned().collect();
        let mut stopped = Stopped::default();
        for stream in streams {
            let mut session = stream.session();
            if stream.lock().closed {
                continue;
            }
            if session.attached {
                let generation = session.generation;
                // Before the terminal drain, whose loss would otherwise
                // be the recording's first reason.
                session.mark_recording_incomplete(generation, IncompleteReason::ServerStopped);
                stopped.live += 1;
                session.unpublish(&stream.path);
                // The terminal drain can start a codec epoch and roll the
                // recording to a new, unmarked file: mark that one too (a
                // reason it already has is kept). A failed drain must
                // never confirm a prefix to a waiting publisher.
                let drained = stream.finish_connection(&mut session);
                session.mark_recording_incomplete(generation, IncompleteReason::ServerStopped);
                session.attached = false;
                session.stopped_live = drained;
            } else {
                stopped.held += 1;
            }
            Self::end(&mut map, &stream, session);
        }
        drop(map);
        self.rtmp_stop.send_replace(());
        stopped
    }

    /// Frees the path (if still this stream's), closes the stream, and
    /// finishes its recording. Called with the map locked.
    fn end(
        map: &mut HashMap<String, Arc<LiveStream>>,
        stream: &Arc<LiveStream>,
        mut session: MutexGuard<'_, Session>,
    ) {
        session.unpublish(&stream.path);
        if map
            .get(stream.path.event_id())
            .is_some_and(|s| Arc::ptr_eq(s, stream))
        {
            map.remove(stream.path.event_id());
        }
        // A detached owner has already drained or failed. Never retry a
        // partially unwound parser. Explicit termination of a live owner
        // owes its callback before the drain can release a writer.
        if session.attached {
            stream.finish_connection(&mut session);
        } else if stream.poisoned() {
            // A held presentation can be poisoned after its owner retired.
            session.invalidate_ingest();
        }
        session.attached = false;
        session.publication_permit = None;
        stream.close();
        // Actual writer completion follows channel closure, not removal
        // from the registry or a requested transport shutdown.
        let recorder = (session.outgoing.take(), session.recorder.take());
        drop(session);
        drop(recorder);
    }
}

#[cfg(test)]
#[path = "stream_retention_tests.rs"]
mod retention_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_prefixes_are_always_twelve_hex_digits() {
        // The leading zero case: 2026-10-29 12:31:16 UTC to 17:24:28 UTC.
        assert_eq!(prefix_from_nanos(0x0175_955d_0500), "0175955d0500");
        assert_eq!(prefix_from_nanos(0), "000000000000");
        assert_eq!(prefix_from_nanos(u128::MAX), "ffffffffffff");
        assert_eq!(prefix_from_nanos(0x1234_fe4b_1084_8000), "fe4b10848000");
        let prefix = fresh_prefix();
        assert_eq!(prefix.len(), 12);
        assert!(
            prefix
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
    }

    fn claim(reg: &Registry, p: &StreamPath) -> Option<(Arc<LiveStream>, u64, Claim)> {
        reg.claim(p, MuxerConfig::default(), SourceKind::Ts)
    }

    #[test]
    fn h264_aac_only_reaches_new_and_resumed_sources() {
        let (cfg, now) = (MuxerConfig::default(), SystemTime::UNIX_EPOCH);
        for only in [false, true] {
            let budget = Registry::default().with_h264_aac_only(only).budget();
            let audio = sapflow_hls::codec::AacConfig {
                object_type: 2,
                sample_rate_index: 3,
                sample_rate: 48_000,
                channels: 2,
            };
            let muxer = Muxer::audio_only(cfg, audio).expect("AAC");
            for resumed in [None, Some(muxer)] {
                let Source::Flv(mut flv) = Source::resume(SourceKind::Flv, cfg, resumed, &budget)
                else {
                    panic!("an FLV source");
                };
                assert_eq!(flv.video(0, b"\x90hvc1", now).is_err(), only);
            }
        }
    }

    #[test]
    fn one_publisher_per_path() {
        let reg = Registry::default();
        let p = StreamPath::parse("live/event-a").expect("path");
        let (first, g1, c) = claim(&reg, &p).expect("free");
        assert_eq!(c, Claim::Fresh);
        assert!(claim(&reg, &p).is_none());
        assert!(!reg.detach(&first, g1, false));
        assert!(first.lock().closed);
        assert!(reg.get("event-a").is_none());
        let (second, g2, _) = claim(&reg, &p).expect("free again");
        // A late detach or expiry of the old stream must not evict the new one.
        assert!(!reg.detach(&first, g1, false));
        assert!(!reg.expire(&first, g1));
        assert!(reg.get("event-a").is_some_and(|s| Arc::ptr_eq(&s, &second)));
        assert!(!second.lock().closed);
        let _ = g2;
    }

    #[test]
    fn a_held_stream_is_taken_over_by_a_reconnect() {
        let reg = Registry::default();
        let p = StreamPath::parse("live/event-a").expect("path");
        let (first, g1, _) = claim(&reg, &p).expect("free");
        let prefix = first.lock().prefix.clone();
        assert!(reg.detach(&first, g1, true));
        // Held: still served, not closed, and free to take over.
        assert!(!first.lock().closed);
        assert!(reg.get("event-a").is_some());
        let (again, g2, c) = reg
            .claim(&p, MuxerConfig::default(), SourceKind::Flv)
            .expect("held");
        assert_eq!(c, Claim::Resumed);
        assert!(Arc::ptr_eq(&first, &again));
        assert!(g2 > g1);
        assert_eq!(again.lock().prefix, prefix);
        assert!(matches!(again.lock().ingest, Source::Flv(_)));
        // The first drop's grace running out changes nothing now.
        assert!(!reg.expire(&first, g1));
        assert!(!again.lock().closed);
        assert!(claim(&reg, &p).is_none(), "attached again");
        // The second drop, expired: the stream ends.
        assert!(reg.detach(&again, g2, true));
        assert!(reg.expire(&again, g2));
        assert!(again.lock().closed);
        assert!(reg.get("event-a").is_none());
        assert_eq!(claim(&reg, &p).expect("free").2, Claim::Fresh);
    }

    #[test]
    fn a_live_stream_is_taken_over_only_when_asked() {
        let reg = Registry::default();
        let p = StreamPath::parse("live/event-a").expect("path");
        let (first, g1, _) = claim(&reg, &p).expect("free");
        assert!(claim(&reg, &p).is_none(), "plain claim still refused");
        let (again, g2, c) = reg
            .claim_or_take_over(&p, MuxerConfig::default(), SourceKind::Ts)
            .expect("taken over");
        assert_eq!(c, Claim::Resumed);
        assert!(Arc::ptr_eq(&first, &again));
        assert!(g2 > g1);
        assert!(!first.session().owns_connection(g1));
        assert!(again.session().owns_connection(g2));
        // The replaced connection leaving later changes nothing.
        assert!(!reg.detach(&first, g1, true));
        assert!(!reg.expire(&first, g1));
        assert!(!again.lock().closed);
        assert!(again.session().owns_connection(g2));
    }

    #[test]
    fn a_live_publisher_still_sending_keeps_its_stage() {
        let reg = Registry::default().with_takeover_silence(Duration::from_secs(3));
        let p = StreamPath::parse("live/event-a").expect("path");
        let take_over = || reg.claim_or_take_over(&p, MuxerConfig::default(), SourceKind::Ts);
        let (first, g1, _) = claim(&reg, &p).expect("free");
        // Just attached and then sending: a second connection with the same
        // credentials is refused, and the first keeps its stage.
        assert!(take_over().is_none(), "refused while the first attaches");
        first.session().note_input();
        assert!(take_over().is_none(), "refused while the first sends");
        assert!(first.session().owns_connection(g1));
        // Quiet for less than the silence: still refused.
        first.session().backdate_input(Duration::from_secs(2));
        assert!(take_over().is_none(), "refused before the silence is up");
        // Quiet for longer, as an encoder that changed network is: the
        // reconnect takes the stage over.
        first.session().backdate_input(Duration::from_secs(4));
        let (again, g2, c) = take_over().expect("taken over after the silence");
        assert_eq!(c, Claim::Resumed);
        assert!(Arc::ptr_eq(&first, &again) && g2 > g1);
        assert!(!first.session().owns_connection(g1));
        // The new owner has only just attached: it keeps the stage in turn.
        assert!(
            take_over().is_none(),
            "the new owner is not taken over at once"
        );
        assert!(again.session().owns_connection(g2));
        // A held stage, its publisher gone, resumes at once as before.
        assert!(reg.detach(&again, g2, true));
        let (resumed, g3, c) = take_over().expect("a held stage resumes");
        assert_eq!(c, Claim::Resumed);
        assert!(Arc::ptr_eq(&again, &resumed) && g3 > g2);
    }

    #[test]
    fn a_caller_holding_the_streams_own_secret_waits_only_a_short_silence() {
        let reg = Registry::default().with_takeover_silence(Duration::from_secs(3));
        let p = StreamPath::parse("live/event-a").expect("path");
        let (first, g1, _) = claim(&reg, &p).expect("free");
        first.session().note_input();
        let attempt = |take_over: TakeOver| {
            reg.claim_configured(
                &p,
                MuxerConfig::default(),
                SourceKind::Ts,
                take_over,
                16,
                |_, _| {},
            )
        };
        // Still sending: refused to everyone, a proven caller included.
        assert_eq!(
            attempt(TakeOver::Never).err(),
            Some(ClaimError::AlreadyLive)
        );
        assert_eq!(
            attempt(TakeOver::AfterSilence).err(),
            Some(ClaimError::Sending)
        );
        assert_eq!(attempt(TakeOver::Proven).err(), Some(ClaimError::Sending));
        assert!(reg.takeover_waits_for(&p, TakeOver::Proven));
        // Quiet for longer than the proven silence, well short of the other.
        first
            .session()
            .backdate_input(PROVEN_TAKEOVER_SILENCE + Duration::from_millis(200));
        assert!(!reg.takeover_waits_for(&p, TakeOver::Proven));
        assert!(reg.takeover_waits(&p));
        assert_eq!(
            attempt(TakeOver::AfterSilence).err(),
            Some(ClaimError::Sending)
        );
        let (again, g2, c) = attempt(TakeOver::Proven).expect("taken over after the short silence");
        assert_eq!(c, Claim::Resumed);
        assert!(Arc::ptr_eq(&first, &again) && g2 > g1);
        assert!(!first.session().owns_connection(g1));
        // Never longer than the takeover silence: with none, at once.
        let open = Registry::default().with_proven_silence(Duration::from_secs(60));
        let (live, _, _) = claim(&open, &p).expect("free");
        live.session().note_input();
        assert!(!open.takeover_waits_for(&p, TakeOver::Proven));
    }

    #[test]
    fn a_revoked_holder_is_taken_over_at_once() {
        let reg = Registry::default().with_takeover_silence(Duration::from_secs(3));
        let p = StreamPath::parse("live/event-a").expect("path");
        let (first, g1, _) = claim(&reg, &p).expect("free");
        first.session().note_input();
        assert!(reg.takeover_waits(&p));
        assert!(
            reg.sending_holder(&p, TakeOver::AfterSilence).is_none(),
            "no app admitted it, so there is nothing to ask"
        );
        assert!(!reg.revoke(&first, g1 + 1), "not the holder's generation");
        assert!(reg.revoke(&first, g1));
        assert!(!reg.takeover_waits(&p), "revoked while still sending");
        let (again, g2, c) = reg
            .claim_or_take_over(&p, MuxerConfig::default(), SourceKind::Ts)
            .expect("taken over at once");
        assert_eq!(c, Claim::Resumed);
        assert!(g2 > g1 && !first.session().owns_connection(g1));
        assert!(reg.takeover_waits(&p), "the new owner is not revoked");
        assert!(
            !reg.revoke(&again, g1),
            "the old generation cannot revoke the new"
        );
    }

    #[test]
    fn zero_silence_takes_over_at_once_as_before() {
        let reg = Registry::default().with_takeover_silence(Duration::ZERO);
        let p = StreamPath::parse("live/event-a").expect("path");
        let (first, g1, _) = claim(&reg, &p).expect("free");
        first.session().note_input();
        let (_, g2, c) = reg
            .claim_or_take_over(&p, MuxerConfig::default(), SourceKind::Ts)
            .expect("taken over at once");
        assert_eq!(c, Claim::Resumed);
        assert!(g2 > g1);
    }

    #[tokio::test]
    async fn recorder_setup_is_atomic_with_admission_before_a_real_takeover() {
        use std::sync::mpsc;

        let mut fixture = crate::publish::loss_tests::Fixture::new();
        let path = StreamPath::parse("live/event-a").expect("path");
        let factory = RecorderFactory::new(
            fixture
                .app
                .config
                .recordings
                .as_ref()
                .expect("recording root"),
            &path,
            fixture.app.callbacks.clone(),
            0,
            fixture.app.recording_limits.clone(),
        );
        let registry = fixture.app.streams.clone();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let first = std::thread::spawn(move || {
            registry
                .claim_configured(
                    &path,
                    MuxerConfig::default(),
                    SourceKind::Ts,
                    true,
                    16,
                    |s, c| {
                        assert_eq!(c, Claim::Fresh);
                        entered_tx.send(()).expect("setup entered");
                        release_rx
                            .recv_timeout(Duration::from_secs(5))
                            .expect("release setup");
                        s.recorder_factory = Some(factory);
                        s.recorder = s.recorder_factory.as_ref().map(RecorderFactory::start);
                    },
                )
                .expect("first claim")
        });
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("held setup");
        assert!(matches!(
            fixture.app.streams.streams.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ));
        let app = fixture.app.clone();
        let runtime = tokio::runtime::Handle::current();
        let (attempt_tx, attempt_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let second = std::thread::spawn(move || {
            let _entered = runtime.enter();
            attempt_tx.send(()).expect("takeover attempted");
            let request = sapflow_core::PublishRequest::parse_srt_stream_id(
                "publish:live/event-a:fixture:fixture",
            )
            .expect("request");
            let publication = crate::publish::Publication::begin(
                &app,
                &request,
                SourceKind::Ts,
                "127.0.0.1".parse().expect("loopback"),
            )
            .expect("real takeover");
            done_tx.send(()).expect("takeover completed");
            publication
        });
        attempt_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("attempt");
        assert!(matches!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        release_tx.send(()).expect("finish first setup");
        let (stream, generation, _) = first.join().expect("first thread");
        let mut publication = second.join().expect("second thread");
        assert!(!stream.session().owns_connection(generation));
        assert!(stream.session().recorder.is_some());
        crate::publish::loss_tests::Fixture::feed(&mut publication);
        publication.end();
        fixture.completion("finalised").await;
        assert_eq!(fixture.scope.observations.counts().recordings_finalised, 1);
        assert_eq!(fixture.scope.observations.counts().recordings_incomplete, 0);
    }
}

#[cfg(test)]
mod grace_tests {
    use super::*;
    #[test]
    fn delayed_expiry_task_cannot_allow_a_claim_past_the_original_deadline() {
        let registry = Registry::default();
        let path = StreamPath::parse("live/event-expired").expect("valid epoch regression fixture");
        let (stream, generation, _) = registry
            .claim(&path, MuxerConfig::default(), SourceKind::Ts)
            .expect("valid epoch regression fixture");
        stream.session().hold_remaining(
            Duration::from_secs(1),
            Instant::now() - Duration::from_secs(2),
        );
        assert!(registry.detach(&stream, generation, true));
        let (fresh, _, claim) = registry
            .claim(&path, MuxerConfig::default(), SourceKind::Ts)
            .expect("valid epoch regression fixture");
        assert_eq!(claim, Claim::Fresh);
        assert!(!Arc::ptr_eq(&stream, &fresh));
        assert!(stream.lock().closed);
    }

    #[test]
    fn failed_connections_keep_original_deadline_but_media_recovery_rearms_it() {
        let now = Instant::now();
        let mut session = Session {
            generation: 0,
            attached: true,
            last_input: Instant::now(),
            holder: None,
            revoked: false,
            rtmp_progress: None,
            stopped_live: false,
            publication_permit: None,
            fresh_part_floor: 0,
            recorder: None,
            outgoing: None,
            rolls: RollBudget::new(RollLimit::default()),
            recorder_factory: None,
            outage_deadline: None,
            clean_close: None,
            terminal_loss: None,
            unpublish: None,
        };
        let grace = Duration::from_secs(90);
        assert_eq!(session.hold_remaining(grace, now), grace);
        assert_eq!(
            session.hold_remaining(grace, now + Duration::from_secs(80)),
            Duration::from_secs(10)
        );
        assert_eq!(session.hold_remaining(grace, now + grace), Duration::ZERO);
        session.recovered();
        assert_eq!(
            session.hold_remaining(grace, now + Duration::from_secs(3600)),
            grace
        );
        assert_eq!(session.hold_remaining(Duration::ZERO, now), Duration::ZERO);
    }
}

#[cfg(test)]
mod publication_capacity_tests {
    use super::*;
    use std::cell::Cell;

    fn path(id: &str) -> StreamPath {
        StreamPath::parse(&format!("live/event-{id}")).expect("generated path")
    }

    fn attach(
        registry: &Registry,
        limit: usize,
        id: &str,
        kind: SourceKind,
    ) -> Result<(Arc<LiveStream>, u64, Claim), ClaimError> {
        registry.claim_configured(
            &path(id),
            MuxerConfig::default(),
            kind,
            true,
            limit,
            |_, _| {},
        )
    }

    #[test]
    fn exact_publisher_cap_refuses_before_configuration_and_releases_on_retire() {
        let registry = Registry::default();
        let limit = 2;
        let (first, g1, _) = attach(&registry, limit, "first", SourceKind::Flv).expect("first");
        let (second, _, _) = attach(&registry, limit, "second", SourceKind::Flv).expect("second");
        let configured = Cell::new(false);
        assert!(matches!(
            registry.claim_configured(
                &path("third"),
                MuxerConfig::default(),
                SourceKind::Flv,
                true,
                limit,
                |_, _| configured.set(true)
            ),
            Err(ClaimError::PublisherLimit)
        ));
        assert!(!configured.get());
        assert!(registry.get("event-third").is_none());
        assert!(matches!(
            registry.claim_configured(
                &path("first"),
                MuxerConfig::default(),
                SourceKind::Flv,
                false,
                limit,
                |_, _| configured.set(true)
            ),
            Err(ClaimError::AlreadyLive)
        ));
        assert!(!configured.get());
        assert_eq!(registry.active_rtmp_publishers(), 2);
        assert!(matches!(
            registry.retire(&first, g1, Duration::ZERO, false),
            Retirement::Ended
        ));
        assert!(first.lock().closed, "retained old Arc is still present");
        assert_eq!(registry.active_rtmp_publishers(), 1);
        let _third =
            attach(&registry, limit, "third", SourceKind::Flv).expect("freed owner credit");
        assert_eq!(registry.active_rtmp_publishers(), 2);
        assert!(!second.lock().closed);
    }

    #[test]
    fn same_path_takeover_at_capacity_transfers_credit_and_all_stale_retirements_are_inert() {
        let registry = Registry::default();
        let limit = 1;
        let (old, old_generation, _) =
            attach(&registry, limit, "same", SourceKind::Flv).expect("old");
        let (new, generation, claim) =
            attach(&registry, limit, "same", SourceKind::Flv).expect("full-cap takeover");
        assert_eq!(claim, Claim::Resumed);
        assert!(Arc::ptr_eq(&old, &new));
        assert!(generation > old_generation);
        assert_eq!(registry.active_rtmp_publishers(), 1);
        assert!(matches!(
            registry.retire(&old, old_generation, Duration::ZERO, false),
            Retirement::Stale
        ));
        assert!(!registry.detach(&old, old_generation, false));
        assert!(!registry.terminate(&old, old_generation));
        assert!(!registry.expire(&old, old_generation));
        assert_eq!(registry.active_rtmp_publishers(), 1);
        assert!(new.session().owns_connection(generation));
        assert!(matches!(
            attach(&registry, limit, "other", SourceKind::Flv),
            Err(ClaimError::PublisherLimit)
        ));
        assert!(registry.terminate(&new, generation));
        assert_eq!(registry.active_rtmp_publishers(), 0);
    }

    #[test]
    fn expired_takeover_and_external_termination_never_confirm_an_old_socket() {
        for client_finished in [false, true] {
            let registry = Registry::default();
            let (old, generation, _) = attach(&registry, 1, "same", SourceKind::Flv).expect("old");
            old.session().outage_deadline = Some(Instant::now());
            let (new, current, claim) =
                attach(&registry, 1, "same", SourceKind::Flv).expect("successor");
            assert_eq!(claim, Claim::Fresh);
            assert!(!Arc::ptr_eq(&old, &new));
            assert!(old.lock().closed);
            assert_eq!(
                registry
                    .retire_with_receipt(&old, generation, Duration::ZERO, false, client_finished)
                    .1,
                None
            );
            assert!(registry.terminate(&new, current));
            // Even once no entry is mapped to this name, a detached
            // generation must never become eligible for a clean reply.
            for (stream, g) in [(&old, generation), (&new, current)] {
                assert_eq!(
                    registry
                        .retire_with_receipt(stream, g, Duration::ZERO, false, client_finished)
                        .1,
                    None
                );
            }
        }
    }

    #[test]
    fn stop_receipts_are_single_use_and_a_panicking_drain_cannot_block_its_neighbour() {
        let registry = Registry::default();
        let (bad, g, _) = attach(&registry, 2, "bad", SourceKind::Flv).expect("owner");
        let (good, h, _) = attach(&registry, 2, "good", SourceKind::Flv).expect("other");
        let expected = good.session().rtmp_progress(h).expect("receipt");
        bad.panic_on_finish.store(true, Ordering::Relaxed);
        assert_eq!(registry.stop_all().live, 2);
        assert!(registry.get("event-bad").is_none());
        assert!(registry.get("event-good").is_none());
        assert!(bad.lock().closed && good.lock().closed);
        assert_eq!(registry.active_rtmp_publishers(), 0);
        let receipt = |stream, generation, finished| {
            registry
                .retire_with_receipt(stream, generation, Duration::ZERO, false, finished)
                .1
        };
        assert_eq!(receipt(&bad, g, false), None);
        assert_eq!(receipt(&good, h, false), Some(expected));
        assert_eq!(receipt(&good, h, true), None);
        assert_eq!(receipt(&bad, g, true), None);
    }

    #[test]
    fn failed_terminal_ingest_never_holds_a_permit_or_resumes_a_damaged_stream() {
        for takeover in [false, true] {
            let registry = Registry::default().with_takeover_silence(Duration::ZERO);
            let claim = || attach(&registry, 1, "fault", SourceKind::Flv).expect("owner");
            let (failed, generation, _) = claim();
            let old = failed.session().rtmp_progress(generation).expect("receipt");
            failed.panic_on_finish.store(true, Ordering::Relaxed);
            if !takeover {
                let (outcome, receipt) = registry.retire_with_receipt(
                    &failed,
                    generation,
                    Duration::from_secs(60),
                    true,
                    true,
                );
                assert!(matches!(outcome, Retirement::Ended));
                assert!(registry.get("event-fault").is_none());
                assert_eq!(receipt, None);
                assert_eq!(registry.active_rtmp_publishers(), 0);
            }
            let (next, current, how) = claim();
            assert_eq!(how, Claim::Fresh);
            assert!(!Arc::ptr_eq(&failed, &next));
            assert!(failed.lock().closed);
            assert_ne!(next.session().rtmp_progress(current), Some(old));
            assert_eq!(registry.active_rtmp_publishers(), 1);
            assert!(registry.terminate(&next, current));
            assert_eq!(registry.active_rtmp_publishers(), 0);
        }
    }

    #[test]
    fn receipt_belongs_only_to_the_draining_owner_and_survives_a_new_claim() {
        for revoke in [false, true] {
            let registry = Registry::default();
            let (stream, generation, _) =
                attach(&registry, 1, "retired", SourceKind::Flv).expect("owner");
            let expected = stream
                .session()
                .rtmp_progress(generation)
                .expect("admitted");
            if revoke {
                assert!(registry.revoke(&stream, generation));
            }
            let (_, receipt) =
                registry.retire_with_receipt(&stream, generation, Duration::ZERO, false, true);
            let (next, g, _) = attach(&registry, 1, "retired", SourceKind::Flv).expect("next");
            assert_ne!(next.session().rtmp_progress(g), Some(expected));
            assert_eq!(receipt, (!revoke).then_some(expected));
            assert_eq!(
                registry
                    .retire_with_receipt(&stream, generation, Duration::ZERO, false, true)
                    .1,
                None
            );
        }
    }

    #[test]
    fn progress_only_follows_the_same_unrevoked_rtmp_publisher() {
        for via in [None, Some(SourceKind::Ts), Some(SourceKind::Es)] {
            let registry = Registry::default().with_takeover_silence(Duration::ZERO);
            let join = |kind| attach(&registry, 1, "progress", kind).expect("admitted owner");
            let (old, g, _) = join(SourceKind::Flv);
            let epoch = old.session().rtmp_progress(g).expect("RTMP receipt").0;
            old.session().accepted_rtmp_aac(Some(31));
            if let Some(kind) = via {
                let (other, generation, _) = join(kind);
                assert!(other.session().rtmp_progress(generation).is_none());
            } else {
                assert!(registry.revoke(&old, g));
            }
            assert_eq!(old.session().rtmp_progress(g), None);
            let (current, g, _) = join(SourceKind::Flv);
            let (next, count) = current.session().rtmp_progress(g).expect("RTMP receipt");
            assert_ne!(next, epoch);
            assert_eq!(count, 0);
            current.session().accepted_rtmp_aac(None);
            current.session().accepted_rtmp_aac(Some(10));
            let (again, g, _) = join(SourceKind::Flv);
            assert_eq!(again.session().rtmp_progress(g), None);
        }
    }

    #[test]
    fn cross_protocol_refusal_is_atomic_and_rtmp_to_srt_releases_credit() {
        let registry = Registry::default();
        let limit = 1;
        let (srt, srt_generation, _) =
            attach(&registry, limit, "srt", SourceKind::Ts).expect("SRT");
        let (rtmp, _, _) = attach(&registry, limit, "rtmp", SourceKind::Flv).expect("RTMP");
        let before_prefix = srt.lock().prefix.clone();
        let before_version = srt.version();
        let configured = Cell::new(false);
        assert!(matches!(
            registry.claim_configured(
                &path("srt"),
                MuxerConfig::default(),
                SourceKind::Flv,
                true,
                limit,
                |_, _| configured.set(true)
            ),
            Err(ClaimError::PublisherLimit)
        ));
        assert!(!configured.get());
        assert!(srt.session().owns_connection(srt_generation));
        assert!(matches!(srt.lock().ingest, Source::Ts(_)));
        assert_eq!(srt.lock().prefix, before_prefix);
        assert_eq!(srt.version(), before_version);
        let (as_srt, _, _) =
            attach(&registry, limit, "rtmp", SourceKind::Ts).expect("SRT replacement");
        assert!(Arc::ptr_eq(&rtmp, &as_srt));
        assert_eq!(registry.active_rtmp_publishers(), 0);
        let (as_rtmp, _, _) =
            attach(&registry, limit, "srt", SourceKind::Flv).expect("now capacity");
        assert!(Arc::ptr_eq(&srt, &as_rtmp));
        assert_eq!(registry.active_rtmp_publishers(), 1);
    }

    #[test]
    fn detached_grace_reconnect_reacquires_only_available_actual_owner_capacity() {
        let registry = Registry::default();
        let limit = 1;
        let (held, old_generation, _) =
            attach(&registry, limit, "held", SourceKind::Flv).expect("first");
        assert!(registry.detach(&held, old_generation, true));
        assert_eq!(registry.active_rtmp_publishers(), 0);
        let (other, generation, _) =
            attach(&registry, limit, "other", SourceKind::Flv).expect("other");
        assert!(matches!(
            attach(&registry, limit, "held", SourceKind::Flv),
            Err(ClaimError::PublisherLimit)
        ));
        assert!(
            !held.lock().closed,
            "refusal does not destroy the held presentation"
        );
        assert!(!held.session().attached);
        registry.retire(&other, generation, Duration::ZERO, false);
        let (resumed, current, claim) =
            attach(&registry, limit, "held", SourceKind::Flv).expect("freed credit");
        assert!(Arc::ptr_eq(&held, &resumed));
        assert_eq!(claim, Claim::Resumed);
        assert!(!registry.expire(&held, old_generation));
        assert!(resumed.session().owns_connection(current));
        assert_eq!(registry.active_rtmp_publishers(), 1);
    }

    #[test]
    fn actual_held_retirement_releases_credit_before_cache_and_expiry_owners() {
        let registry = Registry::default();
        let limit = 1;
        let (stream, generation, _) =
            attach(&registry, limit, "held-media", SourceKind::Flv).expect("owner");
        stream
            .apply(|source, now| {
                let Source::Flv(flv) = source else {
                    panic!("FLV")
                };
                flv.declare_tracks(sapflow_hls::TrackSet::AudioOnly, now)?;
                flv.audio_at(0, &[0xaf, 0, 0x11, 0x88], now)?;
                let mut update = Default::default();
                for frame in 0..64u64 {
                    // Storage/retirement fixture, not decode-quality media.
                    update = flv.audio_at(
                        (frame * 1024 * 1000 / 48_000) as u32,
                        &[0xaf, 1, 0x5a, 0x5a, 0x5a],
                        now,
                    )?;
                }
                Ok(update)
            })
            .expect("accepted bounded audio");
        assert!(stream.has_content());
        assert!(matches!(
            registry.retire(&stream, generation, Duration::from_secs(60), true),
            Retirement::Held(_)
        ));
        assert_eq!(registry.active_rtmp_publishers(), 0);
        assert!(!stream.lock().closed);
        let (_other, _, _) =
            attach(&registry, limit, "other", SourceKind::Flv).expect("credit already freed");
        assert_eq!(registry.active_rtmp_publishers(), 1);
        assert!(registry.expire(&stream, generation));
        assert_eq!(
            registry.active_rtmp_publishers(),
            1,
            "expiry cannot free a different owner"
        );
    }

    #[test]
    fn expired_same_path_takeover_moves_the_full_cap_credit_into_the_fresh_object() {
        let registry = Registry::default();
        let limit = 1;
        let (old, old_generation, _) =
            attach(&registry, limit, "expired", SourceKind::Flv).expect("old");
        old.session().hold_remaining(
            Duration::from_secs(1),
            Instant::now() - Duration::from_secs(2),
        );
        let (fresh, current, claim) =
            attach(&registry, limit, "expired", SourceKind::Flv).expect("full-cap fresh successor");
        assert_eq!(claim, Claim::Fresh);
        assert!(!Arc::ptr_eq(&old, &fresh));
        assert!(old.lock().closed);
        assert_eq!(registry.active_rtmp_publishers(), 1);
        assert!(matches!(
            registry.retire(&old, old_generation, Duration::ZERO, false),
            Retirement::Stale
        ));
        assert!(fresh.session().owns_connection(current));
        assert_eq!(registry.active_rtmp_publishers(), 1);
    }

    #[test]
    fn concurrent_distinct_path_claims_count_only_two_real_owners() {
        let registry = Arc::new(Registry::default());
        let limit = 2;
        let barrier = Arc::new(std::sync::Barrier::new(5));
        let mut threads = Vec::new();
        for i in 0..4 {
            let (registry, barrier) = (registry.clone(), barrier.clone());
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                attach(&registry, limit, &format!("parallel-{i}"), SourceKind::Flv)
            }));
        }
        barrier.wait();
        let results = threads
            .into_iter()
            .map(|t| t.join().expect("bounded claim worker"))
            .collect::<Vec<_>>();
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 2);
        assert_eq!(
            results
                .iter()
                .filter(|r| matches!(r, Err(ClaimError::PublisherLimit)))
                .count(),
            2
        );
        assert_eq!(registry.active_rtmp_publishers(), 2);
        for (stream, generation, _) in results.into_iter().flatten() {
            registry.retire(&stream, generation, Duration::ZERO, false);
        }
        assert_eq!(registry.active_rtmp_publishers(), 0);
    }

    #[test]
    fn unpublished_fresh_configuration_unwind_rolls_back_owner_credit() {
        let registry = Registry::default();
        let limit = 1;
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = registry.claim_configured(
                &path("unpublished"),
                MuxerConfig::default(),
                SourceKind::Flv,
                true,
                limit,
                |_, _| panic!("test-only fresh setup failure"),
            );
        }));
        assert!(failed.is_err());
        assert!(registry.get("event-unpublished").is_none());
        assert_eq!(registry.active_rtmp_publishers(), 0);
        assert_eq!(registry.presentations.active(), 0);
        assert!(attach(&registry, limit, "accepted", SourceKind::Flv).is_ok());
    }
}
