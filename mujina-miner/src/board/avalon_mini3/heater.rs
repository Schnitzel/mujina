//! Heater mode: hold the intake (room) air at a target temperature.
//!
//! Full power more than 0.5 C below the target; between target − 0.5 and
//! target + 0.5 the frequency scales down linearly to the minimum; above
//! target + 0.5 the chain stops (PSU off, quiet) and restarts below target −
//! 0.3. Minimum run and stop times keep it from cycling.
//!
//! The rail voltage follows the frequency ([`rail_cv_for`]): full power runs
//! at the highest tested point, and turned down it drops to the lowest
//! voltage that still carries the frequency, which is also the most
//! efficient.

/// Seconds the chain stays on after starting before it may stop.
pub const MIN_ON_S: f64 = 300.0;
/// Seconds the chain stays off after stopping before it may start.
pub const MIN_OFF_S: f64 = 180.0;
const BAND: f32 = 0.5;
const RESTART_BELOW: f32 = 0.3;

/// Highest heater frequency: the top of the tested range (21.5 V).
pub const MAX_MHZ: u32 = 450;

/// Frequency ceiling of each tested rail voltage (10 mV): above it the hash
/// rate stops rising while power still climbs (voltage sweep,
/// docs/PERFORMANCE.md).
const RAIL: [(u32, u16); 5] = [
    (250, 1950),
    (300, 2000),
    (350, 2050),
    (400, 2100),
    (450, 2150),
];

/// Lowest tested rail voltage that carries `mhz`.
pub fn rail_cv_for(mhz: u32) -> u16 {
    RAIL.iter()
        .find(|(f, _)| mhz <= *f)
        .map_or(RAIL[RAIL.len() - 1].1, |r| r.1)
}

/// Highest frequency a rail at `cv` carries; 0 below the lowest tested rail.
pub fn ceiling_mhz(cv: u16) -> u32 {
    RAIL.iter().rev().find(|(_, v)| *v <= cv).map_or(0, |r| r.0)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Demand {
    pub run: bool,
    pub frequency_mhz: u32,
    /// Heating output, 0..1 (0 when stopped).
    pub output: f32,
}

#[derive(Debug, Clone)]
pub struct Thermostat {
    running: bool,
    since_s: f64,
}

impl Default for Thermostat {
    fn default() -> Self {
        Self {
            running: false,
            since_s: f64::NEG_INFINITY,
        }
    }
}

impl Thermostat {
    /// Decide for room temperature `room` at time `now_s` (monotonic seconds).
    /// No reading means no heating.
    pub fn update(
        &mut self,
        now_s: f64,
        room: Option<f32>,
        target: f32,
        min_mhz: u32,
        max_mhz: u32,
    ) -> Demand {
        let max_mhz = max_mhz.max(min_mhz);
        let stop = Demand {
            run: false,
            frequency_mhz: min_mhz,
            output: 0.0,
        };
        let Some(room) = room else {
            if self.running {
                self.running = false;
                self.since_s = now_s;
            }
            return stop;
        };
        let held_for = now_s - self.since_s;
        if self.running {
            if room > target + BAND && held_for >= MIN_ON_S {
                self.running = false;
                self.since_s = now_s;
                return stop;
            }
        } else if room < target - RESTART_BELOW && held_for >= MIN_OFF_S {
            self.running = true;
            self.since_s = now_s;
        } else {
            return stop;
        }
        let output = ((target + BAND - room) / (2.0 * BAND)).clamp(0.0, 1.0);
        let f = min_mhz as f32 + output * (max_mhz - min_mhz) as f32;
        Demand {
            run: true,
            frequency_mhz: ((f / 10.0).round() * 10.0) as u32,
            output,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heats_holds_and_stops_with_hysteresis() {
        let mut t = Thermostat::default();
        // Cold room: full power at once.
        let d = t.update(0.0, Some(18.0), 21.0, 150, 300);
        assert_eq!((d.run, d.frequency_mhz), (true, 300));
        // At the target: half way between min and max.
        let d = t.update(60.0, Some(21.0), 21.0, 150, 300);
        assert_eq!((d.run, d.frequency_mhz), (true, 230));
        // Too warm, but the minimum run time has not passed.
        assert!(t.update(120.0, Some(22.0), 21.0, 150, 300).run);
        // Too warm after the minimum run time: stop.
        assert!(!t.update(400.0, Some(22.0), 21.0, 150, 300).run);
        // Cooled, but within the minimum stop time.
        assert!(!t.update(500.0, Some(20.0), 21.0, 150, 300).run);
        // Inside the restart band: stay stopped.
        assert!(!t.update(700.0, Some(20.9), 21.0, 150, 300).run);
        // Below target - 0.3 after the stop time: run.
        assert!(t.update(700.0, Some(20.5), 21.0, 150, 300).run);
        // Sensor lost: stop.
        assert!(!t.update(800.0, None, 21.0, 150, 300).run);
    }

    #[test]
    fn rail_follows_frequency() {
        assert_eq!(rail_cv_for(150), 1950);
        assert_eq!(rail_cv_for(250), 1950);
        assert_eq!(rail_cv_for(260), 2000);
        assert_eq!(rail_cv_for(400), 2100);
        assert_eq!(rail_cv_for(450), 2150);
        assert_eq!(rail_cv_for(500), 2150);
        assert_eq!(ceiling_mhz(2150), 450);
        assert_eq!(ceiling_mhz(2098 + 15), 400);
        assert_eq!(ceiling_mhz(1960), 250);
        assert_eq!(ceiling_mhz(1200), 0);
        for (f, cv) in RAIL {
            assert_eq!(ceiling_mhz(rail_cv_for(f)), f);
            assert_eq!(rail_cv_for(f), cv);
        }
    }
}
