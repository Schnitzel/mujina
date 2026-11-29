//! Intake air temperature.
//!
//! A 100 kΩ (B 3950) NTC to ground with a 10 kΩ pull-up to 1.8 V on the K230
//! ADC channel 0 (12 bit), converted as the stock firmware's `calc_temp`.

use std::io;

pub const ADC_RAW: &str = "/sys/bus/iio/devices/iio:device0/in_voltage0_raw";

/// Temperature for a raw ADC count, `None` when the sensor reads open.
pub fn celsius(raw: u32) -> Option<f32> {
    if raw >= 4094 || raw == 0 {
        return None;
    }
    let v = raw as f64 * 1.8 / 4096.0;
    let r = 10_000.0 * v / (1.8 - v);
    let t = 1.0 / ((r / 100_000.0).ln() / 3950.0 + 1.0 / 298.15) - 273.15;
    (-40.0..=125.0).contains(&t).then_some(t as f32)
}

pub fn read() -> io::Result<Option<f32>> {
    let raw: u32 = std::fs::read_to_string(ADC_RAW)?
        .trim()
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad ADC value"))?;
    Ok(celsius(raw))
}

#[cfg(test)]
mod tests {
    use super::celsius;

    #[test]
    fn converts_like_stock() {
        // 25 C: R = 100k -> V = 1.8 * 100k / 110k = 1.636 V -> raw 3723.
        let t = celsius(3723).unwrap();
        assert!((t - 25.0).abs() < 0.2, "{t}");
        assert!(celsius(3500).unwrap() > 25.0); // lower voltage, warmer
        assert_eq!(celsius(4095), None);
    }
}
