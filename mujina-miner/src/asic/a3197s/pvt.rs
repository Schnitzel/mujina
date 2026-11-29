//! A3197S on-die PVT sensor decoding (`a3197s_pvt.c`, Canaan SDK, MIT).

/// Chip temperature from a 12-bit PVT code, or `None` outside -50..200 C.
pub fn decode_temp(code: u16) -> Option<f64> {
    const A: [f64; 5] = [2.28746e-10, -2.84236e-06, 1.31753e-02, -26.70380, 19725.61];
    let c = code as f64;
    let t = (((A[0] * c + A[1]) * c + A[2]) * c + A[3]) * c + A[4];
    (-50.0..=200.0).contains(&t).then_some(t)
}

/// Core voltage, mV, from a 12-bit PVT code.
pub fn decode_volt(code: u16) -> u16 {
    let mv = (code as f64 * 1000.0 + 19144.2) / 3434.4847;
    if mv < 14.0 { 0 } else { (mv + 0.5) as u16 }
}

#[cfg(test)]
mod tests {
    #[test]
    fn decodes_known_code() {
        assert!((super::decode_temp(0xcb1).unwrap() - 49.568).abs() < 0.001);
        assert_eq!(super::decode_temp(0x7d0), None);
    }
}
