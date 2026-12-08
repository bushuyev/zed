# Zed and language server forks

| Fork | Features | Patched branch |
| --- | --- | --- |
| [Zed](https://github.com/bushuyev/zed) | Adds workspace-wide edit navigation, persistent Call and Type Hierarchy tabs, and Change Signature with a multi-file preview. It also adds Project Panel filtering, manual Git refresh, and a three-way merge editor with Git operation continuation. | [`main_patched`](https://github.com/bushuyev/zed/tree/main_patched) |
| [LLVM](https://github.com/bushuyev/llvm-project) | Implements C++ Change Signature in clangd. It updates resolved declarations, definitions, and call sites across files, including supported overloads and virtual methods. Clangd checks the proposed edits for compiler errors and can return a preview with diagnostics when **Force** is requested. | [`main_patched`](https://github.com/bushuyev/llvm-project/tree/main_patched) |
| [rust-analyzer](https://github.com/bushuyev/rust-analyzer) | Implements Rust Change Signature for functions, methods, and supported trait methods. It updates resolved declarations, implementations, and call sites across files. | [`master_patched`](https://github.com/bushuyev/rust-analyzer/tree/master_patched) |
| [clangd companion repository](https://github.com/bushuyev/clangd) | Holds clangd’s release infrastructure and issue tracker. The C++ refactoring implementation lives in the LLVM fork. | [`master_patched`](https://github.com/bushuyev/clangd/tree/master_patched) |

Change Signature pairs the Zed fork with clangd built from the LLVM fork for C++, or with the rust-analyzer fork for Rust. Both servers support adding, removing, reordering, renaming, and changing parameter types, as well as changing return types in supported signatures. See the [Change Signature guide](docs/src/development/change-signature.md) for local build and editor setup instructions.

Hierarchy results use the language server’s standard LSP support. See the Hierarchy Results section of [Finding and Navigating](docs/src/finding-navigating.md) for commands and keyboard navigation.

Edit history reopens closed source files and tracks edits made through multibuffers. Use **Show Edit History** to filter and preview recent edits in a picker. See the Edit History section of [Finding and Navigating](docs/src/finding-navigating.md#edit-history) for shortcuts and commands.

Use **Git: Refresh Status** for a stale repository or **Git: Force Reload** to reconcile local worktrees, repository discovery, and Git diff bases. See [Refreshing Git state](docs/src/git.md#refreshing-git-state).

Press `?` in the Project Panel to filter file and directory names across visible worktrees, including collapsed folders. Matches stay in the tree, and the filter supports relative paths, fuzzy matching, and regular expressions. Use the arrow keys or `Ctrl+J` and `Ctrl+K` to move between matches, `Enter` to open or reveal an entry, and `Escape` to restore the original tree. See [Filter files and directories](docs/src/project-panel.md#filter-files-and-directories).

Open the **three-way merge editor** from the Git Panel or Project Diff to compare Ours and Theirs with an editable Result. The panes scroll together, and **Show Base** displays the common ancestor. Resolve conflicts region by region, combine compatible line and token changes automatically, or edit the result in Vim mode. Undo and redo also restore conflict resolution state.

**Mark as Resolved** saves and stages the file. After the last conflict is staged, Zed offers to continue the merge, rebase, cherry-pick, or revert in the trusted local repository. The Git Panel keeps **Continue** available after the merge editor closes, and Git can open its commit message in Zed for editing. See [Three-way merge editor](docs/src/git.md#three-way-merge-editor).
The Agent counts pending llama.cpp requests before inference, reserves room for generation, and can compact and resume after context exhaustion. It uses the same local model for normal reasoning and non-reasoning summaries. See [Preflight and recovery for llama.cpp](docs/src/ai/agent-settings.md#llama-cpp-context-recovery).

The Agent resumes the current turn after detectable malformed tool calls, generation limits, and temporary provider or stream failures. A turn starts with ten recovery credits and earns back one credit for every three productive generations. Three consecutive attempts without committed progress stop recovery by default. Productive turns can recover more than ten times, and an explicitly configured `max_total_attempts` still applies. Completed tool results and file edits survive retries. See [Automatic recovery](docs/src/ai/agent-settings.md#automatic-recovery).

The Agent detects recognizable tool-call markup in reasoning-only replies and retries from the committed conversation. The first retry keeps the original request parameters, the second adds a request-local corrective instruction, and an optional third retry can disable thinking for that request. Successful compaction and earlier tool results remain in place. See [Automatic recovery](docs/src/ai/agent-settings.md#automatic-recovery).

The llama.cpp provider stops background discovery when `auto_discover` is disabled and continues to offer manually configured models. With discovery enabled, endpoints that lack `/models/sse` stay usable without repeated event-stream reconnects. See [Preflight and recovery for llama.cpp](docs/src/ai/agent-settings.md#llama-cpp-context-recovery).

Managed context compaction adapts the handoff length, generation allowance, and history size when a summary fails. It validates the replacement before saving it and can briefly continue after failed proactive compaction when an exact count confirms the request and capped generation fit. See [Preflight and recovery for llama.cpp](docs/src/ai/agent-settings.md#llama-cpp-context-recovery).

Opt-in deterministic context reduction reclaims space from older reasoning and selected built-in tool results before asking the model for a summary. It preserves the full transcript and can continue with a verified generation allowance after semantic compaction fails or reaches its attempt limit. See [Deterministic context reduction](docs/src/ai/agent-settings.md#deterministic-context-reduction) for settings, diagnostics, and a 98,304-token llama.cpp example.
