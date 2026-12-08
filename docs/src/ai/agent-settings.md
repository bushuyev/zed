---
title: Agent Settings - Zed
description: Map the AI settings pages to Zed AI setup for LLM providers, External Agents, MCP servers, and related settings.
---

# Agent Settings

Agent Settings live in the **AI** section of the Settings Editor, which configures model providers, External Agents, and MCP servers.
Open it with {#action agent::OpenSettings} (also available from the top-right menu in the [Agent Panel](./agent-panel.md)), which takes you straight to the AI page.
You can also reach the same page with {#action zed::OpenSettings} and selecting **AI** in the sidebar.

Within the AI page, LLM Providers, External Agents, and MCP Servers each open as their own sub-page under the **General** section.

| Surface         | Opens with                      | Use it for                                                                  |
| --------------- | ------------------------------- | --------------------------------------------------------------------------- |
| Settings Editor | {#action agent::OpenSettings}   | AI settings: LLM providers, External Agents, MCP servers, and related pages |
| Settings file   | {#action zed::OpenSettingsFile} | Direct JSON edits and settings not exposed in UI                            |

For general settings mechanics, see [Configuring Zed](../configuring-zed.md).

## LLM Providers {#llm-providers}

The `LLM Providers` section configures model providers for Zed AI features, including Zed Agent, Inline Assistant, Git commit generation, thread summaries, and similar model-backed features.

Use this section to:

- sign in to supported subscription-backed providers
- enter provider API keys
- add OpenAI-compatible providers
- remove providers

For the model-access paths and provider-specific setup, see [LLM Providers](./llm-providers.md).

## Feature-Specific Settings {#feature-specific-settings}

Some Zed AI features have their own model or prompt settings in `settings.json`, including:

- `agent.inline_assistant_model`
- `agent.commit_message_model`
- `agent.thread_summary_model`
- `agent.compaction_model`
- `agent.subagent_model`
- `agent.commit_message_instructions`
- `agent.inline_alternatives`

Use `agent.commit_message_instructions` for instructions that apply only to generated Git commit messages:

```json [settings]
{
  "agent": {
    "commit_message_instructions": "Use the Conventional Commits format: <type>(<scope>): <description>."
  }
}
```

For feature-specific model examples, see [Feature-specific Models](#feature-specific-models).

## Automatic Compaction {#automatic-compaction}

Zed Agent can automatically compact long threads before they reach the selected model's context window. Compaction summarizes earlier messages and keeps the conversation usable without starting a new thread.

Automatic compaction is enabled by default and runs when the thread reaches `90%` of the model's context window. You can change the threshold or disable automatic compaction in `settings.json`:

```json [settings]
{
  "agent": {
    "auto_compact": {
      "enabled": true,
      "threshold": "90%"
    }
  }
}
```

The `threshold` value can be one of:

| Value                           | Meaning                                                                        |
| ------------------------------- | ------------------------------------------------------------------------------ |
| Percentage string, like `90%`   | Compact when the thread uses that percentage of the model's context window.    |
| Positive integer, like `100000` | Compact after that many tokens have been used.                                 |
| Negative integer, like `-20000` | Compact once fewer than that many tokens remain in the model's context window. |

`0` is not a valid threshold. If the threshold is invalid, Zed falls back to `90%`.

You can compact a Zed Agent thread manually at any time by typing `/compact` in the Agent Panel message editor. For more on thread token usage and compaction behavior, see [Token Usage and Compaction](./agent-panel.md#token-usage).

### Automatic recovery {#automatic-recovery}

The built-in agent can retry interrupted responses and continue the same turn after malformed tool calls or a generation limit. It retains completed tool results and file edits. Incomplete invocations stay in the transcript with their recorded outcome, while the model gets a short instruction to continue using structured calls. A failed build, test, or command remains a tool result the agent can act on. Tool permissions and sandboxing apply to every new invocation.

When a generation ends normally with recognizable tool-call markup in its reasoning and produces neither an answer nor a structured tool call, Zed discards that generation and retries from the committed conversation. The first retry uses the same context and model. A second retry adds a temporary instruction to use the structured tool interface. If `allow_disable_thinking` is enabled and the model supports it, a third retry can disable thinking for that request. Successful compaction and previous tool results remain in place. Outside this recovery sequence, Zed logs empty replies and reasoning-only replies without recognizable markup at debug level.

Each turn starts with a full recovery budget. A retry costs one credit, and each set of three productive generations earns back one credit by default. A generation counts once when it commits a successful tool result or produces a usable final answer. Parallel results count together. Recent tool rounds with identical inputs and results, empty replies, and auxiliary requests such as compaction and title generation earn no credit.

Temporary provider failures and interrupted streams use cancellable backoff. Zed honors `Retry-After` when the requested delay fits the configured maximum. If it exceeds that maximum, the agent reports the failure and lets you resume later. Confirmed context exhaustion uses [context compaction](#llama-cpp-context-recovery) with its own limit and shares the turn’s recovery budget. If recovery stops, **Retry Generation** resumes from the committed conversation with a fresh budget.

All options are under `agent.auto_recover`.

| Setting                         | Default  | Effect                                                                                                                        |
| ------------------------------- | -------- | ----------------------------------------------------------------------------------------------------------------------------- |
| `enabled`                       | `true`   | Automatically retry recoverable failures, including context exhaustion if enabled in `auto_compact`.                          |
| `max_consecutive_failures`      | `3`      | Maximum recovery attempts without committed progress, shared across failure categories. Set `0` to prevent automatic retries. |
| `max_recovery_credits`          | `10`     | Starting and maximum number of recovery credits per turn. Set `0` to prevent automatic retries.                               |
| `progress_per_recovery_credit`  | `3`      | Productive generations required to restore one credit. Values below `1` are treated as `1`.                                   |
| `max_total_attempts`            | `null`   | Optional fixed cap on retries per turn. Explicit numeric values in existing settings still apply.                             |
| `recover_tool_calls`            | `true`   | Request a corrected invocation for malformed, incomplete, duplicate, or unknown tool calls.                                   |
| `recover_generation_exhaustion` | `true`   | Continue after a generation limit.                                                                                            |
| `recover_stream_errors`         | `true`   | Retry interrupted or invalid streams.                                                                                         |
| `recover_provider_errors`       | `true`   | Retry temporary HTTP and connection failures.                                                                                 |
| `allow_disable_thinking`        | `false`  | Allow a request-local thinking override after repeated malformed responses or generation limits when the model supports it.   |
| `initial_backoff_ms`            | `5000`   | Initial retry delay before jitter for provider and stream failures.                                                           |
| `max_backoff_ms`                | `30000`  | Maximum retry delay, including jitter and provider-requested waits.                                                           |
| `stream_idle_timeout_ms`        | `300000` | Time to wait for a request or stream without model events. Set `0` to disable the idle timeout.                               |
| `notify_on_recovery`            | `true`   | Show recovery progress in the agent panel.                                                                                    |

For a local model running unattended, you can increase the attempt limits and shorten the initial delay while keeping thinking at its normal setting.

```json
{
  "agent": {
    "auto_recover": {
      "enabled": true,
      "max_consecutive_failures": 5,
      "max_recovery_credits": 10,
      "progress_per_recovery_credit": 3,
      "max_total_attempts": null,
      "initial_backoff_ms": 1000,
      "max_backoff_ms": 30000,
      "allow_disable_thinking": false
    },
    "auto_compact": {
      "enabled": true,
      "threshold": "65%",
      "generation_headroom": 32768,
      "recover_on_context_exhaustion": true
    }
  }
}
```

### Preflight and recovery for llama.cpp {#llama-cpp-context-recovery}

Set `language_models.llama.cpp.auto_discover` to `false` to stop background model listing, capability probes, and model event connections. Models listed in `available_models` remain available for inference. If discovery is enabled and the endpoint returns HTTP 404, 405, or 501 for `/models/sse`, Zed continues without model event updates for that configuration.

The native llama.cpp provider counts the pending request before inference, including tool definitions and results. The server counts the formatted request through `POST /v1/chat/completions/input_tokens`. If that endpoint is unavailable, Zed uses a conservative local estimate. The effective context window is the smaller of the configured limit and the runtime per-slot capacity when the server reports it.

Zed uses a soft input budget to trigger proactive compaction and a hard input budget to reserve generation headroom and a safety margin. Before saving a managed summary, it counts the proposed next request and checks that the handoff makes meaningful room while keeping the latest user request verbatim. The original conversation remains in the transcript.

A length stop can mean the summary reached its output allowance while the context still has room. Zed retries with more concise instructions and can increase the allowance within the configured maximum and verified context. It accepts completed handoffs above the preferred length when the resulting request fits and makes meaningful room. It can split the input at complete message boundaries and retain productive drafts through transient errors. Empty summaries, tool calls, and strongly repetitive output are rejected. Refusals end compaction with an error.

If proactive compaction fails or reaches its attempt limit, Zed can keep working above the soft limit. It counts the capped continuation exactly and verifies that the request fits within the hard budget. The cooldown allows up to two bounded requests and ends sooner if the prompt grows materially or exceeds the hard budget. Confirmed context overflow requires a successful reduction before continuing. Compaction and context recovery preserve completed tool results.

These options are under `agent.auto_compact`:

| Setting                            | Default | Effect                                                                                                                                                                                              |
| ---------------------------------- | ------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `preflight_token_count`            | `null`  | Enables preflight automatically for native llama.cpp. Set `true` to opt another provider in or `false` to use the historical-usage trigger.                                                         |
| `generation_headroom`              | `null`  | Reserves one third of the window, up to 32,768 tokens, when omitted. This does not limit actual generation.                                                                                         |
| `safety_margin`                    | `null`  | Reserves up to 512 extra tokens, scaled for small contexts.                                                                                                                                         |
| `max_compaction_attempts`          | `4`     | Limits consecutive compaction operations, including failed operations. A managed operation may start up to 12 summary requests, with at most 24 across operations before regular inference resumes. |
| `incremental_compaction`           | `true`  | Allows smaller summary requests and bounded excerpts from oversized historical tool results. The full results stay in the transcript.                                                               |
| `compaction_target_summary_tokens` | `null`  | Targets up to 4,096 tokens per handoff, scaled to the history and model. Retries can request shorter handoffs.                                                                                      |
| `compaction_max_output_tokens`     | `null`  | Sets the maximum **generation** allowance, including reasoning tokens. When omitted, this is a quarter of the compaction model’s window, up to 8,192 tokens.                                        |
| `disable_compaction_thinking`      | `true`  | Turns reasoning off for preflight-managed compaction while leaving the thread's setting in effect for normal inference.                                                                             |
| `recover_on_context_exhaustion`    | `true`  | Compacts and resumes when the provider rejects the prompt for size or a length stop reaches the context boundary.                                                                                   |
| `max_recovery_attempts`            | `3`     | Limits consecutive recoveries. Set `0` to allow zero recovery attempts.                                                                                                                             |

Disabling automatic compaction leaves manual `/compact` available. With preflight enabled, Zed checks oversized prompts before sending them. Deterministic reduction is separately configurable.

For a 98,304-token llama.cpp slot, this configuration starts deterministic reduction at 49,152 input tokens and aims for 34,406. Semantic compaction starts at 63,898 tokens, and the hard input budget is 80,896 tokens. Replace the model name with your server's advertised alias.

```json [settings]
{
  "language_models": {
    "llama.cpp": {
      "api_url": "http://127.0.0.1:8080",
      "auto_discover": true,
      "context_window": 98304
    }
  },
  "agent": {
    "default_model": {
      "provider": "llama.cpp",
      "model": "qwen4-35b-a3b",
      "enable_thinking": true,
      "effort": "xhigh"
    },
    "compaction_model": {
      "provider": "llama.cpp",
      "model": "qwen4-35b-a3b"
    },
    "auto_compact": {
      "enabled": true,
      "threshold": "65%",
      "generation_headroom": 16384,
      "safety_margin": 1024,
      "compaction_target_summary_tokens": 4096,
      "compaction_max_output_tokens": 24576
    },
    "context_management": {
      "enabled": true,
      "reduction_threshold": "50%",
      "reduction_target": "35%",
      "protect_recent_messages": 12,
      "reduce_historical_reasoning": true,
      "emergency_reduction": true,
      "log_statistics": true
    }
  }
}
```

### Deterministic context reduction {#deterministic-context-reduction}

In the Settings Editor, search for `context_management` to opt in. Zed enables preflight counting for compatible models unless you explicitly disable `agent.auto_compact.preflight_token_count`. Provider-native compaction and models that require an intact request prefix keep their existing behavior.

Zed first omits eligible older unsigned reasoning when the provider supports omission. It can then replace large, completed file reads with a reference to the original invocation and shorten directory listings and search results. Terminal excerpts preserve the beginning and end, including any execution status printed by Zed. The tool calls, their IDs and arguments, and the full transcript remain available. Previously shortened tool results stay short while the thread is open. Reopening a thread builds a fresh view from its transcript. Results from older Zed builds without built-in-tool metadata, external tools, file edits, images, and ambiguous output formats retain their full contents.

The target is best effort. Zed requests a summary only when the pending request still crosses the semantic compaction threshold or needs recovery after context overflow. If a recoverable summary failure leaves the request above the hard budget, emergency reduction can shorten more historical results while retaining at least two recent conversation messages, their complete tool groups, and the latest assistant exchange. User instructions remain intact in all deterministic stages. Continued execution after failed compaction requires an exact count that leaves safe room for generation.

With deterministic reduction enabled, Zed caps each completion at the available context space, including reasoning tokens, and respects the model's independent output limit. The `xhigh` reasoning setting still applies to ordinary inference. The generation allowance shrinks or grows with the counted input. Providers without exact counts use estimates with an additional reserve.

| Setting under `agent.context_management` | Default | Effect                                                                                                      |
| ---------------------------------------- | ------- | ----------------------------------------------------------------------------------------------------------- |
| `enabled`                                | `false` | Enable deterministic reduction and context-aware generation bounds.                                         |
| `reduction_threshold`                    | `"50%"` | Start reducing above this percentage, or at the semantic threshold if lower.                                |
| `reduction_target`                       | `"35%"` | Aim for this percentage. It must be lower than the reduction threshold.                                     |
| `protect_recent_messages`                | `12`    | Protect recent conversation messages and their associated tool results.                                     |
| `reduce_historical_reasoning`            | `true`  | Allow eligible historical reasoning omission on native llama.cpp. Signed and opaque reasoning stays intact. |
| `emergency_reduction`                    | `true`  | Allow shorter excerpts and a smaller recent history window during recovery.                                 |
| `log_statistics`                         | `true`  | Log aggregate counts, timing, and cache usage under `agent_context`.                                        |

Use the `agent_context` and `agent_compaction` log targets together when evaluating a long session. Compare `input_before`, `input_after`, the count source, `count_requests`, `count_ms`, and `cached_input`. A reasoning reduction can save serialized bytes with zero token savings when the server's chat template already omits that history. Watch `total_avoided` and summary request starts alongside cache hits to see whether earlier reduction saves inference work.

## Compaction Model {#compaction-model}

By default, context compaction (both `/compact` and auto-compaction) uses the thread's currently selected model. Set `agent.compaction_model` to use a different model:

```json [settings]
{
  "agent": {
    "default_model": {
      "provider": "anthropic",
      "model": "claude-opus-4-6"
    },
    "compaction_model": {
      "provider": "anthropic",
      "model": "claude-sonnet-4-5"
    }
  }
}
```

**Notes:**

- With preflight enabled, the compaction model can have a smaller context window. It still needs room for at least one message group and its summary.

## External Agents {#external-agents}

The External Agents section configures ACP-integrated agents.

Use `Add Agent` to:

- `Install from Registry`
- `Add Custom Agent`

For setup details and support boundaries, see [External Agents](./external-agents.md).

## MCP Servers {#mcp-servers}

The `MCP Servers` page configures Model Context Protocol servers connected to Zed.

Use `Add Server` (in the page header) to:

- `Add Local Server`
- `Add Remote Server`
- `Install from Extensions`

Each configured server row exposes:

- a `Configure` (gear) button to edit the server
- an `Uninstall` (trash) button to remove it
- a toggle to enable or disable it

For MCP setup, auth, server status, and agent-path boundaries, see [MCP](./mcp.md).

## Related Configuration {#related-configuration}

Some AI settings are not configured on the AI settings pages:

| Task                                                         | Go to                                          |
| ------------------------------------------------------------ | ---------------------------------------------- |
| Choose which tools are available in a Zed Agent thread       | [Agent Profiles](./agent-profiles.md)          |
| Control whether tool calls are allowed, denied, or confirmed | [Tool Permissions](./tool-permissions.md)      |
| Configure reusable task instructions                         | [Skills](./skills.md)                          |
| Configure always-on personal or project instructions         | [Instructions](./instructions.md)              |
| Configure edit prediction providers                          | [Edit Prediction](./edit-prediction.md)        |
| Turn AI off                                                  | [AI Quick Start](./quick-start.md#turn-ai-off) |
| Edit raw settings JSON                                       | [Configuring Zed](../configuring-zed.md)       |

## Feature-Specific Models {#feature-specific-models}

Zed supports feature-specific model settings for Inline Assistant, Git commit generation, thread summaries, and subagents. Configure these in settings when you need a different model for a specific workflow.

See [LLM Providers](./llm-providers.md) for model access, and [All Settings](../reference/all-settings.md) for the complete settings reference.

### Subagent Models {#subagent-models}

By default, Zed Agent's subagents inherit the parent thread's model, thinking setting, reasoning effort, and speed. Set `agent.subagent_model` in `settings.json` to choose separate model, reasoning, and speed settings. You can override the model by asking the agent to use a specific model for a subagent. When that model matches the provider and model in `agent.subagent_model`, its `enable_thinking`, `effort`, and `speed` settings are preserved. This setting does not configure [External Agents](./external-agents.md).

Configure this setting with a `provider` and `model`. To choose a reasoning effort for a model that supports it, also set `enable_thinking` and `effort`:

```json [settings]
{
  "agent": {
    "subagent_model": {
      "effort": "low",
      "enable_thinking": true,
      "model": "claude-opus-4-6",
      "provider": "anthropic"
    }
  }
}
```

Choose an `effort` value supported by the selected model. Omitting `effort` from this object does not inherit the parent's effort. It leaves effort to the selected provider and model's default behavior. Omitting `enable_thinking` defaults to `false`, although models that cannot disable thinking still use it.

To find supported effort values:

1. Choose the target provider and model from the model selector in a new native Zed Agent thread, even if it is already selected, to save it as `agent.default_model`.
2. Enable thinking if it is off, then open the thinking effort menu. The "Change Thinking Effort" menu lists the model's supported levels. If the model offers no effort choices, omit `effort`.
3. Choose a level and read `agent.default_model.effort` in `settings.json` for the exact value to use in `agent.subagent_model.effort`.

These controls change the current thread. They also update `agent.default_model` when the thread uses the default model, and a matching favorite model, unless the thread is [thread-only](./agent-panel.md#changing-models). Restore your previous selections afterward if needed.

The optional `speed` field accepts `"fast"` or `"standard"`. It applies only to models that support fast mode. Omitting it from `agent.subagent_model` leaves speed unspecified rather than inheriting the parent's speed.

| Model Selection                                                                         | Settings Applied                                                                                                                                                            |
| --------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| No specific model requested, and `agent.subagent_model` is unset                        | Inherits the parent thread's current thinking, effort, and speed settings.                                                                                                  |
| No specific model requested, and `agent.subagent_model` is configured                   | Uses `enable_thinking`, `effort`, and `speed` from `agent.subagent_model`.                                                                                                  |
| Requested model matches the provider and model in `agent.subagent_model`                | Uses `enable_thinking`, `effort`, and `speed` from `agent.subagent_model`.                                                                                                  |
| Requested model differs from `agent.subagent_model`, or `agent.subagent_model` is unset | Uses matching `agent.default_model` settings. Without a match, enables thinking if supported, uses the model's default effort when available, and leaves speed unspecified. |

When using matching `agent.default_model` settings, unsupported or omitted `effort` falls back to the selected model's default effort, when available.

If the configured model is unavailable, subagents use the parent thread's model and its thinking, effort, and speed settings.

The agent can only request a model for a subagent, not a separate effort or speed. Requesting the parent's own model is not the same as requesting no specific model: the table's rules for requested models apply instead of inheriting the parent's current settings. Subagents with a requested or configured model do not follow later changes to the parent's model, reasoning, or speed settings. Resuming a subagent keeps its existing model, reasoning, and speed settings.

## Model Temperature {#model-temperature}

Most Zed AI features use the selected model's default generation behavior.
Use `agent.model_parameters` when you need to set a temperature for a provider,
a model, or a specific provider/model pair.

```json [settings]
{
  "agent": {
    "model_parameters": [
      {
        "provider": "anthropic",
        "model": "claude-sonnet-4-5",
        "temperature": 0.2
      }
    ]
  }
}
```

Zed checks matching entries from last to first. An entry can omit `provider` or
`model` to apply more broadly. For provider-specific model configuration such as
custom model entries, context windows, or gateway routing, see
[LLM Providers](./llm-providers.md) and the provider setup pages.

## Rules, Skills, and Instructions {#rules-skills-instructions}

Reusable Rules have been replaced by [Skills](./skills.md). Always-on Rules have moved to [Instructions](./instructions.md), including personal `AGENTS.md` and project instruction files.

Older builds or transitional UI may still refer to `Rules`. Use [Skills](./skills.md) for reusable task instructions and [Instructions](./instructions.md) for always-on context.
