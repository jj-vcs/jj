// Copyright 2026 The Jujutsu Authors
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

//! Tests for the `conflicted()` and `resolved()` filesets.

use std::sync::Arc;

use futures::StreamExt as _;
use jj_core::fileset_backend::FilesetExpression;
use jj_core::merge::Merge;
use jj_core::merged_tree::MergedTree;
use jj_lib::repo::ReadonlyRepo;
use pollster::FutureExt as _;
use pretty_assertions::assert_eq;
use testutils::TestRepo;
use testutils::TestResult;
use testutils::create_tree;
use testutils::repo_path;

fn merge_trees(base: MergedTree, side1: MergedTree, side2: MergedTree) -> TestResult<MergedTree> {
    Ok(MergedTree::merge(Merge::from_vec(vec![
        (side1, "side 1".into()),
        (base, "base".into()),
        (side2, "side 2".into()),
    ]))
    .block_on()?)
}

/// Mock trees with multiple conflicts, shaped as such:
///
/// ```text
/// partial  fix
///       \  /
///     conflict
///       /  \
///      a    b
///       \  /
///       base
/// ```
///
/// - `base` has f1, f2, f3 all containing "base\n"
/// - `a` has f1, f2, f3 all containing "a\n"
/// - `b` has f1, f2, f3 all containing "b\n"
/// - `conflict` merges `a` and `b`
/// - `fix` resolves f1, deletes f2 (resolving it), adds new.txt, and leaves f3
///   conflicted.
/// - `partial` edits side `b` of f3, leaving it conflicted.
struct ConflictTrees {
    base: MergedTree,
    a: MergedTree,
    b: MergedTree,
    conflict: MergedTree,
    fix: MergedTree,
    partial: MergedTree,
}

impl ConflictTrees {
    fn new(repo: &Arc<ReadonlyRepo>) -> TestResult<Self> {
        let f1 = repo_path("f1");
        let f2 = repo_path("f2");
        let f3 = repo_path("f3");
        let new_txt = repo_path("new.txt");

        let base = create_tree(repo, &[(f1, "base\n"), (f2, "base\n"), (f3, "base\n")]);
        let a = create_tree(repo, &[(f1, "a\n"), (f2, "a\n"), (f3, "a\n")]);
        let b = create_tree(repo, &[(f1, "b\n"), (f2, "b\n"), (f3, "b\n")]);
        let conflict = merge_trees(base.clone(), a.clone(), b.clone())?;

        let fix = {
            // Each side of `fix` resolves f1, deletes f2, adds new.txt, and keeps that side's f3.
            let fix_side = |f3_content| {
                create_tree(
                    repo,
                    &[(f1, "resolved\n"), (f3, f3_content), (new_txt, "new\n")],
                )
            };

            merge_trees(fix_side("base\n"), fix_side("a\n"), fix_side("b\n"))?
        };

        let partial = {
            // `partial` edits side b of f3
            let b_partial = create_tree(repo, &[(f1, "b\n"), (f2, "b\n"), (f3, "b edited\n")]);

            merge_trees(base.clone(), a.clone(), b_partial)?
        };

        Ok(Self {
            base,
            a,
            b,
            conflict,
            fix,
            partial,
        })
    }
}

fn entries_matching_with_base(
    tree: &MergedTree,
    base: &MergedTree,
    expr: &FilesetExpression,
) -> Vec<String> {
    let matcher = expr.to_matcher();
    tree.entries_matching_with_base(base, matcher.as_ref())
        .map(|(path, _value)| path.as_internal_file_string().to_owned())
        .collect()
        .block_on()
}

/// Formats the diff like `jj diff --summary`, e.g. `["M f1", "D f2"]`.
fn diff_summary(from: &MergedTree, to: &MergedTree, expr: &FilesetExpression) -> Vec<String> {
    let matcher = expr.to_matcher();
    from.diff(to, matcher.as_ref())
        .map(|entry| {
            let diff = entry.values.unwrap();
            let status = if diff.before.is_absent() {
                'A'
            } else if diff.after.is_absent() {
                'D'
            } else {
                'M'
            };
            format!("{status} {}", entry.path.as_internal_file_string())
        })
        .collect()
        .block_on()
}

fn conflicts_matching(tree: &MergedTree, expr: &FilesetExpression) -> Vec<String> {
    let matcher = expr.to_matcher();
    tree.conflicts_matching(matcher.as_ref())
        .map(|(path, _value)| path.as_internal_file_string().to_owned())
        .collect()
        .block_on()
}

fn conflicted() -> FilesetExpression {
    FilesetExpression::conflicted()
}

fn resolved() -> FilesetExpression {
    FilesetExpression::resolved()
}

fn not_conflicted() -> FilesetExpression {
    FilesetExpression::all().difference(FilesetExpression::conflicted())
}

#[test]
fn test_file_list_conflicted() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;
    let t = ConflictTrees::new(repo)?;

    // explicitly build the "base", which is the same as `conflict`
    let parent_tree = merge_trees(t.base.clone(), t.a.clone(), t.b.clone())?;
    assert_eq!(
        entries_matching_with_base(&t.conflict, &parent_tree, &conflicted()),
        ["f1", "f2", "f3"]
    );

    assert_eq!(
        entries_matching_with_base(&t.fix, &t.conflict, &conflicted()),
        ["f3"]
    );

    let empty = create_tree(repo, &[]);
    assert_eq!(
        entries_matching_with_base(&t.base, &empty, &conflicted()),
        [] as [&str; 0]
    );
    Ok(())
}

#[test]
fn test_file_list_not_conflicted() -> TestResult {
    let test_repo = TestRepo::init();
    let t = ConflictTrees::new(&test_repo.repo)?;

    assert_eq!(
        entries_matching_with_base(&t.fix, &t.conflict, &not_conflicted()),
        ["f1", "new.txt"]
    );
    Ok(())
}

#[test]
fn test_file_list_resolved() -> TestResult {
    let test_repo = TestRepo::init();
    let t = ConflictTrees::new(&test_repo.repo)?;

    assert_eq!(
        entries_matching_with_base(&t.fix, &t.conflict, &resolved()),
        ["f1"]
    );
    Ok(())
}

#[test]
fn test_diff_resolved() -> TestResult {
    let test_repo = TestRepo::init();
    let t = ConflictTrees::new(&test_repo.repo)?;

    assert_eq!(
        diff_summary(&t.conflict, &t.fix, &resolved()),
        ["M f1", "D f2"]
    );
    Ok(())
}

#[test]
fn test_diff_conflicted_unchanged() -> TestResult {
    let test_repo = TestRepo::init();
    let t = ConflictTrees::new(&test_repo.repo)?;

    // f3 is still conflicted in `fix`, but `fix` doesn't touch it
    assert_eq!(
        diff_summary(&t.conflict, &t.fix, &conflicted()),
        [] as [&str; 0]
    );
    Ok(())
}

#[test]
fn test_diff_conflicted_changed() -> TestResult {
    let test_repo = TestRepo::init();
    let t = ConflictTrees::new(&test_repo.repo)?;

    // f3 was modified, but still conflicted in `partial`
    assert_eq!(
        entries_matching_with_base(&t.partial, &t.conflict, &conflicted()),
        ["f1", "f2", "f3"]
    );

    assert_eq!(
        diff_summary(&t.conflict, &t.partial, &conflicted()),
        ["M f3"]
    );
    assert_eq!(
        diff_summary(&t.conflict, &t.partial, &resolved()),
        [] as [&str; 0]
    );
    Ok(())
}

#[test]
fn test_diff_reversed_direction() -> TestResult {
    let test_repo = TestRepo::init();
    let t = ConflictTrees::new(&test_repo.repo)?;

    assert_eq!(
        diff_summary(&t.fix, &t.conflict, &conflicted()),
        ["M f1", "A f2"]
    );
    assert_eq!(
        diff_summary(&t.fix, &t.conflict, &resolved()),
        [] as [&str; 0]
    );
    Ok(())
}

#[test]
fn test_diff_conflicted_merge() -> TestResult {
    let test_repo = TestRepo::init();
    let t = ConflictTrees::new(&test_repo.repo)?;

    // explicitly build the "base", which is the same as `conflict`
    let parent_tree = merge_trees(t.base.clone(), t.a.clone(), t.b.clone())?;
    assert_eq!(
        diff_summary(&parent_tree, &t.conflict, &conflicted()),
        [] as [&str; 0]
    );
    assert_eq!(
        diff_summary(&parent_tree, &t.conflict, &resolved()),
        [] as [&str; 0]
    );
    Ok(())
}

#[test]
fn test_conflicts_matching_conflict_state() -> TestResult {
    let test_repo = TestRepo::init();
    let t = ConflictTrees::new(&test_repo.repo)?;

    assert_eq!(conflicts_matching(&t.fix, &conflicted()), ["f3"]);

    assert_eq!(conflicts_matching(&t.fix, &resolved()), [] as [&str; 0]);

    assert_eq!(
        conflicts_matching(&t.partial, &conflicted()),
        ["f1", "f2", "f3"]
    );

    assert_eq!(conflicts_matching(&t.partial, &resolved()), [] as [&str; 0]);
    Ok(())
}
