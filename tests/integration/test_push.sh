#!/usr/bin/env bash
# Integration tests for: gl push
set -euo pipefail
source "$(dirname "$0")/helpers.sh"

remote_has()    { git -C "$TMPROOT/remote.git" rev-parse --verify "refs/heads/$1" > /dev/null 2>&1; }
remote_oid()    { git -C "$TMPROOT/remote.git" rev-parse "refs/heads/$1"; }

# Install stdin as the bare remote's pre-receive hook. The global config may
# point core.hooksPath elsewhere; aim it back at the remote.
remote_pre_receive() {
    git -C "$TMPROOT/remote.git" config core.hooksPath "$TMPROOT/remote.git/hooks"
    cat > "$TMPROOT/remote.git/hooks/pre-receive"
    chmod +x "$TMPROOT/remote.git/hooks/pre-receive"
}

# b (B1) stacked on a (A1), woven as one merge with a's tip inside b's
# section — the shape loom itself produces; x (X1) independent and woven.
# Single-commit branches keep PR creation from prompting for a title.
build_stack() {
    setup_repo_with_remote
    create_feature_branch "b"
    switch_to b
    commit_file "A1" "a1.txt"
    git -C "$WORK" branch a
    commit_file "B1" "b1.txt"
    switch_to integration
    weave_branch "b"

    create_feature_branch "x"
    switch_to x
    commit_file "X1" "x1.txt"
    switch_to integration
    weave_branch "x"
    git -C "$WORK" config loom.remoteType plain
}

# ── PRECONDITIONS ─────────────────────────────────────────────────────────────

describe "precond: no woven branches"
setup_repo_with_remote
gl_capture push
assert_exit_fail "$CODE" "precond_no_branches"
assert_contains "$OUT" "No woven branches to push" "precond_no_branches_msg"

describe "precond: hidden branches are never pushed"
build_stack
git -C "$WORK" branch -m a local-a
gl_capture push local-a
assert_exit_fail "$CODE" "precond_hidden_self"
assert_contains "$OUT" "local-a is hidden" "precond_hidden_self_msg"
gl_capture push b
assert_exit_fail "$CODE" "precond_hidden_parent"
assert_contains "$OUT" "b is stacked on hidden branch local-a" "precond_hidden_parent_msg"
remote_has local-a && fail "hidden: local-a should not be on the remote"
remote_has b && fail "hidden: b should not be on the remote"
gl_capture push x
assert_exit_ok "$CODE" "precond_hidden_other_ok"

describe "precond: every branch hidden"
build_stack
for name in a b x; do
    git -C "$WORK" branch -m "$name" "local-$name"
done
gl_capture push
assert_exit_fail "$CODE" "precond_all_hidden"
assert_contains "$OUT" "Every woven branch is hidden" "precond_all_hidden_msg"

describe "precond: branch not woven"
build_stack
git -C "$WORK" branch stray
gl_capture push stray
assert_exit_fail "$CODE" "precond_not_woven"
assert_contains "$OUT" "not woven" "precond_not_woven_msg"

# ── PLAIN REMOTE ──────────────────────────────────────────────────────────────

describe "a lone branch is pushed on its own"
build_stack
gl_capture push x
assert_exit_ok "$CODE" "lone_ok"
assert_contains "$OUT" 'Pushed x to origin' "lone_msg"
remote_has x || fail "lone: x should be on the remote"
remote_has a && fail "lone: a should not be on the remote"
remote_has b && fail "lone: b should not be on the remote"

describe "a stacked branch is pushed with its downstack"
build_stack
gl_capture push b
assert_exit_ok "$CODE" "downstack_ok"
assert_contains "$OUT" 'Pushed a, b to origin' "downstack_msg"
assert_eq "$(remote_oid a)" "$(branch_oid a)" "downstack_a_oid"
assert_eq "$(remote_oid b)" "$(branch_oid b)" "downstack_b_oid"
remote_has x && fail "downstack: x should not be on the remote"
assert_not_contains "$OUT" "Not pushed" "downstack_no_hint"

describe "a never-pushed upper branch is only hinted"
build_stack
gl_capture push a
assert_exit_ok "$CODE" "hint_ok"
assert_contains "$OUT" 'Pushed a to origin' "hint_msg"
assert_contains "$OUT" 'Not pushed above a: b' "hint_unpublished"
assert_contains "$OUT" "loom push b" "hint_command"
remote_has b && fail "hint: b should not be on the remote"

describe "a stale published upper branch is re-pushed with a lower one"
build_stack
gl push b > /dev/null
b_before="$(remote_oid b)"
a1_sid="$(commit_sid_from_status "A1")"
gl reword "$a1_sid" -m "A1 reworded" > /dev/null
assert_ne "$(branch_oid b)" "$b_before" "republish_b_rewritten_locally"
gl_capture push a
assert_exit_ok "$CODE" "republish_ok"
assert_contains "$OUT" 'Pushed a to origin' "republish_msg"
assert_contains "$OUT" 'Re-pushed above a: b' "republish_hint"
assert_eq "$(remote_oid a)" "$(branch_oid a)" "republish_a_oid"
assert_eq "$(remote_oid b)" "$(branch_oid b)" "republish_b_oid"

describe "an undetected remote type is asked about, saving nothing unanswered"
build_stack
git -C "$WORK" config --unset loom.remoteType
gl_capture --agent push x
assert_eq "10" "$CODE" "remote_type_menu_exit"
assert_contains "$OUT" '"status":"needs_input"' "remote_type_menu_status"
assert_contains "$OUT" "Which kind of remote is" "remote_type_menu_prompt"
for forge in GitHub GitLab "Azure DevOps" Gerrit "Plain Git"; do
    assert_contains "$OUT" "$forge" "remote_type_menu_lists_$forge"
done
assert_contains "$OUT" "git config loom.remoteType" "remote_type_menu_hint"
remote_has x && fail "remote_type_menu: x should not be on the remote"
git -C "$WORK" config --get loom.remoteType && fail "remote_type_menu: nothing should be saved"

describe "a detected remote type is saved"
build_stack
git -C "$WORK" config --unset loom.remoteType
git -C "$WORK" remote set-url origin "https://github.com/owner/repo.git"
git -C "$WORK" remote set-url --push origin "$TMPROOT/remote.git"
gl_capture push x --no-pr
assert_exit_ok "$CODE" "remote_type_saved_ok"
assert_eq "github" "$(git -C "$WORK" config --get loom.remoteType)" "remote_type_saved"

describe "agent mode reports a plain push as JSON"
build_stack
gl_capture_json --agent push a
assert_exit_ok "$CODE" "agent_plain_ok"
assert_contains "$(json_line)" '"push":{"remote":"origin","forge":"plain","pushed":["a"],"not_pushed":["b"]}' "agent_plain_json"

describe "--title is refused where no PR takes it"
build_stack
gl_capture push x --title "T"
assert_exit_fail "$CODE" "title_plain_fails"
assert_contains "$OUT" "--title names a pull request" "title_plain_msg"
remote_has x && fail "title_plain: x should not be on the remote"
gl_capture push x --no-pr --title "T"
assert_eq "2" "$CODE" "title_no_pr_conflicts"

describe "--draft is refused on a plain remote, which has nothing to mark"
gl_capture push x --draft
assert_exit_fail "$CODE" "draft_plain_fails"
assert_contains "$OUT" "--draft marks a pull request" "draft_plain_msg"
remote_has x && fail "draft_plain: x should not be on the remote"
gl_capture push x --no-pr --draft
assert_eq "2" "$CODE" "draft_no_pr_conflicts"

describe "--no-pr pushes the downstack too"
build_stack
gl_capture push b --no-pr
assert_exit_ok "$CODE" "nopr_ok"
assert_eq "$(remote_oid a)" "$(branch_oid a)" "nopr_a_oid"
assert_eq "$(remote_oid b)" "$(branch_oid b)" "nopr_b_oid"

describe "a remote whose name holds a / is pushed to"
build_stack
git -C "$WORK" remote rename origin team/fork
gl_capture push x
assert_exit_ok "$CODE" "slash_remote_ok"
assert_contains "$OUT" 'Pushed x to team/fork' "slash_remote_msg"
remote_has x || fail "slash_remote: x should be on the remote"

describe "a local upstream pushes to loom.pushRemote, which it needs"
build_stack
git -C "$WORK" branch -q -u "$BASE_BRANCH" integration
gl_capture_json --agent push
assert_eq "1" "$CODE" "local_upstream_refused_before_picking"
assert_contains "$(json_line)" "loom.pushRemote" "local_upstream_refused_before_picking_msg"
gl_capture push x
assert_exit_fail "$CODE" "local_upstream_refused"
assert_contains "$OUT" "loom.pushRemote" "local_upstream_refused_msg"
remote_has x && fail "local_upstream: x should not be on the remote yet"
git -C "$WORK" config loom.pushRemote origin
gl_capture push x
assert_exit_ok "$CODE" "local_upstream_ok"
assert_contains "$OUT" 'Pushed x to origin' "local_upstream_msg"
remote_has x || fail "local_upstream: x should be on the remote"

describe "a per-invocation loom.pushRemote is honored"
build_stack
git -C "$WORK" branch -q -u "$BASE_BRANCH" integration
GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=loom.pushRemote GIT_CONFIG_VALUE_0=origin \
    gl_capture push x
assert_exit_ok "$CODE" "push_remote_override_ok"
assert_contains "$OUT" 'Pushed x to origin' "push_remote_override_msg"
remote_has x || fail "push_remote_override: x should be on the remote"

# ── WHAT IS NO LAYER ──────────────────────────────────────────────────────────

# Another worktree's integration branch at the commit x starts from, tracking a
# release branch that stands there too.
# Checked out in $TMPROOT/other.
release_integration() {
    git -C "$WORK" push -q origin "origin/$BASE_BRANCH:refs/heads/release"
    git -C "$WORK" fetch -q
    git -C "$WORK" worktree add -q --track -b "$1" "$TMPROOT/other" origin/release
}

describe "a branch on the commit the stack starts from is not pushed"
build_stack
release_integration 0-integration
git -C "$WORK" branch -q --no-track 0-backup "origin/$BASE_BRANCH"
git -C "$WORK" branch -q --no-track local-notes "origin/$BASE_BRANCH"
gl_capture push x
assert_exit_ok "$CODE" "base_lone_ok"
assert_contains "$OUT" 'Pushed x to origin' "base_lone_msg"
gl_capture push b
assert_exit_ok "$CODE" "base_stack_ok"
assert_contains "$OUT" 'Pushed a, b to origin' "base_stack_msg"
for name in 0-integration 0-backup local-notes; do
    remote_has "$name" && fail "base: $name should not be on the remote"
done
assert_eq "$(git -C "$WORK" config branch.0-integration.merge)" "refs/heads/release" "base_tracking_kept"

describe "a colleague's branch moved back to the base keeps its remote commits"
build_stack
git -C "$WORK" switch -q -c 0-theirs "origin/$BASE_BRANCH"
commit_file "T1" "t1.txt"
git -C "$WORK" push -q -u origin 0-theirs
theirs="$(branch_oid 0-theirs)"
git -C "$WORK" reset -q --hard "origin/$BASE_BRANCH"
switch_to integration
gl_capture push x
assert_exit_ok "$CODE" "base_theirs_ok"
assert_eq "$(remote_oid 0-theirs)" "$theirs" "base_theirs_untouched"

describe "pushing a branch on the base re-pushes nothing above it"
build_stack
gl push b > /dev/null
b_before="$(remote_oid b)"
gl reword "$(commit_sid_from_status "A1")" -m "A1 reworded" > /dev/null
git -C "$WORK" branch -q --no-track empty "origin/$BASE_BRANCH"
gl_capture push empty
assert_exit_ok "$CODE" "base_requested_ok"
assert_contains "$OUT" 'Pushed empty to origin' "base_requested_msg"
assert_eq "$(remote_oid b)" "$b_before" "base_requested_leaves_b"

# Do what the hint says to drop branch $1.
set_aside() {
    git -C "$WORK" tag "$1-kept" "refs/heads/$1"
    git -C "$WORK" branch -q -D "$1"
}

describe "a lower layer several names share is refused, whatever was pushed"
for extra in 0-next zz-next; do
    for pushed in "" a "$extra"; do
        build_stack
        git -C "$WORK" branch -q --no-track "$extra" a
        [[ -n "$pushed" ]] && git -C "$WORK" push -q -u origin "$pushed"
        kept="$(branch_oid "$extra")"
        gl_capture push b
        assert_exit_fail "$CODE" "shared_${extra}_${pushed}_refused"
        assert_contains "$OUT" "Cannot tell which branch b is stacked on" "shared_${extra}_${pushed}_msg"
        assert_contains "$OUT" "If it is a, run git tag $extra-kept refs/heads/$extra && git branch -D $extra" "shared_${extra}_${pushed}_hint"
        assert_contains "$OUT" "If it is $extra, run git tag a-kept refs/heads/a && git branch -D a" "shared_${extra}_${pushed}_other_hint"
        remote_has b && fail "shared: b should not be on the remote"
        set_aside "$extra"
        gl_capture push b
        assert_exit_ok "$CODE" "shared_${extra}_${pushed}_hint_works"
        assert_contains "$OUT" 'Pushed a, b to origin' "shared_${extra}_${pushed}_pushed"
        # The commit kept leaves the stack behind as it moves on.
        echo "A2" > "$WORK/a2.txt"
        git -C "$WORK" add a2.txt
        gl commit -b a -m "A2" > /dev/null
        gl reword "$(commit_sid_from_status "A1")" -m "A1 reworded" > /dev/null
        for name in a b; do
            gl_capture push "$name"
            assert_exit_ok "$CODE" "shared_${extra}_${pushed}_next_push_${name}"
        done
        assert_eq "$(git -C "$WORK" rev-parse "$extra-kept")" "$kept" "shared_${extra}_${pushed}_kept"
        assert_eq "$(remote_oid b)" "$(branch_oid b)" "shared_${extra}_${pushed}_b_oid"
        [[ "$pushed" == "$extra" ]] || ! remote_has "$extra" || fail "shared: $extra should not be on the remote"
    done
done

describe "a second name checked out in a worktree is said where"
build_stack
git -C "$WORK" worktree add -q --no-track -b 0-next "$TMPROOT/other" a
gl_capture push b
assert_exit_fail "$CODE" "shared_held_refused"
assert_contains "$OUT" "If it is a, first switch the worktree at" "shared_held_msg"
assert_not_contains "$OUT" "branch -D 0-next" "shared_held_no_command"
git -C "$TMPROOT/other" switch -q --detach
set_aside 0-next
gl_capture push b
assert_exit_ok "$CODE" "shared_held_hint_works"

describe "hidden commits never go out under another name"
for name in 0-visible zz-visible; do
    build_stack
    git -C "$WORK" branch -q -m a local-a
    git -C "$WORK" branch -q --no-track "$name" local-a
    gl_capture push b
    assert_exit_fail "$CODE" "hidden_beside_${name}_refused"
    assert_contains "$OUT" "b is stacked on hidden branch local-a" "hidden_beside_${name}_msg"
    remote_has "$name" && fail "hidden_beside: $name should not be on the remote"
    remote_has b && fail "hidden_beside: b should not be on the remote"
done

describe "hidden commits stay in when their branch tracks the weave's own base"
build_stack
git -C "$WORK" branch -q -m a local-a
git -C "$WORK" branch -q --set-upstream-to "origin/$BASE_BRANCH" local-a
gl_capture push b
assert_exit_fail "$CODE" "hidden_on_base_refused"
assert_contains "$OUT" "b is stacked on hidden branch local-a" "hidden_on_base_msg"
remote_has b && fail "hidden_on_base: b should not be on the remote"

describe "a colleague's branch beside yours is not overwritten after an update"
build_stack
git -C "$WORK" branch -q --no-track theirs a
git -C "$WORK" push -q -u origin theirs
theirs="$(branch_oid theirs)"
git clone -q "$TMPROOT/remote.git" "$TMPROOT/colleague" 2> /dev/null
git -C "$TMPROOT/colleague" config user.email "test@test.com"
git -C "$TMPROOT/colleague" config user.name "Test"
commit_file_in "$TMPROOT/colleague" "N1" "n1.txt"
git -C "$TMPROOT/colleague" push -q
gl update > /dev/null
assert_ne "$(branch_oid theirs)" "$theirs" "beside_theirs_rebased_locally"
gl_capture push b
assert_exit_fail "$CODE" "beside_theirs_refused"
assert_eq "$(remote_oid theirs)" "$theirs" "beside_theirs_untouched"

describe "a real lower branch beside one gone from the remote is not left out"
build_stack
git -C "$WORK" branch -q --no-track zz-old a
git -C "$WORK" push -q -u origin zz-old
git -C "$TMPROOT/remote.git" update-ref -d refs/heads/zz-old
git -C "$WORK" fetch -q --prune
gl_capture push b
assert_exit_fail "$CODE" "beside_gone_refused"
assert_contains "$OUT" "Cannot tell which branch b is stacked on: a, zz-old" "beside_gone_msg"

describe "a push stops below an upper commit with several names, and says what is stale"
build_stack
gl branch c --on b > /dev/null
echo "C1" > "$WORK/c1.txt"
git -C "$WORK" add c1.txt
gl commit -b c -m "C1" > /dev/null
gl push c > /dev/null
b_before="$(remote_oid b)"
c_before="$(remote_oid c)"
gl reword "$(commit_sid_from_status "A1")" -m "A1 reworded" > /dev/null
git -C "$WORK" branch -q --no-track b9 b
gl_capture push a
assert_exit_ok "$CODE" "upper_shared_ok"
assert_contains "$OUT" 'Pushed a to origin' "upper_shared_pushed"
assert_contains "$OUT" 'Nothing pushed from b, b9 up' "upper_shared_msg"
assert_contains "$OUT" 'Out of step with the remote now: b, c' "upper_shared_stale"
assert_eq "$(remote_oid b)" "$b_before" "upper_shared_b_untouched"
assert_eq "$(remote_oid c)" "$c_before" "upper_shared_c_untouched"

describe "an upper branch on another remote is not created on this one"
build_stack
git clone -q --bare "$TMPROOT/remote.git" "$TMPROOT/fork.git"
git -C "$WORK" remote add fork "$TMPROOT/fork.git"
gl push b > /dev/null
gl reword "$(commit_sid_from_status "A1")" -m "A1 reworded" > /dev/null
git -C "$WORK" config loom.pushRemote fork
gl_capture push a
assert_exit_ok "$CODE" "other_remote_ok"
assert_contains "$OUT" 'Nothing pushed from b up: it tracks origin/b' "other_remote_msg"
git -C "$TMPROOT/fork.git" rev-parse -q --verify refs/heads/b > /dev/null && fail "other_remote: b should not be on the fork"

# Someone else adds a commit to branch $1 on the remote.
colleague_pushes_to() {
    git clone -q -b "$1" "$TMPROOT/remote.git" "$TMPROOT/colleague"
    git -C "$TMPROOT/colleague" config user.email "test@test.com"
    git -C "$TMPROOT/colleague" config user.name "Test"
    commit_file_in "$TMPROOT/colleague" "T1" "t1.txt"
    git -C "$TMPROOT/colleague" push -q
}

describe "a lower branch that moved on the remote is named, and no force offered"
build_stack
gl push a > /dev/null
colleague_pushes_to a
for fetched in no yes; do
    gl_capture push b
    assert_exit_fail "$CODE" "lower_moved_${fetched}_refused"
    assert_contains "$OUT" "a moved on the remote" "lower_moved_${fetched}_msg"
    assert_contains "$OUT" "loom update" "lower_moved_${fetched}_update"
    assert_not_contains "$OUT" "push b -f" "lower_moved_${fetched}_no_force"
    gl update > /dev/null
    assert_eq "$(git -C "$WORK" log --format=%s a..origin/a)" "T1" "lower_moved_${fetched}_log_shows_it"
done

describe "the named branch is offered a force only once its new commits are here"
build_stack
gl push x > /dev/null
colleague_pushes_to x
gl_capture push x
assert_exit_fail "$CODE" "named_moved_refused"
assert_not_contains "$OUT" "push x -f" "named_moved_no_force"
git -C "$WORK" fetch -q
gl_capture push x
assert_exit_fail "$CODE" "named_fetched_refused"
assert_contains "$OUT" "git log x..origin/x" "named_fetched_look"
assert_contains "$OUT" "loom push x -f" "named_fetched_force"

describe "an integration branch below is refused, and its hints work"
build_stack
release_integration other-integration
git -C "$TMPROOT/other" reset -q --hard a
git -C "$WORK" branch -q -D a
for config in simple upstream; do
    git -C "$WORK" config push.default "$config"
    gl_capture push b
    assert_exit_fail "$CODE" "integration_below_${config}_refused"
    assert_contains "$OUT" "tracks origin/release as an integration branch does" "integration_below_${config}_msg"
    assert_contains "$OUT" "switch that worktree to another branch first, then move the stack off" "integration_below_${config}_hint"
    remote_has b && fail "integration_below: b should not be on the remote"
done
git -C "$WORK" config push.default simple
git -C "$TMPROOT/other" switch -q --detach
gl restack b > /dev/null
gl_capture push b
assert_exit_ok "$CODE" "integration_below_hint_works"
assert_contains "$OUT" 'Pushed b to origin' "integration_below_pushed"
remote_has other-integration && fail "integration_below: other-integration should not be on the remote"

describe "the restack hint waits for a worktree that has the upper branch"
build_stack
release_integration other-integration
git -C "$TMPROOT/other" reset -q --hard a
git -C "$WORK" branch -q -D a
git -C "$TMPROOT/other" switch -q b
gl_capture push b
assert_exit_fail "$CODE" "upper_held_refused"
assert_contains "$OUT" "b is checked out at" "upper_held_msg"

describe "a stack moves off an integration branch no worktree has checked out"
build_stack
release_integration other-integration
git -C "$TMPROOT/other" reset -q --hard a
git -C "$WORK" branch -q -D a
git -C "$WORK" worktree remove "$TMPROOT/other"
gl_capture push b
assert_exit_fail "$CODE" "integration_below_free_refused"
assert_contains "$OUT" "loom restack b" "integration_below_free_hint"
gl_capture restack b
assert_exit_ok "$CODE" "integration_below_restack_ok"
gl_capture push b
assert_exit_ok "$CODE" "integration_below_free_hint_works"
assert_contains "$OUT" 'Pushed b to origin' "integration_below_free_pushed"
assert_eq "$(git -C "$WORK" log --format=%s "origin/$BASE_BRANCH..origin/b")" "B1" "integration_below_only_b"
remote_has other-integration && fail "integration_below: other-integration should not be on the remote"

describe "a renamed branch below is pushed under its new name once detached"
build_stack
gl push a > /dev/null
git -C "$WORK" branch -q -m a renamed
gl_capture push b
assert_exit_fail "$CODE" "renamed_below_refused"
assert_contains "$OUT" "git branch --unset-upstream renamed" "renamed_below_hint"
git -C "$WORK" branch --unset-upstream renamed
gl_capture push b
assert_exit_ok "$CODE" "renamed_below_hint_works"
assert_contains "$OUT" 'Pushed renamed, b to origin' "renamed_below_msg"

describe "an integration branch whose upstream is gone is still refused"
build_stack
release_integration other-integration
git -C "$TMPROOT/other" reset -q --hard a
git -C "$WORK" branch -q -D a
git -C "$TMPROOT/remote.git" update-ref -d refs/heads/release
git -C "$WORK" fetch -q --prune
gl_capture push b
assert_exit_fail "$CODE" "integration_gone_refused"
assert_contains "$OUT" "tracks origin/release as an integration branch does" "integration_gone_msg"
remote_has b && fail "integration_gone: b should not be on the remote"

describe "an integration branch above is named, not pushed"
build_stack
release_integration other-integration
git -C "$TMPROOT/other" reset -q --hard b
git -C "$WORK" branch -q -D b
gl_capture push a
assert_exit_ok "$CODE" "integration_above_ok"
assert_contains "$OUT" "Nothing pushed from other-integration up: it tracks origin/release" "integration_above_named"
remote_has other-integration && fail "integration_above: other-integration should not be on the remote"

describe "a branch tracking a local one was never pushed"
build_stack
git -C "$WORK" branch -q --set-upstream-to a b
gl_capture push a
assert_exit_ok "$CODE" "local_upstream_ok"
assert_contains "$OUT" 'Nothing pushed from b up: it tracks the local branch a' "local_upstream_msg"
assert_contains "$OUT" 'loom push b' "local_upstream_hint"
remote_has b && fail "local_upstream: b should not be on the remote"

describe "push.default=upstream sends no branch to a local one it tracks"
for tracked in x a; do
    build_stack
    git -C "$WORK" config push.default upstream
    git -C "$WORK" branch -q -f "$BASE_BRANCH" "origin/$BASE_BRANCH"
    git -C "$WORK" branch -q --set-upstream-to "$BASE_BRANCH" "$tracked"
    base_before="$(remote_oid "$BASE_BRANCH")"
    [[ "$tracked" == x ]] && top=x || top=b
    gl_capture push "$top"
    assert_exit_ok "$CODE" "default_local_${tracked}_ok"
    assert_eq "$(remote_oid "$BASE_BRANCH")" "$base_before" "default_local_${tracked}_base_untouched"
    assert_eq "$(remote_oid "$tracked")" "$(branch_oid "$tracked")" "default_local_${tracked}_pushed"
done

describe "a push git's config sends to a base branch is refused"
for how in upstream refspec; do
    build_stack
    release_integration other-integration
    git -C "$WORK" branch -q --set-upstream-to origin/release integration
    if [[ "$how" == upstream ]]; then
        git -C "$WORK" config push.default upstream
        git -C "$WORK" branch -q --set-upstream-to "origin/$BASE_BRANCH" x
        # The remote's default branch, not the one the weave is on.
        git -C "$WORK" symbolic-ref refs/remotes/origin/HEAD "refs/remotes/origin/$BASE_BRANCH"
    else
        git -C "$WORK" config remote.origin.push 'refs/heads/x:refs/heads/release'
    fi
    base_before="$(remote_oid "$BASE_BRANCH")"
    release_before="$(remote_oid release)"
    gl_capture push x
    assert_exit_fail "$CODE" "to_base_${how}_refused"
    assert_contains "$OUT" "sends it to the base branch" "to_base_${how}_msg"
    assert_eq "$(remote_oid "$BASE_BRANCH")" "$base_before" "to_base_${how}_base_untouched"
    assert_eq "$(remote_oid release)" "$release_before" "to_base_${how}_release_untouched"
done

describe "a stack pushed through a push refspec keeps its layers"
build_stack
git -C "$WORK" config remote.origin.push 'refs/heads/*:refs/heads/me/*'
gl push b > /dev/null
gl_capture push b
assert_exit_ok "$CODE" "refspec_ok"
assert_contains "$OUT" 'Pushed a, b to origin' "refspec_msg"
remote_has me/a || fail "refspec: me/a should be on the remote"

# ── GITLAB (push options checked in the trace of the push) ────────────────────

# Let the bare remote accept push options; the trace of the push records the
# exact `git push` line loom ran, options included.
gitlab_origin() {
    git -C "$TMPROOT/remote.git" config receive.advertisePushOptions true
    git -C "$WORK" config loom.remoteType gitlab
}

describe "gitlab: each layer is pushed with its own merge request target"
build_stack
gitlab_origin
gl_capture push b
assert_exit_ok "$CODE" "gitlab_stack_ok"
assert_contains "$OUT" 'Pushed a, b to origin' "gitlab_stack_pushed"
trace="$(gl trace)"
assert_contains "$trace" "-o merge_request.create -o merge_request.target=$BASE_BRANCH -u origin a" "gitlab_stack_opts_a"
assert_contains "$trace" "-o merge_request.create -o merge_request.target=a -u origin b" "gitlab_stack_opts_b"

describe "gitlab: a re-published upper branch gets no new merge request"
a1_sid="$(commit_sid_from_status "A1")"
gl reword "$a1_sid" -m "A1 reworded" > /dev/null
gl_capture push a
assert_exit_ok "$CODE" "gitlab_republish_ok"
assert_contains "$OUT" 'Pushed a to origin' "gitlab_republish_a"
assert_contains "$OUT" 'Re-pushed above a: b' "gitlab_republish_b"
assert_eq "$(remote_oid b)" "$(branch_oid b)" "gitlab_republish_b_oid"
trace="$(gl trace)"
assert_contains "$trace" "-o merge_request.create -o merge_request.target=$BASE_BRANCH -u origin a" "gitlab_republish_opts_a"
assert_contains "$trace" "-o merge_request.target=a -u origin b" "gitlab_republish_opts_b"
assert_not_contains "$trace" "merge_request.create -o merge_request.target=a -u origin b" "gitlab_republish_no_create"

# Make the bare remote answer like GitLab: an MR link per pushed branch, only
# its create form for one named in $TMPROOT/form-only, and a rejection for one
# named in $TMPROOT/reject.
gitlab_hook() {
    remote_pre_receive <<'HOOK'
#!/usr/bin/env bash
root="$(dirname "$PWD")"
while read -r _ _ ref; do
    branch="${ref#refs/heads/}"
    [[ "$branch" == "$(cat "$root/reject" 2>/dev/null)" ]] && exit 1
    if [[ "$branch" == "$(cat "$root/form-only" 2>/dev/null)" ]]; then
        echo "https://gitlab.example.com/g/r/-/merge_requests/new?merge_request%5Bsource_branch%5D=$branch"
    else
        echo "https://gitlab.example.com/g/r/-/merge_requests/$branch"
    fi
done
HOOK
}

describe "gitlab: a branch new on the remote reads created, a known one updated"
build_stack
gitlab_origin
gitlab_hook
gl_capture push b
assert_exit_ok "$CODE" "gitlab_created_ok"
assert_contains "$OUT" "PR created: https://gitlab.example.com/g/r/-/merge_requests/a" "gitlab_created_a"
assert_contains "$OUT" "PR created: https://gitlab.example.com/g/r/-/merge_requests/b" "gitlab_created_b"
a1_sid="$(commit_sid_from_status "A1")"
gl reword "$a1_sid" -m "A1 reworded" > /dev/null
gl_capture push b
assert_exit_ok "$CODE" "gitlab_updated_ok"
assert_contains "$OUT" "PR updated: https://gitlab.example.com/g/r/-/merge_requests/a" "gitlab_updated_a"
assert_contains "$OUT" "PR updated: https://gitlab.example.com/g/r/-/merge_requests/b" "gitlab_updated_b"

describe "gitlab: a branch GitLab opened no MR for gets its create form"
build_stack
gitlab_origin
gitlab_hook
echo x > "$TMPROOT/form-only"
gl_capture push x
assert_exit_ok "$CODE" "gitlab_form_ok"
assert_contains "$OUT" "PR not created for x: GitLab did not create it" "gitlab_form_reason"
assert_contains "$OUT" "Create it at https://gitlab.example.com/g/r/-/merge_requests/new" "gitlab_form_link"

describe "gitlab: a push failing on an upper layer reports the MRs below it"
build_stack
gitlab_origin
gitlab_hook
echo b > "$TMPROOT/reject"
gl_capture push b
assert_exit_fail "$CODE" "gitlab_partial_fails"
assert_contains "$OUT" "Pushed a to origin" "gitlab_partial_pushed"
assert_contains "$OUT" "PR created: https://gitlab.example.com/g/r/-/merge_requests/a" "gitlab_partial_mr"
remote_has b && fail "gitlab_partial: b should not be on the remote"

describe "gitlab: agent mode reports the push and its MRs as JSON, --title on the named branch"
build_stack
gitlab_origin
gitlab_hook
gl_capture_json --agent push b --title "Add B"
assert_exit_ok "$CODE" "gitlab_agent_ok"
assert_contains "$(json_line)" '"push":{"remote":"origin","forge":"gitlab","pushed":["a","b"],"prs":[{"branch":"a","base":"'"$BASE_BRANCH"'","state":"created","url":"https://gitlab.example.com/g/r/-/merge_requests/a"},{"branch":"b","base":"a","state":"created","url":"https://gitlab.example.com/g/r/-/merge_requests/b"}]}' "gitlab_agent_json"
trace="$(gl trace)"
assert_contains "$trace" "-o merge_request.title=Add B -o merge_request.target=a -u origin b" "gitlab_title_on_b"
assert_not_contains "$trace" "merge_request.title=Add B -o merge_request.target=$BASE_BRANCH" "gitlab_title_not_on_a"

describe "gitlab: --draft marks the named branch's merge request a draft, new or not"
build_stack
gitlab_origin
gitlab_hook
gl_capture push b --draft
assert_exit_ok "$CODE" "gitlab_draft_ok"
assert_contains "$OUT" "PR created: https://gitlab.example.com/g/r/-/merge_requests/a" "gitlab_draft_a_plain"
assert_contains "$OUT" "Draft PR created: https://gitlab.example.com/g/r/-/merge_requests/b" "gitlab_draft_b_draft"
assert_not_contains "$OUT" "Draft PR created: https://gitlab.example.com/g/r/-/merge_requests/a" "gitlab_draft_a_not_draft"
trace="$(gl trace)"
assert_contains "$trace" "-o merge_request.create -o merge_request.draft -o merge_request.target=a -u origin b" "gitlab_draft_on_b"
assert_not_contains "$trace" "merge_request.draft -o merge_request.target=$BASE_BRANCH" "gitlab_draft_not_on_a"
b1_sid="$(commit_sid_from_status "B1")"
gl reword "$b1_sid" -m "B1 reworded" > /dev/null
gl_capture_json --agent push b --draft
assert_exit_ok "$CODE" "gitlab_draft_again_ok"
assert_contains "$(json_line)" '{"branch":"b","base":"a","state":"updated","url":"https://gitlab.example.com/g/r/-/merge_requests/b","draft":true}' "gitlab_draft_agent_json"
assert_contains "$(json_line)" "Marked as draft" "gitlab_draft_marked"

# ── GERRIT (the refspec checked on the bare remote) ───────────────────────────

describe "gerrit: --wip, the alias of --draft, uploads the review as work in progress"
build_stack
git -C "$WORK" config loom.remoteType gerrit
gl_capture push x
assert_exit_ok "$CODE" "gerrit_ready_ok"
assert_contains "$OUT" "Pushed x to origin (Gerrit: refs/for/$BASE_BRANCH)" "gerrit_ready_msg"
assert_eq "$(git -C "$TMPROOT/remote.git" rev-parse "refs/for/$BASE_BRANCH")" "$(branch_oid x)" "gerrit_ready_ref"
gl_capture push x --wip
assert_exit_ok "$CODE" "gerrit_wip_ok"
assert_contains "$OUT" "Pushed x to origin (Gerrit: refs/for/$BASE_BRANCH%wip)" "gerrit_wip_msg"
assert_eq "$(git -C "$TMPROOT/remote.git" rev-parse "refs/for/$BASE_BRANCH%wip")" "$(branch_oid x)" "gerrit_wip_ref"

describe "gerrit: a second name on a lower layer does not stop the review"
build_stack
git -C "$WORK" config loom.remoteType gerrit
git -C "$WORK" branch -q --no-track 0-next a
gl_capture push b
assert_exit_ok "$CODE" "gerrit_unclear_ok"
assert_eq "$(git -C "$TMPROOT/remote.git" rev-parse "refs/for/$BASE_BRANCH")" "$(branch_oid b)" "gerrit_unclear_ref"

# ── GITHUB (gh shim) ──────────────────────────────────────────────────────────
# The shim is a shell script on PATH; Rust's Command cannot spawn one on
# Windows, so these scenarios only run elsewhere.

if [[ "$OSTYPE" == "msys" || "$OSTYPE" == "cygwin" ]]; then
    skipped "github scenarios (Rust cannot spawn the shell gh shim on Windows)"
    pass
fi

# A token in the environment would stop loom from picking a gh account.
unset GH_TOKEN GITHUB_TOKEN

# install_gh_shim, github_origin, gl_gh and gl_gh_capture live in helpers.sh.

describe "github: a stack creates chained PRs and registers the stack"
build_stack
install_gh_shim
github_origin
gl_gh_capture push b
assert_exit_ok "$CODE" "gh_stack_ok"
assert_contains "$OUT" 'Pushed a, b to origin' "gh_stack_pushed"
assert_contains "$OUT" "PR created: https://github.com/owner/repo/pull/1" "gh_stack_pr_a"
assert_contains "$OUT" "PR created: https://github.com/owner/repo/pull/2" "gh_stack_pr_b"
assert_contains "$OUT" "Stack #7 registered with 2 PRs" "gh_stack_registered"
assert_not_contains "$OUT" "api.github.com" "gh_stack_no_api_url"
log="$(cat "$GH_LOG")"
assert_contains "$log" "pr create --head a --base $BASE_BRANCH --repo owner/repo" "gh_stack_create_a"
assert_contains "$log" "pr create --head b --base a --repo owner/repo" "gh_stack_create_b"
assert_contains "$log" "api repos/owner/repo/pulls/1 --jq .stack" "gh_stack_membership"
assert_contains "$log" "api --method POST repos/owner/repo/stacks --input -" "gh_stack_post"
assert_contains "$log" 'STDIN: {"pull_requests":[1,2]}' "gh_stack_body"
assert_not_contains "$log" "pr view" "gh_stack_no_browser"

describe "github: pushing again leaves the complete stack alone"
: > "$GH_LOG"
gl_gh_capture push b
assert_exit_ok "$CODE" "gh_again_ok"
assert_contains "$OUT" "PR updated: https://github.com/owner/repo/pull/1" "gh_again_a"
assert_contains "$OUT" "PR updated: https://github.com/owner/repo/pull/2" "gh_again_b"
assert_contains "$OUT" "Stack #7 already links these 2 PRs" "gh_again_complete"
assert_not_contains "$(cat "$GH_LOG")" "api --method POST" "gh_again_no_post"

describe "github: a PR with the wrong base is retargeted"
echo "2 $BASE_BRANCH" > "$GH_STATE/pr_b"
: > "$GH_LOG"
gl_gh_capture push b
assert_exit_ok "$CODE" "gh_retarget_ok"
assert_contains "$OUT" 'PR updated: https://github.com/owner/repo/pull/2' "gh_retarget_msg"
assert_contains "$OUT" 'Retargeted to a' "gh_retarget_base"
assert_contains "$(cat "$GH_LOG")" "pr edit 2 --repo owner/repo --base a" "gh_retarget_edit"
assert_not_contains "$(cat "$GH_LOG")" "unstack" "gh_retarget_open_stack_kept"

describe "github: a new layer is added to the existing stack"
git -C "$WORK" branch c b
switch_to c
commit_file "C1" "c1.txt"
switch_to integration
weave_branch "c"
: > "$GH_LOG"
gl_gh_capture push c
assert_exit_ok "$CODE" "gh_extend_ok"
assert_contains "$OUT" 'Pushed a, b, c to origin' "gh_extend_pushed"
assert_contains "$OUT" "PR created: https://github.com/owner/repo/pull/3" "gh_extend_pr_c"
assert_contains "$OUT" "Stack #7 extended with 1 PR" "gh_extend_msg"
assert_not_contains "$OUT" "1 PRs" "gh_extend_msg_singular"
log="$(cat "$GH_LOG")"
assert_contains "$log" "pr create --head c --base b --repo owner/repo" "gh_extend_create_c"
assert_contains "$log" "api --method POST repos/owner/repo/stacks/7/add --input -" "gh_extend_post"
assert_contains "$log" 'STDIN: {"pull_requests":[3]}' "gh_extend_body"
assert_not_contains "$log" "pr view" "gh_extend_no_browser"

describe "github: a landed PR leaves the stack before the layer above is retargeted"
# a's PR #1 closed with its branch kept and A1 on the base, as after a rebase-merge.
echo closed > "$GH_STATE/state_1"
touch "$GH_STATE/locked_bases"
git -C "$WORK" remote set-url origin "$TMPROOT/remote.git"
git -C "$WORK" push -q origin "a:$BASE_BRANCH"
gl update -y > /dev/null
github_origin
: > "$GH_LOG"
gl_gh_capture push c
assert_exit_ok "$CODE" "gh_landed_ok"
assert_contains "$OUT" "Pushed b, c to origin" "gh_landed_pushed"
assert_contains "$OUT" "Stack #7 unstacked to retarget #2: #1 is no longer open" "gh_landed_unstacked"
assert_contains "$OUT" "Retargeted to $BASE_BRANCH" "gh_landed_retargeted"
assert_contains "$OUT" "Stack #8 registered with 2 PRs" "gh_landed_registered"
log="$(cat "$GH_LOG")"
assert_contains "$log" "api repos/owner/repo/stacks/7 --jq .pull_requests" "gh_landed_members"
assert_contains "$log" "api --method POST repos/owner/repo/stacks/7/unstack" "gh_landed_unstack"
assert_contains "$log" "pr edit 2 --repo owner/repo --base $BASE_BRANCH" "gh_landed_edit"
assert_contains "$log" 'STDIN: {"pull_requests":[2,3]}' "gh_landed_body"

describe "github: no PR above a branch the push skips is retargeted"
for case in shared renamed integration local hidden; do
    build_stack
    gl branch c --on b > /dev/null
    echo "C1" > "$WORK/c1.txt"
    git -C "$WORK" add c1.txt
    gl commit -b c -m "C1" > /dev/null
    install_gh_shim
    github_origin
    gl_gh push c > /dev/null
    named=b
    case "$case" in
        shared) git -C "$WORK" branch -q --no-track b9 b ;;
        renamed) named=renamed; git -C "$WORK" branch -q -m b renamed ;;
        integration)
            git -C "$WORK" update-ref refs/remotes/origin/release "origin/$BASE_BRANCH"
            git -C "$WORK" branch -q --set-upstream-to origin/release b ;;
        local) git -C "$WORK" branch -q --set-upstream-to a b ;;
        hidden) named=local-b; git -C "$WORK" branch -q -m b local-b ;;
    esac
    c_pr="$(cat "$GH_STATE/pr_c")"
    c_before="$(remote_oid c)"
    gl reword "$(commit_sid_from_status "A1")" -m "A1 reworded" > /dev/null
    gl_gh_capture push a
    assert_exit_ok "$CODE" "github_skip_${case}_ok"
    assert_contains "$OUT" "Nothing pushed from $named" "github_skip_${case}_named"
    assert_contains "$OUT" "Out of step with the remote now:" "github_skip_${case}_stale"
    assert_not_contains "$OUT" "Retargeted" "github_skip_${case}_not_retargeted"
    assert_eq "$(cat "$GH_STATE/pr_c")" "$c_pr" "github_skip_${case}_c_pr"
    assert_eq "$(remote_oid c)" "$c_before" "github_skip_${case}_c_untouched"
done

describe "github: an upstack layer already in sync ends the stack run"
# d on c on b on a, all published without PRs; PRs exist but no stack yet.
# Only d is then rewritten, so `push b` re-publishes d while c stays in
# sync. d targets c, so the stack can only link a and b.
build_stack
install_gh_shim
github_origin
git -C "$WORK" branch c b
switch_to c
commit_file "C1" "c1.txt"
git -C "$WORK" branch d
switch_to d
commit_file "D1" "d1.txt"
switch_to integration
weave_branch "d"
gl_gh push d --no-pr > /dev/null
echo "1 $BASE_BRANCH owner" > "$GH_STATE/pr_a"
echo "2 a owner" > "$GH_STATE/pr_b"
echo "3 b owner" > "$GH_STATE/pr_c"
echo "4 c owner" > "$GH_STATE/pr_d"
d1_sid="$(commit_sid_from_status "D1")"
gl reword "$d1_sid" -m "D1 reworded" > /dev/null
: > "$GH_LOG"
gl_gh_capture push b
assert_exit_ok "$CODE" "gh_gap_ok"
assert_contains "$OUT" 'Re-pushed above b: d' "gh_gap_republished"
assert_contains "$OUT" "Stack #7 registered with 2 PRs" "gh_gap_registered"
assert_contains "$(cat "$GH_LOG")" 'STDIN: {"pull_requests":[1,2]}' "gh_gap_body"

describe "github: a lone branch gets its PR created without a browser"
: > "$GH_LOG"
gl_gh_capture push x
assert_exit_ok "$CODE" "gh_lone_ok"
assert_contains "$OUT" "PR created: https://github.com/owner/repo/pull/5" "gh_lone_created"
assert_contains "$(cat "$GH_LOG")" "pr create --head x --base $BASE_BRANCH --repo owner/repo" "gh_lone_create"
assert_not_contains "$(cat "$GH_LOG")" "pr view" "gh_lone_no_browser"
assert_not_contains "$(cat "$GH_LOG")" "pr create --web" "gh_lone_no_form"
assert_not_contains "$(cat "$GH_LOG")" "stacks" "gh_lone_no_stack"

describe "github: --draft converts an existing PR to a draft once"
: > "$GH_LOG"
gl_gh_capture push x --draft
assert_exit_ok "$CODE" "gh_draft_existing_ok"
assert_contains "$OUT" "PR updated: https://github.com/owner/repo/pull/5" "gh_draft_existing_updated"
assert_contains "$OUT" "Marked as draft" "gh_draft_existing_marked"
assert_contains "$(cat "$GH_LOG")" "pr ready --undo 5 --repo owner/repo" "gh_draft_existing_ready_undo"
: > "$GH_LOG"
gl_gh_capture push x --draft
assert_exit_ok "$CODE" "gh_draft_already_ok"
assert_not_contains "$OUT" "Marked as draft" "gh_draft_already_quiet"
assert_not_contains "$(cat "$GH_LOG")" "pr ready" "gh_draft_already_no_call"

describe "github: --draft creates the named branch's PR as a draft"
create_feature_branch "y"
switch_to y
commit_file "Y1" "y1.txt"
switch_to integration
weave_branch "y"
: > "$GH_LOG"
gl_gh_capture --agent push y --draft
assert_exit_ok "$CODE" "gh_draft_create_ok"
assert_contains "$OUT" "Draft PR created: https://github.com/owner/repo/pull/6" "gh_draft_create_msg"
assert_contains "$OUT" '{"branch":"y","base":"'"$BASE_BRANCH"'","state":"created","url":"https://github.com/owner/repo/pull/6","draft":true}' "gh_draft_create_json"
assert_contains "$(cat "$GH_LOG")" "pr create --head y --base $BASE_BRANCH --repo owner/repo --title Y1 --body  --draft" "gh_draft_create_flag"

describe "github: --draft marks the draft whatever became of the base"
# y's PR 6, undrafted and on the wrong base, is retargeted and marked.
echo "6 a owner false" > "$GH_STATE/pr_y"
: > "$GH_LOG"
gl_gh_capture push y --draft
assert_exit_ok "$CODE" "gh_draft_retarget_ok"
assert_contains "$OUT" "PR updated: https://github.com/owner/repo/pull/6" "gh_draft_retarget_updated"
assert_contains "$OUT" "Retargeted to $BASE_BRANCH" "gh_draft_retarget_base"
assert_contains "$OUT" "Marked as draft" "gh_draft_retarget_marked"
assert_contains "$(cat "$GH_LOG")" "pr ready --undo 6 --repo owner/repo" "gh_draft_retarget_ready_undo"
# The retarget failing does not take the draft with it.
echo "6 a owner false" > "$GH_STATE/pr_y"
touch "$GH_STATE/no_edit"
: > "$GH_LOG"
gl_gh_capture --agent push y --draft
assert_exit_ok "$CODE" "gh_draft_retarget_failed_ok"
assert_contains "$OUT" "Could not retarget https://github.com/owner/repo/pull/6 to" "gh_draft_retarget_failed_warned"
assert_contains "$OUT" "Marked as draft" "gh_draft_retarget_failed_marked"
assert_contains "$OUT" '{"branch":"y","base":"a","state":"updated","url":"https://github.com/owner/repo/pull/6","draft":true,"reason":"Could not retarget' "gh_draft_retarget_failed_json"
assert_contains "$(cat "$GH_LOG")" "pr ready --undo 6 --repo owner/repo" "gh_draft_retarget_failed_ready_undo"
rm "$GH_STATE/no_edit"

# A `gh` whose `--version` fails counts as not installed.
install_broken_gh() {
    install_gh_shim
    printf '#!/usr/bin/env bash\nexit 1\n' > "$GH_SHIM/gh"
}

describe "github without gh: a lone branch is pushed with a link to create its PR"
build_stack
install_broken_gh
github_origin
printf '#!/usr/bin/env bash\necho https://github.com/owner/repo/pull/new/x\n' | remote_pre_receive
gl_gh_capture push x
assert_exit_ok "$CODE" "nogh_lone_ok"
assert_not_contains "$OUT" "/pull/new/" "nogh_lone_no_server_hint"
assert_contains "$OUT" 'Pushed x to origin' "nogh_lone_pushed"
assert_contains "$OUT" "PR not created for x: gh is not installed" "nogh_lone_reason"
assert_contains "$OUT" "Create it at https://github.com/owner/repo/compare/$BASE_BRANCH...x?expand=1" "nogh_lone_link"
assert_contains "$OUT" "Install gh to have loom create it: https://cli.github.com" "nogh_lone_hint"

describe "github without gh: an Enterprise host keeps the server's link"
build_stack
install_broken_gh
github_origin
git -C "$WORK" remote set-url origin "git@ghe.example.com:owner/repo.git"
printf '#!/usr/bin/env bash\necho https://ghe.example.com/owner/repo/pull/new/x\n' | remote_pre_receive
gl_gh_capture push x
assert_exit_ok "$CODE" "nogh_server_link_ok"
assert_contains "$OUT" "https://ghe.example.com/owner/repo/pull/new/x" "nogh_server_link"
assert_contains "$OUT" "PR not created for x: gh is not installed" "nogh_server_link_reason"
assert_not_contains "$OUT" "Create it at" "nogh_server_link_no_form"

describe "github without gh: a stack is refused before the push"
build_stack
install_broken_gh
github_origin
gl_gh_capture push b
assert_exit_fail "$CODE" "nogh_stack_fails"
assert_contains "$OUT" "Cannot create stacked PRs: b is stacked on a" "nogh_stack_msg"
assert_contains "$OUT" "Stacked pull requests need gh" "nogh_stack_why"
remote_has a && fail "nogh_stack: a should not have been pushed"
remote_has b && fail "nogh_stack: b should not have been pushed"

describe "github without gh: --draft is refused before the push"
gl_gh_capture push x --draft
assert_exit_fail "$CODE" "nogh_draft_fails"
assert_contains "$OUT" "--draft needs gh to mark the pull request: https://cli.github.com" "nogh_draft_why"
assert_contains "$OUT" "Install it, or push without --draft and mark the draft on the forge" "nogh_draft_hint"
remote_has x && fail "nogh_draft: x should not have been pushed"

describe "github without gh: --no-pr still pushes the stack"
gl_gh_capture push b --no-pr
assert_exit_ok "$CODE" "nogh_nopr_ok"
assert_contains "$OUT" 'Pushed a, b to origin' "nogh_nopr_pushed"
assert_not_contains "$OUT" "PR not created" "nogh_nopr_no_warning"

describe "github: agent mode creates PRs, leaving a multi-commit one to --title"
build_stack
install_gh_shim
github_origin
write_file "b2.txt" "B2"
gl commit -b b -m "B2" zz > /dev/null
gl_gh_capture --agent push b
assert_exit_ok "$CODE" "gh_agent_ok"
assert_contains "$OUT" '"push":{"remote":"origin","forge":"github","pushed":["a","b"]' "gh_agent_json_pushed"
assert_contains "$OUT" '{"branch":"a","base":"'"$BASE_BRANCH"'","state":"created","url":"https://github.com/owner/repo/pull/1"}' "gh_agent_json_a"
assert_contains "$OUT" '"branch":"b","base":"a","state":"not_created"' "gh_agent_json_b"
assert_contains "$OUT" "PR not created for b: it has several commits and no --title" "gh_agent_untitled"
assert_contains "$OUT" "Re-run with loom push b --title <title>" "gh_agent_title_hint"
assert_not_contains "$(cat "$GH_LOG")" "stacks" "gh_agent_no_stack_yet"

describe "github: --title creates the PR the agent was told to re-run for"
gl_gh_capture --agent push b --title "Add B"
assert_exit_ok "$CODE" "gh_title_ok"
assert_contains "$(cat "$GH_LOG")" "--base a --repo owner/repo --title Add B" "gh_title_passed"
assert_contains "$OUT" '{"branch":"b","base":"a","state":"created","url":"https://github.com/owner/repo/pull/2"}' "gh_title_json"
assert_contains "$OUT" '"stack":7' "gh_title_json_stack"

describe "github: a fork stack gets a PR per layer targeting the base and no stack"
build_stack
install_gh_shim
# Integration tracks the upstream remote (the PR repo); branches go to origin (the fork).
git clone -q --bare "$TMPROOT/remote.git" "$TMPROOT/fork.git"
git -C "$WORK" remote rename origin upstream
git -C "$WORK" remote set-url upstream "https://github.com/owner/repo.git"
git -C "$WORK" remote set-url --push upstream "$TMPROOT/remote.git"
git -C "$WORK" remote add origin "https://github.com/forker/repo.git"
git -C "$WORK" remote set-url --push origin "$TMPROOT/fork.git"
git -C "$WORK" config loom.remoteType github
# b's PR targets the base, so it spans A1 and B1 and creating it would prompt
# for a title. It already exists; only a's PR is created here.
echo "1 $BASE_BRANCH forker" > "$GH_STATE/pr_b"
gl_gh_capture push b
assert_exit_ok "$CODE" "gh_fork_ok"
assert_contains "$OUT" 'Pushed a, b to origin' "gh_fork_pushed"
assert_contains "$OUT" "Stacked pull requests are not supported across forks" "gh_fork_warning"
assert_contains "$OUT" "PR created: https://github.com/owner/repo/pull/2" "gh_fork_pr_a"
assert_contains "$OUT" "PR updated: https://github.com/owner/repo/pull/1" "gh_fork_pr_b"
git -C "$TMPROOT/fork.git" rev-parse --verify refs/heads/b > /dev/null 2>&1 || fail "fork: b should be on the fork"
git -C "$TMPROOT/remote.git" rev-parse --verify refs/heads/b > /dev/null 2>&1 && fail "fork: b should not be on upstream"
log="$(cat "$GH_LOG")"
assert_contains "$log" "pr create --head forker:a --base $BASE_BRANCH --repo owner/repo" "gh_fork_create_a"
# b already targets the base, so the fork rule leaves it alone instead of
# retargeting it onto a.
assert_not_contains "$log" "pr edit" "gh_fork_no_retarget"
assert_not_contains "$log" "pr view" "gh_fork_no_browser"
assert_not_contains "$log" "stacks" "gh_fork_no_stack"
assert_not_contains "$log" "[token" "gh_fork_no_account_no_token"

describe "github: a stranger's PR with the same branch name is left alone"
# Someone else's fork has a branch `a` with an open PR against upstream.
echo "9 $BASE_BRANCH stranger" > "$GH_STATE/pr_a"
: > "$GH_LOG"
gl_gh_capture push b
assert_exit_ok "$CODE" "gh_stranger_ok"
assert_contains "$OUT" "PR created: https://github.com/owner/repo/pull/3" "gh_stranger_created_ours"
assert_contains "$OUT" "PR updated: https://github.com/owner/repo/pull/1" "gh_stranger_kept_b"
assert_not_contains "$(cat "$GH_LOG")" "pr edit" "gh_stranger_not_edited"

describe "github: gh acts as the fork owner when logged in to that account"
echo "forker-token" > "$GH_STATE/account_forker"
echo "other-token" > "$GH_STATE/account_other"
echo other > "$GH_STATE/active"
echo forker/repo > "$GH_STATE/push_forker-token"
: > "$GH_LOG"
gl_gh_capture push b
assert_exit_ok "$CODE" "gh_account_ok"
log="$(cat "$GH_LOG")"
assert_contains "$log" "api --hostname github.com repos/forker/repo --jq .permissions.push [token forker-token]" "gh_account_owner_probed"
assert_not_contains "$log" "[token other-token]" "gh_account_owner_first"
assert_contains "$log" "pr list --head a --repo owner/repo --json number,url,baseRefName,isDraft,headRepositoryOwner --limit 30 [token forker-token]" "gh_account_used"
assert_not_contains "$(gl trace)" "forker-token" "gh_account_not_traced"

describe "github: a GH_TOKEN set by the user wins over the fork owner"
: > "$GH_LOG"
OUT=$(GH_TOKEN=user-token gl_gh push b 2>&1) && CODE=$? || CODE=$?
assert_exit_ok "$CODE" "gh_user_token_ok"
log="$(cat "$GH_LOG")"
assert_not_contains "$log" "auth " "gh_user_token_no_lookup"
assert_not_contains "$log" ".permissions.push" "gh_user_token_no_probe"
assert_contains "$log" "[token user-token]" "gh_user_token_used"

# Same-repo push to an org repo: no account is named after the owner.
describe "github: gh acts as the account that can push to a shared repo"
build_stack
install_gh_shim
github_origin
echo "dfaure-token" > "$GH_STATE/account_dfaure"
echo "kdab-token" > "$GH_STATE/account_dfaure-kdab"
echo dfaure > "$GH_STATE/active"
echo owner/repo > "$GH_STATE/hidden_dfaure-token"
echo owner/repo > "$GH_STATE/push_kdab-token"
gl_gh_capture push b
assert_exit_ok "$CODE" "gh_shared_ok"
log="$(cat "$GH_LOG")"
assert_contains "$log" "api --hostname github.com repos/owner/repo --jq .permissions.push [token dfaure-token]" "gh_shared_hidden_probed"
assert_contains "$log" "api --hostname github.com repos/owner/repo --jq .permissions.push [token kdab-token]" "gh_shared_next_probed"
assert_contains "$log" "pr create --head a --base $BASE_BRANCH --repo owner/repo --title A1 --body  [token kdab-token]" "gh_shared_create_a"

describe "github: with no account able to push, gh keeps its active one"
rm -f "$GH_STATE/push_kdab-token" "$GH_STATE"/pr_*
: > "$GH_LOG"
gl_gh_capture push b
assert_exit_ok "$CODE" "gh_shared_none_ok"
log="$(cat "$GH_LOG")"
assert_contains "$log" "api --hostname github.com repos/owner/repo --jq .permissions.push [token kdab-token]" "gh_shared_none_probed"
assert_not_contains "$(grep -v permissions.push <<< "$log")" "[token" "gh_shared_none_no_token"

describe "github: with a single account, nothing is probed"
rm -f "$GH_STATE/account_dfaure-kdab"
: > "$GH_LOG"
gl_gh_capture push b
assert_exit_ok "$CODE" "gh_single_ok"
log="$(cat "$GH_LOG")"
assert_not_contains "$log" ".permissions.push" "gh_single_no_probe"
assert_not_contains "$log" "[token" "gh_single_no_token"

pass
