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

/// Board settings exposed for a board type: (API name, variable, min, max).
pub fn board_keys(board: &str) -> &'static [(&'static str, &'static str, f64, f64)] {
    match board {
        "avalon-mini3" => &[
            ("frequency_mhz", "MUJINA_MINI3_FREQ", 100.0, 500.0),
            ("voltage_cv", "MUJINA_MINI3_VOLTAGE", 1950.0, 2150.0),
        ],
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
    fn reads_start_sh_output() {
        let t = "# avalon-mini-mujina settings\nMUJINA_POOL_USER='npub1x.worker'\nMUJINA_MINI3_FREQ=300\n";
        let s = SettingsFile::parse(t);
        assert_eq!(s.values["MUJINA_POOL_USER"], "npub1x.worker");
        assert_eq!(s.values["MUJINA_MINI3_FREQ"], "300");
        assert_eq!(s.header.len(), 1);
    }
}
