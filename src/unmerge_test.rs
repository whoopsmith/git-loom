use crate::core::repo;
use crate::core::test_helpers::TestRepo;

/// Unmerging a woven branch removes it from integration but keeps the ref.
#[test]
fn unmerge_removes_branch_from_integration() {
    let test_repo = TestRepo::new_with_remote();
    test_repo.commit("A1", "a1.txt");
    test_repo.commit("A2", "a2.txt");
    let a2_oid = test_repo.head_oid();

    // Create and weave feature-a
    test_repo
        .in_dir(|| crate::branch::run(Some("feature-a".to_string()), Some(a2_oid.to_string())))
        .unwrap();

    // Verify it's woven (HEAD is a merge commit)
    assert_eq!(test_repo.head_commit().parent_count(), 2);

    // Unmerge it
    test_repo
        .in_dir(|| super::run(Some("feature-a".to_string()), false))
        .unwrap();

    // Branch ref should still exist
    assert!(test_repo.branch_exists("feature-a"));

    // feature-a should not be in the woven branches list
    let info = repo::gather_repo_info(&test_repo.repo, false, 1).unwrap();
    let branch_names: Vec<&str> = info.branches.iter().map(|b| b.name.as_str()).collect();
    assert!(
        !branch_names.contains(&"feature-a"),
        "feature-a should not be in integration branches after unmerge, got: {:?}",
        branch_names
    );
}

/// When replaying integration commits on top of the merge-base after removing a
/// woven branch, a conflict can occur if those commits depended on the branch's
/// content.  The unmerge pauses, and `loom abort` returns to before it.
///
/// Conflict setup: feature-a creates `shared.txt`; integration commit B modifies
/// it.  Unmerging feature-a requires replaying B on the merge-base (which has no
/// `shared.txt`) → delete/modify conflict.
#[test]
fn unmerge_conflict_pauses_and_aborts() {
    let test_repo = TestRepo::new_with_remote();

    // feature-a creates shared.txt
    let a_oid = test_repo.commit("from-a", "shared.txt");
    test_repo
        .in_dir(|| crate::branch::run(Some("feature-a".to_string()), Some(a_oid.to_string())))
        .unwrap();

    // Integration commit B modifies shared.txt — its diff expects "from-a" as
    // context, which will be absent when replayed on the merge-base.
    test_repo.write_file("shared.txt", "from-b");
    test_repo.stage_files(&["shared.txt"]);
    test_repo.commit_staged("Commit B");

    let head = test_repo.head_oid();

    test_repo
        .in_dir(|| super::run(Some("feature-a".to_string()), false))
        .expect("a conflict pauses");

    let git_dir = test_repo.repo.path();
    assert!(crate::git::rebase_is_in_progress(git_dir));
    crate::resume::abort_cmd(&test_repo.workdir(), git_dir).unwrap();
    assert!(!crate::git::rebase_is_in_progress(git_dir));
    assert!(!git_dir.join("loom").join("state.json").exists());
    assert_eq!(test_repo.head_oid(), head);
}

/// Two refs at one woven tip share a section, which takes both out: the
/// question and the message used to name one.
#[test]
fn unmerge_names_the_co_located_branches_leaving_with_it() {
    use crate::core::ui::{self, Answer, PromptKind, Request};

    let test_repo = TestRepo::new_with_remote();
    test_repo.commit("A1", "a1.txt");
    let a2_oid = test_repo.commit("A2", "a2.txt");
    test_repo
        .in_dir(|| crate::branch::run(Some("feature-a".to_string()), Some(a2_oid.to_string())))
        .unwrap();
    let tip = test_repo
        .repo
        .find_branch("feature-a", git2::BranchType::Local)
        .unwrap()
        .get()
        .target()
        .unwrap();
    test_repo.create_branch_at("feature-b", &tip.to_string());

    // Under `ui`, a branch passed in is confirmed: the question names both.
    let (question, success) = test_repo.in_dir(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            ui::install(tx, ui::test_words);
            let result = super::run(Some("feature-b".to_string()), false);
            ui::uninstall();
            result
        });
        let (mut question, mut success) = (String::new(), String::new());
        for request in rx {
            match request {
                Request::Prompt {
                    kind: PromptKind::Confirm,
                    prompt,
                    reply,
                    ..
                } => {
                    question = prompt;
                    reply.send(Some(Answer::Bool(true))).unwrap();
                }
                Request::Message { text, .. } => success = text,
                _ => {}
            }
        }
        worker.join().unwrap().unwrap();
        (question, success)
    });

    assert_eq!(
        question,
        "Unmerge `feature-b` and `feature-a`?\n\
         They are at the same commit, so they leave together\n\
         Their commits leave the integration branch; the branches keep them, so merging them again brings them back"
    );
    assert_eq!(
        success,
        "Unmerged `feature-b` and `feature-a` from integration branch"
    );
    assert!(test_repo.branch_exists("feature-a"));
    assert!(test_repo.branch_exists("feature-b"));
    let info = repo::gather_repo_info(&test_repo.repo, false, 1).unwrap();
    assert!(info.branches.is_empty());
}

/// Picking `feature-a` in the menu says nothing of `feature-b`, which leaves
/// with it.
#[test]
fn a_picked_branch_taking_others_with_it_is_confirmed() {
    use crate::core::ui::{self, Answer, PromptKind, Request};

    let test_repo = TestRepo::new_with_remote();
    test_repo.commit("A1", "a1.txt");
    let a2_oid = test_repo.commit("A2", "a2.txt");
    test_repo
        .in_dir(|| crate::branch::run(Some("feature-a".to_string()), Some(a2_oid.to_string())))
        .unwrap();
    let tip = test_repo
        .repo
        .find_branch("feature-a", git2::BranchType::Local)
        .unwrap()
        .get()
        .target()
        .unwrap();
    test_repo.create_branch_at("feature-b", &tip.to_string());

    let kinds = test_repo.in_dir(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            ui::install(tx, ui::test_words);
            let result = super::run(None, false);
            ui::uninstall();
            result
        });
        let mut kinds = Vec::new();
        for request in rx {
            if let Request::Prompt { kind, reply, .. } = request {
                let answer = match kind {
                    PromptKind::Confirm => Answer::Bool(true),
                    _ => Answer::Text("feature-a".into()),
                };
                kinds.push(kind);
                reply.send(Some(answer)).unwrap();
            }
        }
        worker.join().unwrap().unwrap();
        kinds
    });

    assert!(
        matches!(
            kinds.as_slice(),
            [PromptKind::Select { .. }, PromptKind::Confirm]
        ),
        "{kinds:?}"
    );
    let info = repo::gather_repo_info(&test_repo.repo, false, 1).unwrap();
    assert!(info.branches.is_empty());
}

#[test]
fn name_list_joins_with_and() {
    let names = |n: &[&str]| super::name_list(&n.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    assert_eq!(names(&["a"]), "`a`");
    assert_eq!(names(&["a", "b"]), "`a` and `b`");
    assert_eq!(names(&["a", "b", "c"]), "`a`, `b` and `c`");
}

/// `lo`'s commits are `hi`'s too: they can only leave once `hi` has. `lo2`
/// shares `lo`'s tip, which must not read as co-located with it.
#[test]
fn unmerge_refuses_a_stacked_branch_until_its_outer_one_is_out() {
    let test_repo = TestRepo::new_with_remote();
    let base_oid = test_repo.find_remote_branch_target("origin/main");
    test_repo.create_branch_at("hi", &base_oid.to_string());
    test_repo.switch_branch("hi");
    let lo_tip = test_repo.commit("L1", "l1.txt");
    test_repo.commit("H1", "h1.txt");
    test_repo.switch_branch("integration");
    test_repo.create_branch_at("lo", &lo_tip.to_string());
    test_repo.create_branch_at("lo2", &lo_tip.to_string());
    test_repo
        .in_dir(|| crate::merge::run(Some("hi".to_string()), false))
        .unwrap();

    for name in ["lo", "lo2"] {
        let err = test_repo
            .in_dir(|| super::run(Some(name.to_string()), false))
            .unwrap_err();
        assert!(err.to_string().contains("stacked under `hi`"), "{err}");
    }

    test_repo
        .in_dir(|| super::run(Some("hi".to_string()), false))
        .unwrap();
    let info = repo::gather_repo_info(&test_repo.repo, false, 1).unwrap();
    let mut names: Vec<&str> = info.branches.iter().map(|b| b.name.as_str()).collect();
    names.sort();
    assert_eq!(names, ["lo", "lo2"]);
}

#[test]
fn the_picker_leaves_out_stacked_branches() {
    use crate::core::ui::{self, PromptKind, Request};

    let test_repo = TestRepo::new_with_remote();
    let base_oid = test_repo.find_remote_branch_target("origin/main");
    test_repo.create_branch_at("hi", &base_oid.to_string());
    test_repo.switch_branch("hi");
    let lo_tip = test_repo.commit("L1", "l1.txt");
    test_repo.commit("H1", "h1.txt");
    test_repo.switch_branch("integration");
    test_repo.create_branch_at("lo", &lo_tip.to_string());
    test_repo
        .in_dir(|| crate::merge::run(Some("hi".to_string()), false))
        .unwrap();

    let kinds = test_repo.in_dir(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            ui::install(tx, ui::test_words);
            let result = super::run(None, false);
            ui::uninstall();
            result
        });
        let mut kinds = Vec::new();
        for request in rx {
            if let Request::Prompt { kind, reply, .. } = request {
                kinds.push(kind);
                reply.send(None).unwrap();
            }
        }
        assert!(worker.join().unwrap().is_err(), "cancelled");
        kinds
    });

    assert_eq!(
        kinds,
        [PromptKind::Select {
            items: vec!["hi".to_string()],
            allow_other: false
        }]
    );
}

/// Unmerging a branch that isn't woven should error.
#[test]
fn unmerge_non_woven_branch_errors() {
    let test_repo = TestRepo::new_with_remote();
    test_repo.commit("A1", "a1.txt");

    // Create a branch at merge-base (not woven, just a ref)
    let base_oid = test_repo.find_remote_branch_target("origin/main");
    test_repo.create_branch_at("feature-a", &base_oid.to_string());

    let result = test_repo.in_dir(|| super::run(Some("feature-a".to_string()), false));

    assert!(result.is_err());
}

/// Picking in unmerge's own menu is the choice: a pick that takes no other
/// branch with it is not confirmed again.
#[test]
fn a_branch_picked_in_the_menu_is_not_confirmed_again() {
    use crate::core::ui::{self, Answer, PromptKind, Request};

    let test_repo = TestRepo::new_with_remote();
    test_repo.commit("A1", "a1.txt");
    let a2_oid = test_repo.commit("A2", "a2.txt");
    test_repo
        .in_dir(|| crate::branch::run(Some("feature-a".to_string()), Some(a2_oid.to_string())))
        .unwrap();

    let kinds = test_repo.in_dir(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            ui::install(tx, ui::test_words);
            let result = super::run(None, false);
            ui::uninstall();
            result
        });
        let mut kinds = Vec::new();
        for request in rx {
            if let Request::Prompt { kind, reply, .. } = request {
                kinds.push(kind);
                reply.send(Some(Answer::Text("feature-a".into()))).unwrap();
            }
        }
        worker.join().unwrap().unwrap();
        kinds
    });

    assert!(
        matches!(kinds.as_slice(), [PromptKind::Select { .. }]),
        "{kinds:?}"
    );
    let info = repo::gather_repo_info(&test_repo.repo, false, 1).unwrap();
    assert!(info.branches.is_empty());
}

#[test]
fn unmerge_clears_the_foreign_mark() {
    let test_repo = TestRepo::new_with_remote();
    let base = test_repo.find_remote_branch_target("origin/main");
    test_repo.create_branch_at("theirs", &base.to_string());
    test_repo.switch_branch("theirs");
    test_repo.commit("T1", "t1.txt");
    test_repo.switch_branch("integration");
    crate::core::foreign::mark(&test_repo.workdir(), "theirs").unwrap();
    test_repo.merge_no_ff("theirs");

    test_repo
        .in_dir(|| super::run(Some("theirs".to_string()), false))
        .unwrap();

    assert!(!crate::core::foreign::is_foreign(&test_repo.repo, "theirs"));
}

/// `unmerge a-mine`, an own ref at foreign `theirs`'s tip, takes the
/// foreign section out, and `y-mine` stacked on it moves to the base.
#[test]
fn unmerge_of_an_own_ref_at_a_foreign_tip_moves_the_own_stack_on_it() {
    let test_repo = TestRepo::new_with_remote();
    let base = test_repo.find_remote_branch_target("origin/main");
    let theirs = test_repo.branch_with_commits("theirs", base, &["T1"]);
    test_repo.create_branch_at("a-mine", &theirs.to_string());
    test_repo.branch_with_commits("y-mine", theirs, &["Y1"]);
    crate::core::foreign::mark(&test_repo.workdir(), "theirs").unwrap();
    test_repo.merge_no_ff("y-mine");

    test_repo
        .in_dir(|| super::run(Some("a-mine".to_string()), true))
        .unwrap();

    let head = test_repo.head_oid();
    let y_mine = test_repo.get_branch_target("y-mine");
    assert!(!crate::core::repo::contains(&test_repo.repo, head, theirs).unwrap());
    assert!(crate::core::repo::contains(&test_repo.repo, head, y_mine).unwrap());
    assert_eq!(test_repo.find_commit(y_mine).parent_id(0).unwrap(), base);
    assert!(!crate::core::foreign::is_foreign(&test_repo.repo, "theirs"));
}

/// Two own siblings on foreign `theirs` and a layer on one of them:
///
/// ```text
/// base ── T1 (theirs) ─┬─ Y1 (y-mine) ── Z1 (z-mine)
///                      └─ W1 (w-mine)
/// ```
#[test]
fn unmerge_of_a_foreign_branch_moves_every_own_layer_on_it_to_the_base() {
    let test_repo = TestRepo::new_with_remote();
    let base = test_repo.find_remote_branch_target("origin/main");
    let theirs = test_repo.branch_with_commits("theirs", base, &["T1"]);
    let y1 = test_repo.branch_with_commits("y-mine", theirs, &["Y1"]);
    test_repo.branch_with_commits("z-mine", y1, &["Z1"]);
    test_repo.branch_with_commits("w-mine", theirs, &["W1"]);
    crate::core::foreign::mark(&test_repo.workdir(), "theirs").unwrap();
    test_repo.merge_no_ff("z-mine");
    test_repo.merge_no_ff("w-mine");

    test_repo
        .in_dir(|| super::run(Some("theirs".to_string()), true))
        .unwrap();

    let head = test_repo.head_oid();
    let tip = |name: &str| test_repo.get_branch_target(name);
    let parent = |name: &str| test_repo.find_commit(tip(name)).parent_id(0).unwrap();
    assert!(!crate::core::repo::contains(&test_repo.repo, head, theirs).unwrap());
    assert_eq!(tip("theirs"), theirs);
    assert_eq!(parent("y-mine"), base);
    assert_eq!(parent("z-mine"), tip("y-mine"));
    assert_eq!(parent("w-mine"), base);
    for name in ["z-mine", "w-mine"] {
        assert!(crate::core::repo::contains(&test_repo.repo, head, tip(name)).unwrap());
    }
    assert!(!crate::core::foreign::is_foreign(&test_repo.repo, "theirs"));
}

/// Y1 changes T1's file, so it cannot replay without T1: the unmerge pauses,
/// and the mark stays until it is finished.
fn paused_foreign_unmerge() -> (TestRepo, git2::Oid, git2::Oid) {
    let test_repo = TestRepo::new_with_remote();
    let base = test_repo.find_remote_branch_target("origin/main");
    let theirs = test_repo.branch_with_commits("theirs", base, &["T1"]);
    test_repo.create_branch_at("y-mine", &theirs.to_string());
    test_repo.switch_branch("y-mine");
    let y1 = test_repo.commit("Y1", "T1.txt");
    test_repo.switch_branch("integration");
    crate::core::foreign::mark(&test_repo.workdir(), "theirs").unwrap();
    test_repo.merge_no_ff("y-mine");
    let head = test_repo.head_oid();

    test_repo
        .in_dir(|| super::run(Some("theirs".to_string()), true))
        .expect("a conflict pauses");

    assert!(crate::git::rebase_is_in_progress(test_repo.repo.path()));
    assert!(crate::core::foreign::is_foreign(&test_repo.repo, "theirs"));
    (test_repo, head, y1)
}

#[test]
fn unmerge_conflict_abort_keeps_the_foreign_branch_woven_and_marked() {
    let (test_repo, head, y1) = paused_foreign_unmerge();

    crate::resume::abort_cmd(&test_repo.workdir(), test_repo.repo.path()).unwrap();

    assert_eq!(test_repo.head_oid(), head);
    assert_eq!(test_repo.get_branch_target("y-mine"), y1);
    assert!(crate::core::foreign::is_foreign(&test_repo.repo, "theirs"));
}

#[test]
fn unmerge_continue_after_git_rebase_abort_is_refused_and_keeps_the_mark() {
    let (test_repo, head, y1) = paused_foreign_unmerge();
    let (workdir, git_dir) = (test_repo.workdir(), test_repo.repo.path());
    crate::git::rebase_abort(&workdir).unwrap();

    let err = crate::resume::continue_cmd(&workdir, git_dir)
        .unwrap_err()
        .to_string();

    assert!(err.contains("has not landed"), "{err}");
    assert_eq!(test_repo.head_oid(), head);
    assert_eq!(test_repo.get_branch_target("y-mine"), y1);
    assert!(crate::core::foreign::is_foreign(&test_repo.repo, "theirs"));
    assert!(git_dir.join("loom").join("state.json").exists());
    crate::resume::abort_cmd(&workdir, git_dir).unwrap();
    assert_eq!(test_repo.head_oid(), head);
}

#[test]
fn unmerge_conflict_continue_moves_the_stack_and_clears_the_mark() {
    let (test_repo, _, _) = paused_foreign_unmerge();
    test_repo.write_file("T1.txt", "resolved");
    test_repo.stage_files(&["T1.txt"]);

    crate::resume::continue_cmd(&test_repo.workdir(), test_repo.repo.path()).unwrap();

    let base = test_repo.find_remote_branch_target("origin/main");
    let y = test_repo.get_branch_target("y-mine");
    assert!(!crate::git::rebase_is_in_progress(test_repo.repo.path()));
    assert_eq!(test_repo.find_commit(y).parent_id(0).unwrap(), base);
    assert!(!crate::core::foreign::is_foreign(&test_repo.repo, "theirs"));
}

/// A colleague's stack with a second foreign branch on its middle one, and
/// an own branch there too:
///
/// ```text
/// base ── P0 (p0) ── P1 (p1) ─┬─ P4 (p4)
///                             └─ M1 (mine)
/// ```
///
/// `p4`'s merge holds P1, so `unmerge p1` is refused until `p4` is out.
#[test]
fn unmerge_of_a_foreign_branch_with_a_foreign_branch_stacked_on_it_is_refused() {
    let test_repo = TestRepo::new_with_remote();
    let base = test_repo.find_remote_branch_target("origin/main");
    let p0 = test_repo.branch_with_commits("p0", base, &["P0"]);
    let p1 = test_repo.branch_with_commits("p1", p0, &["P1"]);
    test_repo.branch_with_commits("p4", p1, &["P4"]);
    test_repo.branch_with_commits("mine", p1, &["M1"]);
    for name in ["p0", "p1", "p4"] {
        crate::core::foreign::mark(&test_repo.workdir(), name).unwrap();
    }
    test_repo.merge_no_ff("p0");
    test_repo.merge_no_ff("mine");
    test_repo.merge_no_ff("p4");
    let refs = || -> Vec<(String, git2::Oid)> {
        let mut refs: Vec<(String, git2::Oid)> = test_repo
            .repo
            .references()
            .unwrap()
            .map(|r| r.unwrap())
            .filter_map(|r| Some((r.name().ok()?.to_string(), r.target()?)))
            .collect();
        refs.sort();
        refs
    };
    let head = test_repo.head_oid();
    let before = refs();

    let err = test_repo
        .in_dir(|| super::run(Some("p1".to_string()), true))
        .unwrap_err()
        .to_string();

    assert_eq!(
        err,
        "Cannot unmerge `p1`: foreign branch `p4` is stacked on it\nUnmerge `p4` first"
    );
    assert_eq!(test_repo.head_oid(), head);
    assert_eq!(refs(), before);
    for name in ["p0", "p1", "p4"] {
        assert!(crate::core::foreign::is_foreign(&test_repo.repo, name));
    }

    for name in ["p4", "p1"] {
        test_repo
            .in_dir(|| super::run(Some(name.to_string()), true))
            .unwrap();
    }
    let head = test_repo.head_oid();
    let mine = test_repo.get_branch_target("mine");
    assert!(!crate::core::repo::contains(&test_repo.repo, head, p1).unwrap());
    assert!(crate::core::repo::contains(&test_repo.repo, head, mine).unwrap());
    assert!(crate::core::foreign::is_foreign(&test_repo.repo, "p0"));
}

/// `theirs` merged at T1, then again at T2 once its ref moved on.
fn foreign_merged_twice() -> (TestRepo, git2::Oid) {
    let test_repo = TestRepo::new_with_remote();
    let base = test_repo.find_remote_branch_target("origin/main");
    let first = test_repo.branch_with_commits("theirs", base, &["T1"]);
    crate::core::foreign::mark(&test_repo.workdir(), "theirs").unwrap();
    test_repo.merge_no_ff("theirs");
    let second = test_repo.branch_with_commits("scratch", first, &["T2"]);
    test_repo
        .repo
        .reference("refs/heads/theirs", second, true, "test")
        .unwrap();
    test_repo
        .repo
        .find_branch("scratch", git2::BranchType::Local)
        .unwrap()
        .delete()
        .unwrap();
    test_repo.merge_no_ff("theirs");
    (test_repo, first)
}

#[test]
fn unmerge_of_a_foreign_branch_takes_every_merge_of_it_out() {
    let (test_repo, first) = foreign_merged_twice();

    test_repo
        .in_dir(|| super::run(Some("theirs".to_string()), false))
        .unwrap();

    let head = test_repo.head_oid();
    assert!(!crate::core::repo::contains(&test_repo.repo, head, first).unwrap());
    assert!(test_repo.branch_exists("theirs"));
}

/// `theirs` moved on past its merged tip: the pin is still named after it.
#[test]
fn unmerge_takes_out_a_foreign_branch_moved_on_past_its_merged_tip() {
    let test_repo = TestRepo::new_with_remote();
    let base = test_repo.find_remote_branch_target("origin/main");
    let tip = test_repo.branch_with_commits("theirs", base, &["T1"]);
    crate::core::foreign::mark(&test_repo.workdir(), "theirs").unwrap();
    test_repo.merge_no_ff("theirs");
    test_repo.switch_branch("theirs");
    let moved = test_repo.commit("T2", "t2.txt");
    test_repo.switch_branch("integration");

    test_repo
        .in_dir(|| super::run(Some("theirs".to_string()), false))
        .unwrap();

    let head = test_repo.head_oid();
    assert!(!crate::core::repo::contains(&test_repo.repo, head, tip).unwrap());
    assert_eq!(test_repo.get_branch_target("theirs"), moved);
    assert!(!crate::core::foreign::is_foreign(&test_repo.repo, "theirs"));
}

/// The ref left T2 for the published T1: unmerging would take out the only
/// thing holding T2, until the ref holds it again.
#[test]
fn unmerge_of_a_foreign_branch_is_refused_while_its_pin_holds_more_than_its_ref() {
    let test_repo = TestRepo::new_with_remote();
    let [_, t2] = test_repo.foreign_pin_ahead_of_its_ref();
    let head = test_repo.head_oid();

    let err = test_repo
        .in_dir(|| super::run(Some("theirs".to_string()), false))
        .unwrap_err()
        .to_string();

    let short = crate::git::short_hash(&t2.to_string()).to_string();
    assert!(
        err.starts_with(&format!(
            "Foreign branch `theirs`'s merged tip {short} holds 1 commit no remote branch holds"
        )),
        "{err}"
    );
    assert_eq!(test_repo.head_oid(), head);
    assert!(crate::core::foreign::is_foreign(&test_repo.repo, "theirs"));

    crate::git::run_git(
        &test_repo.workdir(),
        &["branch", "-f", "theirs", &t2.to_string()],
    )
    .unwrap();
    test_repo
        .in_dir(|| super::run(Some("theirs".to_string()), false))
        .unwrap();
    assert!(!crate::core::repo::contains(&test_repo.repo, test_repo.head_oid(), t2).unwrap());
    assert_eq!(test_repo.get_branch_target("theirs"), t2);
}
