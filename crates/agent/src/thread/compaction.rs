use std::fmt;

use agent_settings::AutoCompactSettings;
use language_model::LanguageModelRequest;

use super::context_budget::InputCount;

pub(super) const MAX_SUMMARY_REQUESTS: u8 = 12;
pub(super) const MAX_SUMMARY_PROBES: u8 = 24;
pub(super) const MAX_SUMMARY_REQUESTS_PER_CYCLE: u8 = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CompactionFailureKind {
    EmptySummary,
    GenerationLimit,
    ContextLimit,
    UnexpectedToolCall,
    MalformedToolMarkup,
    UnexpectedStreamTermination,
    RepetitiveOutput,
    OversizedSummary,
    NonProductiveSummary,
    ReplacementTooLarge,
    RetryLimit,
    NoSummarizableHistory,
    Refusal,
}

#[derive(Debug)]
pub(super) struct CompactionFailure {
    pub kind: CompactionFailureKind,
    pub stop: Option<&'static str>,
    pub output_limit: Option<u64>,
    pub generated_tokens: u64,
    pub text_bytes: usize,
    pub reasoning_bytes: usize,
}

impl CompactionFailure {
    pub fn new(kind: CompactionFailureKind) -> Self {
        Self {
            kind,
            stop: None,
            output_limit: None,
            generated_tokens: 0,
            text_bytes: 0,
            reasoning_bytes: 0,
        }
    }

    pub fn can_defer(&self) -> bool {
        self.kind != CompactionFailureKind::Refusal
    }
}

impl fmt::Display for CompactionFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self.kind {
            CompactionFailureKind::EmptySummary => "Compaction produced an empty summary",
            CompactionFailureKind::GenerationLimit => {
                "Compaction reached its generation limit before completing the handoff"
            }
            CompactionFailureKind::ContextLimit => {
                "Compaction input and output do not fit the compaction model's context"
            }
            CompactionFailureKind::UnexpectedToolCall => "Compaction produced a tool call",
            CompactionFailureKind::MalformedToolMarkup => {
                "Compaction produced malformed tool markup"
            }
            CompactionFailureKind::UnexpectedStreamTermination => {
                "Compaction stream ended without a completion event"
            }
            CompactionFailureKind::RepetitiveOutput => {
                "Compaction produced strongly repetitive output"
            }
            CompactionFailureKind::OversizedSummary => {
                "Compaction produced a handoff too large to reuse"
            }
            CompactionFailureKind::NonProductiveSummary => {
                "Context compaction made no meaningful progress"
            }
            CompactionFailureKind::ReplacementTooLarge => {
                "The compacted request still exceeds the normal model's hard input budget"
            }
            CompactionFailureKind::RetryLimit => "Compaction reached its summary request limit",
            CompactionFailureKind::NoSummarizableHistory => "There is no more history to summarize",
            CompactionFailureKind::Refusal => "The compaction model refused the request",
        };
        write!(formatter, "{message}")?;
        if let Some(output_limit) = self.output_limit {
            write!(
                formatter,
                " (finish={}, generated={} tokens, output allowance={output_limit}, summary={} bytes, reasoning={} bytes)",
                self.stop.unwrap_or("none"),
                self.generated_tokens,
                self.text_bytes,
                self.reasoning_bytes,
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for CompactionFailure {}

#[derive(Clone, Copy)]
pub(super) struct SummaryPolicy {
    pub target: u64,
    pub allowance: u64,
    cap: u64,
    preferred_target: u64,
    correction: Option<CompactionFailureKind>,
}

impl SummaryPolicy {
    pub fn new(
        settings: AutoCompactSettings,
        cap: u64,
        capacity: u64,
        history_tokens: Option<u64>,
    ) -> Self {
        let target = settings
            .compaction_target_summary_tokens
            .unwrap_or(4096)
            .min((capacity / 8).max(1))
            .min(history_tokens.map_or(u64::MAX, |history| (history / 4).max(256)))
            .min((cap / 2).max(1));
        Self {
            target,
            allowance: cap.min(target.saturating_mul(4)),
            cap,
            preferred_target: target,
            correction: None,
        }
    }

    pub fn adapt(&mut self, kind: CompactionFailureKind, available_output: u64) -> bool {
        let target = if matches!(
            kind,
            CompactionFailureKind::GenerationLimit
                | CompactionFailureKind::OversizedSummary
                | CompactionFailureKind::NonProductiveSummary
                | CompactionFailureKind::ReplacementTooLarge
        ) {
            self.preferred_target
                .div_ceil(2)
                .max(self.preferred_target.min(128))
        } else {
            self.target
        };
        let allowance = if kind == CompactionFailureKind::GenerationLimit {
            self.allowance
                .saturating_add(self.allowance / 2)
                .min(self.cap)
                .min(available_output)
                .max(self.allowance)
        } else {
            self.allowance
        };
        let changed =
            self.target != target || self.allowance != allowance || self.correction != Some(kind);
        self.target = target;
        self.allowance = allowance;
        self.correction = Some(kind);
        changed
    }

    pub fn apply(self, request: &mut LanguageModelRequest, final_chunk: bool) {
        use language_model::MessageContent;
        request.max_output_tokens = Some(self.allowance);
        if self.correction.is_some() {
            request.thinking_allowed = false;
            request.thinking_effort = None;
        }
        if let Some(MessageContent::Text(prompt)) = request
            .messages
            .last_mut()
            .and_then(|message| message.content.last_mut())
        {
            let target = if final_chunk {
                self.target
            } else {
                self.target.div_ceil(2)
            };
            prompt.push_str(&format!(
                "\n\nReturn a complete plain-text handoff in approximately {target} tokens or fewer. Preserve exact user constraints and confirmed task state. Cite paths, commands and findings instead of copying source or tool output. Compress prior summaries as you incorporate new information. Finish the handoff before the output limit. Do not solve the task, invoke tools, emit tool markup or repeat sections."
            ));
            if let Some(kind) = self.correction {
                let instruction = match kind {
                    CompactionFailureKind::GenerationLimit
                    | CompactionFailureKind::ContextLimit => {
                        "Use short bullets and omit details that can be reread. Complete all essential sections first."
                    }
                    CompactionFailureKind::EmptySummary
                    | CompactionFailureKind::UnexpectedStreamTermination => {
                        "Begin directly with the handoff. Provide the objective, confirmed state and next steps."
                    }
                    CompactionFailureKind::UnexpectedToolCall
                    | CompactionFailureKind::MalformedToolMarkup => {
                        "Write the handoff as plain text with no tool syntax."
                    }
                    CompactionFailureKind::RepetitiveOutput
                    | CompactionFailureKind::OversizedSummary
                    | CompactionFailureKind::NonProductiveSummary
                    | CompactionFailureKind::ReplacementTooLarge => {
                        "State each finding once. Replace long examples and repeated history with a short reference."
                    }
                    _ => "",
                };
                prompt.push_str("\n");
                prompt.push_str(instruction);
            }
        }
    }

    pub fn runaway_bytes(self) -> usize {
        // The preferred length guides the model. A completed handoff can be
        // larger and still fit, so actual token validation determines usability.
        self.allowance
            .saturating_mul(32)
            .clamp(64 * 1024, 4 * 1024 * 1024) as usize
    }
}

pub(super) fn productive(before: InputCount, after: InputCount) -> bool {
    let reduction = if before.source == after.source {
        before.tokens / 1000
    } else {
        before.tokens / 20
    };
    before.tokens.saturating_sub(after.tokens) >= reduction.max(1)
}

pub(super) fn strongly_repetitive(text: &str) -> bool {
    let paragraphs: Vec<_> = text.rsplit("\n\n").take(9).map(str::trim).collect();
    paragraphs.iter().any(|paragraph| {
        if paragraph.len() < 96 {
            return false;
        }
        let repetitions = paragraphs
            .iter()
            .filter(|candidate| *candidate == paragraph)
            .count();
        repetitions >= 3 && paragraph.len().saturating_mul(repetitions) >= text.len() / 2
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_limit_shortens_target_and_respects_verified_allowance() {
        let mut policy =
            SummaryPolicy::new(AutoCompactSettings::default(), 24_576, 98_304, Some(65_519));
        assert_eq!(policy.target, 4096);
        assert_eq!(policy.allowance, 16_384);
        assert!(policy.adapt(CompactionFailureKind::GenerationLimit, 19_000));
        assert_eq!(policy.target, 2048);
        assert_eq!(policy.allowance, 19_000);
        let ceiling = policy.runaway_bytes();
        assert!(ceiling > 48_000);
        assert!(!policy.adapt(CompactionFailureKind::GenerationLimit, 19_000));
        assert_eq!(policy.target, 2048);
        assert_eq!(policy.runaway_bytes(), ceiling);
    }

    #[test]
    fn only_a_length_or_productivity_failure_shortens_a_handoff() {
        let mut policy =
            SummaryPolicy::new(AutoCompactSettings::default(), 16_384, 98_304, Some(72_286));
        assert!(policy.adapt(CompactionFailureKind::EmptySummary, 32_000));
        assert_eq!(policy.target, 4096);
        assert!(policy.adapt(CompactionFailureKind::GenerationLimit, 32_000));
        assert_eq!(policy.target, 2048);
        assert!(policy.adapt(CompactionFailureKind::RepetitiveOutput, 32_000));
        assert_eq!(policy.target, 2048);
        assert!(policy.adapt(CompactionFailureKind::GenerationLimit, 32_000));
        assert_eq!(policy.target, 2048);
    }

    #[test]
    fn repeated_identifiers_are_not_a_generation_loop() {
        assert!(!strongly_repetitive("test.rs\n\ntest.rs\n\ntest.rs\n\n"));
        let passage = "A repeated paragraph with no new information that is sufficiently long to separate repeated paragraphs from frequent short words.";
        assert!(strongly_repetitive(&format!(
            "{passage}\n\n{passage}\n\n{passage}"
        )));
    }
}
