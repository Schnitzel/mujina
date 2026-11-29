//! Canaan Avalon Mini 3, with mujina running on its own K230 controller.
//!
//! One hashboard: 66 A3197S chips in series on `/dev/ttyS3` (UART3, needs the
//! mujina kernel device tree and the 96 MHz UART3 clock), RI on GPIO31. The
//! PSU controller is on I2C0 (0x2C), the hashboard MCU on I2C3 (0x10). The
//! fan is PWM3 (25 kHz, active high) with its tachometer on `/dev/timer5`.
//!
//! Selected with `MUJINA_BOARD=avalon-mini3`. Settings:
//!
//! | variable                    | default | meaning                         |
//! |-----------------------------|---------|---------------------------------|
//! | `MUJINA_MINI3_FREQ`         | 300     | chip frequency, MHz (100..500)  |
//! | `MUJINA_MINI3_VOLTAGE`      | 2100    | hashboard rail, 10 mV (1950..2150) |
//! | `MUJINA_MINI3_CHIP_DIFF`    | 256     | chip nonce filter difficulty    |
//! | `MUJINA_MINI3_MAX_POWER_W`  | 800     | output power trip, W            |
//!
//! Safety: a monitor task trips on output power, chip temperature (95 C),
//! hashboard temperature (80 C), fan stall, PSU error or lost telemetry. A
//! trip switches the PSU off directly and stops the chain thread.

use std::io;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use futures::executor::block_on;
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::time::{self, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use super::{BackplaneConnector, BoardInfo, VirtualBoardDescriptor};
use crate::{
    api_client::types::{
        BoardTelemetry, Fan, PowerMeasurement, TemperatureSensor, ThreadTelemetry,
    },
    asic::{
        a3197s::{
            chain::Chain,
            linux::{SerialLink, SysfsGpio},
            thread::{
                A3197sConfig, A3197sThread, ChainControl, ChainPower, ChainTelemetry,
                SharedTelemetry,
            },
        },
        hash_thread::HashThread,
    },
    hw_trait::linux_i2c::LinuxI2c,
    peripheral::{avalon_hbmcu::HashboardMcu, avalon_psu::AvalonPsu},
    tracing::prelude::*,
    types::Temperature,
};

inventory::submit! {
    VirtualBoardDescriptor {
        device_type: "avalon-mini3",
        name: "Avalon Mini 3",
        create_fn: || Box::pin(create_board()),
    }
}

const CHAIN_UART: &str = "/dev/ttyS3";
const RI_GPIO: u32 = 31;
/// Driven low by the stock firmware's `board_gpio_init`.
const GPIO29: u32 = 29;
const PWM: &str = "/sys/class/pwm/pwmchip0";
const PWM_CH: u32 = 3;
const PWM_PERIOD_NS: u32 = 40_000;
const TACH: &str = "/dev/timer5";
/// Tach pulses per revolution (unconfirmed for this fan; RPM may be off by 2/3).
const TACH_PULSES_PER_REV: u32 = 2;
const CHIP_TEMP_MAX_C: f32 = 95.0;
const BOARD_TEMP_MAX_C: f32 = 80.0;

#[derive(Debug, Clone)]
struct Settings {
    freq_mhz: u32,
    voltage_cv: u16,
    chip_diff: u64,
    max_power_w: u16,
}

fn env_num<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

impl Settings {
    fn from_env() -> Result<Self> {
        let s = Self {
            freq_mhz: env_num("MUJINA_MINI3_FREQ", 300),
            voltage_cv: env_num("MUJINA_MINI3_VOLTAGE", 2100),
            chip_diff: env_num("MUJINA_MINI3_CHIP_DIFF", 256),
            max_power_w: env_num("MUJINA_MINI3_MAX_POWER_W", 800),
        };
        if !(100..=500).contains(&s.freq_mhz) {
            bail!("MUJINA_MINI3_FREQ {} outside 100..500 MHz", s.freq_mhz);
        }
        if !(1950..=2150).contains(&s.voltage_cv) {
            bail!(
                "MUJINA_MINI3_VOLTAGE {} outside 1950..2150 (10 mV)",
                s.voltage_cv
            );
        }
        if s.max_power_w > 900 {
            bail!("MUJINA_MINI3_MAX_POWER_W {} above 900 W", s.max_power_w);
        }
        Ok(s)
    }
}

// ------------------------------------------------------------------ fan

struct FanPwm;

impl FanPwm {
    fn init() -> io::Result<Self> {
        let ch = format!("{PWM}/pwm{PWM_CH}");
        if !std::path::Path::new(&ch).exists() {
            std::fs::write(format!("{PWM}/export"), PWM_CH.to_string())?;
        }
        std::fs::write(format!("{ch}/period"), PWM_PERIOD_NS.to_string())?;
        let f = Self;
        f.set(50)?;
        std::fs::write(format!("{ch}/enable"), "1")?;
        Ok(f)
    }

    fn set(&self, percent: u8) -> io::Result<()> {
        let ns = PWM_PERIOD_NS * percent.min(100) as u32 / 100;
        std::fs::write(format!("{PWM}/pwm{PWM_CH}/duty_cycle"), ns.to_string())
    }
}

nix::ioctl_write_ptr!(timer_set_window, b'T', 0x20, i32);

/// Fan tachometer pulse counter (`/dev/timer5`, 1 s window).
struct Tach(std::fs::File);

impl Tach {
    fn open() -> io::Result<Self> {
        let f = std::fs::File::open(TACH)?;
        let window: i32 = 1;
        // SAFETY: the driver reads one int.
        unsafe { timer_set_window(f.as_raw_fd(), &window) }.map_err(io::Error::from)?;
        Ok(Self(f))
    }

    fn pulses_per_s(&mut self) -> io::Result<u32> {
        use std::io::Read;
        let mut b = [0u8; 4];
        self.0.read_exact(&mut b)?;
        Ok(u32::from_ne_bytes(b))
    }
}

// ---------------------------------------------------------------- power

type Psu = Arc<AsyncMutex<AvalonPsu<LinuxI2c>>>;

async fn psu_off(psu: &Psu) -> Result<()> {
    let mut p = psu.lock().await;
    for _ in 0..10 {
        let _ = p.set_on(false).await;
        time::sleep(Duration::from_millis(300)).await;
        if let Ok(false) = p.is_on().await {
            return Ok(());
        }
    }
    bail!("PSU did not confirm off")
}

/// Hashboard power for the chain worker. Runs on the worker's OS thread and
/// never touches the async runtime (it must work while that shuts down): the
/// i2c-dev calls complete synchronously, so a local executor drives them.
struct Mini3Power {
    psu: Psu,
    gpio29: SysfsGpio,
    voltage_cv: u16,
    fan_floor: Arc<Mutex<u8>>,
}

impl Mini3Power {
    fn off_blocking(&self) -> Result<()> {
        let mut p = self.psu.blocking_lock();
        for _ in 0..10 {
            let _ = block_on(p.set_on(false));
            std::thread::sleep(Duration::from_millis(300));
            if let Ok(false) = block_on(p.is_on()) {
                return Ok(());
            }
        }
        bail!("PSU did not confirm off")
    }
}

impl ChainPower for Mini3Power {
    fn power_on(&mut self) -> Result<()> {
        self.gpio29.set(false)?;
        *self.fan_floor.lock().unwrap() = 80; // until chip temperatures arrive
        let cv = self.voltage_cv;
        let mut p = self.psu.blocking_lock();
        block_on(p.set_voltage_cv(cv))?;
        block_on(p.set_on(true))?;
        for _ in 0..30 {
            std::thread::sleep(Duration::from_millis(100));
            let s = block_on(p.status())?;
            if s.vout_cv + 150 >= cv {
                info!(vout = s.vout_cv as f32 / 100.0, "Hashboard rail up");
                drop(p);
                // Stock waits 2 s between PSU on and enumeration.
                std::thread::sleep(Duration::from_millis(2000));
                return Ok(());
            }
        }
        bail!("hashboard rail did not come up")
    }

    fn power_off(&mut self) -> Result<()> {
        let r = self.off_blocking();
        *self.fan_floor.lock().unwrap() = 30;
        r
    }
}

// ---------------------------------------------------------------- board

async fn create_board() -> Result<BackplaneConnector> {
    let settings = Settings::from_env()?;
    let psu: Psu = Arc::new(AsyncMutex::new(AvalonPsu::new(
        LinuxI2c::open("/dev/i2c-0").context("PSU I2C bus")?,
    )));
    let mut mcu = HashboardMcu::new(LinuxI2c::open("/dev/i2c-3").context("hashboard MCU I2C bus")?);

    // Known state first: chips held, PSU off, fan running.
    let mut ri = SysfsGpio::new(RI_GPIO)?;
    ri.set(true)?;
    let fan = FanPwm::init().context("fan PWM")?;
    psu_off(&psu)
        .await
        .context("switching the PSU off at startup")?;
    let psu_version = psu.lock().await.version().await.ok();
    let mcu_version = mcu.version().await.ok();
    info!(
        psu = ?psu_version,
        hashboard_mcu = ?mcu_version.map(|v| format!("{}{} {}.{}", v[0] as char, v[1] as char, v[2], v[3])),
        freq_mhz = settings.freq_mhz,
        voltage = settings.voltage_cv as f32 / 100.0,
        "Avalon Mini 3 board"
    );

    let info = BoardInfo {
        model: "Avalon Mini 3".into(),
        firmware_version: None,
        serial_number: Some("avalon-mini3".into()),
    };
    let (telemetry_tx, telemetry_rx) = watch::channel(BoardTelemetry {
        name: "avalon-mini3".into(),
        model: info.model.clone(),
        serial: info.serial_number.clone(),
        ..Default::default()
    });

    let chain_tel: SharedTelemetry = Arc::new(Mutex::new(ChainTelemetry::default()));
    let fault = Arc::new(AtomicBool::new(false));
    let fan_floor = Arc::new(Mutex::new(30u8));
    let power = Mini3Power {
        psu: psu.clone(),
        gpio29: SysfsGpio::new(GPIO29)?,
        voltage_cv: settings.voltage_cv,
        fan_floor: fan_floor.clone(),
    };
    let chain = Chain::new(SerialLink::open(CHAIN_UART).context("chain UART")?, ri);
    let config = A3197sConfig {
        freq_mhz: settings.freq_mhz,
        chip_difficulty: settings.chip_diff,
        expected_chips: Some(66),
        ..Default::default()
    };
    let thread = A3197sThread::spawn(
        "Avalon Mini 3 (66x A3197S)".into(),
        config,
        chain,
        Box::new(power),
        chain_tel.clone(),
        fault.clone(),
        Arc::new(ChainControl::new(settings.freq_mhz)),
    )?;

    let cancel = CancellationToken::new();
    let monitor = tokio::spawn(monitor(
        settings.clone(),
        psu.clone(),
        mcu,
        fan,
        fan_floor,
        chain_tel,
        fault,
        telemetry_tx,
        cancel.clone(),
    ));

    let shutdown = Box::pin(async move {
        cancel.cancel();
        let _ = monitor.await;
        if let Err(e) = psu_off(&psu).await {
            error!(error = %e, "Avalon Mini 3: PSU off at shutdown failed");
        }
        let _ = SysfsGpio::new(RI_GPIO).and_then(|mut g| g.set(true));
    });

    Ok(BackplaneConnector {
        info,
        threads: vec![Box::new(thread) as Box<dyn HashThread>],
        telemetry_rx,
        shutdown: Some(shutdown),
    })
}

/// Fan duty for the hottest chip: 40 % at 55 C rising 3 %/C to 100 %;
/// `floor` until chip temperatures are known.
fn fan_duty(max_chip: Option<f32>, floor: u8) -> u8 {
    match max_chip {
        Some(t) => (40.0 + (t - 55.0) * 3.0).clamp(40.0, 100.0) as u8,
        None => floor.min(100),
    }
}

#[allow(clippy::too_many_arguments)]
async fn monitor(
    s: Settings,
    psu: Psu,
    mut mcu: HashboardMcu<LinuxI2c>,
    fan: FanPwm,
    fan_floor: Arc<Mutex<u8>>,
    chain: SharedTelemetry,
    fault: Arc<AtomicBool>,
    telemetry_tx: watch::Sender<BoardTelemetry>,
    cancel: CancellationToken,
) {
    let mut tach = Tach::open()
        .map_err(|e| warn!(error = %e, "fan tachometer unavailable"))
        .ok();
    let mut ticker = time::interval(Duration::from_secs(1));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut failures = 0u32;
    let mut stalled_s = 0u32;
    let mut last_shares = 0u64;
    let mut hashrate = 0u64;

    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = ticker.tick() => {}
        }
        let status = psu.lock().await.status().await;
        let board_t = mcu.board_temp().await.ok();
        let tel = chain.lock().unwrap().clone();
        let rpm = tach
            .as_mut()
            .and_then(|t| t.pulses_per_s().ok())
            .map(|p| p * 60 / TACH_PULSES_PER_REV);
        let max_chip = tel.max_temp();

        let mut trip: Option<String> = None;
        match &status {
            Ok(st) => {
                failures = 0;
                if st.pout_w > s.max_power_w {
                    trip = Some(format!(
                        "output power {} W > {} W",
                        st.pout_w, s.max_power_w
                    ));
                } else if st.on && st.error != 0 {
                    trip = Some(format!("PSU error code {:#06x}", st.error));
                }
                if st.on && rpm == Some(0) {
                    stalled_s += 1;
                    if stalled_s >= 5 {
                        trip = Some("fan stalled".into());
                    }
                } else {
                    stalled_s = 0;
                }
            }
            Err(e) => {
                failures += 1;
                warn!(error = %e, "PSU telemetry read failed");
                if failures >= 3 {
                    trip = Some("PSU telemetry lost".into());
                }
            }
        }
        if let Some(t) = max_chip.filter(|&t| t > CHIP_TEMP_MAX_C) {
            trip = Some(format!("chip temperature {t:.1} C > {CHIP_TEMP_MAX_C} C"));
        }
        if let Some(t) = board_t.filter(|&t| t > BOARD_TEMP_MAX_C) {
            trip = Some(format!(
                "hashboard temperature {t:.1} C > {BOARD_TEMP_MAX_C} C"
            ));
        }
        let running = status.as_ref().is_ok_and(|st| st.on) || tel.running;
        if let Some(why) = trip.filter(|_| running || fault.load(Ordering::SeqCst)) {
            if !fault.swap(true, Ordering::SeqCst) {
                error!(reason = %why, "Avalon Mini 3 SAFETY TRIP: switching the hashboard off");
            }
            let _ = fan.set(100);
            if let Err(e) = psu_off(&psu).await {
                error!(error = %e, "PSU off after safety trip failed");
            }
        } else if !fault.load(Ordering::SeqCst) {
            let floor = *fan_floor.lock().unwrap();
            let duty = if tel.running {
                fan_duty(max_chip, floor)
            } else {
                floor
            };
            let _ = fan.set(duty);
        }

        let dshares = tel.shares.saturating_sub(last_shares);
        last_shares = tel.shares;
        let inst = dshares as f64 * s.chip_diff as f64 * 4294967296.0;
        hashrate = ((hashrate as f64) * 0.9 + inst * 0.1) as u64; // ~10 s average

        telemetry_tx.send_modify(|t| {
            t.fans = vec![Fan {
                name: "fan".into(),
                rpm,
                percent: None,
                target_percent: None,
            }];
            let mut temps = vec![TemperatureSensor {
                name: "hashboard".into(),
                temperature: board_t.map(Temperature::from_celsius),
            }];
            temps.push(TemperatureSensor {
                name: "chip-max".into(),
                temperature: max_chip.map(Temperature::from_celsius),
            });
            t.temperatures = temps;
            t.powers = match &status {
                Ok(st) => vec![
                    PowerMeasurement {
                        name: "hashboard".into(),
                        voltage_v: Some(st.vout_cv as f32 / 100.0),
                        current_a: Some(st.iout_a as f32),
                        power_w: Some(st.pout_w as f32),
                    },
                    PowerMeasurement {
                        name: "input".into(),
                        voltage_v: Some(st.vin_cv as f32 / 100.0),
                        current_a: None,
                        power_w: None,
                    },
                ],
                Err(_) => Vec::new(),
            };
            t.threads = vec![ThreadTelemetry {
                name: "chain".into(),
                hashrate: if tel.running { hashrate } else { 0 },
                is_active: tel.running,
            }];
        });
    }
}

#[cfg(test)]
mod tests {
    use super::fan_duty;

    #[test]
    fn fan_curve() {
        assert_eq!(fan_duty(None, 80), 80);
        assert_eq!(fan_duty(Some(40.0), 30), 40);
        assert_eq!(fan_duty(Some(65.0), 30), 70);
        assert_eq!(fan_duty(Some(90.0), 30), 100);
    }
}
