//! Canaan Avalon PSU controller (I2C address 0x2C on the Avalon Mini 3).
//!
//! Register map from Canaan's Avalon_mm `power_i2c.h`, confirmed on a Mini 3.
//! 16-bit values are little-endian; voltages in 10 mV.
//!
//! | reg  | len | meaning                     |
//! |------|-----|-----------------------------|
//! | 0x00 | 1   | version                     |
//! | 0x02 | 1   | output on (1) / off (0)     |
//! | 0x05 | 2   | error code                  |
//! | 0x06 | 2   | 12 V input, 10 mV           |
//! | 0x07 | 2   | output voltage, 10 mV       |
//! | 0x08 | 2   | output current, A           |
//! | 0x09 | 2   | output power, W             |
//! | 0x12 | 2   | output voltage command, 10 mV |

use crate::hw_trait::{Result, i2c::I2c};

pub const ADDR: u8 = 0x2c;

/// One PSU reading.
#[derive(Debug, Clone, Copy, Default)]
pub struct PsuStatus {
    pub on: bool,
    pub error: u16,
    pub vin_cv: u16,
    pub vout_cv: u16,
    pub iout_a: u16,
    pub pout_w: u16,
    pub vout_cmd_cv: u16,
}

pub struct AvalonPsu<I: I2c> {
    i2c: I,
}

impl<I: I2c> AvalonPsu<I> {
    pub fn new(i2c: I) -> Self {
        Self { i2c }
    }

    async fn r8(&mut self, reg: u8) -> Result<u8> {
        let mut b = [0u8; 1];
        self.i2c.write_read(ADDR, &[reg], &mut b).await?;
        Ok(b[0])
    }

    async fn r16(&mut self, reg: u8) -> Result<u16> {
        let mut b = [0u8; 2];
        self.i2c.write_read(ADDR, &[reg], &mut b).await?;
        Ok(u16::from_le_bytes(b))
    }

    pub async fn version(&mut self) -> Result<u8> {
        self.r8(0x00).await
    }

    pub async fn status(&mut self) -> Result<PsuStatus> {
        Ok(PsuStatus {
            on: self.r8(0x02).await? != 0,
            error: self.r16(0x05).await?,
            vin_cv: self.r16(0x06).await?,
            vout_cv: self.r16(0x07).await?,
            iout_a: self.r16(0x08).await?,
            pout_w: self.r16(0x09).await?,
            vout_cmd_cv: self.r16(0x12).await?,
        })
    }

    /// Output power, W (one register read; for fast safety polling).
    pub async fn power_w(&mut self) -> Result<u16> {
        self.r16(0x09).await
    }

    pub async fn set_voltage_cv(&mut self, cv: u16) -> Result<()> {
        let b = cv.to_le_bytes();
        self.i2c.write(ADDR, &[0x12, b[0], b[1]]).await
    }

    pub async fn set_on(&mut self, on: bool) -> Result<()> {
        self.i2c.write(ADDR, &[0x02, on as u8]).await
    }

    pub async fn is_on(&mut self) -> Result<bool> {
        Ok(self.r8(0x02).await? != 0)
    }
}
