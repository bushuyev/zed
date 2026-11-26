use std::sync::Arc;

use fuzzy_nucleo::{StringMatch, StringMatchCandidate, match_strings};
use gpui::{App, Context, DismissEvent, Entity, SharedString, Task, WeakEntity, Window};
use language::Point;
use picker::{MatchLocation, Picker, PickerDelegate, PreviewUpdate};
use project::Project;
use ui::{HighlightedLabel, ListItem, ListItemSpacing, prelude::*};
use workspace::{EditLocation, ShowEditHistory, Workspace};

pub(crate) fn show(
    workspace: &mut Workspace,
    _: &ShowEditHistory,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().clone();
    let delegate = EditHistoryDelegate::new(workspace, cx.weak_entity(), project.clone(), cx);
    workspace.toggle_modal(window, cx, move |window, cx| {
        let preview = picker_preview::editor_preview(project, window, cx);
        Picker::uniform_list_with_preview(delegate, preview, window, cx).reopenable(false, cx)
    });
}

struct Row {
    location: Arc<EditLocation>,
    source_line: Option<SharedString>,
}

struct EditHistoryDelegate {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    rows: Vec<Row>,
    candidates: Vec<StringMatchCandidate>,
    matches: Vec<StringMatch>,
    selected_index: usize,
}

impl EditHistoryDelegate {
    fn new(
        workspace: &Workspace,
        workspace_handle: WeakEntity<Workspace>,
        project: Entity<Project>,
        cx: &App,
    ) -> Self {
        let mut rows = Vec::new();
        let mut candidates = Vec::new();
        let project_state = project.read(cx);
        for location in workspace.edit_locations() {
            let Some(path) = location.project_path(project_state, cx) else {
                continue;
            };
            let display_path = project_state
                .short_full_path_for_project_path(&path, cx)
                .filter(|path| !path.is_empty())
                .or_else(|| {
                    location
                        .absolute_path()
                        .map(|path| path.to_string_lossy().into_owned())
                })
                .unwrap_or_else(|| path.path.display(project_state.path_style(cx)).to_string());
            let buffer = project_state.get_open_buffer(&path, cx);
            let buffer = buffer.as_ref().map(|buffer| buffer.read(cx));
            let point = location.point(buffer);
            let source_line = buffer.and_then(|buffer| {
                let start = Point::new(point.row, 0);
                let end = Point::new(point.row, buffer.line_len(point.row));
                let text: String = buffer
                    .text_for_range(start..end)
                    .flat_map(str::chars)
                    .skip_while(|character| character.is_whitespace())
                    .take(160)
                    .collect();
                (!text.is_empty()).then(|| SharedString::from(text))
            });
            candidates.push(StringMatchCandidate::new(
                rows.len(),
                format!("{display_path}:{}", point.row + 1),
            ));
            rows.push(Row {
                location,
                source_line,
            });
        }
        Self {
            workspace: workspace_handle,
            project,
            rows,
            candidates,
            matches: Vec::new(),
            selected_index: 0,
        }
    }

    fn selected_location(&self) -> Option<&Arc<EditLocation>> {
        let selected = self.matches.get(self.selected_index)?;
        self.rows
            .get(selected.candidate_id)
            .map(|row| &row.location)
    }
}

impl PickerDelegate for EditHistoryDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "edit-history"
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, index: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected_index = index;
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        "Search edit history by file path…".into()
    }

    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        Some(
            if self.rows.is_empty() {
                "No edits yet"
            } else {
                "No matching edits"
            }
            .into(),
        )
    }

    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        self.matches = match_strings(&self.candidates, &query, Default::default());
        self.selected_index = 0;
        Task::ready(())
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(location) = self.selected_location().cloned() else {
            return;
        };
        self.workspace
            .update(cx, |workspace, cx| {
                workspace.select_edit_location(location, window, cx)
            })
            .ok();
        cx.emit(DismissEvent);
    }

    fn dismissed(&mut self, _: &mut Window, _: &mut Context<Picker<Self>>) {}

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let matched = self.matches.get(index)?;
        let row = self.rows.get(matched.candidate_id)?;
        Some(
            ListItem::new(index)
                .spacing(ListItemSpacing::Sparse)
                .inset(true)
                .toggle_state(selected)
                .start_slot::<Icon>(Some(
                    Icon::new(IconName::Pencil)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                ))
                .child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .child(
                            HighlightedLabel::new(
                                matched.string.clone(),
                                matched.positions.clone(),
                            )
                            .truncate(),
                        )
                        .when_some(row.source_line.clone(), |row, source_line| {
                            row.child(
                                Label::new(source_line)
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .truncate(),
                            )
                        }),
                ),
        )
    }

    fn try_get_preview_data_for_match(&self, cx: &App) -> Option<PreviewUpdate> {
        let location = self.selected_location()?;
        let project = self.project.read(cx);
        let path = location.project_path(project, cx)?;
        if let Some(buffer) = project.get_open_buffer(&path, cx) {
            let document = buffer.read(cx);
            let highlight = MatchLocation::at_point(document, location.point(Some(document)));
            return Some(PreviewUpdate::from_buffer(buffer, highlight));
        }
        let absolute_path = project
            .absolute_path(&path, cx)
            .or_else(|| location.absolute_path().map(ToOwned::to_owned))?;
        Some(PreviewUpdate::from_path_at_point(
            absolute_path,
            location.point(None),
        ))
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;
    use menu::Confirm;
    use serde_json::json;
    use util::{path, rel_path::rel_path};
    use workspace::{GoToPreviousEditLocation, MultiWorkspace};

    use super::*;
    use crate::tests::init_test;

    #[gpui::test]
    async fn test_edit_history_picker_filters_and_reopens_a_closed_file(cx: &mut TestAppContext) {
        let app = init_test(cx);
        app.fs.as_fake().insert_tree(
            path!("/root"),
            json!({ "one.txt": "alpha\nbeta\n", "two.txt": "gamma\ndelta\n", "three.txt": "epsilon\nzeta\n" }),
        ).await;
        let project = Project::test(app.fs.clone(), [path!("/root").as_ref()], cx).await;
        let worktree = project.read_with(cx, |project, cx| {
            project
                .worktrees(cx)
                .next()
                .expect("test worktree")
                .read(cx)
                .id()
        });
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());

        for (file, row) in [("one.txt", 0), ("two.txt", 1), ("three.txt", 0)] {
            let buffer = project
                .update(cx, |project, cx| {
                    project.open_buffer((worktree, rel_path(file)), cx)
                })
                .await
                .expect("test buffer");
            workspace.update(cx, |workspace, cx| {
                let location =
                    EditLocation::new(&buffer, Point::new(row, 1), buffer.entity_id(), cx)
                        .expect("file-backed edit location");
                workspace.record_edit_locations(vec![location], false, cx);
            });
        }

        cx.dispatch_action(ShowEditHistory);
        let picker = workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_item(cx).is_none());
            workspace
                .active_modal::<Picker<EditHistoryDelegate>>(cx)
                .expect("edit history picker")
        });
        picker.read_with(cx, |picker, _| {
            let labels: Vec<_> = picker
                .delegate
                .matches
                .iter()
                .map(|entry| entry.string.as_ref())
                .collect();
            assert_eq!(labels, ["three.txt:1", "two.txt:2", "one.txt:1"]);
        });
        cx.simulate_input("two.txt");
        picker.read_with(cx, |picker, cx| {
            assert_eq!(picker.delegate.match_count(), 1);
            assert_eq!(picker.delegate.matches.first().map(|entry| entry.string.as_ref()), Some("two.txt:2"));
            let update = picker.delegate.try_get_preview_data_for_match(cx).expect("closed-file preview");
            assert!(matches!(update.source, picker::PreviewSource::Path { point: Some(point), .. } if point == Point::new(1, 1)));
        });

        cx.dispatch_action(Confirm);
        let editor = workspace.read_with(cx, |workspace, cx| {
            assert!(
                workspace
                    .active_modal::<Picker<EditHistoryDelegate>>(cx)
                    .is_none()
            );
            workspace
                .active_item_as::<editor::Editor>(cx)
                .expect("reopened editor")
        });
        editor.update(cx, |editor, cx| {
            assert_eq!(
                editor.target_file_abs_path(cx).as_deref(),
                Some(std::path::Path::new(path!("/root/two.txt")))
            );
            assert_eq!(
                editor
                    .selections
                    .newest_adjusted(&editor.display_snapshot(cx))
                    .head(),
                Point::new(1, 1)
            );
        });

        cx.dispatch_action(GoToPreviousEditLocation);
        workspace.read_with(cx, |workspace, cx| {
            let path = workspace
                .active_item(cx)
                .and_then(|item| item.project_path(cx))
                .expect("previous edit");
            assert_eq!(path.path.as_ref(), rel_path("one.txt"));
        });
    }
}
