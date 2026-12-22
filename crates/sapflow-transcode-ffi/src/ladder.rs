use crate::{
    CodecKind, MAX_CONFIG_BYTES, MAX_HEIGHT, MAX_RENDITIONS, MAX_WIDTH, MIN_HEIGHT, MIN_WIDTH,
    RenditionSpec, TranscodeError,
};
use sapflow_hls::bitstream_kit::hevc;
use sapflow_hls::codec::{H264Config, HevcConfig, avc_decoder_config};

const MIN_BITRATE_BPS: u32 = 64_000;
const MAX_BITRATE_BPS: u32 = 200_000_000;
const MAX_FPS: u16 = 240;
const MAX_KEYFRAME_INTERVAL: u16 = 600;
const WIRE_RENDITION_LEN: usize = 12;

/// Validated decoder parameter sets extracted from source `avcC` or `hvcC`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedSourceConfig {
    /// Source video codec.
    pub codec: CodecKind,
    /// Decoded coded width in pixels.
    pub width: u16,
    /// Decoded coded height in pixels.
    pub height: u16,
    /// Length-prefix size in bytes (`1..=4`).
    pub nal_length_size: usize,
    /// Raw Sequence Parameter Set NAL unit.
    pub sps: Vec<u8>,
    /// Raw Picture Parameter Set NAL unit.
    pub pps: Vec<u8>,
    /// Raw Video Parameter Set NAL unit (HEVC only).
    pub vps: Option<Vec<u8>>,
}

/// Validates a source codec configuration record (`avcC` or `hvcC`).
pub fn validate_source_config(
    codec: CodecKind,
    config: &[u8],
) -> Result<ValidatedSourceConfig, TranscodeError> {
    if config.is_empty() {
        return Err(TranscodeError::EmptyConfig);
    }
    if config.len() > MAX_CONFIG_BYTES {
        return Err(TranscodeError::ConfigTooLarge);
    }

    match codec {
        CodecKind::H264 => {
            let (sps, pps, nal_length_size) =
                avc_decoder_config(config).ok_or(TranscodeError::InvalidConfig)?;
            let parsed = H264Config::new(&sps, &pps).ok_or(TranscodeError::InvalidConfig)?;
            if parsed.width < MIN_WIDTH
                || parsed.height < MIN_HEIGHT
                || parsed.width > MAX_WIDTH
                || parsed.height > MAX_HEIGHT
            {
                return Err(TranscodeError::InvalidConfig);
            }
            Ok(ValidatedSourceConfig {
                codec,
                width: parsed.width,
                height: parsed.height,
                nal_length_size,
                sps,
                pps,
                vps: None,
            })
        }
        CodecKind::Hevc => {
            let (parsed_cfg, nal_length_size) =
                HevcConfig::hvcc_decoder_config(config).ok_or(TranscodeError::InvalidConfig)?;
            if parsed_cfg.width < MIN_WIDTH
                || parsed_cfg.height < MIN_HEIGHT
                || parsed_cfg.width > MAX_WIDTH
                || parsed_cfg.height > MAX_HEIGHT
            {
                return Err(TranscodeError::InvalidConfig);
            }
            let raw =
                hevc::parse_hvcc(&parsed_cfg.hvcc).map_err(|_| TranscodeError::InvalidConfig)?;
            Ok(ValidatedSourceConfig {
                codec,
                width: parsed_cfg.width,
                height: parsed_cfg.height,
                nal_length_size,
                sps: raw.sps.to_vec(),
                pps: raw.pps.to_vec(),
                vps: Some(raw.vps.to_vec()),
            })
        }
        CodecKind::Av1 => Err(TranscodeError::UnsupportedCodec),
    }
}

/// Validates target ABR renditions against source geometry and encoder bounds.
pub fn validate_ladder(
    source_width: u16,
    source_height: u16,
    renditions: &[RenditionSpec],
) -> Result<(), TranscodeError> {
    if renditions.is_empty() || renditions.len() > MAX_RENDITIONS {
        return Err(TranscodeError::InvalidLadder);
    }

    let mut seen_ids = [false; 256];
    for r in renditions {
        if r.codec == CodecKind::Av1 {
            return Err(TranscodeError::UnsupportedCodec);
        }
        let slot = &mut seen_ids[usize::from(r.id)];
        if *slot {
            return Err(TranscodeError::InvalidLadder);
        }
        *slot = true;

        if r.width < MIN_WIDTH
            || r.height < MIN_HEIGHT
            || r.width > MAX_WIDTH
            || r.height > MAX_HEIGHT
            || r.width % 2 != 0
            || r.height % 2 != 0
            || r.width > source_width
            || r.height > source_height
        {
            return Err(TranscodeError::InvalidLadder);
        }
        if !(MIN_BITRATE_BPS..=MAX_BITRATE_BPS).contains(&r.bitrate_bps) {
            return Err(TranscodeError::InvalidLadder);
        }
        if r.fps == 0 || r.fps > MAX_FPS {
            return Err(TranscodeError::InvalidLadder);
        }
        if r.keyframe_interval_frames == 0 || r.keyframe_interval_frames > MAX_KEYFRAME_INTERVAL {
            return Err(TranscodeError::InvalidLadder);
        }
    }
    Ok(())
}

/// Decodes a compact wire ladder descriptor and validates all bounds.
///
/// Format:
/// - `byte 0`: source codec tag (`1 = H264`, `2 = HEVC`, `3 = AV1`)
/// - `byte 1..3`: `config_len` (`u16` BE)
/// - `byte 3`: rendition count (`u8`)
/// - `source_config` (`config_len` bytes)
/// - `rendition_count` x 12-byte records:
///   `[id: u8, codec: u8, width: u16 BE, height: u16 BE, bitrate_bps: u32 BE, fps_minus_one: u8, kf_div_or_low: u8]`
///   where `keyframe_interval_frames = u16::from(kf_byte).max(1)` and `allow_b_frames` is bit 7 of codec byte (`0x80` mask, low 7 bits codec).
pub fn decode_wire_ladder(
    bytes: &[u8],
) -> Result<(ValidatedSourceConfig, Vec<RenditionSpec>), TranscodeError> {
    if bytes.len() < 4 || bytes.len() > MAX_CONFIG_BYTES + 256 {
        return Err(TranscodeError::InvalidConfig);
    }
    let src_codec = CodecKind::from_wire(bytes[0]).ok_or(TranscodeError::UnsupportedCodec)?;
    let cfg_len = usize::from(u16::from_be_bytes([bytes[1], bytes[2]]));
    let count = usize::from(bytes[3]);
    if count == 0 || count > MAX_RENDITIONS {
        return Err(TranscodeError::InvalidLadder);
    }
    let renditions_bytes = count
        .checked_mul(WIRE_RENDITION_LEN)
        .ok_or(TranscodeError::InvalidLadder)?;
    let total_need = 4usize
        .checked_add(cfg_len)
        .and_then(|v| v.checked_add(renditions_bytes))
        .ok_or(TranscodeError::InvalidConfig)?;
    if bytes.len() < total_need {
        return Err(TranscodeError::InvalidConfig);
    }

    let cfg_slice = &bytes[4..4 + cfg_len];
    let validated_src = validate_source_config(src_codec, cfg_slice)?;

    let mut renditions = Vec::with_capacity(count);
    let table = &bytes[4 + cfg_len..4 + cfg_len + renditions_bytes];
    for chunk in table.chunks_exact(WIRE_RENDITION_LEN) {
        let id = chunk[0];
        let codec_bits = chunk[1] & 0x7f;
        let allow_b_frames = (chunk[1] & 0x80) != 0;
        let codec = CodecKind::from_wire(codec_bits).ok_or(TranscodeError::UnsupportedCodec)?;
        let width = u16::from_be_bytes([chunk[2], chunk[3]]);
        let height = u16::from_be_bytes([chunk[4], chunk[5]]);
        let bitrate_bps = u32::from_be_bytes([chunk[6], chunk[7], chunk[8], chunk[9]]);
        let fps = u16::from(chunk[10]);
        let keyframe_interval_frames = u16::from(chunk[11]);
        renditions.push(RenditionSpec {
            id,
            codec,
            width,
            height,
            bitrate_bps,
            fps,
            keyframe_interval_frames,
            allow_b_frames,
        });
    }

    validate_ladder(validated_src.width, validated_src.height, &renditions)?;
    Ok((validated_src, renditions))
}
