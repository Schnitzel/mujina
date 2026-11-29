//! I2C through Linux `i2c-dev` (`/dev/i2c-N`), for boards where mujina runs
//! on the controller itself.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;

use async_trait::async_trait;

use super::Result;
use super::i2c::I2c;

const I2C_M_RD: u16 = 0x0001;
const I2C_RDWR: u64 = 0x0707;

#[repr(C)]
struct I2cMsg {
    addr: u16,
    flags: u16,
    len: u16,
    buf: *mut u8,
}

#[repr(C)]
struct I2cRdwrData {
    msgs: *mut I2cMsg,
    nmsgs: u32,
}

nix::ioctl_write_ptr_bad!(i2c_rdwr, I2C_RDWR, I2cRdwrData);

/// One Linux I2C adapter.
pub struct LinuxI2c {
    file: File,
}

impl LinuxI2c {
    pub fn open(path: &str) -> std::io::Result<Self> {
        Ok(Self {
            file: OpenOptions::new().read(true).write(true).open(path)?,
        })
    }

    fn transfer(&mut self, msgs: &mut [I2cMsg]) -> Result<()> {
        let data = I2cRdwrData {
            msgs: msgs.as_mut_ptr(),
            nmsgs: msgs.len() as u32,
        };
        // SAFETY: msgs and their buffers outlive the call; the kernel only
        // reads/writes within the given lengths.
        unsafe { i2c_rdwr(self.file.as_raw_fd(), &data) }
            .map_err(|e| std::io::Error::from_raw_os_error(e as i32))?;
        Ok(())
    }
}

#[async_trait]
impl I2c for LinuxI2c {
    async fn write(&mut self, addr: u8, data: &[u8]) -> Result<()> {
        let mut buf = data.to_vec();
        self.transfer(&mut [I2cMsg {
            addr: addr as u16,
            flags: 0,
            len: buf.len() as u16,
            buf: buf.as_mut_ptr(),
        }])
    }

    async fn read(&mut self, addr: u8, buffer: &mut [u8]) -> Result<()> {
        self.transfer(&mut [I2cMsg {
            addr: addr as u16,
            flags: I2C_M_RD,
            len: buffer.len() as u16,
            buf: buffer.as_mut_ptr(),
        }])
    }

    /// Combined write-then-read in one transaction (repeated start).
    async fn write_read(&mut self, addr: u8, write: &[u8], read: &mut [u8]) -> Result<()> {
        let mut w = write.to_vec();
        self.transfer(&mut [
            I2cMsg {
                addr: addr as u16,
                flags: 0,
                len: w.len() as u16,
                buf: w.as_mut_ptr(),
            },
            I2cMsg {
                addr: addr as u16,
                flags: I2C_M_RD,
                len: read.len() as u16,
                buf: read.as_mut_ptr(),
            },
        ])
    }

    async fn set_frequency(&mut self, _hz: u32) -> Result<()> {
        Ok(()) // fixed by the device tree
    }
}

// The raw pointers only live for one ioctl.
unsafe impl Send for LinuxI2c {}
unsafe impl Sync for LinuxI2c {}
