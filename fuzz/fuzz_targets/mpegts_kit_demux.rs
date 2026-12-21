//! Fuzz `mpegts_kit` packet/PSI/PES parsers and stateful `Demuxer` with
//! bounded budgets, arbitrary chunk alignments, transport gaps, and terminal finish.
#![no_main]

use libfuzzer_sys::fuzz_target;
use sapflow_hls::mpegts_kit::psi::{parse_pat_payload, parse_pmt_payload};
use sapflow_hls::mpegts_kit::{
    DemuxConfig, DemuxError, DemuxEvent, Demuxer, Packet, PesHeader, TS_PACKET_SIZE,
};

fuzz_target!(|data: &[u8]| {
    if data.len() >= TS_PACKET_SIZE {
        let pkt_bytes: &[u8; TS_PACKET_SIZE] = &data[..TS_PACKET_SIZE].try_into().unwrap();
        if let Ok(pkt) = Packet::parse(pkt_bytes)
            && let Some(payload) = pkt.payload
        {
            let _ = parse_pat_payload(payload, pkt.header.payload_unit_start_indicator);
            let _ = parse_pmt_payload(payload, pkt.header.payload_unit_start_indicator);
            if pkt.header.payload_unit_start_indicator {
                let _ = PesHeader::parse(payload);
            }
        }
    }

    let Some((&ctrl, rest)) = data.split_first() else {
        return;
    };
    let max_pes = if ctrl & 0x80 != 0 {
        4096
    } else {
        8 * 1024 * 1024
    };
    let cfg = DemuxConfig {
        max_input_bytes: 8 * 1024 * 1024,
        max_pes_bytes: max_pes,
        max_pending_pes_bytes: max_pes * 2,
        max_reusable_pes_capacity: 64 * 1024,
        defer_bounded_pes_flush: ctrl & 0x10 != 0,
    };
    let chunk_len = usize::from((ctrl & 0x3f).max(1)) * 7;
    let gap_step = if ctrl & 0x40 != 0 { Some(3usize) } else { None };

    let mut demux = Demuxer::new(cfg);
    for (idx, chunk) in rest.chunks(chunk_len).enumerate() {
        if gap_step.is_some_and(|s| idx > 0 && idx % s == 0) {
            demux.transport_gap();
            assert_eq!(demux.pending_bytes(), 0);
        }
        match demux.push(chunk, |ev| -> Result<(), ()> {
            match ev {
                DemuxEvent::Pes(pes) => {
                    assert!(pes.data.len() <= cfg.max_pes_bytes);
                }
                DemuxEvent::Program(tbl) => {
                    let _ = (tbl.program_number, tbl.streams.len());
                }
                DemuxEvent::Reset { .. } | DemuxEvent::PacketDropped => {}
            }
            Ok(())
        }) {
            Ok(()) => assert!(demux.pending_bytes() <= cfg.max_pending_pes_bytes),
            Err(DemuxError::LimitExceeded) => {
                assert!(demux.is_failed());
                assert_eq!(demux.pending_bytes(), 0);
                break;
            }
            Err(DemuxError::Finished | DemuxError::Callback(())) => break,
        }
    }
    let trim = ctrl & 0x20 != 0;
    let _ = demux.finish(trim, |_| Ok::<(), ()>(()));
    assert_eq!(demux.pending_bytes(), 0);
    assert!(demux.is_terminal());
    assert_eq!(
        demux.push(b"\x47", |_| Ok::<(), ()>(())),
        Err(DemuxError::Finished)
    );
});
