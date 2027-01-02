// Copyright 2023 The Jujutsu Authors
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

use std::collections::HashMap;

use futures::StreamExt as _;
use itertools::Itertools as _;
use jj_core::backend::CommitId;
use jj_core::backend::CopyHistory;
use jj_core::backend::CopyRecord;
use jj_core::backend::FileId;
use jj_core::backend::MergedTreeValue;
use jj_core::backend::MergedTreeValueExt as _;
use jj_core::backend::TreeId;
use jj_core::backend::TreeValue;
use jj_core::conflict_labels::ConflictLabels;
use jj_core::copies::CopiesTreeDiffEntryPath;
use jj_core::copies::CopyHistoryDiffTerm;
use jj_core::copies::CopyHistorySource;
use jj_core::copies::CopyOperation;
use jj_core::copies::CopyRecords;
use jj_core::files;
use jj_core::matchers::EverythingMatcher;
use jj_core::matchers::FilesMatcher;
use jj_core::matchers::GlobsMatcher;
use jj_core::matchers::Matcher;
use jj_core::matchers::NothingMatcher;
use jj_core::matchers::PathGlobPattern;
use jj_core::matchers::PrefixMatcher;
use jj_core::merge::Diff;
use jj_core::merge::Merge;
use jj_core::merged_tree::DiffFilesAndTrees;
use jj_core::merged_tree::MergedTree;
use jj_core::merged_tree::TreeDiffEntry;
use jj_core::merged_tree::TreeDiffStreamImpl;
use jj_core::merged_tree_builder::MergedTreeBuilder;
use jj_core::repo_path::RepoPath;
use jj_core::repo_path::RepoPathBuf;
use jj_core::tree::Tree;
use jj_lib::repo::Repo as _;
use pollster::FutureExt as _;
use pretty_assertions::assert_eq;
use testutils::TestRepo;
use testutils::TestResult;
use testutils::TestTreeBuilder;
use testutils::assert_tree_eq;
use testutils::create_single_tree;
use testutils::create_tree;
use testutils::create_tree_with_copy_history;
use testutils::create_tree_with_copy_id;
use testutils::repo_path;
use testutils::repo_path_buf;
use testutils::repo_path_component;
use testutils::test_backend::TestBackend;
use testutils::write_copy_histories;

fn diff_entry_tuple(diff: TreeDiffEntry) -> (RepoPathBuf, (MergedTreeValue, MergedTreeValue)) {
    let values = diff.values.unwrap();
    (diff.path, (values.before, values.after))
}

fn diff_stream_sequential_equals_concurrent(
    tree1: &MergedTree,
    tree2: &MergedTree,
    matcher: &dyn Matcher,
) {
    let diff_with_concurrency = |max_concurrent_reads| {
        tree1.store().clear_caches();
        TreeDiffStreamImpl::new(
            tree1,
            tree2,
            matcher,
            &DiffFilesAndTrees,
            max_concurrent_reads,
        )
        .map(|diff| (diff.path, diff.values.unwrap()))
        .collect::<Vec<_>>()
        .block_on()
    };
    assert_eq!(diff_with_concurrency(1), diff_with_concurrency(10));
}

/// Test that a tree built with no changes on top of an add/add conflict does
/// not get resolved.
#[test]
fn test_merged_tree_builder_no_overrides() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;
    let store = repo.store();

    let path1 = repo_path("dir/file");
    let tree1 = create_single_tree(repo, &[(path1, "foo")]);
    let tree2 = create_single_tree(repo, &[(path1, "bar")]);
    let tree3 = create_single_tree(repo, &[(path1, "bar")]);

    let base_tree = MergedTree::new(
        store.clone(),
        Merge::from_vec(vec![
            tree2.id().clone(),
            tree1.id().clone(),
            tree3.id().clone(),
        ]),
        ConflictLabels::from_vec(vec!["tree 2".into(), "tree 1".into(), "tree 3".into()]),
    );
    let tree_builder = MergedTreeBuilder::new(base_tree.clone());
    let tree = tree_builder.write_tree().block_on()?;
    assert_tree_eq!(tree, base_tree);
    Ok(())
}

#[test]
fn test_merged_tree_builder_resolves_file_conflict_override() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let path = repo_path("dir/file");
    let initial_base = create_tree(repo, &[(path, "initial_base\n")]);
    let initial_left = create_tree(repo, &[(path, "initial_left\n")]);
    let initial_right = create_tree(repo, &[(path, "initial_right\n")]);
    let initial_conflict_tree = MergedTree::merge(Merge::from_vec(vec![
        (initial_left, "left".into()),
        (initial_base, "base".into()),
        (initial_right, "right".into()),
    ]))
    .block_on()?;
    assert!(initial_conflict_tree.has_conflict());

    let base_tree = create_single_tree(repo, &[(path, "a\nb\nc\n")]);
    let left_tree = create_single_tree(repo, &[(path, "a1\nb\nc\n")]);
    let right_tree = create_single_tree(repo, &[(path, "a\nb\nc1\n")]);

    let mut tree_builder = MergedTreeBuilder::new(initial_conflict_tree);
    tree_builder.set_or_remove_merge(
        path.to_owned(),
        Merge::from_vec(vec![
            left_tree.path_value(path).block_on()?,
            base_tree.path_value(path).block_on()?,
            right_tree.path_value(path).block_on()?,
        ]),
    )?;
    let tree = tree_builder.write_tree().block_on()?;
    let expected_tree = create_single_tree(repo, &[(path, "a1\nb\nc1\n")]);
    assert_eq!(
        *tree.tree_ids(),
        Merge::resolved(expected_tree.id().clone())
    );
    Ok(())
}

/// Test that a trivial conflict override on top of a conflicted base tree gets
/// resolved.
#[test]
fn test_merged_tree_builder_resolves_trivial_conflict_override() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let path = repo_path("dir/file");
    let initial_base = create_tree(repo, &[(path, "initial_base\n")]);
    let initial_left = create_tree(repo, &[(path, "initial_left\n")]);
    let initial_right = create_tree(repo, &[(path, "initial_right\n")]);
    let initial_conflict_tree = MergedTree::merge(Merge::from_vec(vec![
        (initial_left, "left".into()),
        (initial_base, "base".into()),
        (initial_right, "right".into()),
    ]))
    .block_on()?;
    assert!(initial_conflict_tree.has_conflict());

    let base_tree = create_single_tree(repo, &[(path, "foo")]);
    let resolved_tree = create_single_tree(repo, &[(path, "bar")]);

    let mut tree_builder = MergedTreeBuilder::new(initial_conflict_tree);
    tree_builder.set_or_remove_merge(
        path.to_owned(),
        Merge::from_vec(vec![
            resolved_tree.path_value(path).block_on()?,
            base_tree.path_value(path).block_on()?,
            resolved_tree.path_value(path).block_on()?,
        ]),
    )?;
    let tree = tree_builder.write_tree().block_on()?;
    assert_eq!(
        *tree.tree_ids(),
        Merge::resolved(resolved_tree.id().clone())
    );
    Ok(())
}

#[test]
fn test_merged_tree_builder_incremental_conflict_resolution() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let path1 = repo_path("dir1/file1");
    let path2 = repo_path("dir2/file2");
    let side1 = create_tree(repo, &[(path1, "side1"), (path2, "base")]);
    let base1 = create_tree(repo, &[(path1, "base"), (path2, "base")]);
    let side2 = create_tree(repo, &[(path1, "side2"), (path2, "side2")]);
    let base2 = create_tree(repo, &[(path1, "base"), (path2, "base")]);
    let side3 = create_tree(repo, &[(path1, "base"), (path2, "side3")]);

    let merged_tree = MergedTree::merge(Merge::from_vec(vec![
        (side1, "side 1".into()),
        (base1, "base 1".into()),
        (side2, "side 2".into()),
        (base2, "base 2".into()),
        (side3, "side 3".into()),
    ]))
    .block_on()?;
    assert_eq!(merged_tree.tree_ids().num_sides(), 3);

    // Resolve only the first conflict; the tree should simplify from 3 sides to
    // 2 sides while the second conflict directory remains conflicted.
    let expected_tree = create_tree(repo, &[(path1, "resolved1"), (path2, "resolved2")]);
    let mut builder1 = MergedTreeBuilder::new(merged_tree);
    builder1.set_or_remove_merge(
        path1.to_owned(),
        expected_tree.path_value(path1).block_on()?,
    )?;
    let partially_resolved = builder1.write_tree().block_on()?;
    assert_eq!(partially_resolved.tree_ids().num_sides(), 2);
    assert_eq!(
        partially_resolved.labels(),
        &ConflictLabels::from_vec(vec!["side 2".into(), "base 2".into(), "side 3".into()])
    );
    assert_tree_eq!(
        partially_resolved,
        partially_resolved.clone().resolve().block_on()?
    );

    // Resolve the second conflict in a follow-up builder; the whole tree should now be resolved.
    let mut builder2 = MergedTreeBuilder::new(partially_resolved);
    builder2.set_or_remove_merge(
        path2.to_owned(),
        expected_tree.path_value(path2).block_on()?,
    )?;
    let fully_resolved = builder2.write_tree().block_on()?;
    assert_tree_eq!(fully_resolved, expected_tree);
    Ok(())
}

#[test]
fn test_merged_tree_builder_file_dir_conflict_replaced_by_dir() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let foo_path = repo_path("foo");
    let foo_a_path = repo_path("foo/a");
    let foo_bar_path = repo_path("foo/bar");
    let base = create_tree(repo, &[(foo_path, "base")]);
    let side1 = create_tree(repo, &[(foo_a_path, "left")]);
    let side2 = create_tree(repo, &[(foo_path, "right")]);

    let merged_tree = MergedTree::merge(Merge::from_vec(vec![
        (side1, "side 1".into()),
        (base, "base".into()),
        (side2, "side 2".into()),
    ]))
    .block_on()?;
    assert!(merged_tree.has_conflict());

    let expected_tree = create_tree(repo, &[(foo_bar_path, "resolved")]);
    let mut builder = MergedTreeBuilder::new(merged_tree);
    builder.set_or_remove(foo_path.to_owned(), None);
    builder.set_or_remove_merge(
        foo_bar_path.to_owned(),
        expected_tree.path_value(foo_bar_path).block_on()?,
    )?;
    let actual_tree = builder.write_tree().block_on()?;
    assert_tree_eq!(actual_tree, expected_tree);
    Ok(())
}

#[test]
fn test_merged_tree_builder_resolved_tree_override() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let foo_path = repo_path("foo");
    let foo_a_path = repo_path("foo/a");
    let foo_b_path = repo_path("foo/b");
    let foo_c_path = repo_path("foo/c");

    let base_tree = create_tree(repo, &[(foo_a_path, "1")]);
    let replacement_tree = create_tree(repo, &[(foo_b_path, "2")]);
    let expected_with_child = create_tree(repo, &[(foo_b_path, "2"), (foo_c_path, "3")]);

    let foo_value = replacement_tree.path_value(foo_path).block_on()?;
    assert!(foo_value.is_resolved());
    assert!(foo_value.is_tree());

    let mut builder1 = MergedTreeBuilder::new(base_tree.clone());
    builder1.set_or_remove(
        foo_path.to_owned(),
        foo_value.clone().into_resolved().unwrap(),
    );
    let result1 = builder1.write_tree().block_on()?;
    assert_tree_eq!(result1, replacement_tree);

    let mut builder2 = MergedTreeBuilder::new(base_tree);
    builder2.set_or_remove_merge(foo_path.to_owned(), foo_value)?;
    builder2.set_or_remove_merge(
        foo_c_path.to_owned(),
        expected_with_child.path_value(foo_c_path).block_on()?,
    )?;
    let result2 = builder2.write_tree().block_on()?;
    assert_tree_eq!(result2, expected_with_child);
    Ok(())
}

#[test]
fn test_merged_tree_builder_file_dir_conflict_override() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let foo_path = repo_path("foo");
    let foo_a_path = repo_path("foo/a");
    let base = create_tree(repo, &[(foo_a_path, "base")]);
    let side1 = create_tree(repo, &[(foo_a_path, "left")]);
    let side2 = create_tree(repo, &[(foo_path, "right_file")]);

    let merged_tree = MergedTree::merge(Merge::from_vec(vec![
        (side1, "side 1".into()),
        (base, "base".into()),
        (side2, "side 2".into()),
    ]))
    .block_on()?;
    let foo_merge = merged_tree.path_value(foo_path).block_on()?;
    assert!(!foo_merge.is_resolved());
    assert!(!foo_merge.is_tree());

    let mut builder = MergedTreeBuilder::new(merged_tree.clone());
    builder.set_or_remove_merge(foo_path.to_owned(), foo_merge)?;
    let actual_tree = builder.write_tree().block_on()?;
    assert_tree_eq!(actual_tree, merged_tree);
    Ok(())
}

/// `write_tree()` doesn't merge trees, so it can't write a conflicted override
/// whose terms are trees.
#[test]
#[should_panic(expected = "unresolved merges of trees")]
fn test_merged_tree_builder_rejects_unresolved_tree_override() {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let dir_path = repo_path("dir");
    let file_a_path = repo_path("dir/a");
    let file_b_path = repo_path("dir/b");
    let base = create_tree(repo, &[(file_a_path, "base")]);
    let side1 = create_tree(repo, &[(file_a_path, "left")]);
    let side2 = create_tree(repo, &[(file_a_path, "right"), (file_b_path, "2")]);

    let merged_tree = MergedTree::merge(Merge::from_vec(vec![
        (side1, "side 1".into()),
        (base, "base".into()),
        (side2, "side 2".into()),
    ]))
    .block_on()
    .unwrap();
    let dir_merge = merged_tree.path_value(dir_path).block_on().unwrap();
    assert!(dir_merge.is_tree() && !dir_merge.is_resolved());

    let mut builder = MergedTreeBuilder::new(merged_tree);
    builder
        .set_or_remove_merge(dir_path.to_owned(), dir_merge)
        .unwrap();
    builder.write_tree().block_on().unwrap();
}

/// `write_tree_unresolved()` writes a conflicted override as it is, even if
/// it could be resolved, and keeps the sides and labels of the base tree,
/// even if they end up the same.
#[test]
fn test_merged_tree_builder_write_tree_unresolved() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;
    let store = repo.store();

    let conflicted_path = repo_path("conflicted");
    let mergeable_path = repo_path("dir/mergeable");
    let base = create_single_tree(repo, &[(conflicted_path, "base")]);
    let side1 = create_single_tree(repo, &[(conflicted_path, "side1")]);
    let side2 = create_single_tree(repo, &[(conflicted_path, "side2")]);
    let labels = ConflictLabels::from_vec(vec!["side 1".into(), "base".into(), "side 2".into()]);
    let new_tree = |side1: &Tree, base: &Tree, side2: &Tree| {
        let tree_ids = [side1, base, side2].map(|tree| tree.id().clone());
        MergedTree::new(
            store.clone(),
            Merge::from_vec(tree_ids.to_vec()),
            labels.clone(),
        )
    };
    let base_tree = new_tree(&side1, &base, &side2);

    // A conflict that can be resolved by merging the file contents
    let mergeable_base = create_single_tree(repo, &[(mergeable_path, "a\nb\nc\n")]);
    let mergeable_side1 = create_single_tree(repo, &[(mergeable_path, "A\nb\nc\n")]);
    let mergeable_side2 = create_single_tree(repo, &[(mergeable_path, "a\nb\nC\n")]);
    let mergeable_value = new_tree(&mergeable_side1, &mergeable_base, &mergeable_side2)
        .path_value(mergeable_path)
        .block_on()?;
    assert!(!mergeable_value.is_resolved());

    let mut tree_builder = MergedTreeBuilder::new(base_tree.clone());
    tree_builder.set_or_remove_merge(mergeable_path.to_owned(), mergeable_value.clone())?;
    let tree = tree_builder.write_tree_unresolved().block_on()?;
    let expected_tree = new_tree(
        &create_single_tree(
            repo,
            &[(conflicted_path, "side1"), (mergeable_path, "A\nb\nc\n")],
        ),
        &create_single_tree(
            repo,
            &[(conflicted_path, "base"), (mergeable_path, "a\nb\nc\n")],
        ),
        &create_single_tree(
            repo,
            &[(conflicted_path, "side2"), (mergeable_path, "a\nb\nC\n")],
        ),
    );
    assert_tree_eq!(tree, expected_tree);
    // `write_tree()` resolves the conflict
    let mut tree_builder = MergedTreeBuilder::new(base_tree.clone());
    tree_builder.set_or_remove_merge(mergeable_path.to_owned(), mergeable_value)?;
    let tree = tree_builder.write_tree().block_on()?;
    let resolved_value = tree.path_value(mergeable_path).block_on()?;
    assert!(resolved_value.is_resolved());

    // Replacing the only conflict by a resolved value makes all sides the same
    let resolved_value = create_tree(repo, &[(conflicted_path, "side1")])
        .path_value(conflicted_path)
        .block_on()?
        .into_resolved()
        .unwrap();
    let mut tree_builder = MergedTreeBuilder::new(base_tree.clone());
    tree_builder.set_or_remove(conflicted_path.to_owned(), resolved_value.clone());
    let tree = tree_builder.write_tree_unresolved().block_on()?;
    assert_tree_eq!(tree, new_tree(&side1, &side1, &side1));
    // `write_tree()` simplifies the sides
    let mut tree_builder = MergedTreeBuilder::new(base_tree);
    tree_builder.set_or_remove(conflicted_path.to_owned(), resolved_value);
    let tree = tree_builder.write_tree().block_on()?;
    assert_tree_eq!(
        tree,
        MergedTree::resolved(store.clone(), side1.id().clone())
    );
    Ok(())
}

/// `write_tree_unresolved()` accepts a conflicted override whose terms are
/// trees. Overrides below it are applied to the tree in each term.
#[test]
fn test_merged_tree_builder_write_tree_unresolved_tree_override() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;
    let store = repo.store();

    let dir_path = repo_path("dir");
    let file_a_path = repo_path("dir/a");
    let file_b_path = repo_path("dir/b");
    let base = create_single_tree(repo, &[(file_a_path, "base")]);
    let side1 = create_single_tree(repo, &[(file_a_path, "left")]);
    let side2 = create_single_tree(repo, &[(file_a_path, "right")]);
    let labels = ConflictLabels::from_vec(vec!["side 1".into(), "base".into(), "side 2".into()]);
    let new_tree = |tree_ids: [&TreeId; 3]| {
        let tree_ids = tree_ids.map(Clone::clone);
        MergedTree::new(
            store.clone(),
            Merge::from_vec(tree_ids.to_vec()),
            labels.clone(),
        )
    };
    let source_tree = new_tree([side1.id(), base.id(), side2.id()]);
    let dir_merge = source_tree.path_value(dir_path).block_on()?;
    assert!(dir_merge.is_tree() && !dir_merge.is_resolved());
    let empty_tree = new_tree([store.empty_tree_id(); 3]);

    let mut tree_builder = MergedTreeBuilder::new(empty_tree.clone());
    tree_builder.set_or_remove_merge(dir_path.to_owned(), dir_merge.clone())?;
    let tree = tree_builder.write_tree_unresolved().block_on()?;
    assert_tree_eq!(tree, source_tree);

    let mut tree_builder = MergedTreeBuilder::new(empty_tree);
    tree_builder.set_or_remove_merge(dir_path.to_owned(), dir_merge)?;
    tree_builder.set_or_remove_merge(
        file_b_path.to_owned(),
        create_tree(repo, &[(file_b_path, "2")])
            .path_value(file_b_path)
            .block_on()?,
    )?;
    let tree = tree_builder.write_tree_unresolved().block_on()?;
    let expected_side = |contents| {
        create_single_tree(repo, &[(file_a_path, contents), (file_b_path, "2")])
            .id()
            .clone()
    };
    assert_tree_eq!(
        tree,
        new_tree([
            &expected_side("left"),
            &expected_side("base"),
            &expected_side("right"),
        ])
    );
    Ok(())
}

#[test]
fn test_merged_tree_builder_dir_and_child_overrides() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let foo_path = repo_path("foo");
    let foo_a_path = repo_path("foo/a");
    let foo_b_path = repo_path("foo/b");
    let foo_c_path = repo_path("foo/c");

    // Removing directory `foo` while setting `foo/b` discards `foo/a`.
    let base_tree = create_tree(repo, &[(foo_a_path, "1")]);
    let expected_tree = create_tree(repo, &[(foo_b_path, "2")]);
    let mut builder = MergedTreeBuilder::new(base_tree);
    builder.set_or_remove(foo_path.to_owned(), None);
    builder.set_or_remove_merge(
        foo_b_path.to_owned(),
        expected_tree.path_value(foo_b_path).block_on()?,
    )?;
    let actual_tree = builder.write_tree().block_on()?;
    assert_tree_eq!(actual_tree, expected_tree);

    // Replacing directory `foo` with a file while also removing `foo/a`
    // discards `foo/b` and writes `foo` as a file.
    let base_tree = create_tree(repo, &[(foo_a_path, "1"), (foo_b_path, "2")]);
    let expected_tree = create_tree(repo, &[(foo_path, "file")]);
    let mut builder = MergedTreeBuilder::new(base_tree);
    builder.set_or_remove_merge(
        foo_path.to_owned(),
        expected_tree.path_value(foo_path).block_on()?,
    )?;
    builder.set_or_remove(foo_a_path.to_owned(), None);
    let actual_tree = builder.write_tree().block_on()?;
    assert_tree_eq!(actual_tree, expected_tree);

    // Replacing directory `foo` with another `TreeValue::Tree` while also
    // setting `foo/c` starts from the replacement subtree rather than the base
    // subtree.
    let base_tree = create_tree(repo, &[(foo_a_path, "1")]);
    let replacement_tree = create_tree(repo, &[(foo_b_path, "2")]);
    let expected_tree = create_tree(repo, &[(foo_b_path, "2"), (foo_c_path, "3")]);
    let mut builder = MergedTreeBuilder::new(base_tree);
    builder.set_or_remove_merge(
        foo_path.to_owned(),
        replacement_tree.path_value(foo_path).block_on()?,
    )?;
    builder.set_or_remove_merge(
        foo_c_path.to_owned(),
        expected_tree.path_value(foo_c_path).block_on()?,
    )?;
    let actual_tree = builder.write_tree().block_on()?;
    assert_tree_eq!(actual_tree, expected_tree);

    // Replacing directory `foo` with a file while also setting `foo/c` ignores
    // `foo/c`.
    let base_tree = create_tree(repo, &[(foo_a_path, "1")]);
    let expected_tree = create_tree(repo, &[(foo_path, "file")]);
    let foo_c_tree = create_tree(repo, &[(foo_c_path, "3")]);
    let mut builder = MergedTreeBuilder::new(base_tree);
    builder.set_or_remove_merge(
        foo_path.to_owned(),
        expected_tree.path_value(foo_path).block_on()?,
    )?;
    builder.set_or_remove_merge(
        foo_c_path.to_owned(),
        foo_c_tree.path_value(foo_c_path).block_on()?,
    )?;
    let actual_tree = builder.write_tree().block_on()?;
    assert_tree_eq!(actual_tree, expected_tree);
    Ok(())
}

/// Test that resolved overrides are applied to all terms of a conflicted base
/// tree, including in directories that are shared between the terms.
#[test]
fn test_merged_tree_builder_resolved_overrides_on_conflict() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;
    let store = repo.store();

    let conflicted_path = repo_path("dir/conflicted");
    let unchanged_path = repo_path("dir/unchanged");
    let shared_path = repo_path("shared/file");
    let added_path = repo_path("shared/added");
    let base = create_single_tree(
        repo,
        &[
            (conflicted_path, "base"),
            (unchanged_path, "unchanged"),
            (shared_path, "shared"),
        ],
    );
    let side1 = create_single_tree(
        repo,
        &[
            (conflicted_path, "side1"),
            (unchanged_path, "unchanged"),
            (shared_path, "shared"),
        ],
    );
    let side2 = create_single_tree(
        repo,
        &[
            (conflicted_path, "side2"),
            (unchanged_path, "unchanged"),
            (shared_path, "shared"),
        ],
    );
    let base_tree = MergedTree::new(
        store.clone(),
        Merge::from_vec(vec![
            side1.id().clone(),
            base.id().clone(),
            side2.id().clone(),
        ]),
        ConflictLabels::from_vec(vec!["side 1".into(), "base".into(), "side 2".into()]),
    );

    let values = create_tree(
        repo,
        &[(conflicted_path, "resolved"), (added_path, "added")],
    );
    let test_backend: &TestBackend = store.backend_impl().unwrap();
    let written_before = test_backend.num_tree_writes();
    let mut tree_builder = MergedTreeBuilder::new(base_tree.clone());
    tree_builder.set_or_remove_merge(
        conflicted_path.to_owned(),
        values.path_value(conflicted_path).block_on()?,
    )?;
    tree_builder.set_or_remove_merge(
        added_path.to_owned(),
        values.path_value(added_path).block_on()?,
    )?;
    let tree = tree_builder.write_tree().block_on()?;
    // `shared/`, `dir/`, and the root tree are each written only once.
    assert_eq!(test_backend.num_tree_writes() - written_before, 3);
    let expected = create_single_tree(
        repo,
        &[
            (conflicted_path, "resolved"),
            (unchanged_path, "unchanged"),
            (shared_path, "shared"),
            (added_path, "added"),
        ],
    );
    assert_eq!(*tree.tree_ids(), Merge::resolved(expected.id().clone()));

    // Resolving the conflict to match any term reuses that term's trees across
    // all terms without writing any new trees, regardless of the order in which
    // the terms are processed.
    for term in [&side1, &base, &side2] {
        let written_before = test_backend.num_tree_writes();
        let mut tree_builder = MergedTreeBuilder::new(base_tree.clone());
        tree_builder.set_or_remove_merge(
            conflicted_path.to_owned(),
            Merge::normal(term.path_value(conflicted_path).block_on()?.unwrap()),
        )?;
        let tree = tree_builder.write_tree().block_on()?;
        assert_eq!(test_backend.num_tree_writes() - written_before, 0);
        assert_eq!(*tree.tree_ids(), Merge::resolved(term.id().clone()));
    }
    Ok(())
}

/// Test that each term of a conflicted override is applied to the
/// corresponding term of the base tree, including in directories that don't
/// exist in the base tree.
#[test]
fn test_merged_tree_builder_conflicted_override() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;
    let store = repo.store();

    let conflicted_path = repo_path("conflicted");
    let added_path = repo_path("new_dir/subdir/added");
    let base = create_single_tree(repo, &[(conflicted_path, "base")]);
    let side1 = create_single_tree(repo, &[(conflicted_path, "side1")]);
    let side2 = create_single_tree(repo, &[(conflicted_path, "side2")]);
    let labels = ConflictLabels::from_vec(vec!["side 1".into(), "base".into(), "side 2".into()]);
    let base_tree = MergedTree::new(
        store.clone(),
        Merge::from_vec(vec![
            side1.id().clone(),
            base.id().clone(),
            side2.id().clone(),
        ]),
        labels.clone(),
    );

    // An add/add conflict
    let added_tree = MergedTree::new(
        store.clone(),
        Merge::from_vec(vec![
            create_single_tree(repo, &[(added_path, "side1")])
                .id()
                .clone(),
            store.empty_tree_id().clone(),
            create_single_tree(repo, &[(added_path, "side2")])
                .id()
                .clone(),
        ]),
        labels.clone(),
    );
    let mut tree_builder = MergedTreeBuilder::new(base_tree);
    tree_builder.set_or_remove_merge(
        added_path.to_owned(),
        added_tree.path_value(added_path).block_on()?,
    )?;
    let tree = tree_builder.write_tree().block_on()?;
    let expected_side1 =
        create_single_tree(repo, &[(conflicted_path, "side1"), (added_path, "side1")]);
    let expected_side2 =
        create_single_tree(repo, &[(conflicted_path, "side2"), (added_path, "side2")]);
    assert_tree_eq!(
        tree,
        MergedTree::new(
            store.clone(),
            Merge::from_vec(vec![
                expected_side1.id().clone(),
                base.id().clone(),
                expected_side2.id().clone(),
            ]),
            labels,
        )
    );
    Ok(())
}

/// Test a conflicted override at a path that also has a removal below it. The
/// subtree should be replaced by each term of the conflicted override.
#[test]
fn test_merged_tree_builder_conflicted_override_with_removal_below() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;
    let store = repo.store();

    let conflicted_path = repo_path("conflicted");
    let dir_path = repo_path("dir");
    let dir_file_path = repo_path("dir/file");
    let labels = ConflictLabels::from_vec(vec!["side 1".into(), "base".into(), "side 2".into()]);
    let create_conflict =
        |side1: &[(&RepoPath, &str)], base: &[(&RepoPath, &str)], side2: &[(&RepoPath, &str)]| {
            MergedTree::new(
                store.clone(),
                Merge::from_vec(vec![
                    create_single_tree(repo, side1).id().clone(),
                    create_single_tree(repo, base).id().clone(),
                    create_single_tree(repo, side2).id().clone(),
                ]),
                labels.clone(),
            )
        };
    let base_tree = create_conflict(
        &[(conflicted_path, "side1"), (dir_file_path, "file")],
        &[(conflicted_path, "base"), (dir_file_path, "file")],
        &[(conflicted_path, "side2"), (dir_file_path, "file")],
    );

    // Replace the directory by a modify/delete conflict
    let dir_values = create_conflict(&[(dir_path, "side1")], &[], &[(dir_path, "side2")]);
    let mut tree_builder = MergedTreeBuilder::new(base_tree);
    tree_builder.set_or_remove_merge(
        dir_path.to_owned(),
        dir_values.path_value(dir_path).block_on()?,
    )?;
    tree_builder.set_or_remove(dir_file_path.to_owned(), None);
    let tree = tree_builder.write_tree().block_on()?;
    assert_tree_eq!(
        tree,
        create_conflict(
            &[(conflicted_path, "side1"), (dir_path, "side1")],
            &[(conflicted_path, "base")],
            &[(conflicted_path, "side2"), (dir_path, "side2")],
        )
    );
    Ok(())
}

/// Test a resolved override with a file at a path that has conflicted
/// overrides below it. The override at the path should take precedence in all
/// terms.
#[test]
fn test_merged_tree_builder_resolved_override_with_conflicted_overrides_below() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;
    let store = repo.store();

    let conflicted_path = repo_path("conflicted");
    let dir_path = repo_path("dir");
    let dir_file_path = repo_path("dir/file");
    let labels = ConflictLabels::from_vec(vec!["side 1".into(), "base".into(), "side 2".into()]);
    let create_conflict =
        |side1: &[(&RepoPath, &str)], base: &[(&RepoPath, &str)], side2: &[(&RepoPath, &str)]| {
            MergedTree::new(
                store.clone(),
                Merge::from_vec(vec![
                    create_single_tree(repo, side1).id().clone(),
                    create_single_tree(repo, base).id().clone(),
                    create_single_tree(repo, side2).id().clone(),
                ]),
                labels.clone(),
            )
        };
    let base_tree = create_conflict(
        &[(conflicted_path, "side1")],
        &[(conflicted_path, "base")],
        &[(conflicted_path, "side2")],
    );

    let dir_value = create_tree(repo, &[(dir_path, "file")]);
    // An add/add conflict
    let dir_file_values = create_conflict(
        &[(dir_file_path, "side1")],
        &[],
        &[(dir_file_path, "side2")],
    );
    let mut tree_builder = MergedTreeBuilder::new(base_tree);
    tree_builder.set_or_remove_merge(
        dir_path.to_owned(),
        dir_value.path_value(dir_path).block_on()?,
    )?;
    tree_builder.set_or_remove_merge(
        dir_file_path.to_owned(),
        dir_file_values.path_value(dir_file_path).block_on()?,
    )?;
    let tree = tree_builder.write_tree().block_on()?;
    assert_tree_eq!(
        tree,
        create_conflict(
            &[(conflicted_path, "side1"), (dir_path, "file")],
            &[(conflicted_path, "base"), (dir_path, "file")],
            &[(conflicted_path, "side2"), (dir_path, "file")],
        )
    );
    Ok(())
}

/// Test that overrides below a path are applied to the tree at the path if
/// there's an override with a tree at the path.
#[test]
fn test_merged_tree_builder_tree_override_with_overrides_below() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let dir_path = repo_path("dir");
    let base_file_path = repo_path("dir/base");
    let override_file_path = repo_path("dir/override");
    let added_file_path = repo_path("dir/added");
    let base_tree = create_tree(repo, &[(base_file_path, "base")]);
    let values = create_tree(
        repo,
        &[(override_file_path, "override"), (added_file_path, "added")],
    );
    let dir_value = create_tree(repo, &[(override_file_path, "override")])
        .path_value(dir_path)
        .block_on()?;

    // The base tree's `dir` is ignored, and `dir/added` is added to the tree at
    // `dir`
    let mut tree_builder = MergedTreeBuilder::new(base_tree.clone());
    tree_builder.set_or_remove_merge(dir_path.to_owned(), dir_value.clone())?;
    tree_builder.set_or_remove_merge(
        added_file_path.to_owned(),
        values.path_value(added_file_path).block_on()?,
    )?;
    let tree = tree_builder.write_tree().block_on()?;
    assert_tree_eq!(tree, values);

    // If the tree at `dir` becomes empty, `dir` is removed
    let mut tree_builder = MergedTreeBuilder::new(base_tree);
    tree_builder.set_or_remove_merge(dir_path.to_owned(), dir_value)?;
    tree_builder.set_or_remove(override_file_path.to_owned(), None);
    let tree = tree_builder.write_tree().block_on()?;
    assert_tree_eq!(tree, create_tree(repo, &[]));
    Ok(())
}

/// Test replacing a file by a directory and a directory by a file.
#[test]
fn test_merged_tree_builder_file_dir_replacement() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let file_path = repo_path("file");
    let file_child_path = repo_path("file/child");
    let dir_path = repo_path("dir");
    let dir_child_path = repo_path("dir/child");
    let base_tree = create_tree(repo, &[(file_path, "file"), (dir_child_path, "child")]);

    let values = create_tree(
        repo,
        &[(file_child_path, "new child"), (dir_path, "new file")],
    );
    let mut tree_builder = MergedTreeBuilder::new(base_tree);
    tree_builder.set_or_remove(file_path.to_owned(), None);
    tree_builder.set_or_remove_merge(
        file_child_path.to_owned(),
        values.path_value(file_child_path).block_on()?,
    )?;
    tree_builder
        .set_or_remove_merge(dir_path.to_owned(), values.path_value(dir_path).block_on()?)?;
    tree_builder.set_or_remove(dir_child_path.to_owned(), None);
    let tree = tree_builder.write_tree().block_on()?;
    assert_eq!(*tree.tree_ids(), *values.tree_ids());
    Ok(())
}

/// Test overrides below a path that's a file in some terms of the base tree
/// and a directory in others. The file is replaced by a directory only if an
/// override below it sets a value.
#[test]
fn test_merged_tree_builder_overrides_below_base_file() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;
    let store = repo.store();

    let conflicted_path = repo_path("conflicted");
    let path = repo_path("path");
    let child_path = repo_path("path/child");
    let added_path = repo_path("path/added");
    let tree_path = repo_path("path/tree");
    let tree_file_path = repo_path("path/tree/file");
    let labels = ConflictLabels::from_vec(vec!["side 1".into(), "base".into(), "side 2".into()]);
    let create_conflict =
        |side1: &[(&RepoPath, &str)], base: &[(&RepoPath, &str)], side2: &[(&RepoPath, &str)]| {
            MergedTree::new(
                store.clone(),
                Merge::from_vec(vec![
                    create_single_tree(repo, side1).id().clone(),
                    create_single_tree(repo, base).id().clone(),
                    create_single_tree(repo, side2).id().clone(),
                ]),
                labels.clone(),
            )
        };
    let base_tree = create_conflict(
        &[(conflicted_path, "side1"), (path, "file")],
        &[(conflicted_path, "base")],
        &[(conflicted_path, "side2"), (child_path, "child")],
    );

    // Removing `path/child` keeps the file
    let mut tree_builder = MergedTreeBuilder::new(base_tree.clone());
    tree_builder.set_or_remove(child_path.to_owned(), None);
    let tree = tree_builder.write_tree().block_on()?;
    assert_tree_eq!(
        tree,
        create_conflict(
            &[(conflicted_path, "side1"), (path, "file")],
            &[(conflicted_path, "base")],
            &[(conflicted_path, "side2")],
        )
    );

    // Adding `path/added` replaces the file
    let values = create_tree(repo, &[(added_path, "added")]);
    let mut tree_builder = MergedTreeBuilder::new(base_tree.clone());
    tree_builder.set_or_remove_merge(
        added_path.to_owned(),
        values.path_value(added_path).block_on()?,
    )?;
    let tree = tree_builder.write_tree().block_on()?;
    assert_tree_eq!(
        tree,
        create_conflict(
            &[(conflicted_path, "side1"), (added_path, "added")],
            &[(conflicted_path, "base"), (added_path, "added")],
            &[
                (conflicted_path, "side2"),
                (child_path, "child"),
                (added_path, "added"),
            ],
        )
    );

    // Adding a tree at `path/tree` replaces the file even if everything in the
    // tree is then removed
    let tree_value = create_tree(repo, &[(tree_file_path, "file")])
        .path_value(tree_path)
        .block_on()?;
    let mut tree_builder = MergedTreeBuilder::new(base_tree);
    tree_builder.set_or_remove_merge(tree_path.to_owned(), tree_value)?;
    tree_builder.set_or_remove(tree_file_path.to_owned(), None);
    let tree = tree_builder.write_tree().block_on()?;
    assert_tree_eq!(
        tree,
        create_conflict(
            &[(conflicted_path, "side1")],
            &[(conflicted_path, "base")],
            &[(conflicted_path, "side2"), (child_path, "child")],
        )
    );
    Ok(())
}

#[test]
fn test_path_value_and_entries() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    // Create a MergedTree
    let resolved_file_path = repo_path("dir1/subdir/resolved");
    let resolved_dir_path = &resolved_file_path.parent().unwrap();
    let conflicted_file_path = repo_path("dir2/conflicted");
    let missing_path = repo_path("dir2/missing_file");
    let modify_delete_path = repo_path("dir2/modify_delete");
    let deleted_path = repo_path("dir2/deleted");
    let file_dir_conflict_path = repo_path("file_dir");
    let file_dir_conflict_sub_path = repo_path("file_dir/file");
    let tree1 = create_single_tree(
        repo,
        &[
            (resolved_file_path, "unchanged"),
            (conflicted_file_path, "1"),
            (modify_delete_path, "1"),
            (deleted_path, "unchanged"),
            (file_dir_conflict_path, "1"),
        ],
    );
    let tree2 = create_single_tree(
        repo,
        &[
            (resolved_file_path, "unchanged"),
            (conflicted_file_path, "2"),
            (modify_delete_path, "2"),
            (deleted_path, "unchanged"),
            (file_dir_conflict_path, "2"),
        ],
    );
    let tree3 = create_single_tree(
        repo,
        &[
            (resolved_file_path, "unchanged"),
            (conflicted_file_path, "3"),
            // No modify_delete_path or deleted_path in this tree
            (file_dir_conflict_sub_path, "1"),
        ],
    );
    let merged_tree = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            tree2.id().clone(),
            tree1.id().clone(),
            tree3.id().clone(),
        ]),
        ConflictLabels::from_vec(vec!["tree 2".into(), "tree 1".into(), "tree 3".into()]),
    );

    // Get the root tree
    assert_eq!(
        merged_tree.path_value(RepoPath::root()).block_on()?,
        Merge::from_removes_adds(
            vec![Some(TreeValue::Tree(tree1.id().clone()))],
            vec![
                Some(TreeValue::Tree(tree2.id().clone())),
                Some(TreeValue::Tree(tree3.id().clone())),
            ]
        )
    );
    // Get file path without conflict
    assert_eq!(
        merged_tree.path_value(resolved_file_path).block_on()?,
        Merge::resolved(tree1.path_value(resolved_file_path).block_on()?),
    );
    // Get directory path without conflict
    assert_eq!(
        merged_tree.path_value(resolved_dir_path).block_on()?,
        Merge::resolved(tree1.path_value(resolved_dir_path).block_on()?),
    );
    // Get missing path
    assert_eq!(
        merged_tree.path_value(missing_path).block_on()?,
        Merge::absent()
    );
    // Get modify/delete conflict (some None values)
    assert_eq!(
        merged_tree.path_value(modify_delete_path).block_on()?,
        Merge::from_removes_adds(
            vec![tree1.path_value(modify_delete_path).block_on()?],
            vec![tree2.path_value(modify_delete_path).block_on()?, None]
        ),
    );
    // Get file/dir conflict path
    assert_eq!(
        merged_tree.path_value(file_dir_conflict_path).block_on()?,
        Merge::from_removes_adds(
            vec![tree1.path_value(file_dir_conflict_path).block_on()?],
            vec![
                tree2.path_value(file_dir_conflict_path).block_on()?,
                tree3.path_value(file_dir_conflict_path).block_on()?
            ]
        ),
    );
    // Get file inside file/dir conflict
    // There is a conflict in the parent directory, so it is considered to not be a
    // directory in the merged tree, making the file hidden until the directory
    // conflict has been resolved.
    assert_eq!(
        merged_tree
            .path_value(file_dir_conflict_sub_path)
            .block_on()?,
        Merge::absent(),
    );

    // Test has_dir()
    assert!(merged_tree.has_dir(RepoPath::root()).block_on()?);
    assert!(merged_tree.has_dir(repo_path("dir1")).block_on()?);
    assert!(merged_tree.has_dir(resolved_dir_path).block_on()?);
    assert!(merged_tree.has_dir(repo_path("dir2")).block_on()?);
    assert!(!merged_tree.has_dir(resolved_file_path).block_on()?);
    assert!(!merged_tree.has_dir(missing_path).block_on()?);
    assert!(!merged_tree.has_dir(repo_path("dir3")).block_on()?);
    assert!(!merged_tree.has_dir(file_dir_conflict_path).block_on()?);

    // Test entries()
    let actual_entries: Vec<_> = merged_tree
        .entries()
        .map(|(path, result)| (path, result.unwrap()))
        .collect()
        .block_on();
    // missing_path, deleted_path, resolved_dir_path, and file_dir_conflict_sub_path
    // should not appear
    let expected_entries = [
        resolved_file_path,
        conflicted_file_path,
        modify_delete_path,
        file_dir_conflict_path,
    ]
    .iter()
    .sorted()
    .map(|&path| {
        (
            path.to_owned(),
            merged_tree.path_value(path).block_on().unwrap(),
        )
    })
    .collect_vec();
    assert_eq!(actual_entries, expected_entries);

    let matcher = FilesMatcher::new([
        &resolved_file_path,
        &modify_delete_path,
        &file_dir_conflict_sub_path,
    ]);
    let actual_entries: Vec<_> = merged_tree
        .entries_matching(&matcher)
        .map(|(path, result)| (path, result.unwrap()))
        .collect()
        .block_on();
    let expected_entries = [resolved_file_path, modify_delete_path]
        .iter()
        .sorted()
        .map(|&path| {
            (
                path.to_owned(),
                merged_tree.path_value(path).block_on().unwrap(),
            )
        })
        .collect_vec();
    assert_eq!(actual_entries, expected_entries);
    Ok(())
}

/// Test reading a merge where a path is a file in some terms and a directory in
/// others, and the file terms cancel out.
#[test]
fn test_read_directory_with_canceled_file_terms() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let dir_path = repo_path("dir");
    let conflicted_path = repo_path("dir/conflicted");
    let resolved_path = repo_path("dir/resolved");
    let terms = [
        create_tree(repo, &[(conflicted_path, "1"), (resolved_path, "1")]),
        create_tree(repo, &[(dir_path, "file")]),
        create_tree(repo, &[(dir_path, "file")]),
        create_tree(repo, &[(conflicted_path, "0"), (resolved_path, "1")]),
        create_tree(repo, &[(conflicted_path, "2"), (resolved_path, "1")]),
    ];
    let merged_tree = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(
            terms
                .iter()
                .map(|tree| tree.tree_ids().first().clone())
                .collect_vec(),
        ),
        ConflictLabels::from_vec(
            ["a", "base1", "b", "base2", "c"]
                .map(str::to_owned)
                .to_vec(),
        ),
    );
    let term_values = |path: &RepoPath| -> MergedTreeValue {
        Merge::from_vec(
            terms
                .iter()
                .map(|tree| {
                    tree.path_value(path)
                        .block_on()
                        .unwrap()
                        .into_resolved()
                        .unwrap()
                })
                .collect_vec(),
        )
    };
    let conflicted_value = term_values(conflicted_path);
    let resolved_value = Merge::resolved(
        terms[0]
            .path_value(resolved_path)
            .block_on()?
            .into_resolved()
            .unwrap(),
    );

    // The directory is a tree merge, so the files in it are visible
    assert!(merged_tree.path_value(dir_path).block_on()?.is_tree());
    assert_eq!(
        merged_tree.path_value(conflicted_path).block_on()?,
        conflicted_value
    );
    assert_eq!(
        merged_tree.path_value(resolved_path).block_on()?,
        resolved_value
    );

    // entries() lists the files in the directory instead of the directory
    let actual_entries: Vec<_> = merged_tree
        .entries()
        .map(|(path, result)| (path, result.unwrap()))
        .collect()
        .block_on();
    assert_eq!(
        actual_entries,
        [
            (conflicted_path.to_owned(), conflicted_value.clone()),
            (resolved_path.to_owned(), resolved_value.clone()),
        ]
    );

    // conflicts() lists the conflicted file instead of the directory
    let actual_conflicts: Vec<_> = merged_tree
        .conflicts()
        .map(|(path, result)| (path, result.unwrap()))
        .collect()
        .block_on();
    assert_eq!(
        actual_conflicts,
        [(conflicted_path.to_owned(), conflicted_value.clone())]
    );

    // diff() compares the files in the directory
    let actual_diff: Vec<_> = merged_tree
        .diff(&terms[0], &EverythingMatcher)
        .map(diff_entry_tuple)
        .collect()
        .block_on();
    assert_eq!(
        actual_diff,
        [(
            conflicted_path.to_owned(),
            (
                conflicted_value,
                terms[0].path_value(conflicted_path).block_on()?
            ),
        )]
    );
    diff_stream_sequential_equals_concurrent(&merged_tree, &terms[0], &EverythingMatcher);
    Ok(())
}

#[test]
fn test_resolve_success() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let unchanged_path = repo_path("unchanged");
    let trivial_file_path = repo_path("trivial-file");
    let trivial_hunk_path = repo_path("trivial-hunk");
    let both_added_dir_path = repo_path("added-dir");
    let both_added_dir_file1_path = &both_added_dir_path.join(repo_path_component("file1"));
    let both_added_dir_file2_path = &both_added_dir_path.join(repo_path_component("file2"));
    let emptied_dir_path = repo_path("to-become-empty");
    let emptied_dir_file1_path = &emptied_dir_path.join(repo_path_component("file1"));
    let emptied_dir_file2_path = &emptied_dir_path.join(repo_path_component("file2"));
    let base1 = create_single_tree(
        repo,
        &[
            (unchanged_path, "unchanged"),
            (trivial_file_path, "base1"),
            (trivial_hunk_path, "line1\nline2\nline3\n"),
            (emptied_dir_file1_path, "base1"),
            (emptied_dir_file2_path, "base1"),
        ],
    );
    let side1 = create_single_tree(
        repo,
        &[
            (unchanged_path, "unchanged"),
            (trivial_file_path, "base1"),
            (trivial_hunk_path, "line1 side1\nline2\nline3\n"),
            (both_added_dir_file1_path, "side1"),
            (emptied_dir_file2_path, "base1"),
        ],
    );
    let side2 = create_single_tree(
        repo,
        &[
            (unchanged_path, "unchanged"),
            (trivial_file_path, "side2"),
            (trivial_hunk_path, "line1\nline2\nline3 side2\n"),
            (both_added_dir_file2_path, "side2"),
            (emptied_dir_file1_path, "base1"),
        ],
    );
    let expected = create_tree(
        repo,
        &[
            (unchanged_path, "unchanged"),
            (trivial_file_path, "side2"),
            (trivial_hunk_path, "line1 side1\nline2\nline3 side2\n"),
            (both_added_dir_file1_path, "side1"),
            (both_added_dir_file2_path, "side2"),
        ],
    );

    let tree = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            side1.id().clone(),
            base1.id().clone(),
            side2.id().clone(),
        ]),
        ConflictLabels::from_vec(vec!["left".into(), "base".into(), "right".into()]),
    );
    let resolved_tree = tree.resolve().block_on()?;
    assert!(resolved_tree.tree_ids().is_resolved());
    assert_tree_eq!(resolved_tree, expected);
    Ok(())
}

#[test]
fn test_resolve_root_becomes_empty() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;
    let store = repo.store();

    let path1 = repo_path("dir1/file");
    let path2 = repo_path("dir2/file");
    let base1 = create_single_tree(repo, &[(path1, "base1"), (path2, "base1")]);
    let side1 = create_single_tree(repo, &[(path2, "base1")]);
    let side2 = create_single_tree(repo, &[(path1, "base1")]);

    let tree = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            side1.id().clone(),
            base1.id().clone(),
            side2.id().clone(),
        ]),
        ConflictLabels::from_vec(vec!["side 1".into(), "base 1".into(), "side 2".into()]),
    );
    let resolved = tree.resolve().block_on()?;
    assert_tree_eq!(resolved, store.empty_merged_tree());
    Ok(())
}

#[test]
fn test_resolve_with_conflict() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    // The trivial conflict should be resolved but the non-trivial should not (and
    // cannot)
    let trivial_path = repo_path("dir1/trivial");
    let conflict_path = repo_path("dir2/file_conflict");

    // We start with a 3-sided conflict:
    let side1 = create_single_tree(repo, &[(trivial_path, "side1"), (conflict_path, "base")]);
    let base1 = create_single_tree(repo, &[(trivial_path, "base"), (conflict_path, "base")]);
    let side2 = create_single_tree(repo, &[(trivial_path, "base"), (conflict_path, "side2")]);
    let base2 = create_single_tree(repo, &[(trivial_path, "base"), (conflict_path, "base")]);
    let side3 = create_single_tree(repo, &[(trivial_path, "base"), (conflict_path, "side3")]);

    // This should be reduced to a 2-sided conflict after "trivial" is resolved:
    let expected_side1 =
        create_single_tree(repo, &[(trivial_path, "side1"), (conflict_path, "side2")]);
    let expected_base1 =
        create_single_tree(repo, &[(trivial_path, "side1"), (conflict_path, "base")]);
    let expected_side2 =
        create_single_tree(repo, &[(trivial_path, "side1"), (conflict_path, "side3")]);

    let tree = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            side1.id().clone(),
            base1.id().clone(),
            side2.id().clone(),
            base2.id().clone(),
            side3.id().clone(),
        ]),
        ConflictLabels::from_vec(vec![
            "side 1".into(),
            "base 1".into(),
            "side 2".into(),
            "base 2".into(),
            "side 3".into(),
        ]),
    );
    let resolved_tree = tree.resolve().block_on()?;
    assert_tree_eq!(
        resolved_tree,
        MergedTree::new(
            repo.store().clone(),
            Merge::from_vec(vec![
                expected_side1.id().clone(),
                expected_base1.id().clone(),
                expected_side2.id().clone()
            ]),
            ConflictLabels::from_vec(vec!["side 2".into(), "base 2".into(), "side 3".into()]),
        )
    );
    Ok(())
}

#[test]
fn test_resolve_with_conflict_containing_empty_subtree() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    // Since "dir" in side2 is absent, side2's root tree should be empty as
    // well. If it were added to the root tree, side2.id() would differ.
    let conflict_path = repo_path("dir/file_conflict");
    let base1 = create_single_tree(repo, &[(conflict_path, "base1")]);
    let side1 = create_single_tree(repo, &[(conflict_path, "side1")]);
    let side2 = create_single_tree(repo, &[]);

    let tree = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            side1.id().clone(),
            base1.id().clone(),
            side2.id().clone(),
        ]),
        ConflictLabels::from_vec(vec!["left".into(), "base".into(), "right".into()]),
    );
    let resolved_tree = tree.clone().resolve().block_on()?;
    assert_tree_eq!(resolved_tree, tree);
    Ok(())
}

#[test]
fn test_resolve_directory_whose_file_terms_cancel() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    // At "d", two terms hold the same file, and the others a directory or nothing. The file terms
    // cancel out, so "d" merges as directories, resolving "d/same". The first and the last two
    // terms differ only at "file", which resolves at the root, and at "d", whose canceled file
    // terms are removed. Once they are equal, simplifying cancels "side 1" against "base 2",
    // keeping "side 3".
    let file = repo_path("file");
    let d = repo_path("d");
    let same = repo_path("d/same");
    let conflict = repo_path("d/conflict");
    let tree = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            create_single_tree(repo, &[(file, "file")]).id().clone(),
            create_single_tree(repo, &[(file, "file"), (same, "same"), (conflict, "a")])
                .id()
                .clone(),
            create_single_tree(repo, &[(file, "file"), (same, "same"), (conflict, "b")])
                .id()
                .clone(),
            create_single_tree(repo, &[(file, "file"), (d, "d")])
                .id()
                .clone(),
            create_single_tree(repo, &[(d, "d")]).id().clone(),
        ]),
        ConflictLabels::from_vec(vec![
            "side 1".into(),
            "base 1".into(),
            "side 2".into(),
            "base 2".into(),
            "side 3".into(),
        ]),
    );
    let resolved = tree.resolve().block_on()?;
    assert_tree_eq!(
        resolved,
        MergedTree::new(
            repo.store().clone(),
            Merge::from_vec(vec![
                create_single_tree(repo, &[]).id().clone(),
                create_single_tree(repo, &[(conflict, "a")]).id().clone(),
                create_single_tree(repo, &[(conflict, "b")]).id().clone(),
            ]),
            ConflictLabels::from_vec(vec!["side 3".into(), "base 1".into(), "side 2".into()]),
        )
    );
    let again = resolved.clone().resolve().block_on()?;
    assert_tree_eq!(again, resolved);
    Ok(())
}

#[test]
fn test_conflict_iterator() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let unchanged_path = repo_path("dir/subdir/unchanged");
    let trivial_path = repo_path("dir/subdir/trivial");
    let trivial_hunk_path = repo_path("dir/non_trivial");
    let file_conflict_path = repo_path("dir/subdir/file_conflict");
    let modify_delete_path = repo_path("dir/subdir/modify_delete");
    let same_add_path = repo_path("dir/subdir/same_add");
    let different_add_path = repo_path("dir/subdir/different_add");
    let dir_file_path = repo_path("dir/subdir/dir_file");
    let added_dir_path = repo_path("dir/new_dir");
    let modify_delete_dir_path = repo_path("dir/modify_delete_dir");
    let base1 = create_single_tree(
        repo,
        &[
            (unchanged_path, "unchanged"),
            (trivial_path, "base"),
            (trivial_hunk_path, "line1\nline2\nline3\n"),
            (file_conflict_path, "base"),
            (modify_delete_path, "base"),
            // no same_add_path
            // no different_add_path
            (dir_file_path, "base"),
            // no added_dir_path
            (
                &modify_delete_dir_path.join(repo_path_component("base")),
                "base",
            ),
        ],
    );
    let side1 = create_single_tree(
        repo,
        &[
            (unchanged_path, "unchanged"),
            (trivial_path, "base"),
            (file_conflict_path, "side1"),
            (trivial_hunk_path, "line1 side1\nline2\nline3\n"),
            (modify_delete_path, "modified"),
            (same_add_path, "same"),
            (different_add_path, "side1"),
            (dir_file_path, "side1"),
            (&added_dir_path.join(repo_path_component("side1")), "side1"),
            (
                &modify_delete_dir_path.join(repo_path_component("side1")),
                "side1",
            ),
        ],
    );
    let side2 = create_single_tree(
        repo,
        &[
            (unchanged_path, "unchanged"),
            (trivial_path, "side2"),
            (file_conflict_path, "side2"),
            (trivial_hunk_path, "line1\nline2\nline3 side2\n"),
            // no modify_delete_path
            (same_add_path, "same"),
            (different_add_path, "side2"),
            (&dir_file_path.join(repo_path_component("dir")), "new"),
            (&added_dir_path.join(repo_path_component("side2")), "side2"),
            // no modify_delete_dir_path
        ],
    );

    let tree = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            side1.id().clone(),
            base1.id().clone(),
            side2.id().clone(),
        ]),
        ConflictLabels::from_vec(vec!["side 1".into(), "base 1".into(), "side 2".into()]),
    );
    let conflicts: Vec<_> = tree
        .conflicts()
        .map(|(path, conflict)| (path, conflict.unwrap()))
        .collect()
        .block_on();
    let conflict_at = |path: &RepoPath| {
        Merge::from_removes_adds(
            vec![base1.path_value(path).block_on().unwrap()],
            vec![
                side1.path_value(path).block_on().unwrap(),
                side2.path_value(path).block_on().unwrap(),
            ],
        )
    };
    // We initially also get a conflict in trivial_hunk_path because we had
    // forgotten to resolve conflicts
    assert_eq!(
        conflicts,
        vec![
            (trivial_hunk_path.to_owned(), conflict_at(trivial_hunk_path)),
            (
                different_add_path.to_owned(),
                conflict_at(different_add_path)
            ),
            (dir_file_path.to_owned(), conflict_at(dir_file_path)),
            (
                file_conflict_path.to_owned(),
                conflict_at(file_conflict_path)
            ),
            (
                modify_delete_path.to_owned(),
                conflict_at(modify_delete_path)
            ),
        ]
    );

    // We can filter conflicts using a matcher
    let matcher = PrefixMatcher::new([file_conflict_path, dir_file_path]);
    let conflicts: Vec<_> = tree
        .conflicts_matching(&matcher)
        .map(|(path, conflict)| (path, conflict.unwrap()))
        .collect()
        .block_on();
    assert_eq!(
        conflicts,
        vec![
            (dir_file_path.to_owned(), conflict_at(dir_file_path)),
            (
                file_conflict_path.to_owned(),
                conflict_at(file_conflict_path)
            ),
        ]
    );

    // A resolved tree has no conflicts
    let resolved_tree = MergedTree::resolved(repo.store().clone(), side1.id().clone());
    assert_eq!(resolved_tree.conflicts().count().block_on(), 0);

    // After we resolve conflicts, there are only non-trivial conflicts left
    let tree = tree.resolve().block_on()?;
    let conflicts: Vec<_> = tree
        .conflicts()
        .map(|(path, conflict)| (path, conflict.unwrap()))
        .collect()
        .block_on();
    assert_eq!(
        conflicts,
        vec![
            (
                different_add_path.to_owned(),
                conflict_at(different_add_path)
            ),
            (dir_file_path.to_owned(), conflict_at(dir_file_path)),
            (
                file_conflict_path.to_owned(),
                conflict_at(file_conflict_path)
            ),
            (
                modify_delete_path.to_owned(),
                conflict_at(modify_delete_path)
            ),
        ]
    );
    Ok(())
}

#[test]
fn test_conflict_iterator_higher_arity() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let two_sided_path = repo_path("dir/2-sided");
    let three_sided_path = repo_path("dir/3-sided");
    let base1 = create_single_tree(
        repo,
        &[(two_sided_path, "base1"), (three_sided_path, "base1")],
    );
    let base2 = create_single_tree(
        repo,
        &[(two_sided_path, "base2"), (three_sided_path, "base2")],
    );
    let side1 = create_single_tree(
        repo,
        &[(two_sided_path, "side1"), (three_sided_path, "side1")],
    );
    let side2 = create_single_tree(
        repo,
        &[(two_sided_path, "base1"), (three_sided_path, "side2")],
    );
    let side3 = create_single_tree(
        repo,
        &[(two_sided_path, "side3"), (three_sided_path, "side3")],
    );

    let tree = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            side1.id().clone(),
            base1.id().clone(),
            side2.id().clone(),
            base2.id().clone(),
            side3.id().clone(),
        ]),
        ConflictLabels::from_vec(vec![
            "side 1".into(),
            "base 1".into(),
            "side 2".into(),
            "base 2".into(),
            "side 3".into(),
        ]),
    );
    let conflicts: Vec<_> = tree
        .conflicts()
        .map(|(path, conflict)| (path, conflict.unwrap()))
        .collect()
        .block_on();
    let conflict_at = |path: &RepoPath| {
        Merge::from_removes_adds(
            vec![
                base1.path_value(path).block_on().unwrap(),
                base2.path_value(path).block_on().unwrap(),
            ],
            vec![
                side1.path_value(path).block_on().unwrap(),
                side2.path_value(path).block_on().unwrap(),
                side3.path_value(path).block_on().unwrap(),
            ],
        )
    };
    // Both paths have the full, unsimplified conflict (3-sided)
    assert_eq!(
        conflicts,
        vec![
            (two_sided_path.to_owned(), conflict_at(two_sided_path)),
            (three_sided_path.to_owned(), conflict_at(three_sided_path))
        ]
    );
    Ok(())
}

#[test]
fn test_filtered_empty() {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let two_sided_path = repo_path("file");
    let side1 = create_single_tree(repo, &[(two_sided_path, "side1")]);
    let base1 = create_single_tree(repo, &[(two_sided_path, "base1")]);
    let side2 = create_single_tree(repo, &[(two_sided_path, "side2")]);

    let tree = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            side1.id().clone(),
            base1.id().clone(),
            side2.id().clone(),
        ]),
        ConflictLabels::from_vec(vec!["side 1".into(), "base 1".into(), "side 2".into()]),
    );
    let filtered = tree.filtered(&NothingMatcher).block_on().unwrap();
    assert_eq!(filtered.labels(), tree.labels());
    let empty_tree_id = repo.store().empty_tree_id();
    assert_eq!(
        *filtered.tree_ids(),
        Merge::from_vec(vec![
            empty_tree_id.clone(),
            empty_tree_id.clone(),
            empty_tree_id.clone()
        ])
    );
}

#[test]
fn test_filtered_non_empty() {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let unchanged_file = repo_path("unchanged");
    // `resolved` has a trivial conflict. We shouldn't currently have entries
    // like this, but we would if we implement
    // https://github.com/jj-vcs/jj/issues/4152. Let's make sure we handle it
    // correctly already.
    let resolved_file = repo_path("dir/resolved");
    let conflicted_file = repo_path("dir/conflicted");
    // `foo` is a file that's modified on one side and replaced by a directory on
    // the other side
    let conflicted_type_file = repo_path("foo");
    let conflicted_type_dir = repo_path("foo/file");
    let base = create_single_tree(
        repo,
        &[
            (unchanged_file, "unchanged"),
            (resolved_file, "unchanged"),
            (conflicted_file, "base"),
            (conflicted_type_file, "old"),
        ],
    );
    let side1 = create_single_tree(
        repo,
        &[
            (unchanged_file, "unchanged"),
            (resolved_file, "unchanged"),
            (conflicted_file, "side1"),
            (conflicted_type_file, "new"),
        ],
    );
    let side2 = create_single_tree(
        repo,
        &[
            (unchanged_file, "unchanged"),
            (resolved_file, "changed"),
            (conflicted_file, "side2"),
            (conflicted_type_dir, "new in dir"),
        ],
    );
    let tree = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            side1.id().clone(),
            base.id().clone(),
            side2.id().clone(),
        ]),
        ConflictLabels::from_vec(vec!["side 1".into(), "base 1".into(), "side 2".into()]),
    );

    // Match nothing
    let filtered = tree.filtered(&NothingMatcher).block_on().unwrap();
    assert_eq!(filtered.labels(), tree.labels());
    let empty_tree_id = repo.store().empty_tree_id();
    assert_eq!(
        *filtered.tree_ids(),
        Merge::from_vec(vec![
            empty_tree_id.clone(),
            empty_tree_id.clone(),
            empty_tree_id.clone()
        ])
    );

    // Match everything
    let filtered = tree.filtered(&EverythingMatcher).block_on().unwrap();
    assert_eq!(filtered.labels(), tree.labels());
    assert_eq!(filtered.tree_ids(), tree.tree_ids());

    // Match all paths explicitly
    let filtered = tree
        .filtered(&FilesMatcher::new([
            unchanged_file,
            resolved_file,
            conflicted_file,
            conflicted_type_file,
            conflicted_type_dir,
        ]))
        .block_on()
        .unwrap();
    assert_eq!(filtered.labels(), tree.labels());
    assert_eq!(filtered.tree_ids(), tree.tree_ids());

    // Match only `dir/resolved`. All sides are equal in this case. Ideally the
    // implementation only writes the `dir` tree once but we don't test that here.
    let filtered = tree
        .filtered(&FilesMatcher::new([resolved_file]))
        .block_on()
        .unwrap();
    assert_eq!(filtered.labels(), tree.labels());

    // Match only file-side of the file/dir conflict
    let filtered = tree
        .filtered(&FilesMatcher::new([conflicted_type_file]))
        .block_on()
        .unwrap();
    assert_eq!(filtered.labels(), tree.labels());
    let expected_base = create_single_tree(repo, &[(conflicted_type_file, "old")]);
    let expected_side1 = create_single_tree(repo, &[(conflicted_type_file, "new")]);
    let expected_side2 = create_single_tree(repo, &[]);
    assert_tree_eq!(
        filtered,
        MergedTree::new(
            repo.store().clone(),
            Merge::from_vec(vec![
                expected_side1.id().clone(),
                expected_base.id().clone(),
                expected_side2.id().clone()
            ]),
            tree.labels().clone()
        )
    );
}

#[test]
fn test_filtered_redundant_reads() {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let unchanged_file = repo_path("dir/subdir/unchanged");
    let conflicted_file = repo_path("dir/conflicted");
    let unmatched_file = repo_path("dir/unmatched");
    let base = create_single_tree(
        repo,
        &[
            (unchanged_file, "unchanged"),
            (conflicted_file, "base"),
            (unmatched_file, "unchanged"),
        ],
    );
    let side1 = create_single_tree(
        repo,
        &[
            (unchanged_file, "unchanged"),
            (conflicted_file, "side1"),
            (unmatched_file, "unchanged"),
        ],
    );
    let side2 = create_single_tree(
        repo,
        &[
            (unchanged_file, "unchanged"),
            (conflicted_file, "side2"),
            (unmatched_file, "unchanged"),
        ],
    );
    let tree = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            side1.id().clone(),
            base.id().clone(),
            side2.id().clone(),
        ]),
        ConflictLabels::from_vec(vec!["side 1".into(), "base 1".into(), "side 2".into()]),
    );

    // Match both `dir/subdir/unchanged` and `dir/conflicted``. We need to read 3
    // different root trees and 3 different `dir/` trees because they're
    // conflicted, but we should only need to read one `dir/subdir/` version. We
    // don't need to write any `dir/subdir/` trees since we ended up matching the
    // only file there. We need to write 3 `dir/` trees and 3 root tree.
    let filtered = tree
        .filtered(&FilesMatcher::new([unchanged_file, conflicted_file]))
        .block_on()
        .unwrap();
    let expected_base = create_single_tree(
        repo,
        &[(unchanged_file, "unchanged"), (conflicted_file, "base")],
    );
    let expected_side1 = create_single_tree(
        repo,
        &[(unchanged_file, "unchanged"), (conflicted_file, "side1")],
    );
    let expected_side2 = create_single_tree(
        repo,
        &[(unchanged_file, "unchanged"), (conflicted_file, "side2")],
    );
    assert_tree_eq!(
        filtered,
        MergedTree::new(
            repo.store().clone(),
            Merge::from_vec(vec![
                expected_side1.id().clone(),
                expected_base.id().clone(),
                expected_side2.id().clone()
            ]),
            tree.labels().clone()
        )
    );
}

#[test]
fn test_filtered_redundant_writes() {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let unchanged_file = repo_path("dir/unchanged");
    let conflicted_file = repo_path("dir/conflicted");
    let base = create_single_tree(
        repo,
        &[(unchanged_file, "unchanged"), (conflicted_file, "base")],
    );
    let side1 = create_single_tree(
        repo,
        &[(unchanged_file, "unchanged"), (conflicted_file, "side1")],
    );
    let side2 = create_single_tree(
        repo,
        &[(unchanged_file, "unchanged"), (conflicted_file, "side2")],
    );
    let tree = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            side1.id().clone(),
            base.id().clone(),
            side2.id().clone(),
        ]),
        ConflictLabels::from_vec(vec!["side 1".into(), "base 1".into(), "side 2".into()]),
    );

    // Match only dir/unchanged. This would require reading multiple trees but
    // should only require writing one tree each for `dir/` and for the root.
    let test_backend: &TestBackend = repo.store().backend_impl().unwrap();
    let written_before = test_backend.num_tree_writes();
    let filtered = tree
        .filtered(&FilesMatcher::new([unchanged_file]))
        .block_on()
        .unwrap();
    assert_eq!(test_backend.num_tree_writes() - written_before, 2);
    let expected_tree = create_single_tree(repo, &[(unchanged_file, "unchanged")])
        .id()
        .clone();
    assert_tree_eq!(
        filtered,
        MergedTree::new(
            repo.store().clone(),
            Merge::from_vec(vec![
                expected_tree.clone(),
                expected_tree.clone(),
                expected_tree.clone()
            ]),
            tree.labels().clone()
        )
    );
}

#[test]
fn test_filtered_match_dir_but_no_files() {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let dir_file = repo_path("dir/file");
    let base = create_single_tree(repo, &[(dir_file, "content")]);
    let tree = MergedTree::resolved(repo.store().clone(), base.id().clone());

    // Visit `dir` but no files
    let matcher = FilesMatcher::new([repo_path("dir/missing")]);
    let filtered = tree.filtered(&matcher).block_on().unwrap();
    let empty_tree_id = repo.store().empty_tree_id();
    assert_eq!(*filtered.tree_ids(), Merge::resolved(empty_tree_id.clone()));
}

/// Diff two resolved trees
#[test]
fn test_diff_resolved() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let clean_path = repo_path("dir1/file");
    let modified_path = repo_path("dir2/file");
    let removed_path = repo_path("dir3/file");
    let added_path = repo_path("dir4/file");
    let before = create_single_tree(
        repo,
        &[
            (clean_path, "clean"),
            (modified_path, "before"),
            (removed_path, "before"),
        ],
    );
    let after = create_single_tree(
        repo,
        &[
            (clean_path, "clean"),
            (modified_path, "after"),
            (added_path, "after"),
        ],
    );
    let before_merged = MergedTree::resolved(repo.store().clone(), before.id().clone());
    let after_merged = MergedTree::resolved(repo.store().clone(), after.id().clone());

    let diff: Vec<_> = before_merged
        .diff(&after_merged, &EverythingMatcher)
        .map(diff_entry_tuple)
        .collect()
        .block_on();
    assert_eq!(diff.len(), 3);
    assert_eq!(
        diff[0].clone(),
        (
            modified_path.to_owned(),
            (
                Merge::resolved(before.path_value(modified_path).block_on()?),
                Merge::resolved(after.path_value(modified_path).block_on()?)
            ),
        )
    );
    assert_eq!(
        diff[1].clone(),
        (
            removed_path.to_owned(),
            (
                Merge::resolved(before.path_value(removed_path).block_on()?),
                Merge::absent()
            ),
        )
    );
    assert_eq!(
        diff[2].clone(),
        (
            added_path.to_owned(),
            (
                Merge::absent(),
                Merge::resolved(after.path_value(added_path).block_on()?)
            ),
        )
    );
    diff_stream_sequential_equals_concurrent(&before_merged, &after_merged, &EverythingMatcher);
    Ok(())
}

fn create_copy_records(paths: &[(&RepoPath, &RepoPath)]) -> CopyRecords {
    let mut copy_records = CopyRecords::default();
    copy_records.add_records(paths.iter().map(|&(source, target)| CopyRecord {
        source: source.to_owned(),
        target: target.to_owned(),
        target_commit: CommitId::new(vec![]),
        source_commit: CommitId::new(vec![]),
        source_file: FileId::new(vec![]),
    }));
    copy_records
}

/// Diff two resolved trees
#[test]
fn test_diff_copy_tracing() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let clean_path = repo_path("1/clean/path");
    let modified_path = repo_path("2/modified/path");
    let copied_path = repo_path("3/copied/path");
    let removed_path = repo_path("4/removed/path");
    let added_path = repo_path("5/added/path");
    let before = create_single_tree(
        repo,
        &[
            (clean_path, "clean"),
            (modified_path, "before"),
            (removed_path, "before"),
        ],
    );
    let after = create_single_tree(
        repo,
        &[
            (clean_path, "clean"),
            (modified_path, "after"),
            (copied_path, "after"),
            (added_path, "after"),
        ],
    );
    let before_merged = MergedTree::resolved(repo.store().clone(), before.id().clone());
    let after_merged = MergedTree::resolved(repo.store().clone(), after.id().clone());

    let copy_records =
        create_copy_records(&[(removed_path, added_path), (modified_path, copied_path)]);

    let diff: Vec<_> = before_merged
        .diff_with_copies(&after_merged, &EverythingMatcher, &copy_records)
        .map(|diff| (diff.path, diff.values.unwrap()))
        .collect()
        .block_on();
    assert_eq!(diff.len(), 3);
    assert_eq!(
        diff[0].clone(),
        (
            CopiesTreeDiffEntryPath {
                source: None,
                target: modified_path.to_owned()
            },
            Diff::new(
                Merge::resolved(before.path_value(modified_path).block_on()?),
                Merge::resolved(after.path_value(modified_path).block_on()?)
            ),
        )
    );
    assert_eq!(
        diff[1].clone(),
        (
            CopiesTreeDiffEntryPath {
                source: Some((modified_path.to_owned(), CopyOperation::Copy)),
                target: copied_path.to_owned(),
            },
            Diff::new(
                Merge::resolved(before.path_value(modified_path).block_on()?),
                Merge::resolved(after.path_value(copied_path).block_on()?),
            ),
        )
    );
    assert_eq!(
        diff[2].clone(),
        (
            CopiesTreeDiffEntryPath {
                source: Some((removed_path.to_owned(), CopyOperation::Rename)),
                target: added_path.to_owned(),
            },
            Diff::new(
                Merge::resolved(before.path_value(removed_path).block_on()?),
                Merge::resolved(after.path_value(added_path).block_on()?)
            ),
        )
    );
    diff_stream_sequential_equals_concurrent(&before_merged, &after_merged, &EverythingMatcher);
    Ok(())
}

#[test]
fn test_diff_copy_tracing_file_and_dir() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    // a -> b (file)
    // b -> a (dir)
    // c -> c/file (file)
    let before = create_tree(
        repo,
        &[
            (repo_path("a"), "content1"),
            (repo_path("b/file"), "content2"),
            (repo_path("c"), "content3"),
        ],
    );
    let after = create_tree(
        repo,
        &[
            (repo_path("a/file"), "content2"),
            (repo_path("b"), "content1"),
            (repo_path("c/file"), "content3"),
        ],
    );
    let copy_records = create_copy_records(&[
        (repo_path("a"), repo_path("b")),
        (repo_path("b/file"), repo_path("a/file")),
        (repo_path("c"), repo_path("c/file")),
    ]);
    let diff: Vec<_> = before
        .diff_with_copies(&after, &EverythingMatcher, &copy_records)
        .map(|diff| (diff.path, diff.values.unwrap()))
        .collect()
        .block_on();
    assert_eq!(diff.len(), 3);
    assert_eq!(
        diff[0],
        (
            CopiesTreeDiffEntryPath {
                source: Some((repo_path_buf("b/file"), CopyOperation::Rename)),
                target: repo_path_buf("a/file"),
            },
            Diff::new(
                before.path_value(repo_path("b/file")).block_on()?,
                after.path_value(repo_path("a/file")).block_on()?,
            ),
        )
    );
    assert_eq!(
        diff[1],
        (
            CopiesTreeDiffEntryPath {
                source: Some((repo_path_buf("a"), CopyOperation::Rename)),
                target: repo_path_buf("b"),
            },
            Diff::new(
                before.path_value(repo_path("a")).block_on()?,
                after.path_value(repo_path("b")).block_on()?,
            ),
        )
    );
    assert_eq!(
        diff[2],
        (
            CopiesTreeDiffEntryPath {
                source: Some((repo_path_buf("c"), CopyOperation::Rename)),
                target: repo_path_buf("c/file"),
            },
            Diff::new(
                before.path_value(repo_path("c")).block_on()?,
                after.path_value(repo_path("c/file")).block_on()?,
            ),
        )
    );
    diff_stream_sequential_equals_concurrent(&before, &after, &EverythingMatcher);
    Ok(())
}

/// Diff two conflicted trees
#[test]
fn test_diff_conflicted() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    // path1 is a clean (unchanged) conflict
    // path2 is a conflict before and different conflict after
    // path3 is resolved before and a conflict after
    // path4 is missing before and a conflict after
    let path1 = repo_path("dir1/file");
    let path2 = repo_path("dir2/file");
    let path3 = repo_path("dir4/file");
    let path4 = repo_path("dir6/file");
    let left_base = create_single_tree(
        repo,
        &[(path1, "clean-base"), (path2, "left-base"), (path3, "left")],
    );
    let left_side1 = create_single_tree(
        repo,
        &[
            (path1, "clean-side1"),
            (path2, "left-side1"),
            (path3, "left"),
        ],
    );
    let left_side2 = create_single_tree(
        repo,
        &[
            (path1, "clean-side2"),
            (path2, "left-side2"),
            (path3, "left"),
        ],
    );
    let right_base = create_single_tree(
        repo,
        &[
            (path1, "clean-base"),
            (path2, "right-base"),
            (path3, "right-base"),
            (path4, "right-base"),
        ],
    );
    let right_side1 = create_single_tree(
        repo,
        &[
            (path1, "clean-side1"),
            (path2, "right-side1"),
            (path3, "right-side1"),
            (path4, "right-side1"),
        ],
    );
    let right_side2 = create_single_tree(
        repo,
        &[
            (path1, "clean-side2"),
            (path2, "right-side2"),
            (path3, "right-side2"),
            (path4, "right-side2"),
        ],
    );
    let left_merged = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            left_side1.id().clone(),
            left_base.id().clone(),
            left_side2.id().clone(),
        ]),
        ConflictLabels::from_vec(vec![
            "left side 1".into(),
            "left base".into(),
            "left side 2".into(),
        ]),
    );
    let right_merged = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            right_side1.id().clone(),
            right_base.id().clone(),
            right_side2.id().clone(),
        ]),
        ConflictLabels::from_vec(vec![
            "right side 1".into(),
            "right base".into(),
            "right side 2".into(),
        ]),
    );

    // Test the forwards diff
    let actual_diff: Vec<_> = left_merged
        .diff(&right_merged, &EverythingMatcher)
        .map(diff_entry_tuple)
        .collect()
        .block_on();
    let expected_diff = [path2, path3, path4]
        .iter()
        .map(|&path| {
            (
                path.to_owned(),
                (
                    left_merged.path_value(path).block_on().unwrap(),
                    right_merged.path_value(path).block_on().unwrap(),
                ),
            )
        })
        .collect_vec();
    assert_eq!(actual_diff, expected_diff);
    diff_stream_sequential_equals_concurrent(&left_merged, &right_merged, &EverythingMatcher);
    // Test the reverse diff
    let actual_diff: Vec<_> = right_merged
        .diff(&left_merged, &EverythingMatcher)
        .map(diff_entry_tuple)
        .collect()
        .block_on();
    let expected_diff = [path2, path3, path4]
        .iter()
        .map(|&path| {
            (
                path.to_owned(),
                (
                    right_merged.path_value(path).block_on().unwrap(),
                    left_merged.path_value(path).block_on().unwrap(),
                ),
            )
        })
        .collect_vec();
    assert_eq!(actual_diff, expected_diff);
    diff_stream_sequential_equals_concurrent(&right_merged, &left_merged, &EverythingMatcher);
    Ok(())
}

#[test]
fn test_diff_dir_file() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    // path1: file1 -> directory1
    // path2: file1 -> directory1+(directory2-absent)
    // path3: file1 -> directory1+(file1-absent)
    // path4: file1+(file2-file3) -> directory1+(directory2-directory3)
    // path5: directory1 -> file1+(file2-absent)
    // path6: directory1 -> file1+(directory1-absent)
    let path1 = repo_path("path1");
    let path2 = repo_path("path2");
    let path3 = repo_path("path3");
    let path4 = repo_path("path4");
    let path5 = repo_path("path5");
    let path6 = repo_path("path6");
    let file = repo_path_component("file");
    let left_base = create_single_tree(
        repo,
        &[
            (path1, "left"),
            (path2, "left"),
            (path3, "left"),
            (path4, "left-base"),
            (&path5.join(file), "left"),
            (&path6.join(file), "left"),
        ],
    );
    let left_side1 = create_single_tree(
        repo,
        &[
            (path1, "left"),
            (path2, "left"),
            (path3, "left"),
            (path4, "left-side1"),
            (&path5.join(file), "left"),
            (&path6.join(file), "left"),
        ],
    );
    let left_side2 = create_single_tree(
        repo,
        &[
            (path1, "left"),
            (path2, "left"),
            (path3, "left"),
            (path4, "left-side2"),
            (&path5.join(file), "left"),
            (&path6.join(file), "left"),
        ],
    );
    let right_base = create_single_tree(
        repo,
        &[
            (&path1.join(file), "right"),
            // path2 absent
            // path3 absent
            (&path4.join(file), "right-base"),
            // path5 is absent
            // path6 is absent
        ],
    );
    let right_side1 = create_single_tree(
        repo,
        &[
            (&path1.join(file), "right"),
            (&path2.join(file), "right"),
            (&path3.join(file), "right-side1"),
            (&path4.join(file), "right-side1"),
            (path5, "right-side1"),
            (path6, "right"),
        ],
    );
    let right_side2 = create_single_tree(
        repo,
        &[
            (&path1.join(file), "right"),
            (&path2.join(file), "right"),
            (path3, "right-side2"),
            (&path4.join(file), "right-side2"),
            (path5, "right-side2"),
            (&path6.join(file), "right"),
        ],
    );
    let left_merged = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            left_side1.id().clone(),
            left_base.id().clone(),
            left_side2.id().clone(),
        ]),
        ConflictLabels::from_vec(vec![
            "left side 1".into(),
            "left base".into(),
            "left side 2".into(),
        ]),
    );
    let right_merged = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            right_side1.id().clone(),
            right_base.id().clone(),
            right_side2.id().clone(),
        ]),
        ConflictLabels::from_vec(vec![
            "right side 1".into(),
            "right base".into(),
            "right side 2".into(),
        ]),
    );
    let left_value = |path: &RepoPath| left_merged.path_value(path).block_on().unwrap();
    let right_value = |path: &RepoPath| right_merged.path_value(path).block_on().unwrap();

    // Test the forwards diff
    {
        let actual_diff: Vec<_> = left_merged
            .diff(&right_merged, &EverythingMatcher)
            .map(diff_entry_tuple)
            .collect()
            .block_on();
        let expected_diff = vec![
            // path1: file1 -> directory1
            (path1.to_owned(), (left_value(path1), Merge::absent())),
            (
                path1.join(file),
                (Merge::absent(), right_value(&path1.join(file))),
            ),
            // path2: file1 -> directory1+(directory2-absent)
            (path2.to_owned(), (left_value(path2), Merge::absent())),
            (
                path2.join(file),
                (Merge::absent(), right_value(&path2.join(file))),
            ),
            // path3: file1 -> directory1+(file1-absent)
            (path3.to_owned(), (left_value(path3), right_value(path3))),
            // path4: file1+(file2-file3) -> directory1+(directory2-directory3)
            (path4.to_owned(), (left_value(path4), Merge::absent())),
            (
                path4.join(file),
                (Merge::absent(), right_value(&path4.join(file))),
            ),
            // path5: directory1 -> file1+(file2-absent)
            (path5.to_owned(), (Merge::absent(), right_value(path5))),
            (
                path5.join(file),
                (left_value(&path5.join(file)), Merge::absent()),
            ),
            // path6: directory1 -> file1+(directory1-absent)
            (path6.to_owned(), (Merge::absent(), right_value(path6))),
            (
                path6.join(file),
                (left_value(&path6.join(file)), Merge::absent()),
            ),
        ];
        assert_eq!(actual_diff, expected_diff);
        diff_stream_sequential_equals_concurrent(&left_merged, &right_merged, &EverythingMatcher);
    }

    // Test the reverse diff
    {
        let actual_diff: Vec<_> = right_merged
            .diff(&left_merged, &EverythingMatcher)
            .map(diff_entry_tuple)
            .collect()
            .block_on();
        let expected_diff = vec![
            // path1: file1 -> directory1
            (path1.to_owned(), (Merge::absent(), left_value(path1))),
            (
                path1.join(file),
                (right_value(&path1.join(file)), Merge::absent()),
            ),
            // path2: file1 -> directory1+(directory2-absent)
            (path2.to_owned(), (Merge::absent(), left_value(path2))),
            (
                path2.join(file),
                (right_value(&path2.join(file)), Merge::absent()),
            ),
            // path3: file1 -> directory1+(file1-absent)
            (path3.to_owned(), (right_value(path3), left_value(path3))),
            // path4: file1+(file2-file3) -> directory1+(directory2-directory3)
            (path4.to_owned(), (Merge::absent(), left_value(path4))),
            (
                path4.join(file),
                (right_value(&path4.join(file)), Merge::absent()),
            ),
            // path5: directory1 -> file1+(file2-absent)
            (path5.to_owned(), (right_value(path5), Merge::absent())),
            (
                path5.join(file),
                (Merge::absent(), left_value(&path5.join(file))),
            ),
            // path6: directory1 -> file1+(directory1-absent)
            (path6.to_owned(), (right_value(path6), Merge::absent())),
            (
                path6.join(file),
                (Merge::absent(), left_value(&path6.join(file))),
            ),
        ];
        assert_eq!(actual_diff, expected_diff);
        diff_stream_sequential_equals_concurrent(&right_merged, &left_merged, &EverythingMatcher);
    }

    // Diff while filtering by `path1` (file1 -> directory1) as a file
    {
        let matcher = FilesMatcher::new([&path1]);
        let actual_diff: Vec<_> = left_merged
            .diff(&right_merged, &matcher)
            .map(diff_entry_tuple)
            .collect()
            .block_on();
        let expected_diff = vec![
            // path1: file1 -> directory1
            (path1.to_owned(), (left_value(path1), Merge::absent())),
        ];
        assert_eq!(actual_diff, expected_diff);
        diff_stream_sequential_equals_concurrent(&left_merged, &right_merged, &matcher);
    }

    // Diff while filtering by `path1/file` (file1 -> directory1) as a file
    {
        let matcher = FilesMatcher::new([path1.join(file)]);
        let actual_diff: Vec<_> = left_merged
            .diff(&right_merged, &matcher)
            .map(diff_entry_tuple)
            .collect()
            .block_on();
        let expected_diff = vec![
            // path1: file1 -> directory1
            (
                path1.join(file),
                (Merge::absent(), right_value(&path1.join(file))),
            ),
        ];
        assert_eq!(actual_diff, expected_diff);
        diff_stream_sequential_equals_concurrent(&left_merged, &right_merged, &matcher);
    }

    // Diff while filtering by `path1` (file1 -> directory1) as a prefix
    {
        let matcher = PrefixMatcher::new([&path1]);
        let actual_diff: Vec<_> = left_merged
            .diff(&right_merged, &matcher)
            .map(diff_entry_tuple)
            .collect()
            .block_on();
        let expected_diff = vec![
            (path1.to_owned(), (left_value(path1), Merge::absent())),
            (
                path1.join(file),
                (Merge::absent(), right_value(&path1.join(file))),
            ),
        ];
        assert_eq!(actual_diff, expected_diff);
        diff_stream_sequential_equals_concurrent(&left_merged, &right_merged, &matcher);
    }

    // Diff while filtering by `path6` (directory1 -> file1+(directory1-absent)) as
    // a file. We don't see the directory at `path6` on the left side, but we
    // do see the directory that's included in the conflict with a file on the right
    // side.
    {
        let matcher = FilesMatcher::new([&path6]);
        let actual_diff: Vec<_> = left_merged
            .diff(&right_merged, &matcher)
            .map(diff_entry_tuple)
            .collect()
            .block_on();
        let expected_diff = vec![(path6.to_owned(), (Merge::absent(), right_value(path6)))];
        assert_eq!(actual_diff, expected_diff);
        diff_stream_sequential_equals_concurrent(&left_merged, &right_merged, &matcher);
    }
    Ok(())
}

/// Merge 3 resolved trees that can be resolved
#[test]
fn test_merge_simple() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let path1 = repo_path("dir1/file");
    let path2 = repo_path("dir2/file");
    let base1 = create_single_tree(repo, &[(path1, "base"), (path2, "base")]);
    let side1 = create_single_tree(repo, &[(path1, "side1"), (path2, "base")]);
    let side2 = create_single_tree(repo, &[(path1, "base"), (path2, "side2")]);
    let expected = create_single_tree(repo, &[(path1, "side1"), (path2, "side2")]);
    let base1_merged = MergedTree::resolved(repo.store().clone(), base1.id().clone());
    let side1_merged = MergedTree::resolved(repo.store().clone(), side1.id().clone());
    let side2_merged = MergedTree::resolved(repo.store().clone(), side2.id().clone());
    let expected_merged = MergedTree::resolved(repo.store().clone(), expected.id().clone());

    let merged = MergedTree::merge(Merge::from_vec(vec![
        (side1_merged, "side 1".into()),
        (base1_merged, "base 1".into()),
        (side2_merged, "side 2".into()),
    ]))
    .block_on()?;
    assert_tree_eq!(merged, expected_merged);
    Ok(())
}

/// Merge 3 resolved trees that can be partially resolved
#[test]
fn test_merge_partial_resolution() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    // path1 can be resolved, path2 cannot
    let path1 = repo_path("dir1/file");
    let path2 = repo_path("dir2/file");
    let base1 = create_single_tree(repo, &[(path1, "base"), (path2, "base")]);
    let side1 = create_single_tree(repo, &[(path1, "side1"), (path2, "side1")]);
    let side2 = create_single_tree(repo, &[(path1, "base"), (path2, "side2")]);
    let expected_base1 = create_single_tree(repo, &[(path1, "side1"), (path2, "base")]);
    let expected_side1 = create_single_tree(repo, &[(path1, "side1"), (path2, "side1")]);
    let expected_side2 = create_single_tree(repo, &[(path1, "side1"), (path2, "side2")]);
    let base1_merged = MergedTree::resolved(repo.store().clone(), base1.id().clone());
    let side1_merged = MergedTree::resolved(repo.store().clone(), side1.id().clone());
    let side2_merged = MergedTree::resolved(repo.store().clone(), side2.id().clone());
    let expected_merged = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            expected_side1.id().clone(),
            expected_base1.id().clone(),
            expected_side2.id().clone(),
        ]),
        ConflictLabels::from_vec(vec!["side 1".into(), "base 1".into(), "side 2".into()]),
    );

    let merged = MergedTree::merge(Merge::from_vec(vec![
        (side1_merged, "side 1".into()),
        (base1_merged, "base 1".into()),
        (side2_merged, "side 2".into()),
    ]))
    .block_on()?;
    assert_tree_eq!(merged, expected_merged);
    Ok(())
}

/// Merge 3 trees where each one is a 3-way conflict and the result is arrived
/// at by only simplifying the conflict (no need to recurse)
#[test]
fn test_merge_simplify_only() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let path = repo_path("dir1/file");
    let tree1 = create_single_tree(repo, &[(path, "1")]);
    let tree2 = create_single_tree(repo, &[(path, "2")]);
    let tree3 = create_single_tree(repo, &[(path, "3")]);
    let tree4 = create_single_tree(repo, &[(path, "4")]);
    let tree5 = create_single_tree(repo, &[(path, "5")]);
    let expected = tree5.clone();
    let base1_merged = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            tree2.id().clone(),
            tree1.id().clone(),
            tree3.id().clone(),
        ]),
        ConflictLabels::from_vec(vec!["tree 2".into(), "tree 1".into(), "tree 3".into()]),
    );
    let side1_merged = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            tree4.id().clone(),
            tree1.id().clone(),
            tree2.id().clone(),
        ]),
        ConflictLabels::from_vec(vec!["tree 4".into(), "tree 1".into(), "tree 2".into()]),
    );
    let side2_merged = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            tree5.id().clone(),
            tree4.id().clone(),
            tree3.id().clone(),
        ]),
        ConflictLabels::from_vec(vec!["tree 5".into(), "tree 4".into(), "tree 3".into()]),
    );
    let expected_merged = MergedTree::resolved(repo.store().clone(), expected.id().clone());

    let merged = MergedTree::merge(Merge::from_vec(vec![
        (side1_merged, "side 1".into()),
        (base1_merged, "base 1".into()),
        (side2_merged, "side 2".into()),
    ]))
    .block_on()?;
    assert_tree_eq!(merged, expected_merged);
    Ok(())
}

/// Merge 3 trees with 3+1+1 terms (i.e. a 5-way conflict) such that resolving
/// the conflict between the trees leads to two trees being the same, so the
/// result is a 3-way conflict.
#[test]
fn test_merge_simplify_result() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    // The conflict in path1 cannot be resolved, but the conflict in path2 can.
    let path1 = repo_path("dir1/file");
    let path2 = repo_path("dir2/file");
    let side1_left = create_single_tree(repo, &[(path1, "2"), (path2, "2")]);
    let side1_base = create_single_tree(repo, &[(path1, "1"), (path2, "1")]);
    let side1_right = create_single_tree(repo, &[(path1, "3"), (path2, "3")]);
    let base1 = create_single_tree(repo, &[(path1, "4"), (path2, "2")]);
    let side2 = create_single_tree(repo, &[(path1, "4"), (path2, "1")]);
    let expected_side1 = create_single_tree(repo, &[(path1, "2"), (path2, "3")]);
    let expected_base1 = create_single_tree(repo, &[(path1, "1"), (path2, "3")]);
    let expected_side2 = create_single_tree(repo, &[(path1, "3"), (path2, "3")]);
    let side1_merged = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            side1_left.id().clone(),
            side1_base.id().clone(),
            side1_right.id().clone(),
        ]),
        ConflictLabels::from_vec(vec![
            "side 1 left".into(),
            "side 1 base".into(),
            "side 1 right".into(),
        ]),
    );
    let base1_merged = MergedTree::resolved(repo.store().clone(), base1.id().clone());
    let side2_merged = MergedTree::resolved(repo.store().clone(), side2.id().clone());
    let expected_merged = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            expected_side1.id().clone(),
            expected_base1.id().clone(),
            expected_side2.id().clone(),
        ]),
        ConflictLabels::from_vec(vec![
            "side 1 left".into(),
            "side 1 base".into(),
            "side 1 right".into(),
        ]),
    );

    // Although we pass labels here, they don't appear in the final result. The
    // "side 1" label is ignored because that side is already conflicted. The "base
    // 1" and "side 2" labels are used, but then those sides are removed after
    // resolving and simplifying.
    let merged = MergedTree::merge(Merge::from_vec(vec![
        (side1_merged, "side 1".into()),
        (base1_merged, "base 1".into()),
        (side2_merged, "side 2".into()),
    ]))
    .block_on()?;
    assert_tree_eq!(merged, expected_merged);
    Ok(())
}

/// Test that resolved trees take their labels from `MergeLabels`.
#[test]
fn test_merge_simplify_result_with_resolved_labels() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    // The conflict in path1 cannot be resolved, but the conflict in path2 can.
    let path1 = repo_path("dir1/file");
    let path2 = repo_path("dir2/file");
    let side1 = create_single_tree(repo, &[(path1, "2"), (path2, "2")]);
    let base1 = create_single_tree(repo, &[(path1, "1"), (path2, "1")]);
    let side2_left = create_single_tree(repo, &[(path1, "3"), (path2, "3")]);
    let side2_base = create_single_tree(repo, &[(path1, "4"), (path2, "2")]);
    let side2_right = create_single_tree(repo, &[(path1, "4"), (path2, "1")]);
    let expected_side1 = create_single_tree(repo, &[(path1, "2"), (path2, "3")]);
    let expected_base1 = create_single_tree(repo, &[(path1, "1"), (path2, "3")]);
    let expected_side2 = create_single_tree(repo, &[(path1, "3"), (path2, "3")]);
    let side1_merged = MergedTree::resolved(repo.store().clone(), side1.id().clone());
    let base1_merged = MergedTree::resolved(repo.store().clone(), base1.id().clone());
    let side2_merged = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            side2_left.id().clone(),
            side2_base.id().clone(),
            side2_right.id().clone(),
        ]),
        ConflictLabels::from_vec(vec![
            "side 2 left".into(),
            "side 2 base".into(),
            "side 2 right".into(),
        ]),
    );
    let expected_merged = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            expected_side1.id().clone(),
            expected_base1.id().clone(),
            expected_side2.id().clone(),
        ]),
        ConflictLabels::from_vec(vec!["side 1".into(), "".into(), "side 2 left".into()]),
    );

    // Since side 1 is resolved, it will use the provided "side 1" label. Since side
    // 2 is conflicted, its existing labels are used instead of the provided "side
    // 2" label. Two of the terms from side 2 will be removed after resolving and
    // simplifying. One of the terms has an empty label, which should be preserved.
    let merged = MergedTree::merge(Merge::from_vec(vec![
        (side1_merged, "side 1".into()),
        (base1_merged, "".into()),
        (side2_merged, "side 2".into()),
    ]))
    .block_on()?;
    assert_tree_eq!(merged, expected_merged);
    Ok(())
}

/// Test that we simplify content-level conflicts before passing them to
/// files::merge().
///
/// This is what happens when you squash a conflict resolution into a conflict
/// and it gets propagated to a child where the conflict is different.
#[test]
fn test_merge_simplify_file_conflict() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let conflict_path = repo_path("CHANGELOG.md");
    let other_path = repo_path("other");

    let prefix = r#"### New features

* The `ancestors()` revset function now takes an optional `depth` argument
  to limit the depth of the ancestor set. For example, use `jj log -r
  'ancestors(@, 5)` to view the last 5 commits.

* Support for the Watchman filesystem monitor is now bundled by default. Set
  `fsmonitor.backend = "watchman"` in your repo to enable.
"#;
    let suffix = r#"
### Fixed bugs 
"#;
    let parent_base_text = format!(r#"{prefix}{suffix}"#);
    let parent_left_text = format!(
        r#"{prefix}
* `jj op log` now supports `--no-graph`.
{suffix}"#
    );
    let parent_right_text = format!(
        r#"{prefix}
* You can now configure the set of immutable commits via
  `revsets.immutable-heads`. For example, set it to `"main"` to prevent
  rewriting commits on the `main` branch.
{suffix}"#
    );
    let child1_right_text = format!(
        r#"{prefix}
* You can now configure the set of immutable commits via
  `revsets.immutable-heads`. For example, set it to `"main"` to prevent
  rewriting commits on the `main` branch. The new `immutable()` revset resolves
  to these immutable commits.
{suffix}"#
    );
    let child2_text = format!(
        r#"{prefix}
* You can now configure the set of immutable commits via
  `revsets.immutable-heads`. For example, set it to `"main"` to prevent
  rewriting commits on the `main` branch.

* `jj op log` now supports `--no-graph`.
{suffix}"#
    );
    let expected_text = format!(
        r#"{prefix}
* You can now configure the set of immutable commits via
  `revsets.immutable-heads`. For example, set it to `"main"` to prevent
  rewriting commits on the `main` branch. The new `immutable()` revset resolves
  to these immutable commits.

* `jj op log` now supports `--no-graph`.
{suffix}"#
    );

    // conflict in parent commit
    let parent_base = create_single_tree(repo, &[(conflict_path, &parent_base_text)]);
    let parent_left = create_single_tree(repo, &[(conflict_path, &parent_left_text)]);
    let parent_right = create_single_tree(repo, &[(conflict_path, &parent_right_text)]);
    let parent_merged = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            parent_left.id().clone(),
            parent_base.id().clone(),
            parent_right.id().clone(),
        ]),
        ConflictLabels::from_vec(vec![
            "parent left".into(),
            "parent base".into(),
            "parent right".into(),
        ]),
    );

    // different conflict in child
    let child1_base = create_single_tree(
        repo,
        &[(other_path, "child1"), (conflict_path, &parent_base_text)],
    );
    let child1_left = create_single_tree(
        repo,
        &[(other_path, "child1"), (conflict_path, &parent_left_text)],
    );
    let child1_right = create_single_tree(
        repo,
        &[(other_path, "child1"), (conflict_path, &child1_right_text)],
    );
    let child1_merged = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            child1_left.id().clone(),
            child1_base.id().clone(),
            child1_right.id().clone(),
        ]),
        ConflictLabels::from_vec(vec![
            "child 1 left".into(),
            "child 1 base".into(),
            "child 1 right".into(),
        ]),
    );

    // resolved state
    let child2 = create_single_tree(repo, &[(conflict_path, &child2_text)]);
    let child2_merged = MergedTree::resolved(repo.store().clone(), child2.id().clone());

    // expected result
    let expected = create_single_tree(
        repo,
        &[(other_path, "child1"), (conflict_path, &expected_text)],
    );
    let expected_merged = MergedTree::resolved(repo.store().clone(), expected.id().clone());

    let merged = MergedTree::merge(Merge::from_vec(vec![
        (child1_merged, "child 1".into()),
        (parent_merged, "parent".into()),
        (child2_merged, "child 2".into()),
    ]))
    .block_on()?;
    assert_tree_eq!(merged, expected_merged);

    // Also test the setup by checking that the unsimplified content conflict cannot
    // be resolved. If we later change files::merge() so this no longer fails, it
    // probably means that we can delete this whole test (the Merge::simplify() call
    // in try_resolve_file_conflict() is just an optimization then).
    let text_merge = Merge::from_removes_adds(
        vec![Merge::from_removes_adds(
            vec![parent_base_text.as_bytes()],
            vec![parent_left_text.as_bytes(), parent_right_text.as_bytes()],
        )],
        vec![
            Merge::from_removes_adds(
                vec![parent_base_text.as_bytes()],
                vec![parent_left_text.as_bytes(), child1_right_text.as_bytes()],
            ),
            Merge::resolved(child2_text.as_bytes()),
        ],
    );
    assert!(files::try_merge(&text_merge.flatten(), repo.store().merge_options()).is_none());
    Ok(())
}

/// Like `test_merge_simplify_file_conflict()`, but some of the conflicts are
/// absent.
#[test]
fn test_merge_simplify_file_conflict_with_absent() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    // conflict_path doesn't exist in parent and child2_left, and these two
    // trees can't be canceled out at the root level. Still the file merge
    // should succeed by eliminating absent entries.
    let child2_path = repo_path("file_child2");
    let conflict_path = repo_path("dir/file_conflict");
    let child1 = create_single_tree(repo, &[(conflict_path, "1\n0\n")]);
    let parent = create_single_tree(repo, &[]);
    let child2_left = create_single_tree(repo, &[(child2_path, "")]);
    let child2_base = create_single_tree(repo, &[(child2_path, ""), (conflict_path, "0\n")]);
    let child2_right = create_single_tree(repo, &[(child2_path, ""), (conflict_path, "0\n2\n")]);
    let child1_merged = MergedTree::resolved(repo.store().clone(), child1.id().clone());
    let parent_merged = MergedTree::resolved(repo.store().clone(), parent.id().clone());
    let child2_merged = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(vec![
            child2_left.id().clone(),
            child2_base.id().clone(),
            child2_right.id().clone(),
        ]),
        ConflictLabels::from_vec(vec![
            "child 2 left".into(),
            "child 2 base".into(),
            "child 2 right".into(),
        ]),
    );

    let expected = create_single_tree(repo, &[(child2_path, ""), (conflict_path, "1\n0\n2\n")]);
    let expected_merged = MergedTree::resolved(repo.store().clone(), expected.id().clone());

    let merged = MergedTree::merge(Merge::from_vec(vec![
        (child1_merged, "child 1".into()),
        (parent_merged, "parent".into()),
        (child2_merged, "child 2".into()),
    ]))
    .block_on()?;
    assert_tree_eq!(merged, expected_merged);
    Ok(())
}

#[test]
fn test_diff_with_trees_dir_added_removed() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let file_path = repo_path("file");
    let dir_path = repo_path("dir");
    let dir_file_path = repo_path("dir/file");

    // Tree 1: root has "file"
    let tree1 = create_single_tree(repo, &[(file_path, "content")]);

    // Tree 2: root has "file" and "dir/file"
    let tree2 = create_single_tree(repo, &[(file_path, "content"), (dir_file_path, "content")]);

    let tree1_merged = MergedTree::resolved(repo.store().clone(), tree1.id().clone());
    let tree2_merged = MergedTree::resolved(repo.store().clone(), tree2.id().clone());

    // Forward diff: tree1 -> tree2 (Directory "dir" added)
    let diff: Vec<_> = tree1_merged
        .diff_with_trees(&tree2_merged, &EverythingMatcher)
        .map(diff_entry_tuple)
        .collect()
        .block_on();

    // Expecting 3 entries: the root directory, the directory itself, and the file
    // inside it.
    assert_eq!(diff.len(), 3);

    // 1. Change in the root directory
    assert_eq!(diff[0].0, RepoPathBuf::root());
    assert!(diff[0].1.0.is_tree()); // Before: Tree
    assert!(diff[0].1.1.is_tree()); // After: Tree

    // 2. The directory "dir" is added
    assert_eq!(diff[1].0, dir_path.to_owned());
    assert!(diff[1].1.0.is_absent()); // Before: Absent
    assert!(diff[1].1.1.is_tree()); // After: Tree

    // 3. The file "dir/file" is added
    assert_eq!(diff[2].0, dir_file_path.to_owned());
    assert!(diff[2].1.0.is_absent()); // Before: Absent
    assert!(diff[2].1.1.is_present()); // After: Present (File)

    // Reverse diff: tree2 -> tree1 (Directory "dir" removed)
    let diff_rev: Vec<_> = tree2_merged
        .diff_with_trees(&tree1_merged, &EverythingMatcher)
        .map(diff_entry_tuple)
        .collect()
        .block_on();

    assert_eq!(diff_rev.len(), 3);
    assert_eq!(diff_rev[1].0, dir_path.to_owned());
    assert!(diff_rev[1].1.0.is_tree()); // Before: Tree
    assert!(diff_rev[1].1.1.is_absent()); // After: Absent

    diff_stream_sequential_equals_concurrent(&tree1_merged, &tree2_merged, &EverythingMatcher);
    Ok(())
}

#[test]
fn test_diff_with_trees_recursive_modification() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let path = repo_path("dir/subdir/file");
    let dir_path = repo_path("dir");
    let subdir_path = repo_path("dir/subdir");

    // Two trees with different content in the deep file
    let tree1 = create_single_tree(repo, &[(path, "a")]);
    let tree2 = create_single_tree(repo, &[(path, "b")]);

    let merged1 = MergedTree::resolved(repo.store().clone(), tree1.id().clone());
    let merged2 = MergedTree::resolved(repo.store().clone(), tree2.id().clone());

    let diff: Vec<_> = merged1
        .diff_with_trees(&merged2, &EverythingMatcher)
        .map(diff_entry_tuple)
        .collect()
        .block_on();

    // Expecting 4 entries: root, dir, dir/subdir, and dir/subdir/file
    assert_eq!(diff.len(), 4);

    // 1. root changed (Tree -> Tree)
    assert_eq!(diff[0].0, RepoPathBuf::root());
    assert!(diff[0].1.0.is_tree());
    assert!(diff[0].1.1.is_tree());
    assert_ne!(diff[0].1.0, diff[0].1.1); // IDs should differ

    // 2. "dir" changed (Tree -> Tree)
    assert_eq!(diff[1].0, dir_path.to_owned());
    assert!(diff[1].1.0.is_tree());
    assert!(diff[1].1.1.is_tree());
    assert_ne!(diff[1].1.0, diff[1].1.1); // IDs should differ

    // 3. "dir/subdir" changed (Tree -> Tree)
    assert_eq!(diff[2].0, subdir_path.to_owned());
    assert!(diff[2].1.0.is_tree());
    assert!(diff[2].1.1.is_tree());
    assert_ne!(diff[2].1.0, diff[2].1.1); // IDs should differ

    // 4. "dir/subdir/file" changed (File -> File)
    assert_eq!(diff[3].0, path.to_owned());
    assert!(diff[3].1.0.is_present());
    assert!(diff[3].1.1.is_present());

    diff_stream_sequential_equals_concurrent(&merged1, &merged2, &EverythingMatcher);
    Ok(())
}

#[test]
fn test_diff_with_trees_no_modifications() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let file_path = repo_path("file");

    // Tree 1: root has "file"
    let tree1 = create_single_tree(repo, &[(file_path, "content")]);

    // Tree 2: root has "file"
    let tree2 = create_single_tree(repo, &[(file_path, "content")]);

    let tree1_merged = MergedTree::resolved(repo.store().clone(), tree1.id().clone());
    let tree2_merged = MergedTree::resolved(repo.store().clone(), tree2.id().clone());

    let diff: Vec<_> = tree1_merged
        .diff_with_trees(&tree2_merged, &EverythingMatcher)
        .map(diff_entry_tuple)
        .collect()
        .block_on();

    // Expecting 0 entries: the trees are identical
    assert_eq!(diff.len(), 0);

    // Reverse diff
    let diff_rev: Vec<_> = tree2_merged
        .diff_with_trees(&tree1_merged, &EverythingMatcher)
        .map(diff_entry_tuple)
        .collect()
        .block_on();

    assert_eq!(diff_rev.len(), 0);

    diff_stream_sequential_equals_concurrent(&tree1_merged, &tree2_merged, &EverythingMatcher);
    Ok(())
}

#[test]
fn test_diff_with_trees_files_matcher_for_file() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let dir_path = repo_path("m");
    let path_a = repo_path("m/a.rs");
    let path_b = repo_path("b.rs");

    // Create two trees with the same structure: subdir "m" and file "b.rs".
    // "b.rs" has the same content in both trees.
    // "m/a.rs" has different content, causing a diff.
    let tree1 = create_single_tree(repo, &[(path_a, "content_v1"), (path_b, "fixed_content")]);
    let tree2 = create_single_tree(repo, &[(path_a, "content_v2"), (path_b, "fixed_content")]);

    let merged1 = MergedTree::resolved(repo.store().clone(), tree1.id().clone());
    let merged2 = MergedTree::resolved(repo.store().clone(), tree2.id().clone());

    let matcher = FilesMatcher::new([path_a, path_b]);
    // Just make sure the matcher is configured as expected.
    assert!(matcher.matches(path_a));
    assert!(matcher.matches(path_b));

    let diff: Vec<_> = merged1
        .diff_with_trees(&merged2, &matcher)
        .map(diff_entry_tuple)
        .collect()
        .block_on();

    // Verify that the diff contains exactly "m/a.rs" and the directories it's
    // in. The matcher doesn't match the directories' own paths, but it can't
    // rule out that files in them match.
    assert_eq!(diff.len(), 3);

    // 1. root changed (Tree -> Tree)
    assert_eq!(diff[0].0, RepoPathBuf::root());
    assert!(diff[0].1.0.is_tree());
    assert!(diff[0].1.1.is_tree());

    // 2. "m" changed (Tree -> Tree)
    assert_eq!(diff[1].0, dir_path.to_owned());
    assert!(diff[1].1.0.is_tree());
    assert!(diff[1].1.1.is_tree());

    // 3. "m/a.rs" changed (File -> File)
    assert_eq!(diff[2].0, path_a.to_owned());

    // Verify that the file IDs differ due to the content change
    let (before, after) = &diff[2].1;
    assert_ne!(before, after);

    diff_stream_sequential_equals_concurrent(&merged1, &merged2, &matcher);
    Ok(())
}

#[test]
fn test_diff_with_trees_glob_matcher_for_path() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let dir_path = repo_path("m");
    let path_a = repo_path("m/a.rs");
    let path_b = repo_path("b.rs");

    // Create two trees with the same structure: subdir "m" and file "b.rs".
    // "b.rs" has the same content in both trees.
    // "m/a.rs" has different content, causing a diff.
    let tree1 = create_single_tree(repo, &[(path_a, "content_v1"), (path_b, "fixed_content")]);
    let tree2 = create_single_tree(repo, &[(path_a, "content_v2"), (path_b, "fixed_content")]);

    let merged1 = MergedTree::resolved(repo.store().clone(), tree1.id().clone());
    let merged2 = MergedTree::resolved(repo.store().clone(), tree2.id().clone());

    let mut builder = GlobsMatcher::builder().prefix_paths(true);
    let glob = PathGlobPattern::parse("**/m")?;
    builder.add(RepoPath::root(), &glob);
    let matcher = builder.build();
    // Just make sure the matcher is configured as expected.
    assert!(matcher.matches(dir_path));
    assert!(matcher.matches(path_a));
    assert!(!matcher.matches(path_b));

    let diff: Vec<_> = merged1
        .diff_with_trees(&merged2, &matcher)
        .map(diff_entry_tuple)
        .collect()
        .block_on();

    // Verify that the diff contains exactly the root, "m" and "m/a.rs"
    assert_eq!(diff.len(), 3);

    // 1. root changed (Tree -> Tree)
    assert_eq!(diff[0].0, RepoPathBuf::root());
    assert!(diff[0].1.0.is_tree());
    assert!(diff[0].1.1.is_tree());
    assert_ne!(diff[0].1.0, diff[0].1.1); // IDs should differ

    // 2. "m" changed (Tree -> Tree)
    assert_eq!(diff[1].0, dir_path.to_owned());
    assert!(diff[1].1.0.is_tree());
    assert!(diff[1].1.1.is_tree());
    assert_ne!(diff[1].1.0, diff[1].1.1); // IDs should differ

    // 3. "m/a.rs" changed (File -> File)
    assert_eq!(diff[2].0, path_a.to_owned());
    assert!(!diff[2].1.0.is_tree());
    assert!(!diff[2].1.1.is_tree());
    assert_ne!(diff[2].1.0, diff[2].1.1); // IDs should differ

    diff_stream_sequential_equals_concurrent(&merged1, &merged2, &matcher);
    Ok(())
}

#[test]
fn test_diff_with_trees_files_matcher_for_intermediate_directory() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    let dir_path = repo_path("m");
    let path_a = repo_path("m/a.rs");
    let path_b = repo_path("b.rs");

    // Create two trees with the same structure: subdir "m" and file "b.rs".
    // "b.rs" has the same content in both trees.
    // "m/a.rs" has different content, causing a diff.
    let tree1 = create_single_tree(repo, &[(path_a, "content_v1"), (path_b, "fixed_content")]);
    let tree2 = create_single_tree(repo, &[(path_a, "content_v2"), (path_b, "fixed_content")]);

    let merged1 = MergedTree::resolved(repo.store().clone(), tree1.id().clone());
    let merged2 = MergedTree::resolved(repo.store().clone(), tree2.id().clone());

    let matcher = FilesMatcher::new([dir_path]);
    // Just make sure the matcher is configured as expected.
    assert!(matcher.matches(dir_path));
    assert!(!matcher.matches(path_a));
    assert!(!matcher.matches(path_b));

    let diff: Vec<_> = merged1
        .diff_with_trees(&merged2, &matcher)
        .map(diff_entry_tuple)
        .collect()
        .block_on();

    // The matcher matches a file at "m", not the files in a directory at "m",
    // so there's no entry for the directory. There's an entry for the root
    // because a file in it could match.
    assert_eq!(diff.len(), 1);
    assert_eq!(diff[0].0, RepoPathBuf::root());
    assert!(diff[0].1.0.is_tree());
    assert!(diff[0].1.1.is_tree());

    diff_stream_sequential_equals_concurrent(&merged1, &merged2, &matcher);
    Ok(())
}

fn expected_creation(
    path: &RepoPath,
    val: &MergedTreeValue,
) -> (RepoPathBuf, Merge<CopyHistoryDiffTerm>) {
    (
        path.to_owned(),
        Merge::resolved(CopyHistoryDiffTerm {
            target_value: val.first().clone(),
            sources: vec![],
        }),
    )
}

fn expected_deletion(
    path: &RepoPath,
    val: &MergedTreeValue,
) -> (RepoPathBuf, Merge<CopyHistoryDiffTerm>) {
    (
        path.to_owned(),
        Merge::resolved(CopyHistoryDiffTerm {
            target_value: None,
            sources: vec![(CopyHistorySource::Normal, val.clone())],
        }),
    )
}

fn expected_normal(
    path: &RepoPath,
    old_val: &MergedTreeValue,
    new_val: &MergedTreeValue,
) -> (RepoPathBuf, Merge<CopyHistoryDiffTerm>) {
    (
        path.to_owned(),
        Merge::resolved(CopyHistoryDiffTerm {
            target_value: new_val.first().clone(),
            sources: vec![(CopyHistorySource::Normal, old_val.clone())],
        }),
    )
}

fn expected_copy(
    old_path: &RepoPath,
    old_val: &MergedTreeValue,
    new_path: &RepoPath,
    new_val: &MergedTreeValue,
) -> (RepoPathBuf, Merge<CopyHistoryDiffTerm>) {
    (
        new_path.to_owned(),
        Merge::resolved(CopyHistoryDiffTerm {
            target_value: new_val.first().clone(),
            sources: vec![(
                CopyHistorySource::Copy(old_path.to_owned()),
                old_val.clone(),
            )],
        }),
    )
}

fn expected_rename(
    old_path: &RepoPath,
    old_val: &MergedTreeValue,
    new_path: &RepoPath,
    new_val: &MergedTreeValue,
) -> (RepoPathBuf, Merge<CopyHistoryDiffTerm>) {
    (
        new_path.to_owned(),
        Merge::resolved(CopyHistoryDiffTerm {
            target_value: new_val.first().clone(),
            sources: vec![(
                CopyHistorySource::Rename(old_path.to_owned()),
                old_val.clone(),
            )],
        }),
    )
}

fn collect_diffs(
    left: &MergedTree,
    right: &MergedTree,
) -> Vec<(RepoPathBuf, Merge<CopyHistoryDiffTerm>)> {
    left.diff_with_copy_history(right, &EverythingMatcher)
        .map(|diff| (diff.target_path, diff.diffs.unwrap()))
        .collect()
        .block_on()
}

#[test]
fn test_copy_diffstream_no_history_change() -> TestResult {
    // CASE: edit foo.txt contents, no history changes
    let test_repo = testutils::TestRepo::init();
    let repo = &test_repo.repo;

    let foo = repo_path("foo.txt");
    let bar = repo_path("bar.txt");
    let histories = write_copy_histories(repo, &[(foo, vec![]), (bar, vec![foo])]);

    let left = create_tree_with_copy_history(repo, &histories, &[(foo, "foo"), (bar, "bar")]);
    let foo_val_left = left.path_value(foo).block_on()?;
    let right =
        create_tree_with_copy_history(repo, &histories, &[(foo, "edited foo"), (bar, "bar")]);
    let foo_val_right = right.path_value(foo).block_on()?;
    assert_eq!(
        collect_diffs(&left, &right),
        [expected_normal(foo, &foo_val_left, &foo_val_right)],
    );
    Ok(())
}

#[test]
fn test_copy_diffstream_copy() -> TestResult {
    // CASE: Copy foo.txt -> bar.txt
    let test_repo = testutils::TestRepo::init();
    let repo = &test_repo.repo;

    let foo = repo_path("foo.txt");
    let bar = repo_path("bar.txt");
    let histories = write_copy_histories(repo, &[(foo, vec![]), (bar, vec![foo])]);

    let left = create_tree_with_copy_history(repo, &histories, &[(foo, "foo")]);
    let foo_val = left.path_value(foo).block_on()?;

    let right = create_tree_with_copy_history(
        repo,
        &histories,
        &[(foo, "foo"), (bar, "bar - copied from foo")],
    );
    let bar_val = right.path_value(bar).block_on()?;

    assert_eq!(
        collect_diffs(&left, &right),
        [expected_copy(foo, &foo_val, bar, &bar_val)],
    );

    // also check reverse diff
    assert_eq!(
        collect_diffs(&right, &left),
        [expected_deletion(bar, &bar_val)],
    );
    Ok(())
}

#[test]
fn test_copy_diffstream_rename() -> TestResult {
    // CASE: remove foo.txt; bar.txt should show up as a Rename
    let test_repo = testutils::TestRepo::init();
    let repo = &test_repo.repo;

    let foo = repo_path("foo.txt");
    let bar = repo_path("bar.txt");
    let histories = write_copy_histories(repo, &[(foo, vec![]), (bar, vec![foo])]);

    let left = create_tree_with_copy_history(repo, &histories, &[(foo, "foo")]);
    let foo_val = left.path_value(foo).block_on()?;
    let right = create_tree_with_copy_history(repo, &histories, &[(bar, "bar - renamed from foo")]);
    let bar_val = right.path_value(bar).block_on()?;
    assert_eq!(
        collect_diffs(&left, &right),
        [
            expected_rename(foo, &foo_val, bar, &bar_val),
            // TODO: this deletion should disappear eventually; see NOTE[deletion-diff-entry] in
            // copies.rs
            expected_deletion(foo, &foo_val),
        ],
    );

    // reverse diff
    assert_eq!(
        collect_diffs(&right, &left),
        [
            // TODO: this deletion should disappear eventually; see NOTE[deletion-diff-entry] in
            // copies.rs
            expected_deletion(bar, &bar_val),
            expected_rename(bar, &bar_val, foo, &foo_val),
        ],
    );
    Ok(())
}

#[test]
fn test_copy_diffstream_file_dir_mismatch() -> TestResult {
    // CASE: file / dir mismatch
    let test_repo = testutils::TestRepo::init();
    let repo = &test_repo.repo;

    let file_dir_path = repo_path("file_or_dir");
    let file_dir_subpath = repo_path("file_or_dir/file");
    let histories =
        write_copy_histories(repo, &[(file_dir_path, vec![]), (file_dir_subpath, vec![])]);
    let left =
        create_tree_with_copy_history(repo, &histories, &[(file_dir_path, "a file for now")]);
    let file_val = left.path_value(file_dir_path).block_on()?;
    let right =
        create_tree_with_copy_history(repo, &histories, &[(file_dir_subpath, "parent is a dir")]);
    let subpath_val = right.path_value(file_dir_subpath).block_on()?;
    assert_eq!(
        collect_diffs(&left, &right),
        [
            expected_deletion(file_dir_path, &file_val),
            expected_creation(file_dir_subpath, &subpath_val),
        ],
    );

    // backwards diff
    assert_eq!(
        collect_diffs(&right, &left),
        [
            expected_creation(file_dir_path, &file_val),
            expected_deletion(file_dir_subpath, &subpath_val),
        ],
    );
    Ok(())
}

#[test]
fn test_copy_diffstream_symlink_mismatch() -> TestResult {
    // CASE: file / symlink mismatch
    let test_repo = testutils::TestRepo::init();
    let repo = &test_repo.repo;

    let path = repo_path("file_or_symlink");
    let histories = write_copy_histories(repo, &[(path, vec![])]);
    let left = create_tree_with_copy_history(repo, &histories, &[(path, "a file for now")]);
    let file_val = left.path_value(path).block_on()?;

    let mut builder = TestTreeBuilder::new(repo.store().clone());
    builder.symlink(path, "./symlink_target");
    let right = builder.write_merged_tree();
    let symlink_val = right.path_value(path).block_on()?;

    assert_eq!(
        collect_diffs(&left, &right),
        [expected_normal(path, &file_val, &symlink_val)],
    );

    // N.B.: this case is asymmetric because of copy-history tracking when the right
    // side is a file. If we address the TODO in CopyDiffStream::poll_next(), this
    // would also be a single `expected_normal` entry.
    assert_eq!(
        collect_diffs(&right, &left),
        [
            expected_deletion(path, &symlink_val),
            expected_creation(path, &file_val),
        ],
    );
    Ok(())
}

#[test]
fn test_copy_diffstream_symlink_with_history() -> TestResult {
    let test_repo = testutils::TestRepo::init();
    let repo = &test_repo.repo;

    let path = repo_path("file_or_symlink");
    let other_path = repo_path("other_file");
    let histories = write_copy_histories(repo, &[(other_path, vec![]), (path, vec![other_path])]);
    let left = create_tree_with_copy_history(
        repo,
        &histories,
        &[(path, "a file for now"), (other_path, "other file")],
    );
    let file_val = left.path_value(path).block_on()?;

    let mut builder = TestTreeBuilder::new(repo.store().clone());
    builder.symlink(path, "./symlink_target");
    builder
        .file(other_path, "other file")
        .copy_history(&histories[other_path]);
    let right = builder.write_merged_tree();
    let symlink_val = right.path_value(path).block_on()?;
    let other_val = right.path_value(other_path).block_on()?;

    assert_eq!(
        collect_diffs(&left, &right),
        [expected_normal(path, &file_val, &symlink_val)],
    );

    assert_eq!(
        collect_diffs(&right, &left),
        [
            expected_deletion(path, &symlink_val),
            expected_copy(other_path, &other_val, path, &file_val),
        ],
    );
    Ok(())
}

#[test]
fn test_copy_diffstream_distinct_histories() -> TestResult {
    // CASE: same path, unrelated ancestries; e.g. a path is created, then
    // deleted, then recreated.
    let test_repo = testutils::TestRepo::init();
    let repo = &test_repo.repo;

    let foo = repo_path("foo.txt");
    let histories1: HashMap<_, _> = [(
        foo.to_owned(),
        CopyHistory {
            current_path: foo.to_owned(),
            parents: vec![],
            salt: vec![1], // Use a salt to create a distinct CopyHistory
        },
    )]
    .into_iter()
    .collect();
    let histories2: HashMap<_, _> = [(
        foo.to_owned(),
        CopyHistory {
            current_path: foo.to_owned(),
            parents: vec![],
            salt: vec![2], // Use a salt to create a distinct CopyHistory
        },
    )]
    .into_iter()
    .collect();

    let left = create_tree_with_copy_history(repo, &histories1, &[(foo, "first foo")]);
    let foo_val1 = left.path_value(foo).block_on()?;

    let right = create_tree_with_copy_history(repo, &histories2, &[(foo, "second foo")]);
    let foo_val2 = right.path_value(foo).block_on()?;
    assert_eq!(
        collect_diffs(&left, &right),
        [
            // TODO: these deletion/creation entries should eventually be replaced with a single
            // "normal" entry; see NOTE[deletion-diff-entry] in copies.rs
            expected_deletion(foo, &foo_val1),
            expected_creation(foo, &foo_val2),
        ],
    );
    Ok(())
}

#[test]
fn test_copy_diffstream_dest_conflict() -> TestResult {
    let test_repo = testutils::TestRepo::init();
    let repo = &test_repo.repo;

    let foo = repo_path("foo.txt");
    let bar = repo_path("bar.txt");
    let histories = write_copy_histories(repo, &[(foo, vec![]), (bar, vec![foo])]);

    // CASE: skip rename detection when there are conflicts
    let left = create_tree_with_copy_history(repo, &histories, &[(foo, "foo")]);
    let foo_val = left.path_value(foo).block_on()?;

    let right1 =
        create_tree_with_copy_history(repo, &histories, &[(bar, "foobar - renamed from foo")]);
    let right2 =
        create_tree_with_copy_history(repo, &histories, &[(bar, "foobaz - renamed from foo")]);
    let right = MergedTree::merge(Merge::from_vec(vec![
        (right1.clone(), "right1".into()),
        (left.clone(), "left".into()),
        (right2.clone(), "right2".into()),
    ]))
    .block_on()
    .expect("Expected successful merge");
    let expected = [
        // bar.txt is conflicted, and does not show copy-history sources despite being renamed from
        // foo.txt
        (
            bar.to_owned(),
            Merge::from_removes_adds(
                [CopyHistoryDiffTerm {
                    target_value: None,
                    sources: vec![],
                }],
                [
                    CopyHistoryDiffTerm {
                        target_value: right1.path_value(bar).block_on()?.first().clone(),
                        sources: vec![],
                    },
                    CopyHistoryDiffTerm {
                        target_value: right2.path_value(bar).block_on()?.first().clone(),
                        sources: vec![],
                    },
                ],
            ),
        ),
        // foo.txt is deleted; it is not matched against a conflicted target, despite being renamed
        // to bar.txt
        expected_deletion(foo, &foo_val),
    ];
    assert_eq!(collect_diffs(&left, &right), expected);
    Ok(())
}

#[test]
fn test_copy_diffstream_source_conflict() -> TestResult {
    let test_repo = testutils::TestRepo::init();
    let repo = &test_repo.repo;

    let foo = repo_path("foo.txt");
    let bar = repo_path("bar.txt");
    let histories = write_copy_histories(repo, &[(foo, vec![]), (bar, vec![foo])]);

    // CASE: conflict in source rather than target
    let base_tree = create_tree_with_copy_history(repo, &histories, &[(foo, "foo")]);
    let foo_val = base_tree.path_value(foo).block_on()?;

    let left1 = create_tree_with_copy_history(repo, &histories, &[(foo, "Foo V1")]);
    let left2 = create_tree_with_copy_history(repo, &histories, &[(foo, "foo vX")]);
    let left = MergedTree::merge(Merge::from_vec(vec![
        (left1.clone(), "left1".into()),
        (base_tree.clone(), "base_tree".into()),
        (left2.clone(), "left2".into()),
    ]))
    .block_on()
    .expect("Expected successful merge");
    // Rename foo.txt to bar.txt, with resolved contents
    let right = create_tree_with_copy_history(repo, &histories, &[(bar, "Foo v1.X")]);
    let expected = [
        // bar.txt is not matched against a conflicted source, despite being renamed from foo.txt
        expected_creation(bar, &right.path_value(bar).block_on()?),
        // Conflicted foo.txt is deleted
        (
            foo.to_owned(),
            Merge::resolved(CopyHistoryDiffTerm {
                target_value: None,
                sources: vec![(
                    CopyHistorySource::Normal,
                    Merge::from_removes_adds(
                        [foo_val.first().clone()],
                        [
                            left1.path_value(foo).block_on()?.first().clone(),
                            left2.path_value(foo).block_on()?.first().clone(),
                        ],
                    ),
                )],
            }),
        ),
    ];
    assert_eq!(collect_diffs(&left, &right), expected);
    Ok(())
}

#[test]
fn test_copy_diffstream_source_and_dest_conflicts() -> TestResult {
    let test_repo = testutils::TestRepo::init();
    let repo = &test_repo.repo;

    let foo = repo_path("foo.txt");
    let bar = repo_path("bar.txt");
    let histories = write_copy_histories(repo, &[(foo, vec![]), (bar, vec![foo])]);

    // CASE: conflict in both source and target
    let base_tree = create_tree_with_copy_history(repo, &histories, &[(foo, "foo")]);
    let foo_val = base_tree.path_value(foo).block_on()?;

    let left1 = create_tree_with_copy_history(repo, &histories, &[(foo, "Foo V1")]);
    let left2 = create_tree_with_copy_history(repo, &histories, &[(foo, "foo vX")]);
    let left = MergedTree::merge(Merge::from_vec(vec![
        (left1.clone(), "left1".into()),
        (base_tree.clone(), "base_tree".into()),
        (left2.clone(), "left2".into()),
    ]))
    .block_on()
    .expect("Expected successful merge");

    let right1 =
        create_tree_with_copy_history(repo, &histories, &[(bar, "foobar - renamed from foo")]);
    let bar1_val = right1.path_value(bar).block_on()?;
    let right2 =
        create_tree_with_copy_history(repo, &histories, &[(bar, "foobaz - renamed from foo")]);
    let bar2_val = right2.path_value(bar).block_on()?;
    let right = MergedTree::merge(Merge::from_vec(vec![
        (right1.clone(), "right1".into()),
        (base_tree.clone(), "base_tree".into()),
        (right2.clone(), "right2".into()),
    ]))
    .block_on()
    .expect("Expected successful merge");
    let expected = [
        (
            bar.to_owned(),
            Merge::from_removes_adds(
                [CopyHistoryDiffTerm {
                    target_value: None,
                    sources: vec![],
                }],
                [
                    CopyHistoryDiffTerm {
                        target_value: bar1_val.first().clone(),
                        sources: vec![],
                    },
                    CopyHistoryDiffTerm {
                        target_value: bar2_val.first().clone(),
                        sources: vec![],
                    },
                ],
            ),
        ),
        (
            foo.to_owned(),
            Merge::resolved(CopyHistoryDiffTerm {
                target_value: None,
                sources: vec![(
                    CopyHistorySource::Normal,
                    Merge::from_removes_adds(
                        [foo_val.first().clone()],
                        [
                            left1.path_value(foo).block_on()?.first().clone(),
                            left2.path_value(foo).block_on()?.first().clone(),
                        ],
                    ),
                )],
            }),
        ),
    ];
    assert_eq!(collect_diffs(&left, &right), expected);
    Ok(())
}

#[test]
fn test_copy_diffstream_multiple_descendants() -> TestResult {
    let test_repo = testutils::TestRepo::init();
    let repo = &test_repo.repo;

    let foo = repo_path("foo.txt");
    let bar = repo_path("bar.txt");
    let qux = repo_path("qux.txt");
    let gru = repo_path("gru.txt");
    let histories = write_copy_histories(
        repo,
        &[
            (foo, vec![]),
            (bar, vec![foo]),
            (qux, vec![bar]),
            (gru, vec![foo]),
        ],
    );

    // CASE: foo has multiple descendants, do we match against the nearest one?
    let left = create_tree_with_copy_history(repo, &histories, &[(gru, "gru")]);
    let gru_val = left.path_value(gru).block_on()?;

    let right = create_tree_with_copy_history(repo, &histories, &[(bar, "bar"), (qux, "qux")]);
    let bar_val = right.path_value(bar).block_on()?;
    let qux_val = right.path_value(qux).block_on()?;
    assert_eq!(
        collect_diffs(&left, &right),
        [
            expected_rename(gru, &gru_val, bar, &bar_val),
            // TODO: this deletion should disappear eventually; see NOTE[deletion-diff-entry] in
            // copies.rs
            expected_deletion(gru, &gru_val),
            expected_rename(gru, &gru_val, qux, &qux_val),
        ],
    );

    // check reverse diff
    assert_eq!(
        collect_diffs(&right, &left),
        [
            // TODO: this deletion should disappear eventually; see NOTE[deletion-diff-entry] in
            // copies.rs
            expected_deletion(bar, &bar_val),
            expected_rename(bar, &bar_val, gru, &gru_val),
            expected_deletion(qux, &qux_val),
        ],
    );
    Ok(())
}

#[test]
fn test_copy_diffstream_same_path_parent() -> TestResult {
    let test_repo = testutils::TestRepo::init();
    let repo = &test_repo.repo;

    // CASE: foo is recreated with a new copy history, descending from the original
    // foo
    let foo = repo_path("foo.txt");
    let foo_history1 = CopyHistory {
        current_path: foo.to_owned(),
        parents: vec![],
        salt: vec![],
    };
    let foo_copyid1 = repo
        .store()
        .backend()
        .write_copy(&foo_history1)
        .block_on()?;

    let foo_history2 = CopyHistory {
        current_path: foo.to_owned(),
        parents: vec![foo_copyid1.clone()],
        salt: vec![],
    };
    let foo_copyid2 = repo
        .store()
        .backend()
        .write_copy(&foo_history2)
        .block_on()?;

    let left = create_tree_with_copy_id(repo, &[(foo, "Original Foo", &foo_copyid1)]);
    let right = create_tree_with_copy_id(repo, &[(foo, "Foo NG", &foo_copyid2)]);
    let old_foo_val = left.path_value(foo).block_on()?;
    let new_foo_val = right.path_value(foo).block_on()?;

    assert_eq!(
        collect_diffs(&left, &right),
        [
            // TODO: this deletion should disappear eventually; see NOTE[deletion-diff-entry] in
            // copies.rs
            expected_deletion(foo, &old_foo_val),
            expected_normal(foo, &old_foo_val, &new_foo_val),
        ],
    );

    assert_eq!(
        collect_diffs(&right, &left),
        [
            // TODO: this deletion should disappear eventually; see NOTE[deletion-diff-entry] in
            // copies.rs
            expected_deletion(foo, &new_foo_val),
            expected_normal(foo, &new_foo_val, &old_foo_val),
        ],
    );
    Ok(())
}

#[test]
fn test_copy_diffstream_merge_oneway() -> TestResult {
    let test_repo = testutils::TestRepo::init();
    let repo = &test_repo.repo;

    // CASE: create foo & bar, then merge foo into bar
    let foo = repo_path("foo.txt");
    let foo_history = CopyHistory {
        current_path: foo.to_owned(),
        parents: vec![],
        salt: vec![],
    };
    let foo_copyid = repo.store().backend().write_copy(&foo_history).block_on()?;

    let bar = repo_path("bar.txt");
    let bar_history_orig = CopyHistory {
        current_path: bar.to_owned(),
        parents: vec![],
        salt: vec![],
    };
    let bar_copyid_orig = repo
        .store()
        .backend()
        .write_copy(&bar_history_orig)
        .block_on()?;
    let bar_history_merged = CopyHistory {
        current_path: bar.to_owned(),
        parents: vec![foo_copyid.clone(), bar_copyid_orig.clone()],
        salt: vec![],
    };
    let bar_copyid_merged = repo
        .store()
        .backend()
        .write_copy(&bar_history_merged)
        .block_on()?;

    let left = create_tree_with_copy_id(
        repo,
        &[(foo, "foo", &foo_copyid), (bar, "bar", &bar_copyid_orig)],
    );
    let right = create_tree_with_copy_id(
        repo,
        &[
            (foo, "foo", &foo_copyid),
            (bar, "foobar - combined foo and bar", &bar_copyid_merged),
        ],
    );
    let foo_val = left.path_value(foo).block_on()?;
    let old_bar_val = left.path_value(bar).block_on()?;
    let new_bar_val = right.path_value(bar).block_on()?;

    assert_eq!(
        collect_diffs(&left, &right),
        [
            // TODO: this deletion should disappear eventually; see NOTE[deletion-diff-entry] in
            // copies.rs
            expected_deletion(bar, &old_bar_val),
            (
                bar.to_owned(),
                Merge::resolved(CopyHistoryDiffTerm {
                    target_value: new_bar_val.first().clone(),
                    sources: vec![
                        (CopyHistorySource::Copy(foo.to_owned()), foo_val.clone()),
                        (CopyHistorySource::Normal, old_bar_val.clone()),
                    ],
                }),
            ),
        ],
    );

    assert_eq!(
        collect_diffs(&right, &left),
        [
            // TODO: this deletion should disappear eventually; see NOTE[deletion-diff-entry] in
            // copies.rs
            expected_deletion(bar, &new_bar_val),
            expected_normal(bar, &new_bar_val, &old_bar_val),
        ],
    );

    // Now delete foo
    let right_no_foo = create_tree_with_copy_id(
        repo,
        &[(bar, "foobar - combined foo and bar", &bar_copyid_merged)],
    );

    assert_eq!(
        collect_diffs(&left, &right_no_foo),
        [
            // TODO: this deletion should disappear eventually; see NOTE[deletion-diff-entry] in
            // copies.rs
            expected_deletion(bar, &old_bar_val),
            (
                bar.to_owned(),
                Merge::resolved(CopyHistoryDiffTerm {
                    target_value: new_bar_val.first().clone(),
                    sources: vec![
                        (CopyHistorySource::Rename(foo.to_owned()), foo_val.clone()),
                        (CopyHistorySource::Normal, old_bar_val.clone()),
                    ],
                }),
            ),
            // TODO: this deletion should disappear eventually; see NOTE[deletion-diff-entry] in
            // copies.rs
            expected_deletion(foo, &foo_val),
        ],
    );

    assert_eq!(
        collect_diffs(&right_no_foo, &left),
        [
            // TODO: this deletion should disappear eventually; see NOTE[deletion-diff-entry] in
            // copies.rs
            expected_deletion(bar, &new_bar_val),
            expected_normal(bar, &new_bar_val, &old_bar_val),
            expected_copy(bar, &new_bar_val, foo, &foo_val),
        ],
    );
    Ok(())
}

#[test]
fn test_copy_diffstream_merge_twoway() -> TestResult {
    let test_repo = testutils::TestRepo::init();
    let repo = &test_repo.repo;

    // CASE: create foo & bar, then merge foo into bar and bar into foo
    let foo = repo_path("foo.txt");
    let foo_history_orig = CopyHistory {
        current_path: foo.to_owned(),
        parents: vec![],
        salt: vec![],
    };
    let foo_copyid_orig = repo
        .store()
        .backend()
        .write_copy(&foo_history_orig)
        .block_on()?;

    let bar = repo_path("bar.txt");
    let bar_history_orig = CopyHistory {
        current_path: bar.to_owned(),
        parents: vec![],
        salt: vec![],
    };
    let bar_copyid_orig = repo
        .store()
        .backend()
        .write_copy(&bar_history_orig)
        .block_on()?;

    let foo_history_merged = CopyHistory {
        current_path: foo.to_owned(),
        parents: vec![foo_copyid_orig.clone(), bar_copyid_orig.clone()],
        salt: vec![],
    };
    let foo_copyid_merged = repo
        .store()
        .backend()
        .write_copy(&foo_history_merged)
        .block_on()?;
    let bar_history_merged = CopyHistory {
        current_path: bar.to_owned(),
        parents: vec![foo_copyid_orig.clone(), bar_copyid_orig.clone()],
        salt: vec![],
    };
    let bar_copyid_merged = repo
        .store()
        .backend()
        .write_copy(&bar_history_merged)
        .block_on()?;

    let left = create_tree_with_copy_id(
        repo,
        &[
            (foo, "foo", &foo_copyid_orig),
            (bar, "bar", &bar_copyid_orig),
        ],
    );
    let right = create_tree_with_copy_id(
        repo,
        &[
            (foo, "barfoo - combined foo and bar", &foo_copyid_merged),
            (bar, "foobar - combined foo and bar", &bar_copyid_merged),
        ],
    );
    let old_foo_val = left.path_value(foo).block_on()?;
    let old_bar_val = left.path_value(bar).block_on()?;
    let new_foo_val = right.path_value(foo).block_on()?;
    let new_bar_val = right.path_value(bar).block_on()?;

    assert_eq!(
        collect_diffs(&left, &right),
        [
            // TODO: this deletion should disappear eventually; see NOTE[deletion-diff-entry] in
            // copies.rs
            expected_deletion(bar, &old_bar_val),
            (
                bar.to_owned(),
                Merge::resolved(CopyHistoryDiffTerm {
                    target_value: new_bar_val.first().clone(),
                    sources: vec![
                        (CopyHistorySource::Copy(foo.to_owned()), old_foo_val.clone()),
                        (CopyHistorySource::Normal, old_bar_val.clone()),
                    ],
                }),
            ),
            // TODO: this deletion should disappear eventually; see NOTE[deletion-diff-entry] in
            // copies.rs
            expected_deletion(foo, &old_foo_val),
            (
                foo.to_owned(),
                Merge::resolved(CopyHistoryDiffTerm {
                    target_value: new_foo_val.first().clone(),
                    sources: vec![
                        (CopyHistorySource::Normal, old_foo_val.clone()),
                        (CopyHistorySource::Copy(bar.to_owned()), old_bar_val.clone()),
                    ],
                }),
            ),
        ],
    );

    // NOTE: the copy-detection in this test case is somewhat arbitrary.
    //
    // `Backend::get_related_copies()` does not fully specify an ordering
    // for the list of related CopyHistories. If files X and Y are both copies
    // of A, then [X, Y, A] and [Y, X, A] are both valid orderings. We specify that
    // the backend should always return the same ordering, so the result is
    // deterministic, but the specific ordering chosen depends on the ordering of
    // the `CopyId`s involved.
    //
    // The current related-copy-matching in `CopyHistoryDiffStream` is dependent
    // on the ordering produced by the backend. So, for the case below, we
    // could produce a diff stream with any of the following mappings:
    //   new foo -> foo
    //   new foo -> bar
    //   new bar -> foo
    //   new bar -> bar
    //
    // For this particular test case and the related-copies ordering provided by
    // the test backend, we end up with a copy from foo to bar, and a "normal" diff
    // for foo.

    assert_eq!(
        collect_diffs(&right, &left),
        [
            expected_deletion(bar, &new_bar_val),
            expected_copy(foo, &new_foo_val, bar, &old_bar_val),
            expected_deletion(foo, &new_foo_val),
            expected_normal(foo, &new_foo_val, &old_foo_val),
        ],
    );
    Ok(())
}

#[test]
fn test_copy_diffstream_rename_overwrite() -> TestResult {
    let test_repo = testutils::TestRepo::init();
    let repo = &test_repo.repo;

    let foo = repo_path("foo.txt");
    let foo_history_orig = CopyHistory {
        current_path: foo.to_owned(),
        parents: vec![],
        salt: vec![],
    };
    let foo_copyid_orig = repo
        .store()
        .backend()
        .write_copy(&foo_history_orig)
        .block_on()?;

    let bar = repo_path("bar.txt");
    let bar_history_orig = CopyHistory {
        current_path: bar.to_owned(),
        parents: vec![],
        salt: vec![],
    };
    let bar_copyid_orig = repo
        .store()
        .backend()
        .write_copy(&bar_history_orig)
        .block_on()?;
    let bar_history_copied = CopyHistory {
        current_path: bar.to_owned(),
        parents: vec![foo_copyid_orig.clone()],
        salt: vec![],
    };
    let bar_copyid_copied = repo
        .store()
        .backend()
        .write_copy(&bar_history_copied)
        .block_on()?;

    let left = create_tree_with_copy_id(
        repo,
        &[
            (foo, "foo", &foo_copyid_orig),
            (bar, "bar", &bar_copyid_orig),
        ],
    );
    let right = create_tree_with_copy_id(repo, &[(bar, "renamed from foo", &bar_copyid_copied)]);
    let foo_val = left.path_value(foo).block_on()?;
    let old_bar_val = left.path_value(bar).block_on()?;
    let new_bar_val = right.path_value(bar).block_on()?;

    assert_eq!(
        collect_diffs(&left, &right),
        [
            expected_deletion(bar, &old_bar_val),
            expected_rename(foo, &foo_val, bar, &new_bar_val),
            // TODO: this deletion should disappear eventually; see NOTE[deletion-diff-entry] in
            // copies.rs
            expected_deletion(foo, &foo_val),
        ],
    );

    assert_eq!(
        collect_diffs(&right, &left),
        [
            // TODO: these deletion/creation entries should eventually be replaced with a single
            // "normal" entry; see NOTE[deletion-diff-entry] in copies.rs
            expected_deletion(bar, &new_bar_val),
            expected_creation(bar, &old_bar_val),
            expected_rename(bar, &new_bar_val, foo, &foo_val),
        ],
    );

    // Copy bar back to foo
    let foo_history_copied = CopyHistory {
        current_path: foo.to_owned(),
        parents: vec![bar_copyid_copied.clone()],
        salt: vec![],
    };
    let foo_copyid_copied = repo
        .store()
        .backend()
        .write_copy(&foo_history_copied)
        .block_on()?;
    let right2 = create_tree_with_copy_id(
        repo,
        &[(
            foo,
            "renamed from foo to bar and back to foo again",
            &foo_copyid_copied,
        )],
    );
    let final_foo_val = right2.path_value(foo).block_on()?;

    assert_eq!(
        collect_diffs(&left, &right2),
        [
            expected_deletion(bar, &old_bar_val),
            // TODO: this deletion should disappear eventually; see NOTE[deletion-diff-entry] in
            // copies.rs
            expected_deletion(foo, &foo_val),
            expected_normal(foo, &foo_val, &final_foo_val),
        ],
    );

    assert_eq!(
        collect_diffs(&right2, &left),
        [
            expected_creation(bar, &old_bar_val),
            // TODO: these deletion/creation entries should eventually be replaced with a single
            // "normal" entry; see NOTE[deletion-diff-entry] in copies.rs
            expected_deletion(foo, &final_foo_val),
            expected_normal(foo, &final_foo_val, &foo_val),
        ],
    );
    Ok(())
}

#[test]
fn test_copy_diffstream_double_rename() -> TestResult {
    let test_repo = testutils::TestRepo::init();
    let repo = &test_repo.repo;

    let foo = repo_path("foo.txt");
    let foo_history_orig = CopyHistory {
        current_path: foo.to_owned(),
        parents: vec![],
        salt: vec![],
    };
    let foo_copyid_orig = repo
        .store()
        .backend()
        .write_copy(&foo_history_orig)
        .block_on()?;

    let bar = repo_path("bar.txt");
    let bar_history_orig = CopyHistory {
        current_path: bar.to_owned(),
        parents: vec![],
        salt: vec![],
    };
    let bar_copyid_orig = repo
        .store()
        .backend()
        .write_copy(&bar_history_orig)
        .block_on()?;

    let foo_history_copied = CopyHistory {
        current_path: foo.to_owned(),
        parents: vec![bar_copyid_orig.clone()],
        salt: vec![],
    };
    let foo_copyid_copied = repo
        .store()
        .backend()
        .write_copy(&foo_history_copied)
        .block_on()?;
    let bar_history_copied = CopyHistory {
        current_path: bar.to_owned(),
        parents: vec![foo_copyid_orig.clone()],
        salt: vec![],
    };
    let bar_copyid_copied = repo
        .store()
        .backend()
        .write_copy(&bar_history_copied)
        .block_on()?;

    let left = create_tree_with_copy_id(
        repo,
        &[
            (foo, "foo", &foo_copyid_orig),
            (bar, "bar", &bar_copyid_orig),
        ],
    );
    let right = create_tree_with_copy_id(
        repo,
        &[
            (foo, "originally bar", &foo_copyid_copied),
            (bar, "originally foo", &bar_copyid_copied),
        ],
    );
    let old_foo_val = left.path_value(foo).block_on()?;
    let old_bar_val = left.path_value(bar).block_on()?;
    let new_foo_val = right.path_value(foo).block_on()?;
    let new_bar_val = right.path_value(bar).block_on()?;

    assert_eq!(
        collect_diffs(&left, &right),
        [
            // TODO: this deletion should disappear eventually; see NOTE[deletion-diff-entry] in
            // copies.rs
            expected_deletion(bar, &old_bar_val),
            expected_rename(foo, &old_foo_val, bar, &new_bar_val),
            // TODO: this deletion should disappear eventually; see NOTE[deletion-diff-entry] in
            // copies.rs
            expected_deletion(foo, &old_foo_val),
            expected_rename(bar, &old_bar_val, foo, &new_foo_val),
        ],
    );

    assert_eq!(
        collect_diffs(&right, &left),
        [
            // TODO: this deletion should disappear eventually; see NOTE[deletion-diff-entry] in
            // copies.rs
            expected_deletion(bar, &new_bar_val),
            expected_rename(foo, &new_foo_val, bar, &old_bar_val),
            // TODO: this deletion should disappear eventually; see NOTE[deletion-diff-entry] in
            // copies.rs
            expected_deletion(foo, &new_foo_val),
            expected_rename(bar, &new_bar_val, foo, &old_foo_val),
        ],
    );
    Ok(())
}
