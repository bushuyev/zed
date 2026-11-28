use std::path::Path;

use fs::RealFs;
use git::repository::repo_path;
use gpui::{TestAppContext, UpdateGlobal as _, VisualTestContext};
use settings::SettingsStore;
use workspace::{AppState, MultiWorkspace};

use super::*;

async fn git(
    executor: gpui::BackgroundExecutor,
    path: &Path,
    args: &[&str],
    expected_code: i32,
) -> String {
    let output = git::repository::untrusted_git_command(Path::new("git"), path, executor, args)
        .env("GIT_CONFIG_GLOBAL", "")
        .env("GIT_CONFIG_SYSTEM", "")
        .env("GIT_AUTHOR_NAME", "Merge Test")
        .env("GIT_AUTHOR_EMAIL", "merge@zed.test")
        .env("GIT_COMMITTER_NAME", "Merge Test")
        .env("GIT_COMMITTER_EMAIL", "merge@zed.test")
        .output()
        .await
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(expected_code),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

async fn fixture(
    cx: &mut TestAppContext,
) -> (
    tempfile::TempDir,
    Entity<Workspace>,
    Entity<Repository>,
    VisualTestContext,
) {
    cx.executor().allow_parking();
    cx.update(|cx| {
        let settings = SettingsStore::test(cx);
        cx.set_global(settings);
        project::trusted_worktrees::init(Default::default(), cx);
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(r#"{"session":{"trust_all_worktrees":true}}"#, cx)
                .unwrap();
        });
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        crate::init(cx);
        let app_state = AppState::test(cx);
        workspace::init(app_state, cx);
        editor::init(cx);
    });
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    git(cx.executor(), root, &["init", "-b", "main"], 0).await;
    std::fs::write(root.join("conflict.cpp"), "int step = 10;\n").unwrap();
    std::fs::write(root.join("unrelated.txt"), "base\n").unwrap();
    git(cx.executor(), root, &["add", "."], 0).await;
    git(cx.executor(), root, &["commit", "-m", "base"], 0).await;
    git(cx.executor(), root, &["switch", "-c", "topic"], 0).await;
    std::fs::write(root.join("conflict.cpp"), "int step = 30;\n").unwrap();
    git(cx.executor(), root, &["commit", "-am", "topic"], 0).await;
    git(cx.executor(), root, &["switch", "main"], 0).await;
    std::fs::write(root.join("conflict.cpp"), "int step = 20;\n").unwrap();
    git(cx.executor(), root, &["commit", "-am", "main"], 0).await;
    git(cx.executor(), root, &["merge", "--no-edit", "topic"], 1).await;

    let project = Project::test(RealFs::new(None, cx.executor()), [root], cx).await;
    let repository = project.read_with(cx, |project, cx| project.active_repository(cx).unwrap());
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = window
        .read_with(cx, |multi, _| multi.workspace().clone())
        .unwrap();
    let window_cx = VisualTestContext::from_window(window.into(), cx);
    (directory, workspace, repository, window_cx)
}

async fn open(
    workspace: &Entity<Workspace>,
    repository: &Entity<Repository>,
    cx: &mut VisualTestContext,
) -> Entity<MergeEditor> {
    cx.update(|window, cx| {
        MergeEditor::open(
            workspace.downgrade(),
            repository.clone(),
            repo_path("conflict.cpp"),
            window,
            cx,
        )
    })
    .await
    .unwrap()
}

async fn choose(item: &Entity<MergeEditor>, choice: Choice, cx: &mut VisualTestContext) {
    item.update_in(cx, |item, window, cx| {
        item.request_choice(choice, false, window, cx);
        item._job.take().unwrap()
    })
    .await;
}

#[gpui::test]
async fn test_merge_editor_shared_buffer_undo_redo_and_stage(cx: &mut TestAppContext) {
    let (directory, workspace, repository, mut cx) = fixture(cx).await;
    let root = directory.path();
    std::fs::write(root.join("unrelated.txt"), "keep staged\n").unwrap();
    git(cx.executor(), root, &["add", "unrelated.txt"], 0).await;
    let result_buffer = workspace
        .update_in(&mut cx, |workspace, _, cx| {
            workspace.project().update(cx, |project, cx| {
                project.open_local_buffer(&root.join("conflict.cpp"), cx)
            })
        })
        .await
        .unwrap();
    result_buffer.update(&mut cx, |buffer, cx| {
        buffer.edit([(0..0, "// manual work\n")], None, cx);
    });
    let item = open(&workspace, &repository, &mut cx).await;
    assert_eq!(open(&workspace, &repository, &mut cx).await, item);
    item.read_with(&cx, |item, cx| {
        assert_eq!(item.buffer, result_buffer);
        assert_eq!(item.unresolved(), 1);
        let side_text = |pane| item.editor(pane).read(cx).text(cx);
        assert_eq!(side_text(Pane::Ours), "int step = 20;\n");
        assert_eq!(side_text(Pane::Base), "int step = 10;\n");
        assert_eq!(side_text(Pane::Theirs), "int step = 30;\n");
        assert!(item.ours.read(cx).read_only(cx));
        assert!(item.theirs.read(cx).read_only(cx));
    });
    item.update_in(&mut cx, |item, window, cx| {
        item.stage(window, cx);
        assert!(!item.busy);
    });
    choose(&item, Choice::Theirs, &mut cx).await;
    let expected = "// manual work\nint step = 30;\n";
    item.read_with(&cx, |item, cx| {
        assert_eq!(item.unresolved(), 0);
        assert_eq!(item.buffer.read(cx).text(), expected);
    });
    assert!(
        !git(cx.executor(), root, &["ls-files", "-u"], 0)
            .await
            .is_empty()
    );
    result_buffer.update(&mut cx, |buffer, cx| assert!(buffer.undo(cx).is_some()));
    item.read_with(&cx, |item, cx| {
        assert_eq!(item.unresolved(), 1);
        assert!(item.buffer.read(cx).text().contains("<<<<<<< HEAD"));
    });
    result_buffer.update(&mut cx, |buffer, cx| assert!(buffer.redo(cx).is_some()));
    item.read_with(&cx, |item, cx| {
        assert_eq!(item.unresolved(), 0);
        assert_eq!(item.buffer.read(cx).text(), expected);
    });
    item.update_in(&mut cx, |item, window, cx| {
        item.stage(window, cx);
        item._job.take().unwrap()
    })
    .await;
    item.read_with(&cx, |item, _| assert!(item.staged, "{:?}", item.message));
    assert_eq!(
        cx.pending_prompt().map(|(message, _)| message).as_deref(),
        Some("All conflicts have been resolved.")
    );
    cx.simulate_prompt_answer("Not Now");
    assert_eq!(
        git(cx.executor(), root, &["log", "-1", "--pretty=%s"], 0)
            .await
            .trim(),
        "main"
    );
    assert_eq!(
        git(cx.executor(), root, &["show", ":conflict.cpp"], 0).await,
        expected
    );
    assert_eq!(
        git(cx.executor(), root, &["show", ":unrelated.txt"], 0).await,
        "keep staged\n"
    );
}

#[gpui::test]
async fn test_merge_editor_rejects_stale_index_without_saving(cx: &mut TestAppContext) {
    let (directory, workspace, repository, mut cx) = fixture(cx).await;
    let root = directory.path();
    let item = open(&workspace, &repository, &mut cx).await;
    choose(&item, Choice::Ours, &mut cx).await;
    let original = std::fs::read_to_string(root.join("conflict.cpp")).unwrap();
    git(cx.executor(), root, &["add", "conflict.cpp"], 0).await;
    let stage = item.update_in(&mut cx, |item, window, cx| {
        item.stage(window, cx);
        item._job.take()
    });
    if let Some(stage) = stage {
        stage.await;
    }
    item.read_with(&cx, |item, cx| {
        assert!(!item.staged);
        assert_eq!(item.buffer.read(cx).text(), "int step = 20;\n");
        assert!(item.buffer.read(cx).is_dirty());
    });
    assert_eq!(
        std::fs::read_to_string(root.join("conflict.cpp")).unwrap(),
        original
    );
}

#[gpui::test]
async fn test_merge_editor_failed_stage_preserves_result(cx: &mut TestAppContext) {
    let (directory, workspace, repository, mut cx) = fixture(cx).await;
    let root = directory.path();
    let item = open(&workspace, &repository, &mut cx).await;
    choose(&item, Choice::Theirs, &mut cx).await;
    let lock = root.join(".git/index.lock");
    std::fs::write(&lock, "").unwrap();
    item.update_in(&mut cx, |item, window, cx| {
        item.stage(window, cx);
        item._job.take().unwrap()
    })
    .await;
    item.read_with(&cx, |item, cx| {
        assert!(!item.staged);
        assert!(
            item.message.as_ref().unwrap().contains("index.lock"),
            "{:?}",
            item.message
        );
        assert_eq!(item.buffer.read(cx).text(), "int step = 30;\n");
    });
    assert_eq!(
        std::fs::read_to_string(root.join("conflict.cpp")).unwrap(),
        "int step = 30;\n"
    );
    assert!(
        !git(cx.executor(), root, &["ls-files", "-u"], 0)
            .await
            .is_empty()
    );

    std::fs::remove_file(lock).unwrap();
    item.update_in(&mut cx, |item, window, cx| {
        assert!(item.available(), "{:?}", item.message);
        item.stage(window, cx);
        item._job.take().unwrap()
    })
    .await;
    item.read_with(&cx, |item, _| assert!(item.staged, "{:?}", item.message));
}

#[gpui::test]
async fn test_merge_editor_undo_manual_empty_resolution(cx: &mut TestAppContext) {
    let (_directory, workspace, repository, mut cx) = fixture(cx).await;
    let item = open(&workspace, &repository, &mut cx).await;
    let buffer = item.read_with(&cx, |item, _| item.buffer.clone());
    buffer.update(&mut cx, |buffer, cx| {
        buffer.edit([(0..buffer.len(), "")], None, cx);
    });
    choose(&item, Choice::Manual, &mut cx).await;
    item.read_with(&cx, |item, _| assert_eq!(item.unresolved(), 0));
    buffer.update(&mut cx, |buffer, cx| assert!(buffer.undo(cx).is_some()));
    item.read_with(&cx, |item, cx| {
        assert_eq!(item.unresolved(), 1);
        assert_eq!(buffer.read(cx).text(), "");
    });
}

#[gpui::test]
async fn test_merge_editor_aligns_display_rows(cx: &mut TestAppContext) {
    let (_directory, workspace, repository, mut cx) = fixture(cx).await;
    let item = open(&workspace, &repository, &mut cx).await;
    item.update_in(&mut cx, |item, _, _| item._alignment.take().unwrap())
        .await;
    cx.update(|_, cx| {
        let item = item.read(cx);
        let [ours, result, theirs] =
            [Pane::Ours, Pane::Result, Pane::Theirs].map(|pane| item.editor(pane).clone());
        let display_rows = [ours, result, theirs].map(|editor| {
            editor.update(cx, |editor, cx| {
                editor.display_snapshot(cx).max_point().row()
            })
        });
        assert_eq!(display_rows, [display_rows[1]; 3]);
    });
}
