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
    assert!(format!("{:#}", errors[0]).contains("2 consecutive attempts and 2 total attempts"));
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
            max_total_attempts: 2,
            ..Default::default()
        },
    )
    .await;

    for id in ["first", "second"] {
        test.fake
            .send_last_event(&test.model, LanguageModelCompletionEvent::MalformedToolCall);
        finish(&test, StopReason::ToolUse, cx);
        assert!(retry_instructions(&retry_request(&test)).contains("malformed"));

        test.fake
            .send_last_event(&test.model, tool_call(id, EchoTool::NAME, true));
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
                .contains("0 consecutive attempts and 2 total attempts")))
    );
}
