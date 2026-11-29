//! Built-in boards: hashing hardware wired to the SoC mujina runs on.
//!
//! Some miners' own controllers can run mujina (e.g. the Avalon Mini 3's
//! K230), with the hashboard on a local UART and I2C rather than USB. Such a
//! board is selected with `MUJINA_BOARD=<board type>`; the backplane creates
//! it through the virtual board registry.

/// Identifies a built-in device.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DeviceId(String);

impl DeviceId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }
}

/// A built-in board selected by configuration.
#[derive(Debug, Clone)]
pub struct BuiltinDeviceInfo {
    pub device_id: DeviceId,
    /// Virtual board registry key, e.g. `avalon-mini3`.
    pub board_type: String,
}

/// The board named by `MUJINA_BOARD`, if any.
pub fn from_env() -> Option<BuiltinDeviceInfo> {
    let board_type = std::env::var("MUJINA_BOARD").ok()?.trim().to_string();
    if board_type.is_empty() {
        return None;
    }
    Some(BuiltinDeviceInfo {
        device_id: DeviceId::new(board_type.clone()),
        board_type,
    })
}
