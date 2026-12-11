//! OpenAI-compatible services: local servers (Ollama, LM Studio, vLLM,
//! llama.cpp) and hosted services or gateways, over either the chat
//! completions API or the Responses API.
//!
//! The adapter is stateless and has no tools: every request carries the full
//! state, and the controller supplies earlier turns as dialogue history. Only
//! sanitized, fixed messages leave this module as errors; response bodies,
//! headers and the API key are never copied into them.

use super::endpoint::Endpoint;
use super::provider::{
    validate_request, AgentConversation, AgentError, AgentErrorKind, AgentEvent, AgentProvider,
    AgentReply, AgentRequest, ConversationScope, ModelOption, ProviderCapabilities,
};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::time::{Duration, Instant};

const CAPABILITIES: ProviderCapabilities = ProviderCapabilities {
    web_search: false,
    conversation_memory: false,
};
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_LINE_BYTES: usize = 1024 * 1024;
/// The whole event stream, including hidden reasoning deltas: each token
/// arrives in its own JSON envelope of a few hundred bytes, so a long
/// thinking phase is many times larger than the answer it leads to. The
/// answer text itself stays bounded by `MAX_RESPONSE_BYTES`.
const MAX_STREAM_BYTES: usize = 64 * 1024 * 1024;

/// Which OpenAI endpoint a service speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum WireApi {
    /// `POST chat/completions`, the common denominator of local servers.
    #[default]
    Chat,
    /// `POST responses`, for services and gateways that only offer it.
    Responses,
}

impl WireApi {
    /// `null`/`"chat"` or `"responses"`; anything else is rejected.
    pub fn parse(name: Option<&str>) -> Result<Self, &'static str> {
        match name.map(|name| name.trim().to_ascii_lowercase()).as_deref() {
            None | Some("") | Some("chat") => Ok(Self::Chat),
            Some("responses") => Ok(Self::Responses),
            Some(_) => Err("模型接口类型只能是 \"chat\" 或 \"responses\"。"),
        }
    }
}

/// Request fields the adapter writes itself and that extra fields may not replace.
const RESERVED_FIELDS: &[&str] = &["model", "stream", "messages", "input", "store"];
const MAX_EXTRA_BODY_BYTES: usize = 4096;

#[derive(Clone)]
pub struct OpenAiProvider {
    endpoint: Endpoint,
    default_model: Option<String>,
    wire: WireApi,
    extra_body: serde_json::Map<String, Value>,
}

impl OpenAiProvider {
    /// A service without extra headers; `base_url` is the API root that
    /// contains `chat/completions` (or `responses`), such as
    /// `http://localhost:11434/v1`.
    pub fn new(
        base_url: &str,
        api_key: Option<String>,
        default_model: Option<String>,
    ) -> Result<Self, &'static str> {
        Self::from_endpoint(Endpoint::new(base_url, api_key, [])?, default_model)
    }

    pub fn from_endpoint(
        endpoint: Endpoint,
        default_model: Option<String>,
    ) -> Result<Self, &'static str> {
        if endpoint.is_secure() && !cfg!(windows) {
            return Err("此构建只支持 http:// 的模型服务地址。");
        }
        Ok(Self {
            endpoint,
            default_model: default_model
                .map(|model| model.trim().to_owned())
                .filter(|model| !model.is_empty() && !model.chars().any(char::is_control)),
            wire: WireApi::Chat,
            extra_body: serde_json::Map::new(),
        })
    }

    pub fn with_wire(mut self, wire: WireApi) -> Self {
        self.wire = wire;
        self
    }

    /// Extra top-level request fields, such as llama.cpp's
    /// `chat_template_kwargs`. They may not replace the fields the adapter
    /// writes, and the reasoning effort chosen for a request wins over them.
    pub fn with_extra_body(
        mut self,
        fields: Option<&serde_json::Map<String, Value>>,
    ) -> Result<Self, &'static str> {
        let Some(fields) = fields else {
            return Ok(self);
        };
        if fields
            .keys()
            .any(|key| RESERVED_FIELDS.contains(&key.as_str()))
            || serde_json::to_vec(fields).map_or(true, |bytes| bytes.len() > MAX_EXTRA_BODY_BYTES)
        {
            return Err("模型服务的附加请求字段无效。");
        }
        self.extra_body = fields.clone();
        Ok(self)
    }

    fn agent(&self, timeout: Duration) -> Result<ureq::Agent, AgentError> {
        let builder = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10).min(timeout))
            .timeout(timeout);
        #[cfg(windows)]
        let builder =
            builder.tls_connector(Arc::new(native_tls::TlsConnector::new().map_err(|_| {
                AgentError::new(AgentErrorKind::Network, "无法初始化系统 TLS，未发送请求。")
            })?));
        Ok(builder.build())
    }

    fn authorize(&self, request: ureq::Request) -> ureq::Request {
        let request = self
            .endpoint
            .headers()
            .iter()
            .fold(request, |request, (name, value)| request.set(name, value));
        match self.endpoint.api_key() {
            Some(key) => request.set("Authorization", &format!("Bearer {key}")),
            None => request,
        }
    }

    /// The configured model alone, for services that do not list models.
    fn configured_models(&self) -> Option<Vec<ModelOption>> {
        self.default_model.clone().map(|id| vec![model_option(id)])
    }

    fn request_body(&self, model: &str, prompt: &str, effort: Option<&str>) -> String {
        let mut body = match self.wire {
            WireApi::Chat => json!({"model":model,"stream":true,
                "messages":[{"role":"user","content":prompt}]}),
            WireApi::Responses => {
                let mut body = json!({"model":model,"stream":true,"store":false,"input":prompt});
                if let Some(effort) = effort.filter(|effort| !effort.trim().is_empty()) {
                    body["reasoning"] = json!({"effort":effort});
                }
                body
            }
        };
        for (key, value) in &self.extra_body {
            if body.get(key).is_none() {
                body[key] = value.clone();
            }
        }
        body.to_string()
    }

    fn endpoint(&self) -> String {
        match self.wire {
            WireApi::Chat => format!("{}/chat/completions", self.endpoint.base_url()),
            WireApi::Responses => format!("{}/responses", self.endpoint.base_url()),
        }
    }
}

fn model_option(id: String) -> ModelOption {
    ModelOption {
        label: id.clone(),
        id,
        reasoning_efforts: Vec::new(),
        default_reasoning_effort: None,
        supports_fast: false,
    }
}

fn transport_error(error: ureq::Error) -> AgentError {
    use AgentErrorKind as Kind;
    // The detail names the status or transport kind only: response bodies
    // and URLs can echo request data and are never copied.
    let (kind, message, detail) = match &error {
        ureq::Error::Status(code @ (401 | 403), _) => (
            Kind::Auth,
            "模型服务拒绝了密钥，请检查 API Key。",
            format!("HTTP {code}"),
        ),
        ureq::Error::Status(404, _) => (
            Kind::Model,
            "模型服务没有这个模型或接口地址不正确。",
            "HTTP 404".into(),
        ),
        ureq::Error::Status(429, _) => (
            Kind::RateLimit,
            "模型服务限流或额度不足，请稍后重试。",
            "HTTP 429".into(),
        ),
        ureq::Error::Status(code @ (400 | 413 | 422), _) => (
            Kind::Input,
            "模型服务拒绝了请求，可能是输入超过模型上下文长度。",
            format!("HTTP {code}"),
        ),
        ureq::Error::Status(code, _) => (
            Kind::Service,
            "模型服务返回错误，请稍后重试。",
            format!("HTTP {code}"),
        ),
        ureq::Error::Transport(transport) => (
            Kind::Network,
            "无法连接模型服务，请检查地址以及服务是否已启动。",
            format!("transport: {:?}", transport.kind()),
        ),
    };
    AgentError::new(kind, message).with_detail(detail)
}

impl AgentProvider for OpenAiProvider {
    fn available_models(&self) -> Result<Vec<ModelOption>, AgentError> {
        match self.listed_models() {
            Ok(models) => Ok(models),
            // Gateways often expose only the generation endpoint; a configured
            // model is still usable without the list.
            Err(error) => self.configured_models().ok_or(error),
        }
    }

    fn capabilities(&self) -> ProviderCapabilities {
        CAPABILITIES
    }

    fn new_conversation(&self, scope: ConversationScope) -> Arc<dyn AgentConversation> {
        Arc::new(OpenAiConversation {
            provider: self.clone(),
            scope,
        })
    }
}

impl OpenAiProvider {
    fn listed_models(&self) -> Result<Vec<ModelOption>, AgentError> {
        let agent = self.agent(Duration::from_secs(8))?;
        let response = self
            .authorize(agent.get(&format!("{}/models", self.endpoint.base_url())))
            .call()
            .map_err(transport_error)?;
        let mut body = Vec::new();
        response
            .into_reader()
            .take(MAX_RESPONSE_BYTES as u64 + 1)
            .read_to_end(&mut body)
            .map_err(|_| AgentError::new(AgentErrorKind::Network, "读取模型列表失败。"))?;
        let listed = serde_json::from_slice::<Value>(&body)
            .ok()
            .filter(|_| body.len() <= MAX_RESPONSE_BYTES)
            .ok_or(AgentError::new(
                AgentErrorKind::Output,
                "模型服务返回的模型列表无法识别。",
            ))?;
        let mut ids = model_ids(&listed);
        // A configured model stays selectable even if the server omits it.
        if let Some(model) = &self.default_model {
            if !ids.contains(model) {
                ids.insert(0, model.clone());
            }
        }
        Ok(ids.into_iter().map(model_option).collect())
    }
}

fn model_ids(listed: &Value) -> Vec<String> {
    listed["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry["id"].as_str())
        .filter(|id| !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control))
        .take(256)
        .map(str::to_owned)
        .collect()
}

struct OpenAiConversation {
    provider: OpenAiProvider,
    scope: ConversationScope,
}

enum Incoming {
    Line(String),
    End,
    Failed(AgentError),
}

impl AgentConversation for OpenAiConversation {
    fn send(
        &self,
        request: AgentRequest<'_>,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<AgentReply, AgentError> {
        validate_request(&request, CAPABILITIES, cancel)?;
        let model = request
            .options
            .model
            .clone()
            .filter(|model| !model.trim().is_empty())
            .or_else(|| self.provider.default_model.clone())
            .ok_or(AgentError::new(
                AgentErrorKind::Input,
                "请先在设置里选择模型。",
            ))?;
        let timeout = Duration::from_secs(request.options.timeout_seconds);
        let deadline = Instant::now() + timeout;
        let body = self.provider.request_body(
            &model,
            request.prompt,
            request.options.reasoning_effort.as_deref(),
        );
        on_event(AgentEvent::Status("正在连接模型服务…".into()));
        // The blocking HTTP read lives on its own thread so that cancellation
        // and the deadline are honored even while the server is silent.
        let (tx, rx) = mpsc::channel();
        let provider = self.provider.clone();
        std::thread::Builder::new()
            .name("coach-openai-http".into())
            .spawn(move || {
                let outcome = (|| {
                    // The caller's deadline reports the timeout; the socket's
                    // own limit only makes sure this thread ends afterwards.
                    let agent = provider.agent(timeout + Duration::from_secs(2))?;
                    let response = provider
                        .authorize(
                            agent
                                .post(&provider.endpoint())
                                .set("Content-Type", "application/json")
                                .set("Accept", "text/event-stream"),
                        )
                        .send_string(&body)
                        .map_err(transport_error)?;
                    let mut reader = BufReader::new(response.into_reader());
                    let mut total = 0usize;
                    loop {
                        let mut line = Vec::new();
                        let read = reader
                            .by_ref()
                            .take(MAX_LINE_BYTES as u64 + 1)
                            .read_until(b'\n', &mut line)
                            .map_err(|_| {
                                AgentError::new(
                                    AgentErrorKind::Network,
                                    "模型服务连接中断，未保存部分结果。",
                                )
                            })?;
                        if read == 0 {
                            return Ok(());
                        }
                        total += read;
                        if read > MAX_LINE_BYTES || total > MAX_STREAM_BYTES {
                            return Err(AgentError::new(
                                AgentErrorKind::Output,
                                "模型服务输出超过大小限制。",
                            ));
                        }
                        let line = String::from_utf8(line).map_err(|_| {
                            AgentError::new(AgentErrorKind::Output, "模型服务输出不是有效文本。")
                        })?;
                        if tx.send(Incoming::Line(line)).is_err() {
                            return Ok(()); // The request was cancelled or timed out.
                        }
                    }
                })();
                let _ = tx.send(match outcome {
                    Ok(()) => Incoming::End,
                    Err(error) => Incoming::Failed(error),
                });
            })
            .map_err(|_| AgentError::new(AgentErrorKind::Other, "无法启动模型请求线程。"))?;

        let mut stream = StreamText::default();
        let mut last_public = String::new();
        let mut announced = false;
        loop {
            if cancel.load(Ordering::Acquire) {
                return Err(AgentError::new(AgentErrorKind::Cancelled, "已取消分析。"));
            }
            if Instant::now() >= deadline {
                return Err(AgentError::new(
                    AgentErrorKind::Timeout,
                    "分析超时，本次请求已停止。",
                ));
            }
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(Incoming::Line(line)) => {
                    if !announced {
                        announced = true;
                        on_event(AgentEvent::Status("请求已提交，等待模型输出…".into()));
                    }
                    if stream.line(&line)? && self.scope != ConversationScope::Research {
                        let visible = visible_text(&stream.text, false);
                        if visible != last_public {
                            last_public = visible.clone();
                            // A JSON envelope is decoded by the controller;
                            // plain prose is already the public answer.
                            on_event(if visible.trim_start().starts_with('{') {
                                AgentEvent::AssistantText(visible)
                            } else {
                                AgentEvent::PublicText(visible)
                            });
                        }
                    }
                    if stream.done {
                        break;
                    }
                }
                Ok(Incoming::End) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Ok(Incoming::Failed(error)) => return Err(error),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
        let text = visible_text(&stream.text, true);
        if text.trim().is_empty() {
            return Err(AgentError::new(
                AgentErrorKind::Output,
                "模型没有返回内容，请重试或更换模型。",
            ));
        }
        Ok(AgentReply {
            text: match self.scope {
                ConversationScope::Duel | ConversationScope::Judge => interaction_envelope(&text),
                ConversationScope::Research => text,
            },
            model_label: model,
            web_search_completed: false,
        })
    }
}

/// Accumulates assistant text from either a server-sent event stream or one
/// ordinary JSON body (servers that ignore `stream`).
#[derive(Default)]
struct StreamText {
    text: String,
    body: String,
    done: bool,
}

impl StreamText {
    /// Returns true when the visible text grew.
    fn line(&mut self, line: &str) -> Result<bool, AgentError> {
        let trimmed = line.trim();
        if let Some(data) = trimmed.strip_prefix("data:") {
            let data = data.trim();
            if data == "[DONE]" {
                self.done = true;
                return Ok(false);
            }
            let Ok(event) = serde_json::from_str::<Value>(data) else {
                return Ok(false); // Keep-alives and vendor extensions.
            };
            return self.event(&event);
        }
        if trimmed.is_empty() || trimmed.starts_with(':') || trimmed.starts_with("event:") {
            return Ok(false);
        }
        // Not an event stream: collect the body until it parses as a whole.
        self.body.push_str(line);
        match serde_json::from_str::<Value>(&self.body) {
            Ok(event) => {
                self.done = true;
                self.event(&event)
            }
            Err(_) => Ok(false),
        }
    }

    fn event(&mut self, event: &Value) -> Result<bool, AgentError> {
        let kind = event["type"].as_str().unwrap_or_default();
        if event.get("error").is_some_and(|error| !error.is_null())
            || matches!(kind, "error" | "response.failed" | "response.incomplete")
        {
            return Err(
                AgentError::new(AgentErrorKind::Service, "模型服务在生成过程中返回错误。")
                    .with_detail(stream_error_detail(event)),
            );
        }
        let piece = if kind == "response.output_text.delta" {
            event["delta"].as_str().unwrap_or_default().to_owned()
        } else if kind == "response.completed" || event["object"] == "response" {
            // The final Responses object repeats text that already streamed;
            // use it only when nothing arrived as deltas.
            self.done = true;
            let response = if kind.is_empty() {
                event
            } else {
                &event["response"]
            };
            if !self.text.is_empty() {
                return Ok(false);
            }
            response_text(response)
        } else {
            let choice = &event["choices"][0];
            // Reasoning fields (`reasoning_content`, `reasoning`) are never shown.
            choice["delta"]["content"]
                .as_str()
                .or_else(|| choice["message"]["content"].as_str())
                .unwrap_or_default()
                .to_owned()
        };
        let piece = piece.as_str();
        if piece.is_empty() {
            return Ok(false);
        }
        if self.text.len() + piece.len() > MAX_RESPONSE_BYTES {
            return Err(AgentError::new(
                AgentErrorKind::Output,
                "模型服务输出超过大小限制。",
            ));
        }
        self.text.push_str(piece);
        Ok(true)
    }
}

/// Identifies a mid-stream error by its machine-readable code and type only;
/// free-text messages can echo the request and are not copied.
fn stream_error_detail(event: &Value) -> String {
    let error = [&event["error"], &event["response"]["error"]]
        .into_iter()
        .find(|error| error.is_object())
        .cloned()
        .unwrap_or(Value::Null);
    let token = |value: &Value| {
        value
            .as_str()
            .filter(|text| {
                text.len() <= 64
                    && text
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || "_-.".contains(ch))
            })
            .map(str::to_owned)
    };
    let mut parts = vec![format!(
        "event={}",
        token(&event["type"]).unwrap_or_else(|| "-".into())
    )];
    if let Some(code) = token(&error["code"]) {
        parts.push(format!("code={code}"));
    }
    if let Some(kind) = token(&error["type"]) {
        parts.push(format!("type={kind}"));
    }
    if let Some(reason) = token(&event["response"]["incomplete_details"]["reason"]) {
        parts.push(format!("incomplete={reason}"));
    }
    parts.join(" ")
}

/// The visible text of a complete Responses object: `output_text` items of
/// its messages, never reasoning items.
fn response_text(response: &Value) -> String {
    response["output"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["type"] == "message")
        .flat_map(|item| item["content"].as_array().into_iter().flatten())
        .filter(|part| part["type"] == "output_text")
        .filter_map(|part| part["text"].as_str())
        .collect()
}

/// Remove inline reasoning blocks and a wrapping code fence. While streaming,
/// an unclosed reasoning block hides everything after its opening tag.
fn visible_text(text: &str, complete: bool) -> String {
    let mut visible = String::new();
    let mut rest = text;
    loop {
        let Some(start) = rest.find("<think>") else {
            visible.push_str(rest);
            break;
        };
        visible.push_str(&rest[..start]);
        match rest[start..].find("</think>") {
            Some(end) => rest = &rest[start + end + "</think>".len()..],
            None => break,
        }
    }
    // Some servers emit only the closing tag after separate reasoning output.
    if let Some(end) = visible.find("</think>") {
        visible.drain(..end + "</think>".len());
    }
    let mut visible = visible.trim();
    if !complete {
        // Hold back a partial opening tag at the very end.
        for cut in (1.."<think>".len()).rev() {
            if visible.ends_with(&"<think>"[..cut]) {
                visible = &visible[..visible.len() - cut];
                break;
            }
        }
        return visible.to_owned();
    }
    let unfenced = visible
        .strip_prefix("```json")
        .or_else(|| visible.strip_prefix("```"))
        .and_then(|inner| inner.strip_suffix("```"))
        .map(str::trim)
        .filter(|inner| inner.starts_with('{'));
    unfenced.unwrap_or(visible).to_owned()
}

/// The controller requires the interaction envelope. A model that follows the
/// requested JSON format passes through; plain prose becomes the answer with
/// the notes left untouched, so weaker local models still produce advice.
fn interaction_envelope(text: &str) -> String {
    let follows_format = serde_json::from_str::<Value>(text).ok().and_then(|value| {
        let answer = value.get("answer_markdown")?.as_str()?.to_owned();
        (!answer.trim().is_empty()).then_some(answer)
    });
    // Without tools this adapter cannot edit notes, so the decision is keep.
    json!({"answer_markdown":follows_format.unwrap_or_else(|| text.to_owned()),
        "memory":{"decision":"keep"}})
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coach::provider::{RunOptions, SearchPolicy};
    use std::io::Write;
    use std::net::TcpListener;

    fn options(model: Option<&str>, timeout_seconds: u64) -> RunOptions {
        RunOptions {
            model: model.map(str::to_owned),
            reasoning_effort: None,
            fast_mode: false,
            timeout_seconds,
            web_search: SearchPolicy::Optional,
            notebook: None,
            state_snapshot: None,
        }
    }

    /// Serves each canned response to one connection and returns what the
    /// clients sent. `None` keeps the connection open without answering.
    fn serve(responses: Vec<Option<String>>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut requests = Vec::new();
            let mut held = Vec::new();
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    head.push_str(&line);
                }
                let mut body = vec![0u8; length];
                reader.read_exact(&mut body).unwrap();
                requests.push(format!("{head}\n{}", String::from_utf8(body).unwrap()));
                match response {
                    Some(response) => {
                        stream.write_all(response.as_bytes()).unwrap();
                    }
                    None => held.push(stream),
                }
            }
            requests
        });
        (url, handle)
    }

    fn http(status: &str, content_type: &str, body: &str) -> Option<String> {
        Some(format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ))
    }

    fn sse(pieces: &[&str]) -> Option<String> {
        let mut body = String::from(": keep-alive\n\n");
        for piece in pieces {
            body.push_str(&format!(
                "data: {}\n\n",
                json!({"choices":[{"delta":{"content":piece,"reasoning_content":"PRIVATE_REASONING"}}]})
            ));
        }
        body.push_str("data: [DONE]\n\n");
        http("200 OK", "text/event-stream", &body)
    }

    #[test]
    fn long_hidden_reasoning_does_not_count_against_the_answer_limit() {
        // A thinking model streams each reasoning token in its own envelope;
        // 3 MiB of those once tripped the 2 MiB answer limit.
        let mut body = String::new();
        let thought = format!(
            "data: {}\n\n",
            json!({"choices":[{"delta":{"reasoning_content":"想".repeat(300)}}]})
        );
        while body.len() < 3 * 1024 * 1024 {
            body.push_str(&thought);
        }
        body.push_str(&format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"delta":{"content":"【发动】[[card:灰流丽]]"}}]})
        ));
        let (url, _server) = serve(vec![http("200 OK", "text/event-stream", &body)]);
        let (reply, _) = ask(&url, ConversationScope::Duel, Some("qwen"));
        let envelope: Value = serde_json::from_str(&reply.unwrap().text).unwrap();
        assert_eq!(envelope["answer_markdown"], "【发动】[[card:灰流丽]]");
    }

    fn ask(
        url: &str,
        scope: ConversationScope,
        model: Option<&str>,
    ) -> (Result<AgentReply, AgentError>, Vec<AgentEvent>) {
        let provider = OpenAiProvider::new(
            url,
            Some(" secret-key ".into()),
            Some("local-default".into()),
        )
        .unwrap();
        let mut events = Vec::new();
        let config = options(model, 10);
        let reply = provider.new_conversation(scope).send(
            AgentRequest {
                prompt: "PROMPT_TEXT",
                options: &config,
            },
            &AtomicBool::new(false),
            &mut |event| events.push(event),
        );
        (reply, events)
    }

    #[test]
    fn streamed_prose_becomes_the_public_answer_and_reasoning_stays_private() {
        let (url, server) = serve(vec![sse(&[
            "<think>先想",
            "一下</think>【发动】[[card:灰",
            "流丽]]：无效检索",
        ])]);
        let (reply, events) = ask(&url, ConversationScope::Duel, Some("qwen"));
        let reply = reply.unwrap();
        let envelope: Value = serde_json::from_str(&reply.text).unwrap();
        assert_eq!(
            envelope["answer_markdown"],
            "【发动】[[card:灰流丽]]：无效检索"
        );
        assert_eq!(envelope["memory"]["decision"], "keep");
        assert_eq!(
            (reply.model_label.as_str(), reply.web_search_completed),
            ("qwen", false)
        );
        let public: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::PublicText(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            public,
            ["【发动】[[card:灰", "【发动】[[card:灰流丽]]：无效检索"]
        );
        assert!(!format!("{events:?}{}", reply.text).contains("想"));
        assert!(!format!("{events:?}{}", reply.text).contains("PRIVATE_REASONING"));
        let request = server.join().unwrap().remove(0);
        assert!(request.starts_with("POST /v1/chat/completions "));
        assert!(request.contains("Bearer secret-key\r\n"));
        let body: Value = serde_json::from_str(request.rsplit('\n').next().unwrap()).unwrap();
        assert_eq!(body["model"], "qwen");
        assert_eq!(body["stream"], true);
        assert_eq!(
            body["messages"],
            json!([{"role":"user","content":"PROMPT_TEXT"}])
        );
    }

    #[test]
    fn json_envelopes_fences_and_unstreamed_bodies_are_accepted() {
        let envelope = r#"{"answer_markdown":"保留手坑","memory":{"decision":"update"}}"#;
        let plain =
            json!({"choices":[{"message":{"content":format!("```json\n{envelope}\n```")}}]});
        let (url, server) = serve(vec![
            sse(&[&envelope[..20], &envelope[20..]]),
            http("200 OK", "application/json", &plain.to_string()),
            http("200 OK", "application/json", &plain.to_string()),
        ]);
        let (reply, events) = ask(&url, ConversationScope::Duel, None);
        let parsed: Value = serde_json::from_str(&reply.unwrap().text).unwrap();
        // Without tools the notes cannot have changed, whatever the model says.
        assert_eq!(
            parsed,
            json!({"answer_markdown":"保留手坑","memory":{"decision":"keep"}})
        );
        assert!(events.iter().any(
            |event| matches!(event, AgentEvent::AssistantText(text) if text.starts_with('{'))
        ));
        assert!(!events
            .iter()
            .any(|event| matches!(event, AgentEvent::PublicText(_))));
        let (reply, _) = ask(&url, ConversationScope::Duel, None);
        let parsed: Value = serde_json::from_str(&reply.unwrap().text).unwrap();
        assert_eq!(parsed["answer_markdown"], "保留手坑");
        // Research output is handed to the learning validator untouched.
        let (reply, events) = ask(&url, ConversationScope::Research, None);
        assert_eq!(reply.unwrap().text, envelope);
        assert!(!events.iter().any(|event| matches!(
            event,
            AgentEvent::PublicText(_) | AgentEvent::AssistantText(_)
        )));
        let requests = server.join().unwrap();
        assert!(requests[0].contains("\"model\":\"local-default\""));
    }

    #[test]
    fn failures_are_fixed_messages_without_response_bodies_or_keys() {
        let (url, server) = serve(vec![
            http(
                "401 Unauthorized",
                "application/json",
                r#"{"error":"bad key secret-key"}"#,
            ),
            http("404 Not Found", "text/plain", "no such model"),
            sse(&["<think>只有思考</think>"]),
            http(
                "200 OK",
                "text/event-stream",
                "data: {\"error\":{\"message\":\"secret-key\"}}\n\n",
            ),
        ]);
        let expected = ["拒绝了密钥", "接口地址不正确", "没有返回内容", "返回错误"];
        for fragment in expected {
            let error = ask(&url, ConversationScope::Duel, None)
                .0
                .unwrap_err()
                .to_string();
            assert!(error.contains(fragment), "{error}");
            assert!(!error.contains("secret-key"));
        }
        server.join().unwrap();
        // Nothing is listening on this port any more.
        let error = ask(&url, ConversationScope::Duel, None)
            .0
            .unwrap_err()
            .to_string();
        assert!(error.contains("无法连接模型服务"), "{error}");
        let provider = OpenAiProvider::new(&url, None, None).unwrap();
        let config = options(None, 10);
        let error = provider
            .new_conversation(ConversationScope::Duel)
            .send(
                AgentRequest {
                    prompt: "x",
                    options: &config,
                },
                &AtomicBool::new(false),
                &mut |_| {},
            )
            .unwrap_err();
        assert!(error.to_string().contains("选择模型"));
    }

    #[test]
    fn a_silent_server_is_bounded_by_cancellation_and_the_deadline() {
        // A third connection never arrives, so the server thread keeps both
        // silent connections open for the rest of the test.
        let (url, _server) = serve(vec![None, None, None]);
        let provider = OpenAiProvider::new(&url, None, Some("m".into())).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            flag.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let config = options(None, 30);
        let error = provider
            .new_conversation(ConversationScope::Duel)
            .send(
                AgentRequest {
                    prompt: "x",
                    options: &config,
                },
                &cancel,
                &mut |_| {},
            )
            .unwrap_err();
        stopper.join().unwrap();
        assert!(error.to_string().contains("已取消"));
        assert!(started.elapsed() < Duration::from_secs(5));
        let config = options(None, 1);
        let error = provider
            .new_conversation(ConversationScope::Duel)
            .send(
                AgentRequest {
                    prompt: "x",
                    options: &config,
                },
                &AtomicBool::new(false),
                &mut |_| {},
            )
            .unwrap_err();
        assert!(error.to_string().contains("超时"));
    }

    #[test]
    fn models_are_listed_and_addresses_are_validated() {
        let listed =
            json!({"data":[{"id":"qwen2.5:14b"},{"id":""},{"object":"model"},{"id":"llama3"}]});
        let (url, server) = serve(vec![http(
            "200 OK",
            "application/json",
            &listed.to_string(),
        )]);
        let provider =
            OpenAiProvider::new(&format!("{url}/"), None, Some("pinned".into())).unwrap();
        let models = provider.available_models().unwrap();
        let ids: Vec<_> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, ["pinned", "qwen2.5:14b", "llama3"]);
        assert!(models
            .iter()
            .all(|m| m.reasoning_efforts.is_empty() && !m.supports_fast));
        assert!(server.join().unwrap()[0].starts_with("GET /v1/models "));
        assert!(!provider.capabilities().web_search);
        assert!(!provider.capabilities().conversation_memory);
        for invalid in ["localhost:11434", "ftp://host/v1", "http://a b/v1", ""] {
            assert!(
                OpenAiProvider::new(invalid, None, None).is_err(),
                "{invalid}"
            );
        }
        assert_eq!(
            OpenAiProvider::new("https://api.example.com/v1", None, None).is_ok(),
            cfg!(windows)
        );
    }

    fn responses_provider(url: &str) -> OpenAiProvider {
        OpenAiProvider::from_endpoint(
            Endpoint::new(
                url,
                Some("secret-key".into()),
                [("X-Gw-Key", " gateway-key ")],
            )
            .unwrap(),
            Some("gpt-gateway".into()),
        )
        .unwrap()
        .with_wire(WireApi::Responses)
    }

    fn send_with(
        provider: &OpenAiProvider,
        effort: Option<&str>,
    ) -> (Result<AgentReply, AgentError>, Vec<AgentEvent>) {
        let mut events = Vec::new();
        let mut config = options(None, 10);
        config.reasoning_effort = effort.map(str::to_owned);
        let reply = provider.new_conversation(ConversationScope::Duel).send(
            AgentRequest {
                prompt: "PROMPT_TEXT",
                options: &config,
            },
            &AtomicBool::new(false),
            &mut |event| events.push(event),
        );
        (reply, events)
    }

    #[test]
    fn responses_api_streams_deltas_with_gateway_headers_and_effort() {
        let mut body = String::new();
        for event in [
            json!({"type":"response.created","response":{"id":"r1","error":null}}),
            json!({"type":"response.reasoning_summary_text.delta","delta":"PRIVATE_REASONING"}),
            json!({"type":"response.output_text.delta","delta":"1. 【召唤】"}),
            json!({"type":"response.output_text.delta","delta":"灰流丽"}),
            json!({"type":"response.output_text.done","text":"1. 【召唤】灰流丽"}),
            json!({"type":"response.completed","response":{"output":[{"type":"message",
                "content":[{"type":"output_text","text":"1. 【召唤】灰流丽"}]}]}}),
        ] {
            let kind = event["type"].as_str().unwrap().to_owned();
            body.push_str(&format!("event: {kind}\ndata: {event}\n\n"));
        }
        let (url, server) = serve(vec![http("200 OK", "text/event-stream", &body)]);
        let (reply, events) = send_with(&responses_provider(&url), Some("low"));
        let reply = reply.unwrap();
        let answer: Value = serde_json::from_str(&reply.text).unwrap();
        // The completed object repeats the text; it must not be doubled.
        assert_eq!(answer["answer_markdown"], "1. 【召唤】灰流丽");
        assert_eq!(reply.model_label, "gpt-gateway");
        assert!(events
            .iter()
            .all(|event| !format!("{event:?}").contains("PRIVATE")));
        let request = &server.join().unwrap()[0];
        assert!(request.starts_with("POST /v1/responses "));
        let lower = request.to_ascii_lowercase();
        assert!(lower.contains("x-gw-key: gateway-key"));
        assert!(lower.contains("authorization: bearer secret-key"));
        let sent: Value = serde_json::from_str(request.split_once("\n\n").unwrap().1).unwrap();
        assert_eq!(
            sent,
            json!({"model":"gpt-gateway","stream":true,"store":false,"input":"PROMPT_TEXT",
                "reasoning":{"effort":"low"}})
        );
    }

    #[test]
    fn responses_api_accepts_a_whole_body_and_reports_failures() {
        let whole = json!({"object":"response","error":null,"output":[
            {"type":"reasoning","summary":[{"text":"PRIVATE"}]},
            {"type":"message","content":[{"type":"output_text","text":"你好"}]}]});
        let failed = format!(
            "data: {}\n\n",
            json!({"type":"response.failed","response":{"error":{"message":"PRIVATE_BODY"}}})
        );
        let (url, server) = serve(vec![
            http("200 OK", "application/json", &whole.to_string()),
            http("200 OK", "text/event-stream", &failed),
        ]);
        let provider = responses_provider(&url);
        let (reply, _) = send_with(&provider, None);
        let answer: Value = serde_json::from_str(&reply.unwrap().text).unwrap();
        assert_eq!(answer["answer_markdown"], "你好");
        let error = send_with(&provider, None).0.unwrap_err().to_string();
        assert!(!error.contains("PRIVATE"));
        let requests = server.join().unwrap();
        assert!(!requests[0].contains("reasoning"));
    }

    #[test]
    fn extra_body_fields_reach_the_server_without_replacing_core_fields() {
        let (url, server) = serve(vec![sse(&["好"])]);
        let extra: serde_json::Map<String, Value> = serde_json::from_value(
            json!({"chat_template_kwargs":{"reasoning_effort":"xhigh"},"temperature":0.6}),
        )
        .unwrap();
        let provider = OpenAiProvider::new(&url, None, Some("qwen4".into()))
            .unwrap()
            .with_extra_body(Some(&extra))
            .unwrap();
        let (reply, _) = send_with(&provider, None);
        reply.unwrap();
        let request = &server.join().unwrap()[0];
        let sent: Value = serde_json::from_str(request.split_once("\n\n").unwrap().1).unwrap();
        assert_eq!(sent["chat_template_kwargs"]["reasoning_effort"], "xhigh");
        assert_eq!(sent["temperature"], 0.6);
        assert_eq!(sent["model"], "qwen4");
        assert_eq!(sent["messages"][0]["content"], "PROMPT_TEXT");
        for reserved in ["model", "stream", "messages", "input", "store"] {
            let fields: serde_json::Map<String, Value> =
                serde_json::from_value(json!({reserved: "x"})).unwrap();
            assert!(
                OpenAiProvider::new(&url, None, None)
                    .unwrap()
                    .with_extra_body(Some(&fields))
                    .is_err(),
                "{reserved}"
            );
        }
        let huge: serde_json::Map<String, Value> =
            serde_json::from_value(json!({"x": "y".repeat(5000)})).unwrap();
        assert!(OpenAiProvider::new(&url, None, None)
            .unwrap()
            .with_extra_body(Some(&huge))
            .is_err());
    }

    #[test]
    fn unlisted_gateways_offer_the_configured_model() {
        // Nothing listens here, so the model list cannot be fetched.
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", closed.local_addr().unwrap());
        drop(closed);
        let provider = responses_provider(&url);
        let ids: Vec<_> = provider
            .available_models()
            .unwrap()
            .into_iter()
            .map(|model| model.id)
            .collect();
        assert_eq!(ids, ["gpt-gateway"]);
        assert!(OpenAiProvider::new(&url, None, None)
            .unwrap()
            .available_models()
            .is_err());
        // Header rules live in Endpoint; https is refused off Windows here.
        assert_eq!(
            OpenAiProvider::new("https://api.example.com/v1", None, None).is_ok(),
            cfg!(windows)
        );
        assert_eq!(WireApi::parse(None), Ok(WireApi::Chat));
        assert_eq!(WireApi::parse(Some(" Responses ")), Ok(WireApi::Responses));
        assert!(WireApi::parse(Some("completions")).is_err());
    }

    #[test]
    fn partial_reasoning_tags_never_leak_while_streaming() {
        let full = "<think>内部推理</think>公开[[card:甲]]";
        for (end, _) in full.char_indices().chain([(full.len(), ' ')]) {
            let visible = visible_text(&full[..end], false);
            assert!(
                !visible.contains("内部") && !visible.contains('<'),
                "{visible}"
            );
            assert!("公开[[card:甲]]".starts_with(&visible));
        }
        assert_eq!(visible_text(full, true), "公开[[card:甲]]");
        assert_eq!(visible_text("推理\n</think>\n答案", true), "答案");
        assert_eq!(
            visible_text("```\n不是 JSON\n```", true),
            "```\n不是 JSON\n```"
        );
    }
}
