// Copyright 2024 The Jujutsu Authors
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

use std::fmt::Write as _;
use std::iter;
use std::ops::Range;
use std::slice;
use std::sync::Arc;

use itertools::Itertools as _;
use jj_core::backend::CommitId;
use jj_core::backend::MillisSinceEpoch;
use jj_core::backend::Signature;
use jj_core::backend::Timestamp;
use jj_core::backend::TreeValue;
use jj_core::commit::Commit;
use jj_core::merged_tree::MergedTree;
use jj_core::repo_path::RepoPath;
use jj_lib::annotate::FileAnnotation;
use jj_lib::annotate::FileAnnotator;
use jj_lib::annotate::LineRanges;
use jj_lib::repo::MutableRepo;
use jj_lib::repo::Repo;
use jj_lib::revset::ResolvedRevsetExpression;
use jj_lib::revset::RevsetExpression;
use pollster::FutureExt as _;
use test_case::test_case;
use testutils::CommitBuilderExt as _;
use testutils::TestRepo;
use testutils::TestRepoBackend;
use testutils::TestResult;
use testutils::create_tree;
use testutils::read_file;
use testutils::repo_path;
use testutils::test_backend::TestBackend;

fn create_commit_fn(
    mut_repo: &mut MutableRepo,
) -> impl FnMut(&str, &[&CommitId], MergedTree) -> Commit {
    // stabilize commit IDs for ease of debugging
    let signature = Signature {
        name: "Some One".to_owned(),
        email: "some.one@example.com".to_owned(),
        timestamp: Timestamp {
            timestamp: MillisSinceEpoch(0),
            tz_offset: 0,
        },
    };
    move |description, parent_ids, tree| {
        let parent_ids = parent_ids.iter().map(|&id| id.clone()).collect();
        mut_repo
            .new_commit(parent_ids, tree)
            .set_author(signature.clone())
            .set_committer(signature.clone())
            .set_description(description)
            .write_unwrap()
    }
}

fn annotate(repo: &dyn Repo, commit: &Commit, file_path: &RepoPath) -> String {
    let domain = RevsetExpression::all();
    annotate_within(repo, commit, &domain, file_path)
}

fn annotate_within(
    repo: &dyn Repo,
    commit: &Commit,
    domain: &Arc<ResolvedRevsetExpression>,
    file_path: &RepoPath,
) -> String {
    let mut annotator = FileAnnotator::from_commit(commit, file_path, None)
        .block_on()
        .unwrap();
    annotator.compute(repo, domain).block_on().unwrap();
    format_annotation(&annotator.to_annotation())
}

fn annotate_parent_tree(repo: &dyn Repo, commit: &Commit, file_path: &RepoPath) -> String {
    let tree = commit.parent_tree(repo.index()).block_on().unwrap();
    let text = match tree
        .path_value(file_path)
        .block_on()
        .unwrap()
        .into_resolved()
        .unwrap()
    {
        Some(TreeValue::File { id, .. }) => read_file(repo.store(), file_path, &id),
        value => panic!("unexpected path value: {value:?}"),
    };
    let mut annotator = FileAnnotator::with_file_content(commit, file_path, text);
    annotator
        .compute(repo, &RevsetExpression::all())
        .block_on()
        .unwrap();
    format_annotation(&annotator.to_annotation())
}

fn format_annotation(annotation: &FileAnnotation) -> String {
    let mut output = String::new();
    for (origin, line) in annotation.line_origins() {
        let line_origin = origin.unwrap_or_else(|line_origin| line_origin);
        let line_number = line_origin.line_number + 1;
        let desc = line_origin.commit.description().trim_end();
        let sigil = if origin.is_err() { '*' } else { ' ' };
        write!(output, "{desc}:{line_number}{sigil}: {line}").unwrap();
    }
    output
}

/// Annotates only the lines in `line_ranges`. Unselected lines are rendered
/// without their origin, which is unspecified.
fn annotate_line_ranges(
    repo: &dyn Repo,
    commit: &Commit,
    file_path: &RepoPath,
    line_ranges: &[Range<usize>],
) -> String {
    let line_ranges = LineRanges::new(line_ranges.iter().cloned());
    let mut annotator = FileAnnotator::from_commit(commit, file_path, Some(&line_ranges))
        .block_on()
        .unwrap();
    annotator
        .compute(repo, &RevsetExpression::all())
        .block_on()
        .unwrap();
    let mut output = String::new();
    for (origin, line) in annotator.to_annotation().line_origins() {
        if let Ok(line_origin) = origin {
            let line_number = line_origin.line_number + 1;
            let desc = line_origin.commit.description().trim_end();
            write!(output, "{desc}:{line_number} : {line}").unwrap();
        } else {
            write!(output, "*: {line}").unwrap();
        }
    }
    output
}

#[test_case(TestRepoBackend::Test; "concurrent")]
#[test_case(TestRepoBackend::Git; "no concurrent")]
fn test_annotate_linear(backend: TestRepoBackend) -> TestResult {
    let test_repo = TestRepo::init_with_backend(backend);
    let repo = &test_repo.repo;

    let root_commit_id = repo.store().root_commit_id();
    let file_path = repo_path("file");

    let mut tx = repo.start_transaction();
    let mut create_commit = create_commit_fn(tx.repo_mut());
    let content1 = "";
    let content2 = "2a\n2b\n";
    let content3 = "2b\n3\n";
    let tree1 = create_tree(repo, &[(file_path, content1)]);
    let tree2 = create_tree(repo, &[(file_path, content2)]);
    let tree3 = create_tree(repo, &[(file_path, content3)]);
    let commit1 = create_commit("commit1", &[root_commit_id], tree1);
    let commit2 = create_commit("commit2", &[commit1.id()], tree2);
    let commit3 = create_commit("commit3", &[commit2.id()], tree3.clone());
    let commit4 = create_commit("commit4", &[commit3.id()], tree3); // empty commit
    drop(create_commit);

    insta::allow_duplicates! {
        insta::assert_snapshot!(annotate(tx.repo(), &commit1, file_path), @"");
    }
    insta::allow_duplicates! {
        insta::assert_snapshot!(annotate(tx.repo(), &commit2, file_path), @"
        commit2:1 : 2a
        commit2:2 : 2b
        ");
    }
    insta::allow_duplicates! {
        insta::assert_snapshot!(annotate(tx.repo(), &commit3, file_path), @"
        commit2:2 : 2b
        commit3:2 : 3
        ");
    }
    insta::allow_duplicates! {
        insta::assert_snapshot!(annotate(tx.repo(), &commit4, file_path), @"
        commit2:2 : 2b
        commit3:2 : 3
        ");
    }

    // Select no lines, either explicitly or by ranges past the end.
    insta::allow_duplicates! {
        insta::assert_snapshot!(annotate_line_ranges(tx.repo(), &commit4, file_path, &[]), @"
        *: 2b
        *: 3
        ");
    }
    insta::allow_duplicates! {
        insta::assert_snapshot!(
            annotate_line_ranges(tx.repo(), &commit4, file_path, &[2..3, 5..8]), @"
        *: 2b
        *: 3
        ");
    }
    Ok(())
}

#[test_case(TestRepoBackend::Test; "concurrent")]
#[test_case(TestRepoBackend::Git; "no concurrent")]
fn test_annotate_merge_simple(backend: TestRepoBackend) -> TestResult {
    let test_repo = TestRepo::init_with_backend(backend);
    let repo = &test_repo.repo;

    let root_commit_id = repo.store().root_commit_id();
    let file_path = repo_path("file");

    // 4    "2 1 3"
    // |\
    // | 3  "1 3"
    // | |
    // 2 |  "2 1"
    // |/
    // 1    "1"
    let mut tx = repo.start_transaction();
    let mut create_commit = create_commit_fn(tx.repo_mut());
    let content1 = "1\n";
    let content2 = "2\n1\n";
    let content3 = "1\n3\n";
    let content4 = "2\n1\n3\n";
    let tree1 = create_tree(repo, &[(file_path, content1)]);
    let tree2 = create_tree(repo, &[(file_path, content2)]);
    let tree3 = create_tree(repo, &[(file_path, content3)]);
    let tree4 = create_tree(repo, &[(file_path, content4)]);
    let commit1 = create_commit("commit1", &[root_commit_id], tree1);
    let commit2 = create_commit("commit2", &[commit1.id()], tree2);
    let commit3 = create_commit("commit3", &[commit1.id()], tree3);
    let commit4 = create_commit("commit4", &[commit2.id(), commit3.id()], tree4);
    drop(create_commit);

    insta::allow_duplicates! {
        insta::assert_snapshot!(annotate(tx.repo(), &commit4, file_path), @"
        commit2:1 : 2
        commit1:1 : 1
        commit3:2 : 3
        ");
    }

    // Exclude the fork commit and its ancestors.
    let domain = RevsetExpression::commit(commit1.id().clone())
        .ancestors()
        .negated();
    insta::allow_duplicates! {
        insta::assert_snapshot!(annotate_within(tx.repo(), &commit4, &domain, file_path), @"
        commit2:1 : 2
        commit1:1*: 1
        commit3:2 : 3
        ");
    }

    // Exclude one side of the merge and its ancestors.
    let domain = RevsetExpression::commit(commit2.id().clone())
        .ancestors()
        .negated();
    insta::allow_duplicates! {
        insta::assert_snapshot!(annotate_within(tx.repo(), &commit4, &domain, file_path), @"
        commit2:1*: 2
        commit2:2*: 1
        commit3:2 : 3
        ");
    }

    // Exclude both sides of the merge and their ancestors.
    let domain = RevsetExpression::commit(commit4.id().clone());
    insta::allow_duplicates! {
        insta::assert_snapshot!(annotate_within(tx.repo(), &commit4, &domain, file_path), @"
        commit2:1*: 2
        commit2:2*: 1
        commit3:2*: 3
        ");
    }

    // Exclude intermediate commit, which is useless but works.
    let domain = RevsetExpression::commit(commit3.id().clone()).negated();
    insta::allow_duplicates! {
        insta::assert_snapshot!(annotate_within(tx.repo(), &commit4, &domain, file_path), @"
        commit2:1 : 2
        commit1:1 : 1
        commit4:3 : 3
        ");
    }

    // Calculate incrementally
    let mut annotator = FileAnnotator::from_commit(&commit4, file_path, None).block_on()?;
    assert_eq!(annotator.pending_commits().collect_vec(), [commit4.id()]);
    insta::allow_duplicates! {
        insta::assert_snapshot!(format_annotation(&annotator.to_annotation()), @"
        commit4:1*: 2
        commit4:2*: 1
        commit4:3*: 3
        ");
    }
    annotator
        .compute(
            tx.repo(),
            &RevsetExpression::commits(vec![
                commit4.id().clone(),
                commit3.id().clone(),
                commit2.id().clone(),
            ]),
        )
        .block_on()?;
    assert_eq!(annotator.pending_commits().collect_vec(), [commit1.id()]);
    insta::allow_duplicates! {
        insta::assert_snapshot!(format_annotation(&annotator.to_annotation()), @"
        commit2:1 : 2
        commit1:1*: 1
        commit3:2 : 3
        ");
    }
    annotator
        .compute(
            tx.repo(),
            &RevsetExpression::commits(vec![commit1.id().clone()]),
        )
        .block_on()?;
    assert!(annotator.pending_commits().next().is_none());
    insta::allow_duplicates! {
        insta::assert_snapshot!(format_annotation(&annotator.to_annotation()), @"
        commit2:1 : 2
        commit1:1 : 1
        commit3:2 : 3
        ");
    }
    Ok(())
}

#[test]
fn test_annotate_merge_loads_shared_parent_once() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;
    let test_backend: &TestBackend = repo.store().backend_impl().unwrap();

    let root_commit_id = repo.store().root_commit_id();
    let file_path = repo_path("file");

    // 4    "a b c"
    // |\
    // 2 3  "a", "a"
    // |/
    // 1    "a b"
    //
    // Both sides make the same change, so the merge's parent tree resolves
    // without reading file contents.
    let mut tx = repo.start_transaction();
    let mut create_commit = create_commit_fn(tx.repo_mut());
    let tree1 = create_tree(repo, &[(file_path, "a\nb\n")]);
    let tree2 = create_tree(repo, &[(file_path, "a\n")]);
    let tree4 = create_tree(repo, &[(file_path, "a\nb\nc\n")]);
    let commit1 = create_commit("commit1", &[root_commit_id], tree1);
    let commit2 = create_commit("commit2", &[commit1.id()], tree2.clone());
    let commit3 = create_commit("commit3", &[commit1.id()], tree2);
    let commit4 = create_commit("commit4", &[commit2.id(), commit3.id()], tree4);
    drop(create_commit);

    let num_file_reads_before = test_backend.num_file_reads();
    insta::assert_snapshot!(annotate(tx.repo(), &commit4, file_path), @"
    commit1:1 : a
    commit4:2 : b
    commit4:3 : c
    ");
    // commit1 is a parent of both commit2 and commit3, but its contents are
    // loaded only once even though the loads are started ahead of time.
    assert_eq!(test_backend.num_file_reads() - num_file_reads_before, 4);
    Ok(())
}

#[test]
fn test_annotate_merge_does_not_load_ancestors_of_unused_side() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;
    let test_backend: &TestBackend = repo.store().backend_impl().unwrap();

    let root_commit_id = repo.store().root_commit_id();
    let file_path = repo_path("file");

    // merge      "a b"
    // |\
    // | side2    "a b"
    // | |
    // | chain    (many commits, each rewriting the file)
    // side1 |    "a b"
    // |/
    // base       "a"
    //
    // Both sides have the same contents, so all lines are propagated to side1
    // and none to side2. The long chain below side2 shouldn't be loaded.
    let mut tx = repo.start_transaction();
    let mut create_commit = create_commit_fn(tx.repo_mut());
    let tree_base = create_tree(repo, &[(file_path, "a\n")]);
    let tree_side = create_tree(repo, &[(file_path, "a\nb\n")]);
    let commit_base = create_commit("base", &[root_commit_id], tree_base);
    let commit_side1 = create_commit("side1", &[commit_base.id()], tree_side.clone());
    let concurrency = repo.store().concurrency();
    let chain_len = 3 * concurrency;
    let mut parent_id = commit_base.id().clone();
    for i in 0..chain_len {
        let tree = create_tree(repo, &[(file_path, format!("chain{i}\n").as_str())]);
        parent_id = create_commit(&format!("chain{i}"), &[&parent_id], tree)
            .id()
            .clone();
    }
    let commit_side2 = create_commit("side2", &[&parent_id], tree_side.clone());
    let commit_merge = create_commit("merge", &[commit_side1.id(), commit_side2.id()], tree_side);
    drop(create_commit);

    let num_file_reads_before = test_backend.num_file_reads();
    insta::assert_snapshot!(annotate(tx.repo(), &commit_merge, file_path), @"
    base:1 : a
    side1:2 : b
    ");
    // merge, side1, side2, and base need to be loaded. Loads are started
    // ahead of time, so up to `concurrency` commits in the chain may also
    // have been loaded before it was known that side2 gets no lines, but the
    // rest of the chain must not be.
    let num_file_reads = test_backend.num_file_reads() - num_file_reads_before;
    assert!(num_file_reads >= 4, "{num_file_reads}");
    assert!(num_file_reads <= 4 + concurrency, "{num_file_reads}");
    Ok(())
}

#[test_case(TestRepoBackend::Test; "concurrent")]
#[test_case(TestRepoBackend::Git; "no concurrent")]
fn test_annotate_merge_split(backend: TestRepoBackend) -> TestResult {
    let test_repo = TestRepo::init_with_backend(backend);
    let repo = &test_repo.repo;

    let root_commit_id = repo.store().root_commit_id();
    let file_path = repo_path("file");

    // 4    "2 1a 1b 3 4"
    // |\
    // | 3  "1b 3"
    // | |
    // 2 |  "2 1a"
    // |/
    // 1    "1a 1b"
    let mut tx = repo.start_transaction();
    let mut create_commit = create_commit_fn(tx.repo_mut());
    let content1 = "1a\n1b\n";
    let content2 = "2\n1a\n";
    let content3 = "1b\n3\n";
    let content4 = "2\n1a\n1b\n3\n4\n";
    let tree1 = create_tree(repo, &[(file_path, content1)]);
    let tree2 = create_tree(repo, &[(file_path, content2)]);
    let tree3 = create_tree(repo, &[(file_path, content3)]);
    let tree4 = create_tree(repo, &[(file_path, content4)]);
    let commit1 = create_commit("commit1", &[root_commit_id], tree1);
    let commit2 = create_commit("commit2", &[commit1.id()], tree2);
    let commit3 = create_commit("commit3", &[commit1.id()], tree3);
    let commit4 = create_commit("commit4", &[commit2.id(), commit3.id()], tree4);
    drop(create_commit);

    insta::allow_duplicates! {
        insta::assert_snapshot!(annotate(tx.repo(), &commit4, file_path), @"
        commit2:1 : 2
        commit1:1 : 1a
        commit1:2 : 1b
        commit3:2 : 3
        commit4:5 : 4
        ");
    }

    // Select lines reached through both sides of the merge.
    insta::allow_duplicates! {
        insta::assert_snapshot!(
            annotate_line_ranges(tx.repo(), &commit4, file_path, slice::from_ref(&(1..4))), @"
        *: 2
        commit1:1 : 1a
        commit1:2 : 1b
        commit3:2 : 3
        *: 4
        ");
    }

    // Select a line reached through only one side.
    insta::allow_duplicates! {
        insta::assert_snapshot!(
            annotate_line_ranges(tx.repo(), &commit4, file_path, slice::from_ref(&(2..3))), @"
        *: 2
        *: 1a
        commit1:2 : 1b
        *: 3
        *: 4
        ");
    }
    Ok(())
}

#[test_case(TestRepoBackend::Test; "concurrent")]
#[test_case(TestRepoBackend::Git; "no concurrent")]
fn test_annotate_merge_split_interleaved(backend: TestRepoBackend) -> TestResult {
    let test_repo = TestRepo::init_with_backend(backend);
    let repo = &test_repo.repo;

    let root_commit_id = repo.store().root_commit_id();
    let file_path = repo_path("file");

    // 6    "1a 4 1b 6 2a 5 2b"
    // |\
    // | 5  "1b 5 2b"
    // | |
    // 4 |  "1a 4 2a"
    // |/
    // 3    "1a 1b 2a 2b"
    // |\
    // | 2  "2a 2b"
    // |
    // 1    "1a 1b"
    let mut tx = repo.start_transaction();
    let mut create_commit = create_commit_fn(tx.repo_mut());
    let content1 = "1a\n1b\n";
    let content2 = "2a\n2b\n";
    let content3 = "1a\n1b\n2a\n2b\n";
    let content4 = "1a\n4\n2a\n";
    let content5 = "1b\n5\n2b\n";
    let content6 = "1a\n4\n1b\n6\n2a\n5\n2b\n";
    let tree1 = create_tree(repo, &[(file_path, content1)]);
    let tree2 = create_tree(repo, &[(file_path, content2)]);
    let tree3 = create_tree(repo, &[(file_path, content3)]);
    let tree4 = create_tree(repo, &[(file_path, content4)]);
    let tree5 = create_tree(repo, &[(file_path, content5)]);
    let tree6 = create_tree(repo, &[(file_path, content6)]);
    let commit1 = create_commit("commit1", &[root_commit_id], tree1);
    let commit2 = create_commit("commit2", &[root_commit_id], tree2);
    let commit3 = create_commit("commit3", &[commit1.id(), commit2.id()], tree3);
    let commit4 = create_commit("commit4", &[commit3.id()], tree4);
    let commit5 = create_commit("commit5", &[commit3.id()], tree5);
    let commit6 = create_commit("commit6", &[commit4.id(), commit5.id()], tree6);
    drop(create_commit);

    insta::allow_duplicates! {
        insta::assert_snapshot!(annotate(tx.repo(), &commit6, file_path), @"
        commit1:1 : 1a
        commit4:2 : 4
        commit1:2 : 1b
        commit6:4 : 6
        commit2:1 : 2a
        commit5:2 : 5
        commit2:2 : 2b
        ");
    }
    Ok(())
}

#[test_case(TestRepoBackend::Test; "concurrent")]
#[test_case(TestRepoBackend::Git; "no concurrent")]
fn test_annotate_merge_dup(backend: TestRepoBackend) -> TestResult {
    let test_repo = TestRepo::init_with_backend(backend);
    let repo = &test_repo.repo;

    let root_commit_id = repo.store().root_commit_id();
    let file_path = repo_path("file");

    // 4    "2 1 1 3 4"
    // |\
    // | 3  "1 3"
    // | |
    // 2 |  "2 1"
    // |/
    // 1    "1"
    let mut tx = repo.start_transaction();
    let mut create_commit = create_commit_fn(tx.repo_mut());
    let content1 = "1\n";
    let content2 = "2\n1\n";
    let content3 = "1\n3\n";
    let content4 = "2\n1\n1\n3\n4\n";
    let tree1 = create_tree(repo, &[(file_path, content1)]);
    let tree2 = create_tree(repo, &[(file_path, content2)]);
    let tree3 = create_tree(repo, &[(file_path, content3)]);
    let tree4 = create_tree(repo, &[(file_path, content4)]);
    let commit1 = create_commit("commit1", &[root_commit_id], tree1);
    let commit2 = create_commit("commit2", &[commit1.id()], tree2);
    let commit3 = create_commit("commit3", &[commit1.id()], tree3);
    let commit4 = create_commit("commit4", &[commit2.id(), commit3.id()], tree4);
    drop(create_commit);

    // Both "1"s can be propagated to commit1 through commit2 and commit3.
    // Alternatively, it's also good to interpret that one of the "1"s was
    // produced at commit2, commit3, or commit4.
    insta::allow_duplicates! {
        insta::assert_snapshot!(annotate(tx.repo(), &commit4, file_path), @"
        commit2:1 : 2
        commit1:1 : 1
        commit1:1 : 1
        commit3:2 : 3
        commit4:5 : 4
        ");
    }

    // For example, the parent tree of commit4 doesn't contain multiple "1"s.
    // If annotation were computed compared to the parent tree, not trees of the
    // parent commits, "1" would be inserted at commit4.
    insta::allow_duplicates! {
        insta::assert_snapshot!(annotate_parent_tree(tx.repo(), &commit4, file_path), @"
        commit2:1 : 2
        commit1:1 : 1
        commit3:2 : 3
        ");
    }
    Ok(())
}

#[test_case(TestRepoBackend::Test; "concurrent")]
#[test_case(TestRepoBackend::Git; "no concurrent")]
fn test_annotate_file_directory_transition(backend: TestRepoBackend) -> TestResult {
    let test_repo = TestRepo::init_with_backend(backend);
    let repo = &test_repo.repo;

    let root_commit_id = repo.store().root_commit_id();
    let file_path1 = repo_path("file/was_dir");
    let file_path2 = repo_path("file");

    let mut tx = repo.start_transaction();
    let mut create_commit = create_commit_fn(tx.repo_mut());
    let tree1 = create_tree(repo, &[(file_path1, "1\n")]);
    let tree2 = create_tree(repo, &[(file_path2, "2\n")]);
    let commit1 = create_commit("commit1", &[root_commit_id], tree1);
    let commit2 = create_commit("commit2", &[commit1.id()], tree2);
    drop(create_commit);

    insta::allow_duplicates! {
        insta::assert_snapshot!(annotate(tx.repo(), &commit2, file_path2), @"commit2:1 : 2");
    }
    Ok(())
}

#[test_case(TestRepoBackend::Test; "concurrent")]
#[test_case(TestRepoBackend::Git; "no concurrent")]
fn test_annotate_line_ranges_pending_commits(backend: TestRepoBackend) -> TestResult {
    let test_repo = TestRepo::init_with_backend(backend);
    let repo = &test_repo.repo;

    let root_commit_id = repo.store().root_commit_id();
    let file_path = repo_path("file");

    let mut tx = repo.start_transaction();
    let mut create_commit = create_commit_fn(tx.repo_mut());
    let tree1 = create_tree(repo, &[(file_path, "1\n")]);
    let tree2 = create_tree(repo, &[(file_path, "1\n2\n")]);
    let commit1 = create_commit("commit1", &[root_commit_id], tree1);
    let commit2 = create_commit("commit2", &[commit1.id()], tree2);
    drop(create_commit);

    let domain = RevsetExpression::commit(commit2.id().clone());
    let mut annotator = FileAnnotator::from_commit(&commit2, file_path, None).block_on()?;
    annotator.compute(tx.repo(), &domain).block_on()?;
    assert_eq!(annotator.pending_commits().collect_vec(), [commit1.id()]);

    // commit1 doesn't have to be visited if only the line added by commit2 is
    // selected.
    let line_ranges = LineRanges::new(iter::once(1..2));
    let mut annotator =
        FileAnnotator::from_commit(&commit2, file_path, Some(&line_ranges)).block_on()?;
    annotator.compute(tx.repo(), &domain).block_on()?;
    assert!(annotator.pending_commits().next().is_none());
    Ok(())
}

#[test]
fn test_annotate_line_ranges_match_full_annotation() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let root_commit_id = repo.store().root_commit_id();
    let file_path = repo_path("file");

    // 6
    // |
    // 5
    // |\
    // | 4  (edits the bottom half)
    // | |
    // 3 |  (edits the top half)
    // |/
    // 2
    // |
    // 1
    let content1 = (0..30)
        .map(|i| match i % 5 {
            4 => "dup\n".to_owned(),
            _ => format!("1-{i}\n"),
        })
        .collect_vec();
    let lines1 = content1.iter().map(String::as_str).collect_vec();

    let mut lines2 = lines1.clone();
    lines2.splice(3..3, ["2a\n", "dup\n"]);
    lines2[12] = "2b\n";

    let mut lines3 = lines2.clone();
    lines3.drain(5..8);
    lines3.splice(1..1, ["3a\n", "dup\n", "3b\n"]);

    let mut lines4 = lines2.clone();
    lines4[20] = "4a\n";
    lines4.drain(24..26);
    lines4.extend(["dup\n", "4b\n"]);

    // Apply the changes of both sides, and add a line in the merge itself.
    let mut lines5 = lines4.clone();
    lines5.drain(5..8);
    lines5.splice(1..1, ["3a\n", "dup\n", "3b\n"]);
    lines5.insert(16, "5\n");

    let mut lines6 = lines5.clone();
    lines6.remove(0);
    lines6.splice(10..12, ["6a\n", "dup\n", "6b\n"]);

    let mut tx = repo.start_transaction();
    let mut create_commit = create_commit_fn(tx.repo_mut());
    let [tree1, tree2, tree3, tree4, tree5, tree6] =
        [&lines1, &lines2, &lines3, &lines4, &lines5, &lines6]
            .map(|lines| create_tree(repo, &[(file_path, lines.concat().as_str())]));
    let commit1 = create_commit("commit1", &[root_commit_id], tree1);
    let commit2 = create_commit("commit2", &[commit1.id()], tree2);
    let commit3 = create_commit("commit3", &[commit2.id()], tree3);
    let commit4 = create_commit("commit4", &[commit2.id()], tree4);
    let commit5 = create_commit("commit5", &[commit3.id(), commit4.id()], tree5);
    let commit6 = create_commit("commit6", &[commit5.id()], tree6);
    drop(create_commit);

    let compute = |line_ranges: Option<&LineRanges>| {
        let mut annotator = FileAnnotator::from_commit(&commit6, file_path, line_ranges)
            .block_on()
            .unwrap();
        annotator
            .compute(tx.repo(), &RevsetExpression::all())
            .block_on()
            .unwrap();
        annotator.to_annotation()
    };

    let full_annotation = compute(None);
    let full_origins = full_annotation.line_origins().collect_vec();
    assert_eq!(full_origins.len(), lines6.len());
    // Every commit should contribute to the file.
    let num_origin_commits = full_origins
        .iter()
        .map(|(origin, _)| origin.unwrap().commit.id())
        .unique()
        .count();
    assert_eq!(num_origin_commits, 6);

    let assert_matches_full = |line_ranges: &[Range<usize>]| {
        let annotation = compute(Some(&LineRanges::new(line_ranges.iter().cloned())));
        let origins = annotation.line_origins().collect_vec();
        assert_eq!(
            origins.len(),
            full_origins.len(),
            "ranges {line_ranges:?} changed the number of lines"
        );
        for (i, ((origin, line), (full_origin, full_line))) in
            origins.iter().zip(&full_origins).enumerate()
        {
            assert_eq!(
                line, full_line,
                "ranges {line_ranges:?} changed the content of line {i}"
            );
            if line_ranges.iter().any(|range| range.contains(&i)) {
                assert_eq!(
                    origin, full_origin,
                    "ranges {line_ranges:?} changed the origin of selected line {i}"
                );
            } else {
                assert!(
                    origin.is_err(),
                    "ranges {line_ranges:?} resolved unselected line {i}"
                );
            }
        }
    };

    for start in 0..=lines6.len() {
        for end in start..=lines6.len() {
            assert_matches_full(slice::from_ref(&(start..end)));
        }
    }
    // Gaps, unsorted and overlapping ranges, and alternating lines.
    assert_matches_full(&[0..3, 10..12, 30..33]);
    assert_matches_full(&[20..28, 5..15, 14..22]);
    assert_matches_full(&[7..8, 9..10, 11..12, 13..14]);
    Ok(())
}
