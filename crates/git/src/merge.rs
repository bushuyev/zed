use std::{collections::HashSet, io::ErrorKind, path::Path};

use anyhow::{Context as _, Result, ensure};
use util::command::Stdio;

use crate::{
    Oid, REBASE_APPLY_DIR, REBASE_MERGE_DIR,
    repository::{GitBinary, RepoPath},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexStage {
    pub mode: u32,
    pub oid: Oid,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeIndex {
    pub stages: [Option<IndexStage>; 3],
    pub operation: MergeOperation,
}

impl MergeIndex {
    pub fn is_unmerged(&self) -> bool {
        self.stages.iter().any(Option::is_some)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum MergeOperation {
    Merge(String),
    Rebase(Option<String>),
    CherryPick(String),
    Revert(String),
    #[default]
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperationKind {
    Merge,
    Rebase,
    CherryPick,
    Revert,
}

impl OperationKind {
    pub fn command(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Rebase => "rebase",
            Self::CherryPick => "cherry-pick",
            Self::Revert => "revert",
        }
    }

    pub fn continue_label(self) -> &'static str {
        match self {
            Self::Merge => "Continue Merge",
            Self::Rebase => "Continue Rebase",
            Self::CherryPick => "Continue Cherry-Pick",
            Self::Revert => "Continue Revert",
        }
    }
}

impl MergeOperation {
    pub fn kind(&self) -> Option<OperationKind> {
        match self {
            Self::Merge(_) => Some(OperationKind::Merge),
            Self::Rebase(_) => Some(OperationKind::Rebase),
            Self::CherryPick(_) => Some(OperationKind::CherryPick),
            Self::Revert(_) => Some(OperationKind::Revert),
            Self::Other => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OperationStatus {
    pub operation: MergeOperation,
    pub has_unmerged_entries: bool,
}

#[derive(Debug)]
pub enum Continuation {
    Completed,
    Conflicts,
    Paused(String),
    Changed,
}

pub enum ContinuationEditor {
    Command(String),
    KeepMessage,
}

#[derive(Debug)]
pub struct MergeFile {
    pub index: MergeIndex,
    pub texts: [Option<String>; 3],
    pub worktree_text: Option<String>,
}

pub(crate) async fn read_index(
    git: &GitBinary,
    dot_git: &Path,
    path: &RepoPath,
) -> Result<MergeIndex> {
    ensure!(!path.is_empty(), "select a conflicted file");
    let records = git
        .run_raw(&[
            "ls-files",
            "--unmerged",
            "-z",
            "--",
            &format!(":(literal){}", path.as_unix_str()),
        ])
        .await
        .context("reading unmerged Git index entries")?;
    let mut stages = [None, None, None];
    for record in records.split_terminator('\0') {
        let (fields, entry_path) = record
            .split_once('\t')
            .context("invalid unmerged index record")?;
        if entry_path != path.as_unix_str() {
            continue;
        }
        let mut fields = fields.split_ascii_whitespace();
        let mode = u32::from_str_radix(fields.next().context("missing file mode")?, 8)?;
        let oid = fields.next().context("missing stage object ID")?.parse()?;
        let stage = fields
            .next()
            .context("missing index stage")?
            .parse::<usize>()?;
        let slot = stage
            .checked_sub(1)
            .and_then(|stage| stages.get_mut(stage))
            .context("invalid index stage")?;
        ensure!(slot.is_none(), "duplicate index stage");
        *slot = Some(IndexStage { mode, oid });
    }
    Ok(MergeIndex {
        stages,
        operation: read_operation(dot_git).await?,
    })
}

async fn read_operation(dot_git: &Path) -> Result<MergeOperation> {
    let read_head = |name: &'static str| async move {
        Ok::<_, anyhow::Error>(
            read_optional(&dot_git.join(name))
                .await?
                .map(|contents| contents.trim().to_owned()),
        )
    };
    // The apply backend and git am share rebase-apply, but have different continuation commands.
    Ok(
        if exists(&dot_git.join(REBASE_MERGE_DIR)).await?
            || exists(&dot_git.join(REBASE_APPLY_DIR).join("rebasing")).await?
        {
            MergeOperation::Rebase(read_head("REBASE_HEAD").await?)
        } else if let Some(head) = read_head("CHERRY_PICK_HEAD").await? {
            MergeOperation::CherryPick(head)
        } else if let Some(head) = read_head("REVERT_HEAD").await? {
            MergeOperation::Revert(head)
        } else if let Some(head) = read_head("MERGE_HEAD").await? {
            MergeOperation::Merge(head)
        } else if let Some(todo) = read_head("sequencer/todo").await? {
            match todo
                .lines()
                .find(|line| !line.is_empty() && !line.starts_with('#'))
            {
                Some(line) => {
                    let mut fields = line.split_ascii_whitespace();
                    match (fields.next(), fields.next()) {
                        (Some("pick"), Some(commit)) => {
                            MergeOperation::CherryPick(commit.to_owned())
                        }
                        (Some("revert"), Some(commit)) => MergeOperation::Revert(commit.to_owned()),
                        _ => MergeOperation::Other,
                    }
                }
                None => MergeOperation::Other,
            }
        } else {
            MergeOperation::Other
        },
    )
}

async fn exists(path: &Path) -> Result<bool> {
    match smol::fs::metadata(path).await {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("checking {}", path.display())),
    }
}

pub(crate) async fn operation_status(git: &GitBinary, dot_git: &Path) -> Result<OperationStatus> {
    let operation = read_operation(dot_git).await?;
    let has_unmerged_entries = operation.kind().is_some()
        && !git
            .run_bytes(&["ls-files", "--unmerged", "-z"])
            .await?
            .is_empty();
    Ok(OperationStatus {
        operation,
        has_unmerged_entries,
    })
}

pub(crate) async fn continue_operation(
    git: &GitBinary,
    dot_git: &Path,
    expected: MergeOperation,
    editor: ContinuationEditor,
    environment: &collections::HashMap<String, String>,
) -> Result<Continuation> {
    let kind = expected.kind().context("no Git operation to continue")?;
    let before = operation_status(git, dot_git).await?;
    if before.operation != expected {
        return Ok(Continuation::Changed);
    }
    ensure!(
        !before.has_unmerged_entries,
        "Resolve and stage all unmerged files before continuing."
    );
    check_staged_paths(git, &expected).await?;
    if kind == OperationKind::Rebase {
        let unstaged = git.run_bytes(&["diff", "--name-only", "-z", "--"]).await?;
        ensure!(
            unstaged.is_empty(),
            "Git requires tracked unstaged changes to be set aside before continuing a rebase.\n{}",
            display_paths(&unstaged, |_| true)
        );
    }

    let (message_editor, sequence_editor) = match &editor {
        ContinuationEditor::Command(command) => (command.as_str(), command.as_str()),
        ContinuationEditor::KeepMessage => (":", "false"),
    };
    if read_operation(dot_git).await? != expected {
        return Ok(Continuation::Changed);
    }
    let output = git
        .build_command(&[kind.command(), "--continue"])
        .envs(environment.iter())
        .env("GIT_EDITOR", message_editor)
        .env("GIT_SEQUENCE_EDITOR", sequence_editor)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .with_context(|| format!("starting git {} --continue", kind.command()))?;
    let after = operation_status(git, dot_git).await?;
    if after.has_unmerged_entries {
        return Ok(Continuation::Conflicts);
    }
    let detail = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    ensure!(
        output.status.success(),
        "git {} --continue exited with {}\n{}",
        kind.command(),
        output.status,
        detail.trim()
    );
    if after.operation.kind().is_some() {
        Ok(Continuation::Paused(detail.trim().to_owned()))
    } else {
        Ok(Continuation::Completed)
    }
}

async fn check_staged_paths(git: &GitBinary, operation: &MergeOperation) -> Result<()> {
    let staged = git
        .run_bytes(&[
            "diff",
            "--cached",
            "--name-only",
            "--no-renames",
            "-z",
            "--",
        ])
        .await?;
    if staged.is_empty() {
        return Ok(());
    }

    let mut allowed = HashSet::new();
    let paths = |output: Vec<u8>| {
        output
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .map(<[u8]>::to_vec)
            .collect::<Vec<_>>()
    };
    let validate_commit = |commit: &str| {
        ensure!(
            !commit.is_empty() && commit.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "invalid commit in Git operation state"
        );
        Ok::<_, anyhow::Error>(())
    };
    match operation {
        MergeOperation::Merge(heads) => {
            for head in heads.lines() {
                validate_commit(head)?;
                let bases = git
                    .run(&["merge-base", "--all", "HEAD", head])
                    .await
                    .context("Finding merge bases to check for unrelated staged changes")?;
                for base in bases.lines() {
                    allowed.extend(paths(
                        git.run_bytes(&[
                            "diff",
                            "--name-only",
                            "--no-renames",
                            "-z",
                            base,
                            head,
                            "--",
                        ])
                        .await?,
                    ));
                }
            }
        }
        MergeOperation::Rebase(Some(commit))
        | MergeOperation::CherryPick(commit)
        | MergeOperation::Revert(commit) => {
            validate_commit(commit)?;
            allowed.extend(paths(
                git.run_bytes(&[
                    "diff-tree",
                    "--root",
                    "-m",
                    "--no-commit-id",
                    "--name-only",
                    "--no-renames",
                    "-r",
                    "-z",
                    commit,
                    "--",
                ])
                .await?,
            ));
        }
        _ => {}
    }
    let unrelated = display_paths(&staged, |path| !allowed.contains(path));
    ensure!(
        unrelated.is_empty(),
        "Review and unstage unrelated changes before continuing.\n{unrelated}"
    );
    Ok(())
}

fn display_paths(paths: &[u8], include: impl Fn(&[u8]) -> bool) -> String {
    paths
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty() && include(path))
        .take(5)
        .map(String::from_utf8_lossy)
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn text(bytes: Vec<u8>) -> Result<String> {
    ensure!(
        !bytes.contains(&0),
        "binary conflicts must be resolved outside the text merge editor"
    );
    String::from_utf8(bytes).context("the merge editor supports UTF-8 text conflicts")
}

pub(crate) async fn read_optional(path: &Path) -> Result<Option<String>> {
    match smol::fs::symlink_metadata(path).await {
        Ok(metadata) => ensure!(metadata.is_file(), "not a regular file: {}", path.display()),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("checking {}", path.display())),
    }
    let bytes = smol::fs::read(path)
        .await
        .with_context(|| format!("reading {}", path.display()))?;
    text(bytes).map(Some)
}
