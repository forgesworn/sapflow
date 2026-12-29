//! What the health callback says players were sent, with generated media.
use super::*;
use crate::test_support::{LANDSCAPE, PORTRAIT, app, begin, feed};
use sapflow_core::Delivered;
use sapflow_hls::muxer::Entry;

/// One request for a file of the test stream, as a connection makes it.
fn ask(app: &App, method: Method, file: &str) -> Result<(Request, Ask), Response> {
    let ask = Ask {
        head_only: method == Method::Head,
        waited: None,
    };
    let target = format!("/live/event-epochs/{file}");
    Ok((route(app, method, &target)?, ask))
}

fn status(app: &App, method: Method, file: &str) -> &'static str {
    match ask(app, method, file) {
        Ok((request, mut ask)) => answer(app, &request, &mut ask).expect("ready").status,
        Err(refused) => refused.status,
    }
}

/// The files a player at the live edge fetches: every segment in the window
/// from `first`, then the parts of the open one.
fn files(stream: &LiveStream, first: u64) -> Vec<String> {
    let st = stream.lock();
    let m = st.ingest.muxer().expect("muxer");
    let segments = m.entries().iter().filter_map(|e| match e {
        Entry::Segment(s) => Some(s),
        Entry::Gap { .. } => None,
    });
    let mut open = 0;
    let mut files = Vec::new();
    for s in segments {
        open = s.parts.last().map_or(open, |p| p.id + 1);
        if s.id >= first {
            files.push(playlist::segment_name(&st.prefix, s.id));
        }
    }
    files.extend((open..m.next_part_id()).map(|id| playlist::part_name(&st.prefix, id)));
    files
}

fn published(stream: &LiveStream) -> Duration {
    let st = stream.lock();
    st.ingest.muxer().expect("muxer").published_media()
}

/// A health report just after the last one, so whatever was published is
/// enough to count by.
fn report(stream: &LiveStream) -> Delivered {
    let published = published(stream);
    stream.lock().delivery.report(published, Duration::ZERO)
}

#[tokio::test]
async fn players_are_counted_by_the_media_they_are_sent() {
    let (app, _scratch) = app(false);
    let mut publisher = begin(&app);
    feed(&mut publisher, PORTRAIT);
    let stream = publisher.stream.clone();
    let all = files(&stream, 0);
    assert!(all.len() > 1, "{all:?}");
    for file in &all {
        for _ in 0..3 {
            assert_eq!(status(&app, Method::Get, file), "200 OK");
        }
        // Neither of these sends media.
        assert_eq!(status(&app, Method::Head, file), "200 OK");
    }
    for file in ["stream.m3u8", "index.m3u8"] {
        assert_eq!(status(&app, Method::Get, file), "200 OK");
    }
    let prefix = stream.lock().prefix.clone();
    for gone in [
        playlist::segment_name(&prefix, 0),
        playlist::segment_name(&prefix, 9_999),
        playlist::part_name(&prefix, 9_999),
        playlist::segment_name("another", sapflow_hls::muxer::LEADING_GAPS),
    ] {
        assert_eq!(status(&app, Method::Get, &gone), "404 Not Found", "{gone}");
    }
    assert_eq!(
        report(&stream),
        Delivered {
            players: Some(3),
            players_behind: Some(0),
            part_delay_ms: None,
        },
        "the gaps the playlist opened with are not media"
    );
    publisher.end();
}

#[tokio::test]
async fn a_player_well_behind_is_told_apart_across_reconnects() {
    let (app, _scratch) = app(false);
    let mut publisher = begin(&app);
    feed(&mut publisher, PORTRAIT);
    let stream = publisher.stream.clone();
    report(&stream);
    let before = published(&stream);
    // Two seconds each, on a target duration of two.
    for epoch in [LANDSCAPE, PORTRAIT, LANDSCAPE, PORTRAIT, LANDSCAPE] {
        publisher.end();
        publisher = begin(&app);
        feed(&mut publisher, epoch);
    }
    assert!(Arc::ptr_eq(&stream, &publisher.stream), "the same stream");
    let since = published(&stream) - before;
    // As much media as one player needs, all of it from one segment.
    let play = |id: u64| {
        let (file, length) = {
            let st = stream.lock();
            let segment = st.ingest.muxer().expect("muxer").segment(id);
            let length = segment.expect("still served").duration;
            (playlist::segment_name(&st.prefix, id), length)
        };
        for _ in 0..(since.as_secs_f64() / length.as_secs_f64()).round() as u32 {
            assert_eq!(status(&app, Method::Get, &file), "200 OK");
        }
    };
    let newest = {
        let st = stream.lock();
        let m = st.ingest.muxer().expect("muxer");
        m.media_sequence() + m.entries().len() as u64 - 1
    };
    play(sapflow_hls::muxer::LEADING_GAPS);
    play(sapflow_hls::muxer::LEADING_GAPS + 1);
    play(newest);
    let delivered = report(&stream);
    assert_eq!(delivered.players, Some(3));
    assert_eq!(delivered.players_behind, Some(2));
    publisher.end();
}

#[tokio::test]
async fn a_waiting_player_is_counted_once_and_its_delay_kept() {
    let (app, _scratch) = app(false);
    let mut publisher = begin(&app);
    feed(&mut publisher, PORTRAIT);
    let stream = publisher.stream.clone();
    report(&stream);
    let before = published(&stream);
    let (next, file) = {
        let st = stream.lock();
        let next = st.ingest.muxer().expect("muxer").next_part_id();
        (next, playlist::part_name(&st.prefix, next))
    };
    let mut waiting: Vec<_> = (0..100)
        .map(|_| ask(&app, Method::Get, &file).unwrap_or_else(|r| panic!("{}", r.status)))
        .collect();
    for (request, ask) in &mut waiting {
        // Woken for nothing, it waits on.
        for _ in 0..3 {
            assert!(answer(&app, request, ask).is_none());
        }
    }
    publisher.end();
    let mut publisher = begin(&app);
    feed(&mut publisher, LANDSCAPE);
    std::thread::sleep(Duration::from_millis(20));
    for (request, ask) in &mut waiting {
        assert_eq!(answer(&app, request, ask).expect("part").status, "200 OK");
    }
    let span = match stream.lock().ingest.muxer().expect("muxer").part(next) {
        PartLookup::Found(p) => p.span,
        _ => panic!("the part that was waited for"),
    };
    let since = published(&stream) - before;
    let delivered = report(&stream);
    assert_eq!(
        delivered.players,
        Some((100.0 * span.as_secs_f64() / since.as_secs_f64()).round() as u64)
    );
    let delay = delivered.part_delay_ms.expect("players waited");
    assert!((20..10_000).contains(&delay), "{delay} ms");
    // Asked for again, it is there at once.
    assert_eq!(status(&app, Method::Get, &file), "200 OK");
    assert_eq!(report(&stream).part_delay_ms, None);
    publisher.end();
}
