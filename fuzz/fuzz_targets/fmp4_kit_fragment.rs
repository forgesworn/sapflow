//! Fuzz `fmp4_kit::read` fragment parsing (`moof` + `mdat`) and sample-slice
//! bounds checks.
#![no_main]

use libfuzzer_sys::fuzz_target;
use sapflow_hls::fmp4_kit::read::{
    MAX_TRAFS, MAX_TRUNS_PER_TRAF, parse_fragment, parse_fragment_prefix,
};

fn inspect_fragment(frag: &sapflow_hls::fmp4_kit::read::ParsedFragment<'_>, input_len: usize) {
    assert!(frag.track_count() <= MAX_TRAFS);
    assert!(frag.mdat.len() <= input_len);
    let mut trafs = 0usize;
    for traf in frag.tracks() {
        trafs += 1;
        assert!(traf.trun_count() <= MAX_TRUNS_PER_TRAF);
        assert!(frag.track(traf.tfhd.track_id).is_some());
        let mut truns = 0usize;
        for trun in traf.truns() {
            truns += 1;
            let walked = trun.samples().count();
            assert_eq!(walked, trun.sample_count as usize);

            for fallback in [None, Some(0u32)] {
                if let Ok(slices) = frag.sample_slices(traf, trun, fallback) {
                    let default_size = traf.tfhd.default_sample_size.or(fallback);
                    let mut count = 0usize;
                    for (sample, payload) in slices {
                        count += 1;
                        let expected_size = sample
                            .size
                            .or(default_size)
                            .expect("sample_slices validated size")
                            as usize;
                        assert_eq!(payload.len(), expected_size);
                    }
                    assert_eq!(count, trun.sample_count as usize);
                }
            }
        }
        assert_eq!(truns, traf.trun_count());
    }
    assert_eq!(trafs, frag.track_count());
}

fuzz_target!(|data: &[u8]| {
    if let Ok(frag) = parse_fragment(data) {
        let pref = parse_fragment_prefix(data).expect("prefix accepts anything exact accepts");
        assert_eq!(pref.0, frag);
        assert!(pref.1.is_empty());
    }

    if let Ok((frag, rest)) = parse_fragment_prefix(data) {
        assert!(rest.len() <= data.len());
        inspect_fragment(&frag, data.len());
        let used = data.len() - rest.len();
        let (re_parsed, empty) =
            parse_fragment_prefix(&data[..used]).expect("prefix cut re-parses identically");
        assert!(empty.is_empty());
        assert_eq!(re_parsed, frag);
    }
});
