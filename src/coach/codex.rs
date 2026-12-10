//! A bounded, non-interactive Codex CLI adapter.
//!
//! Local execution tools are disabled, native filesystem access stays read-only
//! with no approvals, and Windows forbids this CLI process from creating children.
//! Pathless host tools may edit only the current request's private notebook draft.
//! The CLI can still expose a denied apply-patch tool; this is not advertised as
//! a universal model-tool allowlist. External ChatGPT auth is supplied only over
//! a private pipe to an ephemeral in-memory auth store; it is never copied to disk.

pub mod provider;
#[path = "codex/streaming.rs"]
mod streaming;
use super::provider::{AgentEvent as CodexEvent, AgentReply as CodexReply, ModelOption};

use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

const VERIFIED_VERSIONS: &[&str] = &[
    "codex-cli 0.153.4",
    "codex-cli 0.154.0-alpha.6.2",
    // Checked against 0.154.0-alpha.6.2: app-server requests and responses
    // used here are unchanged (only optional fields were added), every
    // disabled feature still exists, and bundled models use only the tool
    // modes merge_model_catalogs accepts.
    "codex-cli 0.167.0-alpha.3.2",
];

fn verified_client_version(output: &str) -> Option<&str> {
    let version = output.trim();
    VERIFIED_VERSIONS
        .contains(&version)
        .then(|| version.strip_prefix("codex-cli ").unwrap())
}
const MAX_PROMPT_BYTES: usize = 256 * 1024;
const MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_LINE_BYTES: usize = 1024 * 1024;
const MAX_ANSWER_BYTES: usize = 128 * 1024;
const MAX_ITEMS: usize = 512;
const MAX_CATALOG_BYTES: usize = 2 * 1024 * 1024;
const MODEL_CATALOG_FILENAME: &str = "model-catalog.json";

const DISABLED_FEATURES: &[&str] = &[
    "shell_tool",
    "unified_exec",
    "shell_snapshot",
    "shell_snapshot_v2",
    "apps",
    "plugins",
    "remote_plugin",
    "recommended_plugins",
    "browser_use",
    "browser_use_external",
    "browser_use_full_cdp_access",
    "computer_use",
    "in_app_browser",
    "code_mode",
    "code_mode_host",
    "code_mode_only",
    "code_mode_prewarm",
    "multi_agent",
    "multi_agent_v2",
    "hooks",
    "memories",
    "skill_search",
    "skill_mcp_dependency_install",
    "workspace_dependencies",
    "view_image",
    "image_generation",
    "artifact",
    "goals",
    "sleep_tool",
    "tool_suggest",
    "request_permissions_tool",
    "realtime_conversation",
];

#[derive(Clone, Debug)]
pub struct CodexOptions {
    pub executable: PathBuf,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub fast_mode: bool,
    pub timeout_seconds: u64,
    pub web_search: bool,
    pub notebook: Option<std::sync::Arc<super::notebook::Notebook>>,
    pub state_snapshot: Option<super::state_context::StateSnapshot>,
    /// A model service to use instead of the ChatGPT login.
    pub custom_provider: Option<std::sync::Arc<CustomProvider>>,
}

/// The id under which a custom model service is defined for the Codex child.
const CUSTOM_PROVIDER_ID: &str = "md_coach_gateway";
const CUSTOM_KEY_ENV: &str = "MD_COACH_PROVIDER_KEY";
const CUSTOM_HEADER_ENV: &str = "MD_COACH_PROVIDER_HEADER_";
/// A model service that Codex reaches instead of the ChatGPT login, such as a
/// gateway speaking the Responses API. Only the address goes into Codex's
/// configuration; the key and header values reach the Codex child solely
/// through its environment (`env_key`, `env_http_headers`), so they are never
/// written to disk or shown on a command line.
#[derive(Debug)]
pub struct CustomProvider {
    endpoint: super::endpoint::Endpoint,
}

impl CustomProvider {
    pub fn new(endpoint: super::endpoint::Endpoint) -> Self {
        Self { endpoint }
    }

    /// `-c` overrides that define the service, without any secret.
    fn config_overrides(&self) -> Result<Vec<String>, String> {
        let quote = |text: &str| {
            serde_json::to_string(text).map_err(|_| "无法编码自定义渠道配置。".to_owned())
        };
        let prefix = format!("model_providers.{CUSTOM_PROVIDER_ID}");
        let mut settings = vec![
            format!("{prefix}.name={}", quote("md-coach gateway")?),
            format!("{prefix}.base_url={}", quote(self.endpoint.base_url())?),
            format!("{prefix}.wire_api=\"responses\""),
            format!("{prefix}.requires_openai_auth=false"),
        ];
        if self.endpoint.api_key().is_some() {
            settings.push(format!("{prefix}.env_key={}", quote(CUSTOM_KEY_ENV)?));
        }
        if !self.endpoint.headers().is_empty() {
            let mut table = Vec::new();
            for (index, (name, _)) in self.endpoint.headers().iter().enumerate() {
                table.push(format!(
                    "{} = {}",
                    quote(name)?,
                    quote(&format!("{CUSTOM_HEADER_ENV}{index}"))?
                ));
            }
            settings.push(format!(
                "{prefix}.env_http_headers={{ {} }}",
                table.join(", ")
            ));
        }
        Ok(settings)
    }

    /// Variables carrying the secrets, added only to the Codex child.
    fn environment(&self) -> Vec<(OsString, OsString)> {
        let mut variables = Vec::new();
        if let Some(key) = self.endpoint.api_key() {
            variables.push((CUSTOM_KEY_ENV.into(), key.into()));
        }
        for (index, (_, value)) in self.endpoint.headers().iter().enumerate() {
            variables.push((format!("{CUSTOM_HEADER_ENV}{index}").into(), value.into()));
        }
        variables
    }

    /// Every secret value, for disk audits and error redaction.
    fn secrets(&self) -> Vec<&[u8]> {
        self.endpoint.secrets()
    }

    /// Distinguishes services and credentials without revealing them, so a
    /// duel's context is never handed to a different service or key.
    fn identity(&self) -> String {
        format!("custom:{}", self.endpoint.identity())
    }
}

/// Read bundled metadata under the same Windows Job restriction as a run, then
/// merge a version-matching local models_cache.json if available. No refresh,
/// model request, auth-file read, or user-config write is performed.
pub fn available_models(executable: &Path) -> Result<Vec<ModelOption>, String> {
    if !executable.is_absolute() || !executable.is_file() {
        return Err("找不到配置的 Codex 可执行文件。".into());
    }
    let scratch = ScratchDir::new(&std::env::temp_dir())?;
    let environment = child_environment(std::env::vars_os());
    let cancel = AtomicBool::new(false);
    let catalog = local_model_catalog(
        executable,
        &scratch.path,
        &environment,
        Instant::now() + Duration::from_secs(15),
        &cancel,
    )?;
    model_options(&catalog)
}

/// Validate an explicit selection against its model's own advertised settings.
/// When the model is unspecified, reasoning/fast overrides are not inferred.
pub fn validate_model_settings(
    models: &[ModelOption],
    model: Option<&str>,
    reasoning_effort: Option<&str>,
    fast_mode: bool,
) -> Result<(), String> {
    let model = model.filter(|value| !value.trim().is_empty());
    let effort = reasoning_effort.filter(|value| !value.trim().is_empty());
    let Some(id) = model else {
        return if effort.is_some() || fast_mode {
            Err("请先选择模型，再设置推理强度或快速模式。".into())
        } else {
            Ok(())
        };
    };
    let selected = models
        .iter()
        .find(|entry| entry.id == id)
        .ok_or_else(|| "所选模型不在本地可选模型目录中。".to_owned())?;
    if effort.is_some_and(|effort| {
        !selected
            .reasoning_efforts
            .iter()
            .any(|supported| supported == effort)
    }) {
        return Err("所选模型不支持该推理强度。".into());
    }
    if fast_mode && !selected.supports_fast {
        return Err("所选模型未提供快速模式。".into());
    }
    Ok(())
}

pub use streaming::Conversation;

/// Run on an application worker, never on the GUI event thread.
///
/// `working_dir` may be used as a scratch parent only if it has no project
/// ancestor. Otherwise a fresh system-temporary directory is used. The actual
/// CLI working directory is always a new, empty directory, not the game or repo.
pub fn run(
    prompt: &str,
    working_dir: &Path,
    options: &CodexOptions,
    cancel: &AtomicBool,
    mut on_event: impl FnMut(CodexEvent),
) -> Result<CodexReply, String> {
    run_request(prompt, working_dir, options, cancel, None, &mut on_event)
}

/// Continue the same duel's isolated Codex thread. The owner drops this handle
/// when that duel ends; credentials remain ephemeral for every subprocess.
pub fn run_in_conversation(
    prompt: &str,
    working_dir: &Path,
    options: &CodexOptions,
    cancel: &AtomicBool,
    conversation: &Conversation,
    mut on_event: impl FnMut(CodexEvent),
) -> Result<CodexReply, String> {
    run_request(
        prompt,
        working_dir,
        options,
        cancel,
        Some(conversation),
        &mut on_event,
    )
}

fn run_request(
    prompt: &str,
    working_dir: &Path,
    options: &CodexOptions,
    cancel: &AtomicBool,
    conversation: Option<&Conversation>,
    on_event: &mut impl FnMut(CodexEvent),
) -> Result<CodexReply, String> {
    if cancel.load(Ordering::Acquire) {
        return Err("已取消分析。".into());
    }
    if prompt.trim().is_empty() || prompt.len() > MAX_PROMPT_BYTES {
        return Err("分析输入为空或超过大小限制。".into());
    }
    if !(1..=1800).contains(&options.timeout_seconds) {
        return Err("分析超时必须在 1 到 1800 秒之间。".into());
    }
    if !options.executable.is_absolute() || !options.executable.is_file() {
        return Err("找不到配置的 Codex 可执行文件。".into());
    }
    let deadline = Instant::now() + Duration::from_secs(options.timeout_seconds);
    if let Some(conversation) = conversation {
        return streaming::run_conversation(
            prompt,
            working_dir,
            options,
            deadline,
            cancel,
            conversation,
            on_event,
        );
    }
    let mut scratch = ScratchDir::new(working_dir)?;
    let environment = child_environment(std::env::vars_os());
    on_event(CodexEvent::Status("正在检查 Codex 隔离环境…".into()));
    prepare_catalog(&mut scratch, options, &environment, deadline, cancel)?;
    streaming::run_app_server(
        prompt,
        &scratch.path,
        options,
        &environment,
        deadline,
        cancel,
        on_event,
    )
}

fn prepare_catalog(
    scratch: &mut ScratchDir,
    options: &CodexOptions,
    environment: &[(OsString, OsString)],
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let catalog = local_model_catalog(
        &options.executable,
        &scratch.path,
        environment,
        deadline,
        cancel,
    )?;
    validate_model_settings(
        &model_options(&catalog)?,
        options.model.as_deref(),
        options.reasoning_effort.as_deref(),
        options.fast_mode,
    )?;
    let catalog_bytes =
        serde_json::to_vec(&catalog).map_err(|_| "无法编码本地模型目录。".to_owned())?;
    let direct_catalog = direct_model_catalog(&catalog_bytes, options.custom_provider.is_some())?;
    if scratch.owns_model_catalog {
        // This exact file was created by this handle, and the previous server
        // has exited before the serialized conversation can start another turn.
        std::fs::remove_file(scratch.path.join(MODEL_CATALOG_FILENAME))
            .map_err(|_| "无法更新本局模型目录。".to_owned())?;
        scratch.owns_model_catalog = false;
    }
    scratch.write_model_catalog(&direct_catalog)
}

/// Identity of one installed CLI build: a Codex update replaces the file and
/// therefore changes this key, which discards the cached probe results.
#[derive(Clone, PartialEq, Eq)]
struct ExecutableIdentity {
    path: PathBuf,
    modified: Option<std::time::SystemTime>,
    len: u64,
}

impl ExecutableIdentity {
    fn of(executable: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(executable).ok()?;
        Some(Self {
            path: executable.to_owned(),
            modified: metadata.modified().ok(),
            len: metadata.len(),
        })
    }
}

/// The verified client version and bundled model metadata of one CLI build.
/// Both come from child processes whose output is fixed for that build, so
/// only the first request after a start or a Codex update has to launch them.
#[derive(Default)]
struct ProbeCache(std::sync::Mutex<Option<(ExecutableIdentity, String, Value)>>);

impl ProbeCache {
    fn get_or_probe(
        &self,
        identity: Option<ExecutableIdentity>,
        probe: impl FnOnce() -> Result<(String, Value), String>,
    ) -> Result<(String, Value), String> {
        if let Some(identity) = &identity {
            let slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((cached, version, bundled)) = slot.as_ref() {
                if cached == identity {
                    return Ok((version.clone(), bundled.clone()));
                }
            }
        }
        // Failures are never cached: the next request probes again.
        let (version, bundled) = probe()?;
        if let Some(identity) = identity {
            *self.0.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((identity, version.clone(), bundled.clone()));
        }
        Ok((version, bundled))
    }
}

static PROBES: std::sync::LazyLock<ProbeCache> = std::sync::LazyLock::new(ProbeCache::default);

fn local_model_catalog(
    executable: &Path,
    cwd: &Path,
    environment: &[(OsString, OsString)],
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<Value, String> {
    let (client_version, bundled) = PROBES
        .get_or_probe(ExecutableIdentity::of(executable), || {
            probe_bundled_catalog(executable, cwd, environment, deadline, cancel)
        })?;
    // The user's models_cache.json can change while the assistant runs; it is a
    // small local file, so it is read for every request and never cached here.
    merge_model_catalogs(bundled, cached_model_catalog(&client_version))
}

fn probe_bundled_catalog(
    executable: &Path,
    cwd: &Path,
    environment: &[(OsString, OsString)],
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<(String, Value), String> {
    let mut version_bytes = Vec::new();
    execute(
        executable,
        &["--version".into()],
        cwd,
        environment,
        &[],
        deadline,
        cancel,
        |chunk| {
            if version_bytes.len() + chunk.len() > 4096 {
                return Err("Codex 版本检查输出异常。".into());
            }
            version_bytes.extend_from_slice(chunk);
            Ok(())
        },
    )?;
    let version =
        std::str::from_utf8(&version_bytes).map_err(|_| "Codex 版本检查输出无效。".to_owned())?;
    let client_version = verified_client_version(version).ok_or_else(|| {
        "当前 Codex CLI 版本尚未验证隔离配置；支持 0.153.4、0.154.0-alpha.6.2 或 0.167.0-alpha.3.2，未启动模型分析。".to_owned()
    })?;
    let mut bundled = Vec::new();
    // --bundled explicitly skips remote refresh. Do not replace this with plain
    // `debug models`, which may refresh metadata over the network.
    execute(
        executable,
        &["debug".into(), "models".into(), "--bundled".into()],
        cwd,
        environment,
        &[],
        deadline,
        cancel,
        |chunk| {
            if bundled.len() + chunk.len() > MAX_CATALOG_BYTES {
                return Err("Codex 内置模型目录超过大小限制。".into());
            }
            bundled.extend_from_slice(chunk);
            Ok(())
        },
    )?;
    let bundled: Value =
        serde_json::from_slice(&bundled).map_err(|_| "Codex 内置模型目录格式无效。".to_owned())?;
    Ok((client_version.to_owned(), bundled))
}

fn cached_model_catalog(client_version: &str) -> Option<Value> {
    use std::io::Read;
    let home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE").map(|path| PathBuf::from(path).join(".codex"))
        })?;
    // This is model metadata only, never auth.json/config.toml or account data.
    let path = home.join("models_cache.json");
    let metadata = std::fs::symlink_metadata(&path).ok()?;
    if !metadata.file_type().is_file() || metadata.len() > MAX_CATALOG_BYTES as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_CATALOG_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_CATALOG_BYTES {
        return None;
    }
    usable_cached_catalog(serde_json::from_slice(&bytes).ok()?, client_version)
}

fn usable_cached_catalog(cache: Value, client_version: &str) -> Option<Value> {
    if cache.get("client_version").and_then(Value::as_str) != Some(client_version) {
        return None;
    }
    let models = cache.get("models")?.as_array()?;
    if models.is_empty() || models.len() > 128 {
        return None;
    }
    // Do not forward cache headers, etags, timestamps or any other top-level
    // metadata into the per-run model catalog or the public ModelOption list.
    Some(serde_json::json!({"models": models}))
}

fn valid_model_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | ':'))
}

fn merge_model_catalogs(mut bundled: Value, cached: Option<Value>) -> Result<Value, String> {
    let models = bundled
        .get_mut("models")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| "Codex 模型目录格式未被验证。".to_owned())?;
    if models.is_empty() || models.len() > 128 {
        return Err("Codex 模型数量超出已验证范围。".into());
    }
    let mut indices = BTreeMap::new();
    for (index, model) in models.iter().enumerate() {
        let id = model
            .get("slug")
            .and_then(Value::as_str)
            .filter(|id| valid_model_id(id))
            .ok_or_else(|| "Codex 模型条目名称无效。".to_owned())?;
        if indices.insert(id.to_owned(), index).is_some() {
            return Err("Codex 模型目录包含重复名称。".into());
        }
    }
    if let Some(cached) = cached {
        if let Some(entries) = cached.get("models").and_then(Value::as_array) {
            for entry in entries {
                let Some(object) = entry.as_object() else {
                    continue;
                };
                let Some(id) = object
                    .get("slug")
                    .and_then(Value::as_str)
                    .filter(|id| valid_model_id(id))
                else {
                    continue;
                };
                if let Some(index) = indices.get(id).copied() {
                    let target = models[index]
                        .as_object_mut()
                        .ok_or_else(|| "Codex 模型条目无效。".to_owned())?;
                    for (key, value) in object {
                        target.insert(key.clone(), value.clone());
                    }
                } else {
                    if models.len() >= 128 {
                        return Err("Codex 合并模型数量超过限制。".into());
                    }
                    indices.insert(id.to_owned(), models.len());
                    models.push(entry.clone());
                }
            }
        }
    }
    Ok(bundled)
}

fn model_options(catalog: &Value) -> Result<Vec<ModelOption>, String> {
    let models = catalog
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| "Codex 模型目录格式无效。".to_owned())?;
    let mut options = Vec::new();
    for (index, model) in models.iter().enumerate() {
        if model.get("visibility").and_then(Value::as_str) != Some("list") {
            continue;
        }
        let Some(id) = model
            .get("slug")
            .and_then(Value::as_str)
            .filter(|id| valid_model_id(id))
        else {
            continue;
        };
        let label = model
            .get("display_name")
            .and_then(Value::as_str)
            .map(clean_text)
            .filter(|label| !label.trim().is_empty())
            .unwrap_or_else(|| id.to_owned())
            .chars()
            .take(80)
            .collect();
        let mut efforts = Vec::new();
        if let Some(levels) = model
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
        {
            for level in levels {
                let Some(effort) = level
                    .get("effort")
                    .and_then(Value::as_str)
                    .filter(|effort| valid_effort(effort))
                else {
                    continue;
                };
                if !efforts.iter().any(|existing| existing == effort) {
                    efforts.push(effort.to_owned());
                }
            }
        }
        let default = model
            .get("default_reasoning_level")
            .and_then(Value::as_str)
            .filter(|effort| efforts.iter().any(|supported| supported == effort))
            .map(str::to_owned);
        let supports_fast = model
            .get("service_tiers")
            .and_then(Value::as_array)
            .is_some_and(|tiers| {
                tiers.iter().any(|tier| {
                    matches!(
                        tier.get("id").and_then(Value::as_str),
                        Some("priority" | "fast")
                    )
                })
            });
        let priority = model
            .get("priority")
            .and_then(Value::as_i64)
            .unwrap_or(i64::MAX);
        options.push((
            priority,
            index,
            ModelOption {
                id: id.to_owned(),
                label,
                reasoning_efforts: efforts,
                default_reasoning_effort: default,
                supports_fast,
            },
        ));
    }
    options.sort_by_key(|(priority, index, _)| (*priority, *index));
    if options.is_empty() {
        return Err("本地模型目录没有可供用户选择的模型。".into());
    }
    Ok(options.into_iter().map(|(_, _, option)| option).collect())
}

fn valid_effort(effort: &str) -> bool {
    !effort.is_empty()
        && effort.len() <= 32
        && effort
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
}

fn build_args(options: &CodexOptions, cwd: &Path) -> Result<Vec<OsString>, String> {
    let mut args: Vec<OsString> = [
        "exec",
        "--json",
        "--ephemeral",
        "--ignore-user-config",
        "--ignore-rules",
        "--strict-config",
        "--skip-git-repo-check",
        "--color",
        "never",
        "--sandbox",
        "read-only",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    for setting in [
        "approval_policy=\"never\"",
        "forced_login_method=\"chatgpt\"",
        "mcp_servers={}",
        "project_doc_max_bytes=0",
        "project_doc_fallback_filenames=[]",
        "agents.enabled=false",
        "history.persistence=\"none\"",
        "hide_agent_reasoning=true",
        "show_raw_agent_reasoning=false",
        "model_reasoning_summary=\"none\"",
        "tools.update_plan.enabled=false",
        "tools.experimental_request_user_input.enabled=false",
        "analytics.enabled=false",
        "suppress_unstable_features_warning=true",
    ] {
        args.push("-c".into());
        args.push(setting.into());
    }
    // Use canonical request IDs. The official CLI schema accepts `default` and
    // `priority`; the documented legacy `fast` alias maps to `priority`.
    args.push("-c".into());
    args.push(
        if options.fast_mode {
            "service_tier=\"priority\""
        } else {
            "service_tier=\"default\""
        }
        .into(),
    );
    if let Some(effort) = options
        .reasoning_effort
        .as_deref()
        .filter(|effort| !effort.trim().is_empty())
    {
        if !valid_effort(effort) {
            return Err("推理强度参数格式无效。".into());
        }
        let quoted =
            serde_json::to_string(effort).map_err(|_| "无法编码推理强度参数。".to_owned())?;
        args.push("-c".into());
        args.push(format!("model_reasoning_effort={quoted}").into());
    }
    args.push("-c".into());
    args.push(
        if options.web_search {
            "web_search=\"live\""
        } else {
            "web_search=\"disabled\""
        }
        .into(),
    );
    for feature in DISABLED_FEATURES {
        args.push("--disable".into());
        args.push((*feature).into());
    }
    args.push("--enable".into());
    args.push("skip_host_skill_discovery".into());
    let catalog_path = cwd.join(MODEL_CATALOG_FILENAME);
    let catalog_path = catalog_path
        .to_str()
        .ok_or_else(|| "模型目录路径不是可用的 Unicode 路径。".to_owned())?;
    let quoted_path =
        serde_json::to_string(catalog_path).map_err(|_| "无法编码本次模型目录路径。".to_owned())?;
    args.push("-c".into());
    args.push(format!("model_catalog_json={quoted_path}").into());
    args.push("--cd".into());
    args.push(cwd.as_os_str().to_owned());
    if let Some(model) = options.model.as_deref().filter(|s| !s.trim().is_empty()) {
        args.push("--model".into());
        args.push(model.into());
    }
    args.push("-".into());
    Ok(args)
}

/// `custom_service` also turns off the lite Responses format, in which the
/// OpenAI backend adds hosted tools such as web search itself; a custom
/// service only receives the tools that Codex lists in the request.
fn direct_model_catalog(bytes: &[u8], custom_service: bool) -> Result<Vec<u8>, String> {
    if bytes.len() > MAX_CATALOG_BYTES {
        return Err("Codex 内置模型目录超过大小限制。".into());
    }
    let mut catalog: Value = serde_json::from_slice(bytes)
        .map_err(|_| "Codex 内置模型目录不是有效 JSON。".to_owned())?;
    let models = catalog
        .get_mut("models")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| "Codex 内置模型目录格式未被验证。".to_owned())?;
    if models.is_empty() || models.len() > 128 {
        return Err("Codex 内置模型数量超出已验证范围。".into());
    }
    let mut slugs = BTreeSet::new();
    for model in models {
        let model = model
            .as_object_mut()
            .ok_or_else(|| "Codex 模型条目格式无效。".to_owned())?;
        let slug = model
            .get("slug")
            .and_then(Value::as_str)
            .filter(|slug| !slug.is_empty() && slug.len() <= 128)
            .ok_or_else(|| "Codex 模型条目缺少有效名称。".to_owned())?;
        if !slugs.insert(slug.to_owned()) {
            return Err("Codex 模型目录包含重复名称。".into());
        }
        if model
            .get("tool_mode")
            .is_some_and(|mode| !mode.is_null() && mode.as_str() != Some("code_mode_only"))
        {
            return Err("Codex 内置模型包含未验证的工具模式。".into());
        }
        // Change only these four tool-capability fields (plus the request format
        // for a custom service, below). Model IDs, base
        // instructions, reasoning defaults and every other field stay intact.
        model.insert("tool_mode".into(), Value::Null);
        model.insert("node_repl_disabled".into(), Value::Bool(true));
        model.insert("apply_patch_tool_type".into(), Value::Null);
        model.insert(
            "experimental_supported_tools".into(),
            Value::Array(Vec::new()),
        );
        if custom_service && model.contains_key("use_responses_lite") {
            model.insert("use_responses_lite".into(), Value::Bool(false));
        }
    }
    serde_json::to_vec(&catalog).map_err(|_| "无法生成本次受限模型目录。".to_owned())
}

fn child_environment(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    const ALLOWED: &[&str] = &[
        "SYSTEMROOT",
        "WINDIR",
        "SYSTEMDRIVE",
        "COMSPEC",
        "PATH",
        "PATHEXT",
        "TEMP",
        "TMP",
        "USERPROFILE",
        "HOMEDRIVE",
        "HOMEPATH",
        "HOME",
        "LOCALAPPDATA",
        "APPDATA",
        "PROGRAMDATA",
        "ALLUSERSPROFILE",
        "CODEX_HOME",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "CURL_CA_BUNDLE",
    ];
    let mut result: Vec<_> = vars
        .into_iter()
        .filter(|(key, _)| ALLOWED.contains(&key.to_string_lossy().to_ascii_uppercase().as_str()))
        .collect();
    // No CODEX_THREAD_ID, app IPC capabilities, MCP overrides, OPENAI_API_KEY,
    // RUST_LOG, or another running task's process context is forwarded.
    result.push(("NO_COLOR".into(), "1".into()));
    result.push(("TERM".into(), "dumb".into()));
    result.push(("CODEX_NON_INTERACTIVE".into(), "1".into()));
    result.sort_by_key(|(key, _)| key.to_string_lossy().to_ascii_uppercase());
    result
}

struct ScratchDir {
    path: PathBuf,
    owns_model_catalog: bool,
}

impl ScratchDir {
    fn new(preferred: &Path) -> Result<Self, String> {
        let fallback = std::env::temp_dir()
            .canonicalize()
            .map_err(|_| "找不到系统临时目录。".to_owned())?;
        // Resolve junctions before ancestry checks, so an apparently independent
        // path cannot lead back into a configured repository.
        let base = preferred
            .canonicalize()
            .ok()
            .filter(|path| path.is_dir() && !has_project_ancestor(path))
            .unwrap_or(fallback);
        if has_project_ancestor(&base) {
            return Err("找不到不继承项目配置的独立分析目录。".into());
        }
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| "系统时间不可用。".to_owned())?
            .as_nanos();
        for _ in 0..16 {
            let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!(
                "md-state-coach-{}-{now}-{sequence}",
                std::process::id()
            ));
            match std::fs::create_dir(&path) {
                Ok(()) => {
                    return Ok(Self {
                        path,
                        owns_model_catalog: false,
                    })
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return Err("无法创建独立分析目录。".into()),
            }
        }
        Err("无法分配独立分析目录。".into())
    }

    fn write_model_catalog(&mut self, bytes: &[u8]) -> Result<(), String> {
        use std::io::Write;
        let path = self.path.join(MODEL_CATALOG_FILENAME);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|_| "无法创建本次受限模型目录。".to_owned())?;
        self.owns_model_catalog = true;
        file.write_all(bytes)
            .map_err(|_| "无法写入本次受限模型目录。".to_owned())
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        if self.owns_model_catalog {
            // This exact file was create_new'd by this invocation. Never touch
            // CODEX_HOME/models_cache.json, user config or an existing catalog.
            let _ = std::fs::remove_file(self.path.join(MODEL_CATALOG_FILENAME));
        }
        // Remove only the directory we created and only if it is empty. Never
        // recursively delete unknown files or any caller-owned directory.
        let _ = std::fs::remove_dir(&self.path);
    }
}

fn has_project_ancestor(path: &Path) -> bool {
    let user_config = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(|home| PathBuf::from(home).join(".codex")))
        .map(|home| home.join("config.toml"))
        .and_then(|path| path.canonicalize().ok());
    path.ancestors().any(|parent| {
        let config = parent.join(".codex").join("config.toml");
        parent.join(".git").exists()
            || (config.is_file() && config.canonicalize().ok().as_ref() != user_config.as_ref())
    })
}

#[derive(Default)]
struct Message {
    text: String,
}

#[derive(Default)]
struct EventDecoder {
    messages: BTreeMap<String, Message>,
    hidden_ids: BTreeSet<String>,
    last_completed: Option<String>,
    turn_completed: bool,
    failed: bool,
    web_search_completed: bool,
}

impl EventDecoder {
    fn line(&mut self, line: &[u8], emit: &mut impl FnMut(CodexEvent)) -> Result<(), String> {
        if line.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        if line.len() > MAX_LINE_BYTES {
            return Err("Codex 单条事件超过输出限制。".into());
        }
        let value: Value = serde_json::from_slice(line)
            .map_err(|_| "Codex 返回了无效的 JSON 事件，未保存分析。".to_owned())?;
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match kind {
            "thread.started" => emit(CodexEvent::Status("Codex 已连接，正在分析…".into())),
            "turn.started" => {
                self.turn_completed = false;
                self.last_completed = None;
                self.messages.clear();
                self.hidden_ids.clear();
                emit(CodexEvent::Status("正在分析已知对局信息…".into()));
            }
            "turn.completed" => self.turn_completed = true,
            "turn.failed" | "error" => {
                self.failed = true;
                return Err(protocol_error(&value));
            }
            "item.started" | "item.updated" | "item.completed" => {
                let Some(item) = value.get("item") else {
                    return Ok(());
                };
                let item_kind = item.get("type").and_then(Value::as_str).unwrap_or_default();
                let id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("assistant");
                if item_kind == "error" {
                    self.failed = true;
                    return Err(protocol_error(item));
                }
                if item_kind == "warning" {
                    // A protocol warning is not a tool invocation. Its payload
                    // can contain internal diagnostics and is never displayed.
                    emit(CodexEvent::Status(
                        "Codex 返回运行提示，正在等待分析结果…".into(),
                    ));
                    return Ok(());
                }
                if item_kind == "web_search" {
                    let reported_error = item.get("error").is_some_and(|error| !error.is_null());
                    let completed_status = item.get("status").is_none_or(|status| {
                        status.as_str().is_some_and(|status| {
                            matches!(status, "completed" | "success" | "succeeded")
                        })
                    });
                    if kind == "item.completed" && completed_status && !reported_error {
                        self.web_search_completed = true;
                        emit(CodexEvent::Status("网页检索完成，继续分析…".into()));
                    } else if kind != "item.completed" {
                        emit(CodexEvent::Status("正在检索公开网页资料…".into()));
                    } else {
                        emit(CodexEvent::Status("本次网页检索未取得成功证据。".into()));
                    }
                    return Ok(());
                }
                if !matches!(
                    item_kind,
                    "" | "reasoning"
                        | "agent_message"
                        | "assistant_message"
                        | "web_search"
                        | "plan"
                        | "todo_list"
                ) {
                    return Err(unsupported_item_error(item_kind));
                }
                if item_kind == "reasoning" || is_analysis(item) || is_analysis(&value) {
                    self.hidden_ids.insert(id.to_owned());
                    return Ok(());
                }
                match item_kind {
                    "agent_message" | "assistant_message" => {
                        if self.hidden_ids.contains(id) {
                            return Ok(());
                        }
                        if self.messages.len() >= MAX_ITEMS && !self.messages.contains_key(id) {
                            return Err("Codex 消息数量超过限制。".into());
                        }
                        let message = self.messages.entry(id.to_owned()).or_default();
                        if let Some(text) = item.get("text").and_then(Value::as_str) {
                            if text.len() > MAX_ANSWER_BYTES {
                                return Err("Codex 回答超过大小限制。".into());
                            }
                            message.text = text.to_owned();
                        } else if let Some(delta) = item.get("delta").and_then(Value::as_str) {
                            append_bounded(&mut message.text, delta)?;
                        }
                        let visible = clean_text(&message.text);
                        if !visible.trim().is_empty() {
                            emit(CodexEvent::AssistantText(visible.clone()));
                        }
                        if kind == "item.completed" && !visible.trim().is_empty() {
                            self.last_completed = Some(visible);
                        }
                    }
                    "plan" | "todo_list" => emit(CodexEvent::Status("正在整理分析步骤…".into())),
                    "" => {}
                    _ => return Err(unsupported_item_error(item_kind)),
                }
            }
            "item.delta" | "agent_message.delta" | "agent_message_delta" => {
                if is_analysis(&value) {
                    return Ok(());
                }
                let id = value
                    .get("item_id")
                    .or_else(|| value.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("assistant");
                // An untyped item delta is accepted only after an assistant item
                // established its identity. Reasoning deltas can never create one.
                if self.hidden_ids.contains(id) {
                    return Ok(());
                }
                if let Some(message) = self.messages.get_mut(id) {
                    if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                        append_bounded(&mut message.text, delta)?;
                        let visible = clean_text(&message.text);
                        if !visible.trim().is_empty() {
                            emit(CodexEvent::AssistantText(visible));
                        }
                    }
                }
            }
            _ => {} // Usage, heartbeats and unknown metadata never become UI text.
        }
        Ok(())
    }

    fn finish(self) -> Result<String, String> {
        if self.failed || !self.turn_completed {
            return Err("Codex 未确认分析完成，未保存部分结果。".into());
        }
        self.last_completed
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| "Codex 没有返回完成的助手回答，未保存结果。".into())
    }
}

fn protocol_error(container: &Value) -> String {
    let detail = container
        .get("error")
        .filter(|value| value.is_object())
        .unwrap_or(container);
    let code = detail
        .get("code")
        .or_else(|| container.get("code"))
        .and_then(|code| {
            let code = match code {
                Value::String(code) => code.clone(),
                Value::Number(code) => code.to_string(),
                _ => return None,
            };
            if code.is_empty()
                || code.len() > 64
                || !code
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
                || sensitive_start(&code).is_some()
            {
                None
            } else {
                Some(code)
            }
        });
    let message = detail
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| container.get("message").and_then(Value::as_str))
        .or_else(|| container.get("error").and_then(Value::as_str))
        .unwrap_or("未提供可显示的诊断消息。");
    let message = redact_diagnostic(message);
    let prefix = code.map_or_else(
        || "Codex 协议错误（error）".to_owned(),
        |code| format!("Codex 协议错误（{code}）"),
    );
    format!("{prefix}：{message}").chars().take(400).collect()
}

/// Keep an actionable prefix, then discard the entire remainder when credential
/// or header material begins. This intentionally favors over-redaction over
/// trying to infer where an opaque multi-line secret ends.
fn redact_diagnostic(message: &str) -> String {
    let clean = clean_text(message);
    let safe = match sensitive_start(&clean) {
        Some(index) => format!(
            "{}[认证信息或请求头及后续内容已隐藏]",
            clean[..index].trim_end()
        ),
        None => clean,
    };
    if safe.trim().is_empty() {
        "未提供可显示的诊断消息。".into()
    } else {
        safe.chars().take(400).collect()
    }
}

fn sensitive_start(text: &str) -> Option<usize> {
    let lower = text.to_ascii_lowercase();
    let mut earliest = None;
    for marker in [
        "authorization",
        "bearer",
        "api-key",
        "api_key",
        "apikey",
        "access_token",
        "refresh_token",
        "id_token",
        "session_token",
        "client_secret",
        "password",
        "cookie",
        "headers",
        "x-auth-token",
        "x-goog-api-key",
        "credential=",
        "credential:",
    ] {
        if let Some(index) = lower.find(marker) {
            earliest = Some(earliest.map_or(index, |old: usize| old.min(index)));
        }
    }
    for prefix in ["sk-", "sess-", "ghp_", "github_pat_", "xoxb-", "xoxp-"] {
        for (index, _) in lower.match_indices(prefix) {
            let boundary = index == 0
                || !lower[..index]
                    .chars()
                    .next_back()
                    .is_some_and(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'));
            if boundary {
                earliest = Some(earliest.map_or(index, |old: usize| old.min(index)));
            }
        }
    }
    // Do not surface serialized header/body objects embedded inside a message.
    for (index, _) in text.match_indices('{') {
        if text[index + 1..].trim_start().starts_with('"') {
            earliest = Some(earliest.map_or(index, |old: usize| old.min(index)));
        }
    }
    // Raw HTTP header blocks need not contain an authorization header to be
    // inappropriate UI diagnostics. Drop from the first recognized header line.
    let mut offset = 0;
    for line in lower.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if [
            "content-type:",
            "content-length:",
            "user-agent:",
            "accept:",
            "host:",
            "date:",
            "connection:",
            "server:",
            "location:",
        ]
        .iter()
        .any(|header| trimmed.starts_with(header))
        {
            earliest = Some(earliest.map_or(offset, |old: usize| old.min(offset)));
        }
        offset += line.len();
    }
    let mut start = None;
    let mut inspect = |start: usize, end: usize| {
        let token = &text[start..end];
        let lower = token.to_ascii_lowercase();
        let jwt = token.starts_with("eyJ") && token.matches('.').count() >= 2 && token.len() >= 24;
        let prefixed = lower.starts_with("sk-")
            || lower.starts_with("sess-")
            || lower.starts_with("ghp_")
            || lower.starts_with("github_pat_")
            || lower.starts_with("xoxb-")
            || lower.starts_with("xoxp-");
        let opaque = token.len() >= 48;
        if jwt || prefixed || opaque {
            earliest = Some(earliest.map_or(start, |old| old.min(start)));
        }
    };
    for (index, ch) in text.char_indices() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '+' | '/' | '=') {
            start.get_or_insert(index);
        } else if let Some(begin) = start.take() {
            inspect(begin, index);
        }
    }
    if let Some(begin) = start {
        inspect(begin, text.len());
    }
    earliest
}

fn unsupported_item_error(item_kind: &str) -> String {
    let identifier: String = item_kind
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
        .take(48)
        .collect();
    let identifier = if identifier.is_empty() {
        "unknown"
    } else {
        &identifier
    };
    format!("检测到未允许的事件类型（{identifier}），本次分析已停止且不会保存。")
}

fn append_bounded(text: &mut String, delta: &str) -> Result<(), String> {
    if text.len() + delta.len() > MAX_ANSWER_BYTES {
        return Err("Codex 回答超过大小限制。".into());
    }
    text.push_str(delta);
    Ok(())
}

fn is_analysis(value: &Value) -> bool {
    ["channel", "phase"].iter().any(|key| {
        value
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|channel| matches!(channel, "analysis" | "reasoning"))
    }) || value
        .get("role")
        .and_then(Value::as_str)
        .is_some_and(|role| role != "assistant")
}

#[cfg(test)]
fn consume_jsonl(
    chunk: &[u8],
    pending: &mut Vec<u8>,
    decoder: &mut EventDecoder,
    emit: &mut impl FnMut(CodexEvent),
) -> Result<(), String> {
    for part in chunk.split_inclusive(|byte| *byte == b'\n') {
        if pending.len() + part.len() > MAX_LINE_BYTES {
            return Err("Codex 单条事件超过输出限制。".into());
        }
        pending.extend_from_slice(part);
        if part.last() == Some(&b'\n') {
            decoder.line(pending, emit)?;
            pending.clear();
        }
    }
    Ok(())
}

fn clean_text(text: &str) -> String {
    // Explicit reasoning blocks are never displayed, including unfinished ones
    // during incremental updates. Actual CLI reasoning events are filtered above.
    let lower = text.to_ascii_lowercase();
    let mut without_reasoning = String::new();
    let mut cursor = 0;
    let mut hidden_tags = Vec::new();
    while cursor < text.len() {
        let remaining = &lower[cursor..];
        let mut marker = None;
        for (tag, name, opening) in [
            ("<analysis>", "analysis", true),
            ("</analysis>", "analysis", false),
            ("<reasoning>", "reasoning", true),
            ("</reasoning>", "reasoning", false),
            ("<think>", "think", true),
            ("</think>", "think", false),
        ] {
            if remaining.starts_with(tag) {
                marker = Some((tag.len(), name, opening));
                break;
            }
        }
        if let Some((length, name, opening)) = marker {
            if opening {
                hidden_tags.push(name);
            } else if hidden_tags.last() == Some(&name) {
                hidden_tags.pop();
            }
            cursor += length;
        } else {
            let ch = text[cursor..].chars().next().unwrap();
            if hidden_tags.is_empty() {
                without_reasoning.push(ch);
            }
            cursor += ch.len_utf8();
        }
    }
    let mut output = String::new();
    let mut escape = 0u8; // 1 ESC, 2 CSI, 3 string, 4 string-ESC
    for ch in without_reasoning.chars() {
        match escape {
            1 => {
                escape = match ch {
                    '[' => 2,
                    ']' | 'P' | '^' | '_' | 'X' => 3,
                    _ => 0,
                }
            }
            2 => {
                if ('\u{40}'..='\u{7e}').contains(&ch) {
                    escape = 0;
                }
            }
            3 => match ch {
                '\u{7}' | '\u{9c}' => escape = 0,
                '\u{1b}' => escape = 4,
                _ => {}
            },
            4 => {
                escape = if ch == '\\' || ch == '\u{7}' || ch == '\u{9c}' {
                    0
                } else if ch == '\u{1b}' {
                    4
                } else {
                    3
                }
            }
            _ => match ch {
                '\u{1b}' => escape = 1,
                '\u{9b}' => escape = 2,
                '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => escape = 3,
                '\n' => output.push('\n'),
                '\t' => output.push_str("    "),
                '\u{61c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{206f}' => {}
                ch if ch.is_control() => {}
                ch => output.push(ch),
            },
        }
    }
    output
}

#[cfg(all(windows, target_pointer_width = "64"))]
// The process boundary deliberately keeps inherited environment, input and output policy explicit.
#[allow(clippy::too_many_arguments)]
fn execute(
    executable: &Path,
    args: &[OsString],
    cwd: &Path,
    environment: &[(OsString, OsString)],
    input: &[u8],
    deadline: Instant,
    cancel: &AtomicBool,
    mut output: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    use std::io::{Read, Write};
    use std::sync::atomic::AtomicUsize;
    use std::sync::{mpsc, Arc};

    enum PipeEvent {
        Out(Vec<u8>),
        Err(Vec<u8>),
        End(bool),
        Failed,
        Limit,
        InputFailed,
    }
    let mut child = native::Child::spawn(executable, args, cwd, environment)?;
    let (sender, receiver) = mpsc::sync_channel(32);
    let total = Arc::new(AtomicUsize::new(0));
    for (mut file, stderr) in [
        (child.stdout.take().unwrap(), false),
        (child.stderr.take().unwrap(), true),
    ] {
        let sender = sender.clone();
        let total = total.clone();
        std::thread::spawn(move || {
            let mut buffer = [0u8; 4096];
            loop {
                match file.read(&mut buffer) {
                    Ok(0) => {
                        let _ = sender.send(PipeEvent::End(stderr));
                        break;
                    }
                    Ok(n) => {
                        if total.fetch_add(n, Ordering::Relaxed) + n > MAX_OUTPUT_BYTES {
                            let _ = sender.send(PipeEvent::Limit);
                            break;
                        }
                        let event = if stderr {
                            PipeEvent::Err(buffer[..n].to_vec())
                        } else {
                            PipeEvent::Out(buffer[..n].to_vec())
                        };
                        if sender.send(event).is_err() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        let _ = sender.send(PipeEvent::Failed);
                        break;
                    }
                }
            }
        });
    }
    let mut stdin = child.stdin.take().unwrap();
    let prompt = input.to_vec();
    let input_sender = sender.clone();
    std::thread::spawn(move || {
        if stdin.write_all(&prompt).is_err() {
            let _ = input_sender.send(PipeEvent::InputFailed);
        }
        // Dropping the pipe delivers EOF; the prompt never appears in argv.
    });
    drop(sender);

    let mut stdout_ended = false;
    let mut stderr_ended = false;
    let mut stderr_tail = Vec::new();
    let mut exit_code = None;
    let mut input_failed = false;
    loop {
        if cancel.load(Ordering::Acquire) {
            child.terminate();
            return Err("已取消分析。".into());
        }
        if Instant::now() >= deadline {
            child.terminate();
            return Err("Codex 分析超时，已终止本次隔离进程。".into());
        }
        match receiver.recv_timeout(Duration::from_millis(50)) {
            Ok(PipeEvent::Out(bytes)) => output(&bytes)?,
            Ok(PipeEvent::Err(bytes)) => {
                stderr_tail.extend_from_slice(&bytes);
                if stderr_tail.len() > 16384 {
                    stderr_tail.drain(..stderr_tail.len() - 16384);
                }
            }
            Ok(PipeEvent::End(true)) => stderr_ended = true,
            Ok(PipeEvent::End(false)) => stdout_ended = true,
            Ok(PipeEvent::InputFailed) => input_failed = true,
            Ok(PipeEvent::Limit) => return Err("Codex 输出超过限制，已停止本次分析。".into()),
            Ok(PipeEvent::Failed) => return Err("无法完整读取 Codex 输出，未保存分析。".into()),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                stdout_ended = true;
                stderr_ended = true;
            }
        }
        if exit_code.is_none() {
            exit_code = child.try_wait()?;
        }
        if exit_code.is_some() && stdout_ended && stderr_ended {
            break;
        }
    }
    if exit_code != Some(0) {
        return Err(classify_process_error(
            exit_code.unwrap_or(u32::MAX),
            &stderr_tail,
        ));
    }
    if input_failed {
        return Err("Codex 输入未完整送达，未保存分析。".into());
    }
    Ok(())
}

#[cfg(not(all(windows, target_pointer_width = "64")))]
fn execute(
    _executable: &Path,
    _args: &[OsString],
    _cwd: &Path,
    _environment: &[(OsString, OsString)],
    _input: &[u8],
    _deadline: Instant,
    _cancel: &AtomicBool,
    _output: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    Err("隔离的 Codex 分析目前仅支持 64 位 Windows。".into())
}

fn classify_process_error(code: u32, stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    // Return fixed messages only: CLI stderr may contain paths or internal logs.
    let detail = if text.contains("unknown feature")
        || text.contains("unknown field")
        || text.contains("unexpected argument")
        || text.contains("error loading config")
    {
        "当前 CLI 拒绝隔离配置；不会自动放宽限制"
    } else if text.contains("not logged in")
        || text.contains("authentication")
        || text.contains("unauthorized")
    {
        "请在 Codex 中确认 ChatGPT 登录状态"
    } else if text.contains("usage_limit")
        || text.contains("rate limit")
        || text.contains("quota exceeded")
    {
        "当前账户使用额度或速率受限"
    } else if text.contains("1816") || text.contains("spawn") || text.contains("job object") {
        "CLI 可能需要被隔离策略禁止的子进程；不会自动放宽限制"
    } else {
        "请检查 CLI、网络及账户状态；隔离限制保持启用"
    };
    format!("Codex 未成功完成（退出码 {code}）：{detail}。")
}

#[cfg(all(windows, target_pointer_width = "64"))]
mod native {
    use super::*;
    use std::ffi::c_void;
    use std::fs::File;
    use std::mem::{size_of, zeroed};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::ptr;

    type Handle = *mut c_void;
    const CREATE_SUSPENDED: u32 = 0x00000004;
    const CREATE_UNICODE_ENVIRONMENT: u32 = 0x00000400;
    const EXTENDED_STARTUPINFO_PRESENT: u32 = 0x00080000;
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    const JOB_OBJECT_LIMIT_ACTIVE_PROCESS: u32 = 0x00000008;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x00002000;
    const STARTF_USESTDHANDLES: u32 = 0x00000100;
    const PROC_THREAD_ATTRIBUTE_HANDLE_LIST: usize = 0x00020002;

    #[repr(C)]
    struct SecurityAttributes {
        length: u32,
        descriptor: *mut c_void,
        inherit: i32,
    }
    #[repr(C)]
    struct StartupInfo {
        cb: u32,
        reserved: *mut u16,
        desktop: *mut u16,
        title: *mut u16,
        x: u32,
        y: u32,
        x_size: u32,
        y_size: u32,
        x_count: u32,
        y_count: u32,
        fill_attribute: u32,
        flags: u32,
        show_window: u16,
        reserved_bytes: u16,
        reserved_ptr: *mut u8,
        stdin: Handle,
        stdout: Handle,
        stderr: Handle,
    }
    #[repr(C)]
    struct StartupInfoEx {
        info: StartupInfo,
        attributes: *mut c_void,
    }
    #[repr(C)]
    struct ProcessInformation {
        process: Handle,
        thread: Handle,
        pid: u32,
        tid: u32,
    }
    #[repr(C)]
    struct BasicLimits {
        process_time: i64,
        job_time: i64,
        flags: u32,
        min_working_set: usize,
        max_working_set: usize,
        active_processes: u32,
        affinity: usize,
        priority: u32,
        scheduling: u32,
    }
    #[repr(C)]
    struct ExtendedLimits {
        basic: BasicLimits,
        io: [u64; 6],
        process_memory: usize,
        job_memory: usize,
        peak_process_memory: usize,
        peak_job_memory: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CloseHandle(handle: Handle) -> i32;
        fn GetLastError() -> u32;
        fn CreatePipe(
            read: *mut Handle,
            write: *mut Handle,
            security: *mut SecurityAttributes,
            size: u32,
        ) -> i32;
        fn SetHandleInformation(handle: Handle, mask: u32, flags: u32) -> i32;
        fn CreateJobObjectW(security: *mut SecurityAttributes, name: *const u16) -> Handle;
        fn SetInformationJobObject(
            job: Handle,
            class: i32,
            information: *const c_void,
            length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn TerminateJobObject(job: Handle, code: u32) -> i32;
        fn TerminateProcess(process: Handle, code: u32) -> i32;
        fn InitializeProcThreadAttributeList(
            list: *mut c_void,
            count: u32,
            flags: u32,
            size: *mut usize,
        ) -> i32;
        fn UpdateProcThreadAttribute(
            list: *mut c_void,
            flags: u32,
            attribute: usize,
            value: *mut c_void,
            size: usize,
            previous: *mut c_void,
            returned: *mut usize,
        ) -> i32;
        fn DeleteProcThreadAttributeList(list: *mut c_void);
        fn CreateProcessW(
            application: *const u16,
            command: *mut u16,
            process_security: *mut SecurityAttributes,
            thread_security: *mut SecurityAttributes,
            inherit: i32,
            flags: u32,
            environment: *mut c_void,
            cwd: *const u16,
            startup: *mut StartupInfo,
            information: *mut ProcessInformation,
        ) -> i32;
        fn ResumeThread(thread: Handle) -> u32;
        fn WaitForSingleObject(handle: Handle, millis: u32) -> u32;
        fn GetExitCodeProcess(process: Handle, code: *mut u32) -> i32;
    }

    struct OwnedHandle(Handle);
    impl OwnedHandle {
        fn new(raw: Handle, operation: &str) -> Result<Self, String> {
            if raw.is_null() || raw as isize == -1 {
                Err(os_error(operation))
            } else {
                Ok(Self(raw))
            }
        }
        fn into_file(self) -> File {
            let raw = self.0;
            std::mem::forget(self);
            // SAFETY: the uniquely owned pipe handle is transferred to File.
            unsafe { File::from_raw_handle(raw) }
        }
    }
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
    struct AttributeList {
        storage: Vec<usize>,
    }
    impl AttributeList {
        fn new(handles: &mut [Handle]) -> Result<Self, String> {
            let mut bytes = 0usize;
            unsafe {
                InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut bytes);
            }
            if bytes == 0 || bytes > 65536 {
                return Err("无法分配进程句柄隔离列表。".into());
            }
            let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
            if unsafe {
                InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), 1, 0, &mut bytes)
            } == 0
            {
                return Err(os_error("初始化句柄隔离"));
            }
            let mut list = Self { storage };
            if unsafe {
                UpdateProcThreadAttribute(
                    list.as_mut_ptr(),
                    0,
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                    handles.as_mut_ptr().cast(),
                    std::mem::size_of_val(handles),
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            } == 0
            {
                return Err(os_error("限制继承句柄"));
            }
            Ok(list)
        }
        fn as_mut_ptr(&mut self) -> *mut c_void {
            self.storage.as_mut_ptr().cast()
        }
    }
    impl Drop for AttributeList {
        fn drop(&mut self) {
            unsafe {
                DeleteProcThreadAttributeList(self.as_mut_ptr());
            }
        }
    }

    pub(super) struct Child {
        process: OwnedHandle,
        job: OwnedHandle,
        pub(super) stdin: Option<File>,
        pub(super) stdout: Option<File>,
        pub(super) stderr: Option<File>,
    }

    impl Child {
        pub(super) fn spawn(
            executable: &Path,
            args: &[OsString],
            cwd: &Path,
            environment: &[(OsString, OsString)],
        ) -> Result<Self, String> {
            let job = OwnedHandle::new(
                unsafe { CreateJobObjectW(ptr::null_mut(), ptr::null()) },
                "创建隔离 Job",
            )?;
            // SAFETY: repr(C) structures match JOBOBJECT_EXTENDED_LIMIT_INFORMATION.
            let mut limits: ExtendedLimits = unsafe { zeroed() };
            limits.basic.flags =
                JOB_OBJECT_LIMIT_ACTIVE_PROCESS | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            limits.basic.active_processes = 1;
            if unsafe {
                SetInformationJobObject(
                    job.0,
                    9,
                    (&limits as *const ExtendedLimits).cast(),
                    size_of::<ExtendedLimits>() as u32,
                )
            } == 0
            {
                return Err(os_error("启用禁止子进程和退出清理限制"));
            }
            let (input_read, input_write) = pipe()?;
            let (output_read, output_write) = pipe()?;
            let (error_read, error_write) = pipe()?;
            for handle in [&input_write, &output_read, &error_read] {
                if unsafe { SetHandleInformation(handle.0, 1, 0) } == 0 {
                    return Err(os_error("移除父端句柄继承"));
                }
            }
            let mut inherited = [input_read.0, output_write.0, error_write.0];
            let mut attributes = AttributeList::new(&mut inherited)?;
            let mut startup: StartupInfoEx = unsafe { zeroed() };
            startup.info.cb = size_of::<StartupInfoEx>() as u32;
            startup.info.flags = STARTF_USESTDHANDLES;
            startup.info.stdin = input_read.0;
            startup.info.stdout = output_write.0;
            startup.info.stderr = error_write.0;
            startup.attributes = attributes.as_mut_ptr();
            let application = nul_terminated(executable.as_os_str())?;
            let cwd = nul_terminated(cwd.as_os_str())?;
            let mut command = quote_argument(executable.as_os_str())?;
            for arg in args {
                command.push(u16::from(b' '));
                command.extend(quote_argument(arg)?);
            }
            command.push(0);
            if command.len() > 32767 {
                return Err("Codex 命令参数超过 Windows 限制。".into());
            }
            let mut environment_block = Vec::new();
            for (key, value) in environment {
                let mut row = nul_terminated(key)?;
                row.pop();
                environment_block.extend(row);
                environment_block.push(u16::from(b'='));
                environment_block.extend(nul_terminated(value)?);
            }
            environment_block.push(0);
            if environment_block.len() > 262144 {
                return Err("Codex 子进程环境超过限制。".into());
            }
            let mut information: ProcessInformation = unsafe { zeroed() };
            // Start suspended: no code runs before the Job restriction is applied.
            let created = unsafe {
                CreateProcessW(
                    application.as_ptr(),
                    command.as_mut_ptr(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    1,
                    CREATE_SUSPENDED
                        | CREATE_NO_WINDOW
                        | CREATE_UNICODE_ENVIRONMENT
                        | EXTENDED_STARTUPINFO_PRESENT,
                    environment_block.as_mut_ptr().cast(),
                    cwd.as_ptr(),
                    &mut startup.info,
                    &mut information,
                )
            };
            if created == 0 {
                return Err(os_error("启动隔离 Codex 进程"));
            }
            let process = OwnedHandle::new(information.process, "获取 Codex 进程句柄")?;
            let thread = match OwnedHandle::new(information.thread, "获取 Codex 线程句柄") {
                Ok(thread) => thread,
                Err(error) => {
                    unsafe {
                        TerminateProcess(process.0, 1);
                        WaitForSingleObject(process.0, 5000);
                    }
                    return Err(error);
                }
            };
            if unsafe { AssignProcessToJobObject(job.0, process.0) } == 0 {
                let error = os_error("应用单进程隔离限制");
                unsafe {
                    TerminateProcess(process.0, 1);
                    WaitForSingleObject(process.0, 5000);
                }
                return Err(error);
            }
            if unsafe { ResumeThread(thread.0) } == u32::MAX {
                let error = os_error("恢复已隔离 Codex 进程");
                unsafe {
                    TerminateJobObject(job.0, 1);
                    WaitForSingleObject(process.0, 5000);
                }
                return Err(error);
            }
            drop(input_read);
            drop(output_write);
            drop(error_write);
            Ok(Self {
                process,
                job,
                stdin: Some(input_write.into_file()),
                stdout: Some(output_read.into_file()),
                stderr: Some(error_read.into_file()),
            })
        }

        pub(super) fn try_wait(&self) -> Result<Option<u32>, String> {
            match unsafe { WaitForSingleObject(self.process.0, 0) } {
                258 => Ok(None), // WAIT_TIMEOUT
                0 => {
                    let mut code = 0;
                    if unsafe { GetExitCodeProcess(self.process.0, &mut code) } == 0 {
                        return Err(os_error("读取 Codex 退出状态"));
                    }
                    Ok(Some(code))
                }
                _ => Err(os_error("等待 Codex 进程")),
            }
        }
        pub(super) fn terminate(&self) {
            unsafe {
                if TerminateJobObject(self.job.0, 1) == 0 {
                    TerminateProcess(self.process.0, 1);
                }
                WaitForSingleObject(self.process.0, 5000);
            }
        }
    }
    impl Drop for Child {
        fn drop(&mut self) {
            // Only this invocation's Job/process handles are used; never search
            // for or terminate unrelated Codex processes by name or reused PID.
            if !matches!(self.try_wait(), Ok(Some(_))) {
                self.terminate();
            }
            // Closing the Job also kills any member left by an abnormal exit.
        }
    }

    fn pipe() -> Result<(OwnedHandle, OwnedHandle), String> {
        let mut security = SecurityAttributes {
            length: size_of::<SecurityAttributes>() as u32,
            descriptor: ptr::null_mut(),
            inherit: 1,
        };
        let mut read = ptr::null_mut();
        let mut write = ptr::null_mut();
        if unsafe { CreatePipe(&mut read, &mut write, &mut security, 0) } == 0 {
            return Err(os_error("创建 Codex 通信管道"));
        }
        Ok((
            OwnedHandle::new(read, "获取管道读取句柄")?,
            OwnedHandle::new(write, "获取管道写入句柄")?,
        ))
    }
    fn nul_terminated(value: &OsStr) -> Result<Vec<u16>, String> {
        let mut value: Vec<_> = value.encode_wide().collect();
        if value.contains(&0) {
            return Err("Codex 参数包含无效的空字符。".into());
        }
        value.push(0);
        Ok(value)
    }
    fn quote_argument(value: &OsStr) -> Result<Vec<u16>, String> {
        let mut raw = nul_terminated(value)?;
        raw.pop();
        let mut result = vec![u16::from(b'"')];
        let mut slashes = 0;
        for ch in raw {
            if ch == u16::from(b'\\') {
                slashes += 1;
                continue;
            }
            if ch == u16::from(b'"') {
                result.extend(std::iter::repeat_n(u16::from(b'\\'), slashes * 2 + 1));
            } else {
                result.extend(std::iter::repeat_n(u16::from(b'\\'), slashes));
            }
            result.push(ch);
            slashes = 0;
        }
        result.extend(std::iter::repeat_n(u16::from(b'\\'), slashes * 2));
        result.push(u16::from(b'"'));
        Ok(result)
    }
    fn os_error(operation: &str) -> String {
        let code = unsafe { GetLastError() };
        format!("{operation}失败（Windows 错误 {code}）；未放宽隔离限制。")
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn command_arguments_preserve_quotes_and_trailing_slashes() {
            let quoted = quote_argument(OsStr::new("a b\\\"c\\")).unwrap();
            assert_eq!(String::from_utf16(&quoted).unwrap(), "\"a b\\\\\\\"c\\\\\"");
        }
        #[test]
        fn native_layout_and_job_limits_are_explicit() {
            assert_eq!(size_of::<ExtendedLimits>(), 144);
            assert_eq!(size_of::<StartupInfo>(), 104);
            assert_eq!(size_of::<StartupInfoEx>(), 112);
            assert_eq!(
                JOB_OBJECT_LIMIT_ACTIVE_PROCESS | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                0x2008
            );
        }

        #[test]
        fn isolation_child_helper() {
            let Ok(role) = std::env::var("MD_COACH_TEST_CHILD") else {
                return;
            };
            match role.as_str() {
                "deny_spawn" => {
                    let cmd = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
                        .join("System32")
                        .join("cmd.exe");
                    let attempt = std::process::Command::new(cmd)
                        .args(["/C", "exit", "0"])
                        .status();
                    assert!(
                        attempt.is_err(),
                        "the one-process Job must deny descendants"
                    );
                    println!("descendant-denied");
                }
                "wait" => std::thread::sleep(Duration::from_secs(10)),
                "finish" => {
                    use std::io::Read;
                    let mut input = Vec::new();
                    std::io::stdin().read_to_end(&mut input).unwrap();
                    assert_eq!(input, b"isolated-handle-fixture");
                    eprintln!("synthetic-stderr-finished");
                    println!("synthetic-stdout-finished");
                }
                _ => panic!("unknown offline helper role"),
            }
        }

        fn helper_environment(role: &str) -> Vec<(OsString, OsString)> {
            let mut environment = child_environment(std::env::vars_os());
            environment.push(("MD_COACH_TEST_CHILD".into(), role.into()));
            environment.sort_by_key(|(key, _)| key.to_string_lossy().to_ascii_uppercase());
            environment
        }

        fn helper_args() -> Vec<OsString> {
            [
                "--exact",
                "coach::codex::native::tests::isolation_child_helper",
                "--nocapture",
                "--test-threads=1",
            ]
            .into_iter()
            .map(OsString::from)
            .collect()
        }

        #[test]
        fn job_object_rejects_descendant_process_creation() {
            let mut output = Vec::new();
            execute(
                &std::env::current_exe().unwrap(),
                &helper_args(),
                &std::env::temp_dir(),
                &helper_environment("deny_spawn"),
                &[],
                Instant::now() + Duration::from_secs(5),
                &AtomicBool::new(false),
                |chunk| {
                    output.extend_from_slice(chunk);
                    Ok(())
                },
            )
            .unwrap();
            assert!(String::from_utf8_lossy(&output).contains("descendant-denied"));
        }

        #[test]
        fn child_lifecycle_does_not_signal_or_close_independent_control_events() {
            use crate::coach::platform::{control_receiver, send_control, TrayEvent};
            use std::io::{Read, Write};
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            // A fresh 32-character nonce key cannot equal the GUI's 20-character
            // project-path key. This test never touches the real app signals.
            let key = format!(
                "{:016x}{:016x}",
                nonce as u64,
                (nonce >> 64) as u64 ^ u64::from(std::process::id())
            );
            let signals = control_receiver(&key).unwrap();
            assert_eq!(signals.poll(), None);
            let executable = std::env::current_exe().unwrap();
            let environment = helper_environment("finish");

            for iteration in 0..24 {
                if iteration % 2 == 0 {
                    let mut child = Child::spawn(
                        &executable,
                        &helper_args(),
                        &std::env::temp_dir(),
                        &environment,
                    )
                    .unwrap();
                    assert_eq!(signals.poll(), None, "signal during child creation");
                    let mut stdin = child.stdin.take().unwrap();
                    stdin.write_all(b"isolated-handle-fixture").unwrap();
                    drop(stdin);
                    let mut stdout = child.stdout.take().unwrap();
                    let mut stderr = child.stderr.take().unwrap();
                    let mut out = Vec::new();
                    let mut err = Vec::new();
                    stdout.read_to_end(&mut out).unwrap();
                    stderr.read_to_end(&mut err).unwrap();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    loop {
                        assert_eq!(signals.poll(), None, "signal while child exits");
                        if let Some(code) = child.try_wait().unwrap() {
                            assert_eq!(code, 0);
                            break;
                        }
                        assert!(Instant::now() < deadline);
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    assert!(String::from_utf8_lossy(&out).contains("synthetic-stdout-finished"));
                    assert!(String::from_utf8_lossy(&err).contains("synthetic-stderr-finished"));
                    drop(stdout);
                    drop(stderr);
                    drop(child); // process + anonymous Job, after all pipe owners
                } else {
                    execute(
                        &executable,
                        &helper_args(),
                        &std::env::temp_dir(),
                        &environment,
                        b"isolated-handle-fixture",
                        Instant::now() + Duration::from_secs(5),
                        &AtomicBool::new(false),
                        |_| {
                            assert_eq!(signals.poll(), None);
                            Ok(())
                        },
                    )
                    .unwrap();
                }
                for _ in 0..8 {
                    assert_eq!(
                        signals.poll(),
                        None,
                        "spurious event after cleanup {iteration}"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
                // Also prove the receiver handles still refer to their intended
                // event objects rather than invalid/reused waitable handles.
                for event in [TrayEvent::Show, TrayEvent::Hide, TrayEvent::Exit] {
                    assert!(send_control(&key, event));
                    assert_eq!(signals.poll(), Some(event));
                    assert_eq!(signals.poll(), None);
                }
            }
            drop(signals);
            assert!(!send_control(&key, TrayEvent::Exit));
        }

        #[test]
        fn timeout_stops_the_owned_job_without_a_model_request() {
            let result = execute(
                &std::env::current_exe().unwrap(),
                &helper_args(),
                &std::env::temp_dir(),
                &helper_environment("wait"),
                &[],
                Instant::now() + Duration::from_millis(200),
                &AtomicBool::new(false),
                |_| Ok(()),
            );
            assert!(result.unwrap_err().contains("超时"));
        }

        #[test]
        fn cancellation_stops_the_owned_job_without_a_model_request() {
            let cancel = AtomicBool::new(false);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    std::thread::sleep(Duration::from_millis(200));
                    cancel.store(true, Ordering::Release);
                });
                let result = execute(
                    &std::env::current_exe().unwrap(),
                    &helper_args(),
                    &std::env::temp_dir(),
                    &helper_environment("wait"),
                    &[],
                    Instant::now() + Duration::from_secs(5),
                    &cancel,
                    |_| Ok(()),
                );
                assert!(result.unwrap_err().contains("取消"));
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> CodexOptions {
        CodexOptions {
            custom_provider: None,
            executable: PathBuf::from("codex.exe"),
            model: None,
            reasoning_effort: None,
            fast_mode: false,
            timeout_seconds: 120,
            web_search: true,
            notebook: None,
            state_snapshot: None,
        }
    }
    fn event(
        decoder: &mut EventDecoder,
        text: &str,
        output: &mut Vec<CodexEvent>,
    ) -> Result<(), String> {
        decoder.line(text.as_bytes(), &mut |item| output.push(item))
    }

    #[test]
    fn dangerous_capabilities_are_explicitly_disabled_without_forcing_a_model() {
        let args = build_args(&options(), Path::new("scratch")).unwrap();
        let args: Vec<_> = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        for required in [
            "--ignore-user-config",
            "--ignore-rules",
            "--ephemeral",
            "read-only",
            "approval_policy=\"never\"",
            "mcp_servers={}",
            "project_doc_max_bytes=0",
            "web_search=\"live\"",
        ] {
            assert!(args.iter().any(|arg| arg == required));
        }
        for feature in [
            "shell_tool",
            "unified_exec",
            "apps",
            "plugins",
            "computer_use",
            "browser_use",
            "multi_agent",
            "hooks",
            "memories",
            "code_mode_host",
        ] {
            assert!(args
                .windows(2)
                .any(|pair| pair[0] == "--disable" && pair[1] == feature));
        }
        assert!(!args
            .iter()
            .any(|arg| arg == "--model" || arg.contains("dangerously")));
        assert_eq!(args.last().unwrap(), "-");
    }

    #[test]
    fn explicit_model_and_disabled_web_search_are_separate_arguments() {
        let mut options = options();
        options.model = Some("user-selected-model".into());
        options.web_search = false;
        let args = build_args(&options, Path::new("scratch")).unwrap();
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--model" && pair[1] == "user-selected-model"));
        assert!(args.iter().any(|arg| arg == "web_search=\"disabled\""));
    }

    #[test]
    fn real_reasoning_and_fast_flags_are_explicit_cli_overrides() {
        let mut options = options();
        options.model = Some("gpt-6-astra".into());
        options.reasoning_effort = Some("ultra".into());
        options.fast_mode = true;
        let args = build_args(&options, Path::new("scratch")).unwrap();
        assert!(args
            .iter()
            .any(|arg| arg == "model_reasoning_effort=\"ultra\""));
        assert!(args.iter().any(|arg| arg == "service_tier=\"priority\""));
        assert!(!args.iter().any(|arg| arg == "service_tier=\"default\""));
        options.fast_mode = false;
        options.reasoning_effort = None;
        let args = build_args(&options, Path::new("scratch")).unwrap();
        assert!(args.iter().any(|arg| arg == "service_tier=\"default\""));
        assert!(!args
            .iter()
            .any(|arg| arg.to_string_lossy().starts_with("model_reasoning_effort=")));
        options.reasoning_effort = Some("high\" -c unsafe=true".into());
        assert!(build_args(&options, Path::new("scratch")).is_err());
    }

    #[test]
    fn build_probes_run_once_per_executable_identity_and_failures_are_not_cached() {
        let cache = ProbeCache::default();
        let identity = |len| {
            Some(ExecutableIdentity {
                path: PathBuf::from("codex.exe"),
                modified: None,
                len,
            })
        };
        let mut runs = 0;
        let mut probe = |cache: &ProbeCache, id, result: Result<&str, &str>| {
            cache.get_or_probe(id, || {
                runs += 1;
                result
                    .map(|version| (version.to_owned(), serde_json::json!({"models":[version]})))
                    .map_err(str::to_owned)
            })
        };
        assert!(probe(&cache, identity(1), Err("暂时失败")).is_err());
        assert_eq!(probe(&cache, identity(1), Ok("a")).unwrap().0, "a");
        assert_eq!(probe(&cache, identity(1), Ok("ignored")).unwrap().0, "a");
        // An updated executable is probed again and replaces the old entry.
        let updated = probe(&cache, identity(2), Ok("b")).unwrap();
        assert_eq!(
            (updated.0.as_str(), &updated.1["models"][0]),
            ("b", &serde_json::json!("b"))
        );
        assert_eq!(probe(&cache, identity(1), Ok("c")).unwrap().0, "c");
        // An unreadable executable has no identity and is never cached.
        assert_eq!(probe(&cache, None, Ok("d")).unwrap().0, "d");
        assert_eq!(probe(&cache, identity(1), Ok("e")).unwrap().0, "c");
        assert_eq!(runs, 5);
    }

    fn selection_fixture() -> Value {
        serde_json::json!({"models":[
            {"slug":"astra","display_name":"Astra","visibility":"list","priority":1,
             "supported_reasoning_levels":[{"effort":"low"},{"effort":"medium"},{"effort":"ultra"}],
             "default_reasoning_level":"medium","service_tiers":[{"id":"priority","name":"Fast"}]},
            {"slug":"luna","visibility":"list","priority":2,
             "supported_reasoning_levels":[{"effort":"low"},{"effort":"max"}],
             "default_reasoning_level":"low","service_tiers":[{"id":"priority"}]},
            {"slug":"spark","visibility":"list","priority":3,
             "supported_reasoning_levels":[{"effort":"high"}],"default_reasoning_level":"high",
             "service_tiers":[]},
            {"slug":"ultrafast-only","visibility":"list","priority":4,
             "service_tiers":[{"id":"ultrafast","name":"Fastest"}]},
            {"slug":"hidden-experimental","visibility":"hide","priority":0,
             "base_instructions":"not exposed"},
            {"slug":"missing-visibility","priority":0}
        ]})
    }

    #[test]
    fn model_choices_filter_hidden_entries_and_keep_per_model_capabilities() {
        let choices = model_options(&selection_fixture()).unwrap();
        assert_eq!(
            choices
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["astra", "luna", "spark", "ultrafast-only"]
        );
        assert_eq!(choices[0].reasoning_efforts, ["low", "medium", "ultra"]);
        assert_eq!(choices[1].reasoning_efforts, ["low", "max"]);
        assert_eq!(
            choices[0].default_reasoning_effort.as_deref(),
            Some("medium")
        );
        assert!(choices[0].supports_fast);
        assert!(!choices[2].supports_fast);
        assert!(!choices[3].supports_fast);
        let encoded = serde_json::to_string(&choices).unwrap();
        assert!(!encoded.contains("hidden-experimental"));
        assert!(!encoded.contains("base_instructions"));
    }

    #[test]
    fn settings_validation_rejects_unsupported_effort_fast_and_unknown_models() {
        let choices = model_options(&selection_fixture()).unwrap();
        assert!(validate_model_settings(&choices, Some("astra"), Some("ultra"), true).is_ok());
        assert!(validate_model_settings(&choices, Some("luna"), Some("ultra"), false).is_err());
        assert!(validate_model_settings(&choices, Some("luna"), Some("max"), false).is_ok());
        assert!(validate_model_settings(&choices, Some("spark"), Some("high"), true).is_err());
        assert!(validate_model_settings(&choices, Some("spark"), Some("high"), false).is_ok());
        assert!(
            validate_model_settings(&choices, Some("hidden-experimental"), None, false).is_err()
        );
        assert!(validate_model_settings(&choices, None, None, false).is_ok());
        assert!(validate_model_settings(&choices, None, Some("low"), false).is_err());
        assert!(validate_model_settings(&choices, None, None, true).is_err());
    }

    #[test]
    fn matching_cache_metadata_overrides_bundle_and_adds_visible_models_without_auth_data() {
        let bundle = serde_json::json!({"models":[
            {"slug":"astra","visibility":"list","default_reasoning_level":"low",
             "supported_reasoning_levels":[{"effort":"low"},{"effort":"medium"}],
             "base_instructions":"keep base","priority":1,"service_tiers":[{"id":"priority"}]},
            {"slug":"hidden-by-cache","visibility":"list","priority":2}
        ]});
        let cache = serde_json::json!({"client_version":"0.153.4","etag":"not exported","fetched_at":"not exported",
        "models":[
            {"slug":"astra","default_reasoning_level":"medium"},
            {"slug":"hidden-by-cache","visibility":"hide"},
            {"slug":"spark","visibility":"list","priority":3,"supported_reasoning_levels":[{"effort":"high"}],"default_reasoning_level":"high","service_tiers":[]}
        ]});
        let merged = merge_model_catalogs(bundle, usable_cached_catalog(cache, "0.153.4")).unwrap();
        assert_eq!(merged["models"][0]["base_instructions"], "keep base");
        assert!(merged.get("etag").is_none());
        assert!(merged.get("fetched_at").is_none());
        let choices = model_options(&merged).unwrap();
        assert_eq!(choices.len(), 2);
        assert_eq!(
            choices[0].default_reasoning_effort.as_deref(),
            Some("medium")
        );
        assert_eq!(choices[1].id, "spark");
        assert!(usable_cached_catalog(
            serde_json::json!({"client_version":"0.100.0","models":[{"slug":"stale"}]}),
            "0.153.4"
        )
        .is_none());
    }

    #[test]
    fn verified_versions_require_exact_builds_and_matching_model_cache() {
        for version in ["0.153.4", "0.154.0-alpha.6.2", "0.167.0-alpha.3.2"] {
            assert_eq!(
                verified_client_version(&format!("codex-cli {version}\r\n")),
                Some(version)
            );
            let cache = serde_json::json!({"client_version":version,"models":[{"slug":"test"}]});
            assert!(usable_cached_catalog(cache.clone(), version).is_some());
            let other = if version == "0.153.4" {
                "0.154.0-alpha.6.2"
            } else {
                "0.153.4"
            };
            assert!(usable_cached_catalog(cache, other).is_none());
        }
        for value in [
            "codex-cli 0.154.0",
            "codex-cli 0.154.0-alpha.6.3",
            "codex-cli 0.154.0-alpha.6.2-modified",
            "codex-cli 0.167.0",
            "codex-cli 0.166.0",
            "codex-cli 0.153.4\nextra",
            "",
        ] {
            assert!(verified_client_version(value).is_none());
        }
    }

    #[test]
    fn bundled_catalog_override_changes_only_four_tool_metadata_fields() {
        let original = serde_json::json!({"models":[
            {"slug":"gpt-6-astra","tool_mode":"code_mode_only","node_repl_disabled":false,
             "apply_patch_tool_type":"freeform","experimental_supported_tools":["clock"],
             "base_instructions":"original instructions\nunchanged", "default_reasoning_level":"medium",
             "model_messages":{"instructions_template":"original template"},"priority":0},
            {"slug":"gpt-5.5","base_instructions":"legacy instructions","default_reasoning_level":"low"}
        ]});
        let modified: Value = serde_json::from_slice(
            &direct_model_catalog(&serde_json::to_vec(&original).unwrap(), false).unwrap(),
        )
        .unwrap();
        let mut expected = original.clone();
        for model in expected["models"].as_array_mut().unwrap() {
            model["tool_mode"] = Value::Null;
            model["node_repl_disabled"] = Value::Bool(true);
            model["apply_patch_tool_type"] = Value::Null;
            model["experimental_supported_tools"] = serde_json::json!([]);
        }
        assert_eq!(modified, expected);
        assert_eq!(modified["models"][0]["slug"], "gpt-6-astra");
        // A custom service gets the full request format, so hosted tools such
        // as web search are listed by Codex instead of added by OpenAI.
        let mut lite = original.clone();
        lite["models"][0]["use_responses_lite"] = Value::Bool(true);
        let bytes = serde_json::to_vec(&lite).unwrap();
        let official: Value =
            serde_json::from_slice(&direct_model_catalog(&bytes, false).unwrap()).unwrap();
        assert_eq!(official["models"][0]["use_responses_lite"], true);
        let custom: Value =
            serde_json::from_slice(&direct_model_catalog(&bytes, true).unwrap()).unwrap();
        assert_eq!(custom["models"][0]["use_responses_lite"], false);
        assert!(custom["models"][1].get("use_responses_lite").is_none());
    }

    #[test]
    fn custom_catalog_is_per_run_and_does_not_enable_a_host_or_change_model() {
        let args = build_args(&options(), Path::new(r"C:\isolated dir\scratch")).unwrap();
        let setting = args
            .iter()
            .map(|arg| arg.to_string_lossy())
            .find(|arg| arg.starts_with("model_catalog_json="))
            .unwrap();
        assert!(setting.contains("model-catalog.json"));
        assert!(!setting.contains("CODEX_HOME"));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--disable" && pair[1] == "code_mode_host"));
        assert!(!args.iter().any(|arg| arg == "--model"));
    }

    fn direct_model_catalog_test(bytes: &[u8]) -> Result<Vec<u8>, String> {
        direct_model_catalog(bytes, false)
    }

    #[test]
    fn malformed_or_unrecognized_model_metadata_fails_closed() {
        assert!(direct_model_catalog_test(br#"{"models":[]}"#).is_err());
        assert!(direct_model_catalog_test(
            br#"{"models":[{"slug":"x","tool_mode":"future_mode"}]}"#
        )
        .is_err());
        assert!(direct_model_catalog_test(br#"{"models":[{"slug":"x"},{"slug":"x"}]}"#).is_err());
    }

    #[test]
    fn scratch_cleanup_only_removes_its_own_model_catalog() {
        let mut scratch = ScratchDir::new(&std::env::temp_dir()).unwrap();
        let directory = scratch.path.clone();
        let file = directory.join(MODEL_CATALOG_FILENAME);
        scratch.write_model_catalog(br#"{"models":[]}"#).unwrap();
        assert!(file.is_file());
        drop(scratch);
        assert!(!file.exists());
        assert!(!directory.exists());
    }

    #[test]
    fn child_environment_keeps_auth_home_but_not_tokens_or_task_capabilities() {
        let vars = child_environment([
            ("CODEX_HOME".into(), "auth-home-path".into()),
            ("CODEX_THREAD_ID".into(), "parent-task".into()),
            ("CODEX_APP_SERVER_URL".into(), "parent-ipc".into()),
            ("OPENAI_API_KEY".into(), "not-forwarded".into()),
            ("RUST_LOG".into(), "trace".into()),
            ("SystemRoot".into(), "system-root".into()),
        ]);
        let names: Vec<_> = vars.iter().map(|(key, _)| key.to_string_lossy()).collect();
        assert!(names.iter().any(|key| key == "CODEX_HOME"));
        for forbidden in [
            "CODEX_THREAD_ID",
            "CODEX_APP_SERVER_URL",
            "OPENAI_API_KEY",
            "RUST_LOG",
        ] {
            assert!(!names.iter().any(|key| key == forbidden));
        }
    }

    #[test]
    fn ignores_reasoning_and_requires_a_completed_answer_and_turn() {
        let mut decoder = EventDecoder::default();
        let mut output = Vec::new();
        event(&mut decoder, r#"{"type":"item.completed","item":{"id":"r","type":"reasoning","text":"private reasoning"}}"#, &mut output).unwrap();
        event(&mut decoder, r#"{"type":"item.completed","item":{"id":"a","type":"agent_message","channel":"analysis","text":"private analysis"}}"#, &mut output).unwrap();
        event(&mut decoder, r#"{"type":"item.completed","item":{"id":"f","type":"agent_message","text":"<analysis>private</analysis>公开建议。"}}"#, &mut output).unwrap();
        event(
            &mut decoder,
            r#"{"type":"turn.completed","usage":{}}"#,
            &mut output,
        )
        .unwrap();
        assert_eq!(decoder.finish().unwrap(), "公开建议。");
        assert_eq!(output, vec![CodexEvent::AssistantText("公开建议。".into())]);
    }

    #[test]
    fn incremental_events_replace_current_text_without_exposing_unknown_deltas() {
        let mut decoder = EventDecoder::default();
        let mut output = Vec::new();
        for line in [
            r#"{"type":"item.delta","item_id":"unknown","delta":"hidden"}"#,
            r#"{"type":"item.started","item":{"id":"a","type":"agent_message","text":"建议"}}"#,
            r#"{"type":"item.delta","item_id":"a","delta":"保留资源。"}"#,
            r#"{"type":"item.completed","item":{"id":"a","type":"agent_message","text":"建议保留资源。"}}"#,
            r#"{"type":"turn.completed"}"#,
        ] {
            event(&mut decoder, line, &mut output).unwrap();
        }
        assert_eq!(
            output[1],
            CodexEvent::AssistantText("建议保留资源。".into())
        );
        assert_eq!(decoder.finish().unwrap(), "建议保留资源。");
    }

    #[test]
    fn refuses_tool_events_partial_turns_and_oversized_lines() {
        let mut decoder = EventDecoder::default();
        assert!(event(&mut decoder, r#"{"type":"item.started","item":{"id":"c","type":"command_execution","command":"ignored"}}"#, &mut Vec::new()).is_err());
        let mut decoder = EventDecoder::default();
        event(&mut decoder, r#"{"type":"item.completed","item":{"id":"f","type":"agent_message","text":"partial"}}"#, &mut Vec::new()).unwrap();
        assert!(decoder.finish().is_err());
        let mut pending = Vec::new();
        assert!(consume_jsonl(
            &vec![b'x'; MAX_LINE_BYTES + 1],
            &mut pending,
            &mut EventDecoder::default(),
            &mut |_| {}
        )
        .is_err());
    }

    #[test]
    fn analysis_metadata_cannot_hide_an_unapproved_tool() {
        assert!(event(&mut EventDecoder::default(), r#"{"type":"item.started","item":{"id":"c","type":"mcp_tool_call","channel":"analysis"}}"#, &mut Vec::new()).is_err());
    }

    #[test]
    fn unknown_item_diagnostics_only_include_a_bounded_ascii_identifier() {
        let mut decoder = EventDecoder::default();
        let error = event(&mut decoder, r#"{"type":"item.completed","item":{"type":"new_protocol_type\u001b[2J\n隐藏","text":"private reasoning","auth":"secret"}}"#, &mut Vec::new()).unwrap_err();
        assert!(error.contains("new_protocol_type2J"));
        assert!(!error.contains("private"));
        assert!(!error.contains("secret"));
        assert!(!error.contains('\u{1b}'));
        assert!(!error.contains('\n'));
        let error = unsupported_item_error(&"x".repeat(100));
        assert!(error.contains(&"x".repeat(48)));
        assert!(!error.contains(&"x".repeat(49)));
    }

    #[test]
    fn protocol_error_items_fail_with_redacted_actionable_diagnostics() {
        let mut decoder = EventDecoder::default();
        let mut output = Vec::new();
        let error = event(&mut decoder, r#"{"type":"item.completed","item":{"type":"error","code":"startup_failed","message":"无法启动工作线程。 Authorization: Bearer super-secret"}}"#, &mut output).unwrap_err();
        assert!(error.contains("协议错误（startup_failed）"));
        assert!(error.contains("无法启动工作线程"));
        assert!(!error.contains("工具"));
        assert!(!error.contains("secret"));
        assert!(output.is_empty());
        assert!(decoder.finish().is_err());
    }

    #[test]
    fn protocol_warning_items_are_metadata_and_never_assistant_text() {
        let mut decoder = EventDecoder::default();
        let mut output = Vec::new();
        event(&mut decoder, r#"{"type":"item.completed","item":{"type":"warning","message":"private diagnostic secret"}}"#, &mut output).unwrap();
        assert_eq!(
            output,
            vec![CodexEvent::Status(
                "Codex 返回运行提示，正在等待分析结果…".into()
            )]
        );
        event(
            &mut decoder,
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"公开回答"}}"#,
            &mut output,
        )
        .unwrap();
        event(&mut decoder, r#"{"type":"turn.completed"}"#, &mut output).unwrap();
        assert_eq!(decoder.finish().unwrap(), "公开回答");
    }

    #[test]
    fn diagnostics_remove_credentials_headers_and_control_sequences() {
        for secret in [
            "Bearer bearer-secret",
            "Authorization: Basic basic-secret",
            "API-key: api-secret",
            "api_key=api-secret",
            "access_token=access-secret",
            "refresh_token=refresh-secret",
            "key=sk-proj-key-secret",
            "sess-session-secret",
            &["eyJtestheader", "testpayload", "testsignature"].join("."),
        ] {
            let result = redact_diagnostic(&format!("网络请求失败。 {secret}\nmore-secret"));
            assert!(result.contains("网络请求失败"));
            assert!(result.contains("已隐藏"));
            assert!(!result.contains("secret"));
        }
        let result = redact_diagnostic(
            "HTTP 连接失败。\nContent-Type: application/json\nprivate-header-value",
        );
        assert!(!result.contains("application/json"));
        assert!(!result.contains("private-header-value"));
        let result = redact_diagnostic("无法启动。\u{1b}[2J\u{202e}\u{0}Windows 错误 1816");
        assert_eq!(result, "无法启动。Windows 错误 1816");
        assert!(
            !redact_diagnostic("错误详情：{\"headers\":{\"secret\":\"value\"}}").contains("value")
        );
    }

    #[test]
    fn protocol_diagnostics_are_bounded_and_handle_nested_errors() {
        let value = serde_json::json!({"type":"turn.failed","error":{"code":1816,"message":"配额不足，禁止创建子进程。"}});
        let result = protocol_error(&value);
        assert!(result.contains("1816"));
        assert!(result.contains("禁止创建子进程"));
        let value =
            serde_json::json!({"code":"sk-proj-code-secret","message":"很长的诊断。".repeat(200)});
        let result = protocol_error(&value);
        assert!(result.chars().count() <= 400);
        assert!(!result.contains("secret"));
    }

    #[test]
    fn only_successful_completed_web_items_prove_retrieval() {
        let mut decoder = EventDecoder::default();
        let mut output = Vec::new();
        event(
            &mut decoder,
            r#"{"type":"item.started","item":{"id":"w","type":"web_search"}}"#,
            &mut output,
        )
        .unwrap();
        assert!(!decoder.web_search_completed);
        event(
            &mut decoder,
            r#"{"type":"item.completed","item":{"id":"w","type":"web_search","status":"failed"}}"#,
            &mut output,
        )
        .unwrap();
        assert!(!decoder.web_search_completed);
        event(&mut decoder, r#"{"type":"item.completed","item":{"id":"w2","type":"web_search","error":{"message":"no access"}}}"#, &mut output).unwrap();
        assert!(!decoder.web_search_completed);
        event(&mut decoder, r#"{"type":"item.completed","item":{"id":"w3","type":"web_search","status":"completed","channel":"analysis","query":"not displayed"}}"#, &mut output).unwrap();
        assert!(decoder.web_search_completed);
        assert!(output
            .iter()
            .all(|event| matches!(event, CodexEvent::Status(_))));
        assert!(output
            .iter()
            .all(|event| !format!("{event:?}").contains("not displayed")));
    }

    #[test]
    fn jsonl_chunk_boundaries_preserve_utf8_and_hide_reasoning_blocks() {
        let data = "{\"type\":\"item.completed\",\"item\":{\"id\":\"a\",\"type\":\"agent_message\",\"text\":\"建议\"}}\n{\"type\":\"turn.completed\"}\n";
        let mut pending = Vec::new();
        let mut decoder = EventDecoder::default();
        for byte in data.as_bytes() {
            consume_jsonl(&[*byte], &mut pending, &mut decoder, &mut |_| {}).unwrap();
        }
        assert_eq!(decoder.finish().unwrap(), "建议");
        assert_eq!(clean_text("<think>unfinished"), "");
        assert_eq!(clean_text("<analysis>private</think>still private"), "");
        assert_eq!(
            clean_text("前<analysis>外<reasoning>内</reasoning>外</analysis>后"),
            "前后"
        );
        assert_eq!(clean_text("\u{1b}[31m建议\u{1b}[0m\u{202e}"), "建议");
    }

    #[test]
    fn diagnostic_errors_do_not_repeat_untrusted_stderr() {
        let message = classify_process_error(1, b"spawn failed: secret-token\x1b[2J");
        assert!(message.contains("子进程"));
        assert!(!message.contains("secret-token"));
        assert!(!message.contains('\u{1b}'));
    }
}
