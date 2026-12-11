// Copyright 2022 The Jujutsu Authors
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

use std::fs;

use futures::StreamExt as _;
use itertools::Itertools as _;
use jj_core::fileset_backend::FilePattern;
use jj_core::fileset_backend::FilesetExpression;
use jj_core::matchers::EverythingMatcher;
use jj_core::matchers::PathGlobPattern;
use jj_core::repo_path::RepoPath;
use jj_core::repo_path::RepoPathBuf;
use jj_lib::repo::Repo as _;
use jj_lib::workspace::Workspace;
use jj_local_working_copy::local_working_copy::LocalWorkingCopy;
use jj_working_copy::working_copy::CheckoutStats;
use jj_working_copy::working_copy::WorkingCopy as _;
use pollster::FutureExt as _;
use testutils::TestResult;
use testutils::TestWorkspace;
use testutils::commit_with_tree;
use testutils::create_tree;
use testutils::create_tree_with;
use testutils::repo_path;

fn prefix_paths(paths: &[&RepoPath]) -> FilesetExpression {
    FilesetExpression::union_all(
        paths
            .iter()
            .map(|&path| FilesetExpression::prefix_path(path.to_owned()))
            .collect(),
    )
}

#[test]
fn test_sparse_checkout() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let working_copy_path = test_workspace.workspace.workspace_root().to_owned();

    let root_file1_path = repo_path("file1");
    let root_file2_path = repo_path("file2");
    let dir1_path = repo_path("dir1");
    let dir1_file1_path = repo_path("dir1/file1");
    let dir1_file2_path = repo_path("dir1/file2");
    let dir1_subdir1_path = repo_path("dir1/subdir1");
    let dir1_subdir1_file1_path = repo_path("dir1/subdir1/file1");
    let dir2_path = repo_path("dir2");
    let dir2_file1_path = repo_path("dir2/file1");

    let tree = create_tree(
        repo,
        &[
            (root_file1_path, "contents"),
            (root_file2_path, "contents"),
            (dir1_file1_path, "contents"),
            (dir1_file2_path, "contents"),
            (dir1_subdir1_file1_path, "contents"),
            (dir2_file1_path, "contents"),
        ],
    );
    let commit = commit_with_tree(repo.store(), tree);

    test_workspace
        .workspace
        .check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;
    let ws = &mut test_workspace.workspace;

    // Set sparse patterns to only dir1/
    let mut locked_ws = ws.start_working_copy_mutation().block_on()?;
    let sparse_patterns = prefix_paths(&[dir1_path]);
    let stats = locked_ws
        .locked_wc()
        .set_sparse_patterns(sparse_patterns.clone())
        .block_on()?;
    assert_eq!(
        stats,
        CheckoutStats {
            updated_files: 0,
            added_files: 0,
            removed_files: 3,
            skipped_files: 0,
        }
    );
    assert_eq!(locked_ws.locked_wc().sparse_patterns()?, &sparse_patterns);
    assert!(
        !root_file1_path
            .to_fs_path_unchecked(&working_copy_path)
            .exists()
    );
    assert!(
        !root_file2_path
            .to_fs_path_unchecked(&working_copy_path)
            .exists()
    );
    assert!(
        dir1_file1_path
            .to_fs_path_unchecked(&working_copy_path)
            .exists()
    );
    assert!(
        dir1_file2_path
            .to_fs_path_unchecked(&working_copy_path)
            .exists()
    );
    assert!(
        dir1_subdir1_file1_path
            .to_fs_path_unchecked(&working_copy_path)
            .exists()
    );
    assert!(
        !dir2_file1_path
            .to_fs_path_unchecked(&working_copy_path)
            .exists()
    );

    // Write the new state to disk
    locked_ws.finish(repo.op_id().clone()).block_on()?;
    let wc: &LocalWorkingCopy = ws.working_copy().downcast_ref().unwrap();
    assert_eq!(
        wc.file_states()?.paths().collect_vec(),
        vec![dir1_file1_path, dir1_file2_path, dir1_subdir1_file1_path]
    );
    assert_eq!(wc.sparse_patterns()?, &sparse_patterns);

    // Reload the state to check that it was persisted
    let wc = LocalWorkingCopy::load(
        repo.store().clone(),
        ws.workspace_root().to_path_buf(),
        wc.state_path().to_path_buf(),
        repo.settings(),
    )?;
    assert_eq!(
        wc.file_states()?.paths().collect_vec(),
        vec![dir1_file1_path, dir1_file2_path, dir1_subdir1_file1_path]
    );
    assert_eq!(wc.sparse_patterns()?, &sparse_patterns);

    // Set sparse patterns to file2, dir1/subdir1/ and dir2/
    let mut locked_wc = wc.start_mutation().block_on()?;
    let sparse_patterns = prefix_paths(&[root_file1_path, dir1_subdir1_path, dir2_path]);
    let stats = locked_wc
        .set_sparse_patterns(sparse_patterns.clone())
        .block_on()?;
    assert_eq!(
        stats,
        CheckoutStats {
            updated_files: 0,
            added_files: 2,
            removed_files: 2,
            skipped_files: 0,
        }
    );
    assert_eq!(locked_wc.sparse_patterns()?, &sparse_patterns);
    assert!(
        root_file1_path
            .to_fs_path_unchecked(&working_copy_path)
            .exists()
    );
    assert!(
        !root_file2_path
            .to_fs_path_unchecked(&working_copy_path)
            .exists()
    );
    assert!(
        !dir1_file1_path
            .to_fs_path_unchecked(&working_copy_path)
            .exists()
    );
    assert!(
        !dir1_file2_path
            .to_fs_path_unchecked(&working_copy_path)
            .exists()
    );
    assert!(
        dir1_subdir1_file1_path
            .to_fs_path_unchecked(&working_copy_path)
            .exists()
    );
    assert!(
        dir2_file1_path
            .to_fs_path_unchecked(&working_copy_path)
            .exists()
    );
    let wc = locked_wc.finish(repo.op_id().clone()).block_on()?;
    let wc: &LocalWorkingCopy = wc.downcast_ref().unwrap();
    assert_eq!(
        wc.file_states()?.paths().collect_vec(),
        vec![dir1_subdir1_file1_path, dir2_file1_path, root_file1_path]
    );
    Ok(())
}

#[test]
fn test_sparse_checkout_with_exclusion_and_glob() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let working_copy_path = test_workspace.workspace.workspace_root().to_owned();

    let root_file_path = repo_path("file.rs");
    let dir1_file_rs_path = repo_path("dir1/file.rs");
    let dir1_file_md_path = repo_path("dir1/file.md");
    let dir1_subdir1_file_rs_path = repo_path("dir1/subdir1/file.rs");
    let dir2_file_path = repo_path("dir2/file.rs");

    let tree = create_tree(
        repo,
        &[
            (root_file_path, "contents"),
            (dir1_file_rs_path, "contents"),
            (dir1_file_md_path, "contents"),
            (dir1_subdir1_file_rs_path, "contents"),
            (dir2_file_path, "contents"),
        ],
    );
    let commit = commit_with_tree(repo.store(), tree);

    test_workspace
        .workspace
        .check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;
    let ws = &mut test_workspace.workspace;

    // `(dir1 ~ dir1/subdir1) & glob:"**/*.rs"`
    let sparse_patterns = prefix_paths(&[repo_path("dir1")])
        .difference(prefix_paths(&[repo_path("dir1/subdir1")]))
        .intersection(FilesetExpression::pattern(FilePattern::FileGlob {
            dir: RepoPathBuf::root(),
            pattern: Box::new(PathGlobPattern::parse("**/*.rs")?),
        }));
    let mut locked_ws = ws.start_working_copy_mutation().block_on()?;
    let stats = locked_ws
        .locked_wc()
        .set_sparse_patterns(sparse_patterns.clone())
        .block_on()?;
    assert_eq!(
        stats,
        CheckoutStats {
            updated_files: 0,
            added_files: 0,
            removed_files: 4,
            skipped_files: 0,
        }
    );
    locked_ws.finish(repo.op_id().clone()).block_on()?;
    for (path, exists) in [
        (root_file_path, false),
        (dir1_file_rs_path, true),
        (dir1_file_md_path, false),
        (dir1_subdir1_file_rs_path, false),
        (dir2_file_path, false),
    ] {
        assert_eq!(
            path.to_fs_path_unchecked(&working_copy_path).exists(),
            exists,
            "{path:?}"
        );
    }

    // Reload the state to check that it was persisted
    let wc: &LocalWorkingCopy = ws.working_copy().downcast_ref().unwrap();
    let wc = LocalWorkingCopy::load(
        repo.store().clone(),
        ws.workspace_root().to_path_buf(),
        wc.state_path().to_path_buf(),
        repo.settings(),
    )?;
    assert_eq!(
        wc.file_states()?.paths().collect_vec(),
        vec![dir1_file_rs_path]
    );
    assert_eq!(wc.sparse_patterns()?, &sparse_patterns);
    Ok(())
}

#[test]
fn test_sparse_patterns_working_copy_type() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = test_workspace.repo.clone();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let type_path = workspace_root.join(".jj").join("working_copy").join("type");
    let set_sparse_patterns = |ws: &mut Workspace, patterns: FilesetExpression| -> TestResult {
        let mut locked_ws = ws.start_working_copy_mutation().block_on()?;
        locked_ws
            .locked_wc()
            .set_sparse_patterns(patterns)
            .block_on()?;
        locked_ws.finish(repo.op_id().clone()).block_on()?;
        Ok(())
    };
    assert_eq!(fs::read_to_string(&type_path)?, LocalWorkingCopy::NAME);

    // Older versions of jj can't read patterns that aren't path prefixes
    let sparse_patterns = FilesetExpression::file_path(repo_path("file").to_owned());
    set_sparse_patterns(&mut test_workspace.workspace, sparse_patterns.clone())?;
    assert_eq!(
        fs::read_to_string(&type_path)?,
        LocalWorkingCopy::FILESET_NAME
    );
    let mut ws = test_workspace
        .env
        .load_workspace(repo.settings(), &workspace_root)?;
    assert_eq!(ws.working_copy().sparse_patterns()?, &sparse_patterns);

    set_sparse_patterns(&mut ws, prefix_paths(&[repo_path("dir")]))?;
    assert_eq!(fs::read_to_string(&type_path)?, LocalWorkingCopy::NAME);

    // The type of a working copy that wraps this one is left alone
    fs::write(&type_path, "wrapper")?;
    set_sparse_patterns(&mut ws, sparse_patterns)?;
    assert_eq!(fs::read_to_string(&type_path)?, "wrapper");
    Ok(())
}

/// Test that sparse patterns are respected on commit
#[test]
fn test_sparse_commit() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let op_id = repo.op_id().clone();
    let working_copy_path = test_workspace.workspace.workspace_root().to_owned();

    let root_file1_path = repo_path("file1");
    let dir1_path = repo_path("dir1");
    let dir1_file1_path = repo_path("dir1/file1");
    let dir2_path = repo_path("dir2");
    let dir2_file1_path = repo_path("dir2/file1");

    let tree = create_tree(
        repo,
        &[
            (root_file1_path, "contents"),
            (dir1_file1_path, "contents"),
            (dir2_file1_path, "contents"),
        ],
    );

    let commit = commit_with_tree(repo.store(), tree.clone());
    test_workspace
        .workspace
        .check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;

    // Set sparse patterns to only dir1/
    let mut locked_ws = test_workspace
        .workspace
        .start_working_copy_mutation()
        .block_on()?;
    let sparse_patterns = prefix_paths(&[dir1_path]);
    locked_ws
        .locked_wc()
        .set_sparse_patterns(sparse_patterns)
        .block_on()?;
    locked_ws.finish(repo.op_id().clone()).block_on()?;

    // Write modified version of all files, including files that are not in the
    // sparse patterns.
    std::fs::write(
        root_file1_path.to_fs_path_unchecked(&working_copy_path),
        "modified",
    )?;
    std::fs::write(
        dir1_file1_path.to_fs_path_unchecked(&working_copy_path),
        "modified",
    )?;
    std::fs::create_dir(dir2_path.to_fs_path_unchecked(&working_copy_path))?;
    std::fs::write(
        dir2_file1_path.to_fs_path_unchecked(&working_copy_path),
        "modified",
    )?;

    // Create a tree from the working copy. Only dir1/file1 should be updated in the
    // tree.
    let modified_tree = test_workspace.snapshot()?;
    let diff: Vec<_> = tree
        .diff(&modified_tree, &EverythingMatcher)
        .collect()
        .block_on();
    assert_eq!(diff.len(), 1);
    assert_eq!(diff[0].path.as_ref(), dir1_file1_path);

    // Set sparse patterns to also include dir2/
    let mut locked_ws = test_workspace
        .workspace
        .start_working_copy_mutation()
        .block_on()?;
    let sparse_patterns = prefix_paths(&[dir1_path, dir2_path]);
    locked_ws
        .locked_wc()
        .set_sparse_patterns(sparse_patterns)
        .block_on()?;
    locked_ws.finish(op_id).block_on()?;

    // Create a tree from the working copy. Only dir1/file1 and dir2/file1 should be
    // updated in the tree.
    let modified_tree = test_workspace.snapshot()?;
    let diff: Vec<_> = tree
        .diff(&modified_tree, &EverythingMatcher)
        .collect()
        .block_on();
    assert_eq!(diff.len(), 2);
    assert_eq!(diff[0].path.as_ref(), dir1_file1_path);
    assert_eq!(diff[1].path.as_ref(), dir2_file1_path);
    Ok(())
}

#[test]
fn test_sparse_commit_gitignore() -> TestResult {
    // Test that (untracked) .gitignore files in parent directories are respected
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let working_copy_path = test_workspace.workspace.workspace_root().to_owned();

    let dir1_path = repo_path("dir1");
    let dir1_file1_path = repo_path("dir1/file1");
    let dir1_file2_path = repo_path("dir1/file2");

    // Set sparse patterns to only dir1/
    let mut locked_ws = test_workspace
        .workspace
        .start_working_copy_mutation()
        .block_on()?;
    let sparse_patterns = prefix_paths(&[dir1_path]);
    locked_ws
        .locked_wc()
        .set_sparse_patterns(sparse_patterns)
        .block_on()?;
    locked_ws.finish(repo.op_id().clone()).block_on()?;

    // Write dir1/file1 and dir1/file2 and a .gitignore saying to ignore dir1/file1
    std::fs::write(working_copy_path.join(".gitignore"), "dir1/file1")?;
    std::fs::create_dir(dir1_path.to_fs_path_unchecked(&working_copy_path))?;
    std::fs::write(
        dir1_file1_path.to_fs_path_unchecked(&working_copy_path),
        "contents",
    )?;
    std::fs::write(
        dir1_file2_path.to_fs_path_unchecked(&working_copy_path),
        "contents",
    )?;

    // Create a tree from the working copy. Only dir1/file2 should be updated in the
    // tree because dir1/file1 is ignored.
    let modified_tree = test_workspace.snapshot()?;
    let entries = modified_tree.entries().collect::<Vec<_>>().block_on();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0.as_ref(), dir1_file2_path);
    Ok(())
}

/// Test that tracked .gitignore files are respected even if they aren't
/// materialized in the working copy because of the sparse patterns.
/// https://github.com/jj-vcs/jj/issues/2289
#[test]
fn test_sparse_commit_gitignore_sparsed_away() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let working_copy_path = test_workspace.workspace.workspace_root().to_owned();

    let root_gitignore_path = repo_path(".gitignore");
    let dir1_gitignore_path = repo_path("dir1/.gitignore");
    let dir1_subdir1_path = repo_path("dir1/subdir1");
    let dir1_subdir1_file1_path = repo_path("dir1/subdir1/file1");
    let dir1_subdir1_file2_path = repo_path("dir1/subdir1/file2");
    let dir1_subdir1_file3_path = repo_path("dir1/subdir1/file3");

    let tree = create_tree(
        repo,
        &[
            (root_gitignore_path, "file1\n"),
            (dir1_gitignore_path, "file2\n"),
        ],
    );
    let commit = commit_with_tree(repo.store(), tree);
    test_workspace
        .workspace
        .check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;

    // Set sparse patterns to only dir1/subdir1/, so that both .gitignore files
    // are removed from disk.
    let mut locked_ws = test_workspace
        .workspace
        .start_working_copy_mutation()
        .block_on()?;
    let sparse_patterns = prefix_paths(&[dir1_subdir1_path]);
    locked_ws
        .locked_wc()
        .set_sparse_patterns(sparse_patterns)
        .block_on()?;
    locked_ws.finish(repo.op_id().clone()).block_on()?;
    assert!(
        !root_gitignore_path
            .to_fs_path_unchecked(&working_copy_path)
            .exists()
    );
    assert!(
        !dir1_gitignore_path
            .to_fs_path_unchecked(&working_copy_path)
            .exists()
    );

    std::fs::create_dir_all(dir1_subdir1_path.to_fs_path_unchecked(&working_copy_path))?;
    for path in [
        dir1_subdir1_file1_path,
        dir1_subdir1_file2_path,
        dir1_subdir1_file3_path,
    ] {
        std::fs::write(path.to_fs_path_unchecked(&working_copy_path), "contents")?;
    }

    // file1 is ignored by the root .gitignore and file2 by dir1/.gitignore, so
    // only file3 should be tracked (in addition to the sparsed-away files.)
    let modified_tree = test_workspace.snapshot()?;
    let entries = modified_tree
        .entries()
        .map(|(path, _)| path)
        .collect::<Vec<_>>()
        .block_on();
    assert_eq!(
        entries.iter().map(AsRef::as_ref).collect_vec(),
        vec![
            root_gitignore_path,
            dir1_gitignore_path,
            dir1_subdir1_file3_path,
        ]
    );
    Ok(())
}

/// A symlinked `.gitignore` read from the tree must not contribute any
/// patterns. Git doesn't follow such symlinks either, so that the rules
/// don't depend on whether the file is read from the filesystem or from a
/// tree. See the "NOTES" section of gitignore(5).
#[test]
fn test_sparse_commit_gitignore_symlink_not_followed() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let working_copy_path = test_workspace.workspace.workspace_root().to_owned();

    let dir1_gitignore_path = repo_path("dir1/.gitignore");
    let dir1_file1_path = repo_path("dir1/file1");
    let dir1_subdir1_path = repo_path("dir1/subdir1");
    let dir1_subdir1_file1_path = repo_path("dir1/subdir1/file1");

    // `dir1/.gitignore` is a symlink pointing at `file1`. Both the symlink
    // target itself and the contents of `dir1/file1` would ignore
    // `dir1/subdir1/file1` if either were incorrectly used as patterns.
    let tree = create_tree_with(repo, |builder| {
        builder.file(dir1_file1_path, "file1\n");
        builder.symlink(dir1_gitignore_path, "file1");
    });
    let commit = commit_with_tree(repo.store(), tree);
    test_workspace
        .workspace
        .check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;

    // Set sparse patterns to only dir1/subdir1/, so that the symlinked
    // .gitignore has to be read from the tree.
    let mut locked_ws = test_workspace
        .workspace
        .start_working_copy_mutation()
        .block_on()?;
    let sparse_patterns = prefix_paths(&[dir1_subdir1_path]);
    locked_ws
        .locked_wc()
        .set_sparse_patterns(sparse_patterns)
        .block_on()?;
    locked_ws.finish(repo.op_id().clone()).block_on()?;
    assert!(
        !dir1_gitignore_path
            .to_fs_path_unchecked(&working_copy_path)
            .exists()
    );

    std::fs::create_dir_all(dir1_subdir1_path.to_fs_path_unchecked(&working_copy_path))?;
    std::fs::write(
        dir1_subdir1_file1_path.to_fs_path_unchecked(&working_copy_path),
        "contents",
    )?;

    // The symlink contributes no patterns, so the new file is tracked.
    let modified_tree = test_workspace.snapshot()?;
    let entries = modified_tree
        .entries()
        .map(|(path, _)| path)
        .collect::<Vec<_>>()
        .block_on();
    assert_eq!(
        entries.iter().map(|path| path.as_ref()).collect_vec(),
        vec![
            dir1_gitignore_path,
            dir1_file1_path,
            dir1_subdir1_file1_path,
        ]
    );
    Ok(())
}
