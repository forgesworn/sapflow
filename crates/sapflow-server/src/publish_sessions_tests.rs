//! Integration of the real durable store, authority and runtime lease gate.
//! All credentials and media fixtures are synthetic.

use super::*;
use crate::stream::{Claim, SourceKind};
use sapflow_hls::MuxerConfig;
use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc;

const SID: &str = "0123456789abcdef0123456789abcdef";
const NEXT_SID: &str = "1123456789abcdef0123456789abcdef";
const EVENT: &str = "event-manager-fixture";
const PASSWORD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const TRANSPORT_SECRET: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const MAX_BPS: u64 = 40_000_000;
static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!(
                "publish-sessions-test-{}-{}",
                std::process::id(),
                NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
            ));
        DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .expect("private fixture directory");
        Self(path.canonicalize().expect("canonical private fixture"))
    }
    fn config(&self) -> ControlConfig {
        ControlConfig {
            addr: "127.0.0.1:0".parse().expect("fixture loopback"),
            token: Arc::new(Secret::new(
                "synthetic-control-token-0000000000000000".to_owned(),
            )),
            store: self.0.join("sessions.json"),
        }
    }
    async fn open(&self, callbacks: bool) -> PublishSessions {
        PublishSessions::open(&self.config(), callbacks)
            .await
            .expect("manager open")
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn put(session: &str, generation: u64, revision: u64, expires: u64) -> PutSession {
    PutSession::parse(
        &serde_json::to_vec(&serde_json::json!({
            "contractVersion": 1, "eventId": EVENT, "eventGeneration": generation,
            "sessionId": session, "revision": revision,
            "idempotencyKey": "cccccccccccccccccccccccccccccccc",
            "expiresAtUnixMs": expires, "reconnectGraceMs": 90_000,
            "transport": "srt", "streamPath": format!("live/{EVENT}"),
            "publishUser": session, "publishPassword": PASSWORD,
            "srt": {"cipher": "aes256-ctr", "passphrase": TRANSPORT_SECRET},
            "limits": {"maxPublishBps": 4_000_000, "maxQueueBytes": 1_048_576}
        }))
        .expect("synthetic JSON"),
    )
    .expect("strict PUT fixture")
}
fn revoke(session: &str, generation: u64, revision: u64) -> RevokeSession {
    RevokeSession::parse(
        &serde_json::to_vec(&serde_json::json!({
            "contractVersion": 1, "eventId": EVENT, "eventGeneration": generation,
            "sessionId": session, "revision": revision,
            "idempotencyKey": "dddddddddddddddddddddddddddddddd"
        }))
        .expect("synthetic JSON"),
    )
    .expect("strict revoke fixture")
}
fn request(session: &str) -> PublishRequest {
    PublishRequest::parse_srt_stream_id(&format!("publish:live/{EVENT}:{session}:{PASSWORD}"))
        .expect("fixture publish request")
}
async fn prepare(manager: &PublishSessions) -> u64 {
    let expires = manager.now_ms() + 600_000;
    let receipt = manager
        .put(SID, put(SID, 1, 1, expires), MAX_BPS)
        .await
        .expect("prepare");
    assert_eq!(
        (receipt.state, receipt.admission, receipt.connection_epoch),
        ("prepared", "open", 0)
    );
    expires
}
fn persisted(manager: &PublishSessions) -> policy::Snapshot {
    manager
        .0
        .store
        .lock()
        .expect("store owner")
        .load()
        .expect("durable load")
        .expect("initial snapshot persisted")
}

/// A deterministic slow-store boundary. The real save worker queues behind
/// this mutex; runtime gate reads and pre-durability revocation must stay live.
struct BlockStore {
    release: Option<mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl BlockStore {
    fn new(manager: &PublishSessions) -> Self {
        let store = manager.0.store.clone();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (release, released) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let _owner = store.lock().expect("slow-store fixture lock");
            ready_tx.send(()).expect("notify fixture");
            released
                .recv_timeout(Duration::from_secs(5))
                .expect("bounded fixture release");
        });
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("store fixture ready");
        Self {
            release: Some(release),
            thread: Some(thread),
        }
    }
    fn finish(mut self) {
        self.release
            .take()
            .expect("one release")
            .send(())
            .expect("release store");
        self.thread
            .take()
            .expect("one worker")
            .join()
            .expect("store fixture ended");
    }
}
impl Drop for BlockStore {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
async fn operation_started(manager: &PublishSessions) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if manager.0.operation.try_lock().is_err() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("owned transaction started");
}
async fn await_cancel(receiver: &mut watch::Receiver<bool>) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while !*receiver.borrow_and_update() {
            receiver.changed().await.expect("owner signal");
        }
    })
    .await
    .expect("idle protocol cancellation");
}

#[tokio::test]
async fn revocation_cancels_idle_owner_before_slow_durability_and_fences_media() {
    let scratch = Scratch::new();
    let manager = scratch.open(false).await;
    prepare(&manager).await;
    let lease = manager.admit(&request(SID)).await.expect("admit");
    lease.accepted();
    let mut cancel = lease.cancellation();
    let store = BlockStore::new(&manager);
    let task = tokio::spawn({
        let manager = manager.clone();
        async move { manager.revoke(SID, revoke(SID, 1, 2)).await }
    });
    await_cancel(&mut cancel).await;
    assert!(
        !task.is_finished(),
        "revoke must still await its durable commit"
    );
    let mut touched = false;
    assert!(matches!(
        lease.with_open(|| touched = true),
        Err(Error::Denied)
    ));
    assert!(!touched);
    store.finish();
    let receipt = task.await.expect("join revoke").expect("durable revoke");
    assert_eq!(
        (receipt.state, receipt.admission, receipt.protocol),
        ("revoked", "denied", "stopping")
    );
    lease.protocol_stopped();
    assert_eq!(
        manager.status(SID).await.expect("status").protocol,
        "stopped"
    );
    assert_eq!(persisted(&manager).rows[0].status, SessionStatus::Revoked);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn already_admitted_media_finishes_before_revocation_and_no_later_media_enters() {
    let scratch = Scratch::new();
    let manager = scratch.open(false).await;
    prepare(&manager).await;
    let lease = manager.admit(&request(SID)).await.expect("admit");
    let count = Arc::new(AtomicU64::new(0));
    let (entered_tx, entered_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::channel();
    let worker = std::thread::spawn({
        let lease = lease.clone();
        let count = count.clone();
        move || {
            lease
                .with_open(|| {
                    entered_tx.send(()).expect("entered media gate");
                    release_rx
                        .recv_timeout(Duration::from_secs(3))
                        .expect("release admitted media");
                    count.fetch_add(1, Ordering::Relaxed);
                })
                .expect("already admitted media finishes");
        }
    });
    entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("media inside gate");
    let revoked = tokio::spawn({
        let manager = manager.clone();
        async move { manager.revoke(SID, revoke(SID, 1, 2)).await }
    });
    operation_started(&manager).await;
    assert!(!revoked.is_finished());
    release_tx.send(()).expect("release admitted media");
    worker.join().expect("media worker ended");
    revoked.await.expect("join revoke").expect("revoke");
    assert!(matches!(
        lease.with_open(|| count.fetch_add(1, Ordering::Relaxed)),
        Err(Error::Denied)
    ));
    assert_eq!(count.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn revocation_ends_a_bound_held_registry_without_waiting_for_grace() {
    let scratch = Scratch::new();
    let manager = scratch.open(false).await;
    prepare(&manager).await;
    let lease = manager.admit(&request(SID)).await.expect("admit");
    let registry = Arc::new(Registry::default());
    let (stream, generation) = lease
        .with_open(|| {
            let (stream, generation, claim) = registry
                .claim(&request(SID).path, MuxerConfig::default(), SourceKind::Ts)
                .expect("claim");
            assert_eq!(claim, Claim::Fresh);
            lease.bind(&registry, &stream, generation);
            (stream, generation)
        })
        .expect("open claim");
    assert!(registry.detach(&stream, generation, true));
    lease.released(true);
    lease.protocol_stopped();
    assert!(registry.get(EVENT).is_some());
    manager
        .revoke(SID, revoke(SID, 1, 2))
        .await
        .expect("revoke held stream");
    assert!(registry.get(EVENT).is_none());
    assert!(stream.lock().closed);
    assert!(matches!(lease.with_open(|| ()), Err(Error::Denied)));
}

#[tokio::test]
async fn released_lease_cannot_use_media_or_credentials_and_cannot_destroy_held_grace() {
    let scratch = Scratch::new();
    let manager = scratch.open(false).await;
    prepare(&manager).await;
    let lease = manager.admit(&request(SID)).await.expect("admit");
    lease.accepted();
    let registry = Arc::new(Registry::default());
    let (stream, generation) = lease
        .with_open(|| {
            let (stream, generation, _) = registry
                .claim(&request(SID).path, MuxerConfig::default(), SourceKind::Ts)
                .expect("claim");
            lease.bind(&registry, &stream, generation);
            (stream, generation)
        })
        .expect("live owner claim");
    assert!(registry.detach(&stream, generation, true));
    lease.released(true);
    lease.protocol_stopped();
    let mut touched = false;
    assert!(matches!(
        lease.with_open(|| touched = true),
        Err(Error::Denied)
    ));
    assert!(!touched);
    assert!(lease.crypto().is_none());
    assert!(matches!(lease.limits(), Err(Error::Denied)));
    assert!(
        !*lease.cancellation().borrow(),
        "a stale release must not cancel valid reconnect grace"
    );
    assert!(!stream.lock().closed);
    assert!(
        registry
            .get(EVENT)
            .is_some_and(|current| Arc::ptr_eq(&current, &stream))
    );
    assert_eq!(
        manager.status(SID).await.expect("held status").state,
        "held"
    );
    let replacement = manager
        .admit(&request(SID))
        .await
        .expect("reconnect credentials preserved");
    replacement.accepted();
    let next_generation = replacement
        .with_open(|| {
            let (current, generation, claim) = registry
                .claim(&request(SID).path, MuxerConfig::default(), SourceKind::Ts)
                .expect("resume");
            assert_eq!(claim, Claim::Resumed);
            assert!(Arc::ptr_eq(&current, &stream));
            replacement.bind(&registry, &current, generation);
            generation
        })
        .expect("new owner resumes held stream");
    assert!(next_generation > generation);
    assert!(matches!(lease.with_open(|| ()), Err(Error::Denied)));
    replacement
        .with_open(|| ())
        .expect("late old lease did not cancel replacement");
    assert_eq!(
        manager
            .status(SID)
            .await
            .expect("new status")
            .connection_epoch,
        2
    );
}

#[tokio::test]
async fn staged_refresh_crossing_old_expiry_never_revives_the_cancelled_owner() {
    for held in [false, true] {
        let scratch = Scratch::new();
        let manager = scratch.open(false).await;
        let old_expiry = prepare(&manager).await;
        let lease = manager.admit(&request(SID)).await.expect("admit");
        lease.accepted();
        let registry = Arc::new(Registry::default());
        let (stream, generation) = lease
            .with_open(|| {
                let (stream, generation, _) = registry
                    .claim(&request(SID).path, MuxerConfig::default(), SourceKind::Ts)
                    .expect("claim");
                lease.bind(&registry, &stream, generation);
                (stream, generation)
            })
            .expect("bind old owner");
        if held {
            assert!(registry.detach(&stream, generation, true));
            lease.released(true);
            lease.protocol_stopped();
        }
        let store = BlockStore::new(&manager);
        let refreshed_expiry = old_expiry + 60_000;
        let refresh = tokio::spawn({
            let manager = manager.clone();
            async move {
                manager
                    .put(SID, put(SID, 1, 2, refreshed_expiry), MAX_BPS)
                    .await
            }
        });
        // This current-thread test cannot resume until put has yielded. With
        // old expiry still far ahead, put's first wait after taking operation
        // is its real blocked store save: the refresh is already staged.
        operation_started(&manager).await;
        assert!(!refresh.is_finished());
        manager
            .0
            .clock
            .forced_now
            .store(old_expiry, Ordering::Release);
        manager
            .gate()
            .grants
            .get_mut(EVENT)
            .expect("grant")
            .deadline = Instant::now();
        let expiry = tokio::spawn({
            let manager = manager.clone();
            async move { manager.run_expiry().await }
        });
        manager.0.changed.notify_one();
        let mut cancel = lease.cancellation();
        await_cancel(&mut cancel).await;
        assert!(
            !refresh.is_finished(),
            "fast cancellation must not wait for fsync"
        );
        assert!(stream.lock().closed);
        assert!(registry.get(EVENT).is_none());
        {
            let state = manager.gate();
            let row = state
                .authority
                .row(&request(SID).path)
                .expect("old authority still serialised");
            assert_eq!(row.revision.get(), 1);
            assert_eq!(row.status, SessionStatus::Prepared);
            assert!(
                state
                    .grants
                    .get(EVENT)
                    .expect("grant")
                    .credentials
                    .is_none()
            );
        }
        store.finish();
        let receipt = refresh
            .await
            .expect("join refresh")
            .expect("staged refresh commits");
        assert_eq!(
            (receipt.revision, receipt.state, receipt.admission),
            (2, "prepared", "open")
        );
        assert_eq!(receipt.protocol, if held { "stopped" } else { "stopping" });
        assert_eq!(receipt.expires_at_unix_ms, refreshed_expiry);
        // Even before the cancelled active protocol has finished releasing its
        // owner, denied late work cannot erase the newly refreshed credentials.
        assert!(matches!(
            lease.with_open(|| panic!("old media must never enter")),
            Err(Error::Denied)
        ));
        assert!(lease.crypto().is_none());
        assert!(matches!(lease.limits(), Err(Error::Denied)));
        assert!(
            manager
                .gate()
                .grants
                .get(EVENT)
                .expect("renewed grant")
                .credentials
                .is_some()
        );
        if !held {
            assert!(matches!(
                manager.admit(&request(SID)).await,
                Err(Error::Busy)
            ));
            lease.released(false);
            lease.protocol_stopped();
        }
        let next = manager
            .admit(&request(SID))
            .await
            .expect("new connection after old owner exits");
        next.accepted();
        next.with_open(|| ())
            .expect("fresh connection is authorised");
        assert!(matches!(lease.with_open(|| ()), Err(Error::Denied)));
        next.with_open(|| ())
            .expect("stale cleanup cannot cancel fresh connection");
        let saved = persisted(&manager);
        assert_eq!(saved.rows[0].status, SessionStatus::Prepared);
        assert_eq!(saved.rows[0].revision.get(), 2);
        assert_eq!(
            saved.rows[0]
                .grant
                .as_ref()
                .expect("grant")
                .expires_at_ms
                .get(),
            refreshed_expiry
        );
        assert_eq!(saved.rows[0].connection_epoch, 2);
        expiry.abort();
        assert!(
            expiry
                .await
                .expect_err("expiry fixture cancelled")
                .is_cancelled()
        );
    }
}

#[tokio::test]
async fn old_lease_and_delayed_registry_cleanup_cannot_touch_replacement_epoch_or_generation() {
    let scratch = Scratch::new();
    let manager = scratch.open(false).await;
    let expires = prepare(&manager).await;
    let registry = Arc::new(Registry::default());
    let first = manager.admit(&request(SID)).await.expect("first admit");
    let (stream, generation) = first
        .with_open(|| {
            let (stream, generation, _) = registry
                .claim(&request(SID).path, MuxerConfig::default(), SourceKind::Ts)
                .expect("claim");
            first.bind(&registry, &stream, generation);
            (stream, generation)
        })
        .expect("first claim");
    assert!(registry.detach(&stream, generation, true));
    first.released(true);
    first.protocol_stopped();
    let second = manager.admit(&request(SID)).await.expect("reconnect");
    second.accepted();
    let resumed_generation = second
        .with_open(|| {
            let (resumed, generation, claim) = registry
                .claim(&request(SID).path, MuxerConfig::default(), SourceKind::Ts)
                .expect("resume");
            assert_eq!(claim, Claim::Resumed);
            assert!(Arc::ptr_eq(&stream, &resumed));
            second.bind(&registry, &resumed, generation);
            generation
        })
        .expect("second claim");
    assert!(resumed_generation > generation);
    assert!(!registry.terminate(&stream, generation));
    assert!(!registry.interrupt_scoped(&stream, generation));
    first.released(false);
    first.protocol_stopped();
    assert!(matches!(first.with_open(|| ()), Err(Error::Denied)));
    assert!(first.crypto().is_none());
    assert!(matches!(first.limits(), Err(Error::Denied)));
    assert!(second.crypto().is_some());
    let (limits, grace) = second.limits().expect("current owner's immutable limits");
    assert_eq!(limits.max_publish_bps, 4_000_000);
    assert_eq!(grace, Duration::from_secs(90));
    second.with_open(|| ()).expect("new epoch stays open");
    assert_eq!(
        manager.status(SID).await.expect("status").connection_epoch,
        2
    );
    manager
        .put(NEXT_SID, put(NEXT_SID, 2, 1, expires), MAX_BPS)
        .await
        .expect("new generation");
    assert!(stream.lock().closed);
    let third = manager
        .admit(&request(NEXT_SID))
        .await
        .expect("new identity");
    let replacement = third
        .with_open(|| {
            let (replacement, generation, _) = registry
                .claim(
                    &request(NEXT_SID).path,
                    MuxerConfig::default(),
                    SourceKind::Ts,
                )
                .expect("new registry stream");
            third.bind(&registry, &replacement, generation);
            replacement
        })
        .expect("third claim");
    assert!(!Arc::ptr_eq(&stream, &replacement));
    assert!(!registry.terminate(&stream, resumed_generation));
    assert!(!registry.interrupt_scoped(&stream, resumed_generation));
    assert!(matches!(
        manager.revoke(SID, revoke(SID, 1, 99)).await,
        Err(Error::Conflict)
    ));
    third
        .with_open(|| ())
        .expect("stale revoke cannot touch new generation");
    assert_eq!(
        manager
            .status(NEXT_SID)
            .await
            .expect("status")
            .connection_epoch,
        3
    );
    assert!(Arc::ptr_eq(
        &registry.get(EVENT).expect("replacement retained"),
        &replacement
    ));
}

#[tokio::test]
async fn restart_idempotent_packet_stays_inactive_until_fresh_revision_and_retains_epoch() {
    let scratch = Scratch::new();
    let manager = scratch.open(true).await;
    let expires = prepare(&manager).await;
    let lease = manager
        .admit(&request(SID))
        .await
        .expect("admit before restart");
    lease.released(false);
    lease.protocol_stopped();
    drop(lease);
    drop(manager);
    let manager = scratch.open(true).await;
    let old = manager
        .put(SID, put(SID, 1, 1, expires), MAX_BPS)
        .await
        .expect("idempotent old packet");
    assert_eq!(
        (old.state, old.admission, old.connection_epoch),
        ("inactive", "denied", 1)
    );
    assert_eq!((old.recording, old.callbacks), ("incomplete", "failed"));
    assert!(matches!(
        manager.admit(&request(SID)).await,
        Err(Error::Denied)
    ));
    manager
        .put(SID, put(SID, 1, 2, expires + 10_000), MAX_BPS)
        .await
        .expect("fresh revision");
    let renewed = manager
        .admit(&request(SID))
        .await
        .expect("renewed admission");
    renewed.with_open(|| ()).expect("fresh authority open");
    assert_eq!(
        manager.status(SID).await.expect("status").connection_epoch,
        2
    );
    let bytes = fs::read(scratch.config().store).expect("metadata bytes");
    for secret in [PASSWORD, TRANSPORT_SECRET] {
        assert!(
            !bytes
                .windows(secret.len())
                .any(|window| window == secret.as_bytes())
        );
    }
}

#[tokio::test]
async fn a_new_session_generation_does_not_inherit_old_session_completion_uncertainty() {
    let scratch = Scratch::new();
    let manager = scratch.open(true).await;
    let expires = prepare(&manager).await;
    let first = manager.admit(&request(SID)).await.expect("first admit");
    let first_scope = first.scope();
    first_scope.observations.callback_ticket().finish(false);
    let recording = first_scope.recording().expect("old session recording");
    recording.active();
    drop(recording);
    let old = manager.status(SID).await.expect("old failure receipt");
    assert_eq!(
        (old.recording, old.callbacks, old.connection_epoch),
        ("incomplete", "failed", 1)
    );
    let fresh = manager
        .put(NEXT_SID, put(NEXT_SID, 2, 1, expires), MAX_BPS)
        .await
        .expect("explicit new session");
    assert_eq!(
        (fresh.recording, fresh.callbacks, fresh.connection_epoch),
        ("never-started", "none", 1)
    );
    first_scope.observations.callback_ticket().finish(false);
    first.released(false);
    first.protocol_stopped();
    let next = manager
        .admit(&request(NEXT_SID))
        .await
        .expect("new session admit");
    next.with_open(|| ()).expect("new session authority");
    let receipt = manager.status(NEXT_SID).await.expect("new receipt");
    assert_eq!(
        (
            receipt.recording,
            receipt.callbacks,
            receipt.connection_epoch
        ),
        ("never-started", "none", 2)
    );
}

#[tokio::test]
async fn terminal_replay_stale_revision_and_wrong_credentials_never_reopen_or_burn_epoch() {
    let scratch = Scratch::new();
    let manager = scratch.open(false).await;
    let expires = prepare(&manager).await;
    let mut wrong = request(SID);
    wrong.pass = Some(TRANSPORT_SECRET.to_owned());
    assert!(matches!(manager.admit(&wrong).await, Err(Error::Denied)));
    assert!(matches!(
        manager.admit(&request(NEXT_SID)).await,
        Err(Error::Denied)
    ));
    assert_eq!(
        manager.status(SID).await.expect("status").connection_epoch,
        0
    );
    manager
        .revoke(SID, revoke(SID, 1, 2))
        .await
        .expect("revoke");
    assert!(matches!(
        manager.put(SID, put(SID, 1, 1, expires), MAX_BPS).await,
        Err(Error::Conflict)
    ));
    assert!(matches!(
        manager
            .put(SID, put(SID, 1, 3, expires + 10_000), MAX_BPS)
            .await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        manager.admit(&request(SID)).await,
        Err(Error::Denied)
    ));
    assert_eq!(manager.status(SID).await.expect("status").state, "revoked");
    assert_eq!(persisted(&manager).rows[0].connection_epoch, 0);
}

#[tokio::test]
async fn receipts_wait_for_protocol_recording_and_callback_completion_after_revocation() {
    let scratch = Scratch::new();
    let manager = scratch.open(true).await;
    prepare(&manager).await;
    let lease = manager.admit(&request(SID)).await.expect("admit");
    lease.accepted();
    let scope = lease.scope();
    let recording = scope.recording().expect("bounded recording identity");
    recording.active();
    let callback = scope.observations.callback_ticket();
    recording.finalising();
    let stopping = manager
        .revoke(SID, revoke(SID, 1, 2))
        .await
        .expect("revoke");
    assert_eq!(
        (stopping.protocol, stopping.recording, stopping.callbacks),
        ("stopping", "finalising", "pending")
    );
    assert!(recording.completion_state().is_none());
    lease.protocol_stopped();
    recording.finalised();
    callback.finish(true);
    let completed = manager.status(SID).await.expect("completion status");
    assert_eq!(
        (completed.protocol, completed.recording, completed.callbacks),
        ("stopped", "finalised", "delivered")
    );
}

#[tokio::test]
async fn dropped_completion_work_stays_failed_or_incomplete_in_session_receipts() {
    let scratch = Scratch::new();
    let manager = scratch.open(true).await;
    prepare(&manager).await;
    let lease = manager.admit(&request(SID)).await.expect("admit");
    let scope = lease.scope();
    let recording = scope.recording().expect("recording identity");
    recording.active();
    let callback = scope.observations.callback_ticket();
    drop(recording);
    drop(callback);
    let receipt = manager.status(SID).await.expect("honest incomplete status");
    assert_eq!(
        (receipt.recording, receipt.callbacks),
        ("incomplete", "failed")
    );
    scope.observations.callback_ticket().finish(true);
    assert_eq!(
        manager.status(SID).await.expect("sticky failure").callbacks,
        "failed"
    );
}

#[tokio::test]
async fn aborted_http_admission_future_still_persists_epoch_and_releases_unconsumed_lease() {
    let scratch = Scratch::new();
    let manager = scratch.open(false).await;
    prepare(&manager).await;
    let store = BlockStore::new(&manager);
    let task = tokio::spawn({
        let manager = manager.clone();
        async move { manager.admit(&request(SID)).await }
    });
    operation_started(&manager).await;
    task.abort();
    assert!(
        task.await
            .expect_err("outer request cancelled")
            .is_cancelled()
    );
    store.finish();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let released = manager
                .gate()
                .grants
                .get(EVENT)
                .and_then(|grant| grant.owner.as_ref())
                .is_some_and(|owner| owner.released.load(Ordering::Acquire));
            if released {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("detached transaction drops unconsumed lease");
    assert_eq!(persisted(&manager).rows[0].connection_epoch, 1);
    let next = manager
        .admit(&request(SID))
        .await
        .expect("released abandoned result permits reconnect");
    assert_eq!(
        manager.status(SID).await.expect("status").connection_epoch,
        2
    );
    next.with_open(|| ()).expect("next owner open");
}

#[tokio::test]
async fn expiry_during_slow_admission_burns_epoch_without_leaving_a_claimed_owner() {
    let scratch = Scratch::new();
    let manager = scratch.open(false).await;
    let expires = prepare(&manager).await;
    let store = BlockStore::new(&manager);
    let task = tokio::spawn({
        let manager = manager.clone();
        async move { manager.admit(&request(SID)).await }
    });
    operation_started(&manager).await;
    manager
        .gate()
        .grants
        .get_mut(EVENT)
        .expect("grant")
        .deadline = Instant::now();
    store.finish();
    assert!(matches!(
        task.await.expect("join admission"),
        Err(Error::Denied)
    ));
    assert_eq!(persisted(&manager).rows[0].connection_epoch, 1);
    manager
        .put(SID, put(SID, 1, 2, expires + 10_000), MAX_BPS)
        .await
        .expect("fresh refresh");
    let next = manager
        .admit(&request(SID))
        .await
        .expect("no orphaned committed reservation");
    next.with_open(|| ()).expect("new owner open");
    assert_eq!(
        manager.status(SID).await.expect("status").connection_epoch,
        2
    );
}

#[tokio::test]
async fn rejected_admission_still_durably_expires_authority_before_returning() {
    let scratch = Scratch::new();
    let mut manager = scratch.open(false).await;
    let expires = prepare(&manager).await;
    // No runtime lease exists, so this test alone owns Inner and can advance
    // its injected clock floor without sleeping or altering the persisted row.
    Arc::get_mut(&mut manager.0)
        .expect("exclusive test clock")
        .clock
        .base = expires;
    let mut wrong = request(SID);
    wrong.pass = Some("invalid".to_owned());
    assert!(matches!(manager.admit(&wrong).await, Err(Error::Denied)));
    let saved = persisted(&manager);
    assert_eq!(saved.rows[0].status, SessionStatus::Expired);
    assert!(saved.clock_floor_ms >= expires);
    assert_eq!(saved.rows[0].connection_epoch, 0);
}

#[tokio::test]
async fn store_failure_closes_existing_media_and_never_publishes_a_new_draft() {
    let scratch = Scratch::new();
    let manager = scratch.open(false).await;
    let expires = prepare(&manager).await;
    let lease = manager.admit(&request(SID)).await.expect("admit");
    let mut cancel = lease.cancellation();
    fs::write(scratch.config().store, b"corrupt existing metadata").expect("inject store fault");
    assert!(matches!(
        manager
            .put(SID, put(SID, 1, 2, expires + 10_000), MAX_BPS)
            .await,
        Err(Error::Unavailable)
    ));
    await_cancel(&mut cancel).await;
    assert!(matches!(lease.with_open(|| ()), Err(Error::Denied)));
    assert!(matches!(manager.status(SID).await, Err(Error::Unavailable)));
    assert!(matches!(
        manager.admit(&request(SID)).await,
        Err(Error::Unavailable)
    ));
    assert_eq!(
        fs::read(scratch.config().store).expect("not reset"),
        b"corrupt existing metadata"
    );
}

#[tokio::test]
async fn delayed_accept_cannot_resurrect_stopped_protocol_after_revocation() {
    let scratch = Scratch::new();
    let manager = scratch.open(false).await;
    prepare(&manager).await;
    let lease = manager.admit(&request(SID)).await.expect("admit");
    manager
        .revoke(SID, revoke(SID, 1, 2))
        .await
        .expect("revoke before accepted callback");
    lease.protocol_stopped();
    lease.accepted();
    let receipt = manager.status(SID).await.expect("status");
    assert_eq!((receipt.admission, receipt.protocol), ("denied", "stopped"));
}

#[tokio::test]
async fn aborted_http_revoke_keeps_its_fence_and_finishes_the_durable_tombstone() {
    let scratch = Scratch::new();
    let manager = scratch.open(false).await;
    prepare(&manager).await;
    let lease = manager.admit(&request(SID)).await.expect("admit");
    let mut cancel = lease.cancellation();
    let store = BlockStore::new(&manager);
    let task = tokio::spawn({
        let manager = manager.clone();
        async move { manager.revoke(SID, revoke(SID, 1, 2)).await }
    });
    await_cancel(&mut cancel).await;
    task.abort();
    assert!(
        task.await
            .expect_err("cancelled outer request")
            .is_cancelled()
    );
    assert!(matches!(lease.with_open(|| ()), Err(Error::Denied)));
    store.finish();
    let receipt = manager
        .status(SID)
        .await
        .expect("owned revoke finishes before status");
    assert_eq!(
        (receipt.state, receipt.admission, receipt.connection_epoch),
        ("revoked", "denied", 1)
    );
    assert_eq!(persisted(&manager).rows[0].status, SessionStatus::Revoked);
}

#[tokio::test]
async fn invalid_semantic_mutations_cannot_skip_durable_expiry() {
    for operation in ["put", "revoke"] {
        let scratch = Scratch::new();
        let mut manager = scratch.open(false).await;
        let expires = prepare(&manager).await;
        Arc::get_mut(&mut manager.0)
            .expect("exclusive test clock")
            .clock
            .base = expires;
        let result = if operation == "put" {
            let mut invalid = put(SID, 1, 2, expires + 10_000);
            invalid.transport = "rtmp".to_owned();
            manager.put(SID, invalid, MAX_BPS).await
        } else {
            manager.revoke("invalid-route", revoke(SID, 1, 2)).await
        };
        assert!(matches!(result, Err(Error::Invalid)), "{operation}");
        let saved = persisted(&manager);
        assert_eq!(saved.rows[0].status, SessionStatus::Expired, "{operation}");
        assert!(saved.clock_floor_ms >= expires);
    }
}

#[tokio::test]
async fn poisoned_media_gate_fails_closed_and_cancels_existing_owners() {
    let scratch = Scratch::new();
    let manager = scratch.open(false).await;
    prepare(&manager).await;
    let lease = manager.admit(&request(SID)).await.expect("admit");
    let mut cancel = lease.cancellation();
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = lease.with_open(|| panic!("synthetic failure inside media gate"));
    }));
    assert!(panic.is_err());
    assert!(matches!(manager.status(SID).await, Err(Error::Unavailable)));
    await_cancel(&mut cancel).await;
    assert!(matches!(lease.with_open(|| ()), Err(Error::Denied)));
    assert!(lease.crypto().is_none());
    assert!(matches!(lease.limits(), Err(Error::Denied)));
    assert!(matches!(
        manager.admit(&request(SID)).await,
        Err(Error::Unavailable)
    ));
}

fn fresh_media_app(
    manager: &PublishSessions,
) -> (
    Arc<crate::App>,
    tokio::sync::mpsc::Receiver<crate::callback::Queued>,
) {
    let mut config = crate::config::Config::load(
        |key| (key == "SAPFLOW_OPEN_PUBLISH").then(|| "1".into()),
        Vec::new(),
    )
    .expect("synthetic config");
    config.recordings = None;
    let (callbacks, receiver) =
        crate::callback::test_queue(crate::publish_observer::fixture_scope("fresh", 1, 1, 1), 32);
    (
        Arc::new(crate::App {
            srt_replay: Default::default(),
            recording_limits: Arc::new(crate::recorder::RecordingLimits::new(
                config.max_publishers,
            )),
            config,
            publish_sessions: Some(manager.clone()),
            streams: Arc::new(Registry::default()),
            callbacks,
            auth_throttle: Mutex::new(sapflow_core::limits::AuthThrottle::new(
                10,
                Duration::from_secs(60),
            )),
            refusal_log: Mutex::new(sapflow_core::limits::LogLimiter::new(
                20,
                Duration::from_secs(60),
            )),
        }),
        receiver,
    )
}
fn fresh_events(
    receiver: &mut tokio::sync::mpsc::Receiver<crate::callback::Queued>,
) -> Vec<String> {
    std::iter::from_fn(|| receiver.try_recv().ok())
        .map(|item| {
            let json: serde_json::Value =
                serde_json::from_slice(&item.body).expect("JSON callback");
            json["event"].as_str().expect("event").to_owned()
        })
        .collect()
}
async fn fresh_publication(app: &Arc<crate::App>) -> crate::publish::Publication {
    fresh_publication_request(app, &request(SID)).await
}
async fn fresh_publication_request(
    app: &Arc<crate::App>,
    request: &PublishRequest,
) -> crate::publish::Publication {
    let publication = crate::publish::Publication::begin_srt(
        app,
        request,
        "127.0.0.1".parse().expect("loopback"),
    )
    .await
    .expect("scoped publication");
    publication.scoped_lease().expect("scope").accepted();
    publication
}

#[tokio::test]
async fn an_unbound_reconnect_cannot_hide_a_held_recording_from_the_control_gate() {
    use crate::publish::terminal_tests::recording_samples;
    const MEDIA: &[u8] = include_bytes!("../../sapflow-hls/tests/fixtures/testsrc-3s.ts");
    for cut in ["revoke", "expire", "failed", "replace", "abandoned"] {
        let scratch = Scratch::new();
        let manager = scratch.open(true).await;
        let expires = prepare(&manager).await;
        let (mut app, mut callbacks) = fresh_media_app(&manager);
        let config = &mut Arc::get_mut(&mut app).expect("sole fixture").config;
        config.recordings = Some(scratch.0.join("recordings"));
        config.record_min_free = 0;
        let mut old = fresh_publication(&app).await;
        feed_generated(&mut old, MEDIA);
        let lease = old.scoped_lease().expect("original lease");
        let held = old.stream.clone();
        let prefix = held.lock().prefix.clone();
        old.end();
        lease.protocol_stopped();
        assert_eq!(manager.status(SID).await.expect("held").state, "held");

        // Simulate a lost admission result, then another admission between
        // durable reservation and claim_scoped. Neither has a registry claim.
        drop(manager.admit(&request(SID)).await.expect("lost admission"));
        let pending = manager
            .admit(&attempt_request("0123456789abcdef0123456789abcdef"))
            .await
            .expect("pending claim");
        let status = manager.status(SID).await.expect("not bound yet");
        assert_eq!(status.connection_epoch, 3);
        assert!(status.connection_attempt_id.is_none() && status.fresh_media.is_none());
        assert!(app.streams.get(EVENT).is_some());
        let pending = (cut != "abandoned").then_some(pending);
        match cut {
            "revoke" => {
                manager
                    .revoke(SID, revoke(SID, 1, 2))
                    .await
                    .expect("revoke");
            }
            "expire" => {
                manager
                    .0
                    .clock
                    .forced_now
                    .store(expires + 1, Ordering::Release);
                manager.expire().await.expect("expire");
            }
            "failed" => manager.poison(),
            _ => {
                manager
                    .put(NEXT_SID, put(NEXT_SID, 2, 1, expires), MAX_BPS)
                    .await
                    .expect("new event generation");
            }
        }
        assert!(app.streams.get(EVENT).is_none(), "{cut}");
        assert!(held.lock().closed, "{cut}");
        let replace = matches!(cut, "replace" | "abandoned");
        if replace {
            let mut next = fresh_publication_request(&app, &request(NEXT_SID)).await;
            assert!(!Arc::ptr_eq(&next.stream, &held));
            assert_ne!(next.stream.lock().prefix, prefix);
            assert!(next.stream.lock().media.is_none());
            if let Some(pending) = pending {
                assert!(matches!(pending.with_open(|| ()), Err(Error::Denied)));
                pending.released(false);
                pending.protocol_stopped();
            }
            assert!(matches!(lease.with_open(|| ()), Err(Error::Denied)));
            feed_generated(&mut next, MEDIA);
            assert_eq!(
                manager.status(NEXT_SID).await.expect("replacement").state,
                "live"
            );
            manager
                .revoke(NEXT_SID, revoke(NEXT_SID, 2, 2))
                .await
                .expect("stop replacement");
            next.end();
        }
        let mut files = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), async {
            while files.len() < 1 + usize::from(replace) {
                let item = callbacks.recv().await.expect("completion");
                let body: serde_json::Value = serde_json::from_slice(&item.body).expect("JSON");
                if body["event"] == "recordSegmentComplete" {
                    files.push(body);
                }
            }
        })
        .await
        .expect("held writer closed");
        files.sort_by_key(|body| body["eventGeneration"].as_u64());
        assert_eq!(files[0]["sessionId"], SID);
        assert_eq!(files[0]["connectionEpoch"], 1);
        assert!(recording_samples(&files[0]) > 0);
        if replace {
            assert_eq!(files[1]["sessionId"], NEXT_SID);
            assert_ne!(files[1]["recordingId"], files[0]["recordingId"]);
            assert_eq!(recording_samples(&files[1]), recording_samples(&files[0]));
        }
    }
}

#[tokio::test]
async fn a_gate_or_store_failure_interrupts_both_live_recordings_before_cancellation() {
    use crate::publish::terminal_tests::{ADTS44, one, recording_samples};
    const SECOND: &str = "event-other-stage";
    const MEDIA: &[u8] = include_bytes!("../../sapflow-hls/tests/fixtures/testsrc-3s.ts");
    for store_failure in [false, true] {
        let scratch = Scratch::new();
        let manager = scratch.open(true).await;
        let expires = prepare(&manager).await;
        let mut other = put(NEXT_SID, 1, 1, expires);
        other.event_id = SECOND.into();
        other.stream_path = format!("live/{SECOND}");
        other.idempotency_key = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".into();
        manager
            .put(NEXT_SID, other, MAX_BPS)
            .await
            .expect("second stage");
        let request = PublishRequest::parse_srt_stream_id(&format!(
            "publish:live/{SECOND}:{NEXT_SID}:{PASSWORD}"
        ))
        .expect("second publisher");
        let (mut app, mut callbacks) = fresh_media_app(&manager);
        let config = &mut Arc::get_mut(&mut app).expect("sole fixture").config;
        config.recordings = Some(scratch.0.join("recordings"));
        config.record_min_free = 0;
        let mut a = fresh_publication(&app).await;
        let mut b = fresh_publication_request(&app, &request).await;
        feed_generated(&mut a, MEDIA);
        feed_generated(&mut b, MEDIA);
        assert_eq!(fresh_events(&mut callbacks), ["publish", "publish"]);
        if store_failure {
            // The final AAC alone will roll B to a second file at the
            // control cut. Both open epochs must report the interruption.
            let lease = b.scoped_lease().expect("first connection");
            b.end();
            lease.protocol_stopped();
            assert_eq!(fresh_events(&mut callbacks), ["unpublish"]);
            b = fresh_publication_request(&app, &request).await;
            feed_generated(&mut b, &one(ADTS44));
        }
        let first = a.scoped_lease().expect("first lease");
        let second = b.scoped_lease().expect("other lease");
        let cancel_a = first.cancellation();
        let cancel_b = second.cancellation();
        if store_failure {
            fs::write(scratch.config().store, b"corrupt metadata").expect("inject fault");
            assert!(matches!(
                manager
                    .put(SID, put(SID, 1, 2, expires + 10_000), MAX_BPS)
                    .await,
                Err(Error::Unavailable)
            ));
        } else {
            let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = a.push(|_, _| panic!("synthetic failure inside a scoped ingest"));
            }));
            assert!(panic.is_err());
        }
        // No intervening gate read, push or lease release should be needed
        // for a quiet publisher to learn of the failure.
        assert!(*cancel_a.borrow() && *cancel_b.borrow());
        assert!(app.streams.get(EVENT).is_none());
        assert!(app.streams.get(SECOND).is_none());
        assert!(b.push(|_, _| panic!("media after cutoff")).is_err());
        assert!(matches!(manager.status(SID).await, Err(Error::Unavailable)));
        a.end();
        b.end();
        first.protocol_stopped();
        second.protocol_stopped();
        let mut ids = Vec::new();
        let files = if store_failure { 3 } else { 2 };
        tokio::time::timeout(Duration::from_secs(5), async {
            while ids.len() < files {
                let item = callbacks.recv().await.expect("completion");
                let body: serde_json::Value = serde_json::from_slice(&item.body).expect("JSON");
                if body["event"] != "recordSegmentComplete" {
                    assert_eq!(body["event"], "unpublish");
                    continue;
                }
                assert_eq!(body["recordingState"], "incomplete");
                assert_eq!(body["recordingReason"], "ingest-error");
                let samples = recording_samples(&body);
                assert!(samples > 0, "preserved a real accepted prefix");
                if body["connectionEpoch"] == 2 {
                    assert_eq!(samples, 1, "preserved terminal AAC");
                }
                ids.push((
                    body["sessionId"].as_str().expect("scope").to_owned(),
                    body["connectionEpoch"].as_u64().expect("epoch"),
                ));
            }
        })
        .await
        .expect("writer completion");
        ids.sort();
        let mut expected = vec![(SID.to_owned(), 1), (NEXT_SID.to_owned(), 1)];
        if store_failure {
            expected.push((NEXT_SID.to_owned(), 2));
        }
        assert_eq!(ids, expected);
    }
}

#[tokio::test]
async fn revoked_terminal_drain_uses_exact_successor_scope_and_marks_both_epochs_on_loss() {
    use crate::publish::terminal_tests::{ADTS44, one, recording_samples};
    use crate::recorder::IncompleteReason::{
        IngestDiscard, IngestError, IngestQueueFull, ListenerStopped, OverRate, Protocol,
        StaleMedia, TransportDrop, TransportTimeout,
    };
    // A fault on connection 1 marks only its file. On connection 2
    // it must also reach the file created by the terminal AAC packet.
    for (truncated, fault) in [
        (false, None),
        (true, None),
        (false, Some((1, TransportTimeout))),
        (false, Some((2, TransportTimeout))),
        (false, Some((2, TransportDrop))),
        (false, Some((2, StaleMedia))),
        (false, Some((2, ListenerStopped))),
        (false, Some((2, IngestQueueFull))),
        (false, Some((2, OverRate))),
        (false, Some((2, Protocol))),
        (false, Some((2, IngestDiscard))),
        (false, Some((2, IngestError))),
    ] {
        let scratch = Scratch::new();
        let manager = scratch.open(true).await;
        prepare(&manager).await;
        let (mut app, mut callbacks) = fresh_media_app(&manager);
        let config = &mut Arc::get_mut(&mut app).expect("unshared app fixture").config;
        config.recordings = Some(scratch.0.join("recordings"));
        config.record_min_free = 0;
        let mut old = fresh_publication(&app).await;
        let old_lease = old.scoped_lease().expect("old scope");
        let delayed_timeout = old.loss_notice();
        let first_epoch = manager
            .status(SID)
            .await
            .expect("first receipt")
            .connection_epoch;
        feed_generated(
            &mut old,
            include_bytes!("../../sapflow-hls/tests/fixtures/testsrc-3s.ts"),
        );
        if let Some((_, reason)) = fault.filter(|(epoch, _)| *epoch == first_epoch) {
            delayed_timeout.mark_incomplete(reason);
        }
        old.end();
        old_lease.protocol_stopped();
        let mut next = fresh_publication(&app).await;
        let next_lease = next.scoped_lease().expect("successor scope");
        let second_epoch = manager
            .status(SID)
            .await
            .expect("next receipt")
            .connection_epoch;
        assert_eq!(second_epoch, first_epoch + 1);
        let mut wire = one(ADTS44);
        if truncated {
            wire.extend(&one(ADTS44)[376..426]);
        }
        feed_generated(&mut next, &wire);
        delayed_timeout.mark_incomplete(TransportTimeout);
        if let Some((_, reason)) = fault.filter(|(epoch, _)| *epoch == second_epoch) {
            if reason == IngestError {
                // A fatal push can leave the final bounded AAC PES queued.
                // Its format change will be reported only by finish().
                assert!(matches!(
                    next.push(|_, _| Err(sapflow_hls::IngestError::TrackConflict)),
                    Err(crate::publish::PushError::Ingest(_))
                ));
            } else if reason == IngestDiscard {
                // A mid-stream WHIP mark belongs to the current writer only.
                next.loss_notice().mark_current_incomplete(reason);
            } else {
                next.loss_notice().mark_incomplete(reason);
                next.loss_notice().mark_incomplete(ListenerStopped);
            }
        }
        assert!(
            manager
                .status(SID)
                .await
                .expect("not yet fresh")
                .fresh_media
                .is_none()
        );
        manager
            .revoke(SID, revoke(SID, 1, 2))
            .await
            .expect("End closes gate then drains accepted tail");
        assert!(
            next.push(|_, _| panic!("no new media accepted after revoke"))
                .is_err()
        );
        next.end();
        next_lease.protocol_stopped();
        let mut recordings = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), async {
            while recordings.len() != 2 {
                let item = callbacks.recv().await.expect("real writer callback");
                let body: serde_json::Value =
                    serde_json::from_slice(&item.body).expect("scoped JSON");
                if body["event"] == "recordSegmentComplete" {
                    recordings.push(body);
                }
            }
        })
        .await
        .expect("bounded actual writer cleanup");
        recordings.sort_by_key(|body| body["connectionEpoch"].as_u64().expect("captured epoch"));
        assert_eq!(recordings[0]["connectionEpoch"], first_epoch);
        assert_eq!(recordings[1]["connectionEpoch"], second_epoch);
        for body in &recordings {
            assert_eq!(body["sessionId"], SID);
            assert_eq!(body["eventGeneration"], 1);
            let affected = fault.filter(|(epoch, reason)| {
                if *reason == IngestDiscard {
                    body["connectionEpoch"] == first_epoch
                } else {
                    *epoch == second_epoch || Some(*epoch) == body["connectionEpoch"].as_u64()
                }
            });
            assert_eq!(
                body["recordingState"],
                if truncated || affected.is_some() {
                    "incomplete"
                } else {
                    "finalised"
                }
            );
            if let Some((_, reason)) = affected {
                assert_eq!(body["recordingReason"], reason.as_str());
            }
        }
        assert_ne!(recordings[0]["recordingId"], recordings[1]["recordingId"]);
        assert_eq!(
            recording_samples(&recordings[1]),
            1,
            "one terminal AAC in new file only"
        );
        let bytes = fs::read(
            recordings[1]["segmentPath"]
                .as_str()
                .expect("AAC recording"),
        )
        .expect("synced file");
        assert!(!bytes.windows(4).any(|word| word == b"avc1"));
        let ended = manager.status(SID).await.expect("terminal receipt");
        assert_eq!(ended.admission, "denied");
        assert!(ended.fresh_media.is_none());
    }
}

#[tokio::test]
async fn stale_publication_drop_cannot_release_or_drain_the_new_scoped_owner() {
    use crate::publish::terminal_tests::{ADTS44, one};
    let scratch = Scratch::new();
    let manager = scratch.open(false).await;
    prepare(&manager).await;
    let (app, _callbacks) = fresh_media_app(&manager);
    let mut old = fresh_publication(&app).await;
    feed_generated(&mut old, &one(ADTS44));
    let lease = old.scoped_lease().expect("old lease");
    let generation = lease
        .owner
        .binding
        .lock()
        .expect("binding")
        .as_ref()
        .expect("bound stream")
        .generation;
    assert!(app.streams.detach(&old.stream, generation, true));
    lease.released(true);
    lease.protocol_stopped();
    let mut next = fresh_publication(&app).await;
    let current = next.scoped_lease().expect("new lease");
    let epoch = manager
        .status(SID)
        .await
        .expect("new receipt")
        .connection_epoch;
    feed_generated(&mut next, &one(ADTS44));
    let before = next_part(&next);
    old.end();
    assert!(
        current.with_open(|| ()).is_ok(),
        "old released(false) cannot cancel successor"
    );
    assert_eq!(
        next_part(&next),
        before,
        "old drop cannot EOF-drain new parser"
    );
    let status = manager
        .status(SID)
        .await
        .expect("new identity stays attached");
    assert_eq!(status.connection_epoch, epoch);
    assert_eq!(status.protocol, "active");
    assert!(
        status.fresh_media.is_none(),
        "old media cannot confirm this attempt"
    );
    manager
        .revoke(SID, revoke(SID, 1, 2))
        .await
        .expect("clean up new grant");
    next.end();
    current.protocol_stopped();
}

#[tokio::test]
async fn already_revoked_published_owner_emits_one_captured_unpublish_without_grace() {
    let scratch = Scratch::new();
    let manager = scratch.open(true).await;
    prepare(&manager).await;
    let (app, mut callbacks) = fresh_media_app(&manager);
    let mut publication = fresh_publication(&app).await;
    let lease = publication.scoped_lease().expect("current scope");
    feed_generated(
        &mut publication,
        include_bytes!("../../sapflow-hls/tests/fixtures/testsrc-3s.ts"),
    );
    assert_eq!(fresh_events(&mut callbacks), ["publish"]);
    let epoch = manager.status(SID).await.expect("live").connection_epoch;
    manager
        .revoke(SID, revoke(SID, 1, 2))
        .await
        .expect("explicit terminal End");
    publication.end();
    lease.protocol_stopped();
    let item = callbacks
        .try_recv()
        .expect("one captured Unpublish after revoke");
    let body: serde_json::Value = serde_json::from_slice(&item.body).expect("scoped callback");
    assert_eq!(body["event"], "unpublish");
    assert_eq!(body["sessionId"], SID);
    assert_eq!(body["eventGeneration"], 1);
    assert_eq!(body["connectionEpoch"], epoch);
    assert!(
        callbacks.try_recv().is_err(),
        "no duplicate lifecycle callback"
    );
    assert!(app.streams.get(EVENT).is_none(), "revoke cannot arm a hold");
    let status = manager
        .status(SID)
        .await
        .expect("no authority resurrection");
    assert_eq!(status.admission, "denied");
    assert_eq!(status.state, "revoked");
}
fn feed_generated(publication: &mut crate::publish::Publication, data: &[u8]) {
    for packet in data.chunks(188) {
        crate::srt::feed(publication, packet).expect("generated feed");
    }
}
fn next_part(publication: &crate::publish::Publication) -> u64 {
    publication
        .stream
        .lock()
        .ingest
        .muxer()
        .expect("muxer")
        .next_part_id()
}

#[tokio::test]
async fn audio_only_receipts_require_current_parts_across_track_and_codec_epochs() {
    const MONO: &[u8] = include_bytes!("../../sapflow-hls/tests/fixtures/audio-48k-mono.ts");
    const STEREO: &[u8] = include_bytes!("../../sapflow-hls/tests/fixtures/audio-44k1-stereo.ts");
    const VIDEO: &[u8] = include_bytes!("../../sapflow-hls/tests/fixtures/testsrc-3s.ts");
    let scratch = Scratch::new();
    let manager = scratch.open(false).await;
    prepare(&manager).await;
    let (app, mut callbacks) = fresh_media_app(&manager);
    let mut retained = None;
    let mut previous = None;
    for (index, data) in [MONO, STEREO, VIDEO, MONO].into_iter().enumerate() {
        let mut publication = fresh_publication(&app).await;
        let empty = manager.status(SID).await.expect("current connection");
        assert_eq!(empty.connection_epoch, index as u64 + 1);
        assert!(
            empty.fresh_media.is_none(),
            "retained parts cannot confirm a successor"
        );
        if let Some(stream) = &retained {
            assert!(Arc::ptr_eq(stream, &publication.stream));
        } else {
            retained = Some(publication.stream.clone());
        }
        // A transport header is neither a completed media part nor decoded
        // audio. It must not manufacture a ready receipt from retained media.
        crate::srt::feed(&mut publication, &data[..188]).expect("generated first packet");
        assert!(
            manager
                .status(SID)
                .await
                .expect("header status")
                .fresh_media
                .is_none()
        );
        feed_generated(&mut publication, &data[188..]);
        let live = manager
            .status(SID)
            .await
            .expect("actual current audio parts");
        assert_eq!(live.state, "live");
        let media = live.fresh_media.expect("current completed part");
        assert_eq!(media.connection_epoch, index as u64 + 1);
        assert_eq!(media.part.has_video, index == 2);
        assert!(media.part.has_audio);
        if let Some((part_id, initialization_id)) = previous {
            assert!(media.part.part_id > part_id);
            assert!(media.part.initialization_id > initialization_id);
        }
        {
            let state = publication.stream.lock();
            let muxer = state.ingest.muxer().expect("current muxer");
            assert_eq!(muxer.video().is_some(), index == 2);
            if index != 2 {
                let master = sapflow_hls::playlist::multivariant(muxer);
                assert!(master.contains("CODECS=\"mp4a.40.2\""));
                assert!(!master.contains("RESOLUTION="));
                assert!(!master.contains("FRAME-RATE="));
            }
        }
        let (tracks, parts) = publication
            .stream
            .parts_after(None)
            .expect("recording epoch");
        assert_eq!(tracks.video().is_some(), index == 2);
        assert!(
            parts
                .iter()
                .all(|part| part.initialization.id == media.part.initialization_id)
        );
        previous = Some((media.part.part_id, media.part.initialization_id));
        publication.end();
        assert!(
            manager
                .status(SID)
                .await
                .expect("held status")
                .fresh_media
                .is_none()
        );
        assert_eq!(fresh_events(&mut callbacks), ["publish", "unpublish"]);
    }
}

#[tokio::test]
async fn changed_codec_first_idr_cannot_announce_old_retained_media_as_current_ready() {
    const PORTRAIT: &[u8] = include_bytes!("../../sapflow-hls/tests/fixtures/epoch-portrait.ts");
    const LANDSCAPE: &[u8] = include_bytes!("../../sapflow-hls/tests/fixtures/epoch-landscape.ts");
    let scratch = Scratch::new();
    let manager = scratch.open(false).await;
    prepare(&manager).await;
    let (app, mut callbacks) = fresh_media_app(&manager);
    let mut first = fresh_publication(&app).await;
    assert!(
        manager
            .status(SID)
            .await
            .expect("empty status")
            .fresh_media
            .is_none()
    );
    feed_generated(&mut first, PORTRAIT);
    let old = manager.status(SID).await.expect("old media");
    assert_eq!(old.state, "live");
    let old_media = old.fresh_media.expect("completed old media");
    assert_eq!(fresh_events(&mut callbacks), ["publish"]);
    let old_stream = first.stream.clone();
    let before_tail = next_part(&first);
    first.end(); // interrupt seals the previous partial part under claim locks.
    assert_eq!(fresh_events(&mut callbacks), ["unpublish"]);
    let after_tail = old_stream
        .lock()
        .ingest
        .muxer()
        .expect("retained")
        .next_part_id();
    assert!(
        after_tail > before_tail,
        "fixture must have a real pending old tail"
    );
    let held = manager.status(SID).await.expect("held status");
    assert_eq!(held.state, "held");
    assert!(held.fresh_media.is_none());
    let mut resumed = fresh_publication(&app).await;
    assert!(Arc::ptr_eq(&old_stream, &resumed.stream));
    let empty = manager.status(SID).await.expect("new empty epoch");
    assert_eq!(empty.connection_epoch, old_media.connection_epoch + 1);
    assert_eq!(empty.state, "connected");
    assert!(empty.fresh_media.is_none());
    assert!(resumed.stream.has_content(), "old HLS remains available");
    let mut consumed = 0;
    for packet in LANDSCAPE.chunks(188) {
        crate::srt::feed(&mut resumed, packet).expect("landscape packet");
        consumed += packet.len();
        if resumed
            .stream
            .lock()
            .ingest
            .muxer()
            .expect("muxer")
            .current_initialization_id()
            > old_media.part.initialization_id
        {
            break;
        }
    }
    assert!(
        consumed < LANDSCAPE.len(),
        "must stop at first changed-config IDR"
    );
    assert_eq!(
        next_part(&resumed),
        after_tail,
        "first IDR has no completed fresh part"
    );
    let first_idr = manager.status(SID).await.expect("pending IDR status");
    assert_eq!(first_idr.state, "connected");
    assert!(first_idr.fresh_media.is_none());
    assert!(
        fresh_events(&mut callbacks).is_empty(),
        "no premature scoped publish callback"
    );
    feed_generated(&mut resumed, &LANDSCAPE[consumed..]);
    let ready = manager.status(SID).await.expect("fresh completed part");
    assert_eq!(ready.state, "live");
    assert_eq!(fresh_events(&mut callbacks), ["publish"]);
    let encoded = serde_json::to_value(&ready).expect("receipt JSON");
    let object = encoded["freshMedia"].as_object().expect("flat descriptor");
    assert_eq!(object.len(), 7);
    assert_eq!(object["connectionEpoch"], encoded["connectionEpoch"]);
    assert_eq!(object["hasVideo"], true);
    assert_eq!(object["hasAudio"], true);
    let fresh = ready.fresh_media.expect("fresh descriptor");
    assert_eq!(fresh.connection_epoch, ready.connection_epoch);
    assert!(fresh.part.part_id >= after_tail);
    assert!(fresh.part.initialization_id > old_media.part.initialization_id);
    assert!(fresh.part.has_video && fresh.part.has_audio);
    {
        let st = resumed.stream.lock();
        let muxer = st.ingest.muxer().expect("muxer");
        let part = match muxer.part(fresh.part.part_id) {
            sapflow_hls::PartLookup::Found(part) => part,
            _ => panic!("descriptor part retained"),
        };
        assert!(part.independent);
        assert_eq!(part.initialization.id, fresh.part.initialization_id);
        assert_eq!(
            fresh.part.init_path,
            format!(
                "/live/{EVENT}/{}",
                sapflow_hls::playlist::epoch_init_name(&st.prefix, part.initialization.id)
            )
        );
        assert_eq!(
            fresh.part.part_path,
            format!(
                "/live/{EVENT}/{}",
                sapflow_hls::playlist::part_name(&st.prefix, part.id)
            )
        );
    }
    manager.revoke(SID, revoke(SID, 1, 2)).await.expect("end");
    assert!(
        manager
            .status(SID)
            .await
            .expect("ended")
            .fresh_media
            .is_none()
    );
    resumed.end();
}

#[tokio::test]
async fn same_codec_reconnect_requires_new_parts_and_old_lease_cannot_restore_freshness() {
    const VIDEO: &[u8] = include_bytes!("../../sapflow-hls/tests/fixtures/epoch-portrait.ts");
    let scratch = Scratch::new();
    let manager = scratch.open(false).await;
    let expires = prepare(&manager).await;
    let (app, mut callbacks) = fresh_media_app(&manager);
    let mut first = fresh_publication(&app).await;
    feed_generated(&mut first, VIDEO);
    assert_eq!(fresh_events(&mut callbacks), ["publish"]);
    let old_lease = first.scoped_lease().expect("old scope");
    let first_media = manager
        .status(SID)
        .await
        .expect("first")
        .fresh_media
        .expect("first part");
    first.end();
    assert_eq!(fresh_events(&mut callbacks), ["unpublish"]);
    let mut resumed = fresh_publication(&app).await;
    let floor = next_part(&resumed);
    let without_media = manager.status(SID).await.expect("retained status");
    assert_eq!(without_media.state, "connected");
    assert!(without_media.fresh_media.is_none());
    feed_generated(&mut resumed, &VIDEO[..188]);
    assert!(
        manager
            .status(SID)
            .await
            .expect("headers only")
            .fresh_media
            .is_none()
    );
    assert!(fresh_events(&mut callbacks).is_empty());
    feed_generated(&mut resumed, &VIDEO[188..]);
    assert_eq!(fresh_events(&mut callbacks), ["publish"]);
    let ready = manager.status(SID).await.expect("fresh media");
    assert_eq!(ready.state, "live");
    let fresh = ready.fresh_media.expect("fresh same codec part");
    assert_eq!(
        fresh.part.initialization_id,
        first_media.part.initialization_id
    );
    assert!(fresh.part.part_id >= floor);
    assert!(matches!(old_lease.with_open(|| ()), Err(Error::Denied)));
    assert!(
        manager
            .status(SID)
            .await
            .expect("stale call cannot clear successor")
            .fresh_media
            .is_some()
    );
    // A higher prepared session generation cancels the old owner. Its retained
    // part identities never become a descriptor for the replacement grant.
    let replaced = manager
        .put(NEXT_SID, put(NEXT_SID, 2, 1, expires), MAX_BPS)
        .await
        .expect("replacement");
    assert!(replaced.fresh_media.is_none());
    assert_eq!(replaced.state, "prepared");
    assert!(matches!(
        resumed.push(|_, _| Ok(sapflow_hls::Update::default())),
        Err(crate::publish::PushError::Revoked)
    ));
    assert!(
        manager
            .status(NEXT_SID)
            .await
            .expect("replacement unchanged")
            .fresh_media
            .is_none()
    );
    resumed.end();
}

fn attempt_request(attempt: &str) -> PublishRequest {
    PublishRequest::parse_srt_stream_id(&format!(
        "#!::m=publish,r=live/{EVENT},u={SID},s={PASSWORD},forgesworn_attempt={attempt}"
    ))
    .expect("typed attempt request")
}

#[tokio::test]
async fn attempt_echo_binds_current_connection_and_fresh_media_in_one_receipt_snapshot() {
    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const VIDEO: &[u8] = include_bytes!("../../sapflow-hls/tests/fixtures/epoch-portrait.ts");
    let scratch = Scratch::new();
    let manager = scratch.open(false).await;
    let expiry = prepare(&manager).await;
    let (app, _callbacks) = fresh_media_app(&manager);
    let mut first = fresh_publication_request(&app, &attempt_request(A)).await;
    let lease = first.scoped_lease().expect("lease");
    let connected = manager.status(SID).await.expect("bound connected");
    assert_eq!(connected.state, "connected");
    assert_eq!(connected.connection_attempt_id.as_deref(), Some(A));
    assert!(connected.fresh_media.is_none());
    feed_generated(&mut first, VIDEO);
    let live = manager.status(SID).await.expect("first live");
    assert_eq!(live.connection_attempt_id.as_deref(), Some(A));
    assert_eq!(
        live.fresh_media
            .as_ref()
            .expect("first fresh")
            .connection_epoch,
        live.connection_epoch
    );
    // A grant refresh preserves this transport's identity rather than treating
    // request revision as an attempt ID or silently rotating active keys.
    let refreshed = manager
        .put(SID, put(SID, 1, 2, expiry + 1), MAX_BPS)
        .await
        .expect("refresh");
    assert_eq!(refreshed.connection_attempt_id.as_deref(), Some(A));
    first.end();
    lease.protocol_stopped();
    let held = manager.status(SID).await.expect("held");
    assert!(held.connection_attempt_id.is_none() && held.fresh_media.is_none());
    let mut second = fresh_publication_request(&app, &attempt_request(B)).await;
    let second_epoch = manager.status(SID).await.expect("second bound");
    assert!(second_epoch.connection_epoch > live.connection_epoch);
    assert_eq!(second_epoch.connection_attempt_id.as_deref(), Some(B));
    assert!(second_epoch.fresh_media.is_none());
    assert!(matches!(lease.with_open(|| ()), Err(Error::Denied)));
    lease.protocol_stopped(); // Late old protocol cleanup cannot alter the echo.
    feed_generated(&mut second, VIDEO);
    let receipt = manager.status(SID).await.expect("second live");
    let json = serde_json::to_value(&receipt).expect("wire JSON");
    assert_eq!(json["connectionAttemptId"], B);
    assert_eq!(json["state"], "live");
    assert_eq!(
        json["freshMedia"]["connectionEpoch"],
        json["connectionEpoch"]
    );
    assert_eq!(
        json["freshMedia"]
            .as_object()
            .expect("unchanged fresh schema")
            .len(),
        7
    );
    // Explicit replacement clears the echo before any successor is bound.
    let replaced = manager
        .put(NEXT_SID, put(NEXT_SID, 2, 1, expiry + 2), MAX_BPS)
        .await
        .expect("replace session");
    assert!(replaced.connection_attempt_id.is_none() && replaced.fresh_media.is_none());
    assert!(matches!(
        second.push(|_, _| Ok(sapflow_hls::Update::default())),
        Err(crate::publish::PushError::Revoked)
    ));
    second.end();
    let terminal = manager
        .revoke(NEXT_SID, revoke(NEXT_SID, 2, 2))
        .await
        .expect("end");
    assert!(terminal.connection_attempt_id.is_none() && terminal.fresh_media.is_none());
}

#[tokio::test]
async fn attempt_metadata_needs_admitted_accepted_bound_connection_and_is_never_restored() {
    const ATTEMPT: &str = "abcdef0123456789abcdef0123456789";
    let scratch = Scratch::new();
    {
        let manager = scratch.open(false).await;
        prepare(&manager).await;
        let mut wrong = attempt_request(ATTEMPT);
        wrong.pass = Some("wrong".into());
        assert!(matches!(manager.admit(&wrong).await, Err(Error::Denied)));
        let refused = manager
            .status(SID)
            .await
            .expect("denied request did not attach");
        assert_eq!(refused.connection_epoch, 0);
        assert!(refused.connection_attempt_id.is_none());
        let lease = manager
            .admit(&attempt_request(ATTEMPT))
            .await
            .expect("admitted");
        assert!(
            manager
                .status(SID)
                .await
                .expect("unaccepted")
                .connection_attempt_id
                .is_none()
        );
        lease.accepted();
        assert!(
            manager
                .status(SID)
                .await
                .expect("unbound")
                .connection_attempt_id
                .is_none()
        );
        let registry = Arc::new(Registry::default());
        let (stream, generation, _) = registry
            .claim(&request(SID).path, MuxerConfig::default(), SourceKind::Ts)
            .expect("claim");
        lease.bind(&registry, &stream, generation);
        assert_eq!(
            manager
                .status(SID)
                .await
                .expect("bound")
                .connection_attempt_id
                .as_deref(),
            Some(ATTEMPT)
        );
        // Revocation clears a live binding, independently of media completion.
        let revoked = manager
            .revoke(SID, revoke(SID, 1, 2))
            .await
            .expect("revoke");
        assert!(revoked.connection_attempt_id.is_none());
        assert!(matches!(lease.with_open(|| ()), Err(Error::Denied)));
        lease.released(false);
        lease.protocol_stopped();
        let stored = fs::read(scratch.config().store).expect("metadata");
        assert!(!String::from_utf8_lossy(&stored).contains(ATTEMPT));
    }
    let restored = scratch.open(false).await;
    let receipt = restored.status(SID).await.expect("restored terminal");
    assert!(receipt.connection_attempt_id.is_none() && receipt.fresh_media.is_none());
    assert_eq!(receipt.state, "revoked");
}

#[tokio::test]
async fn legacy_scoped_reconnect_never_inherits_previous_attempt_id() {
    const ATTEMPT: &str = "abcdef0123456789abcdef0123456789";
    const VIDEO: &[u8] = include_bytes!("../../sapflow-hls/tests/fixtures/epoch-portrait.ts");
    let scratch = Scratch::new();
    let manager = scratch.open(false).await;
    prepare(&manager).await;
    let (app, _callbacks) = fresh_media_app(&manager);
    let mut first = fresh_publication_request(&app, &attempt_request(ATTEMPT)).await;
    feed_generated(&mut first, VIDEO);
    first.end();
    let mut legacy = fresh_publication(&app).await;
    feed_generated(&mut legacy, VIDEO);
    let receipt = manager.status(SID).await.expect("compatible publisher");
    assert_eq!(receipt.state, "live");
    assert!(receipt.fresh_media.is_some());
    assert!(receipt.connection_attempt_id.is_none());
    manager.revoke(SID, revoke(SID, 1, 2)).await.expect("end");
    legacy.end();
}

#[tokio::test]
async fn active_attempt_echo_is_runtime_only_and_a_fresh_revision_cannot_restore_it() {
    const ATTEMPT: &str = "aabbccddeeff00112233445566778899";
    let scratch = Scratch::new();
    let expiry;
    {
        let manager = scratch.open(false).await;
        expiry = prepare(&manager).await;
        let lease = manager
            .admit(&attempt_request(ATTEMPT))
            .await
            .expect("admitted");
        lease.accepted();
        let registry = Arc::new(Registry::default());
        let (stream, generation, _) = registry
            .claim(&request(SID).path, MuxerConfig::default(), SourceKind::Ts)
            .expect("claim");
        lease.bind(&registry, &stream, generation);
        assert_eq!(
            manager
                .status(SID)
                .await
                .expect("active echo")
                .connection_attempt_id
                .as_deref(),
            Some(ATTEMPT)
        );
        let bytes = fs::read(scratch.config().store).expect("durable metadata");
        assert!(!String::from_utf8_lossy(&bytes).contains(ATTEMPT));
        lease.released(false);
        lease.protocol_stopped();
    }
    let restored = scratch.open(false).await;
    let inactive = restored.status(SID).await.expect("inactive restart");
    assert_eq!(inactive.state, "inactive");
    assert!(inactive.connection_attempt_id.is_none() && inactive.fresh_media.is_none());
    let refreshed = restored
        .put(SID, put(SID, 1, 2, expiry + 1), MAX_BPS)
        .await
        .expect("authoritative refresh");
    assert_eq!(refreshed.state, "prepared");
    assert!(refreshed.connection_attempt_id.is_none() && refreshed.fresh_media.is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn keepalives_without_media_timeout_an_active_srt_recording() {
    use crate::publish::terminal_tests::recording_samples;
    use crate::srt_own::app_key_tests::{Encoder, key, origin};
    use sapflow_srt::crypto::KeySize::Aes256;
    let scratch = Scratch::new();
    let manager = scratch.open(true).await;
    prepare(&manager).await;
    let (mut app, mut callbacks) = fresh_media_app(&manager);
    let config = &mut Arc::get_mut(&mut app).expect("unshared app fixture").config;
    config.control = Some(scratch.config());
    config.recordings = Some(scratch.0.join("recordings"));
    config.record_min_free = 0;
    let (addr, server) = origin(&app);
    let stream_id = format!("publish:live/{EVENT}:{SID}:{PASSWORD}");
    let mut live = Encoder::call_as(addr, &stream_id, Some(key(TRANSPORT_SECRET, Aes256))).await;
    assert!(live.connected, "{:?}", live.closed);
    live.send_media().await;
    live.pump(Duration::from_secs(1)).await;
    assert_eq!(manager.status(SID).await.expect("streaming").state, "live");
    live.pump(crate::srt::IDLE + Duration::from_secs(1)).await;
    assert_eq!(
        live.closed,
        Some(sapflow_srt::CallerCloseReason::PeerClosed)
    );
    let receipt = manager.status(SID).await.expect("timeout");
    assert_eq!((receipt.protocol, receipt.state), ("stopped", "held"));
    manager.revoke(SID, revoke(SID, 1, 2)).await.expect("close");
    let body = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let item = callbacks.recv().await.expect("completion");
            let body: serde_json::Value = serde_json::from_slice(&item.body).expect("JSON");
            if body["event"] == "recordSegmentComplete" {
                break body;
            }
        }
    })
    .await
    .expect("held writer closed");
    server.abort();
    let _ = server.await;
    assert_eq!(body["recordingState"], "incomplete");
    assert_eq!(body["recordingReason"], "srt-timeout");
    assert!(recording_samples(&body) > 0);
}

#[tokio::test(flavor = "current_thread")]
async fn worker_panic_and_idle_both_close_scoped_srt_without_another_media_packet() {
    use crate::srt_own::app_key_tests::{Encoder, key, origin};
    use sapflow_srt::crypto::KeySize::Aes256;
    let scratch = Scratch::new();
    let manager = scratch.open(true).await;
    prepare(&manager).await;
    let (mut app, _callbacks) = fresh_media_app(&manager);
    let config = &mut Arc::get_mut(&mut app).expect("unshared app fixture").config;
    config.control = Some(scratch.config());
    config.recordings = Some(scratch.0.join("recordings"));
    config.record_min_free = 0;
    config.max_publishers = 1;
    let (addr, server) = origin(&app);
    let stream_id = format!("publish:live/{EVENT}:{SID}:{PASSWORD}");
    let (fire, trigger) = tokio::sync::oneshot::channel();
    crate::srt_own::PANIC_WORKER.set(Some(trigger));
    let mut fault = Some(fire);

    // Pump only keepalives. No Data event or peer shutdown can rescue a
    // missed worker exit. Reconnecting also proves the sole slot was freed.
    for epoch in 1..=2 {
        let mut live =
            Encoder::call_as(addr, &stream_id, Some(key(TRANSPORT_SECRET, Aes256))).await;
        assert!(live.connected, "{:?}", live.closed);
        assert_eq!(
            manager.status(SID).await.expect("active").protocol,
            "active"
        );
        if let Some(fire) = fault.take() {
            live.pump(Duration::from_millis(1100)).await;
            fire.send(()).expect("armed worker");
            live.pump(Duration::from_secs(1)).await;
        } else {
            live.pump(crate::srt::IDLE + Duration::from_secs(1)).await;
        }
        assert_eq!(
            live.closed,
            Some(sapflow_srt::CallerCloseReason::PeerClosed)
        );
        let receipt = manager.status(SID).await.expect("stopped");
        assert_eq!(receipt.connection_epoch, epoch);
        assert_eq!((receipt.protocol, receipt.state), ("stopped", "prepared"));
        assert!(app.streams.get(EVENT).is_none());
    }
    server.abort();
    let _ = server.await;
}

/// The real SRT loop in scoped mode, with our encrypting caller. A caller
/// with the session's credentials but a key the strict accept would refuse
/// is refused before anything is reserved: no connection epoch is burnt,
/// nothing is written to the session store, and a stage held for a
/// reconnect is not resumed and keeps its original deadline. Then the right
/// key resumes it, and a live stage is never taken over.
#[tokio::test(flavor = "current_thread")]
async fn a_wrong_key_reserves_nothing_and_leaves_a_held_stage_held() {
    use crate::srt_own::app_key_tests::{Encoder, key, origin};
    use sapflow_srt::RejectCode;
    use sapflow_srt::crypto::KeySize::{Aes128, Aes256};
    let captured = crate::log_capture::Capture::start();
    let scratch = Scratch::new();
    let manager = scratch.open(true).await;
    prepare(&manager).await;
    let (mut app, mut callbacks) = fresh_media_app(&manager);
    let config = &mut Arc::get_mut(&mut app).expect("unshared app fixture").config;
    // As in scoped mode: the listener requires encryption.
    config.control = Some(scratch.config());
    config.recordings = Some(scratch.0.join("recordings"));
    config.record_min_free = 0;
    let (addr, server) = origin(&app);
    let stream_id = format!("publish:live/{EVENT}:{SID}:{PASSWORD}");
    let right = || Some(key(TRANSPORT_SECRET, Aes256));
    let events = |callbacks: &mut tokio::sync::mpsc::Receiver<_>| fresh_events(callbacks);

    let mut live = Encoder::call_as(addr, &stream_id, right()).await;
    assert!(live.connected, "{:?}", live.closed);
    live.send_media().await;
    let mut seen = Vec::new();
    for _ in 0..200 {
        seen.extend(events(&mut callbacks));
        if seen.iter().any(|e| e == "publish") {
            break;
        }
        live.pump(Duration::from_millis(20)).await;
    }
    assert!(seen.iter().any(|e| e == "publish"), "{seen:?}");
    live.stop().await;
    for _ in 0..200 {
        seen.extend(events(&mut callbacks));
        if seen.iter().any(|e| e == "unpublish") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(seen.iter().any(|e| e == "unpublish"), "{seen:?}");

    let store = scratch.0.join("sessions.json");
    let held = || {
        let stream = app.streams.get(EVENT).expect("held stage mapped");
        let session = stream.session();
        (
            session.owner(),
            session.outage_deadline(),
            session.recorder.is_some(),
        )
    };
    let on_disk = || {
        (
            fs::read(&store).expect("store"),
            fs::metadata(&store)
                .and_then(|m| m.modified())
                .expect("mtime"),
        )
    };
    let before = held();
    assert!(
        !before.0.1 && before.1.is_some() && before.2,
        "held, with its recording"
    );
    let epoch = manager.status(SID).await.expect("receipt").connection_epoch;
    let disk = on_disk();
    let connected = captured.text().matches("publisher connected").count();

    // (a) the wrong passphrase, (b) no key material, (c) the session's
    // passphrase at another key length.
    for (crypto, codes) in [
        (
            Some(key("not the session secret!!", Aes256)),
            vec![RejectCode::BADSECRET.0],
        ),
        (None, vec![RejectCode::UNSECURE.0]),
        (
            Some(key(TRANSPORT_SECRET, Aes128)),
            vec![RejectCode::BADSECRET.0],
        ),
    ] {
        let none = crypto.is_none();
        let attacker = Encoder::call_as(addr, &stream_id, crypto).await;
        assert!(!attacker.connected);
        assert!(
            attacker
                .rejected()
                .is_some_and(|code| codes.contains(&code))
                || (none
                    && attacker.closed == Some(sapflow_srt::CallerCloseReason::UnsupportedPeer)),
            "{:?}",
            attacker.closed
        );
        assert_eq!(held(), before);
        assert_eq!(
            manager.status(SID).await.expect("receipt").connection_epoch,
            epoch
        );
        assert!(on_disk() == disk, "the session store was written");
    }
    let after = events(&mut callbacks);
    assert!(after.is_empty(), "{after:?}");
    let logs = captured.text();
    assert_eq!(
        logs.matches("publisher connected").count(),
        connected,
        "{logs}"
    );
    assert!(!logs.contains("resumed=true"), "{logs}");
    assert!(logs.contains("reason=BadSecret"), "{logs}");

    // The right key resumes the held stage, as before.
    let mut back = Encoder::call_as(addr, &stream_id, right()).await;
    assert!(back.connected, "{:?}", back.closed);
    let resumed = held();
    assert_eq!(resumed.0, (before.0.0 + 1, true));
    assert_eq!(
        manager.status(SID).await.expect("receipt").connection_epoch,
        epoch + 1
    );
    assert!(captured.text().contains("resumed=true"));
    // A live scoped stage is never taken over: the right key is refused as
    // already live (409), a wrong one for its key.
    for (crypto, code) in [
        (right(), RejectCode::http(409).0),
        (
            Some(key("not the session secret!!", Aes256)),
            RejectCode::BADSECRET.0,
        ),
    ] {
        let other = Encoder::call_as(addr, &stream_id, crypto).await;
        assert_eq!(other.rejected(), Some(code), "{:?}", other.closed);
        assert_eq!(held().0, resumed.0);
        back.pump(Duration::from_millis(20)).await;
    }
    assert!(back.connected && back.closed.is_none(), "{:?}", back.closed);
    assert_eq!(
        manager.status(SID).await.expect("receipt").connection_epoch,
        epoch + 1
    );
    back.stop().await;
    server.abort();
    let _ = server.await;
}

/// A scoped stage held for a reconnect on the real SRT loop: its encoder
/// published and left, and its conclusion was captured on the way.
struct HeldScoped {
    scratch: Scratch,
    manager: PublishSessions,
    app: Arc<crate::App>,
    addr: std::net::SocketAddr,
    server: tokio::task::JoinHandle<()>,
    /// The encoder that left, its socket still bound at the same address.
    left: crate::srt_own::app_key_tests::Encoder,
    conclusion: Vec<u8>,
    stream_id: String,
}

impl HeldScoped {
    /// The replay guard keeps its admitted tier in `srt-replay` beside the
    /// session store, as scoped mode does by default.
    async fn start() -> Self {
        use crate::srt_own::app_key_tests::{Encoder, key, origin};
        let scratch = Scratch::new();
        let manager = scratch.open(true).await;
        prepare(&manager).await;
        let (mut app, mut callbacks) = fresh_media_app(&manager);
        let config = &mut Arc::get_mut(&mut app).expect("unshared app fixture").config;
        config.control = Some(scratch.config());
        config.recordings = Some(scratch.0.join("recordings"));
        config.record_min_free = 0;
        Self::open_replay_store(&app, &scratch);
        let (addr, server) = origin(&app);
        let stream_id = format!("publish:live/{EVENT}:{SID}:{PASSWORD}");
        let right = Some(key(TRANSPORT_SECRET, sapflow_srt::crypto::KeySize::Aes256));
        let mut live = Encoder::call_as(addr, &stream_id, right).await;
        assert!(live.connected, "{:?}", live.closed);
        live.send_media().await;
        let mut seen = Vec::new();
        for _ in 0..200 {
            seen.extend(fresh_events(&mut callbacks));
            if seen.iter().any(|e| e == "publish") {
                break;
            }
            live.pump(Duration::from_millis(20)).await;
        }
        assert!(seen.iter().any(|e| e == "publish"), "{seen:?}");
        live.stop().await;
        for _ in 0..200 {
            seen.extend(fresh_events(&mut callbacks));
            if seen.iter().any(|e| e == "unpublish") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(seen.iter().any(|e| e == "unpublish"), "{seen:?}");
        let conclusion = live.conclusion.clone().expect("captured");
        Self {
            scratch,
            manager,
            app,
            addr,
            server,
            left: live,
            conclusion,
            stream_id,
        }
    }

    fn open_replay_store(app: &Arc<crate::App>, scratch: &Scratch) {
        let (store, records) =
            crate::srt_replay_store::ReplayStore::open(&scratch.0.join("srt-replay"))
                .expect("replay store");
        *app.srt_replay.lock().expect("guard") =
            crate::srt_replay::ReplayGuard::with_store(store, records);
    }

    /// Who owns the stage, its outage deadline and whether it records.
    fn held(&self) -> ((u64, bool), Option<std::time::Instant>, bool) {
        let stream = self.app.streams.get(EVENT).expect("held stage mapped");
        let session = stream.session();
        (
            session.owner(),
            session.outage_deadline(),
            session.recorder.is_some(),
        )
    }

    async fn epoch(&self) -> u64 {
        self.manager
            .status(SID)
            .await
            .expect("receipt")
            .connection_epoch
    }

    /// Both stores' bytes and modification times.
    fn on_disk(&self) -> Vec<(Vec<u8>, std::time::SystemTime)> {
        ["sessions.json", "srt-replay"]
            .iter()
            .map(|name| {
                let path = self.scratch.0.join(name);
                (
                    fs::read(&path).expect("store"),
                    fs::metadata(&path)
                        .and_then(|m| m.modified())
                        .expect("mtime"),
                )
            })
            .collect()
    }

    /// Nothing moved: the hold, the epoch and both stores.
    async fn unchanged_since(
        &self,
        held: ((u64, bool), Option<std::time::Instant>, bool),
        epoch: u64,
        disk: &[(Vec<u8>, std::time::SystemTime)],
        what: &str,
    ) {
        assert_eq!(self.held(), held, "{what}: the hold");
        assert_eq!(self.epoch().await, epoch, "{what}: the epoch");
        assert!(self.on_disk() == disk, "{what}: a store was written");
    }

    /// The encoder's genuine reconnect, with fresh key material, resumes.
    async fn genuine_reconnect_resumes(
        &self,
        held: ((u64, bool), Option<std::time::Instant>, bool),
        epoch: u64,
    ) {
        use crate::srt_own::app_key_tests::{Encoder, key};
        let right = Some(key(TRANSPORT_SECRET, sapflow_srt::crypto::KeySize::Aes256));
        let mut back = Encoder::call_as(self.addr, &self.stream_id, right).await;
        assert!(back.connected, "{:?}", back.closed);
        assert_eq!(self.held().0, (held.0.0 + 1, true), "resumed");
        assert_eq!(self.epoch().await, epoch + 1);
        back.stop().await;
    }
}

/// A captured scoped conclusion replayed within its grant against the stage
/// it published, now held for a reconnect: its key passes, and resuming
/// would let the recorded media decrypt onto the stage. Refused before
/// anything is reserved, from another address and from the encoder's own
/// address with another socket id or (its connection over) the same one: no
/// epoch, no store write, no resume, and the throttle is not charged.
#[tokio::test(flavor = "current_thread")]
async fn a_replayed_scoped_conclusion_never_resumes_a_held_stage() {
    use crate::srt_own::app_key_tests::{Answered, replay, uncharged};
    use sapflow_srt::RejectCode;
    let captured = crate::log_capture::Capture::start();
    let stage = HeldScoped::start().await;
    let (held, epoch, disk) = (stage.held(), stage.epoch().await, stage.on_disk());
    assert!(!held.0.1 && held.1.is_some() && held.2, "held, recording");
    let elsewhere = tokio::net::UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("bind");
    for (own_address, caller_socket, what) in [
        (false, None, "another address, the same caller socket"),
        (
            false,
            Some(0x0123_4567),
            "another address and caller socket",
        ),
        (
            true,
            Some(0x0765_4321),
            "the encoder's address, another socket",
        ),
        (
            true,
            None,
            "the encoder's own address and socket, its connection over",
        ),
    ] {
        let (from, induct) = if own_address {
            (&stage.left.socket, false)
        } else {
            (&elsewhere, true)
        };
        let answered = replay(from, stage.addr, &stage.conclusion, caller_socket, induct).await;
        assert_eq!(
            answered,
            Answered::Rejected(RejectCode::BADSECRET.0),
            "{what}"
        );
        stage.unchanged_since(held, epoch, &disk, what).await;
    }
    let logs = captured.text();
    assert!(!logs.contains("resumed=true"), "{logs}");
    stage.genuine_reconnect_resumes(held, epoch).await;
    assert!(
        uncharged(&stage.app, "127.0.0.1"),
        "replays were not charged"
    );
    stage.server.abort();
}

/// The encoder's attempt is refused before its key is checked (throttled,
/// as when someone behind its address used up the allowance): its key
/// material was never admitted, but it was owned from the moment it
/// connected, so a copy from elsewhere within the grant is refused too.
#[tokio::test(flavor = "current_thread")]
async fn a_throttled_scoped_attempt_leaves_its_key_material_owned() {
    use crate::srt_own::app_key_tests::{Answered, Encoder, key, replay};
    use sapflow_srt::RejectCode;
    let stage = HeldScoped::start().await;
    let (held, epoch) = (stage.held(), stage.epoch().await);
    {
        let mut throttle = stage.app.auth_throttle.lock().expect("throttle");
        for _ in 0..10 {
            throttle.failed("127.0.0.1".parse().expect("ip"), std::time::Instant::now());
        }
    }
    let right = Some(key(TRANSPORT_SECRET, sapflow_srt::crypto::KeySize::Aes256));
    let throttled = Encoder::call_as(stage.addr, &stage.stream_id, right).await;
    assert_eq!(throttled.rejected(), Some(RejectCode::http(402).0));
    let copy = throttled.conclusion.clone().expect("captured");
    // The window passes.
    *stage.app.auth_throttle.lock().expect("throttle") =
        sapflow_core::limits::AuthThrottle::new(10, Duration::from_secs(60));
    let elsewhere = tokio::net::UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let answered = replay(&elsewhere, stage.addr, &copy, None, true).await;
    assert_eq!(answered, Answered::Rejected(RejectCode::BADSECRET.0));
    assert_eq!(stage.held(), held);
    assert_eq!(stage.epoch().await, epoch);
    stage.genuine_reconnect_resumes(held, epoch).await;
    stage.server.abort();
}

/// The SRT loop restarts and its replay guard is read back from the store
/// (no owners, no connections): the captured conclusion of the connection
/// that published is still refused, so its recorded media cannot be sent to
/// the held stage again.
#[tokio::test(flavor = "current_thread")]
async fn a_scoped_replay_after_a_restart_is_refused_from_the_store() {
    use crate::srt_own::app_key_tests::{Answered, origin, replay};
    use sapflow_srt::RejectCode;
    let mut stage = HeldScoped::start().await;
    let (held, epoch) = (stage.held(), stage.epoch().await);
    stage.server.abort();
    let _ = (&mut stage.server).await;
    // Only what the store holds survives.
    *stage.app.srt_replay.lock().expect("guard") = Default::default();
    HeldScoped::open_replay_store(&stage.app, &stage.scratch);
    let (addr, server) = origin(&stage.app);
    stage.addr = addr;
    stage.server = server;
    let elsewhere = tokio::net::UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let answered = replay(&elsewhere, addr, &stage.conclusion, Some(0x0abc_def0), true).await;
    assert_eq!(answered, Answered::Rejected(RejectCode::BADSECRET.0));
    assert_eq!(stage.held(), held);
    assert_eq!(stage.epoch().await, epoch);
    stage.genuine_reconnect_resumes(held, epoch).await;
    stage.server.abort();
}

/// A genuine reconnect whose key material the replay store cannot keep is
/// refused before anything is reserved: a restart could forget it, and a
/// recorded copy of the connection could then be replayed. The hold, the
/// epoch and the session store stay as they were; once the store can be
/// written, the next attempt resumes the stage.
#[tokio::test(flavor = "current_thread")]
async fn a_scoped_caller_is_refused_when_the_replay_store_cannot_be_written() {
    use crate::srt_own::app_key_tests::{Encoder, key};
    use sapflow_srt::RejectCode;
    let stage = HeldScoped::start().await;
    let (held, epoch) = (stage.held(), stage.epoch().await);
    let sessions = || fs::read(stage.scratch.0.join("sessions.json")).expect("store");
    let before = sessions();
    let store = stage
        .app
        .srt_replay
        .lock()
        .expect("guard")
        .store()
        .expect("replay store");
    store.lock().expect("store").fail_before_rename = true;
    let right = Some(key(TRANSPORT_SECRET, sapflow_srt::crypto::KeySize::Aes256));
    let refused = Encoder::call_as(stage.addr, &stage.stream_id, right).await;
    assert_eq!(refused.rejected(), Some(RejectCode::http(503).0));
    assert_eq!(stage.held(), held);
    assert_eq!(stage.epoch().await, epoch);
    assert!(sessions() == before, "the session store was written");
    store.lock().expect("store").fail_before_rename = false;
    stage.genuine_reconnect_resumes(held, epoch).await;
    stage.server.abort();
}

/// A replay store write that hangs (a stuck disk) refuses the caller once
/// the wait is up, reserves nothing, and frees the operation lock, so the
/// control plane and other admissions are not stalled behind it.
#[tokio::test(flavor = "current_thread")]
async fn a_hung_replay_store_write_refuses_and_frees_the_operation_lock() {
    use crate::srt_own::app_key_tests::{Encoder, key};
    use sapflow_srt::RejectCode;
    let stage = HeldScoped::start().await;
    let (held, epoch) = (stage.held(), stage.epoch().await);
    let store = stage
        .app
        .srt_replay
        .lock()
        .expect("guard")
        .store()
        .expect("replay store");
    store.lock().expect("store").stall = Duration::from_secs(6);
    let started = std::time::Instant::now();
    let right = Some(key(TRANSPORT_SECRET, sapflow_srt::crypto::KeySize::Aes256));
    let refused = Encoder::call_as(stage.addr, &stage.stream_id, right).await;
    assert_eq!(refused.rejected(), Some(RejectCode::http(503).0));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    // The operation lock is free while the write is still stuck.
    let status = tokio::time::timeout(Duration::from_secs(1), stage.manager.status(SID))
        .await
        .expect("the operation lock was held")
        .expect("receipt");
    assert_eq!(status.connection_epoch, epoch);
    assert_eq!(stage.held(), held);
    stage.server.abort();
}
