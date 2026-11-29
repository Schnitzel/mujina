//! A3197S PLL frequency helpers.
//!
//! Ports of `get_cpm_pll`, `correct_freq` and `calc_mux_div_mode` from
//! Canaan's `canaan_sdk_for_linux` `hal/asic/a3197s/a3197s_pll.c` and
//! `a3197s_pll_seq.c` (MIT). The register sequence itself is in
//! [`super::chain::Chain::set_pll`].

use super::cpm_table::CPM_TABLE;
use super::regs::DEFAULT_MUX;

/// PLL park frequency (`INIT_FREQ`), MHz.
pub const INIT_FREQ: u32 = 100;
/// Spacing between the four PLL points (`FREQ_INTERVAL`), MHz.
pub const FREQ_INTERVAL: u32 = 20;

/// PLL register word for the first table entry at or above `freq` MHz.
pub fn cpm_pll(freq: u32) -> u32 {
    CPM_TABLE
        .iter()
        .find(|&&(f, _)| freq <= f)
        .map_or(0, |&(_, pll)| pll)
}

/// Snap `freq` MHz to a frequency the PLL table can produce.
pub fn correct_freq(freq: u32) -> u32 {
    let freq = freq.max(INIT_FREQ);
    for w in CPM_TABLE.windows(2) {
        let pll = w[1].1;
        let fpll = ((pll >> 7) & 0x3ff) * 24 / (((pll >> 1) & 0x3f) << ((pll >> 17) & 0x7));
        if freq >= w[0].0 && freq < fpll.div_ceil(2) {
            return w[0].0;
        }
    }
    CPM_TABLE[CPM_TABLE.len() - 1].0
}

fn mux_div_mode(freq: u32) -> u32 {
    match freq {
        0..400 => 4,
        400..600 => 6,
        600..800 => 8,
        _ => 10,
    }
}

/// MUX register word for a frequency.
pub fn mux_word(freq: u32) -> u32 {
    (DEFAULT_MUX & !(0x0f << 21)) | (mux_div_mode(freq) << 21)
}

/// SS_CTRL register fields (`union a3197s_ss_ctrl`).
#[derive(Debug, Clone, Copy, Default)]
pub struct SsCtrl {
    pub glbset: u32,
    pub glbsetvld: u32,
    pub ssdn_protect: u32,
    pub spdlow: u32,
    pub spdhigh: u32,
    pub spd_en: u32,
    pub ss_sel: u32,
    pub ss_pri: u32,
    pub ss_pd: u32,
}

impl SsCtrl {
    pub fn raw(&self) -> u32 {
        (self.glbset & 7)
            | (self.glbsetvld & 1) << 3
            | (self.ssdn_protect & 1) << 4
            | (self.spdlow & 7) << 5
            | (self.spdhigh & 7) << 8
            | (self.spd_en & 1) << 11
            | (self.ss_sel & 3) << 12
            | (self.ss_pri & 1) << 14
            | (self.ss_pd & 0xffff) << 16
    }
}

/// The SDK's `s_pll_cfg` defaults with four frequency points.
#[derive(Debug, Clone)]
pub struct PllConfig {
    /// PLL0..PLL3 target frequencies, MHz (already corrected).
    pub freq: [u32; 4],
    pub init_freq: u32,
    pub ssdn_pro: u32,
    pub spdlow: u32,
    pub spdhigh: u32,
    pub ss_enable: u32,
    pub pll_select: u32,
    pub ss_sel: u32,
    pub ss_pri: u32,
    pub ss_pd: u32,
}

impl PllConfig {
    /// Four points from `base` MHz, `FREQ_INTERVAL` apart, as mm_miner sends them.
    pub fn from_base(base: u32) -> Self {
        // Corrected once, in with_points (correcting twice can step down a point).
        Self::with_points(core::array::from_fn(|i| base + i as u32 * FREQ_INTERVAL))
    }

    /// Explicit points (each corrected), e.g. all `INIT_FREQ` to park.
    pub fn with_points(points: [u32; 4]) -> Self {
        Self {
            freq: points.map(correct_freq),
            init_freq: INIT_FREQ,
            ssdn_pro: 0,
            spdlow: 1,
            spdhigh: 4,
            ss_enable: 1,
            pll_select: 2,
            ss_sel: 1,
            ss_pri: 0,
            ss_pd: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrected_frequencies_are_table_points() {
        for f in [100, 120, 200, 300, 486, 500] {
            let c = correct_freq(f);
            assert!(CPM_TABLE.iter().any(|&(t, _)| t == c), "{f} -> {c}");
            assert!(c <= f.max(INIT_FREQ) + 3 && c + 6 >= f, "{f} -> {c}");
        }
    }
}
