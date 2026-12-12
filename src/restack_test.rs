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
fn restack_conflict_rolls_back_and_keeps_staged_work() {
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

    assert!(run(&test_repo, "b", None).is_err());

    assert_eq!(test_repo.head_oid(), head);
    assert_eq!(test_repo.get_branch_target("b"), b);
    let staged = crate::git::diff_cached(&test_repo.workdir()).unwrap();
    assert!(staged.contains("staged.txt"), "{staged}");
}
