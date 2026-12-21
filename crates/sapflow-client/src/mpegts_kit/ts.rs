//! ISO/IEC 13818-1 (H.222.0) transport packet types, parser and 188-byte writers.

use super::crc::crc32_mpeg2;
use super::pes::PesHeader;
use super::psi::{PatEntry, PmtStream};
use super::{ParseError, WriteError};

/// Size of a single MPEG transport stream packet in bytes.
pub const TS_PACKET_SIZE: usize = 188;

/// Leading sync byte of every MPEG transport stream packet.
pub const SYNC_BYTE: u8 = 0x47;

/// Fixed PID of the Program Association Table (PAT).
pub const PAT_PID: Pid = Pid(0);

/// Fixed PID of padding null packets.
pub const NULL_PID: Pid = Pid(0x1fff);

/// Maximum 13-bit PID value (`0x1fff`).
pub const MAX_PID: u16 = 0x1fff;

/// 13-bit MPEG-TS Packet Identifier (`0..=0x1fff`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pid(u16);

impl Pid {
    /// PAT PID (`0x0000`).
    pub const PAT: Self = PAT_PID;
    /// Null packet PID (`0x1fff`).
    pub const NULL: Self = NULL_PID;

    /// Constructs a PID if `raw <= 0x1fff`.
    #[inline]
    #[must_use]
    pub const fn new(raw: u16) -> Option<Self> {
        if raw <= MAX_PID {
            Some(Self(raw))
        } else {
            None
        }
    }

    /// Extracts the 13-bit PID from raw bytes (`raw & 0x1fff`).
    #[must_use]
    pub const fn from_masked(raw: u16) -> Self {
        Self(raw & MAX_PID)
    }

    /// Returns the numeric PID in `0..=0x1fff`.
    #[inline]
    #[must_use]
    pub const fn as_u16(self) -> u16 {
        self.0
    }
}

/// 4-bit transport packet continuity counter (`0..=15`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ContinuityCounter(u8);

impl ContinuityCounter {
    /// Starts at zero.
    #[must_use]
    pub const fn new() -> Self {
        Self(0)
    }

    /// Constructs a counter if `raw <= 15`.
    #[must_use]
    pub const fn from_u8(raw: u8) -> Option<Self> {
        if raw <= 15 { Some(Self(raw)) } else { None }
    }

    /// Returns the counter value in `0..=15`.
    #[inline]
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self.0
    }

    /// Returns the next counter modulo 16.
    #[inline]
    #[must_use]
    pub const fn next(self) -> Self {
        Self((self.0 + 1) & 0x0f)
    }
}

/// Transport scrambling control bits (`0..=3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum ScramblingControl {
    /// Not scrambled (`0b00`).
    #[default]
    NotScrambled = 0,
    /// User defined / reserved (`0b01`).
    Reserved = 1,
    /// Even key (`0b10`).
    EvenKey = 2,
    /// Odd key (`0b11`).
    OddKey = 3,
}

impl ScramblingControl {
    /// Decodes the 2-bit scrambling control field.
    #[must_use]
    pub const fn from_bits(bits: u8) -> Self {
        match bits & 0x03 {
            0 => Self::NotScrambled,
            1 => Self::Reserved,
            2 => Self::EvenKey,
            _ => Self::OddKey,
        }
    }
}

/// 33-bit 90 kHz MPEG-TS timestamp (`0..=0x1_ffff_ffff`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(u64);

impl Timestamp {
    /// Maximum 33-bit value (`(1 << 33) - 1`).
    pub const MAX: u64 = (1 << 33) - 1;

    /// Constructs a timestamp if it fits in 33 bits.
    #[must_use]
    pub const fn new(raw: u64) -> Option<Self> {
        if raw <= Self::MAX {
            Some(Self(raw))
        } else {
            None
        }
    }

    /// Wraps any 64-bit tick count modulo `2^33`.
    #[must_use]
    pub const fn from_wrapped(raw: u64) -> Self {
        Self(raw & Self::MAX)
    }

    /// Returns the raw 33-bit 90 kHz tick value.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

/// Signed difference `a - b` across one 33-bit clock wraparound.
#[must_use]
pub fn signed_delta(a: u64, b: u64) -> i64 {
    let diff = a.wrapping_sub(b) & Timestamp::MAX;
    if diff >= (1 << 32) {
        diff as i64 - (1i64 << 33)
    } else {
        diff as i64
    }
}

/// Unwraps 33-bit 90 kHz timestamps into a monotonic signed 64-bit timeline.
#[derive(Debug, Clone, Copy, Default)]
pub struct ClockUnwrapper {
    last: Option<u64>,
    high: i64,
}

impl ClockUnwrapper {
    /// Creates a new unwrapper starting at epoch 0.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            last: None,
            high: 0,
        }
    }

    /// Maps the next 33-bit 90 kHz sample onto the unwrapped timeline.
    pub fn unwrap(&mut self, raw: u64) -> i64 {
        let masked = raw & Timestamp::MAX;
        if let Some(prev) = self.last {
            if prev > (3u64 << 31) && masked < (1u64 << 31) {
                self.high += 1i64 << 33;
            } else if masked > (3u64 << 31) && prev < (1u64 << 31) {
                self.high -= 1i64 << 33;
            }
        }
        self.last = Some(masked);
        self.high + masked as i64
    }
}

/// 42-bit Program Clock Reference (`33`-bit 90 kHz base + `9`-bit 27 MHz extension).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Pcr {
    base: u64,
    extension: u16,
}

impl Pcr {
    /// Maximum 27 MHz extension (`299`).
    pub const MAX_EXTENSION: u16 = 299;

    /// Constructs a PCR if `base <= Timestamp::MAX` and `extension < 300`.
    #[must_use]
    pub const fn new(base: u64, extension: u16) -> Option<Self> {
        if base <= Timestamp::MAX && extension <= Self::MAX_EXTENSION {
            Some(Self { base, extension })
        } else {
            None
        }
    }

    /// Constructs a PCR from a 90 kHz tick count (masked modulo `2^33`), with `extension = 0`.
    #[must_use]
    pub const fn from_90khz(ticks_90khz: u64) -> Self {
        Self {
            base: ticks_90khz & Timestamp::MAX,
            extension: 0,
        }
    }

    /// Constructs a PCR from a 27 MHz clock value, wrapping the 33-bit base if needed.
    #[must_use]
    pub const fn from_27mhz(ticks_27mhz: u64) -> Self {
        Self {
            base: (ticks_27mhz / 300) & Timestamp::MAX,
            extension: (ticks_27mhz % 300) as u16,
        }
    }

    /// Returns the 33-bit 90 kHz base.
    #[must_use]
    pub const fn base(self) -> u64 {
        self.base
    }

    /// Returns the 9-bit 27 MHz extension (`0..=299`).
    #[must_use]
    pub const fn extension(self) -> u16 {
        self.extension
    }

    /// Returns the combined 27 MHz value (`base * 300 + extension`).
    #[must_use]
    pub const fn as_27mhz(self) -> u64 {
        self.base * 300 + (self.extension as u64)
    }

    /// Encodes into the 6-byte H.222.0 Table 2-6 wire layout with all 6 reserved bits set (`0x7e`).
    #[must_use]
    pub const fn encode(self) -> [u8; 6] {
        [
            (self.base >> 25) as u8,
            (self.base >> 17) as u8,
            (self.base >> 9) as u8,
            (self.base >> 1) as u8,
            (((self.base & 1) as u8) << 7) | 0x7e | (((self.extension >> 8) as u8) & 1),
            self.extension as u8,
        ]
    }

    /// Decodes from a 6-byte wire PCR field, validating `extension < 300`.
    pub const fn parse_bytes(bytes: [u8; 6]) -> Result<Self, ParseError> {
        let base = ((bytes[0] as u64) << 25)
            | ((bytes[1] as u64) << 17)
            | ((bytes[2] as u64) << 9)
            | ((bytes[3] as u64) << 1)
            | ((bytes[4] >> 7) as u64);
        let extension = (((bytes[4] & 1) as u16) << 8) | (bytes[5] as u16);
        if extension > Self::MAX_EXTENSION {
            return Err(ParseError::InvalidTimestamp);
        }
        Ok(Self { base, extension })
    }
}

/// Decoded 4-byte MPEG-TS packet header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketHeader {
    /// Set if at least one uncorrectable bit error exists in this packet.
    pub transport_error_indicator: bool,
    /// Marks the start of a PES packet or PSI section (`pointer_field` present).
    pub payload_unit_start_indicator: bool,
    /// Higher priority than packets without this flag on the same PID.
    pub transport_priority: bool,
    /// Elementary or table PID.
    pub pid: Pid,
    /// Scrambling control state.
    pub scrambling: ScramblingControl,
    /// 4-bit per-PID payload continuity counter.
    pub continuity_counter: ContinuityCounter,
}

impl PacketHeader {
    /// Convenience constructor with default zeroed flags and counter for `pid`.
    #[inline]
    #[must_use]
    pub const fn new(pid: Pid) -> Self {
        Self {
            transport_error_indicator: false,
            payload_unit_start_indicator: false,
            transport_priority: false,
            pid,
            scrambling: ScramblingControl::NotScrambled,
            continuity_counter: ContinuityCounter::new(),
        }
    }

    #[inline]
    const fn encode(self, pusi: bool, has_adaptation: bool, has_payload: bool) -> [u8; 4] {
        let pid = self.pid.as_u16();
        let afc = ((has_adaptation as u8) << 1) | (has_payload as u8);
        [
            SYNC_BYTE,
            ((self.transport_error_indicator as u8) << 7)
                | ((pusi as u8) << 6)
                | ((self.transport_priority as u8) << 5)
                | ((pid >> 8) as u8),
            pid as u8,
            ((self.scrambling as u8) << 6) | (afc << 4) | self.continuity_counter.as_u8(),
        ]
    }
}

/// Optional adaptation field parsed from a 188-byte packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdaptationField<'a> {
    /// Clock or continuity discontinuity indicator.
    pub discontinuity_indicator: bool,
    /// Random access point indicator (such as a video keyframe).
    pub random_access_indicator: bool,
    /// Elementary stream priority indicator.
    pub elementary_stream_priority: bool,
    /// Decoded PCR if signalled.
    pub pcr: Option<Pcr>,
    /// Decoded OPCR if signalled.
    pub opcr: Option<Pcr>,
    /// Complete adaptation field body after the length byte.
    pub raw: &'a [u8],
}

/// Zero-copy parsed view of a single 188-byte MPEG-TS packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Packet<'a> {
    /// 4-byte transport packet header.
    pub header: PacketHeader,
    /// Present when `adaptation_field_control` includes an adaptation field.
    pub adaptation: Option<AdaptationField<'a>>,
    /// Present when `adaptation_field_control` includes a payload.
    pub payload: Option<&'a [u8]>,
}

impl<'a> Packet<'a> {
    /// Parses a 188-byte packet without allocating or panicking.
    pub fn parse(raw: &'a [u8; TS_PACKET_SIZE]) -> Result<Self, ParseError> {
        let [sync, b1, b2, b3, rest @ ..] = raw;
        if *sync != SYNC_BYTE {
            return Err(ParseError::InvalidSyncByte);
        }
        let afc = (b3 >> 4) & 0x03;
        if afc == 0 {
            return Err(ParseError::InvalidAdaptationField);
        }
        let has_adaptation = (afc & 0b10) != 0;
        let has_payload = (afc & 0b01) != 0;
        let header = PacketHeader {
            transport_error_indicator: (b1 & 0x80) != 0,
            payload_unit_start_indicator: (b1 & 0x40) != 0,
            transport_priority: (b1 & 0x20) != 0,
            pid: Pid::from_masked((u16::from(*b1) << 8) | u16::from(*b2)),
            scrambling: ScramblingControl::from_bits(b3 >> 6),
            continuity_counter: ContinuityCounter(b3 & 0x0f),
        };
        let (adaptation, payload) = if has_adaptation {
            let Some((&af_len, af_rest)) = rest.split_first() else {
                return Err(ParseError::InvalidAdaptationField);
            };
            let af_len = usize::from(af_len);
            let max_af = if has_payload { 182 } else { 183 };
            if af_len > max_af {
                return Err(ParseError::InvalidAdaptationField);
            }
            let Some((af_body, after_af)) = af_rest.split_at_checked(af_len) else {
                return Err(ParseError::InvalidAdaptationField);
            };
            let adaptation = parse_adaptation_body(af_body)?;
            let payload = has_payload.then_some(after_af);
            (Some(adaptation), payload)
        } else {
            (None, Some(&rest[..]))
        };
        Ok(Self {
            header,
            adaptation,
            payload,
        })
    }
}

fn parse_adaptation_body(body: &[u8]) -> Result<AdaptationField<'_>, ParseError> {
    let Some((&flags, mut cursor)) = body.split_first() else {
        return Ok(AdaptationField {
            discontinuity_indicator: false,
            random_access_indicator: false,
            elementary_stream_priority: false,
            pcr: None,
            opcr: None,
            raw: body,
        });
    };
    let pcr = if (flags & 0x10) != 0 {
        let Some((pcr_bytes, next)) = cursor.split_first_chunk::<6>() else {
            return Err(ParseError::InvalidAdaptationField);
        };
        cursor = next;
        Some(Pcr::parse_bytes(*pcr_bytes)?)
    } else {
        None
    };
    let opcr = if (flags & 0x08) != 0 {
        let Some((opcr_bytes, next)) = cursor.split_first_chunk::<6>() else {
            return Err(ParseError::InvalidAdaptationField);
        };
        cursor = next;
        Some(Pcr::parse_bytes(*opcr_bytes)?)
    } else {
        None
    };
    if (flags & 0x04) != 0 {
        let Some((_, next)) = cursor.split_first() else {
            return Err(ParseError::InvalidAdaptationField);
        };
        cursor = next;
    }
    if (flags & 0x02) != 0 {
        let Some((&len, next)) = cursor.split_first() else {
            return Err(ParseError::InvalidAdaptationField);
        };
        let Some((_, after)) = next.split_at_checked(usize::from(len)) else {
            return Err(ParseError::InvalidAdaptationField);
        };
        cursor = after;
    }
    if (flags & 0x01) != 0 {
        let Some((&len, next)) = cursor.split_first() else {
            return Err(ParseError::InvalidAdaptationField);
        };
        if len > 0 && next.len() < usize::from(len) {
            return Err(ParseError::InvalidAdaptationField);
        }
    }
    Ok(AdaptationField {
        discontinuity_indicator: (flags & 0x80) != 0,
        random_access_indicator: (flags & 0x40) != 0,
        elementary_stream_priority: (flags & 0x20) != 0,
        pcr,
        opcr,
        raw: body,
    })
}

/// Optional adaptation-field flags written on a PES start packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StartAdaptation {
    /// Sets `discontinuity_indicator`.
    pub discontinuity: bool,
    /// Sets `random_access_indicator`.
    pub random_access: bool,
    /// Optional PCR included in the start packet's adaptation field.
    pub pcr: Option<Pcr>,
}

impl StartAdaptation {
    const fn min_bytes(self) -> usize {
        if self.pcr.is_some() {
            8
        } else if self.discontinuity || self.random_access {
            2
        } else {
            0
        }
    }

    const fn flags(self) -> u8 {
        ((self.discontinuity as u8) << 7)
            | ((self.random_access as u8) << 6)
            | ((self.pcr.is_some() as u8) << 4)
    }
}

/// Writes an ISO/IEC 13818-1 null padding packet (`PID 0x1fff`) into `out`.
pub fn write_null_packet(out: &mut [u8; TS_PACKET_SIZE]) {
    out.fill(0xff);
    let hdr = PacketHeader::new(NULL_PID).encode(false, false, true);
    if let Some((dst, _)) = out.split_first_chunk_mut::<4>() {
        *dst = hdr;
    }
}

/// Writes an adaptation-only packet carrying a 42-bit PCR (with H.222.0 `0x7e` reserved bits).
pub fn write_pcr(
    out: &mut [u8; TS_PACKET_SIZE],
    header: PacketHeader,
    discontinuity: bool,
    random_access: bool,
    pcr: Pcr,
) -> Result<(), WriteError> {
    out.fill(0xff);
    let hdr = header.encode(false, true, false);
    let flags = 0x10u8 | (u8::from(discontinuity) << 7) | (u8::from(random_access) << 6);
    let pcr_bytes = pcr.encode();
    let Some((prefix, _)) = out.split_first_chunk_mut::<12>() else {
        return Err(WriteError::CapacityExceeded);
    };
    prefix[0] = hdr[0];
    prefix[1] = hdr[1];
    prefix[2] = hdr[2];
    prefix[3] = hdr[3];
    prefix[4] = 183;
    prefix[5] = flags;
    prefix[6] = pcr_bytes[0];
    prefix[7] = pcr_bytes[1];
    prefix[8] = pcr_bytes[2];
    prefix[9] = pcr_bytes[3];
    prefix[10] = pcr_bytes[4];
    prefix[11] = pcr_bytes[5];
    Ok(())
}

/// Writes a PES continuation packet (`1..=184` payload bytes) with automatic adaptation stuffing.
pub fn write_pes_continuation(
    out: &mut [u8; TS_PACKET_SIZE],
    header: PacketHeader,
    payload: &[u8],
) -> Result<(), WriteError> {
    if payload.is_empty() || payload.len() > 184 {
        return Err(WriteError::InvalidPayloadLength);
    }
    let stuffing = 184 - payload.len();
    let has_adaptation = stuffing != 0;
    let hdr = header.encode(false, has_adaptation, true);
    let Some((dst_hdr, rest)) = out.split_first_chunk_mut::<4>() else {
        return Err(WriteError::CapacityExceeded);
    };
    *dst_hdr = hdr;
    let Some((adapt_area, dst_payload)) = rest.split_at_mut_checked(stuffing) else {
        return Err(WriteError::CapacityExceeded);
    };
    if let Some((af_len, af_rest)) = adapt_area.split_first_mut() {
        *af_len = (stuffing - 1) as u8;
        if let Some((flags, filler)) = af_rest.split_first_mut() {
            *flags = 0x00;
            filler.fill(0xff);
        }
    }
    if dst_payload.len() != payload.len() {
        return Err(WriteError::InvalidPayloadLength);
    }
    dst_payload.copy_from_slice(payload);
    Ok(())
}

/// Writes a PES start packet (`PUSI = 1`) with optional adaptation flags/PCR and `pes_header + payload`.
pub fn write_pes_start(
    out: &mut [u8; TS_PACKET_SIZE],
    header: PacketHeader,
    adaptation: Option<StartAdaptation>,
    pes: &PesHeader,
    pes_packet_len: u16,
    payload: &[u8],
) -> Result<(), WriteError> {
    let adapt = adaptation.unwrap_or_default();
    let adapt_min = adapt.min_bytes();
    let pes_len = pes.encoded_len();
    let needed = adapt_min
        .checked_add(pes_len)
        .and_then(|n| n.checked_add(payload.len()))
        .ok_or(WriteError::CapacityExceeded)?;
    if needed > 184 {
        return Err(WriteError::CapacityExceeded);
    }
    let adapt_len = 184 - pes_len - payload.len();
    let has_adaptation = adapt_len != 0;
    let hdr = header.encode(true, has_adaptation, true);
    let Some((dst_hdr, rest)) = out.split_first_chunk_mut::<4>() else {
        return Err(WriteError::CapacityExceeded);
    };
    *dst_hdr = hdr;
    let Some((adapt_area, after_adapt)) = rest.split_at_mut_checked(adapt_len) else {
        return Err(WriteError::CapacityExceeded);
    };
    if let Some((af_len, af_rest)) = adapt_area.split_first_mut() {
        *af_len = (adapt_len - 1) as u8;
        if let Some((flags, after_flags)) = af_rest.split_first_mut() {
            *flags = adapt.flags();
            if let Some(pcr) = adapt.pcr {
                let Some((dst_pcr, filler)) = after_flags.split_first_chunk_mut::<6>() else {
                    return Err(WriteError::CapacityExceeded);
                };
                *dst_pcr = pcr.encode();
                filler.fill(0xff);
            } else {
                after_flags.fill(0xff);
            }
        }
    }
    let Some((dst_pes, dst_payload)) = after_adapt.split_at_mut_checked(pes_len) else {
        return Err(WriteError::CapacityExceeded);
    };
    let written = pes.write_into(pes_packet_len, dst_pes)?;
    if written != pes_len || dst_payload.len() != payload.len() {
        return Err(WriteError::InvalidField);
    }
    dst_payload.copy_from_slice(payload);
    Ok(())
}

/// Appends a PES continuation packet (`1..=184` payload bytes) directly onto `out` without an
/// intermediate `[0u8; 188]` copy. `out` is left untouched on error.
#[inline]
pub fn push_pes_continuation(
    out: &mut Vec<u8>,
    header: PacketHeader,
    payload: &[u8],
) -> Result<(), WriteError> {
    if payload.len() == 184 {
        let hdr = header.encode(false, false, true);
        if out.capacity().saturating_sub(out.len()) < TS_PACKET_SIZE {
            out.reserve(TS_PACKET_SIZE);
        }
        out.extend_from_slice(&hdr);
        out.extend_from_slice(payload);
        return Ok(());
    }
    if payload.is_empty() || payload.len() > 184 {
        return Err(WriteError::InvalidPayloadLength);
    }
    let stuffing = 184 - payload.len();
    let hdr = header.encode(false, stuffing != 0, true);
    out.reserve(TS_PACKET_SIZE);
    out.extend_from_slice(&hdr);
    if stuffing != 0 {
        out.push((stuffing - 1) as u8);
        if stuffing > 1 {
            out.push(0x00);
            if stuffing > 2 {
                out.resize(out.len() + (stuffing - 2), 0xff);
            }
        }
    }
    out.extend_from_slice(payload);
    Ok(())
}

/// Appends a PES start packet (`PUSI = 1`) directly onto `out` without an intermediate `[0u8; 188]`
/// copy. `out` is left untouched on error.
#[inline]
pub fn push_pes_start(
    out: &mut Vec<u8>,
    header: PacketHeader,
    adaptation: Option<StartAdaptation>,
    pes: &PesHeader,
    pes_packet_len: u16,
    payload: &[u8],
) -> Result<(), WriteError> {
    let adapt = adaptation.unwrap_or_default();
    let adapt_min = adapt.min_bytes();
    let pes_len = pes.encoded_len();
    let needed = adapt_min
        .checked_add(pes_len)
        .and_then(|n| n.checked_add(payload.len()))
        .ok_or(WriteError::CapacityExceeded)?;
    if needed > 184 {
        return Err(WriteError::CapacityExceeded);
    }
    let mut pes_buf = [0u8; 184];
    let Some(dst_pes) = pes_buf.get_mut(..pes_len) else {
        return Err(WriteError::CapacityExceeded);
    };
    let written = pes.write_into(pes_packet_len, dst_pes)?;
    if written != pes_len {
        return Err(WriteError::InvalidField);
    }
    let Some(pes_bytes) = pes_buf.get(..written) else {
        return Err(WriteError::InvalidField);
    };
    let adapt_len = 184 - pes_len - payload.len();
    let hdr = header.encode(true, adapt_len != 0, true);
    out.reserve(TS_PACKET_SIZE);
    out.extend_from_slice(&hdr);
    if adapt_len != 0 {
        out.push((adapt_len - 1) as u8);
        if adapt_len > 1 {
            out.push(adapt.flags());
            let mut filler = adapt_len - 2;
            if let Some(pcr) = adapt.pcr {
                out.extend_from_slice(&pcr.encode());
                filler -= 6;
            }
            if filler > 0 {
                out.resize(out.len() + filler, 0xff);
            }
        }
    }
    out.extend_from_slice(pes_bytes);
    out.extend_from_slice(payload);
    Ok(())
}

/// Writes a single-packet Program Association Table (PAT) into `out`.
pub fn write_pat(
    out: &mut [u8; TS_PACKET_SIZE],
    header: PacketHeader,
    transport_stream_id: u16,
    version: u8,
    entries: &[PatEntry],
) -> Result<(), WriteError> {
    if version > 31 {
        return Err(WriteError::InvalidField);
    }
    let section_len = entries
        .len()
        .checked_mul(4)
        .and_then(|n| n.checked_add(9))
        .ok_or(WriteError::CapacityExceeded)?;
    // 1 byte pointer_field + 3 bytes table header + section_len must fit in 184 payload bytes.
    if 1 + 3 + section_len > 184 {
        return Err(WriteError::CapacityExceeded);
    }
    out.fill(0xff);
    let hdr = header.encode(true, false, true);
    let Some((dst_hdr, rest)) = out.split_first_chunk_mut::<4>() else {
        return Err(WriteError::CapacityExceeded);
    };
    *dst_hdr = hdr;
    let Some((pointer, section_buf)) = rest.split_first_mut() else {
        return Err(WriteError::CapacityExceeded);
    };
    *pointer = 0x00;

    let body_len = 3 + section_len - 4;
    let Some((section_data, crc_and_pad)) = section_buf.split_at_mut_checked(body_len) else {
        return Err(WriteError::CapacityExceeded);
    };
    let slen = section_len as u16;
    let tsid = transport_stream_id.to_be_bytes();
    let Some((sec_hdr, mut entry_dst)) = section_data.split_first_chunk_mut::<8>() else {
        return Err(WriteError::CapacityExceeded);
    };
    *sec_hdr = [
        0x00,
        0xb0 | (((slen >> 8) as u8) & 0x0f),
        slen as u8,
        tsid[0],
        tsid[1],
        0xc1 | ((version & 0x1f) << 1),
        0,
        0,
    ];
    for entry in entries {
        let pnum = entry.program_number.to_be_bytes();
        let pid = entry.pid.as_u16();
        let Some((slot, next)) = entry_dst.split_first_chunk_mut::<4>() else {
            return Err(WriteError::CapacityExceeded);
        };
        *slot = [pnum[0], pnum[1], 0xe0 | ((pid >> 8) as u8), pid as u8];
        entry_dst = next;
    }
    let crc = crc32_mpeg2(section_data).to_be_bytes();
    let Some((dst_crc, _)) = crc_and_pad.split_first_chunk_mut::<4>() else {
        return Err(WriteError::CapacityExceeded);
    };
    *dst_crc = crc;
    Ok(())
}

/// Writes a single-packet Program Map Table (PMT) into `out`.
pub fn write_pmt(
    out: &mut [u8; TS_PACKET_SIZE],
    header: PacketHeader,
    program_number: u16,
    version: u8,
    pcr_pid: Option<Pid>,
    streams: &[PmtStream<'_>],
) -> Result<(), WriteError> {
    if version > 31 {
        return Err(WriteError::InvalidField);
    }
    let mut streams_bytes = 0usize;
    for stream in streams {
        if stream.descriptors.len() > 0x0fff {
            return Err(WriteError::InvalidField);
        }
        streams_bytes = streams_bytes
            .checked_add(5)
            .and_then(|n| n.checked_add(stream.descriptors.len()))
            .ok_or(WriteError::CapacityExceeded)?;
    }
    let section_len = streams_bytes
        .checked_add(13)
        .ok_or(WriteError::CapacityExceeded)?;
    if 1 + 3 + section_len > 184 {
        return Err(WriteError::CapacityExceeded);
    }
    out.fill(0xff);
    let hdr = header.encode(true, false, true);
    let Some((dst_hdr, rest)) = out.split_first_chunk_mut::<4>() else {
        return Err(WriteError::CapacityExceeded);
    };
    *dst_hdr = hdr;
    let Some((pointer, section_buf)) = rest.split_first_mut() else {
        return Err(WriteError::CapacityExceeded);
    };
    *pointer = 0x00;

    let body_len = 3 + section_len - 4;
    let Some((section_data, crc_and_pad)) = section_buf.split_at_mut_checked(body_len) else {
        return Err(WriteError::CapacityExceeded);
    };
    let slen = section_len as u16;
    let pnum = program_number.to_be_bytes();
    let pcr = pcr_pid.unwrap_or(NULL_PID).as_u16();
    let Some((sec_hdr, mut es_dst)) = section_data.split_first_chunk_mut::<12>() else {
        return Err(WriteError::CapacityExceeded);
    };
    *sec_hdr = [
        0x02,
        0xb0 | (((slen >> 8) as u8) & 0x0f),
        slen as u8,
        pnum[0],
        pnum[1],
        0xc1 | ((version & 0x1f) << 1),
        0,
        0,
        0xe0 | ((pcr >> 8) as u8),
        pcr as u8,
        0xf0,
        0x00,
    ];
    for stream in streams {
        let pid = stream.pid.as_u16();
        let desc_len = stream.descriptors.len() as u16;
        let Some((es_hdr, next)) = es_dst.split_first_chunk_mut::<5>() else {
            return Err(WriteError::CapacityExceeded);
        };
        *es_hdr = [
            stream.raw_stream_type,
            0xe0 | ((pid >> 8) as u8),
            pid as u8,
            0xf0 | (((desc_len >> 8) as u8) & 0x0f),
            desc_len as u8,
        ];
        let Some((dst_desc, after)) = next.split_at_mut_checked(stream.descriptors.len()) else {
            return Err(WriteError::CapacityExceeded);
        };
        dst_desc.copy_from_slice(stream.descriptors);
        es_dst = after;
    }
    let crc = crc32_mpeg2(section_data).to_be_bytes();
    let Some((dst_crc, _)) = crc_and_pad.split_first_chunk_mut::<4>() else {
        return Err(WriteError::CapacityExceeded);
    };
    *dst_crc = crc;
    Ok(())
}
