# Zed and language server forks

| Fork | Features | Patched branch |
| --- | --- | --- |
| [Zed](https://github.com/bushuyev/zed) | Adds workspace-wide edit navigation across files and panes, persistent Call and Type Hierarchy result tabs, and a Change Signature command with an interactive form and a multi-file diff preview. | [`main_patched`](https://github.com/bushuyev/zed/tree/main_patched) |
| [LLVM](https://github.com/bushuyev/llvm-project) | Implements C++ Change Signature in clangd. It updates resolved declarations, definitions, and call sites across files, including supported overloads and virtual methods. Clangd checks the proposed edits for compiler errors and can return a preview with diagnostics when **Force** is requested. | [`main_patched`](https://github.com/bushuyev/llvm-project/tree/main_patched) |
| [rust-analyzer](https://github.com/bushuyev/rust-analyzer) | Implements Rust Change Signature for functions, methods, and supported trait methods. It updates resolved declarations, implementations, and call sites across files. | [`master_patched`](https://github.com/bushuyev/rust-analyzer/tree/master_patched) |
| [clangd companion repository](https://github.com/bushuyev/clangd) | Holds clangd’s release infrastructure and issue tracker. The C++ refactoring implementation lives in the LLVM fork. | [`master_patched`](https://github.com/bushuyev/clangd/tree/master_patched) |

Change Signature pairs the Zed fork with clangd built from the LLVM fork for C++, or with the rust-analyzer fork for Rust. Both servers support adding, removing, reordering, renaming, and changing parameter types, as well as changing return types in supported signatures. See the [Change Signature guide](docs/src/development/change-signature.md) for local build and editor setup instructions.

Hierarchy results use the language server’s standard LSP support. See the Hierarchy Results section of [Finding and Navigating](docs/src/finding-navigating.md) for commands and keyboard navigation.

Edit history reopens closed source files and tracks edits made through multibuffers. Use **Show Edit History** to filter and preview recent edits in a picker. See the Edit History section of [Finding and Navigating](docs/src/finding-navigating.md#edit-history) for shortcuts and commands.

Use **Git: Refresh Status** for a stale repository or **Git: Force Reload** to reconcile local worktrees, repository discovery, and Git diff bases. See [Refreshing Git state](docs/src/git.md#refreshing-git-state).
