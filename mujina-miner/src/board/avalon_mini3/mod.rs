//! Canaan Avalon Mini 3, with mujina running on its own K230 controller.
//!
//! One hashboard: 66 A3197S chips in series on `/dev/ttyS3` (UART3, needs the
//! mujina kernel device tree and the 96 MHz UART3 clock), RI on GPIO31. The
//! PSU controller is on I2C0 (0x2C), the hashboard MCU on I2C3 (0x10). The
//! fan is PWM3 (25 kHz, active high) with its tachometer on `/dev/timer5`.
//! An NTC on ADC channel 0 measures the intake air; a 22 x 13 LED matrix and
//! two touch pads sit on the front.
//!
//! Selected with `MUJINA_BOARD=avalon-mini3`. Settings (environment, and
//! live from `MUJINA_SETTINGS_FILE` where marked):
//!
//! | variable                       | default | meaning                               |
//! |--------------------------------|---------|---------------------------------------|
//! | `MUJINA_MINI3_MODE`            | mining  | `mining` (always on) or `heater` (live) |
//! | `MUJINA_MINI3_FREQ`            | 300     | mining chip frequency, MHz (live)     |
//! | `MUJINA_MINI3_HEATER_TARGET`   | 21      | heater room target, C (live)          |
//! | `MUJINA_MINI3_HEATER_MAX_FREQ` | 450     | heater maximum frequency, MHz (live)  |
//! | `MUJINA_MINI3_HEATER_MIN_FREQ` | 150     | heater minimum frequency, MHz (live)  |
//! | `MUJINA_MINI3_BRIGHTNESS`      | 10      | display brightness, % (live)          |
//! | `MUJINA_MINI3_PAGE_SECONDS`    | 8       | display page rotation, s; 0 = manual (live) |
//! | `MUJINA_MINI3_VOLTAGE`         | 2100    | mining hashboard rail, 10 mV (1950..2150) |
//! | `MUJINA_MINI3_CHIP_DIFF`       | 256     | chip nonce filter difficulty          |
//! | `MUJINA_MINI3_CADENCE_MS`      | 30      | pause between chip visits, ms         |
//! | `MUJINA_MINI3_MAX_POWER_W`     | 800     | output power trip, W                  |
//! | `MUJINA_MINI3_KEY_TP1`         | 103     | key code of touch pad 1 (KEY_UP)      |
//! | `MUJINA_MINI3_KEY_TP2`         | 106     | key code of touch pad 2 (KEY_RIGHT)   |
//! | `MUJINA_MINI3_LOG`             | /var/log/mujina-minerd.log | daemon log, saved on a trip |
//! | `MUJINA_MINI3_DATA_DIR`        | /data/mujina | trip logs and PSU retry record   |
//!
//! In heater mode the rail voltage follows the frequency (`heater::rail_cv_for`)
//! and is changed while the chain runs: raised before the frequency goes up,
//! lowered after it has come down.
//!
//! Touch pads: tp1 click = display on/off, tp1 hold 2 s = pause/resume;
//! tp2 click = next page, tp2 double click = mining/heater mode, tp2 hold
//! 2 s = edit the heater target (tp1 −0.5 C, tp2 +0.5 C).
//!
//! Safety, in both modes: a monitor task trips on output power, chip
//! temperature (95 C), hashboard temperature (80 C), fan stall, a PSU error
//! lasting 10 s or with the output down (`psu_guard`), or lost telemetry. A
//! trip switches the PSU off directly and stops the chain thread until
//! mujina restarts, and saves the end of the log to the data directory. After
//! a PSU error trip mujina restarts itself in 5 minutes, at most 3 times in
//! 24 hours; the other trips stay until restarted by hand.

mod buttons;
mod display;
mod heater;
mod inlet;
mod psu_guard;

use std::io;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context as _, Result, bail};
use futures::executor::block_on;
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};
use tokio::time::{self, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use super::{BackplaneConnector, BoardInfo, VirtualBoardDescriptor};
use crate::{
    api_client::types::{
        BoardStatus, BoardTelemetry, Fan, HeaterStatus, PowerMeasurement, TemperatureSensor,
        ThreadTelemetry,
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
    settings::{self, SettingsFile},
    tracing::prelude::*,
    types::Temperature,
};
use buttons::{Gesture, Gestures, KeyEvent};
use display::{Frame, Matrix, State, View};
use heater::{RoomSampler, Thermostat};

inventory::submit! {
    VirtualBoardDescriptor {
        device_type: "avalon-mini3",
        name: "Avalon Mini 3",
        create_fn: || Box::pin(create_board()),
    }
}

const BOARD: &str = "avalon-mini3";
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
/// Highest frequency any setting may ask for (tested range).
const FREQ_MAX_MHZ: u32 = 500;
/// Polling passes within which a chip must answer to count as active.
///
/// The driver reads every chip's nonce FIFO on every pass anyway, so
/// this is an exact per-chip check with no extra link traffic; it is
/// not a share count. 16 passes keep a healthy chain under one false
/// drop a year with up to 20 % missed reads.
const ACTIVE_CHIP_PASSES: u64 = 16;

/// Settings fixed for the daemon's lifetime.
#[derive(Debug, Clone)]
struct Settings {
    voltage_cv: u16,
    chip_diff: u64,
    /// Pause between chip visits, ms.
    cadence_ms: u64,
    max_power_w: u16,
    key_tp1: u16,
    key_tp2: u16,
    /// The daemon's log, copied to `data_dir` on a trip.
    log_path: PathBuf,
    data_dir: PathBuf,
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
            voltage_cv: env_num("MUJINA_MINI3_VOLTAGE", 2100),
            chip_diff: env_num("MUJINA_MINI3_CHIP_DIFF", 256),
            cadence_ms: env_num("MUJINA_MINI3_CADENCE_MS", 30),
            max_power_w: env_num("MUJINA_MINI3_MAX_POWER_W", 800),
            key_tp1: env_num("MUJINA_MINI3_KEY_TP1", buttons::KEY_UP),
            key_tp2: env_num("MUJINA_MINI3_KEY_TP2", buttons::KEY_RIGHT),
            log_path: std::env::var_os("MUJINA_MINI3_LOG")
                .map_or_else(|| "/var/log/mujina-minerd.log".into(), PathBuf::from),
            data_dir: std::env::var_os("MUJINA_MINI3_DATA_DIR")
                .map_or_else(|| "/data/mujina".into(), PathBuf::from),
        };
        if !(1950..=2150).contains(&s.voltage_cv) {
            bail!(
                "MUJINA_MINI3_VOLTAGE {} outside 1950..2150 (10 mV)",
                s.voltage_cv
            );
        }
        if s.max_power_w > 900 {
            bail!("MUJINA_MINI3_MAX_POWER_W {} above 900 W", s.max_power_w);
        }
        if !(1..=100).contains(&s.cadence_ms) {
            bail!("MUJINA_MINI3_CADENCE_MS {} outside 1..=100", s.cadence_ms);
        }
        Ok(s)
    }
}

/// Settings that apply while running.
#[derive(Debug, Clone, PartialEq)]
struct Live {
    heater: bool,
    freq_mhz: u32,
    target_c: f32,
    heater_min_mhz: u32,
    heater_max_mhz: u32,
    brightness_pct: u8,
    page_seconds: u32,
}

impl Live {
    /// Read from variables, ignoring missing or invalid ones.
    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let keys = settings::board_keys(BOARD);
        let val = |name: &str, default: f64| -> f64 {
            keys.iter()
                .find(|k| k.name == name)
                .and_then(|k| {
                    get(k.var)
                        .and_then(|raw| k.parse(&raw))
                        .filter(|v| k.valid(*v))
                })
                .unwrap_or(default)
        };
        Self {
            heater: val("mode", 0.0) == 1.0,
            freq_mhz: (val("frequency_mhz", 300.0) as u32).min(FREQ_MAX_MHZ),
            target_c: val("heater_target_c", 21.0) as f32,
            heater_min_mhz: val("heater_min_frequency_mhz", 150.0) as u32,
            heater_max_mhz: (val("heater_max_frequency_mhz", heater::MAX_MHZ as f64) as u32)
                .min(heater::MAX_MHZ),
            brightness_pct: val("display_brightness_pct", 10.0) as u8,
            page_seconds: val("display_page_seconds", 8.0) as u32,
        }
    }

    fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    fn from_file(f: &SettingsFile) -> Self {
        Self::from_lookup(|k| f.values.get(k).cloned())
    }
}

/// Persist one board setting (e.g. from the touch pads) to the settings file.
fn persist(name: &str, value: f64) {
    let Some(path) = settings::configured() else {
        return;
    };
    let Some(key) = settings::board_keys(BOARD).iter().find(|k| k.name == name) else {
        return;
    };
    let r = SettingsFile::load(&path).and_then(|mut f| {
        f.values.insert(key.var.into(), key.format(value));
        f.save(&path)
    });
    if let Err(e) = r {
        warn!(error = %e, setting = name, "could not save setting");
    }
}

fn file_mtime() -> Option<SystemTime> {
    std::fs::metadata(settings::configured()?)
        .ok()?
        .modified()
        .ok()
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

    /// Duty cycle, percent: the PWM duty last applied, read back from
    /// sysfs. Not a tachometer or feedback measurement.
    fn duty(&self) -> io::Result<u8> {
        let ns = std::fs::read_to_string(format!("{PWM}/pwm{PWM_CH}/duty_cycle"))?;
        let ns = ns
            .trim()
            .parse()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        Ok(duty_percent(ns))
    }
}

/// Percent for a PWM duty in ns, truncated as `FanPwm::set` truncates.
/// Clamped to the period first, so a bad read can't overflow.
fn duty_percent(duty_ns: u64) -> u8 {
    let period = PWM_PERIOD_NS as u64;
    (duty_ns.min(period) * 100 / period) as u8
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

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Copy the end of the log to the data directory, off the monitor task and
/// a moment later so the trip lines are in it.
fn save_trip_log(log: &std::path::Path, dir: &std::path::Path) {
    let (log, dir) = (log.to_path_buf(), dir.to_path_buf());
    let now = unix_now();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(2));
        match psu_guard::save_trip_log(&log, &dir, now) {
            Ok(p) => info!(path = %p.display(), "Avalon Mini 3: trip log saved"),
            Err(e) => warn!(error = %e, "Avalon Mini 3: saving the trip log failed"),
        }
    });
}

/// Hashboard power for the chain worker. Runs on the worker's OS thread and
/// never touches the async runtime (it must work while that shuts down): the
/// i2c-dev calls complete synchronously, so a local executor drives them.
struct Mini3Power {
    psu: Psu,
    gpio29: SysfsGpio,
    /// Rail voltage to power up at, 10 mV; the monitor keeps it current.
    rail_cv: Arc<AtomicU16>,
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
        let cv = self.rail_cv.load(Ordering::SeqCst);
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
        *self.fan_floor.lock().unwrap() = 20;
        r
    }
}

// ---------------------------------------------------------------- board

async fn create_board() -> Result<BackplaneConnector> {
    let settings = Settings::from_env()?;
    let live = Live::from_env();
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
        mode = if live.heater { "heater" } else { "mining" },
        freq_mhz = live.freq_mhz,
        voltage = settings.voltage_cv as f32 / 100.0,
        cadence_ms = settings.cadence_ms,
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
    let fan_floor = Arc::new(Mutex::new(20u8));
    // Heater mode starts held until the thermostat asks for heat.
    let control = Arc::new(ChainControl::new(live.freq_mhz));
    control.set_hold(live.heater);
    let rail_cv = Arc::new(AtomicU16::new(if live.heater {
        heater::rail_cv_for(live.heater_max_mhz)
    } else {
        settings.voltage_cv
    }));
    let power = Mini3Power {
        psu: psu.clone(),
        gpio29: SysfsGpio::new(GPIO29)?,
        rail_cv: rail_cv.clone(),
        fan_floor: fan_floor.clone(),
    };
    let chain = Chain::new(SerialLink::open(CHAIN_UART).context("chain UART")?, ri);
    let config = A3197sConfig {
        freq_mhz: live.freq_mhz,
        chip_difficulty: settings.chip_diff,
        expected_chips: Some(66),
        cadence: Duration::from_millis(settings.cadence_ms),
        ..Default::default()
    };
    let thread = A3197sThread::spawn(
        "Avalon Mini 3 (66x A3197S)".into(),
        config,
        chain,
        Box::new(power),
        chain_tel.clone(),
        fault.clone(),
        control.clone(),
    )?;

    let (key_tx, key_rx) = mpsc::channel(32);
    let key_devices = buttons::find_devices();
    if key_devices.is_empty() {
        warn!("touch pads: no input devices");
    } else {
        info!(
            devices = ?key_devices,
            tp1 = settings.key_tp1,
            tp2 = settings.key_tp2,
            "Avalon Mini 3: touch pads"
        );
    }
    for path in key_devices {
        if let Err(e) = buttons::spawn_reader(path.clone(), key_tx.clone()) {
            warn!(error = %e, path = %path.display(), "touch pad input unavailable");
        }
    }
    drop(key_tx);
    let matrix = Matrix::open()
        .inspect(|_| info!("Avalon Mini 3: LED matrix ready"))
        .map_err(|e| warn!(error = %e, "LED matrix unavailable"))
        .ok();

    let cancel = CancellationToken::new();
    let monitor = tokio::spawn(monitor(Monitor {
        s: settings.clone(),
        live,
        psu: psu.clone(),
        mcu,
        fan,
        fan_floor,
        chain: chain_tel,
        control,
        rail_cv,
        fault,
        telemetry_tx,
        matrix,
        key_rx,
        cancel: cancel.clone(),
    }));

    let shutdown = Box::pin(async move {
        cancel.cancel();
        let _ = monitor.await;
        if let Err(e) = psu_off(&psu).await {
            error!(error = %e, "Avalon Mini 3: PSU off at shutdown failed");
        }
        let _ = SysfsGpio::new(RI_GPIO).and_then(|mut g| g.set(true));
        if let Ok(mut m) = Matrix::open() {
            let _ = m.show(&Frame::default(), 0);
        }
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

/// Short code for a safety trip, shown on the display.
fn trip_code(why: &str) -> &'static str {
    if why.contains("power") {
        "PWR"
    } else if why.contains("fan") {
        "FAN"
    } else if why.contains("temperature") {
        "HOT"
    } else {
        "PSU"
    }
}

/// Active and expected chips on the chain.
///
/// Expected is the count found at the last bring-up, kept while the
/// chain is stopped. Active is left out unless the chain is running and
/// has completed [`ACTIVE_CHIP_PASSES`] passes.
fn chip_coverage(tel: &ChainTelemetry) -> (Option<u16>, Option<u16>) {
    let expected = u16::try_from(tel.chips).ok().filter(|&n| n > 0);
    let active = (tel.running && tel.passes >= ACTIVE_CHIP_PASSES)
        .then(|| {
            tel.chip_answered
                .iter()
                .flatten()
                .filter(|&&a| a + ACTIVE_CHIP_PASSES >= tel.passes)
                .count()
        })
        .and_then(|n| u16::try_from(n).ok());
    (active, expected)
}

struct Monitor {
    s: Settings,
    live: Live,
    psu: Psu,
    mcu: HashboardMcu<LinuxI2c>,
    fan: FanPwm,
    fan_floor: Arc<Mutex<u8>>,
    chain: SharedTelemetry,
    control: Arc<ChainControl>,
    rail_cv: Arc<AtomicU16>,
    fault: Arc<AtomicBool>,
    telemetry_tx: watch::Sender<BoardTelemetry>,
    matrix: Option<Matrix>,
    key_rx: mpsc::Receiver<KeyEvent>,
    cancel: CancellationToken,
}

/// Display and touch-pad state.
struct Ui {
    page: usize,
    page_since: Instant,
    on: bool,
    /// Heater target being edited, and the last touch.
    editing: Option<(f32, Instant)>,
    message: Option<(Frame, Instant)>,
}

async fn monitor(m: Monitor) {
    let Monitor {
        s,
        mut live,
        psu,
        mut mcu,
        fan,
        fan_floor,
        chain,
        control,
        rail_cv,
        fault,
        telemetry_tx,
        mut matrix,
        mut key_rx,
        cancel,
    } = m;
    let mut tach = Tach::open()
        .map_err(|e| warn!(error = %e, "fan tachometer unavailable"))
        .ok();
    let mut slow = time::interval(Duration::from_secs(1));
    slow.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // Fast enough for the start screen's scrolling wordmark.
    let mut fast = time::interval(Duration::from_millis(125));
    fast.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let t0 = Instant::now();
    let mut failures = 0u32;
    let mut stalled_s = 0u32;
    let mut last_shares = 0u64;
    let mut hashrate = 0f64;
    let mut room: Option<f32> = None;
    let mut thermostat = Thermostat::default();
    let mut sampler = RoomSampler::default();
    let mut trip_shown: Option<&'static str> = None;
    let mut trip_reason: Option<String> = None;
    let mut psu_error = psu_guard::ErrorGate::default();
    let mut psu_history = psu_guard::History::default();
    let retries = psu_guard::Retries::new(&s.data_dir);
    // Set after a PSU error trip: when mujina restarts to try again.
    let mut retry_at: Option<Instant> = None;
    let mut mtime = file_mtime();
    let mut ui = Ui {
        page: 0,
        page_since: Instant::now(),
        on: true,
        editing: None,
        message: None,
    };
    let mut gestures = Gestures::new(&[s.key_tp1, s.key_tp2], &[s.key_tp2]);
    let mut last_view: Option<View> = None;
    // When the start screen appeared, so its wordmark scrolls in from the edge.
    let mut starting_since = Instant::now();
    let mut ticks = 0u64;

    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            Some(ev) = key_rx.recv() => {
                if ev.pressed {
                    let pad = if ev.code == s.key_tp1 {
                        "tp1"
                    } else if ev.code == s.key_tp2 {
                        "tp2"
                    } else {
                        "none"
                    };
                    info!(code = ev.code, pad, "Avalon Mini 3: touch pad pressed");
                }
                if let Some(g) = gestures.event(ev) {
                    on_gesture(g, &s, &mut live, &mut ui, &mut thermostat);
                }
                continue;
            }
            _ = fast.tick() => {
                if let Some(g) = gestures.tick(Instant::now()) {
                    on_gesture(g, &s, &mut live, &mut ui, &mut thermostat);
                }
                if let Some((target, last)) = ui.editing
                    && last.elapsed() > Duration::from_secs(5)
                {
                    finish_edit(target, &mut live, &mut ui);
                }
                if let (Some(mx), Some(v)) = (matrix.as_mut(), last_view.as_ref()) {
                    let blink = (t0.elapsed().as_millis() / 500).is_multiple_of(2);
                    let frame = if !ui.on {
                        Frame::default()
                    } else if let Some((target, _)) = ui.editing {
                        display::render_target(target, blink)
                    } else if let Some((f, until)) = ui.message.as_ref().filter(|(_, u)| Instant::now() < *u) {
                        let _ = until;
                        f.clone()
                    } else {
                        if live.page_seconds > 0
                            && ui.page_since.elapsed() >= Duration::from_secs(live.page_seconds as u64)
                        {
                            ui.page += 1;
                            ui.page_since = Instant::now();
                        }
                        let scroll = (starting_since.elapsed().as_millis() / 125) as u32;
                        display::render_at(v, ui.page, blink, scroll)
                    };
                    let bright = (live.brightness_pct as u32 * 255 / 100) as u8;
                    if let Err(e) = mx.show(&frame, bright) {
                        warn!(error = %e, "LED matrix write failed; display off");
                        matrix = None;
                    }
                }
                continue;
            }
            _ = slow.tick() => {}
        }
        ticks += 1;

        // Live settings from the file (UI / API changes).
        if ticks.is_multiple_of(5) {
            let now_mtime = file_mtime();
            if now_mtime != mtime {
                mtime = now_mtime;
                if let Some(Ok(f)) = settings::configured().map(|p| SettingsFile::load(&p)) {
                    let new = Live::from_file(&f);
                    if new != live {
                        if new.heater != live.heater {
                            thermostat = Thermostat::default();
                        }
                        info!(?new, "Avalon Mini 3: settings changed");
                        live = new;
                    }
                }
            }
        }

        let status = psu.lock().await.status().await;
        let board_t = mcu.board_temp().await.ok();
        let tel = chain.lock().unwrap().clone();
        let rpm = tach
            .as_mut()
            .and_then(|t| t.pulses_per_s().ok())
            .map(|p| p * 60 / TACH_PULSES_PER_REV);
        let max_chip = tel.max_temp();
        match inlet::read() {
            Ok(Some(t)) => room = Some(room.map_or(t, |r| r * 0.9 + t * 0.1)),
            Ok(None) => room = None,
            Err(e) => {
                if ticks % 60 == 1 {
                    warn!(error = %e, "intake temperature unavailable");
                }
                room = None;
            }
        }
        // In heater mode the room is held and sampled while the chain is
        // off: the idle intake sensor warms up from the hashboard.
        let now_s = t0.elapsed().as_secs_f64();
        let (room_est, sample_duty) = if live.heater {
            let held = sampler.room_held();
            let r = sampler.update(now_s, tel.running, room);
            if !tel.running && sampler.room_held() != held {
                info!(
                    room = r.0,
                    "Avalon Mini 3: room sampled with the heater off"
                );
            }
            r
        } else {
            sampler = RoomSampler::default();
            (room, None)
        };

        // ---- safety
        let mut trip: Option<String> = None;
        match &status {
            Ok(st) => {
                failures = 0;
                psu_history.push(*st);
                let error = match psu_error.update(st) {
                    psu_guard::ErrorEvent::Trip(why) => Some(why),
                    psu_guard::ErrorEvent::Raised(code) => {
                        warn!(
                            psu = %psu_guard::describe(st),
                            "Avalon Mini 3: PSU error code {code:#06x}; running on while the output holds"
                        );
                        None
                    }
                    psu_guard::ErrorEvent::Cleared(secs) => {
                        info!(
                            seconds = secs,
                            psu = %psu_guard::describe(st),
                            "Avalon Mini 3: PSU error cleared"
                        );
                        None
                    }
                    psu_guard::ErrorEvent::None => None,
                };
                if st.pout_w > s.max_power_w {
                    trip = Some(format!(
                        "output power {} W > {} W",
                        st.pout_w, s.max_power_w
                    ));
                } else if error.is_some() {
                    trip = error;
                }
                if ticks.is_multiple_of(60) && (st.on || st.error != 0) {
                    info!(
                        psu = %psu_guard::describe(st),
                        chip_max = ?max_chip,
                        board = ?board_t,
                        fan_rpm = ?rpm,
                        "Avalon Mini 3: power"
                    );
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
        let psu_on = status.as_ref().is_ok_and(|st| st.on);
        let running = psu_on || tel.running;
        if let Some(why) = trip.filter(|_| running || fault.load(Ordering::SeqCst)) {
            if !fault.swap(true, Ordering::SeqCst) {
                error!(reason = %why, "Avalon Mini 3 SAFETY TRIP: switching the hashboard off");
                for line in psu_history.lines() {
                    error!("Avalon Mini 3: PSU before the trip: {line}");
                }
                trip_shown = Some(trip_code(&why));
                trip_reason = Some(why.clone());
                if why.starts_with("PSU error code") {
                    let used = retries.used(unix_now());
                    if used < psu_guard::RETRIES {
                        retry_at =
                            Some(Instant::now() + Duration::from_secs(psu_guard::RETRY_AFTER_S));
                        trip_reason = Some(format!(
                            "{why}; restarting in {} minutes (retry {} of {} in 24 h)",
                            psu_guard::RETRY_AFTER_S / 60,
                            used + 1,
                            psu_guard::RETRIES
                        ));
                    } else {
                        trip_reason = Some(format!(
                            "{why}; {} retries used in 24 h, restart by hand",
                            psu_guard::RETRIES
                        ));
                    }
                    info!(
                        retry = retry_at.is_some(),
                        used, "Avalon Mini 3: PSU error trip"
                    );
                }
                save_trip_log(&s.log_path, &s.data_dir);
            }
            let _ = fan.set(100);
            if let Err(e) = psu_off(&psu).await {
                error!(error = %e, "PSU off after safety trip failed");
            }
        } else if !fault.load(Ordering::SeqCst) {
            let floor = *fan_floor.lock().unwrap();
            let duty = if tel.running {
                fan_duty(max_chip, floor)
            } else if board_t.is_some_and(|t| t > 45.0) {
                40 // cool down after stopping
            } else {
                floor
            };
            let _ = fan.set(sample_duty.map_or(duty, |d| d.max(duty)));
        }
        let fan_percent = fan.duty().ok();

        // ---- restart to try again after a PSU error trip (PSU stays off)
        if retry_at.is_some_and(|at| Instant::now() >= at) {
            retry_at = None;
            match retries.record(unix_now()) {
                Ok(n) => {
                    info!(
                        retry = n,
                        of = psu_guard::RETRIES,
                        "Avalon Mini 3: restarting after a PSU error trip"
                    );
                    let _ = nix::sys::signal::kill(
                        nix::unistd::getpid(),
                        nix::sys::signal::Signal::SIGTERM,
                    );
                }
                Err(e) => {
                    error!(error = %e, "Avalon Mini 3: recording the PSU retry failed; not retrying");
                    trip_reason = trip_reason.map(|r| format!("{r}; retry not possible"));
                }
            }
        }

        // ---- paused through the API or the touch pad (crate::pause)
        let paused = crate::pause::is_paused();

        // ---- mode: mining (always on) or heater (thermostat)
        let (hold, freq, output) = if live.heater {
            let d = thermostat.update(
                now_s,
                room_est,
                live.target_c,
                live.heater_min_mhz,
                live.heater_max_mhz,
            );
            (paused || !d.run, d.frequency_mhz, d.output)
        } else {
            (paused, live.freq_mhz, 0.0)
        };
        let freq = freq.min(FREQ_MAX_MHZ);

        // ---- rail voltage: the heater's follows its frequency; mining uses
        // the set voltage. Up before the frequency rises, down after it falls.
        let want_cv = if live.heater {
            heater::rail_cv_for(freq)
        } else {
            s.voltage_cv
        };
        // Lower the heater's rail only with 20 MHz to spare, so a demand
        // hovering at a ceiling doesn't toggle the voltage.
        let down_cv = if live.heater {
            heater::rail_cv_for(freq + 20)
        } else {
            want_cv
        };
        let cv = rail_cv.load(Ordering::SeqCst);
        let vout = status.as_ref().ok().filter(|st| st.on).map(|st| st.vout_cv);
        let new_cv = if vout.is_none() || want_cv > cv {
            want_cv // when off, it is used at the next power-up
        } else if down_cv < cv && tel.freq_mhz <= freq.max(heater::ceiling_mhz(down_cv)) {
            down_cv
        } else {
            cv
        };
        if new_cv != cv && !fault.load(Ordering::SeqCst) {
            rail_cv.store(new_cv, Ordering::SeqCst);
            if vout.is_some() {
                match psu.lock().await.set_voltage_cv(new_cv).await {
                    Ok(()) => info!(
                        from = cv as f32 / 100.0,
                        to = new_cv as f32 / 100.0,
                        freq_mhz = freq,
                        "Avalon Mini 3: hashboard voltage"
                    ),
                    Err(e) => warn!(error = %e, "setting the hashboard voltage failed"),
                }
            }
        }
        // In heater mode the frequency only rises once the rail has reached
        // the voltage for it (a 0.3 V margin for the reading under load).
        let applied = match vout {
            Some(v) if live.heater && tel.running => freq
                .min(heater::ceiling_mhz(v + 30))
                .max(tel.freq_mhz.min(freq)),
            _ => freq,
        };
        control.set_frequency(applied);
        control.set_hold(hold);

        // ---- hashrate (~10 s average of chip shares)
        let dshares = tel.shares.saturating_sub(last_shares);
        last_shares = tel.shares;
        let inst = dshares as f64 * s.chip_diff as f64 * 4294967296.0;
        hashrate = if tel.running {
            hashrate * 0.9 + inst * 0.1
        } else {
            0.0
        };

        let state = if fault.load(Ordering::SeqCst) {
            State::Fault
        } else if paused {
            State::Paused
        } else if hold {
            State::Idle
        } else if !tel.running {
            State::Starting
        } else {
            State::Running
        };
        if state == State::Starting
            && last_view
                .as_ref()
                .is_none_or(|v| v.state != State::Starting)
        {
            starting_since = Instant::now();
        }
        last_view = Some(View {
            heater: live.heater,
            state,
            fault: trip_shown.unwrap_or("ERR"),
            hashrate_ths: (hashrate > 0.0).then_some(hashrate / 1e12),
            power_w: status.as_ref().ok().filter(|st| st.on).map(|st| st.pout_w),
            chip_c: max_chip,
            room_c: room_est,
            target_c: live.target_c,
            output,
            progress: if freq > 0 {
                tel.freq_mhz as f32 / freq as f32
            } else {
                0.0
            },
        });

        telemetry_tx.send_modify(|t| {
            t.fans = vec![Fan {
                name: "fan".into(),
                rpm,
                percent: fan_percent,
                target_percent: None,
            }];
            t.temperatures = vec![
                TemperatureSensor {
                    name: "intake".into(),
                    temperature: room_est.map(Temperature::from_celsius),
                },
                TemperatureSensor {
                    name: "hashboard".into(),
                    temperature: board_t.map(Temperature::from_celsius),
                },
                TemperatureSensor {
                    name: "chip-max".into(),
                    // Chip readings are stale once the chain stops.
                    temperature: max_chip
                        .filter(|_| tel.running)
                        .map(Temperature::from_celsius),
                },
            ];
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
            let (active_chips, expected_chips) = chip_coverage(&tel);
            t.threads = vec![ThreadTelemetry {
                name: "chain".into(),
                hashrate: hashrate as u64,
                is_active: tel.running,
                hardware_errors: Some(tel.hw_errors),
                link_errors: Some(tel.link_errors),
                stale_nonces: Some(tel.stale_nonces),
                active_chips,
                expected_chips,
            }];
            t.status = Some(BoardStatus {
                state: match state {
                    State::Starting => "starting",
                    State::Running => "running",
                    State::Paused => "paused",
                    State::Idle => "idle",
                    State::Fault => "fault",
                }
                .into(),
                mode: Some(if live.heater { "heater" } else { "mining" }.into()),
                fault: trip_reason.clone().filter(|_| state == State::Fault),
                frequency_mhz: (tel.running && tel.freq_mhz > 0).then_some(tel.freq_mhz),
                target_frequency_mhz: Some(freq.min(FREQ_MAX_MHZ)),
                heater: live.heater.then_some(HeaterStatus {
                    target_c: live.target_c,
                    output,
                }),
            });
        });
    }
    if let Some(mx) = matrix.as_mut() {
        let _ = mx.show(&Frame::default(), 0);
    }
}

fn finish_edit(target: f32, live: &mut Live, ui: &mut Ui) {
    ui.editing = None;
    if target != live.target_c {
        live.target_c = target;
        persist("heater_target_c", target as f64);
        info!(target, "Avalon Mini 3: heater target set on the device");
    }
}

fn on_gesture(g: Gesture, s: &Settings, live: &mut Live, ui: &mut Ui, thermostat: &mut Thermostat) {
    use display::{AMBER, ORANGE, WHITE, render_message};
    let (tp1, tp2) = (s.key_tp1, s.key_tp2);
    info!(?g, "Avalon Mini 3: touch pad gesture");
    if !ui.on && !matches!(g, Gesture::Click(c) if c == tp1) {
        ui.on = true; // any touch wakes the display
        return;
    }
    if let Some((target, _)) = ui.editing {
        let step = |t: f32, d: f32| (t + d).clamp(5.0, 30.0);
        match g {
            Gesture::Click(c) if c == tp1 => {
                ui.editing = Some((step(target, -0.5), Instant::now()))
            }
            Gesture::Click(c) if c == tp2 => ui.editing = Some((step(target, 0.5), Instant::now())),
            Gesture::Double(c) if c == tp2 => {
                ui.editing = Some((step(target, 1.0), Instant::now()))
            }
            _ => finish_edit(target, live, ui),
        }
        return;
    }
    let msg = |f: Frame| Some((f, Instant::now() + Duration::from_secs(2)));
    match g {
        Gesture::Click(c) if c == tp1 => ui.on = !ui.on,
        Gesture::Hold(c) if c == tp1 => {
            let paused = !crate::pause::is_paused();
            crate::pause::set_paused(paused);
            info!(paused, "Avalon Mini 3: paused on the device");
            ui.message = msg(if paused {
                render_message("PAUSE", "", AMBER)
            } else {
                render_message("RUN", "", WHITE)
            });
        }
        Gesture::Click(c) if c == tp2 => {
            ui.page += 1;
            ui.page_since = Instant::now();
        }
        Gesture::Double(c) if c == tp2 => {
            live.heater = !live.heater;
            *thermostat = Thermostat::default();
            persist("mode", if live.heater { 1.0 } else { 0.0 });
            ui.page = 0;
            ui.message = msg(if live.heater {
                render_message("HEAT", "MODE", ORANGE)
            } else {
                render_message("MINE", "MODE", WHITE)
            });
            info!(
                heater = live.heater,
                "Avalon Mini 3: mode switched on the device"
            );
        }
        Gesture::Hold(c) if c == tp2 && live.heater => {
            ui.editing = Some((live.target_c, Instant::now()));
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_settings_from_file() {
        let f = SettingsFile::parse(
            "MUJINA_MINI3_MODE='heater'\nMUJINA_MINI3_HEATER_TARGET='21.5'\nMUJINA_MINI3_FREQ='999'\n",
        );
        let l = Live::from_file(&f);
        assert!(l.heater);
        assert_eq!(l.target_c, 21.5);
        assert_eq!(l.freq_mhz, 300); // invalid value ignored
        assert_eq!(l.brightness_pct, 10);
    }

    #[test]
    fn fan_curve() {
        assert_eq!(fan_duty(None, 80), 80);
        assert_eq!(fan_duty(Some(40.0), 30), 40);
        assert_eq!(fan_duty(Some(65.0), 30), 70);
        assert_eq!(fan_duty(Some(90.0), 30), 100);
    }

    #[test]
    fn fan_duty_read_back() {
        assert_eq!(duty_percent(0), 0);
        assert_eq!(duty_percent(20_000), 50);
        assert_eq!(duty_percent(40_000), 100);
        assert_eq!(duty_percent(1_234), 3); // 3.085 %
        assert_eq!(duty_percent(50_000), 100);
        assert_eq!(duty_percent(u64::MAX), 100);
        // Every duty `FanPwm::set` writes reads back as itself.
        for p in 0..=100u8 {
            assert_eq!(duty_percent((PWM_PERIOD_NS * p as u32 / 100) as u64), p);
        }
    }

    const K: u64 = ACTIVE_CHIP_PASSES;

    /// A running 4-chip chain after `passes` passes; chip i last answered
    /// in pass `answered[i]`.
    fn chain(passes: u64, answered: [Option<u64>; 4]) -> ChainTelemetry {
        ChainTelemetry {
            chips: 4,
            running: true,
            passes,
            chip_answered: answered.to_vec(),
            ..Default::default()
        }
    }

    #[test]
    fn chip_coverage_none_before_k_passes() {
        assert_eq!(chip_coverage(&chain(K - 1, [Some(K - 1); 4])).0, None);
    }

    #[test]
    fn chip_coverage_counts_all_answered() {
        assert_eq!(chip_coverage(&chain(K, [Some(K); 4])), (Some(4), Some(4)));
    }

    #[test]
    fn chip_coverage_drops_chip_silent_k_passes() {
        let p = 3 * K;
        // Silent for the last K completed passes: dropped.
        let tel = chain(p, [Some(p), Some(p), Some(p), Some(p - K - 1)]);
        assert_eq!(chip_coverage(&tel).0, Some(3));
        // Answered within the last K completed passes: still active.
        let tel = chain(p, [Some(p), Some(p), Some(p), Some(p - K)]);
        assert_eq!(chip_coverage(&tel).0, Some(4));
        // Never answered: not active.
        let tel = chain(p, [Some(p), Some(p), Some(p), None]);
        assert_eq!(chip_coverage(&tel).0, Some(3));
    }

    #[test]
    fn chip_coverage_keeps_chip_after_one_miss() {
        let p = 3 * K;
        let tel = chain(p, [Some(p), Some(p), Some(p), Some(p - 2)]);
        assert_eq!(chip_coverage(&tel).0, Some(4));
    }

    #[test]
    fn chip_coverage_expected_none_before_first_bring_up() {
        assert_eq!(chip_coverage(&ChainTelemetry::default()), (None, None));
    }

    #[test]
    fn chip_coverage_expected_kept_while_stopped() {
        let tel = ChainTelemetry {
            running: false,
            ..chain(K, [Some(K); 4])
        };
        assert_eq!(chip_coverage(&tel), (None, Some(4)));
    }
}
