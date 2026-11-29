//! A3197S work images and nonce records.
//!
//! The 124-byte work image (`struct toast_work`) and its byte order follow
//! `avalon_build_work()` and `mc_build_asic_job()` from Canaan's
//! `canaan_sdk_for_linux` (MIT): eight rolled versions, then nonce, a 3-word
//! tail (merkle[7], ntime, nbits) and header words 15..1 reversed, every word
//! byte-swapped, then a 4-word user note the chip echoes with each nonce.
//!
//! Only the 23 words from `nonce` on are sent per work; the eight versions
//! are written to the VERSION0..7 registers.

/// Version words per work (one per AB core).
pub const VERSION_WORDS: usize = 8;
/// Words sent to the WORK register.
pub const WORK_WORDS: usize = 23;

fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

/// The eight block versions given to the chip's AB cores.
///
/// Distinct versions keep the chip's same-nonce filter from dropping seven
/// of eight results: 0, the full mask, then each mask bit from 15 up
/// (`mc_build_asic_job`). With a zero mask all eight are the base.
pub fn rolled_versions(base_version: u32, mask: u32) -> [u32; VERSION_WORDS] {
    let base = base_version & !mask;
    let mut rolls = [0u32; VERSION_WORDS];
    let mut n = 1;
    if mask != 0 {
        rolls[n] = mask;
        n += 1;
        for b in 15..=28 {
            if n == VERSION_WORDS {
                break;
            }
            if mask & (1 << b) != 0 {
                rolls[n] = 1 << b;
                n += 1;
            }
        }
    }
    rolls.map(|r| base | r)
}

/// A work image ready for the chip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChipWork {
    /// VERSION0..7 register values (byte-swapped, as the chip wants them).
    pub versions: [u32; VERSION_WORDS],
    /// WORK register payload.
    pub words: [u32; WORK_WORDS],
}

/// Build the work for an 80-byte block header (nonce field ignored).
///
/// `note` comes back with every nonce: the SDK uses
/// `[extranonce2, job seq, bswap(board << 16 | chip), 0]`.
pub fn build(header: &[u8; 80], version_mask: u32, note: [u32; 4]) -> ChipWork {
    let versions = rolled_versions(le32(&header[0..4]), version_mask).map(u32::swap_bytes);
    let prev: [u32; 8] = core::array::from_fn(|i| le32(&header[4 + 4 * i..]));
    let merkle: [u32; 8] = core::array::from_fn(|i| le32(&header[36 + 4 * i..]));
    let ntime = le32(&header[68..]);
    let nbits = le32(&header[72..]);

    let mut words = [0u32; WORK_WORDS];
    words[0] = 0; // nonce
    words[1] = merkle[7].swap_bytes();
    words[2] = ntime.swap_bytes();
    words[3] = nbits.swap_bytes();
    for i in 0..7 {
        words[4 + i] = merkle[6 - i].swap_bytes();
    }
    for i in 0..8 {
        words[11 + i] = prev[7 - i].swap_bytes();
    }
    words[19..23].copy_from_slice(&note);
    ChipWork { versions, words }
}

/// One nonce record from a chip's nonce FIFO.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NonceRecord {
    /// `note[1]` of the work.
    pub job_id: u32,
    /// `note[0]` of the work.
    pub note0: u32,
    pub asic_id: u16,
    pub miner_id: u16,
    /// Header nonce as the chip reports it (byte-swap for the header).
    pub nonce: u32,
    /// Version as the chip reports it (byte-swap; roll bits are `& mask`).
    pub version: u32,
    /// Seconds added to the work's ntime.
    pub ntime_offset: u8,
}

impl NonceRecord {
    /// Header nonce field value.
    pub fn header_nonce(&self) -> u32 {
        self.nonce.swap_bytes()
    }

    /// Full header version: the base with the chip's rolled bits applied.
    pub fn header_version(&self, base_version: u32, mask: u32) -> u32 {
        (base_version & !mask) | (self.version.swap_bytes() & mask)
    }
}

/// Parse a nonce FIFO reply (SDK `uart_get_nonce`). `None` if the word
/// count is invalid (neither 4 nor at least 7).
pub fn parse_nonce_fifo(words: &[u32]) -> Option<Vec<NonceRecord>> {
    match words.len() {
        4 => return Some(Vec::new()),
        n if n < 7 => return None,
        _ => {}
    }
    let tag = words[2].swap_bytes();
    let bytes: Vec<u8> = words[4..].iter().flat_map(|w| w.to_le_bytes()).collect();
    let count = (words.len() * 4 - 16) / 10;
    Some(
        bytes
            .chunks_exact(10)
            .take(count)
            .map(|p| NonceRecord {
                job_id: words[1],
                note0: words[0],
                asic_id: (tag & 0x3ff) as u16,
                miner_id: ((tag >> 16) & 0x3f) as u16,
                nonce: le32(&p[0..4]),
                version: le32(&p[4..8]),
                ntime_offset: p[8],
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_rolls_match_sdk() {
        let v = rolled_versions(0x2000_0000, 0x1fff_e000);
        assert_eq!(
            v,
            [
                0x2000_0000,
                0x3fff_e000,
                0x2000_8000,
                0x2001_0000,
                0x2002_0000,
                0x2004_0000,
                0x2008_0000,
                0x2010_0000
            ]
        );
        assert_eq!(rolled_versions(0x2000_0000, 0), [0x2000_0000; 8]);
    }

    #[test]
    fn parses_fifo_record() {
        // Fake-chip reply from the golden trace: one record for chip 0.
        let w = [0, 0x4d4a_0001, 0, 0, 0x1234_5678, 0x2000_6000, 3];
        let r = parse_nonce_fifo(&w).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(
            (r[0].nonce, r[0].version, r[0].ntime_offset),
            (0x1234_5678, 0x2000_6000, 3)
        );
        assert_eq!(parse_nonce_fifo(&w[..4]).unwrap().len(), 0);
        assert!(parse_nonce_fifo(&w[..5]).is_none());
    }
}
