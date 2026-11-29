//! A3197S chain driver.
//!
//! Synchronous request/response driver over a byte link, a direct port of the
//! command sequences in Canaan's `canaan_sdk_for_linux` A3197S HAL (MIT):
//! `uart_pro.c` (framing, reads, soft reset), `a3197s_ops.c` (enumeration,
//! versions, target, nonce return, PVT), `a3197s_config.c` (chip and core
//! register setup) and `a3197s_pll_seq.c` (PLL sequence). The golden test
//! checks the transmitted bytes against the C code.
//!
//! The chain is polled: the controller sends a command, the addressed chip
//! answers in-band. Everything here blocks; [`super::thread`] runs it on its
//! own OS thread.

use std::io;
use std::time::{Duration, Instant};

use super::frame::{self, BROADCAST, Parse, Reply, ReplyError};
use super::pll::{PllConfig, SsCtrl, cpm_pll, mux_word};
use super::pvt;
use super::regs::*;
use super::work::{ChipWork, NonceRecord, parse_nonce_fifo};

/// Chain link baud rate before the baud command.
pub const BAUD_DEFAULT: u32 = 115_200;
/// Chain link baud rate after the baud command (stock Mini 3 and SDK).
pub const BAUD_HIGH: u32 = 4_800_000;

/// Byte transport to the chain (the ASIC UART).
pub trait Link {
    /// Write all bytes and wait until they have been sent.
    fn send(&mut self, bytes: &[u8]) -> io::Result<()>;
    /// Read what is available, waiting at most `timeout` for the first byte.
    /// Returns 0 on timeout.
    fn recv(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize>;
    /// Change the host baud rate.
    fn set_baud(&mut self, baud: u32) -> io::Result<()>;
    /// Sleep (overridable so tests run instantly).
    fn delay(&mut self, d: Duration) {
        std::thread::sleep(d);
    }
}

/// The chain's RI line (GPIO31 on the Mini 3): high = config/held, low = work.
pub trait RiPin {
    fn set_high(&mut self) -> io::Result<()>;
    fn set_low(&mut self) -> io::Result<()>;
}

/// Per-reply deadline (`MAX_READ_MS`).
const READ_DEADLINE: Duration = Duration::from_millis(10);
/// Wait for each chunk (`MAX_OVERTIME`), up to `READ_RETRIES` in a row.
const READ_WAIT: Duration = Duration::from_millis(2);
const READ_RETRIES: u32 = 3;

/// Link-level counters.
#[derive(Debug, Default, Clone, Copy)]
pub struct ChainStats {
    /// Failed reads (each followed by a soft reset, as in the SDK).
    pub read_errors: u64,
    pub soft_resets: u64,
    /// Stray bytes skipped while looking for a frame.
    pub resync_bytes: u64,
}

pub struct Chain<L: Link, P: RiPin> {
    link: L,
    ri: P,
    sel: u16,
    pvt_mode: u32,
    rx: Vec<u8>,
    pub stats: ChainStats,
}

impl<L: Link, P: RiPin> Chain<L, P> {
    pub fn new(link: L, ri: P) -> Self {
        Self {
            link,
            ri,
            sel: 0,
            pvt_mode: 0,
            rx: Vec::with_capacity(512),
            stats: ChainStats::default(),
        }
    }

    pub fn link_mut(&mut self) -> &mut L {
        &mut self.link
    }

    // ---------------------------------------------------------------- link

    /// Select the chip that following commands address (`uart_chip_select`).
    pub fn select(&mut self, chip: u16) {
        self.sel = chip;
    }

    pub fn selected(&self) -> u16 {
        self.sel
    }

    fn write_words(&mut self, reg: u32, data: &[u32]) -> io::Result<()> {
        self.link.send(&frame::write(self.sel, reg, data))
    }

    fn w(&mut self, reg: u32, v: u32) -> io::Result<()> {
        self.write_words(reg, &[v])
    }

    /// Drain the transmitter and discard everything received
    /// (`uart_clear_rxfifo`).
    pub fn clear_rx(&mut self) -> io::Result<()> {
        self.rx.clear();
        let mut buf = [0u8; 256];
        while self.link.recv(&mut buf, Duration::ZERO)? > 0 {}
        Ok(())
    }

    /// Wait for one reply (`uart_read_fifo_with_ret`).
    fn read_reply(
        &mut self,
        chip: Option<u16>,
        reg: u32,
        words: u8,
        strict: bool,
    ) -> io::Result<Result<Reply, ReplyError>> {
        let start = Instant::now();
        let mut idle = 0;
        let mut buf = [0u8; 256];
        loop {
            match frame::parse_reply(&self.rx, chip, Some(reg), words, strict) {
                Parse::Done { len, reply } => {
                    self.rx.drain(..len);
                    return Ok(reply);
                }
                Parse::Incomplete { skip } => {
                    self.stats.resync_bytes += skip as u64;
                    self.rx.drain(..skip);
                }
            }
            if start.elapsed() > READ_DEADLINE {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "reply deadline"));
            }
            let n = self.link.recv(&mut buf, READ_WAIT)?;
            if n == 0 {
                idle += 1;
                if idle >= READ_RETRIES {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "no reply"));
                }
                continue;
            }
            idle = 0;
            self.rx.extend_from_slice(&buf[..n]);
        }
    }

    /// `uart_read_fifo`: a failed read counts and triggers a soft reset.
    fn read_words(&mut self, reg: u32, words: u8, strict: bool) -> io::Result<Option<Vec<u32>>> {
        let chip = (self.sel != BROADCAST).then_some(self.sel);
        match self.read_reply(chip, reg, words, strict) {
            Ok(Ok(r)) => Ok(Some(r.words)),
            Ok(Err(_)) | Err(_) => {
                self.stats.read_errors += 1;
                self.soft_reset()?;
                Ok(None)
            }
        }
    }

    /// `uart_soft_reset`, run on the selected chip after a failed read.
    fn soft_reset(&mut self) -> io::Result<()> {
        self.stats.soft_resets += 1;
        self.w(UART_CFG3, DEFAULT_UART_CFG3)?;
        self.clear_rx()?;
        self.w(NONCE_UPDATE, 0x8000_0000)?;
        self.w(NONCE_UPDATE, 0x8000_0000)?;
        self.w(CFG, DEFAULT_CFG)
    }

    /// Read `n` words of `reg` from the selected chip (`a3197s_read_reg`).
    pub fn read_reg(&mut self, reg: u32, n: u8) -> io::Result<Option<Vec<u32>>> {
        self.link.send(&frame::read(self.sel, reg, n))?;
        self.read_words(reg, n, true)
    }

    fn read_reg1(&mut self, reg: u32) -> io::Result<u32> {
        Ok(self.read_reg(reg, 1)?.map_or(0, |w| w[0]))
    }

    // ---------------------------------------------------------- bring-up

    /// Open the link at the default rate (`uart_init`).
    pub fn open(&mut self) -> io::Result<()> {
        self.link.set_baud(BAUD_DEFAULT)?;
        self.clear_rx()
    }

    /// Pulse RI low then high (`a3197s_enter_work_mode` +
    /// `a3197s_enter_config_mode`). Power must have come up with RI high.
    pub fn enter_config_mode(&mut self) -> io::Result<()> {
        self.ri.set_low()?;
        self.link.delay(Duration::from_millis(1));
        self.ri.set_high()?;
        self.link.delay(Duration::from_millis(1));
        Ok(())
    }

    /// RI low: chips run (`a3197s_enter_work_mode`).
    pub fn enter_work_mode(&mut self) -> io::Result<()> {
        self.ri.set_low()
    }

    /// Hold the chips (RI high).
    pub fn hold(&mut self) -> io::Result<()> {
        self.ri.set_high()
    }

    /// Assign addresses and count the chips (`a3197s_enumerate`).
    pub fn enumerate(&mut self) -> io::Result<u32> {
        self.select(BROADCAST);
        self.w(UART_CFG1, UART_CFG1_DEFAULT)?;
        self.link.send(&frame::chiplast(self.sel, false))?;
        self.link.delay(Duration::from_millis(1));
        self.clear_rx()?;
        self.link.send(&frame::init_header())?;
        self.link.delay(Duration::from_millis(1));
        self.link.send(&frame::word(0))?;
        self.link.delay(Duration::from_millis(100));
        Ok(self.read_words(0, 1, true)?.map_or(0, |w| w[0]))
    }

    /// Chip register setup after enumeration (`a3197s_config_asic`).
    pub fn config_asic(&mut self) -> io::Result<()> {
        self.select(BROADCAST);
        self.clear_rx()?;
        self.write_words(UART_TIMEOUT, &[0xffff_ffff; 7])?;
        self.select(BROADCAST);
        for (reg, v) in [
            (FB_SEL, 0),
            (IO_N_PAD_CFG, DEFAULT_IO_N_PAD_CFG),
            (IO_S_PAD_CFG, DEFAULT_IO_S_PAD_CFG),
            (CFG, DEFAULT_CFG),
            (TBASE, DEFAULT_TBASE),
            (ROLLTIME, DEFAULT_ROLLTIME),
            (CG_EN, DEFAULT_CG_EN),
            (SPDSYC_CFG, DEFAULT_SPDSYC_CFG),
            (FT, DEFAULT_FT),
            (FTDBG, DEFAULT_FTDBG),
            (FT_RAZOR, DEFAULT_FT_RAZOR),
            (SS_CTRL, DEFAULT_SS_CTRL),
            (PLLTABLE, DEFAULT_PLLTABLE),
            (SPDLOG_TIMER, 0x10000 + 3000),
            (DH_CNT_WDT_CTRL, DEFAULT_DH_CNT_WDT_CTRL),
            (GBP_CTRL, DEFAULT_GBP_CTRL),
            (LFB_CTRL, DEFAULT_LFB_CTRL),
            (SELFCAL_CTRL, DEFAULT_SELFCAL_CTRL),
            (SELFCAL_WDT_CTRL, DEFAULT_SELFCAL_WDT_CTRL),
            (THSR_WDT_TIMER_CTRL, DEFAULT_THSR_WDT_TIMER_CTRL),
            (SELFVEC_AGING_CTRL, DEFAULT_SELFVEC_AGING_CTRL),
            (SELFVEC_AGING_WDT_CTRL, DEFAULT_SELFVEC_AGING_WDT_CTRL),
            (SELFVEC_AGING_CFG, DEFAULT_SELFVEC_AGING_CFG),
            (SELFVEC_AGING_TIMER, DEFAULT_SELFVEC_AGING_TIMER),
            (TOPRX_EN_0, DEFAULT_TOPRX_EN_0),
            (TOPRX_EN_1, DEFAULT_TOPRX_EN_1),
            (TOPRX_EN_2, DEFAULT_TOPRX_EN_2),
            (TOPRX_EN_3, DEFAULT_TOPRX_EN_3),
            (TOPRX_EN_4, DEFAULT_TOPRX_EN_4),
            (PLL_COM_CFG, DEFAULT_PLL_COM_CFG),
            (PLL_CTRL01, DEFAULT_PLL_CTRL01),
            (PLL_CTRL23, DEFAULT_PLL_CTRL23),
            (PLL1L1, DEFAULT_PLL1L1),
            (PLL2L1, DEFAULT_PLL2L1),
            (PLL3L1, DEFAULT_PLL3L1),
            (MUX, DEFAULT_MUX),
            (DIVCNT_CTRL, DEFAULT_DIVCNT_CTRL),
            (SPDTH0, (170 << 16) | 10000),
            (SPDTH1, 32767),
            (SPDTH2, 1_300_000),
            (SPDTH3, 8),
            (SPDTH4, 0),
            (RI_WEN, 1),
            (REGRI, 0),
            (RI_WEN, 0),
            (CHKDROP, 1),
            (NONCE_CNT, 1),
        ] {
            self.w(reg, v)?;
        }
        self.select(BROADCAST);
        self.w(TVSENW, DEFAULT_TVSENW)?;
        self.w(TVSENW, DEFAULT_TVSENW | (1 << 1))?;
        self.w(TVSENW, DEFAULT_TVSENW | (2 << 3) | (1 << 1))?;
        self.w(TVSENW, DEFAULT_TVSENW | (2 << 3) | (1 << 2) | (1 << 1))?;
        self.w(SPDLOG_RESET, 1)
    }

    /// Switch chips and host to `baud` (`asic_bringup` baud step).
    pub fn set_baud(&mut self, baud: u32) -> io::Result<()> {
        self.select(BROADCAST);
        self.link.send(&frame::baud(self.sel, baud))?;
        self.link.delay(Duration::from_millis(30));
        self.link.set_baud(baud)?;
        self.link.delay(Duration::from_millis(30));
        self.clear_rx()
    }

    /// UART_STATUS of one chip: [9:0] id, [10] chip-last, [18:11] baud ratio.
    pub fn uart_status(&mut self, chip: u16) -> io::Result<Option<u32>> {
        self.select(chip);
        Ok(self.read_reg(UART_STATUS, 1)?.map(|w| w[0]))
    }

    // --------------------------------------------------------------- PLL

    /// PLL sequence for `chip` (`a3197s_set_pll_seq`). `pll0_update` is 0
    /// for the first (park) call while RI is high, 1 afterwards.
    pub fn set_pll(&mut self, chip: u16, pll0_update: bool, cfg: &PllConfig) -> io::Result<()> {
        let saved = self.sel;
        if !pll0_update {
            self.select(chip);
            self.w(PLL0L1, cpm_pll(cfg.init_freq) & 0xf7ff_fffe)?;
            self.link.delay(Duration::from_millis(1));
        }
        let mut ss = SsCtrl {
            ssdn_protect: cfg.ssdn_pro,
            spdlow: cfg.spdlow,
            spdhigh: cfg.spdhigh,
            glbsetvld: 1,
            glbset: 1,
            ss_sel: cfg.ss_sel,
            ss_pri: cfg.ss_pri,
            ss_pd: cfg.ss_pd,
            ..Default::default()
        };
        self.ss_ctrl_write(chip, ss.raw())?;
        self.pll_lock_check(chip, CORE_COUNT)?;
        self.select(chip);
        self.w(PLL1L1, cpm_pll(cfg.freq[1]))?;
        self.w(PLL2L1, cpm_pll(cfg.freq[2]))?;
        self.w(PLL3L1, cpm_pll(cfg.freq[3]))?;
        self.w(ROLLTIME, TIMEOUT_CONST / cfg.freq[3])?;
        self.link.delay(Duration::from_millis(1));
        if pll0_update {
            ss.glbset = 2;
            self.ss_ctrl_write(chip, ss.raw())?;
            self.pll_lock_check(chip, CORE_COUNT << 8)?;
            self.select(chip);
            self.w(MUX, mux_word(cfg.freq[1]) | (1 << 4))?;
            self.w(PLL0L1, cpm_pll(cfg.freq[0]))?;
            self.link.delay(Duration::from_millis(1));
            self.w(MUX, mux_word(cfg.freq[0]))?;
            self.link.delay(Duration::from_millis(1));
        }
        ss.spd_en = cfg.ss_enable;
        ss.glbset = cfg.pll_select;
        self.ss_ctrl_write(chip, ss.raw())?;
        self.select(saved);
        Ok(())
    }

    fn ss_ctrl_write(&mut self, chip: u16, raw: u32) -> io::Result<()> {
        self.select(chip);
        self.w(SS_CTRL, raw)?;
        self.w(SPDSYC_CFG, DEFAULT_SPDSYC_CFG)
    }

    fn pll_lock_check(&mut self, chip: u16, want: u32) -> io::Result<bool> {
        self.link.delay(Duration::from_millis(5));
        if chip == BROADCAST {
            self.select(0);
        }
        let cnt = self.read_reg1(PLLCNT1)?;
        if cnt != want {
            tracing::warn!(chip, cnt, want, "A3197S PLL lock count mismatch");
        }
        Ok(cnt == want)
    }

    // ------------------------------------------------------------ hashing

    /// Nonce target: `target_h` = bits [223:192], `target_l` = [191:160].
    pub fn set_target(&mut self, target_h: u32, target_l: u32) -> io::Result<()> {
        self.w(TARGET_L, target_l)?;
        self.w(TARGET_H, target_h)
    }

    /// Core soft reset (`a3197s_mx2_reset`).
    pub fn mx2_reset(&mut self) -> io::Result<()> {
        self.w(MX2_RST, 1)
    }

    /// Core register setup (`a3197s_config_coreregs`).
    pub fn config_coreregs(&mut self) -> io::Result<()> {
        for (sel, v) in [
            (0x0000_75ff, 0x11f),
            (0x0000_81ff, 0x01),
            (0x0000_90ff, 0xff00_1001),
            (0x0000_75ff, 0x1f),
        ] {
            self.w(CORE_CFG, sel)?;
            self.w(CORE_WR_DATA, v)?;
        }
        Ok(())
    }

    /// VERSION0..7 registers (`a3197s_write_version`).
    pub fn write_versions(&mut self, versions: &[u32; 8]) -> io::Result<()> {
        for (i, &v) in versions.iter().enumerate() {
            self.w(VERSION0 + 4 * i as u32, v)?;
        }
        Ok(())
    }

    /// Send work to the selected chip (or broadcast).
    pub fn send_work(&mut self, work: &ChipWork) -> io::Result<()> {
        self.write_words(WORK, &work.words)
    }

    /// Start nonce reporting (`a3197s_enable_nonce_return`).
    pub fn enable_nonce_return(&mut self) -> io::Result<()> {
        self.select(BROADCAST);
        self.w(NONCE_UPDATE, 0x8000_0000)?;
        self.w(NONCE_UPDATE, 0x8000_0000)
    }

    /// Read the selected chip's nonce FIFO (`uart_get_nonce`). `None` on a
    /// link error (already soft-reset).
    pub fn read_nonces(&mut self) -> io::Result<Option<Vec<NonceRecord>>> {
        self.link
            .send(&frame::read(self.sel, NONCE_FIFO, NONCE_FIFO_WORDS))?;
        let Some(words) = self.read_words(NONCE_FIFO, NONCE_FIFO_WORDS, false)? else {
            return Ok(None);
        };
        match parse_nonce_fifo(&words) {
            Some(r) => Ok(Some(r)),
            None => {
                self.stats.read_errors += 1;
                self.soft_reset()?;
                Ok(None)
            }
        }
    }

    // ---------------------------------------------------------------- PVT

    /// Put every chip's PVT sensor in temperature (true) or voltage mode,
    /// then select `chip` (`a3197s_pvt_select_mode`).
    pub fn pvt_select(&mut self, temperature: bool, chip: u16) -> io::Result<()> {
        const SEL: u32 = 2 << 3;
        self.select(BROADCAST);
        self.w(TVSENW, DEFAULT_TVSENW | SEL | self.pvt_mode)?;
        self.pvt_mode = temperature as u32;
        self.w(TVSENW, DEFAULT_TVSENW | SEL | self.pvt_mode)?;
        self.link.delay(Duration::from_micros(1));
        self.w(TVSENW, DEFAULT_TVSENW | SEL | (1 << 1) | self.pvt_mode)?;
        self.w(
            TVSENW,
            DEFAULT_TVSENW | SEL | (1 << 2) | (1 << 1) | self.pvt_mode,
        )?;
        self.select(chip);
        Ok(())
    }

    fn pvt_fetch(&mut self) -> io::Result<Option<u32>> {
        let mut v = self.read_reg1(TVSENR)?;
        let mut tries = 0;
        while v & TVSENR_READY == 0 {
            if tries > 5 {
                return Ok(None);
            }
            self.link.delay(Duration::from_micros(10));
            v = self.read_reg1(TVSENR)?;
            tries += 1;
        }
        Ok(Some(v))
    }

    /// Temperature of the selected chip (after `pvt_select(true, chip)`).
    pub fn chip_temp(&mut self) -> io::Result<Option<f64>> {
        Ok(self
            .pvt_fetch()?
            .and_then(|v| pvt::decode_temp((v & 0xfff) as u16)))
    }
}
