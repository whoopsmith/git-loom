use anyhow::Result;

use crate::core::foreign;
use crate::core::msg;
use crate::core::repo;
use crate::core::weave::{self, RebaseOutcome, Weave};
use crate::git;

/// Move a woven branch and the branches stacked on it onto another woven
/// branch's tip, or onto the base without `onto`, in one rebase (Spec 005).
///
/// Refs move through the rebase's `update-ref` lines, so each branch keeps its
/// name and tracking config. Non-resumable: a conflict rolls everything back.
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

    let saved_staged = git::diff_cached(workdir)?;
    let todo = graph.to_todo();
    // Every moved commit is read back through a ref that follows it: one
    // dropped as empty would slide that ref onto the commit below.
    let hashes: Vec<String> = moved.commits.iter().map(|c| c.to_string()).collect();
    let base = graph.base_oid.to_string();
    let outcome =
        weave::run_rebase_protecting(workdir, Some(&base), &todo, git::Protected::named(&hashes))
            .inspect_err(|e| git::restore_or_park_after_abort(workdir, &saved_staged, e))?;
    match outcome {
        RebaseOutcome::Completed => git::restore_staged_after_rebase(workdir, &saved_staged),
        RebaseOutcome::Stopped | RebaseOutcome::Paused => {
            let err = git::abort_after_failure(workdir);
            git::restore_or_park_after_abort(workdir, &saved_staged, &err);
            return Err(err);
        }
    }

    let names: Vec<String> = moved.branches.iter().map(|b| format!("`{b}`")).collect();
    let place = match &onto {
        Some(target) => format!("`{target}`"),
        None => "the base".to_string(),
    };
    msg::success(&format!("Moved {} onto {}", names.join(", "), place));
    Ok(())
}

#[cfg(test)]
#[path = "restack_test.rs"]
mod tests;
