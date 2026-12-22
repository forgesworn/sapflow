//! Zero-copy big-endian bit readers for raw bitstreams and H.264/HEVC RBSP.
//!
//! [`RbspBitReader`] removes `0x00 0x00 0x03` emulation-prevention bytes on the
//! fly without copying into an intermediate buffer.

use super::Error;

/// Maximum leading zero bits permitted in a single Exp-Golomb code (`u32`).
const MAX_EG_LEADING_ZEROS: u8 = 31;

/// Maximum leading zero bits permitted in AV1 `uvlc()`.
const MAX_UVLC_LEADING_ZEROS: u8 = 64;

/// Zero-copy MSB-first bit reader over raw bytes (no emulation prevention).
#[derive(Debug, Clone, Copy)]
pub struct BitReader<'a> {
    bytes: &'a [u8],
    pos: usize,
    cache: u64,
    bits_left: u8,
}

impl<'a> BitReader<'a> {
    /// Creates a new raw bit reader over `bytes`.
    #[must_use]
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            cache: 0,
            bits_left: 0,
        }
    }

    /// Number of unread bits remaining across `cache` and tail bytes.
    #[must_use]
    pub fn bits_remaining(&self) -> usize {
        self.bytes
            .len()
            .saturating_sub(self.pos)
            .saturating_mul(8)
            .saturating_add(usize::from(self.bits_left))
    }

    /// Whether the reader is currently aligned to an 8-bit byte boundary.
    #[must_use]
    pub const fn byte_aligned(&self) -> bool {
        self.bits_left.is_multiple_of(8)
    }

    #[inline]
    fn refill(&mut self) {
        while self.bits_left <= 56 {
            let Some(&b) = self.bytes.get(self.pos) else {
                break;
            };
            self.pos += 1;
            self.cache = (self.cache << 8) | u64::from(b);
            self.bits_left += 8;
        }
    }

    /// Reads one bit as a `bool`.
    #[inline]
    pub fn read_bit(&mut self) -> Result<bool, Error> {
        Ok(self.read_bits(1)? != 0)
    }

    /// Reads `n` bits (`0..=32`) MSB-first as a `u32`.
    #[inline]
    pub fn read_bits(&mut self, n: u8) -> Result<u32, Error> {
        if n > 32 {
            return Err(Error::InvalidFormat);
        }
        if n == 0 {
            return Ok(0);
        }
        if self.bits_left < n {
            self.refill();
            if self.bits_left < n {
                return Err(Error::Truncated);
            }
        }
        self.bits_left -= n;
        let shift = self.bits_left;
        let mask = if n == 32 {
            u64::from(u32::MAX)
        } else {
            (1u64 << n) - 1
        };
        Ok(((self.cache >> shift) & mask) as u32)
    }

    /// Reads `n` bits (`0..=64`) MSB-first as a `u64`.
    pub fn read_bits_u64(&mut self, n: u8) -> Result<u64, Error> {
        if n > 64 {
            return Err(Error::InvalidFormat);
        }
        if n <= 32 {
            return self.read_bits(n).map(u64::from);
        }
        let hi = self.read_bits(n - 32)?;
        let lo = self.read_bits(32)?;
        Ok((u64::from(hi) << 32) | u64::from(lo))
    }

    /// Skips `n` bits cleanly.
    pub fn skip_bits(&mut self, mut n: usize) -> Result<(), Error> {
        if n > self.bits_remaining() {
            return Err(Error::Truncated);
        }
        if n <= usize::from(self.bits_left) {
            self.bits_left -= n as u8;
            return Ok(());
        }
        n -= usize::from(self.bits_left);
        self.bits_left = 0;
        let bytes = n / 8;
        let rem = (n % 8) as u8;
        self.pos = self.pos.saturating_add(bytes);
        if rem > 0 {
            let _ = self.read_bits(rem)?;
        }
        Ok(())
    }

    /// Reads an AV1 variable-length unsigned integer (`uvlc()`, AV1 section 4.10.3).
    pub fn read_uvlc(&mut self) -> Result<u32, Error> {
        let mut leading_zeros = 0u8;
        while !self.read_bit()? {
            leading_zeros += 1;
            if leading_zeros > MAX_UVLC_LEADING_ZEROS {
                return Err(Error::LimitExceeded);
            }
        }
        if leading_zeros >= 32 {
            return Ok(u32::MAX);
        }
        let val = self.read_bits(leading_zeros)?;
        let base = (1u32 << leading_zeros) - 1;
        val.checked_add(base).ok_or(Error::InvalidFormat)
    }
}

/// Zero-copy MSB-first bit reader over H.264/HEVC NAL RBSP bytes, stripping
/// `0x00 0x00 0x03` emulation-prevention bytes on the fly.
#[derive(Debug, Clone, Copy)]
pub struct RbspBitReader<'a> {
    bytes: &'a [u8],
    pos: usize,
    zeros: u8,
    cache: u64,
    bits_left: u8,
}

impl<'a> RbspBitReader<'a> {
    /// Creates an RBSP reader over a complete NAL payload (already past its
    /// NAL unit header, or starting at the NAL header).
    #[must_use]
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            zeros: 0,
            cache: 0,
            bits_left: 0,
        }
    }

    #[inline]
    fn next_rbsp_byte(&mut self) -> Option<u8> {
        while let Some(&b) = self.bytes.get(self.pos) {
            self.pos += 1;
            if self.zeros >= 2 && b == 0x03 {
                self.zeros = 0;
                continue;
            }
            if b == 0x00 {
                self.zeros = self.zeros.saturating_add(1).min(2);
            } else {
                self.zeros = 0;
            }
            return Some(b);
        }
        None
    }

    #[inline]
    fn refill(&mut self) {
        while self.bits_left <= 56 {
            let Some(b) = self.next_rbsp_byte() else {
                break;
            };
            self.cache = (self.cache << 8) | u64::from(b);
            self.bits_left += 8;
        }
    }

    /// Reads one bit as a `bool`.
    #[inline]
    pub fn read_bit(&mut self) -> Result<bool, Error> {
        Ok(self.read_bits(1)? != 0)
    }

    /// Reads `n` bits (`0..=32`) MSB-first as a `u32`.
    #[inline]
    pub fn read_bits(&mut self, n: u8) -> Result<u32, Error> {
        if n > 32 {
            return Err(Error::InvalidFormat);
        }
        if n == 0 {
            return Ok(0);
        }
        if self.bits_left < n {
            self.refill();
            if self.bits_left < n {
                return Err(Error::Truncated);
            }
        }
        self.bits_left -= n;
        let shift = self.bits_left;
        let mask = if n == 32 {
            u64::from(u32::MAX)
        } else {
            (1u64 << n) - 1
        };
        Ok(((self.cache >> shift) & mask) as u32)
    }

    /// Skips `n` RBSP bits cleanly.
    pub fn skip_bits(&mut self, mut n: usize) -> Result<(), Error> {
        while n >= 32 {
            let _ = self.read_bits(32)?;
            n -= 32;
        }
        if n > 0 {
            let _ = self.read_bits(n as u8)?;
        }
        Ok(())
    }

    /// Reads an unsigned Exp-Golomb code `ue(v)` (at most `u32::MAX - 1`).
    pub fn read_ue(&mut self) -> Result<u32, Error> {
        let mut zeros = 0u8;
        while !self.read_bit()? {
            zeros += 1;
            if zeros > MAX_EG_LEADING_ZEROS {
                return Err(Error::InvalidFormat);
            }
        }
        if zeros == 0 {
            return Ok(0);
        }
        let suffix = self.read_bits(zeros)?;
        let prefix = (1u32 << zeros) - 1;
        prefix.checked_add(suffix).ok_or(Error::InvalidFormat)
    }

    /// Reads a signed Exp-Golomb code `se(v)`.
    pub fn read_se(&mut self) -> Result<i32, Error> {
        let code = self.read_ue()?;
        let mag = i64::from(code.div_ceil(2));
        let val = if code % 2 == 1 { mag } else { -mag };
        i32::try_from(val).map_err(|_| Error::InvalidFormat)
    }

    /// Whether any RBSP bits remain before the trailing `rbsp_trailing_bits()`.
    ///
    /// Inspects remaining bits without advancing past data: returns `false` only
    /// when the remaining RBSP bits are `[1, 0, ...]` (the stop bit followed by
    /// zero alignment bits).
    pub fn more_rbsp_data(&mut self) -> bool {
        let mut probe = *self;
        probe.refill();
        if probe.bits_left == 0 {
            return false;
        }
        let Ok(first) = probe.read_bit() else {
            return false;
        };
        if !first {
            // Trailing bits always start with rbsp_stop_one_bit = 1.
            return true;
        }
        while probe.bits_left > 0 {
            let mask = if probe.bits_left == 64 {
                u64::MAX
            } else {
                (1u64 << probe.bits_left) - 1
            };
            if (probe.cache & mask) != 0 {
                return true;
            }
            probe.bits_left = 0;
            probe.refill();
        }
        false
    }

    /// Consumes `rbsp_trailing_bits()` (`rbsp_stop_one_bit` followed by zero padding
    /// to byte alignment, with optional trailing zero bytes rejected or consumed).
    pub fn skip_rbsp_trailing_bits(&mut self) -> Result<(), Error> {
        let stop = self.read_bit()?;
        if !stop {
            return Err(Error::InvalidFormat);
        }
        let rem = self.bits_left % 8;
        if rem > 0 {
            let pad = self.read_bits(rem)?;
            if pad != 0 {
                return Err(Error::InvalidFormat);
            }
        }
        Ok(())
    }
}
