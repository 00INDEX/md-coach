//! Provider-neutral boundary between duel orchestration and model transports.
//!
//! Providers own credentials, wire protocols, tool execution and conversation
//! storage. Neither the UI nor the controller handles those implementation details.

use serde::{Deserialize, Serialize};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ModelOption {
    pub id: String,
    pub label: String,
    pub reasoning_efforts: Vec<String>,
    pub default_reasoning_effort: Option<String>,
    pub supports_fast: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct ProviderCapabilities {
    /// Actual retrieval support, native or implemented by the adapter's tool loop.
    pub web_search: bool,
    /// The provider keeps each duel's earlier turns (a resumable thread) and
    /// runs the recovery and notebook tools. Without it every request carries
    /// the full state, deck and recent dialogue, and notes are never edited.
    pub conversation_memory: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConversationScope {
    /// Private research: must not enter the duel's conversational history.
    Research,
    /// One fresh conversation per duel, retained across all of its requests.
    Duel,
    /// One self-contained fast judgement: no history, streamed like a duel
    /// answer and returned in the same interaction envelope.
    Judge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchPolicy {
    /// Time-critical turns: the model answers from the supplied material only.
    Disabled,
    Optional,
    Required,
}

#[derive(Clone, Debug)]
pub struct RunOptions {
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub fast_mode: bool,
    pub timeout_seconds: u64,
    pub web_search: SearchPolicy,
    pub notebook: Option<Arc<super::notebook::Notebook>>,
    pub state_snapshot: Option<super::state_context::StateSnapshot>,
}

pub struct AgentRequest<'a> {
    /// Instructions and full or incremental filtered state. A continuing session
    /// appends this turn to its own history; it must not replace earlier turns.
    pub prompt: &'a str,
    pub options: &'a RunOptions,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentEvent {
    /// Safe user-facing progress, never raw transport or credential diagnostics.
    Status(String),
    /// Cumulative assistant output, not a token delta. The controller extracts
    /// the public answer from the JSON envelope before displaying it.
    AssistantText(String),
    /// Cumulative public answer only; no private notes or model reasoning.
    PublicText(String),
    /// Bounded observable activity, never model reasoning or notebook contents.
    Activity(AgentActivity),
    /// Model output for the duel journal only, never shown or sent on:
    /// commentary between tool calls, or a partial answer the client
    /// discarded before retrying. Never model reasoning.
    Transcript(Transcript),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transcript {
    pub id: String,
    pub phase: TranscriptPhase,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranscriptPhase {
    Commentary,
    Discarded,
}

impl TranscriptPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Commentary => "commentary",
            Self::Discarded => "discarded",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentActivity {
    WebTool {
        id: String,
        fingerprint: String,
        action: String,
        event: String,
        targets: Vec<String>,
    },
    OutputProgress {
        id: String,
        bytes: usize,
        completed: bool,
    },
    Transport {
        phase: String,
        elapsed_seconds: u64,
        quiet_seconds: u64,
        output_bytes: usize,
        timed_out: bool,
    },
    /// The client reported an error it will retry: the request starts over
    /// and partial output is dropped. `reason` is redacted and bounded.
    Retry {
        category: Option<String>,
        reason: String,
        discarded_bytes: usize,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentReply {
    pub text: String,
    pub model_label: String,
    /// Evidence of a successful retrieval this request, not the model's claim
    /// that it searched and not proof that its answer is factually correct.
    pub web_search_completed: bool,
}

/// Only sanitized messages cross this boundary. Do not retain raw responses,
/// authorization headers, request bodies or credentials in errors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentError {
    kind: AgentErrorKind,
    message: &'static str,
    detail: Option<String>,
}

/// What went wrong, so callers choose messages and handling by category
/// instead of by the wording of a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentErrorKind {
    Cancelled,
    Timeout,
    /// The request itself was invalid (empty prompt, bad timeout, no model).
    Input,
    Auth,
    /// The local client (Codex CLI) is missing or an unsupported version.
    Setup,
    /// The isolation required before sending a request was not confirmed.
    Isolation,
    /// A credential was found on disk after a run; the result was discarded.
    CredentialLeak,
    Model,
    RateLimit,
    Network,
    /// The service answered with an error or broke off.
    Service,
    /// The service's output was too large, empty or malformed.
    Output,
    Other,
}

impl AgentErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::Timeout => "timeout",
            Self::Input => "input",
            Self::Auth => "auth",
            Self::Setup => "setup",
            Self::Isolation => "isolation",
            Self::CredentialLeak => "credential_leak",
            Self::Model => "model",
            Self::RateLimit => "rate_limit",
            Self::Network => "network",
            Self::Service => "service",
            Self::Output => "output",
            Self::Other => "other",
        }
    }
}

/// Longest diagnostic detail kept with an error.
const MAX_ERROR_DETAIL: usize = 2048;

impl AgentError {
    /// `message` is shown to the player and must not contain secrets.
    pub const fn new(kind: AgentErrorKind, message: &'static str) -> Self {
        Self {
            kind,
            message,
            detail: None,
        }
    }

    /// Attach the underlying cause for the duel journal. It is never shown in
    /// the window; callers pass text that has already had credentials removed.
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        let mut detail: String = detail.into();
        if detail.len() > MAX_ERROR_DETAIL {
            let mut end = MAX_ERROR_DETAIL;
            while !detail.is_char_boundary(end) {
                end -= 1;
            }
            detail.truncate(end);
            detail.push('…');
        }
        self.detail = Some(detail);
        self
    }

    pub fn kind(&self) -> AgentErrorKind {
        self.kind
    }

    pub fn detail(&self) -> Option<&str> {
        self.detail.as_deref()
    }
}

impl std::fmt::Display for AgentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message)
    }
}
impl std::error::Error for AgentError {}

pub trait AgentProvider: Send + Sync {
    fn available_models(&self) -> Result<Vec<ModelOption>, AgentError>;
    fn capabilities(&self) -> ProviderCapabilities;
    /// Construction is local/lazy: do not start a network request here.
    fn new_conversation(&self, scope: ConversationScope) -> Arc<dyn AgentConversation>;
}

pub trait AgentConversation: Send + Sync {
    /// Run on a worker. Honor cancellation during connection, streaming and tool
    /// calls, and bound the entire request by timeout_seconds. Return Ok only
    /// after a confirmed completion. The adapter owns native thread IDs or full
    /// message replay (including prior state snapshots) for stateless APIs.
    /// Release private resources when the last session owner is dropped.
    fn send(
        &self,
        request: AgentRequest<'_>,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<AgentReply, AgentError>;
}

pub fn validate_request(
    request: &AgentRequest<'_>,
    capabilities: ProviderCapabilities,
    cancel: &AtomicBool,
) -> Result<(), AgentError> {
    if cancel.load(Ordering::Acquire) {
        return Err(AgentError::new(AgentErrorKind::Cancelled, "已取消分析。"));
    }
    if request.prompt.trim().is_empty() || request.prompt.len() > 256 * 1024 {
        return Err(AgentError::new(
            AgentErrorKind::Input,
            "分析输入为空或超过大小限制。",
        ));
    }
    if !(1..=1800).contains(&request.options.timeout_seconds) {
        return Err(AgentError::new(
            AgentErrorKind::Input,
            "分析超时必须在 1 到 1800 秒之间。",
        ));
    }
    if request.options.web_search == SearchPolicy::Required && !capabilities.web_search {
        return Err(AgentError::new(
            AgentErrorKind::Input,
            "当前模型服务未提供联网检索，无法完成首次卡组学习。",
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::sync::{atomic::AtomicU64, Mutex};

    pub struct Call {
        pub session: u64,
        pub turn: usize,
        pub scope: ConversationScope,
        pub prompt: String,
        pub options: RunOptions,
    }

    pub struct FakeProvider {
        pub calls: Arc<Mutex<Vec<Call>>>,
        pub web_search: bool,
        pub conversation_memory: bool,
        /// Replies returned in order; once empty, a fixed public answer.
        pub replies: Arc<Mutex<std::collections::VecDeque<String>>>,
        sequence: AtomicU64,
    }

    impl FakeProvider {
        pub fn with_replies<I: IntoIterator<Item = S>, S: Into<String>>(replies: I) -> Self {
            let provider = Self::default();
            provider
                .replies
                .lock()
                .unwrap()
                .extend(replies.into_iter().map(Into::into));
            provider
        }
    }

    impl Default for FakeProvider {
        fn default() -> Self {
            Self {
                calls: Arc::default(),
                web_search: true,
                conversation_memory: true,
                replies: Arc::default(),
                sequence: AtomicU64::new(0),
            }
        }
    }

    impl AgentProvider for FakeProvider {
        fn available_models(&self) -> Result<Vec<ModelOption>, AgentError> {
            Ok(vec![ModelOption {
                id: "fake".into(),
                label: "Fake".into(),
                reasoning_efforts: vec![],
                default_reasoning_effort: None,
                supports_fast: false,
            }])
        }
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                web_search: self.web_search,
                conversation_memory: self.conversation_memory,
            }
        }
        fn new_conversation(&self, scope: ConversationScope) -> Arc<dyn AgentConversation> {
            Arc::new(FakeConversation {
                calls: self.calls.clone(),
                replies: self.replies.clone(),
                scope,
                session: self.sequence.fetch_add(1, Ordering::Relaxed),
                history: Mutex::default(),
            })
        }
    }

    struct FakeConversation {
        calls: Arc<Mutex<Vec<Call>>>,
        replies: Arc<Mutex<std::collections::VecDeque<String>>>,
        session: u64,
        scope: ConversationScope,
        history: Mutex<Vec<String>>,
    }

    impl AgentConversation for FakeConversation {
        fn send(
            &self,
            request: AgentRequest<'_>,
            cancel: &AtomicBool,
            on_event: &mut dyn FnMut(AgentEvent),
        ) -> Result<AgentReply, AgentError> {
            if cancel.load(Ordering::Acquire) {
                return Err(AgentError::new(AgentErrorKind::Cancelled, "已取消分析。"));
            }
            let mut history = self.history.lock().unwrap();
            history.push(request.prompt.to_owned());
            self.calls.lock().unwrap().push(Call {
                session: self.session,
                turn: history.len(),
                scope: self.scope,
                prompt: request.prompt.to_owned(),
                options: request.options.clone(),
            });
            on_event(AgentEvent::Status("正在处理…".into()));
            on_event(AgentEvent::PublicText("公开回答".into()));
            let scripted = self.replies.lock().unwrap().pop_front();
            Ok(AgentReply {
                text: scripted.unwrap_or_else(|| {
                    "{\"answer_markdown\":\"公开回答\",\"memory\":{\"decision\":\"keep\"}}".into()
                }),
                model_label: "fake".into(),
                web_search_completed: false,
            })
        }
    }
}
