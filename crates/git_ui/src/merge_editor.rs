mod algorithm;
mod alignment;
mod model;
#[cfg(test)]
mod tests;

use std::{any::TypeId, sync::Arc};

use anyhow::{Context as _, Result, ensure};
use buffer_diff::BufferDiff;
use collections::HashSet;
use editor::{
    Editor, EditorEvent, MultiBuffer, SelectionEffects,
    display_map::{BlockPlacement, BlockProperties, BlockStyle, CustomBlockId},
    scroll::Autoscroll,
};
use git::{
    merge::{MergeIndex, MergeOperation},
    repository::RepoPath,
};
use gpui::{
    Action, AnyElement, AnyEntity, App, AppContext as _, Context, DragMoveEvent, Empty, Entity,
    EntityId, EventEmitter, FocusHandle, Focusable, Render, Subscription, Task, WeakEntity, Window,
    actions, point, relative,
};
use language::{Buffer, BufferEvent, Capability, LineEnding, Operation, TransactionId};
use project::{
    Project, ProjectItem, ProjectPath,
    git_store::{Repository, RepositoryEvent},
};
use settings::Settings as _;
use ui::{Tooltip, prelude::*};
use workspace::{
    Item, ItemHandle, Workspace,
    item::{ItemEvent, SaveOptions, TabContentParams},
    notifications::NotifyTaskExt as _,
};

use self::{
    algorithm::Sides,
    model::{Choice, Region, Replacement, Resolution, Revision},
};
use crate::{git_panel::GitPanel, git_panel_settings::GitPanelSettings};

actions!(
    merge_editor,
    [
        /// Accept the stage 2 text for the selected conflict.
        AcceptOurs,
        /// Accept the stage 3 text for the selected conflict.
        AcceptTheirs,
        /// Accept Ours followed by Theirs in the selected conflict.
        AcceptOursThenTheirs,
        /// Accept Theirs followed by Ours in the selected conflict.
        AcceptTheirsThenOurs,
        /// Accept the common ancestor text for the selected conflict.
        AcceptBase,
        /// Discard the Ours change and accept Theirs.
        IgnoreOurs,
        /// Discard the Theirs change and accept Ours.
        IgnoreTheirs,
        /// Select the next unresolved conflict.
        NextConflict,
        /// Select the previous unresolved conflict.
        PreviousConflict,
        /// Open the next conflicted file in this repository.
        NextConflictedFile,
        /// Open the previous conflicted file in this repository.
        PreviousConflictedFile,
        /// Resolve regions where both sides agree or only one side changed.
        ApplyNonConflictingChanges,
        /// Try to merge compatible line and token changes across the file.
        ResolveSimpleConflicts,
        /// Try to merge all remaining compatible changes in this file.
        AutoResolveAll,
        /// Try to merge compatible line and token changes in the selected region.
        AutoResolveConflict,
        /// Show the common ancestor in the right pane.
        ToggleBase,
        /// Restore the original content of the selected conflict.
        ResetConflict,
        /// Restore the original content of tracked conflict regions.
        ResetFile,
        /// Accept the selected region's manually edited result.
        MarkConflictResolved,
        /// Save and stage a fully resolved file.
        MarkAsResolved,
        /// Focus the Ours editor.
        FocusOurs,
        /// Focus the merge result editor.
        FocusResult,
        /// Focus the Theirs editor.
        FocusTheirs,
    ]
);

actions!(
    git_panel,
    [
        /// Opens the selected file in Project Diff with inline conflict controls.
        OpenInlineDiff,
    ]
);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Pane {
    Ours,
    #[default]
    Result,
    Theirs,
    Base,
}

#[derive(Clone, Copy)]
enum PaneDivider {
    Ours,
    Theirs,
}

impl Render for PaneDivider {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

pub(crate) struct MergeEditor {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    repository: Entity<Repository>,
    repo_path: RepoPath,
    project_path: ProjectPath,
    index: MergeIndex,
    disk: Option<String>,
    buffer: Entity<Buffer>,
    ours: Entity<Editor>,
    result: Entity<Editor>,
    theirs: Entity<Editor>,
    base: Entity<Editor>,
    focused: Pane,
    showing_base: bool,
    synchronize_scrolling: bool,
    padding: [Vec<CustomBlockId>; 4],
    scroll_echo: [Option<f64>; 4],
    side_widths: [f32; 2],
    selected: Option<usize>,
    regions: Vec<Region>,
    undone: HashSet<TransactionId>,
    busy: bool,
    stale: bool,
    staged: bool,
    message: Option<SharedString>,
    _job: Option<Task<()>>,
    _check: Option<Task<()>>,
    _alignment: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl MergeEditor {
    pub(crate) fn register(workspace: &mut Workspace) {
        workspace.register_action(
            |workspace, _: &zed_actions::git::OpenMergeEditor, window, cx| {
                let selected = workspace
                    .panel::<GitPanel>(cx)
                    .filter(|panel| panel.focus_handle(cx).contains_focused(window, cx))
                    .and_then(|panel| panel.read(cx).selected_merge_file());
                let project = workspace.project().read(cx);
                let target = selected.or_else(|| {
                    let path = workspace.active_item(cx)?.project_path(cx)?;
                    project
                        .git_store()
                        .read(cx)
                        .repository_and_path_for_project_path(&path, cx)
                });
                if let Some((repository, path)) = target {
                    Self::open(workspace.weak_handle(), repository, path, window, cx)
                        .detach_and_notify_err(workspace.weak_handle(), window, cx);
                }
            },
        );
    }

    pub(crate) fn open(
        workspace: WeakEntity<Workspace>,
        repository: Entity<Repository>,
        repo_path: RepoPath,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        window.spawn(cx, async move |cx| {
            if let Some(item) = workspace.update_in(cx, |workspace, window, cx| {
                Self::activate_existing(workspace, &repository, &repo_path, window, cx)
            })? {
                return Ok(item);
            }
            let project = workspace.read_with(cx, |workspace, _| workspace.project().clone())?;
            ensure!(project.read_with(cx, |project, _| project.is_local()), "The merge editor requires a local project.");
            let project_path = repository.read_with(cx, |repo, cx| repo.repo_path_to_project_path(&repo_path, cx))
                .context("The conflicted path is outside the open project.")?;
            let file = repository.update(cx, |repo, _| repo.load_merge_file(repo_path.clone())).await??;
            ensure!(file.worktree_text.is_some(), "The working file is missing. Resolve this conflict with Git's file-level tools.");
            let buffer = project.update(cx, |project, cx| project.open_buffer(project_path.clone(), cx)).await?;
            let (snapshot, was_dirty) = buffer.read_with(cx, |buffer, _| (buffer.text_snapshot(), buffer.is_dirty()));
            let stages = Sides {
                base: file.texts[0].as_deref().map(algorithm::normalized),
                ours: file.texts[1].as_deref().map(algorithm::normalized),
                theirs: file.texts[2].as_deref().map(algorithm::normalized),
            };
            let regions: Vec<Region> = cx.background_spawn({
                let snapshot = snapshot.clone();
                let stages = stages.clone();
                async move {
                    let text = snapshot.text();
                    model::analyze(&text, &stages).into_iter().map(|region| region.track(&snapshot)).collect()
                }
            }).await;
            let [(ours, ours_diff), (theirs, theirs_diff), (base, _)] = build_sides(&buffer, stages, cx).await;
            workspace.update_in(cx, |workspace, window, cx| {
                if let Some(item) = Self::activate_existing(workspace, &repository, &repo_path, window, cx) {
                    return Ok(item);
                }
                ensure!(buffer.read(cx).version() == snapshot.version, "The working buffer changed while opening the merge editor. Reopen the conflict to analyze the latest text.");
                let handle = workspace.weak_handle();
                let settings = GitPanelSettings::get_global(cx).clone();
                let disk_matches_buffer = !was_dirty && file.worktree_text.as_deref().is_some_and(|disk| {
                    working_text(buffer.read(cx)).is_ok_and(|text| text == disk)
                });
                let item = cx.new(|cx| {
                    let result = cx.new(|cx| {
                        let multibuffer = cx.new(|cx| MultiBuffer::singleton(buffer.clone(), cx));
                        let mut editor = Editor::for_multibuffer(multibuffer, Some(project.clone()), window, cx);
                        editor.set_diff_hunk_renderer(Some(Arc::new(editor::HiddenDiffHunkRenderer)), cx);
                        editor.set_show_line_numbers(true, cx);
                        editor.register_addon(crate::conflict_view::SuppressInlineConflicts);
                        editor
                    });
                    let ours = stage_editor(ours, ours_diff, window, cx);
                    let theirs = stage_editor(theirs, theirs_diff, window, cx);
                    let base = stage_editor(base, None, window, cx);
                    let mut item = Self {
                        workspace: handle,
                        project,
                        repository,
                        repo_path,
                        project_path,
                        index: file.index,
                        disk: file.worktree_text,
                        buffer,
                        ours,
                        result,
                        theirs,
                        base,
                        focused: Pane::Result,
                        showing_base: false,
                        synchronize_scrolling: settings.merge_editor_synchronize_scrolling,
                        padding: Default::default(),
                        scroll_echo: Default::default(),
                        side_widths: [1.0 / 3.0; 2],
                        selected: (!regions.is_empty()).then_some(0),
                        regions,
                        undone: HashSet::default(),
                        busy: false,
                        stale: false,
                        staged: false,
                        message: None,
                        _job: None,
                        _check: None,
                        _alignment: None,
                        _subscriptions: Vec::new(),
                    };
                    item.subscribe(window, cx);
                    item.highlight(cx);
                    item.schedule_alignment(window, cx);
                    item
                });
                workspace.active_pane().update(cx, |pane, cx| {
                    pane.add_item(Box::new(item.clone()), true, true, None, window, cx);
                });
                item.update(cx, |item, cx| {
                    if disk_matches_buffer {
                        let choice = if settings.merge_editor_auto_resolve_on_open {
                            Some(Choice::Automatic)
                        } else if settings.merge_editor_apply_non_conflicting_on_open {
                            Some(Choice::Compatible)
                        } else {
                            None
                        };
                        if let Some(choice) = choice
                            && item.regions.iter().any(|region| region.has_automatic_choice(choice))
                        {
                            item.request_choice(choice, true, window, cx);
                        }
                    }
                    item.reveal_selection(window, cx);
                });
                Ok(item)
            })?
        })
    }

    fn activate_existing(
        workspace: &mut Workspace,
        repo: &Entity<Repository>,
        path: &RepoPath,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Option<Entity<Self>> {
        let item = workspace.items_of_type::<Self>(cx).find(|item| {
            let item = item.read(cx);
            &item.repository == repo && &item.repo_path == path && !item.stale && !item.staged
        })?;
        workspace.activate_item(&item, true, true, window, cx);
        Some(item)
    }

    fn editor(&self, pane: Pane) -> &Entity<Editor> {
        match pane {
            Pane::Ours => &self.ours,
            Pane::Result => &self.result,
            Pane::Theirs => &self.theirs,
            Pane::Base => &self.base,
        }
    }

    fn right(&self) -> Pane {
        if self.showing_base {
            Pane::Base
        } else {
            Pane::Theirs
        }
    }

    fn subscribe(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for pane in [Pane::Ours, Pane::Result, Pane::Theirs, Pane::Base] {
            let editor = self.editor(pane).clone();
            self._subscriptions.push(cx.on_focus_in(
                &editor.focus_handle(cx),
                window,
                move |this, _, cx| {
                    this.focused = pane;
                    cx.notify();
                },
            ));
            self._subscriptions.push(cx.subscribe_in(
                &editor,
                window,
                move |this, editor, event: &EditorEvent, window, cx| {
                    if pane == Pane::Result {
                        cx.emit(event.clone());
                        if matches!(event, EditorEvent::SelectionsChanged { local: true }) {
                            this.select_at_cursor(&editor, cx);
                        }
                    }
                    if matches!(
                        event,
                        EditorEvent::ScrollPositionChanged { local: true, .. }
                    ) {
                        this.synchronize_scroll(pane, window, cx);
                    }
                },
            ));
        }
        self._subscriptions.push(cx.subscribe_in(
            &self.buffer,
            window,
            |this, buffer, event: &BufferEvent, window, cx| {
                match event {
                    BufferEvent::Operation {
                        operation: Operation::Buffer(text::Operation::Undo(operation)),
                        ..
                    } => {
                        for (&edit, &count) in &operation.counts {
                            if count % 2 == 0 {
                                this.undone.remove(&edit);
                            } else {
                                this.undone.insert(edit);
                            }
                        }
                        this.highlight(cx);
                    }
                    BufferEvent::Saved => {
                        let buffer = buffer.read(cx);
                        if buffer.saved_version() == &buffer.version() {
                            match working_text(buffer) {
                                Ok(text) => this.disk = Some(text),
                                Err(error) => this.invalidate(error, cx),
                            }
                        }
                    }
                    BufferEvent::Edited { .. } => this.schedule_alignment(window, cx),
                    BufferEvent::LanguageChanged(_) => {
                        let language = buffer.read(cx).language().cloned();
                        for pane in [Pane::Ours, Pane::Theirs, Pane::Base] {
                            if let Some(side) =
                                this.editor(pane).read(cx).buffer().read(cx).as_singleton()
                            {
                                side.update(cx, |side, cx| side.set_language(language.clone(), cx));
                            }
                        }
                    }
                    BufferEvent::Reloaded => {
                        let buffer = buffer.read(cx);
                        if buffer.has_conflict()
                            || !working_text(buffer)
                                .is_ok_and(|text| this.disk.as_deref() == Some(&text))
                        {
                            this.invalidate(
                                anyhow::anyhow!(
                                    "The working file was reloaded outside the merge editor."
                                ),
                                cx,
                            );
                        }
                    }
                    BufferEvent::FileHandleChanged => {
                        let buffer = buffer.read(cx);
                        if buffer.project_path(cx).as_ref() != Some(&this.project_path) {
                            this.invalidate(
                                anyhow::anyhow!(
                                    "The working file changed outside the merge editor."
                                ),
                                cx,
                            );
                        } else if buffer.has_conflict() {
                            this.check_external_change(cx);
                        }
                    }
                    _ => {}
                }
                cx.notify();
            },
        ));
        self._subscriptions.push(cx.subscribe(
            &self.repository,
            |this, _, event: &RepositoryEvent, cx| {
                if matches!(
                    event,
                    RepositoryEvent::StatusesChanged | RepositoryEvent::HeadChanged
                ) {
                    this.check_external_change(cx);
                }
            },
        ));
    }

    fn current(&self, region: usize) -> Option<&Revision> {
        self.regions
            .get(region)?
            .current(|edit| self.undone.contains(&edit))
    }

    fn unresolved(&self) -> usize {
        (0..self.regions.len())
            .filter(|&region| {
                self.current(region)
                    .is_some_and(|revision| revision.resolution.unresolved())
            })
            .count()
    }

    fn available(&self) -> bool {
        !self.stale && !self.staged && !self.busy
    }

    fn invalidate(&mut self, error: anyhow::Error, cx: &mut Context<Self>) {
        self.stale = true;
        self.message =
            Some(format!("{error:#} Reopen the merge editor to refresh the index stages.").into());
        cx.notify();
    }

    fn check_external_change(&mut self, cx: &mut Context<Self>) {
        if !self.available() {
            return;
        }
        let check = self.check(cx);
        let disk = self.disk.clone();
        self._check = Some(cx.spawn(async move |this, cx| {
            let result = check
                .await
                .map_err(anyhow::Error::from)
                .and_then(|result| result);
            this.update(cx, |this, cx| {
                if let Err(error) = result
                    && this.available()
                    && this.disk == disk
                {
                    this.invalidate(error, cx);
                }
            })
            .ok();
        }));
    }

    fn check(&self, cx: &mut Context<Self>) -> futures::channel::oneshot::Receiver<Result<()>> {
        self.repository.update(cx, |repository, _| {
            repository.check_merge_file(
                self.repo_path.clone(),
                self.index.clone(),
                self.disk.clone(),
            )
        })
    }

    fn request_choice(
        &mut self,
        choice: Choice,
        all: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.available() || self.regions.is_empty() {
            return;
        }
        if matches!(choice, Choice::Base) && self.index.stages[0].is_none() {
            self.message = Some("This file has no common ancestor in the Git index.".into());
            cx.notify();
            return;
        }
        let selected = self.selected;
        let check = self.check(cx);
        self.busy = true;
        self._job = Some(cx.spawn_in(window, async move |this, cx| {
            let result = check.await.map_err(anyhow::Error::from).and_then(|result| result);
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                if let Err(error) = result {
                    this.invalidate(error, cx);
                } else if this.available() {
                    this.message = match this.apply(choice, all, selected, window, cx) {
                        Ok(0) if matches!(choice, Choice::Compatible | Choice::Automatic) =>
                            Some("No compatible changes found. Overlapping or edited regions require review.".into()),
                        Ok(_) => None,
                        Err(error) => Some(format!("{error:#}").into()),
                    };
                }
                cx.notify();
            }).ok();
        }));
        cx.notify();
    }

    fn apply(
        &mut self,
        choice: Choice,
        all: bool,
        selected: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<usize> {
        let snapshot = self.buffer.read(cx).text_snapshot();
        let mut replacements = Vec::new();
        for (index, region) in self.regions.iter().enumerate() {
            if !all && selected != Some(index) {
                continue;
            }
            if let Some(current) = self.current(index)
                && let Some(replacement) = region.prepare(current, &snapshot, choice)?
            {
                replacements.push((index, replacement));
            }
        }
        if replacements.is_empty() {
            return Ok(0);
        }
        replacements.sort_by_key(|(_, replacement)| replacement.range.start);
        ensure!(
            replacements.windows(2).all(|items| {
                items[0].1.range.end <= items[1].1.range.start
                    && items[0].1.range.start != items[1].1.range.start
            }),
            "The conflict regions now overlap. Finish the edits manually."
        );
        let count = replacements.len();
        self.buffer.update(cx, |buffer, _| {
            buffer.finalize_last_transaction();
        });
        let transaction = self.result.update(cx, |editor, cx| {
            editor.transact(window, cx, |_, _, cx| {
                self.buffer.update(cx, |buffer, cx| {
                    buffer.edit(
                        replacements.iter().map(|(_, replacement)| {
                            (replacement.range.clone(), replacement.text.as_str())
                        }),
                        None,
                        cx,
                    );
                    if matches!(choice, Choice::Manual)
                        && let Some((_, replacement)) = replacements.first()
                        && replacement.range.is_empty()
                        && replacement.text.is_empty()
                    {
                        // Give explicit acceptance of an empty region an undo record.
                        let offset = replacement.range.start;
                        buffer.edit([(offset..offset, " ")], None, cx);
                        buffer.edit([(offset..offset + 1, "")], None, cx);
                    }
                });
            })
        });
        let (edit, snapshot) = self.buffer.update(cx, |buffer, _| {
            buffer.finalize_last_transaction();
            let edit = transaction
                .and_then(|id| buffer.get_transaction(id))
                .and_then(|transaction| transaction.edit_ids.first().copied());
            (edit, buffer.text_snapshot())
        });
        let mut shift = 0isize;
        for (
            index,
            Replacement {
                range,
                text,
                sides,
                resolution,
            },
        ) in replacements
        {
            let start = range
                .start
                .checked_add_signed(shift)
                .context("invalid conflict position")?;
            let end = start + text.len();
            shift += text.len() as isize - range.len() as isize;
            let range = model::range_anchors(&snapshot, start..end);
            if let Some(region) = self.regions.get_mut(index) {
                region.revisions.push(Revision {
                    range,
                    text,
                    sides,
                    resolution,
                    edit,
                });
            }
        }
        self.highlight(cx);
        Ok(count)
    }

    fn stage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.available() || self.unresolved() != 0 {
            return;
        }
        let buffer = self.buffer.clone();
        let snapshot = buffer.read(cx).text_snapshot();
        let check = self.check(cx);
        self.busy = true;
        self._job = Some(cx.spawn_in(window, async move |this, cx| {
            let result = async {
                check.await??;
                let text = cx
                    .background_spawn({
                        let snapshot = snapshot.clone();
                        async move {
                            let text = snapshot.text();
                            let markers = algorithm::markers(&text);
                            ensure!(
                                markers.regions.is_empty() && !markers.incomplete,
                                "Remove the remaining conflict markers before staging."
                            );
                            Ok::<_, anyhow::Error>(text)
                        }
                    })
                    .await?;
                let (project, repo, path, index, expected) =
                    this.read_with(cx, |this, cx| {
                        let buffer = buffer.read(cx);
                        ensure!(
                            !this.stale
                                && buffer.version() == snapshot.version
                                && !buffer.has_conflict(),
                            "The result changed before it could be saved."
                        );
                        let expected = encode_worktree(buffer, text)?;
                        Ok::<_, anyhow::Error>((
                            this.project.clone(),
                            this.repository.clone(),
                            this.repo_path.clone(),
                            this.index.clone(),
                            expected,
                        ))
                    })??;
                project
                    .update(cx, |project, cx| project.save_buffer(buffer.clone(), cx))
                    .await?;
                ensure!(
                    !this.read_with(cx, |this, _| this.stale)?,
                    "The merge conflict changed during saving. The file was left unstaged."
                );
                let stage = repo.update(cx, |repo, cx| {
                    ensure!(
                        buffer.read(cx).version() == snapshot.version
                            && !buffer.read(cx).has_conflict(),
                        "The result was edited during saving. The file was left unstaged."
                    );
                    Ok::<_, anyhow::Error>(repo.stage_resolved_merge(path, index, expected))
                })?;
                stage.await??;
                this.update(cx, |this, cx| {
                    this.staged = true;
                    cx.notify();
                })?;
                repo.update(cx, Repository::refresh_statuses)
                    .await
                    .context("The file was staged, but refreshing Git status failed")?;
                Ok::<_, anyhow::Error>(repo)
            }
            .await;
            let repository = result.as_ref().ok().cloned();
            let workspace = this
                .update(cx, |this, cx| {
                    this.busy = false;
                    this.message = Some(match result {
                        Ok(_) => "File staged".into(),
                        Err(error) => format!("{error:#}").into(),
                    });
                    cx.notify();
                    this.workspace.clone()
                })
                .ok();
            if let Some((repository, workspace)) = repository.zip(workspace) {
                cx.update(|window, cx| {
                    crate::merge_continuation::offer(workspace, repository, window, cx);
                })
                .ok();
            }
        }));
        cx.notify();
    }

    fn highlight(&mut self, cx: &mut Context<Self>) {
        struct ConflictHighlight;
        let result = self.result.clone();
        let ranges = (0..self.regions.len())
            .filter_map(|index| {
                let revision = self.current(index)?;
                revision
                    .resolution
                    .unresolved()
                    .then(|| revision.range.clone())
            })
            .collect::<Vec<_>>();
        result.update(cx, |editor, cx| {
            let multi = editor.buffer().read(cx).snapshot(cx);
            editor.clear_row_highlights::<ConflictHighlight>();
            for range in ranges {
                if let Some(start) = multi.anchor_in_buffer(range.start)
                    && let Some(end) = multi.anchor_in_buffer(range.end)
                {
                    editor.highlight_rows::<ConflictHighlight>(
                        start..end,
                        |cx| cx.theme().colors().editor_diff_hunk_deleted_background,
                        Default::default(),
                        cx,
                    );
                }
            }
            cx.notify();
        });
    }

    fn select_at_cursor(&mut self, editor: &Entity<Editor>, cx: &mut Context<Self>) {
        use editor::ToOffset as _;
        use language::ToOffset as _;
        let editor = editor.read(cx);
        let buffer = editor.buffer().read(cx).snapshot(cx);
        let offset = editor
            .selections
            .newest_anchor()
            .head()
            .to_offset(&buffer)
            .0;
        let snapshot = self.buffer.read(cx).text_snapshot();
        if let Some(index) = (0..self.regions.len()).find(|&index| {
            self.current(index).is_some_and(|revision| {
                (revision.range.start.to_offset(&snapshot)
                    ..=revision.range.end.to_offset(&snapshot))
                    .contains(&offset)
            })
        }) {
            self.selected = Some(index);
            cx.notify();
        }
    }

    fn reveal_selection(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(revision) = self.selected.and_then(|index| self.current(index)) else {
            return;
        };
        self.result.update(cx, |editor, cx| {
            let Some(anchor) = editor
                .buffer()
                .read(cx)
                .snapshot(cx)
                .anchor_in_buffer(revision.range.start)
            else {
                return;
            };
            editor.change_selections(
                SelectionEffects::scroll(Autoscroll::center()),
                window,
                cx,
                |selections| {
                    selections.select_ranges([anchor..anchor]);
                },
            );
        });
    }

    fn navigate_conflict(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let total = self.regions.len();
        let start = self
            .selected
            .unwrap_or(if forward { total.saturating_sub(1) } else { 0 });
        self.selected = (1..=total)
            .map(|step| {
                if forward {
                    (start + step) % total
                } else {
                    (start + total - step) % total
                }
            })
            .find(|&index| {
                self.current(index)
                    .is_some_and(|revision| revision.resolution.unresolved())
            })
            .or(self.selected);
        self.reveal_selection(window, cx);
        cx.notify();
    }

    fn navigate_file(&self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let files = self
            .repository
            .read(cx)
            .status()
            .filter(|entry| entry.status.is_conflicted())
            .map(|entry| entry.repo_path)
            .filter(|path| path != &self.repo_path)
            .collect::<Vec<_>>();
        let path = if forward {
            files
                .iter()
                .find(|&path| path > &self.repo_path)
                .or_else(|| files.first())
        } else {
            files
                .iter()
                .rev()
                .find(|&path| path < &self.repo_path)
                .or_else(|| files.last())
        };
        if let Some(path) = path {
            Self::open(
                self.workspace.clone(),
                self.repository.clone(),
                path.clone(),
                window,
                cx,
            )
            .detach_and_notify_err(self.workspace.clone(), window, cx);
        }
    }

    fn focus_pane(&mut self, pane: Pane, window: &mut Window, cx: &mut Context<Self>) {
        self.focused = pane;
        window.focus(&self.editor(pane).focus_handle(cx), cx);
        cx.notify();
    }

    fn toggle_base(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.index.stages[0].is_some() {
            self.showing_base = !self.showing_base;
            self.schedule_alignment(window, cx);
            if matches!(self.focused, Pane::Base | Pane::Theirs) {
                self.focus_pane(self.right(), window, cx);
            }
            cx.notify();
        }
    }

    fn schedule_alignment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.synchronize_scrolling {
            return;
        }
        let panes = [Pane::Ours, Pane::Result, self.right()];
        let snapshots = panes.map(|pane| {
            self.editor(pane)
                .read(cx)
                .buffer()
                .read(cx)
                .as_singleton()
                .map(|buffer| buffer.read(cx).text_snapshot())
        });
        let [Some(ours), Some(result), Some(theirs)] = snapshots else {
            return;
        };
        self._alignment = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(45))
                .await;
            let padding = cx
                .background_spawn(async move {
                    alignment::align(&ours.text(), &result.text(), &theirs.text())
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                for (pane, padding) in panes.into_iter().zip(padding) {
                    let editor = this.editor(pane).clone();
                    let previous = std::mem::take(&mut this.padding[pane as usize]);
                    this.padding[pane as usize] = editor.update(cx, |editor, cx| {
                        let snapshot = editor.buffer().read(cx).snapshot(cx);
                        let Some(buffer) = snapshot.as_singleton() else {
                            return Vec::new();
                        };
                        let max = buffer.max_point();
                        let placements = padding
                            .into_iter()
                            .filter_map(|(row, height)| {
                                let point = if row > max.row {
                                    max
                                } else {
                                    language::Point::new(row, 0)
                                };
                                let anchor =
                                    snapshot.anchor_in_buffer(buffer.anchor_before(point))?;
                                Some(BlockProperties {
                                    placement: if row > max.row {
                                        BlockPlacement::Below(anchor)
                                    } else {
                                        BlockPlacement::Above(anchor)
                                    },
                                    height: Some(height),
                                    style: BlockStyle::Spacer,
                                    priority: 0,
                                    // Custom blocks are resized to their measured height.
                                    render: Arc::new(|cx| {
                                        div()
                                            .h(cx.line_height * cx.height as f32)
                                            .into_any_element()
                                    }),
                                })
                            })
                            .collect::<Vec<_>>();
                        editor.set_soft_wrap_mode(settings::SoftWrap::None, cx);
                        editor.remove_blocks(previous.into_iter().collect(), None, cx);
                        editor.insert_blocks(placements, None, cx)
                    });
                }
                this.scroll_echo = [None; 4];
                this.synchronize_scroll(this.focused, window, cx);
                cx.notify();
            })
            .ok();
        }));
    }

    fn synchronize_scroll(&mut self, pane: Pane, window: &mut Window, cx: &mut Context<Self>) {
        if !self.synchronize_scrolling
            || matches!(pane, Pane::Base | Pane::Theirs) && pane != self.right()
        {
            return;
        }
        let row = self
            .editor(pane)
            .update(cx, |editor, cx| editor.scroll_position(cx).y);
        if self.scroll_echo[pane as usize]
            .take()
            .is_some_and(|echo| (row - echo).abs() < 0.01)
        {
            return;
        }
        for peer in [Pane::Ours, Pane::Result, self.right()] {
            if peer == pane {
                continue;
            }
            self.scroll_echo[peer as usize] = self.editor(peer).update(cx, |editor, cx| {
                let position = editor.scroll_position(cx);
                if (position.y - row).abs() < 0.01 {
                    return None;
                }
                editor.set_scroll_position(point(position.x, row), window, cx);
                Some(editor.scroll_position(cx).y)
            });
        }
    }

    fn resize_panes(
        &mut self,
        event: &DragMoveEvent<PaneDivider>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.bounds.size.width <= gpui::Pixels::ZERO {
            return;
        }
        let position = (event.event.position.x - event.bounds.origin.x) / event.bounds.size.width;
        match event.drag(cx) {
            PaneDivider::Ours => {
                self.side_widths[0] = position.clamp(0.14, 0.82 - self.side_widths[1])
            }
            PaneDivider::Theirs => {
                self.side_widths[1] = (1.0 - position).clamp(0.14, 0.82 - self.side_widths[0])
            }
        }
        cx.notify();
    }
}

fn encode_worktree(buffer: &Buffer, text: String) -> Result<String> {
    ensure!(
        buffer.encoding().name() == "UTF-8",
        "the merge editor supports UTF-8 files"
    );
    let mut text = if buffer.line_ending() == LineEnding::Windows {
        text.replace('\n', "\r\n")
    } else {
        text
    };
    if buffer.has_bom() {
        text.insert(0, '\u{feff}');
    }
    Ok(text)
}

fn working_text(buffer: &Buffer) -> Result<String> {
    encode_worktree(buffer, buffer.text())
}

async fn build_sides(
    buffer: &Entity<Buffer>,
    stages: Sides,
    cx: &mut gpui::AsyncWindowContext,
) -> [(Entity<Buffer>, Option<Entity<BufferDiff>>); 3] {
    let (language, registry) = buffer.read_with(cx, |buffer, _| {
        (buffer.language().cloned(), buffer.language_registry())
    });
    let base_text: Arc<str> = stages.base.as_deref().unwrap_or_default().into();
    let mut sides = [
        (stages.ours, true),
        (stages.theirs, true),
        (stages.base, false),
    ]
    .map(|(text, with_diff)| {
        let buffer = cx.new(|cx| {
            let mut buffer = Buffer::local(text.unwrap_or_default(), cx);
            if let Some(registry) = registry.clone() {
                buffer.set_language_registry(registry);
            }
            buffer.set_language(language.clone(), cx);
            buffer.set_capability(Capability::ReadOnly, cx);
            buffer
        });
        let (diff, computing_diff) = if with_diff {
            let snapshot = buffer.read_with(cx, |buffer, _| buffer.text_snapshot());
            let diff =
                cx.new(|cx| BufferDiff::new(&snapshot, language.clone(), registry.clone(), cx));
            let computing_diff = diff.update(cx, |diff, cx| {
                diff.set_base_text(Some(base_text.clone()), snapshot, cx)
            });
            (Some(diff), Some(computing_diff))
        } else {
            (None, None)
        };
        (buffer, diff, computing_diff)
    });
    for (_, _, computing_diff) in &mut sides {
        if let Some(computing_diff) = computing_diff.take() {
            computing_diff.await;
        }
    }
    sides.map(|(buffer, diff, _)| (buffer, diff))
}

fn stage_editor(
    buffer: Entity<Buffer>,
    diff: Option<Entity<BufferDiff>>,
    window: &mut Window,
    cx: &mut Context<MergeEditor>,
) -> Entity<Editor> {
    cx.new(|cx| {
        let multibuffer = cx.new(|cx| {
            let mut multibuffer = MultiBuffer::singleton(buffer, cx);
            if let Some(diff) = diff {
                multibuffer.add_diff(diff, cx);
            }
            multibuffer
        });
        let mut editor = Editor::for_multibuffer(multibuffer, None, window, cx);
        editor.set_read_only(true);
        editor.set_show_line_numbers(true, cx);
        editor.set_diff_hunk_renderer(Some(Arc::new(editor::HiddenDiffHunkRenderer)), cx);
        editor
    })
}

impl EventEmitter<EditorEvent> for MergeEditor {}

impl Focusable for MergeEditor {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor(self.focused).focus_handle(cx)
    }
}

impl Item for MergeEditor {
    type Event = EditorEvent;
    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        format!(
            "Merge: {}",
            self.repo_path
                .file_name()
                .unwrap_or(self.repo_path.as_unix_str())
        )
        .into()
    }
    fn tab_content(&self, params: TabContentParams, _: &Window, cx: &App) -> AnyElement {
        Label::new(self.tab_content_text(0, cx))
            .color(if params.selected {
                Color::Default
            } else {
                Color::Muted
            })
            .into_any_element()
    }
    fn to_item_events(event: &EditorEvent, callback: &mut dyn FnMut(ItemEvent)) {
        Editor::to_item_events(event, callback);
    }
    fn act_as_type<'a>(
        &'a self,
        type_id: TypeId,
        handle: &'a Entity<Self>,
        cx: &'a App,
    ) -> Option<AnyEntity> {
        if type_id == TypeId::of::<Self>() {
            Some(handle.clone().into())
        } else {
            self.editor(self.focused).act_as_type(type_id, cx)
        }
    }
    fn for_each_project_item(
        &self,
        cx: &App,
        callback: &mut dyn FnMut(EntityId, &dyn ProjectItem),
    ) {
        self.result.for_each_project_item(cx, callback);
    }
    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for pane in [Pane::Ours, Pane::Result, Pane::Theirs, Pane::Base] {
            self.editor(pane).update(cx, |editor, _| {
                editor.attach_to_workspace_as_child(workspace)
            });
        }
    }
    fn can_save(&self, cx: &App) -> bool {
        self.result.read(cx).can_save(cx)
    }
    fn is_dirty(&self, cx: &App) -> bool {
        self.buffer.read(cx).is_dirty()
    }
    fn has_conflict(&self, cx: &App) -> bool {
        self.result.read(cx).has_conflict(cx)
    }
    fn has_deleted_file(&self, cx: &App) -> bool {
        self.result.read(cx).has_deleted_file(cx)
    }
    fn save(
        &mut self,
        options: SaveOptions,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.result.save(options, project, window, cx)
    }
}

impl Render for MergeEditor {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let unresolved = self.unresolved();
        let automatic = (0..self.regions.len())
            .filter(|&region| {
                self.current(region)
                    .is_some_and(|revision| revision.resolution == Resolution::Automatic)
            })
            .count();
        let partial = (0..self.regions.len())
            .filter(|&region| {
                self.current(region)
                    .is_some_and(|revision| revision.resolution == Resolution::Partial)
            })
            .count();
        let unavailable = !self.available();
        let selected = self.selected.and_then(|region| self.current(region));
        let can_choose = !unavailable && selected.is_some();
        let has_ours = selected.is_some_and(|region| region.sides.ours.is_some());
        let has_theirs = selected.is_some_and(|region| region.sides.theirs.is_some());
        let our_label = self
            .repository
            .read(cx)
            .branch
            .as_ref()
            .map(|branch| branch.name())
            .unwrap_or("HEAD");
        let (ours_title, theirs_title) = match &self.index.operation {
            MergeOperation::Rebase(commit) => (
                format!("Ours · Rebase destination · {our_label}"),
                format!(
                    "Theirs · Replayed commit {}",
                    short_id(commit.as_deref().unwrap_or_default())
                ),
            ),
            MergeOperation::Merge(commit) => (
                format!("Ours · {our_label}"),
                format!("Theirs · Incoming {}", short_id(commit)),
            ),
            MergeOperation::CherryPick(commit) => (
                format!("Ours · {our_label}"),
                format!("Theirs · Cherry-picked {}", short_id(commit)),
            ),
            MergeOperation::Revert(commit) => (
                format!("Ours · {our_label}"),
                format!("Theirs · Revert {}", short_id(commit)),
            ),
            MergeOperation::Other => (format!("Ours · {our_label}"), "Theirs · Stage 3".into()),
        };
        let ours_title = if self.index.stages[1].is_some() {
            ours_title
        } else {
            "Ours · Deleted".into()
        };
        let theirs_title = if self.index.stages[2].is_some() {
            theirs_title
        } else {
            "Theirs · Deleted".into()
        };
        let pane = |title: String, editor: Entity<Editor>, controls: Vec<AnyElement>, cx: &App| {
            v_flex()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .border_r_1()
                .border_color(cx.theme().colors().border)
                .child(
                    h_flex()
                        .gap_1()
                        .px_2()
                        .h_8()
                        .flex_shrink_0()
                        .child(Label::new(title).truncate())
                        .children(controls),
                )
                .child(
                    div()
                        .flex_1()
                        .w_full()
                        .min_h_0()
                        .overflow_hidden()
                        .child(editor),
                )
        };
        let status = self.message.clone().unwrap_or_else(|| {
            format!("{automatic} auto-resolved · {partial} partially resolved").into()
        });
        v_flex()
            .size_full()
            .overflow_hidden()
            .key_context("MergeEditor")
            .on_action(cx.listener(|this, _: &AcceptOurs, window, cx| {
                this.request_choice(Choice::Ours, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &AcceptTheirs, window, cx| {
                this.request_choice(Choice::Theirs, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &AcceptOursThenTheirs, window, cx| {
                this.request_choice(Choice::OursThenTheirs, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &AcceptTheirsThenOurs, window, cx| {
                this.request_choice(Choice::TheirsThenOurs, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &AcceptBase, window, cx| {
                this.request_choice(Choice::Base, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &IgnoreOurs, window, cx| {
                this.request_choice(Choice::Theirs, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &IgnoreTheirs, window, cx| {
                this.request_choice(Choice::Ours, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &NextConflict, window, cx| {
                this.navigate_conflict(true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &PreviousConflict, window, cx| {
                this.navigate_conflict(false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &NextConflictedFile, window, cx| {
                this.navigate_file(true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &PreviousConflictedFile, window, cx| {
                this.navigate_file(false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleBase, window, cx| this.toggle_base(window, cx)))
            .on_action(
                cx.listener(|this, _: &ApplyNonConflictingChanges, window, cx| {
                    this.request_choice(Choice::Compatible, true, window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &ResolveSimpleConflicts, window, cx| {
                this.request_choice(Choice::Automatic, true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &AutoResolveAll, window, cx| {
                this.request_choice(Choice::Automatic, true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &AutoResolveConflict, window, cx| {
                this.request_choice(Choice::Automatic, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ResetConflict, window, cx| {
                this.request_choice(Choice::Reset, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ResetFile, window, cx| {
                this.request_choice(Choice::Reset, true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &MarkConflictResolved, window, cx| {
                this.request_choice(Choice::Manual, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &MarkAsResolved, window, cx| this.stage(window, cx)))
            .on_action(cx.listener(|this, _: &FocusOurs, window, cx| {
                this.focus_pane(Pane::Ours, window, cx)
            }))
            .on_action(cx.listener(|this, _: &FocusResult, window, cx| {
                this.focus_pane(Pane::Result, window, cx)
            }))
            .on_action(cx.listener(|this, _: &FocusTheirs, window, cx| {
                if this.showing_base {
                    this.toggle_base(window, cx);
                }
                this.focus_pane(Pane::Theirs, window, cx);
            }))
            .child(
                h_flex()
                    .px_2()
                    .h_8()
                    .justify_between()
                    .flex_shrink_0()
                    .child(Label::new(self.tab_content_text(0, cx)))
                    .child(
                        Label::new(if self.staged {
                            "Staged".into()
                        } else {
                            format!("{unresolved} unresolved conflicts")
                        })
                        .color(Color::Muted),
                    ),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .px_2()
                    .gap_1()
                    .py_1()
                    .border_b_1()
                    .border_color(cx.theme().colors().border)
                    .child(button(
                        "compatible",
                        "Apply Non-Conflicting",
                        ApplyNonConflictingChanges,
                        unavailable || unresolved == 0,
                    ))
                    .child(button(
                        "auto",
                        "Auto Resolve",
                        ResolveSimpleConflicts,
                        unavailable || unresolved == 0,
                    ))
                    .child(button(
                        "previous",
                        "Prev Conflict",
                        PreviousConflict,
                        unresolved == 0,
                    ))
                    .child(button(
                        "next",
                        "Next Conflict",
                        NextConflict,
                        unresolved == 0,
                    ))
                    .child(button(
                        "previous-file",
                        "Prev File",
                        PreviousConflictedFile,
                        false,
                    ))
                    .child(button("next-file", "Next File", NextConflictedFile, false))
                    .child(button(
                        "base",
                        if self.showing_base {
                            "Show Theirs"
                        } else {
                            "Show Base"
                        },
                        ToggleBase,
                        self.index.stages[0].is_none(),
                    ))
                    .child(button(
                        "reset-all",
                        "Reset File",
                        ResetFile,
                        unavailable || self.regions.is_empty(),
                    ))
                    .child(button(
                        "stage",
                        "Mark as Resolved",
                        MarkAsResolved,
                        unavailable || unresolved != 0,
                    )),
            )
            .child(
                h_flex()
                    .id("merge-panes")
                    .on_drag_move(cx.listener(Self::resize_panes))
                    .flex_1()
                    .items_stretch()
                    .min_h_0()
                    .w_full()
                    .child(
                        pane(
                            ours_title,
                            self.ours.clone(),
                            vec![
                                button("ours", "Accept", AcceptOurs, !can_choose || !has_ours),
                                button(
                                    "ignore-ours",
                                    "Ignore",
                                    IgnoreOurs,
                                    !can_choose || !has_theirs,
                                ),
                            ],
                            cx,
                        )
                        .flex_none()
                        .w(relative(self.side_widths[0])),
                    )
                    .child(divider("merge-ours-divider", PaneDivider::Ours))
                    .child(pane(
                        self.selected.map_or_else(
                            || "Result".into(),
                            |index| format!("Result · {}/{}", index + 1, self.regions.len()),
                        ),
                        self.result.clone(),
                        vec![
                            button(
                                "both",
                                "Ours + Theirs",
                                AcceptOursThenTheirs,
                                !can_choose || !has_ours || !has_theirs,
                            ),
                            button("manual", "Keep Edit", MarkConflictResolved, !can_choose),
                            button("reset", "Reset", ResetConflict, !can_choose),
                        ],
                        cx,
                    ))
                    .child(divider("merge-theirs-divider", PaneDivider::Theirs))
                    .child(
                        (if self.showing_base {
                            pane(
                                "Base · Stage 1".into(),
                                self.base.clone(),
                                vec![button(
                                    "accept-base",
                                    "Accept Base",
                                    AcceptBase,
                                    !can_choose
                                        || !selected
                                            .is_some_and(|region| region.sides.base.is_some()),
                                )],
                                cx,
                            )
                        } else {
                            pane(
                                theirs_title,
                                self.theirs.clone(),
                                vec![
                                    button(
                                        "theirs",
                                        "Accept",
                                        AcceptTheirs,
                                        !can_choose || !has_theirs,
                                    ),
                                    button(
                                        "ignore-theirs",
                                        "Ignore",
                                        IgnoreTheirs,
                                        !can_choose || !has_ours,
                                    ),
                                ],
                                cx,
                            )
                        })
                        .flex_none()
                        .w(relative(self.side_widths[1])),
                    ),
            )
            .child(
                h_flex()
                    .px_2()
                    .py_1()
                    .flex_shrink_0()
                    .border_t_1()
                    .border_color(cx.theme().colors().border)
                    .child(
                        Label::new(status)
                            .size(LabelSize::Small)
                            .color(if self.stale {
                                Color::Error
                            } else {
                                Color::Muted
                            }),
                    ),
            )
    }
}

fn short_id(commit: &str) -> &str {
    commit.get(..9).unwrap_or(commit)
}

fn button(
    id: &'static str,
    label: &'static str,
    action: impl Action,
    disabled: bool,
) -> AnyElement {
    Button::new(id, label)
        .size(ButtonSize::Compact)
        .disabled(disabled)
        .tooltip(Tooltip::text(label))
        .on_click(move |_, window, cx| {
            window.dispatch_action(action.boxed_clone(), cx);
        })
        .into_any_element()
}

fn divider(id: &'static str, divider: PaneDivider) -> impl IntoElement {
    div()
        .id(id)
        .w(px(4.))
        .h_full()
        .flex_shrink_0()
        .cursor_col_resize()
        .on_drag(divider, |divider, _, _, cx| cx.new(|_| *divider))
}
