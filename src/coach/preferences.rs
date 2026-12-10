//! Settings owned by this project, independent of Codex's global configuration.

use super::provider::ModelOption;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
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

const EFFORT_ORDER: [&str; 8] = [
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];

/// Effort for time-critical requests. Never raises the main effort, never
/// names a level the selected model does not advertise, and without an
/// explicit model leaves the provider default untouched.
pub fn quick_reasoning_effort(
    models: &[ModelOption],
    agent: &AgentPreferences,
    requested: Option<&str>,
) -> Option<String> {
    let main = agent.reasoning_effort.clone();
    let Some(model) = agent
        .model
        .as_ref()
        .and_then(|id| models.iter().find(|model| &model.id == id))
    else {
        return main;
    };
    let supported = |effort: &str| model.reasoning_efforts.iter().any(|known| known == effort);
    match requested.map(str::trim).filter(|value| !value.is_empty()) {
        Some("inherit") => main,
        Some(explicit) if supported(explicit) => Some(explicit.to_owned()),
        Some(_) => main,
        None => {
            let rank = |effort: &str| EFFORT_ORDER.iter().position(|known| *known == effort);
            let current = main
                .as_deref()
                .or(model.default_reasoning_effort.as_deref())
                .and_then(rank);
            let low = rank("low").unwrap();
            if current.is_some_and(|current| current <= low) || !supported("low") {
                main
            } else {
                Some("low".into())
            }
        }
    }
}

/// Connection settings of one model service. `services.main` is the large
/// model, `services.fast` the small one.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ServiceSettings {
    /// `"codex"` or `"openai"` (any OpenAI-compatible service). The main
    /// service defaults to Codex; a small model without a kind runs on the
    /// main service.
    pub kind: Option<String>,
    /// API root, such as `http://localhost:11434/v1`. For Codex an address
    /// routes it through that gateway instead of the ChatGPT login.
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    /// Name of an environment variable holding the key, used when
    /// `api_key` is empty, to keep the key out of this file.
    pub api_key_env: Option<String>,
    /// Extra request headers, such as a gateway key.
    pub headers: Option<BTreeMap<String, String>>,
    /// OpenAI-compatible services: `"chat"` (default) or `"responses"`.
    pub api: Option<String>,
    /// OpenAI-compatible services: extra top-level request fields, such as
    /// `{"chat_template_kwargs":{"reasoning_effort":"xhigh"}}` for llama.cpp.
    pub extra_body: Option<Map<String, Value>>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ServicesSettings {
    pub main: ServiceSettings,
    pub fast: ServiceSettings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceKind {
    Codex,
    OpenAi,
}

/// Address and credentials with environment variables already resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointSettings {
    pub base_url: String,
    pub key: Option<String>,
    pub headers: BTreeMap<String, String>,
}

/// A service with every fallback applied, ready to construct.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedService {
    pub kind: ServiceKind,
    /// Codex: `None` uses the ChatGPT login. OpenAI-compatible: required.
    pub endpoint: Option<EndpointSettings>,
    pub api: Option<String>,
    pub extra_body: Option<Map<String, Value>>,
}

/// Largest accepted `guide_max_steps`.
pub const GUIDE_MAX_STEPS_LIMIT: u32 = 20;

/// Flat service keys of earlier versions, converted on load and removed on save.
const LEGACY_KEYS: &[&str] = &[
    "provider",
    "codex_provider",
    "openai_base_url",
    "openai_api_key",
    "openai_api_key_env",
    "openai_api",
    "openai_headers",
    "openai_extra_body",
    "fast_provider",
    "fast_openai_base_url",
    "fast_openai_api_key",
    "fast_openai_api_key_env",
    "fast_openai_api",
    "fast_openai_headers",
    "fast_openai_extra_body",
];

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AppSettings {
    #[serde(flatten)]
    pub agent: AgentPreferences,
    pub learning_timeout_seconds: u64,
    pub answer_timeout_seconds: u64,
    /// Reasoning effort of the “快速回答” button and of automatic hints.
    /// `null` picks a low effort the model supports; `"inherit"` uses the
    /// main setting. An unsupported value falls back to the main setting.
    pub quick_reasoning_effort: Option<String>,
    /// Ask for a quick answer by itself whenever a response window opens.
    pub auto_quick_answer: bool,
    /// Most steps one “展开指导” or “继续” answer may list. `null` writes the
    /// whole route.
    pub guide_max_steps: Option<u32>,
    /// The small model that judges during a duel (route matching, quick
    /// answers, automatic hints). `null` uses the main model.
    pub fast_model: Option<String>,
    /// Model services, read at startup.
    pub services: ServicesSettings,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            agent: AgentPreferences::default(),
            learning_timeout_seconds: 600,
            answer_timeout_seconds: 180,
            quick_reasoning_effort: None,
            auto_quick_answer: false,
            guide_max_steps: None,
            fast_model: None,
            services: ServicesSettings::default(),
            extra: Map::new(),
        }
    }
}

pub fn load(path: impl AsRef<Path>) -> Result<AppSettings> {
    let mut value = read_object(path.as_ref())?.unwrap_or_default();
    migrate_legacy_services(&mut value)?;
    let settings: AppSettings = serde_json::from_value(Value::Object(value))
        .map_err(|_| Error::InvalidData("project settings have invalid field types"))?;
    validate(&settings)?;
    Ok(settings)
}

/// Convert the flat service keys of earlier versions into `services`, keeping
/// exactly what each service used to connect with. A file that already has
/// `services` keeps it; the flat keys are then ignored and dropped on save.
fn migrate_legacy_services(object: &mut Map<String, Value>) -> Result<()> {
    let mut legacy = Map::new();
    for key in LEGACY_KEYS {
        if let Some(value) = object.remove(*key) {
            legacy.insert((*key).into(), value);
        }
    }
    if legacy.is_empty() || object.contains_key("services") {
        return Ok(());
    }
    let invalid = || Error::InvalidData("project settings have invalid field types");
    let text = |key: &str| -> Result<Option<String>> {
        match legacy.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(invalid()),
        }
    };
    let object_of = |key: &str| -> Result<Option<Value>> {
        match legacy.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(value @ Value::Object(_)) => Ok(Some(value.clone())),
            Some(_) => Err(invalid()),
        }
    };
    let headers = |value: Option<Value>| -> Result<Option<BTreeMap<String, String>>> {
        value
            .map(|value| serde_json::from_value(value).map_err(|_| invalid()))
            .transpose()
    };
    let body = |value: Option<Value>| -> Option<Map<String, Value>> {
        value.and_then(|value| value.as_object().cloned())
    };
    let is = |value: &Option<String>, name: &str| {
        value
            .as_deref()
            .is_some_and(|value| value.trim().eq_ignore_ascii_case(name))
    };
    // What the flat keys described for a direct OpenAI-compatible service.
    let openai = ServiceSettings {
        kind: Some("openai".into()),
        base_url: text("openai_base_url")?,
        api_key: text("openai_api_key")?,
        api_key_env: text("openai_api_key_env")?,
        headers: headers(object_of("openai_headers")?)?,
        api: text("openai_api")?,
        extra_body: body(object_of("openai_extra_body")?),
    };
    // Codex's gateway took each missing field from the openai_* keys.
    let codex = |custom: Option<Value>| -> Result<ServiceSettings> {
        let mut service = ServiceSettings {
            kind: Some("codex".into()),
            ..Default::default()
        };
        if let Some(custom) = custom {
            let field = |name: &str| custom.get(name).and_then(Value::as_str).map(str::to_owned);
            service.base_url = field("base_url")
                .filter(|url| !url.trim().is_empty())
                .or_else(|| openai.base_url.clone());
            service.api_key = field("api_key");
            service.api_key_env = field("api_key_env");
            if service.api_key.is_none() && service.api_key_env.is_none() {
                service.api_key = openai.api_key.clone();
                service.api_key_env = openai.api_key_env.clone();
            }
            service.headers = headers(custom.get("headers").cloned().filter(|v| !v.is_null()))?
                .or_else(|| openai.headers.clone());
        }
        Ok(service)
    };
    let provider = text("provider")?;
    let main = if is(&provider, "openai") {
        openai.clone()
    } else {
        let mut main = codex(object_of("codex_provider")?)?;
        main.kind = provider.clone().or(main.kind);
        main
    };
    let fast_provider = text("fast_provider")?;
    let mut fast = ServiceSettings {
        kind: fast_provider.clone(),
        base_url: text("fast_openai_base_url")?.filter(|url| !url.trim().is_empty()),
        api_key: text("fast_openai_api_key")?,
        api_key_env: text("fast_openai_api_key_env")?,
        headers: headers(object_of("fast_openai_headers")?)?,
        api: text("fast_openai_api")?,
        extra_body: body(object_of("fast_openai_extra_body")?),
    };
    if is(&fast_provider, "openai") && fast.base_url.is_none() {
        // A small model without its own address used the openai_* service.
        fast.base_url = openai.base_url.clone();
        if fast.api_key.is_none() && fast.api_key_env.is_none() {
            fast.api_key = openai.api_key.clone();
            fast.api_key_env = openai.api_key_env.clone();
        }
        fast.headers = fast.headers.or_else(|| openai.headers.clone());
        fast.api = fast.api.or_else(|| openai.api.clone());
        fast.extra_body = fast.extra_body.or_else(|| openai.extra_body.clone());
    } else if is(&fast_provider, "codex") {
        // A Codex small model used Codex's own gateway setting.
        let gateway = codex(object_of("codex_provider")?)?;
        fast = ServiceSettings {
            kind: fast_provider,
            ..gateway
        };
    }
    object.insert(
        "services".into(),
        serde_json::to_value(ServicesSettings { main, fast })?,
    );
    Ok(())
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
    // Every field this version owns, taken from the struct itself.
    let owned = {
        let mut known = settings.clone();
        known.extra = Map::new();
        match serde_json::to_value(&known)? {
            Value::Object(fields) => fields,
            _ => return Err(Error::InvalidData("project settings must be a JSON object")),
        }
    };
    for (key, extra) in &settings.extra {
        if !owned.contains_key(key) && !LEGACY_KEYS.contains(&key.as_str()) {
            // UI edits do not own unknown fields. A newer value already on
            // disk wins over an older snapshot carried by the caller.
            value.entry(key.clone()).or_insert_with(|| extra.clone());
        }
    }
    for key in LEGACY_KEYS {
        value.remove(*key);
    }
    value.extend(owned);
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

fn validate(settings: &AppSettings) -> Result<()> {
    if !(1..=1800).contains(&settings.learning_timeout_seconds)
        || !(1..=900).contains(&settings.answer_timeout_seconds)
    {
        return Err(Error::InvalidData(
            "learning timeout must be 1..1800 seconds and answer timeout 1..900 seconds",
        ));
    }
    if settings
        .guide_max_steps
        .is_some_and(|steps| !(1..=GUIDE_MAX_STEPS_LIMIT).contains(&steps))
    {
        return Err(Error::InvalidData("guide_max_steps must be null or 1..20"));
    }
    for value in [
        &settings.agent.model,
        &settings.agent.reasoning_effort,
        &settings.quick_reasoning_effort,
        &settings.fast_model,
    ]
    .into_iter()
    .flatten()
    {
        if value.len() > 256 || value.chars().any(char::is_control) {
            return Err(Error::InvalidData("invalid model preference"));
        }
    }
    for service in [&settings.services.main, &settings.services.fast] {
        validate_service(service)?;
    }
    Ok(())
}

/// Shape checks only; addresses and headers are fully checked when the
/// service is built (see `Endpoint`).
fn validate_service(service: &ServiceSettings) -> Result<()> {
    if service
        .kind
        .as_deref()
        .is_some_and(|kind| parse_kind(kind).is_none())
    {
        return Err(Error::InvalidData(
            "service kind must be \"codex\" or \"openai\"",
        ));
    }
    if service.api.as_deref().is_some_and(|api| {
        !matches!(
            api.trim().to_ascii_lowercase().as_str(),
            "" | "chat" | "responses"
        )
    }) {
        return Err(Error::InvalidData("api must be \"chat\" or \"responses\""));
    }
    if [&service.base_url, &service.api_key, &service.api_key_env]
        .into_iter()
        .flatten()
        .any(|value| value.len() > 4096 || value.chars().any(char::is_control))
    {
        return Err(Error::InvalidData("invalid model service setting"));
    }
    if service.headers.as_ref().is_some_and(|headers| {
        headers.len() > 16
            || headers.iter().any(|(name, value)| {
                name.is_empty()
                    || name.len() > 64
                    || value.len() > 1024
                    || name.chars().chain(value.chars()).any(char::is_control)
            })
    }) {
        return Err(Error::InvalidData("invalid model service header"));
    }
    if service
        .extra_body
        .as_ref()
        .is_some_and(|body| serde_json::to_vec(body).map_or(true, |bytes| bytes.len() > 4096))
    {
        return Err(Error::InvalidData("model service extra body is too large"));
    }
    Ok(())
}

fn parse_kind(kind: &str) -> Option<ServiceKind> {
    match kind.trim().to_ascii_lowercase().as_str() {
        "codex" => Some(ServiceKind::Codex),
        "openai" => Some(ServiceKind::OpenAi),
        _ => None,
    }
}

impl ServiceSettings {
    fn kind(&self) -> Option<ServiceKind> {
        self.kind.as_deref().and_then(parse_kind)
    }

    fn has_own_address(&self) -> bool {
        self.base_url
            .as_deref()
            .is_some_and(|url| !url.trim().is_empty())
    }

    fn endpoint(&self) -> Option<EndpointSettings> {
        self.has_own_address().then(|| EndpointSettings {
            base_url: self.base_url.clone().unwrap_or_default(),
            key: resolve_key(&self.api_key, &self.api_key_env),
            headers: self.headers.clone().unwrap_or_default(),
        })
    }
}

impl AppSettings {
    /// The large model's service.
    pub fn main_service(&self) -> ResolvedService {
        let main = &self.services.main;
        ResolvedService {
            kind: main.kind().unwrap_or(ServiceKind::Codex),
            endpoint: main.endpoint(),
            api: main.api.clone(),
            extra_body: main.extra_body.clone(),
        }
    }

    /// The small model's own service, or `None` when it runs on the main one.
    /// Without an address of its own, a service of the same kind as the main
    /// one connects the same way (its own fields still win); a service of a
    /// different kind, or with its own address, never receives the main
    /// service's credentials.
    pub fn fast_service(&self) -> Option<ResolvedService> {
        let fast = &self.services.fast;
        let kind = fast.kind()?;
        let main = self.main_service();
        if fast.has_own_address() || kind != main.kind {
            return Some(ResolvedService {
                kind,
                endpoint: fast.endpoint(),
                api: fast.api.clone(),
                extra_body: fast.extra_body.clone(),
            });
        }
        let endpoint = main.endpoint.map(|mut endpoint| {
            if let Some(key) = resolve_key(&fast.api_key, &fast.api_key_env) {
                endpoint.key = Some(key);
            }
            if let Some(headers) = &fast.headers {
                endpoint.headers = headers.clone();
            }
            endpoint
        });
        Some(ResolvedService {
            kind,
            endpoint,
            api: fast.api.clone().or(main.api),
            extra_body: fast.extra_body.clone().or(main.extra_body),
        })
    }
}

fn resolve_key(key: &Option<String>, variable: &Option<String>) -> Option<String> {
    key.clone()
        .filter(|key| !key.trim().is_empty())
        .or_else(|| {
            let name = variable.as_deref()?.trim();
            std::env::var(name)
                .ok()
                .filter(|key| !key.trim().is_empty())
        })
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
    fn quick_effort_is_lower_supported_and_never_guessed_without_a_model() {
        let agent = |model: Option<&str>, effort: Option<&str>| AgentPreferences {
            model: model.map(str::to_owned),
            reasoning_effort: effort.map(str::to_owned),
            fast_mode: false,
        };
        let quick = |agent: &AgentPreferences, requested| {
            quick_reasoning_effort(&models(), agent, requested)
        };
        // Automatic: drop to low when that is lower and advertised.
        assert_eq!(
            quick(&agent(Some("model-a"), Some("high")), None).as_deref(),
            Some("low")
        );
        assert_eq!(
            quick(&agent(Some("model-a"), Some("low")), None).as_deref(),
            Some("low")
        );
        assert_eq!(
            quick(&agent(Some("model-a"), None), None),
            None,
            "default is already low"
        );
        assert_eq!(
            quick(&agent(Some("model-b"), Some("medium")), None).as_deref(),
            Some("medium")
        );
        // Explicit choices: inherit, a supported level, or fall back to main.
        let high = agent(Some("model-a"), Some("high"));
        assert_eq!(quick(&high, Some("inherit")).as_deref(), Some("high"));
        assert_eq!(quick(&high, Some(" low ")).as_deref(), Some("low"));
        assert_eq!(quick(&high, Some("ultra")).as_deref(), Some("high"));
        // No explicit or unknown model: provider defaults stay untouched.
        assert_eq!(quick(&agent(None, None), Some("low")), None);
        assert_eq!(
            quick(&agent(Some("gone"), Some("high")), None).as_deref(),
            Some("high")
        );
    }

    fn endpoint(url: &str, key: Option<&str>, headers: &[(&str, &str)]) -> EndpointSettings {
        EndpointSettings {
            base_url: url.into(),
            key: key.map(str::to_owned),
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).into(), (*value).into()))
                .collect(),
        }
    }

    #[test]
    fn services_round_trip_and_resolve_main_and_fast() {
        let root = TestRoot::new();
        let mut settings = load(root.file()).unwrap();
        // Nothing configured: Codex on the ChatGPT login, small model on it too.
        assert_eq!(
            settings.main_service(),
            ResolvedService {
                kind: ServiceKind::Codex,
                endpoint: None,
                api: None,
                extra_body: None
            }
        );
        assert_eq!(settings.fast_service(), None);
        settings.services.main = ServiceSettings {
            kind: Some(" OpenAI ".into()),
            base_url: Some("http://main/v1".into()),
            api_key: Some("main-key".into()),
            headers: Some(BTreeMap::from([("X-Gw-Key".into(), "gw".into())])),
            api: Some("responses".into()),
            ..Default::default()
        };
        save(root.file(), &settings).unwrap();
        assert_eq!(load(root.file()).unwrap(), settings);
        let main = settings.main_service();
        assert_eq!(main.kind, ServiceKind::OpenAi);
        assert_eq!(
            main.endpoint,
            Some(endpoint(
                "http://main/v1",
                Some("main-key"),
                &[("X-Gw-Key", "gw")]
            ))
        );
        settings.services.main.api_key = None;
        settings.services.main.api_key_env = Some("MD_COACH_TEST_KEY_THAT_IS_NOT_SET".into());
        assert_eq!(settings.main_service().endpoint.unwrap().key, None);
        for invalid in [
            r#"{"services":{"main":{"kind":"something-else"}}}"#,
            r#"{"services":{"fast":{"api":"completions"}}}"#,
            r#"{"services":{"main":{"headers":{"X-A":"line\nbreak"}}}}"#,
        ] {
            fs::write(root.file(), invalid).unwrap();
            assert!(load(root.file()).is_err(), "{invalid}");
        }
    }

    #[test]
    fn small_model_reuses_the_main_connection_only_for_the_same_kind_without_an_address() {
        let mut settings = AppSettings::default();
        settings.services.main = ServiceSettings {
            kind: Some("openai".into()),
            base_url: Some("http://main/v1".into()),
            api_key: Some("main-key".into()),
            headers: Some(BTreeMap::from([("X-Gw-Key".into(), "gw".into())])),
            api: Some("responses".into()),
            extra_body: Some(Map::from_iter([("temperature".into(), 0.5.into())])),
            ..Default::default()
        };
        settings.services.fast.kind = Some("openai".into());
        let fast = settings.fast_service().unwrap();
        assert_eq!(
            fast.endpoint,
            Some(endpoint(
                "http://main/v1",
                Some("main-key"),
                &[("X-Gw-Key", "gw")]
            ))
        );
        assert_eq!(fast.api.as_deref(), Some("responses"));
        assert!(fast.extra_body.is_some());
        // Its own fields still win while sharing the address.
        settings.services.fast.api_key = Some("small-key".into());
        settings.services.fast.api = Some("chat".into());
        let fast = settings.fast_service().unwrap();
        assert_eq!(fast.endpoint.unwrap().key.as_deref(), Some("small-key"));
        assert_eq!(fast.api.as_deref(), Some("chat"));
        // An address of its own never receives the main credentials.
        settings.services.fast = ServiceSettings {
            kind: Some("openai".into()),
            base_url: Some("http://127.0.0.1:8080/v1".into()),
            ..Default::default()
        };
        let fast = settings.fast_service().unwrap();
        assert_eq!(
            fast.endpoint,
            Some(endpoint("http://127.0.0.1:8080/v1", None, &[]))
        );
        assert_eq!((fast.api, fast.extra_body), (None, None));
        // Neither does a service of another kind.
        settings.services.fast = ServiceSettings {
            kind: Some("codex".into()),
            ..Default::default()
        };
        let fast = settings.fast_service().unwrap();
        assert_eq!((fast.kind, fast.endpoint), (ServiceKind::Codex, None));
    }

    #[test]
    fn flat_service_keys_of_earlier_versions_migrate_to_services() {
        let root = TestRoot::new();
        // The shape in use before this change: Codex through a gateway whose
        // credentials sit in openai_*, and a local small model.
        fs::write(
            root.file(),
            r#"{"model":"gpt-6-astra","fast_model":"qwen4","provider":"codex","codex_provider":{},
               "openai_base_url":"https://gateway/v1","openai_api_key":"gateway-key","openai_api":"responses",
               "openai_headers":{"X-Gw-Key":"gw"},"fast_provider":"openai",
               "fast_openai_base_url":"http://127.0.0.1:8080/v1",
               "fast_openai_extra_body":{"chat_template_kwargs":{"reasoning_effort":"xhigh"}},
               "future":true}"#,
        )
        .unwrap();
        let settings = load(root.file()).unwrap();
        let main = settings.main_service();
        assert_eq!(main.kind, ServiceKind::Codex);
        assert_eq!(
            main.endpoint,
            Some(endpoint(
                "https://gateway/v1",
                Some("gateway-key"),
                &[("X-Gw-Key", "gw")]
            ))
        );
        let fast = settings.fast_service().unwrap();
        assert_eq!(fast.kind, ServiceKind::OpenAi);
        assert_eq!(
            fast.endpoint,
            Some(endpoint("http://127.0.0.1:8080/v1", None, &[]))
        );
        assert_eq!(
            fast.extra_body.unwrap()["chat_template_kwargs"]["reasoning_effort"],
            "xhigh"
        );
        assert_eq!(settings.fast_model.as_deref(), Some("qwen4"));
        // Saving writes the new structure and drops every flat key.
        save(root.file(), &settings).unwrap();
        let json: Value = serde_json::from_slice(&fs::read(root.file()).unwrap()).unwrap();
        for key in LEGACY_KEYS {
            assert!(json.get(*key).is_none(), "{key}");
        }
        assert_eq!(json["services"]["main"]["base_url"], "https://gateway/v1");
        assert_eq!(json["future"], true);
        assert_eq!(load(root.file()).unwrap(), settings);

        // Codex on the ChatGPT login with a small model that borrowed openai_*.
        fs::write(
            root.file(),
            r#"{"openai_base_url":"http://main/v1","openai_api_key":"k","fast_provider":"openai"}"#,
        )
        .unwrap();
        let settings = load(root.file()).unwrap();
        assert_eq!(settings.main_service().endpoint, None);
        assert_eq!(
            settings.fast_service().unwrap().endpoint,
            Some(endpoint("http://main/v1", Some("k"), &[]))
        );
        // A direct main service.
        fs::write(
            root.file(),
            r#"{"provider":"openai","openai_base_url":"http://m/v1"}"#,
        )
        .unwrap();
        let main = load(root.file()).unwrap().main_service();
        assert_eq!(main.kind, ServiceKind::OpenAi);
        assert_eq!(main.endpoint.unwrap().base_url, "http://m/v1");
        // A Codex small model next to a direct main service used ChatGPT.
        fs::write(
            root.file(),
            r#"{"provider":"openai","openai_base_url":"http://m/v1","fast_provider":"codex"}"#,
        )
        .unwrap();
        let fast = load(root.file()).unwrap().fast_service().unwrap();
        assert_eq!((fast.kind, fast.endpoint), (ServiceKind::Codex, None));
        // Invalid values are still rejected; `services` wins over flat keys.
        fs::write(root.file(), r#"{"provider":"something-else"}"#).unwrap();
        assert!(load(root.file()).is_err());
        fs::write(
            root.file(),
            r#"{"provider":"openai","services":{"main":{"kind":"codex"}}}"#,
        )
        .unwrap();
        assert_eq!(
            load(root.file()).unwrap().main_service().kind,
            ServiceKind::Codex
        );
    }

    #[test]
    fn hint_settings_round_trip_and_default_to_off() {
        let root = TestRoot::new();
        let mut settings = load(root.file()).unwrap();
        assert!(!settings.auto_quick_answer);
        assert_eq!(settings.quick_reasoning_effort, None);
        settings.auto_quick_answer = true;
        settings.quick_reasoning_effort = Some("inherit".into());
        save(root.file(), &settings).unwrap();
        assert_eq!(load(root.file()).unwrap(), settings);
        let json: Value = serde_json::from_slice(&fs::read(root.file()).unwrap()).unwrap();
        assert_eq!(json["auto_quick_answer"], true);
        assert_eq!(json["quick_reasoning_effort"], "inherit");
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
