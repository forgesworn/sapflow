//! Bounded, sans-IO push MPEG-TS demuxer with sync recovery, continuity checks and buffer reuse.

use super::ParseError;
use super::pes::{PesHeader, StreamId};
use super::psi::{
    MAX_PSI_SECTION_LEN, PmtStream, StreamType, parse_pat_section, parse_pmt_section,
};
use super::ts::{PAT_PID, Packet, Pid, SYNC_BYTE, TS_PACKET_SIZE};

/// Default unread partial/input limit (`8 MiB`).
pub const DEFAULT_MAX_INPUT_BYTES: usize = 8 * 1024 * 1024;
/// Default single-PES assembly and reservation limit (`8 MiB`).
pub const DEFAULT_MAX_PES_BYTES: usize = 8 * 1024 * 1024;
/// Default aggregate pending PES reservation limit (`16 MiB`).
pub const DEFAULT_MAX_PENDING_PES_BYTES: usize = 16 * 1024 * 1024;
/// Default cap on retained pooled buffer capacity between PES packets (`512 KiB`).
pub const DEFAULT_MAX_REUSABLE_PES_CAPACITY: usize = 512 * 1024;

const MAX_FREE_BUFS: usize = 4;
const MAX_PMT_PIDS: usize = 16;

/// Resource bounds and flush behaviour for [`Demuxer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DemuxConfig {
    /// Maximum accepted slice size combined with any trailing partial packet (`<= 8 MiB` default).
    pub max_input_bytes: usize,
    /// Maximum size/reservation of any single open PES assembly (`8 MiB` default).
    pub max_pes_bytes: usize,
    /// Maximum aggregate reserved bytes across all PIDs (`16 MiB` default).
    pub max_pending_pes_bytes: usize,
    /// Maximum allocation capacity retained in the internal reusable buffer pool (`512 KiB` default).
    pub max_reusable_pes_capacity: usize,
    /// Hold single-packet completed bounded PES headers (`PUSI = 1`) until the next `PUSI = 1`
    /// on that PID or [`Demuxer::finish`]; multi-packet continuations still flush on completion.
    pub defer_bounded_pes_flush: bool,
}

impl Default for DemuxConfig {
    fn default() -> Self {
        Self {
            max_input_bytes: DEFAULT_MAX_INPUT_BYTES,
            max_pes_bytes: DEFAULT_MAX_PES_BYTES,
            max_pending_pes_bytes: DEFAULT_MAX_PENDING_PES_BYTES,
            max_reusable_pes_capacity: DEFAULT_MAX_REUSABLE_PES_CAPACITY,
            defer_bounded_pes_flush: false,
        }
    }
}

/// One elementary stream declared in a parsed PMT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgramStream {
    /// Elementary stream PID.
    pub pid: Pid,
    /// Classified stream type (including Opus/AV1 descriptors).
    pub stream_type: StreamType,
    /// Raw H.222.0 `stream_type` byte.
    pub raw_stream_type: u8,
}

/// Current Program Map Table view emitted by [`DemuxEvent::Program`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProgramTable {
    /// Program number from the active PMT.
    pub program_number: u16,
    /// PMT version number (`0..=31`).
    pub version_number: u8,
    /// Optional PCR PID declared by the PMT.
    pub pcr_pid: Option<Pid>,
    /// Elementary streams listed in the PMT.
    pub streams: Vec<ProgramStream>,
}

/// Completed or flushed PES payload yielded to the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PesPacket<'a> {
    /// Transport PID carrying this PES packet.
    pub pid: Pid,
    /// Stream type last declared for `pid` in the PMT (or `StreamType::Other(0)` if unknown).
    pub stream_type: StreamType,
    /// Parsed PES header metadata.
    pub header: PesHeader,
    /// Elementary payload bytes (excluding TS/PES headers).
    pub data: &'a [u8],
    /// Declared payload length for bounded PES packets, or `None` for unbounded PES.
    pub expected_payload: Option<usize>,
}

/// Event yielded synchronously by [`Demuxer::push`] or [`Demuxer::finish`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DemuxEvent<'a> {
    /// A valid PMT updated the program layout.
    Program(&'a ProgramTable),
    /// A complete bounded PES or flushed prior unbounded PES is ready.
    Pes(PesPacket<'a>),
    /// Sync loss, TEI, continuity gap or discontinuity reset all pending PES assemblies.
    Reset {
        /// True when a wire `discontinuity_indicator` signalled an explicit clock cut.
        clock_cut: bool,
    },
    /// A malformed/overrun PES or orphaned continuation was discarded (`dropped_packets` incremented).
    PacketDropped,
}

/// Summary returned by [`Demuxer::finish`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FinishReport {
    /// True when `trim_audio_tail` cleanly discarded an incomplete final audio-only PES.
    pub trimmed_audio_tail: bool,
    /// True when any incomplete bounded PES remained at EOF and could not be cleanly trimmed.
    pub truncated_bounded_pes: bool,
    /// True when `< 188` trailing transport bytes remained at EOF.
    pub partial_ts_bytes: bool,
}

/// Error returned by [`Demuxer::push`] and [`Demuxer::finish`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DemuxError<E> {
    /// Input, single-PES, or aggregate pending PES limit was exceeded (sticky; all buffers freed).
    LimitExceeded,
    /// [`Demuxer::push`] called after [`Demuxer::finish`].
    Finished,
    /// Caller event callback returned `Err(E)`.
    Callback(E),
}

struct PendingPes {
    header: PesHeader,
    expected: Option<usize>,
    reserved: usize,
    buf: Vec<u8>,
}

struct PidState {
    pid: Pid,
    active_in_pmt: bool,
    stream_type: StreamType,
    last_cc: Option<u8>,
    last_packet: [u8; TS_PACKET_SIZE],
    pes: Option<PendingPes>,
}

impl PidState {
    const fn new(pid: Pid) -> Self {
        Self {
            pid,
            active_in_pmt: false,
            stream_type: StreamType::Other(0),
            last_cc: None,
            last_packet: [0u8; TS_PACKET_SIZE],
            pes: None,
        }
    }
}

struct PsiAssembler {
    expected_total: usize,
    len: usize,
    last_cc: Option<u8>,
    active: bool,
    buf: [u8; MAX_PSI_SECTION_LEN],
}

impl PsiAssembler {
    const fn new() -> Self {
        Self {
            expected_total: 0,
            len: 0,
            last_cc: None,
            active: false,
            buf: [0u8; MAX_PSI_SECTION_LEN],
        }
    }

    fn reset(&mut self) {
        self.expected_total = 0;
        self.len = 0;
        self.active = false;
    }

    /// Feeds one TS payload into the PSI section assembler.
    /// Returns `Ok(Some(len))` when `self.buf[..len]` holds a complete section,
    /// `Ok(None)` when waiting for a continuation packet, or `Err(ParseError)` on bad syntax.
    fn push(&mut self, pusi: bool, cc: u8, payload: &[u8]) -> Result<Option<usize>, ParseError> {
        if pusi {
            self.reset();
            let Some((&pointer, rest)) = payload.split_first() else {
                return Err(ParseError::Truncated);
            };
            let Some((_, section)) = rest.split_at_checked(usize::from(pointer)) else {
                return Err(ParseError::Truncated);
            };
            let Some((hdr, _)) = section.split_first_chunk::<3>() else {
                return Err(ParseError::Truncated);
            };
            let section_len = usize::from(u16::from_be_bytes([hdr[1] & 0x0f, hdr[2]]));
            let total = 3 + section_len;
            if section_len > 1021 || total > MAX_PSI_SECTION_LEN {
                return Err(ParseError::InvalidPsiSyntax);
            }
            self.expected_total = total;
            self.last_cc = Some(cc);
            let copy_len = section.len().min(total);
            let Some(chunk) = section.get(..copy_len) else {
                return Err(ParseError::Truncated);
            };
            let Some(dst) = self.buf.get_mut(..copy_len) else {
                return Err(ParseError::InvalidPsiSyntax);
            };
            dst.copy_from_slice(chunk);
            self.len = copy_len;
            if copy_len == total {
                self.active = false;
                return Ok(Some(total));
            }
            self.active = true;
            return Ok(None);
        }

        if !self.active {
            return Ok(None);
        }
        if self.last_cc.is_some_and(|prev| cc != ((prev + 1) & 0x0f)) {
            self.reset();
            return Err(ParseError::Truncated);
        }
        self.last_cc = Some(cc);
        let remaining = self.expected_total.saturating_sub(self.len);
        let copy_len = payload.len().min(remaining);
        let Some(chunk) = payload.get(..copy_len) else {
            self.reset();
            return Err(ParseError::Truncated);
        };
        let end = self.len + copy_len;
        let Some(dst) = self.buf.get_mut(self.len..end) else {
            self.reset();
            return Err(ParseError::InvalidPsiSyntax);
        };
        dst.copy_from_slice(chunk);
        self.len = end;
        if self.len == self.expected_total {
            self.active = false;
            return Ok(Some(self.expected_total));
        }
        Ok(None)
    }
}

/// Sans-IO push MPEG-TS demuxer.
pub struct Demuxer {
    config: DemuxConfig,
    partial_buf: [u8; TS_PACKET_SIZE],
    partial_len: usize,
    pat_asm: PsiAssembler,
    pmt_asm: PsiAssembler,
    pmt_pids: Vec<Pid>,
    pids: Vec<PidState>,
    mru: [Option<usize>; 2],
    free_bufs: Vec<Vec<u8>>,
    program: ProgramTable,
    pending_bytes: usize,
    dropped: u64,
    terminal: bool,
    failed: bool,
}

impl Demuxer {
    /// Creates a new demuxer with the supplied resource limits.
    #[must_use]
    pub fn new(config: DemuxConfig) -> Self {
        Self {
            config,
            partial_buf: [0u8; TS_PACKET_SIZE],
            partial_len: 0,
            pat_asm: PsiAssembler::new(),
            pmt_asm: PsiAssembler::new(),
            pmt_pids: Vec::with_capacity(2),
            pids: Vec::with_capacity(4),
            mru: [None, None],
            free_bufs: Vec::with_capacity(MAX_FREE_BUFS),
            program: ProgramTable::default(),
            pending_bytes: 0,
            dropped: 0,
            terminal: false,
            failed: false,
        }
    }

    /// Creates a new demuxer with [`DemuxConfig::default()`].
    #[must_use]
    pub fn with_defaults() -> Self {
        Self::new(DemuxConfig::default())
    }

    /// Current logical pending/reserved PES payload bytes across all PIDs.
    #[must_use]
    pub const fn pending_bytes(&self) -> usize {
        self.pending_bytes
    }

    /// Total dropped transport packets, malformed PES packets and continuity losses observed.
    #[must_use]
    pub const fn dropped_packets(&self) -> u64 {
        self.dropped
    }

    /// Last parsed Program Map Table, if any PMT has been decoded.
    #[must_use]
    pub fn program(&self) -> Option<&ProgramTable> {
        (!self.program.streams.is_empty() || self.program.pcr_pid.is_some())
            .then_some(&self.program)
    }

    /// True if a resource limit caused sticky failure.
    #[must_use]
    pub const fn is_failed(&self) -> bool {
        self.failed
    }

    /// True after [`Demuxer::finish`] has been called.
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        self.terminal
    }

    /// Returns the last observed payload continuity counter (`0..=15`) on `pid`, if any.
    #[must_use]
    pub fn last_continuity(&self, pid: Pid) -> Option<u8> {
        self.find_pid(pid)
            .and_then(|idx| self.pids.get(idx))
            .and_then(|state| state.last_cc)
    }

    /// Pushes raw TS bytes of arbitrary alignment and length.
    pub fn push<E>(
        &mut self,
        data: &[u8],
        mut on_event: impl FnMut(DemuxEvent<'_>) -> Result<(), E>,
    ) -> Result<(), DemuxError<E>> {
        if self.terminal {
            return Err(DemuxError::Finished);
        }
        if self.failed {
            return Err(DemuxError::LimitExceeded);
        }
        if self
            .partial_len
            .checked_add(data.len())
            .is_none_or(|total| total > self.config.max_input_bytes)
        {
            self.dropped = self.dropped.saturating_add(1);
            self.fail_limit();
            return Err(DemuxError::LimitExceeded);
        }

        let mut pos = 0usize;
        if self.partial_len > 0 {
            let need = TS_PACKET_SIZE - self.partial_len;
            if data.len() < need {
                let end = self.partial_len + data.len();
                if let Some(dst) = self.partial_buf.get_mut(self.partial_len..end) {
                    dst.copy_from_slice(data);
                    self.partial_len = end;
                }
                return Ok(());
            }
            if let (Some(src), Some(dst)) = (
                data.get(..need),
                self.partial_buf.get_mut(self.partial_len..TS_PACKET_SIZE),
            ) {
                dst.copy_from_slice(src);
            }
            self.partial_len = 0;
            pos = need;
            let raw = self.partial_buf;
            self.process_packet(&raw, &mut on_event)?;
        }

        while pos < data.len() {
            let Some(rest) = data.get(pos..) else {
                break;
            };
            if rest.first().copied() != Some(SYNC_BYTE) {
                let skip = rest
                    .iter()
                    .position(|&b| b == SYNC_BYTE)
                    .unwrap_or(rest.len());
                pos += skip;
                self.dropped = self.dropped.saturating_add(1);
                self.clear_all_pes();
                on_event(DemuxEvent::Reset { clock_cut: false }).map_err(DemuxError::Callback)?;
                continue;
            }
            if let Some((pkt, _)) = rest.split_first_chunk::<TS_PACKET_SIZE>() {
                pos += TS_PACKET_SIZE;
                self.process_packet(pkt, &mut on_event)?;
            } else {
                if let Some(dst) = self.partial_buf.get_mut(..rest.len()) {
                    dst.copy_from_slice(rest);
                    self.partial_len = rest.len();
                }
                break;
            }
        }
        Ok(())
    }

    /// Signals that the underlying transport dropped packets before the next pushed bytes.
    ///
    /// Clears open PES assemblies, discards unaligned partial bytes and resets per-PID continuity
    /// expectations so the next packet on each PID starts a fresh sequence.
    pub fn transport_gap(&mut self) {
        if self.terminal || self.failed {
            return;
        }
        self.dropped = self.dropped.saturating_add(1);
        self.partial_len = 0;
        self.pat_asm.reset();
        self.pmt_asm.reset();
        self.clear_all_pes();
        for state in &mut self.pids {
            state.last_cc = None;
        }
    }

    /// Marks end-of-stream and resolves any remaining partial TS bytes and open PES buffers.
    ///
    /// Unbounded PES tails (typical of video) are discarded silently without counting loss.
    /// Incomplete bounded PES tails report [`FinishReport::truncated_bounded_pes`], unless
    /// `trim_audio_tail` is true with zero prior drops/partial TS bytes and every incomplete
    /// bounded PES is audio (`0xc0..=0xdf`).
    pub fn finish<E>(
        &mut self,
        trim_audio_tail: bool,
        mut on_event: impl FnMut(DemuxEvent<'_>) -> Result<(), E>,
    ) -> Result<FinishReport, DemuxError<E>> {
        if self.terminal {
            return Ok(FinishReport::default());
        }
        self.terminal = true;
        if self.failed {
            self.free_bufs.clear();
            return Ok(FinishReport::default());
        }
        let mut report = FinishReport::default();
        if self.partial_len != 0 {
            report.partial_ts_bytes = true;
            self.dropped = self.dropped.saturating_add(1);
            self.partial_len = 0;
        }

        // Release any complete bounded PES (only possible if a callback previously failed).
        let mut incomplete_bounded = 0usize;
        let mut all_incomplete_audio = true;
        for state in &self.pids {
            if let Some(pes) = &state.pes
                && let Some(expected) = pes.expected
                && pes.buf.len() < expected
            {
                incomplete_bounded += 1;
                if !pes.header.stream_id.is_audio() {
                    all_incomplete_audio = false;
                }
            }
        }

        let can_trim = trim_audio_tail
            && !report.partial_ts_bytes
            && self.dropped == 0
            && incomplete_bounded > 0
            && all_incomplete_audio;

        let mut callback_err: Option<E> = None;
        for state in &mut self.pids {
            let Some(pes) = state.pes.take() else {
                continue;
            };
            self.pending_bytes = self.pending_bytes.saturating_sub(pes.reserved);
            if let Some(expected) = pes.expected
                && pes.buf.len() == expected
                && callback_err.is_none()
            {
                let pkt = PesPacket {
                    pid: state.pid,
                    stream_type: state.stream_type,
                    header: pes.header,
                    data: &pes.buf,
                    expected_payload: pes.expected,
                };
                if let Err(err) = on_event(DemuxEvent::Pes(pkt)) {
                    callback_err = Some(err);
                }
            } else if let Some(expected) = pes.expected
                && pes.buf.len() < expected
            {
                if can_trim {
                    report.trimmed_audio_tail = true;
                } else {
                    report.truncated_bounded_pes = true;
                    self.dropped = self.dropped.saturating_add(1);
                }
            }
        }
        self.pending_bytes = 0;
        self.free_bufs.clear();
        if let Some(err) = callback_err {
            return Err(DemuxError::Callback(err));
        }
        Ok(report)
    }

    fn fail_limit(&mut self) {
        self.failed = true;
        self.partial_len = 0;
        self.pat_asm.reset();
        self.pmt_asm.reset();
        self.clear_all_pes();
        self.pids.clear();
        self.mru = [None, None];
        self.free_bufs.clear();
    }

    fn clear_all_pes(&mut self) {
        let max_cap = self.config.max_reusable_pes_capacity;
        for state in &mut self.pids {
            if let Some(pes) = state.pes.take() {
                self.pending_bytes = self.pending_bytes.saturating_sub(pes.reserved);
                recycle_into(&mut self.free_bufs, max_cap, pes.buf);
            }
        }
        self.pending_bytes = 0;
    }

    fn take_reusable_buf(&mut self) -> Vec<u8> {
        self.free_bufs.pop().unwrap_or_default()
    }

    fn recycle_buf(&mut self, buf: Vec<u8>) {
        recycle_into(
            &mut self.free_bufs,
            self.config.max_reusable_pes_capacity,
            buf,
        );
    }

    fn find_pid(&self, pid: Pid) -> Option<usize> {
        if let Some(idx) = self.mru[0]
            && self.pids.get(idx).is_some_and(|s| s.pid == pid)
        {
            return Some(idx);
        }
        if let Some(idx) = self.mru[1]
            && self.pids.get(idx).is_some_and(|s| s.pid == pid)
        {
            return Some(idx);
        }
        self.pids.iter().position(|s| s.pid == pid)
    }

    fn touch_mru(&mut self, idx: usize) {
        touch_mru_slots(&mut self.mru, idx);
    }

    fn is_pmt_pid(&self, pid: Pid) -> bool {
        self.pmt_pids.contains(&pid)
    }

    fn process_packet<E>(
        &mut self,
        raw: &[u8; TS_PACKET_SIZE],
        on_event: &mut impl FnMut(DemuxEvent<'_>) -> Result<(), E>,
    ) -> Result<(), DemuxError<E>> {
        let Ok(pkt) = Packet::parse(raw) else {
            self.dropped = self.dropped.saturating_add(1);
            self.clear_all_pes();
            on_event(DemuxEvent::Reset { clock_cut: false }).map_err(DemuxError::Callback)?;
            return Ok(());
        };

        let pid = pkt.header.pid;
        if pid == PAT_PID {
            if pkt.header.transport_error_indicator {
                self.dropped = self.dropped.saturating_add(1);
                self.pat_asm.reset();
                self.clear_all_pes();
                on_event(DemuxEvent::Reset { clock_cut: false }).map_err(DemuxError::Callback)?;
                return Ok(());
            }
            if let Some(payload) = pkt.payload {
                self.handle_pat(
                    pkt.header.payload_unit_start_indicator,
                    pkt.header.continuity_counter.as_u8(),
                    payload,
                    on_event,
                )?;
            }
            return Ok(());
        }

        if self.is_pmt_pid(pid) {
            if pkt.header.transport_error_indicator {
                self.dropped = self.dropped.saturating_add(1);
                self.pmt_asm.reset();
                self.clear_all_pes();
                on_event(DemuxEvent::Reset { clock_cut: false }).map_err(DemuxError::Callback)?;
                return Ok(());
            }
            if let Some(payload) = pkt.payload {
                self.handle_pmt(
                    pkt.header.payload_unit_start_indicator,
                    pkt.header.continuity_counter.as_u8(),
                    payload,
                    on_event,
                )?;
            }
            return Ok(());
        }

        let Some(pid_idx) = self.find_pid(pid).filter(|&i| {
            self.pids
                .get(i)
                .is_some_and(|s| s.active_in_pmt || s.pes.is_some())
        }) else {
            // Unregistered PIDs (such as NULL 0x1fff) are ignored cleanly.
            return Ok(());
        };
        self.touch_mru(pid_idx);

        let tei = pkt.header.transport_error_indicator;
        let pusi = pkt.header.payload_unit_start_indicator;
        let cc = pkt.header.continuity_counter.as_u8();
        let discontinuity = pkt.adaptation.is_some_and(|af| af.discontinuity_indicator);
        let payload = pkt.payload.filter(|p| !p.is_empty());
        let carries_pes = payload.is_some();

        let (previous_cc, is_exact_duplicate) = match self.pids.get(pid_idx) {
            Some(state) => {
                let dup = carries_pes
                    && !discontinuity
                    && !tei
                    && state.last_cc == Some(cc)
                    && state.last_packet == *raw;
                (state.last_cc, dup)
            }
            None => (None, false),
        };

        if is_exact_duplicate {
            return Ok(());
        }

        let gap = carries_pes && previous_cc.is_some_and(|last| cc != ((last + 1) & 0x0f));
        let clock_cut = discontinuity && (previous_cc.is_some() || self.dropped > 0);
        let reset = tei || gap || clock_cut;

        if (carries_pes || (discontinuity && previous_cc.is_some()))
            && let Some(state) = self.pids.get_mut(pid_idx)
        {
            state.last_cc = Some(cc);
            state.last_packet = *raw;
        }

        if reset {
            self.dropped = self.dropped.saturating_add(1);
            self.clear_all_pes();
            on_event(DemuxEvent::Reset { clock_cut }).map_err(DemuxError::Callback)?;
            if tei {
                return Ok(());
            }
        }

        let Some(pes_bytes) = payload else {
            return Ok(());
        };

        if pusi {
            self.handle_pes_start(pid_idx, pes_bytes, on_event)
        } else {
            self.handle_pes_continuation(pid_idx, pes_bytes, on_event)
        }
    }

    fn handle_pat<E>(
        &mut self,
        pusi: bool,
        cc: u8,
        payload: &[u8],
        on_event: &mut impl FnMut(DemuxEvent<'_>) -> Result<(), E>,
    ) -> Result<(), DemuxError<E>> {
        match self.pat_asm.push(pusi, cc, payload) {
            Ok(Some(len)) => {
                let Some(section) = self.pat_asm.buf.get(..len) else {
                    self.dropped = self.dropped.saturating_add(1);
                    on_event(DemuxEvent::PacketDropped).map_err(DemuxError::Callback)?;
                    return Ok(());
                };
                let Ok(pat) = parse_pat_section(section) else {
                    self.dropped = self.dropped.saturating_add(1);
                    on_event(DemuxEvent::PacketDropped).map_err(DemuxError::Callback)?;
                    return Ok(());
                };
                self.pmt_pids.clear();
                for entry in pat.entries() {
                    if entry.program_number != 0
                        && self.pmt_pids.len() < MAX_PMT_PIDS
                        && !self.pmt_pids.contains(&entry.pid)
                    {
                        self.pmt_pids.push(entry.pid);
                    }
                }
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(_) => {
                self.dropped = self.dropped.saturating_add(1);
                on_event(DemuxEvent::PacketDropped).map_err(DemuxError::Callback)?;
                Ok(())
            }
        }
    }

    fn handle_pmt<E>(
        &mut self,
        pusi: bool,
        cc: u8,
        payload: &[u8],
        on_event: &mut impl FnMut(DemuxEvent<'_>) -> Result<(), E>,
    ) -> Result<(), DemuxError<E>> {
        match self.pmt_asm.push(pusi, cc, payload) {
            Ok(Some(len)) => {
                let Some(section) = self.pmt_asm.buf.get(..len) else {
                    self.dropped = self.dropped.saturating_add(1);
                    on_event(DemuxEvent::PacketDropped).map_err(DemuxError::Callback)?;
                    return Ok(());
                };
                let Ok(pmt) = parse_pmt_section(section) else {
                    self.dropped = self.dropped.saturating_add(1);
                    on_event(DemuxEvent::PacketDropped).map_err(DemuxError::Callback)?;
                    return Ok(());
                };
                self.program.program_number = pmt.program_number;
                self.program.version_number = pmt.version_number;
                self.program.pcr_pid = pmt.pcr_pid;
                self.program.streams.clear();
                for state in &mut self.pids {
                    state.active_in_pmt = false;
                }
                for PmtStream {
                    stream_type,
                    raw_stream_type,
                    pid,
                    ..
                } in pmt.streams()
                {
                    self.program.streams.push(ProgramStream {
                        pid,
                        stream_type,
                        raw_stream_type,
                    });
                }
                for stream in &self.program.streams {
                    let idx = get_or_insert_pid_in(&mut self.pids, &mut self.mru, stream.pid);
                    if let Some(state) = self.pids.get_mut(idx) {
                        state.active_in_pmt = true;
                        state.stream_type = stream.stream_type;
                    }
                }
                on_event(DemuxEvent::Program(&self.program)).map_err(DemuxError::Callback)
            }
            Ok(None) => Ok(()),
            Err(_) => {
                self.dropped = self.dropped.saturating_add(1);
                on_event(DemuxEvent::PacketDropped).map_err(DemuxError::Callback)?;
                Ok(())
            }
        }
    }

    fn handle_pes_start<E>(
        &mut self,
        pid_idx: usize,
        bytes: &[u8],
        on_event: &mut impl FnMut(DemuxEvent<'_>) -> Result<(), E>,
    ) -> Result<(), DemuxError<E>> {
        let Ok(parsed) = PesHeader::parse(bytes) else {
            self.dropped = self.dropped.saturating_add(1);
            on_event(DemuxEvent::PacketDropped).map_err(DemuxError::Callback)?;
            return Ok(());
        };

        let new_reserved = parsed
            .expected_payload
            .unwrap_or(0)
            .max(parsed.payload.len());
        let Some(transient) = self.pending_bytes.checked_add(new_reserved) else {
            self.dropped = self.dropped.saturating_add(1);
            self.fail_limit();
            return Err(DemuxError::LimitExceeded);
        };
        if new_reserved > self.config.max_pes_bytes || transient > self.config.max_pending_pes_bytes
        {
            self.dropped = self.dropped.saturating_add(1);
            self.fail_limit();
            return Err(DemuxError::LimitExceeded);
        }

        let Some((pid, stream_type, prev_pes)) = self
            .pids
            .get_mut(pid_idx)
            .map(|state| (state.pid, state.stream_type, state.pes.take()))
        else {
            return Ok(());
        };

        if let Some(prev) = prev_pes {
            self.pending_bytes = self.pending_bytes.saturating_sub(prev.reserved);
            if prev.expected.is_none() || prev.expected == Some(prev.buf.len()) {
                let event = PesPacket {
                    pid,
                    stream_type,
                    header: prev.header,
                    data: &prev.buf,
                    expected_payload: prev.expected,
                };
                let res = on_event(DemuxEvent::Pes(event));
                self.recycle_buf(prev.buf);
                res.map_err(DemuxError::Callback)?;
            } else {
                // Bounded PES was cut off before reaching its declared length.
                self.recycle_buf(prev.buf);
                self.dropped = self.dropped.saturating_add(1);
                on_event(DemuxEvent::PacketDropped).map_err(DemuxError::Callback)?;
            }
        }

        if !self.config.defer_bounded_pes_flush
            && parsed.expected_payload == Some(parsed.payload.len())
        {
            let event = PesPacket {
                pid,
                stream_type,
                header: parsed.header,
                data: parsed.payload,
                expected_payload: parsed.expected_payload,
            };
            on_event(DemuxEvent::Pes(event)).map_err(DemuxError::Callback)?;
            return Ok(());
        }

        let mut buf = self.take_reusable_buf();
        buf.extend_from_slice(parsed.payload);
        self.pending_bytes = self.pending_bytes.saturating_add(new_reserved);
        if let Some(state) = self.pids.get_mut(pid_idx) {
            state.pes = Some(PendingPes {
                header: parsed.header,
                expected: parsed.expected_payload,
                reserved: new_reserved,
                buf,
            });
        }
        Ok(())
    }

    fn handle_pes_continuation<E>(
        &mut self,
        pid_idx: usize,
        bytes: &[u8],
        on_event: &mut impl FnMut(DemuxEvent<'_>) -> Result<(), E>,
    ) -> Result<(), DemuxError<E>> {
        let Some((pid, stream_type)) = self
            .pids
            .get(pid_idx)
            .map(|state| (state.pid, state.stream_type))
        else {
            return Ok(());
        };

        let Some(open) = self.pids.get(pid_idx).and_then(|state| state.pes.as_ref()) else {
            self.dropped = self.dropped.saturating_add(1);
            on_event(DemuxEvent::PacketDropped).map_err(DemuxError::Callback)?;
            return Ok(());
        };

        let Some(new_len) = open.buf.len().checked_add(bytes.len()) else {
            self.dropped = self.dropped.saturating_add(1);
            self.fail_limit();
            return Err(DemuxError::LimitExceeded);
        };

        if open.expected.is_some_and(|exp| new_len > exp) {
            if let Some(old) = self.pids.get_mut(pid_idx).and_then(|s| s.pes.take()) {
                self.pending_bytes = self.pending_bytes.saturating_sub(old.reserved);
                self.recycle_buf(old.buf);
            }
            self.dropped = self.dropped.saturating_add(1);
            on_event(DemuxEvent::PacketDropped).map_err(DemuxError::Callback)?;
            return Ok(());
        }

        let new_reserved = open.expected.unwrap_or(0).max(new_len);
        let Some(new_total) = self
            .pending_bytes
            .checked_sub(open.reserved)
            .and_then(|other| other.checked_add(new_reserved))
        else {
            self.dropped = self.dropped.saturating_add(1);
            self.fail_limit();
            return Err(DemuxError::LimitExceeded);
        };
        if new_reserved > self.config.max_pes_bytes || new_total > self.config.max_pending_pes_bytes
        {
            self.dropped = self.dropped.saturating_add(1);
            self.fail_limit();
            return Err(DemuxError::LimitExceeded);
        }

        self.pending_bytes = new_total;
        let completed = {
            let Some(state) = self.pids.get_mut(pid_idx) else {
                return Ok(());
            };
            let Some(open) = state.pes.as_mut() else {
                return Ok(());
            };
            open.buf.extend_from_slice(bytes);
            open.reserved = new_reserved;
            if open.expected == Some(open.buf.len()) {
                state.pes.take()
            } else {
                None
            }
        };

        if let Some(done) = completed {
            self.pending_bytes = self.pending_bytes.saturating_sub(done.reserved);
            let event = PesPacket {
                pid,
                stream_type,
                header: done.header,
                data: &done.buf,
                expected_payload: done.expected,
            };
            let res = on_event(DemuxEvent::Pes(event));
            self.recycle_buf(done.buf);
            res.map_err(DemuxError::Callback)?;
        }
        Ok(())
    }
}

impl Default for Demuxer {
    fn default() -> Self {
        Self::with_defaults()
    }
}

/// Checks whether `stream_id` requires an optional PES header (re-exported convenience check).
#[must_use]
pub const fn stream_has_optional_header(stream_id: u8) -> bool {
    StreamId::new(stream_id).has_optional_header()
}

fn recycle_into(free_bufs: &mut Vec<Vec<u8>>, max_cap: usize, mut buf: Vec<u8>) {
    if free_bufs.len() >= MAX_FREE_BUFS {
        return;
    }
    buf.clear();
    if buf.capacity() > max_cap {
        buf.shrink_to(max_cap);
    }
    free_bufs.push(buf);
}

fn touch_mru_slots(mru: &mut [Option<usize>; 2], idx: usize) {
    if mru[0] != Some(idx) {
        mru[1] = mru[0];
        mru[0] = Some(idx);
    }
}

fn get_or_insert_pid_in(pids: &mut Vec<PidState>, mru: &mut [Option<usize>; 2], pid: Pid) -> usize {
    if let Some(idx) = mru[0]
        && pids.get(idx).is_some_and(|s| s.pid == pid)
    {
        return idx;
    }
    if let Some(idx) = mru[1]
        && pids.get(idx).is_some_and(|s| s.pid == pid)
    {
        touch_mru_slots(mru, idx);
        return idx;
    }
    if let Some(idx) = pids.iter().position(|s| s.pid == pid) {
        touch_mru_slots(mru, idx);
        return idx;
    }
    let idx = pids.len();
    pids.push(PidState::new(pid));
    touch_mru_slots(mru, idx);
    idx
}
