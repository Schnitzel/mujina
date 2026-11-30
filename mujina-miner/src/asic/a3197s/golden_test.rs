//! Byte-exact check of [`Chain`] against Canaan's C HAL.
//!
//! `testdata/sdk_golden.txt` is produced by `tools/a3197s/golden` in the
//! avalon-mini-mujina repository: the SDK's unmodified A3197S sources run
//! the Mini 3 bring-up and hashing sequence against a fake chip, and every
//! byte written to the UART is logged. This test runs the same sequence
//! against the same fake chip.

use std::collections::VecDeque;
use std::io;
use std::time::Duration;

use bitcoin::hashes::{Hash, sha256};

use super::chain::{BAUD_DEFAULT, BAUD_HIGH, Chain, Link, RiPin};
use super::crc::crc8_rev;
use super::frame::{self, BROADCAST};
use super::pll::{FREQ_INTERVAL, INIT_FREQ, PllConfig};
use super::regs::{
    CFG, DEFAULT_CFG, DEFAULT_UART_CFG3, NONCE_FIFO, NONCE_FIFO_WORDS, NONCE_UPDATE, UART_CFG3,
};
use super::work;

#[derive(Default)]
struct Log(Vec<String>);

struct FakeChip<'a> {
    log: &'a std::cell::RefCell<Log>,
    rx: VecDeque<u8>,
    init_pending: bool,
    fifo_reads: u32,
    /// Chip that never answers a nonce-FIFO read.
    silent: Option<u32>,
}

impl FakeChip<'_> {
    fn push_word(&mut self, v: u32) {
        self.rx.extend(frame::word(v));
    }

    fn reply(&mut self, b: &[u8]) {
        if self.init_pending && b.len() == 5 {
            self.rx.extend(frame::init_header());
            self.push_word(66);
            self.init_pending = false;
            return;
        }
        if b.len() < 10 || b[..5] != frame::PREAMBLE {
            return;
        }
        let c = &b[5..];
        if c[..4] == [0xff; 4] {
            self.init_pending = true;
            return;
        }
        if (c[1] >> 2) & 3 != 0 || b.len() != 10 {
            return;
        }
        let chip = c[0] as u32 | ((c[1] as u32 & 3) << 8);
        let reg = ((c[2] as u32) << 6) | ((c[1] as u32 & 0xf0) >> 2);
        let mut h = [0u8; 10];
        h.copy_from_slice(&b[..10]);
        if reg == 0xa0 {
            if self.silent == Some(chip) {
                return;
            }
            let nw = if chip == 0 && self.fifo_reads == 0 {
                7
            } else {
                4
            };
            self.fifo_reads += 1;
            h[8] = nw;
            h[9] = crc8_rev(&h[5..9]);
            self.rx.extend(h);
            let w = [
                0,
                0x4d4a_0001,
                chip.swap_bytes(),
                0,
                0x1234_5678,
                0x2000_6000,
                3,
            ];
            for &v in &w[..nw as usize] {
                self.push_word(v);
            }
            return;
        }
        self.rx.extend(h);
        for _ in 0..c[3] {
            let v = match reg {
                0x3ca0 => 0x2c00 | chip | if chip == 65 { 0x400 } else { 0 },
                0x420 => 152,
                0x3704 => 0x0100_0000 | 0xcb1,
                _ => 0,
            };
            self.push_word(v);
        }
    }
}

impl Link for FakeChip<'_> {
    fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        self.log.borrow_mut().0.push(format!("TX {hex}"));
        self.reply(bytes);
        Ok(())
    }
    fn recv(&mut self, buf: &mut [u8], _: Duration) -> io::Result<usize> {
        let n = buf.len().min(self.rx.len());
        for b in buf.iter_mut().take(n) {
            *b = self.rx.pop_front().unwrap();
        }
        Ok(n)
    }
    fn set_baud(&mut self, baud: u32) -> io::Result<()> {
        self.log.borrow_mut().0.push(format!("BAUD {baud}"));
        Ok(())
    }
    fn delay(&mut self, _: Duration) {}
}

struct FakeRi<'a>(&'a std::cell::RefCell<Log>);

impl RiPin for FakeRi<'_> {
    fn set_high(&mut self) -> io::Result<()> {
        self.0.borrow_mut().0.push("GPIO 31 dir 3".into());
        Ok(())
    }
    fn set_low(&mut self) -> io::Result<()> {
        self.0.borrow_mut().0.push("GPIO 31 val 0".into());
        Ok(())
    }
}

fn header(n2: u32) -> [u8; 80] {
    let mut seed = *b"mini3mj\0\0\0\0\0";
    seed[8..].copy_from_slice(&n2.to_le_bytes());
    let mut h = [0u8; 80];
    h[0..4].copy_from_slice(&0x2000_0000u32.to_le_bytes());
    h[4..36].copy_from_slice(sha256::Hash::hash(b"mini3-mujina-hashtest").as_byte_array());
    h[36..68].copy_from_slice(sha256::Hash::hash(&seed).as_byte_array());
    h[68..72].copy_from_slice(&(0x6600_0000 + n2 / 16).to_le_bytes());
    h[72..76].copy_from_slice(&0x1d00_ffffu32.to_le_bytes());
    h
}

fn note(n2: u32, chip: u16) -> [u32; 4] {
    [n2, 0x4d4a_0001, (chip as u32).swap_bytes(), 0]
}

#[test]
fn matches_sdk_transmit_trace() {
    let log = std::cell::RefCell::new(Log::default());
    let link = FakeChip {
        log: &log,
        rx: VecDeque::new(),
        init_pending: false,
        fifo_reads: 0,
        silent: None,
    };
    let mut chain = Chain::new(link, FakeRi(&log));
    let mut extra = Vec::new();

    chain.open().unwrap();
    chain.enter_config_mode().unwrap();
    assert_eq!(chain.enumerate().unwrap(), 66);
    chain.config_asic().unwrap();
    chain.set_baud(BAUD_HIGH).unwrap();
    assert_eq!(chain.uart_status(65).unwrap(), Some(0x2c41));
    chain
        .set_pll(BROADCAST, false, &PllConfig::with_points([INIT_FREQ; 4]))
        .unwrap();
    chain.select(BROADCAST);
    chain.set_target(0x00ff_ff00, 0).unwrap();
    chain.enter_work_mode().unwrap();
    let mut f = INIT_FREQ + FREQ_INTERVAL;
    while f <= 200 {
        chain
            .set_pll(BROADCAST, true, &PllConfig::from_base(f))
            .unwrap();
        f += FREQ_INTERVAL;
    }
    chain.select(BROADCAST);
    chain.mx2_reset().unwrap();
    chain.config_coreregs().unwrap();
    let w = work::build(&header(0), 0x1fff_e000, note(0, 0));
    chain.select(BROADCAST);
    chain.set_target(0x00ff_ff00, 0).unwrap();
    chain.write_versions(&w.versions).unwrap();
    chain.send_work(&w).unwrap();
    chain.enable_nonce_return().unwrap();
    for chip in 0..3u16 {
        chain.select(chip);
        for n in chain.read_nonces().unwrap().unwrap() {
            extra.push(format!(
                "NONCE job {:08x} n2 {} nonce {:08x} ver {:08x} asic {} ntime {}",
                n.job_id, n.note0, n.nonce, n.version, n.asic_id, n.ntime_offset
            ));
        }
        let w = work::build(
            &header(1 + chip as u32),
            0x1fff_e000,
            note(1 + chip as u32, chip),
        );
        chain.select(chip);
        chain.send_work(&w).unwrap();
    }
    chain.pvt_select(true, 0).unwrap();
    let t = chain.chip_temp().unwrap().unwrap();
    extra.push(format!("TEMP {t:.3}"));
    let _ = BAUD_DEFAULT;

    let golden = include_str!("testdata/sdk_golden.txt");
    let want: Vec<&str> = golden
        .lines()
        .filter(|l| l.starts_with("TX ") || l.starts_with("BAUD ") || l.starts_with("GPIO "))
        .collect();
    let got = log.borrow().0.clone();
    for (i, (g, w)) in got.iter().zip(want.iter()).enumerate() {
        assert_eq!(g, w, "line {i} differs");
    }
    assert_eq!(got.len(), want.len(), "trace length");
    let want_extra: Vec<&str> = golden
        .lines()
        .filter(|l| l.starts_with("NONCE ") || l.starts_with("TEMP "))
        .collect();
    assert_eq!(extra, want_extra);
}

#[test]
fn nonce_fifo_read_none_from_silent_chip() {
    let log = std::cell::RefCell::new(Log::default());
    let link = FakeChip {
        log: &log,
        rx: VecDeque::new(),
        init_pending: false,
        fifo_reads: 0,
        silent: Some(1),
    };
    let mut chain = Chain::new(link, FakeRi(&log));
    let tx = |bytes: &[u8]| {
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        format!("TX {hex}")
    };
    let request = |chip| tx(&frame::read(chip, NONCE_FIFO, NONCE_FIFO_WORDS));

    // An answering chip: exactly one request on the link.
    chain.select(0);
    let at = log.borrow().0.len();
    assert!(matches!(chain.read_nonces(), Ok(Some(_))));
    assert_eq!(log.borrow().0[at..], [request(0)]);

    // A silent chip: the same request, then the soft reset, and nothing
    // else.
    chain.select(1);
    let at = log.borrow().0.len();
    let errors = chain.stats.read_errors;
    assert!(matches!(chain.read_nonces(), Ok(None)));
    assert_eq!(
        log.borrow().0[at..],
        [
            request(1),
            tx(&frame::write(1, UART_CFG3, &[DEFAULT_UART_CFG3])),
            tx(&frame::write(1, NONCE_UPDATE, &[0x8000_0000])),
            tx(&frame::write(1, NONCE_UPDATE, &[0x8000_0000])),
            tx(&frame::write(1, CFG, &[DEFAULT_CFG])),
        ]
    );
    assert_eq!(chain.stats.read_errors, errors + 1);
}
