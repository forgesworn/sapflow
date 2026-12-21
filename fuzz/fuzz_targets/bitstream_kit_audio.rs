//! Fuzz `bitstream_kit::aac` (`AudioSpecificConfig`, ADTS) and
//! `bitstream_kit::opus` (TOC, `OpusHead`, `dOps`, ETSI TS 103 428 AUs).
#![no_main]

use libfuzzer_sys::fuzz_target;
use sapflow_hls::bitstream_kit::aac::{
    AacConfig, AdtsFrames, parse_adts_header, write_adts_header,
};
use sapflow_hls::bitstream_kit::opus::{
    OpusDops, OpusHead, OpusTsAus, parse_dops, parse_opus_head, parse_opus_packet,
    parse_opus_ts_descriptor, write_dops, write_opus_head,
};

fuzz_target!(|data: &[u8]| {
    if let Ok(cfg) = AacConfig::from_audio_specific_config(data) {
        let asc = cfg.audio_specific_config();
        let re = AacConfig::from_audio_specific_config(&asc).expect("ASC round-trip");
        assert_eq!(re, cfg);
        let _ = cfg.codec_string();
        let mut hdr = [0u8; 7];
        if write_adts_header(cfg, 4, &mut hdr).is_ok() {
            let mut frame = Vec::with_capacity(11);
            frame.extend_from_slice(&hdr);
            frame.extend_from_slice(&[1, 2, 3, 4]);
            assert_eq!(parse_adts_header(&frame).expect("ADTS round-trip").config, cfg);
        }
    }

    let _ = parse_adts_header(data);
    let mut frames = AdtsFrames::new(data);
    for (hdr, payload) in &mut frames {
        assert_eq!(payload.len(), hdr.frame_len - hdr.header_len);
    }

    if let Ok(pkt) = parse_opus_packet(data) {
        assert!(pkt.samples() <= 5_760);
    }
    if let Ok(head) = parse_opus_head(data) {
        if head.channel_mapping_family == 0 {
            let mut oh = [0u8; 19];
            write_opus_head(head, &mut oh).expect("OpusHead write");
            assert_eq!(parse_opus_head(&oh).expect("OpusHead round-trip"), head);
        }
    }
    if let Ok(dops) = parse_dops(data) {
        if dops.channel_mapping_family == 0 {
            let mut db = [0u8; 11];
            write_dops(dops, &mut db).expect("dOps write");
            assert_eq!(parse_dops(&db).expect("dOps round-trip"), dops);
            let _ = OpusHead::from(dops);
            let _ = OpusDops::from(OpusHead::from(dops));
        }
    }
    let _ = parse_opus_ts_descriptor(data);
    let mut aus = OpusTsAus::new(data);
    for au in &mut aus {
        let _ = parse_opus_packet(au);
    }
});
