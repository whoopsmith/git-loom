use std::path::Path;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::core::foreign;
use crate::core::msg;
use crate::core::repo;
use crate::core::transaction::{self, LoomState, Resumable, Rollback};
use crate::core::weave::{self, Weave};
use crate::git;

#[derive(Serialize, Deserialize)]
struct RestackContext {
    /// The integration branch, which a finished rebase returns to.
    branch_name: String,
    /// HEAD's reflog length when the state was saved.
    head_log_len: usize,
    /// The moved branches, bottom first.
    branches: Vec<String>,
    onto: Option<String>,
}

/// Move a woven branch and the branches stacked on it onto another woven
/// branch's tip, or onto the base without `onto`, in one rebase (Spec 005).
///
/// Refs move through the rebase's `update-ref` lines, so each branch keeps its
/// name and tracking config. A conflict pauses for `loom continue` or
/// `loom abort` (Spec 014).
pub fn run(branch: String, onto: Option<String>) -> Result<()> {
    let repo = repo::open_repo()?;
    let workdir = repo::require_workdir(&repo, "restack")?;
    foreign::refuse_head(&repo)?;
    let info = repo::gather_commit_graph(&repo)?;
    let branch = repo::resolve_woven_branch(&repo, &info, &branch)?;
    // A foreign branch is never rewritten; an own one moves onto it (Spec 025).
    foreign::refuse_branch(&repo, &branch)?;
    let onto = onto
        .map(|t| repo::resolve_woven_branch(&repo, &info, &t))
        .transpose()?;

    let mut graph = Weave::from_repo_with_info(&repo, &info)?;
    let moved = graph.move_branch(&branch, onto.as_deref())?;

    let todo = graph.to_todo();
    let state = LoomState {
        command: Resumable::Restack,
        rollback: Rollback {
            saved_staged_patch: git::diff_cached(workdir)?,
            ..Default::default()
        },
        context: serde_json::to_value(RestackContext {
            branch_name: info.branch_name.clone(),
            head_log_len: repo.reflog("HEAD")?.len(),
            branches: moved.branches.clone(),
            onto: onto.clone(),
        })?,
        // Every moved commit is read back through a ref that follows it: one
        // dropped as empty would slide that ref onto the commit below.
        protect: moved.commits.iter().map(|c| c.to_string()).collect(),
        targets: Vec::new(),
        skipped_fixups: Vec::new(),
    };
    let git_dir = repo.path();
    transaction::save(git_dir, &state)?;

    let base = graph.base_oid.to_string();
    let outcome = weave::run_rebase_protecting(workdir, Some(&base), &todo, state.protected())
        .map_err(|e| transaction::roll_back_failed_rebase(workdir, git_dir, &state, e))?;
    transaction::finish_resumable(
        workdir,
        git_dir,
        Resumable::Restack,
        outcome,
        &state.rollback.saved_staged_patch,
        || {
            report_moved(&moved.branches, onto.as_deref());
            Ok(())
        },
    )
}

/// Resume a `restack` operation after a conflict has been resolved.
pub fn after_continue(
    workdir: &Path,
    rollback: &Rollback,
    context: &serde_json::Value,
) -> Result<()> {
    let ctx: RestackContext = transaction::resume_context(context, Resumable::Restack)?;
    if crate::update::landed(workdir, &ctx.branch_name, Some(ctx.head_log_len))? == Some(false) {
        bail!("The restack has not landed\nRun `loom abort`, then `loom restack` again");
    }
    git::restore_staged_after_rebase(workdir, &rollback.saved_staged_patch);
    report_moved(&ctx.branches, ctx.onto.as_deref());
    Ok(())
}

fn report_moved(branches: &[String], onto: Option<&str>) {
    let names: Vec<String> = branches.iter().map(|b| format!("`{b}`")).collect();
    let place = match onto {
        Some(target) => format!("`{target}`"),
        None => "the base".to_string(),
    };
    msg::success(&format!("Moved {} onto {}", names.join(", "), place));
}

#[cfg(test)]
#[path = "restack_test.rs"]
mod tests;
