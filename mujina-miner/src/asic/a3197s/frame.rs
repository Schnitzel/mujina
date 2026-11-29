//! A3197S chip-link frames.
//!
//! Every frame starts with five `0x5a` preamble bytes and a 5-byte command
//! (4 bytes + CRC-8). Writes and replies carry data words, each 4 bytes
//! little-endian + CRC-8. Layout and field packing follow Canaan's
//! `canaan_sdk_for_linux` `hal/asic/a3197s/uart_pro.c` (MIT).
//!
//! Command bytes (after the preamble):
//!
//! | byte | normal command                                   | INIT  |
//! |------|--------------------------------------------------|-------|
//! | 0    | chip address bits 7..0                           | 0xff  |
//! | 1    | reg bits 5..2 << 4, mode << 2, chip bits 9..8    | 0xff  |
//! | 2    | reg bits 13..6                                   | 0xff  |
//! | 3    | word count (or baud divider / chip-last flag)    | 0xff  |
//! | 4    | CRC-8 of bytes 0..3                              | CRC   |
//!
//! The chain is a ring: commands travel through every chip and come back on
//! RX. A read command returns with the addressed chip's data words appended.

use super::crc::crc8_rev;

/// Frame preamble.
pub const PREAMBLE: [u8; 5] = [0x5a; 5];
/// Preamble + command.
pub const HEADER_LEN: usize = 10;
/// One data word on the wire.
pub const WORD_LEN: usize = 5;
/// Chip address that selects every chip.
pub const BROADCAST: u16 = 0x3ff;

/// Command mode, bits 3..2 of command byte 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Read = 0,
    Write = 1,
    /// Baud-rate divider set.
    Baud = 2,
    /// Chain init (address assignment) and chip-last flag.
    Init = 3,
}

fn header(b0: u8, b1: u8, b2: u8, b3: u8) -> [u8; HEADER_LEN] {
    let mut h = [0x5a; HEADER_LEN];
    h[5] = b0;
    h[6] = b1;
    h[7] = b2;
    h[8] = b3;
    h[9] = crc8_rev(&h[5..9]);
    h
}

fn command(sel: u16, reg: u32, mode: Mode, len: u8) -> [u8; HEADER_LEN] {
    header(
        (sel & 0xff) as u8,
        (((reg & 0x3c) << 2) as u8) | ((mode as u8) << 2) | ((sel >> 8) & 3) as u8,
        (reg >> 6) as u8,
        len,
    )
}

/// Encode one data word.
pub fn word(v: u32) -> [u8; WORD_LEN] {
    let b = v.to_le_bytes();
    [b[0], b[1], b[2], b[3], crc8_rev(&b)]
}

/// Register write to `sel` (SDK `uart_write_fifo(..., UART_WRITE_MODE)`).
pub fn write(sel: u16, reg: u32, data: &[u32]) -> Vec<u8> {
    let mut f = command(sel, reg, Mode::Write, data.len() as u8).to_vec();
    for &d in data {
        f.extend_from_slice(&word(d));
    }
    f
}

/// Read request for `words` words of `reg` from `sel`.
pub fn read(sel: u16, reg: u32, words: u8) -> [u8; HEADER_LEN] {
    command(sel, reg, Mode::Read, words)
}

/// INIT (address assignment) header. The start index follows as a
/// separate [`word`] about 1 ms later.
pub fn init_header() -> [u8; HEADER_LEN] {
    header(0xff, 0xff, 0xff, 0xff)
}

/// Chip-last flag command (SDK `uart_set_chiplast`).
pub fn chiplast(sel: u16, last: bool) -> [u8; HEADER_LEN] {
    header(
        (sel & 0xff) as u8,
        0x0c | ((sel >> 8) & 3) as u8,
        (last as u8) << 7,
        0,
    )
}

/// Chip-side divider for a link baud rate: ceil(24 MHz / baud).
pub fn baud_divider(baud: u32) -> u16 {
    24_000_000u32.div_ceil(baud) as u16
}

/// Baud-rate command (SDK `uart_write_baud_cmd`).
pub fn baud(sel: u16, baud: u32) -> [u8; HEADER_LEN] {
    header(
        (sel & 0xff) as u8,
        ((Mode::Baud as u8) << 2) | ((sel >> 8) & 3) as u8,
        baud_divider(baud) as u8,
        0,
    )
}

/// A parsed reply frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub mode: u8,
    pub chip: u16,
    pub reg: u32,
    pub words: Vec<u32>,
}

/// Why a reply could not be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplyError {
    /// Command CRC mismatch.
    HeaderCrc,
    /// Data word CRC mismatch.
    DataCrc,
    /// Word count differs from the request (strict reads only).
    Length { got: u8, want: u8 },
    /// Reply claims more words than requested.
    TooLong { got: u8, want: u8 },
    /// The frame is an echoed write, not a read reply.
    WriteEcho,
    /// Reply came from another chip or register.
    Mismatch { chip: u16, reg: u32 },
}

/// Outcome of scanning a receive buffer for one reply.
#[derive(Debug, PartialEq, Eq)]
pub enum Parse {
    /// More bytes are needed. `skip` stray bytes before a preamble may be
    /// dropped.
    Incomplete { skip: usize },
    /// A complete reply; `len` bytes (from the buffer start) were used.
    Done {
        len: usize,
        reply: Result<Reply, ReplyError>,
    },
}

/// Scan `buf` for the reply to a read of `want_words` words of `want_reg`
/// from `want_chip`, as the SDK's `uart_read_fifo_with_ret()`.
///
/// `strict_len` rejects a reply whose word count differs (register reads);
/// otherwise a shorter reply is accepted (nonce FIFO reads).
/// `want_chip`/`want_reg` of `None` accept any.
pub fn parse_reply(
    buf: &[u8],
    want_chip: Option<u16>,
    want_reg: Option<u32>,
    want_words: u8,
    strict_len: bool,
) -> Parse {
    let Some(start) = buf.windows(PREAMBLE.len()).position(|w| w == PREAMBLE) else {
        // Keep the last 4 bytes in case a preamble is split.
        return Parse::Incomplete {
            skip: buf.len().saturating_sub(PREAMBLE.len() - 1),
        };
    };
    let f = &buf[start..];
    if f.len() < HEADER_LEN {
        return Parse::Incomplete { skip: start };
    }
    let used = |n: usize| start + n;
    if crc8_rev(&f[5..9]) != f[9] {
        return Parse::Done {
            len: used(HEADER_LEN),
            reply: Err(ReplyError::HeaderCrc),
        };
    }
    let words = if f[6] == 0xff {
        1
    } else if f[8] != want_words {
        if strict_len {
            return Parse::Done {
                len: used(HEADER_LEN),
                reply: Err(ReplyError::Length {
                    got: f[8],
                    want: want_words,
                }),
            };
        }
        if f[8] > want_words {
            return Parse::Done {
                len: used(HEADER_LEN),
                reply: Err(ReplyError::TooLong {
                    got: f[8],
                    want: want_words,
                }),
            };
        }
        f[8]
    } else {
        want_words
    };
    let total = HEADER_LEN + words as usize * WORD_LEN;
    if f.len() < total {
        return Parse::Incomplete { skip: start };
    }
    let mode = (f[6] >> 2) & 3;
    let chip = f[5] as u16 | ((f[6] as u16 & 3) << 8);
    let reg = ((f[7] as u32) << 6) | ((f[6] as u32 & 0xf0) >> 2);
    let reply = if mode == Mode::Write as u8 {
        Err(ReplyError::WriteEcho)
    } else if mode == Mode::Read as u8
        && (want_chip.is_some_and(|c| c != chip && c != BROADCAST)
            || want_reg.is_some_and(|r| r != reg))
    {
        Err(ReplyError::Mismatch { chip, reg })
    } else {
        let mut out = Vec::with_capacity(words as usize);
        let mut bad = false;
        for w in f[HEADER_LEN..total].chunks_exact(WORD_LEN) {
            if crc8_rev(&w[..4]) != w[4] {
                bad = true;
                break;
            }
            out.push(u32::from_le_bytes([w[0], w[1], w[2], w[3]]));
        }
        if bad {
            Err(ReplyError::DataCrc)
        } else {
            Ok(Reply {
                mode,
                chip,
                reg,
                words: out,
            })
        }
    };
    Parse::Done {
        len: used(total),
        reply,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    // Frames captured on a Mini 3 (tools/a3197s/a3197s_enum.c runs).
    #[test]
    fn encodes_captured_commands() {
        assert_eq!(
            write(BROADCAST, 0x3c84, &[0x12d65a]),
            hex("5a5a5a5a5aff17f201695ad61200cd")
        );
        assert_eq!(
            chiplast(BROADCAST, false).to_vec(),
            hex("5a5a5a5a5aff0f000090")
        );
        assert_eq!(init_header().to_vec(), hex("5a5a5a5a5affffffff21"));
        assert_eq!(read(65, 0x3ca0, 1).to_vec(), hex("5a5a5a5a5a4180f201f2"));
        assert_eq!(read(0, 0x3ca0, 1).to_vec(), hex("5a5a5a5a5a0080f201ba"));
        assert_eq!(baud_divider(4_800_000), 5);
    }

    #[test]
    fn parses_captured_replies() {
        let init = hex("5a5a5a5a5affffffff2142000000e2");
        let Parse::Done { len, reply } = parse_reply(&init, None, None, 1, true) else {
            panic!()
        };
        assert_eq!(len, 15);
        assert_eq!(reply.unwrap().words, vec![66]);

        let st = hex("5a5a5a5a5a4180f201f2418c060037");
        let Parse::Done { reply, .. } = parse_reply(&st, Some(65), Some(0x3ca0), 1, true) else {
            panic!()
        };
        let r = reply.unwrap();
        assert_eq!((r.chip, r.reg, r.words[0]), (65, 0x3ca0, 0x0006_8c41));
    }

    #[test]
    fn skips_echoed_write_and_resyncs() {
        let mut b = vec![0x00, 0x13];
        b.extend(write(BROADCAST, 0x3c84, &[0x12d65a]));
        let Parse::Done { reply, len } = parse_reply(&b, None, Some(0x3ca0), 1, true) else {
            panic!()
        };
        assert_eq!(len, b.len());
        assert_eq!(reply, Err(ReplyError::WriteEcho));
        assert_eq!(
            parse_reply(&hex("5a5a5a5a5a4180"), None, None, 1, true),
            Parse::Incomplete { skip: 0 }
        );
    }
}
