//! Every small parser that sees input from outside.
#![no_main]
use libfuzzer_sys::fuzz_target;
use sapflow_core::{PublishRequest, recording};
use sapflow_hls::codec::{self, AacConfig};
use sapflow_hls::playlist;

fuzz_target!(|data: &[u8]| {
    let s = String::from_utf8_lossy(data);
    if let Ok(request) = PublishRequest::parse_srt_stream_id(&s) {
        assert!(s.len() <= 512);
        if let Some(attempt) = request.connection_attempt_id {
            assert!(s.starts_with("#!::"));
            assert_eq!(attempt.as_str().len(), 32);
            assert!(
                attempt
                    .as_str()
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            );
        }
    }
    if let Some((app, key)) = s.split_once('\n') {
        let _ = PublishRequest::parse_rtmp(app, key);
    }
    let _ = playlist::parse_chunk("abc", &s);
    let _ = playlist::parse_blocking_query(Some(&s));
    let _ = recording::parse_age(&s);
    let _ = recording::is_recording_name(&s);
    if let Some(path) = sapflow_core::StreamPath::parse("live/event-fuzz-recording")
        && let Some(file) = recording::scoped_recording_file(&path, 1, &s)
    {
        assert!(recording::is_recording_name(
            file.rsplit('/').next().expect("generated file name")
        ));
    }
    let audio = AacConfig::from_audio_specific_config(data);
    if let Some((sps, pps, _)) = codec::avc_decoder_config(data)
        && let Some(video) = codec::H264Config::new(&sps, &pps)
    {
        assert!(!sapflow_hls::fmp4::init_segment(&video, audio.as_ref()).is_empty());
    }
    let _ = codec::adts_frames(data);
    let _ = codec::access_unit(data);
    for n in 1..=4 {
        let _ = codec::access_unit_avcc(data, n);
    }
    if data.len() > 4 {
        // Give raw SPS input a distinct PPS header so it can reach the SPS parser.
        let _ = codec::H264Config::new(data, &[0x68]);
    }
});
