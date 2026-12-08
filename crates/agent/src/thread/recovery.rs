use std::time::{Duration, Instant};

use agent_settings::AutoRecoverSettings;
use anyhow::{Result, bail};
use futures::{FutureExt, future::Fuse};
use gpui::{AsyncApp, Task};
use language_model::{
    LanguageModel, LanguageModelCompletionError, LanguageModelRequest, LanguageModelRequestMessage,
    ProviderErrorCategory, Role,
};

pub(super) fn idle_timer(timeout: Option<Duration>, cx: &AsyncApp) -> Fuse<Task<()>> {
    timeout.map_or_else(Fuse::terminated, |duration| {
        cx.background_executor().timer(duration).fuse()
    })
}

pub(super) fn idle_timeout_error(model: &LanguageModel) -> LanguageModelCompletionError {
    LanguageModelCompletionError::ApiReadResponseError {
        provider: model.provider_id().to_string().into(),
        error: std::io::Error::new(std::io::ErrorKind::TimedOut, "completion stream was idle"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FailureKind {
    MalformedToolCall,
    MalformedReasoningOnly,
    UnknownTool,
    GenerationLimit,
    Stream,
    Provider,
    Context,
    Compaction,
}

pub(super) const MAX_REASONING_RETRIES: u16 = 2;

impl FailureKind {
    pub(super) fn from_provider_error(error: &LanguageModelCompletionError) -> Option<Self> {
        use LanguageModelCompletionError::*;
        match error {
            ProviderRejection {
                status, category, ..
            } if !matches!(
                category,
                ProviderErrorCategory::Authentication
                    | ProviderErrorCategory::Permission
                    | ProviderErrorCategory::EndpointNotFound
                    | ProviderErrorCategory::PromptTooLarge { .. }
                    | ProviderErrorCategory::ContentPolicy
            ) && !status.is_some_and(|status| {
                status.is_client_error() && !matches!(status.as_u16(), 408 | 425 | 429)
            }) && error.is_transient() =>
            {
                Some(Self::Provider)
            }
            HttpSend { .. } => Some(Self::Provider),
            ApiReadResponseError { .. }
            | DeserializeResponse { .. }
            | StreamEndedUnexpectedly { .. } => Some(Self::Stream),
            _ => None,
        }
    }

    pub(super) fn enabled(self, settings: AutoRecoverSettings) -> bool {
        settings.enabled
            && match self {
                Self::MalformedToolCall | Self::MalformedReasoningOnly | Self::UnknownTool => {
                    settings.recover_tool_calls
                }
                Self::GenerationLimit => settings.recover_generation_exhaustion,
                Self::Stream => settings.recover_stream_errors,
                Self::Provider => settings.recover_provider_errors,
                Self::Context | Self::Compaction => true,
            }
    }

    pub(super) fn description(self) -> &'static str {
        match self {
            Self::MalformedToolCall => "Malformed or incomplete tool call",
            Self::MalformedReasoningOnly => {
                "The model returned tool-call markup inside its reasoning"
            }
            Self::UnknownTool => "Tool unavailable in the current agent profile",
            Self::GenerationLimit => "Generation token limit reached",
            Self::Stream => "Model response stream interrupted or invalid",
            Self::Provider => "Temporary model provider failure",
            Self::Context => "Context limit reached",
            Self::Compaction => "Context compaction needs another attempt",
        }
    }

    fn instruction(self) -> &'static str {
        match self {
            Self::MalformedToolCall => {
                "The previous response contained a malformed or incomplete tool invocation. Use the structured tool interface for a new valid call. Do not write tool protocol markup in assistant text."
            }
            Self::MalformedReasoningOnly => {
                "The previous response ended without a usable answer. Use the structured tool interface if a tool is needed. Otherwise, give a normal assistant response. Keep tool protocol markup out of reasoning and assistant text."
            }
            Self::UnknownTool => {
                "The previous response requested a tool that is unavailable. Use an available tool or take another approach."
            }
            Self::GenerationLimit => {
                "The previous response reached its generation token limit. Continue from the interruption. If a tool invocation was incomplete, generate a new complete structured call. Split large writes, edits, or commands into smaller operations."
            }
            Self::Stream | Self::Provider => {
                "The previous response was interrupted by a provider or connection error. Continue from the latest confirmed state."
            }
            Self::Compaction => "A compaction attempt could not finish.",
            Self::Context => {
                "The previous response ran out of context and the conversation was compacted. Continue from the current state described in the summary."
            }
        }
    }
}

#[derive(Default)]
pub(super) struct RecoveryState {
    pub consecutive: u16,
    pub total: u16,
    pub continuation: Option<(FailureKind, u16)>,
    reasoning_retries: u16,
}

impl RecoveryState {
    pub(super) fn begin(
        &mut self,
        kind: FailureKind,
        settings: AutoRecoverSettings,
    ) -> Result<bool> {
        if !kind.enabled(settings) {
            return Ok(false);
        }
        if kind == FailureKind::MalformedReasoningOnly
            && self.reasoning_retries >= MAX_REASONING_RETRIES
        {
            bail!(
                "{}. Automatic recovery stopped after {MAX_REASONING_RETRIES} retries. Completed work is preserved. Use Retry Generation to resume this thread.",
                kind.description(),
            );
        }
        if self.consecutive >= settings.max_consecutive_failures
            || self.total >= settings.max_total_attempts
        {
            bail!(
                "{}. Recovery stopped after {} consecutive attempts and {} total attempts. Completed work is preserved. You can resume this thread.",
                kind.description(),
                self.consecutive,
                self.total,
            );
        }
        self.consecutive += 1;
        self.total += 1;
        if kind == FailureKind::MalformedReasoningOnly {
            self.reasoning_retries += 1;
        }
        Ok(true)
    }

    pub(super) fn progress(&mut self) {
        self.consecutive = 0;
        self.reasoning_retries = 0;
    }

    pub(super) fn attempt(&self, kind: FailureKind) -> u16 {
        if kind == FailureKind::MalformedReasoningOnly {
            self.reasoning_retries
        } else {
            self.consecutive
        }
    }

    pub(super) fn retry_status(
        &self,
        kind: FailureKind,
        settings: AutoRecoverSettings,
        delay: Duration,
    ) -> acp_thread::RetryStatus {
        acp_thread::RetryStatus {
            last_error: kind.description().into(),
            attempt: self.attempt(kind) as usize,
            max_attempts: if kind == FailureKind::MalformedReasoningOnly {
                MAX_REASONING_RETRIES
                    .min(settings.max_consecutive_failures)
                    .min(settings.max_total_attempts)
            } else {
                settings.max_consecutive_failures
            } as usize,
            started_at: Instant::now(),
            duration: delay,
            meta: None,
        }
    }

    pub(super) fn backoff(
        &self,
        error: &LanguageModelCompletionError,
        settings: AutoRecoverSettings,
    ) -> Option<Duration> {
        if let LanguageModelCompletionError::ProviderRejection {
            retry_after: Some(delay),
            ..
        } = error
        {
            // If the server asks us to wait longer than allowed, surface the
            // error instead of sending a request before its retry window opens.
            return (*delay <= settings.max_backoff).then_some(*delay);
        }
        let multiplier = 1u32 << self.consecutive.saturating_sub(1).min(30);
        Some(
            crate::jitter_retry_delay(settings.initial_backoff.saturating_mul(multiplier))
                .min(settings.max_backoff),
        )
    }

    pub(super) fn add_instructions(&self, request: &mut LanguageModelRequest) {
        let Some((kind, attempt)) = self.continuation else {
            return;
        };
        if kind == FailureKind::MalformedReasoningOnly && attempt == 1 {
            return;
        }
        let mut instruction = format!(
            "Agent recovery: {} Continue the original task without restarting it. Preserve completed work and do not replay completed calls. If it is unclear whether an interrupted operation changed files, state, or processes, inspect the current state before repeating it.",
            kind.instruction()
        );
        if attempt >= 2 {
            instruction.push_str(" Take the smallest useful next step. Prefer one small, independent tool call at a time.");
        }
        request.messages.push(LanguageModelRequestMessage {
            role: Role::User,
            content: vec![instruction.into()],
            cache: false,
            reasoning_details: None,
        });
    }
}

pub(super) fn reasoning_contains_tool_markup(text: &str, has_tool: impl Fn(&str) -> bool) -> bool {
    // Reasoning arrives as arbitrary deltas. Inspect the assembled blocks and
    // ignore fenced examples without trying to interpret tool arguments.
    text.split("```").step_by(2).any(|unfenced| {
        let mut sections = unfenced.split("<tool_call>");
        if sections
            .next()
            .is_some_and(|prefix| ends_in_tool_markup(prefix, &has_tool))
        {
            return true;
        }
        sections.any(|invocation| {
            let Some((name, body)) = invocation
                .trim_start()
                .strip_prefix("<function=")
                .and_then(|function| function.split_once('>'))
            else {
                return false;
            };
            let name = name.trim_matches(['"', '\'']);
            if name.is_empty()
                || name.len() > super::MAX_TOOL_NAME_LENGTH
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            {
                return false;
            }
            has_tool(name)
                || body
                    .split_once("</tool_call>")
                    .is_some_and(|(body, _)| body.trim_end().ends_with("</function>"))
        })
    })
}

/// Look for a strong invocation signature at the end of one assistant block.
/// A balanced example, a single XML tag, and a closed Markdown fence are
/// insufficient evidence of an attempted call.
pub(super) fn ends_in_tool_markup(text: &str, has_tool: impl Fn(&str) -> bool) -> bool {
    let tail = text.trim_end();
    if let Some(prefix) = tail.strip_suffix("</tool_call>") {
        let prefix = prefix.trim_end();
        if let Some(parameters) = prefix.strip_suffix("</function>")
            && parameters.trim_end().ends_with("</parameter>")
            && !prefix.contains("<tool_call>")
        {
            return true;
        }
    }

    let Some((_, invocation)) = tail.rsplit_once("<tool_call>") else {
        return false;
    };
    if invocation.contains("</tool_call>") || invocation.trim_end().ends_with("```") {
        return false;
    }
    let Some(function) = invocation.trim_start().strip_prefix("<function=") else {
        return false;
    };
    let Some((name, _)) = function.split_once('>') else {
        return false;
    };
    has_tool(name.trim_matches(['"', '\'']))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasoning_markup_requires_a_recognizable_invocation() {
        let detected = |text| reasoning_contains_tool_markup(text, |name| name == "read_file");
        assert!(detected(
            "Inspect the source.<tool_call><function=read_file>"
        ));
        assert!(detected(
            "<tool_call>\n<function=terminal></function></tool_call>\nContinue reasoning"
        ));
        assert!(!detected("The literal <tool_call> tag is an opening tag."));
        assert!(!detected("<tool_call><function=unknown>"));
        assert!(!detected(
            "Example:\n```xml\n<tool_call><function=read_file></function></tool_call>\n```"
        ));
    }

    #[test]
    fn only_flags_strong_terminal_tool_markup() {
        let detected = |text| ends_in_tool_markup(text, |name| name == "edit_file");
        assert!(detected(
            "bool f() {\nreturn false;\n</parameter>\n</function>\n</tool_call>"
        ));
        assert!(detected(
            "<tool_call>\n<function=edit_file>\n<parameter=path>"
        ));
        assert!(!detected("<tool_call>\n<function=other>\n<parameter=path>"));
        assert!(!detected("Here is a closing tag: </tool_call>"));
        assert!(!detected(
            "```xml\n<tool_call><function><parameter>abc</parameter></function></tool_call>\n```"
        ));
        assert!(!detected(
            "<tool_call>\n<function=edit_file>\n<parameter=path>\n```"
        ));
        assert!(!detected(
            "Here is <tool_call><function><parameter>abc</parameter></function></tool_call>"
        ));
    }

    #[test]
    fn progress_resets_only_the_consecutive_limit() {
        let policy = AutoRecoverSettings {
            max_consecutive_failures: 1,
            max_total_attempts: 2,
            ..Default::default()
        };
        let mut state = RecoveryState::default();
        assert!(state.begin(FailureKind::Context, policy).unwrap());
        assert!(state.begin(FailureKind::Stream, policy).is_err());
        state.progress();
        assert!(state.begin(FailureKind::Provider, policy).unwrap());
        state.progress();
        assert!(state.begin(FailureKind::MalformedToolCall, policy).is_err());
    }
}
