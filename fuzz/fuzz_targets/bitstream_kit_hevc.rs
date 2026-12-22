//! Fuzz `bitstream_kit::hevc` VPS/SPS/PPS, `hvcC`, Annex-B/HVCC and `is_direct_hvcc`.
#![no_main]

use libfuzzer_sys::fuzz_target;
use sapflow_hls::bitstream_kit::hevc::{
    hvcc_encoded_len, is_direct_hvcc, iter_annexb_nals, iter_length_prefixed_nals, parse_hvcc,
    parse_pps, parse_sps, parse_vps, write_hvcc,
};

fuzz_target!(|data: &[u8]| {
    let mut vps_b = None;
    let mut sps_b = None;
    let mut pps_b = None;
    for (hdr, nal) in iter_annexb_nals(data) {
        let _ = (hdr.is_irap(), hdr.is_vcl());
        let _ = parse_vps(nal);
        if let Ok(sps) = parse_sps(nal) {
            let _ = (sps.pixel_dimensions(), sps.fps(), sps.codec_string(b"hvc1"));
            sps_b.get_or_insert(nal);
        }
        let _ = parse_pps(nal);
        if hdr.unit_type == sapflow_hls::bitstream_kit::hevc::nal_type::VPS {
            vps_b.get_or_insert(nal);
        } else if hdr.unit_type == sapflow_hls::bitstream_kit::hevc::nal_type::PPS {
            pps_b.get_or_insert(nal);
        }
    }
    if let (Some(v), Some(s), Some(p)) = (vps_b, sps_b, pps_b)
        && let Ok(need) = hvcc_encoded_len(v, s, p)
    {
        let mut buf = vec![0u8; need];
        if let Ok(written) = write_hvcc(v, s, p, true, &mut buf) {
            let parsed = parse_hvcc(written).expect("round-trip hvcC");
            assert_eq!((parsed.vps, parsed.sps, parsed.pps), (v, s, p));
        }
    }

    for len_size in 1..=4 {
        for (hdr, _) in iter_length_prefixed_nals(data, len_size) {
            let _ = (hdr.unit_type, hdr.is_irap());
        }
        let _ = is_direct_hvcc(data, len_size);
    }

    if let Ok(cfg) = parse_hvcc(data) {
        assert!((1..=4).contains(&cfg.nal_length_size));
        let _ = cfg.ptl.codec_string(b"hvc1");
        let _ = parse_vps(cfg.vps);
        let _ = parse_sps(cfg.sps);
        let _ = parse_pps(cfg.pps);
    }

    let _ = parse_vps(data);
    if let Ok(sps) = parse_sps(data) {
        let _ = (sps.pixel_dimensions(), sps.fps());
    }
    let _ = parse_pps(data);
});
