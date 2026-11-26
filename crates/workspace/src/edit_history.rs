use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::Arc,
};

use gpui::{App, AsyncWindowContext, Context, Entity, EntityId, WeakEntity, Window};
use itertools::Either;
use language::{Anchor, Bias, Buffer, DiskState, Point, ToPoint as _};
use project::{Project, ProjectEntryId, ProjectItem as _, ProjectPath};

use crate::{
    ItemHandle, Pane, Toast, Workspace, item::ItemBufferKind, notifications::NotificationId,
};

pub(crate) const MAX_EDIT_HISTORY_ENTRIES: usize = 1024;

pub struct EditLocation {
    path: ProjectPath,
    entry_id: Option<ProjectEntryId>,
    absolute_path: Option<PathBuf>,
    buffer: WeakEntity<Buffer>,
    editor_id: EntityId,
    anchor: Anchor,
    point: Point,
}

impl EditLocation {
    pub fn new(
        buffer: &Entity<Buffer>,
        point: Point,
        editor_id: EntityId,
        cx: &App,
    ) -> Option<Self> {
        let document = buffer.read(cx);
        let file = document.file()?;
        if file.disk_state().is_deleted() {
            return None;
        }
        Some(Self {
            path: document.project_path(cx)?,
            entry_id: document.entry_id(cx),
            absolute_path: file.file_system_abs_path(cx),
            buffer: buffer.downgrade(),
            editor_id,
            anchor: document.anchor_before(point),
            point,
        })
    }

    pub fn project_path(&self, project: &Project, cx: &App) -> Option<ProjectPath> {
        if let Some(path) = self.entry_id.and_then(|id| project.path_for_entry(id, cx)) {
            return Some(path);
        }
        if let Some(buffer) = self.buffer.upgrade() {
            let buffer = buffer.read(cx);
            if Self::is_missing(buffer, true) {
                return None;
            }
            return buffer.project_path(cx);
        }
        Some(self.path.clone())
    }

    pub fn absolute_path(&self) -> Option<&Path> {
        self.absolute_path.as_deref()
    }

    pub fn point(&self, buffer: Option<&Buffer>) -> Point {
        match buffer {
            Some(buffer) if buffer.can_resolve(&self.anchor) => self.anchor.to_point(buffer),
            Some(buffer) => buffer.clip_point(self.point, Bias::Left),
            None => self.point,
        }
    }

    fn same_line(&self, previous: &Self, cx: &App) -> bool {
        if self.buffer == previous.buffer
            && let Some(buffer) = self.buffer.upgrade()
            && buffer.read(cx).can_resolve(&previous.anchor)
        {
            return previous.anchor.to_point(buffer.read(cx)).row == self.point.row;
        }
        let same_document = match (self.entry_id, previous.entry_id) {
            (Some(current), Some(previous)) => current == previous,
            _ => self.path == previous.path,
        };
        same_document && self.point.row == previous.point.row
    }

    fn is_missing(buffer: &Buffer, allow_new: bool) -> bool {
        buffer.file().is_none_or(|file| match file.disk_state() {
            DiskState::Deleted => true,
            DiskState::New => !allow_new,
            _ => false,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum EditHistoryDirection {
    Previous,
    Next,
    Last,
}

pub(crate) enum EditHistoryRequest {
    Move(EditHistoryDirection),
    Select(Arc<EditLocation>),
}

pub(crate) struct EditHistory<T> {
    entries: VecDeque<T>,
    position: Option<usize>,
    capacity: usize,
}

impl<T> EditHistory<T> {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            position: None,
            capacity,
        }
    }

    pub(crate) fn record(&mut self, entry: T, should_group: impl FnOnce(&T, &T) -> bool) {
        let was_traversing = self.position.take().is_some();
        if !was_traversing
            && let Some(previous) = self.entries.back_mut()
            && should_group(&entry, previous)
        {
            *previous = entry;
            return;
        }
        self.entries.push_back(entry);
        if self.entries.len() > self.capacity {
            self.entries.pop_front();
        }
    }

    pub(crate) fn candidates(
        &self,
        direction: EditHistoryDirection,
    ) -> impl Iterator<Item = usize> + use<T> {
        let oldest = match direction {
            EditHistoryDirection::Next => {
                self.position.map_or(self.entries.len(), |index| index + 1)
            }
            _ => 0,
        };
        let newest = match direction {
            EditHistoryDirection::Previous => self.position.unwrap_or(self.entries.len()),
            _ => self.entries.len(),
        };
        let mut indices = oldest..newest;
        std::iter::from_fn(move || match direction {
            EditHistoryDirection::Next => indices.next(),
            _ => indices.next_back(),
        })
    }

    pub(crate) fn entry(&self, index: usize) -> Option<&T> {
        self.entries.get(index)
    }

    pub(crate) fn select(&mut self, index: usize) {
        debug_assert!(index < self.entries.len());
        self.position = Some(index);
    }
}

impl Workspace {
    pub fn edit_locations(&self) -> impl Iterator<Item = Arc<EditLocation>> + '_ {
        self.edit_history.entries.iter().rev().cloned()
    }

    pub fn record_edit_locations(
        &mut self,
        mut locations: Vec<EditLocation>,
        group: bool,
        cx: &App,
    ) {
        if locations.is_empty() {
            return;
        }
        self.pending_edit_navigation.clear();
        self.edit_history_navigation.take();
        locations.sort_by(|left, right| left.path.cmp(&right.path));
        for location in locations {
            self.edit_history
                .record(Arc::new(location), |current, previous| {
                    group && current.same_line(previous, cx)
                });
        }
    }

    pub fn select_edit_location(
        &mut self,
        location: Arc<EditLocation>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_edit_navigation.clear();
        self.edit_history_navigation.take();
        self.queue_edit_navigation(EditHistoryRequest::Select(location), window, cx);
    }

    pub(crate) fn navigate_edit_history(
        &mut self,
        direction: EditHistoryDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.queue_edit_navigation(EditHistoryRequest::Move(direction), window, cx);
    }

    fn queue_edit_navigation(
        &mut self,
        request: EditHistoryRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pending_edit_navigation.len() == MAX_EDIT_HISTORY_ENTRIES {
            return;
        }
        self.pending_edit_navigation.push_back(request);
        if self.edit_history_navigation.is_some() {
            return;
        }
        self.edit_history_navigation = Some(cx.spawn_in(window, async move |workspace, cx| {
            // Advance only after a successful jump so queued commands also count across missing files.
            loop {
                let Ok(Some((indices, explicitly_selected))) =
                    workspace.update(cx, |workspace, _| {
                        let request = workspace.pending_edit_navigation.pop_front()?;
                        let history = &workspace.edit_history;
                        Some(match request {
                            EditHistoryRequest::Move(direction) => {
                                (Either::Left(history.candidates(direction)), false)
                            }
                            EditHistoryRequest::Select(location) => {
                                let index = history
                                    .entries
                                    .iter()
                                    .position(|entry| Arc::ptr_eq(entry, &location));
                                (Either::Right(index.into_iter()), true)
                            }
                        })
                    })
                else {
                    break;
                };
                let mut destination = None;
                for index in indices {
                    let Ok(Some(location)) = workspace.read_with(cx, |workspace, _| {
                        workspace.edit_history.entry(index).cloned()
                    }) else {
                        break;
                    };
                    if Self::navigate_to_edit(&workspace, location, cx)
                        .await
                        .is_some()
                    {
                        destination = Some(index);
                        break;
                    }
                }
                if workspace
                    .update(cx, |workspace, cx| {
                        if let Some(index) = destination {
                            workspace.edit_history.select(index);
                        } else if explicitly_selected {
                            struct MissingEditLocation;
                            workspace.show_toast(
                                Toast::new(
                                    NotificationId::unique::<MissingEditLocation>(),
                                    "This edit location is no longer available",
                                ),
                                cx,
                            );
                        }
                    })
                    .is_err()
                {
                    return;
                }
            }
            workspace
                .update(cx, |workspace, _| {
                    workspace.edit_history_navigation.take();
                })
                .ok();
        }));
    }

    async fn navigate_to_edit(
        workspace: &WeakEntity<Self>,
        location: Arc<EditLocation>,
        cx: &mut AsyncWindowContext,
    ) -> Option<()> {
        let (project, path) = workspace
            .read_with(cx, |workspace, cx| {
                let project = workspace.project.read(cx);
                let path = location.project_path(project, cx)?;
                let path = project.worktree_for_id(path.worktree_id, cx).map(|_| path);
                Some((workspace.project.clone(), path))
            })
            .ok()??;
        let (path, _worktree) = if let Some(path) = path {
            (path, None)
        } else {
            let absolute_path = location.absolute_path.as_ref()?;
            let (worktree, path) = cx
                .update(|_, cx| {
                    Self::project_path_for_path(project.clone(), absolute_path, false, cx)
                })
                .ok()?
                .await
                .ok()?;
            (path, Some(worktree))
        };

        if workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.activate_open_edit(&path, &location, window, cx)
            })
            .ok()?
        {
            return Some(());
        }

        let (entry_id, build_item) = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.load_path(path.clone(), window, cx)
            })
            .ok()?
            .await
            .ok()?;
        workspace
            .update_in(cx, |workspace, window, cx| {
                let buffer = project.read(cx).get_open_buffer(&path, cx)?;
                if EditLocation::is_missing(buffer.read(cx), buffer.downgrade() == location.buffer)
                {
                    return None;
                }
                // The document may have been opened while the load was in progress.
                if !workspace.activate_open_edit(&path, &location, window, cx) {
                    let pane = workspace
                        .last_active_center_pane
                        .as_ref()
                        .and_then(WeakEntity::upgrade)
                        .filter(|pane| workspace.panes.contains(pane))
                        .unwrap_or_else(|| workspace.active_pane.clone());
                    let item = pane.update(cx, |pane, cx| {
                        pane.open_item(
                            entry_id, path, true, false, true, None, window, cx, build_item,
                        )
                    });
                    item.navigate(location, window, cx);
                }
                Some(())
            })
            .ok()?
    }

    fn activate_open_edit(
        &mut self,
        path: &ProjectPath,
        location: &Arc<EditLocation>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(item) = self.find_open_edit(path, location, cx) else {
            return false;
        };
        self.activate_item(item.as_ref(), true, true, window, cx);
        item.navigate(location.clone(), window, cx);
        true
    }

    fn find_open_edit(
        &self,
        path: &ProjectPath,
        location: &EditLocation,
        cx: &App,
    ) -> Option<Box<dyn ItemHandle>> {
        if self
            .project
            .read(cx)
            .get_open_buffer(path, cx)
            .is_some_and(|buffer| {
                EditLocation::is_missing(buffer.read(cx), buffer.downgrade() == location.buffer)
            })
        {
            return None;
        }
        let matches_path = |item: &dyn ItemHandle| {
            item.buffer_kind(cx) == ItemBufferKind::Singleton
                && item.project_path(cx).as_ref() == Some(path)
        };
        let original_pane = self
            .panes_by_item
            .get(&location.editor_id)
            .and_then(WeakEntity::upgrade);
        if let Some(pane) = original_pane.filter(|pane| self.panes.contains(pane))
            && let Some(item) = pane
                .read(cx)
                .items()
                .find(|item| item.item_id() == location.editor_id && matches_path(item.as_ref()))
        {
            return Some(item.boxed_clone());
        }
        self.active_pane
            .read(cx)
            .item_for_path(path.clone(), cx)
            .or_else(|| {
                self.panes
                    .iter()
                    .filter(|pane| *pane != &self.active_pane)
                    .find_map(|pane: &Entity<Pane>| pane.read(cx).item_for_path(path.clone(), cx))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{EditHistory, EditHistoryDirection::*};

    fn navigate<T: Copy>(
        history: &mut EditHistory<T>,
        direction: super::EditHistoryDirection,
        valid: impl Fn(&T) -> bool,
    ) -> Option<T> {
        let index = history
            .candidates(direction)
            .find(|&index| history.entry(index).is_some_and(&valid))?;
        let entry = *history.entry(index)?;
        history.select(index);
        Some(entry)
    }

    #[test]
    fn edit_history_traversal() {
        let mut history = EditHistory::new(4);
        for direction in [Previous, Next, Last] {
            assert_eq!(navigate(&mut history, direction, |_| true), None);
        }
        history.record(1, |_, _| false);
        assert_eq!(navigate(&mut history, Next, |_| true), None);
        assert_eq!(navigate(&mut history, Previous, |_| true), Some(1));
        assert_eq!(navigate(&mut history, Next, |_| true), None);
        assert_eq!(navigate(&mut history, Previous, |_| true), None);
        for entry in 2..=4 {
            history.record(entry, |_, _| false);
        }
        assert_eq!(navigate(&mut history, Previous, |_| true), Some(4));
        assert_eq!(navigate(&mut history, Previous, |_| true), Some(3));
        assert_eq!(navigate(&mut history, Previous, |_| true), Some(2));
        assert_eq!(navigate(&mut history, Next, |_| true), Some(3));
        assert_eq!(navigate(&mut history, Last, |_| true), Some(4));
        assert_eq!(navigate(&mut history, Next, |_| true), None);
    }

    #[test]
    fn edit_history_grouping_capacity_and_recording_during_traversal() {
        let mut history = EditHistory::new(3);
        let same_line = |current: &(char, u32, u32), previous: &(char, u32, u32)| {
            (current.0, current.1) == (previous.0, previous.1)
        };
        history.record(('a', 7, 1), same_line);
        history.record(('a', 7, 2), same_line);
        history.record(('b', 7, 3), same_line);
        history.record(('a', 7, 4), same_line);
        assert_eq!(history.entries.len(), 3);
        assert_eq!(history.entry(0), Some(&('a', 7, 2)));
        assert_eq!(
            navigate(&mut history, Previous, |_| true),
            Some(('a', 7, 4))
        );
        assert_eq!(
            navigate(&mut history, Previous, |_| true),
            Some(('b', 7, 3))
        );

        history.record(('a', 7, 5), same_line);
        assert_eq!(navigate(&mut history, Next, |_| true), None);
        assert_eq!(
            navigate(&mut history, Previous, |_| true),
            Some(('a', 7, 5))
        );
        assert_eq!(
            navigate(&mut history, Previous, |_| true),
            Some(('a', 7, 4))
        );
        assert_eq!(
            navigate(&mut history, Previous, |_| true),
            Some(('b', 7, 3))
        );
        assert_eq!(navigate(&mut history, Previous, |_| true), None);
    }

    #[test]
    fn edit_history_skips_invalid_entries_in_both_directions() {
        let mut history = EditHistory::new(10);
        for entry in 0..=6 {
            history.record(entry, |_, _| false);
        }
        let valid = |entry: &u32| [1, 3, 5].contains(entry);
        assert_eq!(navigate(&mut history, Last, valid), Some(5));
        assert_eq!(navigate(&mut history, Next, valid), None);
        assert_eq!(navigate(&mut history, Previous, valid), Some(3));
        assert_eq!(navigate(&mut history, Previous, valid), Some(1));
        assert_eq!(navigate(&mut history, Previous, valid), None);
        assert_eq!(navigate(&mut history, Next, valid), Some(3));
    }
}
