//! Fuzz `fmp4_kit::read` initialisation segment parsing (`ftyp` + `moov`)
//! with strict nesting, box-count and length-prefix invariants.
#![no_main]

use libfuzzer_sys::fuzz_target;
use sapflow_hls::fmp4_kit::read::{MAX_TRACKS, TrackCodec, parse_init, parse_init_prefix};

fn inspect_init(init: &sapflow_hls::fmp4_kit::read::ParsedInit<'_>) {
    assert!(init.ftyp.compatible_brands.len().is_multiple_of(4));
    assert!(init.track_count() <= MAX_TRACKS);
    let mut counted = 0usize;
    for track in init.tracks() {
        counted += 1;
        assert!(init.track(track.track_id).is_some());
        let _ = init.track_defaults(track.track_id);
        match track.codec {
            TrackCodec::Avc(cfg) => {
                assert!(!cfg.raw.is_empty());
                assert!((1..=4).contains(&cfg.nal_length_size));
            }
            TrackCodec::Hevc(cfg) => {
                assert!(!cfg.raw.is_empty());
                assert!((1..=4).contains(&cfg.nal_length_size));
            }
            TrackCodec::Av1(cfg) => {
                assert!(!cfg.raw.is_empty());
            }
            TrackCodec::Aac(cfg) => {
                let _ = (
                    cfg.channels,
                    cfg.sample_rate_entry,
                    cfg.object_type_indication,
                );
                let _ = cfg.audio_specific_config.len();
            }
            TrackCodec::Opus(cfg) => {
                assert!(cfg.channels > 0);
            }
            TrackCodec::Unknown(kind) => {
                let _ = kind;
            }
        }
    }
    assert_eq!(counted, init.track_count());
    let _ = init.defaults().count();
}

fuzz_target!(|data: &[u8]| {
    if let Ok(init) = parse_init(data) {
        let pref = parse_init_prefix(data).expect("prefix accepts anything exact accepts");
        assert_eq!(pref.0, init);
        assert!(pref.1.is_empty());
    }

    if let Ok((init, rest)) = parse_init_prefix(data) {
        assert!(rest.len() <= data.len());
        inspect_init(&init);
        let used = data.len() - rest.len();
        let exact = parse_init(&data[..used]).expect("prefix cut re-parses as exact init");
        assert_eq!(exact, init);
    }
});
