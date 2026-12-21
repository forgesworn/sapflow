//! ISO/IEC 13818-1 Annex A CRC-32/MPEG-2 checksum.

const POLY: u32 = 0x04c1_1db7;

const fn table_entry(byte: u8) -> u32 {
    let mut crc = (byte as u32) << 24;
    let mut bit = 0;
    while bit < 8 {
        if (crc & 0x8000_0000) != 0 {
            crc = (crc << 1) ^ POLY;
        } else {
            crc <<= 1;
        }
        bit += 1;
    }
    crc
}

macro_rules! crc_table {
    ($($hi:expr),* $(,)?) => {
        [
            $(
                table_entry(($hi << 4) | 0x0),
                table_entry(($hi << 4) | 0x1),
                table_entry(($hi << 4) | 0x2),
                table_entry(($hi << 4) | 0x3),
                table_entry(($hi << 4) | 0x4),
                table_entry(($hi << 4) | 0x5),
                table_entry(($hi << 4) | 0x6),
                table_entry(($hi << 4) | 0x7),
                table_entry(($hi << 4) | 0x8),
                table_entry(($hi << 4) | 0x9),
                table_entry(($hi << 4) | 0xa),
                table_entry(($hi << 4) | 0xb),
                table_entry(($hi << 4) | 0xc),
                table_entry(($hi << 4) | 0xd),
                table_entry(($hi << 4) | 0xe),
                table_entry(($hi << 4) | 0xf),
            )*
        ]
    };
}

static CRC_TABLE: [u32; 256] = crc_table!(
    0x0, 0x1, 0x2, 0x3, 0x4, 0x5, 0x6, 0x7, 0x8, 0x9, 0xa, 0xb, 0xc, 0xd, 0xe, 0xf
);

/// Computes the ISO/IEC 13818-1 CRC-32/MPEG-2 checksum over `bytes`.
///
/// A complete PSI section including its trailing 4-byte checksum evaluates to `0`.
#[must_use]
pub fn crc32_mpeg2(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in bytes {
        let index = usize::from(((crc >> 24) as u8) ^ byte);
        let entry = CRC_TABLE.get(index).copied().unwrap_or(0);
        crc = (crc << 8) ^ entry;
    }
    crc
}
