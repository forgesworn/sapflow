//! Fuzz `bitstream_kit::h264` and Annex-B/AVCC framing, including SPS, PPS,
//! `avcC` records and `is_direct_avcc` invariants.
#![no_main]

use libfuzzer_sys::fuzz_target;
use sapflow_hls::bitstream_kit::annexb::{AnnexBNals, LengthPrefixedNals, annexb_to_length_prefixed};
use sapflow_hls::bitstream_kit::h264::{
    is_direct_avcc, parse_avcc, parse_pps, parse_sps, write_avcc,
};
use sapflow_hls::codec;

fuzz_target!(|data: &[u8]| {
    let mut sum = 0usize;
    for nal in AnnexBNals::new(data) {
        sum = sum.saturating_add(nal.len());
        if let Ok(sps) = parse_sps(nal) {
            let _ = (sps.pixel_dimensions(), sps.fps(), sps.codec_string());
            let _ = parse_pps(data, &sps);
        }
    }
    assert!(sum <= data.len());

    let _ = codec::access_unit(data);
    for len_size in 1..=4 {
        let mut lp = LengthPrefixedNals::new(data, len_size);
        let mut lp_sum = 0usize;
        for nal in &mut lp {
            lp_sum = lp_sum.saturating_add(nal.len());
        }
        assert!(lp_sum <= data.len());
        let _ = lp.had_error();
        let _ = codec::access_unit_avcc(data, len_size);
        let _ = is_direct_avcc(data, len_size);
    }
    let _ = annexb_to_length_prefixed(data);

    if let Ok(cfg) = parse_avcc(data) {
        assert!((1..=4).contains(&cfg.nal_length_size));
        if let Ok(sps) = parse_sps(cfg.sps) {
            let _ = parse_pps(cfg.pps, &sps);
        }
        if cfg.sps.len() >= 4 && cfg.sps.len() <= usize::from(u16::MAX) && !cfg.pps.is_empty() && cfg.pps.len() <= usize::from(u16::MAX)
            && let Ok(need) = sapflow_hls::bitstream_kit::h264::avcc_encoded_len(cfg.sps, cfg.pps)
        {
            let mut out = vec![0u8; need];
            let written = write_avcc(cfg.sps, cfg.pps, &mut out).expect("exact avcC");
            let re = parse_avcc(written).expect("round-trip avcC");
            assert_eq!((re.sps, re.pps), (cfg.sps, cfg.pps));
        }
    }

    if let Ok(sps) = parse_sps(data) {
        let _ = (sps.pixel_dimensions(), sps.fps(), sps.codec_string());
        for off in [data.len() / 2, 1usize] {
            if let Some((a, b)) = data.split_at_checked(off) {
                let _ = parse_pps(a, &sps);
                let _ = parse_pps(b, &sps);
            }
        }
    }
});
