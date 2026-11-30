//! API data transfer objects.
//!
//! These types define the API contract shared between the server and
//! clients (CLI, TUI). See `docs/api.md` (at the repository root)
//! for the full API contract documentation, including conventions
//! for null values and units.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::types::Temperature;

/// Full miner telemetry snapshot.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct MinerTelemetry {
    pub uptime_secs: u64,
    /// Aggregate hashrate in hashes per second.
    pub hashrate: u64,
    pub shares_submitted: u64,
    pub paused: bool,
    pub boards: Vec<BoardTelemetry>,
    pub sources: Vec<SourceTelemetry>,
}

/// Board telemetry snapshot.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct BoardTelemetry {
    /// URL-friendly identifier (e.g. "bitaxe-e2f56f9b").
    pub name: String,
    pub model: String,
    pub serial: Option<String>,
    pub fans: Vec<Fan>,
    pub temperatures: Vec<TemperatureSensor>,
    pub powers: Vec<PowerMeasurement>,
    pub threads: Vec<ThreadTelemetry>,
    /// What the board is doing, for boards that report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<BoardStatus>,
}

/// What a board is doing and why.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct BoardStatus {
    /// `starting`, `running`, `idle` (stopped by the board, e.g. a heater
    /// that is warm enough), `paused` (on the device) or `fault`.
    pub state: String,
    /// Operating mode, e.g. `mining` or `heater`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Why the board stopped, when `state` is `fault`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault: Option<String>,
    /// Chip frequency now, MHz.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frequency_mhz: Option<u32>,
    /// Chip frequency the board is moving to, MHz.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_frequency_mhz: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heater: Option<HeaterStatus>,
}

/// Thermostat state of a board in heater mode.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct HeaterStatus {
    /// Room temperature the heater holds, C.
    pub target_c: f32,
    /// Heating output, 0 to 1.
    pub output: f32,
}

/// Fan status.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
pub struct Fan {
    pub name: String,
    /// Measured RPM, or null if the tachometer read failed.
    pub rpm: Option<u32>,
    /// Measured duty cycle, or null if the read failed.
    pub percent: Option<u8>,
    /// Target duty cycle, or null if the fan is in automatic mode.
    pub target_percent: Option<u8>,
}

/// Temperature sensor reading.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
pub struct TemperatureSensor {
    pub name: String,
    #[serde(rename = "temperature_c")]
    #[schema(value_type = Option<f32>)]
    pub temperature: Option<Temperature>,
}

/// Voltage, current, and power from a single measurement point.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
pub struct PowerMeasurement {
    pub name: String,
    pub voltage_v: Option<f32>,
    pub current_a: Option<f32>,
    pub power_w: Option<f32>,
}

/// Per-thread telemetry.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
pub struct ThreadTelemetry {
    pub name: String,
    /// Hashrate in hashes per second.
    pub hashrate: u64,
    pub is_active: bool,
    /// Nonces that failed the chip target. Cumulative since the daemon
    /// started; left out when the board does not report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware_errors: Option<u64>,
    /// Read errors on the link to the chips. Cumulative since the daemon
    /// started; may lag the other counters (the A3197S thread refreshes
    /// it every 5 s while the chain runs and when it shuts down). Left
    /// out when the board does not report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_errors: Option<u64>,
    /// Nonces for work the thread no longer holds. New jobs discard old
    /// work, so this rises in normal operation and is not purely an
    /// error count. Cumulative since the daemon started; left out when
    /// the board does not report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_nonces: Option<u64>,
    /// Chips that answered a recent per-chip read (the board's own check;
    /// how recent is board-specific). Left out when unknown, e.g. while
    /// the chain is stopped or has only just started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_chips: Option<u16>,
    /// Total chips expected on this chain; the Avalon Mini 3 reports the
    /// chips found when the chain was last brought up, kept while it is
    /// stopped. Left out before the first bring-up and by boards that
    /// don't report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_chips: Option<u16>,
}

/// Writable fields for `PATCH /api/v0/miner`.
///
/// All fields are optional; only those present in the request body are
/// applied. Read-only fields like `uptime_secs` and `hashrate` are not
/// included and cannot be set.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct MinerPatchRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paused: Option<bool>,
}

/// Persisted pool and board settings, applied when the daemon restarts.
///
/// Available when the daemon runs with a settings file
/// (`MUJINA_SETTINGS_FILE`), as on miner firmware.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct Settings {
    pub pool: PoolSettings,
    /// Board type the board settings apply to (`MUJINA_BOARD`), if any.
    pub board_type: Option<String>,
    /// Board settings by name (e.g. `frequency_mhz`), with their allowed range.
    pub board: Vec<BoardSetting>,
    /// Set in a PUT reply when the daemon restarts to apply the change.
    #[serde(default)]
    pub restarting: bool,
}

/// Pool settings. The password is never returned.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct PoolSettings {
    pub url: String,
    pub user: String,
    pub password_set: bool,
}

/// One board setting and its allowed values.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
pub struct BoardSetting {
    pub name: String,
    /// Current value; for a choice, the index into `choices`.
    pub value: Option<f64>,
    pub min: f64,
    pub max: f64,
    pub step: f64,
    /// Applied while running; otherwise saving restarts the daemon.
    pub live: bool,
    /// Named values, when the setting is a choice.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
}

/// Request body for `PUT /api/v0/settings`. Absent fields are unchanged.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct SettingsUpdate {
    #[serde(default)]
    pub pool_url: Option<String>,
    #[serde(default)]
    pub pool_user: Option<String>,
    #[serde(default)]
    pub pool_password: Option<String>,
    /// Board settings by name.
    #[serde(default)]
    pub board: std::collections::BTreeMap<String, f64>,
}

/// Request body for setting a fan's target duty cycle.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
pub struct SetFanTargetRequest {
    /// Target duty cycle percentage (0--100), or null for automatic control.
    pub target_percent: Option<u8>,
}

/// Job source telemetry.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct SourceTelemetry {
    pub name: String,
    /// Connection URL (e.g. "stratum+tcp://pool:3333"), if applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Current share difficulty set by the source.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_opt_f64_as_integer_when_whole"
    )]
    pub difficulty: Option<f64>,
}

/// Serialize an `Option<f64>` so that whole numbers appear without a
/// fractional part (e.g. `2328` instead of `2328.0`).
fn serialize_opt_f64_as_integer_when_whole<S: serde::Serializer>(
    value: &Option<f64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        None => serializer.serialize_none(),
        Some(v) if v.fract() == 0.0 && v.is_finite() => serializer.serialize_i64(*v as i64),
        Some(v) => serializer.serialize_f64(*v),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_difficulty_serializes_as_integer() {
        let source = SourceTelemetry {
            difficulty: Some(2048.0),
            ..Default::default()
        };
        let json: serde_json::Value = serde_json::to_value(&source).unwrap();
        assert!(
            json["difficulty"].is_u64(),
            "expected integer, got {}",
            json["difficulty"]
        );
    }

    #[test]
    fn fractional_difficulty_serializes_as_float() {
        let source = SourceTelemetry {
            difficulty: Some(2048.5),
            ..Default::default()
        };
        let json: serde_json::Value = serde_json::to_value(&source).unwrap();
        assert!(
            json["difficulty"].is_f64(),
            "expected float, got {}",
            json["difficulty"]
        );
    }

    fn thread_telemetry() -> ThreadTelemetry {
        ThreadTelemetry {
            name: "chain".into(),
            hashrate: 0,
            is_active: true,
            hardware_errors: None,
            link_errors: None,
            stale_nonces: None,
            active_chips: None,
            expected_chips: None,
        }
    }

    #[test]
    fn thread_telemetry_errors_omitted_when_none() {
        let json = serde_json::to_value(thread_telemetry()).unwrap();
        for key in ["hardware_errors", "link_errors", "stale_nonces"] {
            assert!(json.get(key).is_none(), "{key} present in {json}");
        }
        let back: ThreadTelemetry = serde_json::from_value(json).unwrap();
        assert_eq!(back.hardware_errors, None);
        assert_eq!(back.link_errors, None);
        assert_eq!(back.stale_nonces, None);
    }

    #[test]
    fn thread_telemetry_errors_round_trip() {
        let thread = ThreadTelemetry {
            hardware_errors: Some(1),
            link_errors: Some(2),
            stale_nonces: Some(3),
            ..thread_telemetry()
        };
        let json = serde_json::to_value(&thread).unwrap();
        assert_eq!(json["hardware_errors"], 1);
        assert_eq!(json["link_errors"], 2);
        assert_eq!(json["stale_nonces"], 3);
        let back: ThreadTelemetry = serde_json::from_value(json).unwrap();
        assert_eq!(back.hardware_errors, Some(1));
        assert_eq!(back.link_errors, Some(2));
        assert_eq!(back.stale_nonces, Some(3));
    }

    #[test]
    fn thread_telemetry_coverage_omitted_when_none() {
        let json = serde_json::to_value(thread_telemetry()).unwrap();
        for key in ["active_chips", "expected_chips"] {
            assert!(json.get(key).is_none(), "{key} present in {json}");
        }
        let back: ThreadTelemetry = serde_json::from_value(json).unwrap();
        assert_eq!(back.active_chips, None);
        assert_eq!(back.expected_chips, None);
    }

    #[test]
    fn thread_telemetry_coverage_round_trip() {
        let thread = ThreadTelemetry {
            active_chips: Some(65),
            expected_chips: Some(66),
            ..thread_telemetry()
        };
        let json = serde_json::to_value(&thread).unwrap();
        assert_eq!(json["active_chips"], 65);
        assert_eq!(json["expected_chips"], 66);
        let back: ThreadTelemetry = serde_json::from_value(json).unwrap();
        assert_eq!(back.active_chips, Some(65));
        assert_eq!(back.expected_chips, Some(66));
    }
}
