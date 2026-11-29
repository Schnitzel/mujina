//! Avalon Mini 3 hashboard monitor MCU (I2C address 0x10).
//!
//! Replies start with a check byte, the XOR of the remaining bytes. Board
//! temperature (reg 0x16) is 12-bit two's complement in 1/16 C. Reading the
//! 40-byte serial number (reg 0x20, as Avalon_mm does) hangs this MCU with SCL
//! held low until it is reset, so this driver never does.

use crate::hw_trait::{HwError, Result, i2c::I2c};

pub const ADDR: u8 = 0x10;

pub struct HashboardMcu<I: I2c> {
    i2c: I,
}

impl<I: I2c> HashboardMcu<I> {
    pub fn new(i2c: I) -> Self {
        Self { i2c }
    }

    /// Firmware version bytes (reg 0x00): "mh" 1.0 on the Mini 3.
    pub async fn version(&mut self) -> Result<[u8; 4]> {
        let mut b = [0u8; 5];
        self.i2c.write_read(ADDR, &[0x00], &mut b).await?;
        if b[0] != b[1] ^ b[2] ^ b[3] ^ b[4] {
            return Err(HwError::Other(
                "hashboard MCU version check byte mismatch".into(),
            ));
        }
        Ok([b[1], b[2], b[3], b[4]])
    }

    /// Hashboard temperature, C (reg 0x16).
    pub async fn board_temp(&mut self) -> Result<f32> {
        let mut b = [0u8; 3];
        self.i2c.write_read(ADDR, &[0x16], &mut b).await?;
        if b[0] != b[1] ^ b[2] {
            return Err(HwError::Other(
                "hashboard MCU temperature check byte mismatch".into(),
            ));
        }
        let raw = (u16::from_le_bytes([b[1], b[2]]) & 0xfff) as i16;
        let v = if raw & 0x800 != 0 { raw - 0x1000 } else { raw };
        Ok(v as f32 / 16.0)
    }
}
