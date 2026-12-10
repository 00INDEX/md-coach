//! Owned-thread/turn App Server notifications, with private envelopes kept local.
//! Transport/auth/server requests are deliberately outside this state machine.

use super::super::{
    clean_text, is_analysis, CodexEvent, EventDecoder, MAX_ANSWER_BYTES, MAX_ITEMS,
};
use crate::coach::answer_stream::public_answer_prefix;
use crate::coach::provider::{AgentActivity, Transcript, TranscriptPhase};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const MAX_PENDING: usize = 64;
const MAX_COMMENTARY_CHARS: usize = 16 * 1024;
const MAX_PENDING_BYTES: usize = 1024 * 1024;

fn web_activity(id: &str, item: &Value, complete: bool) -> AgentActivity {
    use sha2::{Digest, Sha256};
    let action = item.get("action").unwrap_or(&Value::Null);
    let fingerprint = format!(
        "{:x}",
        Sha256::digest(
            json!({"action":action,"query":item.get("query")})
                .to_string()
                .as_bytes()
        )
    );
    let kind = match action.get("type").and_then(Value::as_str) {
        Some("search") => "search",
        Some("openPage") => "open_page",
        Some("findInPage") => "find_in_page",
        _ => "other",
    };
    let safe = |text: &str| {
        super::super::redact_diagnostic(text)
            .chars()
            .take(256)
            .collect::<String>()
    };
    let mut targets = Vec::new();
    if matches!(kind, "search" | "other") {
        for query in action
            .get("query")
            .and_then(Value::as_str)
            .into_iter()
            .chain(
                action
                    .get("queries")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str),
            )
            .chain(item.get("query").and_then(Value::as_str))
        {
            let query = safe(query);
            if !query.is_empty() && !targets.contains(&query) && targets.len() < 4 {
                targets.push(query);
            }
        }
    } else {
        if let Some(url) = action
            .get("url")
            .and_then(Value::as_str)
            .and_then(public_url)
        {
            targets.push(url);
        }
        if let Some(pattern) = action.get("pattern").and_then(Value::as_str) {
            targets.push(safe(pattern));
        }
    }
    let failed = item.get("error").is_some_and(|error| !error.is_null())
        || item
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|status| matches!(status, "failed" | "cancelled" | "canceled"));
    AgentActivity::WebTool {
        id: id.into(),
        fingerprint,
        action: kind.into(),
        event: if !complete {
            "started"
        } else if failed {
            "failed"
        } else {
            "completed"
        }
        .into(),
        targets,
    }
}

/// The public identity of a page the model opened: host, decoded path and
/// short plain query values (such as `cid=4041`), so a journal shows which
/// page it was. Userinfo, fragments, credential-like parameters and
/// key-like path segments are dropped. Returns None for non-web URLs.
fn public_url(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "https" | "http") {
        return None;
    }
    let rest = rest.split('#').next().unwrap_or("");
    let (location, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (host, path) = location.split_once('/').unwrap_or((location, ""));
    if host.is_empty()
        || host.contains('@')
        || !host
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | ':' | '[' | ']'))
    {
        return None;
    }
    let mut shown = format!("{scheme}://{}", host.to_ascii_lowercase());
    for segment in path.split('/') {
        let segment = percent_decode(segment);
        shown.push('/');
        shown.push_str(if key_like(&segment) { "…" } else { &segment });
    }
    let parameters: Vec<String> = query
        .split('&')
        .filter_map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            let lower = name.to_ascii_lowercase();
            let plain_name = !name.is_empty()
                && name.len() <= 24
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
            let private = [
                "key", "token", "auth", "sig", "secret", "pass", "session", "code", "state",
            ]
            .iter()
            .any(|marker| lower.contains(marker));
            let value = percent_decode(value);
            let plain_value = value.chars().count() <= 40
                && !key_like(&value)
                && value
                    .chars()
                    .all(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.' | ' '));
            (plain_name && !private && plain_value).then(|| format!("{name}={value}"))
        })
        .collect();
    if !parameters.is_empty() {
        shown.push('?');
        shown.push_str(&parameters.join("&"));
    }
    Some(shown.chars().take(300).collect())
}

/// `%XX` sequences decoded when the result is printable UTF-8, so non-ASCII
/// slugs stay readable; otherwise the original text.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = |at: usize| {
            bytes
                .get(at)
                .and_then(|byte| (*byte as char).to_digit(16))
                .map(|digit| digit as u8)
        };
        match (bytes[index], hex(index + 1), hex(index + 2)) {
            (b'%', Some(high), Some(low)) => {
                decoded.push(high << 4 | low);
                index += 3;
            }
            (b'+', _, _) => {
                decoded.push(b' ');
                index += 1;
            }
            (byte, _, _) => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    match String::from_utf8(decoded) {
        Ok(text) if !text.chars().any(char::is_control) => text,
        _ => text.to_owned(),
    }
}

/// A token, signature or hash rather than a word: a JWT, a known secret
/// prefix, or 32+ characters with no word separator mixing letters and digits.
fn key_like(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let jwt = text.starts_with("eyJ") && text.matches('.').count() >= 2;
    let prefixed = ["sk-", "sess-", "ghp_", "github_pat_", "xoxb-", "xoxp-"]
        .iter()
        .any(|prefix| lower.starts_with(prefix));
    let opaque = text.len() >= 32
        && !text.contains(['-', '.', ' '])
        && text.chars().any(|ch| ch.is_ascii_digit())
        && text.chars().any(|ch| ch.is_ascii_alphabetic());
    jwt || prefixed || opaque
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Assistant,
    Reasoning,
    Commentary,
    Web,
    Plan,
    User,
    Compaction,
    Notebook,
    StateRead,
}

struct Item {
    kind: Kind,
    raw: String,
    completed: bool,
    final_phase: bool,
    public_seen: bool,
    reported_bytes: usize,
}

/// Contains complete private JSON envelopes. Intentionally no Debug/Serialize.
pub(super) struct StreamEvents {
    thread: Option<String>,
    turn: Option<String>,
    expecting: bool,
    confirmed: bool,
    done: bool,
    failed: bool,
    phase: &'static str,
    items: BTreeMap<String, Item>,
    pending: Vec<Value>,
    pending_bytes: usize,
    decoder: EventDecoder,
    final_text: Option<String>,
    final_explicit: bool,
    public_item: Option<String>,
    public_text: String,
    notebook_enabled: bool,
    state_read_enabled: bool,
}

impl StreamEvents {
    pub(super) fn new() -> Self {
        Self {
            thread: None,
            turn: None,
            expecting: false,
            confirmed: false,
            done: false,
            failed: false,
            phase: "waiting_for_thread",
            items: BTreeMap::new(),
            pending: Vec::new(),
            pending_bytes: 0,
            decoder: EventDecoder::default(),
            final_text: None,
            final_explicit: false,
            public_item: None,
            public_text: String::new(),
            notebook_enabled: false,
            state_read_enabled: false,
        }
    }

    pub(super) fn enable_notebook(&mut self, enabled: bool) {
        self.notebook_enabled = enabled;
    }

    pub(super) fn enable_state_read(&mut self, enabled: bool) {
        self.state_read_enabled = enabled;
    }

    pub(super) fn owns_active_turn(&self, thread: &str, turn: &str) -> bool {
        !self.failed
            && !self.done
            && self.expecting
            && self.thread.as_deref() == Some(thread)
            && self.turn.as_deref() == Some(turn)
    }

    pub(super) fn set_thread(&mut self, id: &str) -> Result<(), String> {
        if !valid_id(id) || self.thread.as_deref().is_some_and(|known| known != id) {
            return self.fail("App Server thread 身份不一致。");
        }
        self.thread = Some(id.into());
        self.phase = "waiting_for_turn";
        Ok(())
    }

    pub(super) fn expect_turn(&mut self) {
        if self.thread.is_none() || self.expecting || self.turn.is_some() {
            self.failed = true;
            self.phase = "failed";
            return;
        }
        self.expecting = true;
        self.phase = "starting_turn";
    }

    pub(super) fn bind_turn(&mut self, id: &str) -> Result<(), String> {
        if self.failed
            || !self.expecting
            || !valid_id(id)
            || self.turn.as_deref().is_some_and(|known| known != id)
        {
            return self.fail("App Server turn/start 回包身份不一致。");
        }
        self.turn = Some(id.into());
        self.confirmed = true;
        // A turn with no deltas can complete before its start response arrives.
        // Such buffered metadata is consumed now; never invent a stream from it.
        self.drain(&mut |_| {})
    }

    pub(super) fn completed(&self) -> bool {
        !self.failed && self.done && self.final_text.is_some()
    }

    pub(super) fn phase(&self) -> &str {
        self.phase
    }

    pub(super) fn output_bytes(&self) -> usize {
        self.items
            .values()
            .filter(|item| item.kind == Kind::Assistant)
            .map(|item| item.raw.len())
            .sum()
    }

    pub(super) fn notification(
        &mut self,
        message: &Value,
        emit: &mut impl FnMut(CodexEvent),
    ) -> Result<(), String> {
        if self.failed {
            return Err("App Server 流已失败，未接受后续输出。".into());
        }
        let result = self.notification_inner(message, emit);
        if result.is_err() {
            self.failed = true;
            self.phase = "failed";
            self.clear_public(emit);
        }
        result
    }

    fn notification_inner(
        &mut self,
        message: &Value,
        emit: &mut impl FnMut(CodexEvent),
    ) -> Result<(), String> {
        if message.get("id").is_some() {
            return Err("服务器请求或回包不得作为通知处理。".into());
        }
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .ok_or("App Server 通知缺少方法名。")?;
        if !matches!(
            method,
            "turn/started"
                | "turn/completed"
                | "item/started"
                | "item/completed"
                | "item/agentMessage/delta"
                | "item/reasoning/textDelta"
                | "item/reasoning/summaryTextDelta"
                | "item/reasoning/summaryPartAdded"
                | "error"
        ) {
            // Reasoning/plan/output deltas, auth metadata, heartbeats and any
            // unrecognized notification are never converted to visible text.
            return Ok(());
        }
        let params = message
            .get("params")
            .filter(|value| value.is_object())
            .ok_or("App Server 通知参数无效。")?;
        let thread = required_id(params, "threadId")?;
        if self.thread.as_deref() != Some(thread) {
            return Ok(());
        }
        if !self.expecting {
            return Err("未请求 turn 时收到对局分析输出。".into());
        }
        let turn = if matches!(method, "turn/started" | "turn/completed") {
            required_id(params.get("turn").ok_or("App Server turn 缺失。")?, "id")?
        } else {
            required_id(params, "turnId")?
        };
        if self.turn.as_deref().is_some_and(|known| known != turn) {
            return Ok(());
        }
        if self.turn.is_none() {
            if matches!(method, "turn/started" | "item/agentMessage/delta") {
                self.turn = Some(turn.into());
                self.phase = "running";
                self.feed(json!({"type":"turn.started"}), emit)?;
                self.drain(emit)?;
            } else {
                let size = message.to_string().len();
                if self.pending.len() >= MAX_PENDING
                    || self.pending_bytes.saturating_add(size) > MAX_PENDING_BYTES
                {
                    return Err("turn 身份确认前的通知超过缓冲限制。".into());
                }
                self.pending_bytes += size;
                self.pending.push(message.clone());
                return Ok(());
            }
        }
        match method {
            "turn/started" => {
                let status = params["turn"]
                    .get("status")
                    .and_then(Value::as_str)
                    .ok_or("App Server turn 状态缺失。")?;
                if status != "inProgress" {
                    return Err("App Server turn/started 状态无效。".into());
                }
                if !self.done {
                    self.phase = "running";
                }
            }
            "turn/completed" => {
                let turn = &params["turn"];
                if turn.get("status").and_then(Value::as_str) != Some("completed")
                    || turn.get("error").is_some_and(|error| !error.is_null())
                {
                    return Err("Codex turn 未成功完成，未保存部分结果。".into());
                }
                self.done = true;
                self.phase = "completed";
                self.feed(json!({"type":"turn.completed"}), emit)?;
            }
            "error" => {
                if params.get("willRetry").and_then(Value::as_bool) != Some(true) {
                    return Err(match error_category(&params["error"]) {
                        Some(category) => {
                            format!("Codex turn 返回错误（{category}），未保存部分结果。")
                        }
                        None => "Codex turn 返回错误，未保存部分结果。".into(),
                    });
                }
                if self.done {
                    return Err("完成后的 turn 返回重试错误。".into());
                }
                self.clear_public(emit);
                self.final_text = None;
                self.final_explicit = false;
                let mut discarded_bytes = 0;
                for (id, item) in &self.items {
                    if item.kind == Kind::Assistant && !item.completed && !item.raw.is_empty() {
                        discarded_bytes += item.raw.len();
                        emit(CodexEvent::Transcript(Transcript {
                            id: id.clone(),
                            phase: TranscriptPhase::Discarded,
                            text: item.raw.clone(),
                        }));
                    }
                }
                emit(CodexEvent::Activity(AgentActivity::Retry {
                    category: error_category(&params["error"]),
                    reason: retry_reason(&params["error"]),
                    discarded_bytes,
                }));
                for item in self.items.values_mut() {
                    if item.kind == Kind::Assistant {
                        item.raw.clear();
                        item.completed = false;
                        item.public_seen = false;
                    }
                }
                let web = self.decoder.web_search_completed;
                self.decoder = EventDecoder::default();
                self.decoder.web_search_completed = web;
                self.phase = "retrying";
                emit(CodexEvent::Status("连接正在恢复，等待模型继续返回…".into()));
            }
            "item/started" | "item/completed" => {
                self.item(params, method == "item/completed", emit)?
            }
            "item/agentMessage/delta" => {
                if is_analysis(message) || is_analysis(params) {
                    self.mark_reasoning(required_id(params, "itemId")?)?;
                } else {
                    self.delta(params, emit)?;
                }
            }
            "item/reasoning/textDelta"
            | "item/reasoning/summaryTextDelta"
            | "item/reasoning/summaryPartAdded" => {
                self.mark_reasoning(required_id(params, "itemId")?)?
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    fn drain(&mut self, emit: &mut impl FnMut(CodexEvent)) -> Result<(), String> {
        let pending = std::mem::take(&mut self.pending);
        self.pending_bytes = 0;
        for message in pending {
            self.notification(&message, emit)?;
        }
        Ok(())
    }

    fn mark_reasoning(&mut self, id: &str) -> Result<(), String> {
        if let Some(item) = self.items.get(id) {
            if item.kind != Kind::Reasoning {
                return Err("已登记的 item 被重新标为 reasoning，已停止显示。".into());
            }
        } else {
            if self.items.len() >= MAX_ITEMS {
                return Err("Codex item 数量超过限制。".into());
            }
            self.items.insert(
                id.into(),
                Item {
                    kind: Kind::Reasoning,
                    raw: String::new(),
                    completed: false,
                    final_phase: false,
                    public_seen: false,
                    reported_bytes: 0,
                },
            );
        }
        Ok(())
    }

    fn item(
        &mut self,
        params: &Value,
        complete: bool,
        emit: &mut impl FnMut(CodexEvent),
    ) -> Result<(), String> {
        let value = params
            .get("item")
            .filter(|value| value.is_object())
            .ok_or("App Server item 缺失。")?;
        let id = required_id(value, "id")?.to_owned();
        let type_name = value
            .get("type")
            .and_then(Value::as_str)
            .ok_or("App Server item 类型缺失。")?;
        let phase = match value.get("phase") {
            None | Some(Value::Null) => None,
            Some(Value::String(phase)) => Some(phase.as_str()),
            Some(_) => return Err("助手消息 phase 的类型无效，未显示内容。".into()),
        };
        let analysis = is_analysis(value) || is_analysis(params);
        let kind = match type_name {
            "agentMessage" if analysis => Kind::Reasoning,
            "agentMessage" if phase == Some("commentary") => Kind::Commentary,
            "agentMessage" if phase.is_none() || phase == Some("final_answer") => Kind::Assistant,
            "agentMessage" => return Err("未知的助手消息 phase，未显示内容。".into()),
            "reasoning" => Kind::Reasoning,
            "webSearch" => Kind::Web,
            "plan" => Kind::Plan,
            "userMessage" => Kind::User,
            "contextCompaction" => Kind::Compaction,
            "dynamicToolCall"
                if self.state_read_enabled
                    && value.get("namespace").is_none_or(Value::is_null)
                    && value.get("tool").and_then(Value::as_str) == Some("duel_state_read") =>
            {
                Kind::StateRead
            }
            "dynamicToolCall"
                if self.notebook_enabled
                    && value.get("namespace").is_none_or(Value::is_null)
                    && value
                        .get("tool")
                        .and_then(Value::as_str)
                        .is_some_and(crate::coach::notebook::known_tool) =>
            {
                Kind::Notebook
            }
            _ => return Err("模型请求了未允许的工具或 item 类型，已停止分析。".into()),
        };
        // A typed agent delta can precede item/started; only its phase was
        // unknown, not its agentMessage type. Learning it is commentary hides
        // the provisional candidate without mixing it into a later final item.
        if kind == Kind::Commentary
            && self.items.get(&id).is_some_and(|old| {
                old.kind == Kind::Assistant && !old.completed && !old.final_phase
            })
        {
            if self.public_item.as_deref() == Some(&id) {
                self.clear_public(emit);
            }
            let previous = self.items.get_mut(&id).unwrap();
            previous.kind = Kind::Commentary;
            previous.raw.clear();
        }
        if let Some(previous) = self.items.get(&id) {
            if previous.kind != kind {
                return Err("同一 item 的类型发生变化，未显示内容。".into());
            }
            if previous.completed {
                // Repeated lifecycle metadata must not silently replace a final.
                if complete
                    && (kind != Kind::Assistant
                        || value.get("text").and_then(Value::as_str) == Some(previous.raw.as_str()))
                {
                    return Ok(());
                }
                return Err("完成后的 item 收到不一致更新。".into());
            }
        } else {
            if self.items.len() >= MAX_ITEMS {
                return Err("Codex item 数量超过限制。".into());
            }
            self.items.insert(
                id.clone(),
                Item {
                    kind,
                    raw: String::new(),
                    completed: false,
                    final_phase: false,
                    public_seen: false,
                    reported_bytes: 0,
                },
            );
        }
        if kind == Kind::Assistant {
            let text = value
                .get("text")
                .and_then(Value::as_str)
                .ok_or("助手 item 缺少文本。")?;
            if text.len() > MAX_ANSWER_BYTES {
                return Err("Codex 回答超过大小限制。".into());
            }
            let item = self.items.get_mut(&id).unwrap();
            if !complete && !item.raw.is_empty() {
                // An empty start notification can arrive after an early typed delta.
                if !text.is_empty() && !item.raw.starts_with(text) {
                    return Err("item 起始文本与已接收 delta 不一致。".into());
                }
            } else {
                item.raw = text.into();
            }
            item.final_phase |= phase == Some("final_answer");
            if complete {
                item.completed = true;
                if !text.trim().is_empty() && (item.final_phase || !self.final_explicit) {
                    self.final_text = Some(text.into());
                    self.final_explicit = item.final_phase;
                }
            }
            if complete || item.raw.len() >= item.reported_bytes.saturating_add(4096) {
                item.reported_bytes = item.raw.len();
                emit(CodexEvent::Activity(AgentActivity::OutputProgress {
                    id: id.clone(),
                    bytes: item.raw.len(),
                    completed: complete,
                }));
            }
            let mut legacy = value.clone();
            legacy["type"] = Value::String("agent_message".into());
            legacy["text"] = Value::String(self.items[&id].raw.clone());
            self.feed(
                json!({"type":if complete {"item.completed"} else {"item.started"},"item":legacy}),
                emit,
            )?;
        } else {
            self.items.get_mut(&id).unwrap().completed = complete;
            match kind {
                Kind::Web => {
                    emit(CodexEvent::Activity(web_activity(&id, value, complete)));
                    self.phase = if complete { "running" } else { "web_search" };
                    let mut legacy = value.clone();
                    legacy["type"] = Value::String("web_search".into());
                    self.feed(json!({"type":if complete {"item.completed"} else {"item.started"},"item":legacy}), emit)?;
                }
                Kind::Plan | Kind::Compaction => {
                    emit(CodexEvent::Status("正在整理分析上下文…".into()))
                }
                Kind::Commentary => {
                    let text = value.get("text").and_then(Value::as_str).unwrap_or("");
                    if complete && !text.trim().is_empty() {
                        emit(CodexEvent::Transcript(Transcript {
                            id: id.clone(),
                            phase: TranscriptPhase::Commentary,
                            text: text.chars().take(MAX_COMMENTARY_CHARS).collect(),
                        }));
                    }
                }
                Kind::Reasoning | Kind::User | Kind::Notebook | Kind::StateRead => {}
                Kind::Assistant => unreachable!(),
            }
        }
        Ok(())
    }

    fn delta(&mut self, params: &Value, emit: &mut impl FnMut(CodexEvent)) -> Result<(), String> {
        if self.done {
            return Err("已完成 turn 后收到文本 delta。".into());
        }
        let id = required_id(params, "itemId")?.to_owned();
        let delta = params
            .get("delta")
            .and_then(Value::as_str)
            .ok_or("助手 delta 缺少文本。")?;
        if matches!(
            params.get("channel").and_then(Value::as_str),
            Some("analysis" | "reasoning")
        ) {
            return Ok(());
        }
        if !self.items.contains_key(&id) {
            if self.items.len() >= MAX_ITEMS {
                return Err("Codex item 数量超过限制。".into());
            }
            // This method is explicitly agentMessage/delta, not an untyped delta.
            self.items.insert(
                id.clone(),
                Item {
                    kind: Kind::Assistant,
                    raw: String::new(),
                    completed: false,
                    final_phase: false,
                    public_seen: false,
                    reported_bytes: 0,
                },
            );
        }
        let item = self.items.get_mut(&id).unwrap();
        if matches!(item.kind, Kind::Reasoning | Kind::Commentary) {
            return Ok(());
        }
        if item.kind != Kind::Assistant || item.completed {
            return Err("文本 delta 的 item 身份无效。".into());
        }
        if item.raw.len().saturating_add(delta.len()) > MAX_ANSWER_BYTES {
            return Err("Codex 回答超过大小限制。".into());
        }
        item.raw.push_str(delta);
        if item.reported_bytes == 0 && !item.raw.is_empty()
            || item.raw.len() >= item.reported_bytes.saturating_add(4096)
        {
            item.reported_bytes = item.raw.len();
            emit(CodexEvent::Activity(AgentActivity::OutputProgress {
                id: id.clone(),
                bytes: item.raw.len(),
                completed: false,
            }));
        }
        let public = match public_answer_prefix(&item.raw) {
            Ok(Some(prefix)) => {
                item.public_seen = true;
                Some(clean_text(&prefix))
            }
            Ok(None) => None,
            Err(_) if !item.public_seen => None, // Plain public preambles are not JSON answers.
            Err(_) => return Err("公开答案流不符合 JSON 协议，未保存部分结果。".into()),
        };
        let raw = item.raw.clone();
        // Reuse legacy item policy/completion tracking, but consume its private
        // AssistantText internally. PublicText comes ONLY from this real delta.
        self.feed(
            json!({"type":"item.updated","item":{"id":id,"type":"agent_message","text":raw}}),
            emit,
        )?;
        if let Some(public) = public {
            if self.public_item.as_deref() != Some(&id) {
                self.clear_public(emit);
                self.public_item = Some(id);
            }
            if public != self.public_text {
                self.public_text = public.clone();
                emit(CodexEvent::PublicText(public));
            }
        }
        self.phase = "running";
        Ok(())
    }

    fn feed(&mut self, value: Value, emit: &mut impl FnMut(CodexEvent)) -> Result<(), String> {
        let bytes = serde_json::to_vec(&value).map_err(|_| "无法编码内部事件。".to_owned())?;
        self.decoder.line(&bytes, &mut |event| {
            if let CodexEvent::Status(status) = event {
                emit(CodexEvent::Status(status));
            }
        })
    }

    fn clear_public(&mut self, emit: &mut impl FnMut(CodexEvent)) {
        if !self.public_text.is_empty() {
            emit(CodexEvent::PublicText(String::new()));
        }
        self.public_text.clear();
        self.public_item = None;
    }

    fn fail<T>(&mut self, message: &str) -> Result<T, String> {
        self.failed = true;
        self.phase = "failed";
        Err(message.into())
    }

    pub(super) fn finish(self) -> Result<(String, bool), String> {
        if self.failed || !self.confirmed || !self.done {
            return Err("App Server 未确认成功完成，未保存部分结果。".into());
        }
        let web = self.decoder.web_search_completed;
        // Its visible text is not returned: app-specific schema validation needs
        // the authoritative private JSON envelope, not a display-filtered rewrite.
        let _ = self.decoder.finish()?;
        let text = self
            .final_text
            .filter(|text| !text.trim().is_empty())
            .ok_or("App Server 没有完成的助手回答。")?;
        Ok((text, web))
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control)
}
fn required_id<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|id| valid_id(id))
        .ok_or_else(|| "App Server 通知缺少有效身份字段。".into())
}

/// The machine-readable category of an app-server error, such as
/// `usageLimitExceeded` or `httpConnectionFailed 401`. Only enum names and an
/// HTTP status are used; the free-text message may echo upstream details.
/// Codex's own retry message (e.g. a disconnect or an incomplete response)
/// with any details, redacted, so a journal shows why output started over.
fn retry_reason(error: &Value) -> String {
    let text = [error.get("message"), error.get("additionalDetails")]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" | ");
    super::super::redact_diagnostic(&text)
}

fn error_category(error: &Value) -> Option<String> {
    let info = error.get("codexErrorInfo")?;
    let safe = |name: &str| {
        (!name.is_empty() && name.len() <= 48 && name.chars().all(|ch| ch.is_ascii_alphanumeric()))
            .then(|| name.to_owned())
    };
    if let Some(name) = info.as_str() {
        return safe(name);
    }
    let (name, detail) = info.as_object()?.iter().next()?;
    let name = safe(name)?;
    Some(match detail.get("httpStatusCode").and_then(Value::as_u64) {
        Some(status) if status < 1000 => format!("{name} {status}"),
        _ => name,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_records_public_tool_targets_without_private_content_or_credentials() {
        let item = json!({"query":"卡片展开","action":{"type":"search","queries":["卡片展开","Bearer secret-token"]},
            "reasoning":"PRIVATE_REASONING","result":"PRIVATE_PAGE_BODY"});
        let first = web_activity("a", &item, true);
        let encoded = serde_json::to_string(&first).unwrap();
        assert!(encoded.contains("卡片展开"));
        assert!(!encoded.contains("secret-token"));
        assert!(!encoded.contains("PRIVATE_"));
        let second = web_activity("b", &item, true);
        let AgentActivity::WebTool {
            fingerprint: first_hash,
            ..
        } = first
        else {
            panic!()
        };
        let AgentActivity::WebTool {
            fingerprint: second_hash,
            ..
        } = second
        else {
            panic!()
        };
        assert_eq!(first_hash, second_hash);
        let url = web_activity(
            "c",
            &json!({"action":{"type":"openPage","url":"https://example.org/rule?token=secret#private"}}),
            true,
        );
        let encoded = serde_json::to_string(&url).unwrap();
        assert!(encoded.contains("https://example.org/rule"));
        assert!(!encoded.contains("secret"));
        assert!(!encoded.contains("#private"));
    }

    #[test]
    fn opened_pages_keep_their_address_without_credentials() {
        // A long path was once taken for an opaque key and hidden entirely.
        assert_eq!(
            public_url("https://www.db.yugioh-card.com/yugiohdb/faq_search.action?ope=5&fid=12345&request_locale=ja").as_deref(),
            Some("https://www.db.yugioh-card.com/yugiohdb/faq_search.action?ope=5&fid=12345&request_locale=ja")
        );
        assert_eq!(
            public_url("https://Wiki.Example.org/wiki/%E9%BB%91%E9%AD%94%E5%AF%BC?access_token=abc&q=a+b#top").as_deref(),
            Some("https://wiki.example.org/wiki/黑魔导?q=a b")
        );
        assert_eq!(
            public_url("http://example.org/files/9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08/guide").as_deref(),
            Some("http://example.org/files/…/guide")
        );
        assert_eq!(
            public_url("https://example.org/a/sk-live1234/b?sig=x&page=2").as_deref(),
            Some("https://example.org/a/…/b?page=2")
        );
        assert_eq!(
            public_url(
                "https://example.org/master-duel-dark-magician-diabellstar-combo-guide-2026"
            )
            .as_deref(),
            Some("https://example.org/master-duel-dark-magician-diabellstar-combo-guide-2026")
        );
        assert_eq!(public_url("https://user:pass@example.org/"), None);
        assert_eq!(public_url("file:///C:/secret.txt"), None);
        assert_eq!(public_url("javascript:alert(1)"), None);
    }

    #[test]
    fn retries_and_commentary_reach_the_journal_but_never_the_answer() {
        let mut stream = state();
        stream.bind_turn("turn-a").unwrap();
        let mut out = Vec::new();
        event(&mut stream,"item/completed",json!({"threadId":"thread-a","turnId":"turn-a","item":{"id":"c","type":"agentMessage","phase":"commentary","text":"先查展开教程"}}),&mut out).unwrap();
        delta(
            &mut stream,
            "a",
            r#"{"complete":true,"notes_markdown":"草稿"#,
            &mut out,
        );
        event(&mut stream,"error",json!({"threadId":"thread-a","turnId":"turn-a","willRetry":true,
            "error":{"message":"stream disconnected before completion","additionalDetails":"Authorization: Bearer sk-secret",
            "codexErrorInfo":{"responseStreamDisconnected":{"httpStatusCode":null}}}}),&mut out).unwrap();
        let transcripts: Vec<_> = out
            .iter()
            .filter_map(|event| match event {
                CodexEvent::Transcript(t) => Some((t.phase, t.text.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            transcripts,
            vec![
                (TranscriptPhase::Commentary, "先查展开教程"),
                (
                    TranscriptPhase::Discarded,
                    r#"{"complete":true,"notes_markdown":"草稿"#
                ),
            ]
        );
        let retry = out
            .iter()
            .find_map(|event| match event {
                CodexEvent::Activity(AgentActivity::Retry {
                    category,
                    reason,
                    discarded_bytes,
                }) => Some((category.clone(), reason.clone(), *discarded_bytes)),
                _ => None,
            })
            .unwrap();
        assert_eq!(retry.0.as_deref(), Some("responseStreamDisconnected"));
        assert!(retry.1.starts_with("stream disconnected before completion"));
        assert!(!retry.1.contains("sk-secret"));
        assert_eq!(retry.2, r#"{"complete":true,"notes_markdown":"草稿"#.len());
        complete(&mut stream, "b", r#"{"complete":false}"#, &mut out);
        assert_eq!(stream.finish().unwrap().0, r#"{"complete":false}"#);
    }

    fn state() -> StreamEvents {
        let mut stream = StreamEvents::new();
        stream.set_thread("thread-a").unwrap();
        stream.expect_turn();
        stream
    }
    fn event(
        stream: &mut StreamEvents,
        method: &str,
        params: Value,
        out: &mut Vec<CodexEvent>,
    ) -> Result<(), String> {
        stream.notification(&json!({"method":method,"params":params}), &mut |value| {
            out.push(value)
        })
    }
    fn started(
        stream: &mut StreamEvents,
        id: &str,
        kind: &str,
        phase: Option<&str>,
        out: &mut Vec<CodexEvent>,
    ) {
        event(stream,"item/started",json!({"threadId":"thread-a","turnId":"turn-a","item":{"id":id,"type":kind,"text":"","phase":phase}}),out).unwrap();
    }
    fn delta(stream: &mut StreamEvents, id: &str, text: &str, out: &mut Vec<CodexEvent>) {
        event(
            stream,
            "item/agentMessage/delta",
            json!({"threadId":"thread-a","turnId":"turn-a","itemId":id,"delta":text}),
            out,
        )
        .unwrap();
    }
    fn complete(stream: &mut StreamEvents, id: &str, text: &str, out: &mut Vec<CodexEvent>) {
        event(stream,"item/completed",json!({"threadId":"thread-a","turnId":"turn-a","item":{"id":id,"type":"agentMessage","phase":"final_answer","text":text}}),out).unwrap();
        event(
            stream,
            "turn/completed",
            json!({"threadId":"thread-a","turn":{"id":"turn-a","status":"completed","error":null}}),
            out,
        )
        .unwrap();
    }

    #[test]
    fn genuine_deltas_only_publish_decoded_top_level_public_prefix() {
        let mut stream = state();
        let mut out = Vec::new();
        started(
            &mut stream,
            "a",
            "agentMessage",
            Some("final_answer"),
            &mut out,
        );
        let raw = r#"{"memory":{"answer_markdown":"PRIVATE","notes_markdown":"PRIVATE"},"answer_markdown":"前\u003canalysis>PRIVATE</analysis>后\uD83D\uDE80"}"#;
        for ch in raw.chars() {
            delta(&mut stream, "a", &ch.to_string(), &mut out);
        }
        let public: Vec<_> = out
            .iter()
            .filter_map(|e| {
                if let CodexEvent::PublicText(s) = e {
                    Some(s)
                } else {
                    None
                }
            })
            .collect();
        assert!(public.len() > 1);
        assert_eq!(public.last().unwrap().as_str(), "前后🚀");
        assert!(public
            .iter()
            .all(|text| !text.contains("PRIVATE") && !text.contains("notes_markdown")));
        assert!(!out
            .iter()
            .any(|e| matches!(e, CodexEvent::AssistantText(_))));
        let before = out
            .iter()
            .filter(|e| matches!(e, CodexEvent::PublicText(_)))
            .count();
        complete(&mut stream, "a", raw, &mut out);
        assert!(stream.completed());
        assert!(stream.finish().is_err()); // start response still absent
        assert_eq!(
            out.iter()
                .filter(|e| matches!(e, CodexEvent::PublicText(_)))
                .count(),
            before
        );
    }

    #[test]
    fn early_lifecycle_and_response_ids_bind_without_mixing_other_turns() {
        let mut stream = state();
        let mut out = Vec::new();
        started(&mut stream, "a", "agentMessage", None, &mut out);
        event(
            &mut stream,
            "item/agentMessage/delta",
            json!({"threadId":"other","turnId":"turn-a","itemId":"bad","delta":"PRIVATE"}),
            &mut out,
        )
        .unwrap();
        delta(
            &mut stream,
            "a",
            r#"{"answer_markdown":"公开","memory":null}"#,
            &mut out,
        );
        event(
            &mut stream,
            "item/agentMessage/delta",
            json!({"threadId":"thread-a","turnId":"old","itemId":"a","delta":"PRIVATE"}),
            &mut out,
        )
        .unwrap();
        stream.bind_turn("turn-a").unwrap();
        complete(
            &mut stream,
            "a",
            r#"{"answer_markdown":"公开","memory":null}"#,
            &mut out,
        );
        assert!(stream.finish().unwrap().0.contains("公开"));
        let mut wrong = state();
        delta(&mut wrong, "a", "{", &mut Vec::new());
        assert!(wrong.bind_turn("wrong").is_err());
    }

    #[test]
    fn reasoning_commentary_and_unknown_tools_never_become_answers() {
        let mut stream = state();
        stream.bind_turn("turn-a").unwrap();
        let mut out = Vec::new();
        started(&mut stream, "r", "reasoning", None, &mut out);
        delta(&mut stream, "r", "PRIVATE", &mut out);
        started(
            &mut stream,
            "c",
            "agentMessage",
            Some("commentary"),
            &mut out,
        );
        delta(
            &mut stream,
            "c",
            r#"{"answer_markdown":"PRIVATE"}"#,
            &mut out,
        );
        assert!(!out
            .iter()
            .any(|e| matches!(e, CodexEvent::PublicText(_) | CodexEvent::AssistantText(_))));
        assert!(event(&mut stream,"item/started",json!({"threadId":"thread-a","turnId":"turn-a","item":{"id":"tool","type":"newLocalTool","text":"PRIVATE"}}),&mut out).is_err());
        assert!(stream.finish().is_err());
    }

    #[test]
    fn retry_clears_provisional_and_failure_never_finishes_successfully() {
        let mut stream = state();
        stream.bind_turn("turn-a").unwrap();
        let mut out = Vec::new();
        delta(&mut stream, "a", r#"{"answer_markdown":"旧"#, &mut out);
        event(&mut stream,"error",json!({"threadId":"thread-a","turnId":"turn-a","willRetry":true,"error":{"message":"PRIVATE"}}),&mut out).unwrap();
        assert!(matches!(out.last(), Some(CodexEvent::Status(_))));
        assert!(out
            .iter()
            .any(|e| matches!(e,CodexEvent::PublicText(s) if s.is_empty())));
        assert!(event(
            &mut stream,
            "turn/completed",
            json!({"threadId":"thread-a","turn":{"id":"turn-a","status":"failed"}}),
            &mut out
        )
        .is_err());
        assert!(stream.finish().is_err());
    }

    #[test]
    fn completed_only_text_is_not_animated_and_owned_web_evidence_is_required() {
        let mut stream = state();
        let mut out = Vec::new();
        event(
            &mut stream,
            "item/completed",
            json!({"threadId":"other","turnId":"turn-a","item":{"id":"web","type":"webSearch"}}),
            &mut out,
        )
        .unwrap();
        complete(
            &mut stream,
            "a",
            r#"{"answer_markdown":"完整","memory":null}"#,
            &mut out,
        );
        assert!(!stream.completed()); // metadata buffered until the response binds this turn.
        stream.bind_turn("turn-a").unwrap();
        assert!(stream.completed());
        assert!(!out.iter().any(|e| matches!(e, CodexEvent::PublicText(_))));
        assert!(!stream.finish().unwrap().1);
    }

    #[test]
    fn missing_scope_and_duplicate_after_completion_are_rejected() {
        let mut stream = state();
        let mut out = Vec::new();
        assert!(event(
            &mut stream,
            "item/agentMessage/delta",
            json!({"itemId":"a","delta":"PRIVATE"}),
            &mut out
        )
        .is_err());
        let mut stream = state();
        stream.bind_turn("turn-a").unwrap();
        complete(&mut stream, "a", "final", &mut out);
        assert!(event(
            &mut stream,
            "item/agentMessage/delta",
            json!({"threadId":"thread-a","turnId":"turn-a","itemId":"a","delta":"PRIVATE"}),
            &mut out
        )
        .is_err());
        assert!(stream.finish().is_err());
    }

    #[test]
    fn early_reasoning_identity_stays_hidden_and_late_commentary_is_not_final() {
        let mut stream = state();
        stream.bind_turn("turn-a").unwrap();
        let mut out = Vec::new();
        event(
            &mut stream,
            "item/reasoning/textDelta",
            json!({"threadId":"thread-a","turnId":"turn-a","itemId":"r","delta":"PRIVATE"}),
            &mut out,
        )
        .unwrap();
        delta(
            &mut stream,
            "r",
            r#"{"answer_markdown":"PRIVATE"}"#,
            &mut out,
        );
        event(&mut stream,"item/agentMessage/delta",json!({"threadId":"thread-a","turnId":"turn-a","itemId":"r2","role":"analysis","delta":"PRIVATE"}),&mut out).unwrap();
        delta(
            &mut stream,
            "r2",
            r#"{"answer_markdown":"PRIVATE"}"#,
            &mut out,
        );
        delta(&mut stream, "c", "PRIVATE public preamble", &mut out);
        started(
            &mut stream,
            "c",
            "agentMessage",
            Some("commentary"),
            &mut out,
        );
        delta(
            &mut stream,
            "c",
            r#"{"answer_markdown":"PRIVATE"}"#,
            &mut out,
        );
        assert!(!out
            .iter()
            .any(|e| matches!(e, CodexEvent::PublicText(_) | CodexEvent::AssistantText(_))));
        delta(
            &mut stream,
            "a",
            r#"{"answer_markdown":"公开","memory":null}"#,
            &mut out,
        );
        complete(
            &mut stream,
            "a",
            r#"{"answer_markdown":"公开","memory":null}"#,
            &mut out,
        );
        assert!(!stream.finish().unwrap().0.contains("PRIVATE"));
    }

    #[test]
    fn only_successful_owned_web_completions_count_as_retrieval_evidence() {
        for success in [true, false] {
            let mut stream = state();
            stream.bind_turn("turn-a").unwrap();
            let mut out = Vec::new();
            event(&mut stream,"item/completed",json!({"threadId":"thread-a","turnId":"turn-a","item":{"id":"w","type":"webSearch","query":"PRIVATE","status":if success{"completed"}else{"failed"}}}),&mut out).unwrap();
            complete(
                &mut stream,
                "a",
                r#"{"notes_markdown":"PRIVATE learning","complete":true}"#,
                &mut out,
            );
            assert_eq!(stream.finish().unwrap().1, success);
            assert!(out.iter().all(|e| matches!(e, CodexEvent::Activity(_))
                || matches!(e,CodexEvent::Status(text) if !text.contains("PRIVATE"))));
            assert!(!format!("{out:?}").contains("PRIVATE learning"));
        }
    }
}
