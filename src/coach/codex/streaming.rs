//! Private stdio App Server transport. RPC requests and credentials are never logged.
use super::*;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::sync::Mutex;

#[path = "rpc.rs"]
mod rpc;

const MAX_AUTH_BYTES: usize = 1024 * 1024;
const MAX_ARTIFACT_BYTES: usize = 32 * 1024 * 1024;

/// One duel's private conversation storage. No global Codex task is created.
/// The temporary rollout survives per-request subprocesses and is removed when
/// the duel owner and its last in-flight request release this handle.
#[derive(Default)]
pub struct Conversation {
    state: Mutex<Option<ConversationState>>,
}

struct ConversationState {
    // Drop the owned home before ScratchDir removes its generated catalog/root.
    home: IsolatedHome,
    scratch: ScratchDir,
    thread_id: Option<String>,
    account_hash: String,
}

struct SecretBytes(Vec<u8>);
impl Drop for SecretBytes {
    fn drop(&mut self) {
        for byte in &mut self.0 {
            unsafe {
                std::ptr::write_volatile(byte, 0);
            }
        }
        std::sync::atomic::compiler_fence(Ordering::SeqCst);
    }
}
struct ExternalAuth {
    token: SecretBytes,
    account: SecretBytes,
}
impl ExternalAuth {
    fn token(&self) -> &str {
        std::str::from_utf8(&self.token.0).expect("validated UTF-8")
    }
    fn account(&self) -> &str {
        std::str::from_utf8(&self.account.0).expect("validated UTF-8")
    }
}
#[derive(Deserialize)]
struct StoredAuth<'a> {
    #[serde(default, borrow)]
    auth_mode: Option<&'a str>,
    #[serde(borrow)]
    tokens: NeededTokens<'a>,
}
#[derive(Deserialize)]
struct NeededTokens<'a> {
    access_token: &'a str,
    account_id: &'a str,
}

fn auth_source_path() -> Result<PathBuf, String> {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(|home| PathBuf::from(home).join(".codex")))
        .map(|home| home.join("auth.json"))
        .ok_or_else(|| "找不到原 Codex 登录位置，请先在 Codex 中登录 ChatGPT。".into())
}
fn parse_auth(bytes: &[u8]) -> Result<ExternalAuth, String> {
    if bytes.len() > MAX_AUTH_BYTES {
        return Err("Codex 登录文件大小异常。".into());
    }
    // Unknown fields, notably refresh_token/id_token, are not retained by this DTO.
    let stored: StoredAuth<'_> = serde_json::from_slice(bytes).map_err(|_| {
        "原 Codex 登录未提供可复用的 ChatGPT 令牌与账户标识；请在 Codex 中重新登录。".to_owned()
    })?;
    let auth = ExternalAuth {
        token: SecretBytes(stored.tokens.access_token.as_bytes().to_vec()),
        account: SecretBytes(stored.tokens.account_id.as_bytes().to_vec()),
    };
    if stored
        .auth_mode
        .is_some_and(|mode| !matches!(mode, "chatgpt" | "chatgptAuthTokens"))
    {
        return Err("当前 Codex 登录不是 ChatGPT 登录，未启动分析。".into());
    }
    if !(16..=65536).contains(&auth.token.0.len())
        || !auth.token().is_ascii()
        || auth
            .token()
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
        || auth.account().is_empty()
        || auth.account().len() > 256
        || auth.account().chars().any(char::is_control)
    {
        return Err("Codex ChatGPT 登录字段无效，请重新登录。".into());
    }
    Ok(auth)
}
fn read_auth(path: &Path) -> Result<ExternalAuth, String> {
    let file = std::fs::File::open(path)
        .map_err(|_| "无法读取原 Codex ChatGPT 登录文件；请确认官方 Codex 已登录。".to_owned())?;
    if file
        .metadata()
        .map_err(|_| "无法检查 Codex 登录文件。".to_owned())?
        .len()
        > MAX_AUTH_BYTES as u64
    {
        return Err("Codex 登录文件大小异常。".into());
    }
    let mut bytes = SecretBytes(Vec::new());
    file.take(MAX_AUTH_BYTES as u64 + 1)
        .read_to_end(&mut bytes.0)
        .map_err(|_| "无法完整读取原 Codex 登录信息。".to_owned())?;
    parse_auth(&bytes.0)
}

struct Frame(SecretBytes);
impl Frame {
    fn value(value: &Value) -> Result<Self, String> {
        Self::serializable(value)
    }
    fn serializable(value: &impl Serialize) -> Result<Self, String> {
        let mut bytes = SecretBytes(
            serde_json::to_vec(value).map_err(|_| "无法编码本地协议消息。".to_owned())?,
        );
        if bytes.0.len() > MAX_LINE_BYTES {
            return Err("本地协议消息超过大小限制。".into());
        }
        bytes.0.push(b'\n');
        Ok(Self(bytes))
    }
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExternalTokens<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    access_token: &'a str,
    chatgpt_account_id: &'a str,
}
fn login_frame(auth: &ExternalAuth) -> Result<Frame, String> {
    #[derive(Serialize)]
    struct Login<'a> {
        id: u64,
        method: &'static str,
        params: ExternalTokens<'a>,
    }
    Frame::serializable(&Login {
        id: 2,
        method: "account/login/start",
        params: ExternalTokens {
            kind: "chatgptAuthTokens",
            access_token: auth.token(),
            chatgpt_account_id: auth.account(),
        },
    })
}
fn refresh_frame(id: &Value, auth: &ExternalAuth) -> Result<Frame, String> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Tokens<'a> {
        access_token: &'a str,
        chatgpt_account_id: &'a str,
    }
    #[derive(Serialize)]
    struct Response<'a> {
        id: &'a Value,
        result: Tokens<'a>,
    }
    Frame::serializable(&Response {
        id,
        result: Tokens {
            access_token: auth.token(),
            chatgpt_account_id: auth.account(),
        },
    })
}

struct Protocol<'a> {
    prompt: &'a str,
    cwd: &'a Path,
    options: &'a CodexOptions,
    /// The ChatGPT login; `None` when a custom provider supplies the model.
    auth: Option<ExternalAuth>,
    previous_tokens: Vec<SecretBytes>,
    auth_source: Option<PathBuf>,
    initialized: bool,
    auth_response: bool,
    auth_completed: bool,
    auth_mode: bool,
    thread_requested: bool,
    turn_requested: bool,
    turn_response: bool,
    model_label: String,
    responses: BTreeSet<u64>,
    events: rpc::StreamEvents,
    persistent: bool,
    resume_thread: Option<String>,
    thread_id: Option<String>,
    host_tool_calls: BTreeMap<String, (Value, Value)>,
}
impl<'a> Protocol<'a> {
    fn new(
        prompt: &'a str,
        cwd: &'a Path,
        options: &'a CodexOptions,
        auth: Option<ExternalAuth>,
        source: Option<PathBuf>,
    ) -> Self {
        Self {
            prompt,
            cwd,
            options,
            auth,
            previous_tokens: Vec::new(),
            auth_source: source,
            initialized: false,
            auth_response: false,
            auth_completed: false,
            auth_mode: false,
            thread_requested: false,
            turn_requested: false,
            turn_response: false,
            model_label: "Codex 默认模型".into(),
            responses: BTreeSet::new(),
            events: {
                let mut events = rpc::StreamEvents::new();
                events.enable_notebook(options.notebook.is_some());
                events.enable_state_read(options.state_snapshot.is_some());
                events
            },
            persistent: false,
            resume_thread: None,
            thread_id: None,
            host_tool_calls: BTreeMap::new(),
        }
    }
    fn initialize() -> Result<Frame, String> {
        Frame::value(&serde_json::json!({"id":1,"method":"initialize","params":{
            "clientInfo":{"name":"md_state_coach","title":"Master Duel Coach","version":"0.1.0"},
            "capabilities":{"experimentalApi":true,"requestAttestation":false,
                "optOutNotificationMethods":["item/reasoning/summaryTextDelta","item/reasoning/textDelta","item/reasoning/summaryPartAdded"]}}}))
    }
    fn message(
        &mut self,
        message: &Value,
        send: &mut impl FnMut(Frame) -> Result<(), String>,
        emit: &mut impl FnMut(CodexEvent),
    ) -> Result<(), String> {
        if let Some(method) = message.get("method").and_then(Value::as_str) {
            if let Some(id) = message.get("id") {
                return self.server_request(
                    method,
                    id,
                    message.get("params").unwrap_or(&Value::Null),
                    send,
                );
            }
            let params = message.get("params").unwrap_or(&Value::Null);
            match method {
                "account/login/completed" if self.initialized && self.auth.is_some() => {
                    if params.get("loginId").is_some_and(|id| !id.is_null())
                        || params.get("success").and_then(Value::as_bool) != Some(true)
                    {
                        return Err(
                            "Codex 外部登录未成功；请先在官方 Codex 刷新 ChatGPT 登录。".into()
                        );
                    }
                    self.auth_completed = true;
                }
                "account/updated" if self.auth.is_some() => {
                    match params.get("authMode").and_then(Value::as_str) {
                        Some("chatgptAuthTokens") => self.auth_mode = true,
                        Some(_) => return Err("Codex 未采用内存外部认证模式，已停止分析。".into()),
                        None if self.auth_mode => {
                            return Err("Codex 登录状态已失效，请重新登录。".into())
                        }
                        None => {}
                    }
                }
                "configWarning" => emit(CodexEvent::Status(
                    "分析服务返回配置提示，正在检查会话…".into(),
                )),
                "error" if self.turn_requested => {
                    let mut safe = message.clone();
                    if let Some(error) = safe.pointer_mut("/params/error") {
                        if self.contains_credential(error)
                            || self.diagnostic_contains_credential(&protocol_error(error))
                        {
                            *error = serde_json::json!({"message":"认证相关诊断已隐藏；请检查官方 Codex 登录状态。"});
                        }
                    }
                    self.events.notification(&safe, emit)?;
                }
                _ if self.turn_requested => self.events.notification(message, emit)?,
                _ => {}
            }
        } else if let Some(id) = message.get("id").and_then(Value::as_u64) {
            if !self.responses.insert(id) {
                return Err("分析服务返回重复请求响应。".into());
            }
            if message.get("error").is_some_and(|error| !error.is_null()) {
                return Err(if id == 2 {
                    "Codex 外部认证被拒绝，请先在官方 Codex 刷新登录。".into()
                } else {
                    self.safe_protocol_error(message)
                });
            }
            let result = message
                .get("result")
                .filter(|value| value.is_object())
                .ok_or_else(|| "分析服务响应结构无效。".to_owned())?;
            match id {
                1 => {
                    self.initialized = true;
                    send(Frame::value(
                        &serde_json::json!({"method":"initialized","params":{}}),
                    )?)?;
                    match &self.auth {
                        Some(auth) => {
                            send(login_frame(auth)?)?;
                            emit(CodexEvent::Status("正在连接当前 ChatGPT 登录…".into()));
                        }
                        None => {
                            // The custom provider authenticates from the child's
                            // environment; there is no login exchange.
                            self.auth_response = true;
                            self.auth_completed = true;
                            self.auth_mode = true;
                            emit(CodexEvent::Status("正在连接自定义模型渠道…".into()));
                        }
                    }
                }
                2 if self.initialized && self.auth.is_some() => {
                    if result.get("type").and_then(Value::as_str) != Some("chatgptAuthTokens") {
                        return Err("分析服务采用了非预期认证模式。".into());
                    }
                    self.auth_response = true;
                }
                3 if self.thread_requested => {
                    self.accept_thread(result)?;
                    let thread_id = result
                        .pointer("/thread/id")
                        .and_then(Value::as_str)
                        .unwrap();
                    let mut params = serde_json::json!({"threadId":thread_id,"input":[{"type":"text","text":self.prompt}],
                        "approvalPolicy":"never","sandboxPolicy":{"type":"readOnly","networkAccess":false},
                        "serviceTier":if self.options.fast_mode{"priority"}else{"default"},"summary":"none"});
                    if self.options.notebook.is_some() {
                        params["outputSchema"] = serde_json::json!({"type":"object","properties":{
                            "answer_markdown":{"type":"string"},
                            "memory":{"type":"object","properties":{"decision":{"type":"string","enum":["keep","update"]}},
                                "required":["decision"],"additionalProperties":false}},
                            "required":["answer_markdown","memory"],"additionalProperties":false});
                    }
                    if let Some(model) = self
                        .options
                        .model
                        .as_deref()
                        .filter(|value| !value.trim().is_empty())
                    {
                        params["model"] = model.into();
                    }
                    if let Some(effort) = self
                        .options
                        .reasoning_effort
                        .as_deref()
                        .filter(|value| !value.trim().is_empty())
                    {
                        params["effort"] = effort.into();
                    }
                    self.events.expect_turn();
                    self.turn_requested = true;
                    send(Frame::value(
                        &serde_json::json!({"id":4,"method":"turn/start","params":params}),
                    )?)?;
                    emit(CodexEvent::Status("请求已提交，等待模型输出…".into()));
                }
                4 if self.turn_requested => {
                    let id = result
                        .pointer("/turn/id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| "分析服务未返回本次生成标识。".to_owned())?;
                    self.events.bind_turn(id)?;
                    self.turn_response = true;
                    if result
                        .pointer("/turn/status")
                        .and_then(Value::as_str)
                        .is_some_and(|status| matches!(status, "failed" | "interrupted"))
                    {
                        return Err("本次生成未成功启动。".into());
                    }
                }
                _ => return Err("分析服务返回了未请求的响应。".into()),
            }
        } else {
            return Err("分析服务返回了无法识别的协议消息。".into());
        }
        if self.auth_response && self.auth_completed && self.auth_mode && !self.thread_requested {
            self.thread_requested = true;
            let mut params = serde_json::json!({"cwd":self.cwd,"approvalPolicy":"never","sandbox":"read-only","modelProvider":self.provider_id(),
                "serviceTier":if self.options.fast_mode{"priority"}else{"default"}});
            let method = if let Some(thread_id) = &self.resume_thread {
                params["threadId"] = thread_id.clone().into();
                // The server resumes the full context; the client needs only
                // metadata, not another copy of all earlier private turn data.
                params["excludeTurns"] = true.into();
                "thread/resume"
            } else {
                params["ephemeral"] = (!self.persistent).into();
                let mut tools = if self.options.notebook.is_some() {
                    crate::coach::notebook::definitions()
                } else {
                    Vec::new()
                };
                if self.options.state_snapshot.is_some() {
                    tools.push(crate::coach::state_context::tool_definition());
                }
                params["dynamicTools"] = Value::Array(tools.into_iter().map(|tool| {
                    serde_json::json!({"type":"function","name":tool.name,"description":tool.description,
                        "inputSchema":tool.input_schema,"deferLoading":false})
                }).collect());
                params["experimentalRawEvents"] = false.into();
                params["serviceName"] = "md-state-coach".into();
                "thread/start"
            };
            if let Some(model) = self
                .options
                .model
                .as_deref()
                .filter(|value| !value.trim().is_empty())
            {
                params["model"] = model.into();
            }
            send(Frame::value(
                &serde_json::json!({"id":3,"method":method,"params":params}),
            )?)?;
            emit(CodexEvent::Status("已连接，正在创建隔离分析会话…".into()));
        }
        Ok(())
    }
    fn accept_thread(&mut self, result: &Value) -> Result<(), String> {
        let cwd_matches = result
            .get("cwd")
            .and_then(Value::as_str)
            .is_some_and(|cwd| {
                normalized_path(cwd) == normalized_path(&self.cwd.to_string_lossy())
            });
        if !cwd_matches
            || result.get("modelProvider").and_then(Value::as_str) != Some(self.provider_id())
            || result.get("approvalPolicy").and_then(Value::as_str) != Some("never")
            || result.pointer("/sandbox/type").and_then(Value::as_str) != Some("readOnly")
            || result
                .pointer("/sandbox/networkAccess")
                .and_then(Value::as_bool)
                == Some(true)
            || result
                .get("instructionSources")
                .and_then(Value::as_array)
                .is_some_and(|sources| !sources.is_empty())
        {
            return Err("服务端未确认要求的只读隔离配置，未发送模型请求。".into());
        }
        let model = result
            .get("model")
            .and_then(Value::as_str)
            .filter(|id| valid_model_id(id))
            .ok_or_else(|| "服务端没有返回有效模型名称。".to_owned())?;
        if self
            .options
            .model
            .as_deref()
            .filter(|id| !id.trim().is_empty())
            .is_some_and(|id| id != model)
        {
            return Err("服务端没有采用所选模型，未发送模型请求。".into());
        }
        let tier = result.get("serviceTier").and_then(Value::as_str);
        if (self.options.fast_mode && !matches!(tier, Some("priority" | "fast")))
            || (!self.options.fast_mode && tier.is_some_and(|tier| tier != "default"))
        {
            return Err("服务端没有采用所选快速模式配置。".into());
        }
        // A resumed thread may report the effort it was created with. Each
        // turn/start names its own effort, so requests of one duel can differ
        // (a quick answer after a full guide); only a new thread must match.
        if let Some(effort) = self
            .options
            .reasoning_effort
            .as_deref()
            .filter(|value| !value.is_empty() && self.resume_thread.is_none())
        {
            if result.get("reasoningEffort").and_then(Value::as_str) != Some(effort) {
                return Err("服务端没有采用所选推理强度。".into());
            }
        }
        let id = result
            .pointer("/thread/id")
            .and_then(Value::as_str)
            .ok_or_else(|| "分析服务没有返回隔离任务标识。".to_owned())?;
        if self
            .resume_thread
            .as_deref()
            .is_some_and(|expected| expected != id)
            || (self.persistent
                && result.pointer("/thread/ephemeral").and_then(Value::as_bool) != Some(false))
        {
            return Err("服务端没有恢复本局对话，未发送新问题。".into());
        }
        self.events.set_thread(id)?;
        self.thread_id = Some(id.to_owned());
        self.model_label = model.to_owned();
        Ok(())
    }
    fn diagnostic_contains_credential(&self, text: &str) -> bool {
        let contains = |secret: &[u8]| {
            !secret.is_empty()
                && text
                    .as_bytes()
                    .windows(secret.len())
                    .any(|window| window == secret)
        };
        self.secrets().iter().any(|(_, secret)| contains(secret))
            || self
                .auth
                .as_ref()
                .is_some_and(|auth| contains(&auth.account.0))
    }
    fn provider_id(&self) -> &'static str {
        if self.options.custom_provider.is_some() {
            super::CUSTOM_PROVIDER_ID
        } else {
            "openai"
        }
    }
    /// Values that must never reach disk or an error message, labelled by kind.
    /// The ChatGPT account ID is an identifier and only kept out of messages.
    fn secrets(&self) -> Vec<(&'static str, &[u8])> {
        let mut secrets = Vec::new();
        if let Some(auth) = &self.auth {
            secrets.push(("访问令牌", auth.token.0.as_slice()));
        }
        for token in &self.previous_tokens {
            secrets.push(("旧访问令牌", token.0.as_slice()));
        }
        if let Some(provider) = &self.options.custom_provider {
            for secret in provider.secrets() {
                secrets.push(("渠道凭据", secret));
            }
        }
        secrets
    }
    fn contains_credential(&self, value: &Value) -> bool {
        match value {
            Value::String(text) => self.diagnostic_contains_credential(text),
            Value::Array(values) => values.iter().any(|value| self.contains_credential(value)),
            Value::Object(values) => values.values().any(|value| self.contains_credential(value)),
            _ => false,
        }
    }
    fn safe_protocol_error(&self, message: &Value) -> String {
        let diagnostic = protocol_error(message);
        if self.contains_credential(message) || self.diagnostic_contains_credential(&diagnostic) {
            "分析服务返回认证相关错误，详细诊断已隐藏；请检查官方 Codex 登录状态。".into()
        } else {
            diagnostic
        }
    }
    fn server_request(
        &mut self,
        method: &str,
        id: &Value,
        params: &Value,
        send: &mut impl FnMut(Frame) -> Result<(), String>,
    ) -> Result<(), String> {
        if method == "item/tool/call"
            && (self.options.notebook.is_some() || self.options.state_snapshot.is_some())
        {
            let thread = params.get("threadId").and_then(Value::as_str).unwrap_or("");
            let turn = params.get("turnId").and_then(Value::as_str).unwrap_or("");
            let tool = params.get("tool").and_then(Value::as_str).unwrap_or("");
            let call_id = params.get("callId").and_then(Value::as_str).unwrap_or("");
            if !self.events.owns_active_turn(thread, turn)
                || !(crate::coach::notebook::known_tool(tool) && self.options.notebook.is_some()
                    || tool == "duel_state_read" && self.options.state_snapshot.is_some())
                || !params.get("namespace").is_none_or(Value::is_null)
                || call_id.is_empty()
                || call_id.len() > 256
                || params.to_string().len() > 64 * 1024
                || self.contains_credential(params)
            {
                return Err("主机工具请求身份或范围不匹配，未执行。".into());
            }
            let result = if let Some((previous, result)) = self.host_tool_calls.get(call_id) {
                if previous != params {
                    return Err("主机工具调用标识重复且参数已改变。".into());
                }
                result.clone()
            } else {
                if self.host_tool_calls.len() >= 32 {
                    return Err("本轮主机工具调用次数过多。".into());
                }
                let arguments = params.get("arguments").unwrap_or(&Value::Null);
                let outcome = if tool == "duel_state_read" {
                    self.options
                        .state_snapshot
                        .as_ref()
                        .ok_or("本轮场面不可用")
                        .and_then(|state| state.tool_result(arguments))
                } else {
                    self.options
                        .notebook
                        .as_ref()
                        .ok_or("本轮笔记不可用")
                        .and_then(|notebook| notebook.call(tool, arguments))
                };
                let (success, text) = match outcome {
                    Ok(value) => (true, value.to_string()),
                    Err(error) => (false, error.to_owned()),
                };
                let result = serde_json::json!({"success":success,"contentItems":[{"type":"inputText","text":text}]});
                self.host_tool_calls
                    .insert(call_id.into(), (params.clone(), result.clone()));
                result
            };
            return send(Frame::value(&serde_json::json!({"id":id,"result":result}))?);
        }
        if method == "account/chatgptAuthTokens/refresh" {
            let Some(current) = self.auth.as_ref() else {
                send(Frame::value(
                    &serde_json::json!({"id":id,"error":{"code":-32601,"message":"This host does not use a ChatGPT login."}}),
                )?)?;
                return Err("自定义模型渠道不使用 ChatGPT 登录，已停止本次分析。".into());
            };
            if !self.previous_tokens.is_empty() {
                return Err("登录令牌未恢复，请先在官方 Codex 刷新登录。".into());
            }
            if params
                .get("previousAccountId")
                .and_then(Value::as_str)
                .is_some_and(|account| account != current.account())
            {
                return Err("登录账户与本次会话不匹配，请重新启动分析。".into());
            }
            let source = self
                .auth_source
                .as_ref()
                .ok_or_else(|| "没有可重读的外部登录来源。".to_owned())?;
            let next = read_auth(source)?;
            if next.account() != current.account() || next.token.0 == current.token.0 {
                send(Frame::value(
                    &serde_json::json!({"id":id,"error":{"code":-32001,"message":"Refresh the existing ChatGPT login in Codex first."}}),
                )?)?;
                return Err("ChatGPT 登录需要刷新；请先在官方 Codex 完成登录更新，再重试。".into());
            }
            let old = self.auth.replace(next).expect("checked above");
            self.previous_tokens.push(old.token);
            return send(refresh_frame(id, self.auth.as_ref().expect("just set"))?);
        }
        if method == "currentTime/read" {
            let seconds = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|_| "系统时间不可用。".to_owned())?
                .as_secs();
            return send(Frame::value(
                &serde_json::json!({"id":id,"result":{"currentTimeAt":seconds}}),
            )?);
        }
        let result = match method {
            "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
                serde_json::json!({"decision":"decline"})
            }
            "item/permissions/requestApproval" => {
                serde_json::json!({"permissions":{},"scope":"turn"})
            }
            "mcpServer/elicitation/request" => {
                serde_json::json!({"action":"decline","content":null})
            }
            "item/tool/requestUserInput" => serde_json::json!({"answers":{}}),
            "item/tool/call" => serde_json::json!({"contentItems":[],"success":false}),
            "applyPatchApproval" | "execCommandApproval" => serde_json::json!({"decision":"abort"}),
            _ => {
                send(Frame::value(
                    &serde_json::json!({"id":id,"error":{"code":-32601,"message":"This host does not support the requested operation."}}),
                )?)?;
                return Err("分析服务请求了未允许的主机能力，已停止本次分析。".into());
            }
        };
        send(Frame::value(&serde_json::json!({"id":id,"result":result}))?)?;
        Err("分析服务请求了已禁用的工具或权限，已拒绝并停止。".into())
    }
    fn completed(&self) -> bool {
        self.turn_response && self.events.completed()
    }
    fn finish(self) -> Result<CodexReply, String> {
        if !self.completed() {
            return Err("分析未完整结束，不会保存部分结果。".into());
        }
        let (text, web_search_completed) = self.events.finish()?;
        Ok(CodexReply {
            text,
            model_label: self.model_label,
            web_search_completed,
        })
    }
}

fn normalized_path(path: &str) -> String {
    let value = path.replace('\\', "/");
    value
        .strip_prefix("//?/")
        .unwrap_or(&value)
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

fn server_args(options: &CodexOptions, cwd: &Path, home: &Path) -> Result<Vec<OsString>, String> {
    let old = build_args(options, cwd)?;
    let mut args: Vec<OsString> = vec![
        "app-server".into(),
        "--stdio".into(),
        "--strict-config".into(),
    ];
    let mut index = 1;
    while index < old.len() {
        match old[index].to_str().unwrap_or_default() {
            "-c" | "--disable" | "--enable" => {
                let value = old
                    .get(index + 1)
                    .ok_or_else(|| "CLI 隔离参数不完整。".to_owned())?;
                args.push(old[index].clone());
                args.push(value.clone());
                index += 2;
            }
            "--model" | "--cd" | "--color" | "--sandbox" => index += 2,
            "--json"
            | "--ephemeral"
            | "--ignore-user-config"
            | "--ignore-rules"
            | "--strict-config"
            | "--skip-git-repo-check"
            | "-" => index += 1,
            _ => return Err("出现未验证的 CLI 隔离参数。".into()),
        }
    }
    let provider = match &options.custom_provider {
        Some(_) => super::CUSTOM_PROVIDER_ID,
        None => "openai",
    };
    for setting in [
        "sandbox_mode=\"read-only\"".to_owned(),
        "cli_auth_credentials_store=\"ephemeral\"".to_owned(),
        format!("model_provider=\"{provider}\""),
        "check_for_update_on_startup=false".to_owned(),
    ] {
        args.push("-c".into());
        args.push(setting.into());
    }
    if let Some(custom) = &options.custom_provider {
        for setting in custom.config_overrides()? {
            args.push("-c".into());
            args.push(setting.into());
        }
    }
    for (key, path) in [
        ("log_dir", home.join("logs")),
        ("sqlite_home", home.to_owned()),
    ] {
        let path = path
            .to_str()
            .ok_or_else(|| "隔离目录路径无效。".to_owned())?;
        args.push("-c".into());
        args.push(
            format!(
                "{key}={}",
                serde_json::to_string(path).map_err(|_| "路径编码失败".to_owned())?
            )
            .into(),
        );
    }
    Ok(args)
}

struct IsolatedHome {
    path: PathBuf,
    cleaned: bool,
}
impl IsolatedHome {
    fn new(scratch: &Path) -> Result<Self, String> {
        let path = scratch.join("isolated-codex-home");
        std::fs::create_dir(&path).map_err(|_| "无法创建隔离登录目录。".to_owned())?;
        Ok(Self {
            path,
            cleaned: false,
        })
    }
    fn audit(&self, secrets: &[(&'static str, &[u8])]) -> Result<(), String> {
        let mut pending = vec![self.path.clone()];
        let mut files = 0usize;
        let mut total = 0usize;
        // Scan everything before failing, so one report names every file.
        let mut findings = Vec::new();
        while let Some(directory) = pending.pop() {
            for entry in
                std::fs::read_dir(&directory).map_err(|_| "无法审计隔离目录。".to_owned())?
            {
                let entry = entry.map_err(|_| "无法审计隔离目录条目。".to_owned())?;
                let kind = entry
                    .file_type()
                    .map_err(|_| "无法检查隔离文件类型。".to_owned())?;
                if kind.is_symlink() {
                    return Err("隔离目录出现非预期链接，未保存结果。".into());
                }
                if kind.is_dir() {
                    pending.push(entry.path());
                    continue;
                }
                files += 1;
                if files > 256 {
                    return Err("隔离目录文件数量异常。".into());
                }
                let metadata = entry
                    .metadata()
                    .map_err(|_| "无法检查隔离文件。".to_owned())?;
                if metadata.len() > MAX_ARTIFACT_BYTES as u64 {
                    return Err("隔离文件超出审计限制。".into());
                }
                let mut bytes = SecretBytes(Vec::new());
                std::fs::File::open(entry.path())
                    .map_err(|_| "无法读取隔离审计文件。".to_owned())?
                    .take(MAX_ARTIFACT_BYTES as u64 + 1)
                    .read_to_end(&mut bytes.0)
                    .map_err(|_| "隔离审计读取失败。".to_owned())?;
                total = total.saturating_add(bytes.0.len());
                if total > MAX_ARTIFACT_BYTES {
                    return Err("隔离目录超出审计限制。".into());
                }
                let contains = |needle: &[u8]| {
                    !needle.is_empty()
                        && bytes.0.windows(needle.len()).any(|window| window == needle)
                };
                // Name the file and the kind of secret, never the secret itself.
                // The account ID is an identifier, not a credential: Codex
                // 0.167 records it in its state database and session rollout.
                // It is allowed here because the whole isolated home is
                // deleted after the run or duel; it is still never shown in
                // errors (see safe_protocol_error).
                let found = if entry.file_name() == "auth.json" {
                    Some("登录文件")
                } else {
                    secrets
                        .iter()
                        .find(|(_, secret)| contains(secret))
                        .map(|(kind, _)| *kind)
                };
                if let Some(kind) = found {
                    let name = entry
                        .path()
                        .strip_prefix(&self.path)
                        .map(|relative| relative.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    findings.push(format!(
                        "{kind}：{}",
                        name.chars().take(80).collect::<String>()
                    ));
                }
            }
        }
        if !findings.is_empty() {
            findings.truncate(6);
            return Err(format!(
                "检测到非预期凭据落盘（{}），已拒绝结果并清理隔离目录。",
                findings.join("；")
            ));
        }
        Ok(())
    }
    fn cleanup(&mut self) -> Result<(), String> {
        fn remove_owned(path: &Path) -> std::io::Result<()> {
            for entry in std::fs::read_dir(path)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_symlink() {
                    std::fs::remove_file(entry.path())
                        .or_else(|_| std::fs::remove_dir(entry.path()))?;
                } else if kind.is_dir() {
                    remove_owned(&entry.path())?;
                } else {
                    std::fs::remove_file(entry.path())?;
                }
            }
            std::fs::remove_dir(path)
        }
        if !self.cleaned {
            let metadata = std::fs::symlink_metadata(&self.path)
                .map_err(|_| "隔离目录清理失败。".to_owned())?;
            if metadata.file_type().is_symlink() {
                return Err("隔离根目录被替换，拒绝遍历。".into());
            }
            // Only the exact create_dir-owned subtree is traversed; no symlinks.
            remove_owned(&self.path).map_err(|_| "本次隔离目录未能完全清理。".to_owned())?;
            self.cleaned = true;
        }
        Ok(())
    }
}
impl Drop for IsolatedHome {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

pub(super) fn run_conversation(
    prompt: &str,
    working_dir: &Path,
    options: &CodexOptions,
    deadline: Instant,
    cancel: &AtomicBool,
    conversation: &Conversation,
    on_event: &mut impl FnMut(CodexEvent),
) -> Result<CodexReply, String> {
    let mut slot = conversation
        .state
        .lock()
        .map_err(|_| "本局会话状态不可用，请重新开始助手。".to_owned())?;
    if cancel.load(Ordering::Acquire) {
        return Err("已取消分析。".into());
    }
    let source = auth_source_path()?;
    let (auth, account_hash) = match &options.custom_provider {
        Some(provider) => (None, provider.identity()),
        None => {
            let auth = read_auth(&source)?;
            let hash = format!("{:x}", Sha256::digest(&auth.account.0));
            (Some(auth), hash)
        }
    };
    if slot
        .as_ref()
        .is_some_and(|state| state.account_hash != account_hash)
    {
        return Err("登录账户已改变，不能把原对局上下文转交给其他账户。".into());
    }
    if slot.is_none() {
        let scratch = ScratchDir::new(working_dir)?;
        let home = IsolatedHome::new(&scratch.path)?;
        *slot = Some(ConversationState {
            home,
            scratch,
            thread_id: None,
            account_hash,
        });
    }
    let state = slot.as_mut().unwrap();
    let base_environment = child_environment(std::env::vars_os());
    on_event(CodexEvent::Status("正在连接本局对话…".into()));
    prepare_catalog(
        &mut state.scratch,
        options,
        &base_environment,
        deadline,
        cancel,
    )?;
    let args = server_args(options, &state.scratch.path, &state.home.path)?;
    let mut environment: Vec<_> = base_environment
        .into_iter()
        .filter(|(key, _)| !key.to_string_lossy().eq_ignore_ascii_case("CODEX_HOME"))
        .collect();
    environment.push(("CODEX_HOME".into(), state.home.path.as_os_str().to_owned()));
    environment.push(("RUST_LOG".into(), "off".into()));
    if let Some(provider) = &options.custom_provider {
        environment.extend(provider.environment());
    }
    environment.sort_by_key(|(key, _)| key.to_string_lossy().to_ascii_uppercase());
    let mut protocol = Protocol::new(prompt, &state.scratch.path, options, auth, Some(source));
    protocol.persistent = true;
    protocol.resume_thread = state.thread_id.clone();
    let result = duplex(
        &options.executable,
        &args,
        &state.scratch.path,
        &environment,
        deadline,
        cancel,
        &mut protocol,
        on_event,
    );
    let audit = state.home.audit(&protocol.secrets());
    if let Err(error) = audit {
        // Never keep a conversation whose isolated storage failed the credential
        // audit. Cleanup also happens before returning an ordinary cancel error.
        let cleanup = state.home.cleanup();
        drop(protocol);
        *slot = None;
        cleanup?;
        return Err(error);
    }
    if let Some(id) = &protocol.thread_id {
        state.thread_id = Some(id.clone());
    }
    result?;
    if cancel.load(Ordering::Acquire) {
        return Err("已取消分析。".into());
    }
    protocol.finish()
}

pub(super) fn run_app_server(
    prompt: &str,
    scratch: &Path,
    options: &CodexOptions,
    environment: &[(OsString, OsString)],
    deadline: Instant,
    cancel: &AtomicBool,
    on_event: &mut impl FnMut(CodexEvent),
) -> Result<CodexReply, String> {
    let source = auth_source_path()?;
    let auth = match &options.custom_provider {
        Some(_) => None,
        None => Some(read_auth(&source)?),
    };
    let mut home = IsolatedHome::new(scratch)?;
    let args = server_args(options, scratch, &home.path)?;
    let mut environment: Vec<_> = environment
        .iter()
        .filter(|(key, _)| !key.to_string_lossy().eq_ignore_ascii_case("CODEX_HOME"))
        .cloned()
        .collect();
    environment.push(("CODEX_HOME".into(), home.path.as_os_str().to_owned()));
    environment.push(("RUST_LOG".into(), "off".into()));
    if let Some(provider) = &options.custom_provider {
        environment.extend(provider.environment());
    }
    environment.sort_by_key(|(key, _)| key.to_string_lossy().to_ascii_uppercase());
    let mut protocol = Protocol::new(prompt, scratch, options, auth, Some(source));
    on_event(CodexEvent::Status("正在建立实时输出连接…".into()));
    let result = duplex(
        &options.executable,
        &args,
        scratch,
        &environment,
        deadline,
        cancel,
        &mut protocol,
        on_event,
    );
    // Audit after child shutdown, including failed/canceled runs, before cleanup.
    let audit = home.audit(&protocol.secrets());
    let cleanup = home.cleanup();
    cleanup?;
    audit?;
    result?;
    if cancel.load(Ordering::Acquire) {
        return Err("已取消分析。".into());
    }
    protocol.finish()
}

#[cfg(all(windows, target_pointer_width = "64"))]
// Keep the already-verified transport boundary explicit rather than regrouping
// process, protocol and cancellation ownership during this compatibility change.
#[allow(clippy::too_many_arguments)]
fn duplex(
    executable: &Path,
    args: &[OsString],
    cwd: &Path,
    environment: &[(OsString, OsString)],
    deadline: Instant,
    cancel: &AtomicBool,
    protocol: &mut Protocol<'_>,
    emit: &mut impl FnMut(CodexEvent),
) -> Result<(), String> {
    use std::sync::atomic::AtomicUsize;
    use std::sync::{mpsc, Arc};
    enum Incoming {
        Out(Vec<u8>),
        Err(Vec<u8>),
        End(bool),
        Failure,
        Limit,
    }
    let mut child = native::Child::spawn(executable, args, cwd, environment)?;
    let (tx, rx) = mpsc::sync_channel(32);
    let total = Arc::new(AtomicUsize::new(0));
    for (mut file, stderr) in [
        (child.stdout.take().unwrap(), false),
        (child.stderr.take().unwrap(), true),
    ] {
        let tx = tx.clone();
        let total = total.clone();
        std::thread::Builder::new()
            .name(
                if stderr {
                    "coach-server-stderr"
                } else {
                    "coach-server-stdout"
                }
                .into(),
            )
            .spawn(move || {
                let mut buffer = [0u8; 4096];
                loop {
                    match file.read(&mut buffer) {
                        Ok(0) => {
                            let _ = tx.send(Incoming::End(stderr));
                            break;
                        }
                        Ok(n) => {
                            if total.fetch_add(n, Ordering::Relaxed) + n > MAX_OUTPUT_BYTES {
                                let _ = tx.send(Incoming::Limit);
                                break;
                            }
                            let event = if stderr {
                                Incoming::Err(buffer[..n].to_vec())
                            } else {
                                Incoming::Out(buffer[..n].to_vec())
                            };
                            if tx.send(event).is_err() {
                                break;
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            let _ = tx.send(Incoming::Failure);
                            break;
                        }
                    }
                }
            })
            .map_err(|_| "无法启动分析输出读取线程。".to_owned())?;
    }
    let (writer_tx, writer_rx) = mpsc::sync_channel::<Frame>(16);
    let mut writer = Some(writer_tx);
    let mut stdin = child.stdin.take().unwrap();
    let input_tx = tx.clone();
    std::thread::Builder::new()
        .name("coach-server-stdin".into())
        .spawn(move || {
            while let Ok(frame) = writer_rx.recv() {
                if stdin
                    .write_all(&frame.0 .0)
                    .and_then(|_| stdin.flush())
                    .is_err()
                {
                    let _ = input_tx.send(Incoming::Failure);
                    break;
                }
            }
        })
        .map_err(|_| "无法启动分析输入线程。".to_owned())?;
    drop(tx);
    writer
        .as_ref()
        .unwrap()
        .try_send(Protocol::initialize()?)
        .map_err(|_| "无法发送初始化消息。".to_owned())?;
    let mut pending = Vec::new();
    let mut stderr_tail = SecretBytes(Vec::new());
    let mut stdout_end = false;
    let mut stderr_end = false;
    let mut exit = None;
    let started = Instant::now();
    let mut tick = started;
    let mut health_tick = started;
    let mut last_received = started;
    let mut shutdown_at = None;
    loop {
        if cancel.load(Ordering::Acquire) {
            child.terminate();
            return Err("已取消分析。".into());
        }
        if Instant::now() >= deadline {
            emit(CodexEvent::Activity(
                crate::coach::provider::AgentActivity::Transport {
                    phase: protocol.events.phase().into(),
                    elapsed_seconds: started.elapsed().as_secs(),
                    quiet_seconds: last_received.elapsed().as_secs(),
                    output_bytes: protocol.events.output_bytes(),
                    timed_out: true,
                },
            ));
            child.terminate();
            return Err("分析超时，本次隔离会话已停止。".into());
        }
        if shutdown_at.is_some_and(|at: Instant| at.elapsed() > Duration::from_secs(5)) {
            child.terminate();
            return Err("分析服务没有正常关闭，未保存结果。".into());
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(Incoming::Out(bytes)) => {
                last_received = Instant::now();
                for part in bytes.split_inclusive(|byte| *byte == b'\n') {
                    if pending.len() + part.len() > MAX_LINE_BYTES {
                        return Err("分析服务事件超过大小限制。".into());
                    }
                    pending.extend_from_slice(part);
                    if part.last() == Some(&b'\n') {
                        if !pending.iter().all(u8::is_ascii_whitespace) {
                            let message: Value = serde_json::from_slice(&pending)
                                .map_err(|_| "分析服务返回无效JSON。".to_owned())?;
                            let mut send = |frame: Frame| {
                                writer
                                    .as_ref()
                                    .ok_or_else(|| "分析输入已经关闭。".to_owned())?
                                    .try_send(frame)
                                    .map_err(|_| "分析服务未及时接收协议消息。".to_owned())
                            };
                            protocol.message(&message, &mut send, emit)?;
                        }
                        pending.clear();
                    }
                }
            }
            Ok(Incoming::Err(bytes)) => {
                stderr_tail.0.extend_from_slice(&bytes);
                if stderr_tail.0.len() > 16384 {
                    let remove = stderr_tail.0.len() - 16384;
                    stderr_tail.0.drain(..remove);
                }
            }
            Ok(Incoming::End(true)) => stderr_end = true,
            Ok(Incoming::End(false)) => stdout_end = true,
            Ok(Incoming::Limit) => return Err("分析服务输出超过限制。".into()),
            Ok(Incoming::Failure) => return Err("分析服务通信中断，未保存部分结果。".into()),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                stdout_end = true;
                stderr_end = true;
            }
        }
        if protocol.completed() && writer.is_some() {
            drop(writer.take());
            shutdown_at = Some(Instant::now());
        }
        if exit.is_none() {
            exit = child.try_wait()?;
        }
        if exit.is_some() && stdout_end && stderr_end {
            break;
        }
        if health_tick.elapsed() >= Duration::from_secs(30) && !protocol.completed() {
            emit(CodexEvent::Activity(
                crate::coach::provider::AgentActivity::Transport {
                    phase: protocol.events.phase().into(),
                    elapsed_seconds: started.elapsed().as_secs(),
                    quiet_seconds: last_received.elapsed().as_secs(),
                    output_bytes: protocol.events.output_bytes(),
                    timed_out: false,
                },
            ));
            health_tick = Instant::now();
        }
        if tick.elapsed() >= Duration::from_secs(2) && !protocol.completed() {
            emit(CodexEvent::Status(format!(
                "{} · 已等待 {} 秒",
                protocol.events.phase(),
                started.elapsed().as_secs()
            )));
            tick = Instant::now();
        }
    }
    if !pending.iter().all(u8::is_ascii_whitespace) {
        return Err("分析服务输出存在未结束的协议消息。".into());
    }
    if exit != Some(0) {
        return Err(classify_process_error(
            exit.unwrap_or(u32::MAX),
            &stderr_tail.0,
        ));
    }
    if !protocol.completed() {
        return Err("分析服务退出但没有确认完整回答。".into());
    }
    Ok(())
}
#[cfg(not(all(windows, target_pointer_width = "64")))]
#[allow(clippy::too_many_arguments)]
fn duplex(
    _executable: &Path,
    _args: &[OsString],
    _cwd: &Path,
    _environment: &[(OsString, OsString)],
    _deadline: Instant,
    _cancel: &AtomicBool,
    _protocol: &mut Protocol<'_>,
    _emit: &mut impl FnMut(CodexEvent),
) -> Result<(), String> {
    Err("实时隔离传输仅支持64位Windows。".into())
}

#[cfg(test)]
mod tests {
    /// Model for the real (ignored) checks; `MD_COACH_TEST_MODEL` overrides it.
    /// Custom provider for the real checks: `MD_COACH_TEST_PROVIDER_URL`, with
    /// optional `MD_COACH_TEST_PROVIDER_KEY` and `MD_COACH_TEST_PROVIDER_HEADERS`
    /// (a JSON object). Without a URL the checks use the ChatGPT login.
    fn real_test_provider() -> Option<std::sync::Arc<super::super::CustomProvider>> {
        let url = std::env::var("MD_COACH_TEST_PROVIDER_URL").ok()?;
        let headers: BTreeMap<String, String> = std::env::var("MD_COACH_TEST_PROVIDER_HEADERS")
            .ok()
            .map(|text| serde_json::from_str(&text).expect("headers JSON object"))
            .unwrap_or_default();
        let endpoint = crate::coach::endpoint::Endpoint::new(
            &url,
            std::env::var("MD_COACH_TEST_PROVIDER_KEY").ok(),
            headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str())),
        )
        .expect("valid test provider");
        let provider = super::super::CustomProvider::new(endpoint);
        Some(std::sync::Arc::new(provider))
    }
    fn real_test_model() -> String {
        std::env::var("MD_COACH_TEST_MODEL").unwrap_or_else(|_| "gpt-6-astra".into())
    }
    use super::*;

    #[test]
    #[ignore = "Uses the configured login or test provider for one web search request"]
    fn real_web_search_and_service_tier() {
        let executable = std::env::var_os("MD_COACH_TEST_CODEX")
            .map(PathBuf::from)
            .expect("explicit Codex path");
        let options = CodexOptions {
            executable,
            model: Some(real_test_model()),
            reasoning_effort: Some("low".into()),
            fast_mode: std::env::var_os("MD_COACH_TEST_FAST").is_some(),
            timeout_seconds: 180,
            web_search: true,
            notebook: None,
            state_snapshot: None,
            custom_provider: real_test_provider(),
        };
        let reply = super::super::run(
            "请联网搜索游戏王 Master Duel 的开发商是谁，只回答公司名。",
            &std::env::temp_dir(),
            &options,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        assert!(!reply.text.trim().is_empty());
        assert!(reply.web_search_completed, "no completed web search");
    }

    #[test]
    #[ignore = "Uses existing ChatGPT login for three small synthetic delta/recovery checks"]
    fn real_state_delta_and_on_demand_recovery() {
        let executable = std::env::var_os("MD_COACH_TEST_CODEX")
            .map(PathBuf::from)
            .expect("explicit Codex path");
        let context = Conversation::default();
        let flag = AtomicBool::new(false);
        let mut tracker = crate::coach::state_context::StateTracker::default();
        let mut state = serde_json::json!({"captured_at_unix_ms":1,"myself":{"life_points":8000},
            "my_hand":[{"name":"A","effect":"unchanged text ".repeat(60)},{"name":"B","effect":"B"},{"name":"C","effect":"C"}],
            "pending_chain_selection":{"can_decline":true}});
        let mut options = CodexOptions {
            executable,
            model: Some(real_test_model()),
            reasoning_effort: Some("low".into()),
            fast_mode: false,
            timeout_seconds: 90,
            web_search: false,
            notebook: None,
            state_snapshot: None,
            custom_provider: real_test_provider(),
        };
        let rules="这是合成数据集成测试，不讨论游戏规则。full 时记住完整 current_state 及 revision；delta 时按 JSON Patch 顺序还原 base_revision 的状态，并更新时间。若基准缺失，必须调用 duel_state_read。只返回 JSON：answer_markdown 的值严格为 生命值|逗号分隔手牌名|是否存在pending_chain_selection(yes/no)，memory只有decision:keep。不要输出其他内容。";
        for expected in ["8000|A,B,C|yes", "7000|A,C|no"] {
            let transmission = tracker.prepare(&state);
            options.state_snapshot = Some(transmission.snapshot.clone());
            let prompt = format!("{rules}\n{}", transmission.fields);
            let reply = super::super::run_in_conversation(
                &prompt,
                &std::env::temp_dir(),
                &options,
                &flag,
                &context,
                |_| {},
            )
            .unwrap();
            let value: Value = serde_json::from_str(&reply.text).unwrap();
            assert_eq!(value["answer_markdown"], expected);
            tracker.confirm(transmission.snapshot);
            state["myself"]["life_points"] = 7000.into();
            state["my_hand"] = serde_json::json!([
                state["my_hand"][0],
                state["my_hand"].as_array().unwrap().last().unwrap()
            ]);
            state
                .as_object_mut()
                .unwrap()
                .remove("pending_chain_selection");
            state["captured_at_unix_ms"] = 2.into();
        }
        let hidden_lp = 4000 + crate::timestamp_ms() % 997;
        state["myself"]["life_points"] = hidden_lp.into();
        let transmission = tracker.prepare(&state);
        options.state_snapshot = Some(transmission.snapshot);
        let prompt=format!("{rules}\n本轮基准故意缺失，请回读。{{\"state_update\":{{\"mode\":\"delta\",\"base_revision\":99999,\"revision\":3,\"patch\":[]}}}}");
        let reply = super::super::run_in_conversation(
            &prompt,
            &std::env::temp_dir(),
            &options,
            &flag,
            &context,
            |_| {},
        )
        .unwrap();
        let value: Value = serde_json::from_str(&reply.text).unwrap();
        assert_eq!(value["answer_markdown"], format!("{hidden_lp}|A,C|no"));
    }

    #[test]
    fn state_recovery_tool_returns_only_the_current_request_snapshot_and_is_not_chat_text() {
        let mut options = options();
        options.state_snapshot = Some(crate::coach::state_context::StateSnapshot {
            revision: 7,
            value: std::sync::Arc::new(
                serde_json::json!({"my_hand":[{"name":"PRIVATE_CARD"}],"lp":7000}),
            ),
            reference: None,
        });
        let mut p = Protocol::new("", Path::new("scratch"), &options, Some(fake_auth()), None);
        p.events.set_thread("thread").unwrap();
        p.events.expect_turn();
        p.events.bind_turn("turn").unwrap();
        p.turn_requested = true;
        let params = serde_json::json!({"threadId":"thread","turnId":"turn","callId":"read-1","tool":"duel_state_read","arguments":{}});
        let mut frames = Vec::new();
        p.server_request(
            "item/tool/call",
            &serde_json::json!(40),
            &params,
            &mut |frame| {
                frames.push(frame);
                Ok(())
            },
        )
        .unwrap();
        let response: Value = serde_json::from_slice(&frames[0].0 .0).unwrap();
        let recovered: Value = serde_json::from_str(
            response["result"]["contentItems"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(recovered["revision"], 7);
        assert_eq!(recovered["current_state"]["lp"], 7000);
        let mut bad = params.clone();
        bad["threadId"] = "other".into();
        assert!(p
            .server_request("item/tool/call", &serde_json::json!(41), &bad, &mut |_| Ok(
                ()
            ))
            .is_err());
        let mut public = Vec::new();
        for method in ["item/started", "item/completed"] {
            p.message(&serde_json::json!({"method":method,"params":{"threadId":"thread","turnId":"turn",
                "item":{"id":"read-1","type":"dynamicToolCall","tool":"duel_state_read","contentItems":[{"type":"inputText","text":"PRIVATE_CARD"}]}}}),
                &mut |_| Ok(()),&mut |event| public.push(event)).unwrap();
        }
        assert!(public.is_empty());
        assert!(options
            .state_snapshot
            .as_ref()
            .unwrap()
            .tool_result(&serde_json::json!({"path":"file"}))
            .is_err());
    }

    #[test]
    fn notebook_tools_are_scoped_idempotent_and_never_public_messages() {
        let notebook =
            std::sync::Arc::new(crate::coach::notebook::Notebook::new("原文保留").unwrap());
        let mut options = options();
        options.notebook = Some(notebook.clone());
        let mut p = Protocol::new("", Path::new("scratch"), &options, Some(fake_auth()), None);
        p.events.set_thread("thread").unwrap();
        p.events.expect_turn();
        p.events.bind_turn("turn").unwrap();
        p.turn_requested = true;
        let args = serde_json::json!({"threadId":"thread","turnId":"turn","callId":"call-1",
            "tool":"deck_memory_append","arguments":{"text":"PRIVATE_NOTE"}});
        let mut frames = Vec::new();
        for _ in 0..2 {
            p.server_request(
                "item/tool/call",
                &serde_json::json!(30),
                &args,
                &mut |frame| {
                    frames.push(frame);
                    Ok(())
                },
            )
            .unwrap();
        }
        assert_eq!(
            notebook
                .changed_notes()
                .unwrap()
                .unwrap()
                .matches("PRIVATE_NOTE")
                .count(),
            1
        );
        for frame in &frames {
            let value: Value = serde_json::from_slice(&frame.0 .0).unwrap();
            assert_eq!(value["result"]["success"], true);
            assert!(!String::from_utf8_lossy(&frame.0 .0).contains("PRIVATE_NOTE"));
        }
        for (field, wrong) in [
            ("threadId", "other"),
            ("turnId", "other"),
            ("tool", "shell"),
            ("namespace", "other"),
        ] {
            let mut bad = args.clone();
            bad[field] = wrong.into();
            assert!(p
                .server_request("item/tool/call", &serde_json::json!(31), &bad, &mut |_| Ok(
                    ()
                ))
                .is_err());
        }
        let mut public = Vec::new();
        for (method, status) in [
            ("item/started", "inProgress"),
            ("item/completed", "completed"),
        ] {
            let message = serde_json::json!({"method":method,"params":{"threadId":"thread","turnId":"turn",
                "item":{"type":"dynamicToolCall","id":"call-1","tool":"deck_memory_append",
                    "arguments":{"text":"PRIVATE_NOTE"},"contentItems":[{"type":"inputText","text":"PRIVATE_RESULT"}],"status":status}}});
            p.message(&message, &mut |_| Ok(()), &mut |event| public.push(event))
                .unwrap();
        }
        assert!(public.is_empty());
    }

    #[test]
    #[ignore = "Uses existing ChatGPT login for two small private notebook tool checks"]
    fn real_notebook_tools_edit_and_resume_without_returning_full_notes() {
        let executable = std::env::var_os("MD_COACH_TEST_CODEX")
            .map(PathBuf::from)
            .expect("explicit Codex path");
        let context = Conversation::default();
        let notebook = std::sync::Arc::new(
            crate::coach::notebook::Notebook::new("KEEP_THIS_PARAGRAPH\n\nOLD_RULE").unwrap(),
        );
        let mut options = CodexOptions {
            executable,
            model: Some(real_test_model()),
            reasoning_effort: Some("low".into()),
            fast_mode: false,
            timeout_seconds: 90,
            web_search: false,
            notebook: Some(notebook.clone()),
            state_snapshot: None,
            custom_provider: real_test_provider(),
        };
        let flag = AtomicBool::new(false);
        let prompt = "这是工具集成测试。当前私有笔记有 KEEP_THIS_PARAGRAPH 和 OLD_RULE 两段。只调用 deck_memory_edit 把 OLD_RULE 替换成 NEW_RULE，不调用其他工具。工具成功后只返回 {\"answer_markdown\":\"完成\",\"memory\":{\"decision\":\"update\"}}，不要返回笔记正文。";
        let reply = super::super::run_in_conversation(
            prompt,
            &std::env::temp_dir(),
            &options,
            &flag,
            &context,
            |_| {},
        )
        .unwrap();
        let changed = notebook.changed_notes().unwrap().unwrap();
        assert_eq!(changed, "KEEP_THIS_PARAGRAPH\n\nNEW_RULE");
        assert!(!reply.text.contains("KEEP_THIS_PARAGRAPH"));
        assert!(!reply.text.contains("notes_markdown"));
        let next = std::sync::Arc::new(crate::coach::notebook::Notebook::new(&changed).unwrap());
        options.notebook = Some(next.clone());
        let reply = super::super::run_in_conversation("继续工具测试：本轮笔记副本已经包含刚才的修改。调用 deck_memory_append 只追加 SECOND_RULE。成功后只返回 {\"answer_markdown\":\"完成\",\"memory\":{\"decision\":\"update\"}}。", &std::env::temp_dir(), &options, &flag, &context, |_| {}).unwrap();
        assert!(next
            .changed_notes()
            .unwrap()
            .unwrap()
            .contains("SECOND_RULE"));
        assert!(!notebook
            .changed_notes()
            .unwrap()
            .unwrap()
            .contains("SECOND_RULE"));
        assert!(!reply.text.contains("notes_markdown"));
    }
    fn fake_auth() -> ExternalAuth {
        parse_auth(br#"{"auth_mode":"chatgpt","tokens":{"access_token":"synthetic-access-token-only-for-tests","account_id":"synthetic-account","refresh_token":"MUST_NOT_COPY"}}"#).unwrap()
    }
    fn options() -> CodexOptions {
        CodexOptions {
            custom_provider: None,
            executable: "codex.exe".into(),
            model: Some("model".into()),
            reasoning_effort: None,
            fast_mode: false,
            timeout_seconds: 60,
            web_search: true,
            notebook: None,
            state_snapshot: None,
        }
    }
    #[test]
    fn external_auth_frame_has_only_needed_fields() {
        let auth = fake_auth();
        let frame = login_frame(&auth).unwrap();
        let value: Value = serde_json::from_slice(&frame.0 .0).unwrap();
        assert_eq!(value["params"]["type"], "chatgptAuthTokens");
        assert_eq!(value["params"].as_object().unwrap().len(), 3);
        assert!(!String::from_utf8_lossy(&frame.0 .0).contains("MUST_NOT_COPY"));
        assert!(parse_auth(br#"{"auth_mode":"apikey","tokens":{"access_token":"synthetic-access-token","account_id":"a"}}"#).is_err());
    }
    #[test]
    fn login_requires_response_completion_and_external_mode() {
        let options = options();
        let mut p = Protocol::new(
            "prompt",
            Path::new("scratch"),
            &options,
            Some(fake_auth()),
            None,
        );
        let mut frames = Vec::new();
        let mut send = |frame: Frame| {
            frames.push(frame);
            Ok(())
        };
        p.message(
            &serde_json::json!({"id":1,"result":{}}),
            &mut send,
            &mut |_| {},
        )
        .unwrap();
        p.message(
            &serde_json::json!({"id":2,"result":{"type":"chatgptAuthTokens"}}),
            &mut send,
            &mut |_| {},
        )
        .unwrap();
        assert!(!p.thread_requested);
        p.message(&serde_json::json!({"method":"account/login/completed","params":{"loginId":null,"success":true}}),&mut send,&mut |_|{}).unwrap();
        assert!(!p.thread_requested);
        p.message(&serde_json::json!({"method":"account/updated","params":{"authMode":"chatgptAuthTokens"}}),&mut send,&mut |_|{}).unwrap();
        assert!(p.thread_requested);
        assert!(!p.turn_requested);
    }
    #[test]
    fn approvals_are_declined_and_legacy_uses_abort() {
        let options = options();
        let mut p = Protocol::new("", Path::new("scratch"), &options, Some(fake_auth()), None);
        for (method, expected) in [
            (
                "item/fileChange/requestApproval",
                serde_json::json!({"decision":"decline"}),
            ),
            (
                "execCommandApproval",
                serde_json::json!({"decision":"abort"}),
            ),
            (
                "item/permissions/requestApproval",
                serde_json::json!({"permissions":{},"scope":"turn"}),
            ),
        ] {
            let mut frames = Vec::new();
            assert!(p
                .message(
                    &serde_json::json!({"id":99,"method":method,"params":{"secret":"not echoed"}}),
                    &mut |frame| {
                        frames.push(frame);
                        Ok(())
                    },
                    &mut |_| {}
                )
                .is_err());
            let result: Value = serde_json::from_slice(&frames[0].0 .0).unwrap();
            assert_eq!(result["result"], expected);
        }
    }
    #[test]
    fn server_configuration_keeps_host_off_and_auth_ephemeral() {
        let args = server_args(
            &options(),
            Path::new(r"C:\scratch"),
            Path::new(r"C:\scratch\home"),
        )
        .unwrap();
        assert!(args
            .iter()
            .any(|arg| arg == "cli_auth_credentials_store=\"ephemeral\""));
        assert!(args.iter().any(|arg| arg == "sandbox_mode=\"read-only\""));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--disable" && pair[1] == "code_mode_host"));
        assert!(!args
            .iter()
            .any(|arg| arg.to_string_lossy().contains("synthetic-access")));
    }
    #[test]
    fn generated_credential_artifacts_are_detected_before_owned_cleanup() {
        let scratch = ScratchDir::new(&std::env::temp_dir()).unwrap();
        let mut home = IsolatedHome::new(&scratch.path).unwrap();
        let auth = fake_auth();
        std::fs::write(home.path.join("fake-log"), &auth.token.0).unwrap();
        assert!(home.audit(&[("访问令牌", &auth.token.0)]).is_err());
        home.cleanup().unwrap();
        assert!(!home.path.exists());
    }
    #[test]
    fn exact_short_token_and_account_are_never_returned_in_rpc_errors() {
        let options = options();
        let p = Protocol::new("", Path::new("scratch"), &options, Some(fake_auth()), None);
        for secret in [
            p.auth.as_ref().unwrap().token(),
            p.auth.as_ref().unwrap().account(),
        ] {
            let error = p.safe_protocol_error(
                &serde_json::json!({"error":{"message":format!("upstream detail {secret}")}}),
            );
            assert!(!error.contains(secret));
            assert!(error.contains("诊断已隐藏"));
        }
        let error = p.safe_protocol_error(
            &serde_json::json!({"error":{"message":"synthetic-acco\u{0}unt"}}),
        );
        assert!(!error.contains("synthetic-account"));
    }
    #[test]
    fn account_identifier_artifacts_are_allowed_but_tokens_and_auth_files_are_not() {
        let scratch = ScratchDir::new(&std::env::temp_dir()).unwrap();
        let mut home = IsolatedHome::new(&scratch.path).unwrap();
        let auth = fake_auth();
        std::fs::create_dir_all(home.path.join("sessions")).unwrap();
        std::fs::write(home.path.join("state_5.sqlite-wal"), &auth.account.0).unwrap();
        std::fs::write(
            home.path.join("sessions").join("rollout.jsonl"),
            &auth.account.0,
        )
        .unwrap();
        assert!(home.audit(&[("访问令牌", &auth.token.0)]).is_ok());
        let old = SecretBytes(b"synthetic-old-token".to_vec());
        std::fs::write(home.path.join("sessions").join("old.log"), &old.0).unwrap();
        let error = home
            .audit(&[("访问令牌", &auth.token.0), ("旧访问令牌", &old.0)])
            .unwrap_err();
        assert!(error.contains("旧访问令牌") && !error.contains("synthetic"));
        std::fs::remove_file(home.path.join("sessions").join("old.log")).unwrap();
        std::fs::write(home.path.join("auth.json"), b"{}").unwrap();
        assert!(home
            .audit(&[("访问令牌", &auth.token.0)])
            .unwrap_err()
            .contains("登录文件"));
        home.cleanup().unwrap();
        assert!(!home.path.exists());
    }
    #[test]
    fn thread_policy_rejects_wrong_provider_or_workspace() {
        let options = options();
        let mut p = Protocol::new(
            "",
            Path::new(r"C:\scratch"),
            &options,
            Some(fake_auth()),
            None,
        );
        let mut response = serde_json::json!({"thread":{"id":"thread"},"model":"model","modelProvider":"other","cwd":"C:\\scratch","approvalPolicy":"never","sandbox":{"type":"readOnly"},"serviceTier":"default"});
        assert!(p.accept_thread(&response).is_err());
        response["modelProvider"] = "openai".into();
        response["cwd"] = "C:\\other".into();
        assert!(p.accept_thread(&response).is_err());
        response["cwd"] = "\\\\?\\C:\\scratch".into();
        assert!(p.accept_thread(&response).is_ok());
    }

    fn custom_options() -> CodexOptions {
        let mut options = options();
        options.custom_provider = Some(std::sync::Arc::new(super::super::CustomProvider::new(
            crate::coach::endpoint::Endpoint::new(
                "https://gateway.example/v1/",
                Some("synthetic-gateway-key".into()),
                [("X-Gw-Key", "synthetic-header-secret")],
            )
            .unwrap(),
        )));
        options
    }

    #[test]
    fn custom_provider_is_configured_without_secrets_on_the_command_line() {
        let custom = custom_options();
        let args = server_args(&custom, Path::new(r"C:\scratch"), Path::new(r"C:\home")).unwrap();
        let text: Vec<String> = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let joined = text.join("\n");
        assert!(!joined.contains("synthetic-gateway-key"));
        assert!(!joined.contains("synthetic-header-secret"));
        assert!(text.contains(&"model_provider=\"md_coach_gateway\"".to_owned()));
        assert!(!text.contains(&"model_provider=\"openai\"".to_owned()));
        for expected in [
            "model_providers.md_coach_gateway.base_url=\"https://gateway.example/v1\"",
            "model_providers.md_coach_gateway.wire_api=\"responses\"",
            "model_providers.md_coach_gateway.requires_openai_auth=false",
            "model_providers.md_coach_gateway.env_key=\"MD_COACH_PROVIDER_KEY\"",
            "model_providers.md_coach_gateway.env_http_headers={ \"X-Gw-Key\" = \"MD_COACH_PROVIDER_HEADER_0\" }",
        ] {
            assert!(text.contains(&expected.to_owned()), "{expected}");
        }
        let provider = custom.custom_provider.as_ref().unwrap();
        let environment = provider.environment();
        assert_eq!(environment.len(), 2);
        assert_eq!(environment[0].0, "MD_COACH_PROVIDER_KEY");
        assert_eq!(
            environment[1],
            (
                "MD_COACH_PROVIDER_HEADER_0".into(),
                "synthetic-header-secret".into()
            )
        );
        assert!(!format!("{provider:?}").contains("synthetic"));
        // The ChatGPT path still names the official service.
        let official =
            server_args(&options(), Path::new(r"C:\scratch"), Path::new(r"C:\home")).unwrap();
        assert!(official
            .iter()
            .any(|arg| arg == "model_provider=\"openai\""));
        assert!(!official
            .iter()
            .any(|arg| arg.to_string_lossy().contains("model_providers.")));
    }

    #[test]
    fn custom_provider_skips_the_login_and_requires_its_own_service() {
        let options = custom_options();
        let mut p = Protocol::new("question", Path::new(r"C:\scratch"), &options, None, None);
        let mut frames = Vec::new();
        p.message(
            &serde_json::json!({"id":1,"result":{"userAgent":"codex"}}),
            &mut |frame| {
                frames.push(frame);
                Ok(())
            },
            &mut |_| {},
        )
        .unwrap();
        let sent: Vec<Value> = frames
            .iter()
            .map(|frame| serde_json::from_slice(&frame.0 .0).unwrap())
            .collect();
        assert_eq!(sent[0]["method"], "initialized");
        assert!(sent
            .iter()
            .all(|frame| frame["method"] != "account/login/start"));
        let start = sent
            .iter()
            .find(|frame| frame["method"] == "thread/start")
            .unwrap();
        assert_eq!(start["params"]["modelProvider"], "md_coach_gateway");
        // Account notifications do not apply without a ChatGPT login.
        p.message(
            &serde_json::json!({"method":"account/updated","params":{"authMode":"apikey"}}),
            &mut |_| Ok(()),
            &mut |_| {},
        )
        .unwrap();
        let mut response = serde_json::json!({"thread":{"id":"t"},"model":"model","modelProvider":"openai","cwd":"C:\\scratch","approvalPolicy":"never","sandbox":{"type":"readOnly"},"serviceTier":"default"});
        assert!(p.accept_thread(&response).is_err());
        response["modelProvider"] = "md_coach_gateway".into();
        assert!(p.accept_thread(&response).is_ok());
        for secret in ["synthetic-gateway-key", "synthetic-header-secret"] {
            let error = p.safe_protocol_error(
                &serde_json::json!({"error":{"message":format!("upstream echoed {secret}")}}),
            );
            assert!(!error.contains(secret));
        }
        let kinds: Vec<_> = p.secrets().iter().map(|(kind, _)| *kind).collect();
        assert_eq!(kinds, ["渠道凭据", "渠道凭据"]);
        // A ChatGPT refresh request cannot be served without that login.
        assert!(p
            .server_request(
                "account/chatgptAuthTokens/refresh",
                &Value::from(9),
                &serde_json::json!({}),
                &mut |_| Ok(()),
            )
            .is_err());
    }

    #[test]
    fn followup_resumes_only_the_owned_thread_without_echoing_all_turns() {
        let options = options();
        let mut p = Protocol::new(
            "followup",
            Path::new(r"C:\scratch"),
            &options,
            Some(fake_auth()),
            None,
        );
        p.persistent = true;
        p.resume_thread = Some("owned-duel-thread".into());
        p.initialized = true;
        p.auth_response = true;
        p.auth_completed = true;
        p.auth_mode = true;
        let mut frames = Vec::new();
        p.message(
            &serde_json::json!({"method":"ready","params":{}}),
            &mut |frame| {
                frames.push(frame);
                Ok(())
            },
            &mut |_| {},
        )
        .unwrap();
        let request: Value = serde_json::from_slice(&frames[0].0 .0).unwrap();
        assert_eq!(request["method"], "thread/resume");
        assert_eq!(request["params"]["threadId"], "owned-duel-thread");
        assert_eq!(request["params"]["excludeTurns"], true);
        assert_eq!(request["params"]["sandbox"], "read-only");
        assert_eq!(request["params"]["approvalPolicy"], "never");
        assert!(request["params"].get("history").is_none());
        let mut response = serde_json::json!({"thread":{"id":"other-thread","ephemeral":false},"model":"model","modelProvider":"openai","cwd":"C:\\scratch","approvalPolicy":"never","sandbox":{"type":"readOnly"},"serviceTier":"default"});
        assert!(p.accept_thread(&response).is_err());
        response["thread"]["id"] = "owned-duel-thread".into();
        response["thread"]["ephemeral"] = true.into();
        assert!(p.accept_thread(&response).is_err());
        response["thread"]["ephemeral"] = false.into();
        assert!(p.accept_thread(&response).is_ok());
    }

    #[test]
    fn new_duel_starts_a_new_private_thread_and_last_owner_cleans_storage() {
        let options = options();
        let mut p = Protocol::new(
            "first question",
            Path::new(r"C:\scratch"),
            &options,
            Some(fake_auth()),
            None,
        );
        p.persistent = true;
        p.initialized = true;
        p.auth_response = true;
        p.auth_completed = true;
        p.auth_mode = true;
        let mut frames = Vec::new();
        p.message(
            &serde_json::json!({"method":"ready","params":{}}),
            &mut |frame| {
                frames.push(frame);
                Ok(())
            },
            &mut |_| {},
        )
        .unwrap();
        let request: Value = serde_json::from_slice(&frames[0].0 .0).unwrap();
        assert_eq!(request["method"], "thread/start");
        assert_eq!(request["params"]["ephemeral"], false);
        assert!(request["params"].get("threadId").is_none());

        let conversation = std::sync::Arc::new(Conversation::default());
        let scratch = ScratchDir::new(&std::env::temp_dir()).unwrap();
        let home = IsolatedHome::new(&scratch.path).unwrap();
        let path = scratch.path.clone();
        std::fs::create_dir(home.path.join("sessions")).unwrap();
        std::fs::write(
            home.path.join("sessions/fixture.jsonl"),
            "synthetic conversation",
        )
        .unwrap();
        *conversation.state.lock().unwrap() = Some(ConversationState {
            home,
            scratch,
            thread_id: Some("old".into()),
            account_hash: "fixture".into(),
        });
        let in_flight = conversation.clone();
        drop(conversation);
        assert!(path.exists());
        assert!(Conversation::default().state.lock().unwrap().is_none());
        drop(in_flight);
        assert!(!path.exists());
    }

    #[test]
    #[ignore = "Uses the existing ChatGPT login for three small real continuity checks"]
    fn real_duel_conversation_survives_process_restart_and_isolates_new_duel() {
        let executable = std::env::var_os("MD_COACH_TEST_CODEX")
            .map(PathBuf::from)
            .expect("explicit Codex path");
        let options = CodexOptions {
            executable,
            model: Some(real_test_model()),
            reasoning_effort: Some("low".into()),
            fast_mode: false,
            timeout_seconds: 90,
            web_search: false,
            notebook: None,
            state_snapshot: None,
            custom_provider: real_test_provider(),
        };
        let context = Conversation::default();
        let nonce = format!(
            "BLUE-{:x}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let instruction = "不使用任何工具。仅返回一个JSON对象：answer_markdown是你的答案，memory为{\"decision\":\"keep\",\"notes_markdown\":null}。";
        let first = format!("{instruction} 本局的测试暗号是{nonce}。记住它，只回答‘已记住’。");
        let cancel = AtomicBool::new(false);
        super::super::run_in_conversation(
            &first,
            &std::env::temp_dir(),
            &options,
            &cancel,
            &context,
            |_| {},
        )
        .unwrap();
        let id = context
            .state
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .thread_id
            .clone()
            .unwrap();
        let followup = format!("{instruction} 本局先前告诉你的测试暗号是什么？只回答暗号。如果没有告诉过你，就只回答UNKNOWN。");
        let second = super::super::run_in_conversation(
            &followup,
            &std::env::temp_dir(),
            &options,
            &cancel,
            &context,
            |_| {},
        )
        .unwrap();
        let answer: Value = serde_json::from_str(&second.text).unwrap();
        assert_eq!(answer["answer_markdown"].as_str().unwrap().trim(), nonce);
        assert_eq!(
            context
                .state
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .thread_id
                .as_deref(),
            Some(id.as_str())
        );
        let fresh = Conversation::default();
        let third = super::super::run_in_conversation(
            &followup,
            &std::env::temp_dir(),
            &options,
            &cancel,
            &fresh,
            |_| {},
        )
        .unwrap();
        let answer: Value = serde_json::from_str(&third.text).unwrap();
        assert_eq!(
            answer["answer_markdown"].as_str().unwrap().trim(),
            "UNKNOWN"
        );
        assert_ne!(
            fresh
                .state
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .thread_id
                .as_deref(),
            Some(id.as_str())
        );
        eprintln!("Verified: same-duel followup recalled prior context; a new duel had no previous context.");
    }
}
