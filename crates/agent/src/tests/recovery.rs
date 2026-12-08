use super::*;
use agent_settings::AutoRecoverSettings;
use pretty_assertions::assert_eq;

async fn start(
    cx: &mut TestAppContext,
    settings: AutoRecoverSettings,
) -> (ThreadTest, UnboundedReceiver<Result<ThreadEvent>>) {
    let test = setup(cx, TestModel::Fake).await;
    cx.update(|cx| {
        let mut agent = AgentSettings::get_global(cx).clone();
        agent.auto_recover = settings;
        agent.auto_generate_thread_titles = false;
        AgentSettings::override_global(agent, cx);
    });
    let events = test.thread.update(cx, |thread, cx| {
        thread.add_tool(EchoTool);
        thread
            .send(
                ClientUserMessageId::new(),
                ["Complete the original task"],
                cx,
            )
            .unwrap()
    });
    cx.run_until_parked();
    (test, events)
}

fn finish(test: &ThreadTest, reason: StopReason, cx: &mut TestAppContext) {
    test.fake
        .send_last_event(&test.model, LanguageModelCompletionEvent::Stop(reason));
    test.fake.end_last(&test.model);
    cx.run_until_parked();
}

fn retry_request(test: &ThreadTest) -> LanguageModelRequest {
    let mut pending = test.fake.pending_completions_for(&test.model);
    assert_eq!(pending.len(), 1);
    pending.pop().unwrap()
}

fn retry_instructions(request: &LanguageModelRequest) -> &str {
    request
        .messages
        .last()
        .unwrap()
        .content
        .iter()
        .find_map(|part| match part {
            MessageContent::Text(text) if text.starts_with("Agent recovery:") => {
                Some(text.as_str())
            }
            _ => None,
        })
        .expect("internal recovery instruction")
}

fn tool_call(id: &str, name: &str, complete: bool) -> LanguageModelCompletionEvent {
    LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
        id: id.into(),
        name: name.into(),
        raw_input: r#"{"text":"finished"}"#.into(),
        input: language_model::LanguageModelToolUseInput::Json(json!({"text":"finished"})),
        is_input_complete: complete,
        thought_signature: None,
    })
}

#[gpui::test]
async fn test_recovers_leaked_tool_closings_in_same_turn(cx: &mut TestAppContext) {
    let (test, mut events) = start(cx, AutoRecoverSettings::default()).await;
    let initial = retry_request(&test);
    assert!(initial.tools.iter().any(|tool| tool.name == EchoTool::NAME));
    let source = "bool VideoDecoder::next_frame(VideoFrame &out) {\nreturn false;\n</parameter>\n</function>\n</tool_call>";
    test.fake.send_last_text(&test.model, source);
    finish(&test, StopReason::EndTurn, cx);

    let retry = retry_request(&test);
    assert_eq!(retry.prompt_id, initial.prompt_id);
    assert!(!format!("{:?}", retry.messages).contains("</tool_call>"));
    assert!(retry_instructions(&retry).contains("structured tool interface"));
    test.thread.read_with(cx, |thread, _| {
        assert!(thread.to_markdown().contains(source))
    });

    test.fake
        .send_last_event(&test.model, tool_call("valid", EchoTool::NAME, true));
    finish(&test, StopReason::ToolUse, cx);
    let subsequent = retry_request(&test);
    assert!(subsequent.messages.iter().flat_map(|message| &message.content).any(|part| {
        matches!(part, MessageContent::ToolResult(result) if result.tool_use_id == "valid".into() && !result.is_error)
    }));
    test.fake.send_last_text(&test.model, "Completed");
    finish(&test, StopReason::EndTurn, cx);
    let events = events.by_ref().collect::<Vec<_>>().await;
    test.thread.read_with(cx, |thread, _| {
        assert_eq!(thread.to_markdown().matches("## User\n").count(), 1);
    });
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Ok(ThreadEvent::Retry(_))))
            .count(),
        1
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Ok(ThreadEvent::Stop(acp_v2::StopReason::EndTurn))))
    );
}

#[gpui::test]
async fn test_balanced_protocol_example_completes_without_retry(cx: &mut TestAppContext) {
    let (test, events) = start(cx, AutoRecoverSettings::default()).await;
    test.fake.send_last_text(&test.model, "Example:\n```xml\n<tool_call><function><parameter>abc</parameter></function></tool_call>\n```");
    finish(&test, StopReason::EndTurn, cx);
    assert!(test.fake.pending_completions_for(&test.model).is_empty());
    assert!(
        events
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .all(|event| event.is_ok_and(|event| !matches!(event, ThreadEvent::Retry(_))))
    );
}

#[gpui::test]
async fn test_generation_limit_preserves_tool_result_and_discards_partial_call(
    cx: &mut TestAppContext,
) {
    let (test, events) = start(cx, AutoRecoverSettings::default()).await;
    test.fake
        .send_last_event(&test.model, tool_call("done", EchoTool::NAME, true));
    test.fake
        .send_last_event(&test.model, tool_call("done", EchoTool::NAME, true));
    test.fake
        .send_last_event(&test.model, tool_call("partial", EchoTool::NAME, false));
    finish(&test, StopReason::MaxTokens, cx);
    let retry = retry_request(&test);
    assert!(retry_instructions(&retry).contains("generation token limit"));
    let parts = retry
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .collect::<Vec<_>>();
    assert_eq!(parts.iter().filter(|part| matches!(part, MessageContent::ToolResult(result) if result.tool_use_id == "done".into() && !result.is_error)).count(), 1);
    assert!(
        !parts.iter().any(
            |part| matches!(part, MessageContent::ToolUse(call) if call.id == "partial".into())
        )
    );
    test.fake.send_last_text(&test.model, "Completed");
    finish(&test, StopReason::EndTurn, cx);
    let events = events.collect::<Vec<_>>().await;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event,
                Ok(ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(update)))
                    if update.status == MaybeUndefined::Value(acp_v2::ToolCallStatus::Completed)
            ))
            .count(),
        1
    );
}

#[gpui::test]
async fn test_malformed_and_unknown_tool_calls_get_bounded_corrections(cx: &mut TestAppContext) {
    let (test, events) = start(
        cx,
        AutoRecoverSettings {
            max_consecutive_failures: 2,
            ..Default::default()
        },
    )
    .await;
    test.fake.send_last_event(
        &test.model,
        LanguageModelCompletionEvent::ToolUseJsonParseError {
            id: "invalid".into(),
            tool_name: EchoTool::NAME.into(),
            raw_input: "{broken".into(),
            json_parse_error: "Invalid JSON".into(),
        },
    );
    finish(&test, StopReason::ToolUse, cx);
    let request = retry_request(&test);
    assert!(retry_instructions(&request).contains("malformed"));
    assert!(!format!("{:?}", request.messages).contains("{broken"));

    test.fake
        .send_last_event(&test.model, tool_call("unknown", "no_such_tool", true));
    finish(&test, StopReason::ToolUse, cx);
    let request = retry_request(&test);
    assert!(retry_instructions(&request).contains("tool that is unavailable"));
    assert!(retry_instructions(&request).contains("smallest useful next step"));

    test.fake
        .send_last_event(&test.model, tool_call("", EchoTool::NAME, true));
    finish(&test, StopReason::ToolUse, cx);
    let errors = events
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .filter_map(Result::err)
        .collect::<Vec<_>>();
    assert_eq!(errors.len(), 1);
    assert!(
        format!("{:#}", errors[0]).contains("2 consecutive attempts without meaningful progress")
    );
    assert!(test.fake.pending_completions_for(&test.model).is_empty());
}

#[gpui::test]
async fn test_provider_backoff_honors_retry_after_and_can_be_cancelled(cx: &mut TestAppContext) {
    let (test, mut events) = start(cx, AutoRecoverSettings::default()).await;
    test.fake.send_last_error(
        &test.model,
        LanguageModelCompletionError::from_http_status(
            LanguageModelProviderName::new("local"),
            http_client::StatusCode::TOO_MANY_REQUESTS,
            "rate limited".into(),
            Some(Duration::from_secs(8)),
        ),
    );
    test.fake.end_last(&test.model);
    cx.run_until_parked();
    let mut retry = None;
    while let Some(Some(Ok(event))) = events.next().now_or_never() {
        if let ThreadEvent::Retry(status) = event {
            retry = Some(status);
        }
    }
    assert_eq!(retry.unwrap().duration, Duration::from_secs(8));
    cx.executor().advance_clock(Duration::from_secs(7));
    cx.run_until_parked();
    assert!(test.fake.pending_completions_for(&test.model).is_empty());
    test.thread.update(cx, |thread, cx| thread.cancel(cx)).await;
    cx.executor().advance_clock(Duration::from_secs(10));
    cx.run_until_parked();
    assert!(test.fake.pending_completions_for(&test.model).is_empty());
}

#[gpui::test]
async fn test_interrupted_stream_retries_but_permanent_auth_error_does_not(
    cx: &mut TestAppContext,
) {
    let (test, events) = start(
        cx,
        AutoRecoverSettings {
            initial_backoff: Duration::from_millis(10),
            ..Default::default()
        },
    )
    .await;
    test.fake.send_last_text(&test.model, "Partial response");
    test.fake.send_last_error(
        &test.model,
        LanguageModelCompletionError::StreamEndedUnexpectedly {
            provider: LanguageModelProviderName::new("local"),
        },
    );
    test.fake.end_last(&test.model);
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(20));
    cx.run_until_parked();
    assert!(retry_instructions(&retry_request(&test)).contains("connection error"));

    test.fake.send_last_error(
        &test.model,
        LanguageModelCompletionError::from_http_status(
            LanguageModelProviderName::new("local"),
            http_client::StatusCode::UNAUTHORIZED,
            "invalid credentials".into(),
            None,
        ),
    );
    test.fake.end_last(&test.model);
    cx.run_until_parked();
    let events = events.collect::<Vec<_>>().await;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Ok(ThreadEvent::Retry(_))))
            .count(),
        1
    );
    assert!(events.iter().any(|event| {
        event
            .as_ref()
            .is_err_and(|error| error.to_string() == "invalid credentials")
    }));
}

#[gpui::test]
async fn test_disabled_recovery_keeps_generation_limit_error(cx: &mut TestAppContext) {
    let (test, events) = start(
        cx,
        AutoRecoverSettings {
            enabled: false,
            ..Default::default()
        },
    )
    .await;
    test.fake
        .send_last_text(&test.model, "Interrupted ordinary text");
    finish(&test, StopReason::MaxTokens, cx);
    assert!(test.fake.pending_completions_for(&test.model).is_empty());
    let events = events.collect::<Vec<_>>().await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Ok(ThreadEvent::Stop(acp_v2::StopReason::MaxTokens))))
    );
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, Ok(ThreadEvent::Retry(_))))
    );
}

#[gpui::test]
async fn test_idle_stream_recovers_and_continues_ordinary_text_after_length(
    cx: &mut TestAppContext,
) {
    let (test, events) = start(
        cx,
        AutoRecoverSettings {
            stream_idle_timeout: Some(Duration::from_millis(100)),
            initial_backoff: Duration::from_millis(10),
            ..Default::default()
        },
    )
    .await;
    cx.executor().advance_clock(Duration::from_millis(100));
    cx.run_until_parked();
    assert!(
        test.fake
            .is_stream_closed(&test.model, &retry_request(&test))
    );
    test.fake.end_last(&test.model);
    cx.executor().advance_clock(Duration::from_millis(20));
    cx.run_until_parked();
    assert!(retry_instructions(&retry_request(&test)).contains("connection error"));

    test.fake
        .send_last_text(&test.model, "This is the start of the response");
    finish(&test, StopReason::MaxTokens, cx);
    let request = retry_request(&test);
    assert!(retry_instructions(&request).contains("generation token limit"));
    assert!(request.messages.iter().flat_map(|message| &message.content).any(|part| {
        matches!(part, MessageContent::Text(text) if text == "This is the start of the response")
    }));
    test.fake
        .send_last_text(&test.model, "Finished the response");
    finish(&test, StopReason::EndTurn, cx);
    assert!(
        events
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .any(|event| matches!(event, Ok(ThreadEvent::Stop(acp_v2::StopReason::EndTurn))))
    );
}

#[gpui::test]
async fn test_successful_tool_resets_consecutive_but_not_total_recovery_limit(
    cx: &mut TestAppContext,
) {
    let (test, events) = start(
        cx,
        AutoRecoverSettings {
            max_consecutive_failures: 1,
            max_total_attempts: Some(2),
            ..Default::default()
        },
    )
    .await;

    for id in ["first", "second"] {
        test.fake
            .send_last_event(&test.model, LanguageModelCompletionEvent::MalformedToolCall);
        finish(&test, StopReason::ToolUse, cx);
        assert!(retry_instructions(&retry_request(&test)).contains("malformed"));

        test.fake.send_last_event(&test.model, productive_echo(id));
        finish(&test, StopReason::ToolUse, cx);
        assert!(retry_request(&test).messages.iter().flat_map(|message| &message.content).any(|part| {
            matches!(part, MessageContent::ToolResult(result) if result.tool_use_id == id.into() && !result.is_error)
        }));
    }
    test.fake
        .send_last_event(&test.model, LanguageModelCompletionEvent::MalformedToolCall);
    finish(&test, StopReason::ToolUse, cx);
    let events = events.collect::<Vec<_>>().await;
    let attempts = events
        .iter()
        .filter_map(|event| match event {
            Ok(ThreadEvent::Retry(status)) => Some(status.attempt),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(attempts, [1, 1]);
    assert!(
        events
            .iter()
            .any(|event| event.as_ref().is_err_and(|error| error
                .to_string()
                .contains("configured lifetime limit of 2 total attempts")))
    );
}

const REASONING_TOOL_MARKUP: &str = "I should use a tool.<tool_call>\n<function=echo>\n<parameter=text>finish</parameter>\n</function>\n</tool_call>";

fn send_reasoning(test: &ThreadTest, reasoning: &str) {
    test.fake.send_last_event(
        &test.model,
        LanguageModelCompletionEvent::Thinking {
            text: reasoning.to_owned(),
            signature: None,
        },
    );
}

#[gpui::test]
async fn test_reasoning_only_recovery_handles_fragments_and_multiple_calls(
    cx: &mut TestAppContext,
) {
    let (test, events) = start(cx, AutoRecoverSettings::default()).await;
    let original = retry_request(&test);
    send_reasoning(&test, REASONING_TOOL_MARKUP);
    test.fake.send_last_event(
        &test.model,
        LanguageModelCompletionEvent::StartMessage {
            message_id: "another-reasoning-message".into(),
        },
    );
    cx.run_until_parked();
    let during_generation = test
        .thread
        .read_with(cx, |thread, cx| thread.to_db(cx))
        .await;
    assert!(!during_generation.to_markdown().contains("<tool_call>"));
    for chunk in ["I need to inspect it.<tool_", "call><func", "tion=echo>"] {
        send_reasoning(&test, chunk);
        cx.run_until_parked();
    }
    test.fake.send_last_text(&test.model, " \n");
    finish(&test, StopReason::EndTurn, cx);

    let retry = retry_request(&test);
    assert_eq!(retry, original);
    test.fake
        .send_last_event(&test.model, tool_call("valid", EchoTool::NAME, true));
    finish(&test, StopReason::ToolUse, cx);
    let subsequent = retry_request(&test);
    assert!(subsequent.messages.iter().flat_map(|message| &message.content).any(|part| {
        matches!(part, MessageContent::ToolResult(result) if result.tool_use_id == "valid".into() && !result.is_error)
    }));
    test.fake.send_last_text(&test.model, "Done");
    finish(&test, StopReason::EndTurn, cx);
    let events = events.collect::<Vec<_>>().await;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Ok(ThreadEvent::GenerationDiscarded)))
            .count(),
        1
    );
    assert_eq!(events.iter().filter(|event| matches!(event, Ok(ThreadEvent::Retry(status)) if status.attempt == 1 && status.max_attempts == 2)).count(), 1);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event,
                Ok(ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(update)))
                    if update.status == MaybeUndefined::Value(acp_v2::ToolCallStatus::Completed)
            ))
            .count(),
        1
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Ok(ThreadEvent::RetryCompleted)))
    );
    test.thread.read_with(cx, |thread, _| {
        assert!(!thread.to_markdown().contains("<tool_call>"));
        assert!(thread.to_markdown().contains("Done"));
    });
}

#[gpui::test]
async fn test_reasoning_only_recovery_keeps_prior_tool_results_and_intent(cx: &mut TestAppContext) {
    let (test, events) = start(cx, AutoRecoverSettings::default()).await;
    test.fake
        .send_last_event(&test.model, tool_call("completed", EchoTool::NAME, true));
    finish(&test, StopReason::ToolUse, cx);
    let original = retry_request(&test);
    assert_eq!(original.intent, Some(CompletionIntent::ToolResults));
    send_reasoning(&test, REASONING_TOOL_MARKUP);
    finish(&test, StopReason::EndTurn, cx);
    assert_eq!(retry_request(&test), original);
    test.fake.send_last_text(&test.model, "Done");
    finish(&test, StopReason::EndTurn, cx);
    assert_eq!(
        events
            .collect::<Vec<_>>()
            .await
            .iter()
            .filter(|event| matches!(event,
                Ok(ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(update)))
                    if update.status == MaybeUndefined::Value(acp_v2::ToolCallStatus::Completed)
            ))
            .count(),
        1
    );
}

#[gpui::test]
async fn test_reasoning_markup_with_structured_call_uses_normal_tool_path(cx: &mut TestAppContext) {
    let (test, events) = start(cx, AutoRecoverSettings::default()).await;
    test.fake
        .send_last_event(&test.model, tool_call("dispatched", EchoTool::NAME, true));
    send_reasoning(&test, "<tool_call><function=echo>");
    finish(&test, StopReason::EndTurn, cx);
    let request = retry_request(&test);
    assert_eq!(request.intent, Some(CompletionIntent::ToolResults));
    assert!(request.messages.iter().flat_map(|message| &message.content).any(|part| {
        matches!(part, MessageContent::ToolResult(result) if result.tool_use_id == "dispatched".into() && !result.is_error)
    }));
    test.fake.send_last_text(&test.model, "Done");
    finish(&test, StopReason::EndTurn, cx);
    let events = events.collect::<Vec<_>>().await;
    assert!(events.iter().all(|event| !matches!(
        event,
        Ok(ThreadEvent::Retry(_) | ThreadEvent::GenerationDiscarded)
    )));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event,
                Ok(ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(update)))
                    if update.status == MaybeUndefined::Value(acp_v2::ToolCallStatus::Completed)
            ))
            .count(),
        1
    );
}

#[gpui::test]
async fn test_reasoning_markup_with_an_answer_completes_normally(cx: &mut TestAppContext) {
    let (test, events) = start(cx, AutoRecoverSettings::default()).await;
    send_reasoning(&test, "<tool_call><function=echo>");
    test.fake.send_last_text(
        &test.model,
        "The syntax is:\n```xml\n<tool_call><function=echo></function></tool_call>\n```",
    );
    finish(&test, StopReason::EndTurn, cx);
    assert!(test.fake.pending_completions_for(&test.model).is_empty());
    assert!(events.collect::<Vec<_>>().await.into_iter().all(|event| {
        event.is_ok_and(|event| {
            !matches!(
                event,
                ThreadEvent::Retry(_) | ThreadEvent::GenerationDiscarded
            )
        })
    }));
}

#[gpui::test]
async fn test_reasoning_only_recovery_exhausts_two_retries_then_resumes_from_saved_history(
    cx: &mut TestAppContext,
) {
    let (test, events) = start(cx, AutoRecoverSettings::default()).await;
    let original = retry_request(&test);
    for attempt in 0..3 {
        send_reasoning(&test, REASONING_TOOL_MARKUP);
        finish(&test, StopReason::EndTurn, cx);
        if attempt == 0 {
            assert_eq!(retry_request(&test), original);
        } else if attempt == 1 {
            let retry = retry_request(&test);
            assert!(retry_instructions(&retry).contains("ended without a usable answer"));
            assert_eq!(retry.thinking_allowed, original.thinking_allowed);
            assert_eq!(retry.thinking_effort, original.thinking_effort);
            assert_eq!(
                retry.messages.get(..original.messages.len()),
                Some(original.messages.as_slice())
            );
        }
    }
    assert!(test.fake.pending_completions_for(&test.model).is_empty());
    let events = events.collect::<Vec<_>>().await;
    assert!(events.iter().any(|event| {
        event
            .as_ref()
            .is_err_and(|error| error.to_string().contains("after 2 retries"))
    }));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Ok(ThreadEvent::Stop(acp_v2::StopReason::EndTurn))))
    );
    let db_thread = test
        .thread
        .read_with(cx, |thread, cx| thread.to_db(cx))
        .await;
    let db_thread = serde_json::from_slice(&serde_json::to_vec(&db_thread).unwrap()).unwrap();
    let restored = cx.update(|cx| {
        let thread = test.thread.read(cx);
        let project = thread.project.clone();
        let context_server_registry = thread.context_server_registry.clone();
        let templates = thread.templates.clone();
        cx.new(|cx| {
            Thread::from_db(
                acp_v2::SessionId::new("reasoning-recovery-restored"),
                db_thread,
                project,
                test.project_context.clone(),
                context_server_registry,
                templates,
                cx,
            )
        })
    });
    restored.read_with(cx, |thread, _| {
        let transcript = thread.to_markdown();
        assert!(transcript.contains("Complete the original task"));
        assert!(!transcript.contains("<tool_call>"));
        assert!(!transcript.contains("Agent recovery:"));
    });
    let results = restored.update(cx, |thread, cx| thread.resume(cx).unwrap());
    cx.run_until_parked();
    let resumed = retry_request(&test);
    assert!(
        !resumed
            .messages
            .iter()
            .any(|message| message.string_contents().contains("<tool_call>"))
    );
    test.fake.send_last_text(&test.model, "Resumed");
    finish(&test, StopReason::EndTurn, cx);
    assert!(
        results
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .any(|event| matches!(event, Ok(ThreadEvent::Stop(acp_v2::StopReason::EndTurn))))
    );
}

#[gpui::test]
async fn test_reasoning_only_recovery_respects_disabled_policy(cx: &mut TestAppContext) {
    let (test, events) = start(
        cx,
        AutoRecoverSettings {
            recover_tool_calls: false,
            ..Default::default()
        },
    )
    .await;
    send_reasoning(&test, REASONING_TOOL_MARKUP);
    finish(&test, StopReason::EndTurn, cx);
    assert!(test.fake.pending_completions_for(&test.model).is_empty());
    assert!(events.collect::<Vec<_>>().await.into_iter().any(|event| {
        event.is_err_and(|error| error.to_string().contains("Automatic recovery is disabled"))
    }));
    test.thread.read_with(cx, |thread, _| {
        assert!(!thread.to_markdown().contains("<tool_call>"))
    });
}

#[gpui::test]
async fn test_reasoning_only_recovery_stops_on_cancellation(cx: &mut TestAppContext) {
    let (test, events) = start(cx, AutoRecoverSettings::default()).await;
    let interrupted = retry_request(&test);
    send_reasoning(&test, REASONING_TOOL_MARKUP);
    cx.run_until_parked();
    test.thread.update(cx, |thread, cx| thread.cancel(cx)).await;
    assert!(
        events
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .all(|event| !matches!(event, Ok(ThreadEvent::Retry(_))))
    );
    assert!(test.fake.is_stream_closed(&test.model, &interrupted));
    test.fake.end_last(&test.model);
    assert!(test.fake.pending_completions_for(&test.model).is_empty());
}

#[gpui::test]
async fn test_reasoning_only_recovery_treats_an_empty_retry_as_unusable(cx: &mut TestAppContext) {
    let (test, events) = start(cx, AutoRecoverSettings::default()).await;
    send_reasoning(&test, REASONING_TOOL_MARKUP);
    finish(&test, StopReason::EndTurn, cx);

    finish(&test, StopReason::EndTurn, cx);
    let retry = retry_request(&test);
    assert!(retry_instructions(&retry).contains("ended without a usable answer"));
    test.fake.send_last_text(&test.model, "Done");
    finish(&test, StopReason::EndTurn, cx);

    let events = events.collect::<Vec<_>>().await;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Ok(ThreadEvent::Retry(_))))
            .count(),
        2
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Ok(ThreadEvent::Stop(acp_v2::StopReason::EndTurn))))
    );
}

#[gpui::test]
async fn test_reasoning_only_recovery_preserves_a_changed_checkpoint(cx: &mut TestAppContext) {
    let (test, events) = start(cx, AutoRecoverSettings::default()).await;
    send_reasoning(&test, REASONING_TOOL_MARKUP);
    cx.run_until_parked();
    test.thread.update(cx, |thread, cx| {
        let id = thread.last_user_message_id().unwrap();
        thread.upsert_user_message(id, Arc::from(["Updated user instructions".into()]), cx);
    });
    finish(&test, StopReason::EndTurn, cx);
    assert!(test.fake.pending_completions_for(&test.model).is_empty());
    assert!(events.collect::<Vec<_>>().await.into_iter().any(|event| {
        event.is_err_and(|error| {
            error
                .to_string()
                .contains("thread changed during generation")
        })
    }));
    test.thread.read_with(cx, |thread, _| {
        let transcript = thread.to_markdown();
        assert!(transcript.contains("Updated user instructions"));
        assert!(!transcript.contains("<tool_call>"));
    });
}

#[gpui::test]
async fn test_reasoning_only_recovery_leaves_compaction_validation_to_its_own_path(
    cx: &mut TestAppContext,
) {
    let (test, events) = start(cx, AutoRecoverSettings::default()).await;
    test.fake
        .send_last_text(&test.model, "This is the completed first step.");
    finish(&test, StopReason::EndTurn, cx);
    let events = events.collect::<Vec<_>>().await;
    assert!(events.into_iter().all(|event| event.is_ok()));

    let events = test.thread.update(cx, |thread, cx| {
        thread.compact(ClientUserMessageId::new(), cx).unwrap()
    });
    cx.run_until_parked();
    assert_eq!(
        retry_request(&test).intent,
        Some(CompletionIntent::ThreadContextSummarization)
    );
    send_reasoning(&test, REASONING_TOOL_MARKUP);
    finish(&test, StopReason::EndTurn, cx);
    assert!(test.fake.pending_completions_for(&test.model).is_empty());
    let events = events.collect::<Vec<_>>().await;
    assert!(
        events
            .iter()
            .any(|event| event.as_ref().is_err_and(|error| {
                format!("{error:#}").contains("Compaction produced an empty summary")
            }))
    );
    assert!(events.iter().all(|event| !matches!(
        event,
        Ok(ThreadEvent::GenerationDiscarded | ThreadEvent::Retry(_) | ThreadEvent::RetryCompleted)
    )));
}

fn productive_echo(step: &str) -> LanguageModelCompletionEvent {
    let input = json!({"text": step});
    LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
        id: step.to_owned().into(),
        name: EchoTool::NAME.into(),
        raw_input: input.to_string(),
        input: language_model::LanguageModelToolUseInput::Json(input),
        is_input_complete: true,
        thought_signature: None,
    })
}

#[gpui::test]
async fn test_long_turn_replenishes_credits_past_ten_recoveries(cx: &mut TestAppContext) {
    let (test, events) = start(cx, AutoRecoverSettings::default()).await;
    for step in 0..200 {
        if step < 180 && step % 6 == 0 {
            let original = retry_request(&test);
            send_reasoning(&test, REASONING_TOOL_MARKUP);
            finish(&test, StopReason::EndTurn, cx);
            assert_eq!(retry_request(&test), original, "at step {step}");
        }
        test.fake
            .send_last_event(&test.model, productive_echo(&format!("step-{step}")));
        finish(&test, StopReason::ToolUse, cx);
    }
    test.fake.send_last_text(&test.model, "Completed all steps");
    finish(&test, StopReason::EndTurn, cx);
    let events = events.collect::<Vec<_>>().await;
    assert!(events.iter().all(Result::is_ok));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Ok(ThreadEvent::Retry(_))))
            .count(),
        30
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event,
                Ok(ThreadEvent::ToolCallUpdate(acp_thread::ToolCallUpdate::V2(update)))
                    if update.status == MaybeUndefined::Value(acp_v2::ToolCallStatus::Completed)
            ))
            .count(),
        200
    );
}

#[gpui::test]
async fn test_parallel_results_only_earn_one_progress_event(cx: &mut TestAppContext) {
    let (test, events) = start(
        cx,
        AutoRecoverSettings {
            max_recovery_credits: 1,
            ..Default::default()
        },
    )
    .await;
    send_reasoning(&test, REASONING_TOOL_MARKUP);
    finish(&test, StopReason::EndTurn, cx);
    for step in ["first", "second", "third"] {
        test.fake
            .send_last_event(&test.model, productive_echo(step));
    }
    finish(&test, StopReason::ToolUse, cx);
    send_reasoning(&test, REASONING_TOOL_MARKUP);
    finish(&test, StopReason::EndTurn, cx);
    assert!(test.fake.pending_completions_for(&test.model).is_empty());
    assert!(events.collect::<Vec<_>>().await.iter().any(|event| {
        event
            .as_ref()
            .is_err_and(|error| error.to_string().contains("Recovery credits ran out"))
    }));
}

#[gpui::test]
async fn test_reasoning_override_only_applies_to_the_third_retry(cx: &mut TestAppContext) {
    let (test, events) = start(
        cx,
        AutoRecoverSettings {
            allow_disable_thinking: true,
            ..Default::default()
        },
    )
    .await;
    // Restart explicitly so thinking is enabled on the original generation.
    let original = retry_request(&test);
    test.thread.update(cx, |thread, cx| thread.cancel(cx)).await;
    assert!(test.fake.is_stream_closed(&test.model, &original));
    test.fake.end_last(&test.model);
    drop(events);
    let events = test.thread.update(cx, |thread, cx| {
        thread.set_thinking_enabled(true, cx);
        thread.resume(cx).unwrap()
    });
    cx.run_until_parked();
    assert!(retry_request(&test).thinking_allowed);
    for attempt in 1..=3 {
        send_reasoning(&test, REASONING_TOOL_MARKUP);
        finish(&test, StopReason::EndTurn, cx);
        let retry = retry_request(&test);
        assert_eq!(retry.thinking_allowed, attempt < 3);
    }
    test.fake
        .send_last_event(&test.model, productive_echo("recovered-step"));
    finish(&test, StopReason::ToolUse, cx);
    let request = retry_request(&test);
    assert!(request.thinking_allowed);
    assert!(
        request
            .messages
            .iter()
            .all(|message| !message.string_contents().contains("Agent recovery:"))
    );
    test.fake.send_last_text(&test.model, "Done");
    finish(&test, StopReason::EndTurn, cx);
    assert!(events.collect::<Vec<_>>().await.iter().all(Result::is_ok));
}
