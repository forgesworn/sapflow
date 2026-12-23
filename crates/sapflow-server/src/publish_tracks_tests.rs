//! What the host is told when a publisher sends more than one track of a kind.
use super::loss_tests::Fixture;
use crate::log_capture::Capture;
use crate::stream::SourceKind;

const MEDIA: &[u8] = include_bytes!("../../sapflow-hls/tests/fixtures/testsrc-3s.ts");
/// H.264 on PID 0x100, AAC on 0x101 and 0x102.
const TWO_AUDIO: [u8; 31] = [
    0x02, 0xb0, 0x1c, 0x00, 0x01, 0xc1, 0x00, 0x00, 0xe1, 0x00, 0xf0, 0x00, 0x1b, 0xe1, 0x00, 0xf0,
    0x00, 0x0f, 0xe1, 0x01, 0xf0, 0x00, 0x0f, 0xe1, 0x02, 0xf0, 0x00, 0x94, 0x60, 0x68, 0xc9,
];
/// H.264 on PIDs 0x100 and 0x102, AAC on 0x101.
const TWO_VIDEO: [u8; 31] = [
    0x02, 0xb0, 0x1c, 0x00, 0x01, 0xc1, 0x00, 0x00, 0xe1, 0x00, 0xf0, 0x00, 0x1b, 0xe1, 0x00, 0xf0,
    0x00, 0x1b, 0xe1, 0x02, 0xf0, 0x00, 0x0f, 0xe1, 0x01, 0xf0, 0x00, 0x5e, 0x29, 0xa9, 0x24,
];

/// The fixture with `table` as its PMT, and each packet on `copied` repeated
/// on PID 0x102.
fn media(table: &[u8; 31], copied: u16) -> Vec<u8> {
    let mut out = Vec::new();
    for packet in MEDIA.chunks_exact(188) {
        let mut packet = packet.to_vec();
        let pid = (u16::from(packet[1] & 0x1f) << 8) | u16::from(packet[2]);
        if pid == 0x1000 {
            packet[4] = 0;
            packet[5..].fill(0xff);
            packet[5..36].copy_from_slice(table);
        }
        out.extend_from_slice(&packet);
        if pid == copied {
            packet[2] = 0x02;
            out.extend_from_slice(&packet);
        }
    }
    out
}

fn count(logs: &str, line: &str) -> usize {
    logs.matches(line).count()
}

#[tokio::test(flavor = "current_thread")]
async fn a_spare_srt_audio_track_is_reported_once_and_the_stream_goes_out() {
    let logs = Capture::start();
    let mut fixture = Fixture::new();
    let mut publication = fixture.begin();
    for bytes in media(&TWO_AUDIO, 0x101).chunks(1316) {
        crate::srt::feed(&mut publication, bytes).expect("the first track plays");
    }
    assert!(publication.published);
    let logs = logs.text();
    let line = "more than one audio track; playing the first";
    assert_eq!(count(&logs, line), 1, "{logs}");
    assert!(logs.contains("playing=257 ignored=258"), "{logs}");
    publication.end();
    fixture.completion("finalised").await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_second_srt_video_track_is_refused_by_name() {
    let fixture = Fixture::new();
    let mut publication = fixture.begin();
    let refused = media(&TWO_VIDEO, 0x100)
        .chunks(1316)
        .find_map(|bytes| crate::srt::feed(&mut publication, bytes).err());
    assert_eq!(refused.as_deref(), Some("more than one video track"));
    assert!(!publication.published);
}

#[tokio::test(flavor = "current_thread")]
async fn a_spare_rtmp_audio_track_is_reported_once() {
    let logs = Capture::start();
    let fixture = Fixture::new();
    let mut publication = fixture.begin_kind(SourceKind::Flv);
    for ms in 0..3 {
        publication
            .push_rtmp_audio(ms, &[0x95, 0x01, b'm', b'p', b'4', b'a', 1, 2, 3])
            .expect("a spare track is ignored");
    }
    let logs = logs.text();
    assert_eq!(count(&logs, "more than one audio track"), 1, "{logs}");
}
