use std::{io::ErrorKind, path::Path};

use anyhow::{Context as _, Result, ensure};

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MergeOperation {
    Merge(String),
    Rebase(Option<String>),
    CherryPick(String),
    Revert(String),
    Other,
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
    let read_head = |name: &'static str| async move {
        Ok::<_, anyhow::Error>(
            read_optional(&dot_git.join(name))
                .await?
                .map(|contents| contents.trim().to_owned()),
        )
    };
    let operation = if smol::fs::metadata(dot_git.join(REBASE_MERGE_DIR))
        .await
        .is_ok()
        || smol::fs::metadata(dot_git.join(REBASE_APPLY_DIR))
            .await
            .is_ok()
    {
        MergeOperation::Rebase(read_head("REBASE_HEAD").await?)
    } else if let Some(head) = read_head("CHERRY_PICK_HEAD").await? {
        MergeOperation::CherryPick(head)
    } else if let Some(head) = read_head("REVERT_HEAD").await? {
        MergeOperation::Revert(head)
    } else if let Some(head) = read_head("MERGE_HEAD").await? {
        MergeOperation::Merge(head)
    } else {
        MergeOperation::Other
    };
    Ok(MergeIndex { stages, operation })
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
