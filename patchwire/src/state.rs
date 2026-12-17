use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};

/// Persisted to ~/.config/patchwire/state.json
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct State {
    /// Per sink-name: is linking enabled?
    /// This layer is separate from profiles so you can make a one off toggle without modifying the saved profile
    pub sink_enabled: HashMap<String, bool>,
}

impl State {
    /// Load from ~/.config/patchwire/state.json
    /// Returns empty state if the file doesn't exist yet
    pub fn load() -> anyhow::Result<Self> {
        Self::load_from(&state_path())
    }

    fn load_from(path: &Path) -> anyhow::Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }

        let text = std::fs::read_to_string(path)?;
        match serde_json::from_str(&text) {
            Ok(state) => {
                info!("loaded state from {}", path.display());
                Ok(state)
            }
            Err(e) => {
                // A corrupt state file should not prevent the daemon from starting.
                let backup = path.with_extension("json.corrupt");
                warn!(
                    "failed to parse state file {}: {e}; moving it to {} and starting fresh",
                    path.display(),
                    backup.display()
                );
                let _ = std::fs::remove_file(&backup);
                let _ = std::fs::rename(path, &backup);
                Ok(Self::default())
            }
        }
    }

    /// Persist to ~/.config/patchwire/state.json atomically
    /// Creates the config directory if it doesn't exist
    pub fn save(&self) -> anyhow::Result<()> {
        self.save_to(&state_path())
    }

    fn save_to(&self, path: &Path) -> anyhow::Result<()> {
        // Ensure the directory exists before writing
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let text = serde_json::to_string_pretty(self)?;

        // write to a temp file then rename - avoids a corrupt state.json
        // if the process is killed mid write
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)?;

        debug!("saved state to {}", path.display());
        Ok(())
    }

    /// Set the enabled flag for a sink and immediately persist
    pub fn set_sink_enabled(&mut self, name: &str, enabled: bool) -> anyhow::Result<()> {
        self.sink_enabled.insert(name.to_string(), enabled);
        self.save()
    }

    pub fn is_sink_enabled(&self, name: &str) -> bool {
        self.sink_enabled.get(name).copied().unwrap_or(false)
    }
}

fn state_path() -> PathBuf {
    let base = dirs::config_dir().unwrap_or_else(|| {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".config")
    });
    base.join("patchwire").join("state.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "patchwire-test-{}-{}-{}",
            std::process::id(),
            name,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        path
    }

    #[test]
    fn roundtrip_and_missing_file() {
        let dir = temp_path("roundtrip");
        let path = dir.join("state.json");

        let state = State::load_from(&path).unwrap();
        assert!(!state.is_sink_enabled("alsa_output.foo"));

        let mut state = State::default();
        state.sink_enabled.insert("alsa_output.foo".into(), true);
        state.save_to(&path).unwrap();

        let loaded = State::load_from(&path).unwrap();
        assert!(loaded.is_sink_enabled("alsa_output.foo"));
        assert!(!loaded.is_sink_enabled("alsa_output.bar"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_file_is_backed_up_and_reset() {
        let dir = temp_path("corrupt");
        let path = dir.join("state.json");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, "{not valid json").unwrap();

        let loaded = State::load_from(&path).unwrap();
        assert!(loaded.sink_enabled.is_empty());
        assert!(!path.exists());
        assert!(path.with_extension("json.corrupt").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
