//! Codex implementation of the application provider boundary.

use super::{CodexOptions, Conversation};
use crate::coach::provider::{
    validate_request, AgentConversation, AgentError, AgentEvent, AgentProvider, AgentReply,
    AgentRequest, ConversationScope, ModelOption, ProviderCapabilities,
};
use std::{
    path::PathBuf,
    sync::{atomic::AtomicBool, Arc},
};

pub struct CodexProvider {
    executable: PathBuf,
}

impl CodexProvider {
    pub fn new(executable: PathBuf) -> Self {
        Self { executable }
    }
}

const CAPABILITIES: ProviderCapabilities = ProviderCapabilities { web_search: true };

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
        })
    }
}

struct CodexConversation {
    executable: PathBuf,
    conversation: Option<Conversation>,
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
            web_search: true,
            notebook: request.options.notebook.clone(),
            state_snapshot: request.options.state_snapshot.clone(),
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
    AgentError::new(safe_job_error(&error))
}

fn safe_job_error(error: &str) -> &'static str {
    let lower = error.to_lowercase();
    // Timeout/process cleanup messages can mention isolation even when setup
    // succeeded. Classify the cause before those incidental words.
    if error.contains("超时") || lower.contains("timed out") || lower.contains("timeout") {
        "分析超时，请重试"
    } else if error.contains("版本") {
        "Codex 版本暂不兼容，请检查安装"
    } else if error.contains("原登录") && error.contains("不匹配") {
        "Codex 原登录不匹配，请重新登录后重试"
    } else if error.contains("凭据") && error.contains("刷新") {
        "Codex 登录凭据需刷新，请重新登录后重试"
    } else if error.contains("隔离") {
        "Codex 隔离未建立，已停止请求，请检查安装"
    } else if error.contains("登录")
        || error.contains("认证")
        || lower.contains("unauthorized")
        || lower.contains("authentication")
    {
        "Codex 登录暂不可用，请重新登录后重试"
    } else if error.contains("模型") || error.contains("推理") {
        "模型设置暂不可用，请检查设置后重试"
    } else if error.contains("连接") {
        "无法连接 Codex，请检查登录与网络"
    } else if error.contains("可执行文件") {
        "找不到 Codex，请检查安装或可执行文件配置"
    } else {
        "分析未完成，请重试"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coach::provider::{RunOptions, SearchPolicy};

    #[test]
    fn timeout_cleanup_and_version_messages_are_not_reported_as_isolation_failures() {
        for error in [
            "分析超时，本次隔离会话已停止。",
            "Codex 分析超时，已终止本次隔离进程。",
            "request timed out; isolated process terminated",
        ] {
            assert_eq!(safe_job_error(error), "分析超时，请重试");
        }
        assert_eq!(
            safe_job_error("当前 Codex CLI 版本尚未验证隔离配置"),
            "Codex 版本暂不兼容，请检查安装"
        );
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
        assert!(safe_job_error("登录凭据需刷新 SECRET_TOKEN").contains("重新登录"));
        assert!(safe_job_error("原登录不匹配 PRIVATE_RPC").contains("原登录不匹配"));
        assert!(safe_job_error("隔离未建立 PRIVATE_RPC").contains("隔离未建立"));
        assert!(!safe_job_error("unauthorized SECRET_TOKEN").contains("SECRET_TOKEN"));
        assert_eq!(
            safe_job_error("raw opaque PRIVATE_RPC"),
            "分析未完成，请重试"
        );
    }
}
