//! FLV tag bodies (as RTMP carries them) in, muxer out.
//!
//! The RTMP session itself is the server's business; this is the media part:
//! the AVC and AAC tag headers (a few bytes each) and their sequence headers.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::time::SystemTime;

use bytes::{Buf, Bytes, BytesMut};

use crate::TrackSet;
use crate::codec::{self, AacConfig, Av1Config, HevcConfig, OpusConfig, VideoConfig};
use crate::ingest::{EsIngest, IngestError};
use crate::muxer::{Muxer, MuxerConfig, Update};

const CODEC_AVC: u8 = 7;
const SOUND_AAC: u8 = 10;
const SOUND_EX_HEADER: u8 = 9;
/// Enhanced RTMP packet types for tracks beyond the first.
const EX_AUDIO_MULTITRACK: u8 = 5;
const EX_VIDEO_MULTITRACK: u8 = 6;
/// A short contiguous AAC lead while waiting for this connection's IDR.
/// The total payload budget stays at 8 KiB, even for a very late picture.
const MAX_LEAD_PACKETS: usize = 8;
const MAX_LEAD_BYTES: usize = 8192;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum FlvAudioCodec {
    #[default]
    Aac,
    Opus,
}

/// One RTMP publisher's media.
pub struct FlvIngest {
    es: EsIngest,
    nal_length_size: usize,
    hevc_length_size: usize,
    audio_codec: FlvAudioCodec,
    last_ms: Option<u32>,
    /// Milliseconds on a 64-bit timeline (RTMP timestamps wrap at 2^32).
    base: i64,
    /// Whether all accepted raw ASC headers can safely describe 1024-sample
    /// AAC-only frames. A late declaration cannot erase unsupported flags.
    audio_only_asc_compatible: Option<bool>,
    mixed_lc: bool,
    lead: VecDeque<(i64, Bytes)>,
    /// A borderline stale lead is provisional until the next AAC proves
    /// the IDR rounded one millisecond past that frame.
    rounded_idr: Option<(i64, SystemTime)>,
    keyframe: BytesMut,
    /// Nonempty raw AAC units offered, including those still provisional.
    /// Both counters start at the previous connection's sealed audio count.
    offered: Option<u64>,
    acknowledged: u64,
    h264_aac_only: bool,
    spare_audio_reported: bool,
}

impl FlvIngest {
    /// Refuses HEVC and AV1 as unsupported video and ignores Opus.
    #[must_use]
    pub fn with_h264_aac_only(mut self, enabled: bool) -> Self {
        self.h264_aac_only = enabled;
        self
    }

    /// Starts FLV ingest with a shared encoded-backing budget.
    pub fn with_fragment_quota(
        cfg: MuxerConfig,
        quota: std::sync::Arc<sapflow_core::fragment::FragmentQuota>,
    ) -> Self {
        let mut ingest = Self::new(cfg);
        ingest.es = EsIngest::with_fragment_quota(cfg, quota);
        ingest.es.set_expect_audio(false);
        ingest
    }

    /// Turns on retention, with `pool` ([`EsIngest::with_retention_pool`]).
    pub fn with_retention_pool(
        mut self,
        pool: std::sync::Arc<sapflow_core::fragment::FragmentQuota>,
    ) -> Self {
        self.es.set_retention_pool(pool);
        self
    }

    /// [`FlvIngest::with_fragment_quota`], with a retention pool
    /// ([`EsIngest::with_fragment_budget`]).
    pub fn with_fragment_budget(
        cfg: MuxerConfig,
        quota: std::sync::Arc<sapflow_core::fragment::FragmentQuota>,
        retention: std::sync::Arc<sapflow_core::fragment::FragmentQuota>,
    ) -> Self {
        let mut ingest = Self::new(cfg);
        ingest.es = EsIngest::with_fragment_budget(cfg, quota, retention);
        ingest.es.set_expect_audio(false);
        ingest
    }
    /// An ingest with no muxer yet: normally the first keyframe, once its
    /// parameter sets are known, creates one from `cfg`. Explicit audio-only
    /// declarations instead initialize on their first AAC frame. No audio is expected until
    /// [`FlvIngest::expect_audio`] or an AAC sequence header says there is
    /// some.
    pub fn new(cfg: MuxerConfig) -> Self {
        let mut es = EsIngest::new(cfg);
        // Explicit metadata can announce audio before either encoder supplies
        // media. Without metadata, the first IDR starts a provisional video
        // muxer; AAC arriving before servable content restarts it at an IDR.
        es.set_expect_audio(false);
        Self {
            es,
            nal_length_size: 4,
            hevc_length_size: 4,
            audio_codec: FlvAudioCodec::Aac,
            last_ms: None,
            base: 0,
            audio_only_asc_compatible: None,
            mixed_lc: false,
            lead: VecDeque::new(),
            rounded_idr: None,
            keyframe: BytesMut::new(),
            offered: Some(0),
            acknowledged: 0,
            h264_aac_only: false,
            spare_audio_reported: false,
        }
    }

    /// The muxer, once a keyframe or explicitly declared audio-only frame has
    /// started one.
    pub fn muxer(&self) -> Option<&Muxer> {
        self.es.muxer()
    }

    /// Carries on another connection's stream ([`EsIngest::resume`]).
    pub fn resume(cfg: MuxerConfig, muxer: Muxer) -> Self {
        let expect_audio = muxer.audio_config().is_some();
        let mut ingest = Self::new(cfg);
        if muxer
            .audio_config()
            .and_then(codec::AudioConfig::opus)
            .is_some()
        {
            ingest.audio_codec = FlvAudioCodec::Opus;
            ingest.offered = None;
        } else {
            let (sealed, staged) = muxer.audio_units();
            ingest.acknowledged = sealed;
            ingest.offered = (staged == 0).then_some(sealed);
        }
        ingest.es = EsIngest::resume(cfg, muxer);
        // An immutable served A/V initialization cannot provisionally become
        // video-only merely because this connection's AAC header comes later.
        // Explicit metadata may still announce that audio was disabled.
        ingest.es.set_expect_audio(expect_audio);
        ingest
    }

    /// Mutable access to the muxer after the first supported media starts it.
    pub fn muxer_mut(&mut self) -> Option<&mut Muxer> {
        self.es.muxer_mut()
    }

    /// Removes and returns the muxer, for [`FlvIngest::resume`] on a later
    /// connection.
    pub fn take_muxer(&mut self) -> Option<Muxer> {
        self.rounded_idr = None;
        self.lead.clear();
        self.keyframe = BytesMut::new();
        self.es.take_muxer()
    }

    /// From RTMP's `onMetaData`: whether to hold the first keyframe until
    /// the AAC sequence header arrives.
    pub fn expect_audio(&mut self, expect: bool) {
        self.es.set_expect_audio(expect);
    }

    /// Accepts the publisher's explicit immutable topology. Audio-only is never
    /// inferred from early AAC; declaring it also checks previously seen AAC
    /// headers for the supported canonical 1024-sample AAC-LC profile.
    pub fn declare_tracks(
        &mut self,
        tracks: TrackSet,
        now: SystemTime,
    ) -> Result<Update, IngestError> {
        if tracks == TrackSet::AudioOnly && self.audio_only_asc_compatible == Some(false) {
            return Err(IngestError::InvalidAudio);
        }
        let update = self.es.declare_tracks(tracks, now)?;
        if tracks != TrackSet::AudioVideo {
            // A lead staged for a possible mixed track cannot silently
            // disappear ahead of a newly declared audio-only run.
            self.lead.clear();
        }
        Ok(update)
    }

    fn timeline(&mut self, ms: u32) -> i64 {
        if let Some(last) = self.last_ms
            && ms < last
            && last - ms > u32::MAX / 2
        {
            self.base += 1 << 32;
        }
        self.last_ms = Some(ms);
        self.base + i64::from(ms)
    }

    /// A video tag body. Only AVC is accepted.
    pub fn video(&mut self, ms: u32, tag: &[u8], now: SystemTime) -> Result<Update, IngestError> {
        self.video_tag(ms, Cow::Borrowed(tag), now)
    }

    /// Like [Self::video], taking ownership of a complete RTMP message.
    /// Compact AVC messages already in MP4 form keep their payload in place.
    pub fn video_owned(
        &mut self,
        ms: u32,
        tag: Vec<u8>,
        now: SystemTime,
    ) -> Result<Update, IngestError> {
        self.video_tag(ms, Cow::Owned(tag), now)
    }

    fn video_tag(
        &mut self,
        ms: u32,
        tag: Cow<'_, [u8]>,
        now: SystemTime,
    ) -> Result<Update, IngestError> {
        if self.es.declared_tracks() == Some(TrackSet::AudioOnly) {
            return Err(IngestError::TrackConflict);
        }
        let Some(&head) = tag.as_ref().first() else {
            return Ok(Update::default());
        };
        if (head & 0x80) != 0 {
            return self.ex_video_tag(ms, tag, now);
        }
        let [head, packet_type, c0, c1, c2, body @ ..] = tag.as_ref() else {
            return Ok(Update::default());
        };
        if head & 0x0f != CODEC_AVC {
            return Err(IngestError::UnsupportedVideo);
        }
        let t = self.timeline(ms) * 90;
        match packet_type {
            0 => {
                if let Some((sps, pps, len)) = codec::avc_decoder_config(body) {
                    self.es.parameter_sets(Some(sps), Some(pps));
                    self.nal_length_size = len;
                }
                Ok(Update::default())
            }
            1 => {
                self.abandon_rounded_lead();
                // Composition time: signed 24-bit milliseconds.
                let raw = (u32::from(*c0) << 16) | (u32::from(*c1) << 8) | u32::from(*c2);
                let cts = i64::from(((raw << 8) as i32) >> 8) * 90;
                let (idr, update) =
                    if let Some(idr) = codec::direct_avcc(body, self.nal_length_size) {
                        let data = self.direct_payload(tag, idr);
                        (idr, self.es.video_sample(t, t + cts, idr, data, now)?)
                    } else {
                        let au = codec::access_unit_avcc(body, self.nal_length_size);
                        (au.idr, self.es.video(t, t + cts, au, now)?)
                    };
                self.after_video_keyframe(t, idr, now)?;
                Ok(update)
            }
            _ => Ok(Update::default()),
        }
    }

    fn ex_video_tag(
        &mut self,
        ms: u32,
        tag: Cow<'_, [u8]>,
        now: SystemTime,
    ) -> Result<Update, IngestError> {
        let slice = tag.as_ref();
        let Some((hdr, after_hdr)) = slice.split_first_chunk::<5>() else {
            return Ok(Update::default());
        };
        let head = hdr[0];
        let frame_type = (head >> 4) & 0x07;
        let packet_type = head & 0x0f;
        // Command/metadata frames (e.g. Enhanced RTMP colorInfo) and sequence
        // end carry no coded media.
        if frame_type == 5 || packet_type == 2 || packet_type == 4 {
            return Ok(Update::default());
        }
        // The first track arrives as ordinary tags; multitrack tags carry
        // the others.
        if packet_type == EX_VIDEO_MULTITRACK {
            return Err(IngestError::SeveralVideoTracks);
        }
        let fourcc = &hdr[1..5];
        match fourcc {
            b"avc1" => match packet_type {
                0 => {
                    let _ = self.timeline(ms);
                    if let Some((sps, pps, len)) = codec::avc_decoder_config(after_hdr) {
                        self.es.parameter_sets(Some(sps), Some(pps));
                        self.nal_length_size = len;
                    }
                    Ok(Update::default())
                }
                1 | 3 => {
                    let (header_len, cts, body) = if packet_type == 1 {
                        let Some((c, rest)) = after_hdr.split_first_chunk::<3>() else {
                            return Ok(Update::default());
                        };
                        let raw =
                            (u32::from(c[0]) << 16) | (u32::from(c[1]) << 8) | u32::from(c[2]);
                        (8usize, i64::from(((raw << 8) as i32) >> 8) * 90, rest)
                    } else {
                        (5usize, 0i64, after_hdr)
                    };
                    let t = self.timeline(ms) * 90;
                    self.abandon_rounded_lead();
                    let (idr, update) =
                        if let Some(idr) = codec::direct_avcc(body, self.nal_length_size) {
                            let data = self.direct_payload_at(tag, header_len, idr);
                            (idr, self.es.video_sample(t, t + cts, idr, data, now)?)
                        } else {
                            let au = codec::access_unit_avcc(body, self.nal_length_size);
                            (au.idr, self.es.video(t, t + cts, au, now)?)
                        };
                    self.after_video_keyframe(t, idr, now)?;
                    Ok(update)
                }
                _ => Ok(Update::default()),
            },
            b"hvc1" | b"av01" if self.h264_aac_only => Err(IngestError::UnsupportedVideo),
            b"hvc1" => match packet_type {
                0 => {
                    let _ = self.timeline(ms);
                    if let Some((cfg, len)) = HevcConfig::hvcc_decoder_config(after_hdr) {
                        self.hevc_length_size = len;
                        self.es.set_video_config(VideoConfig::Hevc(cfg));
                    }
                    Ok(Update::default())
                }
                1 | 3 => {
                    let (header_len, cts, body) = if packet_type == 1 {
                        let Some((c, rest)) = after_hdr.split_first_chunk::<3>() else {
                            return Ok(Update::default());
                        };
                        let raw =
                            (u32::from(c[0]) << 16) | (u32::from(c[1]) << 8) | u32::from(c[2]);
                        (8usize, i64::from(((raw << 8) as i32) >> 8) * 90, rest)
                    } else {
                        (5usize, 0i64, after_hdr)
                    };
                    let t = self.timeline(ms) * 90;
                    self.abandon_rounded_lead();
                    let (idr, update) =
                        if let Some(idr) = codec::direct_hvcc(body, self.hevc_length_size) {
                            let data = self.direct_payload_at(tag, header_len, idr);
                            (idr, self.es.video_sample(t, t + cts, idr, data, now)?)
                        } else {
                            let au = codec::hevc_access_unit_hvcc(body, self.hevc_length_size);
                            (au.idr, self.es.hevc_video(t, t + cts, au, now)?)
                        };
                    self.after_video_keyframe(t, idr, now)?;
                    Ok(update)
                }
                _ => Ok(Update::default()),
            },
            b"av01" => match packet_type {
                0 => {
                    let _ = self.timeline(ms);
                    if let Some(cfg) = Av1Config::from_av1c(after_hdr) {
                        self.es.set_video_config(VideoConfig::Av1(cfg));
                    }
                    Ok(Update::default())
                }
                // Enhanced RTMP AV1 carries no 3-byte CTS even for PacketType 1.
                1 | 3 => {
                    let t = self.timeline(ms) * 90;
                    self.abandon_rounded_lead();
                    let au = codec::av1_access_unit(after_hdr, self.es.av1_seq());
                    let idr = au.keyframe;
                    let update = self.es.av1_video(t, t, au, now)?;
                    self.after_video_keyframe(t, idr, now)?;
                    Ok(update)
                }
                _ => Ok(Update::default()),
            },
            _ => Err(IngestError::UnsupportedVideo),
        }
    }

    fn after_video_keyframe(
        &mut self,
        t: i64,
        idr: bool,
        now: SystemTime,
    ) -> Result<(), IngestError> {
        if idr
            && !self.es.waiting_for_idr()
            && let Some(muxer) = self.es.muxer_mut()
        {
            if let Some(&(last, _)) = self.lead.back() {
                let step = muxer.audio().map(|config| {
                    (codec::AAC_FRAME_SAMPLES * 1000).div_ceil(config.sample_rate.max(1))
                });
                if step.is_some_and(|ms| t.saturating_sub(last) == (i64::from(ms) + 1) * 90) {
                    self.rounded_idr = Some((t, now));
                } else {
                    muxer.prepend_startup_audio(t, &mut self.lead, now)?;
                    self.lead.clear();
                }
            }
            // Audio can also arrive between the IDR and its successor.
            muxer.prepare_startup_audio(now);
        }
        Ok(())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn direct_payload(&mut self, tag: Cow<'_, [u8]>, idr: bool) -> Bytes {
        self.direct_payload_at(tag, 5, idr)
    }

    // Called only after validating the FLV header prefix. Avoid pinning unused
    // capacity supplied by an arbitrary caller.
    fn direct_payload_at(&mut self, tag: Cow<'_, [u8]>, header_len: usize, idr: bool) -> Bytes {
        let tag = match tag {
            Cow::Owned(data) if data.capacity() == data.len() => {
                // Advance the sole handle. Slicing it would briefly share
                // ownership and allocate a reference count for every tag.
                let mut payload = Bytes::from(data);
                payload.advance(header_len);
                return payload;
            }
            other => other,
        };
        let body = &tag[header_len..];
        // Borrowed keyframes exceed the small packet buffers. Keep one
        // bounded workspace and rewind only after the last alias is gone.
        if idr && (16 * 1024 + 1..=128 * 1024).contains(&body.len()) {
            if !self.keyframe.try_reclaim(body.len()) {
                self.keyframe = BytesMut::with_capacity(body.len().next_power_of_two());
            }
            self.keyframe.extend_from_slice(body);
            return self.keyframe.split().freeze();
        }
        self.es
            .muxer_mut()
            .map_or_else(|| Bytes::copy_from_slice(body), |m| m.copy_sample(body))
    }

    /// Terminal drain for this RTMP connection. Call before taking the
    /// final receipt and moving the muxer into a new [`Self::resume`].
    pub fn finish(&mut self, now: SystemTime) -> Update {
        self.abandon_rounded_lead();
        let Some(muxer) = self.es.muxer_mut() else {
            return Update::default();
        };
        let (sealed, staged) = muxer.audio_units();
        // Only a recognised 1024-sample LC stream whose entire offered
        // prefix is accounted for can supply the terminal picture boundary.
        let update = if self.mixed_lc
            && self.lead.is_empty()
            && self
                .offered
                .is_some_and(|n| sealed.checked_add(staged as u64) == Some(n))
        {
            muxer.finish_with_aac(now)
        } else {
            muxer.interrupt(now)
        };
        // A break waiting for an IDR can strand the final held packet.
        // Only a known, single unsealed suffix may be retried. A hole,
        // unknown count, earlier loss or later sealed packet stays unsafe.
        if update.media_loss
            && staged == 1
            && muxer.audio_units() == (sealed, 0)
            && self.lead.is_empty()
            && self.offered.and_then(|n| n.checked_sub(1)) == Some(sealed)
        {
            self.offered = Some(sealed);
        }
        update
    }

    /// Newly sealed AAC access units, excluding configuration and any
    /// provisional tail. Drain after each successful tag and after the
    /// muxer's final interrupt, before taking it for the next connection.
    /// This confirms ingest into parts only, never recording or playback.
    ///
    /// A cumulative count only identifies a contiguous prefix. Compare
    /// all offered units with the sealed count plus the exact open tail.
    /// A dropped or ignored unit makes the hint unsafe for this connection
    /// and its successors. The owner must suppress the hint on `None`.
    pub fn take_aac_receipts(&mut self) -> Option<u64> {
        let offered = self.offered?;
        let (sealed, staged) = self.muxer().map_or((0, 0), Muxer::audio_units);
        let accounted = sealed.checked_add((staged + self.lead.len()) as u64);
        if accounted != Some(offered) || sealed < self.acknowledged {
            self.offered = None;
            return None;
        }
        let delta = sealed - self.acknowledged;
        self.acknowledged = sealed;
        Some(delta)
    }

    /// AAC or Enhanced RTMP Opus/AAC media with explicit caller wall time and
    /// playlist/recording updates.
    pub fn audio_at(
        &mut self,
        ms: u32,
        tag: &[u8],
        now: SystemTime,
    ) -> Result<Update, IngestError> {
        if self.es.declared_tracks() == Some(TrackSet::VideoOnly) {
            return Err(IngestError::TrackConflict);
        }
        let Some(&head) = tag.first() else {
            return Ok(Update::default());
        };
        if head >> 4 == SOUND_EX_HEADER {
            return self.ex_audio_at(ms, tag, now);
        }
        let [head, packet_type, body @ ..] = tag else {
            return Ok(Update::default());
        };
        if head >> 4 != SOUND_AAC {
            return Ok(Update::default());
        }
        self.handle_aac_audio(ms, *packet_type, body, now)
    }

    fn ex_audio_at(&mut self, ms: u32, tag: &[u8], now: SystemTime) -> Result<Update, IngestError> {
        let Some((hdr, body)) = tag.split_first_chunk::<5>() else {
            return Ok(Update::default());
        };
        let packet_type = hdr[0] & 0x0f;
        if packet_type == EX_AUDIO_MULTITRACK {
            if !std::mem::replace(&mut self.spare_audio_reported, true) {
                tracing::warn!("more than one audio track; playing the first");
            }
            return Ok(Update::default());
        }
        match &hdr[1..5] {
            b"mp4a" => self.handle_aac_audio(ms, packet_type, body, now),
            b"Opus" if self.h264_aac_only => Ok(Update::default()),
            b"Opus" => match packet_type {
                0 => {
                    let head = crate::bitstream_kit::opus::parse_opus_head(body)
                        .map_err(|_| IngestError::InvalidAudio)?;
                    let cfg = OpusConfig::new(head.channels).ok_or(IngestError::InvalidAudio)?;
                    self.audio_codec = FlvAudioCodec::Opus;
                    self.offered = None;
                    self.lead.clear();
                    self.rounded_idr = None;
                    self.es.opus_head_config(cfg)?;
                    self.es.set_expect_audio(true);
                    Ok(Update::default())
                }
                1 if !body.is_empty() => {
                    if self.audio_codec != FlvAudioCodec::Opus
                        && self.es.known_audio_config().is_none()
                    {
                        self.audio_codec = FlvAudioCodec::Opus;
                        self.offered = None;
                    }
                    let t = self
                        .timeline(ms)
                        .checked_mul(90)
                        .ok_or(IngestError::InvalidTimestamp)?;
                    self.es.opus_at(t, body, now)
                }
                2 | 4 => Ok(Update::default()),
                _ => Ok(Update::default()),
            },
            _ => Ok(Update::default()),
        }
    }

    fn handle_aac_audio(
        &mut self,
        ms: u32,
        packet_type: u8,
        body: &[u8],
        now: SystemTime,
    ) -> Result<Update, IngestError> {
        match packet_type {
            0 => {
                if let Some(config) = AacConfig::from_audio_specific_config(body) {
                    let compatible = self.audio_only_header_compatible(config, body);
                    if self.es.declared_tracks() == Some(TrackSet::AudioOnly) && !compatible {
                        return Err(IngestError::InvalidAudio);
                    }
                    let update = self.es.audio_at(0, config, &[], now)?;
                    self.note_header(config, body, compatible);
                    self.es.set_expect_audio(true);
                    Ok(update)
                } else {
                    Err(IngestError::InvalidAudio)
                }
            }
            1 if !body.is_empty() => {
                let t = self
                    .timeline(ms)
                    .checked_mul(90)
                    .ok_or(IngestError::InvalidTimestamp)?;
                let update = if let Some(config) = self.audio_config() {
                    let update = self.es.audio_at(t, config, body, now)?;
                    self.remember_lead(t, config, body)?;
                    update
                } else {
                    Update::default()
                };
                self.offered = self.offered.and_then(|n| n.checked_add(1));
                Ok(update)
            }
            _ => Ok(Update::default()),
        }
    }

    /// Legacy video-led audio entry point. New consumers use `audio_at` to
    /// receive audio-only updates and supply the run's wall-clock association.
    /// Only AAC is used; anything else is ignored. This pre-release
    /// entry point now returns resource refusal; callers must handle it.
    pub fn audio(&mut self, ms: u32, tag: &[u8]) -> Result<(), IngestError> {
        let Some(&head) = tag.first() else {
            return Ok(());
        };
        if head >> 4 == SOUND_EX_HEADER {
            let _ = self.ex_audio_at(ms, tag, SystemTime::UNIX_EPOCH)?;
            return Ok(());
        }
        let [head, packet_type, body @ ..] = tag else {
            return Ok(());
        };
        if head >> 4 != SOUND_AAC {
            return Ok(());
        }
        match packet_type {
            0 => {
                if let Some(c) = AacConfig::from_audio_specific_config(body) {
                    self.note_header(c, body, self.audio_only_header_compatible(c, body));
                    self.es.audio_config(c);
                    self.es.set_expect_audio(true);
                }
            }
            1 if !body.is_empty() => {
                let t = self
                    .timeline(ms)
                    .checked_mul(90)
                    .ok_or(IngestError::InvalidTimestamp)?;
                if let Some(c) = self.audio_config() {
                    self.es.audio(t, c, body)?;
                    self.remember_lead(t, c, body)?;
                }
                self.offered = self.offered.and_then(|n| n.checked_add(1));
            }
            _ => {}
        }
        Ok(())
    }

    fn abandon_rounded_lead(&mut self) {
        if self.rounded_idr.take().is_some() {
            self.lead.clear();
        }
    }

    fn remember_lead(
        &mut self,
        at: i64,
        config: AacConfig,
        body: &[u8],
    ) -> Result<(), IngestError> {
        if let Some((idr, now)) = self.rounded_idr.take() {
            // The video-led ingest cannot place a negative timestamp
            // without a prior staged frame. Only now is there evidence
            // to admit the entire batch, under the original limits.
            if self.mixed_lc && !self.lead.is_empty() && at == idr - 90 {
                self.queue_lead(at, config, body);
                if let Some(muxer) = self.es.muxer_mut() {
                    muxer.prepend_startup_audio(idr, &mut self.lead, now)?;
                }
            }
            self.lead.clear();
        } else if self.mixed_lc && self.es.waiting_for_idr() {
            self.queue_lead(at, config, body);
        }
        Ok(())
    }

    fn queue_lead(&mut self, at: i64, config: AacConfig, body: &[u8]) {
        if !(1..=MAX_LEAD_BYTES).contains(&body.len()) {
            self.lead.clear();
            return;
        }
        if let Some(&(last, _)) = self.lead.back() {
            // RTMP stamps are truncated or rounded milliseconds. A missing
            // packet, repeat or clock reset must start a fresh candidate.
            let ticks = codec::AAC_FRAME_SAMPLES * 1000;
            let lo = i64::from(ticks / config.sample_rate) * 90;
            let hi = i64::from(ticks.div_ceil(config.sample_rate)) * 90;
            if !(lo..=hi).contains(&(at - last)) {
                self.lead.clear();
            }
        }
        let mut bytes = body.len() + self.lead.iter().map(|(_, p)| p.len()).sum::<usize>();
        while self.lead.len() >= MAX_LEAD_PACKETS || bytes > MAX_LEAD_BYTES {
            bytes -= self.lead.pop_front().expect("non-empty AAC lead").1.len();
        }
        self.lead.push_back((at, Bytes::copy_from_slice(body)));
    }

    fn note_header(&mut self, config: AacConfig, body: &[u8], canonical: bool) {
        // FFmpeg also writes an explicit sync extension declaring SBR absent.
        // Unknown flags, changing headers and 960-sample frames cannot
        // supply the initial AAC lead. Keep audio-only admission strict.
        let recognised = config.object_type == 2
            && (1..=2).contains(&config.channels)
            && config.sample_rate <= u32::from(u16::MAX)
            && body.starts_with(&config.audio_specific_config())
            && matches!(&body[2..], [] | [0x56, 0xe5, 0])
            && self.es.known_audio().is_none_or(|old| old == config);
        self.mixed_lc = recognised && (self.audio_only_asc_compatible.is_none() || self.mixed_lc);
        if !self.mixed_lc {
            self.lead.clear();
        }
        self.audio_only_asc_compatible = Some(canonical);
    }

    fn audio_only_header_compatible(&self, config: AacConfig, bytes: &[u8]) -> bool {
        self.audio_only_asc_compatible != Some(false)
            && config.object_type == 2
            && (1..=2).contains(&config.channels)
            && config.sample_rate <= u32::from(u16::MAX)
            && bytes == config.audio_specific_config()
            && self.es.known_audio().is_none_or(|old| old == config)
    }

    fn audio_config(&self) -> Option<AacConfig> {
        self.es.known_audio()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::muxer::LEADING_GAPS;

    /// Converts the TS fixture's frames into FLV tags, as an RTMP encoder
    /// would send them, by demuxing it with `TsIngest`'s building blocks.
    fn flv_from_fixture() -> Vec<(bool, u32, Vec<u8>)> {
        flv_from_ts(include_bytes!("../tests/fixtures/testsrc-3s.ts"))
    }

    fn flv_from_ts(ts: &[u8]) -> Vec<(bool, u32, Vec<u8>)> {
        let mut tags = Vec::new();
        let mut seq_sent = false;
        let mut audio_seq_sent = false;
        crate::ingest::tests_support::elementary(ts, |ev| match ev {
            crate::ingest::tests_support::Es::Video { dts, pts, annexb } => {
                let au = codec::access_unit(&annexb);
                if !seq_sent {
                    let (Some(sps), Some(pps)) = (&au.sps, &au.pps) else {
                        return;
                    };
                    let mut rec = vec![1, sps[1], sps[2], sps[3], 0xff, 0xe1];
                    rec.extend((sps.len() as u16).to_be_bytes());
                    rec.extend(sps);
                    rec.push(1);
                    rec.extend((pps.len() as u16).to_be_bytes());
                    rec.extend(pps);
                    let mut tag = vec![0x17, 0, 0, 0, 0];
                    tag.extend(rec);
                    tags.push((true, (dts / 90) as u32, tag));
                    seq_sent = true;
                }
                let cts = ((pts - dts) / 90) as u32;
                let key = if au.idr { 0x17 } else { 0x27 };
                let mut tag = vec![key, 1, (cts >> 16) as u8, (cts >> 8) as u8, cts as u8];
                tag.extend(au.data);
                tags.push((true, (dts / 90) as u32, tag));
            }
            crate::ingest::tests_support::Es::Audio {
                pts,
                config,
                payload,
            } => {
                if !audio_seq_sent {
                    audio_seq_sent = true;
                    let mut tag = vec![0xaf, 0];
                    tag.extend(config.audio_specific_config());
                    tags.push((false, (pts / 90) as u32, tag));
                }
                let mut tag = vec![0xaf, 1];
                tag.extend(payload);
                tags.push((false, (pts / 90) as u32, tag));
            }
        });
        // Encoders send both sequence headers before any frame.
        if let Some(i) = tags.iter().position(|(v, _, t)| !*v && t[1] == 0) {
            let (_, _, seq) = tags.remove(i);
            tags.insert(0, (false, 0, seq));
        }
        tags
    }

    #[test]
    fn resumed_rtmp_aspect_epochs_keep_audio_when_its_header_follows_first_idr() {
        for metadata in [false, true] {
            let cfg = MuxerConfig::default();
            let mut ingest = FlvIngest::new(cfg);
            let mut check = crate::playlist::RuleCheck::default();
            for (epoch, bytes) in [
                include_bytes!("../tests/fixtures/epoch-portrait.ts").as_slice(),
                include_bytes!("../tests/fixtures/epoch-landscape.ts").as_slice(),
                include_bytes!("../tests/fixtures/epoch-portrait.ts").as_slice(),
            ]
            .into_iter()
            .enumerate()
            {
                if metadata {
                    ingest.expect_audio(true);
                }
                let mut tags = flv_from_ts(bytes);
                if epoch != 0 {
                    let audio_index = tags
                        .iter()
                        .position(|(video, _, tag)| !*video && tag[1] == 0)
                        .expect("valid RTMP epoch fixture");
                    let audio = tags.remove(audio_index);
                    let idr_index = tags
                        .iter()
                        .position(|(video, _, tag)| *video && tag[1] == 1)
                        .expect("valid RTMP epoch fixture");
                    tags.insert(idr_index + 1, audio);
                }
                for (video, ms, tag) in tags {
                    if video {
                        ingest
                            .video(ms, &tag, SystemTime::UNIX_EPOCH)
                            .expect("valid RTMP epoch fixture");
                    } else {
                        ingest.audio(ms, &tag).expect("bounded fixture AAC");
                    }
                    if let Some(muxer) = ingest.muxer().filter(|m| m.has_content()) {
                        check
                            .check(&crate::playlist::media(muxer, "rtmp"))
                            .expect("valid RTMP epoch fixture");
                    }
                }
                let muxer = ingest.muxer().expect("valid RTMP epoch fixture");
                assert_eq!(muxer.current_initialization_id(), epoch as u64);
                assert_eq!(
                    muxer.audio().expect("valid RTMP epoch fixture").sample_rate,
                    48_000
                );
                assert_eq!(
                    muxer.video().expect("video").width,
                    if epoch == 1 { 1280 } else { 720 }
                );
                assert!(
                    muxer
                        .open_parts()
                        .iter()
                        .chain(muxer.entries().iter().filter_map(|entry| match entry {
                            crate::muxer::Entry::Segment(segment)
                                if segment.initialization.id == epoch as u64 =>
                                segment.parts.first(),
                            _ => None,
                        }))
                        .any(|part| part.initialization.id == epoch as u64)
                );
                let mut held = ingest.take_muxer().expect("valid RTMP epoch fixture");
                held.interrupt(SystemTime::UNIX_EPOCH);
                ingest = FlvIngest::resume(cfg, held);
            }
        }
    }

    #[test]
    fn rtmp_style_tags_become_segments() {
        let mut ing = FlvIngest::new(MuxerConfig::default());
        for (video, ms, tag) in flv_from_fixture() {
            if video {
                ing.video(ms, &tag, SystemTime::UNIX_EPOCH).expect("video");
            } else {
                ing.audio(ms, &tag).expect("bounded fixture AAC");
            }
        }
        let m = ing.muxer().expect("muxer");
        assert!(m.has_content());
        assert_eq!(
            (
                m.video().expect("video").width,
                m.video().expect("video").height
            ),
            (320, 180)
        );
        assert_eq!(m.audio().map(|a| a.sample_rate), Some(48000));
        let seg = m.segment(LEADING_GAPS).expect("segment");
        assert_eq!(seg.duration.as_millis(), 1000);
    }

    fn feed(ing: &mut FlvIngest, tags: &[(bool, u32, Vec<u8>)]) -> Update {
        let mut up = Update::default();
        for (video, ms, tag) in tags {
            if *video {
                up.merge(ing.video(*ms, tag, SystemTime::UNIX_EPOCH).expect("video"));
            } else {
                ing.audio(*ms, tag).expect("bounded fixture AAC");
            }
        }
        up
    }

    /// Preserve main's reconnect/audio-disable case while enforcing retained
    /// codec epochs: changed tracks require an explicit announcement, and old
    /// media keeps its original initialization instead of resetting the stream.
    #[test]
    fn a_reconnect_resumes_or_changes_codec_epoch_without_resetting_media() {
        let tags = flv_from_fixture();
        let mut first = FlvIngest::new(MuxerConfig::default());
        feed(&mut first, &tags);
        let mut held = first.take_muxer().expect("muxer");
        held.interrupt(SystemTime::UNIX_EPOCH);
        let segments = held.next_part_id();

        let mut same = FlvIngest::resume(MuxerConfig::default(), held);
        let up = feed(&mut same, &tags);
        assert!(!up.restarted);
        let m = same.muxer().expect("muxer");
        assert!(m.next_part_id() > segments + 10, "media carried on");
        assert!(m.entries().iter().any(|e| matches!(
            e,
            crate::muxer::Entry::Segment(s) if s.discontinuity
        )));

        let mut held = same.take_muxer().expect("muxer");
        held.interrupt(SystemTime::UNIX_EPOCH);
        let next_part = held.next_part_id();
        let targets = (held.target_duration(), held.part_target());
        let old = held.segment(LEADING_GAPS).expect("retained old segment");
        let video_only: Vec<_> = tags.iter().filter(|t| t.0).cloned().collect();
        let mut other = FlvIngest::resume(MuxerConfig::default(), held);
        other.expect_audio(false); // Explicit metadata disables audio for this epoch.
        let up = feed(&mut other, &video_only);
        assert!(up.restarted);
        let m = other.muxer().expect("muxer");
        assert!(m.audio().is_none());
        assert!(m.has_content());
        assert!(m.next_part_id() > next_part);
        assert_eq!(m.epoch_first_part_id(), next_part);
        assert_eq!((m.target_duration(), m.part_target()), targets);
        assert_eq!(m.current_initialization_id(), old.initialization.id + 1);
        assert_eq!(
            m.initialization(old.initialization.id),
            Some(&old.initialization.data)
        );
        assert!(m.entries().iter().any(|entry| matches!(
            entry,
            crate::muxer::Entry::Segment(segment)
                if segment.initialization.id == m.current_initialization_id() && segment.discontinuity
        )));
        let mut rules = crate::playlist::RuleCheck::default();
        rules
            .check(&crate::playlist::media(m, "reconnect"))
            .expect("valid retained epochs");
    }

    #[test]
    fn aac_after_first_idr_restarts_only_the_unpublished_provisional_muxer() {
        let mut tags = flv_from_fixture();
        let sequence_index = tags
            .iter()
            .position(|(video, _, tag)| !*video && tag[1] == 0)
            .expect("AAC config");
        let audio_sequence = tags.remove(sequence_index);
        let first_frame = tags
            .iter()
            .position(|(video, _, tag)| *video && tag[1] == 1)
            .expect("first IDR");
        tags.insert(first_frame + 1, audio_sequence);
        let mut ing = FlvIngest::new(MuxerConfig::default());
        let mut saw_provisional = false;
        let mut saw_audio = false;
        for (video, ms, tag) in tags {
            if video {
                ing.video(ms, &tag, SystemTime::UNIX_EPOCH).expect("video");
                if !saw_audio && tag[1] == 1 {
                    let muxer = ing.muxer().expect("first IDR starts provisional muxer");
                    assert!(muxer.audio().is_none());
                    assert!(!muxer.has_content());
                    saw_provisional = true;
                }
            } else {
                ing.audio(ms, &tag).expect("bounded fixture AAC");
                if tag[1] == 0 {
                    assert!(saw_provisional);
                    assert!(ing.muxer().is_none(), "unpublished init may be discarded");
                    saw_audio = true;
                }
            }
        }
        let muxer = ing.muxer().expect("next IDR starts A/V muxer");
        assert!(muxer.has_content());
        assert_eq!(muxer.audio().map(|config| config.sample_rate), Some(48_000));
    }

    #[test]
    fn aac_after_servable_video_does_not_change_the_existing_track_identity() {
        let tags = flv_from_fixture();
        let audio_sequence = tags
            .iter()
            .find(|(video, _, tag)| !*video && tag[1] == 0)
            .expect("AAC config")
            .2
            .clone();
        let mut ing = FlvIngest::new(MuxerConfig::default());
        for (video, ms, tag) in tags {
            if video {
                ing.video(ms, &tag, SystemTime::UNIX_EPOCH).expect("video");
            }
        }
        let muxer = ing.muxer().expect("video-only muxer");
        assert!(muxer.has_content());
        let init = muxer.init().clone();
        ing.audio(3000, &audio_sequence)
            .expect("bounded fixture AAC");
        let muxer = ing.muxer().expect("existing muxer retained");
        assert!(muxer.has_content());
        assert!(muxer.audio().is_none());
        assert_eq!(muxer.init(), &init);
    }

    #[test]
    fn refuses_non_avc_video_and_survives_junk() {
        let mut ing = FlvIngest::new(MuxerConfig::default());
        assert_eq!(
            ing.video(0, &[0x1c, 1, 0, 0, 0, 1, 2], SystemTime::UNIX_EPOCH),
            Err(IngestError::UnsupportedVideo)
        );
        for junk in [
            &[][..],
            &[0x17],
            &[0x17, 0, 0, 0, 0, 1, 2, 3],
            &[0x17, 1, 0xff, 0xff, 0xff, 0, 0, 0, 200],
        ] {
            let _ = ing.video(0, junk, SystemTime::UNIX_EPOCH);
        }
        for junk in [&[][..], &[0xaf], &[0xaf, 0, 0xff], &[0xaf, 1, 1, 2, 3]] {
            ing.audio(0, junk).expect("bounded fixture AAC");
        }
        assert!(ing.muxer().is_none());
    }

    #[test]
    fn h264_aac_only_refuses_modern_video_and_ignores_opus() {
        let now = SystemTime::UNIX_EPOCH;
        let ingest = |only| FlvIngest::new(MuxerConfig::default()).with_h264_aac_only(only);
        for fourcc in [b"hvc1", b"av01"] {
            let mut tag = vec![0x90];
            tag.extend_from_slice(fourcc);
            assert!(matches!(
                ingest(true).video(0, &tag, now),
                Err(IngestError::UnsupportedVideo)
            ));
            assert!(ingest(false).video(0, &tag, now).is_ok());
        }
        assert!(ingest(true).video(0, b"\x90avc1", now).is_ok());
        // An Opus header too short to read is an error only if it is read.
        let opus = b"\x90Opus";
        assert!(ingest(true).audio_at(0, opus, now).is_ok());
        assert!(ingest(false).audio_at(0, opus, now).is_err());
    }

    #[test]
    fn timestamps_survive_the_32_bit_wrap() {
        let mut ing = FlvIngest::new(MuxerConfig::default());
        assert_eq!(ing.timeline(u32::MAX - 10), i64::from(u32::MAX - 10));
        assert_eq!(ing.timeline(5), (1i64 << 32) + 5);
        assert_eq!(ing.timeline(3), (1i64 << 32) + 3);
    }
}

#[cfg(test)]
#[path = "flv_boundary_tests.rs"]
mod boundary_tests;
