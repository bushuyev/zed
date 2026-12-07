use agent_settings::{AutoCompactSettings, ContextManagementSettings};
use anyhow::{Result, ensure};
use futures::FutureExt;
use gpui::{AppContext as _, AsyncApp};
use language_model::{
    LanguageModel, LanguageModelProvider, LanguageModelRequest, LanguageModelToolResultContent,
    MessageContent, TokenUsage,
};
use std::time::{Duration, Instant};

use super::{auto_compact_threshold_token_count, total_input_tokens};

#[derive(Clone, Copy, Debug)]
pub(super) struct InputCount {
    pub tokens: u64,
    pub source: &'static str,
}

impl InputCount {
    pub fn reserved_tokens(self, conservative_estimates: bool) -> u64 {
        if conservative_estimates && self.source != "provider_exact" {
            self.tokens.saturating_add((self.tokens / 10).max(128))
        } else {
            self.tokens
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct ContextBudget {
    pub capacity: u64,
    pub input: u64,
    pub hard_input: u64,
    pub margin: u64,
}

impl ContextBudget {
    pub fn for_completion(
        model: &LanguageModel,
        capacity: u64,
        request: &LanguageModelRequest,
        settings: AutoCompactSettings,
    ) -> Result<Self> {
        let margin = settings
            .safety_margin
            .unwrap_or_else(|| default_margin(capacity));
        let headroom = settings
            .generation_headroom
            .unwrap_or((capacity / 3).min(32_768));
        let output_reservation = request.effective_max_output_tokens(model.max_output_tokens());
        let hard_budget = capacity
            .saturating_sub(headroom.max(output_reservation.unwrap_or(0)))
            .saturating_sub(margin)
            .min(input_ceiling(model, capacity));
        ensure!(
            hard_budget > 0,
            "The {capacity}-token context cannot reserve {headroom} tokens for generation and              {margin} tokens for safety. Reduce agent.auto_compact.generation_headroom or safety_margin."
        );
        let threshold_base = capacity
            .saturating_sub(output_reservation.unwrap_or(0))
            .min(input_ceiling(model, capacity));
        let input = if settings.enabled {
            hard_budget.min(
                auto_compact_threshold_token_count(settings.threshold, threshold_base)
                    .saturating_sub(1),
            )
        } else {
            hard_budget
        };
        ensure!(
            input > 0,
            "The automatic compaction threshold leaves no input capacity"
        );
        Ok(Self {
            capacity,
            input,
            hard_input: hard_budget,
            margin,
        })
    }

    pub fn for_summary(
        model: &LanguageModel,
        capacity: u64,
        settings: AutoCompactSettings,
    ) -> Result<(Self, u64)> {
        let margin = settings
            .safety_margin
            .unwrap_or_else(|| default_margin(capacity));
        let output = settings
            .compaction_max_output_tokens
            .unwrap_or((capacity / 4).min(8192))
            .min(model.max_output_tokens().unwrap_or(u64::MAX))
            .min(capacity.saturating_sub(margin).saturating_sub(1));
        let input = capacity
            .saturating_sub(output)
            .saturating_sub(margin)
            .min(input_ceiling(model, capacity));
        ensure!(
            input > 0 && output > 0,
            "Compaction model {} has a {capacity}-token context. Adjust              agent.auto_compact.compaction_max_output_tokens ({output}) or safety_margin ({margin}).",
            model.telemetry_id()
        );
        Ok((
            Self {
                capacity,
                input,
                hard_input: input_ceiling(model, capacity),
                margin,
            },
            output,
        ))
    }

    pub fn available_output(&self, tokens: u64) -> u64 {
        self.capacity
            .saturating_sub(self.margin)
            .saturating_sub(tokens)
    }

    pub fn reduction_watermarks(&self, settings: ContextManagementSettings) -> (u64, u64) {
        let threshold =
            ((self.capacity as f64 * settings.reduction_threshold) as u64).clamp(1, self.input);
        let target = ((self.capacity as f64 * settings.reduction_target) as u64)
            .min(threshold.saturating_sub(1));
        (threshold, target)
    }

    pub fn exhausted(&self, usage: TokenUsage, output_limit: Option<u64>) -> bool {
        let input = total_input_tokens(usage);
        let output = usage.output_tokens;
        // A length stop with no usage is ambiguous. Explicit limits take precedence,
        // even if the request happened to reach both limits at once.
        input > 0
            && output > 0
            && output_limit.is_none_or(|limit| output < limit)
            && input.saturating_add(output)
                >= self.capacity.saturating_sub(self.margin.clamp(8, 32))
    }
}

fn default_margin(capacity: u64) -> u64 {
    (capacity / 64).min(512)
}

fn input_ceiling(model: &LanguageModel, capacity: u64) -> u64 {
    if model.max_input_tokens() == model.max_token_count() {
        capacity
    } else {
        model.max_input_tokens()
    }
}

pub(super) async fn count_request(
    provider: &dyn LanguageModelProvider,
    model: &LanguageModel,
    request: &LanguageModelRequest,
    cx: &mut AsyncApp,
) -> InputCount {
    let start = Instant::now();
    let count = provider.count_input_tokens(model, request.clone(), cx);
    let timer = cx.background_executor().timer(Duration::from_secs(10));
    let measured = futures::select_biased! {
        result = count.fuse() => match result {
            Ok(Some(tokens)) => Some(InputCount {
                tokens,
                source: if provider.input_token_count_is_exact() {
                    "provider_exact"
                } else {
                    "provider_estimate"
                },
            }),
            Ok(None) => {
                log::debug!("Context counting unavailable for {}", model.provider_id());
                None
            }
            Err(_) => {
                log::debug!("Context counting failed for {}", model.provider_id());
                None
            }
        },
        _ = timer.fuse() => {
            log::debug!("Context counting timed out for {}", model.provider_id());
            None
        }
    };
    let count = match measured {
        Some(count) => count,
        None => {
            let request = request.clone();
            cx.background_spawn(async move {
                InputCount {
                    tokens: estimate(&request),
                    source: "local_estimate",
                }
            })
            .await
        }
    };
    log::debug!(
        "Counted {} input tokens for {}/{} ({}, {:?})",
        count.tokens,
        model.provider_id(),
        model.telemetry_id(),
        count.source,
        start.elapsed(),
    );
    count
}

fn estimate(request: &LanguageModelRequest) -> u64 {
    // Code, JSON and non-English text can be considerably denser than prose.
    // Charge for message framing, tools and images as well as text.
    let text_tokens = |text: &str| (text.len() as u64).div_ceil(2);
    let messages = request
        .messages
        .iter()
        .map(|message| {
            16 + message
                .content
                .iter()
                .map(|content| match content {
                    MessageContent::Text(text) | MessageContent::Thinking { text, .. } => {
                        text_tokens(text)
                    }
                    MessageContent::ToolUse(call) => {
                        16 + text_tokens(&call.name) + text_tokens(&call.raw_input)
                    }
                    MessageContent::ToolResult(result) => {
                        16 + result
                            .content
                            .iter()
                            .map(|part| match part {
                                LanguageModelToolResultContent::Text(text) => text_tokens(text),
                                LanguageModelToolResultContent::Image(_) => 4096,
                            })
                            .sum::<u64>()
                    }
                    MessageContent::Image(_) => 4096,
                    other => serde_json::to_string(other).map_or(16, |text| text_tokens(&text)),
                })
                .sum::<u64>()
        })
        .sum::<u64>();
    let tools = request
        .tools
        .iter()
        .map(|tool| {
            16 + text_tokens(&tool.name)
                + text_tokens(&tool.description)
                + serde_json::to_string(&tool.input).map_or(16, |text| text_tokens(&text))
        })
        .sum::<u64>();
    32 + messages + tools
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_settings::AutoCompactThreshold;
    use language_model::{LanguageModelProviderId, LanguageModelProviderName};

    fn model(capacity: u64) -> LanguageModel {
        LanguageModel::new(
            "test".to_string().into(),
            "Test".to_string().into(),
            LanguageModelProviderId::new("test"),
            LanguageModelProviderName::new("Test"),
            "test",
            capacity,
        )
    }

    #[test]
    fn headroom_intersects_the_configured_threshold_without_capping_output() -> Result<()> {
        let request = LanguageModelRequest::default();
        let settings = AutoCompactSettings {
            threshold: AutoCompactThreshold::Percentage(0.65),
            generation_headroom: Some(32_768),
            safety_margin: Some(512),
            ..Default::default()
        };
        let model = model(98_304);
        let budget = ContextBudget::for_completion(&model, 98_304, &request, settings)?;
        assert_eq!(budget.input, 63_897);
        let budget = ContextBudget::for_completion(
            &model,
            98_304,
            &request,
            AutoCompactSettings {
                enabled: false,
                ..settings
            },
        )?;
        assert_eq!(budget.input, 65_024);
        assert_eq!(request.max_output_tokens, None);
        Ok(())
    }

    #[test]
    fn context_exhaustion_uses_full_prompt_usage_and_excludes_explicit_limits() -> Result<()> {
        let budget = ContextBudget::for_completion(
            &model(98_304),
            98_304,
            &LanguageModelRequest::default(),
            Default::default(),
        )?;
        let usage = TokenUsage {
            input_tokens: 84_427,
            cache_read_input_tokens: 10_000,
            output_tokens: 3_874,
            ..Default::default()
        };
        assert!(budget.exhausted(usage, None));
        assert!(!budget.exhausted(usage, Some(3874)));
        assert!(!budget.exhausted(TokenUsage::default(), None));
        assert!(!budget.exhausted(
            TokenUsage {
                input_tokens: 1500,
                ..usage
            },
            None
        ));
        Ok(())
    }

    #[test]
    fn small_contexts_scale_automatically_and_impossible_budgets_are_rejected() -> Result<()> {
        let model = model(8192);
        let request = LanguageModelRequest::default();
        let budget = ContextBudget::for_completion(&model, 8192, &request, Default::default())?;
        assert!(budget.input > 5000 && budget.input < 8192);
        let (_, output) = ContextBudget::for_summary(&model, 8192, Default::default())?;
        assert_eq!(output, 2048);
        assert!(
            ContextBudget::for_completion(
                &model,
                8192,
                &request,
                AutoCompactSettings {
                    generation_headroom: Some(32768),
                    ..Default::default()
                }
            )
            .is_err()
        );
        Ok(())
    }
}
