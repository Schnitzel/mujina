//! Persistent settings file for appliance-style deployments.
//!
//! mujina is configured through environment variables. Where it runs as the
//! firmware of a miner, a supervisor loads them from a file (shell `KEY=value`
//! lines) before starting the daemon. `MUJINA_SETTINGS_FILE` names that file;
//! the API can then read and change pool and board settings, which take
//! effect when the daemon restarts.
//!
//! Values are written single-quoted, so a shell `. file` (with `set -a`)
//! reads them back verbatim.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Environment variable naming the settings file.
pub const SETTINGS_FILE_ENV: &str = "MUJINA_SETTINGS_FILE";

pub const POOL_URL: &str = "MUJINA_POOL_URL";
pub const POOL_USER: &str = "MUJINA_POOL_USER";
pub const POOL_PASS: &str = "MUJINA_POOL_PASS";

/// The settings file, if one is configured.
pub fn configured() -> Option<PathBuf> {
    std::env::var_os(SETTINGS_FILE_ENV).map(PathBuf::from)
}

/// One board setting: its API name, settings-file variable and allowed values.
#[derive(Debug, Clone, Copy)]
pub struct BoardKey {
    pub name: &'static str,
    pub var: &'static str,
    pub min: f64,
    pub max: f64,
    pub step: f64,
    /// Applied while running (the board re-reads the file); otherwise the
    /// daemon restarts to apply it.
    pub live: bool,
    /// Named values; the API uses the index, the file the name.
    pub choices: &'static [&'static str],
}

impl BoardKey {
    const fn num(
        name: &'static str,
        var: &'static str,
        min: f64,
        max: f64,
        step: f64,
        live: bool,
    ) -> Self {
        Self {
            name,
            var,
            min,
            max,
            step,
            live,
            choices: &[],
        }
    }

    /// Value of a settings-file string (a choice's index for choices).
    pub fn parse(&self, raw: &str) -> Option<f64> {
        if self.choices.is_empty() {
            raw.trim().parse().ok()
        } else {
            self.choices
                .iter()
                .position(|c| *c == raw.trim())
                .map(|i| i as f64)
        }
    }

    /// Settings-file string for a value.
    pub fn format(&self, v: f64) -> String {
        match self.choices.get(v as usize) {
            Some(c) if !self.choices.is_empty() => (*c).to_string(),
            _ if v.fract() == 0.0 => format!("{}", v as i64),
            _ => format!("{v}"),
        }
    }

    pub fn valid(&self, v: f64) -> bool {
        let steps = (v - self.min) / self.step;
        (self.min..=self.max).contains(&v) && (steps - steps.round()).abs() < 1e-6
    }
}

const MINI3_KEYS: &[BoardKey] = &[
    BoardKey {
        name: "mode",
        var: "MUJINA_MINI3_MODE",
        min: 0.0,
        max: 1.0,
        step: 1.0,
        live: true,
        choices: &["mining", "heater"],
    },
    BoardKey::num(
        "frequency_mhz",
        "MUJINA_MINI3_FREQ",
        100.0,
        500.0,
        10.0,
        true,
    ),
    BoardKey::num(
        "heater_target_c",
        "MUJINA_MINI3_HEATER_TARGET",
        5.0,
        30.0,
        0.5,
        true,
    ),
    BoardKey::num(
        "heater_max_frequency_mhz",
        "MUJINA_MINI3_HEATER_MAX_FREQ",
        150.0,
        450.0,
        10.0,
        true,
    ),
    BoardKey::num(
        "heater_min_frequency_mhz",
        "MUJINA_MINI3_HEATER_MIN_FREQ",
        100.0,
        400.0,
        10.0,
        true,
    ),
    BoardKey::num(
        "display_brightness_pct",
        "MUJINA_MINI3_BRIGHTNESS",
        0.0,
        100.0,
        5.0,
        true,
    ),
    BoardKey::num(
        "display_page_seconds",
        "MUJINA_MINI3_PAGE_SECONDS",
        0.0,
        60.0,
        1.0,
        true,
    ),
    BoardKey::num(
        "voltage_cv",
        "MUJINA_MINI3_VOLTAGE",
        1950.0,
        2150.0,
        10.0,
        false,
    ),
];

/// Board settings exposed for a board type.
pub fn board_keys(board: &str) -> &'static [BoardKey] {
    match board {
        "avalon-mini3" => MINI3_KEYS,
        _ => &[],
    }
}

/// `KEY=value` pairs in file order, plus the comment lines at the top.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SettingsFile {
    pub header: Vec<String>,
    pub values: BTreeMap<String, String>,
}

fn unquote(v: &str) -> String {
    // Single-quoted words, with '\'' for a literal quote; or a bare word.
    let mut out = String::new();
    let mut rest = v.trim();
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix('\'') {
            let end = r.find('\'').unwrap_or(r.len());
            out.push_str(&r[..end]);
            rest = r.get(end + 1..).unwrap_or("");
        } else if let Some(r) = rest.strip_prefix("\\'") {
            out.push('\'');
            rest = r;
        } else {
            let end = rest.find(['\'', '\\']).unwrap_or(rest.len());
            out.push_str(&rest[..end]);
            rest = &rest[end..];
            if rest.starts_with('\\') && !rest.starts_with("\\'") {
                out.push('\\');
                rest = &rest[1..];
            }
        }
    }
    out
}

fn quote(v: &str) -> String {
    format!("'{}'", v.replace('\'', "'\\''"))
}

impl SettingsFile {
    pub fn parse(text: &str) -> Self {
        let mut s = Self::default();
        for line in text.lines() {
            let t = line.trim();
            if t.starts_with('#') && s.values.is_empty() {
                s.header.push(line.to_string());
            } else if let Some((k, v)) = t.split_once('=')
                && !k.is_empty()
                && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                s.values.insert(k.to_string(), unquote(v));
            }
        }
        s
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        for h in &self.header {
            out.push_str(h);
            out.push('\n');
        }
        for (k, v) in &self.values {
            out.push_str(&format!("{k}={}\n", quote(v)));
        }
        out
    }

    pub fn load(path: &Path) -> io::Result<Self> {
        match fs::read_to_string(path) {
            Ok(t) => Ok(Self::parse(&t)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    /// Write atomically: temporary file, fsync, rename.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let tmp = path.with_extension("tmp");
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(self.render().as_bytes())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, path)?;
        if let Some(dir) = path.parent()
            && let Ok(d) = fs::File::open(dir)
        {
            let _ = d.sync_all();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_quoting() {
        let mut s = SettingsFile::default();
        s.header.push("# settings".into());
        s.values.insert(POOL_PASS.into(), "it's a $secret".into());
        s.values
            .insert(POOL_URL.into(), "stratum+tcp://pool.example:3333".into());
        let text = s.render();
        assert!(text.contains("MUJINA_POOL_PASS='it'\\''s a $secret'"));
        assert_eq!(SettingsFile::parse(&text), s);
    }

    #[test]
    fn board_keys_parse_and_validate() {
        let keys = board_keys("avalon-mini3");
        let mode = keys.iter().find(|k| k.name == "mode").unwrap();
        assert_eq!(mode.parse("heater"), Some(1.0));
        assert_eq!(mode.format(0.0), "mining");
        let target = keys.iter().find(|k| k.name == "heater_target_c").unwrap();
        assert!(target.valid(21.5) && !target.valid(21.3) && !target.valid(31.0));
        assert_eq!(target.format(21.5), "21.5");
        assert_eq!(target.format(21.0), "21");
    }

    #[test]
    fn reads_start_sh_output() {
        let t = "# avalon-mini-mujina settings\nMUJINA_POOL_USER='npub1x.worker'\nMUJINA_MINI3_FREQ=300\n";
        let s = SettingsFile::parse(t);
        assert_eq!(s.values["MUJINA_POOL_USER"], "npub1x.worker");
        assert_eq!(s.values["MUJINA_MINI3_FREQ"], "300");
        assert_eq!(s.header.len(), 1);
    }
}
