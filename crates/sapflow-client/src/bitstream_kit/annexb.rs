//! Zero-copy Annex-B (`00 00 01` / `00 00 00 01`) and length-prefixed (AVCC/HVCC) NAL framing.

use super::Error;

/// Default hard upper bound on one NAL unit payload (`4 MiB`).
pub const MAX_NAL_BYTES: usize = 4 * 1024 * 1024;

/// Finds the smallest index `i` such that `bytes[i] == 0 && bytes[i + 1] == 0`
/// using 32-byte array chunks in pure safe Rust.
#[inline]
pub(crate) fn find_zero_pair(bytes: &[u8]) -> Option<usize> {
    let (_, shifted) = bytes.split_first()?;
    let (a_chunks, _) = bytes.as_chunks::<32>();
    let (b_chunks, _) = shifted.as_chunks::<32>();
    let mut offset = 0usize;
    for (a, b) in a_chunks.iter().zip(b_chunks.iter()) {
        let min_or = a
            .iter()
            .zip(b.iter())
            .fold(0xffu8, |acc, (&x, &y)| acc.min(x | y));
        if min_or == 0 {
            for (j, (&x, &y)) in a.iter().zip(b.iter()).enumerate() {
                if (x | y) == 0 {
                    return Some(offset + j);
                }
            }
        }
        offset += 32;
    }
    if let Some(tail) = bytes.get(offset..) {
        for (j, w) in tail.windows(2).enumerate() {
            if let [0, 0] = *w {
                return Some(offset + j);
            }
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanState {
    Start,
    StartTwoZero,
    InUnit,
}

/// Zero-copy iterator over NAL unit slices in an H.264/HEVC Annex-B byte stream.
///
/// Discards bytes preceding the first start code (`00 00 01` or `00 00 00 01`)
/// and yields each complete NAL slice between start codes, matching exact
/// byte-stream framing without allocating or copying NAL payloads.
#[derive(Debug, Clone, Copy)]
pub struct AnnexBNals<'a> {
    buf: &'a [u8],
    pos: usize,
    state: ScanState,
    unit_start: Option<usize>,
}

impl<'a> AnnexBNals<'a> {
    /// Creates an iterator over Annex-B start-code-delimited NAL units in `buf`.
    #[must_use]
    pub const fn new(buf: &'a [u8]) -> Self {
        Self {
            buf,
            pos: 0,
            state: ScanState::Start,
            unit_start: None,
        }
    }
}

impl<'a> Iterator for AnnexBNals<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        let bytes = self.buf;
        while self.pos < bytes.len() {
            match self.state {
                ScanState::Start => {
                    let Some(tail) = bytes.get(self.pos..) else {
                        break;
                    };
                    if let Some(rel) = find_zero_pair(tail) {
                        self.pos += rel + 2;
                        self.state = ScanState::StartTwoZero;
                    } else {
                        self.pos = bytes.len();
                    }
                }
                ScanState::StartTwoZero => {
                    let Some(&b) = bytes.get(self.pos) else {
                        break;
                    };
                    self.pos += 1;
                    match b {
                        0 => {}
                        1 => {
                            self.unit_start = Some(self.pos);
                            self.state = ScanState::InUnit;
                        }
                        _ => {
                            self.state = ScanState::Start;
                        }
                    }
                }
                ScanState::InUnit => {
                    let Some(tail) = bytes.get(self.pos..) else {
                        break;
                    };
                    let Some(rel) = find_zero_pair(tail) else {
                        self.pos = bytes.len();
                        break;
                    };
                    let z = self.pos + rel;
                    match bytes.get(z + 2) {
                        Some(&0) => {
                            let start = self.unit_start.take();
                            self.pos = z + 3;
                            self.state = ScanState::StartTwoZero;
                            if let Some(s) = start
                                && let Some(nal) = bytes.get(s..z)
                            {
                                return Some(nal);
                            }
                        }
                        Some(&1) => {
                            let start = self.unit_start;
                            self.pos = z + 3;
                            self.unit_start = Some(self.pos);
                            if let Some(s) = start
                                && let Some(nal) = bytes.get(s..z)
                            {
                                return Some(nal);
                            }
                        }
                        Some(_) => {
                            self.pos = z + 3;
                        }
                        None => {
                            self.pos = bytes.len();
                            break;
                        }
                    }
                }
            }
        }

        if let Some(s) = self.unit_start.take() {
            self.state = ScanState::Start;
            return bytes.get(s..);
        }
        None
    }
}

/// Zero-copy iterator over length-prefixed NAL units (AVCC / HVCC wire layout).
///
/// Supports `nal_length_size` in `1..=4` and stops if a length is zero,
/// exceeds `max_nal_bytes`, or runs past the end of `buf`. Call
/// [`LengthPrefixedNals::had_error`] to inspect whether parsing stopped short.
#[derive(Debug, Clone, Copy)]
pub struct LengthPrefixedNals<'a> {
    buf: &'a [u8],
    length_size: usize,
    max_nal_bytes: usize,
    truncated: bool,
}

impl<'a> LengthPrefixedNals<'a> {
    /// Creates an iterator over length-prefixed NALs using `length_size` (`1..=4`).
    #[must_use]
    pub const fn new(buf: &'a [u8], length_size: usize) -> Self {
        Self::with_max_nal(buf, length_size, MAX_NAL_BYTES)
    }

    /// Creates an iterator with an explicit maximum single-NAL payload size.
    #[must_use]
    pub const fn with_max_nal(buf: &'a [u8], length_size: usize, max_nal_bytes: usize) -> Self {
        let valid = length_size >= 1 && length_size <= 4;
        Self {
            buf: if valid { buf } else { &[] },
            length_size,
            max_nal_bytes,
            truncated: !valid,
        }
    }

    /// Whether iteration stopped due to an invalid length prefix or truncated tail.
    #[must_use]
    pub const fn had_error(&self) -> bool {
        self.truncated || !self.buf.is_empty()
    }
}

impl<'a> Iterator for LengthPrefixedNals<'a> {
    type Item = &'a [u8];

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.buf.len() <= self.length_size {
            if !self.buf.is_empty() {
                self.truncated = true;
            }
            return None;
        }
        let (len_bytes, rest) = self.buf.split_at_checked(self.length_size)?;
        let len = match len_bytes {
            [a] => usize::from(*a),
            [a, b] => usize::from(u16::from_be_bytes([*a, *b])),
            [a, b, c] => (usize::from(*a) << 16) | (usize::from(*b) << 8) | usize::from(*c),
            [a, b, c, d] => u32::from_be_bytes([*a, *b, *c, *d]) as usize,
            _ => {
                self.truncated = true;
                return None;
            }
        };
        if len == 0 || len > self.max_nal_bytes || len > rest.len() {
            self.truncated = true;
            return None;
        }
        let (nal, tail) = rest.split_at_checked(len)?;
        self.buf = tail;
        Some(nal)
    }
}

/// Writes one NAL unit prefixed by a 4-byte Annex-B start code (`00 00 00 01`)
/// into `out`, returning the slice written and the unused tail on `Ok`.
pub fn write_annexb_nal<'a>(
    nal: &[u8],
    out: &'a mut [u8],
) -> Result<(&'a [u8], &'a mut [u8]), Error> {
    if nal.is_empty() {
        return Err(Error::InvalidFormat);
    }
    let need = nal.len().checked_add(4).ok_or(Error::LimitExceeded)?;
    if out.len() < need {
        return Err(Error::Capacity { required: need });
    }
    let (written, rest) = out.split_at_mut(need);
    let Some((hdr, body)) = written.split_first_chunk_mut::<4>() else {
        return Err(Error::Capacity { required: need });
    };
    *hdr = [0, 0, 0, 1];
    body.copy_from_slice(nal);
    Ok((written, rest))
}

/// Converts a sequence of length-prefixed NALs into Annex-B (`00 00 00 01` per NAL).
pub fn length_prefixed_to_annexb(data: &[u8], length_size: usize) -> Result<Vec<u8>, Error> {
    if !(1..=4).contains(&length_size) {
        return Err(Error::InvalidFormat);
    }
    let mut out_len = 0usize;
    let mut count_iter = LengthPrefixedNals::new(data, length_size);
    for nal in &mut count_iter {
        out_len = out_len
            .checked_add(4 + nal.len())
            .ok_or(Error::LimitExceeded)?;
    }
    if count_iter.truncated {
        return Err(Error::Truncated);
    }
    let mut out = Vec::new();
    out.try_reserve_exact(out_len)
        .map_err(|_| Error::Allocation)?;
    for nal in LengthPrefixedNals::new(data, length_size) {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    Ok(out)
}

/// Converts an Annex-B buffer into 4-byte length-prefixed NALs.
pub fn annexb_to_length_prefixed(data: &[u8]) -> Result<Vec<u8>, Error> {
    let mut out_len = 0usize;
    for nal in AnnexBNals::new(data) {
        if nal.is_empty() || nal.len() > MAX_NAL_BYTES {
            continue;
        }
        out_len = out_len
            .checked_add(4 + nal.len())
            .ok_or(Error::LimitExceeded)?;
    }
    let mut out = Vec::new();
    out.try_reserve_exact(out_len)
        .map_err(|_| Error::Allocation)?;
    for nal in AnnexBNals::new(data) {
        if nal.is_empty() || nal.len() > MAX_NAL_BYTES {
            continue;
        }
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }
    Ok(out)
}
