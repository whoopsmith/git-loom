use crate::core::test_helpers::TestRepo;

/// base → A1 (a) → B1 (b), woven as one section, and base → C1 (c) woven
/// beside it. `b` tracks `origin/b`.
fn stacked_repo() -> TestRepo {
    let test_repo = TestRepo::new_with_remote();
    let base = test_repo
        .find_remote_branch_target("origin/main")
        .to_string();

    test_repo.create_branch_at("a", &base);
    test_repo.switch_branch("a");
    let a1 = test_repo.commit("A1", "a1.txt");
    test_repo.create_branch_at("b", &a1.to_string());
    test_repo.switch_branch("b");
    test_repo.commit("B1", "b1.txt");
    test_repo.create_branch_at("c", &base);
    test_repo.switch_branch("c");
    test_repo.commit("C1", "c1.txt");

    test_repo.switch_branch("integration");
    test_repo.merge_no_ff("b");
    test_repo.merge_no_ff("c");
    test_repo.set_config("branch.b.remote", "origin");
    test_repo.set_config("branch.b.merge", "refs/heads/b");
    test_repo
}

fn run(test_repo: &TestRepo, branch: &str, onto: Option<&str>) -> anyhow::Result<()> {
    test_repo.in_dir(|| super::run(branch.to_string(), onto.map(str::to_string)))
}

fn parent_of(test_repo: &TestRepo, branch: &str) -> git2::Oid {
    let tip = test_repo.get_branch_target(branch);
    test_repo.find_commit(tip).parent_id(0).unwrap()
}

fn config(test_repo: &TestRepo, key: &str) -> String {
    test_repo.repo.config().unwrap().get_string(key).unwrap()
}

#[test]
fn restack_moves_a_branch_onto_another_and_keeps_its_tracking() {
    let test_repo = stacked_repo();

    run(&test_repo, "b", Some("c")).expect("restack b onto c");

    assert_eq!(parent_of(&test_repo, "b"), test_repo.get_branch_target("c"));
    assert_eq!(test_repo.branch_commit_summary("b"), "B1");
    assert_eq!(
        parent_of(&test_repo, "a"),
        test_repo.find_remote_branch_target("origin/main"),
        "a stays on the base"
    );
    assert_eq!(config(&test_repo, "branch.b.remote"), "origin");
    assert_eq!(config(&test_repo, "branch.b.merge"), "refs/heads/b");
    let head = test_repo.head_commit();
    assert_eq!(head.parent_count(), 2);
    let mut merged: Vec<git2::Oid> = vec![head.parent_id(1).unwrap()];
    merged.push(
        test_repo
            .find_commit(head.parent_id(0).unwrap())
            .parent_id(1)
            .unwrap(),
    );
    merged.sort();
    let mut expected = vec![
        test_repo.get_branch_target("a"),
        test_repo.get_branch_target("b"),
    ];
    expected.sort();
    assert_eq!(merged, expected, "one merge for a, one for the c-b stack");
}

#[test]
fn restack_carries_the_layers_above() {
    let test_repo = stacked_repo();

    run(&test_repo, "a", Some("c")).expect("restack a onto c");

    assert_eq!(parent_of(&test_repo, "a"), test_repo.get_branch_target("c"));
    assert_eq!(parent_of(&test_repo, "b"), test_repo.get_branch_target("a"));
    assert_eq!(test_repo.head_commit().parent_count(), 2);
    assert_eq!(
        test_repo.head_commit().parent_id(1).unwrap(),
        test_repo.get_branch_target("b"),
        "the stack is one section, merged once"
    );
}

#[test]
fn restack_without_on_moves_back_onto_the_base() {
    let test_repo = stacked_repo();
    let base = test_repo.find_remote_branch_target("origin/main");

    run(&test_repo, "b", None).expect("restack b onto the base");

    assert_eq!(parent_of(&test_repo, "b"), base);
    assert_eq!(parent_of(&test_repo, "a"), base);
    assert_eq!(config(&test_repo, "branch.b.merge"), "refs/heads/b");
    assert!(test_repo.read_file("a1.txt").contains("A1"));
}

#[test]
fn restack_under_an_inner_target_keeps_its_layers_above() {
    let test_repo = stacked_repo();

    run(&test_repo, "c", Some("a")).expect("restack c onto inner a");

    assert_eq!(parent_of(&test_repo, "c"), test_repo.get_branch_target("a"));
    assert_eq!(parent_of(&test_repo, "b"), test_repo.get_branch_target("c"));
}

#[test]
fn restack_refuses_a_target_that_moves_with_it() {
    let test_repo = stacked_repo();
    let head = test_repo.head_oid();

    let err = run(&test_repo, "a", Some("b")).unwrap_err().to_string();

    assert!(err.contains("which moves with it"), "{err}");
    assert_eq!(test_repo.head_oid(), head, "nothing rewritten");
}

#[test]
fn restack_refuses_a_branch_already_there() {
    let test_repo = stacked_repo();

    let on_base = run(&test_repo, "a", None).unwrap_err().to_string();
    let on_a = run(&test_repo, "b", Some("a")).unwrap_err().to_string();

    assert!(on_base.contains("already sits on the base"), "{on_base}");
    assert!(on_a.contains("already sits on `a`"), "{on_a}");
}

#[test]
fn restack_refuses_a_target_that_is_not_woven() {
    let test_repo = stacked_repo();

    let err = run(&test_repo, "b", Some("main")).unwrap_err().to_string();

    assert!(err.contains("not woven"), "{err}");
}

#[test]
fn restack_conflict_pauses_and_abort_keeps_staged_work() {
    // base → A1 (a) → B1 (b), where B1 edits the file A1 creates, so B1
    // cannot replay on the base.
    let test_repo = TestRepo::new_with_remote();
    let base = test_repo
        .find_remote_branch_target("origin/main")
        .to_string();
    test_repo.create_branch_at("b", &base);
    test_repo.switch_branch("b");
    let a1 = test_repo.commit("A1", "shared.txt");
    test_repo.create_branch_at("a", &a1.to_string());
    test_repo.commit("B1", "shared.txt");
    test_repo.switch_branch("integration");
    test_repo.merge_no_ff("b");
    test_repo.write_file("staged.txt", "staged");
    test_repo.stage_files(&["staged.txt"]);
    let head = test_repo.head_oid();
    let b = test_repo.get_branch_target("b");

    run(&test_repo, "b", None).expect("a conflict pauses");

    assert!(crate::git::rebase_is_in_progress(test_repo.repo.path()));
    abort(&test_repo);
    assert_eq!(test_repo.head_oid(), head);
    assert_eq!(test_repo.get_branch_target("b"), b);
    let staged = crate::git::diff_cached(&test_repo.workdir()).unwrap();
    assert!(staged.contains("staged.txt"), "{staged}");
}

/// Own `a` (A1, A2 and the commits in `extra`) with `a-too` at its tip and
/// `n` (N1) stacked on it, woven over foreign `x` (T1). A3, the first of
/// `extra`, and T1 both create `shared.txt`, resolved in the merge of `n`.
/// Leaves a staged and an untracked file behind.
fn conflicting_stack(extra: &[&str]) -> TestRepo {
    let test_repo = TestRepo::new_with_remote();
    let base = test_repo.find_remote_branch_target("origin/main");
    test_repo.branch_with_commits("x", base, &["T1"]);
    test_repo.create_branch_at("a", &base.to_string());
    test_repo.switch_branch("a");
    // Give x its own content in the file A3 writes too.
    test_repo.switch_branch("x");
    test_repo.commit("T2", "shared.txt");
    test_repo.switch_branch("a");
    test_repo.commit("A1", "a1.txt");
    test_repo.commit("A2", "a2.txt");
    for message in extra {
        test_repo.commit(message, "shared.txt");
    }
    let tip = test_repo.head_oid().to_string();
    test_repo.create_branch_at("a-too", &tip);
    test_repo.create_branch_at("n", &tip);
    test_repo.switch_branch("n");
    test_repo.commit("N1", "n1.txt");
    test_repo.switch_branch("integration");
    crate::core::foreign::mark(&test_repo.workdir(), "x").unwrap();
    test_repo.merge_no_ff("x");
    merge_resolving(&test_repo, "n");
    test_repo.write_file("staged.txt", "staged");
    test_repo.stage_files(&["staged.txt"]);
    test_repo.write_file("untracked.txt", "untracked");
    test_repo
}

fn merge_resolving(test_repo: &TestRepo, branch: &str) {
    let workdir = test_repo.workdir();
    let outcome = crate::git::merge_no_ff(&workdir, test_repo.repo.path(), branch).unwrap();
    assert!(matches!(outcome, crate::git::MergeOutcome::Stopped));
    resolve(test_repo, "woven");
    crate::git::continue_merge(&workdir, test_repo.repo.path()).unwrap();
}

fn resolve(test_repo: &TestRepo, content: &str) {
    test_repo.write_file("shared.txt", content);
    test_repo.stage_files(&["shared.txt"]);
}

fn resume(test_repo: &TestRepo) {
    crate::resume::continue_cmd(&test_repo.workdir(), test_repo.repo.path()).expect("continue");
}

fn abort(test_repo: &TestRepo) {
    crate::resume::abort_cmd(&test_repo.workdir(), test_repo.repo.path()).expect("abort");
}

fn refs(test_repo: &TestRepo) -> Vec<git2::Oid> {
    let mut oids = vec![test_repo.head_oid()];
    for name in ["a", "a-too", "n", "x"] {
        oids.push(test_repo.get_branch_target(name));
    }
    oids
}

fn paused(test_repo: &TestRepo) -> bool {
    let git_dir = test_repo.repo.path();
    let rebasing = crate::git::rebase_is_in_progress(git_dir);
    assert_eq!(rebasing, git_dir.join("loom").join("state.json").exists());
    rebasing
}

fn assert_moved_onto_x(test_repo: &TestRepo, x: git2::Oid) {
    let a = test_repo.get_branch_target("a");
    assert_eq!(test_repo.get_branch_target("x"), x, "x is not rewritten");
    assert!(crate::core::foreign::is_foreign(&test_repo.repo, "x"));
    assert!(crate::core::repo::contains(&test_repo.repo, a, x).unwrap());
    assert_eq!(test_repo.get_branch_target("a-too"), a);
    assert_eq!(parent_of(test_repo, "n"), a);
    assert_eq!(
        test_repo.head_commit().parent_id(1).unwrap(),
        test_repo.get_branch_target("n")
    );
    let staged = crate::git::diff_cached(&test_repo.workdir()).unwrap();
    assert!(staged.contains("staged.txt"), "{staged}");
    assert_eq!(test_repo.read_file("untracked.txt"), "untracked");
}

#[test]
fn restack_conflict_continues_onto_the_foreign_branch() {
    let test_repo = conflicting_stack(&["A3"]);
    let x = test_repo.get_branch_target("x");

    run(&test_repo, "a", Some("x")).expect("a conflict pauses");

    assert!(paused(&test_repo));
    resolve(&test_repo, "resolved");
    resume(&test_repo);
    assert!(!paused(&test_repo));
    assert_moved_onto_x(&test_repo, x);
    assert_eq!(test_repo.read_file("shared.txt"), "resolved");
}

#[test]
fn restack_conflict_abort_restores_everything() {
    let test_repo = conflicting_stack(&["A3"]);
    let before = refs(&test_repo);

    run(&test_repo, "a", Some("x")).expect("a conflict pauses");
    assert!(paused(&test_repo));
    abort(&test_repo);

    assert!(!paused(&test_repo));
    assert_eq!(refs(&test_repo), before);
    assert!(crate::core::foreign::is_foreign(&test_repo.repo, "x"));
    let staged = crate::git::diff_cached(&test_repo.workdir()).unwrap();
    assert!(staged.contains("staged.txt"), "{staged}");
    assert_eq!(test_repo.read_file("untracked.txt"), "untracked");
}

#[test]
fn restack_continue_after_git_rebase_abort_is_refused() {
    let test_repo = conflicting_stack(&["A3"]);
    let before = refs(&test_repo);
    run(&test_repo, "a", Some("x")).expect("a conflict pauses");
    crate::git::rebase_abort(&test_repo.workdir()).unwrap();

    let err = crate::resume::continue_cmd(&test_repo.workdir(), test_repo.repo.path())
        .unwrap_err()
        .to_string();

    assert!(err.contains("has not landed"), "{err}");
    assert_eq!(refs(&test_repo), before);
    assert!(
        test_repo
            .repo
            .path()
            .join("loom")
            .join("state.json")
            .exists()
    );
    abort(&test_repo);
    assert_eq!(refs(&test_repo), before);
}

#[test]
fn restack_pauses_again_on_a_second_conflict() {
    let test_repo = conflicting_stack(&["A3", "A4"]);
    let x = test_repo.get_branch_target("x");

    run(&test_repo, "a", Some("x")).expect("first conflict pauses");
    resolve(&test_repo, "first");
    resume(&test_repo);
    assert!(paused(&test_repo), "A4 conflicts too");
    resolve(&test_repo, "second");
    resume(&test_repo);

    assert!(!paused(&test_repo));
    assert_moved_onto_x(&test_repo, x);
    assert_eq!(test_repo.read_file("shared.txt"), "second");
}

#[test]
fn restack_conflict_in_a_remade_integration_merge_continues() {
    let test_repo = TestRepo::new_with_remote();
    let base = test_repo.find_remote_branch_target("origin/main");
    test_repo.branch_with_commits("c", base, &["C1"]);
    for (name, message) in [("p", "P1"), ("q", "Q1")] {
        test_repo.create_branch_at(name, &base.to_string());
        test_repo.switch_branch(name);
        test_repo.commit(message, "shared.txt");
    }
    test_repo.switch_branch("integration");
    test_repo.merge_no_ff("c");
    test_repo.merge_no_ff("p");
    merge_resolving(&test_repo, "q");

    run(&test_repo, "q", Some("c")).expect("a conflict pauses");

    assert!(paused(&test_repo));
    resolve(&test_repo, "again");
    resume(&test_repo);
    assert!(!paused(&test_repo));
    assert_eq!(parent_of(&test_repo, "q"), test_repo.get_branch_target("c"));
    // The moved stack merges where `c` did, so `p`'s merge is the one re-made
    // over it.
    assert_eq!(
        test_repo.head_commit().parent_id(1).unwrap(),
        test_repo.get_branch_target("p")
    );
    assert_eq!(test_repo.read_file("shared.txt"), "again");
}
