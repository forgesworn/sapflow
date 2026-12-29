//! End-to-end Milestone 5 server verification: real generated FFmpeg HEVC+AAC,
//! AV1+Opus, and H.264+Opus live streams ingested over SRT and Enhanced RTMP
//! into the actual `sapflow` server, checking LL-HLS playlists (`RuleCheck` and
//! RFC 6381 `CODECS`), recorded `.mp4` files, and clean FFmpeg decode.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, atomic::AtomicUsize};
use std::time::Duration;

use sapflow_hls::playlist::RuleCheck;

use crate::stream::Registry;
use crate::test_support::{Pending, app, viewer};
use crate::{App, rtmp, srt};

fn free_tcp_addr() -> SocketAddr {
    let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral tcp");
    l.local_addr().expect("local tcp addr")
}

fn free_udp_addr() -> SocketAddr {
    let s = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind ephemeral udp");
    s.local_addr().expect("local udp addr")
}

fn latest_recording(dir: &Path) -> PathBuf {
    let mut mp4s: Vec<PathBuf> = std::fs::read_dir(dir)
        .expect("read recording dir")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("mp4"))
        .collect();
    mp4s.sort();
    mp4s.pop().expect("recorded mp4 written")
}

fn find_live_tools() -> Option<String> {
    let ff = Command::new("ffmpeg").arg("-version").output().ok();
    let srt = Command::new("srt-live-transmit")
        .arg("-version")
        .output()
        .ok();
    let srt_ok = srt.is_some();
    let ver = ff
        .as_ref()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let major = ver
        .lines()
        .next()
        .and_then(|line| line.split("ffmpeg version ").nth(1))
        .and_then(|rest| rest.split('.').next())
        .and_then(|m| m.trim_start_matches('n').parse::<u32>().ok())
        .unwrap_or(0);
    if srt_ok && major >= 7 {
        return Some("ffmpeg".to_owned());
    }
    if std::env::var_os("SAPFLOW_REQUIRE_FFMPEG").is_some() {
        panic!("SAPFLOW_REQUIRE_FFMPEG is set, but FFmpeg >= 7 or srt-live-transmit is missing");
    }
    None
}

fn verify_framemd5_file(ffmpeg: &str, path: &Path) -> usize {
    let out = Command::new(ffmpeg)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-i",
            path.to_str().expect("utf8 path"),
            "-f",
            "framemd5",
            "-",
        ])
        .output()
        .expect("ffmpeg installed");
    assert!(
        out.status.success(),
        "ffmpeg framemd5 failed on {}: {}",
        path.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    let count = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
        .count();
    assert!(
        count > 15,
        "expected decoded frames in {}, got {count}",
        path.display()
    );
    count
}

async fn wait_for_multivariant(
    viewer_addr: SocketAddr,
    event: &str,
    expected_codecs: &str,
) -> String {
    for _ in 0..160 {
        let ev = event.to_owned();
        let (mv_res, media_res) = tokio::task::spawn_blocking(move || {
            let mv =
                Pending::new(viewer_addr, "GET", &format!("/live/{ev}/index.m3u8")).response(false);
            if mv.status == 200 {
                let media = Pending::new(viewer_addr, "GET", &format!("/live/{ev}/stream.m3u8"))
                    .response(false);
                (mv, Some(media))
            } else {
                (mv, None)
            }
        })
        .await
        .expect("viewer poll task");
        if mv_res.status == 200 {
            let mv = String::from_utf8(mv_res.body).expect("utf8 multivariant");
            assert!(
                mv.contains(expected_codecs),
                "expected CODECS containing {expected_codecs}, got:\n{mv}"
            );
            let media_resp = media_res.expect("media response");
            assert_eq!(media_resp.status, 200);
            let media = String::from_utf8(media_resp.body).expect("utf8 media playlist");
            let check = RuleCheck::default().check(&media);
            assert!(check.is_ok(), "LL-HLS RuleCheck failed: {check:?}\n{media}");
            return mv;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for multivariant playlist for {event}");
}

/// An `srt-live-transmit` publisher, for an FFmpeg built without SRT. Killed
/// when dropped, so a failing test leaves none behind.
///
/// It takes its MPEG-TS over UDP and not through a pipe: libsrt 1.5.7 fills a
/// short pipe read up to a whole packet with zeros, which the server takes for
/// damaged TS (docs/benchmarks.md, "Found on the way").
struct SrtSender {
    child: Child,
    input: SocketAddr,
}

impl SrtSender {
    /// Starts it and waits until the server has its publisher: the sender drops
    /// any input it reads before it is connected.
    async fn connect(app: &App, srt_addr: SocketAddr, event: &str) -> Self {
        let input = free_udp_addr();
        let child = Command::new("srt-live-transmit")
            .args(["-q", "-a:no", "-c:1316"])
            .arg(format!("udp://{input}"))
            .arg(format!("srt://{srt_addr}?streamid=publish:live/{event}"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .expect("spawn srt-live-transmit");
        let mut sender = Self { child, input };
        for _ in 0..200 {
            if app.streams.get(event).is_some() {
                return sender;
            }
            let exited = sender.child.try_wait().expect("srt-live-transmit status");
            assert!(exited.is_none(), "{event}: srt-live-transmit {exited:?}");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("{event}: srt-live-transmit did not connect");
    }

    /// Where FFmpeg writes, a whole number of TS packets to a datagram.
    fn url(&self) -> String {
        format!("udp://{}?pkt_size=1316", self.input)
    }
}

impl Drop for SrtSender {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_server_ingests_hevc_and_av1_enhanced_rtmp_with_clean_hls_and_recording() {
    let Some(ffmpeg_bin) = find_live_tools() else {
        return;
    };
    let (mut app, scratch) = app(true);
    Arc::get_mut(&mut app)
        .expect("sole app")
        .config
        .reconnect_grace = Duration::ZERO;
    let viewer_addr = viewer(&app);
    let rtmp_addr = free_tcp_addr();
    let rtmp_app = app.clone();
    let server_task = tokio::spawn(async move {
        let _ = rtmp::listen(
            rtmp_app,
            rtmp_addr,
            rtmp::Front::Direct,
            Arc::new(AtomicUsize::new(0)),
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(40)).await;

    // 1. Enhanced RTMP HEVC + AAC -> LL-HLS hvc1 + mp4a.40.2 + clean MP4 decode.
    let hevc_event = "event-m5-hevc-rtmp";
    let hevc_url = format!("rtmp://{rtmp_addr}/live/{hevc_event}");
    let hevc_pub = Command::new(&ffmpeg_bin)
        .args([
            "-nostdin",
            "-loglevel",
            "error",
            "-re",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=30:d=3",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:d=3",
            "-c:v",
            "libx265",
            "-preset",
            "ultrafast",
            "-x265-params",
            "keyint=30:min-keyint=30:scenecut=0:bframes=0",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-ac",
            "2",
            "-b:a",
            "128k",
            "-f",
            "flv",
            &hevc_url,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ffmpeg hevc rtmp");
    let hevc_join =
        tokio::task::spawn_blocking(move || hevc_pub.wait_with_output().expect("wait hevc"));

    wait_for_multivariant(viewer_addr, hevc_event, "hvc1.").await;
    let hevc_out = hevc_join.await.expect("join hevc");
    assert!(
        hevc_out.status.success(),
        "ffmpeg hevc rtmp failed: {}",
        String::from_utf8_lossy(&hevc_out.stderr)
    );
    app.recording_limits.writers_finished().await;
    let hevc_dir = scratch.0.join("live").join(hevc_event);
    assert!(verify_framemd5_file(&ffmpeg_bin, &latest_recording(&hevc_dir)) >= 80);

    // 2. Enhanced RTMP AV1 + Opus -> LL-HLS av01 + Opus + clean MP4 decode.
    let av1_event = "event-m5-av1-rtmp";
    let av1_url = format!("rtmp://{rtmp_addr}/live/{av1_event}");
    let av1_pub = Command::new(&ffmpeg_bin)
        .args([
            "-nostdin",
            "-loglevel",
            "error",
            "-re",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x120:rate=30:d=3",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:d=3",
            "-c:v",
            "libsvtav1",
            "-preset",
            "12",
            "-g",
            "30",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "libopus",
            "-ac",
            "2",
            "-b:a",
            "96k",
            "-frame_duration",
            "20",
            "-f",
            "flv",
            &av1_url,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ffmpeg av1 rtmp");
    let av1_join =
        tokio::task::spawn_blocking(move || av1_pub.wait_with_output().expect("wait av1"));

    let av1_mv = wait_for_multivariant(viewer_addr, av1_event, "av01.").await;
    assert!(av1_mv.contains("Opus"), "expected Opus in CODECS: {av1_mv}");
    let av1_out = av1_join.await.expect("join av1");
    assert!(
        av1_out.status.success(),
        "ffmpeg av1 rtmp failed: {}",
        String::from_utf8_lossy(&av1_out.stderr)
    );
    app.recording_limits.writers_finished().await;
    let av1_dir = scratch.0.join("live").join(av1_event);
    assert!(verify_framemd5_file(&ffmpeg_bin, &latest_recording(&av1_dir)) >= 80);

    server_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_server_ingests_hevc_aac_and_h264_opus_over_srt_with_clean_hls_and_recording() {
    let Some(ffmpeg_bin) = find_live_tools() else {
        return;
    };
    let (mut app, scratch) = app(true);
    Arc::get_mut(&mut app)
        .expect("sole app")
        .config
        .reconnect_grace = Duration::ZERO;
    let viewer_addr = viewer(&app);
    let srt_addr = free_udp_addr();
    let srt_app = app.clone();
    let server_task = tokio::spawn(async move {
        let _ = srt::listen(srt_app, srt_addr).await;
    });
    tokio::time::sleep(Duration::from_millis(40)).await;

    for (event, v_args, a_args, expected_v, expected_a) in [
        (
            "event-m5-hevc-srt",
            vec![
                "-c:v",
                "libx265",
                "-preset",
                "ultrafast",
                "-x265-params",
                "keyint=30:min-keyint=30:scenecut=0:bframes=0",
                "-pix_fmt",
                "yuv420p",
            ],
            vec!["-c:a", "aac", "-ac", "2", "-b:a", "128k"],
            "hvc1.",
            "mp4a.40.2",
        ),
        (
            "event-m5-opus-srt",
            vec![
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-g",
                "30",
                "-bf",
                "0",
                "-pix_fmt",
                "yuv420p",
            ],
            vec![
                "-c:a",
                "libopus",
                "-ac",
                "2",
                "-b:a",
                "96k",
                "-frame_duration",
                "20",
            ],
            "avc1.",
            "Opus",
        ),
    ] {
        let sender = SrtSender::connect(&app, srt_addr, event).await;
        let mut ff_args = vec![
            "-nostdin".to_owned(),
            "-loglevel".to_owned(),
            "error".to_owned(),
            "-re".to_owned(),
            "-f".to_owned(),
            "lavfi".to_owned(),
            "-i".to_owned(),
            "testsrc2=size=320x240:rate=30:d=3".to_owned(),
            "-f".to_owned(),
            "lavfi".to_owned(),
            "-i".to_owned(),
            "sine=frequency=440:sample_rate=48000:d=3".to_owned(),
        ];
        ff_args.extend(v_args.into_iter().map(str::to_owned));
        ff_args.extend(a_args.into_iter().map(str::to_owned));
        ff_args.extend(["-f".to_owned(), "mpegts".to_owned(), sender.url()]);

        let ff = Command::new(&ffmpeg_bin)
            .args(&ff_args)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn ffmpeg srt feed");
        let ff_join = tokio::task::spawn_blocking(move || ff.wait_with_output().expect("wait ff"));

        let mv = wait_for_multivariant(viewer_addr, event, expected_v).await;
        assert!(mv.contains(expected_a), "expected {expected_a} in {mv}");
        let ff_res = ff_join.await.expect("join ff");
        assert!(
            ff_res.status.success(),
            "ffmpeg srt failed: {}",
            String::from_utf8_lossy(&ff_res.stderr)
        );
        // Longer than the sender holds what it has read (SRT's latency).
        tokio::time::sleep(Duration::from_millis(500)).await;
        drop(sender);
        app.recording_limits.writers_finished().await;
        let rec_dir = scratch.0.join("live").join(event);
        assert!(verify_framemd5_file(&ffmpeg_bin, &latest_recording(&rec_dir)) >= 80);
    }

    server_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h264_aac_only_server_refuses_hevc_over_rtmp_and_srt_and_still_takes_h264() {
    let Some(ffmpeg_bin) = find_live_tools() else {
        return;
    };
    let (mut app, scratch) = app(true);
    let sole = Arc::get_mut(&mut app).expect("sole app");
    sole.config.reconnect_grace = Duration::ZERO;
    sole.config.h264_aac_only = true;
    sole.streams = Arc::new(Registry::default().with_h264_aac_only(true));
    let viewer_addr = viewer(&app);
    let (rtmp_addr, srt_addr) = (free_tcp_addr(), free_udp_addr());
    let (rtmp_app, srt_app) = (app.clone(), app.clone());
    let rtmp_task = tokio::spawn(async move {
        let sessions = Arc::new(AtomicUsize::new(0));
        let _ = rtmp::listen(rtmp_app, rtmp_addr, rtmp::Front::Direct, sessions).await;
    });
    let srt_task = tokio::spawn(async move {
        let _ = srt::listen(srt_app, srt_addr).await;
    });
    tokio::time::sleep(Duration::from_millis(40)).await;

    // FFmpeg speaks RTMP itself; SRT goes through srt-live-transmit, as above.
    let publish = |event: &'static str, codec: &'static str, over_srt: bool| {
        let (app, ffmpeg_bin) = (app.clone(), ffmpeg_bin.clone());
        tokio::spawn(async move {
            let (output, sender) = if over_srt {
                let sender = SrtSender::connect(&app, srt_addr, event).await;
                (format!("-f mpegts {}", sender.url()), Some(sender))
            } else {
                (format!("-f flv rtmp://{rtmp_addr}/live/{event}"), None)
            };
            let args = format!(
                "-nostdin -loglevel error -re -f lavfi -i testsrc2=size=320x240:rate=30:d=3 \
                 -f lavfi -i sine=frequency=440:sample_rate=48000:d=3 -c:v {codec} \
                 -preset ultrafast -g 30 -bf 0 -pix_fmt yuv420p -c:a aac -ac 2 {output}"
            );
            tokio::task::spawn_blocking(move || {
                let sent = Command::new(&ffmpeg_bin)
                    .args(args.split_whitespace())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .expect("run ffmpeg")
                    .success();
                if sender.is_some() {
                    std::thread::sleep(Duration::from_millis(500));
                }
                sent
            })
            .await
            .expect("ffmpeg task")
        })
    };
    let hevc_rtmp = publish("event-only-hevc-rtmp", "libx265", false);
    let hevc_srt = publish("event-only-hevc-srt", "libx265", true);
    let h264_rtmp = publish("event-only-h264-rtmp", "libx264", false);
    let h264_srt = publish("event-only-h264-srt", "libx264", true);

    for event in ["event-only-h264-rtmp", "event-only-h264-srt"] {
        wait_for_multivariant(viewer_addr, event, "avc1.").await;
        for refused in ["event-only-hevc-rtmp", "event-only-hevc-srt"] {
            let path = format!("/live/{refused}/index.m3u8");
            let status = tokio::task::spawn_blocking(move || {
                Pending::new(viewer_addr, "GET", &path)
                    .response(false)
                    .status
            })
            .await
            .expect("viewer task");
            assert_eq!(status, 404, "{refused} must not be served");
        }
    }
    // Both were refused, so FFmpeg's own result does not matter, only that each
    // publisher ran.
    hevc_rtmp.await.expect("HEVC over RTMP ran");
    hevc_srt.await.expect("HEVC over SRT connected");
    assert!(h264_rtmp.await.expect("join") && h264_srt.await.expect("join"));
    app.recording_limits.writers_finished().await;
    let recorded = |event: &str| {
        std::fs::read_dir(scratch.0.join("live").join(event)).is_ok_and(|dir| dir.count() > 0)
    };
    assert!(recorded("event-only-h264-rtmp") && recorded("event-only-h264-srt"));
    assert!(!recorded("event-only-hevc-rtmp") && !recorded("event-only-hevc-srt"));

    rtmp_task.abort();
    srt_task.abort();
}
