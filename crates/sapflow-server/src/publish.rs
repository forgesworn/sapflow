//! What happens around one publish, whichever protocol it came in on:
//! claiming the path, the callbacks, recording, and the cleanup.

use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use sapflow_core::limits::RateCap;

use sapflow_core::{Delivered, Health, PublishError, PublishRequest, StreamEvent};
use sapflow_hls::MuxerConfig;

use crate::App;
use crate::callback::Callbacks;
use crate::publish_sessions::ScopedLease;
#[cfg(test)]
use crate::recorder::Recorder;
use crate::recorder::{IncompleteReason, RecorderFactory};
use crate::stream::{Claim, ClaimError, Claimed, LiveStream, Retirement, Source, SourceKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Request(PublishError),
    AlreadyLive,
    /// The configured per-protocol RTMP publication cap is already owned.
    PublisherLimit,
    /// All resident presentations are owned, including held or removed streams.
    PresentationLimit,
    /// The live fragment budget is too full to take a new stream
    /// (`stream::NEW_STREAM_FRAGMENT_PERCENT`).
    MemoryLimit,
    /// Too many failed attempts from this address recently.
    Throttled,
    /// The app that authorises publishers answered 403: this publisher may
    /// not publish here (a gig that cannot take one). SRT and RTMP refuse it
    /// as they refuse a wrong key; WHIP answers 403.
    Forbidden,
    /// The app that authorises publishers (`SAPFLOW_PUBLISH_AUTH_URL`) gave
    /// no usable answer: unreachable, too slow, or neither 2xx nor 401/403.
    /// Carries nothing the app said.
    AuthUnavailable,
    /// sapflow is stopping (SIGTERM or ctrl-c) and takes no new publisher.
    Stopping,
}

/// How long a publisher's admission waits for the app to say whether it
/// still admits the live publisher ([`Publication::recheck_holder`]). With
/// the admission's own 3 s it stays inside the SRT listener's 5 s accept
/// wait; an SRT caller whose own connect timeout is shorter (libsrt's
/// default is 3 s) may give up first, unanswered.
pub const RECHECK_LIMIT: Duration = Duration::from_secs(1);

/// Proof that [`Publication::admit`] admitted a request; spent by
/// [`Publication::claim_admitted`].
#[derive(Debug)]
pub struct Admitted {
    /// The SRT passphrase the app holds for this stream, from
    /// [`Publication::admit_srt_key`]. Its `Debug` is redacted.
    srt_key: Option<sapflow_srt::crypto::CryptoConfig>,
    /// What the app admitted this publisher with, kept with its stream so
    /// the app can be asked again later; `None` when no app admitted it.
    holder: Option<Arc<crate::publish_auth::Recheck>>,
    /// The caller's SRT key material unwrapped with the passphrase the app
    /// holds for this stream ([`Admitted::proved_stream_key`]).
    holds_stream_key: bool,
}

impl Admitted {
    /// The SRT passphrase the app returned, if any. The caller must check the
    /// caller's key material against it before
    /// [`Publication::claim_admitted`], which refuses while it is still here.
    pub fn take_srt_key(&mut self) -> Option<sapflow_srt::crypto::CryptoConfig> {
        self.srt_key.take()
    }

    /// What a scoped session's claim carries: its session admitted it, and
    /// it never takes a stream over.
    fn scoped() -> Self {
        Self {
            srt_key: None,
            holder: None,
            holds_stream_key: false,
        }
    }

    /// The caller's key material passed the check against the passphrase the
    /// app returned for this stream ([`Admitted::take_srt_key`]), which never
    /// crosses the network. Its claim waits only for the short
    /// [`crate::stream::TakeOver::Proven`] silence, so the stream's encoder,
    /// back on a new network, is not made to wait for the full takeover
    /// silence; a publisher still sending keeps its stage even from it.
    pub fn proved_stream_key(&mut self) {
        self.holds_stream_key = true;
    }
}

/// Why a scoped SRT caller was refused ([`Publication::begin_scoped_srt`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopedRefusal {
    Policy(Refusal),
    /// Its key material does not match the session's passphrase and key
    /// length, or it sent none. Nothing was reserved or claimed for it.
    Key(sapflow_srt::KeyCheckError),
    /// Its key material already admitted another connection: a replayed
    /// handshake. Nothing was reserved or claimed for it.
    Replay,
    /// Its key material could not be written to the replay store. Nothing
    /// was reserved or claimed for it.
    Unrecorded,
}

/// A live publisher went over the bitrate cap and is dropped.
#[derive(Debug)]
pub struct OverRate;

impl std::fmt::Display for OverRate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("over the publish bitrate cap")
    }
}

pub struct Publication {
    app: Arc<App>,
    pub stream: Arc<LiveStream>,
    generation: u64,
    initial_progress: Option<([u8; 16], u64)>,
    advertised_progress: bool,
    published: bool,
    retired: bool,
    connected: Instant,
    last_health: Instant,
    /// The muxer's part counter at the last health report, to tell a stream
    /// that has stopped publishing from one that is still measured.
    health_progress: Option<u64>,
    /// The transport's count of packets it gave up on, where it keeps one.
    transport_dropped: Option<Arc<AtomicU64>>,
    rate: RateCap,
    scope: Option<ScopedLease>,
    callbacks: Callbacks,
    grace: Duration,
    /// Input is timed by [`Publication::note_arrival`] (SRT, whose media is
    /// delivered up to its latency after it arrives), not by each push.
    arrival_clock: bool,
}

/// A bounded connection-scoped loss notice, independent of the media queue.
/// It never looks up a path that a newer publication might now own.
#[derive(Clone)]
pub struct PublicationLoss {
    stream: Arc<LiveStream>,
    generation: u64,
    scope: Option<ScopedLease>,
}
impl PublicationLoss {
    /// A terminal fault also applies to any codec change still queued.
    pub fn mark_incomplete(&self, reason: IncompleteReason) {
        self.with_session(|session| session.transport_loss(self.generation, reason));
    }

    /// An in-band loss is ordered with the media. Later epochs on a
    /// continuing connection need not inherit this recording's damage.
    pub fn mark_current_incomplete(&self, reason: IncompleteReason) {
        self.with_session(|session| session.mark_recording_incomplete(self.generation, reason));
    }

    fn with_session(&self, action: impl FnOnce(&mut crate::stream::Session)) {
        let mark = || action(&mut self.stream.session());
        if let Some(scope) = &self.scope {
            // Revoke/end and this notice share gate -> session lock order.
            // Authority cutoff itself is not evidence of a missing sample.
            let _ = scope.with_open(mark);
        } else {
            mark();
        }
    }

    /// The transport closed in order with nothing dropped, so a final audio
    /// PES cut short by the sender may be trimmed instead of marking loss.
    pub fn mark_clean_close(&self) {
        let mark = || self.stream.session().mark_clean_close(self.generation);
        if let Some(scope) = &self.scope {
            // After revocation the terminal drain has already run strictly.
            let _ = scope.with_open(mark);
        } else {
            mark();
        }
    }
}

#[derive(Debug)]
pub enum PushError {
    Ingest(sapflow_hls::IngestError),
    Revoked,
    /// A newer connection has taken this stream over.
    Superseded,
}
impl std::fmt::Display for PushError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ingest(e) => e.fmt(f),
            Self::Revoked => f.write_str("publish-session admission closed"),
            Self::Superseded => f.write_str("a newer connection took this stream over"),
        }
    }
}

/// The health callback for a muxer that has a segment to measure. Audio is
/// either codec: `Muxer::audio()` is AAC only.
fn health_of(m: &sapflow_hls::Muxer) -> Option<Health> {
    let (bps, keyframe) = m.recent(6)?;
    Some(Health {
        bitrate_kbps: bps / 1000,
        keyframe_interval_ms: m.video().map(|_| keyframe.as_millis() as u64),
        audio: m.audio_config().is_some(),
        breaks: m.breaks(),
        transport_dropped: None,
        delivered: Delivered::default(),
    })
}

/// Whether the muxer published nothing between two health reports. Reports
/// closer together than two segments prove nothing either way.
fn stalled(before: Option<u64>, now: u64, since_last: Duration, target_secs: u64) -> bool {
    before == Some(now) && since_last >= Duration::from_secs(target_secs.saturating_mul(2))
}

/// What the transport's counter reads now, if it keeps one.
fn dropped_so_far(counter: Option<&AtomicU64>) -> Option<u64> {
    counter.map(|dropped| dropped.load(Ordering::Relaxed))
}

#[cfg(test)]
mod health_tests {
    use super::*;

    #[test]
    fn health_reports_drops_only_for_a_transport_that_counts_them() {
        assert_eq!(dropped_so_far(None), None);
        let counter = AtomicU64::new(0);
        assert_eq!(dropped_so_far(Some(&counter)), Some(0));
        counter.store(3600, Ordering::Relaxed);
        assert_eq!(dropped_so_far(Some(&counter)), Some(3600));
    }

    #[test]
    fn a_stream_that_published_nothing_between_reports_is_stalled() {
        let long = Duration::from_secs(30);
        assert!(stalled(Some(32), 32, long, 2));
        assert!(!stalled(Some(32), 33, long, 2), "a new part is progress");
        assert!(
            !stalled(None, 32, long, 2),
            "the first report has nothing to compare"
        );
        assert!(
            !stalled(Some(32), 32, Duration::from_secs(3), 2),
            "reports closer than two segments apart"
        );
    }
    use sapflow_hls::codec::{AudioConfig, OpusConfig};

    #[test]
    fn an_opus_stream_reports_audio_in_its_health() {
        let mut m = sapflow_hls::Muxer::with_audio_config(
            sapflow_hls::MuxerConfig::default(),
            None,
            Some(AudioConfig::Opus(OpusConfig::STEREO)),
            None,
        )
        .expect("Opus muxer");
        for i in 0..200 {
            m.push_audio_at(
                i * 1800,
                bytes::Bytes::from_static(&[0xfc, 0xff, 0xfe]),
                std::time::SystemTime::UNIX_EPOCH,
            )
            .expect("20 ms Opus");
        }
        let health = health_of(&m).expect("a measured segment");
        assert!(health.audio, "Opus is audio");
        assert_eq!(health.keyframe_interval_ms, None);
    }
}

impl Publication {
    /// Authorises the request and claims its path, or takes over a stream
    /// held for a reconnect. The tests' entry point; the listeners go
    /// through `begin_authorised` or `admit`.
    #[cfg(test)]
    pub fn begin(
        app: &Arc<App>,
        req: &PublishRequest,
        kind: SourceKind,
        from: IpAddr,
    ) -> Result<Self, Refusal> {
        let admitted = Self::admit_locally(app, req, from)?;
        Self::claim_admitted(app, req, kind, admitted)
    }

    /// `begin`'s admission without the claim: the global publisher's
    /// credentials, or open publishing, under the address's throttle.
    fn admit_locally(
        app: &Arc<App>,
        req: &PublishRequest,
        from: IpAddr,
    ) -> Result<Admitted, Refusal> {
        // A visible SRT credential can never bypass transport-key possession
        // by being replayed through this legacy RTMP/global-auth entry point.
        if app.publish_sessions.is_some() {
            return Err(Refusal::Request(PublishError::Unauthorized));
        }
        // With app authorisation there is no local publisher, which this
        // entry point would read as open publishing. Fail closed: only
        // `begin_authorised` may admit in that mode.
        if app.config.publish_auth.is_some() {
            return Err(Refusal::Request(PublishError::Unauthorized));
        }
        let throttle = || app.auth_throttle.lock().unwrap_or_else(|e| e.into_inner());
        if !throttle().allowed(from, Instant::now()) {
            return Err(Refusal::Throttled);
        }
        if let Some(publisher) = &app.config.publisher
            && let Err(e) = req.authorise(publisher)
        {
            throttle().failed(from, Instant::now());
            return Err(Refusal::Request(e));
        }
        Ok(Admitted {
            srt_key: None,
            holder: None,
            holds_stream_key: false,
        })
    }

    /// Claims the path for a request [`Publication::admit`] admitted, or
    /// takes over a stream held for a reconnect. An admission that still
    /// holds an SRT passphrase is refused: its caller's key was not checked.
    pub fn claim_admitted(
        app: &Arc<App>,
        req: &PublishRequest,
        kind: SourceKind,
        admitted: Admitted,
    ) -> Result<Self, Refusal> {
        if admitted.srt_key.is_some() {
            return Err(Refusal::Request(PublishError::Unauthorized));
        }
        Self::claim(
            app,
            req,
            kind,
            None,
            admitted,
            app.config.max_publish_bps,
            app.config.reconnect_grace,
        )
    }

    /// Like `begin`, but asks the app first when `SAPFLOW_PUBLISH_AUTH_URL`
    /// is set: the RTMP and unscoped SRT entry point. Only a 401 or 403
    /// counts against the address's throttle; an app that is down or slow
    /// refuses without locking an encoder out.
    pub async fn begin_authorised(
        app: &Arc<App>,
        req: &PublishRequest,
        kind: SourceKind,
        from: IpAddr,
    ) -> Result<Self, Refusal> {
        let admitted = Self::admit(app, req, kind, from).await?;
        Self::claim_admitted(app, req, kind, admitted)
    }

    /// `begin_authorised`'s admission without the claim, so a caller can act
    /// between the two: WHIP supersedes a stalled session of its own there.
    pub async fn admit(
        app: &Arc<App>,
        req: &PublishRequest,
        kind: SourceKind,
        from: IpAddr,
    ) -> Result<Admitted, Refusal> {
        Self::admit_offering(app, req, kind, from, false).await
    }

    /// [`admit`](Self::admit) for an SRT caller under `SAPFLOW_SRT_APP_KEYS`:
    /// the request offers to check a passphrase the app holds
    /// (`publish_auth::SRT_KEY_FIELD`), and the admission carries the one it
    /// returned, if any ([`Admitted::take_srt_key`]).
    pub async fn admit_srt_key(
        app: &Arc<App>,
        req: &PublishRequest,
        from: IpAddr,
    ) -> Result<Admitted, Refusal> {
        Self::admit_offering(app, req, SourceKind::Ts, from, true).await
    }

    async fn admit_offering(
        app: &Arc<App>,
        req: &PublishRequest,
        kind: SourceKind,
        from: IpAddr,
        offer_srt_key: bool,
    ) -> Result<Admitted, Refusal> {
        let Some(endpoint) = &app.config.publish_auth else {
            return Self::admit_locally(app, req, from);
        };
        if app.publish_sessions.is_some() {
            return Err(Refusal::Request(PublishError::Unauthorized));
        }
        let throttle = || app.auth_throttle.lock().unwrap_or_else(|e| e.into_inner());
        if !throttle().allowed(from, Instant::now()) {
            return Err(Refusal::Throttled);
        }
        let protocol = match kind {
            SourceKind::Ts => crate::publish_auth::Protocol::Srt,
            SourceKind::Flv => crate::publish_auth::Protocol::Rtmp,
            SourceKind::Es => crate::publish_auth::Protocol::Webrtc,
        };
        use crate::publish_auth::Verdict;
        let (verdict, srt_key) = if offer_srt_key {
            crate::publish_auth::ask_srt_key(endpoint, req, from).await
        } else {
            (
                crate::publish_auth::ask(endpoint, req, protocol, from).await,
                None,
            )
        };
        match verdict {
            Verdict::Admitted => {}
            Verdict::Denied => {
                throttle().failed(from, Instant::now());
                return Err(Refusal::Request(PublishError::Unauthorized));
            }
            Verdict::Forbidden => {
                throttle().failed(from, Instant::now());
                return Err(Refusal::Forbidden);
            }
            Verdict::Throttled => return Err(Refusal::Throttled),
            Verdict::Unavailable => return Err(Refusal::AuthUnavailable),
        }
        let holder = Arc::new(crate::publish_auth::Recheck::new(
            req,
            protocol,
            from,
            offer_srt_key,
            srt_key.clone(),
        ));
        // WHIP never takes a stage over, so it has no holder to check. An
        // SRT caller the app hands a passphrase to will claim as
        // `TakeOver::Proven` if its key check passes, so the holder is asked
        // about only while that claim would be refused: still sending, as an
        // old encoder after a key rotation is, not quiet, as the same
        // encoder's old connection is when it comes back from a new network.
        if !matches!(kind, SourceKind::Es) {
            let take_over = if srt_key.is_some() {
                crate::stream::TakeOver::Proven
            } else {
                crate::stream::TakeOver::AfterSilence
            };
            Self::recheck_holder(app, endpoint, &req.path, take_over, &holder).await;
        }
        Ok(Admitted {
            srt_key,
            holder: Some(holder),
            holds_stream_key: false,
        })
    }

    /// The tests' entry point for an SRT publication: authorised and claimed
    /// at once, and in scoped mode without a key check. The listener goes
    /// through `srt::admit`, which checks the key before any claim.
    #[cfg(test)]
    pub async fn begin_srt(
        app: &Arc<App>,
        req: &PublishRequest,
        from: IpAddr,
    ) -> Result<Self, Refusal> {
        if app.publish_sessions.is_none() {
            return Self::begin_authorised(app, req, SourceKind::Ts, from).await;
        }
        Self::begin_scoped(app, req, from, None)
            .await
            .map_err(|refusal| match refusal {
                ScopedRefusal::Policy(refusal) => refusal,
                // Unreachable: nothing was asked to check.
                ScopedRefusal::Key(_) | ScopedRefusal::Replay | ScopedRefusal::Unrecorded => {
                    Refusal::Request(PublishError::Unauthorized)
                }
            })
    }

    /// A scoped SRT caller, with the key material it sent (`None` if none):
    /// checked against the session's passphrase before anything is reserved
    /// for it, so a caller the strict accept would refuse burns no connection
    /// epoch, writes nothing to the session store and resumes no held stage.
    /// A key refusal counts against the address's throttle. With `seen`, the
    /// caller's key material as the SRT replay guard compares it, key material
    /// that already admitted a connection is refused next, and otherwise
    /// remembered and written to the replay store before anything is
    /// reserved; neither refusal counts against the throttle.
    pub async fn begin_scoped_srt(
        app: &Arc<App>,
        req: &PublishRequest,
        from: IpAddr,
        key_material: Option<Vec<u8>>,
        seen: Option<crate::srt_replay::Seen>,
    ) -> Result<Self, ScopedRefusal> {
        Self::begin_scoped(app, req, from, Some((key_material, seen))).await
    }

    async fn begin_scoped(
        app: &Arc<App>,
        req: &PublishRequest,
        from: IpAddr,
        key_material: Option<(Option<Vec<u8>>, Option<crate::srt_replay::Seen>)>,
    ) -> Result<Self, ScopedRefusal> {
        let Some(manager) = &app.publish_sessions else {
            return Err(ScopedRefusal::Policy(Refusal::Request(
                PublishError::Unauthorized,
            )));
        };
        if !app
            .auth_throttle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .allowed(from, Instant::now())
        {
            return Err(ScopedRefusal::Policy(Refusal::Throttled));
        }
        use crate::publish_sessions::{Error, Refused};
        let admitted = match key_material {
            None => manager.admit(req).await.map_err(Refused::Session),
            Some((key_material, seen)) => {
                let before_reserve =
                    seen.map(|seen| crate::srt_replay::scoped_check(app, req.path.as_path(), seen));
                manager
                    .admit_with_key(req, key_material, before_reserve)
                    .await
            }
        };
        let scope = admitted.map_err(|refused| {
            if matches!(refused, Refused::Session(Error::Denied) | Refused::Key(_)) {
                app.auth_throttle
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .failed(from, Instant::now());
            }
            match refused {
                Refused::Key(error) => ScopedRefusal::Key(error),
                Refused::Replay => ScopedRefusal::Replay,
                Refused::Unrecorded => ScopedRefusal::Unrecorded,
                Refused::Session(Error::Busy) => ScopedRefusal::Policy(Refusal::AlreadyLive),
                Refused::Session(_) => {
                    ScopedRefusal::Policy(Refusal::Request(PublishError::Unauthorized))
                }
            }
        })?;
        Self::claim_scoped(app, req, scope).map_err(ScopedRefusal::Policy)
    }

    fn claim_scoped(
        app: &Arc<App>,
        req: &PublishRequest,
        scope: ScopedLease,
    ) -> Result<Self, Refusal> {
        let (limits, grace) = scope
            .limits()
            .map_err(|_| Refusal::Request(PublishError::Unauthorized))?;
        scope
            .with_open(|| {
                Self::claim(
                    app,
                    req,
                    SourceKind::Ts,
                    Some(scope.clone()),
                    Admitted::scoped(),
                    limits.max_publish_bps.min(app.config.max_publish_bps),
                    grace,
                )
            })
            .map_err(|_| Refusal::Request(PublishError::Unauthorized))?
    }

    fn claim(
        app: &Arc<App>,
        req: &PublishRequest,
        kind: SourceKind,
        scope: Option<ScopedLease>,
        admitted: Admitted,
        max_bps: u64,
        grace: Duration,
    ) -> Result<Self, Refusal> {
        let Admitted {
            holder,
            holds_stream_key,
            ..
        } = admitted;
        let callbacks = scope.as_ref().map_or_else(
            || app.callbacks.clone(),
            |scope| app.callbacks.scoped(scope.scope()),
        );
        let cfg = MuxerConfig {
            segment_count: app.config.segment_count,
            window: app.config.window,
            ..MuxerConfig::default()
        };
        // Global-publisher and app-authorised mode: the authorised publisher
        // may replace its own quiet connection, and one holding the stream's
        // own passphrase after a much shorter silence. Scoped sessions keep their
        // single owner, and so does a WHIP claim: a POST for a live path gets
        // 409, whoever is publishing (docs/whip-ingest.md, Reconnects).
        // Superseding a stalled WHIP session is not built yet.
        let take_over = if scope.is_some() || matches!(kind, SourceKind::Es) {
            crate::stream::TakeOver::Never
        } else if holds_stream_key {
            crate::stream::TakeOver::Proven
        } else {
            crate::stream::TakeOver::AfterSilence
        };
        let recorder_factory = Self::recorder_factory(app, &req.path, &callbacks);
        let mut recording = false;
        let Claimed {
            stream,
            generation,
            claim,
            initial_progress,
        } = app
            .streams
            .claim_with_progress(
                &req.path,
                cfg,
                kind,
                take_over,
                app.config.max_publishers,
                |session, claim| {
                    session.set_holder(holder);
                    session.recorder_factory = recorder_factory;
                    if claim == Claim::Fresh {
                        session.rolls =
                            crate::roll_budget::RollBudget::new(app.config.recording_roll);
                        session.recorder = session
                            .recorder_factory
                            .as_ref()
                            .map(RecorderFactory::start);
                    }
                    recording = session.recorder.is_some();
                },
            )
            .map_err(|error| match error {
                ClaimError::AlreadyLive => Refusal::AlreadyLive,
                ClaimError::Sending => Refusal::AlreadyLive,
                ClaimError::PublisherLimit => Refusal::PublisherLimit,
                ClaimError::PresentationLimit => Refusal::PresentationLimit,
                ClaimError::MemoryLimit => Refusal::MemoryLimit,
                ClaimError::Stopping => Refusal::Stopping,
            })?;
        tracing::info!(
            path = %req.path.as_path(),
            ?kind,
            recording,
            resumed = claim == Claim::Resumed,
            "publisher connected"
        );
        let now = Instant::now();
        if let Some(scope) = &scope {
            scope.bind(&app.streams, &stream, generation);
        }
        Ok(Self {
            app: app.clone(),
            stream,
            generation,
            initial_progress,
            advertised_progress: false,
            published: false,
            connected: now,
            last_health: now,
            health_progress: None,
            retired: false,
            transport_dropped: None,
            rate: RateCap::new(max_bps, Duration::from_secs(5)),
            scope,
            callbacks,
            grace,
            arrival_clock: false,
        })
    }

    /// A publisher the app has just admitted for a stage whose live publisher
    /// is still sending, so its claim would be refused: does the app still
    /// admit the holder? If not (its key was rotated), the holder is revoked
    /// and this publisher's claim takes the stage over at once, before anyone
    /// who read the new key off the network can.
    ///
    /// Only the app's answer about the holder's own request revokes it. When
    /// `newcomer` asked the same thing (the same user, password, protocol,
    /// address and SRT offer), the app's answer to it is that answer: the holder is
    /// revoked if the app now hands out a different SRT passphrase, and no
    /// second request is made. Otherwise the holder's request is sent again,
    /// within [`RECHECK_LIMIT`]; an app that cannot say in time, or is
    /// throttling, changes nothing, and the claim is refused as already live.
    async fn recheck_holder(
        app: &Arc<App>,
        endpoint: &crate::http_lite::Endpoint,
        path: &sapflow_core::StreamPath,
        take_over: crate::stream::TakeOver,
        newcomer: &crate::publish_auth::Recheck,
    ) {
        let Some((stream, generation, holder)) = app.streams.sending_holder(path, take_over) else {
            return;
        };
        let admitted = if holder.same_request(newcomer) {
            Some(holder.same_key(newcomer))
        } else {
            holder.still_admitted(endpoint, RECHECK_LIMIT).await
        };
        if admitted == Some(false) && app.streams.revoke(&stream, generation) {
            tracing::info!(
                path = %stream.path.as_path(),
                "the app no longer admits the live publisher's credentials; the next publisher may take over"
            );
        }
    }

    /// The peer was last heard at `at`, which times this publication's input
    /// from now on instead of each push: SRT media is delivered up to its
    /// latency after it arrives, and the takeover guard counts silence from
    /// arrival. Ignored once another publisher holds the stream.
    pub fn note_arrival(&mut self, at: Instant) {
        self.arrival_clock = true;
        let mut session = self.stream.session();
        if self.owns(&session) {
            session.note_input_at(at);
        }
    }

    fn recorder_factory(
        app: &Arc<App>,
        path: &sapflow_core::StreamPath,
        callbacks: &Callbacks,
    ) -> Option<RecorderFactory> {
        match &app.config.recordings {
            Some(dir) if app.config.record_policy.records(path) => Some(RecorderFactory::new(
                dir,
                path,
                callbacks.clone(),
                app.config.record_min_free,
                app.recording_limits.clone(),
            )),
            _ => None,
        }
    }

    /// Counts bytes received from the publisher against the bitrate cap.
    pub fn received(&mut self, n: usize) -> Result<(), OverRate> {
        if self.rate.add(n, Instant::now()) {
            Ok(())
        } else {
            self.loss_notice()
                .mark_incomplete(IncompleteReason::OverRate);
            Err(OverRate)
        }
    }

    /// A counter the transport keeps at the packets it has given up on for
    /// this connection; the health callback then reports it.
    pub fn transport_drops(&mut self) -> Arc<AtomicU64> {
        self.transport_dropped
            .get_or_insert_with(|| Arc::new(AtomicU64::new(0)))
            .clone()
    }

    pub fn loss_notice(&self) -> PublicationLoss {
        PublicationLoss {
            stream: self.stream.clone(),
            generation: self.generation,
            scope: self.scope.clone(),
        }
    }

    /// Advertise the starting point captured at admission. Looking up the
    /// live generation here could lose the offer during a concurrent stop.
    pub(crate) fn advertise_rtmp(&mut self) -> Option<([u8; 16], u64)> {
        self.advertised_progress = self.initial_progress.is_some();
        self.initial_progress
    }

    #[cfg(test)]
    pub(crate) fn rtmp_progress(&self) -> Option<([u8; 16], u64)> {
        self.stream.session().rtmp_progress(self.generation)
    }

    /// The generation may change as soon as retirement releases the
    /// registry lock. Only return the receipt captured during that drain.
    pub(crate) fn end_rtmp(mut self, client_finished: bool) -> Option<([u8; 16], u64)> {
        let (epoch, units) = self.retire(client_finished)?;
        let (advertised, initial) = self.initial_progress?;
        (self.advertised_progress && epoch == advertised && units >= initial)
            .then_some((epoch, units))
    }

    /// Feeds media. An error means the publisher should be dropped.
    pub fn push(
        &mut self,
        f: impl FnOnce(
            &mut Source,
            std::time::SystemTime,
        ) -> Result<sapflow_hls::Update, sapflow_hls::IngestError>,
    ) -> Result<(), PushError> {
        let scope = self.scope.clone();
        match scope {
            Some(scope) => scope
                .with_open(|| self.push_open(f))
                .map_err(|_| PushError::Revoked)?,
            None => self.push_open(f),
        }
    }

    pub(crate) fn push_rtmp_audio(&mut self, timestamp: u32, data: &[u8]) -> Result<(), PushError> {
        self.push(|src, now| match src {
            Source::Flv(f) => f.audio_at(timestamp, data, now),
            Source::Ts(_) | Source::Es(_) => Ok(Default::default()),
        })
    }

    /// Whether this connection still owns its stream.
    fn owns(&self, session: &crate::stream::Session) -> bool {
        session.owns_connection(self.generation) && !self.stream.poisoned()
    }

    fn push_open(
        &mut self,
        f: impl FnOnce(
            &mut Source,
            std::time::SystemTime,
        ) -> Result<sapflow_hls::Update, sapflow_hls::IngestError>,
    ) -> Result<(), PushError> {
        // Keep session ownership stable through ingest, the recovered callback
        // and recording rollover. Registry operations use session -> state too.
        let mut session = self.stream.session();
        if !self.owns(&session) {
            return Err(PushError::Superseded);
        }
        if !self.arrival_clock {
            session.note_input();
        }
        let mut discarded = false;
        let result = self.stream.apply(|source, now| {
            if let Source::Ts(ts) = source
                && session.recorder_factory.is_some()
            {
                // A mixed batch can itself enter AAC fallback. The roll
                // must be charged before a subsequent IDR spends credit.
                let defer = ts.muxer().is_some_and(|m| {
                    m.video().is_none()
                        && !session.rolls.allows_concert_picture(m.published_media())
                });
                ts.defer_concert_picture(defer);
            }
            let before = source.dropped_packets();
            let result = f(source, now);
            discarded = source.dropped_packets() != before;
            // Video can seal audio too. Take only the muxer's confirmed
            // prefix, under the same generation lock as the ingest.
            if let Source::Flv(flv) = source {
                session.accepted_rtmp_aac(flv.take_aac_receipts());
            }
            result
        });
        if discarded {
            session.mark_recording_incomplete(self.generation, IncompleteReason::IngestDiscard);
        }
        let applied = match result {
            Ok(applied) => applied,
            Err(error) => {
                // The terminal drain can still open a recording for
                // media buffered before this rejected input.
                session.transport_loss(self.generation, IncompleteReason::IngestError);
                return Err(PushError::Ingest(error));
            }
        };
        if applied.media_loss {
            session.mark_recording_incomplete(self.generation, IncompleteReason::MediaLoss);
        }
        let ready = !self.published
            && if self.scope.is_some() {
                self.stream
                    .fresh_media_locked(&session, self.generation)
                    .is_some()
            } else {
                applied.ready
            };
        if ready {
            session.recovered();
            self.published = true;
            tracing::info!(
                path = %self.stream.path.as_path(),
                ready_ms = self.connected.elapsed().as_millis() as u64,
                "stream ready"
            );
            session.publish(&self.stream.path, &self.callbacks);
        }
        // A new init segment: the old recording ends here (its file is
        // finished and reported once its late audio is settled) and a new
        // one starts. The old file first takes its epoch's last parts,
        // sealed by this push, or starts with them if the epoch was shorter
        // than one part.
        let unrecorded = self.stream.roll_recording(&mut session, applied.restarted);
        if applied.restarted {
            if unrecorded {
                // Served media with no file: say so on the next one.
                session
                    .mark_recording_incomplete(self.generation, IncompleteReason::EpochUnrecorded);
            }
            // One ingest batch can both begin an epoch and discover loss.
            // Without sample-level attribution, conservatively taint both
            // files before feeding any parts into the successor recorder.
            if discarded {
                session.mark_recording_incomplete(self.generation, IncompleteReason::IngestDiscard);
            } else if applied.media_loss {
                session.mark_recording_incomplete(self.generation, IncompleteReason::MediaLoss);
            }
        }
        if let Some(rec) = &mut session.recorder
            && rec.is_accepting()
            && let Some((init, parts)) = self.stream.parts_after(rec.last_part())
        {
            rec.feed(init, parts);
        }
        drop(session);
        self.report_health();
        Ok(())
    }

    /// Every `health_interval` while the stream is up.
    fn report_health(&mut self) {
        let interval = self.app.config.health_interval;
        if interval.is_zero() || !self.published || self.last_health.elapsed() < interval {
            return;
        }
        // Ingest released the session. A stop or takeover may already have
        // queued its lifecycle event. Serialise this report with it too.
        let session = self.stream.session();
        if !self.owns(&session) {
            return;
        }
        let since_last = self.last_health.elapsed();
        self.last_health = Instant::now();
        let (mut health, progress, target) = {
            let mut st = self.stream.lock();
            let st = &mut *st;
            let Some(m) = st.ingest.muxer() else {
                return;
            };
            let Some(mut health) = health_of(m) else {
                return;
            };
            health.delivered = st.delivery.report(m.published_media(), since_last);
            (health, m.next_part_id(), m.target_duration())
        };
        if stalled(self.health_progress, progress, since_last, target) {
            // The segments measured are old: nothing has been published since.
            health.bitrate_kbps = 0;
            tracing::warn!(
                path = %self.stream.path.as_path(),
                secs = since_last.as_secs(),
                "nothing published since the last health report; reporting a bitrate of 0"
            );
        }
        self.health_progress = Some(progress);
        health.transport_dropped = dropped_so_far(self.transport_dropped.as_deref());
        self.callbacks
            .send(&self.stream.path, StreamEvent::Health(health));
    }

    /// The publisher left: unpublish, finish the recording, free the path.
    pub fn end(self) {
        drop(self);
    }
    pub fn scoped_lease(&self) -> Option<ScopedLease> {
        self.scope.clone()
    }
}

/// Runs on every exit, including a panic in the connection's task, so a
/// path is never left claimed by a publisher that is gone.
///
/// v4v hears `unpublish` at once (its stage reads "reconnecting"). The
/// stream itself, with its playlist and recording, is held for
/// `reconnect_grace` so an encoder that comes back carries it on.
impl Drop for Publication {
    fn drop(&mut self) {
        if !self.retired {
            self.retire(false);
        }
    }
}
impl Publication {
    fn retire(&mut self, client_finished: bool) -> Option<([u8; 16], u64)> {
        let runtime = tokio::runtime::Handle::try_current();
        let (retirement, receipt) = self.app.streams.retire_with_receipt(
            &self.stream,
            self.generation,
            self.grace,
            runtime.is_ok(),
            client_finished,
        );
        self.retired = true;
        if matches!(retirement, Retirement::Stale) {
            if let Some(scope) = &self.scope {
                scope.released(false);
            } else {
                tracing::info!(path = %self.stream.path.as_path(), "replaced publisher closed");
            }
            return None;
        }
        // The last complete AAC PES can create the first servable part only
        // at EOF. Registry decides whether to hold after draining it.
        let held = matches!(retirement, Retirement::Held(_));
        if let Some(scope) = &self.scope {
            scope.released(held);
        }
        if let (Retirement::Held(grace), Ok(rt)) = (retirement, runtime) {
            let (registry, stream, generation) = (
                Arc::downgrade(&self.app.streams),
                Arc::downgrade(&self.stream),
                self.generation,
            );
            rt.spawn(async move {
                tokio::time::sleep(grace).await;
                let Some(registry) = registry.upgrade() else {
                    return;
                };
                let Some(stream) = stream.upgrade() else {
                    return;
                };
                if registry.expire(&stream, generation) {
                    tracing::info!(path = %stream.path.as_path(), "no reconnect within the grace period; stream ended");
                }
            });
            tracing::info!(
                path = %self.stream.path.as_path(),
                grace_s = grace.as_secs(),
                "publisher left; stream held for a reconnect"
            );
        } else {
            tracing::info!(path = %self.stream.path.as_path(), "publisher left");
        }
        receipt
    }
}

#[cfg(test)]
#[path = "publish_terminal_tests.rs"]
pub(crate) mod terminal_tests;

#[cfg(test)]
pub(crate) mod loss_tests {
    use super::*;
    use crate::publish_observer::{CallbackScope, fixture_scope};
    use sapflow_core::StreamPath;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);
    pub(crate) struct Fixture {
        pub app: Arc<App>,
        pub scope: Arc<CallbackScope>,
        pub callbacks: tokio::sync::mpsc::Receiver<crate::callback::Queued>,
        pub(crate) root: PathBuf,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
    impl Fixture {
        pub fn new() -> Self {
            let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../target")
                .join(format!(
                    "recording-loss-test-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
            std::fs::create_dir(&root).expect("owned scratch");
            let scope = fixture_scope("a", 1, 1, 1);
            let (callbacks, receiver) = crate::callback::test_queue(scope.clone(), 32);
            let mut config = crate::config::Config::load(
                |key| match key {
                    "SAPFLOW_OPEN_PUBLISH" => Some("1".into()),
                    _ => None,
                },
                Vec::new(),
            )
            .expect("fixture config");
            config.recordings = Some(root.clone());
            config.record_min_free = 0;
            config.reconnect_grace = Duration::ZERO;
            Self {
                app: Arc::new(App {
                    srt_replay: Default::default(),
                    recording_limits: Arc::new(crate::recorder::RecordingLimits::new(
                        config.max_publishers,
                    )),
                    config,
                    publish_sessions: None,
                    callbacks,
                    streams: Arc::new(crate::stream::Registry::default()),
                    auth_throttle: Mutex::new(sapflow_core::limits::AuthThrottle::new(
                        10,
                        Duration::from_secs(60),
                    )),
                    refusal_log: Mutex::new(sapflow_core::limits::LogLimiter::new(
                        20,
                        Duration::from_secs(60),
                    )),
                }),
                scope,
                callbacks: receiver,
                root,
            }
        }
        pub fn begin(&self) -> Publication {
            self.begin_kind(SourceKind::Ts)
        }
        pub fn begin_kind(&self, kind: SourceKind) -> Publication {
            let req = PublishRequest::parse_srt_stream_id("publish:live/event-a:fixture:fixture")
                .expect("request");
            Publication::begin(
                &self.app,
                &req,
                kind,
                "127.0.0.1".parse().expect("loopback"),
            )
            .expect("begin")
        }
        pub fn feed(publication: &mut Publication) {
            for bytes in
                include_bytes!("../../sapflow-hls/tests/fixtures/testsrc-3s.ts").chunks(1316)
            {
                crate::srt::feed(publication, bytes).expect("generated fixture feed");
            }
        }
        pub(super) fn expect_callback(&mut self, event: &str) -> serde_json::Value {
            let item = self.callbacks.try_recv().expect("already queued callback");
            let body: serde_json::Value = serde_json::from_slice(&item.body).expect("JSON");
            assert_eq!(body["event"], event);
            assert_eq!(body["sessionId"], self.scope.key().session_id.as_str());
            assert_eq!(body["connectionEpoch"], self.scope.connection_epoch());
            body
        }
        pub async fn completion(&mut self, state: &str) -> serde_json::Value {
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let item = self.callbacks.recv().await.expect("callback channel");
                    let body: serde_json::Value = serde_json::from_slice(&item.body).expect("JSON");
                    if body["event"] == "recordSegmentComplete" {
                        assert_eq!(body["recordingState"], state);
                        assert_eq!(body["sessionId"], self.scope.key().session_id.as_str());
                        let bytes = std::fs::read(body["segmentPath"].as_str().expect("path"))
                            .expect("synced prefix");
                        assert!(bytes.len() > 1024);
                        return body;
                    }
                }
            })
            .await
            .expect("bounded completion")
        }
    }

    #[tokio::test]
    async fn a_panicking_drain_releases_the_path_and_syncs_the_incomplete_prefix_once() {
        for terminate in [false, true] {
            let mut fixture = Fixture::new();
            let mut owner = fixture.begin();
            owner.grace = Duration::from_secs(60);
            Fixture::feed(&mut owner);
            fixture.expect_callback("publish");
            let stream = owner.stream.clone();
            stream.panic_on_finish.store(true, Ordering::Relaxed);
            if terminate {
                assert!(fixture.app.streams.terminate(&stream, owner.generation));
                owner.end();
            } else {
                // Publication::drop can itself be running during an unwind.
                let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    let _owner = owner;
                    panic!("synthetic connection task panic");
                }));
                assert!(failed.is_err());
            }
            assert!(fixture.app.streams.get("event-a").is_none());
            assert!(stream.session().recorder.is_none());
            fixture.expect_callback("unpublish");
            let completion = fixture.completion("incomplete").await;
            assert_eq!(completion["recordingReason"], "ingest-error");
            assert!(fixture.callbacks.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn task_unwind_drains_a_healthy_tail_but_never_holds_or_finalises_it() {
        let mut fixture = Fixture::new();
        let mut owner = fixture.begin_kind(SourceKind::Flv);
        owner.grace = Duration::from_secs(60);
        owner.advertise_rtmp().expect("offer");
        audio_batch(&mut owner);
        fixture.expect_callback("publish");
        let task = tokio::spawn(async move {
            let _owner = owner;
            panic!("synthetic failure outside the ingest locks");
        });
        assert!(task.await.expect_err("failed task").is_panic());
        assert!(fixture.app.streams.get("event-a").is_none());
        assert_eq!(fixture.app.streams.active_rtmp_publishers(), 0);
        fixture.expect_callback("unpublish");
        let body = fixture.completion("incomplete").await;
        assert_eq!(body["recordingReason"], "ingest-error");
        assert_eq!(super::terminal_tests::recording_samples(&body), 120);
    }

    fn audio_batch(owner: &mut Publication) {
        owner
            .push(|source, now| {
                let Source::Flv(flv) = source else {
                    unreachable!()
                };
                let mut update = flv.declare_tracks(sapflow_hls::TrackSet::AudioOnly, now)?;
                update.merge(flv.audio_at(0, &[0xaf, 0, 0x11, 0x88], now)?);
                let mut sample = [0x5a; 66];
                sample[..2].copy_from_slice(&[0xaf, 1]);
                for frame in 0..120u32 {
                    update.merge(flv.audio_at(frame * 1024 / 48, &sample, now)?);
                }
                Ok(update)
            })
            .expect("one batch of 120 complete AAC tags");
    }

    #[tokio::test]
    async fn a_caught_ingest_panic_blocks_later_pushes_and_receipts_even_on_server_stop() {
        for stop in [false, true] {
            let mut fixture = Fixture::new();
            let mut owner = fixture.begin_kind(SourceKind::Flv);
            owner.grace = Duration::from_secs(60);
            owner.advertise_rtmp().expect("offer");
            audio_batch(&mut owner);
            fixture.expect_callback("publish");
            let stream = owner.stream.clone();
            let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = owner.push(|source, now| {
                    let Source::Flv(flv) = source else {
                        unreachable!()
                    };
                    flv.audio_at(2560, &[0xaf, 1, 2], now)?;
                    panic!("synthetic ingest failure after parser mutation");
                });
            }));
            assert!(failed.is_err());
            assert!(stream.poisoned());
            assert!(stream.connection_media(owner.generation).is_none());
            assert!(owner.push_rtmp_audio(2581, &[0xaf, 1, 3]).is_err());
            stream.panic_on_finish.store(true, Ordering::Relaxed);
            if stop {
                assert_eq!(fixture.app.streams.stop_all().live, 1);
            }
            assert_eq!(owner.end_rtmp(true), None);
            assert!(stream.panic_on_finish.load(Ordering::Relaxed), "no retry");
            assert!(fixture.app.streams.get("event-a").is_none());
            assert_eq!(fixture.app.streams.active_rtmp_publishers(), 0);
            fixture.expect_callback("unpublish");
            let body = fixture.completion("incomplete").await;
            let samples = super::terminal_tests::recording_samples(&body);
            assert!((1..=120).contains(&samples), "queued prefix only");
            assert_eq!(fixture.scope.observations.counts().recordings_finalised, 0);
        }
    }

    #[tokio::test]
    async fn a_roll_panic_keeps_the_old_writer_until_a_racing_claim_closes_it() {
        let mut fixture = Fixture::new();
        let mut first = fixture.begin();
        Fixture::feed(&mut first);
        fixture.expect_callback("publish");
        first.grace = Duration::from_secs(60);
        first.end();
        fixture.expect_callback("unpublish");
        let mut owner = fixture.begin_kind(SourceKind::Flv);
        let (epoch, _) = owner.advertise_rtmp().expect("offer");
        let stream = owner.stream.clone();
        stream.panic_on_roll.store(true, Ordering::Relaxed);
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            audio_batch(&mut owner);
        }));
        assert!(failed.is_err());
        assert!(!stream.panic_on_roll.load(Ordering::Relaxed));
        assert!(stream.session().recorder.is_some(), "writer still owned");
        fixture.expect_callback("publish");
        let mut next = fixture.begin_kind(SourceKind::Flv);
        assert!(!Arc::ptr_eq(&next.stream, &stream));
        let receipt = next.advertise_rtmp().expect("new offer");
        assert_ne!(receipt.0, epoch);
        fixture.expect_callback("unpublish");
        assert_eq!(owner.end_rtmp(true), None);
        let body = fixture.completion("incomplete").await;
        assert_eq!(body["recordingReason"], "ingest-error");
        assert_eq!(next.end_rtmp(true), Some(receipt));
        assert_eq!(fixture.app.streams.active_rtmp_publishers(), 0);
    }

    #[tokio::test]
    async fn a_stale_owners_unwind_cannot_taint_a_resumed_recording() {
        let mut fixture = Fixture::new();
        let mut first = fixture.begin();
        Fixture::feed(&mut first);
        let mut next = fixture.begin();
        assert!(Arc::ptr_eq(&first.stream, &next.stream));
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _first = first;
            panic!("synthetic failure in a superseded connection");
        }));
        assert!(failed.is_err());
        Fixture::feed(&mut next);
        next.end();
        fixture.completion("finalised").await;
        assert_eq!(fixture.scope.observations.counts().recordings_incomplete, 0);
    }

    #[tokio::test]
    async fn error_after_epoch_mutation_preserves_the_prior_prefix_and_rolls_the_retry() {
        let mut fixture = Fixture::new();
        let mut old = fixture.begin();
        Fixture::feed(&mut old);
        let stream = old.stream.clone();
        old.grace = Duration::from_secs(1);
        old.end();
        let (tracks, parts) = stream.parts_after(None).expect("sealed old epoch");
        let duration = parts
            .iter()
            .fold(Duration::ZERO, |sum, part| sum + part.span);
        let mut expected =
            sapflow_hls::fmp4::init_segment_for_tracks(tracks.video(), tracks.audio(), duration)
                .expect("old codec header")
                .to_vec();
        let mut origin = None;
        for part in parts {
            expected.extend_from_slice(
                &sapflow_hls::fmp4::rebase_part_for_file(
                    &part.data,
                    tracks.audio().map(|a| a.sample_rate),
                    &mut origin,
                )
                .expect("old accepted part"),
            );
        }
        let mut replacement = fixture.begin_kind(SourceKind::Flv);
        let (identity, _) = replacement.rtmp_progress().expect("new RTMP epoch");
        let mut restarted = false;
        assert!(
            replacement
                .push(|source, now| {
                    let Source::Flv(flv) = source else {
                        unreachable!()
                    };
                    flv.declare_tracks(sapflow_hls::TrackSet::AudioOnly, now)?;
                    flv.audio_at(0, &[0xaf, 0, 0x12, 0x10], now)?;
                    let mut sample = vec![0x5a; 66];
                    sample[..2].copy_from_slice(&[0xaf, 1]);
                    for frame in 0..120u32 {
                        let ms = (u64::from(frame) * 1024 * 1000 / 44_100) as u32;
                        restarted |= flv.audio_at(ms, &sample, now)?.restarted;
                    }
                    // A real in-batch configuration change is refused
                    // after the new init and its media have been accepted.
                    flv.audio_at(2787, &[0xaf, 0, 0x11, 0x90], now)
                })
                .is_err()
        );
        assert!(
            restarted,
            "actual muxer changed before the later batch error"
        );
        replacement.grace = Duration::from_secs(10);
        replacement.end();
        assert!(
            stream
                .session()
                .recorder
                .as_ref()
                .is_some_and(Recorder::is_accepting),
            "failed batch cannot leave the old writer permanently closed on the new epoch"
        );
        let body = fixture.completion("incomplete").await;
        let actual = std::fs::read(body["segmentPath"].as_str().expect("prefix path"))
            .expect("synced old prefix");
        assert_eq!(
            actual, expected,
            "new-epoch samples cannot enter the old-codec file"
        );
        assert_eq!(body["recordingReason"], "ingest-error");
        let mut retry = fixture.begin_kind(SourceKind::Flv);
        assert_eq!(retry.rtmp_progress(), Some((identity, 120)));
        retry
            .push(|source, now| {
                let Source::Flv(flv) = source else {
                    unreachable!()
                };
                flv.declare_tracks(sapflow_hls::TrackSet::AudioOnly, now)
            })
            .expect("same layout");
        retry
            .push_rtmp_audio(0, &[0xaf, 0, 0x12, 0x10])
            .expect("same ASC");
        for frame in 0..24u32 {
            retry
                .push_rtmp_audio(frame * 1_024_000 / 44_100, &[0xaf, 1, 0x5b])
                .expect("retry");
        }
        retry.end();
        let newer = fixture.completion("incomplete").await;
        assert_ne!(body["segmentPath"], newer["segmentPath"]);
        assert_eq!(newer["recordingReason"], "ingest-error");
        assert_eq!(super::terminal_tests::recording_samples(&newer), 120 + 24);
        assert_eq!(fixture.scope.observations.counts().recordings_finalised, 0);
        assert_eq!(fixture.scope.observations.counts().recordings_incomplete, 2);
    }

    #[tokio::test]
    async fn one_batch_codec_rollover_and_audio_loss_taints_the_successor_recording() {
        let mut fixture = Fixture::new();
        let mut old = fixture.begin();
        Fixture::feed(&mut old);
        old.grace = Duration::from_secs(1);
        old.end();
        let mut replacement = fixture.begin_kind(SourceKind::Flv);
        let mut observed = sapflow_hls::Update::default();
        replacement
            .push(|source, now| {
                let Source::Flv(flv) = source else {
                    unreachable!()
                };
                let mut update = flv.declare_tracks(sapflow_hls::TrackSet::AudioOnly, now)?;
                update.merge(flv.audio_at(0, &[0xaf, 0, 0x12, 0x10], now)?);
                let mut sample = vec![0x5a; 66];
                sample[..2].copy_from_slice(&[0xaf, 1]);
                for frame in 0..120u32 {
                    let index = if frame >= 50 { frame + 3 } else { frame };
                    let ms = (u64::from(index) * 1024 * 1000 / 44_100) as u32;
                    update.merge(flv.audio_at(ms, &sample, now)?);
                }
                observed = update;
                Ok(update)
            })
            .expect("one real codec-change and timestamp-gap batch");
        assert!(observed.restarted && observed.media_loss);
        replacement.end();
        let first = fixture.completion("incomplete").await;
        let second = fixture.completion("incomplete").await;
        assert_ne!(first["segmentPath"], second["segmentPath"]);
        assert_eq!(fixture.scope.observations.counts().recordings_finalised, 0);
    }

    #[tokio::test]
    async fn declared_rtmp_audio_timestamp_loss_cannot_report_a_finalised_recording() {
        for timing in ["clean", "missing", "repeated"] {
            let mut fixture = Fixture::new();
            let mut publication = fixture.begin_kind(SourceKind::Flv);
            publication
                .push(|source, now| match source {
                    Source::Flv(flv) => flv.declare_tracks(sapflow_hls::TrackSet::AudioOnly, now),
                    _ => unreachable!(),
                })
                .expect("explicit AAC topology");
            publication
                .push(|source, now| match source {
                    Source::Flv(flv) => flv.audio_at(0, &[0xaf, 0, 0x11, 0x88], now),
                    _ => unreachable!(),
                })
                .expect("canonical 48 kHz mono ASC");
            // Original placeholders exercise real ingest, loss propagation and
            // writer completion, not independent decoding of AAC payloads.
            let mut sample = vec![0x5a; 66];
            sample[..2].copy_from_slice(&[0xaf, 1]);
            for frame in 0..120u32 {
                let index = match timing {
                    "missing" if frame >= 50 => frame + 3,
                    "repeated" if frame == 50 => frame - 1,
                    _ => frame,
                };
                let ms = (u64::from(index) * 1024 * 1000 / 48_000) as u32;
                publication
                    .push(|source, now| match source {
                        Source::Flv(flv) => flv.audio_at(ms, &sample, now),
                        _ => unreachable!(),
                    })
                    .expect("bounded timestamp recovery");
            }
            publication.end();
            let expected = if timing == "clean" {
                "finalised"
            } else {
                "incomplete"
            };
            fixture.completion(expected).await;
            assert_eq!(
                fixture.scope.observations.counts().recordings_finalised,
                u64::from(timing == "clean")
            );
        }
    }

    #[tokio::test]
    async fn zero_grace_audio_end_seals_the_known_tail_before_recording_completion() {
        let mut fixture = Fixture::new();
        let mut publication = fixture.begin();
        for packet in
            include_bytes!("../../sapflow-hls/tests/fixtures/audio-48k-mono.ts").chunks(1316)
        {
            crate::srt::feed(&mut publication, packet).expect("generated AAC fixture");
        }
        let stream = publication.stream.clone();
        publication.end();
        assert!(stream.lock().closed);
        assert!(
            stream.lock().ingest.muxer().is_none(),
            "terminal drain precedes cache release"
        );
        let body = fixture.completion("finalised").await;
        assert_eq!(
            super::terminal_tests::recording_samples(&body),
            283,
            "all generated AAC frames, including the sealed tail, reach the actual file"
        );
        let seconds: f64 = body["segmentDuration"]
            .as_str()
            .expect("duration")
            .parse()
            .expect("seconds");
        assert!(
            seconds >= 6.0,
            "the last accepted audio frame must reach the recording"
        );
    }

    #[tokio::test]
    async fn rate_rejection_and_ingest_failure_sync_incomplete_accepted_prefix() {
        for error in ["rate", "ingest", "discard"] {
            let mut fixture = Fixture::new();
            let mut publication = fixture.begin();
            Fixture::feed(&mut publication);
            match error {
                "rate" => assert!(publication.received(usize::MAX).is_err()),
                "ingest" => assert!(
                    publication
                        .push(|_, _| Err(sapflow_hls::IngestError::SegmentTooLarge))
                        .is_err()
                ),
                _ => {
                    // TS packet with reserved adaptation_field_control=0.
                    let mut invalid = [0xff; 188];
                    invalid[..4].copy_from_slice(&[0x47, 0, 0, 0]);
                    publication
                        .push(|source, now| match source {
                            Source::Ts(ts) => ts.push(&invalid, now),
                            _ => unreachable!(),
                        })
                        .expect("discard is nonfatal");
                    assert!(publication.stream.lock().ingest.dropped_packets() > 0);
                }
            }
            publication.end();
            fixture.completion("incomplete").await;
            assert_eq!(fixture.scope.observations.counts().recordings_finalised, 0);
        }
    }

    #[tokio::test]
    async fn the_health_report_says_what_players_were_sent() {
        let mut fixture = Fixture::new();
        let app = Arc::get_mut(&mut fixture.app).expect("sole App");
        app.config.health_interval = Duration::from_secs(4);
        let mut publication = fixture.begin();
        Fixture::feed(&mut publication);
        fixture.expect_callback("publish");
        let media = {
            let st = publication.stream.lock();
            let m = st.ingest.muxer().expect("muxer");
            let gaps = m.entries()[0].duration() * sapflow_hls::muxer::LEADING_GAPS as u32;
            m.published_media() - gaps
        };
        let mut report = |publication: &mut Publication| {
            {
                let mut st = publication.stream.lock();
                st.delivery.sent(media * 3, false);
                st.delivery.sent(media, true);
            }
            publication.last_health -= Duration::from_secs(4);
            publication.report_health();
            fixture.expect_callback("health")["health"].take()
        };
        let health = report(&mut publication);
        assert_eq!(
            (&health["players"], &health["playersBehind"]),
            (&4.into(), &1.into())
        );
        assert_eq!(health.get("partDelayMs"), None, "no player waited");
        // The encoder has sent nothing since, so there is no telling.
        let health = report(&mut publication);
        assert_eq!(health["bitrateKbps"], 0);
        assert_eq!(
            (health.get("players"), health.get("playersBehind")),
            (None, None)
        );
    }

    #[tokio::test]
    async fn a_new_connection_takes_over_and_the_old_one_stays_quiet() {
        let mut fixture = Fixture::new();
        Arc::get_mut(&mut fixture.app)
            .expect("sole App")
            .config
            .health_interval = Duration::from_secs(10);
        let mut old = fixture.begin();
        Fixture::feed(&mut old);
        fixture.expect_callback("publish");
        old.last_health -= Duration::from_secs(11);
        old.report_health();
        fixture.expect_callback("health");
        // A second connection with the same authority, before the first has
        // timed out, as when an encoder changes network.
        let mut new = fixture.begin();
        assert!(matches!(
            crate::srt::feed(&mut old, &[0x47; 188]).map_err(|e| e.contains("newer connection")),
            Err(true)
        ));
        // The same report, due after the ingest lock passed to a new
        // generation, must no longer speak for the stage.
        old.last_health -= Duration::from_secs(11);
        old.report_health();
        drop(old);
        assert!(fixture.callbacks.is_empty(), "takeover stays live");
        Fixture::feed(&mut new);
        fixture.expect_callback("publish");
        assert!(new.stream.session().owns_connection(new.generation));
        new.end();
        fixture.expect_callback("unpublish");
        fixture.completion("finalised").await;
    }

    #[tokio::test]
    async fn a_silent_takeover_ends_the_last_ready_scope_once_even_when_held() {
        for terminate in [false, true] {
            let mut fixture = Fixture::new();
            let mut old = fixture.begin();
            Fixture::feed(&mut old);
            fixture.expect_callback("publish");
            let middle = fixture.begin();
            let mut quiet = fixture.begin();
            quiet.grace = Duration::from_secs(60);
            quiet.callbacks = fixture.app.callbacks.scoped(fixture_scope("a", 1, 1, 3));
            assert!(!quiet.published);
            assert!(fixture.callbacks.is_empty());
            let stream = quiet.stream.clone();
            let generation = quiet.generation;
            let late = if terminate {
                assert!(fixture.app.streams.terminate(&stream, generation));
                Some(quiet)
            } else {
                quiet.end();
                assert_eq!(stream.session().owner(), (generation, false));
                assert!(fixture.app.streams.get("event-a").is_some());
                None
            };
            fixture.expect_callback("unpublish");
            drop(late);
            drop(middle);
            drop(old);
            let stopped = fixture.app.streams.stop_all();
            assert_eq!(stopped.live, 0);
            assert_eq!(stopped.held, usize::from(!terminate));
            let item = tokio::time::timeout(Duration::from_secs(3), fixture.callbacks.recv())
                .await
                .expect("bounded writer")
                .expect("completion");
            let body: serde_json::Value = serde_json::from_slice(&item.body).expect("JSON");
            assert_eq!(body["event"], "recordSegmentComplete");
            assert_eq!(body["recordingState"], "finalised");
            assert!(fixture.callbacks.is_empty());
        }
    }

    #[tokio::test]
    async fn stale_notice_cannot_taint_new_generation_and_clean_stop_is_finalised() {
        let mut fixture = Fixture::new();
        let mut old = fixture.begin();
        Fixture::feed(&mut old);
        let notice = old.loss_notice();
        // Explicitly retain presentation, then attach a newer connection to
        // the same stream Arc; its new file must not inherit an old notice.
        old.grace = Duration::from_secs(1);
        old.end();
        let mut new = fixture.begin();
        new.stream.session().recorder = Some(Recorder::start(
            &fixture.root,
            &StreamPath::parse("live/event-a").expect("path"),
            fixture.app.callbacks.clone(),
            0,
        ));
        notice.mark_incomplete(IncompleteReason::MediaLoss);
        Fixture::feed(&mut new);
        new.end();
        fixture.completion("finalised").await;
        fixture.completion("finalised").await;
        assert_eq!(fixture.scope.observations.counts().recordings_incomplete, 0);
    }
}

#[cfg(test)]
mod publication_capacity_tests {
    use super::*;

    fn configure(fixture: &mut loss_tests::Fixture, limit: usize) {
        let app = Arc::get_mut(&mut fixture.app).expect("sole fixture App");
        app.config.max_publishers = limit;
        app.streams = Arc::new(crate::stream::Registry::default());
    }

    fn request(id: &str) -> PublishRequest {
        PublishRequest::parse_rtmp("live", &format!("event-{id}")).expect("generated request")
    }

    #[tokio::test]
    async fn a_publisher_sending_media_keeps_its_stage_until_it_goes_quiet() {
        use std::time::Duration;
        let mut fixture = loss_tests::Fixture::new();
        Arc::get_mut(&mut fixture.app).expect("sole App").streams = Arc::new(
            crate::stream::Registry::default().with_takeover_silence(Duration::from_secs(3)),
        );
        let from = "127.0.0.1".parse().expect("loopback");
        let declare = |publication: &mut Publication| {
            publication.push(|source, now| {
                let Source::Flv(flv) = source else {
                    panic!("FLV")
                };
                flv.declare_tracks(sapflow_hls::TrackSet::AudioOnly, now)
            })
        };
        let mut first = Publication::begin(&fixture.app, &request("a"), SourceKind::Flv, from)
            .expect("first owner");
        // Quiet for a while, then it sends: the clock starts again, so a
        // second connection with the same credentials is refused.
        first
            .stream
            .session()
            .backdate_input(Duration::from_secs(10));
        declare(&mut first).expect("declared audio");
        assert!(matches!(
            Publication::begin(&fixture.app, &request("a"), SourceKind::Flv, from),
            Err(Refusal::AlreadyLive)
        ));
        assert!(
            declare(&mut first).is_ok(),
            "the first still owns its stage"
        );
        // Quiet past the silence, as after a network change: the reconnect
        // takes over and the old connection's next push is refused.
        first
            .stream
            .session()
            .backdate_input(Duration::from_secs(4));
        let second = Publication::begin(&fixture.app, &request("a"), SourceKind::Flv, from)
            .expect("taken over after the silence");
        assert!(matches!(declare(&mut first), Err(PushError::Superseded)));
        second.end();
        first.end();
    }

    /// An app (stub) answering `answer`, and a registry whose takeover
    /// guard waits a minute: in these tests only revocation lets a newer
    /// publisher take over a sending holder, never its silence.
    async fn guarded_app(
        answer: crate::publish_auth::stub::Answer,
    ) -> (loss_tests::Fixture, crate::publish_auth::stub::Stub) {
        let stub = crate::publish_auth::stub::start(answer).await;
        let mut fixture = loss_tests::Fixture::new();
        let app = Arc::get_mut(&mut fixture.app).expect("sole App");
        app.config.publish_auth = Some(stub.endpoint.clone());
        app.streams = Arc::new(
            crate::stream::Registry::default()
                .with_takeover_silence(std::time::Duration::from_secs(60)),
        );
        (fixture, stub)
    }

    fn keyed(key: &str) -> PublishRequest {
        PublishRequest::parse_rtmp("live", &format!("event-a?pass={key}")).expect("request")
    }

    fn declare_audio(publication: &mut Publication) -> Result<(), PushError> {
        publication.push(|source, now| {
            let Source::Flv(flv) = source else {
                panic!("FLV")
            };
            flv.declare_tracks(sapflow_hls::TrackSet::AudioOnly, now)
        })
    }

    /// The passwords the app was asked about, in order.
    fn asked(stub: &crate::publish_auth::stub::Stub) -> Vec<String> {
        stub.requests
            .lock()
            .expect("stub log")
            .iter()
            .map(|(_, body)| body["password"].as_str().unwrap_or("").to_owned())
            .collect()
    }

    /// For each request the stub saw, whether it was marked as a holder's
    /// request sent again.
    fn rechecks(stub: &crate::publish_auth::stub::Stub) -> Vec<bool> {
        stub.requests
            .lock()
            .expect("stub log")
            .iter()
            .map(|(_, body)| body["recheck"] == "holder")
            .collect()
    }

    async fn rtmp(app: &Arc<App>, key: &str) -> Result<Publication, Refusal> {
        let from = "127.0.0.1".parse().expect("loopback");
        Publication::begin_authorised(app, &keyed(key), SourceKind::Flv, from).await
    }

    #[tokio::test]
    async fn app_authorised_progress_follows_only_an_identical_grant() {
        use crate::publish_auth::stub::Answer;
        const KEY: &str = "gig-key";
        let (fixture, stub) = guarded_app(Answer::Password(KEY)).await;
        let mut first = rtmp(&fixture.app, KEY).await.expect("holder");
        let (epoch, _) = first.advertise_rtmp().expect("offer");
        {
            let mut session = first.stream.session();
            session.accepted_rtmp_aac(Some(31));
            session.backdate_input(Duration::from_secs(61));
        }
        let mut resumed = rtmp(&fixture.app, KEY).await.expect("same grant");
        assert_eq!(resumed.advertise_rtmp(), Some((epoch, 31)));
        resumed
            .stream
            .session()
            .backdate_input(Duration::from_secs(61));
        // The app may restrict by source address. Even when it admits
        // this request, the new grant cannot inherit another grant's count.
        let mut changed = Publication::begin_authorised(
            &fixture.app,
            &keyed(KEY),
            SourceKind::Flv,
            "127.0.0.2".parse().expect("loopback"),
        )
        .await
        .expect("new grant");
        assert!(Arc::ptr_eq(&first.stream, &changed.stream));
        assert_eq!(rechecks(&stub), [false, false, false]);
        let (next, count) = changed.advertise_rtmp().expect("new offer");
        assert_ne!(next, epoch);
        assert_eq!(count, 0);
        assert_eq!(first.end_rtmp(true), None);
        assert_eq!(resumed.end_rtmp(true), None);
        assert_eq!(changed.end_rtmp(true), Some((next, 0)));
    }

    #[tokio::test]
    async fn a_holder_whose_key_the_app_still_admits_keeps_its_stage() {
        use crate::publish_auth::stub::Answer;
        const KEY: &str = "gig-key-still-valid";
        let (fixture, stub) = guarded_app(Answer::Password(KEY)).await;
        let mut holder = rtmp(&fixture.app, KEY).await.expect("holder");
        declare_audio(&mut holder).expect("sending");
        // The same key again: the app has just admitted it, which is its
        // answer about the holder too, so it is not asked a second time.
        assert!(matches!(
            rtmp(&fixture.app, KEY).await,
            Err(Refusal::AlreadyLive)
        ));
        assert_eq!(asked(&stub), [KEY, KEY]);
        // The same key from another address: an app may decide by address,
        // so the holder is asked about with its own, and still admitted.
        let elsewhere = "127.0.0.2".parse().expect("loopback");
        assert!(matches!(
            Publication::begin_authorised(&fixture.app, &keyed(KEY), SourceKind::Flv, elsewhere)
                .await,
            Err(Refusal::AlreadyLive)
        ));
        assert_eq!(asked(&stub), [KEY, KEY, KEY, KEY]);
        assert_eq!(
            stub.last()["ip"],
            "127.0.0.1",
            "asked with the holder's address"
        );
        assert!(fixture.app.streams.takeover_waits(&keyed(KEY).path));
        assert!(
            declare_audio(&mut holder).is_ok(),
            "the holder still owns its stage"
        );
        holder.end();
    }

    #[tokio::test]
    async fn a_second_key_the_app_also_admits_never_removes_the_holder() {
        use crate::publish_auth::stub::{Answer, Else};
        const KEY: &str = "gig-key-of-the-holder";
        const SPARE: &str = "gig-key-of-a-backup-encoder";
        let (fixture, stub) =
            guarded_app(Answer::Passwords(&[KEY, SPARE], Else::Status(401))).await;
        let mut holder = rtmp(&fixture.app, KEY).await.expect("holder");
        declare_audio(&mut holder).expect("sending");
        // A different key is no proof the holder's is stale: the app is
        // asked about the holder's, still admits it, and the holder stays.
        assert!(matches!(
            rtmp(&fixture.app, SPARE).await,
            Err(Refusal::AlreadyLive)
        ));
        assert_eq!(asked(&stub), [KEY, SPARE, KEY]);
        assert!(fixture.app.streams.takeover_waits(&keyed(KEY).path));
        assert!(declare_audio(&mut holder).is_ok());
        holder.end();
    }

    #[tokio::test]
    async fn an_app_that_cannot_answer_about_the_holder_changes_nothing() {
        use crate::publish_auth::stub::{Answer, Else};
        const OLD: &str = "gig-key-before-rotation";
        const NEW: &str = "gig-key-after-rotation";
        for otherwise in [Else::Status(429), Else::Status(500), Else::Silent] {
            let (fixture, stub) = guarded_app(Answer::Password(OLD)).await;
            let mut holder = rtmp(&fixture.app, OLD).await.expect("holder");
            declare_audio(&mut holder).expect("sending");
            // Throttling, failing or silent about the holder's key: nothing
            // is revoked, and the new key is refused as already live.
            stub.answer(Answer::Passwords(&[NEW], otherwise));
            let started = Instant::now();
            assert!(matches!(
                rtmp(&fixture.app, NEW).await,
                Err(Refusal::AlreadyLive)
            ));
            // Bounded by RECHECK_LIMIT, not the admission's own 3 s.
            assert!(started.elapsed() < RECHECK_LIMIT + Duration::from_millis(1500));
            assert_eq!(asked(&stub), [OLD, NEW, OLD]);
            assert!(fixture.app.streams.takeover_waits(&keyed(OLD).path));
            assert!(declare_audio(&mut holder).is_ok());
            holder.end();
        }
    }

    #[tokio::test]
    async fn rotating_the_key_lets_the_new_one_take_over_a_sending_holder() {
        use crate::publish_auth::stub::Answer;
        const OLD: &str = "gig-key-before-rotation";
        const NEW: &str = "gig-key-after-rotation";
        let (fixture, stub) = guarded_app(Answer::Password(OLD)).await;
        let mut holder = rtmp(&fixture.app, OLD).await.expect("holder");
        declare_audio(&mut holder).expect("sending");
        // The organiser makes a new stream URL: the app admits only the new
        // key. The encoder's first connection with it takes the stage, so
        // someone who read the new key off the network is too late.
        stub.answer(Answer::Password(NEW));
        let new = rtmp(&fixture.app, NEW)
            .await
            .expect("the new key takes over at once");
        assert_eq!(
            asked(&stub),
            [OLD, NEW, OLD],
            "the holder's key was asked about"
        );
        assert_eq!(
            rechecks(&stub),
            [false, false, true],
            "and only that marked"
        );
        assert!(matches!(
            declare_audio(&mut holder),
            Err(PushError::Superseded)
        ));
        // The new owner is not revoked: a takeover waits for it again.
        assert!(fixture.app.streams.takeover_waits(&keyed(NEW).path));
        new.end();
        holder.end();
    }

    #[tokio::test]
    async fn a_proven_caller_from_a_new_address_asks_about_the_holder_only_while_it_sends() {
        use crate::publish_auth::stub::Answer;
        const PASSPHRASE: &str = "pw_srt_00112233445566778899aabbccddeeff";
        let (fixture, stub) = guarded_app(Answer::Passphrase(&[PASSPHRASE])).await;
        let req = PublishRequest::parse_srt_stream_id("publish:live/event-a:encoder:pw_live_gig")
            .expect("request");
        let here = "127.0.0.1".parse().expect("loopback");
        let there = "127.0.0.2".parse().expect("loopback");
        // As the SRT loop does once the caller's key check has passed.
        let proven = |mut admitted: Admitted| {
            assert!(admitted.take_srt_key().is_some(), "the app's passphrase");
            admitted.proved_stream_key();
            admitted
        };
        let admit = |from| Publication::admit_srt_key(&fixture.app, &req, from);
        let holder = Publication::claim_admitted(
            &fixture.app,
            &req,
            SourceKind::Ts,
            proven(admit(here).await.expect("admitted")),
        )
        .expect("holder");
        let stream = fixture.app.streams.get("event-a").expect("stage");
        // Still sending: a caller from another address makes the app be asked
        // about the holder, which it still admits, so the caller waits.
        let admitted = admit(there).await.expect("admitted");
        assert_eq!(stub.count(), 3, "the holder was asked about");
        assert!(matches!(
            Publication::claim_admitted(&fixture.app, &req, SourceKind::Ts, proven(admitted)),
            Err(Refusal::AlreadyLive)
        ));
        // The network gone, the old connection is quiet: the same encoder
        // back from a new address is not held up by a request about it.
        stream
            .session()
            .backdate_input(crate::stream::PROVEN_TAKEOVER_SILENCE + Duration::from_millis(200));
        let admitted = admit(there).await.expect("admitted");
        assert_eq!(stub.count(), 4, "no request about the holder");
        let back =
            Publication::claim_admitted(&fixture.app, &req, SourceKind::Ts, proven(admitted))
                .expect("taken over");
        back.end();
        holder.end();
    }

    #[tokio::test]
    async fn resident_refusal_keeps_the_existing_recording_complete_and_recovers_after_release() {
        let mut fixture = loss_tests::Fixture::new();
        Arc::get_mut(&mut fixture.app).expect("sole App").streams =
            Arc::new(crate::stream::Registry::new(1));
        let mut original = fixture.begin();
        loss_tests::Fixture::feed(&mut original);
        let retained = original.stream.clone();
        let queued = fixture.callbacks.len();
        let from = "127.0.0.1".parse().expect("loopback");
        assert!(matches!(
            Publication::begin(&fixture.app, &request("next"), SourceKind::Ts, from),
            Err(Refusal::PresentationLimit)
        ));
        assert_eq!(
            fixture.callbacks.len(),
            queued,
            "refusal starts no recorder or callbacks"
        );
        original.end();
        fixture.completion("finalised").await;
        assert!(
            matches!(
                Publication::begin(&fixture.app, &request("next"), SourceKind::Ts, from),
                Err(Refusal::PresentationLimit)
            ),
            "removed but owned presentation remains charged"
        );
        drop(retained);
        let mut next = Publication::begin(&fixture.app, &request("a"), SourceKind::Ts, from)
            .expect("released resident reservation");
        loss_tests::Fixture::feed(&mut next);
        next.end();
        fixture.completion("finalised").await;
        assert_eq!(fixture.scope.observations.counts().recordings_finalised, 2);
        assert_eq!(fixture.scope.observations.counts().recordings_incomplete, 0);
    }

    #[tokio::test]
    async fn rejected_cross_protocol_takeover_keeps_original_recording_and_callbacks_intact() {
        let mut fixture = loss_tests::Fixture::new();
        configure(&mut fixture, 1);
        let holder = Publication::begin(
            &fixture.app,
            &request("holder"),
            SourceKind::Flv,
            "127.0.0.1".parse().expect("loopback"),
        )
        .expect("capacity holder");
        let mut original = fixture.begin();
        loss_tests::Fixture::feed(&mut original);
        let generation = original.generation;
        let last_part = original
            .stream
            .session()
            .recorder
            .as_ref()
            .expect("real recording")
            .last_part();
        let queued = fixture.callbacks.len();
        assert!(matches!(
            Publication::begin(
                &fixture.app,
                &request("a"),
                SourceKind::Flv,
                "127.0.0.1".parse().expect("loopback")
            ),
            Err(Refusal::PublisherLimit)
        ));
        assert!(original.stream.session().owns_connection(generation));
        assert_eq!(
            original
                .stream
                .session()
                .recorder
                .as_ref()
                .expect("unchanged recorder")
                .last_part(),
            last_part
        );
        assert_eq!(fixture.callbacks.len(), queued);
        assert_eq!(fixture.scope.observations.counts().recordings_finalised, 0);
        assert_eq!(fixture.scope.observations.counts().recordings_incomplete, 0);
        original.end();
        fixture.completion("finalised").await;
        assert_eq!(fixture.scope.observations.counts().recordings_finalised, 1);
        assert_eq!(fixture.scope.observations.counts().recordings_incomplete, 0);
        holder.end();
        assert_eq!(fixture.app.streams.active_rtmp_publishers(), 0);
    }

    #[test]
    fn auth_refusal_and_delayed_old_publication_drop_cannot_change_current_owner_credit() {
        let mut fixture = loss_tests::Fixture::new();
        configure(&mut fixture, 1);
        let app = Arc::get_mut(&mut fixture.app).expect("sole App");
        app.config.recordings = None;
        app.config.publisher = Some(sapflow_core::Publisher::new("fixture", "secret"));
        let allowed = PublishRequest::parse_rtmp("live", "event-a?user=fixture&pass=secret")
            .expect("request");
        let from = "127.0.0.1".parse().expect("loopback");
        assert!(matches!(
            Publication::begin(&fixture.app, &request("a"), SourceKind::Flv, from),
            Err(Refusal::Request(PublishError::Unauthorized))
        ));
        assert_eq!(fixture.app.streams.active_rtmp_publishers(), 0);
        let old = Publication::begin(&fixture.app, &allowed, SourceKind::Flv, from).expect("old");
        let original_generation = old.generation;
        assert!(matches!(
            Publication::begin(&fixture.app, &request("a"), SourceKind::Flv, from),
            Err(Refusal::Request(PublishError::Unauthorized))
        ));
        assert!(old.stream.session().owns_connection(original_generation));
        let new = Publication::begin(&fixture.app, &allowed, SourceKind::Flv, from)
            .expect("replacement at capacity");
        assert!(Arc::ptr_eq(&old.stream, &new.stream));
        old.end();
        assert_eq!(fixture.app.streams.active_rtmp_publishers(), 1);
        let other = PublishRequest::parse_rtmp("live", "event-other?user=fixture&pass=secret")
            .expect("request");
        assert!(matches!(
            Publication::begin(&fixture.app, &other, SourceKind::Flv, from),
            Err(Refusal::PublisherLimit)
        ));
        new.end();
        assert_eq!(fixture.app.streams.active_rtmp_publishers(), 0);
        assert!(
            fixture.callbacks.is_empty(),
            "no media readiness or false unpublish callback"
        );
    }

    #[tokio::test]
    async fn full_cap_same_path_takeover_keeps_recording_and_old_drop_cannot_release_successor() {
        let mut fixture = loss_tests::Fixture::new();
        configure(&mut fixture, 1);
        let from = "127.0.0.1".parse().expect("loopback");
        let mut old = Publication::begin(&fixture.app, &request("a"), SourceKind::Flv, from)
            .expect("first RTMP owner");
        old.push(|source, now| {
            let Source::Flv(flv) = source else {
                panic!("FLV")
            };
            flv.declare_tracks(sapflow_hls::TrackSet::AudioOnly, now)
        })
        .expect("declared audio");
        old.push(|source, now| {
            let Source::Flv(flv) = source else {
                panic!("FLV")
            };
            flv.audio_at(0, &[0xaf, 0, 0x11, 0x88], now)
        })
        .expect("AAC config");
        for frame in 0..64u64 {
            old.push(|source, now| {
                let Source::Flv(flv) = source else {
                    panic!("FLV")
                };
                // Storage/control fixture only, not a decode-quality assertion.
                flv.audio_at(
                    (frame * 1024 * 1000 / 48_000) as u32,
                    &[0xaf, 1, 0x5a, 0x5a, 0x5a],
                    now,
                )
            })
            .expect("bounded accepted audio");
        }
        assert!(old.published);
        let prior = old
            .stream
            .session()
            .recorder
            .as_ref()
            .expect("active recorder")
            .last_part()
            .expect("recorded accepted prefix");
        let generation = old.generation;
        let queued = fixture.callbacks.len();
        let mut new = Publication::begin(&fixture.app, &request("a"), SourceKind::Flv, from)
            .expect("same-path replacement while cap is full");
        assert!(Arc::ptr_eq(&old.stream, &new.stream));
        assert!(new.generation > generation);
        assert!(!old.stream.session().owns_connection(generation));
        assert!(new.stream.session().owns_connection(new.generation));
        assert!(
            new.stream
                .session()
                .recorder
                .as_ref()
                .expect("retained recorder")
                .last_part()
                .is_some_and(|part| part >= prior)
        );
        assert_eq!(
            fixture.callbacks.len(),
            queued,
            "admission emits no false lifecycle event"
        );
        old.end();
        assert_eq!(fixture.app.streams.active_rtmp_publishers(), 1);
        assert_eq!(
            fixture.callbacks.len(),
            queued,
            "late old Drop emits no Unpublish"
        );
        assert!(matches!(
            Publication::begin(&fixture.app, &request("other"), SourceKind::Flv, from),
            Err(Refusal::PublisherLimit)
        ));
        fixture.expect_callback("publish");
        let progress = new.rtmp_progress().expect("inherited receipt");
        assert_eq!(progress.1, 64);
        assert_eq!(new.advertise_rtmp(), Some(progress));
        assert_eq!(new.end_rtmp(true), Some(progress));
        fixture.expect_callback("unpublish");
        assert_eq!(fixture.app.streams.active_rtmp_publishers(), 0);
        let completion = fixture.completion("incomplete").await;
        assert_eq!(completion["recordingReason"], "end-of-input-loss");
        assert_eq!(super::terminal_tests::recording_samples(&completion), 64);
        assert_eq!(fixture.scope.observations.counts().recordings_finalised, 0);
        assert_eq!(fixture.scope.observations.counts().recordings_incomplete, 1);
    }
}

#[cfg(test)]
#[path = "publish_fragment_tests.rs"]
mod fragment_tests;

#[cfg(test)]
#[path = "publish_tracks_tests.rs"]
mod tracks_tests;

#[cfg(test)]
mod configured_publication_cap_regression {
    use super::*;

    // Intentionally uses only pre-existing APIs so the same body can be run
    // against the unmodified server as a genuine behavioural red witness.
    #[test]
    fn configured_rtmp_limit_refuses_a_second_distinct_current_owner() {
        let mut fixture = loss_tests::Fixture::new();
        let app = Arc::get_mut(&mut fixture.app).expect("sole fixture App");
        app.config.recordings = None;
        app.config.max_publishers = 1;
        app.streams = Arc::new(crate::stream::Registry::default());
        let from = "127.0.0.1".parse().expect("loopback");
        let first_request = PublishRequest::parse_rtmp("live", "event-first").expect("request");
        let second_request = PublishRequest::parse_rtmp("live", "event-second").expect("request");
        let first = Publication::begin(&fixture.app, &first_request, SourceKind::Flv, from)
            .expect("first configured publication slot");
        let second = Publication::begin(&fixture.app, &second_request, SourceKind::Flv, from);
        let refused = second.is_err();
        // Always release accepted ownership before reporting the assertion.
        drop(second);
        first.end();
        assert!(
            refused,
            "max_publishers=1 accepted two different RTMP publication owners"
        );
    }
}

#[cfg(test)]
mod grace_timer_lifetime_tests {
    use super::*;

    fn fixture(grace: Duration) -> loss_tests::Fixture {
        let mut fixture = loss_tests::Fixture::new();
        let app = Arc::get_mut(&mut fixture.app).expect("sole fixture App");
        app.config.recordings = None;
        app.config.reconnect_grace = grace;
        fixture
    }

    fn with_content(fixture: &loss_tests::Fixture) -> Publication {
        let mut publication = fixture.begin();
        loss_tests::Fixture::feed(&mut publication);
        assert!(
            publication.stream.has_content(),
            "real generated TS must qualify for grace"
        );
        publication
    }

    async fn after_old_timer(grace: Duration) {
        tokio::time::sleep(grace + Duration::from_millis(100)).await;
        tokio::task::yield_now().await;
    }

    // Old-API deterministic red: let the spawned future enter its pending
    // sleep before checking release, while the deadline stays sixty seconds.
    #[tokio::test]
    async fn terminated_stream_is_not_pinned_by_its_obsolete_grace_timer() {
        let fixture = fixture(Duration::from_secs(60));
        let publication = with_content(&fixture);
        let stream = publication.stream.clone();
        let generation = publication.generation;
        let weak = Arc::downgrade(&stream);
        publication.end();
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(fixture.app.streams.get("event-a").is_some());
        assert!(fixture.app.streams.terminate(&stream, generation));
        assert!(stream.lock().closed);
        drop(stream);
        assert!(
            weak.upgrade().is_none(),
            "an obsolete reconnect timer kept a removed stream strongly alive"
        );
    }

    #[tokio::test]
    async fn pending_grace_timer_does_not_keep_app_or_registry_alive() {
        let fixture = fixture(Duration::from_secs(60));
        let publication = with_content(&fixture);
        let app = Arc::downgrade(&fixture.app);
        let registry = Arc::downgrade(&fixture.app.streams);
        let stream = Arc::downgrade(&publication.stream);
        publication.end();
        tokio::time::sleep(Duration::from_millis(10)).await;
        drop(fixture);
        assert!(app.upgrade().is_none(), "timer kept App alive");
        assert!(
            registry.upgrade().is_none(),
            "timer kept Registry payload alive"
        );
        assert!(
            stream.upgrade().is_none(),
            "timer kept Stream payload alive"
        );
    }

    #[tokio::test]
    async fn registry_alone_keeps_a_valid_hold_until_its_timer_expires() {
        let fixture = fixture(Duration::from_secs(1));
        let publication = with_content(&fixture);
        let stream = Arc::downgrade(&publication.stream);
        publication.end();
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(fixture.app.streams.get("event-a").is_some());
        assert!(
            stream.upgrade().is_some(),
            "registry owns valid held presentation"
        );
        tokio::time::timeout(Duration::from_secs(3), async {
            while fixture.app.streams.get("event-a").is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("bounded actual grace expiry");
        assert!(stream.upgrade().is_none());
    }

    #[tokio::test]
    async fn same_stream_reconnect_survives_the_old_timer_deadline() {
        let grace = Duration::from_secs(1);
        let fixture = fixture(grace);
        let old = with_content(&fixture);
        let stream = old.stream.clone();
        let generation = old.generation;
        old.end();
        tokio::time::sleep(Duration::from_millis(10)).await;
        let mut resumed = fixture.begin();
        assert!(Arc::ptr_eq(&stream, &resumed.stream));
        assert!(resumed.generation > generation);
        resumed.grace = Duration::from_secs(60);
        loss_tests::Fixture::feed(&mut resumed);
        let current = resumed.generation;
        resumed.end();
        tokio::time::sleep(Duration::from_millis(10)).await;
        // The successor is detached too: attached=true cannot mask a broken
        // old-generation check when the original one-second timer wakes.
        after_old_timer(grace).await;
        assert!(
            fixture
                .app
                .streams
                .get("event-a")
                .is_some_and(|held| Arc::ptr_eq(&held, &stream))
        );
        assert!(!stream.session().owns_connection(current));
        assert!(!stream.lock().closed);
        assert!(!fixture.app.streams.expire(&stream, generation));
        assert!(fixture.app.streams.terminate(&stream, current));
    }

    #[tokio::test]
    async fn fresh_same_path_generation_zero_survives_the_old_object_timer() {
        let grace = Duration::from_secs(1);
        let fixture = fixture(grace);
        let old = with_content(&fixture);
        let old_stream = old.stream.clone();
        let old_generation = old.generation;
        old.end();
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(fixture.app.streams.terminate(&old_stream, old_generation));
        let mut fresh = fixture.begin();
        assert_eq!(
            fresh.generation, old_generation,
            "fresh object reuses generation zero"
        );
        assert!(!Arc::ptr_eq(&old_stream, &fresh.stream));
        fresh.grace = Duration::from_secs(60);
        loss_tests::Fixture::feed(&mut fresh);
        let current = fresh.generation;
        let successor = fresh.stream.clone();
        fresh.end();
        tokio::time::sleep(Duration::from_millis(10)).await;
        // Both objects are detached and use generation zero. Keep old_stream
        // alive so its Weak upgrades; exact-object/closed guards must protect
        // the valid held successor instead of an attached-state shortcut.
        after_old_timer(grace).await;
        assert!(
            fixture
                .app
                .streams
                .get("event-a")
                .is_some_and(|held| Arc::ptr_eq(&held, &successor))
        );
        assert!(!successor.session().owns_connection(current));
        assert!(!successor.lock().closed);
        assert!(!fixture.app.streams.expire(&old_stream, old_generation));
        assert!(fixture.app.streams.terminate(&successor, current));
    }

    #[tokio::test]
    async fn separate_registry_can_expire_a_hold_after_app_is_dropped() {
        let fixture = fixture(Duration::from_secs(1));
        let publication = with_content(&fixture);
        let registry = fixture.app.streams.clone();
        let app = Arc::downgrade(&fixture.app);
        let stream = Arc::downgrade(&publication.stream);
        publication.end();
        tokio::time::sleep(Duration::from_millis(10)).await;
        drop(fixture);
        assert!(app.upgrade().is_none(), "timer needs Registry, not App");
        assert!(registry.get("event-a").is_some());
        tokio::time::timeout(Duration::from_secs(3), async {
            while registry.get("event-a").is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("held Registry still gets its actual expiry");
        assert!(stream.upgrade().is_none());
    }

    #[tokio::test]
    async fn genuine_strong_stream_and_response_bytes_remain_valid_after_termination() {
        let fixture = fixture(Duration::from_secs(60));
        let publication = with_content(&fixture);
        let stream = publication.stream.clone();
        let weak = Arc::downgrade(&stream);
        let generation = publication.generation;
        let (_, parts) = stream.parts_after(None).expect("generated sealed parts");
        let bytes = parts.first().expect("at least one real part").data.clone();
        let expected = (
            bytes.len(),
            bytes.iter().fold(0u64, |sum, byte| {
                sum.wrapping_mul(257).wrapping_add(u64::from(*byte))
            }),
        );
        assert!(expected.0 > 0);
        drop(parts);
        publication.end();
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(fixture.app.streams.terminate(&stream, generation));
        assert!(
            weak.upgrade().is_some(),
            "actual owner must keep Stream alive"
        );
        drop(stream);
        assert!(weak.upgrade().is_none(), "only the obsolete timer remains");
        assert_eq!(
            (
                bytes.len(),
                bytes.iter().fold(0u64, |sum, byte| sum
                    .wrapping_mul(257)
                    .wrapping_add(u64::from(*byte)))
            ),
            expected
        );
    }
}
