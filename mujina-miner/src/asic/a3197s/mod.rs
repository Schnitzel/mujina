//! Canaan A3197S ASIC driver.
//!
//! The A3197S is the chip on Canaan's Avalon Nano 3S and Avalon Mini 3. Its
//! chips form a ring on one UART; the controller polls each chip for nonces
//! and sends it work in turn. Each chip rolls version and ntime itself, so
//! every chip gets its own extranonce.
//!
//! The command sequences are a port of Canaan's MIT-licensed
//! [`canaan_sdk_for_linux`](https://github.com/Canaan-Creative/canaan_sdk_for_linux)
//! A3197S HAL, checked byte for byte against it (see `golden_test`). Mini 3
//! reset/RI timing and link framing were confirmed against the stock
//! firmware; prior reverse engineering by aadhi1014
//! ([nano-mujina](https://github.com/aadhi1014/nano-mujina)) helped.

pub mod chain;
mod cpm_table;
pub mod crc;
pub mod frame;
pub mod linux;
pub mod pll;
pub mod pvt;
pub mod regs;
pub mod thread;
pub mod work;

#[cfg(test)]
mod golden_test;
