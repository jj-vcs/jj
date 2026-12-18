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

use std::assert_matches;
use std::thread;

use jj_core::backend::CopyId;
use jj_core::ref_name::WorkspaceName;
use jj_core::ref_name::WorkspaceNameBuf;
use jj_lib::default_backend_factories::default_working_copy_factory;
use jj_lib::default_backend_factories::default_workspace_loader_factory;
use jj_lib::repo::Repo as _;
use jj_lib::simple_backend::SimpleBackend;
use jj_lib::store_factories::StoreLoadError;
use jj_lib::workspace::Workspace;
use jj_lib::workspace::WorkspaceLoadError;
use pollster::FutureExt as _;
use testutils::TestEnvironment;
use testutils::TestResult;
use testutils::TestWorkspace;
use testutils::create_tree;
use testutils::create_tree_with;
use testutils::empty_snapshot_options;
use testutils::repo_path;

#[test]
fn test_load_bad_path() {
    let settings = testutils::user_settings();
    let test_env = TestEnvironment::init();
    let workspace_root = test_env.root().to_owned();
    // We haven't created a repo in the workspace_root, so it should fail to load.
    let result = test_env.load_workspace(&settings, &workspace_root);
    assert_matches!(
        result.err(),
        Some(WorkspaceLoadError::NoWorkspaceHere(root)) if root == workspace_root
    );
}

#[test]
fn test_init_additional_workspace() -> TestResult {
    let settings = testutils::user_settings();
    let test_workspace = TestWorkspace::init_with_settings(&settings);
    let workspace = &test_workspace.workspace;

    let ws2_name = WorkspaceNameBuf::from("ws2");
    let ws2_root = test_workspace.root_dir().join("ws2_root");
    std::fs::create_dir(&ws2_root)?;
    let (ws2, repo) = Workspace::init_workspace_with_existing_repo(
        &ws2_root,
        test_workspace.repo_path(),
        &test_workspace.repo,
        &*default_working_copy_factory(),
        ws2_name.clone(),
        Some(WorkspaceName::DEFAULT),
    )
    .block_on()?;
    // The operation is attributed to the workspace it was added from
    assert_eq!(
        repo.operation().metadata().workspace_name.as_deref(),
        Some(WorkspaceName::DEFAULT)
    );
    let wc_commit_id = repo.view().get_wc_commit_id(&ws2_name);
    assert_ne!(wc_commit_id, None);
    let wc_commit_id = wc_commit_id.unwrap();
    let wc_commit = repo.store().get_commit(wc_commit_id)?;
    assert_eq!(
        wc_commit.parent_ids(),
        vec![repo.store().root_commit_id().clone()]
    );
    assert_eq!(ws2.workspace_name(), &ws2_name);
    assert_eq!(
        *ws2.repo_path(),
        dunce::canonicalize(workspace.repo_path())?
    );
    assert_eq!(*ws2.workspace_root(), dunce::canonicalize(&ws2_root)?);

    let repo_file_path = ws2_root.join(".jj").join("repo");
    let repo_file_contents = std::fs::read(&repo_file_path)?;
    let stored_path = String::from_utf8(repo_file_contents)?;
    assert_eq!(stored_path, "../../repo/.jj/repo");

    let same_workspace = test_workspace.env.load_workspace(&settings, &ws2_root);
    assert!(same_workspace.is_ok());
    let same_workspace = same_workspace?;
    assert_eq!(same_workspace.workspace_name(), &ws2_name);
    assert_eq!(
        *same_workspace.repo_path(),
        dunce::canonicalize(workspace.repo_path())?
    );
    assert_eq!(same_workspace.workspace_root(), ws2.workspace_root());
    Ok(())
}

#[test]
fn test_adopt_additional_workspace() -> TestResult {
    let test_workspace = TestWorkspace::init();
    let repo = &test_workspace.repo;
    let unchanged_path = repo_path("unchanged");
    let modified_path = repo_path("modified");
    let added_path = repo_path("added");
    let tree = create_tree(repo, &[(unchanged_path, "a\n"), (modified_path, "b\n")]);
    // Write the commit without recording it in an operation
    let commit = repo
        .start_transaction()
        .repo_mut()
        .new_commit(vec![repo.store().root_commit_id().clone()], tree)
        .write()
        .block_on()?;

    let ws2_name = WorkspaceNameBuf::from("ws2");
    let ws2_root = test_workspace.root_dir().join("ws2_root");
    std::fs::create_dir(&ws2_root)?;
    std::fs::write(ws2_root.join("unchanged"), "a\n")?;
    std::fs::write(ws2_root.join("modified"), "changed\n")?;
    std::fs::write(ws2_root.join("added"), "c\n")?;
    let (mut ws2, repo) = Workspace::adopt_workspace_with_existing_repo(
        &ws2_root,
        test_workspace.repo_path(),
        repo,
        &*default_working_copy_factory(),
        ws2_name.clone(),
        None,
        &commit,
    )
    .block_on()?;
    assert_eq!(repo.view().get_wc_commit_id(&ws2_name), Some(commit.id()));
    assert_eq!(ws2.working_copy().operation_id(), repo.op_id());
    assert_eq!(ws2.working_copy().tree()?.tree_ids(), commit.tree_ids());

    // The files on disk are left alone
    assert_eq!(
        std::fs::read_to_string(ws2_root.join("modified"))?,
        "changed\n"
    );
    assert_eq!(std::fs::read_to_string(ws2_root.join("added"))?, "c\n");

    // Snapshotting picks up the differences from the commit
    let mut locked_ws = ws2.start_working_copy_mutation().block_on()?;
    let (snapshot_tree, _stats) = locked_ws
        .locked_wc()
        .snapshot(&empty_snapshot_options())
        .block_on()?;
    let expected_tree = create_tree_with(&repo, |builder| {
        builder.file(unchanged_path, "a\n");
        builder.file(modified_path, "changed\n");
        builder
            .file(added_path, "c\n")
            .copy_id(CopyId::placeholder());
    });
    assert_eq!(snapshot_tree.tree_ids(), expected_tree.tree_ids());
    Ok(())
}

#[test]
fn test_init_additional_workspace_absolute_path_compat() -> TestResult {
    let settings = testutils::user_settings();
    let test_workspace = TestWorkspace::init_with_settings(&settings);
    let workspace = &test_workspace.workspace;

    let ws2_name = WorkspaceNameBuf::from("ws2");
    let ws2_root = test_workspace.root_dir().join("ws2_root");
    std::fs::create_dir(&ws2_root)?;
    let (ws2, _repo) = Workspace::init_workspace_with_existing_repo(
        &ws2_root,
        test_workspace.repo_path(),
        &test_workspace.repo,
        &*default_working_copy_factory(),
        ws2_name.clone(),
        None,
    )
    .block_on()?;

    let repo_file_path = ws2_root.join(".jj").join("repo");
    let abs_repo_path = dunce::canonicalize(workspace.repo_path())?;
    std::fs::write(
        &repo_file_path,
        abs_repo_path.as_os_str().as_encoded_bytes(),
    )?;

    let same_workspace = test_workspace.env.load_workspace(&settings, &ws2_root);
    assert!(same_workspace.is_ok());
    let same_workspace = same_workspace?;
    assert_eq!(same_workspace.workspace_name(), &ws2_name);
    assert_eq!(*same_workspace.repo_path(), abs_repo_path);
    assert_eq!(same_workspace.workspace_root(), ws2.workspace_root());
    Ok(())
}

#[cfg(unix)]
#[test]
fn test_init_additional_workspace_non_utf8_path() -> TestResult {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    let settings = testutils::user_settings();
    let test_env = TestEnvironment::init();

    if testutils::check_strict_utf8_fs(test_env.root()) {
        eprintln!(
            "Skipping test \"test_init_additional_workspace_non_utf8_path\" due to strict UTF-8 \
             filesystem for path {:?}",
            test_env.root()
        );
        return Ok(());
    }

    let ws1_root = test_env.root().join(OsStr::from_bytes(b"ws1_root\xe0"));
    std::fs::create_dir(&ws1_root)?;
    let (ws1, repo) =
        Workspace::init_simple(&settings, &ws1_root, WorkspaceName::DEFAULT).block_on()?;

    let ws2_name = WorkspaceNameBuf::from("ws2");
    let ws2_root = test_env.root().join(OsStr::from_bytes(b"ws2_root\xe0"));
    std::fs::create_dir(&ws2_root)?;
    let (ws2, _repo) = Workspace::init_workspace_with_existing_repo(
        &ws2_root,
        ws1.repo_path(),
        &repo,
        &*default_working_copy_factory(),
        ws2_name.clone(),
        None,
    )
    .block_on()?;
    assert_eq!(ws2.workspace_name(), &ws2_name);
    assert_eq!(*ws2.repo_path(), dunce::canonicalize(ws1.repo_path())?);
    assert_eq!(*ws2.workspace_root(), dunce::canonicalize(&ws2_root)?);
    let same_workspace = test_env.load_workspace(&settings, &ws2_root);
    let same_workspace = same_workspace?;
    assert_eq!(same_workspace.workspace_name(), &ws2_name);
    assert_eq!(
        *same_workspace.repo_path(),
        dunce::canonicalize(ws1.repo_path())?
    );
    assert_eq!(same_workspace.workspace_root(), ws2.workspace_root());
    Ok(())
}

/// Test cross-thread access to a workspace, which requires it to be Send
#[test]
fn test_sendable() {
    let test_workspace = TestWorkspace::init();
    let root = test_workspace.workspace.workspace_root().to_owned();

    thread::spawn(move || {
        let shared_workspace = test_workspace.workspace;
        assert_eq!(shared_workspace.workspace_root(), &root);
    })
    .join()
    .unwrap();
}

#[test]
fn test_workspace_loader_commit_backend_type() -> TestResult {
    let settings = testutils::user_settings();
    let test_env = TestEnvironment::init();

    // Primary workspace returns its commit backend type.
    let ws1_root = test_env.root().join("ws1");
    std::fs::create_dir(&ws1_root)?;
    let (ws1, repo) =
        Workspace::init_simple(&settings, &ws1_root, WorkspaceName::DEFAULT).block_on()?;
    let loader = default_workspace_loader_factory().create(&ws1_root)?;
    assert_eq!(loader.get_commit_backend_type()?, SimpleBackend::NAME);

    // Secondary workspace resolves the shared repo's commit backend type.
    let ws2_root = test_env.root().join("ws2");
    std::fs::create_dir(&ws2_root)?;
    Workspace::init_workspace_with_existing_repo(
        &ws2_root,
        ws1.repo_path(),
        &repo,
        &*default_working_copy_factory(),
        WorkspaceNameBuf::from("ws2"),
        None,
    )
    .block_on()?;
    let ws2_loader = default_workspace_loader_factory().create(&ws2_root)?;
    assert_eq!(ws2_loader.get_commit_backend_type()?, SimpleBackend::NAME);

    // Missing store/type file returns a read error.
    std::fs::remove_file(ws1.repo_path().join("store").join("type"))?;
    assert_matches!(
        loader.get_commit_backend_type(),
        Err(StoreLoadError::ReadError {
            store: "commit",
            ..
        })
    );
    Ok(())
}
