// Copyright 2020 The Jujutsu Authors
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

use std::assert_matches;
use std::convert::Infallible;
use std::fs::File;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;

use bstr::BString;
use futures::AsyncReadExt as _;
use futures::StreamExt as _;
use gix::odb::pack::FindExt as _;
use indoc::indoc;
use itertools::Itertools as _;
use jj_core::backend::CopyId;
use jj_core::backend::MergedTreeValueExt as _;
use jj_core::backend::TreeValue;
use jj_core::conflict_labels::ConflictLabels;
use jj_core::conflicts::ConflictMaterializeOptions;
use jj_core::files::FileMergeHunkLevel;
use jj_core::files::MergeOptions;
use jj_core::matchers::FilesMatcher;
use jj_core::merge::Merge;
use jj_core::merge::SameChange;
use jj_core::merged_tree::MergedTree;
use jj_core::merged_tree_builder::MergedTreeBuilder;
use jj_core::op_store::OperationId;
use jj_core::ref_name::WorkspaceName;
use jj_core::repo_path::RepoPath;
use jj_core::repo_path::RepoPathBuf;
use jj_git_backend::secret_backend::SecretBackend;
use jj_lib::git::get_git_backend;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo as _;
use jj_lib::rewrite::merge_commit_trees;
use jj_local_util::file_util;
use jj_local_util::file_util::check_symlink_support;
use jj_local_util::file_util::symlink_dir;
use jj_local_util::file_util::symlink_file;
use jj_local_working_copy::fsmonitor::FsmonitorSettings;
use jj_local_working_copy::local_working_copy::LocalWorkingCopy;
use jj_local_working_copy::local_working_copy::LockedLocalWorkingCopy;
use jj_local_working_copy::local_working_copy::TreeState;
use jj_local_working_copy::local_working_copy::TreeStateSettings;
use jj_local_working_copy::protos::local_working_copy as working_copy_proto;
use jj_working_copy::gitignore::GitIgnoreFile;
use jj_working_copy::working_copy::CheckoutError;
use jj_working_copy::working_copy::CheckoutStats;
use jj_working_copy::working_copy::SnapshotOptions;
use jj_working_copy::working_copy::UntrackedReason;
use jj_working_copy::working_copy::WorkingCopy as _;
use pollster::FutureExt as _;
use prost::Message as _;
use test_case::test_case;
use testutils::CommitBuilderExt as _;
use testutils::TestRepo;
use testutils::TestRepoBackend;
use testutils::TestResult;
use testutils::TestWorkspace;
use testutils::assert_tree_eq;
use testutils::commit_with_tree;
use testutils::create_tree;
use testutils::create_tree_with;
use testutils::create_tree_with_placeholder_copy_ids;
use testutils::empty_snapshot_options;
use testutils::repo_path;
use testutils::repo_path_buf;
use testutils::repo_path_component;
use testutils::write_random_commit;

fn check_icase_fs(dir: &Path) -> bool {
    let test_file = tempfile::Builder::new()
        .prefix("icase-")
        .tempfile_in(dir)
        .unwrap();
    let orig_name = test_file.path().file_name().unwrap().to_str().unwrap();
    let upper_name = orig_name.to_ascii_uppercase();
    assert_ne!(orig_name, upper_name);
    dir.join(upper_name).try_exists().unwrap()
}

/// Returns true if the directory appears to ignore some unicode zero-width
/// characters, as in HFS+.
fn check_hfs_plus(dir: &Path) -> bool {
    let test_file = tempfile::Builder::new()
        .prefix("hfs-plus-\u{200c}-")
        .tempfile_in(dir)
        .unwrap();
    let orig_name = test_file.path().file_name().unwrap().to_str().unwrap();
    let stripped_name = orig_name.replace('\u{200c}', "");
    assert_ne!(orig_name, stripped_name);
    dir.join(stripped_name).try_exists().unwrap()
}

/// Returns true if the directory appears to support Windows short file names.
fn check_vfat(dir: &Path) -> bool {
    let _test_file = tempfile::Builder::new()
        .prefix("vfattest-")
        .tempfile_in(dir)
        .unwrap();
    let short_name = "VFATTE~1";
    dir.join(short_name).try_exists().unwrap()
}

fn to_owned_path_vec(paths: &[&RepoPath]) -> Vec<RepoPathBuf> {
    paths.iter().map(|&path| path.to_owned()).collect()
}

#[test]
fn test_root() -> TestResult {
    // Test that the working copy is clean and empty after init.
    let mut test_workspace = TestWorkspace::init();

    let wc = test_workspace.workspace.working_copy();
    assert_eq!(wc.sparse_patterns()?, vec![RepoPathBuf::root()]);
    let new_tree = test_workspace.snapshot()?;
    let repo = &test_workspace.repo;
    let wc_commit_id = repo
        .view()
        .get_wc_commit_id(WorkspaceName::DEFAULT)
        .unwrap();
    let wc_commit = repo.store().get_commit(wc_commit_id)?;
    assert_tree_eq!(new_tree, wc_commit.tree());
    assert_tree_eq!(new_tree, repo.store().empty_merged_tree());
    Ok(())
}

#[test_case(TestRepoBackend::Simple ; "simple backend")]
#[test_case(TestRepoBackend::Git ; "git backend")]
fn test_checkout_file_transitions(backend: TestRepoBackend) -> TestResult {
    // Tests switching between commits where a certain path is of one type in one
    // commit and another type in the other. Includes a "missing" type, so we cover
    // additions and removals as well.

    let mut test_workspace = TestWorkspace::init_with_backend(backend);
    let repo = &test_workspace.repo;
    let store = repo.store().clone();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    #[derive(Debug, PartialEq, Eq, Clone, Copy)]
    enum Kind {
        Missing,
        Normal,
        Executable,
        // Executable, but same content as Normal, to test transition where only the bit changed
        ExecutableNormalContent,
        Conflict,
        // Same content as Executable, to test that transition preserves the executable bit
        ConflictedExecutableContent,
        Symlink,
        Tree,
        GitSubmodule,
    }

    fn write_path(
        repo: &Arc<ReadonlyRepo>,
        tree_builder: &mut MergedTreeBuilder,
        kind: Kind,
        path: &RepoPath,
    ) {
        let store = repo.store();
        let copy_id = CopyId::placeholder();
        let value = match kind {
            Kind::Missing => Merge::absent(),
            Kind::Normal => {
                let id = testutils::write_file(store, path, "normal file contents");
                Merge::normal(TreeValue::File {
                    id,
                    executable: false,
                    copy_id,
                })
            }
            Kind::Executable => {
                let id: jj_core::backend::FileId =
                    testutils::write_file(store, path, "executable file contents");
                Merge::normal(TreeValue::File {
                    id,
                    executable: true,
                    copy_id,
                })
            }
            Kind::ExecutableNormalContent => {
                let id = testutils::write_file(store, path, "normal file contents");
                Merge::normal(TreeValue::File {
                    id,
                    executable: true,
                    copy_id,
                })
            }
            Kind::Conflict => {
                let base_file_id = testutils::write_file(store, path, "base file contents");
                let left_file_id = testutils::write_file(store, path, "left file contents");
                let right_file_id = testutils::write_file(store, path, "right file contents");
                Merge::from_removes_adds(
                    vec![Some(TreeValue::File {
                        id: base_file_id,
                        executable: false,
                        copy_id: copy_id.clone(),
                    })],
                    vec![
                        Some(TreeValue::File {
                            id: left_file_id,
                            executable: false,
                            copy_id: copy_id.clone(),
                        }),
                        Some(TreeValue::File {
                            id: right_file_id,
                            executable: false,
                            copy_id: copy_id.clone(),
                        }),
                    ],
                )
            }
            Kind::ConflictedExecutableContent => {
                let base_file_id = testutils::write_file(store, path, "executable file contents");
                let left_file_id =
                    testutils::write_file(store, path, "left executable file contents");
                let right_file_id =
                    testutils::write_file(store, path, "right executable file contents");
                Merge::from_removes_adds(
                    vec![Some(TreeValue::File {
                        id: base_file_id,
                        executable: true,
                        copy_id: copy_id.clone(),
                    })],
                    vec![
                        Some(TreeValue::File {
                            id: left_file_id,
                            executable: true,
                            copy_id: copy_id.clone(),
                        }),
                        Some(TreeValue::File {
                            id: right_file_id,
                            executable: true,
                            copy_id: copy_id.clone(),
                        }),
                    ],
                )
            }
            Kind::Symlink => {
                let id = store.write_symlink(path, "target").block_on().unwrap();
                Merge::normal(TreeValue::Symlink(id))
            }
            Kind::Tree => {
                let file_path = path.join(repo_path_component("file"));
                let id = testutils::write_file(store, &file_path, "normal file contents");
                let value = TreeValue::File {
                    id,
                    executable: false,
                    copy_id: copy_id.clone(),
                };
                tree_builder.set_or_remove(file_path, Some(value));
                return;
            }
            Kind::GitSubmodule => {
                let mut tx = repo.start_transaction();
                let id = write_random_commit(tx.repo_mut()).id().clone();
                tx.commit("test").block_on().unwrap();
                Merge::normal(TreeValue::GitSubmodule(id))
            }
        };
        tree_builder
            .set_or_remove_merge(path.to_owned(), value)
            .unwrap();
    }

    let mut kinds = vec![
        Kind::Missing,
        Kind::Normal,
        Kind::Executable,
        Kind::ExecutableNormalContent,
        Kind::Conflict,
        Kind::ConflictedExecutableContent,
        Kind::Tree,
    ];
    kinds.push(Kind::Symlink);
    if backend == TestRepoBackend::Git {
        kinds.push(Kind::GitSubmodule);
    }
    // Some of the paths are 2-sided conflicts, so the builders need a base tree
    // with the same number of sides.
    let base_tree = MergedTree::new(
        store.clone(),
        Merge::repeated(store.empty_tree_id().clone(), 2),
        ConflictLabels::unlabeled(),
    );
    let mut left_tree_builder = MergedTreeBuilder::new(base_tree.clone());
    let mut right_tree_builder = MergedTreeBuilder::new(base_tree);
    let mut files = vec![];
    for left_kind in &kinds {
        for right_kind in &kinds {
            let path = repo_path_buf(format!("{left_kind:?}_{right_kind:?}"));
            write_path(repo, &mut left_tree_builder, *left_kind, &path);
            write_path(repo, &mut right_tree_builder, *right_kind, &path);
            files.push((*left_kind, *right_kind, path.clone()));
        }
    }
    let left_tree = left_tree_builder.write_tree().block_on()?;
    let right_tree = right_tree_builder.write_tree().block_on()?;
    let left_commit = commit_with_tree(&store, left_tree);
    let right_commit = commit_with_tree(&store, right_tree.clone());

    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &left_commit)
        .block_on()?;
    ws.check_out(repo.op_id().clone(), None, &right_commit)
        .block_on()?;

    // Check that the working copy is clean.
    let new_tree = test_workspace.snapshot()?;
    assert_tree_eq!(new_tree, right_tree);

    for (_left_kind, right_kind, path) in &files {
        let wc_path = workspace_root.join(path.as_internal_file_string());
        let maybe_metadata = wc_path.symlink_metadata();
        match right_kind {
            Kind::Missing => {
                assert!(maybe_metadata.is_err(), "{path:?} should not exist");
            }
            Kind::Normal => {
                assert!(maybe_metadata.is_ok(), "{path:?} should exist");
                let metadata = maybe_metadata?;
                assert!(metadata.is_file(), "{path:?} should be a file");
                #[cfg(unix)]
                assert_eq!(
                    metadata.permissions().mode() & 0o111,
                    0,
                    "{path:?} should not be executable"
                );
            }
            Kind::Executable | Kind::ExecutableNormalContent => {
                assert!(maybe_metadata.is_ok(), "{path:?} should exist");
                let metadata = maybe_metadata?;
                assert!(metadata.is_file(), "{path:?} should be a file");
                #[cfg(unix)]
                assert_ne!(
                    metadata.permissions().mode() & 0o111,
                    0,
                    "{path:?} should be executable"
                );
            }
            Kind::Conflict => {
                assert!(maybe_metadata.is_ok(), "{path:?} should exist");
                let metadata = maybe_metadata?;
                assert!(metadata.is_file(), "{path:?} should be a file");
                #[cfg(unix)]
                assert_eq!(
                    metadata.permissions().mode() & 0o111,
                    0,
                    "{path:?} should not be executable"
                );
            }
            Kind::ConflictedExecutableContent => {
                assert!(maybe_metadata.is_ok(), "{path:?} should exist");
                let metadata = maybe_metadata?;
                assert!(metadata.is_file(), "{path:?} should be a file");
                #[cfg(unix)]
                assert_ne!(
                    metadata.permissions().mode() & 0o111,
                    0,
                    "{path:?} should be executable"
                );
            }
            Kind::Symlink => {
                assert!(maybe_metadata.is_ok(), "{path:?} should exist");
                let metadata = maybe_metadata?;
                if check_symlink_support().unwrap_or(false) {
                    assert!(
                        metadata.file_type().is_symlink(),
                        "{path:?} should be a symlink"
                    );
                }
            }
            Kind::Tree => {
                assert!(maybe_metadata.is_ok(), "{path:?} should exist");
                let metadata = maybe_metadata?;
                assert!(metadata.is_dir(), "{path:?} should be a directory");
            }
            Kind::GitSubmodule => {
                assert!(maybe_metadata.is_ok(), "{path:?} should exist");
                let metadata = maybe_metadata?;
                assert!(metadata.is_dir(), "{path:?} should be a directory");
            }
        }
    }
    Ok(())
}

#[test]
fn test_checkout_no_op() -> TestResult {
    // Check out another commit with the same tree that's already checked out. The
    // recorded operation should be updated even though the tree is unchanged.
    let mut test_workspace = TestWorkspace::init();
    let repo = test_workspace.repo.clone();

    let file_path = repo_path("file");

    let tree = create_tree(&repo, &[(file_path, "contents")]);
    let commit1 = commit_with_tree(repo.store(), tree.clone());
    let commit2 = commit_with_tree(repo.store(), tree);

    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit1)
        .block_on()?;

    // Test the setup: the file should exist on in the tree state.
    let wc: &LocalWorkingCopy = ws.working_copy().downcast_ref().unwrap();
    assert!(wc.file_states()?.contains_path(file_path));

    // Update to commit2 (same tree as commit1)
    let new_op_id = OperationId::from_bytes(b"whatever");
    let stats = ws.check_out(new_op_id.clone(), None, &commit2).block_on()?;
    assert_eq!(stats, CheckoutStats::default());

    // The tree state is unchanged but the recorded operation id is updated.
    let wc: &LocalWorkingCopy = ws.working_copy().downcast_ref().unwrap();
    assert!(wc.file_states()?.contains_path(file_path));
    assert_eq!(*wc.operation_id(), new_op_id);
    Ok(())
}

// Test case for issue #2165
#[test]
fn test_conflict_subdirectory() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;

    let path = repo_path("sub/file");
    let empty_tree = create_tree(repo, &[]);
    let tree1 = create_tree(repo, &[(path, "0")]);
    let commit1 = commit_with_tree(repo.store(), tree1.clone());
    let tree2 = create_tree(repo, &[(path, "1")]);
    let merged_tree = MergedTree::merge(Merge::from_vec(vec![
        (tree1, "tree 1".into()),
        (empty_tree, "empty".into()),
        (tree2, "tree 2".into()),
    ]))
    .block_on()?;
    let merged_commit = commit_with_tree(repo.store(), merged_tree);
    let repo = &test_workspace.repo;
    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit1)
        .block_on()?;
    ws.check_out(repo.op_id().clone(), None, &merged_commit)
        .block_on()?;
    Ok(())
}

// Test case for issue #10772
#[test]
fn test_snapshot_edited_conflict_with_canceled_file_and_dir_terms() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = test_workspace.repo.clone();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let path = repo_path("p");
    let path_in_dir = repo_path("p/x");
    let other_path = repo_path("o");
    // Each term also holds a different version of an unrelated conflicted
    // file, so the merged tree keeps every term.
    let file_tree = |contents, other_contents| {
        create_tree(&repo, &[(path, contents), (other_path, other_contents)])
    };
    let dir_tree =
        |other_contents| create_tree(&repo, &[(path_in_dir, "x\n"), (other_path, other_contents)]);
    // At `path`, the two directories cancel out, and so do the two "b" files.
    let merged_tree = MergedTree::merge(Merge::from_vec(vec![
        (file_tree("a\n", "0\n"), "term 0".into()),
        (dir_tree("1\n"), "term 1".into()),
        (dir_tree("2\n"), "term 2".into()),
        (file_tree("b\n", "3\n"), "term 3".into()),
        (file_tree("b\n", "4\n"), "term 4".into()),
        (file_tree("c\n", "5\n"), "term 5".into()),
        (file_tree("d\n", "6\n"), "term 6".into()),
    ]))
    .block_on()?;
    let commit = commit_with_tree(repo.store(), merged_tree);
    test_workspace
        .workspace
        .check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;

    // Edit one side of the materialized conflict, keeping the markers.
    let disk_path = path.to_fs_path(&workspace_root)?;
    let contents = std::fs::read_to_string(&disk_path)?;
    assert!(contents.contains("+a\n"), "{contents}");
    std::fs::write(&disk_path, contents.replace("+a\n", "+a edited\n"))?;

    let new_tree = test_workspace.snapshot()?;
    let new_value = new_tree.path_value(path).block_on()?;
    let new_ids = new_value.to_file_id_merge().unwrap();
    let new_contents = new_ids.simplify().map(|id| {
        id.as_ref()
            .map(|id| testutils::read_file(repo.store(), path, id))
    });
    assert_eq!(
        new_contents,
        Merge::from_vec(vec![
            Some(b"a edited\n".to_vec()),
            Some(b"c\n".to_vec()),
            Some(b"d\n".to_vec()),
        ])
    );
    Ok(())
}

#[test]
fn test_acl() -> TestResult {
    let settings = testutils::user_settings();
    let test_workspace =
        TestWorkspace::init_with_backend_and_settings(TestRepoBackend::Git, &settings);
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let secret_modified_path = repo_path("secret/modified");
    let secret_added_path = repo_path("secret/added");
    let secret_deleted_path = repo_path("secret/deleted");
    let became_secret_path = repo_path("file1");
    let became_public_path = repo_path("file2");
    let tree1 = create_tree(
        repo,
        &[
            (secret_modified_path, "0"),
            (secret_deleted_path, "0"),
            (became_secret_path, "public"),
            (became_public_path, "secret"),
        ],
    );
    let tree2 = create_tree(
        repo,
        &[
            (secret_modified_path, "1"),
            (secret_added_path, "1"),
            (became_secret_path, "secret"),
            (became_public_path, "public"),
        ],
    );
    let commit1 = commit_with_tree(repo.store(), tree1);
    let commit2 = commit_with_tree(repo.store(), tree2);
    SecretBackend::adopt_git_repo(&workspace_root);

    let mut ws = test_workspace
        .env
        .load_workspace(&settings, &workspace_root)?;
    // Reload commits from the store associated with the workspace
    let repo = ws.load_at(repo.operation()).block_on()?;
    let commit1 = repo.store().get_commit(commit1.id())?;
    let commit2 = repo.store().get_commit(commit2.id())?;

    ws.check_out(repo.op_id().clone(), None, &commit1)
        .block_on()?;
    assert!(
        !secret_modified_path
            .to_fs_path_unchecked(&workspace_root)
            .is_file()
    );
    assert!(
        !secret_added_path
            .to_fs_path_unchecked(&workspace_root)
            .is_file()
    );
    assert!(
        !secret_deleted_path
            .to_fs_path_unchecked(&workspace_root)
            .is_file()
    );
    assert!(
        became_secret_path
            .to_fs_path_unchecked(&workspace_root)
            .is_file()
    );
    assert!(
        !became_public_path
            .to_fs_path_unchecked(&workspace_root)
            .is_file()
    );
    ws.check_out(repo.op_id().clone(), None, &commit2)
        .block_on()?;
    assert!(
        !secret_modified_path
            .to_fs_path_unchecked(&workspace_root)
            .is_file()
    );
    assert!(
        !secret_added_path
            .to_fs_path_unchecked(&workspace_root)
            .is_file()
    );
    assert!(
        !secret_deleted_path
            .to_fs_path_unchecked(&workspace_root)
            .is_file()
    );
    assert!(
        !became_secret_path
            .to_fs_path_unchecked(&workspace_root)
            .is_file()
    );
    assert!(
        became_public_path
            .to_fs_path_unchecked(&workspace_root)
            .is_file()
    );
    Ok(())
}

#[test]
fn test_merged_tree_builder_file_directory_transition() -> TestResult {
    let test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let store = repo.store();
    let mut ws = test_workspace.workspace;
    let workspace_root = ws.workspace_root().to_owned();
    let mut check_out_tree = |tree: &MergedTree| {
        let commit = commit_with_tree(repo.store(), tree.clone());
        ws.check_out(repo.op_id().clone(), None, &commit)
            .block_on()
            .unwrap();
    };

    let parent_path = repo_path("foo/bar");
    let child_path = repo_path("foo/bar/baz");

    // Add file at parent_path
    let mut tree_builder = MergedTreeBuilder::new(store.empty_merged_tree());
    tree_builder.set_or_remove(
        parent_path.to_owned(),
        Some(TreeValue::File {
            id: testutils::write_file(store, parent_path, ""),
            executable: false,
            copy_id: CopyId::placeholder(),
        }),
    );
    let tree = tree_builder.write_tree().block_on()?;
    check_out_tree(&tree);
    assert!(parent_path.to_fs_path_unchecked(&workspace_root).is_file());
    assert!(!child_path.to_fs_path_unchecked(&workspace_root).exists());

    // Turn parent_path into directory, add file at child_path
    let mut tree_builder = MergedTreeBuilder::new(tree);
    tree_builder.set_or_remove(parent_path.to_owned(), None);
    tree_builder.set_or_remove(
        child_path.to_owned(),
        Some(TreeValue::File {
            id: testutils::write_file(store, child_path, ""),
            executable: false,
            copy_id: CopyId::placeholder(),
        }),
    );
    let tree = tree_builder.write_tree().block_on()?;
    check_out_tree(&tree);
    assert!(parent_path.to_fs_path_unchecked(&workspace_root).is_dir());
    assert!(child_path.to_fs_path_unchecked(&workspace_root).is_file());

    // Turn parent_path back to file
    let mut tree_builder = MergedTreeBuilder::new(tree);
    tree_builder.set_or_remove(child_path.to_owned(), None);
    tree_builder.set_or_remove(
        parent_path.to_owned(),
        Some(TreeValue::File {
            id: testutils::write_file(store, parent_path, ""),
            executable: false,
            copy_id: CopyId::placeholder(),
        }),
    );
    let tree = tree_builder.write_tree().block_on()?;
    check_out_tree(&tree);
    assert!(parent_path.to_fs_path_unchecked(&workspace_root).is_file());
    assert!(!child_path.to_fs_path_unchecked(&workspace_root).exists());
    Ok(())
}

#[test]
fn test_conflicting_changes_on_disk() -> TestResult {
    let test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let mut ws = test_workspace.workspace;
    let workspace_root = ws.workspace_root().to_owned();

    // file on disk conflicts with file in target commit
    let file_file_path = repo_path("file-file");
    // file on disk conflicts with directory in target commit
    let file_dir_path = repo_path("file-dir");
    // directory on disk conflicts with file in target commit
    let dir_file_path = repo_path("dir-file");
    let tree = create_tree(
        repo,
        &[
            (file_file_path, "committed contents"),
            (
                &file_dir_path.join(repo_path_component("file")),
                "committed contents",
            ),
            (dir_file_path, "committed contents"),
        ],
    );
    let commit = commit_with_tree(repo.store(), tree);

    std::fs::write(
        file_file_path.to_fs_path_unchecked(&workspace_root),
        "contents on disk",
    )?;
    std::fs::write(
        file_dir_path.to_fs_path_unchecked(&workspace_root),
        "contents on disk",
    )?;
    std::fs::create_dir(dir_file_path.to_fs_path_unchecked(&workspace_root))?;
    std::fs::write(
        dir_file_path
            .to_fs_path_unchecked(&workspace_root)
            .join("file"),
        "contents on disk",
    )?;

    let stats = ws
        .check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;
    assert_eq!(
        stats,
        CheckoutStats {
            updated_files: 0,
            added_files: 3,
            removed_files: 0,
            skipped_files: 3
        }
    );

    assert_eq!(
        std::fs::read_to_string(file_file_path.to_fs_path_unchecked(&workspace_root)).ok(),
        Some("contents on disk".to_string())
    );
    assert_eq!(
        std::fs::read_to_string(file_dir_path.to_fs_path_unchecked(&workspace_root)).ok(),
        Some("contents on disk".to_string())
    );
    assert_eq!(
        std::fs::read_to_string(
            dir_file_path
                .to_fs_path_unchecked(&workspace_root)
                .join("file")
        )
        .ok(),
        Some("contents on disk".to_string())
    );
    Ok(())
}

#[test]
fn test_reset() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let op_id = repo.op_id().clone();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let ignored_path = repo_path("ignored");
    let gitignore_path = repo_path(".gitignore");

    let tree_without_file = create_tree(repo, &[(gitignore_path, "ignored\n")]);
    let commit_without_file = commit_with_tree(repo.store(), tree_without_file.clone());
    let tree_with_file = create_tree(
        repo,
        &[(gitignore_path, "ignored\n"), (ignored_path, "code")],
    );
    let commit_with_file = commit_with_tree(repo.store(), tree_with_file.clone());

    let ws = &mut test_workspace.workspace;
    let commit = commit_with_tree(repo.store(), tree_with_file.clone());
    ws.check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;

    // Test the setup: the file should exist on disk and in the tree state.
    assert!(ignored_path.to_fs_path_unchecked(&workspace_root).is_file());
    let wc: &LocalWorkingCopy = ws.working_copy().downcast_ref().unwrap();
    assert!(wc.file_states()?.contains_path(ignored_path));

    // After we reset to the commit without the file, it should still exist on disk,
    // but it should not be in the tree state, and it should not get added when we
    // commit the working copy (because it's ignored).
    let mut locked_ws = ws.start_working_copy_mutation().block_on()?;
    locked_ws
        .locked_wc()
        .reset(&commit_without_file)
        .block_on()?;
    locked_ws.finish(op_id.clone()).block_on()?;
    assert!(ignored_path.to_fs_path_unchecked(&workspace_root).is_file());
    let wc: &LocalWorkingCopy = ws.working_copy().downcast_ref().unwrap();
    assert!(!wc.file_states()?.contains_path(ignored_path));
    let new_tree = test_workspace.snapshot()?;
    assert_tree_eq!(new_tree, tree_without_file);

    // Now test the opposite direction: resetting to a commit where the file is
    // tracked. The file should become tracked (even though it's ignored).
    let ws = &mut test_workspace.workspace;
    let mut locked_ws = ws.start_working_copy_mutation().block_on()?;
    locked_ws.locked_wc().reset(&commit_with_file).block_on()?;
    locked_ws.finish(op_id.clone()).block_on()?;
    assert!(ignored_path.to_fs_path_unchecked(&workspace_root).is_file());
    let wc: &LocalWorkingCopy = ws.working_copy().downcast_ref().unwrap();
    assert!(wc.file_states()?.contains_path(ignored_path));
    let new_tree = test_workspace.snapshot()?;
    assert_tree_eq!(new_tree, tree_with_file);
    Ok(())
}

#[test]
fn test_checkout_discard() -> TestResult {
    // Start a mutation, do a checkout, and then discard the mutation. The working
    // copy files should remain changed, but the state files should not be
    // written.
    let mut test_workspace = TestWorkspace::init();
    let repo = test_workspace.repo.clone();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let file1_path = repo_path("file1");
    let file2_path = repo_path("file2");

    let store = repo.store();
    let tree1 = create_tree(&repo, &[(file1_path, "contents")]);
    let tree2 = create_tree(&repo, &[(file2_path, "contents")]);
    let commit1 = commit_with_tree(repo.store(), tree1);
    let commit2 = commit_with_tree(repo.store(), tree2);

    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit1)
        .block_on()?;
    let wc: &LocalWorkingCopy = ws.working_copy().downcast_ref().unwrap();
    let state_path = wc.state_path().to_path_buf();

    // Test the setup: the file should exist on disk and in the tree state.
    assert!(file1_path.to_fs_path_unchecked(&workspace_root).is_file());
    let wc: &LocalWorkingCopy = ws.working_copy().downcast_ref().unwrap();
    assert!(wc.file_states()?.contains_path(file1_path));

    // Start a checkout
    let mut locked_ws = ws.start_working_copy_mutation().block_on()?;
    locked_ws.locked_wc().check_out(&commit2).block_on()?;
    // The change should be reflected in the working copy but not saved
    assert!(!file1_path.to_fs_path_unchecked(&workspace_root).is_file());
    assert!(file2_path.to_fs_path_unchecked(&workspace_root).is_file());
    let reloaded_wc = LocalWorkingCopy::load(
        store.clone(),
        workspace_root.clone(),
        state_path.clone(),
        repo.settings(),
    )?;
    assert!(reloaded_wc.file_states()?.contains_path(file1_path));
    assert!(!reloaded_wc.file_states()?.contains_path(file2_path));
    drop(locked_ws);

    // The change should remain in the working copy, but not in memory and not saved
    let wc: &LocalWorkingCopy = ws.working_copy().downcast_ref().unwrap();
    assert!(wc.file_states()?.contains_path(file1_path));
    assert!(!wc.file_states()?.contains_path(file2_path));
    assert!(!file1_path.to_fs_path_unchecked(&workspace_root).is_file());
    assert!(file2_path.to_fs_path_unchecked(&workspace_root).is_file());
    let reloaded_wc =
        LocalWorkingCopy::load(store.clone(), workspace_root, state_path, repo.settings())?;
    assert!(reloaded_wc.file_states()?.contains_path(file1_path));
    assert!(!reloaded_wc.file_states()?.contains_path(file2_path));
    Ok(())
}

#[test]
fn test_snapshot_file_directory_transition() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = test_workspace.repo.clone();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let to_ws_path = |path: &RepoPath| path.to_fs_path(&workspace_root).unwrap();

    // file <-> directory transition at root and sub directories
    let file1_path = repo_path("foo/bar");
    let file2_path = repo_path("sub/bar/baz");
    let file1p_path = file1_path.parent().unwrap();
    let file2p_path = file2_path.parent().unwrap();

    let tree1 =
        create_tree_with_placeholder_copy_ids(&repo, &[(file1p_path, "1p"), (file2p_path, "2p")]);
    let tree2 =
        create_tree_with_placeholder_copy_ids(&repo, &[(file1_path, "1"), (file2_path, "2")]);
    let commit1 = commit_with_tree(repo.store(), tree1.clone());
    let commit2 = commit_with_tree(repo.store(), tree2.clone());

    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit1)
        .block_on()?;

    // file -> directory
    std::fs::remove_file(to_ws_path(file1p_path))?;
    std::fs::remove_file(to_ws_path(file2p_path))?;
    std::fs::create_dir(to_ws_path(file1p_path))?;
    std::fs::create_dir(to_ws_path(file2p_path))?;
    std::fs::write(to_ws_path(file1_path), "1")?;
    std::fs::write(to_ws_path(file2_path), "2")?;
    let new_tree = test_workspace.snapshot()?;
    assert_tree_eq!(new_tree, tree2);

    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit2)
        .block_on()?;

    // directory -> file
    std::fs::remove_file(to_ws_path(file1_path))?;
    std::fs::remove_file(to_ws_path(file2_path))?;
    std::fs::remove_dir(to_ws_path(file1p_path))?;
    std::fs::remove_dir(to_ws_path(file2p_path))?;
    std::fs::write(to_ws_path(file1p_path), "1p")?;
    std::fs::write(to_ws_path(file2p_path), "2p")?;
    let new_tree = test_workspace.snapshot()?;
    assert_tree_eq!(new_tree, tree1);
    Ok(())
}

#[test]
fn test_materialize_snapshot_conflicted_files() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo.clone();
    let ws = &mut test_workspace.workspace;
    let workspace_root = ws.workspace_root().to_owned();

    // Create tree with 3-sided conflict, with file1 and file2 having different
    // conflicts:
    // file1: A - A + A - B + C
    // file2: A - B + C - D + D
    let file1_path = repo_path("file1");
    let file2_path = repo_path("file2");
    let side1_tree = create_tree(repo, &[(file1_path, "a\n"), (file2_path, "1\n")]);
    let base1_tree = create_tree(repo, &[(file1_path, "a\n"), (file2_path, "2\n")]);
    let side2_tree = create_tree(repo, &[(file1_path, "a\n"), (file2_path, "4\n")]);
    let base2_tree = create_tree(repo, &[(file1_path, "b\n"), (file2_path, "3\n")]);
    let side3_tree = create_tree(repo, &[(file1_path, "c\n"), (file2_path, "3\n")]);
    let merged_tree = MergedTree::merge(Merge::from_vec(vec![
        (side1_tree, "side 1".into()),
        (base1_tree, "base 1".into()),
        (side2_tree, "side 2".into()),
        (base2_tree, "base 2".into()),
        (side3_tree, "side 3".into()),
    ]))
    .block_on()?;
    let commit = commit_with_tree(repo.store(), merged_tree.clone());

    let stats = ws
        .check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;
    assert_eq!(
        stats,
        CheckoutStats {
            updated_files: 0,
            added_files: 2,
            removed_files: 0,
            skipped_files: 0
        }
    );

    // Even though the tree-level conflict is a 3-sided conflict, each file is
    // materialized as a 2-sided conflict.
    let file1_value = merged_tree.path_value(file1_path).block_on()?;
    let file2_value = merged_tree.path_value(file2_path).block_on()?;
    assert_eq!(file1_value.num_sides(), 3);
    assert_eq!(file2_value.num_sides(), 3);
    insta::assert_snapshot!(
        std::fs::read_to_string(file1_path.to_fs_path_unchecked(&workspace_root)).ok().unwrap(),
        @r"
    <<<<<<< conflict 1 of 1
    %%%%%%% diff from: base 2
    \\\\\\\        to: side 2
    -b
    +a
    +++++++ side 3
    c
    >>>>>>> conflict 1 of 1 ends
    ");
    insta::assert_snapshot!(
        std::fs::read_to_string(file2_path.to_fs_path_unchecked(&workspace_root)).ok().unwrap(),
        @r"
    <<<<<<< conflict 1 of 1
    %%%%%%% diff from: base 1
    \\\\\\\        to: side 1
    -2
    +1
    +++++++ side 2
    4
    >>>>>>> conflict 1 of 1 ends
    ");

    // Editing a conflicted file should correctly propagate updates to each of
    // the conflicting trees.
    testutils::write_working_copy_file(
        &workspace_root,
        file1_path,
        indoc! {"
            <<<<<<< conflict 1 of 1
            %%%%%%% diff from base to side #1
            -b_edited
            +a_edited
            +++++++ side #2
            c_edited
            >>>>>>> conflict 1 of 1 ends
        "},
    );

    let edited_tree = test_workspace.snapshot()?;
    let edited_file_value = edited_tree.path_value(file1_path).block_on()?;
    let edited_file_values = edited_file_value.iter().flatten().collect_vec();
    assert_eq!(edited_file_values.len(), 5);

    let get_file_id = |value: &TreeValue| match value {
        TreeValue::File { id, .. } => id.clone(),
        _ => panic!("unexpected value: {value:#?}"),
    };
    // The file IDs with indices 0 and 1 are the original unedited file values
    // which were simplified.
    let edited_file_file_id_0 = get_file_id(edited_file_values[0]);
    assert_eq!(
        testutils::read_file(repo.store(), file1_path, &edited_file_file_id_0),
        b"a\n"
    );
    assert_eq!(edited_file_values[0], edited_file_values[1]);
    let edited_file_file_id_2 = get_file_id(edited_file_values[2]);
    assert_eq!(
        testutils::read_file(repo.store(), file1_path, &edited_file_file_id_2),
        b"a_edited\n"
    );
    let edited_file_file_id_3 = get_file_id(edited_file_values[3]);
    assert_eq!(
        testutils::read_file(repo.store(), file1_path, &edited_file_file_id_3),
        b"b_edited\n"
    );
    let edited_file_file_id_4 = get_file_id(edited_file_values[4]);
    assert_eq!(
        testutils::read_file(repo.store(), file1_path, &edited_file_file_id_4),
        b"c_edited\n"
    );
    Ok(())
}

#[test]
fn test_materialize_snapshot_unchanged_conflicts() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    // Both sides change "line 3" differently, right side deletes "line 5".
    let base_content = indoc! {"
        line 1
        line 2
        line 3
        line 4
        line 5
    "};
    let left_content = indoc! {"
        line 1
        line 2
        left 3.1
        left 3.2
        left 3.3
        line 4
        line 5
    "};
    let right_content = indoc! {"
        line 1
        line 2
        right 3.1
        line 4
    "};
    let file_path = repo_path("file");
    let base_tree = create_tree(repo, &[(file_path, base_content)]);
    let left_tree = create_tree(repo, &[(file_path, left_content)]);
    let right_tree = create_tree(repo, &[(file_path, right_content)]);
    let merged_tree = MergedTree::merge(Merge::from_vec(vec![
        (left_tree, "left".into()),
        (base_tree, "base".into()),
        (right_tree, "right".into()),
    ]))
    .block_on()?;
    let commit = commit_with_tree(repo.store(), merged_tree.clone());

    test_workspace
        .workspace
        .check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;

    // "line 5" should be deleted from the checked-out content.
    let disk_path = file_path.to_fs_path_unchecked(&workspace_root);
    let materialized_content = std::fs::read_to_string(&disk_path)?;
    insta::assert_snapshot!(materialized_content, @r"
    line 1
    line 2
    <<<<<<< conflict 1 of 1
    +++++++ left
    left 3.1
    left 3.2
    left 3.3
    %%%%%%% diff from: base
    \\\\\\\        to: right
    -line 3
    +right 3.1
    >>>>>>> conflict 1 of 1 ends
    line 4
    ");

    let merged_tree_with_labels = MergedTree::new(
        merged_tree.store().clone(),
        merged_tree.tree_ids().clone(),
        ConflictLabels::from_vec(vec![
            "left label".into(),
            "base label".into(),
            "right label".into(),
        ]),
    );
    let commit_with_labels = commit_with_tree(repo.store(), merged_tree_with_labels.clone());

    // When checking out a commit with the same conflicts but different labels, the
    // file should still be updated.
    let stats = test_workspace
        .workspace
        .check_out(repo.op_id().clone(), None, &commit_with_labels)
        .block_on()?;
    assert_eq!(
        stats,
        CheckoutStats {
            updated_files: 1,
            ..CheckoutStats::default()
        }
    );
    let materialized_content = std::fs::read_to_string(&disk_path)?;
    insta::assert_snapshot!(materialized_content, @r"
    line 1
    line 2
    <<<<<<< conflict 1 of 1
    +++++++ left label
    left 3.1
    left 3.2
    left 3.3
    %%%%%%% diff from: base label
    \\\\\\\        to: right label
    -line 3
    +right 3.1
    >>>>>>> conflict 1 of 1 ends
    line 4
    ");

    // Update mtime to bypass file state comparison.
    let file = File::options().write(true).open(&disk_path)?;
    file.set_modified(SystemTime::now() + Duration::from_secs(1))?;
    drop(file);

    // Unchanged snapshot should be identical to the original even if "line 5"
    // could be deleted from all sides.
    let snapshotted_tree = test_workspace.snapshot()?;
    assert_tree_eq!(snapshotted_tree, merged_tree_with_labels);
    Ok(())
}

struct SnapshotModifiedMaterializedConflictTestConfig {
    base_contents: Option<&'static str>,
    parent1_contents: Option<&'static str>,
    parent2_contents: Option<&'static str>,
    // Edit the conflict contents of the conflict file. The input is the parsed hunks of the
    // conflict file. The contents of the conflict file will be replaced by the hunks returned.
    get_new_merge_hunks: fn(Vec<Merge<BString>>) -> Vec<Merge<BString>>,

    expected_file_contents: Merge<Option<&'static str>>,
}

#[test_case(SnapshotModifiedMaterializedConflictTestConfig {
    base_contents: None,
    parent1_contents: Some("parent1\n"),
    parent2_contents: Some("parent2\n"),
    get_new_merge_hunks: |mut hunks: Vec<Merge<BString>>| {
        for (i, side) in hunks[0].iter_mut().enumerate() {
            if i == 0 {
                side.extend(b"appended\n");
            }
        }
        hunks
    },
    expected_file_contents: Merge::from_vec(vec![
        Some("parent1\nappended\n"),
        None,
        Some("parent2\n"),
    ]),
}; "no base contents parent 1 appended")]
#[test_case(SnapshotModifiedMaterializedConflictTestConfig {
    base_contents: None,
    parent1_contents: Some("parent1\n"),
    parent2_contents: Some("parent2\n"),
    get_new_merge_hunks: |mut hunks: Vec<Merge<BString>>| {
        for (i, side) in hunks[0].iter_mut().enumerate() {
            if i == 2 {
                side.extend(b"appended\n");
            }
        }
        hunks
    },
    expected_file_contents: Merge::from_vec(vec![
        Some("parent1\n"),
        None,
        Some("parent2\nappended\n"),
    ]),
}; "no base contents parent 2 appended")]
#[test_case(SnapshotModifiedMaterializedConflictTestConfig {
    base_contents: None,
    parent1_contents: Some("parent1\n"),
    parent2_contents: Some("parent2\n"),
    get_new_merge_hunks: |mut hunks: Vec<Merge<BString>>| {
        for (i, side) in hunks[0].iter_mut().enumerate() {
            if i == 0 || i == 2 {
                side.extend(b"appended\n");
            }
        }
        hunks
    },
    expected_file_contents: Merge::from_vec(vec![
        Some("parent1\nappended\n"),
        None,
        Some("parent2\nappended\n"),
    ]),
}; "no base contents both parents appended")]
#[test_case(SnapshotModifiedMaterializedConflictTestConfig {
    base_contents: None,
    parent1_contents: Some("parent1\n"),
    parent2_contents: Some("parent2\n"),
    get_new_merge_hunks: |mut hunks: Vec<Merge<BString>>| {
        hunks.push(Merge::resolved(BString::from("appended\n")));
        hunks
    },
    expected_file_contents: Merge::from_vec(vec![
        Some("parent1\nappended\n"),
        // The file in the base change is also modified to preserve the materialized conflict.
        Some("appended\n"),
        Some("parent2\nappended\n"),
    ]),
}; "no base contents a new resolved hunk appended")]
#[test_case(SnapshotModifiedMaterializedConflictTestConfig {
    base_contents: None,
    parent1_contents: Some("parent1\n"),
    parent2_contents: Some("parent2\n"),
    get_new_merge_hunks: |mut hunks: Vec<Merge<BString>>| {
        for side in &mut hunks[0] {
            side.extend(b"appended\n");
        }
        hunks
    },
    expected_file_contents: Merge::from_vec(vec![
        Some("parent1\nappended\n"),
        // The file in the base change is also modified to preserve the materialized conflict.
        Some("appended\n"),
        Some("parent2\nappended\n"),
    ]),
}; "no base contents all sides of the existing hunk appended")]
#[test_case(SnapshotModifiedMaterializedConflictTestConfig {
    base_contents: None,
    parent1_contents: Some("parent1\n"),
    parent2_contents: Some("parent2\n"),
    get_new_merge_hunks: |mut hunks: Vec<Merge<BString>>| {
        hunks[0].iter_mut().nth(1).unwrap().extend(b"new base\n");
        hunks
    },
    // If the user adds contents to the absent side of a conflict hunk, we consider the conflict resolved.
    expected_file_contents: Merge::from_vec(vec![
        Some("parent1\n"),
        // The file in the base change is modified to preserve the materialized conflict.
        Some("new base\n"),
        Some("parent2\n"),
    ]),
}; "no base contents base side appended only")]
#[test_case(SnapshotModifiedMaterializedConflictTestConfig {
    base_contents: None,
    parent1_contents: Some("parent1\n"),
    parent2_contents: Some("parent2\n"),
    get_new_merge_hunks: |mut hunks: Vec<Merge<BString>>| {
        hunks.insert(0, Merge::resolved(BString::from("prepended\n")));
        hunks
    },
    expected_file_contents: Merge::from_vec(vec![
        Some("prepended\nparent1\n"),
        // The file in the base change is also modified to preserve the materialized conflict.
        Some("prepended\n"),
        Some("prepended\nparent2\n"),
    ]),
}; "no base contents a new resolved hunk prepended")]
#[test_case(SnapshotModifiedMaterializedConflictTestConfig {
    base_contents: Some("base\n"),
    parent1_contents: None,
    parent2_contents: Some("parent2\n"),
    get_new_merge_hunks: |mut hunks: Vec<Merge<BString>>| {
        hunks.push(Merge::resolved(BString::from("appended\n")));
        hunks
    },
    expected_file_contents: Merge::from_vec(vec![
        // The file in the parent1 change is also modified to preserve the materialized conflict.
        Some("appended\n"),
        Some("base\nappended\n"),
        Some("parent2\nappended\n"),
    ]),
}; "file removed in parent1 a resolved hunk appended in merge")]
#[test_case(SnapshotModifiedMaterializedConflictTestConfig {
    base_contents: Some("base\n"),
    parent1_contents: Some("parent1\n"),
    parent2_contents: None,
    get_new_merge_hunks: |mut hunks: Vec<Merge<BString>>| {
        hunks.push(Merge::resolved(BString::from("appended\n")));
        hunks
    },
    expected_file_contents: Merge::from_vec(vec![
        Some("parent1\nappended\n"),
        Some("base\nappended\n"),
        // The file in the parent2 change is also modified to preserve the materialized conflict.
        Some("appended\n"),
    ]),
}; "file removed in parent2 a resolved hunk appended in merge")]
fn test_snapshot_modified_materialized_conflict(
    SnapshotModifiedMaterializedConflictTestConfig {
        base_contents,
        parent1_contents,
        parent2_contents,
        get_new_merge_hunks,
        expected_file_contents,
    }: SnapshotModifiedMaterializedConflictTestConfig,
) -> TestResult {
    // In this test, we create the following commits, checkout the merge commit,
    // modify the merge contents, snapshot, and verify if the new merged tree is
    // correct.

    // D
    // |\
    // B C
    // |/
    // A

    // We can't use the tokio runtime here because the test backend will create
    // the tokio runtime in TestWorkspace::init, and tokio will panic if the
    // tokio runtime is dropped in an async context. See
    // https://docs.rs/tokio/1.47.1/tokio/runtime/struct.Handle.html#panics-2
    // for details.
    let mut test_workspace = TestWorkspace::init();
    let file_repo_path = repo_path("test-file");
    let file_disk_path = file_repo_path.to_fs_path(test_workspace.workspace.workspace_root())?;

    // Create the commits with given contents.
    let mut tx = test_workspace.repo.start_transaction();
    let tree = create_tree(
        &test_workspace.repo,
        base_contents
            .map(|contents| (file_repo_path, contents))
            .as_slice(),
    );
    let base_commit = tx
        .repo_mut()
        .new_commit(
            vec![test_workspace.repo.store().root_commit_id().clone()],
            tree,
        )
        .write_unwrap();
    let tree = create_tree(
        &test_workspace.repo,
        &parent1_contents
            .map(|contents| (file_repo_path, contents))
            .into_iter()
            .collect::<Vec<_>>(),
    );
    let parent1_commit = tx
        .repo_mut()
        .new_commit(vec![base_commit.id().clone()], tree)
        .write_unwrap();
    let tree = create_tree(
        &test_workspace.repo,
        &parent2_contents
            .map(|contents| (file_repo_path, contents))
            .into_iter()
            .collect::<Vec<_>>(),
    );
    let parent2_commit = tx
        .repo_mut()
        .new_commit(vec![base_commit.id().clone()], tree)
        .write_unwrap();
    // Update the repo to pick up the new commits.
    test_workspace.repo = tx.commit("create parent commits").block_on()?;

    // Create the merge commit.
    let tree =
        merge_commit_trees(&*test_workspace.repo, &[parent1_commit, parent2_commit]).block_on()?;
    let merge_commit = commit_with_tree(test_workspace.repo.store(), tree);

    // Checkout the merge commit.
    test_workspace
        .workspace
        .check_out(test_workspace.repo.op_id().clone(), None, &merge_commit)
        .block_on()?;
    let contents = std::fs::read(&file_disk_path)?;
    let hunks = jj_core::conflicts::parse_conflict(
        &contents,
        2,
        jj_core::conflicts::MIN_CONFLICT_MARKER_LEN,
    )
    .unwrap();
    let hunks = get_new_merge_hunks(hunks);
    let mut new_contents = vec![];
    for hunk in hunks {
        jj_core::conflicts::materialize_merge_result(
            &hunk,
            &ConflictLabels::unlabeled(),
            &mut new_contents,
            &ConflictMaterializeOptions {
                marker_style: jj_core::conflicts::ConflictMarkerStyle::Diff,
                marker_len: None,
                merge: MergeOptions {
                    hunk_level: FileMergeHunkLevel::Line,
                    same_change: SameChange::Accept,
                },
            },
        )?;
    }
    std::fs::write(&file_disk_path, new_contents)?;

    // Snapshot.
    let tree = test_workspace.snapshot()?;
    let actual_file_contents = tree
        .path_value(file_repo_path)
        .block_on()?
        .try_map_async(async |tree_value| {
            let Some(tree_value) = tree_value else {
                return Ok::<_, Infallible>(None);
            };
            let TreeValue::File { id, .. } = tree_value else {
                panic!("All sides of the conflict should be either a file or absent.");
            };
            let mut contents = vec![];
            test_workspace
                .repo
                .store()
                .read_file(file_repo_path, id)
                .await
                .unwrap()
                .read_to_end(&mut contents)
                .await
                .unwrap();
            Ok::<_, Infallible>(Some(String::from_utf8(contents).unwrap()))
        })
        .block_on()?;
    let expected_file_contents =
        expected_file_contents.map(|contents| contents.as_deref().map(str::to_string));
    assert_eq!(actual_file_contents, expected_file_contents);
    Ok(())
}

#[test]
fn test_snapshot_racy_timestamps() -> TestResult {
    // Tests that file modifications are detected even if they happen the same
    // millisecond as the updated working copy state.
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let file_path = workspace_root.join("file");
    let mut previous_tree = repo.store().empty_merged_tree();
    for i in 0..100 {
        std::fs::write(&file_path, format!("contents {i}").as_bytes())?;
        let mut locked_ws = test_workspace
            .workspace
            .start_working_copy_mutation()
            .block_on()?;
        let (new_tree, _stats) = locked_ws
            .locked_wc()
            .snapshot(&empty_snapshot_options())
            .block_on()?;
        assert_ne!(new_tree.tree_ids(), previous_tree.tree_ids());
        previous_tree = new_tree;
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn test_snapshot_special_file() -> TestResult {
    // Tests that we ignore when special files (such as sockets and pipes) exist on
    // disk.
    let mut test_workspace = TestWorkspace::init();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let ws = &mut test_workspace.workspace;

    let file1_path = repo_path("file1");
    let file1_disk_path = file1_path.to_fs_path_unchecked(&workspace_root);
    std::fs::write(&file1_disk_path, "contents".as_bytes())?;
    let file2_path = repo_path("file2");
    let file2_disk_path = file2_path.to_fs_path_unchecked(&workspace_root);
    std::fs::write(file2_disk_path, "contents".as_bytes())?;

    let fifo_disk_path = workspace_root.join("fifo");
    nix::unistd::mkfifo(&fifo_disk_path, nix::sys::stat::Mode::S_IRWXU)?;
    assert!(fifo_disk_path.exists());
    assert!(!fifo_disk_path.is_file());

    // Snapshot the working copy with the socket file
    let mut locked_ws = ws.start_working_copy_mutation().block_on()?;
    let (tree, _stats) = locked_ws
        .locked_wc()
        .snapshot(&empty_snapshot_options())
        .block_on()?;
    locked_ws
        .finish(OperationId::from_hex("abc123"))
        .block_on()?;
    // Only the regular files should be in the tree
    assert_eq!(
        tree.entries()
            .map(|(path, _value)| path)
            .collect::<Vec<_>>()
            .block_on(),
        to_owned_path_vec(&[file1_path, file2_path])
    );
    let wc: &LocalWorkingCopy = ws.working_copy().downcast_ref().unwrap();
    assert_eq!(
        wc.file_states()?.paths().collect_vec(),
        vec![file1_path, file2_path]
    );

    // Replace a regular file by a socket and snapshot the working copy again
    std::fs::remove_file(&file1_disk_path)?;
    nix::unistd::mkfifo(&file1_disk_path, nix::sys::stat::Mode::S_IRWXU)?;
    let tree = test_workspace.snapshot()?;
    // Only the regular file should be in the tree
    assert_eq!(
        tree.entries()
            .map(|(path, _value)| path)
            .collect::<Vec<_>>()
            .block_on(),
        to_owned_path_vec(&[file2_path])
    );
    let ws = &mut test_workspace.workspace;
    let wc: &LocalWorkingCopy = ws.working_copy().downcast_ref().unwrap();
    assert_eq!(wc.file_states()?.paths().collect_vec(), vec![file2_path]);
    Ok(())
}

#[cfg(unix)]
#[test]
fn test_snapshot_non_utf8_path() -> TestResult {
    // Tests that paths that can't be represented as RepoPaths are skipped
    // instead of failing the whole snapshot. #9774
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    let mut test_workspace = TestWorkspace::init();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    if testutils::check_strict_utf8_fs(&workspace_root) {
        eprintln!(
            "Skipping test \"test_snapshot_non_utf8_path\" due to strict UTF-8 filesystem for \
             path {workspace_root:?}"
        );
        return Ok(());
    }

    let file_path = repo_path("file");
    std::fs::write(file_path.to_fs_path_unchecked(&workspace_root), "contents")?;
    let bad_file_name = OsStr::from_bytes(b"file\xe0");
    std::fs::write(workspace_root.join(bad_file_name), "contents")?;
    let bad_dir_name = OsStr::from_bytes(b"dir\xe0");
    let bad_dir_disk_path = workspace_root.join(bad_dir_name);
    std::fs::create_dir(&bad_dir_disk_path)?;
    std::fs::write(bad_dir_disk_path.join("file"), "contents")?;

    let ws = &mut test_workspace.workspace;
    let mut locked_ws = ws.start_working_copy_mutation().block_on()?;
    let (tree, stats) = locked_ws
        .locked_wc()
        .snapshot(&empty_snapshot_options())
        .block_on()?;
    locked_ws
        .finish(OperationId::from_hex("abc123"))
        .block_on()?;

    // Only the path with a valid UTF-8 name should be in the tree. The
    // directory isn't descended into, so it's reported as a single path.
    assert_eq!(
        tree.entries()
            .map(|(path, _value)| path)
            .collect::<Vec<_>>()
            .block_on(),
        to_owned_path_vec(&[file_path])
    );
    assert_eq!(
        stats.invalid_utf8_paths,
        [
            (RepoPathBuf::root(), bad_dir_name.to_owned()),
            (RepoPathBuf::root(), bad_file_name.to_owned()),
        ]
        .into()
    );
    assert!(stats.untracked_paths.is_empty());
    Ok(())
}

#[test]
fn test_gitignores() -> TestResult {
    // Tests that .gitignore files are respected.

    let mut test_workspace = TestWorkspace::init();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let gitignore_path = repo_path(".gitignore");
    let added_path = repo_path("added");
    let modified_path = repo_path("modified");
    let removed_path = repo_path("removed");
    let ignored_path = repo_path("ignored");
    let subdir_modified_path = repo_path("dir/modified");
    let subdir_ignored_path = repo_path("dir/ignored");

    testutils::write_working_copy_file(&workspace_root, gitignore_path, "ignored\n");
    testutils::write_working_copy_file(&workspace_root, modified_path, "1");
    testutils::write_working_copy_file(&workspace_root, removed_path, "1");
    std::fs::create_dir(workspace_root.join("dir"))?;
    testutils::write_working_copy_file(&workspace_root, subdir_modified_path, "1");

    let tree1 = test_workspace.snapshot()?;
    let files1 = tree1
        .entries()
        .map(|(name, _value)| name)
        .collect::<Vec<_>>()
        .block_on();
    assert_eq!(
        files1,
        to_owned_path_vec(&[
            gitignore_path,
            subdir_modified_path,
            modified_path,
            removed_path,
        ])
    );

    testutils::write_working_copy_file(
        &workspace_root,
        gitignore_path,
        "ignored\nmodified\nremoved\n",
    );
    testutils::write_working_copy_file(&workspace_root, added_path, "2");
    testutils::write_working_copy_file(&workspace_root, modified_path, "2");
    std::fs::remove_file(removed_path.to_fs_path_unchecked(&workspace_root))?;
    testutils::write_working_copy_file(&workspace_root, ignored_path, "2");
    testutils::write_working_copy_file(&workspace_root, subdir_modified_path, "2");
    testutils::write_working_copy_file(&workspace_root, subdir_ignored_path, "2");

    let tree2 = test_workspace.snapshot()?;
    let files2 = tree2
        .entries()
        .map(|(name, _value)| name)
        .collect::<Vec<_>>()
        .block_on();
    assert_eq!(
        files2,
        to_owned_path_vec(&[
            gitignore_path,
            added_path,
            subdir_modified_path,
            modified_path,
        ])
    );
    Ok(())
}

#[test]
fn test_gitignores_walk() -> TestResult {
    // Tests that .gitignore files are respected.

    let mut test_workspace = TestWorkspace::init();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let gitignore_path = repo_path(".gitignore");
    let ignored_path = repo_path("ignore_dir/file");
    let subdir_not_ignored_path = repo_path("subdir/ignore_dir/file");

    let nested_gitignore_path = repo_path("nested/dir/.gitignore");
    let nested_ignored_path = repo_path("nested/dir/ignored");
    let also_ignored_path = repo_path("nested/dir/also_ignored");
    let nested_path = repo_path("nested/dir/ignore_dir");

    testutils::write_working_copy_file(
        &workspace_root,
        gitignore_path,
        "/ignore_dir\n/**/also_ignored",
    );
    testutils::write_working_copy_file(&workspace_root, ignored_path, "1");
    testutils::write_working_copy_file(&workspace_root, subdir_not_ignored_path, "1");

    testutils::write_working_copy_file(&workspace_root, nested_gitignore_path, "/ignored\n");
    testutils::write_working_copy_file(&workspace_root, nested_ignored_path, "2");
    testutils::write_working_copy_file(&workspace_root, also_ignored_path, "2");
    testutils::write_working_copy_file(&workspace_root, nested_path, "2");

    let tree1 = test_workspace.snapshot()?;
    let files1 = tree1
        .entries()
        .map(|(name, _value)| name)
        .collect::<Vec<_>>()
        .block_on();
    assert_eq!(
        files1,
        to_owned_path_vec(&[
            gitignore_path,
            nested_gitignore_path,
            nested_path,
            subdir_not_ignored_path,
        ])
    );
    Ok(())
}

#[test]
fn test_gitignores_in_ignored_dir() -> TestResult {
    // Tests that .gitignore files in an ignored directory are ignored, i.e. that
    // they cannot override the ignores from the parent

    let mut test_workspace = TestWorkspace::init();
    let op_id = test_workspace.repo.op_id().clone();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let gitignore_path = repo_path(".gitignore");
    let nested_gitignore_path = repo_path("ignored/.gitignore");
    let ignored_path = repo_path("ignored/file");

    let tree1 = create_tree(&test_workspace.repo, &[(gitignore_path, "ignored\n")]);
    let commit1 = commit_with_tree(test_workspace.repo.store(), tree1.clone());
    let ws = &mut test_workspace.workspace;
    ws.check_out(op_id.clone(), None, &commit1).block_on()?;

    testutils::write_working_copy_file(&workspace_root, nested_gitignore_path, "!file\n");
    testutils::write_working_copy_file(&workspace_root, ignored_path, "contents");

    let new_tree = test_workspace.snapshot()?;
    assert_tree_eq!(new_tree, tree1);

    // The nested .gitignore is ignored even if it's tracked
    let tree2 = create_tree(
        &test_workspace.repo,
        &[
            (gitignore_path, "ignored\n"),
            (nested_gitignore_path, "!file\n"),
        ],
    );
    let commit2 = commit_with_tree(test_workspace.repo.store(), tree2.clone());
    let mut locked_ws = test_workspace
        .workspace
        .start_working_copy_mutation()
        .block_on()?;
    locked_ws.locked_wc().reset(&commit2).block_on()?;
    locked_ws
        .finish(OperationId::from_hex("abc123"))
        .block_on()?;

    let new_tree = test_workspace.snapshot()?;
    assert_tree_eq!(new_tree, tree2);
    Ok(())
}

#[test]
fn test_gitignores_checkout_never_overwrites_ignored() -> TestResult {
    // Tests that a .gitignore'd file doesn't get overwritten if check out a commit
    // where the file is tracked.

    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    // Write an ignored file called "modified" to disk
    let gitignore_path = repo_path(".gitignore");
    testutils::write_working_copy_file(&workspace_root, gitignore_path, "modified\n");
    let modified_path = repo_path("modified");
    testutils::write_working_copy_file(&workspace_root, modified_path, "garbage");

    // Create a tree that adds the same file but with different contents
    let tree = create_tree(repo, &[(modified_path, "contents")]);
    let commit = commit_with_tree(repo.store(), tree);

    // Now check out the tree that adds the file "modified" with contents
    // "contents". The exiting contents ("garbage") shouldn't be replaced in the
    // working copy.
    let ws = &mut test_workspace.workspace;
    assert!(
        ws.check_out(repo.op_id().clone(), None, &commit)
            .block_on()
            .is_ok()
    );

    // Check that the old contents are in the working copy
    let path = workspace_root.join("modified");
    assert!(path.is_file());
    assert_eq!(std::fs::read(&path)?, b"garbage");
    Ok(())
}

#[test]
fn test_gitignores_ignored_directory_already_tracked() -> TestResult {
    // Tests that a .gitignore'd directory that already has a tracked file in it
    // does not get removed when snapshotting the working directory.

    let mut test_workspace = TestWorkspace::init();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let repo = test_workspace.repo.clone();

    let gitignore_path = repo_path(".gitignore");
    let unchanged_normal_path = repo_path("ignored/unchanged_normal");
    let modified_normal_path = repo_path("ignored/modified_normal");
    let deleted_normal_path = repo_path("ignored/deleted_normal");
    let unchanged_executable_path = repo_path("ignored/unchanged_executable");
    let modified_executable_path = repo_path("ignored/modified_executable");
    let deleted_executable_path = repo_path("ignored/deleted_executable");
    let unchanged_symlink_path = repo_path("ignored/unchanged_symlink");
    let modified_symlink_path = repo_path("ignored/modified_symlink");
    let deleted_symlink_path = repo_path("ignored/deleted_symlink");
    let tree = create_tree_with(&repo, |builder| {
        builder.file(gitignore_path, "/ignored/\n");
        builder.file(unchanged_normal_path, "contents");
        builder.file(modified_normal_path, "contents");
        builder.file(deleted_normal_path, "contents");
        builder
            .file(unchanged_executable_path, "contents")
            .executable(true);
        builder
            .file(modified_executable_path, "contents")
            .executable(true);
        builder
            .file(deleted_executable_path, "contents")
            .executable(true);
        builder.symlink(unchanged_symlink_path, "contents");
        builder.symlink(modified_symlink_path, "contents");
        builder.symlink(deleted_symlink_path, "contents");
    });
    let commit = commit_with_tree(repo.store(), tree);

    // Check out the tree with the files in `ignored/`
    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;

    // Make some changes inside the ignored directory and check that they are
    // detected when we snapshot. The files that are still there should not be
    // deleted from the resulting tree.
    std::fs::write(
        modified_normal_path.to_fs_path_unchecked(&workspace_root),
        "modified",
    )?;
    std::fs::remove_file(deleted_normal_path.to_fs_path_unchecked(&workspace_root))?;
    std::fs::write(
        modified_executable_path.to_fs_path_unchecked(&workspace_root),
        "modified",
    )?;
    std::fs::remove_file(deleted_executable_path.to_fs_path_unchecked(&workspace_root))?;
    let fs_path = modified_symlink_path.to_fs_path_unchecked(&workspace_root);
    std::fs::remove_file(&fs_path)?;
    if check_symlink_support().unwrap_or(false) {
        symlink_file("modified", &fs_path)?;
    } else {
        std::fs::write(fs_path, "modified")?;
    }
    std::fs::remove_file(deleted_symlink_path.to_fs_path_unchecked(&workspace_root))?;
    let new_tree = test_workspace.snapshot()?;
    let expected_tree = create_tree_with(&repo, |builder| {
        builder.file(gitignore_path, "/ignored/\n");
        builder.file(unchanged_normal_path, "contents");
        builder.file(modified_normal_path, "modified");
        builder
            .file(unchanged_executable_path, "contents")
            .executable(true);
        builder
            .file(modified_executable_path, "modified")
            .executable(true);
        builder.symlink(unchanged_symlink_path, "contents");
        builder.symlink(modified_symlink_path, "modified");
    });
    assert_tree_eq!(new_tree, expected_tree);
    Ok(())
}

#[test]
fn test_dotgit_ignored() -> TestResult {
    // Tests that .git directories and files are always ignored (we could accept
    // them if the backend is not git).

    let mut test_workspace = TestWorkspace::init();
    let store = test_workspace.repo.store().clone();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    // Test with a .git/ directory (with a file in, since we don't write empty
    // trees)
    let dotgit_path = workspace_root.join(".git");
    std::fs::create_dir(&dotgit_path)?;
    testutils::write_working_copy_file(&workspace_root, repo_path(".git/file"), "contents");
    let new_tree = test_workspace.snapshot()?;
    let empty_tree = store.empty_merged_tree();
    assert_tree_eq!(new_tree, empty_tree);
    std::fs::remove_dir_all(&dotgit_path)?;

    // Test with a .git file
    testutils::write_working_copy_file(&workspace_root, repo_path(".git"), "contents");
    let new_tree = test_workspace.snapshot()?;
    assert_tree_eq!(new_tree, empty_tree);
    std::fs::remove_file(workspace_root.join(".git"))?;

    // Test a nested repository foo/ containing .git and f.
    let foo_path = workspace_root.join("foo");
    std::fs::create_dir(&foo_path)?;
    testutils::write_working_copy_file(&workspace_root, repo_path("foo/.git"), "");
    testutils::write_working_copy_file(&workspace_root, repo_path("foo/f"), "contents");
    let new_tree = test_workspace.snapshot()?;
    assert_tree_eq!(new_tree, empty_tree);
    std::fs::remove_dir_all(&foo_path)?;
    Ok(())
}

#[test_case(".GIT", ".git"; "git")]
#[test_case(".JJ", ".jj"; "jj")]
fn test_nested_repo_ignored_icase_fs(marker: &str, reserved: &str) -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let nested = workspace_root.join("nested");
    std::fs::create_dir_all(nested.join(marker))?;
    std::fs::write(nested.join("file"), "contents")?;

    let new_tree = test_workspace.snapshot()?;
    if nested.join(reserved).exists() {
        assert_tree_eq!(new_tree, test_workspace.repo.store().empty_merged_tree());
    } else {
        assert_ne!(
            *new_tree.tree_ids(),
            test_workspace.repo.store().empty_merged_tree_id()
        );
    }
    Ok(())
}

#[test_case(""; "ignore nothing")]
#[test_case("/*\n"; "ignore all")]
fn test_git_submodule(gitignore_content: &str) -> TestResult {
    // Tests that git submodules are ignored.

    let mut test_workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let repo = test_workspace.repo.clone();
    let store = repo.store().clone();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let base_ignores = GitIgnoreFile::empty().chain(
        RepoPath::root(),
        Path::new(""),
        gitignore_content.as_bytes(),
    )?;
    let snapshot_options = SnapshotOptions {
        base_ignores,
        ..empty_snapshot_options()
    };
    let mut tx = repo.start_transaction();

    // Add files in sub directory. Sub directories are traversed differently
    // depending on .gitignore. #5246
    let added_path = repo_path("sub/added");
    let submodule_path = repo_path("sub/module");
    let added_submodule_path = repo_path("sub/module/added");

    let mut tree_builder = MergedTreeBuilder::new(store.empty_merged_tree());

    tree_builder.set_or_remove(
        added_path.to_owned(),
        Some(TreeValue::File {
            id: testutils::write_file(repo.store(), added_path, "added\n"),
            executable: false,
            copy_id: CopyId::new(vec![]),
        }),
    );

    let submodule_id1 = write_random_commit(tx.repo_mut()).id().clone();

    tree_builder.set_or_remove(
        submodule_path.to_owned(),
        Some(TreeValue::GitSubmodule(submodule_id1)),
    );

    let tree_id1 = tree_builder.write_tree().block_on()?;
    let commit1 = commit_with_tree(repo.store(), tree_id1.clone());

    let mut tree_builder = MergedTreeBuilder::new(tree_id1.clone());
    let submodule_id2 = write_random_commit(tx.repo_mut()).id().clone();
    tree_builder.set_or_remove(
        submodule_path.to_owned(),
        Some(TreeValue::GitSubmodule(submodule_id2)),
    );
    let tree_id2 = tree_builder.write_tree().block_on()?;
    let commit2 = commit_with_tree(repo.store(), tree_id2.clone());

    // A commit with a file instead of the submodule at the same path
    let mut tree_builder = MergedTreeBuilder::new(store.empty_merged_tree());
    tree_builder.set_or_remove(
        submodule_path.to_owned(),
        Some(TreeValue::File {
            id: testutils::write_file(
                repo.store(),
                submodule_path,
                "file with same path as submodule\n",
            ),
            executable: false,
            copy_id: CopyId::new(vec![]),
        }),
    );
    let tree_id3 = tree_builder.write_tree().block_on()?;
    let commit3_file_clash = commit_with_tree(repo.store(), tree_id3.clone());

    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit1)
        .block_on()?;

    testutils::write_working_copy_file(
        &workspace_root,
        added_submodule_path,
        "i am a file in a submodule\n",
    );

    // Check that the files present in the submodule are not tracked
    // when we snapshot
    let (new_tree, _stats) = test_workspace.snapshot_with_options(&snapshot_options)?;
    assert_tree_eq!(new_tree, tree_id1);

    // Check that the files in the submodule are not deleted
    let file_in_submodule_path = added_submodule_path.to_fs_path_unchecked(&workspace_root);
    assert!(
        file_in_submodule_path.metadata().is_ok(),
        "{file_in_submodule_path:?} should exist"
    );

    // Check out new commit updating the submodule, which shouldn't fail because
    // of existing submodule files
    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit2)
        .block_on()?;

    // Check that the files in the submodule are not deleted
    let file_in_submodule_path = added_submodule_path.to_fs_path_unchecked(&workspace_root);
    assert!(
        file_in_submodule_path.metadata().is_ok(),
        "{file_in_submodule_path:?} should exist"
    );

    // Check that the files present in the submodule are not tracked
    // when we snapshot
    let (new_tree, _stats) = test_workspace.snapshot_with_options(&snapshot_options)?;
    assert_tree_eq!(new_tree, tree_id2);

    // Check out the empty tree, which shouldn't fail
    let ws = &mut test_workspace.workspace;
    let stats = ws
        .check_out(repo.op_id().clone(), None, &store.root_commit().block_on())
        .block_on()?;
    assert_eq!(stats.skipped_files, 0, "Empty tree should checkout cleanly");

    // Start with an empty submodule directory and check out a commit without
    // the submodule
    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit1)
        .block_on()?;
    std::fs::remove_file(added_submodule_path.to_fs_path_unchecked(&workspace_root))?;
    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &store.root_commit().block_on())
        .block_on()?;

    // Check that the empty submodule directory was removed
    let submodule_dir = submodule_path.to_fs_path_unchecked(&workspace_root);
    assert!(
        submodule_dir.metadata().is_err(),
        "{submodule_dir:?} should not exist"
    );

    // Go back to a commit with the submodule
    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit2)
        .block_on()?;

    // Check that the empty submodule directory was created
    let submodule_dir = submodule_path.to_fs_path_unchecked(&workspace_root);
    assert!(
        submodule_dir.metadata().is_ok(),
        "{submodule_dir:?} should exist"
    );
    assert_eq!(stats.skipped_files, 0);

    // Restore submodule contents (pretend that the user did `git submodule update`)
    testutils::write_working_copy_file(
        &workspace_root,
        added_submodule_path,
        "i am a file in a submodule\n",
    );

    // Check that the files in the submodule are not deleted after checking out
    // a commit without the submodule
    let ws = &mut test_workspace.workspace;
    let stats = ws
        .check_out(repo.op_id().clone(), None, &store.root_commit().block_on())
        .block_on()?;
    let file_in_submodule_path = added_submodule_path.to_fs_path_unchecked(&workspace_root);
    assert!(
        file_in_submodule_path.metadata().is_ok(),
        "{file_in_submodule_path:?} should exist"
    );

    // Check that checking out a submodule over an existing directory with the
    // same path does not result in a conflict and that the submodule is still
    // recorded as a submodule in the commit
    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit2)
        .block_on()?;
    assert_eq!(stats.skipped_files, 0);
    let (new_tree, _stats) = test_workspace.snapshot_with_options(&snapshot_options)?;
    assert_tree_eq!(new_tree, tree_id2);

    // Restore submodule contents (pretend that the user did `git submodule update`)
    testutils::write_working_copy_file(
        &workspace_root,
        added_submodule_path,
        "i am a file in a submodule\n",
    );

    // Check out a commit which tries to place a file at the same path
    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit3_file_clash)
        .block_on()?;

    // Check that the submodule is not replaced by the file, preserving the
    // user's existing submodule files
    let file_in_submodule_path = added_submodule_path.to_fs_path_unchecked(&workspace_root);
    assert!(
        file_in_submodule_path.metadata().is_ok(),
        "{file_in_submodule_path:?} should exist"
    );
    Ok(())
}

#[test]
fn test_check_out_existing_file_cannot_be_removed() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let file_path = repo_path("file");
    let tree1 = create_tree(repo, &[(file_path, "0")]);
    let tree2 = create_tree(repo, &[(file_path, "1")]);
    let commit1 = commit_with_tree(repo.store(), tree1);
    let commit2 = commit_with_tree(repo.store(), tree2);

    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit1)
        .block_on()?;

    // Make the parent directory readonly.
    let writable_dir_perm = workspace_root.symlink_metadata()?.permissions();
    let mut readonly_dir_perm = writable_dir_perm.clone();
    readonly_dir_perm.set_readonly(true);

    std::fs::set_permissions(&workspace_root, readonly_dir_perm)?;
    let result = ws
        .check_out(repo.op_id().clone(), None, &commit2)
        .block_on();
    std::fs::set_permissions(&workspace_root, writable_dir_perm)?;

    // TODO: find a way to trigger the error on Windows
    if !cfg!(windows) {
        assert_matches!(
            result,
            Err(CheckoutError::Other { message, .. }) if message.contains("Failed to remove")
        );
    }
    Ok(())
}

#[test]
fn test_check_out_existing_file_replaced_with_directory() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let file_path = repo_path("file");
    let tree1 = create_tree(repo, &[(file_path, "0")]);
    let tree2 = create_tree(repo, &[(file_path, "1")]);
    let commit1 = commit_with_tree(repo.store(), tree1);
    let commit2 = commit_with_tree(repo.store(), tree2);

    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit1)
        .block_on()?;

    std::fs::remove_file(file_path.to_fs_path_unchecked(&workspace_root))?;
    std::fs::create_dir(file_path.to_fs_path_unchecked(&workspace_root))?;

    // Checkout doesn't fail, but the file should be skipped.
    let stats = ws
        .check_out(repo.op_id().clone(), None, &commit2)
        .block_on()?;
    assert_eq!(stats.skipped_files, 1);
    assert!(file_path.to_fs_path_unchecked(&workspace_root).is_dir());
    Ok(())
}

#[test]
fn test_check_out_existing_directory_symlink() -> TestResult {
    if !check_symlink_support()? {
        eprintln!("Skipping test because symlink isn't supported");
        return Ok(());
    }

    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    // Creates a symlink in working directory, and a tree that will add a file
    // under the symlinked directory.
    symlink_dir("..", workspace_root.join("parent"))?;

    // Test two file paths writing to the same directory to ensure that
    // any directory creation optimizations which depend on how
    // `parent/escaped1` behaved don't allow `parent/escaped2` to be
    // created
    let file_path1 = repo_path("parent/escaped1");
    let file_path2 = repo_path("parent/escaped2");
    let tree = create_tree(repo, &[(file_path1, "contents"), (file_path2, "contents")]);
    let commit = commit_with_tree(repo.store(), tree);

    // Checkout doesn't fail, but the file should be skipped.
    let ws = &mut test_workspace.workspace;
    let stats = ws
        .check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;
    assert_eq!(stats.skipped_files, 2);

    // Therefore, "../escaped*" paths shouldn't be created.
    assert!(!workspace_root.parent().unwrap().join("escaped1").exists());
    assert!(!workspace_root.parent().unwrap().join("escaped2").exists());
    Ok(())
}

#[test]
fn test_check_out_existing_directory_symlink_icase_fs() -> TestResult {
    if !check_symlink_support()? {
        eprintln!("Skipping test because symlink isn't supported");
        return Ok(());
    }

    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let is_icase_fs = check_icase_fs(&workspace_root);

    // Creates a symlink in working directory, and a tree that will add a file
    // under the symlinked directory.
    symlink_dir("..", workspace_root.join("parent"))?;

    let file_path1 = repo_path("PARENT/escaped1");
    let file_path2 = repo_path("PARENT/escaped2");
    let tree = create_tree(repo, &[(file_path1, "contents"), (file_path2, "contents")]);
    let commit = commit_with_tree(repo.store(), tree);

    // Checkout doesn't fail, but the file should be skipped on icase fs.
    let ws = &mut test_workspace.workspace;
    let stats = ws
        .check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;
    if is_icase_fs {
        assert_eq!(stats.skipped_files, 2);
    } else {
        assert_eq!(stats.skipped_files, 0);
    }

    // Therefore, "../escaped*" paths shouldn't be created.
    assert!(!workspace_root.parent().unwrap().join("escaped1").exists());
    assert!(!workspace_root.parent().unwrap().join("escaped2").exists());
    Ok(())
}

#[test_case(false; "symlink target does not exist")]
#[test_case(true; "symlink target exists")]
fn test_check_out_existing_file_symlink_icase_fs(victim_exists: bool) -> TestResult {
    if !check_symlink_support()? {
        eprintln!("Skipping test because symlink isn't supported");
        return Ok(());
    }

    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let is_icase_fs = check_icase_fs(&workspace_root);

    // Creates a symlink in working directory, and a tree that will overwrite
    // the symlink content.
    symlink_file(
        PathBuf::from_iter(["..", "pwned"]),
        workspace_root.join("parent"),
    )?;
    let victim_file_path = workspace_root.parent().unwrap().join("pwned");
    if victim_exists {
        std::fs::write(&victim_file_path, "old")?;
    }
    assert_eq!(workspace_root.join("parent").exists(), victim_exists);

    let file_path = repo_path("PARENT");
    let tree = create_tree(repo, &[(file_path, "bad")]);
    let commit = commit_with_tree(repo.store(), tree);

    // Checkout doesn't fail, but the file should be skipped on icase fs.
    let ws = &mut test_workspace.workspace;
    let stats = ws
        .check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;
    if is_icase_fs {
        assert_eq!(stats.skipped_files, 1);
    } else {
        assert_eq!(stats.skipped_files, 0);
    }

    // Therefore, "../pwned" shouldn't be updated.
    if victim_exists {
        assert_eq!(std::fs::read(&victim_file_path)?, b"old");
    } else {
        assert!(!victim_file_path.exists());
    }
    Ok(())
}

#[test]
fn test_check_out_file_removal_over_existing_directory_symlink() -> TestResult {
    if !check_symlink_support()? {
        eprintln!("Skipping test because symlink isn't supported");
        return Ok(());
    }

    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let file_path = repo_path("parent/escaped");
    let tree1 = create_tree(repo, &[(file_path, "contents")]);
    let tree2 = create_tree(repo, &[]);
    let commit1 = commit_with_tree(repo.store(), tree1);
    let commit2 = commit_with_tree(repo.store(), tree2);

    // Check out "parent/escaped".
    let ws = &mut test_workspace.workspace;
    ws.check_out(repo.op_id().clone(), None, &commit1)
        .block_on()?;

    // Pretend that "parent" was a symlink, which might be created by
    // e.g. checking out "PARENT" on case-insensitive fs. The file
    // "parent/escaped" would be skipped in that case.
    std::fs::remove_file(file_path.to_fs_path_unchecked(&workspace_root))?;
    std::fs::remove_dir(workspace_root.join("parent"))?;
    symlink_dir("..", workspace_root.join("parent"))?;
    let victim_file_path = workspace_root.parent().unwrap().join("escaped");
    std::fs::write(&victim_file_path, "")?;
    assert!(file_path.to_fs_path_unchecked(&workspace_root).exists());

    // Check out empty tree, which tries to remove "parent/escaped".
    let stats = ws
        .check_out(repo.op_id().clone(), None, &commit2)
        .block_on()?;
    assert_eq!(stats.skipped_files, 1);

    // "../escaped" shouldn't be removed.
    assert!(victim_file_path.exists());
    Ok(())
}

#[test_case(".git"; "reserved .git dir")]
#[test_case(".jj"; "reserved .jj dir")]
#[test_case("symlink"; "looped")]
#[test_case("unknown"; "dead")]
#[cfg_attr(windows, ignore = "Windows impl follows symlink")] // FIXME
fn test_check_out_symlink_unusual_target(link_target: &str) -> TestResult {
    if !check_symlink_support()? {
        eprintln!("Skipping test because symlink isn't supported");
        return Ok(());
    }

    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    std::fs::create_dir(workspace_root.join(".git"))?;

    let symlink_path = repo_path("symlink");
    let symlink_disk_path = symlink_path.to_fs_path_unchecked(&workspace_root);
    let tree1 = create_tree_with(repo, |builder| {
        builder.symlink(symlink_path, link_target);
    });
    let tree2 = create_tree(repo, &[]);
    let commit1 = commit_with_tree(repo.store(), tree1);
    let commit2 = commit_with_tree(repo.store(), tree2);

    // Check out tree containing symlink
    let ws = &mut test_workspace.workspace;
    let stats = ws
        .check_out(repo.op_id().clone(), None, &commit1)
        .block_on()?;
    assert_eq!(stats.added_files, 1);

    // Symlink should be created
    assert_eq!(symlink_disk_path.read_link()?.as_os_str(), link_target);

    // Check out empty tree
    let stats = ws
        .check_out(repo.op_id().clone(), None, &commit2)
        .block_on()?;
    assert_eq!(stats.removed_files, 1);

    // Symlink should be deleted
    assert_matches!(
        symlink_disk_path.symlink_metadata().map_err(|e| e.kind()),
        Err(io::ErrorKind::NotFound)
    );
    Ok(())
}

#[test_case("../pwned"; "escape from root")]
#[test_case("sub/../../pwned"; "escape from sub dir")]
fn test_check_out_malformed_file_path(file_path_str: &str) {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let file_path = repo_path(file_path_str);
    let tree = create_tree(repo, &[(file_path, "contents")]);
    let commit = commit_with_tree(repo.store(), tree);

    // Checkout should fail
    let ws = &mut test_workspace.workspace;
    let result = ws.check_out(repo.op_id().clone(), None, &commit).block_on();
    assert_matches!(result, Err(CheckoutError::InvalidRepoPath(_)));

    // Therefore, "pwned" file shouldn't be created.
    assert!(!workspace_root.join(file_path_str).exists());
    assert!(!workspace_root.parent().unwrap().join("pwned").exists());
}

#[test_case(r"sub\..\../pwned"; "path separator")]
#[test_case("d:/pwned"; "drive letter")]
fn test_check_out_malformed_file_path_windows(file_path_str: &str) {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    let file_path = repo_path(file_path_str);
    let tree = create_tree(repo, &[(file_path, "contents")]);
    let commit = commit_with_tree(repo.store(), tree);

    // Checkout should fail on Windows
    let ws = &mut test_workspace.workspace;
    let result = ws.check_out(repo.op_id().clone(), None, &commit).block_on();
    if cfg!(windows) {
        assert_matches!(result, Err(CheckoutError::InvalidRepoPath(_)));
    } else {
        assert_matches!(result, Ok(_));
    }

    // Therefore, "pwned" file shouldn't be created.
    if cfg!(windows) {
        assert!(!workspace_root.join(file_path_str).exists());
    }
    assert!(!workspace_root.parent().unwrap().join("pwned").exists());
}

#[test_case(".git"; "root .git file")]
#[test_case(".jj"; "root .jj file")]
#[test_case(".git/pwned"; "root .git dir")]
#[test_case(".jj/pwned"; "root .jj dir")]
#[test_case("sub/.git"; "sub .git file")]
#[test_case("sub/.jj"; "sub .jj file")]
#[test_case("sub/.git/pwned"; "sub .git dir")]
#[test_case("sub/.jj/pwned"; "sub .jj dir")]
fn test_check_out_reserved_file_path(file_path_str: &str) -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    std::fs::create_dir(workspace_root.join(".git"))?;

    let file_path = repo_path(file_path_str);
    let disk_path = file_path.to_fs_path_unchecked(&workspace_root);
    let tree1 = create_tree(repo, &[(file_path, "contents")]);
    let tree2 = create_tree(repo, &[]);
    let commit1 = commit_with_tree(repo.store(), tree1);
    let commit2 = commit_with_tree(repo.store(), tree2);

    // Checkout should fail.
    let ws = &mut test_workspace.workspace;
    let result = ws
        .check_out(repo.op_id().clone(), None, &commit1)
        .block_on();
    assert_matches!(result, Err(CheckoutError::ReservedPathComponent { .. }));

    // Therefore, "pwned" file shouldn't be created.
    if ![".git", ".jj"].contains(&file_path_str) {
        assert!(!disk_path.exists());
    }
    assert!(!workspace_root.join(".git").join("pwned").exists());
    assert!(!workspace_root.join(".jj").join("pwned").exists());
    assert!(!workspace_root.join("sub").join(".git").exists());
    assert!(!workspace_root.join("sub").join(".jj").exists());

    // Pretend that the checkout somehow succeeded.
    let mut locked_ws = ws.start_working_copy_mutation().block_on()?;
    locked_ws.locked_wc().reset(&commit1).block_on()?;
    locked_ws.finish(repo.op_id().clone()).block_on()?;
    if ![".git", ".jj"].contains(&file_path_str) {
        std::fs::create_dir_all(disk_path.parent().unwrap())?;
        std::fs::write(&disk_path, "")?;
    }

    // Check out empty tree, which tries to remove the file.
    let result = ws
        .check_out(repo.op_id().clone(), None, &commit2)
        .block_on();
    assert_matches!(result, Err(CheckoutError::ReservedPathComponent { .. }));

    // The existing file shouldn't be removed.
    assert!(disk_path.exists());
    Ok(())
}

#[test_case(".Git/pwned"; "root .git dir")]
#[test_case(".jJ/pwned"; "root .jj dir")]
#[test_case("sub/.GIt"; "sub .git file")]
#[test_case("sub/.JJ"; "sub .jj file")]
#[test_case("sub/.gIT/pwned"; "sub .git dir")]
#[test_case("sub/.Jj/pwned"; "sub .jj dir")]
fn test_check_out_reserved_file_path_icase_fs(file_path_str: &str) -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    std::fs::create_dir(workspace_root.join(".git"))?;
    let is_icase_fs = check_icase_fs(&workspace_root);

    let file_path = repo_path(file_path_str);
    let disk_path = file_path.to_fs_path_unchecked(&workspace_root);
    let tree1 = create_tree(repo, &[(file_path, "contents")]);
    let tree2 = create_tree(repo, &[]);
    let commit1 = commit_with_tree(repo.store(), tree1);
    let commit2 = commit_with_tree(repo.store(), tree2);

    // Checkout should fail on icase fs.
    let ws = &mut test_workspace.workspace;
    let result = ws
        .check_out(repo.op_id().clone(), None, &commit1)
        .block_on();
    if is_icase_fs {
        assert_matches!(result, Err(CheckoutError::ReservedPathComponent { .. }));
    } else {
        assert_matches!(result, Ok(_));
    }

    // Therefore, "pwned" file shouldn't be created.
    if is_icase_fs {
        assert!(!disk_path.exists());
    }
    assert!(!workspace_root.join(".git").join("pwned").exists());
    assert!(!workspace_root.join(".jj").join("pwned").exists());
    assert!(!workspace_root.join("sub").join(".git").exists());
    assert!(!workspace_root.join("sub").join(".jj").exists());

    // Pretend that the checkout somehow succeeded.
    let mut locked_ws = ws.start_working_copy_mutation().block_on()?;
    locked_ws.locked_wc().reset(&commit1).block_on()?;
    locked_ws.finish(repo.op_id().clone()).block_on()?;
    std::fs::create_dir_all(disk_path.parent().unwrap())?;
    std::fs::write(&disk_path, "")?;

    // Check out empty tree, which tries to remove the file.
    let result = ws
        .check_out(repo.op_id().clone(), None, &commit2)
        .block_on();
    if is_icase_fs {
        assert_matches!(result, Err(CheckoutError::ReservedPathComponent { .. }));
    } else {
        assert_matches!(result, Ok(_));
    }

    // The existing file shouldn't be removed on icase fs.
    if is_icase_fs {
        assert!(disk_path.exists());
    }
    Ok(())
}

// Here we don't test ignored characters exhaustively because our implementation
// isn't using deny list.
#[test_case("\u{200c}.git/pwned"; "root .git dir")]
#[test_case(".\u{200d}jj/pwned"; "root .jj dir")]
#[test_case("sub/.g\u{200c}it"; "sub .git file")]
#[test_case("sub/.jj\u{200d}"; "sub .jj file")]
#[test_case("sub/.gi\u{200e}t/pwned"; "sub .git dir")]
#[test_case("sub/.jj\u{200f}/pwned"; "sub .jj dir")]
fn test_check_out_reserved_file_path_hfs_plus(file_path_str: &str) -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    std::fs::create_dir(workspace_root.join(".git"))?;
    let is_hfs_plus = check_hfs_plus(&workspace_root);

    let file_path = repo_path(file_path_str);
    let disk_path = file_path.to_fs_path_unchecked(&workspace_root);
    let tree1 = create_tree(repo, &[(file_path, "contents")]);
    let tree2 = create_tree(repo, &[]);
    let commit1 = commit_with_tree(repo.store(), tree1);
    let commit2 = commit_with_tree(repo.store(), tree2);

    // Checkout should fail on HFS+-like fs.
    let ws = &mut test_workspace.workspace;
    let result = ws
        .check_out(repo.op_id().clone(), None, &commit1)
        .block_on();
    if is_hfs_plus {
        assert_matches!(result, Err(CheckoutError::ReservedPathComponent { .. }));
    } else {
        assert_matches!(result, Ok(_));
    }

    // Therefore, "pwned" file shouldn't be created.
    if is_hfs_plus {
        assert!(!disk_path.exists());
    }
    assert!(!workspace_root.join(".git").join("pwned").exists());
    assert!(!workspace_root.join(".jj").join("pwned").exists());
    assert!(!workspace_root.join("sub").join(".git").exists());
    assert!(!workspace_root.join("sub").join(".jj").exists());

    // Pretend that the checkout somehow succeeded.
    let mut locked_ws = ws.start_working_copy_mutation().block_on()?;
    locked_ws.locked_wc().reset(&commit1).block_on()?;
    locked_ws.finish(repo.op_id().clone()).block_on()?;
    std::fs::create_dir_all(disk_path.parent().unwrap())?;
    std::fs::write(&disk_path, "")?;

    // Check out empty tree, which tries to remove the file.
    let result = ws
        .check_out(repo.op_id().clone(), None, &commit2)
        .block_on();
    if is_hfs_plus {
        assert_matches!(result, Err(CheckoutError::ReservedPathComponent { .. }));
    } else {
        assert_matches!(result, Ok(_));
    }

    // The existing file shouldn't be removed on HFS+-like fs.
    if is_hfs_plus {
        assert!(disk_path.exists());
    }
    Ok(())
}

#[test_case(".git/pwned", &["GIT~1/pwned", "GI2837~1/pwned"]; "root .git dir short name")]
#[test_case(".jj/pwned", &["JJ~1/pwned", "JJ2E09~1/pwned"]; "root .jj dir short name")]
#[test_case(".git/pwned", &[".GIT./pwned"]; "root .git dir trailing dots")]
#[test_case(".jj/pwned", &[".JJ../pwned"]; "root .jj dir trailing dots")]
#[test_case("sub/.git", &["sub/.GIT.."]; "sub .git file trailing dots")]
#[test_case("sub/.jj", &["sub/.JJ."]; "sub .jj file trailing dots")]
// TODO: Add more weird patterns?
// - https://en.wikipedia.org/wiki/8.3_filename
// - See is_ntfs_dotgit() of Git and pathauditor of Mercurial
fn test_check_out_reserved_file_path_vfat(
    vfat_path_str: &str,
    file_path_strs: &[&str],
) -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    std::fs::create_dir(workspace_root.join(".git"))?;
    let is_vfat = check_vfat(&workspace_root);

    let vfat_disk_path = workspace_root.join(vfat_path_str);
    let file_paths = file_path_strs.iter().map(|&s| repo_path(s)).collect_vec();
    let tree1 = create_tree_with(repo, |builder| {
        for path in file_paths {
            builder.file(path, "contents");
        }
    });
    let tree2 = create_tree(repo, &[]);
    let commit1 = commit_with_tree(repo.store(), tree1);
    let commit2 = commit_with_tree(repo.store(), tree2);

    // Checkout should fail on VFAT-like fs.
    let ws = &mut test_workspace.workspace;
    let result = ws
        .check_out(repo.op_id().clone(), None, &commit1)
        .block_on();
    if is_vfat {
        assert_matches!(result, Err(CheckoutError::ReservedPathComponent { .. }));
    } else {
        assert_matches!(result, Ok(_));
    }

    // Therefore, "pwned" file shouldn't be created.
    if is_vfat {
        assert!(!vfat_disk_path.exists());
    }
    assert!(!workspace_root.join(".git").join("pwned").exists());
    assert!(!workspace_root.join(".jj").join("pwned").exists());
    assert!(!workspace_root.join("sub").join(".git").exists());
    assert!(!workspace_root.join("sub").join(".jj").exists());

    // Pretend that the checkout somehow succeeded.
    let mut locked_ws = ws.start_working_copy_mutation().block_on()?;
    locked_ws.locked_wc().reset(&commit1).block_on()?;
    locked_ws.finish(repo.op_id().clone()).block_on()?;
    if is_vfat {
        std::fs::create_dir_all(vfat_disk_path.parent().unwrap())?;
        std::fs::write(&vfat_disk_path, "")?;
    }

    // Check out empty tree, which tries to remove the file.
    let result = ws
        .check_out(repo.op_id().clone(), None, &commit2)
        .block_on();
    if is_vfat {
        assert_matches!(result, Err(CheckoutError::ReservedPathComponent { .. }));
    } else {
        assert_matches!(result, Ok(_));
    }

    // The existing file shouldn't be removed on VFAT-like fs.
    if is_vfat {
        assert!(vfat_disk_path.exists());
    }
    Ok(())
}

#[test_case(".git"; "root .git file")]
#[test_case(".git/pwned"; "root .git dir")]
fn test_check_out_reserved_file_path_dot_git_symlink(file_path_str: &str) -> TestResult {
    if !check_symlink_support()? {
        eprintln!("Skipping test because symlink isn't supported");
        return Ok(());
    }

    let mut test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();

    // Create symlink .git -> ../git-repo
    let git_repo_dir = test_workspace.env.root().join("git-repo");
    let dot_git_path = workspace_root.join(".git");
    std::fs::create_dir(&git_repo_dir)?;
    symlink_dir(&git_repo_dir, &dot_git_path)?;
    assert!(dot_git_path.exists());

    let file_path = repo_path(file_path_str);
    let disk_path = file_path.to_fs_path_unchecked(&workspace_root);
    let tree1 = create_tree(repo, &[(file_path, "contents")]);
    let tree2 = create_tree(repo, &[]);
    let commit1 = commit_with_tree(repo.store(), tree1);
    let commit2 = commit_with_tree(repo.store(), tree2);

    // Checkout should fail.
    let ws = &mut test_workspace.workspace;
    let result = ws
        .check_out(repo.op_id().clone(), None, &commit1)
        .block_on();
    assert_matches!(result, Err(CheckoutError::ReservedPathComponent { .. }));

    // Therefore, "pwned" file shouldn't be created.
    assert!(!git_repo_dir.join("pwned").exists());
    assert!(!dot_git_path.join("pwned").exists());

    // Pretend that the checkout somehow succeeded.
    let mut locked_ws = ws.start_working_copy_mutation().block_on()?;
    locked_ws.locked_wc().reset(&commit1).block_on()?;
    locked_ws.finish(repo.op_id().clone()).block_on()?;
    if file_path_str != ".git" {
        std::fs::write(&disk_path, "")?;
    }

    // Check out empty tree, which tries to remove the file.
    let result = ws
        .check_out(repo.op_id().clone(), None, &commit2)
        .block_on();
    assert_matches!(result, Err(CheckoutError::ReservedPathComponent { .. }));

    // The existing file shouldn't be removed.
    assert!(disk_path.exists());
    Ok(())
}

#[test]
fn test_replace_fsmonitor_settings() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let repo = test_workspace.repo.clone();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let modified_path = repo_path("modified");
    let deleted_path = repo_path("deleted");
    let unreported_path = repo_path("unreported");
    let added_path = repo_path("nested/added");
    for path in [modified_path, deleted_path, unreported_path] {
        testutils::write_working_copy_file(&workspace_root, path, "old\n");
    }
    test_workspace.snapshot()?;
    testutils::write_working_copy_file(&workspace_root, modified_path, "modified\n");
    std::fs::remove_file(deleted_path.to_fs_path(&workspace_root)?)?;
    testutils::write_working_copy_file(&workspace_root, unreported_path, "unreported change\n");
    testutils::write_working_copy_file(&workspace_root, added_path, "added\n");

    let injected_settings = FsmonitorSettings::Test {
        changed_files: [modified_path, deleted_path, added_path]
            .map(|path| path.to_fs_path_unchecked(Path::new("")))
            .to_vec(),
    };
    let mut locked_wc = test_workspace
        .workspace
        .working_copy()
        .start_mutation()
        .block_on()?;
    let old_settings = locked_wc
        .downcast_mut::<LockedLocalWorkingCopy>()
        .unwrap()
        .replace_fsmonitor_settings(injected_settings.clone());
    assert_eq!(old_settings, FsmonitorSettings::None);

    // The already-loaded tree state must use the injected list for additions,
    // modifications, and deletions, leaving unreported changes untouched.
    let expected_tree = create_tree_with_placeholder_copy_ids(
        &repo,
        &[
            (modified_path, "modified\n"),
            (unreported_path, "old\n"),
            (added_path, "added\n"),
        ],
    );
    let (tree, _) = locked_wc.snapshot(&empty_snapshot_options()).block_on()?;
    assert_tree_eq!(tree, expected_tree);

    // Starting another mutation reloads the tree state from the working copy's
    // settings, which must also retain the injected monitor.
    let wc = locked_wc.finish(repo.op_id().clone()).block_on()?;
    let mut locked_wc = wc.start_mutation().block_on()?;
    let (tree, _) = locked_wc.snapshot(&empty_snapshot_options()).block_on()?;
    assert_tree_eq!(tree, expected_tree);

    let replaced_settings = locked_wc
        .downcast_mut::<LockedLocalWorkingCopy>()
        .unwrap()
        .replace_fsmonitor_settings(old_settings);
    assert_eq!(replaced_settings, injected_settings);

    // Restoring the previous monitor resumes full scanning and picks up the
    // change omitted from the injected list.
    let expected_tree = create_tree_with_placeholder_copy_ids(
        &repo,
        &[
            (modified_path, "modified\n"),
            (unreported_path, "unreported change\n"),
            (added_path, "added\n"),
        ],
    );
    let (tree, _) = locked_wc.snapshot(&empty_snapshot_options()).block_on()?;
    assert_tree_eq!(tree, expected_tree);
    locked_wc.finish(repo.op_id().clone()).block_on()?;
    Ok(())
}

#[test]
fn test_fsmonitor() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;
    let workspace_root = test_repo.env.root().join("workspace");
    let state_path = test_repo.env.root().join("state");
    std::fs::create_dir(&workspace_root)?;
    std::fs::create_dir(&state_path)?;
    let tree_state_settings = TreeStateSettings::try_from_user_settings(repo.settings())?;
    TreeState::init(
        repo.store().clone(),
        workspace_root.clone(),
        state_path.clone(),
        &tree_state_settings,
    )?;
    // Seed the tree state with a clock from an earlier monitor query.
    let tree_state_path = state_path.join("tree_state");
    let old_watchman_clock = working_copy_proto::WatchmanClock {
        watchman_clock: Some(
            working_copy_proto::watchman_clock::WatchmanClock::StringClock("c:1:1".to_string()),
        ),
    };
    let mut proto =
        working_copy_proto::TreeState::decode(std::fs::read(&tree_state_path)?.as_slice())?;
    proto.watchman_clock = Some(old_watchman_clock.clone());
    std::fs::write(&tree_state_path, proto.encode_to_vec())?;

    let foo_path = repo_path("foo");
    let bar_path = repo_path("bar");
    let nested_path = repo_path("path/to/nested");
    testutils::write_working_copy_file(&workspace_root, foo_path, "foo\n");
    testutils::write_working_copy_file(&workspace_root, bar_path, "bar\n");
    testutils::write_working_copy_file(&workspace_root, nested_path, "nested\n");

    let ignored_path = repo_path("path/to/ignored");
    let gitignore_path = repo_path("path/.gitignore");
    testutils::write_working_copy_file(&workspace_root, ignored_path, "ignored\n");
    testutils::write_working_copy_file(&workspace_root, gitignore_path, "to/ignored\n");

    let snapshot = |paths: &[&RepoPath]| {
        let changed_files = paths
            .iter()
            .map(|p| p.to_fs_path_unchecked(Path::new("")))
            .collect();
        let settings = TreeStateSettings {
            fsmonitor_settings: FsmonitorSettings::Test { changed_files },
            ..tree_state_settings.clone()
        };
        let mut tree_state = TreeState::load(
            repo.store().clone(),
            workspace_root.clone(),
            state_path.clone(),
            &settings,
        )
        .unwrap();
        let (is_dirty, _) = tree_state
            .snapshot(&empty_snapshot_options())
            .block_on()
            .unwrap();
        (is_dirty, tree_state)
    };

    let (is_dirty, mut tree_state) = snapshot(&[]);
    // An empty response should not require saving the tree state.
    assert!(!is_dirty);
    assert_tree_eq!(*tree_state.current_tree(), repo.store().empty_merged_tree());
    // Saving explicitly verifies that the in-memory clock was retained.
    tree_state.save()?;
    let proto = working_copy_proto::TreeState::decode(std::fs::read(&tree_state_path)?.as_slice())?;
    assert_eq!(proto.watchman_clock, Some(old_watchman_clock));

    let (_, tree_state) = snapshot(&[foo_path]);
    insta::assert_snapshot!(testutils::dump_tree(tree_state.current_tree()), @r#"
    merged tree (sides: 1)
      tree 2a5341b103917cfdb48a
        file "foo" (e99c2057c15160add351): "foo\n"
    "#);

    let (_, mut tree_state) = snapshot(&[foo_path, bar_path, nested_path, ignored_path]);
    insta::assert_snapshot!(testutils::dump_tree(tree_state.current_tree()), @r#"
    merged tree (sides: 1)
      tree 1c5c336421714b1df7bb
        file "bar" (94cc973e7e1aefb7eff6): "bar\n"
        file "foo" (e99c2057c15160add351): "foo\n"
        file "path/to/nested" (6209060941cd770c8d46): "nested\n"
    "#);
    tree_state.save()?;

    testutils::write_working_copy_file(&workspace_root, foo_path, "updated foo\n");
    testutils::write_working_copy_file(&workspace_root, bar_path, "updated bar\n");
    let (_, tree_state) = snapshot(&[foo_path]);
    insta::assert_snapshot!(testutils::dump_tree(tree_state.current_tree()), @r#"
    merged tree (sides: 1)
      tree f653dfa18d0b025bdb9e
        file "bar" (94cc973e7e1aefb7eff6): "bar\n"
        file "foo" (e0fbd106147cc04ccd05): "updated foo\n"
        file "path/to/nested" (6209060941cd770c8d46): "nested\n"
    "#);

    std::fs::remove_file(foo_path.to_fs_path_unchecked(&workspace_root))?;
    let (_, mut tree_state) = snapshot(&[foo_path]);
    insta::assert_snapshot!(testutils::dump_tree(tree_state.current_tree()), @r#"
    merged tree (sides: 1)
      tree b7416fc248a038b920c3
        file "bar" (94cc973e7e1aefb7eff6): "bar\n"
        file "path/to/nested" (6209060941cd770c8d46): "nested\n"
    "#);
    tree_state.save()?;
    Ok(())
}

#[test]
fn track_ignored_with_flag_and_fsmonitor() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;
    let workspace_root = test_repo.env.root().join("workspace");
    let state_path = test_repo.env.root().join("state");
    std::fs::create_dir(&workspace_root)?;
    std::fs::create_dir(&state_path)?;
    let tree_state_settings = TreeStateSettings::try_from_user_settings(repo.settings())?;
    TreeState::init(
        repo.store().clone(),
        workspace_root.clone(),
        state_path.clone(),
        &tree_state_settings,
    )?;

    let ignored_path = repo_path("file.ignored");
    let gitignore_path = repo_path(".gitignore");
    testutils::write_working_copy_file(&workspace_root, ignored_path, "contents\n");
    testutils::write_working_copy_file(&workspace_root, gitignore_path, "*.ignored\n");

    let snapshot = |paths: &[&RepoPath], matcher: Option<&FilesMatcher>| {
        let changed_files = paths
            .iter()
            .map(|p| p.to_fs_path_unchecked(Path::new("")))
            .collect();
        let settings = TreeStateSettings {
            fsmonitor_settings: FsmonitorSettings::Test { changed_files },
            ..tree_state_settings.clone()
        };
        let mut tree_state = TreeState::load(
            repo.store().clone(),
            workspace_root.clone(),
            state_path.clone(),
            &settings,
        )
        .unwrap();
        let mut options = empty_snapshot_options();
        if let Some(matcher) = matcher {
            options.force_tracking_matcher = matcher;
        }
        tree_state.snapshot(&options).block_on().unwrap();
        tree_state.save().unwrap();
        tree_state
    };

    let tree_state = snapshot(&[], None);
    assert_tree_eq!(*tree_state.current_tree(), repo.store().empty_merged_tree());

    let tree_state = snapshot(&[ignored_path], None);
    assert_tree_eq!(*tree_state.current_tree(), repo.store().empty_merged_tree());

    // Simulate `jj file track --include-ignored`.
    let force_tracking_matcher = FilesMatcher::new([ignored_path]);
    let tree_state = snapshot(&[], Some(&force_tracking_matcher));

    let expected_tree =
        create_tree_with_placeholder_copy_ids(repo, &[(ignored_path, "contents\n")]);
    assert_tree_eq!(*tree_state.current_tree(), expected_tree);
    Ok(())
}

#[test]
fn fsmonitor_gitignore_rescan_subtree() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;
    let workspace_root = test_repo.env.root().join("workspace");
    let state_path = test_repo.env.root().join("state");
    std::fs::create_dir(&workspace_root)?;
    std::fs::create_dir(&state_path)?;
    let tree_state_settings = TreeStateSettings::try_from_user_settings(repo.settings())?;
    TreeState::init(
        repo.store().clone(),
        workspace_root.clone(),
        state_path.clone(),
        &tree_state_settings,
    )?;

    let ignored_path = repo_path("file.ignored");
    let gitignore_path = repo_path(".gitignore");
    testutils::write_working_copy_file(&workspace_root, ignored_path, "contents\n");
    testutils::write_working_copy_file(&workspace_root, gitignore_path, "*.ignored\n");

    let snapshot = |paths: &[&RepoPath]| {
        let changed_files = paths
            .iter()
            .map(|p| p.to_fs_path_unchecked(Path::new("")))
            .collect();
        let settings = TreeStateSettings {
            fsmonitor_settings: FsmonitorSettings::Test { changed_files },
            ..tree_state_settings.clone()
        };
        let mut tree_state = TreeState::load(
            repo.store().clone(),
            workspace_root.clone(),
            state_path.clone(),
            &settings,
        )
        .unwrap();
        tree_state
            .snapshot(&empty_snapshot_options())
            .block_on()
            .unwrap();
        tree_state.save().unwrap();
        tree_state
    };

    let tree_state = snapshot(&[gitignore_path, ignored_path]);
    let expected_tree =
        create_tree_with_placeholder_copy_ids(repo, &[(gitignore_path, "*.ignored\n")]);
    assert_tree_eq!(*tree_state.current_tree(), expected_tree);

    testutils::write_working_copy_file(&workspace_root, gitignore_path, "");
    let tree_state = snapshot(&[gitignore_path]);
    let expected_tree = create_tree_with_placeholder_copy_ids(
        repo,
        &[(gitignore_path, ""), (ignored_path, "contents\n")],
    );
    assert_tree_eq!(*tree_state.current_tree(), expected_tree);
    Ok(())
}

#[test]
fn test_fsmonitor_checkout_skips_files() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;
    let workspace_root = test_repo.env.root().join("workspace");
    let state_path = test_repo.env.root().join("state");
    std::fs::create_dir(&workspace_root)?;
    std::fs::create_dir(&state_path)?;
    // Our test fsmonitor doesn't report any changes, similar to a real
    // fsmonitor when nothing has changed since the last snapshot.
    let tree_state_settings = TreeStateSettings {
        fsmonitor_settings: FsmonitorSettings::Test {
            changed_files: vec![],
        },
        ..TreeStateSettings::try_from_user_settings(repo.settings())?
    };
    let mut tree_state = TreeState::init(
        repo.store().clone(),
        workspace_root.clone(),
        state_path.clone(),
        &tree_state_settings,
    )?;

    let file_path = repo_path("file");
    let sparse_path = repo_path("sparse/file");
    let replaced_path = repo_path("replaced");
    let tree1 = create_tree(repo, &[(replaced_path, "old\n")]);
    let tree2 = create_tree(repo, &[(file_path, "new\n"), (sparse_path, "new\n")]);
    tree_state
        .set_sparse_patterns(vec![file_path.to_owned(), replaced_path.to_owned()])
        .block_on()?;
    tree_state.check_out(&tree1).block_on()?;

    // Write out something else at each path, so that jj is forced to skip it
    // during checkout. At the end of this next block:
    //
    // * `file` already exists, and its contents differ from the ones in `tree2`.
    //   jj doesn't overwrite it.
    // * `replaced` has been turned from a file to a directory. `tree2` doesn't
    //   have `replaced`, so jj tries to delete the file that `tree1` had there,
    //   but it won't delete a directory.
    // * `sparse/file` also has different contents, but it isn't in the sparse
    //   patterns yet, so this checkout ignores it. `set_sparse_patterns` below
    //   adds it. jj then tries to write the file, and skips it because it
    //   already exists.
    testutils::write_working_copy_file(&workspace_root, file_path, "existing\n");
    testutils::write_working_copy_file(&workspace_root, sparse_path, "existing\n");
    std::fs::remove_file(replaced_path.to_fs_path_unchecked(&workspace_root))?;
    std::fs::create_dir(replaced_path.to_fs_path_unchecked(&workspace_root))?;

    let stats = tree_state.check_out(&tree2).block_on()?;
    assert_eq!(
        stats.skipped_files, 2,
        "file and replaced should be skipped"
    );
    tree_state.save()?;

    let mut tree_state = TreeState::load(
        repo.store().clone(),
        workspace_root.clone(),
        state_path,
        &tree_state_settings,
    )?;
    tree_state.snapshot(&empty_snapshot_options()).block_on()?;
    let expected_tree = create_tree(repo, &[(file_path, "existing\n"), (sparse_path, "new\n")]);
    assert_tree_eq!(*tree_state.current_tree(), expected_tree);

    let stats = tree_state
        .set_sparse_patterns(vec![RepoPathBuf::root()])
        .block_on()?;
    assert_eq!(stats.skipped_files, 1);
    tree_state.snapshot(&empty_snapshot_options()).block_on()?;
    let expected_tree = create_tree(
        repo,
        &[(file_path, "existing\n"), (sparse_path, "existing\n")],
    );
    assert_tree_eq!(*tree_state.current_tree(), expected_tree);

    // With the snapshot above, jj has read both files, so it can start relying
    // on the fsmonitor again. The fsmonitor doesn't report this write, so it
    // shouldn't be visible to the snapshot.
    testutils::write_working_copy_file(&workspace_root, file_path, "not listed\n");
    tree_state.snapshot(&empty_snapshot_options()).block_on()?;
    assert_tree_eq!(*tree_state.current_tree(), expected_tree);
    Ok(())
}

#[test]
fn test_fsmonitor_reset_rechecks_files() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;
    let workspace_root = test_repo.env.root().join("workspace");
    let state_path = test_repo.env.root().join("state");
    std::fs::create_dir(&workspace_root)?;
    std::fs::create_dir(&state_path)?;
    let tree_state_settings = TreeStateSettings {
        fsmonitor_settings: FsmonitorSettings::Test {
            changed_files: vec![],
        },
        ..TreeStateSettings::try_from_user_settings(repo.settings())?
    };
    let mut tree_state = TreeState::init(
        repo.store().clone(),
        workspace_root,
        state_path,
        &tree_state_settings,
    )?;

    // Also test executable and symlink files -- we must detect those as needs
    // rechecking too.
    let file_path = repo_path("file");
    let executable_path = repo_path("executable");
    let symlink_path = repo_path("symlink");
    let tree1 = create_tree_with(repo, |builder| {
        builder.file(file_path, "old\n");
        builder.file(executable_path, "old\n").executable(true);
        builder.symlink(symlink_path, "old");
    });
    let tree2 = create_tree_with(repo, |builder| {
        builder.file(file_path, "new\n");
        builder.file(executable_path, "new\n").executable(true);
        builder.symlink(symlink_path, "new");
    });
    tree_state.check_out(&tree2).block_on()?;

    // If a user runs `git reset --mixed` in a colocated repo, the next jj
    // command makes this call. It switches to `tree1`, but the files on disk
    // still have the contents from `tree2`.
    tree_state.reset(&tree1).block_on()?;
    assert_tree_eq!(*tree_state.current_tree(), tree1);
    tree_state.snapshot(&empty_snapshot_options()).block_on()?;
    assert_tree_eq!(*tree_state.current_tree(), tree2);
    Ok(())
}

#[test]
fn test_snapshot_max_new_file_size() -> TestResult {
    let mut test_workspace = TestWorkspace::init();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let small_path = repo_path("small");
    let large_path = repo_path("large");
    let limit: usize = 1024;
    std::fs::write(
        small_path.to_fs_path_unchecked(&workspace_root),
        vec![0; limit],
    )?;
    let options = SnapshotOptions {
        max_new_file_size: limit as u64,
        ..empty_snapshot_options()
    };
    test_workspace
        .snapshot_with_options(&options)
        .expect("files exactly matching the size limit should succeed");
    std::fs::write(
        small_path.to_fs_path_unchecked(&workspace_root),
        vec![0; limit + 1],
    )?;
    let (old_tree, _stats) = test_workspace
        .snapshot_with_options(&options)
        .expect("existing files may grow beyond the size limit");

    // A new file of 1KiB + 1 bytes should be left untracked
    std::fs::write(
        large_path.to_fs_path_unchecked(&workspace_root),
        vec![0; limit + 1],
    )?;
    let (new_tree, stats) = test_workspace
        .snapshot_with_options(&options)
        .expect("snapshot should not fail because of new files beyond the size limit");
    assert_tree_eq!(new_tree, old_tree);
    assert_eq!(
        stats
            .untracked_paths
            .keys()
            .map(AsRef::as_ref)
            .collect_vec(),
        [large_path]
    );
    assert_matches!(
        stats.untracked_paths.values().next().unwrap(),
        UntrackedReason::FileTooLarge { size, .. } if *size == (limit as u64) + 1
    );

    // A file in sub directory should also be caught
    let sub_large_path = repo_path("sub/large");
    std::fs::create_dir(
        sub_large_path
            .parent()
            .unwrap()
            .to_fs_path_unchecked(&workspace_root),
    )?;
    std::fs::rename(
        large_path.to_fs_path_unchecked(&workspace_root),
        sub_large_path.to_fs_path_unchecked(&workspace_root),
    )?;
    let (new_tree, stats) = test_workspace
        .snapshot_with_options(&options)
        .expect("snapshot should not fail because of new files beyond the size limit");
    assert_tree_eq!(new_tree, old_tree);
    assert_eq!(
        stats
            .untracked_paths
            .keys()
            .map(AsRef::as_ref)
            .collect_vec(),
        [sub_large_path]
    );
    assert_matches!(
        stats.untracked_paths.values().next().unwrap(),
        UntrackedReason::FileTooLarge { .. }
    );
    Ok(())
}

#[test]
fn test_snapshot_symlink_use_forward_slash() -> TestResult {
    if !file_util::check_symlink_support()? {
        eprintln!("Symlink not supported. Skip the test.");
    }
    let mut test_workspace = TestWorkspace::init();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let target = repo_path("target/link/target.txt");
    let target_path = target.to_fs_path(&workspace_root)?;
    std::fs::create_dir_all(target_path.parent().unwrap())?;
    std::fs::write(&target_path, "a\n")?;
    let link = repo_path("link/link.txt");
    let link_path = link.to_fs_path(&workspace_root)?;
    let link_contents = "../target/link/target.txt";
    std::fs::create_dir_all(link_path.parent().unwrap())?;
    symlink_file(link_contents, link_path)?;

    let tree = test_workspace
        .snapshot()
        .expect("Snapshot with symlink should succeed.");
    let tree_value = tree
        .path_value(link)
        .block_on()
        .expect("Failed to retrieve the MergedTreeValue from the path.")
        .into_resolved()
        .expect("Shouldn't have conflicts.")
        .expect("The link path should exist.");
    let TreeValue::Symlink(symlink_id) = tree_value.clone() else {
        panic!(
            "Expect {} to be a symlink, but got {:?}",
            link.as_internal_file_string(),
            tree_value
        );
    };
    let actual_link_contents = test_workspace
        .repo
        .store()
        .read_symlink(link, &symlink_id)
        .block_on()?;

    assert!(
        !actual_link_contents.contains('\\'),
        r#"Expect the symlink in the Store to use "/" as the separator, but got {actual_link_contents}."#
    );
    Ok(())
}

fn is_verbatim_path(path: &Path) -> bool {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    prefix.kind().is_verbatim()
}

#[cfg(windows)]
fn absolute_path_to_verbatim_path(input: &Path) -> PathBuf {
    use std::ffi::OsString;
    use std::path::Prefix;

    use bstr::ByteSlice as _;

    assert!(input.is_absolute());
    let input = input.canonicalize().unwrap();

    let mut components = input.components();
    let Component::Prefix(prefix_component) = components.next().unwrap() else {
        panic!("target should be an absolute path after being canonicalized");
    };
    let mut verbatim_path = match prefix_component.kind() {
        // C: -> \\?\Global\C:
        // \\?\C: -> \\?\Global\C:
        //
        // Prefix the path with `Global`, so that when we read back the symlink, it's still a
        // verbatim path. The symlink to a `\\?\C:` prefixed path (e.g. `\\?\C:\file.txt`)
        // will be converted to a non-verbatim path (e.g. `C:\file.txt`) when calling
        // `read_link()`.
        Prefix::Disk(disk) | Prefix::VerbatimDisk(disk) => {
            let mut verbatim_prefix = OsString::from(r"\\?\Global\");
            verbatim_prefix.push([disk].to_os_str().unwrap());
            verbatim_prefix.push(":");
            verbatim_prefix
        }
        _ => panic!("Unsupported path: {}", input.display()),
    };
    verbatim_path.push(components.as_path().as_os_str());
    let verbatim_path = PathBuf::from(verbatim_path);
    assert!(is_verbatim_path(&verbatim_path));
    verbatim_path
}

#[test_case(|link, target| file_util::relative_path(link.parent().unwrap(), target); "relative")]
#[test_case(|_, target| {
    assert!(target.is_absolute());
    target.to_owned()
}; "absolute")]
#[cfg_attr(
    windows,
    test_case(|_, target: &Path| absolute_path_to_verbatim_path(target); "verbatim absolute")
)]
fn test_snapshot_and_update_valid_symlink(
    get_link_target: impl FnOnce(&Path, &Path) -> PathBuf,
) -> TestResult {
    if !file_util::check_symlink_support()? {
        eprintln!("Symlink not supported. Skip the test.");
    }
    let mut test_workspace = TestWorkspace::init();
    let workspace_root = test_workspace.workspace.workspace_root().to_owned();
    let target = repo_path("target/link/target.txt");
    let target_path = target.to_fs_path(&workspace_root)?;
    std::fs::create_dir_all(target_path.parent().unwrap())?;
    // Unique contents that it's unlikely that we match accidentally.
    let file_contents = b"18bHZD165T@C\n";
    std::fs::write(&target_path, file_contents)?;
    let link = repo_path("link/link.txt");
    let link_path = link.to_fs_path(&workspace_root)?;
    let link_contents = get_link_target(&link_path, &target_path);
    std::fs::create_dir_all(link_path.parent().unwrap())?;
    symlink_file(&link_contents, &link_path)?;
    std::fs::read_link(&link_path).expect("The symlink itself should exist.");
    assert_eq!(std::fs::read(&link_path)?, file_contents);
    assert_eq!(
        is_verbatim_path(&std::fs::read_link(&link_path)?),
        is_verbatim_path(&link_contents),
        "Make sure that when we test with a verbatim path, it's still a verbatim path in the \
         Store when snapshotting."
    );

    let tree = test_workspace
        .snapshot()
        .expect("Snapshot with symlink should succeed.");
    let commit = commit_with_tree(test_workspace.repo.store(), tree);

    // Checkout the root commit to clear the workspace.
    let mut locked_ws = test_workspace
        .workspace
        .start_working_copy_mutation()
        .block_on()?;
    let root_commit = test_workspace.repo.store().root_commit().block_on();
    locked_ws.locked_wc().check_out(&root_commit).block_on()?;
    locked_ws
        .finish(test_workspace.repo.op_id().clone())
        .block_on()?;

    assert!(!std::fs::exists(&link_path)?);
    assert!(std::fs::read_link(&link_path).is_err());

    // Checkout the original commit back.
    let mut locked_ws = test_workspace
        .workspace
        .start_working_copy_mutation()
        .block_on()?;
    locked_ws.locked_wc().check_out(&commit).block_on()?;
    locked_ws
        .finish(test_workspace.repo.op_id().clone())
        .block_on()?;

    let actual_target = std::fs::read_link(&link_path).expect("The symlink itself should exist.");
    let actual_contents = std::fs::read(&link_path).unwrap_or_else(|e| {
        panic!(
            "Failed to read from the symlink at {}, which points to {}: {e:?}",
            link_path.display(),
            actual_target.display()
        )
    });
    assert_eq!(actual_contents, file_contents);
    assert_eq!(
        is_verbatim_path(&std::fs::read_link(&link_path)?),
        is_verbatim_path(&link_contents),
        "When we checkout a symlink to a verbatim path, it should still point to a verbatim path."
    );
    Ok(())
}

#[test]
fn test_always_store_empty_tree() -> TestResult {
    let mut test_workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let git_backend = get_git_backend(test_workspace.repo.store())?;
    let git_repo = git_backend.git_repo();
    let empty_tree_id = gix::ObjectId::empty_tree(git_repo.object_hash());

    test_workspace.snapshot()?;

    let mut buf = Vec::new();
    // Use objects.find as it doesn't short-circuit when asked for the empty tree
    let (empty_tree, _) = git_repo
        .objects
        .find(&empty_tree_id, &mut buf)
        .expect("empty tree should be stored in the git repo");
    assert_eq!(empty_tree.kind, gix::objs::Kind::Tree);
    assert!(empty_tree.data.is_empty());
    Ok(())
}
