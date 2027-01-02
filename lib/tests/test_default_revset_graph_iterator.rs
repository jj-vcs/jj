// Copyright 2021 The Jujutsu Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use itertools::Itertools as _;
use jj_core::backend::CommitId;
use jj_core::commit::Commit;
use jj_core::graph::GraphEdge;
use jj_core::revset_backend::ResolvedExpression;
use jj_default_index::DefaultReadonlyIndex;
use jj_default_index::DefaultReadonlyIndexRevset;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo as _;
use pollster::FutureExt as _;
use test_case::test_case;
use testutils::TestRepo;
use testutils::TestResult;
use testutils::write_random_commit;
use testutils::write_random_commit_with_parents;

fn revset_for_commits(repo: &ReadonlyRepo, commits: &[&Commit]) -> DefaultReadonlyIndexRevset {
    let index: &DefaultReadonlyIndex = repo.readonly_index().downcast_ref().unwrap();
    let expression =
        ResolvedExpression::Commits(commits.iter().map(|commit| commit.id().clone()).collect());
    index
        .evaluate_revset_impl(&expression, repo.store())
        .unwrap()
}

fn direct(commit: &Commit) -> GraphEdge<CommitId> {
    GraphEdge::direct(commit.id().clone())
}

fn indirect(commit: &Commit) -> GraphEdge<CommitId> {
    GraphEdge::indirect(commit.id().clone())
}

fn missing(commit: &Commit) -> GraphEdge<CommitId> {
    GraphEdge::missing(commit.id().clone())
}

#[test_case(false, 0; "keep transitive edges")]
#[test_case(true, 0; "skip transitive edges")]
#[test_matrix(true, 60..64; "skip transitive edges")]
fn test_graph_iterator_linearized(skip_transitive_edges: bool, padding: u32) -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    // Tests that a fork and a merge becomes a single edge:
    // D
    // |\        D
    // b c    => :
    // |/        A
    // A         ~
    // |
    // root
    let mut tx = repo.start_transaction();
    // Pad commits to move interesting parts to boundary of u64 bit set
    for _ in 0..padding {
        write_random_commit(tx.repo_mut());
    }
    let commit_a = write_random_commit(tx.repo_mut());
    let commit_b = write_random_commit_with_parents(tx.repo_mut(), &[&commit_a]);
    let commit_c = write_random_commit_with_parents(tx.repo_mut(), &[&commit_a]);
    let commit_d = write_random_commit_with_parents(tx.repo_mut(), &[&commit_b, &commit_c]);
    let repo = tx.commit("test").block_on()?;
    let root_commit = repo.store().root_commit().block_on();

    let revset = revset_for_commits(repo.as_ref(), &[&commit_a, &commit_d]);
    let commits: Vec<_> = revset
        .iter_graph_impl(skip_transitive_edges)
        .try_collect()?;
    assert_eq!(commits.len(), 2);
    assert_eq!(commits[0].0, *commit_d.id());
    assert_eq!(commits[1].0, *commit_a.id());
    assert_eq!(commits[0].1, vec![indirect(&commit_a)]);
    assert_eq!(commits[1].1, vec![missing(&root_commit)]);
    Ok(())
}

#[test_case(false, 0; "keep transitive edges")]
#[test_case(true, 0; "skip transitive edges")]
#[test_matrix(true, 60..64; "skip transitive edges")]
fn test_graph_iterator_merge_of_ancestor(skip_transitive_edges: bool, padding: u32) -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    // Tests that a merge outside the set whose parents both lead to the same
    // commit in the set results in a single edge:
    // E
    // |
    // d
    // |\        E
    // c |    => :
    // |/        A
    // A         ~
    // |
    // root
    let mut tx = repo.start_transaction();
    // Pad commits to move interesting parts to boundary of u64 bit set
    for _ in 0..padding {
        write_random_commit(tx.repo_mut());
    }
    let commit_a = write_random_commit(tx.repo_mut());
    let commit_c = write_random_commit_with_parents(tx.repo_mut(), &[&commit_a]);
    let commit_d = write_random_commit_with_parents(tx.repo_mut(), &[&commit_c, &commit_a]);
    let commit_e = write_random_commit_with_parents(tx.repo_mut(), &[&commit_d]);
    let repo = tx.commit("test").block_on()?;
    let root_commit = repo.store().root_commit().block_on();

    let revset = revset_for_commits(repo.as_ref(), &[&commit_a, &commit_e]);
    let commits: Vec<_> = revset
        .iter_graph_impl(skip_transitive_edges)
        .try_collect()?;
    assert_eq!(commits.len(), 2);
    assert_eq!(commits[0].0, *commit_e.id());
    assert_eq!(commits[1].0, *commit_a.id());
    assert_eq!(commits[0].1, vec![indirect(&commit_a)]);
    assert_eq!(commits[1].1, vec![missing(&root_commit)]);
    Ok(())
}

#[test_case(false, 0; "keep transitive edges")]
#[test_case(true, 0; "skip transitive edges")]
#[test_matrix(true, 58..64; "skip transitive edges")]
fn test_graph_iterator_virtual_octopus(skip_transitive_edges: bool, padding: u32) -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    // Tests that merges outside the set can result in more parent edges than there
    // was in the input:
    //
    // F
    // |\
    // d e            F
    // |\|\      =>  /|\
    // A B C        A B C
    //  \|/         ~ ~ ~
    //  root
    let mut tx = repo.start_transaction();
    // Pad commits to move interesting parts to boundary of u64 bit set
    for _ in 0..padding {
        write_random_commit(tx.repo_mut());
    }
    let commit_a = write_random_commit(tx.repo_mut());
    let commit_b = write_random_commit(tx.repo_mut());
    let commit_c = write_random_commit(tx.repo_mut());
    let commit_d = write_random_commit_with_parents(tx.repo_mut(), &[&commit_a, &commit_b]);
    let commit_e = write_random_commit_with_parents(tx.repo_mut(), &[&commit_b, &commit_c]);
    let commit_f = write_random_commit_with_parents(tx.repo_mut(), &[&commit_d, &commit_e]);
    let repo = tx.commit("test").block_on()?;
    let root_commit = repo.store().root_commit().block_on();

    let revset = revset_for_commits(repo.as_ref(), &[&commit_a, &commit_b, &commit_c, &commit_f]);
    let commits: Vec<_> = revset
        .iter_graph_impl(skip_transitive_edges)
        .try_collect()?;
    assert_eq!(commits.len(), 4);
    assert_eq!(commits[0].0, *commit_f.id());
    assert_eq!(commits[1].0, *commit_c.id());
    assert_eq!(commits[2].0, *commit_b.id());
    assert_eq!(commits[3].0, *commit_a.id());
    assert_eq!(
        commits[0].1,
        vec![
            indirect(&commit_a),
            indirect(&commit_b),
            indirect(&commit_c),
        ]
    );
    assert_eq!(commits[1].1, vec![missing(&root_commit)]);
    assert_eq!(commits[2].1, vec![missing(&root_commit)]);
    assert_eq!(commits[3].1, vec![missing(&root_commit)]);
    Ok(())
}

#[test_case(false, 0; "keep transitive edges")]
#[test_case(true, 0; "skip transitive edges")]
#[test_matrix(true, 59..64; "skip transitive edges")]
fn test_graph_iterator_simple_fork(skip_transitive_edges: bool, padding: u32) -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    // Tests that the branch with "C" gets emitted correctly:
    // E
    // |
    // d
    // | C       E C
    // |/        |/
    // b     =>  A
    // |         ~
    // A
    // |
    // root
    let mut tx = repo.start_transaction();
    // Pad commits to move interesting parts to boundary of u64 bit set
    for _ in 0..padding {
        write_random_commit(tx.repo_mut());
    }
    let commit_a = write_random_commit(tx.repo_mut());
    let commit_b = write_random_commit_with_parents(tx.repo_mut(), &[&commit_a]);
    let commit_c = write_random_commit_with_parents(tx.repo_mut(), &[&commit_b]);
    let commit_d = write_random_commit_with_parents(tx.repo_mut(), &[&commit_b]);
    let commit_e = write_random_commit_with_parents(tx.repo_mut(), &[&commit_d]);
    let repo = tx.commit("test").block_on()?;
    let root_commit = repo.store().root_commit().block_on();

    let revset = revset_for_commits(repo.as_ref(), &[&commit_a, &commit_c, &commit_e]);
    let commits: Vec<_> = revset
        .iter_graph_impl(skip_transitive_edges)
        .try_collect()?;
    assert_eq!(commits.len(), 3);
    assert_eq!(commits[0].0, *commit_e.id());
    assert_eq!(commits[1].0, *commit_c.id());
    assert_eq!(commits[2].0, *commit_a.id());
    assert_eq!(commits[0].1, vec![indirect(&commit_a)]);
    assert_eq!(commits[1].1, vec![indirect(&commit_a)]);
    assert_eq!(commits[2].1, vec![missing(&root_commit)]);
    Ok(())
}

#[test_case(false, 0; "keep transitive edges")]
#[test_case(true, 0; "skip transitive edges")]
#[test_matrix(true, 58..64; "skip transitive edges")]
fn test_graph_iterator_multiple_missing(skip_transitive_edges: bool, padding: u32) -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    // Tests that we get missing edges to "a" and "c" and not just one missing edge
    // to the root.
    //   F
    //  / \        F
    // d   e   => /|\
    // |\ /|     ~ B ~
    // a B c       ~
    //  \|/
    //  root
    let mut tx = repo.start_transaction();
    // Pad commits to move interesting parts to boundary of u64 bit set
    for _ in 0..padding {
        write_random_commit(tx.repo_mut());
    }
    let commit_a = write_random_commit(tx.repo_mut());
    let commit_b = write_random_commit(tx.repo_mut());
    let commit_c = write_random_commit(tx.repo_mut());
    let commit_d = write_random_commit_with_parents(tx.repo_mut(), &[&commit_a, &commit_b]);
    let commit_e = write_random_commit_with_parents(tx.repo_mut(), &[&commit_b, &commit_c]);
    let commit_f = write_random_commit_with_parents(tx.repo_mut(), &[&commit_d, &commit_e]);
    let repo = tx.commit("test").block_on()?;
    let root_commit = repo.store().root_commit().block_on();

    let revset = revset_for_commits(repo.as_ref(), &[&commit_b, &commit_f]);
    let commits: Vec<_> = revset
        .iter_graph_impl(skip_transitive_edges)
        .try_collect()?;
    assert_eq!(commits.len(), 2);
    assert_eq!(commits[0].0, *commit_f.id());
    assert_eq!(commits[1].0, *commit_b.id());
    assert_eq!(
        commits[0].1,
        vec![missing(&commit_a), indirect(&commit_b), missing(&commit_c)]
    );
    assert_eq!(commits[1].1, vec![missing(&root_commit)]);
    Ok(())
}

#[test_case(false, 0; "keep transitive edges")]
#[test_case(true, 0; "skip transitive edges")]
#[test_matrix(true, 58..64; "skip transitive edges")]
fn test_graph_iterator_edge_to_ancestor(skip_transitive_edges: bool, padding: u32) -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    // Tests that we get both an edge from F to D and to D's ancestor C if we keep
    // transitive edges and only the edge from F to D if we skip transitive
    // edges:
    // F          F
    // |\         |\
    // D e        D :
    // |\|     => |\:
    // b C        ~ C
    //   |          ~
    //   a
    //   |
    //  root
    let mut tx = repo.start_transaction();
    // Pad commits to move interesting parts to boundary of u64 bit set
    for _ in 0..padding {
        write_random_commit(tx.repo_mut());
    }
    let commit_a = write_random_commit(tx.repo_mut());
    let commit_b = write_random_commit(tx.repo_mut());
    let commit_c = write_random_commit_with_parents(tx.repo_mut(), &[&commit_a]);
    let commit_d = write_random_commit_with_parents(tx.repo_mut(), &[&commit_b, &commit_c]);
    let commit_e = write_random_commit_with_parents(tx.repo_mut(), &[&commit_c]);
    let commit_f = write_random_commit_with_parents(tx.repo_mut(), &[&commit_d, &commit_e]);
    let repo = tx.commit("test").block_on()?;

    let revset = revset_for_commits(repo.as_ref(), &[&commit_c, &commit_d, &commit_f]);
    let commits: Vec<_> = revset
        .iter_graph_impl(skip_transitive_edges)
        .try_collect()?;
    assert_eq!(commits.len(), 3);
    assert_eq!(commits[0].0, *commit_f.id());
    assert_eq!(commits[1].0, *commit_d.id());
    assert_eq!(commits[2].0, *commit_c.id());
    if skip_transitive_edges {
        assert_eq!(commits[0].1, vec![direct(&commit_d)]);
    } else {
        assert_eq!(commits[0].1, vec![direct(&commit_d), indirect(&commit_c),]);
    }
    assert_eq!(commits[1].1, vec![missing(&commit_b), direct(&commit_c)]);
    assert_eq!(commits[2].1, vec![missing(&commit_a)]);
    Ok(())
}

#[test_case(false, 0; "keep transitive edges")]
#[test_case(true, 0; "skip transitive edges")]
#[test_matrix(true, 54..64; "skip transitive edges")]
fn test_graph_iterator_edge_escapes_from_(skip_transitive_edges: bool, padding: u32) -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    // Tests a more complex case for skipping transitive edges.
    //   J
    //  /|
    // | i                J
    // | |\              /:
    // | | H            | H
    // G | |            G :
    // | e f        =>  : D
    // |  \|\           :/
    // |   D |          A
    //  \ /  c          |
    //   b  /          root
    //   |/
    //   A
    //   |
    //  root
    let mut tx = repo.start_transaction();
    // Pad commits to move interesting parts to boundary of u64 bit set
    for _ in 0..padding {
        write_random_commit(tx.repo_mut());
    }
    let commit_a = write_random_commit(tx.repo_mut());
    let commit_b = write_random_commit_with_parents(tx.repo_mut(), &[&commit_a]);
    let commit_c = write_random_commit_with_parents(tx.repo_mut(), &[&commit_a]);
    let commit_d = write_random_commit_with_parents(tx.repo_mut(), &[&commit_b]);
    let commit_e = write_random_commit_with_parents(tx.repo_mut(), &[&commit_d]);
    let commit_f = write_random_commit_with_parents(tx.repo_mut(), &[&commit_d, &commit_c]);
    let commit_g = write_random_commit_with_parents(tx.repo_mut(), &[&commit_b]);
    let commit_h = write_random_commit_with_parents(tx.repo_mut(), &[&commit_f]);
    let commit_i = write_random_commit_with_parents(tx.repo_mut(), &[&commit_e, &commit_h]);
    let commit_j = write_random_commit_with_parents(tx.repo_mut(), &[&commit_g, &commit_i]);
    let repo = tx.commit("test").block_on()?;
    let root_commit = repo.store().root_commit().block_on();

    let revset = revset_for_commits(
        repo.as_ref(),
        &[&commit_a, &commit_d, &commit_g, &commit_h, &commit_j],
    );
    let commits: Vec<_> = revset
        .iter_graph_impl(skip_transitive_edges)
        .try_collect()?;
    assert_eq!(commits.len(), 5);
    assert_eq!(commits[0].0, *commit_j.id());
    assert_eq!(commits[1].0, *commit_h.id());
    assert_eq!(commits[2].0, *commit_g.id());
    assert_eq!(commits[3].0, *commit_d.id());
    assert_eq!(commits[4].0, *commit_a.id());
    if skip_transitive_edges {
        assert_eq!(commits[0].1, vec![direct(&commit_g), indirect(&commit_h)]);
        assert_eq!(commits[1].1, vec![indirect(&commit_d)]);
    } else {
        assert_eq!(
            commits[0].1,
            vec![direct(&commit_g), indirect(&commit_d), indirect(&commit_h)]
        );
        assert_eq!(commits[1].1, vec![indirect(&commit_d), indirect(&commit_a)]);
    }
    assert_eq!(commits[2].1, vec![indirect(&commit_a)]);
    assert_eq!(commits[3].1, vec![indirect(&commit_a)]);
    assert_eq!(commits[4].1, vec![missing(&root_commit)]);
    Ok(())
}

#[test_case(false, 0; "keep transitive edges")]
#[test_case(true, 0; "skip transitive edges")]
#[test_matrix(true, 60..64; "skip transitive edges")]
fn test_graph_iterator_merge_of_direct_and_indirect_ancestor(
    skip_transitive_edges: bool,
    padding: u32,
) -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    // Tests that a merge with both a direct parent in the set and an external
    // parent leading to that same commit emits only a single direct edge,
    // regardless of parent order:
    // M
    // |\        M
    // | e   =>  |
    // |/        C
    // C         ~
    // |
    // root
    let mut tx = repo.start_transaction();
    // Pad commits to move interesting parts to boundary of u64 bit set
    for _ in 0..padding {
        write_random_commit(tx.repo_mut());
    }
    let commit_c = write_random_commit(tx.repo_mut());
    let commit_e = write_random_commit_with_parents(tx.repo_mut(), &[&commit_c]);
    let commit_m1 = write_random_commit_with_parents(tx.repo_mut(), &[&commit_c, &commit_e]);
    let commit_m2 = write_random_commit_with_parents(tx.repo_mut(), &[&commit_e, &commit_c]);
    let repo = tx.commit("test").block_on()?;
    let root_commit = repo.store().root_commit().block_on();

    for commit_m in [&commit_m1, &commit_m2] {
        let revset = revset_for_commits(repo.as_ref(), &[&commit_c, commit_m]);
        let commits: Vec<_> = revset
            .iter_graph_impl(skip_transitive_edges)
            .try_collect()?;
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].0, *commit_m.id());
        assert_eq!(commits[1].0, *commit_c.id());
        assert_eq!(commits[0].1, vec![direct(&commit_c)]);
        assert_eq!(commits[1].1, vec![missing(&root_commit)]);
    }
    Ok(())
}

#[test_case(false, 0; "keep transitive edges")]
#[test_case(true, 0; "skip transitive edges")]
#[test_matrix(true, 60..64; "skip transitive edges")]
fn test_graph_iterator_merges_sharing_missing_parent(
    skip_transitive_edges: bool,
    padding: u32,
) -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    // Tests that two merges outside the set that both have the same commit
    // outside the set as a parent result in a single missing edge:
    // D
    // |
    // n
    // |\
    // c |       D
    // | |    => :\
    // m |       B ~
    // |\|       ~
    // B |
    // |/
    // a
    let mut tx = repo.start_transaction();
    // Pad commits to move interesting parts to boundary of u64 bit set
    for _ in 0..padding {
        write_random_commit(tx.repo_mut());
    }
    let commit_a = write_random_commit(tx.repo_mut());
    let commit_b = write_random_commit_with_parents(tx.repo_mut(), &[&commit_a]);
    let commit_m = write_random_commit_with_parents(tx.repo_mut(), &[&commit_b, &commit_a]);
    let commit_c = write_random_commit_with_parents(tx.repo_mut(), &[&commit_m]);
    let commit_n = write_random_commit_with_parents(tx.repo_mut(), &[&commit_c, &commit_a]);
    let commit_d = write_random_commit_with_parents(tx.repo_mut(), &[&commit_n]);
    let repo = tx.commit("test").block_on()?;

    let revset = revset_for_commits(repo.as_ref(), &[&commit_b, &commit_d]);
    let commits: Vec<_> = revset
        .iter_graph_impl(skip_transitive_edges)
        .try_collect()?;
    assert_eq!(commits.len(), 2);
    assert_eq!(commits[0].0, *commit_d.id());
    assert_eq!(commits[1].0, *commit_b.id());
    assert_eq!(commits[0].1, vec![indirect(&commit_b), missing(&commit_a)]);
    assert_eq!(commits[1].1, vec![missing(&commit_a)]);
    Ok(())
}

#[test_case(false, 0; "keep transitive edges")]
#[test_case(true, 0; "skip transitive edges")]
#[test_matrix(true, 60..64; "skip transitive edges")]
fn test_graph_iterator_merge_sharing_missing_parent_with_external_parent(
    skip_transitive_edges: bool,
    padding: u32,
) -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    // Tests that a merge in the set gets a single missing edge when one of its
    // parents is outside the set and another parent outside the set also
    // leads to it:
    // D
    // |\
    // m |       D
    // |\|    => :\
    // B |       B ~
    // |/        ~
    // a
    let mut tx = repo.start_transaction();
    // Pad commits to move interesting parts to boundary of u64 bit set
    for _ in 0..padding {
        write_random_commit(tx.repo_mut());
    }
    let commit_a = write_random_commit(tx.repo_mut());
    let commit_b = write_random_commit_with_parents(tx.repo_mut(), &[&commit_a]);
    let commit_m = write_random_commit_with_parents(tx.repo_mut(), &[&commit_b, &commit_a]);
    let commit_d = write_random_commit_with_parents(tx.repo_mut(), &[&commit_m, &commit_a]);
    let repo = tx.commit("test").block_on()?;

    let revset = revset_for_commits(repo.as_ref(), &[&commit_b, &commit_d]);
    let commits: Vec<_> = revset
        .iter_graph_impl(skip_transitive_edges)
        .try_collect()?;
    assert_eq!(commits.len(), 2);
    assert_eq!(commits[0].0, *commit_d.id());
    assert_eq!(commits[1].0, *commit_b.id());
    assert_eq!(commits[0].1, vec![indirect(&commit_b), missing(&commit_a)]);
    assert_eq!(commits[1].1, vec![missing(&commit_a)]);
    Ok(())
}
