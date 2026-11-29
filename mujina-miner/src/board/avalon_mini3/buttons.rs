//! The two touch pads next to the display (Linux gpio-keys).
//!
//! The stock firmware reads two input devices: `pmu_input` (the K230 PMU's
//! power key, KEY_POWER) and `gpio_keys` (KEY_UP on GPIO30, KEY_RIGHT on
//! GPIO10, KEY_LEFT on GPIO0, which is the BOOT0 button on the controller
//! board). Which key each touch pad is follows the board settings; every
//! press is logged with its code. [`Gestures`] turns presses into clicks,
//! double clicks and 2 s holds.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::tracing::prelude::*;

#[cfg(test)]
pub const KEY_UP: u16 = 103;
pub const KEY_POWER: u16 = 116;
/// BOOT0 on the controller board (not used as a touch pad).
#[cfg(test)]
pub const KEY_LEFT: u16 = 105;
pub const KEY_RIGHT: u16 = 106;

pub const HOLD: Duration = Duration::from_secs(2);
pub const DOUBLE: Duration = Duration::from_millis(400);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    pub code: u16,
    pub pressed: bool,
    pub at: Instant,
}

/// The input devices the touch pads report on, found by name.
pub fn find_devices() -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(dir) = fs::read_dir("/sys/class/input") else {
        return found;
    };
    for e in dir.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.starts_with("event") {
            continue;
        }
        let dev_name = fs::read_to_string(e.path().join("device/name")).unwrap_or_default();
        if matches!(dev_name.trim(), "gpio_keys" | "gpio-keys" | "pmu_input") {
            found.push(PathBuf::from("/dev/input").join(&name));
        }
    }
    found.sort();
    found
}

/// Read key events on an OS thread and forward them.
pub fn spawn_reader(path: PathBuf, tx: mpsc::Sender<KeyEvent>) -> io::Result<()> {
    let mut f = File::open(&path)?;
    std::thread::Builder::new()
        .name("mini3-keys".into())
        .spawn(move || {
            // struct input_event on 64-bit: timeval (16), type u16, code u16, value i32
            let mut buf = [0u8; 24];
            loop {
                if let Err(e) = f.read_exact(&mut buf) {
                    warn!(error = %e, path = %path.display(), "touch pad events stopped");
                    return;
                }
                let kind = u16::from_ne_bytes([buf[16], buf[17]]);
                let code = u16::from_ne_bytes([buf[18], buf[19]]);
                let value = i32::from_ne_bytes([buf[20], buf[21], buf[22], buf[23]]);
                if kind != 1 || value == 2 {
                    continue; // EV_KEY only, no autorepeat
                }
                let ev = KeyEvent {
                    code,
                    pressed: value == 1,
                    at: Instant::now(),
                };
                if tx.blocking_send(ev).is_err() {
                    return;
                }
            }
        })?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gesture {
    Click(u16),
    Double(u16),
    Hold(u16),
}

#[derive(Debug, Default, Clone)]
struct KeyState {
    down_at: Option<Instant>,
    held: bool,
    pending_click: Option<Instant>,
}

/// Click / double click / hold recognition for a set of keys. Keys listed
/// in `double` wait [`DOUBLE`] before reporting a single click.
#[derive(Debug, Clone)]
pub struct Gestures {
    keys: Vec<(u16, KeyState)>,
    double: Vec<u16>,
}

impl Gestures {
    pub fn new(keys: &[u16], double: &[u16]) -> Self {
        Self {
            keys: keys.iter().map(|&k| (k, KeyState::default())).collect(),
            double: double.to_vec(),
        }
    }

    pub fn event(&mut self, ev: KeyEvent) -> Option<Gesture> {
        let double = self.double.contains(&ev.code);
        let (_, k) = self.keys.iter_mut().find(|(c, _)| *c == ev.code)?;
        if ev.pressed {
            k.down_at = Some(ev.at);
            k.held = false;
            return None;
        }
        let down = k.down_at.take()?;
        if k.held || ev.at.duration_since(down) >= HOLD {
            k.held = false;
            return None; // already reported as a hold
        }
        if !double {
            return Some(Gesture::Click(ev.code));
        }
        if k.pending_click.take().is_some() {
            return Some(Gesture::Double(ev.code));
        }
        k.pending_click = Some(ev.at);
        None
    }

    /// Report holds and expired single clicks; call every few tens of ms.
    pub fn tick(&mut self, now: Instant) -> Option<Gesture> {
        for (code, k) in &mut self.keys {
            if let Some(down) = k.down_at
                && !k.held
                && now.duration_since(down) >= HOLD
            {
                k.held = true;
                k.pending_click = None;
                return Some(Gesture::Hold(*code));
            }
            if let Some(t) = k.pending_click
                && now.duration_since(t) >= DOUBLE
            {
                k.pending_click = None;
                return Some(Gesture::Click(*code));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(code: u16, pressed: bool, t0: Instant, ms: u64) -> KeyEvent {
        KeyEvent {
            code,
            pressed,
            at: t0 + Duration::from_millis(ms),
        }
    }

    #[test]
    fn click_double_and_hold() {
        let t0 = Instant::now();
        let ms = |m| t0 + Duration::from_millis(m);
        let mut g = Gestures::new(&[KEY_UP, KEY_RIGHT], &[KEY_RIGHT]);

        // KEY_UP has no double click: immediate click.
        assert_eq!(g.event(ev(KEY_UP, true, t0, 0)), None);
        assert_eq!(
            g.event(ev(KEY_UP, false, t0, 100)),
            Some(Gesture::Click(KEY_UP))
        );

        // KEY_RIGHT single click is reported after the double window.
        g.event(ev(KEY_RIGHT, true, t0, 1000));
        assert_eq!(g.event(ev(KEY_RIGHT, false, t0, 1100)), None);
        assert_eq!(g.tick(ms(1300)), None);
        assert_eq!(g.tick(ms(1600)), Some(Gesture::Click(KEY_RIGHT)));

        // Double click.
        g.event(ev(KEY_RIGHT, true, t0, 3000));
        g.event(ev(KEY_RIGHT, false, t0, 3080));
        g.event(ev(KEY_RIGHT, true, t0, 3200));
        assert_eq!(
            g.event(ev(KEY_RIGHT, false, t0, 3280)),
            Some(Gesture::Double(KEY_RIGHT))
        );
        assert_eq!(g.tick(ms(4000)), None);

        // Hold: reported while held, release reports nothing.
        g.event(ev(KEY_UP, true, t0, 5000));
        assert_eq!(g.tick(ms(6000)), None);
        assert_eq!(g.tick(ms(7000)), Some(Gesture::Hold(KEY_UP)));
        assert_eq!(g.event(ev(KEY_UP, false, t0, 7500)), None);
        // BOOT0 is not handled.
        assert_eq!(g.event(ev(KEY_LEFT, false, t0, 8000)), None);
    }
}
