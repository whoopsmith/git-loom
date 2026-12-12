use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Result, bail};
use git2::{Oid, Repository};

use crate::core::foreign::boundary::{Boundary, ForeignRefs, Integration, Pin};
use crate::core::foreign::{self, boundary};
use crate::core::msg;
use crate::core::process;
use crate::core::repo;
use crate::git;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Pick,
    Edit,
    Fixup,
}

impl Command {
    fn as_str(&self) -> &str {
        match self {
            Command::Pick => "pick",
            Command::Edit => "edit",
            Command::Fixup => "fixup",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CommitEntry {
    pub oid: Oid,
    pub message: String,
    pub command: Command,
    /// Non-woven branch names at this commit, serialized as `update-ref` lines.
    pub update_refs: Vec<String>,
}

/// The todo's label for the rebase base. Section labels are branch names,
/// so this one is a name no branch takes, in any case.
const ONTO_LABEL: &str = "__loom_onto__";

#[derive(Debug, Clone)]
pub struct BranchSection {
    /// `ONTO_LABEL`, or the label of the section this one is stacked on.
    pub reset_target: String,
    /// Oldest first.
    pub commits: Vec<CommitEntry>,
    /// Canonical label, used in `label` and `merge` directives.
    pub label: String,
    /// All branch refs at this section's tip (co-located branches).
    pub branch_names: Vec<String>,
    /// A foreign branch's tip (Spec 025): merged as is, never replayed, so
    /// `commits` is only what it holds above the base.
    pub pinned_tip: Option<Oid>,
    /// Own refs a pinned section's todo moves to its tip, which may have no
    /// commit of `commits` to carry them (Spec 025).
    pub parked: Vec<String>,
}

/// An entry on the integration (first-parent) line.
#[derive(Debug, Clone)]
pub enum IntegrationEntry {
    Pick(CommitEntry),
    /// A merge point (weave) referencing a branch section.
    Merge {
        /// The original merge commit OID (None for newly created merges).
        original_oid: Option<Oid>,
        /// The label of the branch section being merged.
        label: String,
    },
}

/// The weave: a structured representation of the integration branch topology.
#[derive(Debug, Clone)]
pub struct Weave {
    /// The merge-base: the todo's `ONTO_LABEL` target.
    pub base_oid: Oid,
    /// Woven branch sections in dependency order.
    pub branch_sections: Vec<BranchSection>,
    pub integration_line: Vec<IntegrationEntry>,
    /// Branches parked at the base: `update-ref` lines right after
    /// the reset to the base, for branches left without a commit (see `EmptiedRefs`).
    pub base_refs: Vec<String>,
    /// The foreign partition it was built from (Spec 025); empty for a weave
    /// built by hand.
    pub foreign: Boundary,
}

/// What [`Weave::move_branch`] moved: the branches, bottom first, and the
/// commits, oldest first.
#[derive(Debug)]
pub struct MovedStack {
    pub branches: Vec<String>,
    pub commits: Vec<Oid>,
}

/// Side of the anchor commit a relative move lands on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Position {
    Above,
    Below,
}

impl Position {
    pub fn as_str(&self) -> &'static str {
        match self {
            Position::Above => "above",
            Position::Below => "below",
        }
    }
}

/// Where a commit sits in the graph: section index and position within it, or
/// an index into the integration line.
enum Slot {
    Section(usize, usize),
    Integration(usize),
}

/// What becomes of a branch ref left without a commit when its last commit
/// is removed from the graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmptiedRefs {
    /// `update-ref` it right after the reset it built on, so the branch
    /// survives as an empty branch at its base.
    Park,
    /// Leave it out of the todo, so the rebase does not touch it.
    Detach,
}

impl Weave {
    /// Commits are named in full: a fixed-length prefix can be ambiguous in a
    /// large repository, and git rejects an ambiguous todo line.
    pub fn to_todo(&self) -> String {
        let labels = self.todo_labels();
        let mut out = String::new();

        out.push_str(&format!("label {ONTO_LABEL}\n"));

        for section in &self.branch_sections {
            if let Some(tip) = section.pinned_tip {
                // Nothing replays, but refs parked on its tip go there.
                if !section.parked.is_empty() {
                    out.push_str(&format!("\nreset {}\n", tip));
                    flush_refs(&mut out, &section.parked);
                }
                continue;
            }
            out.push('\n');
            out.push_str(&format!(
                "reset {}\n",
                self.reset_source(&section.reset_target, &labels)
            ));
            let remaining = emit_commits_with_refs(&mut out, &section.commits);
            flush_refs(&mut out, &remaining);
            out.push_str(&format!("label {}\n", labels[section.label.as_str()]));
            for branch_name in &section.branch_names {
                out.push_str(&format!("update-ref refs/heads/{}\n", branch_name));
            }
        }

        out.push('\n');
        out.push_str(&format!("reset {ONTO_LABEL}\n"));
        flush_refs(&mut out, &self.base_refs);
        let mut pending_refs: Vec<String> = Vec::new();
        for entry in &self.integration_line {
            match entry {
                IntegrationEntry::Pick(commit) => {
                    if commit.command != Command::Fixup && !pending_refs.is_empty() {
                        flush_refs(&mut out, &pending_refs);
                        pending_refs.clear();
                    }
                    out.push_str(&format!(
                        "{} {} # {}\n",
                        commit.command.as_str(),
                        commit.oid,
                        commit.message
                    ));
                    pending_refs.extend(commit.update_refs.iter().cloned());
                }
                IntegrationEntry::Merge {
                    original_oid,
                    label,
                } => {
                    flush_refs(&mut out, &pending_refs);
                    pending_refs.clear();
                    let source = self.reset_source(label, &labels);
                    let name = display_label(label);
                    if let Some(oid) = original_oid {
                        out.push_str(&format!(
                            "merge -C {} {} # Merge branch '{}'\n",
                            oid, source, name
                        ));
                    } else {
                        out.push_str(&format!("merge {} # Merge branch '{}'\n", source, name));
                    }
                }
            }
        }
        flush_refs(&mut out, &pending_refs);

        out
    }

    /// Build the weave from the current repository state. Prefer
    /// `from_repo_with_info` when `RepoInfo` is already available.
    pub fn from_repo(repo: &Repository) -> Result<Self> {
        let info = repo::gather_commit_graph(repo)?;
        Self::from_repo_with_info(repo, &info)
    }

    /// Build the weave by walking the first-parent line from HEAD to the
    /// merge-base, collecting branch sections and integration-line entries.
    pub fn from_repo_with_info(repo: &Repository, info: &repo::RepoInfo) -> Result<Self> {
        let integration = Integration::of_info(repo, info)?;
        let foreign = Boundary::compute(repo, integration, ForeignRefs::read(repo)?)?;
        Self::from_boundary(repo, info, foreign)
    }

    /// Build the weave of `foreign`'s integration branch: one pinned section
    /// per pin, and own sections cut at their floor (Spec 025). Branch names
    /// come from `info`.
    pub fn from_boundary(
        repo: &Repository,
        info: &repo::RepoInfo,
        foreign: Boundary,
    ) -> Result<Self> {
        let head_oid = foreign.integration.tip;
        let merge_base_oid = foreign.integration.base;
        let upstream_oid = foreign.integration.upstream;

        let first_parent_entries = walk_first_parent_line(repo, head_oid, merge_base_oid)?;

        let branch_tips: std::collections::HashMap<Oid, Vec<String>> = {
            let mut map: std::collections::HashMap<Oid, Vec<String>> =
                std::collections::HashMap::new();
            for branch in &info.branches {
                map.entry(branch.tip_oid)
                    .or_default()
                    .push(branch.name.clone());
            }
            map
        };

        let mut branch_sections = Vec::new();
        let mut integration_line = Vec::new();

        let mut assigned_branches: std::collections::HashSet<String> =
            std::collections::HashSet::new();

        // A pin's section, added the first time a merge or an own section
        // stacked on it reaches it; its label.
        let pinned_section = |sections: &mut Vec<BranchSection>,
                              assigned: &mut HashSet<String>,
                              pin: &Pin|
         -> Result<String> {
            if let Some(s) = sections.iter().find(|s| s.pinned_tip == Some(pin.tip)) {
                return Ok(s.label.clone());
            }
            let label = if pin.refresh {
                pin.owner.clone()
            } else {
                section_label(pin.tip)
            };
            let names: Vec<String> = pin
                .foreign_at_tip
                .iter()
                .chain(&pin.own_at_tip)
                .filter(|n| !assigned.contains(*n))
                .cloned()
                .collect();
            assigned.extend(names.iter().cloned());
            sections.push(BranchSection {
                reset_target: ONTO_LABEL.to_string(),
                commits: boundary::pinned_section_commits(
                    repo,
                    pin.tip,
                    &[merge_base_oid, upstream_oid],
                )?,
                label: label.clone(),
                branch_names: names,
                pinned_tip: Some(pin.tip),
                parked: Vec::new(),
            });
            Ok(label)
        };

        for entry in &first_parent_entries {
            if entry.is_merge {
                if let Some(merge_parent_oid) = entry.merge_parent {
                    if let Some(pin) = foreign.pin_at(merge_parent_oid) {
                        let label =
                            pinned_section(&mut branch_sections, &mut assigned_branches, pin)?;
                        integration_line.push(IntegrationEntry::Merge {
                            original_oid: Some(entry.oid),
                            label,
                        });
                        continue;
                    }
                    let floor = foreign.section_floor(merge_parent_oid);
                    let reset_target = match floor {
                        Some(pin) => {
                            pinned_section(&mut branch_sections, &mut assigned_branches, pin)?
                        }
                        None => ONTO_LABEL.to_string(),
                    };
                    let stop = floor.map_or(merge_base_oid, |pin| pin.tip);

                    let branch_names_at_tip = branch_tips
                        .get(&merge_parent_oid)
                        .cloned()
                        .unwrap_or_default();
                    let branch_commits = walk_branch_commits(repo, merge_parent_oid, stop)?;

                    if !branch_commits.is_empty() || !branch_names_at_tip.is_empty() {
                        let label = if !branch_names_at_tip.is_empty() {
                            branch_names_at_tip[0].clone()
                        } else {
                            // No branch ref at the merge parent — use a generated label
                            section_label(merge_parent_oid)
                        };

                        let todo_commits: Vec<CommitEntry> = branch_commits
                            .into_iter()
                            .rev()
                            .map(|c| {
                                let mut update_refs = Vec::new();
                                if let Some(names) = branch_tips.get(&c.oid) {
                                    for name in names {
                                        if !branch_names_at_tip.contains(name)
                                            && !assigned_branches.contains(name)
                                        {
                                            update_refs.push(name.clone());
                                        }
                                    }
                                }
                                CommitEntry {
                                    oid: c.oid,
                                    message: c.message,
                                    command: Command::Pick,
                                    update_refs,
                                }
                            })
                            .collect();

                        let section = BranchSection {
                            reset_target,
                            commits: todo_commits,
                            label: label.clone(),
                            branch_names: branch_names_at_tip.clone(),
                            pinned_tip: None,
                            parked: Vec::new(),
                        };

                        for name in &branch_names_at_tip {
                            assigned_branches.insert(name.clone());
                        }

                        branch_sections.push(section);

                        integration_line.push(IntegrationEntry::Merge {
                            original_oid: Some(entry.oid),
                            label,
                        });
                    }
                }
            } else {
                let mut update_refs = Vec::new();
                if let Some(names) = branch_tips.get(&entry.oid) {
                    for name in names {
                        if !assigned_branches.contains(name) {
                            update_refs.push(name.clone());
                            assigned_branches.insert(name.clone());
                        }
                    }
                }

                integration_line.push(IntegrationEntry::Pick(CommitEntry {
                    oid: entry.oid,
                    message: entry.message.clone(),
                    command: Command::Pick,
                    update_refs,
                }));
            }
        }

        Ok(Weave {
            base_oid: merge_base_oid,
            branch_sections,
            integration_line,
            base_refs: Vec::new(),
            foreign,
        })
    }

    // ── Mutation methods ─────────────────────────────────────────────────

    /// Remove branch-section commits already in the new upstream (merged or
    /// cherry-picked); empty sections and their merges go too.
    ///
    /// Returns branches that lost all their commits: they vanish from the todo,
    /// so the rebase leaves their refs untouched.
    pub fn filter_upstream_commits(
        &mut self,
        repo: &Repository,
        workdir: &Path,
        new_upstream_oid: Oid,
    ) -> Result<Vec<String>> {
        // A pinned section goes whole once it has landed, never commit by
        // commit: it is merged at that tip (Spec 025).
        let mut emptied = Vec::new();
        let mut landed = Vec::new();
        for section in &self.branch_sections {
            if let Some(tip) = section.pinned_tip
                && foreign::landed(repo, workdir, new_upstream_oid, tip)?
            {
                landed.push(section.label.clone());
            }
        }
        for label in landed {
            emptied.extend(self.section_branch_names(&label).to_vec());
            let dropped = self.drop_branch(&label);
            debug_assert!(dropped, "a landed section has its label");
        }

        // Strategy 1: exact ancestor check (fast, no processes)
        let mut candidates: Vec<Oid> = Vec::new();
        let mut to_drop = Vec::new();
        for section in self
            .branch_sections
            .iter()
            .filter(|s| s.pinned_tip.is_none())
        {
            for commit in &section.commits {
                if repo::contains(repo, new_upstream_oid, commit.oid)? {
                    to_drop.push(commit.oid);
                } else {
                    candidates.push(commit.oid);
                }
            }
        }

        // Strategy 2: git cherry for the rest — O(feature commits), not O(upstream).
        // A section replaced by its remote version (Spec 010) holds commits
        // outside HEAD's history, so its tip gets a run of its own.
        if !candidates.is_empty() {
            let candidate_set: HashSet<Oid> = candidates.into_iter().collect();
            let head_oid = repo::head_oid(repo)?;
            let mut heads = vec![head_oid];
            for section in self
                .branch_sections
                .iter()
                .filter(|s| s.pinned_tip.is_none())
            {
                if let Some(tip) = section.commits.last()
                    && !repo::contains(repo, head_oid, tip.oid)?
                {
                    heads.push(tip.oid);
                }
            }
            let mut failed = false;
            for head in heads {
                match cherry_pick_equivalents(workdir, &new_upstream_oid, &head, &self.base_oid) {
                    Some(equivalent) => {
                        to_drop.extend(equivalent.intersection(&candidate_set).copied());
                    }
                    None => failed = true,
                }
            }
            if failed {
                msg::warn(
                    "Could not run git cherry — \
                     cherry-picked commits may not be detected",
                );
            }
        }

        // A commit both HEAD and a replaced section hold is reported twice.
        let mut seen = HashSet::new();
        to_drop.retain(|oid| seen.insert(*oid));
        for oid in to_drop {
            emptied.extend(
                self.drop_commit(oid, EmptiedRefs::Detach)
                    .expect("the oid comes from the sections themselves"),
            );
        }
        Ok(emptied)
    }

    /// Remove a commit from the graph, dropping its section and merge entry if
    /// it was the section's last commit.
    ///
    /// Returns the branches left without a commit, handled per `emptied`, or
    /// `None` if the commit is not in the graph.
    #[must_use]
    pub fn drop_commit(&mut self, oid: Oid, emptied: EmptiedRefs) -> Option<Vec<String>> {
        let (_, mut names, section) = self.remove_commit(oid, emptied)?;

        // A section left empty goes, with its merge
        if let Some(i) = section
            && self.branch_sections[i].commits.is_empty()
        {
            names.extend(self.remove_empty_section(i, emptied));
        }
        Some(names)
    }

    /// Remove a section left without commits, along with its merge entry;
    /// sections stacked on it move down to what it was built on. Returns its
    /// branch names, handled per `emptied`.
    fn remove_empty_section(&mut self, idx: usize, emptied: EmptiedRefs) -> Vec<String> {
        let section = self.branch_sections.remove(idx);
        self.release_merge(&section.label, &section.reset_target);
        if emptied == EmptiedRefs::Park {
            self.park_refs(&section.reset_target, section.branch_names.clone());
        }
        section.branch_names
    }

    /// Take a commit out of the graph, leaving its section in place even when
    /// empty. An inner branch ending at the commit ends at the one before it;
    /// if none is left it is handled per `emptied` — moving it onto the next
    /// commit would give the branch a commit it never contained.
    ///
    /// Returns the commit (`update_refs` cleared), the emptied branches, and
    /// the index of the section it came from.
    fn remove_commit(
        &mut self,
        oid: Oid,
        emptied: EmptiedRefs,
    ) -> Option<(CommitEntry, Vec<String>, Option<usize>)> {
        for i in 0..self.branch_sections.len() {
            if self.branch_sections[i].pinned_tip.is_some() {
                continue;
            }
            if let Some(pos) = self.branch_sections[i]
                .commits
                .iter()
                .position(|c| c.oid == oid)
            {
                let mut removed = self.branch_sections[i].commits.remove(pos);
                let refs = std::mem::take(&mut removed.update_refs);
                if pos > 0 {
                    self.branch_sections[i].commits[pos - 1]
                        .update_refs
                        .extend(refs);
                    return Some((removed, Vec::new(), Some(i)));
                }
                if emptied == EmptiedRefs::Park {
                    let target = self.branch_sections[i].reset_target.clone();
                    self.park_refs(&target, refs.clone());
                }
                return Some((removed, refs, Some(i)));
            }
        }

        let pos = self
            .integration_line
            .iter()
            .position(|e| matches!(e, IntegrationEntry::Pick(c) if c.oid == oid))?;
        let IntegrationEntry::Pick(mut removed) = self.integration_line.remove(pos) else {
            unreachable!("position matched a Pick");
        };
        let refs = std::mem::take(&mut removed.update_refs);
        if refs.is_empty() {
            return Some((removed, Vec::new(), None));
        }
        // Move the refs back to the nearest earlier Pick
        let target =
            (0..pos).rfind(|&j| matches!(self.integration_line[j], IntegrationEntry::Pick(_)));
        if let Some(j) = target
            && let IntegrationEntry::Pick(ref mut c) = self.integration_line[j]
        {
            c.update_refs.extend(refs);
            return Some((removed, Vec::new(), None));
        }
        if emptied == EmptiedRefs::Park {
            self.base_refs.extend(refs.clone());
        }
        Some((removed, refs, None))
    }

    /// Park branch refs at what `reset_target` resolves to: the base for
    /// `ONTO_LABEL`, otherwise the tip of the section carrying that label (an empty
    /// section defers to its own reset target).
    fn park_refs(&mut self, reset_target: &str, names: Vec<String>) {
        let mut target = reset_target.to_string();
        let mut seen = HashSet::new();
        loop {
            // The base, an unknown label, or a cycle: park at the base.
            if target == ONTO_LABEL || !seen.insert(target.clone()) {
                self.base_refs.extend(names);
                return;
            }
            let Some(section) = self.branch_sections.iter_mut().find(|s| s.label == target) else {
                self.base_refs.extend(names);
                return;
            };
            if section.pinned_tip.is_some() {
                section.parked.extend(names);
                return;
            }
            if let Some(last) = section.commits.last_mut() {
                last.update_refs.extend(names);
                return;
            }
            target = section.reset_target.clone();
        }
    }

    /// Whether `branch_name` matches a section's branch names or label.
    pub fn has_branch_section(&self, branch_name: &str) -> bool {
        self.section_index(branch_name).is_some()
    }

    /// Every branch at the tip of `branch_name`'s section: the refs
    /// [`Self::drop_branch`] takes out with it.
    pub fn section_branch_names(&self, branch_name: &str) -> &[String] {
        self.section_index(branch_name)
            .map_or(&[], |i| &self.branch_sections[i].branch_names)
    }

    /// The other refs `branch_name`'s section carries: co-located names and
    /// inner (stacked) refs. `None` when it has no section.
    pub fn other_refs_in_section(&self, branch_name: &str) -> Option<Vec<String>> {
        let section = &self.branch_sections[self.section_index(branch_name)?];
        Some(
            section
                .branch_names
                .iter()
                .filter(|n| *n != branch_name)
                .chain(section.commits.iter().flat_map(|c| c.update_refs.iter()))
                .cloned()
                .collect(),
        )
    }

    /// Replace `branch_name`'s section commits with `commits`, its remote
    /// version (Spec 010); the rebase replays them like any other section.
    /// `false` when the section carries another ref — co-located or inner —
    /// that the new commits could not place, or there is no section.
    #[must_use]
    pub fn replace_branch_commits(&mut self, branch_name: &str, commits: Vec<CommitEntry>) -> bool {
        if self
            .other_refs_in_section(branch_name)
            .is_none_or(|others| !others.is_empty())
        {
            return false;
        }
        let idx = self.section_index(branch_name).expect("checked above");
        if self.branch_sections[idx].pinned_tip.is_some() {
            return false;
        }
        self.branch_sections[idx].commits = commits;
        true
    }

    /// Whether `branch_name` is an inner (stacked) ref, i.e. a branch whose tip
    /// is a commit inside another branch's section, a pinned one included.
    pub fn is_inner_branch(&self, branch_name: &str) -> bool {
        self.inner_ref_position(branch_name).is_some() || self.pinned_inner(branch_name).is_some()
    }

    /// Branch keeping an inner (stacked) branch's commits. `None` when no ref
    /// sits at its section's tip: the section label is generated there, so it
    /// must never be shown as a branch name.
    pub fn inner_branch_keeper(&self, branch_name: &str) -> Option<&str> {
        if let Some((s, _)) = self.inner_ref_position(branch_name) {
            return self.branch_sections[s]
                .branch_names
                .first()
                .map(String::as_str);
        }
        let (pin, s) = self.pinned_inner(branch_name)?;
        if pin.refresh {
            return Some(&self.branch_sections[s].label);
        }
        self.branch_sections[s]
            .branch_names
            .first()
            .map(String::as_str)
    }

    /// A foreign ref inside a woven pin, which no `update-ref` names, with the
    /// index of that pin's section (Spec 025).
    fn pinned_inner(&self, branch_name: &str) -> Option<(&Pin, usize)> {
        let (pin, role) = self.foreign.pin_of_ref(branch_name)?;
        if role != boundary::RefRole::Inner {
            return None;
        }
        let s = self
            .branch_sections
            .iter()
            .position(|s| s.pinned_tip == Some(pin.tip))?;
        Some((pin, s))
    }

    /// Section and commit indices of the commit carrying `branch_name` as an
    /// inner (stacked) ref.
    fn inner_ref_position(&self, branch_name: &str) -> Option<(usize, usize)> {
        self.branch_sections
            .iter()
            .enumerate()
            .find_map(|(s, section)| {
                section
                    .commits
                    .iter()
                    .position(|c| c.update_refs.iter().any(|r| r == branch_name))
                    .map(|pos| (s, pos))
            })
    }

    /// Index of the section `branch_name` labels or belongs to.
    fn section_index(&self, branch_name: &str) -> Option<usize> {
        self.branch_sections
            .iter()
            .position(|s| s.branch_names.iter().any(|n| n == branch_name) || s.label == branch_name)
    }

    /// Position of the last commit carrying a branch ref. Everything at or
    /// below it stays when the section is dropped. None in a pinned section,
    /// whose only such refs are own ones parked at its tip (Spec 025).
    fn inner_branch_boundary(&self, idx: usize) -> Option<usize> {
        if self.branch_sections[idx].pinned_tip.is_some() {
            return None;
        }
        self.branch_sections[idx]
            .commits
            .iter()
            .rposition(|c| !c.update_refs.is_empty())
    }

    /// How many commits [`Self::drop_branch`] would remove from history: the
    /// section, minus the part an inner branch keeps, and minus commits the
    /// integration line picks too — a branch based on an integration commit
    /// carries it in its section, but it survives the drop. None if no section
    /// matches.
    pub fn branch_drop_size(&self, branch_name: &str) -> Option<usize> {
        let idx = self.section_index(branch_name)?;
        let kept = self
            .inner_branch_boundary(idx)
            .map_or(0, |boundary| boundary + 1);
        let on_integration_line: HashSet<Oid> = self
            .integration_line
            .iter()
            .filter_map(|e| match e {
                IntegrationEntry::Pick(c) => Some(c.oid),
                IntegrationEntry::Merge { .. } => None,
            })
            .collect();
        Some(
            self.branch_sections[idx].commits[kept..]
                .iter()
                .filter(|c| !on_integration_line.contains(&c.oid))
                .count(),
        )
    }

    /// Remove an entire branch section and its merge entry. False if no section
    /// matches.
    #[must_use]
    pub fn drop_branch(&mut self, branch_name: &str) -> bool {
        let Some(idx) = self.section_index(branch_name) else {
            return false;
        };

        let old_label = self.branch_sections[idx].label.clone();

        let inner_branch_boundary = self.inner_branch_boundary(idx);

        if let Some(boundary) = inner_branch_boundary {
            // Commits after the inner boundary belong to the dropped branch.
            let inner_ref = self.branch_sections[idx].commits[boundary]
                .update_refs
                .first()
                .cloned()
                .unwrap();
            self.branch_sections[idx].commits.truncate(boundary + 1);
            self.branch_sections[idx].label = inner_ref.clone();
            self.branch_sections[idx].branch_names = vec![inner_ref.clone()];
            // Remove only the chosen inner branch from update_refs; preserve
            // any other co-located refs at this commit.
            let inner = inner_ref.clone();
            self.branch_sections[idx].commits[boundary]
                .update_refs
                .retain(|r| *r != inner);

            for entry in &mut self.integration_line {
                if let IntegrationEntry::Merge {
                    label,
                    original_oid,
                } = entry
                    && *label == old_label
                {
                    *label = inner_ref.clone();
                    *original_oid = None;
                }
            }
        } else {
            // No inner branches — remove the entire section and its merge
            let section = self.branch_sections.remove(idx);
            self.release_merge(&old_label, &section.reset_target);
        }
        true
    }

    /// Move a commit to the tip of a branch.
    ///
    /// An inner (stacked) target gets the commit right after its tip and
    /// advances to it, so commits stacked above replay on top of it. If the
    /// target is co-located with other branches the section is split, and the
    /// target gets a new stacked section holding the moved commit.
    ///
    /// Returns the branches left without a commit, parked at their base.
    pub fn move_commit(&mut self, oid: Oid, to_branch: &str) -> anyhow::Result<Vec<String>> {
        self.refuse_pinned_commit(oid)?;
        self.refuse_pinned_branch(to_branch)?;
        // Validate the target exists BEFORE removing the source
        let mut section_idx = self.section_index(to_branch);
        if section_idx.is_none() {
            let Some((s, pos)) = self.inner_ref_position(to_branch) else {
                anyhow::bail!(
                    "Cannot move commit: target branch '{}' not found in weave graph",
                    to_branch
                );
            };
            // Already the tip of the target: nothing to move. This is also
            // the precondition for the insert below — removing that commit
            // would carry `to_branch` out of the section with it, and there
            // would be no tip left to insert after.
            if self.branch_sections[s].commits[pos].oid == oid {
                return Ok(Vec::new());
            }
        }

        // Find and remove the commit from its current location. Inner
        // branches at it stay behind: they end at the commit before, or are
        // parked at the section's base.
        let Some((mut commit, mut parked, source_idx)) = self.remove_commit(oid, EmptiedRefs::Park)
        else {
            anyhow::bail!(
                "Cannot move commit: source commit {} not found in weave graph",
                oid
            );
        };

        commit.command = Command::Pick;

        // The source section left empty goes, with its merge — unless it is
        // the target, which is about to get the commit back.
        if let Some(i) = source_idx
            && Some(i) != section_idx
            && self.branch_sections[i].commits.is_empty()
        {
            parked.extend(self.remove_empty_section(i, EmptiedRefs::Park));
            if let Some(idx) = &mut section_idx
                && i < *idx
            {
                *idx -= 1;
            }
        }

        let Some(section_idx) = section_idx else {
            // Inner target: the commit goes right after the target's tip and
            // takes the ref, leaving any co-located inner refs where they are.
            let (s, pos) = self
                .inner_ref_position(to_branch)
                .expect("the moved commit is not the target's tip, so its ref stayed put");
            self.branch_sections[s].commits[pos]
                .update_refs
                .retain(|r| r != to_branch);
            commit.update_refs.push(to_branch.to_string());
            self.branch_sections[s].commits.insert(pos + 1, commit);
            return Ok(parked);
        };

        // A pinned section never takes a commit: an own ref there splits off
        // even when no other name is left at the tip (Spec 025).
        if (self.branch_sections[section_idx].branch_names.len() > 1
            || self.branch_sections[section_idx].pinned_tip.is_some())
            && self.branch_sections[section_idx]
                .branch_names
                .contains(&to_branch.to_string())
        {
            self.split_off(section_idx, to_branch, vec![commit]);

            // The commit was all the remaining branches had: park them. A
            // pinned section stays, commits or none: it is merged at its tip.
            if self.branch_sections[section_idx].pinned_tip.is_none()
                && self.branch_sections[section_idx].commits.is_empty()
            {
                parked.extend(self.remove_empty_section(section_idx, EmptiedRefs::Park));
            }
        } else {
            self.branch_sections[section_idx].commits.push(commit);
        }
        Ok(parked)
    }

    /// Split `name`, a ref at section `idx`'s tip, off into a section of
    /// its own holding `commits`, stacked on that section. The stack's merge
    /// becomes its own, or it gets one where the tip had none (Spec 004,
    /// Spec 025).
    fn split_off(&mut self, idx: usize, name: &str, commits: Vec<CommitEntry>) {
        let old_label = self.branch_sections[idx].label.clone();
        let section = &mut self.branch_sections[idx];
        section.branch_names.retain(|n| n != name);
        section.parked.retain(|n| n != name);
        if old_label == name
            && let Some(first_remaining) = section.branch_names.first()
        {
            section.label = first_remaining.clone();
        }
        let base_label = section.label.clone();

        self.branch_sections.insert(
            idx + 1,
            BranchSection {
                reset_target: base_label,
                commits,
                label: name.to_string(),
                branch_names: vec![name.to_string()],
                pinned_tip: None,
                parked: Vec::new(),
            },
        );

        // A foreign tip reached only through another own section has no
        // merge to hand over: the split-off branch gets one of its own.
        if !self
            .integration_line
            .iter()
            .any(|e| matches!(e, IntegrationEntry::Merge { label, .. } if *label == old_label))
        {
            self.add_merge(name.to_string(), None, None);
        }

        // Update the merge entry to reference the outermost (stacked) section.
        // Clear original_oid so the rebase generates a fresh merge message
        // with the new branch name (instead of reusing "Merge branch '<old>'").
        for entry in &mut self.integration_line {
            if let IntegrationEntry::Merge {
                label,
                original_oid,
            } = entry
                && *label == old_label
            {
                *label = name.to_string();
                *original_oid = None;
            }
        }

        // A foreign merge turned own rises above the foreign merges over it.
        if self.branch_sections[idx].pinned_tip.is_some()
            && let Some(at) = self
                .integration_line
                .iter()
                .position(|e| matches!(e, IntegrationEntry::Merge { label, .. } if label == name))
        {
            let to = self.above_foreign_merges(at) - 1;
            let merge = self.integration_line.remove(at);
            self.integration_line.insert(to, merge);
        }
    }

    /// Give own ref `name`, at a pinned tip with no commit of its own, its
    /// first `commits`: it splits off, stacked on the pin (Spec 025). False
    /// when it is no such ref.
    #[must_use]
    pub fn stack_on_pin(&mut self, name: &str, commits: Vec<CommitEntry>) -> bool {
        match self.pin_holding_own(name) {
            Some(idx) => {
                self.split_off(idx, name, commits);
                true
            }
            None => false,
        }
    }

    /// The pinned section own ref `name` is at, co-located or parked on its
    /// tip.
    pub fn pin_holding_own(&self, name: &str) -> Option<usize> {
        if self.foreign.refs.is_foreign(name) {
            return None;
        }
        self.branch_sections.iter().position(|s| {
            s.pinned_tip.is_some()
                && s.label != name
                && s.branch_names.iter().chain(&s.parked).any(|n| n == name)
        })
    }

    /// Move commits next to `anchor`, keeping their given order (Spec 007).
    ///
    /// `Above` puts the block right after the anchor and carries the inner
    /// (stacked) refs that ended there up to its top. A section tip's own
    /// branches advance with the section instead, so `--above <tip>` moves
    /// every branch co-located there, where `move_commit` splits the section
    /// and advances only the one named. `Below` inserts right before and
    /// leaves the anchor's refs alone. Refs the removals park onto the anchor
    /// stay there, and branches ending at a moved commit stay behind as in
    /// `move_commit`. Errors when the block already sits there.
    ///
    /// `oids` must be deduplicated and oldest-first: a removal hands the
    /// commit's refs to the one below it, so any other order parks refs on
    /// commits that are themselves leaving.
    ///
    /// Returns the branches left without a commit, parked at their base.
    pub fn move_commits_relative(
        &mut self,
        oids: &[Oid],
        anchor: Oid,
        position: Position,
    ) -> anyhow::Result<Vec<String>> {
        if oids.contains(&anchor) {
            anyhow::bail!("Source and target are the same commit");
        }
        for (i, oid) in oids.iter().enumerate() {
            self.require_commit(*oid)?;
            // Before any removal: a second pass over the same commit would
            // find it gone, and every other error here leaves the graph whole.
            if oids[..i].contains(oid) {
                anyhow::bail!(
                    "Cannot move commit: source commit {} is listed twice",
                    crate::git::short_hash(&oid.to_string())
                );
            }
        }
        self.require_commit(anchor)?;
        if self.block_sits_at(oids, anchor, position) {
            let anchor_hex = anchor.to_string();
            let anchor_short = crate::git::short_hash(&anchor_hex);
            match oids {
                [only] => anyhow::bail!(
                    "Commit `{}` is already directly {} `{}`",
                    crate::git::short_hash(&only.to_string()),
                    position.as_str(),
                    anchor_short
                ),
                _ => anyhow::bail!(
                    "Commits are already in place {} `{}`",
                    position.as_str(),
                    anchor_short
                ),
            }
        }

        let anchor_refs = self
            .find_commit(anchor)
            .map(|c| c.update_refs.clone())
            .unwrap_or_default();

        let mut parked = Vec::new();
        let mut block = Vec::with_capacity(oids.len());
        for oid in oids {
            // Unreachable: the sources are checked present and distinct
            // above. Bail rather than panic so a graph bug cannot abort loom
            // mid-plan.
            let Some((mut commit, names, section)) = self.remove_commit(*oid, EmptiedRefs::Park)
            else {
                anyhow::bail!(
                    "Cannot move commit: source commit {} is not in the weave graph",
                    crate::git::short_hash(&oid.to_string())
                );
            };
            commit.command = Command::Pick;
            parked.extend(names);
            if let Some(i) = section
                && self.branch_sections[i].commits.is_empty()
            {
                parked.extend(self.remove_empty_section(i, EmptiedRefs::Park));
            }
            block.push(commit);
        }

        if position == Position::Above
            && let Some(top) = block.last_mut()
        {
            top.update_refs.extend(anchor_refs.iter().cloned());
        }

        // Unreachable: the anchor is never one of the removed commits. Bail
        // rather than panic, as the removals above do.
        let Some(slot) = self.locate(anchor) else {
            anyhow::bail!(
                "Cannot move commit: target commit {} left the weave graph",
                crate::git::short_hash(&anchor.to_string())
            );
        };
        match slot {
            Slot::Section(s, pos) => {
                let commits = &mut self.branch_sections[s].commits;
                let at = match position {
                    Position::Above => {
                        commits[pos]
                            .update_refs
                            .retain(|r| !anchor_refs.contains(r));
                        pos + 1
                    }
                    Position::Below => pos,
                };
                commits.splice(at..at, block);
            }
            Slot::Integration(i) => {
                let at = match position {
                    Position::Above => {
                        if let IntegrationEntry::Pick(c) = &mut self.integration_line[i] {
                            c.update_refs.retain(|r| !anchor_refs.contains(r));
                        }
                        i + 1
                    }
                    Position::Below => i,
                };
                self.integration_line
                    .splice(at..at, block.into_iter().map(IntegrationEntry::Pick));
            }
        }
        Ok(parked)
    }

    /// Whether `oids`, in order, are the entries right `position` of `anchor`.
    /// A merge entry on the integration line breaks the adjacency.
    fn block_sits_at(&self, oids: &[Oid], anchor: Oid, position: Position) -> bool {
        let Some(slot) = self.locate(anchor) else {
            return false;
        };
        let neighbours: Vec<Option<Oid>> = match slot {
            Slot::Section(s, pos) => {
                let commits = &self.branch_sections[s].commits;
                let range = match position {
                    Position::Above => pos + 1..(pos + 1 + oids.len()).min(commits.len()),
                    Position::Below => pos.saturating_sub(oids.len())..pos,
                };
                commits[range].iter().map(|c| Some(c.oid)).collect()
            }
            Slot::Integration(i) => {
                let entries = &self.integration_line;
                let range = match position {
                    Position::Above => i + 1..(i + 1 + oids.len()).min(entries.len()),
                    Position::Below => i.saturating_sub(oids.len())..i,
                };
                entries[range]
                    .iter()
                    .map(|e| match e {
                        IntegrationEntry::Pick(c) => Some(c.oid),
                        IntegrationEntry::Merge { .. } => None,
                    })
                    .collect()
            }
        };
        neighbours == oids.iter().map(|o| Some(*o)).collect::<Vec<_>>()
    }

    /// Pinned sections are left out: nothing may rewrite their commits.
    fn locate(&self, oid: Oid) -> Option<Slot> {
        for (s, section) in self.branch_sections.iter().enumerate() {
            if section.pinned_tip.is_some() {
                continue;
            }
            if let Some(pos) = section.commits.iter().position(|c| c.oid == oid) {
                return Some(Slot::Section(s, pos));
            }
        }
        self.integration_line
            .iter()
            .position(|e| matches!(e, IntegrationEntry::Pick(c) if c.oid == oid))
            .map(Slot::Integration)
    }

    /// The commit at `slot`, which [`Self::locate`] found.
    fn entry_mut(&mut self, slot: Slot) -> &mut CommitEntry {
        match slot {
            Slot::Section(s, pos) => &mut self.branch_sections[s].commits[pos],
            Slot::Integration(i) => match &mut self.integration_line[i] {
                IntegrationEntry::Pick(c) => c,
                IntegrationEntry::Merge { .. } => unreachable!("`locate` only finds picks"),
            },
        }
    }

    fn find_commit(&self, oid: Oid) -> Option<&CommitEntry> {
        match self.locate(oid)? {
            Slot::Section(s, pos) => Some(&self.branch_sections[s].commits[pos]),
            Slot::Integration(i) => match &self.integration_line[i] {
                IntegrationEntry::Pick(c) => Some(c),
                IntegrationEntry::Merge { .. } => None,
            },
        }
    }

    /// Whether the weave holds `oid` as a commit it can rewrite.
    fn contains_commit(&self, oid: Oid) -> bool {
        self.locate(oid).is_some()
    }

    /// Error out unless the weave can rewrite `oid`.
    ///
    /// A caller that changes the repository before it rebases — `fold` commits
    /// a `fixup!` first — must ask this before touching anything, or a target
    /// the weave rejects leaves that change behind.
    pub fn require_commit(&self, oid: Oid) -> anyhow::Result<()> {
        self.refuse_pinned_commit(oid)?;
        if self.contains_commit(oid) {
            return Ok(());
        }
        anyhow::bail!(
            "Commit {} is not one loom can rewrite — it is not in the weave \
             graph, so it sits on the upstream side of the integration base",
            crate::git::short_hash(&oid.to_string())
        )
    }

    /// Change the source commit to Fixup and move it right after the target.
    pub fn fixup_commit(&mut self, source_oid: Oid, target_oid: Oid) -> anyhow::Result<()> {
        // Validate target exists BEFORE removing the source
        self.require_commit(target_oid)?;
        self.refuse_pinned_commit(source_oid)?;

        // Refs at the source travel with it: a branch ending there ends at
        // the squashed target afterwards.
        let Some(mut commit) = self.take_commit(source_oid) else {
            anyhow::bail!(
                "Cannot fixup commit: source commit {} not found in weave graph",
                source_oid
            );
        };
        commit.command = Command::Fixup;

        match self.locate(target_oid) {
            Some(Slot::Section(s, pos)) => self.branch_sections[s].commits.insert(pos + 1, commit),
            Some(Slot::Integration(i)) => self
                .integration_line
                .insert(i + 1, IntegrationEntry::Pick(commit)),
            None => anyhow::bail!(
                "Cannot fixup commit: target commit {} disappeared during operation",
                target_oid
            ),
        }
        Ok(())
    }

    /// Mark `oid` for an `edit` stop, reporting whether it is in the graph at
    /// all. Ignoring a `false` is only safe when the same commit is passed as
    /// `expect_stop` to `run_rebase_expecting_edit`, whose `ensure_todo_edits`
    /// refuses in its place — and does so through the same error path as a
    /// failed rebase, so the caller's rollback still runs. A second `edit` in
    /// one todo has no such backstop.
    #[must_use]
    pub fn edit_commit(&mut self, oid: Oid) -> bool {
        self.set_command(oid, Command::Edit)
    }

    fn add_branch_section(
        &mut self,
        label: String,
        branch_names: Vec<String>,
        commits: Vec<CommitEntry>,
        reset_target: String,
    ) {
        self.branch_sections.push(BranchSection {
            reset_target,
            commits,
            label,
            branch_names,
            pinned_tip: None,
            parked: Vec::new(),
        });
    }

    /// Weave `branch` in empty, at the base and merged after the other
    /// branches, for commits to be moved into.
    pub fn add_empty_branch_section(&mut self, branch: &str) {
        self.add_branch_section(
            branch.to_string(),
            vec![branch.to_string()],
            vec![],
            ONTO_LABEL.to_string(),
        );
        self.add_merge(branch.to_string(), None, None);
    }

    /// Add a merge entry on the integration line, at `position` or — when
    /// `None` — after all existing merges, so the new branch sits below any
    /// loose commits in the resulting history.
    pub fn add_merge(&mut self, label: String, original_oid: Option<Oid>, position: Option<usize>) {
        let entry = IntegrationEntry::Merge {
            original_oid,
            label,
        };
        let idx = position.unwrap_or_else(|| {
            self.integration_line
                .iter()
                .position(|e| matches!(e, IntegrationEntry::Pick(_)))
                .unwrap_or(self.integration_line.len())
        });
        self.integration_line.insert(idx, entry);
    }

    /// Weave foreign branch `name` at `tip` with a new merge, right below the
    /// lowest own merge, else as [`Self::add_merge`] places it (Spec 025).
    pub fn add_foreign_merge(&mut self, repo: &Repository, name: &str, tip: Oid) -> Result<()> {
        let stops = [self.base_oid, self.foreign.integration.upstream];
        self.branch_sections.push(BranchSection {
            reset_target: ONTO_LABEL.to_string(),
            commits: boundary::pinned_section_commits(repo, tip, &stops)?,
            label: name.to_string(),
            branch_names: vec![name.to_string()],
            pinned_tip: Some(tip),
            parked: Vec::new(),
        });
        let slot = self.foreign_merge_slot();
        self.add_merge(name.to_string(), None, slot);
        Ok(())
    }

    /// Where a foreign branch's merge goes: right below the lowest own merge,
    /// so every foreign merge sits below every own one (Spec 025). `None`
    /// without an own merge.
    pub fn foreign_merge_slot(&self) -> Option<usize> {
        self.integration_line
            .iter()
            .position(|e| matches!(e, IntegrationEntry::Merge { .. }) && !self.is_foreign_merge(e))
    }

    /// Whether `entry` merges a pinned section.
    fn is_foreign_merge(&self, entry: &IntegrationEntry) -> bool {
        matches!(entry, IntegrationEntry::Merge { label, .. }
            if self.branch_sections.iter().any(|s| s.label == *label && s.pinned_tip.is_some()))
    }

    /// The index right above the foreign merges that run up from just above
    /// `at`: an own merge moved there stays above them, and above no loose
    /// commit it was below (Spec 025).
    fn above_foreign_merges(&self, at: usize) -> usize {
        let mut i = at + 1;
        while self
            .integration_line
            .get(i)
            .is_some_and(|e| self.is_foreign_merge(e))
        {
            i += 1;
        }
        i
    }

    /// Weave a non-woven branch into the integration line: the integration-line
    /// picks up to and including the branch tip become a new branch section, and a
    /// merge entry is added for it as high as the loose picks allow: every pick
    /// left on the line was built on the target, so the merge goes above the
    /// merges that precede the first of them and never below one.
    pub fn weave_branch(&mut self, branch_name: &str) {
        // Find which integration line Pick has this branch in update_refs
        let branch_idx = self.integration_line.iter().position(|e| {
            matches!(e, IntegrationEntry::Pick(c) if c.update_refs.contains(&branch_name.to_string()))
        });

        let Some(branch_idx) = branch_idx else {
            return;
        };

        // Collect all Pick entries from 0..=branch_idx into the branch section;
        // Merge entries in that range stay.
        let mut section_commits = Vec::new();
        let mut indices_to_remove = Vec::new();

        for (i, entry) in self.integration_line[..=branch_idx].iter().enumerate() {
            if let IntegrationEntry::Pick(commit) = entry {
                let mut commit = commit.clone();
                commit.update_refs.retain(|r| r != branch_name);
                section_commits.push(commit);
                indices_to_remove.push(i);
            }
        }

        // Remove from integration line in reverse order to preserve indices
        for &i in indices_to_remove.iter().rev() {
            self.integration_line.remove(i);
        }

        self.branch_sections.push(BranchSection {
            reset_target: ONTO_LABEL.to_string(),
            commits: section_commits,
            label: branch_name.to_string(),
            branch_names: vec![branch_name.to_string()],
            pinned_tip: None,
            parked: Vec::new(),
        });

        self.add_merge(branch_name.to_string(), None, None);
    }

    /// Move `branch` with the branches at its tip and every layer stacked on
    /// it onto the tip of `onto`, or onto the base for `None` (Spec 005).
    ///
    /// The branches below `branch` keep their commits, section and merge. A
    /// stacked (inner) target keeps its layers above the moved ones, as a
    /// commit moved to an inner branch does. Each merge stays at or below the
    /// one that carried its content, so no loose commit above loses content it
    /// was built on.
    ///
    /// A foreign branch's pinned section is never rewritten (Spec 025): a stack
    /// moved onto it gets a section of its own stacked on the pinned tip, and
    /// a foreign branch left reached by nothing keeps a merge of its own.
    pub fn move_branch(&mut self, branch: &str, onto: Option<&str>) -> Result<MovedStack> {
        let (src, tip) = self.branch_tip(branch).ok_or_else(|| {
            anyhow::anyhow!("Branch `{branch}` is not woven into the integration branch")
        })?;
        if self.branch_sections[src].pinned_tip.is_some() {
            bail!("Branch `{branch}` has no commits of its own to move");
        }
        let start = self.branch_sections[src].commits[..tip]
            .iter()
            .rposition(|c| !c.update_refs.is_empty())
            .map_or(0, |i| i + 1);
        let src_base = self.branch_sections[src].reset_target.clone();
        let target = match onto {
            None if start == 0 && src_base == ONTO_LABEL => {
                bail!("Branch `{branch}` already sits on the base")
            }
            None => None,
            Some(name) => {
                let (t, pos) = self.branch_tip(name).ok_or_else(|| {
                    anyhow::anyhow!("Branch `{name}` is not woven into the integration branch")
                })?;
                if name == branch {
                    bail!("Cannot move `{branch}` onto itself");
                }
                if t == src && pos >= start {
                    bail!(
                        "Cannot move `{branch}` onto `{name}`, which moves with it\n\
                         Pick a branch outside the stack `{branch}` starts"
                    );
                }
                let on_pin = start == 0
                    && self.branch_sections[t].pinned_tip.is_some()
                    && src_base == self.branch_sections[t].label;
                if (t == src && pos + 1 == start) || on_pin {
                    bail!("Branch `{branch}` already sits on `{name}`");
                }
                let at_tip = self.branch_sections[t]
                    .branch_names
                    .iter()
                    .any(|n| n == name);
                Some((t, pos, at_tip))
            }
        };

        let src_label = self.branch_sections[src].label.clone();
        let mut src_merge = self.merge_index(&src_label)?;
        // A foreign branch reached only through the whole moved section keeps
        // a merge of its own, so it stays woven, below every own one (Spec 025).
        if start == 0 && src_base != ONTO_LABEL && self.pin_reached_only_by(&src_base, &src_label) {
            self.integration_line.insert(
                self.foreign_merge_slot().unwrap_or(src_merge),
                IntegrationEntry::Merge {
                    original_oid: None,
                    label: src_base.clone(),
                },
            );
            src_merge += 1;
        }
        let section = &self.branch_sections[src];
        let moved = MovedStack {
            branches: section.commits[start..]
                .iter()
                .flat_map(|c| c.update_refs.iter())
                .chain(&section.branch_names)
                .cloned()
                .collect(),
            commits: section.commits[start..].iter().map(|c| c.oid).collect(),
        };

        // Onto the base or a pinned tip, the stack is a section of its own.
        let new_base = match target {
            None => Some(ONTO_LABEL.to_string()),
            Some((t, _, _)) if self.branch_sections[t].pinned_tip.is_some() => {
                Some(self.branch_sections[t].label.clone())
            }
            Some(_) => None,
        };
        if let Some(new_base) = new_base {
            let t_merge = self.integration_line.iter().position(
                |e| matches!(e, IntegrationEntry::Merge { label, .. } if *label == new_base),
            );
            let lower = if start == 0 {
                self.branch_sections[src].reset_target = new_base;
                None
            } else {
                let section = &mut self.branch_sections[src];
                let block = section.commits.split_off(start);
                let top_names = std::mem::take(&mut section.branch_names);
                section.branch_names = std::mem::take(&mut section.commits[start - 1].update_refs);
                section.label = section.branch_names[0].clone();
                let lower = section.label.clone();
                self.branch_sections.push(BranchSection {
                    reset_target: new_base,
                    commits: block,
                    label: src_label.clone(),
                    branch_names: top_names,
                    pinned_tip: None,
                    parked: Vec::new(),
                });
                Some(lower)
            };
            // The foreign branch's own merge gives way to the stack's, as
            // `commit -b` onto its tip does, above the foreign merges over it
            // (Spec 025).
            match (t_merge, lower) {
                (Some(t_merge), lower) => {
                    let first = self.above_foreign_merges(t_merge).min(src_merge);
                    self.place_moved_merges(src_merge, t_merge, first, src_label, lower)
                }
                (None, Some(lower)) => self.integration_line.insert(
                    src_merge,
                    IntegrationEntry::Merge {
                        original_oid: None,
                        label: lower,
                    },
                ),
                (None, None) => {}
            }
            return Ok(moved);
        }

        let (t, pos, at_tip) = target.expect("a move onto the base returned above");
        let section = &mut self.branch_sections[src];
        let mut block = section.commits.split_off(start);
        let top_names = std::mem::take(&mut section.branch_names);
        // What stays below becomes a section named by the branches at its tip.
        let lower = (start > 0).then(|| {
            section.branch_names = std::mem::take(&mut section.commits[start - 1].update_refs);
            section.label = section.branch_names[0].clone();
            section.label.clone()
        });
        let t_label = self.branch_sections[t].label.clone();
        let ts = &mut self.branch_sections[t];
        if at_tip {
            let names = std::mem::replace(&mut ts.branch_names, top_names);
            ts.commits
                .last_mut()
                .expect("a branch tip is a commit")
                .update_refs
                .extend(names);
            ts.commits.extend(block);
            ts.label = src_label;
        } else {
            block
                .last_mut()
                .expect("a branch owns its tip")
                .update_refs
                .extend(top_names);
            ts.commits.splice(pos + 1..pos + 1, block);
        }
        let combined = ts.label.clone();
        if t == src {
            self.integration_line[src_merge] = IntegrationEntry::Merge {
                original_oid: None,
                label: combined,
            };
        } else {
            let t_merge = self.merge_index(&t_label)?;
            let first = src_merge.min(t_merge);
            self.place_moved_merges(src_merge, t_merge, first, combined, lower);
            if start == 0 {
                self.branch_sections.remove(src);
            }
        }
        Ok(moved)
    }

    /// Whether `label` is a pinned section with no merge of its own that no
    /// section but `except` is stacked on (Spec 025).
    fn pin_reached_only_by(&self, label: &str, except: &str) -> bool {
        self.branch_sections
            .iter()
            .any(|s| s.label == label && s.pinned_tip.is_some())
            && !self
                .integration_line
                .iter()
                .any(|e| matches!(e, IntegrationEntry::Merge { label: l, .. } if l == label))
            && !self
                .branch_sections
                .iter()
                .any(|s| s.reset_target == label && s.label != except)
    }

    /// Rebuild the merges of a stack moved from the section merged at
    /// `src_merge` onto the one merged at `t_merge`: `combined` in place of
    /// entry `first`, or right below it when that entry stays, and `lower`,
    /// what stayed behind, where it was.
    fn place_moved_merges(
        &mut self,
        src_merge: usize,
        t_merge: usize,
        first: usize,
        combined: String,
        lower: Option<String>,
    ) {
        let oid_of = |i: usize| match &self.integration_line[i] {
            IntegrationEntry::Merge {
                original_oid,
                label,
            } if *label == combined => *original_oid,
            _ => None,
        };
        let combined_oid = oid_of(src_merge).or(oid_of(t_merge));
        let old = std::mem::take(&mut self.integration_line);
        for (i, entry) in old.into_iter().enumerate() {
            if i == first {
                self.integration_line.push(IntegrationEntry::Merge {
                    original_oid: combined_oid,
                    label: combined.clone(),
                });
            }
            if i == src_merge {
                if let Some(label) = &lower {
                    self.integration_line.push(IntegrationEntry::Merge {
                        original_oid: None,
                        label: label.clone(),
                    });
                }
            } else if i != t_merge {
                self.integration_line.push(entry);
            }
        }
    }

    /// Section and commit index of `branch`'s tip: the section's last commit
    /// for a name at its tip, else the commit carrying it as an inner ref.
    fn branch_tip(&self, branch: &str) -> Option<(usize, usize)> {
        self.branch_sections
            .iter()
            .enumerate()
            .find_map(|(s, section)| {
                if section.branch_names.iter().any(|n| n == branch) {
                    section.commits.len().checked_sub(1).map(|pos| (s, pos))
                } else {
                    None
                }
            })
            .or_else(|| self.inner_ref_position(branch))
    }

    /// Integration-line index of the merge of the section labelled `label`.
    fn merge_index(&self, label: &str) -> Result<usize> {
        self.integration_line
            .iter()
            .position(|e| matches!(e, IntegrationEntry::Merge { label: l, .. } if l == label))
            .ok_or_else(|| anyhow::anyhow!("Internal error: no merge for section `{label}`"))
    }

    /// Swap two commits in the same container: one branch section, or both on the
    /// integration line. Errors otherwise, or if either commit is missing.
    pub fn swap_commits(&mut self, oid_a: Oid, oid_b: Oid) -> Result<()> {
        if oid_a == oid_b {
            bail!("Cannot swap a commit with itself");
        }
        self.refuse_pinned_commit(oid_a)?;
        self.refuse_pinned_commit(oid_b)?;

        let mut sec_a: Option<(usize, usize)> = None;
        let mut sec_b: Option<(usize, usize)> = None;
        for (si, section) in self.branch_sections.iter().enumerate() {
            for (pi, commit) in section.commits.iter().enumerate() {
                if commit.oid == oid_a {
                    sec_a = Some((si, pi));
                }
                if commit.oid == oid_b {
                    sec_b = Some((si, pi));
                }
            }
        }

        let mut int_a: Option<usize> = None;
        let mut int_b: Option<usize> = None;
        for (i, entry) in self.integration_line.iter().enumerate() {
            if let IntegrationEntry::Pick(c) = entry {
                if c.oid == oid_a {
                    int_a = Some(i);
                }
                if c.oid == oid_b {
                    int_b = Some(i);
                }
            }
        }

        match (sec_a, sec_b, int_a, int_b) {
            (Some((si_a, pi_a)), Some((si_b, pi_b)), _, _) if si_a == si_b => {
                self.branch_sections[si_a].commits.swap(pi_a, pi_b);
                Ok(())
            }
            (Some(_), Some(_), _, _) => {
                bail!("Cannot swap commits from different branch sections")
            }
            (None, None, Some(i), Some(j)) => {
                self.integration_line.swap(i, j);
                Ok(())
            }
            _ => {
                if sec_a.is_none() && int_a.is_none() {
                    bail!("Commit {} not found in weave graph", oid_a)
                } else if sec_b.is_none() && int_b.is_none() {
                    bail!("Commit {} not found in weave graph", oid_b)
                } else {
                    bail!(
                        "Cannot swap commits from different locations (branch section vs integration line)"
                    )
                }
            }
        }
    }

    /// Each replayed section's todo label: its display label, suffixed `-2`,
    /// `-3`… where that is `ONTO_LABEL`, the base, or already taken (Spec 004).
    fn todo_labels(&self) -> HashMap<&str, String> {
        let mut used: HashSet<String> = HashSet::from([ONTO_LABEL.to_string()]);
        let mut labels = HashMap::new();
        for section in self
            .branch_sections
            .iter()
            .filter(|s| s.pinned_tip.is_none())
        {
            let name = display_label(&section.label);
            let mut label = name.clone();
            let mut n = 2;
            while used.contains(&label) {
                label = format!("{name}-{n}");
                n += 1;
            }
            used.insert(label.clone());
            labels.insert(section.label.as_str(), label);
        }
        labels
    }

    /// What a `reset` or `merge` line names for `target`: `ONTO_LABEL`, a section's
    /// todo label, or the hash of a pinned section's tip, which has no label
    /// in the todo (Spec 025).
    fn reset_source(&self, target: &str, labels: &HashMap<&str, String>) -> String {
        if target == ONTO_LABEL {
            return ONTO_LABEL.to_string();
        }
        match self.branch_sections.iter().find(|s| s.label == target) {
            Some(BranchSection {
                pinned_tip: Some(tip),
                ..
            }) => tip.to_string(),
            _ => labels
                .get(target)
                .cloned()
                .unwrap_or_else(|| target.to_string()),
        }
    }

    /// Labels of the pinned sections `branch_name` leaves with: the one it
    /// names, and each pinned at a tip of foreign branch `branch_name`
    /// (Spec 025).
    pub fn pinned_sections_of(&self, branch_name: &str) -> Vec<String> {
        let tips: Vec<Oid> = self.foreign.pins_of(branch_name).map(|p| p.tip).collect();
        self.branch_sections
            .iter()
            .filter(|s| {
                s.pinned_tip.is_some_and(|tip| {
                    tips.contains(&tip)
                        || s.label == branch_name
                        || s.branch_names.iter().any(|n| n == branch_name)
                })
            })
            .map(|s| s.label.clone())
            .collect()
    }

    /// Refuse taking out pinned sections `labels` with branch `name` while
    /// an own section is stacked on one: it would replay onto the base
    /// without the commits it builds on (Spec 025).
    pub fn refuse_stacked_on(&self, name: &str, labels: &[String]) -> Result<()> {
        if let Some(own) = labels
            .iter()
            .find_map(|l| self.stacked_on(l).first().cloned())
        {
            let own = display_label(&own);
            bail!("Branch `{name}` has `{own}` stacked on it\nUnmerge `{own}` first");
        }
        Ok(())
    }

    /// Own branches on sections stacked on pinned sections `labels`, layers
    /// above included, bottom-up: dropping those sections moves them down to
    /// the base (Spec 025).
    pub fn own_stacked_on(&self, labels: &[String]) -> Vec<String> {
        let mut reached = labels.to_vec();
        let mut names: Vec<String> = Vec::new();
        let mut i = 0;
        while i < reached.len() {
            let below = reached[i].clone();
            for s in self
                .branch_sections
                .iter()
                .filter(|s| s.reset_target == below)
            {
                if reached.contains(&s.label) {
                    continue;
                }
                reached.push(s.label.clone());
                for name in s
                    .commits
                    .iter()
                    .flat_map(|c| &c.update_refs)
                    .chain(&s.branch_names)
                {
                    if !names.contains(name) {
                        names.push(name.clone());
                    }
                }
            }
            i += 1;
        }
        names
    }

    /// Foreign branches pinned above pinned sections `labels`, directly or
    /// through others: their merges hold those sections' commits, so the
    /// sections cannot leave (Spec 025).
    pub fn foreign_stacked_on(&self, labels: &[String]) -> Vec<String> {
        let tips: Vec<Oid> = self
            .branch_sections
            .iter()
            .filter(|s| labels.contains(&s.label))
            .filter_map(|s| s.pinned_tip)
            .collect();
        let mut names: Vec<String> = Vec::new();
        for s in self.branch_sections.iter().filter(|s| {
            s.pinned_tip.is_some()
                && !labels.contains(&s.label)
                && s.commits.iter().any(|c| tips.contains(&c.oid))
        }) {
            let name = s
                .pinned_tip
                .and_then(|tip| self.foreign.pin_at(tip))
                .map(|p| p.owner.clone())
                .unwrap_or_else(|| display_label(&s.label));
            if !names.contains(&name) {
                names.push(name);
            }
        }
        names
    }

    /// Remove pinned section `label` and its merge, parking the own refs at
    /// its tip at the base: none of its commits are theirs (Spec 025).
    #[must_use]
    pub fn drop_pinned_section(&mut self, label: &str) -> bool {
        let own: Vec<String> = self
            .section_index(label)
            .map(|i| &self.branch_sections[i])
            .into_iter()
            .flat_map(|s| s.branch_names.iter().chain(&s.parked))
            .filter(|n| !self.foreign.refs.is_foreign(n))
            .cloned()
            .collect();
        let dropped = self.drop_branch(label);
        self.base_refs.extend(own);
        dropped
    }

    /// The labels of the sections stacked on `label`'s section.
    pub fn stacked_on(&self, label: &str) -> Vec<String> {
        self.branch_sections
            .iter()
            .filter(|s| s.reset_target == label)
            .map(|s| s.label.clone())
            .collect()
    }

    /// A section labelled `label` stacked on `reset_target` leaves. When that
    /// is a pinned section reached through nothing else, the leaving merge
    /// becomes its merge, so the foreign branch stays woven (Spec 025).
    /// Otherwise the merge goes. Sections stacked on the leaving one move
    /// down to `reset_target`.
    fn release_merge(&mut self, label: &str, reset_target: &str) {
        for s in &mut self.branch_sections {
            if s.reset_target == label {
                s.reset_target = reset_target.to_string();
            }
        }
        let below = reset_target;
        let pinned_below = self
            .branch_sections
            .iter()
            .any(|s| s.label == below && s.pinned_tip.is_some());
        let reached = self
            .integration_line
            .iter()
            .any(|e| matches!(e, IntegrationEntry::Merge { label: l, .. } if l == below))
            || self
                .branch_sections
                .iter()
                .any(|s| s.reset_target == reset_target && s.label != label);
        if pinned_below && !reached {
            // Below every own merge, like any foreign merge.
            if let Some(at) = self
                .integration_line
                .iter()
                .position(|e| matches!(e, IntegrationEntry::Merge { label: l, .. } if l == label))
            {
                self.integration_line.remove(at);
                let to = self.foreign_merge_slot().map_or(at, |slot| slot.min(at));
                self.integration_line.insert(
                    to,
                    IntegrationEntry::Merge {
                        original_oid: None,
                        label: below.to_string(),
                    },
                );
            }
        } else {
            self.integration_line
                .retain(|e| !matches!(e, IntegrationEntry::Merge { label: l, .. } if l == label));
        }
    }

    /// The foreign branch whose pinned section holds `oid` (Spec 025), as the
    /// boundary resolves it; a weave built by hand names the section.
    pub fn pinned_owner(&self, oid: Oid) -> Option<&str> {
        let section = self
            .branch_sections
            .iter()
            .find(|s| s.pinned_tip.is_some() && s.commits.iter().any(|c| c.oid == oid))?;
        Some(
            self.foreign
                .pinned_owner(oid)
                .unwrap_or(section.branch_names.first().unwrap_or(&section.label)),
        )
    }

    /// Every commit of a pinned section.
    pub fn pinned_commits(&self) -> HashSet<Oid> {
        self.branch_sections
            .iter()
            .filter(|s| s.pinned_tip.is_some())
            .flat_map(|s| s.commits.iter().map(|c| c.oid))
            .collect()
    }

    /// Pin `branch_name`'s section at `tip` with `commits`, its new remote
    /// head (Spec 025); refs parked on the old tip, and `colocated`, move to
    /// the new one. False when it has no pinned section.
    #[must_use]
    pub fn repin_branch(
        &mut self,
        branch_name: &str,
        tip: Oid,
        commits: Vec<CommitEntry>,
        colocated: Vec<String>,
    ) -> bool {
        let Some(idx) = self.section_index(branch_name) else {
            return false;
        };
        let section = &mut self.branch_sections[idx];
        if section.pinned_tip.is_none() {
            return false;
        }
        section.pinned_tip = Some(tip);
        section.commits = commits;
        section.parked.extend(colocated);
        true
    }

    fn refuse_pinned_commit(&self, oid: Oid) -> Result<()> {
        match self.pinned_owner(oid) {
            Some(name) => Err(foreign::commit_error(oid, name)),
            None => Ok(()),
        }
    }

    /// Refuse a target branch that is pinned, or an inner ref of a pinned section.
    fn refuse_pinned_branch(&self, branch_name: &str) -> Result<()> {
        // An own branch co-located with a foreign tip may take commits: it
        // splits off as a section stacked on it (Spec 025). A pinned
        // section's label is its owner or generated, never an own name.
        let pinned = self.section_index(branch_name).is_some_and(|i| {
            self.branch_sections[i].pinned_tip.is_some()
                && (self.branch_sections[i].label == branch_name
                    || self.foreign.refs.is_foreign(branch_name))
        }) || self
            .inner_ref_position(branch_name)
            .is_some_and(|(s, _)| self.branch_sections[s].pinned_tip.is_some())
            || self.pinned_inner(branch_name).is_some();
        if pinned {
            return Err(foreign::branch_error(branch_name));
        }
        Ok(())
    }

    // ── Private helpers ──────────────────────────────────────────────────

    /// Take a commit out of the graph as is, `update_refs` included.
    fn take_commit(&mut self, oid: Oid) -> Option<CommitEntry> {
        match self.locate(oid)? {
            Slot::Section(s, pos) => Some(self.branch_sections[s].commits.remove(pos)),
            Slot::Integration(i) => match self.integration_line.remove(i) {
                IntegrationEntry::Pick(commit) => Some(commit),
                IntegrationEntry::Merge { .. } => unreachable!("`locate` only finds picks"),
            },
        }
    }

    /// Add a branch name to a commit's `update_refs` so `--update-refs` keeps it in
    /// sync — how a caller tracks a commit's new OID across a rebase.
    ///
    /// False when `oid` is not in the graph: nothing then updates the ref, and
    /// a caller reading it back would report the hash it started from.
    #[must_use]
    pub fn track_commit(&mut self, oid: Oid, ref_name: &str) -> bool {
        let Some(slot) = self.locate(oid) else {
            return false;
        };
        self.entry_mut(slot).update_refs.push(ref_name.to_string());
        true
    }

    fn set_command(&mut self, oid: Oid, command: Command) -> bool {
        let Some(slot) = self.locate(oid) else {
            return false;
        };
        self.entry_mut(slot).command = command;
        true
    }
}

/// Emit commit lines, returning the refs still pending after the last one.
fn emit_commits_with_refs(out: &mut String, commits: &[CommitEntry]) -> Vec<String> {
    let mut pending_refs: Vec<String> = Vec::new();
    for commit in commits {
        if commit.command != Command::Fixup && !pending_refs.is_empty() {
            flush_refs(out, &pending_refs);
            pending_refs.clear();
        }
        out.push_str(&format!(
            "{} {} # {}\n",
            commit.command.as_str(),
            commit.oid,
            commit.message
        ));
        pending_refs.extend(commit.update_refs.iter().cloned());
    }
    pending_refs
}

fn flush_refs(out: &mut String, refs: &[String]) {
    for r in refs {
        out.push_str(&format!("update-ref refs/heads/{}\n", r));
    }
}

/// `branch \`a\`` or `branches \`a\`, \`b\``, for messages about the
/// branches `drop_commit` left without a commit.
pub fn describe_branches(names: &[String]) -> String {
    let list = names
        .iter()
        .map(|b| format!("`{b}`"))
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() == 1 {
        format!("branch {list}")
    } else {
        format!("branches {list}")
    }
}

/// The line a success message ends with to name the branches it left empty,
/// none when it left none.
pub fn now_empty_suffix(names: &[String]) -> String {
    if names.is_empty() {
        return String::new();
    }
    format!("\n{} now empty, at the base", describe_branches(names))
}

#[derive(Debug)]
pub(crate) struct FirstParentEntry {
    pub(crate) oid: Oid,
    message: String,
    pub(crate) is_merge: bool,
    /// For merge commits: the second parent (branch being merged).
    pub(crate) merge_parent: Option<Oid>,
}

/// Find where the integration line meets the upstream.
///
/// Not `git merge-base`: that returns the best common ancestor anywhere in the
/// graph. When a woven branch lands upstream as a fast-forward the upstream tip
/// *is* that branch's tip — a second parent — and the merge-base lands on the
/// branch side; walking to it would mistake the rest of the integration line
/// for a branch and discard the whole weave.
///
/// So follow first parents and stop at the first commit the upstream already
/// contains, falling back to `merge_base` if the line reaches a root first.
pub(crate) fn integration_base(
    repo: &Repository,
    head: Oid,
    upstream: Oid,
    merge_base: Oid,
) -> Result<Oid> {
    let mut current = head;
    loop {
        if current == merge_base || repo::contains(repo, upstream, current).unwrap_or(false) {
            return Ok(current);
        }
        let commit = repo.find_commit(current)?;
        match commit.parent_id(0) {
            Ok(parent) => current = parent,
            Err(_) => return Ok(merge_base),
        }
    }
}

/// The base a weave built from `info` would rewrite from.
///
/// Not always the merge-base: once a woven branch lands upstream, the
/// merge-base is that branch's own tip, which is still inside the weave.
pub fn base_oid(repo: &Repository, info: &repo::RepoInfo) -> Result<Oid> {
    integration_base(
        repo,
        repo::head_oid(repo)?,
        info.upstream.tip_oid,
        info.upstream.merge_base_oid,
    )
}

/// Walk the first-parent line from `head` to `stop` (exclusive), oldest-first,
/// merges included. `merge_parent` always names the branch side, even when an
/// upstream merge has its parents the other way round. Refuses an octopus
/// merge: a section holds one branch.
pub(crate) fn walk_first_parent_line(
    repo: &Repository,
    head: Oid,
    stop: Oid,
) -> Result<Vec<FirstParentEntry>> {
    let mut entries = Vec::new();
    let mut current = head;
    let mut visited: HashSet<Oid> = HashSet::new();

    while current != stop {
        if !visited.insert(current) {
            bail!("cycle detected in commit graph at {}", current);
        }
        let commit = repo.find_commit(current)?;

        let message = repo::commit_subject(&commit);

        let parent_count = commit.parent_count();
        let is_merge = parent_count > 1;

        if is_merge {
            // One section per merge: an octopus would be rebuilt from its first
            // branch alone, its other branches silently dropped (#450).
            if parent_count > 2 {
                // Its branches count as woven while it stands, so `loom merge`
                // refuses them: it has to go through git first. Hashes rather
                // than `HEAD^`, which cmd.exe takes for an escape.
                // `--keep` resets the index: a partly staged file would lose
                // its staged side.
                let undo = if current == head {
                    let first = commit.parent_id(0)?.to_string();
                    format!(
                        "With nothing staged, undo it with `git reset --keep {}`, \
                         then merge each branch with `loom merge <branch>`",
                        git::short_hash(&first)
                    )
                } else {
                    format!(
                        "Rebuild it as one merge per branch: in \
                         `git rebase -i --rebase-merges --update-refs {}`, split its \
                         `merge -C` line into one `merge` line per branch",
                        git::short_hash(&stop.to_string())
                    )
                };
                let current = current.to_string();
                bail!(
                    "Merge `{}` is an octopus ({} parents), and loom only rebuilds \
                     two-parent merges on the integration line\n{}",
                    git::short_hash(&current),
                    parent_count,
                    undo
                );
            }
            let p0 = commit.parent_id(0)?;
            let p1 = commit.parent_id(1)?;

            // Determine which parent leads back to `stop` (the integration
            // line) and which is the branch side. Loom merges always have
            // p0 = integration, p1 = branch, but upstream merges may have
            // inverted parent ordering.
            let (continue_parent, branch_parent) =
                if p0 == stop || repo.graph_descendant_of(p0, stop).unwrap_or(false) {
                    // Normal: first parent leads to stop
                    (p0, p1)
                } else if p1 == stop || repo.graph_descendant_of(p1, stop).unwrap_or(false) {
                    // Inverted: second parent leads to stop, swap
                    (p1, p0)
                } else {
                    bail!(
                        "Neither parent of merge {} leads to merge-base {}",
                        current,
                        stop
                    );
                };

            entries.push(FirstParentEntry {
                oid: current,
                message,
                is_merge,
                merge_parent: Some(branch_parent),
            });

            current = continue_parent;
        } else {
            entries.push(FirstParentEntry {
                oid: current,
                message,
                is_merge,
                merge_parent: None,
            });

            current = match commit.parent_id(0) {
                Ok(oid) => oid,
                Err(_) => {
                    bail!(
                        "First-parent walk from {} did not reach merge-base {}",
                        head,
                        stop
                    );
                }
            };
        }
    }

    entries.reverse();
    Ok(entries)
}

/// Walk branch commits from `tip` back to `stop` (exclusive), newest first,
/// skipping merges. A branch forked before `stop` stops at
/// `merge_base(tip, stop)` instead, so the walk stays out of shared history.
fn walk_branch_commits(repo: &Repository, tip: Oid, stop: Oid) -> Result<Vec<BranchCommitEntry>> {
    let actual_stop = if tip == stop {
        stop
    } else {
        repo.merge_base(tip, stop).unwrap_or(stop)
    };

    let mut entries = Vec::new();
    let mut current = tip;
    let mut visited: HashSet<Oid> = HashSet::new();

    while current != actual_stop {
        if !visited.insert(current) {
            bail!("cycle detected in commit graph at {}", current);
        }
        let commit = repo.find_commit(current)?;

        if commit.parent_count() <= 1 {
            let message = repo::commit_subject(&commit);

            entries.push(BranchCommitEntry {
                oid: current,
                message,
            });
        }

        current = match commit.parent_id(0) {
            Ok(oid) => oid,
            Err(_) => break,
        };
    }

    Ok(entries)
}

/// The generated label of a section no branch names. A ref name never
/// holds `~`, so no branch label equals it; [`display_label`] names it.
fn section_label(tip: Oid) -> String {
    format!("~{tip}")
}

/// How section `label` is named in a todo or a message: a generated label
/// as `section-<short hash>`, a branch label as is.
pub fn display_label(label: &str) -> String {
    match label.strip_prefix('~') {
        Some(tip) => format!("section-{}", git::short_hash(tip)),
        None => label.to_string(),
    }
}

#[derive(Debug)]
struct BranchCommitEntry {
    oid: Oid,
    message: String,
}

/// Start an interactive rebase that pauses at `commit_oid` (`edit`), using the
/// weave on an integration branch and a linear todo outside one (Spec 004).
pub fn start_edit_rebase(repo: &Repository, workdir: &Path, commit_oid: Oid) -> Result<()> {
    if !repo::has_integration_context(repo) {
        return build_and_run_linear_edit(repo, workdir, commit_oid);
    }
    let mut graph = git::before_rebase_starts(Weave::from_repo(repo))?;
    if !graph.edit_commit(commit_oid) {
        return git::before_rebase_starts(Err(not_in_the_weave(commit_oid)));
    }
    let todo = graph.to_todo();
    run_rebase_expecting_edit(
        workdir,
        Some(&graph.base_oid.to_string()),
        &todo,
        commit_oid,
        &[],
    )
}

/// Build a linear todo from HEAD to the target's parent (or root) and rebase.
/// For HEAD outside an integration branch, where `Weave::from_repo` does not
/// work. Refuses a merge in that range: a linear todo cannot rebuild one.
fn build_and_run_linear_edit(repo: &Repository, workdir: &Path, commit_oid: Oid) -> Result<()> {
    let head_oid = repo::head_oid(repo)?;
    let commit = repo.find_commit(commit_oid)?;

    // Determine upstream (parent of target, or --root for root commits)
    let upstream: Option<String> = if commit.parent_count() > 0 {
        Some(commit.parent_id(0)?.to_string())
    } else {
        None
    };

    let stop = upstream.as_ref().and_then(|s| Oid::from_str(s).ok());

    // Before the walk: off HEAD's history, it would blame a merge unrelated to
    // the target.
    if head_oid != commit_oid && !repo.graph_descendant_of(head_oid, commit_oid)? {
        return git::before_rebase_starts(Err(not_in_the_weave(commit_oid)));
    }

    let mut entries = Vec::new();
    let mut current = head_oid;
    let mut visited: HashSet<Oid> = HashSet::new();

    loop {
        if Some(current) == stop {
            break;
        }
        if !visited.insert(current) {
            bail!("cycle detected in commit graph at {}", current);
        }

        let c = repo.find_commit(current)?;
        if c.parent_count() > 1 {
            return git::before_rebase_starts(Err(anyhow::anyhow!(
                "Cannot replay merge `{}` outside an integration branch — nothing was \
                 rewritten",
                git::short_hash(&current.to_string())
            )));
        }
        let msg = repo::commit_subject(&c);
        let cmd = if current == commit_oid {
            "edit"
        } else {
            "pick"
        };
        entries.push(format!("{} {} # {}", cmd, current, msg));

        if c.parent_count() == 0 {
            break;
        }
        current = c.parent_id(0)?;
    }

    entries.reverse(); // oldest first

    let mut todo = format!("label {ONTO_LABEL}\n\nreset {ONTO_LABEL}\n");
    for line in &entries {
        todo.push_str(line);
        todo.push('\n');
    }

    run_rebase_expecting_edit(workdir, upstream.as_deref(), &todo, commit_oid, &[])
}

pub use crate::git::RebaseOutcome;

/// Execute a weave-based rebase, aborting automatically if it stops.
///
/// The todo has no `edit`/`break`, so anything short of `Completed` is a
/// failure; callers that do drive `edit` steps want
/// [`run_rebase_expecting_edit`]. For out-of-scope callers only — a resumable
/// command saves `LoomState` and calls `run_rebase` directly.
pub fn run_rebase_or_abort(
    workdir: &Path,
    upstream: Option<&str>,
    todo_content: &str,
) -> Result<()> {
    // The autostash replay re-stages nothing, whichever way this ends (Spec 004).
    let saved_staged = git::diff_cached(workdir)?;
    match run_rebase(workdir, upstream, todo_content) {
        Ok(RebaseOutcome::Completed) => {
            git::restore_staged_after_rebase(workdir, &saved_staged);
            Ok(())
        }
        Ok(RebaseOutcome::Stopped | RebaseOutcome::Paused) => {
            // `abort_after_failure` has aborted already, so this does not go
            // through `rebase_abort_then_cleanup`: a second abort would report
            // the failure twice.
            let err = git::abort_after_failure(workdir);
            git::restore_or_park_after_abort(workdir, &saved_staged, &err);
            Err(err)
        }
        // A pre-flight refusal never autostashed, so that index is not ours.
        Err(e) if git::rebase_never_started(&e) => Err(e),
        Err(e) => {
            // The restore goes after, not in the cleanup closure: a failed abort
            // skips that closure, and this is the one caller with no `LoomState`
            // for `loom abort` to find the patch in.
            let err = git::rebase_abort_then_cleanup(workdir, e, || {});
            git::restore_or_park_after_abort(workdir, &saved_staged, &err);
            Err(err)
        }
    }
}

/// Execute a weave-based rebase whose todo this caller filled with `edit`
/// steps, aborting automatically if it stops for any other reason.
///
/// Stopping at the replay of `expect_stop` is the point of the call, and the
/// commits this todo marks `edit` are protected from being dropped as empty;
/// `also_target` adds the commits the operation lands on, edited or not, so the
/// refusal does not offer to drop them. The caller drives the rebase from there
/// and finishes it with [`git::continue_rebase_expecting_edit`]. Any other
/// outcome — a stop on another commit, a rebase that never stopped — is
/// refused before the caller rewrites anything (see [`git::verify_paused_at`]).
pub fn run_rebase_expecting_edit(
    workdir: &Path,
    upstream: Option<&str>,
    todo_content: &str,
    expect_stop: Oid,
    also_target: &[&str],
) -> Result<()> {
    let edited = edited_commits(todo_content);
    ensure_todo_edits(&edited, expect_stop)?;
    let expected = expect_stop.to_string();

    let targets: Vec<String> = also_target.iter().map(|hash| hash.to_string()).collect();

    // Protect every commit this todo rewrites — a second `edit` in the same
    // rebase is as much the caller's as the one it stops at first. These are
    // the todo's own hashes, possibly abbreviated, which `shas_match` handles.
    let protected = git::Protected::named(&edited).targeting(&targets);
    let git_dir = git::before_rebase_starts(git::absolute_git_dir(workdir))?;
    let outcome = halt_on_empty(workdir, &git_dir, upstream, todo_content, protected)?;

    match outcome {
        RebaseOutcome::Paused => git::verify_paused_at(workdir, &git_dir, &expected),
        RebaseOutcome::Completed => Err(git::finished_without_stopping(&expected)),
        RebaseOutcome::Stopped => Err(git::abort_after_failure(workdir)),
    }
}

/// Execute a weave-based rebase whose result speaks for `protected`, by reading
/// those commits back through a ref or by counting them (Spec 004).
///
/// Does NOT abort on a conflict — the outcome is the caller's, and a resumable
/// one must carry `protected` in its `LoomState` so `loom continue` keeps
/// protecting them. `protected` holds full object names: the empty-stop skip
/// matches on the shorter string, so a short ID would over-protect.
pub fn run_rebase_protecting(
    workdir: &Path,
    upstream: Option<&str>,
    todo_content: &str,
    protected: git::Protected<'_>,
) -> Result<RebaseOutcome> {
    // Checked in release too: this runs once per rebase, and a short ID here
    // silently protects every commit sharing its prefix. 40 for SHA-1, 64 for
    // SHA-256.
    if let Some(bad) = protected
        .named
        .iter()
        .chain(protected.targets)
        .find(|hash| !matches!(hash.len(), 40 | 64) || !hash.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return git::before_rebase_starts(Err(anyhow::anyhow!(
            "Internal error: `{bad}` is not a full object name"
        )));
    }
    let git_dir = git::before_rebase_starts(git::absolute_git_dir(workdir))?;
    halt_on_empty(workdir, &git_dir, upstream, todo_content, protected)
}

/// Run the todo with `--empty=stop` and carry it past every empty replay that
/// is not `protected` (Spec 004).
fn halt_on_empty(
    workdir: &Path,
    git_dir: &Path,
    upstream: Option<&str>,
    todo_content: &str,
    protected: git::Protected<'_>,
) -> Result<RebaseOutcome> {
    git::carry_past_known_stops(
        workdir,
        git_dir,
        protected,
        None,
        run_rebase_with_empty(
            workdir,
            git_dir,
            upstream,
            todo_content,
            git::empty_stop_value(),
        )?,
    )
}

/// The commits a todo marks `edit` — the ones a caller drives and must not
/// lose — as abbreviated as the todo spells them.
fn edited_commits(todo_content: &str) -> Vec<String> {
    todo_content
        .lines()
        .filter_map(|line| line.strip_prefix("edit "))
        .filter_map(|rest| rest.split_whitespace().next())
        .map(str::to_string)
        .collect()
}

/// Refuse before the rebase starts if the todo carries no `edit` for
/// `expect_stop`.
///
/// A commit outside the graph — an upstream commit, a stale SHA, a branch loom
/// does not manage — leaves the todo with nothing to stop at, and the rebase
/// runs to the end with no stop to verify. `Weave::edit_commit` reports that
/// directly; this reads the todo text because `build_and_run_linear_edit`
/// hand-builds one without a graph.
fn ensure_todo_edits(edited: &[String], expect_stop: Oid) -> Result<()> {
    let full = expect_stop.to_string();
    // Whatever length `core.abbrev` gives the todo, git chose it to be
    // unambiguous in this repository, so a shared prefix is this commit.
    let marked = edited
        .iter()
        .any(|hash| !hash.is_empty() && full.starts_with(hash.as_str()));

    if marked {
        return Ok(());
    }
    Err(not_in_the_weave(expect_stop))
}

/// The target is not among the commits a rewrite can reach.
pub fn not_in_the_weave(oid: Oid) -> anyhow::Error {
    anyhow::anyhow!(
        "Commit `{}` is not one of the commits loom rewrites — nothing was rewritten\n\
         If history moved, the SHA may be stale — run `loom` to see the current commits",
        git::short_hash(&oid.to_string())
    )
}

/// The subcommand git runs a loom executable with as its sequence editor
/// (`git::loom_exe_path`): every executable has to answer it.
pub const SEQUENCE_EDITOR: &str = "internal-write-todo";

/// Execute a weave-based rebase, writing the todo to a temp file and running
/// `git rebase` with `internal-write-todo` as the sequence editor.
///
/// `upstream` is passed as git's `<upstream>` argument verbatim — no `^` suffix
/// — so commits after it up to HEAD are rebased; `None` means `--root`.
///
/// Returns `Paused` when it stopped at an `edit` the todo asked for and
/// `Stopped` when it stopped part-way. Does NOT abort. A commit whose changes
/// the new base already has is dropped by the sequencer, and a conflict
/// `rerere` already resolved is carried past (see
/// [`git::continue_rerere_stops`]).
pub fn run_rebase(
    workdir: &Path,
    upstream: Option<&str>,
    todo_content: &str,
) -> Result<RebaseOutcome> {
    // Tagged: a caller's undo must know this failure rewrote nothing.
    let git_dir = git::before_rebase_starts(git::absolute_git_dir(workdir))?;
    let outcome = run_rebase_with_empty(workdir, &git_dir, upstream, todo_content, "drop")?;
    git::continue_rerere_stops(workdir, &git_dir, None, outcome)
}

/// [`run_rebase`] with git's `--empty` mode chosen: `stop` reports a commit
/// that replayed empty instead of dropping it (see [`git::carry_past_known_stops`]).
///
/// `git_dir` is resolved by the caller before this starts: failing afterwards
/// would strand a resumable command's state file with its rebase already done.
fn run_rebase_with_empty(
    workdir: &Path,
    git_dir: &Path,
    upstream: Option<&str>,
    todo_content: &str,
    empty: &str,
) -> Result<RebaseOutcome> {
    use std::io::Write;
    use std::time::Instant;

    use crate::core::trace_log;

    // Everything up to the spawn below is pre-flight, and its failures are
    // tagged so a caller's undo knows nothing was rewritten.
    let prepared = git::before_rebase_starts((|| {
        // Neither way this rebase moves a branch ref goes through git's check
        // against moving a branch checked out in another worktree, so do it
        // here, before anything is rewritten.
        git::ensure_not_checked_out_elsewhere(
            workdir,
            git_dir,
            &rewritten_branches(workdir, todo_content),
        )?;
        // The autostash would refuse to reset over it and leave the rebase
        // half-made (Spec 004).
        git::refuse_staged_deletions_on_disk(workdir)?;

        let self_exe = git::loom_exe_path()?;

        let mut temp_file = tempfile::NamedTempFile::new()?;
        temp_file.write_all(todo_content.as_bytes())?;
        temp_file.flush()?;
        Ok((self_exe, temp_file.into_temp_path()))
    })())?;
    let (self_exe, temp_path) = prepared;

    let exe_str = self_exe.display().to_string().replace('\\', "/");
    let source_path = temp_path.display().to_string().replace('\\', "/");

    let sequence_editor = format!(
        "{} {} --source {} ",
        shell_escape::unix::escape(exe_str.into()),
        SEQUENCE_EDITOR,
        shell_escape::unix::escape(source_path.into()),
    );

    let upstream_arg = upstream.unwrap_or("--root");
    let empty_arg = format!("--empty={empty}");
    let log_args = format!(
        "rebase --interactive --autostash --keep-empty {empty_arg} --no-autosquash --rebase-merges --update-refs {upstream_arg}"
    );

    let mut cmd = process::command("git");
    cmd.current_dir(workdir)
        .args(crate::git::FORCED_CONFIG)
        .args([
            "rebase",
            "--interactive",
            "--autostash",
            "--keep-empty",
            &empty_arg,
            "--no-autosquash",
            "--rebase-merges",
            "--update-refs",
        ])
        .env("GIT_SEQUENCE_EDITOR", sequence_editor)
        // Suppress the editor for new merge commits (no -C in the todo), keeping
        // the default "Merge branch '...'" message. Does not affect the user's
        // shell when the rebase pauses at `edit`.
        .env("GIT_EDITOR", "true");

    match upstream {
        Some(oid) => {
            cmd.arg(oid);
        }
        None => {
            cmd.arg("--root");
        }
    }

    git::snapshot_mtimes(workdir, upstream);
    let start = Instant::now();
    let output = cmd.output()?;
    let duration_ms = start.elapsed().as_millis();
    let stderr = String::from_utf8_lossy(&output.stderr);
    trace_log::log_command(
        "git",
        &log_args,
        duration_ms,
        output.status.success(),
        &stderr,
    );
    // Read the original git todo from sidecar file (if handle_write_todo saved it)
    let sidecar = temp_path.with_extension("original");
    if let Ok(original_todo) = std::fs::read_to_string(&sidecar) {
        let filtered: String = original_todo
            .lines()
            .filter(|line| !line.starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n");
        trace_log::annotate("original git todo", &filtered);
        let _ = std::fs::remove_file(&sidecar);
    }

    trace_log::annotate("generated todo", todo_content);

    // Clean up the temp file. Don't abort the rebase here; callers decide
    // whether to abort (out-of-scope) or pause (resumable).
    let _ = temp_path.close();

    let result = if output.status.success() {
        Ok(())
    } else {
        Err(anyhow::anyhow!("git rebase failed"))
    };
    git::rebase_outcome(git_dir, result)
}

/// Branches this rebase will move: every `update-ref refs/heads/<name>` line in
/// the todo, plus HEAD's own branch, which moves when the rebase completes.
pub fn rewritten_branches(workdir: &Path, todo: &str) -> Vec<String> {
    let mut branches: Vec<String> = todo
        .lines()
        .filter_map(|line| line.trim().strip_prefix("update-ref refs/heads/"))
        .map(str::to_string)
        .collect();
    if let Ok(current) = git::current_branch(workdir) {
        branches.push(current);
    }
    branches
}

/// OIDs in `limit..head` that have cherry-pick equivalents in `head..upstream`.
///
/// From `git cherry <upstream> <head> <limit>`, whose `- <sha>` lines mark
/// them. O(feature commits), and it shares git's own patch-ID logic, so
/// `diff.algorithm` stays consistent.
fn cherry_pick_equivalents(
    workdir: &Path,
    upstream: &Oid,
    head: &Oid,
    limit: &Oid,
) -> Option<HashSet<Oid>> {
    let stdout = git::run_git_stdout(
        workdir,
        &[
            "cherry",
            &upstream.to_string(),
            &head.to_string(),
            &limit.to_string(),
        ],
    )
    .ok()?;

    Some(
        stdout
            .lines()
            .filter_map(|line| {
                line.strip_prefix("- ")
                    .and_then(|sha| Oid::from_str(sha.trim()).ok())
            })
            .collect(),
    )
}

#[cfg(test)]
#[path = "weave_test.rs"]
mod tests;
