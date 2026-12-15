use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
};

pub(crate) const FILE_NAME: &str = "core-poll-settings.json";
pub(crate) const SCHEMA_VERSION: u32 = 1;
pub(crate) const DEFAULT_REGISTRY_INTERVAL_SECONDS: u64 = 30;
pub(crate) const MIN_INTERVAL_SECONDS: u64 = 5;
pub(crate) const MAX_INTERVAL_SECONDS: u64 = 300;
const MAX_SETTINGS_BYTES: u64 = 4 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CorePollSettings {
    pub schema_version: u32,
    pub agent_registry_poll_interval_seconds: u64,
}

impl Default for CorePollSettings {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            agent_registry_poll_interval_seconds: DEFAULT_REGISTRY_INTERVAL_SECONDS,
        }
    }
}

impl CorePollSettings {
    pub(crate) fn validated(self) -> Self {
        if self.schema_version != SCHEMA_VERSION
            || !valid_interval(self.agent_registry_poll_interval_seconds)
        {
            return Self::default();
        }
        self
    }

    pub(crate) fn load(path: &Path) -> Self {
        File::open(path)
            .ok()
            .and_then(|file| {
                if file.metadata().ok()?.len() > MAX_SETTINGS_BYTES {
                    return None;
                }
                let mut bytes = Vec::new();
                let mut bounded = Read::take(file, MAX_SETTINGS_BYTES + 1);
                bounded.read_to_end(&mut bytes).ok()?;
                (bytes.len() as u64 <= MAX_SETTINGS_BYTES).then_some(bytes)
            })
            .and_then(|bytes| serde_json::from_slice::<Self>(&bytes).ok())
            .map(Self::validated)
            .unwrap_or_default()
    }

    pub(crate) fn load_or_initialize(app_data: &Path) -> Result<(PathBuf, Self), String> {
        fs::create_dir_all(app_data).map_err(|error| error.to_string())?;
        let path = app_data.join(FILE_NAME);
        if path.exists() {
            return Ok((path.clone(), Self::load(&path)));
        }
        let defaults = Self::default();
        save_atomic(&path, &defaults)?;
        Ok((path, defaults))
    }
}

fn valid_interval(seconds: u64) -> bool {
    (MIN_INTERVAL_SECONDS..=MAX_INTERVAL_SECONDS).contains(&seconds) && seconds % 5 == 0
}

fn save_atomic(path: &Path, settings: &CorePollSettings) -> Result<(), String> {
    let parent = path.parent().ok_or("settings_path_has_no_parent")?;
    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let temporary = parent.join(format!("{FILE_NAME}.tmp"));
    let backup = parent.join(format!("{FILE_NAME}.bak"));
    let bytes =
        serde_json::to_vec_pretty(&settings.validated()).map_err(|error| error.to_string())?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&temporary)
        .map_err(|error| error.to_string())?;
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|error| error.to_string())?;
    drop(file);
    let _ = fs::remove_file(&backup);
    if path.exists() {
        fs::rename(path, &backup).map_err(|error| error.to_string())?;
    }
    if let Err(error) = fs::rename(&temporary, path) {
        if backup.exists() {
            let _ = fs::rename(&backup, path);
        }
        let _ = fs::remove_file(&temporary);
        return Err(error.to_string());
    }
    let _ = fs::remove_file(&backup);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("petcrew-core-poll-{name}-{nonce}"));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn defaults_to_thirty_seconds_and_accepts_interval_bounds() {
        assert_eq!(
            CorePollSettings::default().agent_registry_poll_interval_seconds,
            30
        );
        for seconds in [5, 30, 300] {
            assert_eq!(
                CorePollSettings {
                    schema_version: 1,
                    agent_registry_poll_interval_seconds: seconds
                }
                .validated()
                .agent_registry_poll_interval_seconds,
                seconds
            );
        }
    }

    #[test]
    fn invalid_settings_fall_back_to_default() {
        for raw in [
            r#"{"schema_version":2,"agent_registry_poll_interval_seconds":30}"#,
            r#"{"schema_version":1,"agent_registry_poll_interval_seconds":0}"#,
            r#"{"schema_version":1,"agent_registry_poll_interval_seconds":7}"#,
            r#"{"schema_version":1,"agent_registry_poll_interval_seconds":305}"#,
            r#"{"schema_version":1,"agent_registry_poll_interval_seconds":"30"}"#,
            r#"{"schema_version":1,"agent_registry_poll_interval_seconds":30,"extra":true}"#,
            "{invalid",
        ] {
            let directory = temp_dir("invalid");
            let path = directory.join(FILE_NAME);
            fs::write(&path, raw).unwrap();
            assert_eq!(CorePollSettings::load(&path), CorePollSettings::default());
            fs::remove_dir_all(directory).unwrap();
        }
        let directory = temp_dir("oversize");
        let path = directory.join(FILE_NAME);
        fs::write(&path, vec![b'x'; MAX_SETTINGS_BYTES as usize + 1]).unwrap();
        assert_eq!(CorePollSettings::load(&path), CorePollSettings::default());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn persisted_settings_reload_and_leave_monitor_settings_and_cache_untouched() {
        let directory = temp_dir("roundtrip");
        let monitor_settings = directory.join("settings.json");
        let hub_cache = directory.join("hub-cache.json");
        let monitor_bytes = br#"{"schema_version":1,"theme":"dark"}"#;
        let cache_bytes = br#"{"agents":[]}"#;
        fs::write(&monitor_settings, monitor_bytes).unwrap();
        fs::write(&hub_cache, cache_bytes).unwrap();
        let settings = CorePollSettings {
            schema_version: 1,
            agent_registry_poll_interval_seconds: 45,
        };
        let path = directory.join(FILE_NAME);
        save_atomic(&path, &settings).unwrap();
        assert_eq!(CorePollSettings::load(&path), settings);
        assert_eq!(fs::read(&monitor_settings).unwrap(), monitor_bytes);
        assert_eq!(fs::read(&hub_cache).unwrap(), cache_bytes);
        assert!(!directory.join(format!("{FILE_NAME}.tmp")).exists());
        assert!(!directory.join(format!("{FILE_NAME}.bak")).exists());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn missing_file_is_initialized_with_persisted_default() {
        let directory = temp_dir("initialize");
        let (path, loaded) = CorePollSettings::load_or_initialize(&directory).unwrap();
        assert_eq!(loaded, CorePollSettings::default());
        assert_eq!(CorePollSettings::load(&path), loaded);
        fs::remove_dir_all(directory).unwrap();
    }
}
