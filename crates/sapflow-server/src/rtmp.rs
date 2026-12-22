//! RTMP ingest (OBS's default, Larix's too). Publish only: no playback.
//!
//! The handshake and chunk protocol are ours (`sapflow_rtmp`,
//! sans-IO); this is the socket loop and the policy. Credentials ride in
//! the stream key's query (`<eventId>?user=..&pass=..`) and are checked
//! when the encoder asks to publish, before any media is accepted: against
//! the configured publisher, or by asking the app
//! (`SAPFLOW_PUBLISH_AUTH_URL`) while this connection waits.
//!
//! A second listener (`SAPFLOW_RTMP_PROXY_ADDR`) sits behind a TLS front for
//! RTMPS. Each connection on it must come from the trusted front, checked
//! before a byte is read, and start with a PROXY protocol v2 header, parsed
//! with `sapflow_core::proxy_protocol`. The header's source is the
//! publisher's address for the failed-attempt throttle and the app's publish
//! check. Without it every RTMPS publisher would share the front's address,
//! and one encoder retrying a wrong key could throttle them all.
//! The plain listener never reads a header, since a header can only be
//! believed from a configured front.

use std::hash::{BuildHasher, RandomState};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use sapflow_core::PublishRequest;
use sapflow_core::proxy_protocol::{self, Command, Parsed};
use sapflow_rtmp::{Connection, Event};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::Instant;

use crate::App;
use crate::publish::{Publication, Refusal};
use crate::recorder::IncompleteReason;
use crate::srt::IDLE;
use crate::stream::{Source, SourceKind};

/// Unauthenticated connections get this long, in total, to finish the
/// handshake and ask to publish.
const SETUP: Duration = Duration::from_secs(10);

/// One shared window for all stop replies. A peer that keeps sending
/// cannot hold recording or callback shutdown open past this window.
pub(crate) const STOP_WINDOW: Duration = Duration::from_millis(350);
const STOP_IO: Duration = Duration::from_millis(250);
const STOP_DRAIN_BYTES: u64 = 1024 * 1024;

/// How a listener learns the publisher's address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Front {
    /// The TCP peer is the publisher (`SAPFLOW_RTMP_ADDR`).
    Direct,
    /// Every connection comes from this front and starts with a PROXY
    /// protocol v2 header naming the publisher (`SAPFLOW_RTMP_PROXY_ADDR`).
    Proxied(IpAddr),
}

/// Listens on `addr`. `active` counts unfinished connections, and is shared
/// by the plain and proxied listeners so that together they keep one cap.
pub async fn listen(
    app: Arc<App>,
    addr: SocketAddr,
    front: Front,
    active: Arc<AtomicUsize>,
) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    match front {
        Front::Direct => tracing::info!(%addr, "RTMP listening"),
        Front::Proxied(trusted) => {
            tracing::info!(%addr, %trusted, "RTMP listening behind a PROXY protocol v2 front");
        }
    }
    serve(app, listener, front, active).await
}

async fn serve(
    app: Arc<App>,
    listener: impl crate::accept::Accept,
    front: Front,
    active: Arc<AtomicUsize>,
) -> std::io::Result<()> {
    let mut warnings = crate::accept::Warnings::default();
    loop {
        let (mut sock, peer) = crate::accept::next(&listener, "RTMP", &mut warnings).await;
        // Connections, not publishers: a flood of idle sockets is bounded
        // by SETUP and this cap.
        if active.load(Ordering::Relaxed) >= app.config.max_publishers * 4 {
            drop(sock);
            continue;
        }
        let app = app.clone();
        let slot = Slot::take(&active);
        tokio::spawn(async move {
            // Held until the task ends, even if it panics.
            let _slot = slot;
            // The header, the handshake and the publish request share it.
            let setup_until = Instant::now() + SETUP;
            let result = match front {
                Front::Direct => {
                    connection(&app, sock, peer.ip().to_canonical(), &[], setup_until).await
                }
                Front::Proxied(trusted) => {
                    match proxy_header(&mut sock, peer, trusted, setup_until).await {
                        Ok((from, rest)) => connection(&app, sock, from, &rest, setup_until).await,
                        Err(e) => Err(e),
                    }
                }
            };
            match result {
                Ok(()) => {}
                // The front's address, not a publisher's: logged so that a
                // wrong SAPFLOW_RTMP_TRUSTED_PROXY says what the peer was.
                Err(e @ End::Proxy(proxy_protocol::Error::UntrustedPeer)) => {
                    tracing::info!(error = %e, %peer, "RTMP connection ended");
                }
                Err(e) => tracing::info!(error = %e, "RTMP connection ended"),
            }
        });
    }
}

/// Reads the PROXY protocol v2 header that starts a connection on the
/// proxied listener, by `deadline`. Returns the publisher's address, with an
/// IPv4-mapped address as IPv4, and the bytes read past the header, which
/// are the start of the RTMP handshake. A peer other than `trusted` is
/// refused before a byte is read. LOCAL, the front's own connection such as
/// a health check, is refused once its header is in: there is no publisher
/// behind it, and taking the front as one would put its checks under the
/// throttle. Nothing here holds more than a header (at most
/// `proxy_protocol::MAX_HEADER_LEN` bytes) and one read past it.
async fn proxy_header(
    sock: &mut TcpStream,
    peer: SocketAddr,
    trusted: IpAddr,
    deadline: Instant,
) -> Result<(IpAddr, Vec<u8>), End> {
    if !proxy_protocol::is_trusted_proxy(peer.ip(), trusted) {
        return Err(End::Proxy(proxy_protocol::Error::UntrustedPeer));
    }
    let mut buf = Vec::with_capacity(proxy_protocol::MAX_HEADER_LEN);
    let mut chunk = [0u8; 1024];
    loop {
        match proxy_protocol::parse(&buf) {
            Ok(Parsed::Complete { header, consumed }) => {
                return match header.command() {
                    Command::Proxy { .. } => Ok((
                        header.client_address(peer).ip(),
                        buf.get(consumed..).unwrap_or_default().to_vec(),
                    )),
                    // LOCAL, and any command a later parser adds: no
                    // publisher behind it that we know how to name.
                    _ => Err(End::ProxyLocal),
                };
            }
            Ok(_) => {}
            Err(e) => return Err(End::Proxy(e)),
        }
        let n = read_some(sock, &mut chunk, deadline).await?;
        buf.extend_from_slice(chunk.get(..n).unwrap_or_default());
    }
}

/// One counted connection; released on drop, so a panicking task frees it.
struct Slot(Arc<AtomicUsize>);

impl Slot {
    fn take(active: &Arc<AtomicUsize>) -> Self {
        active.fetch_add(1, Ordering::Relaxed);
        Self(active.clone())
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Debug)]
enum End {
    Io(std::io::Error),
    Protocol(String),
    Idle,
    /// A refused PROXY header, or a peer that is not the trusted front.
    Proxy(proxy_protocol::Error),
    /// A PROXY LOCAL header: the front's own connection, with no publisher.
    ProxyLocal,
}

impl std::fmt::Display for End {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Protocol(e) => write!(f, "protocol: {e}"),
            Self::Idle => f.write_str("idle"),
            Self::Proxy(e) => write!(f, "PROXY protocol: {e}"),
            Self::ProxyLocal => f.write_str("PROXY LOCAL: the front's own connection"),
        }
    }
}

impl From<std::io::Error> for End {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

async fn read_some(sock: &mut TcpStream, buf: &mut [u8], deadline: Instant) -> Result<usize, End> {
    match tokio::time::timeout_at(deadline, sock.read(buf)).await {
        Ok(Ok(0)) => Err(End::Io(std::io::ErrorKind::UnexpectedEof.into())),
        Ok(Ok(n)) => Ok(n),
        Ok(Err(e)) => Err(End::Io(e)),
        Err(_) => Err(End::Idle),
    }
}

/// One RTMP connection from `from`. `initial` is what came before the
/// first read, after a PROXY header in the same segment; the handshake and
/// the publish request must finish by `setup_until`.
async fn connection(
    app: &Arc<App>,
    mut sock: TcpStream,
    from: IpAddr,
    initial: &[u8],
    setup_until: Instant,
) -> Result<(), End> {
    let _ = sock.set_nodelay(true);
    let mut buf = vec![0u8; 64 * 1024];
    // S1 and S2's filler: unpredictable is nice, not needed.
    let mut rtmp = Connection::new(RandomState::new().hash_one(from))
        .with_h264_aac_only(app.config.h264_aac_only);
    if !initial.is_empty() {
        rtmp.feed(initial)
            .map_err(|e| End::Protocol(e.to_string()))?;
    }
    let mut conn = Conn {
        app,
        from,
        publication: None,
    };
    let mut protocol_failed = false;
    let mut write_failed = false;
    let mut stop = None;
    let mut client_finished = false;
    let result = loop {
        let mut finished = false;
        let mut failed = None;
        loop {
            match rtmp.poll() {
                Ok(Some(ev)) => {
                    // Subscribe before admission. A stop between the claim
                    // and the first socket read must still wake this owner.
                    if matches!(ev, Event::Publish { .. }) {
                        stop = Some(app.streams.rtmp_stop());
                    }
                    client_finished |= matches!(ev, Event::Finished);
                    match conn.event(&mut rtmp, ev).await {
                        Ok(false) => {}
                        Ok(true) => {
                            finished = true;
                            break;
                        }
                        Err(e) => {
                            failed = Some(e);
                            break;
                        }
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    failed = Some(End::Protocol(e.to_string()));
                    break;
                }
            }
        }
        // A failed reply write must not hide an earlier parser rejection.
        protocol_failed |= matches!(failed, Some(End::Protocol(_)));
        // Replies first (a refusal is sent before closing).
        let out = rtmp.take_output();
        if !out.is_empty()
            && let Err(e) = sock.write_all(&out).await
        {
            write_failed = true;
            break Err(End::Io(e));
        }
        if let Some(e) = failed {
            break Err(e);
        }
        if finished {
            break Ok(());
        }
        let deadline = if conn.publication.is_some() {
            Instant::now() + IDLE
        } else {
            setup_until
        };
        let read = read_some(&mut sock, &mut buf, deadline);
        let received = if let Some(stop) = &mut stop {
            tokio::select! {
                biased;
                _ = stop.changed() => break Ok(()),
                received = read => received,
            }
        } else {
            read.await
        };
        match received {
            Ok(n) => {
                if let Some(p) = &mut conn.publication
                    && let Err(e) = p.received(n)
                {
                    break Err(End::Protocol(e.to_string()));
                }
                if let Err(e) = rtmp.feed(&buf[..n]) {
                    break Err(End::Protocol(e.to_string()));
                }
            }
            Err(e) => break Err(e),
        }
    };
    if let Some(p) = conn.publication.take() {
        // The strict wire parser can reject media or metadata before a push
        // reaches ingest. Its already accepted recording prefix is incomplete.
        if protocol_failed || matches!(result, Err(End::Protocol(_))) {
            p.loss_notice().mark_incomplete(IncompleteReason::Protocol);
        } else if result.is_err() || rtmp.unfinished_input() {
            // An idle peer or a FIN at a tag boundary still lacks a close.
            // Preserve every complete message, but never label a truncated
            // prefix as complete, including when this path resumes in grace.
            p.loss_notice()
                .mark_incomplete(IncompleteReason::EndOfInput);
        } else if client_finished {
            p.loss_notice().mark_clean_close();
        }
        let complete =
            client_finished && result.is_ok() && !protocol_failed && !rtmp.unfinished_input();
        if let Some((epoch, units)) = p.end_rtmp(complete)
            && !write_failed
        {
            // Only the matching session state may write a reply. A
            // server stop and a publisher close can race one another.
            if complete {
                rtmp.confirm_publish_close(epoch, units);
            }
            rtmp.stop_publish_with_progress(epoch, units);
            let reply = rtmp.take_output();
            if !reply.is_empty() {
                let _ = tokio::time::timeout(STOP_IO, send_stop(&mut sock, &reply, &mut buf)).await;
            }
        }
    }
    result
}

/// A close with unread TCP input can reset the connection before the
/// publisher reads its receipt. Send FIN first, then discard a bounded
/// amount of in-flight data while waiting for the peer's close. None of
/// these bytes re-enter the parser or advance the reported count.
async fn send_stop(sock: &mut TcpStream, reply: &[u8], buf: &mut [u8]) -> std::io::Result<()> {
    sock.write_all(reply).await?;
    sock.flush().await?;
    sock.shutdown().await?;
    let mut tail = sock.take(STOP_DRAIN_BYTES);
    while tail.read(buf).await? != 0 {}
    Ok(())
}

struct Conn<'a> {
    app: &'a Arc<App>,
    from: IpAddr,
    publication: Option<Publication>,
}

impl Conn<'_> {
    /// Handles one session event; returns whether the connection is done
    /// (the publisher finished, or was refused).
    /// A publish request may wait on the app (`SAPFLOW_PUBLISH_AUTH_URL`),
    /// bounded by its own timeout; nothing else here awaits.
    async fn event(&mut self, rtmp: &mut Connection, ev: Event) -> Result<bool, End> {
        match ev {
            Event::Publish { app, key } => {
                let begun = match PublishRequest::parse_rtmp(&app, &key) {
                    Err(e) => Err(Refusal::Request(e)),
                    Ok(req) => {
                        Publication::begin_authorised(self.app, &req, SourceKind::Flv, self.from)
                            .await
                    }
                };
                match begun {
                    Ok(mut p) => {
                        if let Some((epoch, units)) = p.advertise_rtmp() {
                            rtmp.accept_publish_with_receipts(epoch, units);
                        } else {
                            rtmp.accept_publish();
                        }
                        self.publication = Some(p);
                        Ok(false)
                    }
                    Err(r) => {
                        self.app.log_refusal("rtmp", &r);
                        let (code, text) = match r {
                            Refusal::AlreadyLive => ("NetStream.Publish.BadName", "already live"),
                            Refusal::PublisherLimit => {
                                ("NetStream.Publish.Denied", "publisher limit")
                            }
                            Refusal::PresentationLimit => {
                                ("NetStream.Publish.Denied", "presentation limit")
                            }
                            Refusal::MemoryLimit => {
                                ("NetStream.Publish.Denied", "media memory limit")
                            }
                            Refusal::Stopping => ("NetStream.Publish.Denied", "server stopping"),
                            _ => ("NetStream.Publish.Denied", "refused"),
                        };
                        // Send the refusal, then close.
                        rtmp.refuse_publish(code, text);
                        Ok(true)
                    }
                }
            }
            Event::Metadata { audio } => {
                if let Some(p) = &mut self.publication {
                    let _ = p.push(|src, _| {
                        if let Source::Flv(f) = src {
                            f.expect_audio(audio);
                        }
                        Ok(Default::default())
                    });
                }
                Ok(false)
            }
            Event::Tracks { tracks } => {
                if let Some(p) = &mut self.publication {
                    p.push(|src, now| match src {
                        Source::Flv(f) => f.declare_tracks(tracks, now),
                        Source::Ts(_) | Source::Es(_) => Ok(Default::default()),
                    })
                    .map_err(|e| End::Protocol(e.to_string()))?;
                }
                Ok(false)
            }
            Event::Video { timestamp, data } => {
                let Some(p) = &mut self.publication else {
                    return Ok(false);
                };
                p.push(|src, now| match src {
                    Source::Flv(f) => f.video_owned(timestamp, data, now),
                    Source::Ts(_) | Source::Es(_) => Ok(Default::default()),
                })
                .map_err(|e| End::Protocol(e.to_string()))?;
                Ok(false)
            }
            Event::Audio { timestamp, data } => {
                if let Some(p) = &mut self.publication {
                    p.push_rtmp_audio(timestamp, &data)
                        .map_err(|e| End::Protocol(e.to_string()))?;
                }
                Ok(false)
            }
            Event::Finished => Ok(true),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sapflow_hls::TrackSet;
    use sapflow_rtmp::amf0::{self, Value};
    use sapflow_rtmp::chunk::ChunkWriter;
    use sapflow_rtmp::client::{Publisher, PublisherConfig, PublisherState};

    // The AMF string fits entirely in one announced 4096-byte chunk.
    // Session tests decode the full command and check its status fields.
    fn progress(wire: &[u8]) -> Option<([u8; 16], u64)> {
        receipt(wire, b"Started publishing. SF1:")
    }

    fn receipt(wire: &[u8], prefix: &[u8]) -> Option<([u8; 16], u64)> {
        let pos = wire.windows(prefix.len()).position(|w| w == prefix)?;
        assert_eq!(wire[pos - 3], 2); // AMF0 short string
        let len = usize::from(u16::from_be_bytes([wire[pos - 2], wire[pos - 1]]));
        let body = std::str::from_utf8(&wire[pos + prefix.len()..pos + len]).expect("ASCII");
        let (epoch, count) = body.split_once(':').expect("epoch and count");
        assert_eq!(epoch.len(), 32);
        let epoch = u128::from_str_radix(epoch, 16).expect("hex epoch");
        let count = count.parse::<u64>().expect("decimal count");
        assert_eq!(body, format!("{epoch:032x}:{count}"));
        Some((epoch.to_be_bytes(), count))
    }

    async fn open_publisher(
        app: Arc<App>,
        tracks: TrackSet,
    ) -> (
        TcpStream,
        Publisher,
        tokio::task::JoinHandle<Result<(), End>>,
        ([u8; 16], u64),
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("owned loopback listener");
        let address = listener.local_addr().expect("owned address");
        let mut socket = TcpStream::connect(address).await.expect("connect fixture");
        let (server, peer) = listener.accept().await.expect("accept fixture");
        drop(listener);
        let server = tokio::spawn(async move {
            connection(&app, server, peer.ip(), &[], Instant::now() + SETUP).await
        });
        let mut publisher = Publisher::new(
            PublisherConfig::new(
                "live".into(),
                "event-a".into(),
                "rtmp://localhost/live".into(),
            ),
            1,
            0,
        )
        .expect("bounded publisher");
        publisher.declare_tracks(tracks).expect("explicit topology");
        let started = Instant::now();
        let mut bytes = [0; 16 * 1024];
        let mut wire = Vec::new();
        while publisher.state() != PublisherState::Publishing {
            socket
                .write_all(&publisher.take_output())
                .await
                .expect("setup write");
            let count = tokio::time::timeout(Duration::from_secs(3), socket.read(&mut bytes))
                .await
                .expect("bounded setup read")
                .expect("setup read");
            assert!(count > 0);
            wire.extend_from_slice(&bytes[..count]);
            publisher
                .feed(&bytes[..count], started.elapsed().as_millis() as u64)
                .expect("actual production handshake");
        }
        (
            socket,
            publisher,
            server,
            progress(&wire).expect("admitted publisher"),
        )
    }

    async fn stop_reply(mut socket: TcpStream) -> Vec<u8> {
        let mut wire = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(2),
            (&mut socket).take(4096).read_to_end(&mut wire),
        )
        .await
        .expect("bounded stop")
        .expect("server FIN, no reset");
        assert!(wire.len() < 4096);
        wire
    }

    #[tokio::test]
    async fn server_stop_seals_the_final_aac_part_and_wakes_an_idle_tcp_publisher() {
        let mut fixture = crate::publish::loss_tests::Fixture::new();
        let app = fixture.app.clone();
        let started = Instant::now();
        let (mut socket, mut publisher, server, (epoch, initial)) =
            open_publisher(app.clone(), TrackSet::AudioOnly).await;
        assert_eq!(initial, 0);
        publisher.send_aac_config(&[0x11, 0x90]).expect("ASC");
        const UNITS: u32 = 101;
        for frame in 0..UNITS {
            publisher
                .send_aac(frame * 1024 / 48, &[0x5a; 64])
                .expect("AAC");
        }
        // A pong is a barrier after every complete AAC message, even if
        // the final partial tag reaches the parser in a later TCP read.
        let mut wire = publisher.take_output();
        ChunkWriter::default().write(&mut wire, 2, 4, 0, 0, &[0, 6, 1, 2, 3, 4]);
        publisher
            .send_aac(UNITS * 1024 / 48, &[0x5b; 64])
            .expect("tail");
        let tail = publisher.take_output();
        wire.extend_from_slice(&tail[..tail.len() - 1]);
        socket.write_all(&wire).await.expect("media and ping");
        let mut pong = [0; 18];
        tokio::time::timeout(Duration::from_secs(2), socket.read_exact(&mut pong))
            .await
            .expect("bounded pong")
            .expect("pong");
        assert_eq!(&pong[12..], &[0, 7, 1, 2, 3, 4]);

        let stream = app.streams.get("event-a").expect("live publisher");
        let generation = stream.session().owner().0;
        let (_, sealed) = stream
            .session()
            .rtmp_progress(generation)
            .expect("live receipt");
        assert!(
            sealed > 0 && sealed < u64::from(UNITS),
            "open tail at {sealed}"
        );
        let (outcome, body, reply) = tokio::join!(
            crate::shutdown::stop(&app, &[], Duration::from_secs(2)),
            fixture.completion("incomplete"),
            stop_reply(socket),
        );
        assert_eq!(outcome.ended.live, 1);
        assert!(outcome.in_time);
        assert_eq!(body["recordingReason"], "server-stopped");
        assert_eq!(
            crate::publish::terminal_tests::recording_samples(&body),
            UNITS as usize
        );
        assert_eq!(
            receipt(&reply, b"Stopped publishing. SF1:"),
            Some((epoch, u64::from(UNITS)))
        );
        let now = started.elapsed().as_millis() as u64;
        for bytes in reply.chunks(3) {
            publisher.feed(bytes, now).expect("native publisher stop");
        }
        assert_eq!(publisher.state(), PublisherState::Closed);
        assert_eq!(publisher.next_deadline_ms(), None);
        assert!(publisher.take_output().is_empty());
        server.await.expect("RTMP task").expect("server stop");
    }

    #[tokio::test]
    async fn server_stop_does_not_send_a_receipt_to_superseded_or_revoked_sockets() {
        for revoke in [false, true] {
            let mut fixture = crate::publish::loss_tests::Fixture::new();
            Arc::get_mut(&mut fixture.app)
                .expect("only owner")
                .config
                .recordings = None;
            let app = fixture.app.clone();
            let (old, _, first, _) = open_publisher(app.clone(), TrackSet::AudioOnly).await;
            let (current, _, second, progress) =
                open_publisher(app.clone(), TrackSet::AudioOnly).await;
            if revoke {
                let stream = app.streams.get("event-a").expect("live");
                let generation = stream.session().owner().0;
                assert!(app.streams.revoke(&stream, generation));
            }
            let (outcome, stale, latest) = tokio::join!(
                crate::shutdown::stop(&app, &[], Duration::from_secs(2)),
                stop_reply(old),
                stop_reply(current),
            );
            assert_eq!(outcome.ended.live, 1);
            assert!(stale.is_empty(), "old socket");
            assert_eq!(
                receipt(&latest, b"Stopped publishing. SF1:"),
                (!revoke).then_some(progress)
            );
            first.await.expect("stale task").expect("server stop");
            second.await.expect("current task").expect("server stop");
        }
    }

    #[tokio::test]
    async fn stop_before_the_publish_reply_preserves_both_ends_of_the_negotiation() {
        let mut fixture = crate::publish::loss_tests::Fixture::new();
        Arc::get_mut(&mut fixture.app)
            .expect("only owner")
            .config
            .recordings = None;
        let mut publisher = fixture.begin_kind(SourceKind::Flv);
        let receipt = publisher.rtmp_progress().expect("owner");
        assert_eq!(fixture.app.streams.stop_all().live, 1);
        assert_eq!(publisher.rtmp_progress(), None, "no live owner");
        assert_eq!(publisher.advertise_rtmp(), Some(receipt));
        assert!(publisher.push_rtmp_audio(0, &[0xaf, 1, 8]).is_err());
        assert_eq!(publisher.end_rtmp(false), Some(receipt));
    }

    #[tokio::test]
    async fn stop_without_negotiating_sf1_does_not_send_an_epoch() {
        let mut fixture = crate::publish::loss_tests::Fixture::new();
        Arc::get_mut(&mut fixture.app)
            .expect("only owner")
            .config
            .recordings = None;
        let publisher = fixture.begin_kind(SourceKind::Flv);
        assert!(publisher.rtmp_progress().is_some());
        assert_eq!(fixture.app.streams.stop_all().live, 1);
        assert_eq!(publisher.end_rtmp(false), None);
    }

    #[tokio::test]
    async fn publisher_close_receipt_matches_the_complete_tail_even_without_grace() {
        let mut fixture = crate::publish::loss_tests::Fixture::new();
        let (mut socket, mut publisher, server, (epoch, initial)) =
            open_publisher(fixture.app.clone(), TrackSet::AudioOnly).await;
        assert_eq!(initial, 0);
        publisher.send_aac_config(&[0x11, 0x88]).expect("ASC");
        for frame in 0..121 {
            publisher
                .send_aac(frame * 1024 / 48, &[0x5a; 64])
                .expect("AAC");
        }
        publisher.finish().expect("finish");
        socket
            .write_all(&publisher.take_output())
            .await
            .expect("write");
        let reply = stop_reply(socket).await;
        server.await.expect("task").expect("clean exit");
        assert_eq!(
            receipt(&reply, b"Stopped publishing. SF1:"),
            Some((epoch, 121))
        );
        let body = fixture.completion("finalised").await;
        assert_eq!(
            crate::publish::terminal_tests::recording_samples(&body),
            121
        );
    }

    #[tokio::test]
    async fn protocol_rejection_after_accepted_audio_preserves_an_incomplete_prefix() {
        for ending in [
            "finished",
            "partial-topology",
            "forbidden-video",
            "cut-boundary",
            "cut-chunk",
            "cut-message",
            "cut-interleaved",
        ] {
            let mut fixture = crate::publish::loss_tests::Fixture::new();
            let (mut socket, mut publisher, server, (_, units)) =
                open_publisher(fixture.app.clone(), TrackSet::AudioOnly).await;
            assert_eq!(units, 0);
            publisher
                .send_aac_config(&[0x11, 0x88])
                .expect("48 kHz mono ASC");
            for frame in 0..120u32 {
                // Original placeholders check recording status, not AAC decode.
                publisher
                    .send_aac(
                        (u64::from(frame) * 1024 * 1000 / 48_000) as u32,
                        &[0x5a; 64],
                    )
                    .expect("bounded AAC frame");
            }
            socket
                .write_all(&publisher.take_output())
                .await
                .expect("accepted audio write");
            match ending {
                "finished" => {
                    publisher.finish().expect("normal finish");
                    socket
                        .write_all(&publisher.take_output())
                        .await
                        .expect("finish write");
                }
                "cut-boundary" => socket.shutdown().await.expect("FIN"),
                "cut-chunk" | "cut-message" | "cut-interleaved" => {
                    // A partial chunk leaves unread bytes. A whole first
                    // chunk of a longer message leaves only reassembly state.
                    let size = if ending == "cut-chunk" { 64 } else { 16_384 };
                    publisher.send_aac(2560, &vec![0x5a; size]).expect("tail");
                    let wire = publisher.take_output();
                    let end = if ending == "cut-chunk" {
                        wire.len() - 1
                    } else {
                        // One full format-0 header and the first chunk.
                        wire.iter()
                            .position(|&b| b == 0xc4)
                            .expect("first continuation header")
                    };
                    socket.write_all(&wire[..end]).await.expect("partial tag");
                    if ending == "cut-interleaved" {
                        publisher.finish().expect("close on command channel");
                        socket
                            .write_all(&publisher.take_output())
                            .await
                            .expect("close");
                    }
                    socket.shutdown().await.expect("FIN");
                }
                _ => {
                    let mut bad = Vec::new();
                    let (kind, body) = if ending == "forbidden-video" {
                        (9, vec![0x17, 1, 0, 0, 0])
                    } else {
                        let mut body = Vec::new();
                        amf0::encode(&Value::String("onMetaData".into()), &mut body);
                        amf0::encode(
                            &Value::Object(vec![("hasAudio".into(), Value::Boolean(true))]),
                            &mut body,
                        );
                        (18, body)
                    };
                    assert!(body.len() < 128);
                    ChunkWriter::default().write(&mut bad, 19, kind, 1, 3000, &body);
                    socket
                        .write_all(&bad)
                        .await
                        .expect("strict parser rejection input");
                }
            }
            if ending == "cut-interleaved" {
                let reply = stop_reply(socket).await;
                assert_eq!(receipt(&reply, b"Stopped publishing. SF1:"), None);
            }
            let result = tokio::time::timeout(Duration::from_secs(3), server)
                .await
                .expect("bounded connection exit")
                .expect("connection task");
            if ending == "finished" {
                assert!(result.is_ok());
                fixture.completion("finalised").await;
            } else if ending.starts_with("cut-") {
                if ending == "cut-interleaved" {
                    assert!(result.is_ok());
                } else {
                    assert!(matches!(result, Err(End::Io(_))));
                }
                let body = fixture.completion("incomplete").await;
                assert_eq!(body["recordingReason"], "end-of-input-loss");
                assert_eq!(
                    crate::publish::terminal_tests::recording_samples(&body),
                    120
                );
            } else {
                assert!(matches!(result, Err(End::Protocol(_))));
                fixture.completion("incomplete").await;
                assert_eq!(fixture.scope.observations.counts().recordings_finalised, 0);
            }
        }
    }

    #[tokio::test]
    async fn rtmp_grace_preserves_every_whole_aac_tag_through_fallback_and_restore() {
        use crate::publish::{loss_tests::Fixture, terminal_tests::recording_samples};
        // Generated SPS/PPS from the muxer fixture. The sample bodies carry
        // distinct markers for byte identity, not a claim of codec decoding.
        const AVCC: &[u8] = &[
            1, 0x4d, 0x40, 0x0d, 0xff, 0xe1, 0, 25, 0x67, 0x4d, 0x40, 0x0d, 0xec, 0xa0, 0xa0, 0xcf,
            0xcf, 0x80, 0x88, 0, 0, 3, 0, 8, 0, 0, 3, 1, 0xe0, 0x78, 0xa1, 0x4c, 0xb0, 1, 0, 4,
            0x68, 0xef, 0xbc, 0x80,
        ];
        let mut fixture = Fixture::new();
        Arc::get_mut(&mut fixture.app)
            .expect("only owner")
            .config
            .reconnect_grace = Duration::from_secs(30);
        let mut completions = Vec::new();
        let mut stream_epoch = None;
        let mut total = 0;
        for (epoch, tracks, lead, count) in [
            (0u8, TrackSet::AudioVideo, 21, 95u32),
            (1, TrackSet::AudioVideo, 21, 95),
            (2, TrackSet::AudioOnly, 0, 47),
            (3, TrackSet::AudioOnly, 0, 47),
            (4, TrackSet::AudioVideo, 140, 100),
            (5, TrackSet::AudioVideo, 21, 95),
        ] {
            let (mut socket, mut publisher, server, (identity, units)) =
                open_publisher(fixture.app.clone(), tracks).await;
            assert_eq!(identity, *stream_epoch.get_or_insert(identity));
            assert_eq!(units, total, "count only previous complete AAC tags");
            total += u64::from(count);
            publisher
                .send_aac_config(&[0x11, 0x90])
                .expect("AAC stereo");
            if tracks.has_video() {
                publisher.send_avc_config(AVCC).expect("AVC config");
            }
            let mut audio = 0;
            let mut video = 0;
            let pictures = if tracks.has_video() { 60 } else { 0 };
            while audio < count || video < pictures {
                let audio_ms = audio * 1_024_000 / 48_000;
                let video_ms = lead + (video * 1000 + 15) / 30;
                if audio < count && (video == pictures || audio_ms < video_ms) {
                    let mut marker = [0x5a; 64];
                    marker[..4].copy_from_slice(b"SFAA");
                    marker[4] = epoch;
                    marker[5] = audio as u8;
                    publisher.send_aac(audio_ms, &marker).expect("AAC");
                    audio += 1;
                } else {
                    let idr = video % 30 == 0;
                    let nal = if idr { 0x65 } else { 0x41 };
                    publisher
                        .send_avc(video_ms, 0, idr, &[0, 0, 0, 2, nal, video as u8])
                        .expect("AVC");
                    video += 1;
                }
            }
            if epoch == 0 {
                // Abrupt EOF halfway through the next AAC message.
                publisher.send_aac(2026, &[0x5a; 64]).expect("cut AAC");
            } else {
                publisher.finish().expect("normal finish");
            }
            let mut wire = publisher.take_output();
            if epoch == 0 {
                wire.truncate(wire.len() - 32);
            }
            socket.write_all(&wire).await.expect("send");
            socket.shutdown().await.expect("EOF");
            let result = tokio::time::timeout(Duration::from_secs(3), server)
                .await
                .expect("bounded exit")
                .expect("RTMP task");
            assert_eq!(result.is_ok(), epoch != 0);
            if epoch == 2 {
                completions.push(fixture.completion("incomplete").await);
            } else if epoch == 4 {
                completions.push(fixture.completion("finalised").await);
            }
        }
        let held = fixture.app.streams.get("event-a").expect("grace active");
        let (generation, connected) = held.session().owner();
        assert!(!connected && fixture.app.streams.expire(&held, generation));
        completions.push(fixture.completion("finalised").await);
        let (mut socket, mut publisher, server, (fresh, units)) =
            open_publisher(fixture.app.clone(), TrackSet::AudioOnly).await;
        assert_ne!(Some(fresh), stream_epoch, "expiry starts a new stream");
        assert_eq!(units, 0);
        publisher.finish().expect("finish empty session");
        socket
            .write_all(&publisher.take_output())
            .await
            .expect("send");
        socket.shutdown().await.expect("EOF");
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("bounded exit")
            .expect("RTMP task")
            .expect("normal exit");

        let mut received = Vec::new();
        // The cut uses the last retained track end of the first run.
        // A/V starts with 2005 ms plus the final 1024/48000 s AAC frame.
        // Audio-only uses 47 exact frames. The last restored picture at
        // 140 + 1967 ms ends with its AAC at 2112 ms + 1024/48000 s.
        // A change of track layout starts a fresh file, without a cut at 0.
        for (body, (count, cut, duration)) in completions.iter().zip([
            (310, 2026, "4.053"),
            (94, 1003, "2.005"),
            (315, 2133, "4.16"),
        ]) {
            assert_eq!(body["segmentDuration"], duration);
            assert_eq!(
                body["recordingGaps"],
                serde_json::json!([{"atMs": cut, "skippedMs": null}])
            );
            assert_eq!(recording_samples(body), count);
            let file = std::fs::read(body["segmentPath"].as_str().expect("generated MP4"))
                .expect("synced MP4");
            received.extend(
                file.windows(64)
                    .filter(|bytes| &bytes[..4] == b"SFAA")
                    .map(|bytes| {
                        assert_eq!(&bytes[6..], &[0x5a; 58]);
                        (bytes[4], bytes[5])
                    }),
            );
        }
        let expected: Vec<_> = [95u8, 95, 47, 47, 100, 95]
            .into_iter()
            .enumerate()
            .flat_map(|(epoch, n)| (0..n).map(move |i| (epoch as u8, i)))
            .collect();
        assert_eq!(received, expected);
        assert_eq!(completions[0]["recordingReason"], "end-of-input-loss");
    }

    /// An accept error (out of file descriptors, or a connection reset
    /// before it was taken) is not the end of the RTMP listener: the next
    /// encoder is still served.
    #[tokio::test]
    async fn an_accept_error_does_not_end_the_listener() {
        let fixture = crate::publish::loss_tests::Fixture::new();
        let inner = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("owned loopback listener");
        let address = inner.local_addr().expect("owned address");
        let listener = crate::accept::testing::Flaky::new(inner, 2);
        let server = tokio::spawn(serve(
            fixture.app.clone(),
            listener,
            Front::Direct,
            Arc::new(AtomicUsize::new(0)),
        ));
        let mut socket = TcpStream::connect(address).await.expect("connect");
        let mut c0c1 = vec![3u8];
        c0c1.resize(1 + 1536, 0);
        socket.write_all(&c0c1).await.expect("C0 and C1");
        let mut s0 = [0u8; 1];
        let read = tokio::time::timeout(Duration::from_secs(3), socket.read_exact(&mut s0)).await;
        assert!(
            matches!(read, Ok(Ok(_))) && s0[0] == 3,
            "the handshake was answered after two failed accepts"
        );
        assert!(!server.is_finished(), "the listener is still running");
        server.abort();
    }

    #[tokio::test]
    async fn a_panicking_connection_frees_its_slot() {
        let active = Arc::new(AtomicUsize::new(0));
        let slot = Slot::take(&active);
        assert_eq!(active.load(Ordering::Relaxed), 1);
        let task = tokio::spawn(async move {
            let _slot = slot;
            panic!("hostile input");
        });
        assert!(task.await.is_err());
        assert_eq!(active.load(Ordering::Relaxed), 0);
    }

    async fn negotiate_capacity_fixture(
        conn: &mut Conn<'_>,
        key: &str,
    ) -> (Result<(), sapflow_rtmp::client::ClientError>, Vec<u8>, bool) {
        let mut server = Connection::new(7);
        let mut client = Publisher::new(
            PublisherConfig::new("live".into(), key.into(), "rtmp://localhost/live".into()),
            11,
            0,
        )
        .expect("bounded client");
        let mut wire = Vec::new();
        for step in 0..32 {
            server
                .feed(&client.take_output())
                .expect("generated client bytes");
            let mut done = false;
            while let Some(event) = server.poll().expect("actual server parser") {
                done = conn
                    .event(&mut server, event)
                    .await
                    .expect("actual connection policy");
                if done {
                    break;
                }
            }
            let output = server.take_output();
            wire.extend_from_slice(&output);
            if let Err(error) = client.feed(&output, step) {
                return (Err(error), wire, done);
            }
            if client.state() == PublisherState::Publishing {
                return (Ok(()), wire, done);
            }
            assert!(
                !done,
                "refused onStatus must reach the client before closing"
            );
        }
        panic!("bounded 32-exchange handshake did not terminate");
    }

    #[tokio::test]
    async fn setup_slots_remain_independent_and_publication_capacity_is_visible_on_the_wire() {
        let mut fixture = crate::publish::loss_tests::Fixture::new();
        let app = Arc::get_mut(&mut fixture.app).expect("sole App");
        app.config.recordings = None;
        app.config.max_publishers = 2;
        app.streams = Arc::new(crate::stream::Registry::default());
        let active = Arc::new(AtomicUsize::new(0));
        // Keep the existing 4N connection bookkeeping occupied. These slots
        // model accepted setup sockets; they must not reserve publication credit.
        let setup = (0..app.config.max_publishers * 4)
            .map(|_| Slot::take(&active))
            .collect::<Vec<_>>();
        assert_eq!(active.load(Ordering::Relaxed), 8);
        assert_eq!(fixture.app.streams.active_rtmp_publishers(), 0);
        let from = "127.0.0.1".parse().expect("loopback");
        let mut first = Conn {
            app: &fixture.app,
            from,
            publication: None,
        };
        let mut second = Conn {
            app: &fixture.app,
            from,
            publication: None,
        };
        let mut refused = Conn {
            app: &fixture.app,
            from,
            publication: None,
        };
        assert!(
            negotiate_capacity_fixture(&mut first, "event-one")
                .await
                .0
                .is_ok()
        );
        assert!(
            negotiate_capacity_fixture(&mut second, "event-two")
                .await
                .0
                .is_ok()
        );
        let (result, wire, done) = negotiate_capacity_fixture(&mut refused, "event-three").await;
        assert!(
            matches!(result, Err(sapflow_rtmp::client::ClientError::Refused(code))
            if code == "NetStream.Publish.Denied")
        );
        assert!(done && refused.publication.is_none());
        assert_eq!(progress(&wire), None);
        assert!(
            wire.windows(b"publisher limit".len())
                .any(|s| s == b"publisher limit")
        );
        assert!(fixture.app.streams.get("event-three").is_none());
        assert_eq!(fixture.app.streams.active_rtmp_publishers(), 2);
        assert_eq!(active.load(Ordering::Relaxed), 8);
        first.publication.take().expect("first accepted").end();
        second.publication.take().expect("second accepted").end();
        assert_eq!(fixture.app.streams.active_rtmp_publishers(), 0);
        drop(setup);
        assert_eq!(active.load(Ordering::Relaxed), 0);
        assert!(fixture.callbacks.is_empty());
    }

    #[tokio::test]
    async fn app_authorisation_decides_an_rtmp_publish_on_the_wire() {
        use crate::publish_auth::stub::{self, Answer};
        for (answer, admitted) in [
            (Answer::Status(200), true),
            (Answer::Status(401), false),
            (Answer::Status(503), false),
        ] {
            let stub = stub::start(answer).await;
            let mut fixture = crate::publish::loss_tests::Fixture::new();
            let app = Arc::get_mut(&mut fixture.app).expect("sole App");
            app.config.recordings = None;
            app.config.publish_auth = Some(stub.endpoint.clone());
            let mut conn = Conn {
                app: &fixture.app,
                from: "127.0.0.1".parse().expect("loopback"),
                publication: None,
            };
            let (result, wire, done) =
                negotiate_capacity_fixture(&mut conn, "event-one?user=encoder&pass=gig-secret")
                    .await;
            assert_eq!(
                progress(&wire).map(|(_, units)| units),
                admitted.then_some(0)
            );
            assert!(
                !wire
                    .windows(b"gig-secret".len())
                    .any(|w| w == b"gig-secret")
            );
            assert_eq!(result.is_ok(), admitted);
            assert_eq!(conn.publication.is_some(), admitted);
            if !admitted {
                assert!(done);
                assert!(
                    matches!(result, Err(sapflow_rtmp::client::ClientError::Refused(code))
                    if code == "NetStream.Publish.Denied")
                );
            }
            let sent = stub.last();
            assert_eq!(
                (
                    &sent["user"],
                    &sent["password"],
                    &sent["path"],
                    &sent["protocol"]
                ),
                (
                    &"encoder".into(),
                    &"gig-secret".into(),
                    &"live/event-one".into(),
                    &"rtmp".into()
                )
            );
            if let Some(publication) = conn.publication.take() {
                publication.end();
            }
        }
    }

    #[tokio::test]
    async fn a_live_publisher_is_not_taken_over_on_the_wire_until_it_goes_quiet() {
        let mut fixture = crate::publish::loss_tests::Fixture::new();
        let app = Arc::get_mut(&mut fixture.app).expect("sole App");
        app.config.recordings = None;
        app.streams = Arc::new(
            crate::stream::Registry::new(4)
                .with_takeover_silence(std::time::Duration::from_secs(3)),
        );
        let from = "127.0.0.1".parse().expect("loopback");
        let mut first = Conn {
            app: &fixture.app,
            from,
            publication: None,
        };
        assert!(
            negotiate_capacity_fixture(&mut first, "event-first")
                .await
                .0
                .is_ok()
        );
        let owner = first.publication.as_mut().expect("admitted owner");
        let (identity, initial) = owner.rtmp_progress().expect("receipt");
        assert_eq!(initial, 0);
        owner
            .push(|src, now| match src {
                Source::Flv(f) => f.declare_tracks(TrackSet::AudioOnly, now),
                _ => unreachable!(),
            })
            .expect("audio only");
        for tag in [
            &[0xaf, 0, 0x11, 0x90][..],
            &[0xaf, 1],
            &[0x2f, 1, 8],
            &[0xaf, 2, 9],
        ] {
            owner
                .push_rtmp_audio(0, tag)
                .expect("config or ignored tag");
        }
        assert_eq!(owner.rtmp_progress(), Some((identity, 0)));
        owner
            .push_rtmp_audio(0, &[0xaf, 1, 8])
            .expect("accepted raw AAC");
        // The first unit is still in an open part.
        assert_eq!(owner.rtmp_progress(), Some((identity, 0)));
        // The same stream key again while the first is live: refused.
        let mut second = Conn {
            app: &fixture.app,
            from,
            publication: None,
        };
        let (result, wire, done) = negotiate_capacity_fixture(&mut second, "event-first").await;
        assert!(
            matches!(result, Err(sapflow_rtmp::client::ClientError::Refused(code)) if code == "NetStream.Publish.BadName")
        );
        assert!(done && second.publication.is_none());
        assert_eq!(progress(&wire), None);
        assert!(
            wire.windows(b"already live".len())
                .any(|bytes| bytes == b"already live")
        );
        // Once the first has sent nothing for the silence, it is taken over.
        fixture
            .app
            .streams
            .get("event-first")
            .expect("live stream")
            .session()
            .backdate_input(std::time::Duration::from_secs(4));
        let mut third = Conn {
            app: &fixture.app,
            from,
            publication: None,
        };
        let (result, wire, _) = negotiate_capacity_fixture(&mut third, "event-first").await;
        assert!(result.is_ok());
        assert_eq!(progress(&wire), Some((identity, 1)));
        assert!(owner.push_rtmp_audio(21, &[0xaf, 1, 9]).is_err());
        assert_eq!(
            owner.rtmp_progress(),
            None,
            "stale owner cannot read progress"
        );
        let current = third.publication.take().expect("took over");
        assert_eq!(current.rtmp_progress(), Some((identity, 1)));
        current.end();
        if let Some(publication) = first.publication.take() {
            publication.end();
        }
    }

    #[tokio::test]
    async fn rotating_the_key_takes_over_a_sending_holder_on_the_first_try() {
        use crate::publish_auth::stub::{self, Answer};
        const OLD: &str = "event-one?user=encoder&pass=gig-key-old";
        const NEW: &str = "event-one?user=encoder&pass=gig-key-new";
        let stub = stub::start(Answer::Password("gig-key-old")).await;
        let mut fixture = crate::publish::loss_tests::Fixture::new();
        let app = Arc::get_mut(&mut fixture.app).expect("sole App");
        app.config.recordings = None;
        app.config.publish_auth = Some(stub.endpoint.clone());
        // Only revocation lets a newer publisher in, never the holder's silence.
        app.streams = Arc::new(
            crate::stream::Registry::new(4)
                .with_takeover_silence(std::time::Duration::from_secs(60)),
        );
        let from = "127.0.0.1".parse().expect("loopback");
        let conn = || Conn {
            app: &fixture.app,
            from,
            publication: None,
        };
        let mut holder = conn();
        assert!(negotiate_capacity_fixture(&mut holder, OLD).await.0.is_ok());
        let stream = fixture.app.streams.get("event-one").expect("live stream");
        let (held, _) = stream.session().owner();
        // The organiser makes a new stream URL: the old key is refused...
        stub.answer(Answer::Password("gig-key-new"));
        let mut stale = conn();
        let (result, _, _) = negotiate_capacity_fixture(&mut stale, OLD).await;
        assert!(
            matches!(result, Err(sapflow_rtmp::client::ClientError::Refused(code)) if code == "NetStream.Publish.Denied")
        );
        // ...and the encoder's first connection with the new key takes the
        // stage from the holder, which is still live.
        let mut new = conn();
        assert!(negotiate_capacity_fixture(&mut new, NEW).await.0.is_ok());
        let (generation, attached) = stream.session().owner();
        assert!(attached && generation > held);
        assert!(
            !stream.session().owns_connection(held),
            "the holder no longer owns the stage"
        );
        new.publication.take().expect("took over").end();
        if let Some(publication) = holder.publication.take() {
            publication.end();
        }
    }

    #[tokio::test]
    async fn resident_capacity_refusal_is_visible_on_the_actual_rtmp_wire() {
        let mut fixture = crate::publish::loss_tests::Fixture::new();
        let app = Arc::get_mut(&mut fixture.app).expect("sole App");
        app.config.recordings = None;
        app.streams = Arc::new(crate::stream::Registry::new(1));
        let from = "127.0.0.1".parse().expect("loopback");
        let mut first = Conn {
            app: &fixture.app,
            from,
            publication: None,
        };
        assert!(
            negotiate_capacity_fixture(&mut first, "event-first")
                .await
                .0
                .is_ok()
        );
        let mut refused = Conn {
            app: &fixture.app,
            from,
            publication: None,
        };
        let (result, wire, done) = negotiate_capacity_fixture(&mut refused, "event-next").await;
        assert!(
            matches!(result, Err(sapflow_rtmp::client::ClientError::Refused(code)) if code == "NetStream.Publish.Denied")
        );
        assert!(done && refused.publication.is_none());
        assert!(
            wire.windows(b"presentation limit".len())
                .any(|bytes| bytes == b"presentation limit")
        );
        assert_eq!(fixture.app.streams.active_rtmp_publishers(), 1);
        first.publication.take().expect("accepted first").end();
        let mut recovered = Conn {
            app: &fixture.app,
            from,
            publication: None,
        };
        assert!(
            negotiate_capacity_fixture(&mut recovered, "event-next")
                .await
                .0
                .is_ok()
        );
        recovered
            .publication
            .take()
            .expect("accepted after final release")
            .end();
        assert_eq!(fixture.app.streams.active_rtmp_publishers(), 0);
        assert!(fixture.callbacks.is_empty());
    }

    /// A PROXY protocol v2 header for a TCP/IPv4 connection from `source`
    /// to a front on 192.0.2.1:443.
    fn proxy_v2(source: SocketAddr) -> Vec<u8> {
        let SocketAddr::V4(v4) = source else {
            panic!("an IPv4 fixture")
        };
        let mut header = proxy_protocol::SIGNATURE.to_vec();
        header.extend_from_slice(&[0x21, 0x11, 0, 12]);
        header.extend_from_slice(&v4.ip().octets());
        header.extend_from_slice(&[192, 0, 2, 1]);
        header.extend_from_slice(&v4.port().to_be_bytes());
        header.extend_from_slice(&443u16.to_be_bytes());
        header
    }

    /// LOCAL: the front's own connection, with no addresses.
    fn proxy_v2_local() -> Vec<u8> {
        let mut header = proxy_protocol::SIGNATURE.to_vec();
        header.extend_from_slice(&[0x20, 0x00, 0, 0]);
        header
    }

    fn c0c1() -> Vec<u8> {
        let mut bytes = vec![3u8];
        bytes.resize(1 + 1536, 0);
        bytes
    }

    async fn proxied_listener(
        app: Arc<App>,
        trusted: &str,
    ) -> (SocketAddr, tokio::task::JoinHandle<std::io::Result<()>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("owned loopback listener");
        let address = listener.local_addr().expect("owned address");
        let front = Front::Proxied(trusted.parse().expect("front address"));
        let server = tokio::spawn(serve(app, listener, front, Arc::new(AtomicUsize::new(0))));
        (address, server)
    }

    /// Writes `prefix` and the client's first bytes in one segment, then
    /// runs the client over the socket until it is publishing.
    async fn publish_through(socket: &mut TcpStream, prefix: Vec<u8>, key: &str) -> bool {
        let mut client = Publisher::new(
            PublisherConfig::new("live".into(), key.into(), "rtmp://localhost/live".into()),
            11,
            0,
        )
        .expect("bounded client");
        let mut first = prefix;
        first.extend_from_slice(&client.take_output());
        socket.write_all(&first).await.expect("header and C0 C1");
        let mut buf = vec![0u8; 64 * 1024];
        for step in 0..64 {
            let n = tokio::time::timeout(Duration::from_secs(5), socket.read(&mut buf))
                .await
                .expect("the server answers")
                .expect("read");
            if n == 0 || client.feed(&buf[..n], step).is_err() {
                return false;
            }
            let out = client.take_output();
            if !out.is_empty() {
                socket.write_all(&out).await.expect("client bytes");
            }
            if client.state() == PublisherState::Publishing {
                return true;
            }
        }
        panic!("the handshake did not finish");
    }

    /// RTMPS through a front: the app's publish check sees the publisher's
    /// own address from the header, not the front's. The header arrives in
    /// two writes, and the handshake's first bytes in the same segment as
    /// its end.
    #[tokio::test]
    async fn a_proxied_publisher_is_known_by_the_address_in_its_header() {
        use crate::publish_auth::stub::{self, Answer};
        let stub = stub::start(Answer::Status(200)).await;
        let mut fixture = crate::publish::loss_tests::Fixture::new();
        let app = Arc::get_mut(&mut fixture.app).expect("sole App");
        app.config.recordings = None;
        app.config.publish_auth = Some(stub.endpoint.clone());
        let (address, server) = proxied_listener(fixture.app.clone(), "127.0.0.1").await;
        let mut socket = TcpStream::connect(address).await.expect("connect");
        let header = proxy_v2("203.0.113.7:50000".parse().expect("source"));
        let (start, rest) = header.split_at(7);
        socket
            .write_all(start)
            .await
            .expect("first part of the header");
        tokio::time::sleep(Duration::from_millis(20)).await;
        let published = publish_through(
            &mut socket,
            rest.to_vec(),
            "event-one?user=encoder&pass=gig-secret",
        )
        .await;
        assert!(published);
        let sent = stub.last();
        assert_eq!(sent["ip"], "203.0.113.7");
        assert_eq!(sent["path"], "live/event-one");
        drop(socket);
        server.abort();
    }

    /// The failed-attempt throttle keys on the header's address: one
    /// throttled publisher behind the front does not lock out another, and
    /// the throttled one is refused before the app is asked.
    #[tokio::test]
    async fn the_throttle_keys_on_the_address_in_the_header() {
        use crate::publish_auth::stub::{self, Answer};
        let stub = stub::start(Answer::Status(200)).await;
        let mut fixture = crate::publish::loss_tests::Fixture::new();
        let app = Arc::get_mut(&mut fixture.app).expect("sole App");
        app.config.recordings = None;
        app.config.publish_auth = Some(stub.endpoint.clone());
        let noisy: SocketAddr = "203.0.113.7:50000".parse().expect("source");
        {
            let mut throttle = fixture.app.auth_throttle.lock().expect("throttle");
            for _ in 0..10 {
                throttle.failed(noisy.ip(), Instant::now().into_std());
            }
        }
        let (address, server) = proxied_listener(fixture.app.clone(), "127.0.0.1").await;
        let key = "event-one?user=encoder&pass=gig-secret";
        let mut socket = TcpStream::connect(address).await.expect("connect");
        assert!(
            !publish_through(&mut socket, proxy_v2(noisy), key).await,
            "the throttled address is refused"
        );
        assert_eq!(stub.count(), 0, "refused before the app is asked");
        let mut socket = TcpStream::connect(address).await.expect("connect");
        let other = "198.51.100.9:50001".parse().expect("source");
        assert!(
            publish_through(&mut socket, proxy_v2(other), key).await,
            "another publisher behind the same front is not throttled"
        );
        assert_eq!(stub.last()["ip"], "198.51.100.9");
        drop(socket);
        server.abort();
    }

    /// The proxied listener answers no handshake for a peer that is not the
    /// front, for LOCAL, for a connection without a header and for a version
    /// 1 header: each is closed with nothing sent back.
    #[tokio::test]
    async fn the_proxied_listener_answers_only_a_header_from_its_front() {
        let fixture = crate::publish::loss_tests::Fixture::new();
        let source: SocketAddr = "203.0.113.7:50000".parse().expect("source");
        let with = |mut prefix: Vec<u8>| {
            prefix.extend_from_slice(&c0c1());
            prefix
        };
        for (trusted, first, why) in [
            (
                "192.0.2.99",
                with(proxy_v2(source)),
                "a peer that is not the front",
            ),
            ("127.0.0.1", with(proxy_v2_local()), "LOCAL"),
            ("127.0.0.1", c0c1(), "plain RTMP without a header"),
            (
                "127.0.0.1",
                with(b"PROXY TCP4 203.0.113.7 192.0.2.1 50000 443\r\n".to_vec()),
                "a version 1 header",
            ),
        ] {
            let (address, server) = proxied_listener(fixture.app.clone(), trusted).await;
            let mut socket = TcpStream::connect(address).await.expect("connect");
            // The server may close first; what it sends back is the test.
            let _ = socket.write_all(&first).await;
            let mut s0 = [0u8; 1];
            let read = tokio::time::timeout(Duration::from_secs(3), socket.read(&mut s0))
                .await
                .expect("closed promptly");
            assert!(
                matches!(read, Ok(0) | Err(_)),
                "{why}: nothing is answered, got {read:?}"
            );
            server.abort();
        }
    }

    /// A header that never completes ends the connection at its deadline.
    #[tokio::test]
    async fn an_unfinished_header_ends_at_the_setup_deadline() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("owned loopback listener");
        let address = listener.local_addr().expect("owned address");
        let mut client = TcpStream::connect(address).await.expect("connect");
        let (mut server, peer) = listener.accept().await.expect("accept");
        let header = proxy_v2("203.0.113.7:50000".parse().expect("source"));
        client
            .write_all(&header[..20])
            .await
            .expect("part of a header");
        let deadline = Instant::now() + Duration::from_millis(200);
        let trusted = "127.0.0.1".parse().expect("front");
        let result = proxy_header(&mut server, peer, trusted, deadline).await;
        assert!(matches!(result, Err(End::Idle)), "{result:?}");
    }
}
