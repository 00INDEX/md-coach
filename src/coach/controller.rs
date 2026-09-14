use super::{
    answer_stream,
    cache::{CacheDecision, CacheStore},
    deck::{build_deck_context_with_prompts, DeckContext},
    payload, platform,
    preferences::{self, AgentPreferences},
    prompts::{AdviceMode, PromptSet},
    provider::{
        self, AgentConversation, AgentError, AgentEvent, AgentProvider, AgentReply, AgentRequest,
        ConversationScope, ModelOption, RunOptions, SearchPolicy,
    },
};
use crate::{catalog::CardCatalog, DuelPresence, DuelReader, DuelStatus, Error};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, Sender},
    Arc, Mutex,
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct ControllerOptions {
    pub journal: Option<Arc<super::journal::DuelJournal>>,
    pub root: PathBuf,
    pub provider: Arc<dyn AgentProvider>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub fast_mode: bool,
    pub models: Vec<ModelOption>,
    pub learning_timeout_seconds: u64,
    pub answer_timeout_seconds: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Waiting,
    Learning,
    Ready,
    Answering,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GenerationPhase {
    Connecting,
    Thinking,
    Searching,
    Writing,
    Finishing,
    Stopped,
    Failed,
}

impl GenerationPhase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Connecting => "正在连接",
            Self::Thinking => "正在思考",
            Self::Searching => "正在搜索",
            Self::Writing => "正在回答",
            Self::Finishing => "正在整理",
            Self::Stopped => "已停止",
            Self::Failed => "未完成",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Generation {
    pub started_at_unix_ms: u64,
    pub last_event_at_unix_ms: u64,
    pub ended_at_unix_ms: Option<u64>,
    pub phase: GenerationPhase,
    pub answer_prefix: String,
    pub first_text_at_unix_ms: Option<u64>,
    pub text_updates: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct ChatMessage {
    pub role: String,
    pub text: String,
    pub at_unix_ms: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct View {
    pub stage: Stage,
    pub game_running: bool,
    pub read_error: Option<String>,
    pub active: bool,
    pub status: String,
    pub deck_hash: Option<String>,
    pub main_count: u32,
    pub extra_count: u32,
    pub cache_hit: bool,
    pub memory_path: Option<PathBuf>,
    pub has_memory: bool,
    pub messages: Vec<ChatMessage>,
    pub last_snapshot_unix_ms: Option<u64>,
    pub requests_started: u64,
    pub learning_started: u64,
    pub memory_reviews_completed: u64,
    pub memory_updates: u64,
    pub agent_preferences: AgentPreferences,
    pub settings_error: Option<String>,
    pub settings_revision: u64,
    pub generation: Option<Generation>,
}

impl Default for View {
    fn default() -> Self {
        Self {
            stage: Stage::Waiting,
            game_running: false,
            read_error: None,
            active: false,
            status: "游戏未运行".into(),
            deck_hash: None,
            main_count: 0,
            extra_count: 0,
            cache_hit: false,
            memory_path: None,
            has_memory: false,
            messages: Vec::new(),
            last_snapshot_unix_ms: None,
            requests_started: 0,
            learning_started: 0,
            memory_reviews_completed: 0,
            memory_updates: 0,
            agent_preferences: AgentPreferences::default(),
            settings_error: None,
            settings_revision: 0,
            generation: None,
        }
    }
}

pub enum Command {
    Cancel,
    Configure(AgentPreferences),
    Guide,
    QuickAnswer,
    Continue,
    Ask(String),
    RetryLearning,
    Exit,
}
pub struct Controller {
    pub view: Arc<Mutex<View>>,
    pub commands: Sender<Command>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Controller {
    pub fn start(
        options: ControllerOptions,
        catalog: CardCatalog,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let view = Arc::new(Mutex::new(View {
            agent_preferences: option_preferences(&options),
            ..View::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let state = view.clone();
        let s = stop.clone();
        let thread = std::thread::spawn(move || service(options, catalog, state, rx, s, wake));
        Self {
            view,
            commands: tx,
            stop,
            thread: Some(thread),
        }
    }
    pub fn snapshot(&self) -> View {
        self.view.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}
impl Drop for Controller {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.commands.send(Command::Exit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Session {
    ended: bool,
    last_state: Option<serde_json::Value>,
    epoch: u64,
    marker: String,
    deck: DeckContext,
    memory: Option<String>,
    history: Vec<ChatMessage>,
    state_context: super::state_context::StateTracker,
    conversation: Arc<dyn AgentConversation>,
}

impl Session {
    fn new(
        epoch: u64,
        marker: String,
        deck: DeckContext,
        memory: Option<String>,
        conversation: Arc<dyn AgentConversation>,
    ) -> Self {
        Self {
            ended: false,
            last_state: None,
            epoch,
            marker,
            deck,
            memory,
            history: Vec::new(),
            state_context: Default::default(),
            conversation,
        }
    }
}
enum JobKind {
    Learn(DeckContext),
    Answer(AnswerTarget),
}

#[derive(Clone)]
struct AnswerTarget {
    epoch: u64,
    marker: String,
    cache_key: String,
    memory_sha256: String,
    notebook: Option<Arc<super::notebook::Notebook>>,
    state_snapshot: Option<super::state_context::StateSnapshot>,
    conversation: Arc<dyn AgentConversation>,
}

impl AnswerTarget {
    fn matches(&self, session: &Session) -> bool {
        self.epoch == session.epoch
            && self.marker == session.marker
            && self.cache_key == session.deck.cache_key
    }
}
struct Job {
    journal: Option<Arc<super::journal::DuelJournal>>,
    id: u64,
    kind: JobKind,
    cancel: Arc<AtomicBool>,
    thread: JoinHandle<()>,
    started_at_unix_ms: u64,
}
enum JobUpdate {
    Event(u64, AgentEvent),
    Done(u64, std::result::Result<AgentReply, AgentError>),
}

fn edit(
    view: &Arc<Mutex<View>>,
    wake: &Arc<dyn Fn() + Send + Sync>,
    action: impl FnOnce(&mut View),
) {
    action(&mut view.lock().unwrap_or_else(|e| e.into_inner()));
    wake();
}
fn push(view: &mut View, role: &str, text: String) {
    if !matches!(role, "user" | "assistant") || text.is_empty() {
        return;
    }
    view.messages.push(ChatMessage {
        role: role.into(),
        text,
        at_unix_ms: crate::timestamp_ms(),
    });
}

fn record_user_request(view: &mut View, query: &str, mode: AdviceMode, already_recorded: bool) {
    if !already_recorded {
        push(view, "user", mode.label().unwrap_or(query).to_owned());
    }
}

fn start_job(
    options: &ControllerOptions,
    id: u64,
    kind: JobKind,
    prompt: String,
    tx: &Sender<JobUpdate>,
) -> Job {
    let started_at_unix_ms = crate::timestamp_ms();
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let sender = tx.clone();
    let timeout = if matches!(&kind, JobKind::Learn(_)) {
        options.learning_timeout_seconds
    } else {
        options.answer_timeout_seconds
    };
    let mut config = job_options(options, timeout);
    if matches!(&kind, JobKind::Learn(_)) {
        config.web_search = SearchPolicy::Required;
    }
    if let JobKind::Answer(target) = &kind {
        config.notebook = target.notebook.clone();
        config.state_snapshot = target.state_snapshot.clone();
    }
    let conversation = match &kind {
        JobKind::Answer(target) => target.conversation.clone(),
        JobKind::Learn(_) => options
            .provider
            .new_conversation(ConversationScope::Research),
    };
    let capabilities = options.provider.capabilities();
    let journal = options.journal.clone();
    let worker_journal = journal.clone();
    let activity_kind = if matches!(&kind, JobKind::Learn(_)) {
        "learning"
    } else {
        "answer"
    };
    let thread = std::thread::spawn(move || {
        if let Some(journal) = &worker_journal {
            journal.event("agent_started",serde_json::json!({"job_id":id,"kind":activity_kind,"model":config.model,
                "reasoning_effort":config.reasoning_effort,"fast_mode":config.fast_mode,"timeout_seconds":config.timeout_seconds,
                "prompt_sha256":format!("{:x}",Sha256::digest(prompt.as_bytes()))}));
        }
        let mut last_public = String::new();
        let mut last_status = String::new();
        let mut last_stream = Instant::now() - Duration::from_secs(2);
        let mut observed_tools: std::collections::BTreeMap<
            String,
            std::collections::BTreeSet<String>,
        > = Default::default();
        let mut on_event = |event| {
            if let Some(journal) = &worker_journal {
                match &event {
                    AgentEvent::Activity(activity) => journal.event(
                        "agent_activity",
                        serde_json::json!({"job_id":id,"activity":activity}),
                    ),
                    AgentEvent::Status(status) if *status != last_status => {
                        last_status = status.clone();
                        journal.event(
                            "agent_status",
                            serde_json::json!({"job_id":id,"status":status}),
                        );
                    }
                    _ => {}
                }
                let public = if activity_kind == "answer" {
                    match &event {
                        AgentEvent::AssistantText(text) => {
                            answer_stream::public_answer_prefix(text).ok().flatten()
                        }
                        AgentEvent::PublicText(text) => Some(text.clone()),
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some(public) = public.filter(|text| *text != last_public) {
                    last_public = public;
                    if last_stream.elapsed() >= Duration::from_secs(1) {
                        journal.event("answer_progress",serde_json::json!({"job_id":id,"answer_markdown":last_public,"provisional":true}));
                        last_stream = Instant::now();
                    }
                }
            }
            if let AgentEvent::Activity(activity) = &event {
                crate::ui::diagnostics::event(
                    "agent_activity",
                    serde_json::json!({"job_id":id,"kind":activity_kind,"activity":activity}),
                );
                if let super::provider::AgentActivity::WebTool {
                    id: call_id,
                    fingerprint,
                    event,
                    action,
                    targets,
                } = activity
                {
                    if event != "started" && !targets.is_empty() {
                        let calls = observed_tools.entry(fingerprint.clone()).or_default();
                        if calls.insert(call_id.clone()) && calls.len() > 1 {
                            crate::ui::diagnostics::event(
                                "agent_repeat",
                                serde_json::json!({"job_id":id,"kind":activity_kind,
                                "action":action,"targets":targets,"distinct_call_count":calls.len()}),
                            );
                        }
                    }
                }
            }
            let _ = sender.send(JobUpdate::Event(id, event));
        };
        let request = AgentRequest {
            prompt: &prompt,
            options: &config,
        };
        let result = provider::validate_request(&request, capabilities, &flag)
            .and_then(|()| conversation.send(request, &flag, &mut on_event));
        if let Some(journal) = &worker_journal {
            let final_public = if activity_kind == "answer" {
                result
                    .as_ref()
                    .ok()
                    .and_then(|reply| {
                        answer_stream::public_answer_prefix(&reply.text)
                            .ok()
                            .flatten()
                    })
                    .unwrap_or(last_public)
            } else {
                String::new()
            };
            journal.event("agent_finished",serde_json::json!({"job_id":id,"kind":activity_kind,"success":result.is_ok(),
                "error":result.as_ref().err().map(|error|error.to_string()),"answer_markdown":final_public,
                "elapsed_ms":crate::timestamp_ms().saturating_sub(started_at_unix_ms)}));
        }
        crate::ui::diagnostics::event(
            "agent_finished",
            serde_json::json!({"job_id":id,"kind":activity_kind,
            "elapsed_ms":crate::timestamp_ms().saturating_sub(started_at_unix_ms),
            "error":result.as_ref().err().map(|error| error.to_string())}),
        );
        let _ = sender.send(JobUpdate::Done(id, result));
    });
    Job {
        journal,
        id,
        kind,
        cancel,
        thread,
        started_at_unix_ms,
    }
}

fn option_preferences(options: &ControllerOptions) -> AgentPreferences {
    AgentPreferences {
        model: options.model.clone(),
        reasoning_effort: options.reasoning_effort.clone(),
        fast_mode: options.fast_mode,
    }
}

fn job_options(options: &ControllerOptions, timeout_seconds: u64) -> RunOptions {
    // Owned settings snapshot: Configure affects subsequent jobs only.
    RunOptions {
        model: options.model.clone(),
        reasoning_effort: options.reasoning_effort.clone(),
        fast_mode: options.fast_mode,
        timeout_seconds,
        web_search: SearchPolicy::Optional,
        notebook: None,
        state_snapshot: None,
    }
}

fn configure_agent(options: &mut ControllerOptions, view: &mut View, requested: AgentPreferences) {
    let result = (|| {
        let normalized = requested
            .normalize(&options.models)
            .map_err(|_| "所选模型暂不可用，设置未更改")?;
        let path = options.root.join("coach-settings.json");
        let mut settings =
            preferences::load(&path).map_err(|_| "设置文件暂不可读，原设置未更改")?;
        settings.agent = normalized.clone();
        preferences::save(&path, &settings).map_err(|_| "设置保存失败，原设置未更改")?;
        Ok::<_, &'static str>(normalized)
    })();
    view.settings_revision = view.settings_revision.saturating_add(1);
    match result {
        Ok(saved) => {
            options.model = saved.model.clone();
            options.reasoning_effort = saved.reasoning_effort.clone();
            options.fast_mode = saved.fast_mode;
            view.agent_preferences = saved;
            view.settings_error = None;
        }
        Err(error) => view.settings_error = Some(error.into()),
    }
}
fn cancel_job(job: &mut Option<Job>) {
    if let Some(job) = job.take() {
        if let Some(journal) = &job.journal {
            journal.event(
                "agent_cancel_requested",
                serde_json::json!({"job_id":job.id}),
            );
        }
        job.cancel.store(true, Ordering::Relaxed);
        let _ = job.thread.join();
    }
}

fn accepts_update(job: &Option<Job>, id: u64) -> bool {
    job.as_ref()
        .is_some_and(|job| job.id == id && !job.cancel.load(Ordering::Acquire))
}

fn learning_prompt_with_prompts(deck: &DeckContext, prompts: &PromptSet) -> String {
    format!(
        "{}\n{}",
        prompts.learning_instructions(),
        serde_json::to_string(deck).unwrap_or_default()
    )
}

#[cfg(test)]
fn advice_prompt_with_prompts(
    deck: &DeckContext,
    memory: &str,
    state: &serde_json::Value,
    history: &[ChatMessage],
    query: &str,
    guide: bool,
    prompts: &PromptSet,
) -> String {
    let packet = advice_packet(
        deck,
        memory,
        query,
        &serde_json::json!({"current_state":state}),
    );
    format_advice_mode(
        packet,
        prompts,
        if guide {
            AdviceMode::Guide
        } else {
            AdviceMode::Ask
        },
        history,
    )
}

fn advice_packet(
    deck: &DeckContext,
    memory: &str,
    query: &str,
    state_fields: &serde_json::Value,
) -> serde_json::Value {
    let mut packet = serde_json::json!({"deck":deck,"cached_deck_notes":memory,"user_query":query});
    for (key, value) in state_fields.as_object().into_iter().flatten() {
        packet[key] = value.clone();
    }
    packet
}

fn capture_for_session<T>(
    ended: bool,
    capture: impl FnOnce() -> crate::Result<T>,
) -> crate::Result<Option<T>> {
    if ended {
        Ok(None)
    } else {
        capture().map(Some)
    }
}

fn format_advice_mode(
    mut packet: serde_json::Value,
    prompts: &PromptSet,
    mode: AdviceMode,
    history: &[ChatMessage],
) -> String {
    if !history.is_empty() {
        packet["dialogue_history"] = serde_json::json!(history);
    }
    let state_instruction = "先按 state_update 还原本轮 current_state，再分析最新局面。此前快照是增量更新的基准，其中未被补丁修改的信息仍是本轮有效状态；不要把省略误判成缺失。cached_deck_notes 以本次提供的版本为准。";
    let update_notice = state_update_notice(&packet);
    format!("本轮延续同一局对战的对话。追问中提到的步骤、分支或卡片应结合此前讨论回答，无需从头重复。此前建议不代表玩家已经执行；{state_instruction}\n\n{}{}\n{}", prompts.instructions_for(mode), update_notice, packet)
}

fn state_update_notice(packet: &serde_json::Value) -> String {
    let update = &packet["state_update"];
    if update["mode"] == "delta" {
        let base = &update["base_revision"];
        let revision = &update["revision"];
        let change = if update["patch"]
            .as_array()
            .is_some_and(|patch| patch.is_empty())
        {
            "patch=[]：场面与基准相同，只按本轮时间更新采样标记。"
        } else {
            "只按 patch 顺序修改指定内容，其余保留基准值。"
        };
        format!("【本轮是增量更新：基准 {base} → 版本 {revision}，不是信息不全】{change}未重复发送的手牌、场面、墓地、除外、生命值、卡文等，若基准已有且未被补丁修改，全部沿用。不要因本轮没有完整 current_state 或没再次列出某字段就要求用户补充。确实无法找回基准时，先调用 duel_state_read 获取本轮完整状态，不要猜测。\n")
    } else if packet.get("current_state").is_some() {
        "【本轮是完整快照】使用 current_state 建立本轮基准，供后续增量更新沿用；完整快照中未知的信息仍保持未知。\n".into()
    } else {
        "【本轮未附带场面数据】不得声称已采集新的快照。\n".into()
    }
}

// Sanitize parsed fields as JSON escapes can introduce controls after decoding.
fn clean_markdown(input: &str) -> String {
    #[derive(Clone, Copy)]
    enum State {
        Text,
        Escape,
        EscapeIntermediate,
        Csi,
        ControlString,
        ControlStringEscape,
    }
    let mut state = State::Text;
    let mut output = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match state {
            State::Text => match ch {
                '\u{1b}' => state = State::Escape,
                '\u{9b}' => state = State::Csi,
                '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => {
                    state = State::ControlString;
                }
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    output.push('\n');
                }
                '\n' | '\u{2028}' | '\u{2029}' => output.push('\n'),
                '\t' => output.push('\t'),
                '\u{061c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{206f}' => {}
                ch if ch.is_control() => {}
                ch => output.push(ch),
            },
            State::Escape => {
                state = match ch {
                    '[' => State::Csi,
                    ']' | 'P' | 'X' | '^' | '_' => State::ControlString,
                    '\u{20}'..='\u{2f}' => State::EscapeIntermediate,
                    '\u{1b}' => State::Escape,
                    _ => State::Text,
                };
            }
            State::EscapeIntermediate => match ch {
                '\u{20}'..='\u{2f}' => {}
                '\u{1b}' => state = State::Escape,
                _ => state = State::Text,
            },
            State::Csi => match ch {
                '\u{40}'..='\u{7e}' => state = State::Text,
                '\u{1b}' => state = State::Escape,
                _ => {}
            },
            State::ControlString => match ch {
                '\u{07}' | '\u{9c}' => state = State::Text,
                '\u{1b}' => state = State::ControlStringEscape,
                _ => {}
            },
            State::ControlStringEscape => match ch {
                '\\' | '\u{07}' | '\u{9c}' => state = State::Text,
                '\u{1b}' => {}
                _ => state = State::ControlString,
            },
        }
    }
    output
}

fn memory_hash(markdown: &str) -> String {
    format!("{:x}", Sha256::digest(markdown.as_bytes()))
}

fn handle_progress(view: &mut View, event: AgentEvent) {
    let Some(generation) = view.generation.as_mut() else {
        return;
    };
    if generation.ended_at_unix_ms.is_some() {
        return;
    }
    generation.last_event_at_unix_ms = crate::timestamp_ms();
    match event {
        AgentEvent::Status(text) => {
            let text = clean_markdown(&text);
            generation.phase = if text.contains("整理") {
                GenerationPhase::Finishing
            } else if text.starts_with("web_search")
                || text.contains("检索") && !text.contains("完成") && !text.contains("未取得")
            {
                GenerationPhase::Searching
            } else if text.contains("检查") || text.contains("提交") {
                GenerationPhase::Connecting
            } else if generation.phase == GenerationPhase::Writing && text.contains("已等待") {
                GenerationPhase::Writing
            } else {
                GenerationPhase::Thinking
            };
            view.status = text.chars().take(120).collect();
        }
        AgentEvent::AssistantText(text) if view.stage == Stage::Answering => {
            match answer_stream::public_answer_prefix(&text) {
                Ok(Some(prefix)) => {
                    update_answer_prefix(generation, &prefix);
                }
                Ok(None) => {}
                Err(_) => generation.answer_prefix.clear(),
            }
        }
        AgentEvent::PublicText(prefix) if view.stage == Stage::Answering => {
            update_answer_prefix(generation, &prefix);
        }
        AgentEvent::PublicText(_) => {}
        AgentEvent::AssistantText(_) => {} // Learning notes never become a visible prefix.
        AgentEvent::Activity(super::provider::AgentActivity::OutputProgress { bytes, .. })
            if bytes > 0 =>
        {
            generation.phase = GenerationPhase::Writing;
        }
        AgentEvent::Activity(_) => {}
    }
}

fn update_answer_prefix(generation: &mut Generation, prefix: &str) {
    let prefix = clean_markdown(prefix);
    if prefix.len() > 64 * 1024 {
        generation.answer_prefix.clear();
        return;
    }
    if prefix != generation.answer_prefix {
        generation.answer_prefix = prefix;
        generation.text_updates += 1;
    }
    if !generation.answer_prefix.is_empty() {
        generation
            .first_text_at_unix_ms
            .get_or_insert(generation.last_event_at_unix_ms);
        generation.phase = GenerationPhase::Writing;
    }
}

fn begin_generation(view: &mut View) {
    begin_generation_at(view, crate::timestamp_ms());
}

fn begin_generation_at(view: &mut View, started_at_unix_ms: u64) {
    let now = crate::timestamp_ms();
    view.generation = Some(Generation {
        started_at_unix_ms,
        last_event_at_unix_ms: now,
        ended_at_unix_ms: None,
        phase: GenerationPhase::Connecting,
        answer_prefix: String::new(),
        first_text_at_unix_ms: None,
        text_updates: 0,
    });
}

fn end_generation(view: &mut View, phase: GenerationPhase) {
    if let Some(generation) = view.generation.as_mut() {
        if generation.ended_at_unix_ms.is_none() {
            let now = crate::timestamp_ms();
            generation.ended_at_unix_ms = Some(now);
            generation.last_event_at_unix_ms = now;
            generation.phase = phase;
        }
    }
}

fn cancelled_generation(view: &mut View, has_memory: bool) {
    end_generation(view, GenerationPhase::Stopped);
    view.has_memory = has_memory;
    view.stage = if has_memory {
        Stage::Ready
    } else {
        Stage::Error
    };
    view.status = if has_memory {
        "已停止，可重新提问"
    } else {
        "已停止，可重试准备卡组"
    }
    .into();
}

enum PromptMemory {
    Unchanged,
    Reuse(PathBuf),
    Learn,
}

fn refresh_prompt_memory(
    session: &mut Session,
    prompts: &PromptSet,
    cache: &CacheStore,
) -> crate::Result<PromptMemory> {
    let revised = session.deck.with_prompts(prompts)?;
    if revised.cache_key == session.deck.cache_key && session.memory.is_some() {
        return Ok(PromptMemory::Unchanged);
    }
    let decision = cache.decide(&revised)?;
    session.deck = revised;
    match decision {
        CacheDecision::Reuse(memory) => {
            session.memory = Some(memory.markdown);
            Ok(PromptMemory::Reuse(memory.markdown_path))
        }
        CacheDecision::Learn => {
            session.memory = None;
            Ok(PromptMemory::Learn)
        }
    }
}

fn show_prompt_memory(view: &mut View, readiness: &PromptMemory) {
    match readiness {
        PromptMemory::Unchanged => {}
        PromptMemory::Reuse(path) => {
            view.cache_hit = true;
            ready_with_memory(view, Some(path.clone()), "已加载对应提示词的卡组记忆");
        }
        PromptMemory::Learn => {
            view.has_memory = false;
            view.memory_path = None;
            view.cache_hit = false;
        }
    }
}

fn learning_started(view: &mut View) {
    view.stage = Stage::Learning;
    view.learning_started += 1;
    view.requests_started += 1;
    view.status = "正在准备当前提示词的卡组记忆…".into();
    begin_generation(view);
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InteractionReport {
    answer_markdown: String,
    memory: MemoryReport,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MemoryReport {
    decision: MemoryDecision,
    #[serde(default)]
    notes_markdown: serde_json::Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum MemoryDecision {
    Keep,
    Update,
}

struct AcceptedInteraction {
    answer: String,
    update: Option<String>,
    update_requested: bool,
}

fn validate_interaction(text: &str) -> std::result::Result<AcceptedInteraction, &'static str> {
    if text.len() > 128 * 1024 {
        return Err("交互结果超过大小限制");
    }
    let report: InteractionReport =
        serde_json::from_str(text.trim()).map_err(|_| "交互结果不是完整的回答与记忆决策")?;
    let answer = clean_markdown(&answer_stream::sanitize_answer_text(
        &report.answer_markdown,
        true,
    ));
    if answer.trim().is_empty() || answer.len() > 64 * 1024 {
        return Err("回答正文无效");
    }
    let update_requested = matches!(report.memory.decision, MemoryDecision::Update);
    let update = match report.memory.decision {
        MemoryDecision::Keep if report.memory.notes_markdown.is_null() => None,
        MemoryDecision::Keep => return Err("keep 决策不能携带替换记忆"),
        MemoryDecision::Update if report.memory.notes_markdown.is_null() => None,
        MemoryDecision::Update => {
            let notes = report
                .memory
                .notes_markdown
                .as_str()
                .ok_or("更新记忆正文缺失")?;
            let notes = clean_markdown(notes);
            if notes.trim().is_empty() {
                return Err("更新记忆正文为空");
            }
            Some(notes)
        }
    };
    Ok(AcceptedInteraction {
        answer,
        update,
        update_requested,
    })
}

struct AnswerCompletion {
    answer: String,
    status: &'static str,
    memory_updated: bool,
    memory_path: Option<PathBuf>,
}

fn complete_answer(
    session: &mut Session,
    target: &AnswerTarget,
    reply: &AgentReply,
    cache: &CacheStore,
) -> std::result::Result<Option<AnswerCompletion>, &'static str> {
    if !target.matches(session) {
        return Ok(None);
    }
    let accepted = validate_interaction(&reply.text)?;
    let mut status = "回答完成，已检查卡组记忆";
    let mut memory_updated = false;
    let mut memory_path = None;
    let update = if accepted.update_requested {
        if let Some(notebook) = &target.notebook {
            match notebook.changed_notes() {
                Ok(Some(notes)) => Some(clean_markdown(&notes)),
                Ok(None) => {
                    status = "回答完成；笔记未修改";
                    None
                }
                Err(_) => {
                    status = "回答完成；笔记副本不可用，保留旧记录";
                    None
                }
            }
        } else {
            accepted.update
        }
    } else {
        None
    };
    if let Some(notes) = update {
        if session.memory.as_deref().map(memory_hash).as_deref() != Some(&target.memory_sha256) {
            status = "回答完成；心得已有更新，未覆盖";
        } else if !complete_memory_replacement(
            session.memory.as_deref().unwrap_or_default(),
            &notes,
        ) {
            status = "回答完成；心得更新不完整，保留旧记录";
        } else if memory_hash(&notes) != target.memory_sha256 {
            match cache.save_if_unchanged(
                &session.deck,
                Some(&target.memory_sha256),
                &notes,
                &reply.model_label,
            ) {
                Ok(Some(saved)) => {
                    session.memory = Some(saved.markdown);
                    memory_path = Some(saved.markdown_path);
                    memory_updated = true;
                    status = "回答完成，卡组记忆已更新";
                }
                Ok(None) => {
                    status = "回答完成；心得已有更新，未覆盖";
                    if let Ok(Some(latest)) = cache.load(&session.deck) {
                        session.memory = Some(latest.markdown);
                        memory_path = Some(latest.markdown_path);
                    }
                }
                Err(_) => {
                    status = "回答完成；心得保存失败，保留旧记录";
                }
            }
        }
    }
    if let Some(snapshot) = &target.state_snapshot {
        session.state_context.confirm(snapshot.clone());
    }
    session.history.push(ChatMessage {
        role: "assistant".into(),
        text: accepted.answer.clone(),
        at_unix_ms: crate::timestamp_ms(),
    });
    Ok(Some(AnswerCompletion {
        answer: accepted.answer,
        status,
        memory_updated,
        memory_path,
    }))
}

fn complete_memory_replacement(previous: &str, replacement: &str) -> bool {
    let before = previous.chars().count();
    let after = replacement.trim().chars().count();
    // A tiny additive note must not replace a complete learned deck document.
    after >= 200 && (before < 400 || after.saturating_mul(2) >= before)
}

fn publish_answer(view: &mut View, answer: AnswerCompletion) {
    // A private memory-write problem must not turn a successful answer into a
    // chat failure. Its short status remains available to diagnostics only.
    view.stage = Stage::Ready;
    view.generation = None;
    view.status = answer.status.into();
    view.has_memory = true;
    view.memory_reviews_completed += 1;
    view.memory_updates += u64::from(answer.memory_updated);
    if let Some(path) = answer.memory_path {
        view.memory_path = Some(path);
    }
    push(view, "assistant", answer.answer);
}

fn ready_with_memory(view: &mut View, path: Option<PathBuf>, status: &str) {
    view.stage = Stage::Ready;
    view.generation = None;
    view.status = status.into();
    view.has_memory = true;
    view.memory_path = path;
}

fn outside_duel(view: &mut View, status: &str) {
    view.read_error = None;
    view.active = false;
    view.stage = Stage::Waiting;
    view.status = status.into();
    view.generation = None;
    view.has_memory = false;
    view.memory_path = None;
    view.cache_hit = false;
    view.deck_hash = None;
    view.main_count = 0;
    view.extra_count = 0;
    view.last_snapshot_unix_ms = None;
}

fn retain_finished_duel(session: &mut Option<Session>, view: &mut View) {
    if let Some(session) = session {
        session.ended = true;
        // A completed match is still the conversation's owner. Keep learning,
        // streaming output, cached notes, transcript and pending interactions.
        view.active = false;
        view.read_error = None;
    } else {
        outside_duel(view, "等待下一局");
    }
}

fn answer_is_current(
    target: &AnswerTarget,
    session: Option<&Session>,
    observed: Option<&DuelPresence>,
    last_turn: u32,
) -> bool {
    session.is_some_and(|s| target.matches(s))
        && !observed.is_some_and(|p| {
            p.status == DuelStatus::Playing
                && (p.session_marker != target.marker || p.turn_number < last_turn)
        })
}

fn historical_transmission(session: &mut Session) -> Option<super::state_context::Transmission> {
    if !session.ended {
        return None;
    }
    session
        .last_state
        .clone()
        .map(|state| session.state_context.prepare(&state))
}

fn annotate_ended_duel(packet: &mut serde_json::Value, ended: bool) {
    if ended {
        packet["duel_context"] = serde_json::json!({"status":"ended","state_source":"last_captured_snapshot","is_live":false});
    }
}

fn beginning_duel(view: &mut View) {
    outside_duel(view, "新对局：读取构筑与缓存…");
    // Presence already confirmed the new duel, even while its cards load.
    view.active = true;
    view.game_running = true;
    view.messages.clear();
}

fn discard_answer(view: &mut View, current_session: bool) {
    end_generation(view, GenerationPhase::Stopped);
    view.stage = if current_session {
        Stage::Error
    } else {
        Stage::Waiting
    };
    view.status = if current_session {
        "状态暂不可用，请重试"
    } else {
        "等待新对局"
    }
    .into();
    if !current_session {
        view.active = false;
        view.has_memory = false;
        view.memory_path = None;
    }
}

fn error_message(error: &Error) -> String {
    match error {
        Error::NotInDuel { .. } | Error::ProcessUnavailable => "等待进入对局".into(),
        Error::UnsupportedMode => "当前对局模式尚未适配".into(),
        Error::AccessDenied => "读取权限不足，请使用启动脚本打开助手".into(),
        Error::UnsupportedBuild { .. } => "当前游戏版本尚未适配，已停止读取".into(),
        _ => "对局状态暂不可用，正在等待稳定数据".into(),
    }
}

fn service(
    mut options: ControllerOptions,
    mut catalog: CardCatalog,
    view: Arc<Mutex<View>>,
    commands: Receiver<Command>,
    stop: Arc<AtomicBool>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let cache = CacheStore::new(options.root.join("runtime/cache/decks"));
    let (job_tx, job_rx) = mpsc::channel();
    let mut reader: Option<DuelReader<crate::windows::WindowsProcess>> = None;
    let mut pid = None;
    let mut session: Option<Session> = None;
    let mut job: Option<Job> = None;
    let mut sequence = 0u64;
    let mut session_epoch = 0u64;
    let mut pending_interaction: Option<Command> = None;
    let mut queued_commands = VecDeque::new();
    let mut tracker = LifecycleTracker::default();
    let mut last_check = Instant::now() - Duration::from_secs(3);
    while !stop.load(Ordering::Relaxed) {
        while let Ok(command) = commands.try_recv() {
            queued_commands.push_back(command);
        }
        if queued_commands
            .iter()
            .any(|command| matches!(command, Command::Exit))
        {
            stop.store(true, Ordering::Relaxed);
            break;
        }
        if let Some(index) = queued_commands
            .iter()
            .position(|command| matches!(command, Command::Cancel))
        {
            queued_commands.remove(index);
            pending_interaction = None;
            if job.is_some() {
                if let Some(active) = job.as_ref() {
                    active.cancel.store(true, Ordering::Release);
                }
                let has_memory = session.as_ref().is_some_and(|s| s.memory.is_some());
                edit(&view, &wake, |v| cancelled_generation(v, has_memory));
                cancel_job(&mut job);
            }
        }
        while let Ok(update) = job_rx.try_recv() {
            let id = match &update {
                JobUpdate::Event(id, _) | JobUpdate::Done(id, _) => *id,
            };
            if !accepts_update(&job, id) {
                continue;
            }
            match update {
                JobUpdate::Event(_, event) => {
                    let current = match &job.as_ref().unwrap().kind {
                        JobKind::Learn(deck) => session
                            .as_ref()
                            .is_some_and(|s| s.deck.cache_key == deck.cache_key),
                        JobKind::Answer(target) => {
                            session.as_ref().is_some_and(|s| target.matches(s))
                        }
                    };
                    if current {
                        edit(&view, &wake, |v| handle_progress(v, event));
                    }
                }
                JobUpdate::Done(_, result) => {
                    let completed = job.take().unwrap();
                    let _ = completed.thread.join();
                    if completed.cancel.load(Ordering::Acquire) || stop.load(Ordering::Relaxed) {
                        continue;
                    }
                    match (completed.kind, result) {
                        (JobKind::Learn(deck), Ok(reply)) => {
                            let accepted =
                                validate_learning(&reply.text, reply.web_search_completed);
                            let saved = accepted.and_then(|notes| {
                                match cache.save_if_unchanged(
                                    &deck,
                                    None,
                                    &notes,
                                    &reply.model_label,
                                ) {
                                    Ok(Some(saved)) => Ok(saved),
                                    // Another completed run has already supplied newer memory.
                                    Ok(None) => cache
                                        .load(&deck)
                                        .map_err(|_| "心得读取失败".to_owned())?
                                        .ok_or_else(|| "心得状态已改变".to_owned()),
                                    Err(_) => Err("心得保存失败".into()),
                                }
                            });
                            if let Some(journal) = &completed.journal {
                                journal.event("learning_result",serde_json::json!({"job_id":id,"accepted":saved.is_ok(),
                                    "error":saved.as_ref().err(),"cache_key":deck.cache_key,"memory_path":saved.as_ref().ok().map(|m|&m.markdown_path)}));
                            }
                            if let Some(s) = session
                                .as_mut()
                                .filter(|s| s.deck.cache_key == deck.cache_key)
                            {
                                match saved {
                                    Ok(saved) => {
                                        if s.memory.is_none() {
                                            s.memory = Some(saved.markdown);
                                        }
                                        edit(&view, &wake, |v| {
                                            ready_with_memory(
                                                v,
                                                Some(saved.markdown_path),
                                                "卡组准备完成，可以提问",
                                            );
                                        });
                                    }
                                    Err(_) => edit(&view, &wake, |v| {
                                        v.stage = Stage::Error;
                                        end_generation(v, GenerationPhase::Failed);
                                        v.status = "卡组准备未完成，请重试".into();
                                    }),
                                }
                            }
                        }
                        (JobKind::Answer(target), Ok(reply)) => {
                            let observed = reader.as_ref().and_then(|r| r.presence().ok());
                            let still_current = answer_is_current(
                                &target,
                                session.as_ref(),
                                observed.as_ref(),
                                tracker.last_turn,
                            );
                            if !still_current {
                                if let Some(journal) = &completed.journal {
                                    journal.event("answer_discarded",serde_json::json!({"job_id":id,"reason":"new_duel_or_stale_target"}));
                                }
                                let current_session =
                                    session.as_ref().is_some_and(|s| target.matches(s));
                                edit(&view, &wake, |v| discard_answer(v, current_session));
                                continue;
                            }
                            if let Some(s) = session.as_mut().filter(|s| target.matches(s)) {
                                match complete_answer(s, &target, &reply, &cache) {
                                    Ok(Some(answer)) => {
                                        if let Some(journal) = &completed.journal {
                                            journal.event("answer_published",serde_json::json!({"job_id":id,"answer_markdown":answer.answer,"memory_updated":answer.memory_updated,"memory_path":answer.memory_path,"status":answer.status}));
                                        }
                                        edit(&view, &wake, |v| publish_answer(v, answer))
                                    }
                                    Ok(None) => {}
                                    Err(error) => {
                                        if let Some(journal) = &completed.journal {
                                            journal.event(
                                                "answer_validation_error",
                                                serde_json::json!({"job_id":id,"reason":error}),
                                            );
                                        }
                                        edit(&view, &wake, |v| {
                                            v.stage = Stage::Error;
                                            end_generation(v, GenerationPhase::Failed);
                                            v.status = "回答结构未通过检查，请重试".into();
                                        });
                                    }
                                }
                            }
                        }
                        (kind, Err(error)) => {
                            let current = session.as_ref().is_some_and(|s| match kind {
                                JobKind::Learn(ref deck) => s.deck.cache_key == deck.cache_key,
                                JobKind::Answer(ref target) => target.matches(s),
                            });
                            if current {
                                edit(&view, &wake, |v| {
                                    v.stage = Stage::Error;
                                    end_generation(v, GenerationPhase::Failed);
                                    v.status = error.to_string();
                                });
                            }
                        }
                    }
                }
            }
        }
        while let Some((command, was_queued)) = queued_commands
            .pop_front()
            .or_else(|| commands.try_recv().ok())
            .map(|command| (command, false))
            .or_else(|| {
                if job.is_none() && session.as_ref().is_some_and(|s| s.memory.is_some()) {
                    pending_interaction.take().map(|command| (command, true))
                } else {
                    None
                }
            })
        {
            match command {
                Command::Configure(requested) => edit(&view, &wake, |v| {
                    configure_agent(&mut options, v, requested)
                }),
                Command::Cancel => {
                    pending_interaction = None;
                    if job.is_some() {
                        if let Some(active) = job.as_ref() {
                            active.cancel.store(true, Ordering::Release);
                        }
                        let has_memory = session.as_ref().is_some_and(|s| s.memory.is_some());
                        edit(&view, &wake, |v| cancelled_generation(v, has_memory));
                        cancel_job(&mut job);
                    }
                }
                Command::Exit => {
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
                Command::RetryLearning => {
                    if job.is_some() {
                        continue;
                    }
                    let prompts = match PromptSet::load(&options.root) {
                        Ok(prompts) => prompts,
                        Err(error) => {
                            edit(&view, &wake, |v| {
                                v.stage = Stage::Error;
                                v.status = error.to_string();
                            });
                            continue;
                        }
                    };
                    if let Some(s) = session.as_mut() {
                        let readiness = match refresh_prompt_memory(s, &prompts, &cache) {
                            Ok(readiness) => readiness,
                            Err(error) => {
                                edit(&view, &wake, |v| {
                                    v.stage = Stage::Error;
                                    v.status = error.to_string();
                                });
                                continue;
                            }
                        };
                        edit(&view, &wake, |v| show_prompt_memory(v, &readiness));
                        if s.memory.is_some() {
                            edit(&view, &wake, |v| {
                                v.stage = Stage::Ready;
                                v.generation = None;
                                v.status = "可以重新提问".into();
                            });
                        } else {
                            sequence += 1;
                            job = Some(start_job(
                                &options,
                                sequence,
                                JobKind::Learn(s.deck.clone()),
                                learning_prompt_with_prompts(&s.deck, &prompts),
                                &job_tx,
                            ));
                            edit(&view, &wake, learning_started);
                        }
                    }
                }
                Command::Guide | Command::QuickAnswer | Command::Continue | Command::Ask(_) => {
                    if job.is_some() {
                        continue;
                    }
                    let mode = match &command {
                        Command::Guide => AdviceMode::Guide,
                        Command::QuickAnswer => AdviceMode::Quick,
                        Command::Continue => AdviceMode::Continue,
                        _ => AdviceMode::Ask,
                    };
                    if mode == AdviceMode::Continue
                        && !session
                            .as_ref()
                            .is_some_and(|s| s.history.iter().any(|m| m.role == "assistant"))
                    {
                        continue;
                    }
                    let query = match &command {
                        Command::Ask(text) => text.trim().chars().take(8000).collect::<String>(),
                        _ => mode.label().unwrap().into(),
                    };
                    if query.is_empty() {
                        continue;
                    }
                    if let Some(journal) = &options.journal {
                        journal.event("interaction_attempt",serde_json::json!({"mode":format!("{mode:?}"),"query":query,"queued":was_queued}));
                    }
                    let prompts = match PromptSet::load(&options.root) {
                        Ok(prompts) => prompts,
                        Err(error) => {
                            edit(&view, &wake, |v| {
                                v.stage = Stage::Error;
                                v.status = error.to_string();
                            });
                            continue;
                        }
                    };
                    if let Some(s) = session.as_mut() {
                        if s.ended
                            && reader.as_ref().is_some_and(|r| {
                                r.presence().is_ok_and(|p| p.status == DuelStatus::Playing)
                            })
                        {
                            // Let polling confirm a new match before sending a
                            // request against the retained previous context.
                            last_check = Instant::now() - Duration::from_secs(2);
                            continue;
                        }
                        if !s.ended {
                            let Some(r) = reader.as_ref() else {
                                edit(&view, &wake, |v| {
                                    v.read_error = Some("对局状态暂不可用，正在等待稳定数据".into())
                                });
                                continue;
                            };
                            let presence = match r.presence() {
                                Ok(presence) => presence,
                                Err(error) => {
                                    if let Some(journal) = &options.journal {
                                        journal.read_error("request_presence", &error);
                                    }
                                    // A failed observation is not proof of a new
                                    // duel. Preserve its conversation for a retry.
                                    edit(&view, &wake, |v| {
                                        v.stage = Stage::Error;
                                        v.status = error_message(&error);
                                    });
                                    continue;
                                }
                            };
                            if presence.status != DuelStatus::Playing {
                                // A single observation during a turn transition must
                                // not destroy the conversation. The polling path
                                // confirms sustained exits before retiring sessions.
                                edit(&view, &wake, |v| {
                                    v.read_error =
                                        Some("对局状态暂不可用，正在等待稳定数据".into());
                                });
                                continue;
                            }
                            if presence.session_marker != s.marker
                                || presence.turn_number < tracker.last_turn
                            {
                                tracker = LifecycleTracker::default();
                                session = None;
                                pending_interaction = None;
                                last_check = Instant::now() - Duration::from_secs(2);
                                edit(&view, &wake, |v| {
                                    v.active = false;
                                    v.has_memory = false;
                                    v.memory_path = None;
                                    v.generation = None;
                                    v.stage = Stage::Waiting;
                                    v.status = "检测到对局切换，正在更新上下文".into();
                                });

                                continue;
                            }
                        }
                        let readiness = match refresh_prompt_memory(s, &prompts, &cache) {
                            Ok(readiness) => readiness,
                            Err(error) => {
                                edit(&view, &wake, |v| {
                                    v.stage = Stage::Error;
                                    v.status = error.to_string();
                                });
                                continue;
                            }
                        };
                        edit(&view, &wake, |v| show_prompt_memory(v, &readiness));
                        if s.memory.is_none() {
                            pending_interaction = Some(command);
                            sequence += 1;
                            job = Some(start_job(
                                &options,
                                sequence,
                                JobKind::Learn(s.deck.clone()),
                                learning_prompt_with_prompts(&s.deck, &prompts),
                                &job_tx,
                            ));
                            edit(&view, &wake, |v| {
                                record_user_request(v, &query, mode, was_queued);
                                learning_started(v);
                            });
                            continue;
                        }
                        match capture_for_session(s.ended, || {
                            reader.as_ref().ok_or(Error::ProcessUnavailable)?.capture()
                        }) {
                            Ok(capture) => {
                                let transmission = if let Some(capture) = capture {
                                    if capture.snapshot.lifecycle.status != DuelStatus::Playing {
                                        edit(&view, &wake, |v| {
                                            v.read_error =
                                                Some("对局状态暂不可用，正在等待稳定数据".into());
                                        });
                                        continue;
                                    }
                                    if capture.snapshot.session_marker != s.marker
                                        || capture.snapshot.turn_number < tracker.last_turn
                                    {
                                        tracker = LifecycleTracker::default();
                                        session = None;
                                        pending_interaction = None;
                                        last_check = Instant::now() - Duration::from_secs(2);
                                        edit(&view, &wake, |v| {
                                            v.active = false;
                                            v.has_memory = false;
                                            v.memory_path = None;
                                            v.generation = None;
                                            v.stage = Stage::Waiting;
                                            v.status = "对局已切换，本次请求未发送".into();
                                        });
                                        continue;
                                    }
                                    let check = match build_deck_context_with_prompts(
                                        &capture.initial_deck,
                                        &catalog,
                                        &prompts,
                                    ) {
                                        Ok(check) => check,
                                        Err(error) => {
                                            edit(&view, &wake, |v| {
                                                v.stage = Stage::Error;
                                                v.status = error.to_string();
                                            });
                                            continue;
                                        }
                                    };
                                    if check.cache_key != s.deck.cache_key {
                                        tracker = LifecycleTracker::default();
                                        session = None;
                                        pending_interaction = None;
                                        last_check = Instant::now() - Duration::from_secs(2);
                                        edit(&view, &wake, |v| {
                                            v.generation = None;
                                            v.has_memory = false;
                                            v.stage = Stage::Waiting;
                                            v.status = "卡组已变化，正在刷新".into();
                                        });
                                        continue;
                                    }
                                    let public = payload::public_state(&capture.snapshot, &catalog);
                                    if let Some(journal) = &options.journal {
                                        journal.snapshot(&capture.snapshot, &catalog, "request");
                                    }
                                    s.last_state = Some(public.clone());
                                    let transmission = s.state_context.prepare(&public);
                                    Some((transmission, capture.snapshot.captured_at_unix_ms))
                                } else {
                                    historical_transmission(s).map(|t| {
                                        let time = t.snapshot.value["captured_at_unix_ms"]
                                            .as_u64()
                                            .unwrap_or(0);
                                        (t, time)
                                    })
                                };
                                let memory = s.memory.as_ref().unwrap();
                                let state_fields = transmission
                                    .as_ref()
                                    .map(|(t, _)| t.fields.clone())
                                    .unwrap_or_else(|| serde_json::json!({}));
                                let mut packet =
                                    advice_packet(&s.deck, memory, &query, &state_fields);
                                annotate_ended_duel(&mut packet, s.ended);
                                if let Some(journal) = &options.journal {
                                    journal.request(
                                        sequence + 1,
                                        &format!("{mode:?}"),
                                        &packet,
                                        &memory_hash(memory),
                                        transmission
                                            .as_ref()
                                            .map(|(t, _)| t.snapshot.value.as_ref()),
                                        &prompts,
                                    );
                                }
                                let prompt = format_advice_mode(packet, &prompts, mode, &[]);
                                let notebook = match super::notebook::Notebook::new(memory) {
                                    Ok(notebook) => Arc::new(notebook),
                                    Err(error) => {
                                        edit(&view, &wake, |v| {
                                            v.stage = Stage::Error;
                                            v.status = error.into();
                                        });
                                        continue;
                                    }
                                };
                                s.history.push(ChatMessage {
                                    role: "user".into(),
                                    text: query.clone(),
                                    at_unix_ms: crate::timestamp_ms(),
                                });
                                sequence += 1;
                                job = Some(start_job(
                                    &options,
                                    sequence,
                                    JobKind::Answer(AnswerTarget {
                                        epoch: s.epoch,
                                        marker: s.marker.clone(),
                                        cache_key: s.deck.cache_key.clone(),
                                        memory_sha256: memory_hash(memory),
                                        notebook: Some(notebook),
                                        state_snapshot: transmission
                                            .as_ref()
                                            .map(|(t, _)| t.snapshot.clone()),
                                        conversation: s.conversation.clone(),
                                    }),
                                    prompt,
                                    &job_tx,
                                ));
                                edit(&view, &wake, |v| {
                                    v.stage = Stage::Answering;
                                    v.status = "正在分析当前局面…".into();
                                    v.requests_started += 1;
                                    if let Some((_, captured_at)) = &transmission {
                                        v.last_snapshot_unix_ms = Some(*captured_at);
                                    }
                                    begin_generation(v);
                                    record_user_request(v, &query, mode, was_queued);
                                });
                            }
                            Err(error) => {
                                if let Some(journal) = &options.journal {
                                    journal.read_error("request_capture", &error);
                                }
                                edit(&view, &wake, |v| {
                                    v.stage = Stage::Error;
                                    v.status = error_message(&error);
                                });
                            }
                        }
                    }
                }
            }
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if last_check.elapsed() >= Duration::from_millis(500) {
            last_check = Instant::now();
            let game_window = platform::find_game();
            // A running process can temporarily have no visible client window.
            // Keep game presence distinct from supported duel presence.
            let game_running = game_window.is_some() || platform::is_game_running();
            if view.lock().unwrap_or_else(|e| e.into_inner()).game_running != game_running {
                edit(&view, &wake, |v| v.game_running = game_running);
            }
            if let Some((found, _geometry)) = game_window {
                if pid != Some(found) {
                    reader = None;
                    pid = Some(found);
                    tracker = LifecycleTracker::default();
                    edit(&view, &wake, |v| {
                        retain_finished_duel(&mut session, v);
                    });
                }
                if reader.is_none() {
                    match DuelReader::attach(found) {
                        Ok(value) => {
                            reader = Some(value);
                            edit(&view, &wake, |v| v.read_error = None);
                        }
                        Err(error) => {
                            edit(&view, &wake, |v| v.read_error = Some(error_message(&error)))
                        }
                    }
                }
                if let Some(r) = &reader {
                    match r.presence() {
                        Ok(presence) if presence.status == DuelStatus::Playing => {
                            edit(&view, &wake, |v| v.read_error = None);
                            let fresh = tracker.observe(Some(&presence));
                            if fresh == Transition::Started || session.is_none() {
                                if fresh == Transition::Started {
                                    let create_journal = options
                                        .journal
                                        .as_ref()
                                        .is_none_or(|j| j.marker != presence.session_marker)
                                        || session.is_some();
                                    if create_journal {
                                        if let Some(previous) = &options.journal {
                                            previous.boundary("next_duel");
                                        }
                                        options.journal = super::journal::DuelJournal::open(
                                            &options.root,
                                            found,
                                            &presence.session_marker,
                                        );
                                    }
                                    session = None;
                                    pending_interaction = None;
                                    if matches!(
                                        job.as_ref().map(|j| &j.kind),
                                        Some(JobKind::Answer(_))
                                    ) {
                                        cancel_job(&mut job);
                                    }
                                    edit(&view, &wake, beginning_duel);
                                }
                                let prepared = (|| {
                                    let prompts = PromptSet::load(&options.root)?;
                                    catalog.set_aliases(r.card_aliases()?);
                                    let capture = r.capture()?;
                                    if capture.snapshot.session_marker != presence.session_marker
                                        || capture.snapshot.lifecycle.status != DuelStatus::Playing
                                    {
                                        return Err(Error::UnstableSnapshot);
                                    }
                                    if let Some(journal) = &options.journal {
                                        journal.snapshot(&capture.snapshot, &catalog, "initial");
                                    }
                                    let deck = build_deck_context_with_prompts(
                                        &capture.initial_deck,
                                        &catalog,
                                        &prompts,
                                    )?;
                                    Ok::<_, Error>((
                                        deck,
                                        prompts,
                                        payload::public_state(&capture.snapshot, &catalog),
                                    ))
                                })();
                                match prepared {
                                    Ok((deck, prompts, initial_state)) => {
                                        if let Some(journal) = &options.journal {
                                            journal.event("initial_deck",serde_json::json!({"deck":deck,"learning_instructions":prompts.learning_instructions()}));
                                        }
                                        let same_learning=job.as_ref().is_some_and(|j|matches!(&j.kind,JobKind::Learn(previous) if previous.cache_key==deck.cache_key));
                                        if !same_learning {
                                            cancel_job(&mut job);
                                        }
                                        let cached = match cache.decide(&deck) {
                                            Ok(CacheDecision::Reuse(memory)) => Some(memory),
                                            Ok(CacheDecision::Learn) => None,
                                            Err(error) => {
                                                session = None;

                                                edit(&view, &wake, |v| {
                                                    v.active = true;
                                                    v.stage = Stage::Error;
                                                    v.status = format!(
                                                        "缓存读取失败，未启动模型：{error}"
                                                    );
                                                });
                                                continue;
                                            }
                                        };
                                        if cached.is_some() && same_learning {
                                            cancel_job(&mut job);
                                        }
                                        let memory = cached.as_ref().map(|c| c.markdown.clone());
                                        let ongoing_start =
                                            job.as_ref().map(|job| job.started_at_unix_ms);
                                        session_epoch += 1;
                                        session = Some(Session::new(
                                            session_epoch,
                                            presence.session_marker.clone(),
                                            deck.clone(),
                                            memory.clone(),
                                            options
                                                .provider
                                                .new_conversation(ConversationScope::Duel),
                                        ));
                                        let captured_at =
                                            initial_state["captured_at_unix_ms"].as_u64();
                                        session.as_mut().unwrap().last_state = Some(initial_state);

                                        edit(&view, &wake, |v| {
                                            v.active = true;
                                            v.deck_hash = Some(deck.deck_hash.clone());
                                            v.main_count = deck.main.iter().map(|c| c.count).sum();
                                            v.extra_count =
                                                deck.extra.iter().map(|c| c.count).sum();
                                            v.cache_hit = cached.is_some();
                                            v.has_memory = memory.is_some();
                                            v.memory_path =
                                                cached.as_ref().map(|c| c.markdown_path.clone());
                                            v.messages.clear();
                                            v.generation = None;
                                            v.last_snapshot_unix_ms = captured_at;
                                            if cached.is_some() {
                                                ready_with_memory(
                                                    v,
                                                    v.memory_path.clone(),
                                                    "已加载卡组心得，可以直接提问",
                                                );
                                            } else {
                                                v.stage = Stage::Learning;
                                                v.status = "首次使用此卡组，正在联网分析…".into();
                                                if same_learning {
                                                    begin_generation_at(
                                                        v,
                                                        ongoing_start
                                                            .unwrap_or_else(crate::timestamp_ms),
                                                    );
                                                }
                                            }
                                        });
                                        if cached.is_none() && !same_learning {
                                            sequence += 1;
                                            job = Some(start_job(
                                                &options,
                                                sequence,
                                                JobKind::Learn(deck.clone()),
                                                learning_prompt_with_prompts(&deck, &prompts),
                                                &job_tx,
                                            ));
                                            edit(&view, &wake, learning_started);
                                        }
                                    }
                                    Err(error) => {
                                        if let Some(journal) = &options.journal {
                                            journal.read_error("initial_capture", &error);
                                        }
                                        tracker = LifecycleTracker::default();

                                        edit(&view, &wake, |v| {
                                            v.active = true;
                                            v.stage = Stage::Error;
                                            v.status = format!("卡组资料尚未就绪：{error}");
                                        });
                                    }
                                }
                            }
                            if fresh != Transition::Started {
                                if let Some(s) = session
                                    .as_mut()
                                    .filter(|s| !s.ended && s.marker == presence.session_marker)
                                {
                                    match r.snapshot() {
                                        Ok(snapshot) if snapshot.session_marker == s.marker => {
                                            if let Some(journal) = &options.journal {
                                                journal.snapshot(&snapshot, &catalog, "poll");
                                            }
                                            s.last_state =
                                                Some(payload::public_state(&snapshot, &catalog));
                                        }
                                        Ok(_) => {}
                                        Err(error) => {
                                            if let Some(journal) = &options.journal {
                                                journal.read_error("poll_snapshot", &error);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Ok(_) | Err(Error::NotInDuel { .. }) => {
                            if tracker.observe(None) == Transition::Ended {
                                if let Some(journal) = &options.journal {
                                    journal.boundary("duel_ended");
                                }
                                edit(&view, &wake, |v| {
                                    retain_finished_duel(&mut session, v);
                                });
                            } else if session.as_ref().is_some_and(|s| !s.ended) {
                                edit(&view, &wake, |v| {
                                    v.read_error =
                                        Some("对局状态暂不可用，正在等待稳定数据".into());
                                });
                            }
                        }
                        Err(error) => {
                            if let Some(journal) = &options.journal {
                                journal.read_error("presence", &error);
                            }
                            // Unknown data breaks the consecutive-exit sequence;
                            // it supplies no evidence that this duel has ended.
                            tracker.misses = 0;
                            edit(&view, &wake, |v| v.read_error = Some(error_message(&error)));
                            if matches!(error, Error::ProcessUnavailable | Error::MemoryRead { .. })
                            {
                                reader = None;
                            }
                        }
                    }
                }
            } else if !game_running {
                reader = None;
                let had_process = pid.take().is_some();
                tracker = LifecycleTracker::default();
                if had_process || session.as_ref().is_some_and(|s| !s.ended) {
                    if let Some(journal) = &options.journal {
                        journal.boundary("game_stopped");
                    }
                    edit(&view, &wake, |v| {
                        retain_finished_duel(&mut session, v);
                    });
                }
            } else {
                // A temporarily absent game window is not a process/duel exit.
                tracker.misses = 0;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    cancel_job(&mut job);
    if let Some(journal) = &options.journal {
        journal.boundary("assistant_stopped");
    }
}

#[derive(Default)]
pub struct LifecycleTracker {
    marker: Option<String>,
    last_turn: u32,
    misses: u8,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Transition {
    None,
    Started,
    Ended,
}

#[derive(Deserialize)]
struct ResearchReport {
    complete: bool,
    notes_markdown: String,
    sources: Vec<ResearchSource>,
}
#[derive(Deserialize)]
struct ResearchSource {
    title: String,
    url: String,
    #[serde(default)]
    supports: String,
}

fn validate_learning(
    text: &str,
    web_search_completed: bool,
) -> std::result::Result<String, String> {
    if !web_search_completed {
        return Err("没有确认成功的联网检索".into());
    }
    let trimmed = text.trim();
    let json = trimmed
        .strip_prefix("```json")
        .and_then(|s| s.strip_suffix("```"))
        .unwrap_or(trimmed)
        .trim();
    let report: ResearchReport =
        serde_json::from_str(json).map_err(|_| "模型未返回完整的研究结果结构")?;
    if !report.complete
        || report.notes_markdown.trim().chars().count() < 200
        || report.sources.is_empty()
    {
        return Err("模型尚未确认完成卡组研究".into());
    }
    if report.sources.iter().any(|source| {
        source.title.trim().is_empty()
            || !source.url.starts_with("https://")
            || source.url.contains(['\n', '\r', '\0'])
            || clean_markdown(&source.url) != source.url
    }) {
        return Err("研究来源不完整或格式无效".into());
    }
    let mut notes = clean_markdown(&report.notes_markdown);
    if notes.trim().chars().count() < 200 {
        return Err("研究正文清理后不完整".into());
    }
    notes.push_str("\n\n## 检索来源记录\n");
    for source in report.sources {
        notes.push_str(&format!(
            "- {}：{} — {}\n",
            clean_markdown(&source.title),
            source.url,
            clean_markdown(&source.supports)
        ));
    }
    Ok(notes)
}
impl LifecycleTracker {
    // Polls are at least 500 ms apart: tolerate short transition gaps while
    // still retiring a confirmed exit before the next duel reuses its context.
    const EXIT_CONFIRMATIONS: u8 = 6;

    pub fn observe(&mut self, presence: Option<&DuelPresence>) -> Transition {
        if let Some(p) = presence {
            let recovered_after_misses = self.misses;
            self.misses = 0;
            let new =
                self.marker.as_ref() != Some(&p.session_marker) || p.turn_number < self.last_turn;
            self.marker = Some(p.session_marker.clone());
            self.last_turn = p.turn_number;
            if new || recovered_after_misses > 0 {
                crate::ui::diagnostics::event(
                    "duel_presence",
                    serde_json::json!({"transition":if new {"started"} else {"resumed"},
                        "turn":p.turn_number,"recovered_after_misses":recovered_after_misses}),
                );
            }
            if new {
                Transition::Started
            } else {
                Transition::None
            }
        } else {
            self.misses = self.misses.saturating_add(1);
            if self.misses >= Self::EXIT_CONFIRMATIONS && self.marker.take().is_some() {
                crate::ui::diagnostics::event(
                    "duel_presence",
                    serde_json::json!({"transition":"ended","consecutive_misses":self.misses}),
                );
                Transition::Ended
            } else {
                Transition::None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn agent_jobs_keep_their_original_duel_log_without_recording_private_prompts() {
        let fixture = InteractionFixture::new();
        let mut options = preference_options(fixture.root.clone());
        let journal = super::super::journal::DuelJournal::open(&fixture.root, 1, "first").unwrap();
        options.journal = Some(journal);
        let (tx, rx) = mpsc::channel();
        let job = start_job(
            &options,
            90,
            JobKind::Answer(fixture.target.clone()),
            "PRIVATE_PROMPT_SENTINEL".into(),
            &tx,
        );
        // Starting the next duel cannot redirect the first job's result log.
        options.journal = super::super::journal::DuelJournal::open(&fixture.root, 1, "second");
        job.thread.join().unwrap();
        assert!(rx
            .try_iter()
            .any(|u| matches!(u, JobUpdate::Done(90, Ok(_)))));
        let mut dirs = std::fs::read_dir(fixture.root.join("runtime/duels"))
            .unwrap()
            .map(|p| p.unwrap().path())
            .collect::<Vec<_>>();
        dirs.sort();
        let mut first = String::new();
        let mut second = String::new();
        for directory in dirs {
            let mut text = String::new();
            for file in std::fs::read_dir(directory).unwrap() {
                text.push_str(&std::fs::read_to_string(file.unwrap().path()).unwrap());
            }
            if text.contains("\"session_marker\":\"first\"") {
                first = text;
            } else {
                second = text;
            }
        }
        assert!(first.contains("agent_finished"));
        assert!(first.contains("公开回答"));
        assert!(!first.contains("PRIVATE_PROMPT_SENTINEL"));
        assert!(!second.contains("agent_finished"));
    }

    #[test]
    fn every_interaction_explains_delta_inheritance_next_to_the_packet() {
        let prompts = PromptSet::builtin();
        for mode in [
            AdviceMode::Ask,
            AdviceMode::Guide,
            AdviceMode::Quick,
            AdviceMode::Continue,
        ] {
            for patch in [
                serde_json::json!([]),
                serde_json::json!([{"op":"add","path":"/my_hand/2","value":{"name":"新牌"}}]),
            ] {
                let packet = serde_json::json!({"user_query":"继续", "state_update":{"mode":"delta","base_revision":3,"revision":4,"patch":patch}});
                let prompt = format_advice_mode(packet.clone(), &prompts, mode, &[]);
                let notice = state_update_notice(&packet);
                assert!(notice.contains("基准 3 → 版本 4"));
                assert!(notice.contains("不是信息不全"));
                assert!(notice.contains("duel_state_read"));
                assert_eq!(
                    notice.contains("patch=[]"),
                    patch.as_array().unwrap().is_empty()
                );
                assert!(!notice.contains("本轮是完整快照"));
                assert!(prompt.ends_with(&format!("{}\n{}", notice, packet)));
                assert!(!prompt.contains("旧场面只作为历史"));
                assert!(packet.get("current_state").is_none());
            }
        }
        let full = serde_json::json!({"current_state":{"my_hand":[]},"state_update":{"mode":"full","revision":5}});
        assert!(state_update_notice(&full).contains("本轮是完整快照"));
        assert!(!state_update_notice(&full).contains("全部沿用"));
        assert!(state_update_notice(&serde_json::json!({})).contains("未附带场面数据"));
    }

    #[test]
    fn ending_a_match_preserves_learning_streaming_and_late_answers_until_next_match() {
        let mut fixture = InteractionFixture::new();
        let mut retained = Some(Session::new(
            fixture.session.epoch,
            fixture.session.marker.clone(),
            fixture.session.deck.clone(),
            fixture.session.memory.clone(),
            fixture.session.conversation.clone(),
        ));
        push(&mut fixture.view, "user", "刚才为什么这样展开？".into());
        let conversation = retained.as_ref().unwrap().conversation.clone();
        for stage in [
            Stage::Learning,
            Stage::Answering,
            Stage::Ready,
            Stage::Error,
        ] {
            fixture.view.stage = stage;
            fixture.view.active = true;
            begin_generation(&mut fixture.view);
            fixture.view.generation.as_mut().unwrap().answer_prefix = "未写完的回答".into();
            let started = fixture.view.generation.as_ref().unwrap().started_at_unix_ms;
            retain_finished_duel(&mut retained, &mut fixture.view);
            assert_eq!(fixture.view.stage, stage);
            assert!(!fixture.view.active);
            assert!(fixture.view.has_memory);
            assert_eq!(fixture.view.messages.len(), 1);
            let generation = fixture.view.generation.as_ref().unwrap();
            assert_eq!(generation.started_at_unix_ms, started);
            assert_eq!(generation.answer_prefix, "未写完的回答");
        }
        fixture.view.game_running = false;
        retain_finished_duel(&mut retained, &mut fixture.view);
        assert!(Arc::ptr_eq(
            &conversation,
            &retained.as_ref().unwrap().conversation
        ));
        assert!(answer_is_current(
            &fixture.target,
            retained.as_ref(),
            None,
            4
        ));
        let ending = DuelPresence {
            session_marker: fixture.target.marker.clone(),
            turn_number: 4,
            status: DuelStatus::Ending,
        };
        assert!(answer_is_current(
            &fixture.target,
            retained.as_ref(),
            Some(&ending),
            4
        ));
        let new_game = DuelPresence {
            session_marker: "next-match".into(),
            turn_number: 0,
            status: DuelStatus::Playing,
        };
        assert!(!answer_is_current(
            &fixture.target,
            retained.as_ref(),
            Some(&new_game),
            4
        ));
        let reply = interaction("局后仍可继续解释。", "keep", None);
        let answer = complete_answer(
            retained.as_mut().unwrap(),
            &fixture.target,
            &reply,
            &fixture.cache,
        )
        .unwrap()
        .unwrap();
        publish_answer(&mut fixture.view, answer);
        assert_eq!(fixture.view.stage, Stage::Ready);
        assert_eq!(fixture.view.messages.len(), 2);
        assert_eq!(retained.as_ref().unwrap().history.len(), 1);
        beginning_duel(&mut fixture.view);
        assert!(fixture.view.messages.is_empty());
        assert!(!fixture.view.has_memory);
    }

    #[test]
    fn postgame_continuation_labels_the_last_sample_without_recapturing() {
        let mut fixture = InteractionFixture::new();
        fixture.session.last_state =
            Some(serde_json::json!({"captured_at_unix_ms":123,"my_hand":["旧手牌"]}));
        assert!(historical_transmission(&mut fixture.session).is_none());
        fixture.session.ended = true;
        assert!(
            capture_for_session::<()>(true, || panic!("ended duel must not be sampled"))
                .unwrap()
                .is_none()
        );
        let transmission = historical_transmission(&mut fixture.session).unwrap();
        assert_eq!(transmission.snapshot.value["captured_at_unix_ms"], 123);
        let mut packet = advice_packet(
            &fixture.session.deck,
            fixture.session.memory.as_ref().unwrap(),
            "解释刚才的路线",
            &transmission.fields,
        );
        annotate_ended_duel(&mut packet, true);
        assert_eq!(packet["duel_context"]["status"], "ended");
        assert_eq!(packet["duel_context"]["is_live"], false);
        assert_eq!(packet["current_state"]["captured_at_unix_ms"], 123);
        fixture.session.state_context.confirm(transmission.snapshot);
        let next = historical_transmission(&mut fixture.session).unwrap();
        assert_eq!(next.snapshot.revision, 2);
        let mut continuation = advice_packet(&fixture.session.deck, "memory", "继续", &next.fields);
        annotate_ended_duel(&mut continuation, true);
        assert!(continuation.get("state_update").is_some());
        assert_eq!(next.snapshot.value["captured_at_unix_ms"], 123);
        assert_eq!(continuation["duel_context"]["status"], "ended");
    }

    #[test]
    fn continuation_captures_drawn_cards_and_preserves_conversation() {
        let mut fixture = InteractionFixture::new();
        let state = serde_json::json!({"my_hand": ["尚未抽牌"], "text": "effect ".repeat(100)});
        let baseline = fixture.session.state_context.prepare(&state).snapshot;
        fixture.session.state_context.confirm(baseline.clone());
        let conversation = fixture.session.conversation.clone();
        let mut drawn = state.clone();
        drawn["my_hand"] = serde_json::json!(["尚未抽牌", "新抽到的卡"]);
        let captured = capture_for_session(false, || Ok(drawn)).unwrap().unwrap();
        let transmission = fixture.session.state_context.prepare(&captured);
        let packet = advice_packet(
            &fixture.session.deck,
            fixture.session.memory.as_ref().unwrap(),
            "继续",
            &transmission.fields,
        );
        assert!(packet.get("current_state").is_none());
        assert_eq!(packet["state_update"]["base_revision"], baseline.revision);
        assert!(packet["state_update"]["patch"]
            .to_string()
            .contains("新抽到的卡"));
        let prompt = format_advice_mode(packet, &PromptSet::builtin(), AdviceMode::Continue, &[]);
        assert!(prompt.contains("新抽到的卡"));
        assert!(prompt.contains("先按 state_update 还原本轮 current_state"));
        assert!(!prompt.contains("没有附带新场面"));
        // Missing-base recovery gets this same fresh snapshot, including the draw.
        assert_eq!(
            transmission
                .snapshot
                .tool_result(&serde_json::json!({}))
                .unwrap()["current_state"]["my_hand"][1],
            "新抽到的卡"
        );
        let revision = transmission.snapshot.revision;
        fixture.target.state_snapshot = Some(transmission.snapshot);
        let reply = interaction("根据新抽到的卡继续。", "keep", None);
        assert!(complete_answer(
            &mut fixture.session,
            &fixture.target,
            &reply,
            &fixture.cache
        )
        .unwrap()
        .is_some());
        assert!(Arc::ptr_eq(&conversation, &fixture.session.conversation));
        let next = fixture.session.state_context.prepare(&captured);
        assert_eq!(next.fields["state_update"]["base_revision"], revision);
        assert!(matches!(
            capture_for_session::<()>(false, || Err(Error::UnstableSnapshot)),
            Err(Error::UnstableSnapshot)
        ));
    }

    #[test]
    fn shortcut_labels_survive_queued_requests_without_duplicate_messages() {
        for mode in [AdviceMode::Quick, AdviceMode::Continue, AdviceMode::Guide] {
            let mut view = View::default();
            record_user_request(&mut view, "internal query", mode, false);
            record_user_request(&mut view, "internal query", mode, true);
            assert_eq!(view.messages.len(), 1);
            assert_eq!(view.messages[0].text, mode.label().unwrap());
        }
    }

    #[test]
    fn successful_answer_advances_the_state_baseline_but_failed_or_stale_answers_do_not() {
        let mut fixture = InteractionFixture::new();
        let state = serde_json::json!({"my_hand":[{"name":"A","effect":"long card text ".repeat(100)}],"lp":8000});
        let first = fixture.session.state_context.prepare(&state);
        let packet = advice_packet(
            &fixture.session.deck,
            fixture.session.memory.as_ref().unwrap(),
            "query",
            &first.fields,
        );
        assert!(packet.get("current_state").is_some());
        fixture.target.state_snapshot = Some(first.snapshot);
        complete_answer(
            &mut fixture.session,
            &fixture.target,
            &interaction("回答", "keep", None),
            &fixture.cache,
        )
        .unwrap()
        .unwrap();
        let mut next = state.clone();
        next["lp"] = 7000.into();
        let second = fixture.session.state_context.prepare(&next);
        let packet = advice_packet(
            &fixture.session.deck,
            fixture.session.memory.as_ref().unwrap(),
            "query",
            &second.fields,
        );
        assert!(packet.get("current_state").is_none());
        assert_eq!(
            packet["state_update"]["patch"],
            serde_json::json!([{"op":"replace","path":"/lp","value":7000}])
        );
        fixture.target.state_snapshot = Some(second.snapshot);
        let mut bad = interaction("回答", "keep", None);
        bad.text = "invalid result".into();
        assert!(
            complete_answer(&mut fixture.session, &fixture.target, &bad, &fixture.cache).is_err()
        );
        let retry = fixture.session.state_context.prepare(&next);
        assert_eq!(retry.fields["state_update"]["mode"], "full");
        fixture.target.state_snapshot = Some(retry.snapshot);
        fixture.target.epoch += 1;
        assert!(complete_answer(
            &mut fixture.session,
            &fixture.target,
            &interaction("回答", "keep", None),
            &fixture.cache
        )
        .unwrap()
        .is_none());
        assert_eq!(
            fixture.session.state_context.prepare(&next).fields["state_update"]["mode"],
            "full"
        );
    }

    #[test]
    fn tool_edited_notebook_commits_without_model_repeating_its_contents() {
        let mut fixture = InteractionFixture::new();
        let before = fixture.session.memory.clone().unwrap();
        let notebook = Arc::new(super::super::notebook::Notebook::new(&before).unwrap());
        notebook
            .call(
                "deck_memory_append",
                &serde_json::json!({"text":"PRIVATE_NEW_RULE"}),
            )
            .unwrap();
        fixture.target.notebook = Some(notebook);
        let mut reply = interaction("公开回答", "keep", None);
        reply.text =
            serde_json::json!({"answer_markdown":"公开回答","memory":{"decision":"update"}})
                .to_string();
        let answer = complete_answer(
            &mut fixture.session,
            &fixture.target,
            &reply,
            &fixture.cache,
        )
        .unwrap()
        .unwrap();
        assert!(answer.memory_updated);
        assert!(fixture
            .session
            .memory
            .as_ref()
            .unwrap()
            .contains("PRIVATE_NEW_RULE"));
        assert!(fixture.session.memory.as_ref().unwrap().contains(&before));
        publish_answer(&mut fixture.view, answer);
        assert!(!fixture
            .view
            .messages
            .iter()
            .any(|message| message.text.contains("PRIVATE_NEW_RULE")));
    }

    #[test]
    fn keep_decisions_and_stale_requests_never_commit_notebook_edits() {
        let mut fixture = InteractionFixture::new();
        let before = fixture.session.memory.clone().unwrap();
        let notebook = Arc::new(super::super::notebook::Notebook::new(&before).unwrap());
        notebook
            .call(
                "deck_memory_append",
                &serde_json::json!({"text":"DRAFT_ONLY"}),
            )
            .unwrap();
        fixture.target.notebook = Some(notebook);
        let reply = interaction("公开回答", "keep", None);
        let answer = complete_answer(
            &mut fixture.session,
            &fixture.target,
            &reply,
            &fixture.cache,
        )
        .unwrap()
        .unwrap();
        assert!(!answer.memory_updated);
        assert_eq!(fixture.session.memory.as_deref(), Some(before.as_str()));
        let mut update = reply;
        update.text =
            serde_json::json!({"answer_markdown":"公开回答","memory":{"decision":"update"}})
                .to_string();
        fixture.target.epoch += 1;
        assert!(complete_answer(
            &mut fixture.session,
            &fixture.target,
            &update,
            &fixture.cache
        )
        .unwrap()
        .is_none());
        assert_eq!(
            fixture
                .cache
                .load(&fixture.session.deck)
                .unwrap()
                .unwrap()
                .markdown,
            before
        );
    }

    fn collect_job(job: Job, updates: &Receiver<JobUpdate>) -> Vec<JobUpdate> {
        job.thread.join().unwrap();
        updates.try_iter().collect()
    }

    #[test]
    fn injected_provider_streams_and_keeps_only_the_current_duel_context() {
        let fixture = InteractionFixture::new();
        let backend = Arc::new(provider::testing::FakeProvider::default());
        let mut options = preference_options(fixture.root.clone());
        options.provider = backend.clone();
        let mut target = fixture.target.clone();
        target.conversation = backend.new_conversation(ConversationScope::Duel);
        let (tx, rx) = mpsc::channel();
        let mut view = View {
            stage: Stage::Answering,
            ..View::default()
        };
        begin_generation(&mut view);

        for id in 1..=2 {
            let updates = collect_job(
                start_job(
                    &options,
                    id,
                    JobKind::Answer(target.clone()),
                    format!("局面{id}；追问{id}"),
                    &tx,
                ),
                &rx,
            );
            assert!(
                matches!(updates.last(), Some(JobUpdate::Done(actual, Ok(_))) if *actual == id)
            );
            for update in updates {
                if let JobUpdate::Event(actual, event) = update {
                    assert_eq!(actual, id);
                    handle_progress(&mut view, event);
                }
            }
        }
        assert_eq!(view.generation.as_ref().unwrap().answer_prefix, "公开回答");
        // Private research never reuses the duel session, even for the same deck.
        collect_job(
            start_job(
                &options,
                3,
                JobKind::Learn(fixture.session.deck.clone()),
                "卡组学习".into(),
                &tx,
            ),
            &rx,
        );
        target.conversation = backend.new_conversation(ConversationScope::Duel);
        collect_job(
            start_job(&options, 4, JobKind::Answer(target), "下一局".into(), &tx),
            &rx,
        );

        let calls = backend.calls.lock().unwrap();
        assert_eq!(calls.len(), 4);
        assert_eq!(calls[0].session, calls[1].session);
        assert_eq!((calls[0].turn, calls[1].turn), (1, 2));
        assert_eq!(calls[1].prompt, "局面2；追问2");
        assert_eq!(calls[1].options.model, options.model);
        assert_eq!(calls[1].options.reasoning_effort, options.reasoning_effort);
        assert_eq!(
            calls[1].options.timeout_seconds,
            options.answer_timeout_seconds
        );
        assert_eq!(calls[1].options.web_search, SearchPolicy::Optional);
        assert_eq!(calls[2].scope, ConversationScope::Research);
        assert_eq!(calls[2].options.web_search, SearchPolicy::Required);
        assert_eq!(
            calls[2].options.timeout_seconds,
            options.learning_timeout_seconds
        );
        assert_ne!(calls[2].session, calls[1].session);
        assert_eq!(calls[3].scope, ConversationScope::Duel);
        assert_eq!(calls[3].turn, 1);
        assert_ne!(calls[3].session, calls[0].session);
        assert_ne!(calls[3].session, calls[2].session);
    }

    #[test]
    fn provider_without_search_can_answer_but_cannot_silently_fake_learning() {
        let fixture = InteractionFixture::new();
        let mut backend = provider::testing::FakeProvider::default();
        backend.web_search = false;
        let backend = Arc::new(backend);
        let mut options = preference_options(fixture.root.clone());
        options.provider = backend.clone();
        let (tx, rx) = mpsc::channel();
        let updates = collect_job(
            start_job(
                &options,
                1,
                JobKind::Learn(fixture.session.deck.clone()),
                "学习".into(),
                &tx,
            ),
            &rx,
        );
        assert!(matches!(&updates[..], [JobUpdate::Done(1, Err(error))]
            if error.to_string().contains("联网检索")));
        assert!(backend.calls.lock().unwrap().is_empty());

        let mut target = fixture.target.clone();
        target.conversation = backend.new_conversation(ConversationScope::Duel);
        let updates = collect_job(
            start_job(
                &options,
                2,
                JobKind::Answer(target),
                "已有缓存，继续追问".into(),
                &tx,
            ),
            &rx,
        );
        assert!(matches!(updates.last(), Some(JobUpdate::Done(2, Ok(_)))));
        assert_eq!(backend.calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn cancelling_an_injected_provider_job_interrupts_the_worker() {
        struct WaitForCancel(Sender<()>);
        impl AgentConversation for WaitForCancel {
            fn send(
                &self,
                _: AgentRequest<'_>,
                cancel: &AtomicBool,
                _: &mut dyn FnMut(AgentEvent),
            ) -> Result<AgentReply, AgentError> {
                self.0.send(()).unwrap();
                let deadline = Instant::now() + Duration::from_secs(2);
                while !cancel.load(Ordering::Acquire) && Instant::now() < deadline {
                    std::thread::yield_now();
                }
                assert!(cancel.load(Ordering::Acquire));
                Err(AgentError::new("已取消分析。"))
            }
        }
        let fixture = InteractionFixture::new();
        let options = preference_options(fixture.root.clone());
        let mut target = fixture.target.clone();
        let (entered_tx, entered_rx) = mpsc::channel();
        target.conversation = Arc::new(WaitForCancel(entered_tx));
        let (tx, rx) = mpsc::channel();
        let mut job = Some(start_job(
            &options,
            8,
            JobKind::Answer(target),
            "追问".into(),
            &tx,
        ));
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        cancel_job(&mut job);
        assert!(job.is_none());
        assert!(matches!(rx.try_recv(), Ok(JobUpdate::Done(8, Err(_)))));
    }

    fn test_conversation() -> Arc<dyn AgentConversation> {
        provider::testing::FakeProvider::default().new_conversation(ConversationScope::Duel)
    }
    use super::super::deck::build_deck_context;
    use super::*;

    #[test]
    fn longer_dialogue_is_not_silently_cut_to_twelve_messages_or_one_screen() {
        let fixture = InteractionFixture::new();
        let history: Vec<_> = (0..30)
            .map(|index| ChatMessage {
                role: if index % 2 == 0 { "user" } else { "assistant" }.into(),
                text: format!("discussion-step-{index}"),
                at_unix_ms: index,
            })
            .collect();
        let state = serde_json::json!({"turn_number":11,"my_hand":["现在的手牌"]});
        let prompt = advice_prompt_with_prompts(
            &fixture.session.deck,
            "private notes",
            &state,
            &history,
            "最初那一步为什么这样安排？",
            false,
            &PromptSet::builtin(),
        );
        let packet: serde_json::Value =
            serde_json::from_str(prompt.rsplit_once('\n').unwrap().1).unwrap();
        assert_eq!(packet["dialogue_history"].as_array().unwrap().len(), 30);
        assert_eq!(packet["dialogue_history"][0]["text"], "discussion-step-0");
        assert_eq!(packet["current_state"]["turn_number"], 11);
        let mut view = View::default();
        for index in 0..130 {
            push(&mut view, "user", format!("question-{index}"));
        }
        assert_eq!(view.messages.len(), 130);
        assert_eq!(view.messages[0].text, "question-0");
    }

    #[test]
    fn successive_answers_keep_the_same_duel_conversation() {
        let mut fixture = InteractionFixture::new();
        let original = fixture.session.conversation.clone();
        for answer in ["先走第二条路线", "第二步的费用来自手牌"] {
            let reply = interaction(answer, "keep", None);
            complete_answer(
                &mut fixture.session,
                &fixture.target,
                &reply,
                &fixture.cache,
            )
            .unwrap()
            .unwrap();
        }
        assert!(Arc::ptr_eq(&original, &fixture.session.conversation));
        assert_eq!(fixture.session.history.len(), 2);
        assert_eq!(fixture.session.history[0].text, "先走第二条路线");
        let fresh = InteractionFixture::new();
        assert!(!Arc::ptr_eq(&original, &fresh.session.conversation));
        assert!(fresh.session.history.is_empty());
    }

    #[test]
    fn another_duel_with_the_same_deck_reloads_cache_and_has_no_previous_context() {
        let fixture = InteractionFixture::new();
        let deck = fixture.session.deck.clone();
        let cached = fixture.cache.load(&deck).unwrap().unwrap();
        let mut first = Session::new(
            40,
            "reused-native-address".into(),
            deck.clone(),
            Some(cached.markdown),
            test_conversation(),
        );
        first.history.push(ChatMessage {
            role: "user".into(),
            text: "上一局的讨论".into(),
            at_unix_ms: 1,
        });
        let old_request = AnswerTarget {
            epoch: first.epoch,
            marker: first.marker.clone(),
            cache_key: deck.cache_key.clone(),
            memory_sha256: memory_hash(first.memory.as_ref().unwrap()),
            notebook: None,
            state_snapshot: None,

            conversation: first.conversation.clone(),
        };
        let mut view = View {
            active: true,
            has_memory: true,
            cache_hit: true,
            last_snapshot_unix_ms: Some(123),
            messages: first.history.clone(),
            ..View::default()
        };
        begin_generation(&mut view);
        let mut retained = Some(first);
        retain_finished_duel(&mut retained, &mut view);
        let first = retained.unwrap();
        assert!(first.ended);
        assert!(!view.active);
        assert!(view.has_memory);
        assert!(view.cache_hit);
        assert!(view.generation.is_some());
        assert_eq!(view.last_snapshot_unix_ms, Some(123));

        let revised_notes = format!("{}\n新增的卡组通用心得", first.memory.as_ref().unwrap());
        fixture
            .cache
            .save(&deck, &revised_notes, "fixture-model")
            .unwrap();
        let reloaded = match fixture.cache.decide(&deck).unwrap() {
            CacheDecision::Reuse(memory) => memory,
            CacheDecision::Learn => panic!("same deck should load its existing cache"),
        };
        let mut next = Session::new(
            41,
            first.marker.clone(),
            deck,
            Some(reloaded.markdown),
            test_conversation(),
        );
        beginning_duel(&mut view);
        assert!(view.active);
        assert!(view.messages.is_empty());
        assert!(next.history.is_empty());
        assert_eq!(next.memory.as_deref(), Some(revised_notes.as_str()));
        assert!(!Arc::ptr_eq(&first.conversation, &next.conversation));
        assert!(!old_request.matches(&next));
        let reply = interaction("上一局迟到的回复", "keep", None);
        assert!(
            complete_answer(&mut next, &old_request, &reply, &fixture.cache)
                .unwrap()
                .is_none()
        );
        assert!(next.history.is_empty());
    }
    #[test]
    fn only_real_entry_or_rewind_starts_a_new_session() {
        let mut tracker = LifecycleTracker::default();
        let mut p = DuelPresence {
            session_marker: "test".into(),
            turn_number: 3,
            status: DuelStatus::Playing,
        };
        assert_eq!(tracker.observe(None), Transition::None);
        assert_eq!(tracker.observe(Some(&p)), Transition::Started);
        assert_eq!(tracker.observe(Some(&p)), Transition::None);
        assert_eq!(tracker.observe(None), Transition::None);
        p.turn_number += 1;
        assert_eq!(tracker.observe(Some(&p)), Transition::None);
        p.turn_number = 1;
        assert_eq!(tracker.observe(Some(&p)), Transition::Started);
        for _ in 1..LifecycleTracker::EXIT_CONFIRMATIONS {
            assert_eq!(tracker.observe(None), Transition::None);
        }
        assert_eq!(tracker.observe(None), Transition::Ended);
        assert_eq!(tracker.observe(None), Transition::None);
        assert_eq!(tracker.observe(Some(&p)), Transition::Started);
        p.session_marker = "another-duel".into();
        assert_eq!(tracker.observe(Some(&p)), Transition::Started);
    }

    #[test]
    fn turn_transition_gaps_preserve_chat_conversation_and_state_baseline() {
        let mut fixture = InteractionFixture::new();
        let mut tracker = LifecycleTracker::default();
        let mut presence = DuelPresence {
            session_marker: fixture.session.marker.clone(),
            turn_number: 1,
            status: DuelStatus::Playing,
        };
        assert_eq!(tracker.observe(Some(&presence)), Transition::Started);
        let state = serde_json::json!({"cards":"effect text ".repeat(100),"turn":1});
        fixture.target.state_snapshot =
            Some(fixture.session.state_context.prepare(&state).snapshot);
        push(&mut fixture.view, "user", "上一回合的问题".into());
        let conversation = fixture.session.conversation.clone();
        // Reproduce a temporary missing duel followed by the opponent's turn,
        // including gaps while an answer is in flight. No boundary is emitted.
        for missing_polls in [1, 2, LifecycleTracker::EXIT_CONFIRMATIONS - 1] {
            for _ in 0..missing_polls {
                assert_eq!(tracker.observe(None), Transition::None);
            }
            presence.turn_number += 1;
            assert_eq!(tracker.observe(Some(&presence)), Transition::None);
        }
        let reply = interaction("继续上一回合的回答", "keep", None);
        let answer = complete_answer(
            &mut fixture.session,
            &fixture.target,
            &reply,
            &fixture.cache,
        )
        .unwrap()
        .unwrap();
        publish_answer(&mut fixture.view, answer);
        assert_eq!(fixture.view.messages.len(), 2);
        assert_eq!(fixture.view.messages[0].text, "上一回合的问题");
        assert_eq!(fixture.session.history.len(), 1);
        assert!(Arc::ptr_eq(&conversation, &fixture.session.conversation));
        assert_eq!(
            fixture.session.state_context.prepare(&state).fields["state_update"]["mode"],
            "delta"
        );
    }
    #[test]
    fn unsuccessful_research_cannot_become_memory() {
        let text=serde_json::json!({"complete":true,"notes_markdown":"分析正文".repeat(80),"sources":[{"title":"规则来源","url":"https://www.db.yugioh-card.com/","supports":"卡片效果"}]}).to_string();
        assert!(validate_learning(&text, false).is_err());
        assert!(validate_learning(&text, true)
            .unwrap()
            .contains("检索来源记录"));
        let failed = text.replace("\"complete\":true", "\"complete\":false");
        assert!(validate_learning(&failed, true).is_err());
        assert!(validate_learning("无法完成分析", true).is_err());
    }

    struct InteractionFixture {
        root: PathBuf,
        cache: CacheStore,
        session: Session,
        target: AnswerTarget,
        view: View,
    }

    impl InteractionFixture {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let root = std::env::temp_dir()
                .join("md-coach-tests/cache")
                .join(format!(
                    ".test-interaction-{}-{}-{}",
                    std::process::id(),
                    crate::timestamp_ms(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
            let cache = CacheStore::new(root.clone());
            let catalog = CardCatalog::from_json_str(r#"{"4007":{"cid":4007,"cn_name":"测试卡","text":{"types":"[怪兽|效果]","desc":"测试效果"}}}"#).unwrap();
            let deck = build_deck_context(
                &crate::InitialDeck {
                    captured_at_unix_ms: 0,
                    main: vec![crate::DeckEntry {
                        cid: 4007,
                        count: 3,
                    }],
                    extra: vec![],
                    fingerprint: String::new(),
                    source: "fixture".into(),
                },
                &catalog,
            )
            .unwrap();
            let notes = format!(
                "PRIVATE_INITIAL_NOTES\n{}",
                "可靠构筑知识与来源。".repeat(70)
            );
            let saved = cache.save(&deck, &notes, "fixture-model").unwrap();
            let target = AnswerTarget {
                epoch: 9,
                marker: "fixture-session".into(),
                cache_key: deck.cache_key.clone(),
                memory_sha256: memory_hash(&notes),
                notebook: None,
                state_snapshot: None,

                conversation: test_conversation(),
            };
            let session = Session {
                ended: false,
                last_state: None,
                epoch: 9,
                marker: target.marker.clone(),
                deck,
                memory: Some(notes),
                history: Vec::new(),
                state_context: Default::default(),
                conversation: target.conversation.clone(),
            };
            let mut view = View::default();
            ready_with_memory(&mut view, Some(saved.markdown_path), "资料已准备");
            Self {
                root,
                cache,
                session,
                target,
                view,
            }
        }

        fn updated_notes(&self) -> String {
            format!(
                "{}\n\nPRIVATE_UPDATED_NOTES\n用户明确偏好稳健路线，保留所有原有来源。",
                self.session.memory.as_ref().unwrap()
            )
        }
    }

    impl Drop for InteractionFixture {
        fn drop(&mut self) {
            let base = std::env::temp_dir().join("md-coach-tests/cache");
            if let (Ok(root), Ok(base)) = (self.root.canonicalize(), base.canonicalize()) {
                if root.starts_with(&base)
                    && root != base
                    && root.file_name().is_some_and(|name| {
                        name.to_string_lossy().starts_with(".test-interaction-")
                    })
                {
                    let _ = std::fs::remove_dir_all(root);
                }
            }
        }
    }

    fn interaction(answer: &str, decision: &str, notes: Option<&str>) -> AgentReply {
        AgentReply {
            text: serde_json::json!({"answer_markdown":answer,"memory":{"decision":decision,"notes_markdown":notes}}).to_string(),
            model_label: "fixture-model".into(), web_search_completed: false,
        }
    }

    #[test]
    fn initial_memory_and_all_agent_progress_are_absent_from_chat() {
        let mut fixture = InteractionFixture::new();
        handle_progress(
            &mut fixture.view,
            AgentEvent::AssistantText("PRIVATE_INITIAL_NOTES raw JSON".into()),
        );
        handle_progress(&mut fixture.view, AgentEvent::Status("正在处理…".into()));
        ready_with_memory(&mut fixture.view, None, "准备完成");
        assert!(fixture.view.has_memory);
        assert!(fixture.view.messages.is_empty());
        let value = serde_json::to_value(&fixture.view).unwrap();
        assert!(value.get("memory").is_none());
        assert!(!value.to_string().contains("PRIVATE_INITIAL_NOTES"));
    }

    #[test]
    fn keep_is_an_explicit_review_and_only_the_answer_enters_chat_and_history() {
        let mut fixture = InteractionFixture::new();
        let before = fixture.session.memory.clone();
        push(&mut fixture.view, "user", "给我建议".into());
        let reply = interaction("PUBLIC_ANSWER", "keep", None);
        handle_progress(
            &mut fixture.view,
            AgentEvent::AssistantText(reply.text.clone()),
        );
        assert_eq!(fixture.view.messages.len(), 1);
        let result = complete_answer(
            &mut fixture.session,
            &fixture.target,
            &reply,
            &fixture.cache,
        )
        .unwrap()
        .unwrap();
        publish_answer(&mut fixture.view, result);
        assert_eq!(fixture.session.memory, before);
        assert_eq!(fixture.view.messages.len(), 2);
        assert_eq!(fixture.view.messages[1].text, "PUBLIC_ANSWER");
        assert_eq!(fixture.session.history[0].text, "PUBLIC_ANSWER");
        assert_eq!(fixture.view.memory_reviews_completed, 1);
        assert_eq!(fixture.view.memory_updates, 0);
        assert!(!serde_json::to_string(&fixture.view)
            .unwrap()
            .contains("PRIVATE_INITIAL_NOTES"));
    }

    #[test]
    fn update_is_private_and_committed_only_after_complete_valid_final_output() {
        let mut fixture = InteractionFixture::new();
        let notes = fixture.updated_notes();
        let reply = interaction("PUBLIC_ANSWER", "update", Some(&notes));
        let result = complete_answer(
            &mut fixture.session,
            &fixture.target,
            &reply,
            &fixture.cache,
        )
        .unwrap()
        .unwrap();
        publish_answer(&mut fixture.view, result);
        assert_eq!(
            fixture
                .cache
                .load(&fixture.session.deck)
                .unwrap()
                .unwrap()
                .markdown,
            notes
        );
        assert_eq!(fixture.session.memory.as_deref(), Some(notes.as_str()));
        assert_eq!(fixture.view.memory_updates, 1);
        assert_eq!(fixture.view.messages[0].text, "PUBLIC_ANSWER");
        assert!(!serde_json::to_string(&fixture.view)
            .unwrap()
            .contains("PRIVATE_UPDATED_NOTES"));
        assert!(!fixture
            .session
            .history
            .iter()
            .any(|message| message.text.contains("PRIVATE_")));
    }

    #[test]
    fn missing_ambiguous_partial_or_wrapped_memory_decisions_have_no_fallback() {
        for text in [
            "plain answer", "{\"answer_markdown\":\"public\"}",
            "{\"answer_markdown\":\"public\",\"memory\":{\"decision\":\"maybe\",\"notes_markdown\":null}}",
            "{\"answer_markdown\":\"public\",\"memory\":{\"decision\":\"keep\",\"notes_markdown\":\"private\"}}",
            "{\"answer_markdown\":\"public\",\"memory\":{\"decision\":\"keep\",\"notes_markdown\":null},\"extra\":true}",
            "```json\n{\"answer_markdown\":\"public\",\"memory\":{\"decision\":\"keep\",\"notes_markdown\":null}}\n```",
        ] {
            assert!(validate_interaction(text).is_err());
        }
        assert!(validate_interaction(&interaction("", "keep", None).text).is_err());
    }

    #[test]
    fn decoded_json_controls_are_removed_from_answer_and_private_notes() {
        let reply = interaction(
            "\u{1b}[31m中文\u{1b}[0m\n\t下一行\u{202e}",
            "update",
            Some("记忆\u{2066}\n\t偏好\u{0}"),
        );
        assert!(reply.text.contains("\\u001b"));
        let accepted = validate_interaction(&reply.text).unwrap();
        assert_eq!(accepted.answer, "中文\n\t下一行");
        assert_eq!(accepted.update.as_deref(), Some("记忆\n\t偏好"));
    }

    #[test]
    fn stale_session_or_deck_response_cannot_publish_or_write_memory() {
        let mut fixture = InteractionFixture::new();
        let before = fixture.session.memory.clone();
        let reply = interaction("OUTDATED_ANSWER", "update", Some(&fixture.updated_notes()));
        let mut stale = fixture.target.clone();
        stale.epoch -= 1;
        assert!(
            complete_answer(&mut fixture.session, &stale, &reply, &fixture.cache)
                .unwrap()
                .is_none()
        );
        stale = fixture.target.clone();
        stale.cache_key = "another-deck".into();
        assert!(
            complete_answer(&mut fixture.session, &stale, &reply, &fixture.cache)
                .unwrap()
                .is_none()
        );
        assert_eq!(fixture.session.memory, before);
        assert!(fixture.session.history.is_empty());
        assert!(fixture.view.messages.is_empty());
    }

    #[test]
    fn a_newer_disk_memory_wins_over_an_older_answer_update() {
        let mut fixture = InteractionFixture::new();
        let proposal = fixture.updated_notes();
        let newer = format!(
            "{}\nNEWER_COMPLETED_REVISION",
            fixture.session.memory.as_ref().unwrap()
        );
        fixture
            .cache
            .save(&fixture.session.deck, &newer, "fixture-model")
            .unwrap();
        let reply = interaction("PUBLIC_ANSWER", "update", Some(&proposal));
        let outcome = complete_answer(
            &mut fixture.session,
            &fixture.target,
            &reply,
            &fixture.cache,
        )
        .unwrap()
        .unwrap();
        assert!(!outcome.memory_updated);
        publish_answer(&mut fixture.view, outcome);
        assert_eq!(
            fixture
                .cache
                .load(&fixture.session.deck)
                .unwrap()
                .unwrap()
                .markdown,
            newer
        );
        assert_eq!(fixture.session.memory.as_deref(), Some(newer.as_str()));
        assert_eq!(fixture.view.messages[0].text, "PUBLIC_ANSWER");
    }

    #[test]
    fn an_addendum_cannot_destroy_the_full_memory_but_the_answer_is_shown() {
        let mut fixture = InteractionFixture::new();
        let before = fixture.session.memory.clone();
        for short in ["新增一点偏好".into(), "较短摘要".repeat(45)] {
            let reply = interaction("PUBLIC_ANSWER", "update", Some(&short));
            let outcome = complete_answer(
                &mut fixture.session,
                &fixture.target,
                &reply,
                &fixture.cache,
            )
            .unwrap()
            .unwrap();
            assert!(!outcome.memory_updated);
            publish_answer(&mut fixture.view, outcome);
        }
        assert_eq!(fixture.session.memory, before);
        assert_eq!(
            fixture
                .cache
                .load(&fixture.session.deck)
                .unwrap()
                .unwrap()
                .markdown,
            before.unwrap()
        );
        assert!(fixture
            .view
            .messages
            .iter()
            .all(|message| message.text == "PUBLIC_ANSWER"));
        assert_eq!(fixture.view.memory_reviews_completed, 2);
        assert_eq!(fixture.view.stage, Stage::Ready);
    }

    #[test]
    fn cache_write_failure_retains_old_memory_and_still_publishes_the_answer() {
        let mut fixture = InteractionFixture::new();
        let old = fixture.cache.load(&fixture.session.deck).unwrap().unwrap();
        let lock_path = old.markdown_path.parent().unwrap().join(".write.lock");
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.create(true).truncate(false).share_mode(0);
        }
        #[cfg(not(windows))]
        options.create_new(true);
        let lock = options.open(&lock_path).unwrap();
        let reply = interaction("PUBLIC_ANSWER", "update", Some(&fixture.updated_notes()));
        let outcome = complete_answer(
            &mut fixture.session,
            &fixture.target,
            &reply,
            &fixture.cache,
        )
        .unwrap()
        .unwrap();
        assert!(!outcome.memory_updated);
        publish_answer(&mut fixture.view, outcome);
        assert_eq!(fixture.view.messages[0].text, "PUBLIC_ANSWER");
        assert!(fixture.view.status.contains("保存失败"));
        assert_eq!(fixture.view.stage, Stage::Ready);
        assert_eq!(
            fixture.session.memory.as_deref(),
            Some(old.markdown.as_str())
        );
        assert_eq!(
            fixture
                .cache
                .load(&fixture.session.deck)
                .unwrap()
                .unwrap()
                .markdown,
            old.markdown
        );
        drop(lock);
        #[cfg(not(windows))]
        std::fs::remove_file(lock_path).unwrap();
    }

    #[test]
    fn discarded_result_after_presence_failure_never_leaves_the_ui_busy() {
        let mut fixture = InteractionFixture::new();
        let before = fixture.session.memory.clone();
        fixture.view.stage = Stage::Answering;
        discard_answer(&mut fixture.view, true);
        assert_eq!(fixture.view.stage, Stage::Error);
        assert!(fixture.view.has_memory);
        assert!(fixture.view.messages.is_empty());
        assert_eq!(fixture.session.memory, before);
        assert_eq!(
            fixture
                .cache
                .load(&fixture.session.deck)
                .unwrap()
                .unwrap()
                .markdown,
            before.unwrap()
        );
        fixture.view.stage = Stage::Answering;
        discard_answer(&mut fixture.view, false);
        assert_eq!(fixture.view.stage, Stage::Waiting);
        assert!(!fixture.view.has_memory);
        assert!(!fixture.view.active);
    }

    fn preference_options(root: PathBuf) -> ControllerOptions {
        ControllerOptions {
            journal: None,
            provider: Arc::new(provider::testing::FakeProvider::default()),
            root,
            model: Some("model-a".into()),
            reasoning_effort: Some("high".into()),
            fast_mode: false,
            learning_timeout_seconds: 600,
            answer_timeout_seconds: 180,
            models: vec![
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
            ],
        }
    }

    #[test]
    fn configured_preferences_are_saved_and_apply_only_to_future_job_snapshots() {
        let mut fixture = InteractionFixture::new();
        let mut options = preference_options(fixture.root.clone());
        fixture.view.agent_preferences = option_preferences(&options);
        fixture.view.stage = Stage::Answering;
        fixture.view.requests_started = 7;
        fixture.view.cache_hit = true;
        push(&mut fixture.view, "user", "仍在等待当前回答".into());
        let old_memory = fixture.session.memory.clone();
        let running_request = job_options(&options, 180);
        std::fs::write(fixture.root.join("coach-settings.json"), r#"{"learning_timeout_seconds":700,"answer_timeout_seconds":160,"future":{"keep":true}}"#).unwrap();
        configure_agent(
            &mut options,
            &mut fixture.view,
            AgentPreferences {
                model: Some("model-b".into()),
                reasoning_effort: Some("high".into()),
                fast_mode: true,
            },
        );
        assert_eq!(fixture.view.settings_revision, 1);
        assert!(fixture.view.settings_error.is_none());
        let next_request = job_options(&options, 180);
        assert_eq!(running_request.model.as_deref(), Some("model-a"));
        assert_eq!(running_request.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(next_request.model.as_deref(), Some("model-b"));
        assert_eq!(next_request.reasoning_effort.as_deref(), Some("medium"));
        assert!(!next_request.fast_mode);
        assert_eq!(fixture.view.stage, Stage::Answering);
        assert_eq!(fixture.view.requests_started, 7);
        assert_eq!(fixture.view.learning_started, 0);
        assert!(fixture.view.cache_hit);
        assert_eq!(fixture.view.messages.len(), 1);
        assert_eq!(fixture.session.memory, old_memory);
        let saved = preferences::load(fixture.root.join("coach-settings.json")).unwrap();
        assert_eq!(saved.agent, fixture.view.agent_preferences);
        assert_eq!(saved.learning_timeout_seconds, 700);
        assert_eq!(saved.answer_timeout_seconds, 160);
        assert_eq!(saved.extra["future"]["keep"], true);
    }

    #[test]
    fn settings_rejection_and_io_failure_acknowledge_without_changing_effective_options() {
        let mut fixture = InteractionFixture::new();
        let mut options = preference_options(fixture.root.clone());
        fixture.view.agent_preferences = option_preferences(&options);
        let original = fixture.view.agent_preferences.clone();
        configure_agent(
            &mut options,
            &mut fixture.view,
            AgentPreferences {
                model: Some("unavailable-model".into()),
                ..AgentPreferences::default()
            },
        );
        assert_eq!(fixture.view.settings_revision, 1);
        assert!(fixture.view.settings_error.is_some());
        assert_eq!(option_preferences(&options), original);
        assert_eq!(fixture.view.agent_preferences, original);
        std::fs::create_dir(fixture.root.join("coach-settings.json")).unwrap();
        configure_agent(
            &mut options,
            &mut fixture.view,
            AgentPreferences {
                model: Some("model-b".into()),
                ..AgentPreferences::default()
            },
        );
        assert_eq!(fixture.view.settings_revision, 2);
        assert!(fixture.view.settings_error.is_some());
        assert_eq!(option_preferences(&options), original);
        assert_eq!(fixture.view.agent_preferences, original);
        assert!(fixture.view.messages.is_empty());
        assert_eq!(fixture.view.requests_started, 0);
    }

    #[test]
    fn answer_prefix_is_temporary_and_never_contains_memory_or_hidden_analysis() {
        let mut fixture = InteractionFixture::new();
        fixture.view.stage = Stage::Answering;
        begin_generation(&mut fixture.view);
        handle_progress(
            &mut fixture.view,
            AgentEvent::AssistantText(
                r#"{"answer_markdown":"<analysis>SECRET_REASON</analysis>公开前缀"#.into(),
            ),
        );
        let generation = fixture.view.generation.as_ref().unwrap();
        assert_eq!(generation.answer_prefix, "公开前缀");
        assert_eq!(generation.phase, GenerationPhase::Writing);
        assert!(generation.first_text_at_unix_ms.is_some());
        assert_eq!(generation.text_updates, 1);
        handle_progress(&mut fixture.view, AgentEvent::AssistantText(r#"{"answer_markdown":"公开前缀完成","memory":{"decision":"update","notes_markdown":"PRIVATE_UPDATE"}}"#.into()));
        assert_eq!(
            fixture.view.generation.as_ref().unwrap().answer_prefix,
            "公开前缀完成"
        );
        assert!(fixture.view.messages.is_empty());
        assert!(fixture.session.history.is_empty());
        assert!(!serde_json::to_string(&fixture.view)
            .unwrap()
            .contains("SECRET_REASON"));
        assert!(!serde_json::to_string(&fixture.view)
            .unwrap()
            .contains("PRIVATE_UPDATE"));
        assert!(fixture
            .cache
            .load(&fixture.session.deck)
            .unwrap()
            .unwrap()
            .markdown
            .contains("PRIVATE_INITIAL_NOTES"));
        let accepted = validate_interaction(
            &interaction("<analysis>SECRET_REASON</analysis>正式回答", "keep", None).text,
        )
        .unwrap();
        assert_eq!(accepted.answer, "正式回答");
    }

    #[test]
    fn learning_never_streams_text_and_stopped_or_failed_timers_are_terminal() {
        let mut fixture = InteractionFixture::new();
        fixture.view.stage = Stage::Learning;
        begin_generation(&mut fixture.view);
        handle_progress(
            &mut fixture.view,
            AgentEvent::AssistantText(r#"{"answer_markdown":"PRIVATE_LEARN","memory":{}}"#.into()),
        );
        handle_progress(
            &mut fixture.view,
            AgentEvent::PublicText("PRIVATE_LEARN".into()),
        );
        assert!(fixture
            .view
            .generation
            .as_ref()
            .unwrap()
            .answer_prefix
            .is_empty());
        fixture.view.stage = Stage::Answering;
        handle_progress(
            &mut fixture.view,
            AgentEvent::PublicText("公开未完成片段".into()),
        );
        cancelled_generation(&mut fixture.view, true);
        let stopped = fixture.view.generation.clone().unwrap();
        assert_eq!(stopped.phase, GenerationPhase::Stopped);
        assert_eq!(fixture.view.stage, Stage::Ready);
        assert!(stopped.ended_at_unix_ms.is_some());
        handle_progress(&mut fixture.view, AgentEvent::PublicText("迟到文本".into()));
        end_generation(&mut fixture.view, GenerationPhase::Failed);
        assert_eq!(
            fixture.view.generation.as_ref().unwrap().ended_at_unix_ms,
            stopped.ended_at_unix_ms
        );
        assert_eq!(
            fixture.view.generation.as_ref().unwrap().answer_prefix,
            stopped.answer_prefix
        );
        assert!(fixture.view.messages.is_empty());
        assert!(fixture.session.history.is_empty());
        begin_generation(&mut fixture.view);
        end_generation(&mut fixture.view, GenerationPhase::Failed);
        assert_eq!(
            fixture.view.generation.as_ref().unwrap().phase,
            GenerationPhase::Failed
        );
        assert!(fixture
            .view
            .generation
            .as_ref()
            .unwrap()
            .answer_prefix
            .is_empty());
    }

    #[test]
    fn cancellation_invalidates_all_late_updates_and_preserves_committed_memory() {
        let fixture = InteractionFixture::new();
        let before = fixture
            .cache
            .load(&fixture.session.deck)
            .unwrap()
            .unwrap()
            .markdown;
        let flag = Arc::new(AtomicBool::new(false));
        let mut job = Some(Job {
            journal: None,
            id: 77,
            kind: JobKind::Answer(fixture.target.clone()),
            cancel: flag.clone(),
            thread: std::thread::spawn(|| {}),
            started_at_unix_ms: crate::timestamp_ms(),
        });
        assert!(accepts_update(&job, 77));
        cancel_job(&mut job);
        assert!(flag.load(Ordering::Acquire));
        assert!(!accepts_update(&job, 77));
        assert!(job.is_none());
        assert_eq!(
            fixture
                .cache
                .load(&fixture.session.deck)
                .unwrap()
                .unwrap()
                .markdown,
            before
        );
    }

    #[test]
    fn runtime_prompts_use_current_disk_words_and_reprepare_only_learning_changes() {
        let mut fixture = InteractionFixture::new();
        let directory = fixture.root.join("prompts");
        std::fs::create_dir(&directory).unwrap();
        for (name, value) in [
            ("chat-system.md", "用户删减后的系统词"),
            ("guide.md", "原指导词"),
            ("learn-deck.md", "学习要求"),
            ("interaction.md", "交互协议"),
            ("quick-answer.md", "快速回答要求"),
            ("continue.md", "继续要求"),
        ] {
            std::fs::write(directory.join(name), value).unwrap();
        }
        let first = PromptSet::load(&fixture.root).unwrap();
        fixture.session.deck = fixture.session.deck.with_prompts(&first).unwrap();
        fixture
            .cache
            .save(
                &fixture.session.deck,
                fixture.session.memory.as_ref().unwrap(),
                "fixture-model",
            )
            .unwrap();
        let original_key = fixture.session.deck.cache_key.clone();
        std::fs::write(directory.join("guide.md"), "新指导词立即生效").unwrap();
        std::fs::write(directory.join("interaction.md"), "新交互协议立即生效").unwrap();
        let answer_only = PromptSet::load(&fixture.root).unwrap();
        assert!(matches!(
            refresh_prompt_memory(&mut fixture.session, &answer_only, &fixture.cache).unwrap(),
            PromptMemory::Unchanged
        ));
        let prompt = advice_prompt_with_prompts(
            &fixture.session.deck,
            "缓存",
            &serde_json::json!({}),
            &[],
            "问题",
            true,
            &answer_only,
        );
        assert!(prompt.contains("新指导词立即生效"));
        assert!(prompt.contains("新交互协议立即生效"));
        assert!(!prompt.contains("不要使用本机命令"));
        assert!(
            !learning_prompt_with_prompts(&fixture.session.deck, &answer_only)
                .contains("不要使用文件")
        );
        assert_eq!(fixture.session.deck.cache_key, original_key);
        std::fs::write(directory.join("chat-system.md"), "再次修改系统词").unwrap();
        let changed = PromptSet::load(&fixture.root).unwrap();
        assert!(matches!(
            refresh_prompt_memory(&mut fixture.session, &changed, &fixture.cache).unwrap(),
            PromptMemory::Learn
        ));
        assert!(fixture.session.memory.is_none());
        assert_ne!(fixture.session.deck.cache_key, original_key);
        std::fs::write(directory.join("guide.md"), "").unwrap();
        assert!(PromptSet::load(&fixture.root).is_err());
    }

    #[test]
    fn queued_interaction_is_shown_once_and_final_publication_clears_the_prefix() {
        let mut fixture = InteractionFixture::new();
        record_user_request(&mut fixture.view, "排队的问题", AdviceMode::Ask, false);
        learning_started(&mut fixture.view);
        record_user_request(&mut fixture.view, "排队的问题", AdviceMode::Ask, true);
        assert_eq!(fixture.view.messages.len(), 1);
        fixture.view.stage = Stage::Answering;
        begin_generation(&mut fixture.view);
        handle_progress(&mut fixture.view, AgentEvent::PublicText("公开片段".into()));
        let reply = interaction("完整正式回答", "keep", None);
        let answer = complete_answer(
            &mut fixture.session,
            &fixture.target,
            &reply,
            &fixture.cache,
        )
        .unwrap()
        .unwrap();
        publish_answer(&mut fixture.view, answer);
        assert!(fixture.view.generation.is_none());
        assert_eq!(fixture.view.messages.len(), 2);
        assert_eq!(fixture.view.messages[1].text, "完整正式回答");
        assert_eq!(fixture.session.history.len(), 1);
    }
}
