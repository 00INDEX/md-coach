//! Codex implementation of the application provider boundary.

use super::{CodexOptions, Conversation, CustomProvider};
use crate::coach::provider::{
    validate_request, AgentConversation, AgentError, AgentErrorKind, AgentEvent, AgentProvider,
    AgentReply, AgentRequest, ConversationScope, ModelOption, ProviderCapabilities, SearchPolicy,
};
use std::{
    path::PathBuf,
    sync::{atomic::AtomicBool, Arc},
};

pub struct CodexProvider {
    executable: PathBuf,
    custom_provider: Option<Arc<CustomProvider>>,
}

impl CodexProvider {
    pub fn new(executable: PathBuf) -> Self {
        Self {
            executable,
            custom_provider: None,
        }
    }

    /// Reach the models through a custom service instead of the ChatGPT login.
    pub fn with_custom_provider(mut self, provider: Option<CustomProvider>) -> Self {
        self.custom_provider = provider.map(Arc::new);
        self
    }
}

const CAPABILITIES: ProviderCapabilities = ProviderCapabilities {
    web_search: true,
    conversation_memory: true,
};

impl AgentProvider for CodexProvider {
    fn available_models(&self) -> Result<Vec<ModelOption>, AgentError> {
        super::available_models(&self.executable).map_err(map_error)
    }

    fn capabilities(&self) -> ProviderCapabilities {
        CAPABILITIES
    }

    fn new_conversation(&self, scope: ConversationScope) -> Arc<dyn AgentConversation> {
        Arc::new(CodexConversation {
            executable: self.executable.clone(),
            conversation: (scope == ConversationScope::Duel).then(Conversation::default),
            custom_provider: self.custom_provider.clone(),
        })
    }
}

struct CodexConversation {
    executable: PathBuf,
    conversation: Option<Conversation>,
    custom_provider: Option<Arc<CustomProvider>>,
}

impl AgentConversation for CodexConversation {
    fn send(
        &self,
        request: AgentRequest<'_>,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<AgentReply, AgentError> {
        validate_request(&request, CAPABILITIES, cancel)?;
        let config = CodexOptions {
            executable: self.executable.clone(),
            model: request.options.model.clone(),
            reasoning_effort: request.options.reasoning_effort.clone(),
            fast_mode: request.options.fast_mode,
            timeout_seconds: request.options.timeout_seconds,
            web_search: request.options.web_search != SearchPolicy::Disabled,
            notebook: request.options.notebook.clone(),
            state_snapshot: request.options.state_snapshot.clone(),
            custom_provider: self.custom_provider.clone(),
        };
        let directory = std::env::temp_dir();
        match &self.conversation {
            Some(conversation) => super::run_in_conversation(
                request.prompt,
                &directory,
                &config,
                cancel,
                conversation,
                on_event,
            ),
            None => super::run(request.prompt, &directory, &config, cancel, on_event),
        }
        .map_err(map_error)
    }
}

fn map_error(error: String) -> AgentError {
    let (kind, message) = classify(&error);
    // Codex errors are produced by this crate and have credentials removed
    // (see safe_protocol_error); the full text goes to the duel journal.
    AgentError::new(kind, message).with_detail(error)
}

/// Category and player-facing message of a Codex error. Rules are ordered:
/// specific causes first, then words that also appear in incidental context
/// (an isolated process being stopped after a timeout, for example).
fn classify(error: &str) -> (AgentErrorKind, &'static str) {
    use AgentErrorKind as Kind;
    let lower = error.to_lowercase();
    let has = |needle: &str| error.contains(needle) || lower.contains(needle);
    if has("超时") || has("timed out") || has("timeout") {
        (Kind::Timeout, "分析超时，请重试")
    } else if has("已取消") {
        (Kind::Cancelled, "已取消分析。")
    } else if has("凭据落盘") {
        (
            Kind::CredentialLeak,
            "检测到登录凭据被写入磁盘，已丢弃本次结果并清理",
        )
    } else if has("版本") {
        (Kind::Setup, "Codex 版本暂不兼容，请检查安装")
    } else if has("可执行文件") {
        (Kind::Setup, "找不到 Codex，请检查安装或可执行文件配置")
    } else if has("原登录") && has("不匹配") {
        (Kind::Auth, "Codex 原登录不匹配，请重新登录后重试")
    } else if has("凭据") && has("刷新") {
        (Kind::Auth, "Codex 登录凭据需刷新，请重新登录后重试")
    } else if has("usagelimitexceeded") || has("ratelimitexceeded") || has("429") {
        (Kind::RateLimit, "模型服务额度不足或限流，请稍后重试")
    } else if has("modelnotfound") {
        (Kind::Model, "所选模型在当前服务上不可用，请更换模型")
    } else if has("contextwindowexceeded") {
        (Kind::Input, "输入超过模型上下文长度，请缩短对话后重试")
    } else if has("unauthorized") || has(" 401") || has(" 403") || has("authentication") {
        (Kind::Auth, "模型服务拒绝了认证，请检查登录或渠道密钥")
    } else if has("serveroverloaded") || has("internalservererror") {
        (Kind::Service, "模型服务繁忙或出错，请稍后重试")
    } else if has("httpconnectionfailed") {
        (Kind::Network, "无法连接模型服务，请检查网络或渠道地址")
    } else if has("隔离") {
        (Kind::Isolation, "Codex 隔离未建立，已停止请求，请检查安装")
    } else if has("登录") || has("认证") {
        (Kind::Auth, "Codex 登录暂不可用，请重新登录后重试")
    } else if has("模型") || has("推理") {
        (Kind::Model, "模型设置暂不可用，请检查设置后重试")
    } else if has("连接") {
        (Kind::Network, "无法连接 Codex，请检查登录与网络")
    } else {
        (Kind::Other, "分析未完成，请重试")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coach::provider::RunOptions;

    #[test]
    fn timeout_cleanup_and_version_messages_are_not_reported_as_isolation_failures() {
        for error in [
            "分析超时，本次隔离会话已停止。",
            "Codex 分析超时，已终止本次隔离进程。",
            "request timed out; isolated process terminated",
        ] {
            assert_eq!(
                classify(error),
                (AgentErrorKind::Timeout, "分析超时，请重试")
            );
        }
        assert_eq!(
            classify("当前 Codex CLI 版本尚未验证隔离配置").0,
            AgentErrorKind::Setup
        );
    }

    #[test]
    fn specific_causes_win_over_incidental_words_and_keep_their_detail() {
        use AgentErrorKind as Kind;
        for (error, kind) in [
            // Mentions isolation, but the cause is a leaked credential.
            (
                "检测到非预期凭据落盘（访问令牌：x.log），已拒绝结果并清理隔离目录。",
                Kind::CredentialLeak,
            ),
            (
                "Codex turn 返回错误（modelNotFound），未保存部分结果。",
                Kind::Model,
            ),
            (
                "Codex turn 返回错误（usageLimitExceeded），未保存部分结果。",
                Kind::RateLimit,
            ),
            (
                "Codex turn 返回错误（httpConnectionFailed 401），未保存部分结果。",
                Kind::Auth,
            ),
            (
                "Codex turn 返回错误（contextWindowExceeded），未保存部分结果。",
                Kind::Input,
            ),
            (
                "服务端未确认要求的只读隔离配置，未发送模型请求。",
                Kind::Isolation,
            ),
            ("已取消分析。", Kind::Cancelled),
            ("something unexpected", Kind::Other),
        ] {
            assert_eq!(classify(error).0, kind, "{error}");
        }
        let error = map_error("Codex turn 返回错误（modelNotFound），未保存部分结果。".into());
        assert_eq!(error.kind(), Kind::Model);
        assert!(error.detail().unwrap().contains("modelNotFound"));
        assert!(!error.to_string().contains("modelNotFound"));
    }

    #[test]
    fn cancelled_adapter_request_never_opens_the_transport() {
        let provider = CodexProvider::new(PathBuf::from("nonexistent-codex.exe"));
        let options = RunOptions {
            model: None,
            reasoning_effort: None,
            fast_mode: false,
            timeout_seconds: 10,
            web_search: SearchPolicy::Optional,
            notebook: None,
            state_snapshot: None,
        };
        for scope in [ConversationScope::Research, ConversationScope::Duel] {
            let session = provider.new_conversation(scope);
            let result = session.send(
                AgentRequest {
                    prompt: "test",
                    options: &options,
                },
                &AtomicBool::new(true),
                &mut |_| panic!("cancelled request emitted an event"),
            );
            assert_eq!(result.unwrap_err().to_string(), "已取消分析。");
        }
    }

    #[test]
    fn adapter_transport_failure_is_safe_and_actionable() {
        let provider = CodexProvider::new(PathBuf::from("nonexistent-codex.exe"));
        assert!(provider
            .available_models()
            .unwrap_err()
            .to_string()
            .contains("找不到 Codex"));
        let options = RunOptions {
            model: None,
            reasoning_effort: None,
            fast_mode: false,
            timeout_seconds: 10,
            web_search: SearchPolicy::Optional,
            notebook: None,
            state_snapshot: None,
        };
        for scope in [ConversationScope::Research, ConversationScope::Duel] {
            let error = provider
                .new_conversation(scope)
                .send(
                    AgentRequest {
                        prompt: "test",
                        options: &options,
                    },
                    &AtomicBool::new(false),
                    &mut |_| {},
                )
                .unwrap_err();
            assert!(error.to_string().contains("找不到 Codex"));
            assert!(!error.to_string().contains("nonexistent"));
        }
    }

    #[test]
    fn authentication_feedback_is_actionable_without_copying_backend_payloads() {
        assert!(classify("登录凭据需刷新 SECRET_TOKEN")
            .1
            .contains("重新登录"));
        assert!(classify("原登录不匹配 PRIVATE_RPC")
            .1
            .contains("原登录不匹配"));
        assert!(classify("隔离未建立 PRIVATE_RPC").1.contains("隔离未建立"));
        assert!(!classify("unauthorized SECRET_TOKEN")
            .1
            .contains("SECRET_TOKEN"));
        assert_eq!(classify("raw opaque PRIVATE_RPC").1, "分析未完成，请重试");
    }
}
