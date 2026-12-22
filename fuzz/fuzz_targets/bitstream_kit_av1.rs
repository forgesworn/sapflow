//! Fuzz `bitstream_kit::av1` OBU framing, Sequence Header, frame sync and `av1C`.
#![no_main]

use libfuzzer_sys::fuzz_target;
use sapflow_hls::bitstream_kit::av1::{
    Obus, av1c_encoded_len, inspect_temporal_unit, parse_av1c, parse_sequence_header, read_leb128,
    strip_temporal_delimiters, write_av1c,
};

fuzz_target!(|data: &[u8]| {
    let _ = read_leb128(data);
    for obu in Obus::new(data) {
        if let Ok(seq) = parse_sequence_header(obu.payload) {
            assert!(seq.width > 0 && seq.height > 0);
            let _ = seq.codec_string();
        }
    }
    let _ = inspect_temporal_unit(data, None);
    let _ = strip_temporal_delimiters(data);
    if let Ok(cfg) = parse_av1c(data) {
        assert!(cfg.sequence_header.width > 0 && cfg.sequence_header.height > 0);
        if let Ok(need) = av1c_encoded_len(cfg.sequence_header_obu) {
            let mut out = vec![0u8; need];
            let written = write_av1c(&cfg.sequence_header, cfg.sequence_header_obu, &mut out)
                .expect("exact av1C");
            let re = parse_av1c(written).expect("round-trip av1C");
            assert_eq!(re.sequence_header, cfg.sequence_header);
        }
    }
    let _ = parse_sequence_header(data);
});
