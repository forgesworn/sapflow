//! Differential verification of `sapflow_hls::mpegts_kit` against `mpeg2ts` and FFmpeg.

use std::collections::BTreeMap;

use mpeg2ts::pes::{PesPacketReader, ReadPesPacket};
use mpeg2ts::ts::payload::{Bytes as RefBytes, Pat, Pes, Pmt};
use mpeg2ts::ts::{
    AdaptationField, ContinuityCounter as RefCc, EsInfo, Pid as RefPid, ProgramAssociation,
    ReadTsPacket, TransportScramblingControl, TsHeader, TsPacket, TsPacketWriter, TsPayload,
    VersionNumber, WriteTsPacket,
};

use crate::mpegts_kit::{
    ClockUnwrapper, ContinuityCounter, DemuxError, DemuxEvent, Demuxer, Packet, PacketHeader,
    PatEntry, Pcr, PesHeader, Pid, PmtStream, StreamId, StreamType, TS_PACKET_SIZE, Timestamp,
    write_pat, write_pcr, write_pes_continuation, write_pes_start, write_pmt,
};

#[derive(Debug, Clone, PartialEq, Eq)]
struct PesRecord {
    stream_id: u8,
    pts: Option<u64>,
    dts: Option<u64>,
    data: Vec<u8>,
}

fn mpeg2ts_demux_all(bytes: &[u8]) -> Result<Vec<PesRecord>, String> {
    let mut reader = PesPacketReader::new(mpeg2ts::ts::TsPacketReader::new(bytes));
    let mut out = Vec::new();
    loop {
        match reader.read_pes_packet() {
            Ok(Some(pes)) => out.push(PesRecord {
                stream_id: pes.header.stream_id.as_u8(),
                pts: pes.header.pts.map(|t| t.as_u64()),
                dts: pes.header.dts.map(|t| t.as_u64()),
                data: pes.data,
            }),
            Ok(None) => return Ok(out),
            Err(err) => return Err(format!("{err:?}")),
        }
    }
}

fn kit_demux_chunked(
    bytes: &[u8],
    chunk_size: usize,
) -> (Vec<PesRecord>, Option<Vec<StreamType>>, u64) {
    let mut demux = Demuxer::with_defaults();
    let mut out = Vec::new();
    let mut program = None;
    let mut push_pes = |pes: crate::mpegts_kit::PesPacket<'_>| {
        out.push(PesRecord {
            stream_id: pes.header.stream_id.as_u8(),
            pts: pes.header.pts.map(Timestamp::as_u64),
            dts: pes.header.dts.map(Timestamp::as_u64),
            data: pes.data.to_vec(),
        });
    };
    for chunk in bytes.chunks(chunk_size.max(1)) {
        demux
            .push(chunk, |ev| -> Result<(), ()> {
                match ev {
                    DemuxEvent::Program(tbl) => {
                        program = Some(tbl.streams.iter().map(|s| s.stream_type).collect());
                    }
                    DemuxEvent::Pes(pes) => push_pes(pes),
                    DemuxEvent::Reset { .. } | DemuxEvent::PacketDropped => {}
                }
                Ok(())
            })
            .expect("demux push");
    }
    demux
        .finish(false, |ev| -> Result<(), ()> {
            if let DemuxEvent::Pes(pes) = ev {
                push_pes(pes);
            }
            Ok(())
        })
        .expect("demux finish");
    (out, program, demux.dropped_packets())
}

#[test]
fn fixtures_match_mpeg2ts_pes_for_pes_across_alignments() {
    for (fixture, has_unbounded_final_video) in [
        (
            &include_bytes!("../tests/fixtures/audio-48k-mono.ts")[..],
            false,
        ),
        (
            &include_bytes!("../tests/fixtures/audio-44k1-stereo.ts")[..],
            false,
        ),
        (&include_bytes!("../tests/fixtures/testsrc-3s.ts")[..], true),
    ] {
        let mut expected = mpeg2ts_demux_all(fixture).expect("mpeg2ts reference");
        if has_unbounded_final_video {
            // mpeg2ts flushes the incomplete final unbounded video PES at EOF,
            // whereas mpegts-kit intentionally discards unbounded video tails at EOF.
            let last_video = expected
                .iter()
                .rposition(|p| (0xe0..=0xef).contains(&p.stream_id))
                .expect("video PES in fixture");
            expected.remove(last_video);
        }
        for chunk in [1, 7, 187, 188, 1316, fixture.len()] {
            let (actual, program, dropped) = kit_demux_chunked(fixture, chunk);
            assert_eq!(dropped, 0, "chunk={chunk}");
            assert!(program.is_some(), "PMT seen, chunk={chunk}");
            assert_eq!(actual, expected, "chunk={chunk}");
        }
    }
}

#[test]
fn writers_match_mpeg2ts_wire_bytes_on_pat_pmt_pcr_and_pes() {
    let pmt_pid = Pid::new(0x1000).expect("pmt pid");
    let ref_pmt_pid = RefPid::new(0x1000).expect("ref pmt pid");
    let vid_pid = Pid::new(0x100).expect("vid pid");
    let aud_pid = Pid::new(0x101).expect("aud pid");
    let ref_vid_pid = RefPid::new(0x100).expect("ref vid pid");
    let ref_aud_pid = RefPid::new(0x101).expect("ref aud pid");

    // PAT section + CRC + mpeg2ts reader parity
    let mut pat_kit = [0u8; TS_PACKET_SIZE];
    write_pat(
        &mut pat_kit,
        PacketHeader::new(Pid::PAT),
        1,
        3,
        &[PatEntry {
            program_number: 1,
            pid: pmt_pid,
        }],
    )
    .expect("write pat");
    let mut pat_ref = Vec::new();
    TsPacketWriter::new(&mut pat_ref)
        .write_ts_packet(&TsPacket {
            header: TsHeader {
                transport_error_indicator: false,
                transport_priority: false,
                pid: RefPid::new(0).expect("pat pid"),
                transport_scrambling_control: TransportScramblingControl::NotScrambled,
                continuity_counter: RefCc::new(),
            },
            adaptation_field: None,
            payload: Some(TsPayload::Pat(Pat {
                transport_stream_id: 1,
                version_number: VersionNumber::from_u8(3).expect("ver"),
                table: vec![ProgramAssociation {
                    program_num: 1,
                    program_map_pid: ref_pmt_pid,
                }],
            })),
        })
        .expect("ref pat");
    assert_eq!(&pat_kit[5..21], &pat_ref[pat_ref.len() - 16..]);

    // PMT section + CRC + mpeg2ts reader parity
    let mut pmt_kit = [0u8; TS_PACKET_SIZE];
    write_pmt(
        &mut pmt_kit,
        PacketHeader::new(pmt_pid),
        1,
        4,
        Some(vid_pid),
        &[
            PmtStream::new(StreamType::H264, vid_pid, &[]),
            PmtStream::new(StreamType::AdtsAac, aud_pid, &[]),
        ],
    )
    .expect("write pmt");
    let mut pmt_ref = Vec::new();
    TsPacketWriter::new(&mut pmt_ref)
        .write_ts_packet(&TsPacket {
            header: TsHeader {
                transport_error_indicator: false,
                transport_priority: false,
                pid: ref_pmt_pid,
                transport_scrambling_control: TransportScramblingControl::NotScrambled,
                continuity_counter: RefCc::new(),
            },
            adaptation_field: None,
            payload: Some(TsPayload::Pmt(Pmt {
                program_num: 1,
                pcr_pid: Some(ref_vid_pid),
                version_number: VersionNumber::from_u8(4).expect("ver"),
                program_info: vec![],
                es_info: vec![
                    EsInfo {
                        stream_type: mpeg2ts::es::StreamType::H264,
                        elementary_pid: ref_vid_pid,
                        descriptors: vec![],
                    },
                    EsInfo {
                        stream_type: mpeg2ts::es::StreamType::AdtsAac,
                        elementary_pid: ref_aud_pid,
                        descriptors: vec![],
                    },
                ],
            })),
        })
        .expect("ref pmt");
    assert_eq!(&pmt_kit[5..31], &pmt_ref[pmt_ref.len() - 26..]);
    let mut psi_stream = Vec::with_capacity(TS_PACKET_SIZE * 2);
    psi_stream.extend_from_slice(&pat_kit);
    psi_stream.extend_from_slice(&pmt_kit);
    let mut psi_reader = mpeg2ts::ts::TsPacketReader::new(&psi_stream[..]);
    let parsed_pat = psi_reader
        .read_ts_packet()
        .expect("read pat")
        .expect("pat packet");
    assert!(matches!(parsed_pat.payload, Some(TsPayload::Pat(_))));
    let parsed_pmt = psi_reader
        .read_ts_packet()
        .expect("read pmt")
        .expect("pmt packet");
    assert!(matches!(parsed_pmt.payload, Some(TsPayload::Pmt(_))));

    // PCR byte parity (mpeg2ts leaves reserved bits zero; mpegts-kit sets 0x7e)
    let mut pcr_kit = [0u8; TS_PACKET_SIZE];
    write_pcr(
        &mut pcr_kit,
        PacketHeader::new(vid_pid),
        true,
        false,
        Pcr::from_90khz(123_456),
    )
    .expect("write pcr");
    let mut pcr_ref = Vec::new();
    TsPacketWriter::new(&mut pcr_ref)
        .write_ts_packet(&TsPacket {
            header: TsHeader {
                transport_error_indicator: false,
                transport_priority: false,
                pid: ref_vid_pid,
                transport_scrambling_control: TransportScramblingControl::NotScrambled,
                continuity_counter: RefCc::new(),
            },
            adaptation_field: Some(AdaptationField {
                discontinuity_indicator: true,
                random_access_indicator: false,
                es_priority_indicator: false,
                pcr: Some(mpeg2ts::time::ClockReference::new(123_456 * 300).expect("cr")),
                opcr: None,
                splice_countdown: None,
                transport_private_data: vec![],
                extension: None,
            }),
            payload: None,
        })
        .expect("ref pcr");
    pcr_ref[10] |= 0x7e;
    assert_eq!(pcr_kit.as_slice(), pcr_ref.as_slice());

    // PES start + continuation parity
    for is_small_bounded_audio in [false, true] {
        let payload = if is_small_bounded_audio {
            &[1u8, 2, 3, 4][..]
        } else {
            &[0x65u8; 40][..]
        };
        let mut pes_kit = [0u8; TS_PACKET_SIZE];
        let pes_hdr = PesHeader {
            stream_id: StreamId::new(if is_small_bounded_audio { 0xc0 } else { 0xe0 }),
            priority: false,
            data_alignment_indicator: true,
            copyright: false,
            original_or_copy: true,
            pts: Timestamp::new(90_000),
            dts: (!is_small_bounded_audio).then(|| Timestamp::new(87_000).expect("dts")),
            escr: None,
            header_data_length: 0,
        };
        let declared = if is_small_bounded_audio { 12 } else { 0 };
        write_pes_start(
            &mut pes_kit,
            PacketHeader::new(vid_pid),
            None,
            &pes_hdr,
            declared,
            payload,
        )
        .expect("write pes start");
        let mut pes_ref = Vec::new();
        TsPacketWriter::new(&mut pes_ref)
            .write_ts_packet(&TsPacket {
                header: TsHeader {
                    transport_error_indicator: false,
                    transport_priority: false,
                    pid: ref_vid_pid,
                    transport_scrambling_control: TransportScramblingControl::NotScrambled,
                    continuity_counter: RefCc::new(),
                },
                adaptation_field: None,
                payload: Some(TsPayload::PesStart(Pes {
                    header: mpeg2ts::pes::PesHeader {
                        stream_id: mpeg2ts::es::StreamId::new(if is_small_bounded_audio {
                            0xc0
                        } else {
                            0xe0
                        }),
                        priority: false,
                        data_alignment_indicator: true,
                        copyright: false,
                        original_or_copy: true,
                        pts: Some(mpeg2ts::time::Timestamp::new(90_000).expect("pts")),
                        dts: (!is_small_bounded_audio)
                            .then(|| mpeg2ts::time::Timestamp::new(87_000).expect("dts")),
                        escr: None,
                    },
                    pes_packet_len: declared,
                    data: RefBytes::new(payload).expect("ref bytes"),
                })),
            })
            .expect("ref pes start");
        assert_eq!(pes_kit.as_slice(), pes_ref.as_slice());

        let mut cont_kit = [0u8; TS_PACKET_SIZE];
        let mut hdr = PacketHeader::new(vid_pid);
        hdr.continuity_counter = ContinuityCounter::from_u8(1).expect("cc");
        write_pes_continuation(&mut cont_kit, hdr, payload).expect("write cont");
        let pkt = Packet::parse(&cont_kit).expect("parse cont");
        assert_eq!(pkt.payload, Some(payload));
    }
}

#[test]
fn multi_codec_pmt_and_33bit_wrap_are_parsed_cleanly() {
    let pmt_pid = Pid::new(0x1000).expect("pmt");
    let vid_pid = Pid::new(0x100).expect("vid");
    let aud_pid = Pid::new(0x101).expect("aud");
    let av1_pid = Pid::new(0x102).expect("av1");

    let mut wire = Vec::new();
    let mut pkt = [0u8; TS_PACKET_SIZE];
    write_pat(
        &mut pkt,
        PacketHeader::new(Pid::PAT),
        1,
        0,
        &[PatEntry {
            program_number: 1,
            pid: pmt_pid,
        }],
    )
    .expect("pat");
    wire.extend_from_slice(&pkt);
    write_pmt(
        &mut pkt,
        PacketHeader::new(pmt_pid),
        1,
        0,
        Some(vid_pid),
        &[
            PmtStream::new(StreamType::Hevc, vid_pid, &[]),
            PmtStream::new(
                StreamType::Opus,
                aud_pid,
                &[0x05, 4, b'O', b'p', b'u', b's'],
            ),
            PmtStream::new(StreamType::Av1, av1_pid, &[0x05, 4, b'A', b'V', b'0', b'1']),
        ],
    )
    .expect("pmt");
    wire.extend_from_slice(&pkt);

    let mut demux = Demuxer::with_defaults();
    let mut by_pid = BTreeMap::new();
    demux
        .push(&wire, |ev| -> Result<(), ()> {
            if let DemuxEvent::Program(tbl) = ev {
                for s in &tbl.streams {
                    by_pid.insert(s.pid.as_u16(), s.stream_type);
                }
            }
            Ok(())
        })
        .expect("push");
    assert_eq!(by_pid.get(&0x100), Some(&StreamType::Hevc));
    assert_eq!(by_pid.get(&0x101), Some(&StreamType::Opus));
    assert_eq!(by_pid.get(&0x102), Some(&StreamType::Av1));

    let mut unwrapper = ClockUnwrapper::new();
    let t0 = unwrapper.unwrap((1 << 33) - 90);
    let t1 = unwrapper.unwrap(90);
    assert_eq!(t1 - t0, 180);

    // Ensure LimitExceeded stays sticky when input exceeds 8 MiB.
    let mut big = Demuxer::with_defaults();
    assert_eq!(
        big.push(&vec![0u8; 8 * 1024 * 1024 + 1], |_| Ok::<(), ()>(())),
        Err(DemuxError::LimitExceeded)
    );
}
