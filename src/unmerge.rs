use std::path::Path;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::core::foreign;
use crate::core::msg;
use crate::core::repo;
use crate::core::transaction::{self, LoomState, Resumable, Rollback};
use crate::core::ui;
use crate::core::weave::{self, Weave};
use crate::git;

#[derive(Serialize, Deserialize)]
struct UnmergeContext {
    /// The integration branch, which a finished rebase returns to.
    branch_name: String,
    /// HEAD's reflog length when the state was saved.
    head_log_len: usize,
    /// The branches that leave the integration branch.
    leaving: Vec<String>,
    /// Own branches moved off a foreign branch onto the base.
    moving: Vec<String>,
}

/// Remove a branch from the integration branch without deleting it.
///
/// The branch's commits are removed from the integration topology,
/// but the branch ref is preserved. Under the TUI, a branch passed in (taken
/// off the tree) or one picked here that takes others at its commit with it
/// is confirmed once every check passed (Spec 020). Own branches it moves off
/// a foreign branch are confirmed everywhere unless `skip_confirm` (Spec 025).
pub fn run(branch: Option<String>, skip_confirm: bool) -> Result<()> {
    let passed_in = branch.is_some();
    let repo = repo::open_repo()?;
    let workdir = repo::require_workdir(&repo, "unmerge")?;
    let info = repo::gather_commit_graph(&repo)?;
    let mut graph = Weave::from_repo_with_info(&repo, &info)?;

    let branch_name = match branch {
        Some(name) => repo::resolve_woven_branch(&repo, &info, &name)?,
        None => pick_woven_branch(&info, &graph)?,
    };

    // Verify the branch is woven (not on first-parent line)
    let branch_info = info
        .branches
        .iter()
        .find(|b| b.name == branch_name)
        .expect("branch guaranteed to exist after resolve_woven_branch");

    let head_oid = repo::head_oid(&repo)?;
    let merge_base_oid = info.upstream.merge_base_oid;

    let is_woven = branch_info.tip_oid != head_oid
        && !repo::is_on_first_parent_line(&repo, head_oid, merge_base_oid, branch_info.tip_oid)?;

    if !is_woven {
        bail!(
            "Branch '{}' is not woven into the integration branch",
            branch_name
        );
    }

    // A stacked branch has no section of its own: its commits are the outer
    // branch's too, and leave only once nothing stacked on them stays.
    if is_stacked(&graph, &branch_name) {
        match graph.inner_branch_keeper(&branch_name) {
            Some(outer) => bail!(
                "Branch `{}` is stacked under `{}`, which holds its commits too\n\
                 Unmerge `{}` first, then `{}`",
                branch_name,
                outer,
                outer,
                branch_name
            ),
            None => bail!(
                "Branch `{}` is stacked under commits that hold its own too",
                branch_name
            ),
        }
    }
    // Every merge of a foreign branch leaves with it, and the own stacks on
    // it move down to the base (Spec 025).
    let pinned = graph.pinned_sections_of(&branch_name);
    // A foreign branch above merges these commits too, so they cannot leave.
    let above = graph.foreign_stacked_on(&pinned);
    if !above.is_empty() {
        let (branches, is) = if above.len() > 1 {
            ("branches", "are")
        } else {
            ("branch", "is")
        };
        let above = name_list(&above);
        bail!(
            "Cannot unmerge `{branch_name}`: foreign {branches} {above} {is} stacked on it\n\
             Unmerge {above} first"
        );
    }
    let moving = graph.own_stacked_on(&pinned);
    let mut leaving = vec![branch_name.clone()];
    for label in std::iter::once(&branch_name).chain(&pinned) {
        for name in graph.section_branch_names(label) {
            if !leaving.contains(name) {
                leaving.push(name.clone());
            }
        }
    }
    let names = name_list(&leaving);
    let pins: Vec<(String, git2::Oid)> = graph
        .branch_sections
        .iter()
        .filter(|s| pinned.contains(&s.label))
        .filter_map(|s| {
            let tip = s.pinned_tip?;
            let owner = graph.foreign.pin_at(tip).map(|p| p.owner.clone())?;
            Some((owner, tip))
        })
        .collect();
    if !graph.drop_branch(&branch_name) {
        bail!(
            "Cannot unmerge: branch '{}' not found in weave graph",
            branch_name
        );
    }
    for label in &pinned {
        if graph.has_branch_section(label) {
            let dropped = graph.drop_branch(label);
            debug_assert!(dropped, "a section found by label drops");
        }
    }

    let todo = graph.to_todo();
    // The refs stay where they are, but a pin one moved off holds more.
    let rewritten = weave::rewritten_branches(workdir, &todo);
    let mut kept = Vec::new();
    for branch in repo.branches(Some(git2::BranchType::Local))? {
        let (branch, _) = branch?;
        if let (Some(name), Some(tip)) = (branch.name()?, branch.get().target())
            && !rewritten.iter().any(|r| r == name)
        {
            kept.push(tip);
        }
    }
    foreign::refuse_unpublished_pins(&repo, &pins, &kept)?;

    let mut detail = if leaving.len() > 1 {
        "They are at the same commit, so they leave together\n\
         Their commits leave the integration branch; the branches keep them, so merging them again brings them back"
            .to_string()
    } else {
        "Its commits leave the integration branch; the branch keeps them, so merging it again brings them back"
            .to_string()
    };
    let moved = name_list(&moving);
    if !moving.is_empty() {
        let (is, moves) = if moving.len() > 1 {
            ("are", "move")
        } else {
            ("is", "moves")
        };
        detail.push_str(&format!(
            "\n{moved} {is} stacked on these commits and {moves} onto the base"
        ));
    }
    let confirm =
        !skip_confirm && (!moving.is_empty() || (ui::active() && (passed_in || leaving.len() > 1)));
    if confirm
        && !msg::confirm(
            &format!("Unmerge {}?\n{}", names, detail),
            "re-run with: loom unmerge <branch> -y",
        )?
    {
        return Err(msg::cancelled());
    }

    let state = LoomState {
        command: Resumable::Unmerge,
        rollback: Rollback {
            saved_staged_patch: git::diff_cached(workdir)?,
            ..Default::default()
        },
        context: serde_json::to_value(UnmergeContext {
            branch_name: info.branch_name.clone(),
            head_log_len: repo.reflog("HEAD")?.len(),
            leaving,
            moving,
        })?,
        protect: Vec::new(),
        targets: Vec::new(),
        skipped_fixups: Vec::new(),
    };
    let git_dir = repo.path();
    transaction::save(git_dir, &state)?;

    let outcome = weave::run_rebase(workdir, Some(&graph.base_oid.to_string()), &todo)
        .map_err(|e| transaction::roll_back_failed_rebase(workdir, git_dir, &state, e))?;
    transaction::finish_resumable(
        workdir,
        git_dir,
        Resumable::Unmerge,
        outcome,
        &state.rollback.saved_staged_patch,
        || finish(workdir, &state.context),
    )
}

/// Resume an `unmerge` operation after a conflict has been resolved.
pub fn after_continue(
    workdir: &Path,
    rollback: &Rollback,
    context: &serde_json::Value,
) -> Result<()> {
    let ctx: UnmergeContext = transaction::resume_context(context, Resumable::Unmerge)?;
    // Before anything changes: clearing the marks of branches still woven
    // would let loom rewrite them.
    if crate::update::landed(workdir, &ctx.branch_name, Some(ctx.head_log_len))? == Some(false) {
        bail!("The unmerge has not landed\nRun `loom abort`, then `loom unmerge` again");
    }
    git::restore_staged_after_rebase(workdir, &rollback.saved_staged_patch);
    finish(workdir, context)
}

/// Clear the foreign marks of the branches that left, and report.
fn finish(workdir: &Path, context: &serde_json::Value) -> Result<()> {
    let ctx: UnmergeContext = transaction::resume_context(context, Resumable::Unmerge)?;
    let repo = git2::Repository::open(workdir)?;
    // Do NOT delete the branch ref — that's the key difference from `drop`
    for name in ctx.leaving.iter().filter(|n| foreign::is_foreign(&repo, n)) {
        foreign::release(workdir, name);
    }
    if !ctx.moving.is_empty() {
        msg::success(&format!("Moved {} onto the base", name_list(&ctx.moving)));
    }
    msg::success(&format!(
        "Unmerged {} from integration branch",
        name_list(&ctx.leaving)
    ));
    Ok(())
}

/// Backquoted names joined with commas and a final `and`.
fn name_list(names: &[String]) -> String {
    let quoted: Vec<String> = names.iter().map(|n| format!("`{n}`")).collect();
    match quoted.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} and {}", rest.join(", "), last),
        None => String::new(),
    }
}

fn is_stacked(graph: &Weave, branch_name: &str) -> bool {
    !graph.has_branch_section(branch_name) && graph.is_inner_branch(branch_name)
}

/// Interactive picker: list woven branches, but the stacked ones `run` refuses.
fn pick_woven_branch(info: &repo::RepoInfo, graph: &Weave) -> Result<String> {
    let items: Vec<String> = info
        .branches
        .iter()
        .filter(|b| !is_stacked(graph, &b.name))
        .map(|b| b.name.clone())
        .collect();
    if items.is_empty() {
        bail!("No woven branches to unmerge");
    }
    msg::select(
        "Select branch to unmerge",
        items,
        "re-run with: loom unmerge <branch>",
    )
}

#[cfg(test)]
#[path = "unmerge_test.rs"]
mod tests;
