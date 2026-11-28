use anyhow::{Context as _, Result};
use git::merge::{Continuation, ContinuationEditor, MergeOperation, OperationKind};
use gpui::{
    App, Context, Entity, Focusable as _, PromptButton, PromptLevel, TaskExt as _, WeakEntity,
    Window,
};
use project::git_store::Repository;
use util::{paths::PathExt as _, shell::ShellKind};
use workspace::{Toast, Workspace, notifications::NotificationId};
use zed_actions::git::{ContinueCherryPick, ContinueMerge, ContinueRebase, ContinueRevert};

use crate::git_panel::GitPanel;

pub(crate) fn register(workspace: &mut Workspace) {
    workspace.register_action(|workspace, _: &ContinueMerge, window, cx| {
        from_action(workspace, OperationKind::Merge, window, cx)
    });
    workspace.register_action(|workspace, _: &ContinueRebase, window, cx| {
        from_action(workspace, OperationKind::Rebase, window, cx)
    });
    workspace.register_action(|workspace, _: &ContinueCherryPick, window, cx| {
        from_action(workspace, OperationKind::CherryPick, window, cx)
    });
    workspace.register_action(|workspace, _: &ContinueRevert, window, cx| {
        from_action(workspace, OperationKind::Revert, window, cx)
    });
}

fn from_action(
    workspace: &mut Workspace,
    kind: OperationKind,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().read(cx);
    if !project.git_store().read(cx).is_local() {
        workspace.show_error("Continuing Git operations requires a local project.", cx);
        return;
    }
    let repository = workspace
        .panel::<GitPanel>(cx)
        .filter(|panel| panel.focus_handle(cx).contains_focused(window, cx))
        .and_then(|panel| panel.read(cx).selected_repository().cloned())
        .or_else(|| {
            let path = workspace.active_item(cx)?.project_path(cx)?;
            project
                .git_store()
                .read(cx)
                .repository_and_path_for_project_path(&path, cx)
                .map(|(repository, _)| repository)
        })
        .or_else(|| project.active_repository(cx));
    let Some(repository) = repository else {
        return;
    };
    let status = &repository.read(cx).merge.operation_status;
    if status.operation.kind() != Some(kind) {
        workspace.show_error(format!("No Git {} is in progress.", kind.command()), cx);
    } else if status.has_unmerged_entries {
        workspace.show_error(
            "Resolve and stage all unmerged files before continuing.",
            cx,
        );
    } else {
        run(
            workspace.weak_handle(),
            repository.clone(),
            status.operation.clone(),
            window,
            cx,
        );
    }
}

pub(crate) fn offer(
    workspace: WeakEntity<Workspace>,
    repository: Entity<Repository>,
    window: &mut Window,
    cx: &mut App,
) {
    let repo = repository.read(cx);
    let status = &repo.merge.operation_status;
    let Some(kind) = status.operation.kind() else {
        return;
    };
    if status.has_unmerged_entries || repo.is_continuing_operation() || !repo.is_trusted() {
        return;
    }
    let operation = status.operation.clone();
    let answer = window.prompt(
        PromptLevel::Info,
        "All conflicts have been resolved.",
        None,
        &[
            PromptButton::ok(kind.continue_label()),
            PromptButton::cancel("Not Now"),
        ],
        cx,
    );
    window
        .spawn(cx, async move |cx| {
            if answer.await.is_ok_and(|response| response == 0) {
                cx.update(|window, cx| run(workspace, repository, operation, window, cx))
                    .ok();
            }
        })
        .detach();
}

pub(crate) fn run(
    workspace: WeakEntity<Workspace>,
    repository: Entity<Repository>,
    operation: MergeOperation,
    window: &mut Window,
    cx: &mut App,
) {
    let repo = repository.read(cx);
    if repo.is_continuing_operation() {
        return;
    }
    if !repo.is_trusted() {
        workspace
            .update(cx, |workspace, cx| {
                workspace.show_error(
                    "Trust this repository before continuing the Git operation.",
                    cx,
                );
            })
            .ok();
        return;
    }
    let Some(kind) = operation.kind() else {
        return;
    };
    window.spawn(cx, async move |cx| {
        let editor = match zed_editor_command() {
            Ok(command) => ContinuationEditor::Command(command),
            Err(error) => {
                log::warn!("Could not set up the Zed Git editor: {error:#}");
                let answer = cx.update(|window, cx| {
                    window.prompt(
                        PromptLevel::Warning,
                        "Zed’s command-line launcher is unavailable.",
                        Some("Continue using Git’s current commit message?"),
                        &[PromptButton::ok("Keep Current Message"), PromptButton::cancel("Not Now")],
                        cx,
                    )
                })?;
                if answer.await? != 0 {
                    return Ok(());
                }
                ContinuationEditor::KeepMessage
            }
        };
        let result = repository.update(cx, |repo, cx| repo.continue_operation(operation, editor, cx)).await;
        workspace.update(cx, |workspace, cx| {
            let message = match result {
                Ok(Continuation::Completed) => format!("Git {} completed.", kind.command()),
                Ok(Continuation::Conflicts) => "Git stopped at new conflicts. Resolve them in the Git Panel.".into(),
                Ok(Continuation::Paused(detail)) => {
                    if !detail.is_empty() {
                        log::info!("Git {} stopped: {detail}", kind.command());
                    }
                    "Git paused during the operation. Review the current changes before continuing.".into()
                }
                Ok(Continuation::Changed) => "The Git operation changed outside Zed. Repository status was refreshed.".into(),
                Err(error) => {
                    workspace.show_error(format!("Could not continue Git {}\n{error:#}", kind.command()), cx);
                    return;
                }
            };
            workspace.show_toast(Toast::new(NotificationId::unique::<Continuation>(), message).autohide(), cx);
        }).ok();
        Ok::<_, anyhow::Error>(())
    }).detach_and_log_err(cx);
}

fn zed_editor_command() -> Result<String> {
    let cli = util::get_zed_cli_path()?;
    let cli = cli
        .try_shell_safe(ShellKind::Posix)
        .context("invalid Zed CLI path")?;
    let app = util::get_shell_safe_zed_path(ShellKind::Posix)?;
    let mut command = format!("{cli} --git-editor --wait --add --zed {app}");
    if let Some(data_dir) = paths::custom_data_dir() {
        let data_dir = data_dir
            .try_shell_safe(ShellKind::Posix)
            .context("invalid Zed data directory")?;
        command.push_str(&format!(" --user-data-dir {data_dir}"));
    }
    Ok(command)
}
