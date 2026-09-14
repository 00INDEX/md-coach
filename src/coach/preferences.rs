//! Settings owned by this project, independent of Codex's global configuration.

use super::provider::ModelOption;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_SETTINGS_BYTES: usize = 64 * 1024;
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Default, Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AgentPreferences {
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub fast_mode: bool,
}

impl AgentPreferences {
    /// Keep supported choices. A model change resets incompatible effort/fast
    /// options to that model's advertised defaults; an unknown model is an error.
    /// Without an explicit model, no model-specific override is assumed valid.
    pub fn normalize(&self, models: &[ModelOption]) -> Result<Self> {
        let model = self
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty());
        let Some(id) = model else {
            return Ok(Self::default());
        };
        let selected = models
            .iter()
            .find(|model| model.id == id)
            .ok_or(Error::InvalidData("selected model is unavailable"))?;
        let effort = self
            .reasoning_effort
            .as_deref()
            .map(str::trim)
            .filter(|effort| {
                selected
                    .reasoning_efforts
                    .iter()
                    .any(|known| known == effort)
            })
            .map(str::to_owned)
            .or_else(|| {
                selected
                    .default_reasoning_effort
                    .as_ref()
                    .filter(|effort| selected.reasoning_efforts.contains(effort))
                    .cloned()
            });
        Ok(Self {
            model: Some(selected.id.clone()),
            reasoning_effort: effort,
            fast_mode: self.fast_mode && selected.supports_fast,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AppSettings {
    #[serde(flatten)]
    pub agent: AgentPreferences,
    pub learning_timeout_seconds: u64,
    pub answer_timeout_seconds: u64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            agent: AgentPreferences::default(),
            learning_timeout_seconds: 600,
            answer_timeout_seconds: 180,
            extra: Map::new(),
        }
    }
}

pub fn load(path: impl AsRef<Path>) -> Result<AppSettings> {
    let value = read_object(path.as_ref())?.unwrap_or_default();
    let settings: AppSettings = serde_json::from_value(Value::Object(value))
        .map_err(|_| Error::InvalidData("project settings have invalid field types"))?;
    validate(&settings)?;
    Ok(settings)
}

/// Atomically replace only the project-selected file. Unknown fields from the
/// current file survive even if the caller constructed a fresh AppSettings.
/// Invalid existing JSON is an error, never a reason to discard the old file.
pub fn save(path: impl AsRef<Path>, settings: &AppSettings) -> Result<()> {
    let path = path.as_ref();
    validate(settings)?;
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(directory)?;
    let runtime = directory.join("runtime");
    fs::create_dir_all(&runtime)?;
    let _lock = SettingsLock::acquire(runtime.join("settings.lock"))?;
    let mut value = read_object(path)?.unwrap_or_default();
    for (key, extra) in &settings.extra {
        if !is_known(key) {
            // UI edits do not own unknown fields. A newer value already on
            // disk wins over an older snapshot carried by the caller.
            value.entry(key.clone()).or_insert_with(|| extra.clone());
        }
    }
    for (key, field) in [
        ("model", serde_json::to_value(&settings.agent.model)?),
        (
            "reasoning_effort",
            serde_json::to_value(&settings.agent.reasoning_effort)?,
        ),
        ("fast_mode", Value::Bool(settings.agent.fast_mode)),
        (
            "learning_timeout_seconds",
            Value::from(settings.learning_timeout_seconds),
        ),
        (
            "answer_timeout_seconds",
            Value::from(settings.answer_timeout_seconds),
        ),
    ] {
        value.insert(key.into(), field);
    }
    let mut bytes = serde_json::to_vec_pretty(&value)?;
    bytes.push(b'\n');
    if bytes.len() > MAX_SETTINGS_BYTES {
        return Err(Error::InvalidData("project settings exceed size limit"));
    }
    let temporary = directory.join(format!(
        ".coach-settings-{}-{}-{}.tmp",
        std::process::id(),
        crate::timestamp_ms(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let pending = PendingFile(temporary);
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&pending.0, path)?;
    Ok(())
}

fn is_known(key: &str) -> bool {
    matches!(
        key,
        "model"
            | "reasoning_effort"
            | "fast_mode"
            | "learning_timeout_seconds"
            | "answer_timeout_seconds"
    )
}

fn validate(settings: &AppSettings) -> Result<()> {
    if !(1..=1800).contains(&settings.learning_timeout_seconds)
        || !(1..=900).contains(&settings.answer_timeout_seconds)
    {
        return Err(Error::InvalidData(
            "learning timeout must be 1..1800 seconds and answer timeout 1..900 seconds",
        ));
    }
    for value in [&settings.agent.model, &settings.agent.reasoning_effort]
        .into_iter()
        .flatten()
    {
        if value.len() > 256 || value.chars().any(char::is_control) {
            return Err(Error::InvalidData("invalid model preference"));
        }
    }
    Ok(())
}

fn read_object(path: &Path) -> Result<Option<Map<String, Value>>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if file.metadata()?.len() > MAX_SETTINGS_BYTES as u64 {
        return Err(Error::InvalidData("project settings exceed size limit"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_SETTINGS_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_SETTINGS_BYTES {
        return Err(Error::InvalidData("project settings exceed size limit"));
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|_| Error::InvalidData("project settings contain invalid JSON"))?;
    value
        .as_object()
        .cloned()
        .map(Some)
        .ok_or(Error::InvalidData("project settings must be a JSON object"))
}

struct PendingFile(PathBuf);
impl Drop for PendingFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

struct SettingsLock {
    _file: File,
    _path: PathBuf,
}
impl SettingsLock {
    fn acquire(path: PathBuf) -> Result<Self> {
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.create(true).truncate(false).share_mode(0);
        }
        #[cfg(not(windows))]
        options.create_new(true);
        let file = options.open(&path)?;
        Ok(Self {
            _file: file,
            _path: path,
        })
    }
}
impl Drop for SettingsLock {
    fn drop(&mut self) {
        #[cfg(not(windows))]
        let _ = fs::remove_file(&self._path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn learning_supports_thirty_minutes_without_changing_the_answer_limit() {
        let settings = AppSettings {
            learning_timeout_seconds: 1800,
            ..Default::default()
        };
        assert!(validate(&settings).is_ok());
        assert!(validate(&AppSettings {
            learning_timeout_seconds: 1801,
            ..settings.clone()
        })
        .is_err());
        assert!(validate(&AppSettings {
            answer_timeout_seconds: 901,
            ..settings
        })
        .is_err());
    }

    struct TestRoot(PathBuf);
    impl TestRoot {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .join("md-coach-tests/settings")
                .join(format!(
                    ".test-{}-{}-{}",
                    std::process::id(),
                    crate::timestamp_ms(),
                    SEQUENCE.fetch_add(1, Ordering::Relaxed)
                ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn file(&self) -> PathBuf {
            self.0.join("coach-settings.json")
        }
    }
    impl Drop for TestRoot {
        fn drop(&mut self) {
            let base = std::env::temp_dir().join("md-coach-tests/settings");
            if let (Ok(path), Ok(base)) = (self.0.canonicalize(), base.canonicalize()) {
                if path.starts_with(&base) && path != base {
                    let _ = fs::remove_dir_all(path);
                }
            }
        }
    }

    fn models() -> Vec<ModelOption> {
        vec![
            ModelOption {
                id: "model-a".into(),
                label: "A".into(),
                reasoning_efforts: vec!["low".into(), "high".into()],
                default_reasoning_effort: Some("low".into()),
                supports_fast: true,
            },
            ModelOption {
                id: "model-b".into(),
                label: "B".into(),
                reasoning_efforts: vec!["medium".into()],
                default_reasoning_effort: Some("medium".into()),
                supports_fast: false,
            },
        ]
    }

    #[test]
    fn legacy_flat_settings_and_unknown_fields_survive_a_save() {
        let root = TestRoot::new();
        fs::write(root.file(), r#"{"model":null,"learning_timeout_seconds":600,"answer_timeout_seconds":180,"future":{"theme":"dark"}}"#).unwrap();
        let mut settings = load(root.file()).unwrap();
        assert_eq!(settings.agent, AgentPreferences::default());
        settings.agent = AgentPreferences {
            model: Some("model-a".into()),
            reasoning_effort: Some("high".into()),
            fast_mode: true,
        };
        save(root.file(), &settings).unwrap();
        let actual = load(root.file()).unwrap();
        assert_eq!(actual, settings);
        let json: Value = serde_json::from_slice(&fs::read(root.file()).unwrap()).unwrap();
        assert_eq!(json["future"]["theme"], "dark");
        assert!(json.get("agent").is_none());
    }

    #[test]
    fn defaults_and_missing_new_fields_do_not_force_a_model() {
        let root = TestRoot::new();
        assert_eq!(load(root.file()).unwrap(), AppSettings::default());
        fs::write(root.file(), "{\"model\":null}").unwrap();
        assert_eq!(load(root.file()).unwrap(), AppSettings::default());
    }

    #[test]
    fn model_changes_normalize_unsupported_effort_and_fast() {
        let prefs = AgentPreferences {
            model: Some("model-b".into()),
            reasoning_effort: Some("high".into()),
            fast_mode: true,
        };
        let value = prefs.normalize(&models()).unwrap();
        assert_eq!(value.reasoning_effort.as_deref(), Some("medium"));
        assert!(!value.fast_mode);
        assert_eq!(
            AgentPreferences {
                model: Some("model-a".into()),
                ..AgentPreferences::default()
            }
            .normalize(&models())
            .unwrap()
            .reasoning_effort
            .as_deref(),
            Some("low")
        );
        let invalid = AgentPreferences {
            model: Some("not-listed".into()),
            ..AgentPreferences::default()
        };
        assert!(invalid.normalize(&models()).is_err());
        assert_eq!(
            AgentPreferences {
                model: None,
                reasoning_effort: Some("high".into()),
                fast_mode: true
            }
            .normalize(&models())
            .unwrap(),
            AgentPreferences::default()
        );
    }

    #[test]
    fn existing_unknown_fields_survive_even_when_caller_uses_new_defaults() {
        let root = TestRoot::new();
        fs::write(root.file(), r#"{"custom_window":{"width":420}}"#).unwrap();
        save(root.file(), &AppSettings::default()).unwrap();
        assert_eq!(
            load(root.file()).unwrap().extra["custom_window"]["width"],
            420
        );
        let old_snapshot = load(root.file()).unwrap();
        fs::write(root.file(), r#"{"custom_window":{"width":500}}"#).unwrap();
        save(root.file(), &old_snapshot).unwrap();
        assert_eq!(
            load(root.file()).unwrap().extra["custom_window"]["width"],
            500
        );
    }

    #[test]
    fn invalid_or_locked_settings_are_never_replaced_with_defaults() {
        let root = TestRoot::new();
        fs::write(root.file(), "broken-original").unwrap();
        assert!(save(root.file(), &AppSettings::default()).is_err());
        assert_eq!(fs::read_to_string(root.file()).unwrap(), "broken-original");
        fs::write(root.file(), "{}").unwrap();
        let _lock = SettingsLock::acquire(root.0.join("runtime/settings.lock")).unwrap();
        assert!(save(root.file(), &AppSettings::default()).is_err());
        assert_eq!(fs::read_to_string(root.file()).unwrap(), "{}");
    }
}
