use std::sync::{Arc, Weak};

use agent_settings::ContextManagementSettings;
use collections::{HashMap, HashSet};
use language_model::{
    CompactedContext, LanguageModel, LanguageModelRequest, LanguageModelRequestMessage,
    LanguageModelToolResult, LanguageModelToolResultContent, MessageContent,
    PromptCompactionStrategy, Role, ToolResultReductionKind,
};

const MIN_RESULT_BYTES: usize = 4096;
const EMERGENCY_RECENT_MESSAGES: usize = 2;
const MARKER: &str = "[Context reduction: historical tool output]";
const COMPACTION_PREFIX: &str =
    "The previous conversation was compacted. Use this summary as context:";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReductionStage {
    Reasoning,
    Reconstructible,
    Terminal,
    Emergency,
}

#[derive(Clone, Default)]
pub(super) struct ContextManager {
    results: Arc<HashMap<usize, ReducedResult>>,
    omit_reasoning: bool,
    pub total_reductions: u32,
    pub total_tokens_saved: u64,
    pub avoided_compactions: u32,
}

#[derive(Clone)]
struct ReducedResult {
    original: Weak<str>,
    replacement: Arc<str>,
    emergency: bool,
    kind: ToolResultReductionKind,
}

#[derive(Default, Debug)]
pub(super) struct ReductionStatistics {
    pub reasoning_messages: usize,
    pub file_results: usize,
    pub directory_results: usize,
    pub search_results: usize,
    pub terminal_results: usize,
    pub bytes_saved: usize,
}

#[derive(Default, Debug)]
pub(super) struct ContextComposition {
    pub system_bytes: usize,
    pub user_bytes: usize,
    pub assistant_bytes: usize,
    pub reasoning_bytes: usize,
    pub tool_arguments_bytes: usize,
    pub tool_results_bytes: usize,
    pub summary_bytes: usize,
    pub protected_messages: usize,
}

impl ContextComposition {
    pub fn measure(request: &LanguageModelRequest, recent_messages: usize) -> Self {
        let recent = recent_boundary(&request.messages, recent_messages);
        let mut composition = Self::default();
        for (index, message) in request.messages.iter().enumerate() {
            if index >= recent
                || message.role == Role::System
                || (message.role == Role::User && !is_tool_result_message(message))
            {
                composition.protected_messages += 1;
            }
            for content in &message.content {
                match content {
                    MessageContent::Text(text) => {
                        let bytes = match message.role {
                            Role::System => &mut composition.system_bytes,
                            Role::User if text.starts_with(COMPACTION_PREFIX) => {
                                &mut composition.summary_bytes
                            }
                            Role::User => &mut composition.user_bytes,
                            Role::Assistant => &mut composition.assistant_bytes,
                        };
                        *bytes += text.len();
                    }
                    MessageContent::Thinking { text, .. }
                    | MessageContent::RedactedThinking(text) => {
                        composition.reasoning_bytes += text.len();
                    }
                    MessageContent::ToolUse(call) => {
                        composition.tool_arguments_bytes += call.raw_input.len();
                    }
                    MessageContent::ToolResult(result) => {
                        composition.tool_results_bytes += result
                            .content
                            .iter()
                            .filter_map(LanguageModelToolResultContent::to_str)
                            .map(str::len)
                            .sum::<usize>();
                    }
                    MessageContent::Compaction(CompactedContext::Summary { content, .. }) => {
                        composition.summary_bytes += content.len();
                    }
                    _ => {}
                }
            }
        }
        composition
    }
}

impl ContextManager {
    pub fn supports_model(model: &LanguageModel) -> bool {
        model.prompt_compaction_strategy() == PromptCompactionStrategy::RebuildPrompt
            && !model.supports_explicit_compaction()
            && !model.supports_server_side_compaction()
    }

    pub fn is_active(&self) -> bool {
        self.omit_reasoning || !self.results.is_empty()
    }

    pub fn apply_retention(
        &mut self,
        request: &mut LanguageModelRequest,
        settings: ContextManagementSettings,
        allow_reasoning: bool,
        summarizing: bool,
    ) {
        if !self.is_active() || has_opaque_compaction(request) {
            return;
        }

        let normal_cutoff = if summarizing {
            request.messages.len()
        } else {
            recent_boundary(&request.messages, settings.protect_recent_messages)
        };
        let emergency_cutoff = if summarizing {
            normal_cutoff
        } else {
            recent_boundary(&request.messages, EMERGENCY_RECENT_MESSAGES)
        };

        // Cold results are shared with the transcript. A weak allocation key
        // survives render and compaction boundaries without trusting reused tool IDs.
        let mut active_results = HashSet::default();
        let mut already_reduced = false;
        if !self.results.is_empty() {
            for index in 1..request.messages.len() {
                let (history, current) = request.messages.split_at_mut(index);
                let (Some(assistant), Some(message)) = (history.last(), current.first_mut()) else {
                    continue;
                };
                if assistant.role != Role::Assistant || !has_complete_tool_group(assistant, message)
                {
                    continue;
                }
                for part in &mut message.content {
                    let MessageContent::ToolResult(result) = part else {
                        continue;
                    };
                    let Some(original) = result_text(result) else {
                        continue;
                    };
                    already_reduced |= original.starts_with(MARKER);
                    let key = text_key(original);
                    if let Some(retention) = self.results.get(&key)
                        && retention.original.ptr_eq(&Arc::downgrade(original))
                        && result.reduction_kind == Some(retention.kind)
                    {
                        active_results.insert(key);
                        if index < normal_cutoff
                            || (retention.emergency && index < emergency_cutoff)
                        {
                            replace_result(result, retention.replacement.clone());
                        }
                    }
                }
            }
        }
        if !summarizing && !already_reduced && active_results.len() < self.results.len() {
            Arc::make_mut(&mut self.results).retain(|key, _| active_results.contains(key));
        }

        if allow_reasoning && self.omit_reasoning {
            omit_historical_reasoning(request, normal_cutoff, &mut ReductionStatistics::default());
        }
    }

    pub fn may_reduce(
        request: &LanguageModelRequest,
        settings: ContextManagementSettings,
        stage: ReductionStage,
        allow_reasoning: bool,
    ) -> bool {
        let cutoff = recent_boundary(&request.messages, protected_messages(settings, stage));
        request.messages.iter().take(cutoff).any(|message| {
            message.content.iter().any(|part| match part {
                MessageContent::Thinking {
                    signature: None,
                    text,
                } => stage == ReductionStage::Reasoning && allow_reasoning && !text.is_empty(),
                MessageContent::ToolResult(result) if stage != ReductionStage::Reasoning => {
                    result
                        .reduction_kind
                        .is_some_and(|kind| selects_tool(stage, kind))
                        && result_text(result).is_some_and(|text| {
                            text.len() >= MIN_RESULT_BYTES
                                || (stage == ReductionStage::Emergency && text.starts_with(MARKER))
                        })
                }
                _ => false,
            })
        })
    }

    pub fn reduce(
        &mut self,
        request: &mut LanguageModelRequest,
        settings: ContextManagementSettings,
        stage: ReductionStage,
        allow_reasoning: bool,
        desired_savings: u64,
    ) -> ReductionStatistics {
        let mut statistics = ReductionStatistics::default();
        if has_opaque_compaction(request) {
            return statistics;
        }

        let cutoff = recent_boundary(&request.messages, protected_messages(settings, stage));
        if matches!(stage, ReductionStage::Reasoning) {
            if allow_reasoning {
                omit_historical_reasoning(request, cutoff, &mut statistics);
                self.omit_reasoning |= statistics.reasoning_messages > 0;
            }
            return statistics;
        }

        let emergency = stage == ReductionStage::Emergency;
        let previous_results = if emergency {
            self.results
                .values()
                .filter_map(|retention| {
                    Some((
                        text_key(&retention.replacement),
                        retention.original.upgrade()?,
                    ))
                })
                .collect::<HashMap<_, _>>()
        } else {
            HashMap::default()
        };
        let mut candidates = Vec::new();
        for (index, pair) in request.messages.windows(2).enumerate() {
            if index + 1 >= cutoff {
                break;
            }
            let [assistant, results] = pair else {
                continue;
            };
            if assistant.role != Role::Assistant || !has_complete_tool_group(assistant, results) {
                continue;
            }
            for (position, part) in results.content.iter().enumerate() {
                let MessageContent::ToolResult(result) = part else {
                    continue;
                };
                let (Some(kind), Some(text)) = (result.reduction_kind, result_text(result)) else {
                    continue;
                };
                let original = previous_results.get(&text_key(text)).unwrap_or(text);
                if selects_tool(stage, kind)
                    && original.len() >= MIN_RESULT_BYTES
                    && !original.starts_with(MARKER)
                {
                    candidates.push((original.len(), index + 1, position, kind));
                }
            }
        }

        // Prefer large results and keep chronological order as the tie-breaker.
        candidates.sort_unstable_by_key(|&(size, index, position, _)| {
            (std::cmp::Reverse(size), index, position)
        });
        for (_, index, position, kind) in candidates {
            let Some(MessageContent::ToolResult(result)) = request
                .messages
                .get_mut(index)
                .and_then(|message| message.content.get_mut(position))
            else {
                continue;
            };
            let Some(text) = result_text(result) else {
                continue;
            };
            let original = previous_results.get(&text_key(text)).unwrap_or(text);
            let Some(replacement) = reduced_text(kind, original, emergency) else {
                continue;
            };
            if replacement.len() >= text.len() {
                continue;
            }
            statistics.bytes_saved += text.len() - replacement.len();
            match kind {
                ToolResultReductionKind::FileRead => statistics.file_results += 1,
                ToolResultReductionKind::Directory => statistics.directory_results += 1,
                ToolResultReductionKind::Search => statistics.search_results += 1,
                ToolResultReductionKind::Terminal => statistics.terminal_results += 1,
            }
            let replacement: Arc<str> = replacement.into();
            Arc::make_mut(&mut self.results).insert(
                text_key(original),
                ReducedResult {
                    original: Arc::downgrade(original),
                    replacement: replacement.clone(),
                    emergency,
                    kind,
                },
            );
            replace_result(result, replacement);
            if !emergency && (statistics.bytes_saved as u64) / 4 >= desired_savings {
                break;
            }
        }
        statistics
    }
}

fn protected_messages(settings: ContextManagementSettings, stage: ReductionStage) -> usize {
    if stage == ReductionStage::Emergency {
        EMERGENCY_RECENT_MESSAGES
    } else {
        settings.protect_recent_messages
    }
}

fn selects_tool(stage: ReductionStage, kind: ToolResultReductionKind) -> bool {
    match stage {
        ReductionStage::Reasoning => false,
        ReductionStage::Reconstructible => kind != ToolResultReductionKind::Terminal,
        ReductionStage::Terminal => kind == ToolResultReductionKind::Terminal,
        ReductionStage::Emergency => true,
    }
}

fn recent_boundary(messages: &[LanguageModelRequestMessage], count: usize) -> usize {
    if count == 0 {
        return messages.len();
    }
    let boundary = messages
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, message)| !is_tool_result_message(message))
        .nth(count - 1)
        .map_or(0, |(index, _)| index);
    // Recovery may append user continuation instructions after the active
    // assistant/tool exchange. Those messages cannot age out an active group.
    let latest_assistant = messages
        .iter()
        .rposition(|message| message.role == Role::Assistant);
    boundary.min(latest_assistant.unwrap_or(boundary))
}

fn is_tool_result_message(message: &LanguageModelRequestMessage) -> bool {
    message.role == Role::User
        && !message.content.is_empty()
        && message
            .content
            .iter()
            .all(|part| matches!(part, MessageContent::ToolResult(_)))
}

pub(super) fn has_opaque_compaction(request: &LanguageModelRequest) -> bool {
    request.messages.iter().any(|message| {
        message.content.iter().any(|part| {
            matches!(
                part,
                MessageContent::Compaction(
                    CompactedContext::ProviderState(_)
                        | CompactedContext::Summary {
                            provider_state: Some(_),
                            ..
                        }
                )
            )
        })
    })
}

fn has_complete_tool_group(
    assistant: &LanguageModelRequestMessage,
    results: &LanguageModelRequestMessage,
) -> bool {
    if !is_tool_result_message(results) {
        return false;
    }
    let mut calls = HashMap::default();
    for part in &assistant.content {
        if let MessageContent::ToolUse(call) = part
            && (!call.is_input_complete || calls.insert(&call.id, &call.name).is_some())
        {
            return false;
        }
    }
    if calls.len() != results.content.len() {
        return false;
    }
    for part in &results.content {
        let MessageContent::ToolResult(result) = part else {
            return false;
        };
        if calls.remove(&result.tool_use_id) != Some(&result.tool_name) {
            return false;
        }
    }
    calls.is_empty()
}

fn omit_historical_reasoning(
    request: &mut LanguageModelRequest,
    cutoff: usize,
    statistics: &mut ReductionStatistics,
) {
    let incomplete_groups = request
        .messages
        .iter()
        .take(cutoff)
        .enumerate()
        .filter_map(|(index, message)| {
            (message
                .content
                .iter()
                .any(|part| matches!(part, MessageContent::ToolUse(_)))
                && !request
                    .messages
                    .get(index + 1)
                    .is_some_and(|results| has_complete_tool_group(message, results)))
            .then_some(index)
        })
        .collect::<HashSet<_>>();
    let mut index = 0;
    request.messages.retain_mut(|message| {
        let eligible = index < cutoff
            && message.role == Role::Assistant
            && !incomplete_groups.contains(&index);
        index += 1;
        if !eligible
            || message.reasoning_details.is_some()
            || message.content.iter().any(|part| match part {
                MessageContent::Thinking {
                    signature: Some(_), ..
                }
                | MessageContent::RedactedThinking(_) => true,
                MessageContent::ToolUse(call) => {
                    call.thought_signature.is_some() || !call.is_input_complete
                }
                _ => false,
            })
        {
            return true;
        }

        let before = statistics.bytes_saved;
        let before_parts = message.content.len();
        message.content.retain(|part| {
            if let MessageContent::Thinking {
                text,
                signature: None,
            } = part
            {
                statistics.bytes_saved += text.len();
                false
            } else {
                true
            }
        });
        statistics.reasoning_messages += usize::from(statistics.bytes_saved > before);
        before_parts == 0 || !message.content.is_empty()
    });
}

fn result_text(result: &LanguageModelToolResult) -> Option<&Arc<str>> {
    match result.content.as_slice() {
        [LanguageModelToolResultContent::Text(text)] if !result.is_error => Some(text),
        _ => None,
    }
}

fn text_key(text: &Arc<str>) -> usize {
    Arc::as_ptr(text).cast::<()>() as usize
}

fn replace_result(result: &mut LanguageModelToolResult, replacement: Arc<str>) {
    result.content = vec![LanguageModelToolResultContent::Text(replacement)];
    result.output = None;
}

fn reduced_text(kind: ToolResultReductionKind, original: &str, emergency: bool) -> Option<String> {
    let marker = format!(
        "{MARKER} Original result: {} bytes. Full output remains in thread history.\n",
        original.len()
    );
    let replacement = match kind {
        ToolResultReductionKind::FileRead => format!(
            "{marker}Earlier file contents omitted. The original invocation gives the path and requested range. Read the file for its current contents, which may have changed."
        ),
        ToolResultReductionKind::Directory | ToolResultReductionKind::Search => {
            let excerpt = if emergency { 128 } else { 768 };
            let excerpt = &original[..original.floor_char_boundary(excerpt.min(original.len()))];
            format!(
                "{marker}Earlier results abbreviated. The original invocation gives the search or directory scope. A new query would reflect current contents.\n\nBeginning of historical output:\n{excerpt}"
            )
        }
        ToolResultReductionKind::Terminal => {
            // Terminal tools wrap the command's output in a fence. Keep the
            // surrounding status, truncation, timeout and sandbox messages verbatim.
            let (prefix, body) = original.split_once("```\n")?;
            let (body, suffix) = body.rsplit_once("\n```")?;
            let (head, tail) = if emergency { (512, 2048) } else { (2048, 6144) };
            if body.len() <= head + tail {
                return None;
            }
            let head = &body[..body.floor_char_boundary(head)];
            let tail = &body[body.ceil_char_boundary(body.len() - tail)..];
            format!(
                "{marker}Do not repeat a potentially state-changing command to recover its output.\n\n{prefix}```\n{head}\n[Middle of historical terminal output omitted]\n{tail}\n```{suffix}"
            )
        }
    };
    (replacement.len() < original.len()).then_some(replacement)
}

#[cfg(test)]
mod tests {
    use super::*;
    use language_model::{LanguageModelToolUse, LanguageModelToolUseInput};
    use serde_json::json;

    fn message(role: Role, content: Vec<MessageContent>) -> LanguageModelRequestMessage {
        LanguageModelRequestMessage {
            role,
            content,
            cache: false,
            reasoning_details: None,
        }
    }

    fn call(name: &str, id: &str, complete: bool) -> MessageContent {
        MessageContent::ToolUse(LanguageModelToolUse {
            id: id.into(),
            name: name.into(),
            raw_input: "{}".into(),
            input: LanguageModelToolUseInput::Json(json!({})),
            is_input_complete: complete,
            thought_signature: None,
        })
    }

    fn result(
        name: &str,
        id: &str,
        kind: Option<ToolResultReductionKind>,
        text: String,
    ) -> MessageContent {
        MessageContent::ToolResult(LanguageModelToolResult {
            loaded_tools: Vec::new(),
            tool_use_id: id.into(),
            tool_name: name.into(),
            is_error: false,
            content: vec![text.into()],
            output: None,
            reduction_kind: kind,
        })
    }

    fn test_request() -> LanguageModelRequest {
        let thinking = |text: &str| MessageContent::Thinking {
            text: text.into(),
            signature: None,
        };
        LanguageModelRequest {
            messages: vec![
                message(Role::System, vec!["Project instructions".into()]),
                message(Role::User, vec!["Original task and constraints".into()]),
                message(
                    Role::Assistant,
                    vec![
                        thinking("Obsolete reasoning"),
                        call("read_file", "file", true),
                        call("list_directory", "dir", true),
                        call("grep", "search", true),
                        call("terminal", "cmd", true),
                        call("read_file", "unknown", true),
                    ],
                ),
                message(
                    Role::User,
                    vec![
                        result(
                            "grep",
                            "search",
                            Some(ToolResultReductionKind::Search),
                            "🍋/workspace/find.rs\n".repeat(2000),
                        ),
                        result(
                            "read_file",
                            "file",
                            Some(ToolResultReductionKind::FileRead),
                            "Historical file\n".repeat(4000),
                        ),
                        result(
                            "list_directory",
                            "dir",
                            Some(ToolResultReductionKind::Directory),
                            "🐱/directory/entry\n".repeat(1000),
                        ),
                        result(
                            "terminal",
                            "cmd",
                            Some(ToolResultReductionKind::Terminal),
                            format!(
                                "Note: this command ran WITHOUT an OS sandbox.\n\nCommand \"cargo test\" failed with exit code 101.\n\n```\nstarted build\n{}\nerror: failed test resolution\n```",
                                "🍋".repeat(8000)
                            ),
                        ),
                        result(
                            "read_file",
                            "unknown",
                            None,
                            "Opaque external state".repeat(1000),
                        ),
                    ],
                ),
                message(Role::User, vec!["User correction".into()]),
                message(
                    Role::Assistant,
                    vec![
                        thinking("Signed history"),
                        MessageContent::Thinking {
                            text: "Signature-protected".into(),
                            signature: Some("sig".into()),
                        },
                    ],
                ),
                message(
                    Role::Assistant,
                    vec![
                        thinking("Pending reasoning"),
                        call("read_file", "pending", false),
                    ],
                ),
                message(
                    Role::Assistant,
                    vec![
                        thinking("Recent reasoning"),
                        call("read_file", "recent", true),
                    ],
                ),
                message(
                    Role::User,
                    vec![result(
                        "read_file",
                        "recent",
                        Some(ToolResultReductionKind::FileRead),
                        "Recent file".repeat(1000),
                    )],
                ),
                message(Role::User, vec!["Current task".into()]),
            ],
            ..Default::default()
        }
    }

    #[test]
    fn reduction_keeps_parallel_calls_status_and_protected_content() {
        let settings = ContextManagementSettings {
            protect_recent_messages: 2,
            ..Default::default()
        };
        let original = test_request();
        let mut request = original.clone();
        let mut context = ContextManager::default();
        let reasoning = context.reduce(
            &mut request,
            settings,
            ReductionStage::Reasoning,
            true,
            u64::MAX,
        );
        assert_eq!(reasoning.reasoning_messages, 1);
        let reconstructible = context.reduce(
            &mut request,
            settings,
            ReductionStage::Reconstructible,
            true,
            u64::MAX,
        );
        assert_eq!(
            (
                reconstructible.file_results,
                reconstructible.directory_results,
                reconstructible.search_results
            ),
            (1, 1, 1)
        );
        let terminal = context.reduce(
            &mut request,
            settings,
            ReductionStage::Terminal,
            true,
            u64::MAX,
        );
        assert_eq!(terminal.terminal_results, 1);

        assert_eq!(original.messages.len(), request.messages.len());
        assert_eq!(&request.messages[4..], &original.messages[4..]);
        assert_eq!(&request.messages[..2], &original.messages[..2]);
        assert_eq!(
            request.messages[2].content,
            original.messages[2].content[1..]
        );
        assert!(has_complete_tool_group(
            &request.messages[2],
            &request.messages[3]
        ));
        assert_eq!(
            request.messages[3].content[4],
            original.messages[3].content[4]
        );
        for part in request.messages[3].content.iter().take(4) {
            let MessageContent::ToolResult(result) = part else {
                panic!("expected tool result");
            };
            assert!(result.text_contents().starts_with(MARKER));
            assert_eq!(result.text_contents().matches(MARKER).count(), 1);
        }
        let terminal = request.messages[3].string_contents();
        for detail in [
            "WITHOUT an OS sandbox",
            "exit code 101",
            "started build",
            "error: failed test resolution",
            "Do not repeat",
        ] {
            assert!(terminal.contains(detail), "{detail}");
        }

        let reduced = request.clone();
        for stage in [
            ReductionStage::Reasoning,
            ReductionStage::Reconstructible,
            ReductionStage::Terminal,
        ] {
            assert_eq!(
                context
                    .reduce(&mut request, settings, stage, true, u64::MAX)
                    .bytes_saved,
                0
            );
        }
        assert_eq!(request, reduced);
        let mut rebuilt = original.clone();
        context.apply_retention(&mut rebuilt, settings, true, false);
        assert_eq!(rebuilt, request);
        let mut switched = original.clone();
        context.apply_retention(&mut switched, settings, false, false);
        assert_eq!(switched.messages[2], original.messages[2]);
        assert_eq!(switched.messages[3], rebuilt.messages[3]);

        let upgrade = context.reduce(
            &mut request,
            settings,
            ReductionStage::Emergency,
            true,
            u64::MAX,
        );
        assert_eq!(upgrade.terminal_results, 1);
        assert!(upgrade.bytes_saved > 0);
        context.apply_retention(&mut rebuilt, settings, true, false);
        assert_eq!(
            context
                .reduce(
                    &mut request,
                    settings,
                    ReductionStage::Emergency,
                    true,
                    u64::MAX
                )
                .bytes_saved,
            0
        );
        let mut fresh = original;
        context.apply_retention(&mut fresh, settings, true, false);
        assert_eq!(fresh, request);
    }

    #[test]
    fn opaque_and_incomplete_context_is_protected() {
        let settings = ContextManagementSettings {
            protect_recent_messages: 2,
            ..Default::default()
        };
        let mut request = test_request();
        let mut context = ContextManager::default();
        let saved = MessageContent::Compaction(CompactedContext::ProviderState(
            language_model::ProviderCompactionState::new(
                language_model::LanguageModelProviderId::new("other"),
                "state",
                "{}",
            ),
        ));
        request.messages[0].content.push(saved);
        let original = request.clone();
        assert_eq!(
            context
                .reduce(
                    &mut request,
                    settings,
                    ReductionStage::Emergency,
                    true,
                    u64::MAX
                )
                .bytes_saved,
            0
        );
        assert_eq!(request, original);
        request.messages[0].content.pop();
        request.messages[3].content.pop();
        let invalid = request.clone();
        assert_eq!(
            context
                .reduce(
                    &mut request,
                    settings,
                    ReductionStage::Emergency,
                    true,
                    u64::MAX
                )
                .bytes_saved,
            0
        );
        assert_eq!(
            context
                .reduce(
                    &mut request,
                    settings,
                    ReductionStage::Reasoning,
                    true,
                    u64::MAX
                )
                .bytes_saved,
            0
        );
        assert_eq!(request, invalid);
    }

    #[test]
    fn restored_request_can_be_reduced_again_and_small_results_stay_intact() {
        let settings = ContextManagementSettings {
            protect_recent_messages: 2,
            ..Default::default()
        };
        let mut request = test_request();
        request.messages[3].content[1] = result(
            "read_file",
            "file",
            Some(ToolResultReductionKind::FileRead),
            "One line".into(),
        );
        let persisted = serde_json::to_value(&request).unwrap();
        let mut restored: LanguageModelRequest = serde_json::from_value(persisted).unwrap();
        let mut context = ContextManager::default();
        let stats = context.reduce(
            &mut restored,
            settings,
            ReductionStage::Reconstructible,
            true,
            u64::MAX,
        );
        assert_eq!(stats.file_results, 0);
        assert_eq!(stats.search_results, 1);
        assert_eq!(
            restored.messages[3].content[1],
            request.messages[3].content[1]
        );
    }

    #[test]
    fn model_compaction_capabilities_preserve_required_prefixes() {
        let mut model = language_model::LanguageModel::new(
            "model".to_string().into(),
            "Model".to_string().into(),
            language_model::LanguageModelProviderId::new("other"),
            language_model::LanguageModelProviderName::new("other"),
            "other/model",
            98_304,
        );
        assert!(ContextManager::supports_model(&model));
        model.supports_explicit_compaction = true;
        assert!(!ContextManager::supports_model(&model));
        model.supports_explicit_compaction = false;
        model.prompt_compaction_strategy = PromptCompactionStrategy::PreserveRequestPrefix;
        assert!(!ContextManager::supports_model(&model));
    }
}
