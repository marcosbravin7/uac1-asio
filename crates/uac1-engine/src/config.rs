//! Persistent configuration for `uac1-asio`.
//!
//! Settings are stored in `%APPDATA%\uac1-asio\config.json` and written
//! atomically via a sibling temporary file + rename.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::Result;

/// Supported sample rates for UAC1 devices such as the Behringer UM2.
pub const SUPPORTED_SAMPLE_RATES: [u32; 2] = [44_100, 48_000];

/// Minimum allowed hardware period multiplier.
pub const MIN_BUFFER_MULTIPLIER: u32 = 1;

/// Maximum allowed hardware period multiplier.
pub const MAX_BUFFER_MULTIPLIER: u32 = 4;

/// Audio backend mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EngineMode {
    /// WASAPI Exclusive event-driven low-latency mode (3 ms on UM2).
    #[default]
    Exclusive,
    /// WASAPI Shared fallback mode (10 ms on UAC1 inbox driver).
    Shared,
}

/// Optional desktop audio loopback mix-in ("Practice Mode") settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MixInConfig {
    /// Whether desktop loopback mix-in is enabled.
    pub enabled: bool,
    /// Endpoint ID (or name filter) of the secondary/virtual playback device.
    pub loopback_device_id: Option<String>,
    /// Linear mix-in gain clamped to `[0.0, 2.0]`.
    pub gain: f32,
}

impl Default for MixInConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            loopback_device_id: None,
            gain: 0.75,
        }
    }
}

/// Persisted driver configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DriverConfig {
    /// Explicit capture endpoint ID; `None` auto-detects the UM2 / `USB Audio CODEC`.
    pub input_device_id: Option<String>,
    /// Explicit render endpoint ID; `None` auto-detects the UM2 / `USB Audio CODEC`.
    pub output_device_id: Option<String>,
    /// Active engine mode.
    pub mode: EngineMode,
    /// Sample rate in Hz (`48000` default, `44100` optional).
    pub sample_rate: u32,
    /// Multiplier over the aligned hardware Exclusive period (`1..=4`).
    pub buffer_multiplier: u32,
    /// Optional Practice Mode loopback mix-in settings.
    pub mix_in: MixInConfig,
}

impl Default for DriverConfig {
    fn default() -> Self {
        Self {
            input_device_id: None,
            output_device_id: None,
            mode: EngineMode::Exclusive,
            sample_rate: 48_000,
            buffer_multiplier: 1,
            mix_in: MixInConfig::default(),
        }
    }
}

impl DriverConfig {
    /// Returns `%APPDATA%\uac1-asio\config.json` (falling back to `./config.json`).
    pub fn default_path() -> PathBuf {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            PathBuf::from(appdata).join("uac1-asio").join("config.json")
        } else {
            PathBuf::from("config.json")
        }
    }

    /// Loads configuration from `path`, falling back to defaults if missing or invalid.
    ///
    /// Out-of-range values are sanitized automatically.
    pub fn load_from(path: &Path) -> Self {
        let Ok(contents) = fs::read_to_string(path) else {
            return Self::default();
        };
        let mut config: Self = serde_json::from_str(&contents).unwrap_or_default();
        config.sanitize();
        config
    }

    /// Sanitizes all numeric fields to supported safe bounds.
    pub fn sanitize(&mut self) {
        if !SUPPORTED_SAMPLE_RATES.contains(&self.sample_rate) {
            self.sample_rate = 48_000;
        }
        self.buffer_multiplier = self
            .buffer_multiplier
            .clamp(MIN_BUFFER_MULTIPLIER, MAX_BUFFER_MULTIPLIER);
        if !self.mix_in.gain.is_finite() {
            self.mix_in.gain = MixInConfig::default().gain;
        } else {
            self.mix_in.gain = self.mix_in.gain.clamp(0.0, 2.0);
        }
    }

    /// Atomically persists configuration to `path` via a sibling temporary file.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        let mut sanitized = self.clone();
        sanitized.sanitize();

        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        let json = serde_json::to_string_pretty(&sanitized)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

        let tmp_name = format!(
            ".{}.{}.tmp",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("config.json"),
            std::process::id()
        );
        let tmp_path = path.with_file_name(tmp_name);
        fs::write(&tmp_path, json.as_bytes())?;

        // On Windows, `fs::rename` replaces an existing file on modern Rust/Win10+,
        // but remove first if rename fails due to destination already existing.
        if let Err(err) = fs::rename(&tmp_path, path) {
            if path.exists() {
                let _ = fs::remove_file(path);
                if let Err(err2) = fs::rename(&tmp_path, path) {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(err2.into());
                }
            } else {
                let _ = fs::remove_file(&tmp_path);
                return Err(err.into());
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "uac1_engine_cfg_{label}_{}_{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn defaults_match_um2_spec() {
        let cfg = DriverConfig::default();
        assert_eq!(cfg.mode, EngineMode::Exclusive);
        assert_eq!(cfg.sample_rate, 48_000);
        assert_eq!(cfg.buffer_multiplier, 1);
        assert!(!cfg.mix_in.enabled);
        assert!((cfg.mix_in.gain - 0.75).abs() < f32::EPSILON);
    }

    #[test]
    fn round_trip_save_and_load() {
        let dir = unique_temp_dir("roundtrip");
        let path = dir.join("config.json");

        let original = DriverConfig {
            input_device_id: Some("{0.0.1.00000000}.{in-guid}".into()),
            output_device_id: Some("{0.0.0.00000000}.{out-guid}".into()),
            mode: EngineMode::Shared,
            sample_rate: 44_100,
            buffer_multiplier: 2,
            mix_in: MixInConfig {
                enabled: true,
                loopback_device_id: Some("{0.0.0.00000000}.{vb-cable}".into()),
                gain: 1.25,
            },
        };

        original.save_to(&path).expect("save should succeed");
        let loaded = DriverConfig::load_from(&path);
        assert_eq!(loaded, original);

        // Overwrite existing file atomically
        let mut updated = original;
        updated.sample_rate = 48_000;
        updated.save_to(&path).expect("overwrite should succeed");
        assert_eq!(DriverConfig::load_from(&path).sample_rate, 48_000);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_and_missing_files_fall_back_to_defaults() {
        let dir = unique_temp_dir("malformed");
        let missing = dir.join("does_not_exist.json");
        assert_eq!(DriverConfig::load_from(&missing), DriverConfig::default());

        fs::create_dir_all(&dir).unwrap();
        let corrupt = dir.join("corrupt.json");
        fs::write(&corrupt, b"{ not valid json !!!").unwrap();
        assert_eq!(DriverConfig::load_from(&corrupt), DriverConfig::default());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_clamps_out_of_range_values() {
        let dir = unique_temp_dir("clamp");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bad_bounds.json");
        fs::write(
            &path,
            r#"{
                "sample_rate": 192000,
                "buffer_multiplier": 99,
                "mix_in": { "enabled": true, "gain": 5.5 }
            }"#,
        )
        .unwrap();

        let loaded = DriverConfig::load_from(&path);
        assert_eq!(loaded.sample_rate, 48_000);
        assert_eq!(loaded.buffer_multiplier, MAX_BUFFER_MULTIPLIER);
        assert!((loaded.mix_in.gain - 2.0).abs() < f32::EPSILON);

        let mut neg = loaded;
        neg.buffer_multiplier = 0;
        neg.mix_in.gain = f32::NAN;
        neg.sanitize();
        assert_eq!(neg.buffer_multiplier, MIN_BUFFER_MULTIPLIER);
        assert!((neg.mix_in.gain - 0.75).abs() < f32::EPSILON);

        let _ = fs::remove_dir_all(&dir);
    }
}
