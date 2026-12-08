use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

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

const MAX_REASONING_RETRIES: u16 = 2;
const RECENT_TOOL_ROUNDS: usize = 8;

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

pub(super) struct RecoveryState {
    pub consecutive: u16,
    pub total: u64,
    pub continuation: Option<(FailureKind, u16)>,
    pub reasoning_limit: u16,
    reasoning_retries: u16,
    credits: u16,
    max_credits: u16,
    refill_interval: u16,
    progress_since_refill: u16,
    productive_generations: u64,
    successful_recoveries: u64,
    failed_recoveries: u64,
    pending_attempt: bool,
    recent_tool_rounds: VecDeque<(u64, usize)>,
    pub execution: Option<super::PromptId>,
}

impl RecoveryState {
    pub(super) fn new(settings: AutoRecoverSettings) -> Self {
        Self {
            consecutive: 0,
            total: 0,
            continuation: None,
            reasoning_limit: MAX_REASONING_RETRIES,
            reasoning_retries: 0,
            credits: settings.max_recovery_credits,
            max_credits: settings.max_recovery_credits,
            refill_interval: settings.progress_per_recovery_credit.max(1),
            progress_since_refill: 0,
            productive_generations: 0,
            successful_recoveries: 0,
            failed_recoveries: 0,
            pending_attempt: false,
            recent_tool_rounds: VecDeque::new(),
            execution: None,
        }
    }

    pub(super) fn check(&self, kind: FailureKind, settings: AutoRecoverSettings) -> Result<bool> {
        let denied = if !kind.enabled(settings) {
            Some(("disabled", None))
        } else if kind == FailureKind::MalformedReasoningOnly
            && self.reasoning_retries >= self.reasoning_limit
        {
            Some((
                "malformed_retry_limit",
                Some(format!(
                    "Automatic recovery stopped after {} retries.",
                    self.reasoning_limit
                )),
            ))
        } else if self.consecutive >= settings.max_consecutive_failures {
            Some((
                "consecutive_attempts_exhausted",
                Some(format!(
                    "Recovery stopped after {} consecutive attempts without meaningful progress.",
                    self.consecutive
                )),
            ))
        } else if let Some(limit) = settings
            .max_total_attempts
            .filter(|limit| self.total >= u64::from(*limit))
        {
            Some((
                "configured_lifetime_limit",
                Some(format!(
                    "Recovery reached the configured lifetime limit of {limit} total attempts."
                )),
            ))
        } else if self.credits == 0 {
            Some((
                "recovery_credits_exhausted",
                Some(
                    "Recovery credits ran out because failures outpaced committed progress."
                        .to_owned(),
                ),
            ))
        } else {
            None
        };
        if let Some((reason, message)) = denied {
            if message.is_some() {
                log::warn!(target: "agent_recovery",
                    "prompt={:?} failure={kind:?} decision=deny reason={reason} consecutive={} max_consecutive={} lifetime_attempts={} available_credits={} maximum_credits={} productive_generations={} successful_recoveries={} failed_recoveries={}",
                    self.execution, self.consecutive, settings.max_consecutive_failures, self.total, self.credits, self.max_credits, self.productive_generations, self.successful_recoveries, self.failed_recoveries);
            }
            if let Some(message) = message {
                bail!(
                    "{}. {message} Completed work is preserved. Use Retry Generation to resume this thread.",
                    kind.description()
                );
            }
            return Ok(false);
        }
        Ok(true)
    }

    pub(super) fn begin(
        &mut self,
        kind: FailureKind,
        settings: AutoRecoverSettings,
    ) -> Result<bool> {
        if std::mem::take(&mut self.pending_attempt) {
            self.failed_recoveries = self.failed_recoveries.saturating_add(1);
        }
        if !self.check(kind, settings)? {
            return Ok(false);
        }
        self.credits -= 1;
        self.consecutive = self.consecutive.saturating_add(1);
        self.total = self.total.saturating_add(1);
        self.pending_attempt = true;
        if kind == FailureKind::MalformedReasoningOnly {
            self.reasoning_retries += 1;
        }
        log::info!(target: "agent_recovery",
            "prompt={:?} failure={kind:?} decision=retry consecutive={} max_consecutive={} lifetime_attempts={} available_credits={} maximum_credits={} productive_generations={} successful_recoveries={}",
            self.execution, self.consecutive, settings.max_consecutive_failures, self.total, self.credits, self.max_credits, self.productive_generations, self.successful_recoveries);
        Ok(true)
    }

    pub(super) fn progress(&mut self, tool_round: Option<(u64, usize)>) -> bool {
        if let Some(round) = tool_round {
            if self.recent_tool_rounds.contains(&round) {
                log::debug!(target: "agent_recovery", "prompt={:?} outcome=repeated_tool_round", self.execution);
                return false;
            }
            if self.recent_tool_rounds.len() == RECENT_TOOL_ROUNDS {
                self.recent_tool_rounds.pop_front();
            }
            self.recent_tool_rounds.push_back(round);
        }
        self.consecutive = 0;
        self.reasoning_retries = 0;
        self.productive_generations = self.productive_generations.saturating_add(1);
        if self.credits < self.max_credits {
            self.progress_since_refill += 1;
            if self.progress_since_refill >= self.refill_interval {
                self.credits += 1;
                self.progress_since_refill = 0;
                log::debug!(target: "agent_recovery",
                    "prompt={:?} outcome=credit_replenished available_credits={} maximum_credits={} productive_generations={}",
                    self.execution, self.credits, self.max_credits, self.productive_generations);
            }
        }
        if std::mem::take(&mut self.pending_attempt) {
            self.successful_recoveries = self.successful_recoveries.saturating_add(1);
            log::info!(target: "agent_recovery",
                "prompt={:?} outcome=committed_progress lifetime_attempts={} successful_recoveries={} available_credits={} productive_generations={}",
                self.execution, self.total, self.successful_recoveries, self.credits, self.productive_generations);
        }
        true
    }

    pub(super) fn set_reasoning_override_available(&mut self, available: bool) {
        self.reasoning_limit = MAX_REASONING_RETRIES + u16::from(available);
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
                self.reasoning_limit
                    .min(settings.max_consecutive_failures)
                    .min(settings.max_total_attempts.unwrap_or(u16::MAX))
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
        let multiplier = 1u32 << self.consecutive.min(30);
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
            max_total_attempts: Some(2),
            ..Default::default()
        };
        let mut state = RecoveryState::new(policy);
        assert!(state.begin(FailureKind::Context, policy).unwrap());
        assert!(state.begin(FailureKind::Stream, policy).is_err());
        state.progress(None);
        assert!(state.begin(FailureKind::Provider, policy).unwrap());
        state.progress(None);
        assert!(state.begin(FailureKind::MalformedToolCall, policy).is_err());
    }

    #[test]
    fn credit_refill_saturates_and_repeated_rounds_do_not_count() {
        let policy = AutoRecoverSettings {
            max_recovery_credits: 1,
            progress_per_recovery_credit: 3,
            ..Default::default()
        };
        let mut state = RecoveryState::new(policy);
        for signature in 0..15 {
            assert!(state.progress(Some((signature, 1))));
        }
        assert_eq!(state.credits, 1);
        assert!(state.begin(FailureKind::Stream, policy).unwrap());
        assert!(!state.progress(Some((14, 1))));
        assert_eq!(state.consecutive, 1);
        assert!(state.progress(Some((15, 1))));
        assert!(state.progress(Some((16, 1))));
        assert_eq!(state.credits, 0);
        assert!(state.progress(Some((17, 1))));
        assert_eq!(state.credits, 1);
        assert_eq!(state.productive_generations, 18);
        assert_eq!(state.successful_recoveries, 1);
    }

    #[test]
    fn recovery_categories_share_a_no_progress_limit() {
        let policy = AutoRecoverSettings::default();
        let mut state = RecoveryState::new(policy);
        for kind in [
            FailureKind::MalformedReasoningOnly,
            FailureKind::Provider,
            FailureKind::Context,
        ] {
            assert!(state.begin(kind, policy).unwrap());
        }
        let error = state.begin(FailureKind::Compaction, policy).unwrap_err();
        assert!(error.to_string().contains("3 consecutive attempts"));
        assert_eq!(state.total, 3);
        assert_eq!(state.credits, 7);
    }
}
