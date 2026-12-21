//! Fuzz `mpegts_kit` 188-byte packet writers (`write_pat`, `write_pmt`,
//! `write_pcr`, `write_pes_start`, `write_pes_continuation`, `write_null_packet`)
//! and verify every accepted packet round-trips cleanly through `Packet::parse`.
#![no_main]

use libfuzzer_sys::fuzz_target;
use sapflow_client::mpegts_kit::crc::crc32_mpeg2;
use sapflow_client::mpegts_kit::psi::{parse_pat_payload, parse_pmt_payload};
use sapflow_client::mpegts_kit::{
    ContinuityCounter, Packet, PacketHeader, PatEntry, Pcr, PesHeader, Pid, PmtStream,
    ScramblingControl, StartAdaptation, StreamId, StreamType, TS_PACKET_SIZE, Timestamp,
    push_pes_continuation, push_pes_start, write_null_packet, write_pat, write_pcr,
    write_pes_continuation, write_pes_start, write_pmt,
};

fuzz_target!(|data: &[u8]| {
    if data.len() < 16 {
        return;
    }
    let mode = data[0] % 6;
    let pid = Pid::from_masked(u16::from_be_bytes([data[1], data[2]]));
    let mut hdr = PacketHeader {
        transport_error_indicator: data[3] & 0x80 != 0,
        payload_unit_start_indicator: data[3] & 0x40 != 0,
        transport_priority: data[3] & 0x20 != 0,
        pid,
        scrambling: ScramblingControl::from_bits(data[3] >> 2),
        continuity_counter: ContinuityCounter::from_u8(data[3] & 0x0f).unwrap_or_default(),
    };
    let version = data[4] & 0x1f;
    let payload = &data[16..];

    let mut pkt = [0u8; TS_PACKET_SIZE];
    match mode {
        0 => {
            write_null_packet(&mut pkt);
            let parsed = Packet::parse(&pkt).expect("null packet parses");
            assert_eq!(parsed.header.pid, Pid::NULL);
        }
        1 => {
            let entry = PatEntry {
                program_number: u16::from_be_bytes([data[5], data[6]]),
                pid: Pid::from_masked(u16::from_be_bytes([data[7], data[8]])),
            };
            if write_pat(&mut pkt, hdr, u16::from_be_bytes([data[9], data[10]]), version, &[entry]).is_ok() {
                let parsed = Packet::parse(&pkt).expect("pat parses");
                let pat = parse_pat_payload(parsed.payload.expect("payload"), true).expect("valid pat");
                assert_eq!(pat.version_number, version);
                assert_eq!(pat.entries().next(), Some(entry));
            }
        }
        2 => {
            let es_pid = Pid::from_masked(u16::from_be_bytes([data[5], data[6]]));
            let raw_st = data[7];
            let desc_len = usize::from(data[8]).min(payload.len());
            let descs = &payload[..desc_len];
            let stream = PmtStream {
                stream_type: StreamType::classify(raw_st, descs),
                raw_stream_type: raw_st,
                pid: es_pid,
                descriptors: descs,
            };
            let pcr_pid = Pid::new(u16::from_be_bytes([data[9], data[10]]));
            if write_pmt(
                &mut pkt,
                hdr,
                u16::from_be_bytes([data[11], data[12]]),
                version,
                pcr_pid,
                &[stream],
            )
            .is_ok()
            {
                let parsed = Packet::parse(&pkt).expect("pmt parses");
                let pmt = parse_pmt_payload(parsed.payload.expect("payload"), true);
                if crc32_mpeg2(&pkt[5..]) != 0 && let Ok(pmt) = pmt {
                    assert_eq!(pmt.version_number, version);
                }
            }
        }
        3 => {
            let pcr_val = u64::from_le_bytes(data[5..13].try_into().unwrap());
            let pcr = Pcr::from_27mhz(pcr_val);
            let disc = data[13] & 1 != 0;
            let ra = data[13] & 2 != 0;
            if write_pcr(&mut pkt, hdr, disc, ra, pcr).is_ok() {
                assert_eq!(pkt[10] & 0x7e, 0x7e);
                let parsed = Packet::parse(&pkt).expect("pcr parses");
                let af = parsed.adaptation.expect("adaptation");
                assert_eq!(af.pcr, Some(pcr));
                assert_eq!(af.discontinuity_indicator, disc);
                assert_eq!(af.random_access_indicator, ra);
            }
        }
        4 => {
            let take = usize::from(data[5]).min(payload.len());
            hdr.payload_unit_start_indicator = false;
            let mut vec_out = vec![0xab];
            let stack_res = write_pes_continuation(&mut pkt, hdr, &payload[..take]);
            let vec_res = push_pes_continuation(&mut vec_out, hdr, &payload[..take]);
            assert_eq!(stack_res, vec_res);
            if stack_res.is_ok() {
                assert_eq!(&vec_out[1..], &pkt);
                let parsed = Packet::parse(&pkt).expect("continuation parses");
                assert!(!parsed.header.payload_unit_start_indicator);
                assert_eq!(parsed.payload, Some(&payload[..take]));
            } else {
                assert_eq!(vec_out, vec![0xab]);
            }
        }
        _ => {
            let sid = StreamId::new(data[5]);
            let pes = PesHeader {
                stream_id: sid,
                priority: data[6] & 1 != 0,
                data_alignment_indicator: data[6] & 2 != 0,
                copyright: data[6] & 4 != 0,
                original_or_copy: data[6] & 8 != 0,
                pts: (data[6] & 0x10 != 0)
                    .then(|| Timestamp::from_wrapped(u64::from_le_bytes(data[7..15].try_into().unwrap()))),
                dts: (data[6] & 0x30 == 0x30)
                    .then(|| Timestamp::from_wrapped(u64::from_be_bytes(data[7..15].try_into().unwrap()))),
                escr: None,
                header_data_length: data[15] & 0x1f,
            };
            let take = usize::from(data[14]).min(payload.len());
            let body = &payload[..take];
            let declared = if data[6] & 0x40 != 0 {
                0
            } else {
                let opt = pes.encoded_len().saturating_sub(6);
                (opt + body.len()) as u16
            };
            let adapt = (data[6] & 0x80 != 0).then_some(StartAdaptation {
                discontinuity: data[4] & 0x40 != 0,
                random_access: data[4] & 0x80 != 0,
                pcr: None,
            });
            let mut vec_out = vec![0xcd];
            let stack_res = write_pes_start(&mut pkt, hdr, adapt, &pes, declared, body);
            let vec_res = push_pes_start(&mut vec_out, hdr, adapt, &pes, declared, body);
            assert_eq!(stack_res, vec_res);
            if stack_res.is_ok() {
                assert_eq!(&vec_out[1..], &pkt);
                let parsed = Packet::parse(&pkt).expect("pes start parses");
                assert!(parsed.header.payload_unit_start_indicator);
                let out_pes = PesHeader::parse(parsed.payload.expect("payload")).expect("valid pes");
                assert_eq!(out_pes.header.stream_id, sid);
                assert_eq!(out_pes.payload, body);
            } else {
                assert_eq!(vec_out, vec![0xcd]);
            }
        }
    }
});
