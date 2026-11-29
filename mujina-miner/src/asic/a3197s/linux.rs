//! Linux implementations of the A3197S chain [`Link`] and [`RiPin`].

use std::fs;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use serialport::{DataBits, FlowControl, Parity, SerialPort, StopBits};

use super::chain::{BAUD_DEFAULT, Link, RiPin};

/// The ASIC UART as a tty (e.g. `/dev/ttyS3`), 8N2 like the stock link.
pub struct SerialLink {
    port: serialport::TTYPort,
}

impl SerialLink {
    pub fn open(path: &str) -> io::Result<Self> {
        let port = serialport::new(path, BAUD_DEFAULT)
            .data_bits(DataBits::Eight)
            .parity(Parity::None)
            .stop_bits(StopBits::Two)
            .flow_control(FlowControl::None)
            .timeout(Duration::from_millis(2))
            .open_native()
            .map_err(io::Error::other)?;
        Ok(Self { port })
    }
}

impl Link for SerialLink {
    fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.port.write_all(bytes)?;
        self.port.flush() // tcdrain
    }

    fn recv(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        if timeout.is_zero() {
            let avail = self.port.bytes_to_read().map_err(io::Error::other)? as usize;
            if avail == 0 {
                return Ok(0);
            }
        }
        self.port
            .set_timeout(timeout.max(Duration::from_micros(100)))
            .map_err(io::Error::other)?;
        match self.port.read(buf) {
            Ok(n) => Ok(n),
            Err(e) if e.kind() == io::ErrorKind::TimedOut => Ok(0),
            Err(e) => Err(e),
        }
    }

    fn set_baud(&mut self, baud: u32) -> io::Result<()> {
        self.port.flush()?;
        self.port.set_baud_rate(baud).map_err(io::Error::other)
    }
}

/// A GPIO through `/sys/class/gpio`, driven as an output.
pub struct SysfsGpio {
    dir: PathBuf,
}

impl SysfsGpio {
    pub fn new(pin: u32) -> io::Result<Self> {
        let dir = PathBuf::from(format!("/sys/class/gpio/gpio{pin}"));
        if !dir.exists() {
            fs::write("/sys/class/gpio/export", pin.to_string())?;
        }
        Ok(Self { dir })
    }

    /// Drive the pin (sets the direction to output at the same time).
    pub fn set(&mut self, high: bool) -> io::Result<()> {
        fs::write(
            self.dir.join("direction"),
            if high { "high" } else { "low" },
        )
    }
}

impl RiPin for SysfsGpio {
    fn set_high(&mut self) -> io::Result<()> {
        self.set(true)
    }
    fn set_low(&mut self) -> io::Result<()> {
        self.set(false)
    }
}
