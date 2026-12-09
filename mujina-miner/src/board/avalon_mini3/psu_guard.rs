//! PSU error handling: a short error flag is tolerated, a PSU stop is
//! retried a few times a day, and every safety trip leaves a log on `/data`.
//!
//! The PSU controller sets its error register (0x05) for conditions it
//! handles itself, such as a short sag of its input: on 2026-12-08 a unit
//! heating at 700 W tripped on error `0x0001` with nothing else wrong.
//! Canaan's `mm_miner` only logs a change of the error code and switches
//! off when the output voltage and power read 0 for more than 10 polls.
//! Here an error trips when it lasts [`ERROR_TRIP_S`] seconds, or at once
//! when the output has collapsed.

use std::collections::VecDeque;
use std::fs;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

use crate::peripheral::avalon_psu::PsuStatus;

/// Seconds a PSU error may last with the output holding up.
pub const ERROR_TRIP_S: u32 = 10;
/// Seconds after a PSU error trip before mujina restarts to try again.
pub const RETRY_AFTER_S: u64 = 300;
/// Restarts after PSU error trips allowed within [`RETRY_WINDOW_S`].
pub const RETRIES: usize = 3;
pub const RETRY_WINDOW_S: u64 = 24 * 3600;
/// PSU readings kept for the trip report, one a second.
pub const HISTORY: usize = 15;
/// Trip logs kept on `/data`.
const TRIP_LOGS_KEPT: usize = 5;
/// Bytes of the daemon log saved with a trip.
const TRIP_LOG_BYTES: u64 = 256 * 1024;

/// True when the output has collapsed: on, but below 80 % of its command.
pub fn output_collapsed(st: &PsuStatus) -> bool {
    st.on && (st.vout_cv as u32) * 5 < (st.vout_cmd_cv as u32) * 4
}

/// What [`ErrorGate::update`] saw.
#[derive(Debug, PartialEq, Eq)]
pub enum ErrorEvent {
    None,
    /// An error appeared or changed; the output still holds.
    Raised(u16),
    /// The error went away after this many seconds.
    Cleared(u32),
    /// Trip: the error lasted too long or the output collapsed.
    Trip(String),
}

/// Debounces the PSU error register; [`update`](Self::update) once a second.
#[derive(Debug, Default)]
pub struct ErrorGate {
    code: u16,
    seconds: u32,
}

impl ErrorGate {
    pub fn update(&mut self, st: &PsuStatus) -> ErrorEvent {
        if !st.on || st.error == 0 {
            let s = self.seconds;
            *self = Self::default();
            return if s > 0 {
                ErrorEvent::Cleared(s)
            } else {
                ErrorEvent::None
            };
        }
        let changed = st.error != self.code;
        self.code = st.error;
        self.seconds += 1;
        if output_collapsed(st) {
            ErrorEvent::Trip(format!(
                "PSU error code {:#06x} with the output down ({:.2} V of {:.2} V)",
                st.error,
                st.vout_cv as f32 / 100.0,
                st.vout_cmd_cv as f32 / 100.0
            ))
        } else if self.seconds >= ERROR_TRIP_S {
            ErrorEvent::Trip(format!(
                "PSU error code {:#06x} for {} s",
                st.error, self.seconds
            ))
        } else if changed {
            ErrorEvent::Raised(st.error)
        } else {
            ErrorEvent::None
        }
    }
}

/// One line for the log.
pub fn describe(st: &PsuStatus) -> String {
    format!(
        "on={} err={:#06x} in={:.2}V out={:.2}V cmd={:.2}V {}A {}W",
        st.on as u8,
        st.error,
        st.vin_cv as f32 / 100.0,
        st.vout_cv as f32 / 100.0,
        st.vout_cmd_cv as f32 / 100.0,
        st.iout_a,
        st.pout_w
    )
}

/// The last [`HISTORY`] PSU readings, oldest first.
#[derive(Debug, Default)]
pub struct History(VecDeque<PsuStatus>);

impl History {
    pub fn push(&mut self, st: PsuStatus) {
        if self.0.len() == HISTORY {
            self.0.pop_front();
        }
        self.0.push_back(st);
    }

    pub fn lines(&self) -> Vec<String> {
        let n = self.0.len();
        self.0
            .iter()
            .enumerate()
            .map(|(i, st)| format!("t-{}s {}", n - 1 - i, describe(st)))
            .collect()
    }
}

/// Restarts after PSU error trips, as UNIX times in a file on `/data`.
pub struct Retries {
    path: PathBuf,
}

impl Retries {
    pub fn new(dir: &Path) -> Self {
        Self {
            path: dir.join("psu-retries"),
        }
    }

    fn load(&self) -> Vec<u64> {
        fs::read_to_string(&self.path)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect()
    }

    /// Retries used in the window ending at `now`.
    pub fn used(&self, now: u64) -> usize {
        used_in_window(&self.load(), now)
    }

    /// Record a retry at `now`; returns how many the window now holds.
    pub fn record(&self, now: u64) -> std::io::Result<usize> {
        let mut times: Vec<u64> = self
            .load()
            .into_iter()
            .filter(|&t| in_window(t, now))
            .collect();
        times.push(now);
        let text: String = times.iter().map(|t| format!("{t}\n")).collect();
        let tmp = self.path.with_extension("tmp");
        fs::write(&tmp, text)?;
        fs::rename(&tmp, &self.path)?;
        Ok(times.len())
    }
}

/// A time counts while it is within the window, or later than `now` (the
/// clock went back, as before NTP has set it): unknown counts as used.
fn in_window(t: u64, now: u64) -> bool {
    t + RETRY_WINDOW_S > now
}

fn used_in_window(times: &[u64], now: u64) -> usize {
    times.iter().filter(|&&t| in_window(t, now)).count()
}

/// UTC time as `YYYYMMDD-HHMMSS`, for file names.
pub fn stamp(unix: u64) -> String {
    let t = time::OffsetDateTime::from_unix_timestamp(unix as i64)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        t.year(),
        t.month() as u8,
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    )
}

/// Copy the end of the daemon log to `dir/trip-<stamp>.log`, keeping the
/// newest [`TRIP_LOGS_KEPT`]. The log lives on tmpfs and is lost at reboot.
pub fn save_trip_log(log: &Path, dir: &Path, unix: u64) -> std::io::Result<PathBuf> {
    let mut f = fs::File::open(log)?;
    let len = f.metadata()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(TRIP_LOG_BYTES)))?;
    let mut tail = Vec::new();
    f.read_to_end(&mut tail)?;
    fs::create_dir_all(dir)?;
    let out = dir.join(format!("trip-{}.log", stamp(unix)));
    fs::write(&out, &tail)?;
    let mut old: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("trip-") && n.ends_with(".log"))
        })
        .collect();
    old.sort();
    let excess = old.len().saturating_sub(TRIP_LOGS_KEPT);
    for p in &old[..excess] {
        let _ = fs::remove_file(p);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(error: u16, vout_cv: u16) -> PsuStatus {
        PsuStatus {
            on: true,
            error,
            vin_cv: 1211,
            vout_cv,
            iout_a: 33,
            pout_w: 700,
            vout_cmd_cv: 2150,
        }
    }

    #[test]
    fn brief_error_is_tolerated() {
        let mut g = ErrorGate::default();
        assert_eq!(g.update(&st(0, 2150)), ErrorEvent::None);
        assert_eq!(g.update(&st(1, 2150)), ErrorEvent::Raised(1));
        for _ in 0..3 {
            assert_eq!(g.update(&st(1, 2149)), ErrorEvent::None);
        }
        assert_eq!(g.update(&st(0, 2150)), ErrorEvent::Cleared(4));
        assert_eq!(g.update(&st(0, 2150)), ErrorEvent::None);
    }

    #[test]
    fn lasting_error_trips() {
        let mut g = ErrorGate::default();
        for i in 1..ERROR_TRIP_S {
            assert!(
                !matches!(g.update(&st(1, 2150)), ErrorEvent::Trip(_)),
                "{i}"
            );
        }
        assert!(matches!(g.update(&st(1, 2150)), ErrorEvent::Trip(_)));
    }

    #[test]
    fn changed_code_is_logged_and_keeps_counting() {
        let mut g = ErrorGate::default();
        assert_eq!(g.update(&st(1, 2150)), ErrorEvent::Raised(1));
        assert_eq!(g.update(&st(3, 2150)), ErrorEvent::Raised(3));
        for _ in 2..ERROR_TRIP_S - 1 {
            g.update(&st(3, 2150));
        }
        assert!(matches!(g.update(&st(3, 2150)), ErrorEvent::Trip(_)));
    }

    #[test]
    fn collapsed_output_trips_at_once() {
        let mut g = ErrorGate::default();
        assert!(matches!(g.update(&st(1, 1500)), ErrorEvent::Trip(_)));
        // Without an error a low output is the chain's business (ramping).
        let mut g = ErrorGate::default();
        assert_eq!(g.update(&st(0, 1500)), ErrorEvent::None);
    }

    #[test]
    fn psu_off_resets() {
        let mut g = ErrorGate::default();
        g.update(&st(1, 2150));
        let off = PsuStatus {
            on: false,
            error: 1,
            ..st(1, 0)
        };
        assert_eq!(g.update(&off), ErrorEvent::Cleared(1));
    }

    #[test]
    fn collapse_threshold() {
        assert!(!output_collapsed(&st(0, 1720)));
        assert!(output_collapsed(&st(0, 1719)));
        assert!(!output_collapsed(&PsuStatus::default()));
    }

    #[test]
    fn retry_window() {
        let now = 1_000_000;
        let times = [
            now - RETRY_WINDOW_S,
            now - RETRY_WINDOW_S + 1,
            now - 10,
            now + 50,
        ];
        // The first is just outside; the one in the future counts.
        assert_eq!(used_in_window(&times, now), 3);
    }

    #[test]
    fn retries_persist() {
        let dir = std::env::temp_dir().join(format!("mini3-retries-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let r = Retries::new(&dir);
        assert_eq!(r.used(5_000_000), 0);
        assert_eq!(r.record(5_000_000).unwrap(), 1);
        assert_eq!(r.record(5_000_100).unwrap(), 2);
        assert_eq!(r.used(5_000_200), 2);
        assert_eq!(r.used(5_000_000 + RETRY_WINDOW_S + 50), 1);
        // Recording drops the expired ones.
        assert_eq!(r.record(5_000_100 + RETRY_WINDOW_S).unwrap(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn trip_logs_rotate() {
        let dir = std::env::temp_dir().join(format!("mini3-trips-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("minerd.log");
        fs::write(&log, "line\n".repeat(10)).unwrap();
        let out_dir = dir.join("trips");
        for i in 0..7 {
            save_trip_log(&log, &out_dir, 1_765_000_000 + i).unwrap();
        }
        let mut names: Vec<String> = fs::read_dir(&out_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names.len(), TRIP_LOGS_KEPT);
        assert_eq!(names[0], format!("trip-{}.log", stamp(1_765_000_002)));
        assert_eq!(
            fs::read_to_string(out_dir.join(&names[0])).unwrap(),
            "line\n".repeat(10)
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stamp_format() {
        assert_eq!(stamp(1_765_164_506), "20251208-032826");
    }
}
