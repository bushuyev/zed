use fs::{Fs as _, RemoveOptions, RenameOptions};
use gpui::{
    Action, AppContext as _, Entity, EntityInputHandler, TestAppContext, VisualContext as _,
    VisualTestContext,
};
use language::{Buffer, Capability, Point};
use multi_buffer::{MultiBuffer, MultiBufferOffset, PathKey, ToPoint as _};
use project::{FakeFs, Project, WorktreeId};
use serde_json::json;
use std::{path::Path, sync::Arc};
use util::{path, rel_path::rel_path};
use workspace::{
    GoToLastEditLocation, GoToNextEditLocation, GoToPreviousEditLocation, MultiWorkspace, Pane,
    SaveIntent, SplitDirection, Workspace,
};

use super::init_test;
use crate::{Editor, EditorMode, Redo, SelectionEffects, Undo};

struct Fixture {
    fs: Arc<FakeFs>,
    project: Entity<Project>,
    workspace: Entity<Workspace>,
    worktree: WorktreeId,
    cx: VisualTestContext,
}

impl Fixture {
    async fn new(cx: &mut TestAppContext) -> Self {
        let fs = FakeFs::new(cx.executor());
        let text = "one\ntwo\nthree\nfour\nfive\n";
        fs.insert_tree(
            path!("/root"),
            json!({
                "a.cpp": text, "b.cpp": text, "c.cpp": text, "d.cpp": text,
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let (window, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |window, _| window.workspace().clone());
        let worktree = project.read_with(cx, |project, cx| {
            project
                .worktrees(cx)
                .next()
                .expect("test worktree")
                .read(cx)
                .id()
        });
        Self {
            fs,
            project,
            workspace,
            worktree,
            cx: cx.clone(),
        }
    }

    async fn open(&mut self, path: &str, pane: Option<&Entity<Pane>>) -> Entity<Editor> {
        let worktree = self.worktree;
        let editor = self
            .workspace
            .update_in(&mut self.cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree, rel_path(path)),
                    pane.map(Entity::downgrade),
                    true,
                    window,
                    cx,
                )
            })
            .await
            .expect("open source file")
            .downcast::<Editor>()
            .expect("source editor");
        self.cx.run_until_parked();
        editor
    }

    fn pane(&self) -> Entity<Pane> {
        self.workspace
            .read_with(&self.cx, |workspace, _| workspace.active_pane().clone())
    }

    fn split(&mut self) -> Entity<Pane> {
        let pane = self.pane();
        self.workspace
            .update_in(&mut self.cx, |workspace, window, cx| {
                workspace.split_pane(pane, SplitDirection::Right, window, cx)
            })
    }

    async fn save(&mut self) {
        self.workspace
            .update_in(&mut self.cx, |workspace, window, cx| {
                workspace.save_active_item(SaveIntent::Save, window, cx)
            })
            .await
            .expect("save source file");
        self.cx.run_until_parked();
    }

    async fn close(&mut self, pane: &Entity<Pane>, editor: Entity<Editor>) {
        let editor_id = editor.entity_id();
        pane.update_in(&mut self.cx, |pane, window, cx| {
            pane.close_item_by_id(editor_id, SaveIntent::Skip, window, cx)
        })
        .await
        .expect("close source tab");
        drop(editor);
        self.cx.run_until_parked();
    }

    fn select(&mut self, editor: &Entity<Editor>, point: Point) {
        editor.update_in(&mut self.cx, |editor, window, cx| {
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
                selections.select_ranges([point..point]);
            });
        });
    }

    fn type_at(&mut self, editor: &Entity<Editor>, row: u32, column: u32, text: &str) {
        self.select(editor, Point::new(row, column));
        for character in text.chars() {
            editor.update_in(&mut self.cx, |editor, window, cx| {
                editor.replace_text_in_range(None, character.encode_utf8(&mut [0; 4]), window, cx);
            });
        }
        self.cx.run_until_parked();
    }

    fn act(&mut self, action: impl Action) {
        self.cx.dispatch_action(action);
        self.cx.run_until_parked();
    }

    #[track_caller]
    fn assert_location(&self, path: &str, row: u32, column: u32) {
        let (current_path, location) = self.workspace.read_with(&self.cx, |workspace, cx| {
            let editor = workspace
                .active_item_as::<Editor>(cx)
                .expect("active editor");
            let editor = editor.read(cx);
            let path = workspace
                .active_item(cx)
                .and_then(|item| item.project_path(cx))
                .expect("active file");
            let snapshot = editor.buffer().read(cx).read(cx);
            let location = editor.selections.newest_anchor().head().to_point(&snapshot);
            (path, location)
        });
        assert_eq!(current_path.path.as_ref(), rel_path(path));
        assert_eq!(location, Point::new(row, column));
    }

    fn text(&self, editor: &Entity<Editor>) -> String {
        editor.read_with(&self.cx, |editor, cx| editor.text(cx))
    }
}

#[gpui::test]
async fn test_workspace_edit_history_cross_file_panes_and_boundaries(cx: &mut TestAppContext) {
    init_test(cx, |_| {});
    let mut fixture = Fixture::new(cx).await;
    let left = fixture.pane();
    let right = fixture.split();
    let first = fixture.open("a.cpp", Some(&left)).await;
    fixture.type_at(&first, 1, 1, "A");
    let second = fixture.open("b.cpp", Some(&right)).await;
    fixture.type_at(&second, 2, 1, "B");
    let third = fixture.open("c.cpp", Some(&left)).await;
    fixture.type_at(&third, 3, 1, "C");
    let unrelated = fixture.open("d.cpp", Some(&right)).await;
    fixture.select(&unrelated, Point::new(4, 2));
    let contents = [&first, &second, &third, &unrelated].map(|editor| fixture.text(editor));

    fixture.act(GoToNextEditLocation);
    fixture.assert_location("d.cpp", 4, 2);
    fixture.act(GoToPreviousEditLocation);
    fixture.assert_location("c.cpp", 3, 2);
    assert_eq!(fixture.pane(), left);
    fixture.act(GoToPreviousEditLocation);
    fixture.assert_location("b.cpp", 2, 2);
    assert_eq!(fixture.pane(), right);
    fixture.act(GoToPreviousEditLocation);
    fixture.assert_location("a.cpp", 1, 2);
    fixture.act(GoToPreviousEditLocation);
    fixture.assert_location("a.cpp", 1, 2);
    fixture.act(GoToNextEditLocation);
    fixture.assert_location("b.cpp", 2, 2);
    fixture.act(GoToNextEditLocation);
    fixture.act(GoToNextEditLocation);
    fixture.assert_location("c.cpp", 3, 2);
    fixture.act(GoToPreviousEditLocation);
    fixture.act(GoToLastEditLocation);
    fixture.assert_location("c.cpp", 3, 2);
    assert_eq!(
        [&first, &second, &third, &unrelated].map(|editor| fixture.text(editor)),
        contents
    );
}

#[gpui::test(iterations = 5)]
async fn test_workspace_edit_history_reopens_closed_tabs_after_pane_is_destroyed(
    cx: &mut TestAppContext,
) {
    init_test(cx, |_| {});
    let mut fixture = Fixture::new(cx).await;
    let left = fixture.pane();
    let right = fixture.split();
    let first = fixture.open("a.cpp", Some(&left)).await;
    fixture.type_at(&first, 1, 1, "A");
    fixture.save().await;
    let second = fixture.open("b.cpp", Some(&right)).await;
    fixture.type_at(&second, 2, 1, "B");
    fixture.save().await;
    let third = fixture.open("c.cpp", Some(&right)).await;
    fixture.type_at(&third, 3, 1, "C");

    fixture.close(&left, first).await;
    fixture.close(&right, second).await;
    assert_eq!(
        fixture
            .workspace
            .read_with(&fixture.cx, |workspace, _| workspace.panes().len()),
        1
    );
    drop(left);

    fixture.cx.update(|window, cx| {
        for _ in 0..3 {
            window.dispatch_action(Box::new(GoToPreviousEditLocation), cx);
        }
    });
    fixture.cx.run_until_parked();
    fixture.assert_location("a.cpp", 1, 2);
    fixture.act(GoToNextEditLocation);
    fixture.assert_location("b.cpp", 2, 2);
    fixture.act(GoToNextEditLocation);
    fixture.assert_location("c.cpp", 3, 2);
    assert_eq!(fixture.pane(), right);
}

#[gpui::test]
async fn test_workspace_edit_history_groups_typing_tracks_anchors_and_keeps_newer_entries(
    cx: &mut TestAppContext,
) {
    init_test(cx, |_| {});
    let mut fixture = Fixture::new(cx).await;
    let first = fixture.open("a.cpp", None).await;
    fixture.type_at(&first, 2, 1, "abc");
    let second = fixture.open("b.cpp", None).await;
    fixture.type_at(&second, 1, 0, "B");
    first.update_in(&mut fixture.cx, |editor, window, cx| {
        editor.transact(window, cx, |editor, _, cx| {
            editor.edit([(Point::zero()..Point::zero(), "x\ny\n")], cx)
        });
    });
    fixture.open("d.cpp", None).await;

    fixture.act(GoToPreviousEditLocation);
    fixture.assert_location("a.cpp", 0, 0);
    fixture.act(GoToPreviousEditLocation);
    fixture.assert_location("b.cpp", 1, 1);
    fixture.act(GoToPreviousEditLocation);
    fixture.assert_location("a.cpp", 4, 4);
    fixture.act(GoToPreviousEditLocation);
    fixture.assert_location("a.cpp", 4, 4);

    fixture.type_at(&first, 4, 4, "!");
    fixture.act(GoToPreviousEditLocation);
    fixture.assert_location("a.cpp", 4, 5);
    fixture.act(GoToPreviousEditLocation);
    fixture.assert_location("a.cpp", 0, 0);
    fixture.act(GoToPreviousEditLocation);
    fixture.assert_location("b.cpp", 1, 1);
    fixture.act(GoToPreviousEditLocation);
    fixture.assert_location("a.cpp", 4, 4);
}

#[gpui::test]
async fn test_workspace_edit_history_resolves_multibuffer_edits_to_files(cx: &mut TestAppContext) {
    init_test(cx, |_| {});
    let mut fixture = Fixture::new(cx).await;
    let mut buffers = Vec::<Entity<Buffer>>::new();
    for name in ["a.cpp", "b.cpp"] {
        let worktree = fixture.worktree;
        buffers.push(
            fixture
                .project
                .update(&mut fixture.cx, |project, cx| {
                    project.open_buffer((worktree, rel_path(name)), cx)
                })
                .await
                .expect("underlying buffer"),
        );
    }
    let multibuffer = fixture.cx.new(|cx| {
        let mut multibuffer = MultiBuffer::new(Capability::ReadWrite);
        for (index, buffer) in buffers.into_iter().enumerate() {
            multibuffer.set_excerpts_for_path(
                PathKey::sorted(index as u64),
                buffer,
                [Point::new(2, 0)..Point::new(4, 0)],
                0,
                cx,
            );
        }
        multibuffer
    });
    let project = fixture.project.clone();
    let editor = fixture.cx.new_window_entity(|window, cx| {
        Editor::new(EditorMode::full(), multibuffer, Some(project), window, cx)
    });
    fixture
        .workspace
        .update_in(&mut fixture.cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        });
    editor.update_in(&mut fixture.cx, |editor, window, cx| {
        let snapshot = editor.buffer().read(cx).read(cx);
        let offsets = snapshot
            .text()
            .match_indices("three")
            .map(|(offset, _)| {
                let offset = MultiBufferOffset(offset + 1);
                (offset..offset, "!")
            })
            .collect::<Vec<_>>();
        assert_eq!(offsets.len(), 2);
        drop(snapshot);
        editor.transact(window, cx, |editor, _, cx| editor.edit(offsets, cx));
    });
    fixture.save().await;
    let pane = fixture.pane();
    fixture.close(&pane, editor).await;
    fixture.open("d.cpp", None).await;
    fixture.act(GoToPreviousEditLocation);
    fixture.assert_location("b.cpp", 2, 1);
    fixture.act(GoToPreviousEditLocation);
    fixture.assert_location("a.cpp", 2, 1);
}

#[gpui::test]
async fn test_workspace_edit_history_skips_deleted_files_and_follows_renames(
    cx: &mut TestAppContext,
) {
    init_test(cx, |_| {});
    let mut fixture = Fixture::new(cx).await;
    let first = fixture.open("a.cpp", None).await;
    fixture.type_at(&first, 1, 1, "A");
    fixture.save().await;
    let second = fixture.open("b.cpp", None).await;
    fixture.type_at(&second, 2, 1, "B");
    fixture.save().await;
    let third = fixture.open("c.cpp", None).await;
    fixture.type_at(&third, 3, 1, "C");
    let pane = fixture.pane();
    fixture.close(&pane, first).await;
    fixture.close(&pane, second).await;
    fixture
        .fs
        .remove_file(Path::new(path!("/root/b.cpp")), RemoveOptions::default())
        .await
        .expect("delete edited file");
    fixture
        .fs
        .rename(
            Path::new(path!("/root/a.cpp")),
            Path::new(path!("/root/moved.cpp")),
            RenameOptions::default(),
        )
        .await
        .expect("rename edited file");
    fixture.cx.run_until_parked();

    fixture.act(GoToLastEditLocation);
    fixture.assert_location("c.cpp", 3, 2);
    fixture.act(GoToPreviousEditLocation);
    fixture.assert_location("moved.cpp", 1, 2);
    fixture.act(GoToPreviousEditLocation);
    fixture.assert_location("moved.cpp", 1, 2);
    fixture.act(GoToNextEditLocation);
    fixture.assert_location("c.cpp", 3, 2);
}

#[gpui::test]
async fn test_workspace_edit_history_undo_redo_real_changes_and_workspace_isolation(
    cx: &mut TestAppContext,
) {
    init_test(cx, |_| {});
    let mut first = Fixture::new(cx).await;
    let mut second = Fixture::new(cx).await;
    let source = first.open("a.cpp", None).await;
    first.type_at(&source, 2, 0, "A");
    first.act(Undo);
    assert_eq!(first.text(&source), "one\ntwo\nthree\nfour\nfive\n");
    first.act(Redo);
    let edited = first.text(&source);
    assert_eq!(edited, "one\ntwo\nAthree\nfour\nfive\n");

    let other = second.open("b.cpp", None).await;
    second.type_at(&other, 0, 1, "B");
    let unrelated = first.open("c.cpp", None).await;
    first.select(&unrelated, Point::new(3, 1));
    unrelated.update_in(&mut first.cx, |editor, window, cx| {
        editor.transact(window, cx, |editor, _, cx| {
            editor.edit([(MultiBufferOffset(0)..MultiBufferOffset(3), "one")], cx)
        });
    });
    let document = unrelated.read_with(&first.cx, |editor, cx| {
        editor
            .buffer()
            .read(cx)
            .as_singleton()
            .expect("open document")
    });
    document.update(&mut first.cx, |document, cx| {
        document.edit([(0..0, "external: ")], None, cx);
    });
    first.act(GoToPreviousEditLocation);
    first.assert_location("a.cpp", 2, 1);
    first.act(GoToPreviousEditLocation);
    first.assert_location("a.cpp", 2, 0);
    first.act(GoToPreviousEditLocation);
    first.assert_location("a.cpp", 2, 1);
    first.act(GoToPreviousEditLocation);
    first.assert_location("a.cpp", 2, 1);
    assert_eq!(first.text(&source), edited);

    second.open("d.cpp", None).await;
    second.act(GoToLastEditLocation);
    second.assert_location("b.cpp", 0, 2);
    second.act(GoToPreviousEditLocation);
    second.assert_location("b.cpp", 0, 2);
}
