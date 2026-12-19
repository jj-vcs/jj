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

use indoc::indoc;
use test_case::test_case;
use testutils::TestResult;
use testutils::git;

use crate::common::CommandOutput;
use crate::common::TestEnvironment;
use crate::common::TestWorkDir;

#[test]
fn test_workspaces_invalid_name() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let main_dir = test_env.work_dir("repo");

    // refuse to create, directory not created
    let output = main_dir.run_jj(["workspace", "add", "--name", "", "../secondary"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: New workspace name cannot be empty
    [EOF]
    [exit status: 1]
    ");
    assert!(!test_env.env_root().join("secondary").exists());

    // refuse to rename
    let output = main_dir.run_jj(["workspace", "rename", ""]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: New workspace name cannot be empty
    [EOF]
    [exit status: 1]
    ");
}

#[test]
fn test_workspaces_add_dot_dot() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let main_dir = test_env.work_dir("repo");

    let output = main_dir.run_jj(["workspace", "add", ".."]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: Cannot determine workspace name from destination path
    Hint: Use `--name` to specify a workspace name.
    [EOF]
    [exit status: 1]
    ");

    let output = main_dir.run_jj(["workspace", "add", "/"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: Cannot determine workspace name from destination path
    Hint: Use `--name` to specify a workspace name.
    [EOF]
    [exit status: 1]
    ");
}

#[test]
fn test_workspaces_invalid_revision() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    test_env.add_config(r"revsets.workspace-add = 'non-existent'");
    let main_dir = test_env.work_dir("main");

    let output = main_dir.run_jj(["workspace", "add", "../secondary"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: Revision `non-existent` doesn't exist
    Hint: Use `--revision` to specify parent revisions.
    [EOF]
    [exit status: 1]
    ");
    assert!(!test_env.env_root().join("secondary").exists());
}

/// Test adding a second and a third workspace
#[test]
fn test_workspaces_add_second_and_third_workspace() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();

    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    [EOF]
    ");

    let output = main_dir.run_jj(["workspace", "add", "--name", "second", "../secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "../secondary"
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: rzvqmyuk 42960ba4 (empty) (no description set)
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);

    // Can see the working-copy commit in each workspace in the log output. The "@"
    // node in the graph indicates the current workspace's working-copy commit.
    insta::assert_snapshot!(get_log_output(&main_dir), @r#"
    @  504e3d8c1bcd default@
    ○  7b22a8cbe888 "initial"
    │ ○  42960ba4ec00 second@
    ├─╯
    ◆  000000000000
    [EOF]
    "#);
    insta::assert_snapshot!(get_log_output(&secondary_dir), @r#"
    @  42960ba4ec00 second@
    │ ○  504e3d8c1bcd default@
    │ ○  7b22a8cbe888 "initial"
    ├─╯
    ◆  000000000000
    [EOF]
    "#);

    // Both workspaces show up when we list them
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    second: ../secondary rzvqmyuk 42960ba4 (empty) (no description set)
    [EOF]
    ");

    // Check that a workspace can be created in an existing empty directory
    main_dir.create_dir("../third");
    let output = main_dir.run_jj(["workspace", "add", "--name", "third", "../third"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "../third"
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: nuwvvtmy a5c05b8e (empty) (no description set)
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);

    // Duplicate names are not allowed, directory not created
    let output = main_dir.run_jj(["workspace", "add", "--name", "third", "../tertiary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    ------- stderr -------
    Error: Workspace named 'third' already exists
    [EOF]
    [exit status: 1]
    ");
    assert!(!test_env.env_root().join("tertiary").exists());
}

#[test]
fn test_git_worktree_adopt() {
    let test_env = TestEnvironment::default();
    test_env
        .run_jj_in(".", ["git", "init", "--colocate", "main"])
        .success();
    let main_dir = test_env.work_dir("main");
    let linked_dir = test_env.work_dir("linked");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();
    git::add_worktree(main_dir.root(), linked_dir.root(), Some("HEAD"));
    assert!(!linked_dir.root().join(".jj").exists());

    let output = linked_dir.run_jj(["git", "worktree", "adopt"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "."
    [EOF]
    "#);
    assert!(linked_dir.root().join(".jj").is_dir());

    // The adopted workspace's .jj directory must be excluded, or Git would
    // report it as untracked in the worktree.
    assert!(linked_dir.root().join(".jj/.gitignore").is_file());
    let linked_repo = git::open(linked_dir.root());
    insta::assert_debug_snapshot!(git::status(&linked_repo), @r#"
    [
        GitStatus {
            path: ".jj/.gitignore",
            status: Worktree(
                Ignored,
            ),
        },
        GitStatus {
            path: ".jj/repo",
            status: Worktree(
                Ignored,
            ),
        },
        GitStatus {
            path: ".jj/working_copy",
            status: Worktree(
                Ignored,
            ),
        },
    ]
    "#);

    let output = linked_dir.run_jj(["status"]);
    insta::assert_snapshot!(output, @r#"
    The working copy has no changes.
    Working copy  (@) : pmmvwywv 058f604d (empty) (no description set)
    Parent commit (@-): qpvuntsm 7b22a8cb initial
    [EOF]
    "#);

    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    linked: ../linked pmmvwywv 058f604d (empty) (no description set)
    [EOF]
    "#);
}

#[test]
fn test_git_worktree_adopt_from_subdirectory() {
    let test_env = TestEnvironment::default();
    test_env
        .run_jj_in(".", ["git", "init", "--colocate", "main"])
        .success();
    let main_dir = test_env.work_dir("main");
    let linked_dir = test_env.work_dir("linked");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();
    git::add_worktree(main_dir.root(), linked_dir.root(), Some("HEAD"));
    linked_dir.create_dir("subdir");

    let output = test_env.run_jj_in("linked/subdir", ["git", "worktree", "adopt"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in ".."
    [EOF]
    "#);
    assert!(linked_dir.root().join(".jj").is_dir());
}

#[test]
fn test_git_worktree_adopt_from_main_without_names() {
    let test_env = TestEnvironment::default();
    test_env
        .run_jj_in(".", ["git", "init", "--colocate", "main"])
        .success();
    let main_dir = test_env.work_dir("main");

    let output = main_dir.run_jj(["git", "worktree", "adopt"]);
    insta::assert_snapshot!(output, @r"
    ------- stderr -------
    Error: Not inside a linked Git worktree. Run this from within a Git worktree, or pass worktree names to adopt.
    [EOF]
    [exit status: 1]
    ");
}

#[test]
fn test_git_worktree_adopt_by_name() {
    let test_env = TestEnvironment::default();
    test_env
        .run_jj_in(".", ["git", "init", "--colocate", "main"])
        .success();
    let main_dir = test_env.work_dir("main");
    let linked_dir = test_env.work_dir("linked");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();
    git::add_worktree(main_dir.root(), linked_dir.root(), Some("HEAD"));

    let output = main_dir.run_jj(["git", "worktree", "adopt", "linked"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "../linked"
    [EOF]
    "#);
    assert!(linked_dir.root().join(".jj").is_dir());

    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    linked: ../linked pmmvwywv 058f604d (empty) (no description set)
    [EOF]
    "#);
}

#[test]
fn test_git_worktree_adopt_uses_current_directory_name() {
    let test_env = TestEnvironment::default();
    test_env
        .run_jj_in(".", ["git", "init", "--colocate", "main"])
        .success();
    let main_dir = test_env.work_dir("main");
    let original_dir = test_env.work_dir("original");
    let renamed_dir = test_env.work_dir("renamed");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();
    git::add_worktree(main_dir.root(), original_dir.root(), Some("HEAD"));
    let output = std::process::Command::new("git")
        .args(["worktree", "move"])
        .arg(original_dir.root())
        .arg(renamed_dir.root())
        .current_dir(main_dir.root())
        .output()
        .expect("git worktree move failed to spawn");
    assert!(
        output.status.success(),
        "git worktree move failed: {output:?}"
    );

    main_dir
        .run_jj(["git", "worktree", "adopt", "original"])
        .success();
    insta::assert_snapshot!(main_dir.run_jj(["workspace", "list"]).normalize_backslash(), @r#"
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    renamed: ../renamed pmmvwywv 058f604d (empty) (no description set)
    [EOF]
    "#);
}

#[test]
fn test_git_worktree_adopt_with_workspace_name() {
    let test_env = TestEnvironment::default();
    test_env
        .run_jj_in(".", ["git", "init", "--colocate", "main"])
        .success();
    let main_dir = test_env.work_dir("main");
    let linked_dir = test_env.work_dir("linked");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();
    git::add_worktree(main_dir.root(), linked_dir.root(), Some("HEAD"));

    main_dir
        .run_jj(["git", "worktree", "adopt", "--name", "custom", "linked"])
        .success();
    insta::assert_snapshot!(main_dir.run_jj(["workspace", "list"]).normalize_backslash(), @r#"
    custom: ../linked pmmvwywv 058f604d (empty) (no description set)
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    [EOF]
    "#);
}

#[test]
fn test_git_worktree_adopt_avoids_workspace_name_collision() {
    let test_env = TestEnvironment::default();
    test_env.add_config("git.colocate = true");
    test_env
        .run_jj_in(".", ["git", "init", "--colocate", "main"])
        .success();
    let main_dir = test_env.work_dir("main");
    let linked_dir = test_env.work_dir("linked");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();
    main_dir
        .run_jj(["workspace", "add", "--name", "linked", "../other"])
        .success();
    git::add_worktree(main_dir.root(), linked_dir.root(), Some("HEAD"));

    main_dir
        .run_jj(["git", "worktree", "adopt", "linked"])
        .success();
    insta::assert_snapshot!(main_dir.run_jj(["workspace", "list"]).normalize_backslash(), @r#"
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    linked: ../other pmmvwywv 337ba39f (empty) (no description set)
    linked-2: ../linked rzvqmyuk bcc858e1 (empty) (no description set)
    [EOF]
    "#);
}

#[test]
fn test_git_worktree_adopt_all() {
    let test_env = TestEnvironment::default();
    test_env
        .run_jj_in(".", ["git", "init", "--colocate", "main"])
        .success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();
    for name in ["wt-a", "wt-b"] {
        git::add_worktree(
            main_dir.root(),
            test_env.work_dir(name).root(),
            Some("HEAD"),
        );
    }

    let output = main_dir.run_jj(["git", "worktree", "adopt", "--all"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "../wt-a"
    Created workspace in "../wt-b"
    [EOF]
    "#);

    for name in ["wt-a", "wt-b"] {
        assert!(
            test_env
                .work_dir(name)
                .root()
                .join(".jj/.gitignore")
                .is_file(),
            "{name} should have a .jj/.gitignore"
        );
    }

    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    wt-a: ../wt-a pmmvwywv 058f604d (empty) (no description set)
    wt-b: ../wt-b wwtmlolk 09c2a7c4 (empty) (no description set)
    [EOF]
    "#);
}

#[test]
fn test_git_worktree_adopt_all_skips_existing() {
    let test_env = TestEnvironment::default();
    test_env
        .run_jj_in(".", ["git", "init", "--colocate", "main"])
        .success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();
    for name in ["wt-a", "wt-b"] {
        git::add_worktree(
            main_dir.root(),
            test_env.work_dir(name).root(),
            Some("HEAD"),
        );
    }

    main_dir
        .run_jj(["git", "worktree", "adopt", "wt-a"])
        .success();
    let output = main_dir.run_jj(["git", "worktree", "adopt", "--all"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "../wt-b"
    [EOF]
    "#);
}

#[test]
fn test_git_worktree_adopt_not_found() {
    let test_env = TestEnvironment::default();
    test_env
        .run_jj_in(".", ["git", "init", "--colocate", "main"])
        .success();
    let main_dir = test_env.work_dir("main");

    let output = main_dir.run_jj(["git", "worktree", "adopt", "nonexistent"]);
    insta::assert_snapshot!(output, @r"
    ------- stderr -------
    Error: Git worktree 'nonexistent' not found
    [EOF]
    [exit status: 1]
    ");
}

#[test]
fn test_git_worktree_adopt_already_exists() {
    let test_env = TestEnvironment::default();
    test_env
        .run_jj_in(".", ["git", "init", "--colocate", "main"])
        .success();
    let main_dir = test_env.work_dir("main");
    let linked_dir = test_env.work_dir("linked");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();
    git::add_worktree(main_dir.root(), linked_dir.root(), Some("HEAD"));

    main_dir
        .run_jj(["git", "worktree", "adopt", "linked"])
        .success();
    let output = main_dir.run_jj(["git", "worktree", "adopt", "linked"]);
    insta::assert_snapshot!(output, @r"
    ------- stderr -------
    Error: Git worktree 'linked' is already adopted as workspace 'linked'
    [EOF]
    [exit status: 1]
    ");
}

#[test]
fn test_git_worktree_adopt_all_none_found() {
    let test_env = TestEnvironment::default();
    test_env
        .run_jj_in(".", ["git", "init", "--colocate", "main"])
        .success();
    let main_dir = test_env.work_dir("main");

    let output = main_dir.run_jj(["git", "worktree", "adopt", "--all"]);
    insta::assert_snapshot!(output, @r"
    ------- stderr -------
    No unadopted Git worktrees found.
    [EOF]
    ");
}

#[test]
fn test_git_worktree_sync_adopts_all() {
    let test_env = TestEnvironment::default();
    test_env
        .run_jj_in(".", ["git", "init", "--colocate", "main"])
        .success();
    let main_dir = test_env.work_dir("main");
    let linked_dir = test_env.work_dir("linked");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();
    git::add_worktree(main_dir.root(), linked_dir.root(), Some("HEAD"));

    let output = main_dir.run_jj(["git", "worktree", "sync"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "../linked"
    [EOF]
    "#);
    assert!(linked_dir.root().join(".jj").is_dir());

    insta::assert_snapshot!(main_dir.run_jj(["git", "worktree", "sync"]), @"");
}

#[test]
fn test_git_worktree_auto_workspace() {
    let test_env = TestEnvironment::default();
    test_env.add_config("git.auto-sync-worktrees = true");
    test_env.add_config("git.colocate = true");
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let linked_dir = test_env.work_dir("linked");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();
    let output = std::process::Command::new("git")
        .args(["worktree", "add", "--detach"])
        .arg(linked_dir.root())
        .arg("HEAD")
        .current_dir(main_dir.root())
        .output()
        .expect("git worktree add failed to spawn");
    assert!(
        output.status.success(),
        "git worktree add failed with {}:
{}
{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!linked_dir.root().join(".jj").exists());

    let output = linked_dir.run_jj(["status"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    The working copy has no changes.
    Working copy  (@) : pmmvwywv 058f604d (empty) (no description set)
    Parent commit (@-): qpvuntsm 7b22a8cb initial
    [EOF]
    ------- stderr -------
    Created jj workspace for Git worktree at "$TEST_ENV/linked".
    [EOF]
    "#);
    assert!(linked_dir.root().join(".jj").is_dir());

    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    linked: ../linked pmmvwywv 058f604d (empty) (no description set)
    [EOF]
    "#);

    let output = std::process::Command::new("git")
        .args(["worktree", "remove", "--force"])
        .arg(linked_dir.root())
        .current_dir(main_dir.root())
        .output()
        .expect("git worktree remove failed to spawn");
    assert!(
        output.status.success(),
        "git worktree remove failed with {}:
{}
{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    [EOF]
    "#);
}

#[test]
fn test_git_worktree_custom_workspace_name_not_forgotten() {
    let test_env = TestEnvironment::default();
    test_env.add_config("git.auto-sync-worktrees = true");
    test_env.add_config("git.colocate = true");
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();
    main_dir
        .run_jj(["workspace", "add", "--name", "foo", "../bar"])
        .success();

    let output = main_dir.run_jj(["git", "worktree", "adopt", "bar"]);
    insta::assert_snapshot!(output, @r#"
    ------- stderr -------
    Error: Git worktree 'bar' is already adopted as workspace 'foo'
    [EOF]
    [exit status: 1]
    "#);
    main_dir.run_jj(["git", "worktree", "sync"]).success();

    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    foo: ../bar pmmvwywv 337ba39f (empty) (no description set)
    [EOF]
    "#);
}

#[test]
fn test_git_worktree_move_repairs_workspace_path() {
    let test_env = TestEnvironment::default();
    test_env.add_config("git.auto-sync-worktrees = true");
    test_env.add_config("git.colocate = true");
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");
    let moved_dir = test_env.work_dir("nested/moved");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();
    main_dir
        .run_jj(["workspace", "add", "../secondary"])
        .success();
    main_dir.create_dir("../nested");
    let output = std::process::Command::new("git")
        .args(["worktree", "move"])
        .arg(secondary_dir.root())
        .arg(moved_dir.root())
        .current_dir(main_dir.root())
        .output()
        .expect("git worktree move failed to spawn");
    assert!(
        output.status.success(),
        "git worktree move failed with {}:
{}
{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    secondary: ../nested/moved pmmvwywv 337ba39f (empty) (no description set)
    [EOF]
    "#);

    let output = moved_dir.run_jj(["status"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    The working copy has no changes.
    Working copy  (@) : pmmvwywv 337ba39f (empty) (no description set)
    Parent commit (@-): zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);
}

#[test]
fn test_git_worktree_sync_repairs_custom_workspace_path() {
    let test_env = TestEnvironment::default();
    test_env.add_config("git.colocate = true");
    test_env
        .run_jj_in(".", ["git", "init", "--colocate", "main"])
        .success();
    let main_dir = test_env.work_dir("main");
    let original_dir = test_env.work_dir("bar");
    let moved_dir = test_env.work_dir("nested/baz");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();
    main_dir
        .run_jj(["workspace", "add", "--name", "foo", "../bar"])
        .success();
    main_dir.create_dir("../nested");
    let output = std::process::Command::new("git")
        .args(["worktree", "move"])
        .arg(original_dir.root())
        .arg(moved_dir.root())
        .current_dir(main_dir.root())
        .output()
        .expect("git worktree move failed to spawn");
    assert!(
        output.status.success(),
        "git worktree move failed: {output:?}"
    );

    main_dir.run_jj(["git", "worktree", "sync"]).success();
    insta::assert_snapshot!(main_dir.run_jj(["workspace", "list"]).normalize_backslash(), @r#"
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    foo: ../nested/baz pmmvwywv 337ba39f (empty) (no description set)
    [EOF]
    "#);
    moved_dir.run_jj(["status"]).success();
}

#[test]
fn test_git_worktree_created_after_unborn_head() {
    let test_env = TestEnvironment::default();
    test_env.add_config("git.auto-sync-worktrees = true");
    test_env
        .run_jj_in(".", ["git", "init", "--colocate", "main"])
        .success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");
    let git_repo = git::open(main_dir.root());

    main_dir
        .run_jj(["workspace", "add", "../secondary"])
        .success();
    assert!(!secondary_dir.root().join(".git").exists());

    git::set_symbolic_reference(&git_repo, "HEAD", "refs/heads/master");
    git::add_commit(
        &git_repo,
        "refs/heads/master",
        "file",
        b"contents",
        "initial",
        &[],
    );

    let output = secondary_dir.run_jj(["status"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    Working copy changes:
    D file
    Working copy  (@) : kkmpptxz 7ab2fc04 (no description set)
    Parent commit (@-): slsumksp 97358f54 master | initial
    [EOF]
    ------- stderr -------
    Created Git worktree for the current workspace.
    Done importing changes from the underlying Git repo.
    [EOF]
    "#);
    assert!(secondary_dir.root().join(".git").is_file());
}

#[test]
fn test_workspaces_add_with_message() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();

    let output = main_dir.run_jj([
        "workspace",
        "add",
        "--name",
        "second",
        "-m",
        "add second workspace",
        "../secondary",
    ]);

    // Check that the newly created workspace has a description for the commit
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "../secondary"
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: pmmvwywv 5a4eac98 (empty) add second workspace
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);

    main_dir
        .run_jj([
            "workspace",
            "add",
            "--name",
            "third",
            "-m",
            "first message",
            "-m",
            "second message",
            "../tertiary",
        ])
        .success();

    // Check that multiple messages work as expected like with the "new" command
    let output = main_dir.run_jj(["log", "-r", "third@", "-Tdescription", "--no-graph"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    first message

    second message
    [EOF]
    ");

    // Test that adding workspace with no message has no trailers
    test_env.add_config(
        r#"[templates]
        commit_trailers = '"Signed-off-by: " ++ committer.email()'
        "#,
    );

    let output = main_dir.run_jj(["workspace", "add", "--name", "fourth", "../quaternary"]);

    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "../quaternary"
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: nppvrztz b9e9705d (empty) (no description set)
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);
}

/// Test how sparse patterns are inherited
#[test]
fn test_workspaces_sparse_patterns() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "ws1"]).success();
    let ws1_dir = test_env.work_dir("ws1");
    let ws2_dir = test_env.work_dir("ws2");
    let ws3_dir = test_env.work_dir("ws3");
    let ws4_dir = test_env.work_dir("ws4");
    let ws5_dir = test_env.work_dir("ws5");
    let ws6_dir = test_env.work_dir("ws6");

    ws1_dir
        .run_jj(["sparse", "set", "--clear", "--add=foo"])
        .success();
    ws1_dir.run_jj(["workspace", "add", "../ws2"]).success();
    let output = ws2_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"
    foo
    [EOF]
    ");
    ws2_dir.run_jj(["sparse", "set", "--add=bar"]).success();
    ws2_dir.run_jj(["workspace", "add", "../ws3"]).success();
    let output = ws3_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"
    bar
    foo
    [EOF]
    ");
    // --sparse-patterns behavior
    ws3_dir
        .run_jj(["workspace", "add", "--sparse-patterns=copy", "../ws4"])
        .success();
    let output = ws4_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"
    bar
    foo
    [EOF]
    ");
    ws3_dir
        .run_jj(["workspace", "add", "--sparse-patterns=full", "../ws5"])
        .success();
    let output = ws5_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"
    .
    [EOF]
    ");
    ws3_dir
        .run_jj(["workspace", "add", "--sparse-patterns=empty", "../ws6"])
        .success();
    let output = ws6_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"");
}

/// Test adding a second workspace while the current workspace is editing a
/// merge
#[test]
fn test_workspaces_add_second_workspace_on_merge() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.run_jj(["describe", "-m=left"]).success();
    main_dir.run_jj(["new", "@-", "-m=right"]).success();
    main_dir.run_jj(["new", "@-+", "-m=merge"]).success();

    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output, @"
    default (current): . zsuskuln 46ed31b6 (empty) merge
    [EOF]
    ");

    main_dir
        .run_jj([
            "workspace",
            "add",
            "--name",
            "second",
            "-r",
            "@-",
            "../secondary",
        ])
        .success();

    // The new workspace's working-copy commit shares all parents with the old one.
    insta::assert_snapshot!(get_log_output(&main_dir), @r#"
    @    46ed31b61ce9 default@ "merge"
    ├─╮
    │ │ ○  d23b2d4ff55c second@
    ╭─┬─╯
    │ ○  3c52528f5893 "left"
    ○ │  a3155ab1bf5a "right"
    ├─╯
    ◆  000000000000
    [EOF]
    "#);
}

/// Test adding a workspace when the current working-copy commit has multiple
/// closest immutable ancestors
#[test]
fn test_workspaces_add_second_workspace_on_multiple_immutable_heads() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    test_env.add_config(r#"revset-aliases."immutable_heads()" = "bookmarks()""#);
    let main_dir = test_env.work_dir("main");

    main_dir.run_jj(["describe", "-m=left"]).success();
    main_dir
        .run_jj(["bookmark", "create", "-r@", "left"])
        .success();
    main_dir.run_jj(["new", "root()", "-m=right"]).success();
    main_dir
        .run_jj(["bookmark", "create", "-r@", "right"])
        .success();
    main_dir
        .run_jj(["new", "left", "right", "-m=merge"])
        .success();
    main_dir.run_jj(["new", "-m=child"]).success();

    let output = main_dir.run_jj(["workspace", "add", "--name", "second", "../secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "../secondary"
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: nuwvvtmy b654f607 (empty) (no description set)
    Parent commit (@-)      : zsuskuln 06135f2a right | (empty) right
    Parent commit (@-)      : qpvuntsm 3c52528f left | (empty) left
    [EOF]
    "#);

    // The new workspace's working-copy commit is a merge of both immutable heads
    // and doesn't include the mutable "merge" and "child" commits.
    insta::assert_snapshot!(get_log_output(&main_dir), @r#"
    @  fb9c48c68744 default@ "child"
    ○    ab041354c6f4 "merge"
    ├─╮
    │ │ ○  b654f6077538 second@
    ╭─┬─╯
    ◆ │  3c52528f5893 left "left"
    │ ◆  06135f2a91ad right "right"
    ├─╯
    ◆  000000000000
    [EOF]
    "#);
}

/// Test adding a workspace when the parent of the current working-copy commit
/// is already immutable
#[test]
fn test_workspaces_add_second_workspace_parent_immutable() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    test_env.add_config(r#"revset-aliases."immutable_heads()" = "bookmarks()""#);
    let main_dir = test_env.work_dir("main");

    main_dir.run_jj(["commit", "-m=initial"]).success();
    main_dir
        .run_jj(["bookmark", "create", "-r@-", "main"])
        .success();

    // No message about `revsets.workspace-add` since the result is the same as
    // with `-r @-`
    let output = main_dir.run_jj(["workspace", "add", "--name", "second", "../secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "../secondary"
    Working copy  (@) now at: rzvqmyuk 5613445d (empty) (no description set)
    Parent commit (@-)      : qpvuntsm 36a55b44 main | (empty) initial
    [EOF]
    "#);
}

/// Test that --ignore-working-copy is respected
#[test]
fn test_workspaces_add_ignore_working_copy() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    let output = main_dir.run_jj(["workspace", "add", "--ignore-working-copy", "../secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    ------- stderr -------
    Error: This command must be able to update the working copy.
    Hint: Don't use --ignore-working-copy.
    [EOF]
    [exit status: 1]
    ");
    assert!(!test_env.env_root().join("secondary").exists());
}

/// Test that --no-integrate-operation is respected
#[test]
fn test_workspaces_add_no_integrate_operation() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    let output = main_dir.run_jj([
        "workspace",
        "add",
        "--no-integrate-operation",
        "../secondary",
    ]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    ------- stderr -------
    Error: This command must be able to update the working copy.
    Hint: Don't use --no-integrate-operation.
    [EOF]
    [exit status: 1]
    ");
    assert!(!test_env.env_root().join("secondary").exists());
}

/// Test that --at-op is respected
#[test]
fn test_workspaces_add_at_operation() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file1", "");
    let output = main_dir.run_jj(["commit", "-m1"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Working copy  (@) now at: rlvkpnrz 59e07459 (empty) (no description set)
    Parent commit (@-)      : qpvuntsm 9e4b0b91 1
    [EOF]
    ");

    main_dir.write_file("file2", "");
    let output = main_dir.run_jj(["commit", "-m2"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Working copy  (@) now at: kkmpptxz 6e9610ac (empty) (no description set)
    Parent commit (@-)      : rlvkpnrz 8b7259b9 2
    [EOF]
    ");

    // --at-op should disable snapshot in the main workspace, but the newly
    // created workspace should still be writable.
    main_dir.write_file("file3", "");
    let output = main_dir.run_jj(["workspace", "add", "--at-op=@-", "../secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "../secondary"
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: rzvqmyuk 42960ba4 (empty) (no description set)
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);
    let secondary_dir = test_env.work_dir("secondary");

    // New snapshot can be taken in the secondary workspace.
    secondary_dir.write_file("file4", "");
    let output = secondary_dir.run_jj(["status"]);
    insta::assert_snapshot!(output, @"
    Working copy changes:
    A file4
    Working copy  (@) : rzvqmyuk 8c04862f (no description set)
    Parent commit (@-): zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    ------- stderr -------
    Concurrent modification detected, resolving automatically.
    [EOF]
    ");

    let output = secondary_dir.run_jj(["op", "log", "-Tdescription"]);
    insta::assert_snapshot!(output, @"
    @  snapshot working copy
    ○    reconcile divergent operations
    ├─╮
    ○ │  commit 9152e822279787a168ddf4cede6440a21faa00d7
    │ ○  create initial working-copy commit in workspace secondary
    │ ○  add workspace 'secondary'
    ├─╯
    ○  snapshot working copy
    ○  commit 093c3c9624b6cfe22b310586f5638792aa80e6d7
    ○  snapshot working copy
    ○  add workspace 'default'
    ○
    [EOF]
    ");
}

/// Test adding a workspace, but at a specific revision using '-r'
#[test]
fn test_workspaces_add_workspace_at_revision() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");

    main_dir.write_file("file-1", "contents");
    main_dir.run_jj(["commit", "-m", "first"]).success();

    main_dir.write_file("file-2", "contents");
    main_dir.run_jj(["commit", "-m", "second"]).success();

    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output, @"
    default (current): . kkmpptxz 5ac9178d (empty) (no description set)
    [EOF]
    ");

    let output = main_dir.run_jj([
        "workspace",
        "add",
        "--name",
        "second",
        "../secondary",
        "-r",
        "@--",
    ]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "../secondary"
    Working copy  (@) now at: zxsnswpr ea5860fb (empty) (no description set)
    Parent commit (@-)      : qpvuntsm 27473635 first
    Added 1 files, modified 0 files, removed 0 files
    [EOF]
    "#);

    // Can see the working-copy commit in each workspace in the log output. The "@"
    // node in the graph indicates the current workspace's working-copy commit.
    insta::assert_snapshot!(get_log_output(&main_dir), @r#"
    @  5ac9178da8b2 default@
    ○  a47d8a593529 "second"
    │ ○  ea5860fbd622 second@
    ├─╯
    ○  27473635a942 "first"
    ◆  000000000000
    [EOF]
    "#);
    insta::assert_snapshot!(get_log_output(&secondary_dir), @r#"
    @  ea5860fbd622 second@
    │ ○  5ac9178da8b2 default@
    │ ○  a47d8a593529 "second"
    ├─╯
    ○  27473635a942 "first"
    ◆  000000000000
    [EOF]
    "#);
}

/// Test that an invalid '-r' doesn't leave a half-created workspace behind
#[test]
fn test_workspaces_add_workspace_at_invalid_revision() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    let output = main_dir.run_jj(["workspace", "add", "../secondary", "-r", "nonexistent"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: Revision `nonexistent` doesn't exist
    [EOF]
    [exit status: 1]
    ");
    assert!(!test_env.env_root().join("secondary").exists());

    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output, @"
    default (current): . qpvuntsm e8849ae1 (empty) (no description set)
    [EOF]
    ");
}

/// Test multiple `-r` flags to `workspace add` to create a workspace
/// working-copy commit with multiple parents.
#[test]
fn test_workspaces_add_workspace_multiple_revisions() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file-1", "contents");
    main_dir.run_jj(["commit", "-m", "first"]).success();
    main_dir.run_jj(["new", "-r", "root()"]).success();

    main_dir.write_file("file-2", "contents");
    main_dir.run_jj(["commit", "-m", "second"]).success();
    main_dir.run_jj(["new", "-r", "root()"]).success();

    main_dir.write_file("file-3", "contents");
    main_dir.run_jj(["commit", "-m", "third"]).success();
    main_dir.run_jj(["new", "-r", "root()"]).success();

    insta::assert_snapshot!(get_log_output(&main_dir), @r#"
    @  8d23abddc924
    │ ○  eba7f49e2358 "third"
    ├─╯
    │ ○  62444a45efcf "second"
    ├─╯
    │ ○  27473635a942 "first"
    ├─╯
    ◆  000000000000
    [EOF]
    "#);

    let output = main_dir.run_jj([
        "workspace",
        "add",
        "--name=merge",
        "../merged",
        "-r=subject(third)",
        "-r=subject(second)",
        "-r=subject(first)",
    ]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "../merged"
    Working copy  (@) now at: wmwvqwsz 2d7c9a2d (empty) (no description set)
    Parent commit (@-)      : mzvwutvl eba7f49e third
    Parent commit (@-)      : kkmpptxz 62444a45 second
    Parent commit (@-)      : qpvuntsm 27473635 first
    Added 3 files, modified 0 files, removed 0 files
    [EOF]
    "#);

    insta::assert_snapshot!(get_log_output(&main_dir), @r#"
    @  8d23abddc924 default@
    │ ○      2d7c9a2d41dc merge@
    │ ├─┬─╮
    │ │ │ ○  27473635a942 "first"
    ├─│─│─╯
    │ │ ○  62444a45efcf "second"
    ├─│─╯
    │ ○  eba7f49e2358 "third"
    ├─╯
    ◆  000000000000
    [EOF]
    "#);
}

#[test]
fn test_workspaces_add_workspace_from_subdir() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");

    let subdir_dir = main_dir.create_dir("subdir");
    subdir_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();

    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . rlvkpnrz 0ba0ff35 (empty) (no description set)
    [EOF]
    ");

    // Create workspace while in sub-directory of current workspace
    let output = subdir_dir.run_jj(["workspace", "add", "../../secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "../../secondary"
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: rzvqmyuk 42960ba4 (empty) (no description set)
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);

    // Both workspaces show up when we list them
    let output = secondary_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default: ../main rlvkpnrz 0ba0ff35 (empty) (no description set)
    secondary (current): . rzvqmyuk 42960ba4 (empty) (no description set)
    [EOF]
    ");
}

#[test]
fn test_workspaces_add_workspace_in_current_workspace() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();

    // Try to create workspace using name instead of path
    let output = main_dir.run_jj(["workspace", "add", "secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "secondary"
    Warning: Workspace created inside current directory. If this was unintentional, delete the "secondary" directory and run `jj workspace forget secondary` to remove it.
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: pmmvwywv 337ba39f (empty) (no description set)
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);

    // Workspace created despite warning
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output, @"
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    secondary: secondary pmmvwywv 337ba39f (empty) (no description set)
    [EOF]
    ");

    // Use explicit path instead (no warning)
    let output = main_dir.run_jj(["workspace", "add", "./third"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "third"
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: zxsnswpr b9671a25 (empty) (no description set)
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);

    // Both workspaces created
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output, @"
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    secondary: secondary pmmvwywv 337ba39f (empty) (no description set)
    third: third zxsnswpr b9671a25 (empty) (no description set)
    [EOF]
    ");

    let output = main_dir.run_jj(["file", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    file
    [EOF]
    ");
}

#[test]
fn test_workspace_add_override_path_in_store() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();

    let output = main_dir.run_jj(["workspace", "add", "--name", "second", "../secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "../secondary"
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: pmmvwywv 337ba39f (empty) (no description set)
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);

    // Both workspaces show up when we list them
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    second: ../secondary pmmvwywv 337ba39f (empty) (no description set)
    [EOF]
    ");

    // Undoing workspace addition
    let output = main_dir.run_jj(["operation", "restore", "@--"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Restored to operation: 7d5981d12f2a (2001-02-03 08:05:08) commit 006bd1130b84e90ab082adeabd7409270d5a86da
    [EOF]
    ");

    // Only default workspace show up when we list them
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    [EOF]
    ");

    // Re-creating the same workspace with different path
    let output = main_dir.run_jj(["workspace", "add", "--name", "second", "../tertiary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "../tertiary"
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: spxsnpux 82612b50 (empty) (no description set)
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);

    // Both workspaces show up when we list them
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    second: ../tertiary spxsnpux 82612b50 (empty) (no description set)
    [EOF]
    ");

    // The 'second' workspace points to the new path
    let output = main_dir.run_jj(["workspace", "root", "--name", "second"]);
    insta::assert_snapshot!(output, @"
    $TEST_ENV/tertiary
    [EOF]
    ");
}

/// Test making changes to the working copy in a workspace as it gets rewritten
/// from another workspace
#[test]
fn test_workspaces_conflicting_edits() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");

    main_dir.write_file("file", "contents\n");
    main_dir.run_jj(["new"]).success();

    main_dir
        .run_jj(["workspace", "add", "-r", "@-", "../secondary"])
        .success();

    insta::assert_snapshot!(get_log_output(&main_dir), @"
    @  393250c59e39 default@
    │ ○  547036666102 secondary@
    ├─╯
    ○  9a462e35578a
    ◆  000000000000
    [EOF]
    ");

    // Make changes in both working copies
    main_dir.write_file("file", "changed in main\n");
    secondary_dir.write_file("file", "changed in second\n");
    // Squash the changes from the main workspace into the initial commit (before
    // running any command in the secondary workspace
    let output = main_dir.run_jj(["squash"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Rebased 1 descendant commits.
    Working copy  (@) now at: mzvwutvl 3a9b690d (empty) (no description set)
    Parent commit (@-)      : qpvuntsm b853f7c8 (no description set)
    [EOF]
    ");

    // The secondary workspace's working-copy commit was updated
    insta::assert_snapshot!(get_log_output(&main_dir), @"
    @  3a9b690d6e67 default@
    │ ○  90f3d42e0bff secondary@
    ├─╯
    ○  b853f7c8b006
    ◆  000000000000
    [EOF]
    ");
    let output = secondary_dir.run_jj(["st"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: The working copy is stale (not updated since operation 834aa7056a28).
    Hint: Run `jj workspace update-stale` to update it.
    See https://docs.jj-vcs.dev/latest/working-copy/#stale-working-copy for more information.
    [EOF]
    [exit status: 1]
    ");
    // Same error on second run, and from another command
    let output = secondary_dir.run_jj(["log"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: The working copy is stale (not updated since operation 834aa7056a28).
    Hint: Run `jj workspace update-stale` to update it.
    See https://docs.jj-vcs.dev/latest/working-copy/#stale-working-copy for more information.
    [EOF]
    [exit status: 1]
    ");
    // It was detected that the working copy is now stale.
    // Since there was an uncommitted change in the working copy, it should
    // have been committed first (causing divergence)
    let output = secondary_dir.run_jj(["workspace", "update-stale"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Concurrent modification detected, resolving automatically.
    Rebased 1 descendant commits onto commits rewritten by other operation.
    Working copy  (@) now at: pmmvwywv/2 90f3d42e (divergent) (empty) (no description set)
    Parent commit (@-)      : qpvuntsm b853f7c8 (no description set)
    Added 0 files, modified 1 files, removed 0 files
    Updated working copy to fresh commit 90f3d42e0bff
    [EOF]
    ");
    insta::assert_snapshot!(get_log_output(&secondary_dir),
    @"
    @  90f3d42e0bff secondary@ (divergent)
    │ ×  8823f4273170 (divergent)
    ├─╯
    │ ○  3a9b690d6e67 default@
    ├─╯
    ○  b853f7c8b006
    ◆  000000000000
    [EOF]
    ");
    // The stale working copy should have been resolved by the previous command
    insta::assert_snapshot!(get_log_output(&secondary_dir), @"
    @  90f3d42e0bff secondary@ (divergent)
    │ ×  8823f4273170 (divergent)
    ├─╯
    │ ○  3a9b690d6e67 default@
    ├─╯
    ○  b853f7c8b006
    ◆  000000000000
    [EOF]
    ");
}

/// Test a clean working copy that gets rewritten from another workspace
#[test]
fn test_workspaces_updated_by_other() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");

    main_dir.write_file("file", "contents\n");
    main_dir.run_jj(["new"]).success();

    main_dir
        .run_jj(["workspace", "add", "-r", "@-", "../secondary"])
        .success();

    insta::assert_snapshot!(get_log_output(&main_dir), @"
    @  393250c59e39 default@
    │ ○  547036666102 secondary@
    ├─╯
    ○  9a462e35578a
    ◆  000000000000
    [EOF]
    ");

    // Rewrite the check-out commit in one workspace.
    main_dir.write_file("file", "changed in main\n");
    let output = main_dir.run_jj(["squash"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Rebased 1 descendant commits.
    Working copy  (@) now at: mzvwutvl 3a9b690d (empty) (no description set)
    Parent commit (@-)      : qpvuntsm b853f7c8 (no description set)
    [EOF]
    ");

    // The secondary workspace's working-copy commit was updated.
    insta::assert_snapshot!(get_log_output(&main_dir), @"
    @  3a9b690d6e67 default@
    │ ○  90f3d42e0bff secondary@
    ├─╯
    ○  b853f7c8b006
    ◆  000000000000
    [EOF]
    ");
    let output = secondary_dir.run_jj(["st"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: The working copy is stale (not updated since operation 834aa7056a28).
    Hint: Run `jj workspace update-stale` to update it.
    See https://docs.jj-vcs.dev/latest/working-copy/#stale-working-copy for more information.
    [EOF]
    [exit status: 1]
    ");
    // It was detected that the working copy is now stale, but clean. So no
    // divergent commit should be created.
    let output = secondary_dir.run_jj(["workspace", "update-stale"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Working copy  (@) now at: pmmvwywv 90f3d42e (empty) (no description set)
    Parent commit (@-)      : qpvuntsm b853f7c8 (no description set)
    Added 0 files, modified 1 files, removed 0 files
    Updated working copy to fresh commit 90f3d42e0bff
    [EOF]
    ");
    insta::assert_snapshot!(get_log_output(&secondary_dir),
    @"
    @  90f3d42e0bff secondary@
    │ ○  3a9b690d6e67 default@
    ├─╯
    ○  b853f7c8b006
    ◆  000000000000
    [EOF]
    ");
}

/// Test a clean working copy that gets rewritten from another workspace
#[test]
fn test_workspaces_updated_by_other_automatic() {
    let test_env = TestEnvironment::default();
    test_env.add_config("snapshot.auto-update-stale = true\n");

    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");

    main_dir.write_file("file", "contents\n");
    main_dir.run_jj(["new"]).success();

    main_dir
        .run_jj(["workspace", "add", "-r", "@-", "../secondary"])
        .success();

    insta::assert_snapshot!(get_log_output(&main_dir), @"
    @  393250c59e39 default@
    │ ○  547036666102 secondary@
    ├─╯
    ○  9a462e35578a
    ◆  000000000000
    [EOF]
    ");

    // Rewrite the check-out commit in one workspace.
    main_dir.write_file("file", "changed in main\n");
    let output = main_dir.run_jj(["squash"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Rebased 1 descendant commits.
    Working copy  (@) now at: mzvwutvl 3a9b690d (empty) (no description set)
    Parent commit (@-)      : qpvuntsm b853f7c8 (no description set)
    [EOF]
    ");

    // The secondary workspace's working-copy commit was updated.
    insta::assert_snapshot!(get_log_output(&main_dir), @"
    @  3a9b690d6e67 default@
    │ ○  90f3d42e0bff secondary@
    ├─╯
    ○  b853f7c8b006
    ◆  000000000000
    [EOF]
    ");

    // The first working copy gets automatically updated.
    let output = secondary_dir.run_jj(["st"]);
    insta::assert_snapshot!(output, @"
    The working copy has no changes.
    Working copy  (@) : pmmvwywv 90f3d42e (empty) (no description set)
    Parent commit (@-): qpvuntsm b853f7c8 (no description set)
    [EOF]
    ------- stderr -------
    Working copy  (@) now at: pmmvwywv 90f3d42e (empty) (no description set)
    Parent commit (@-)      : qpvuntsm b853f7c8 (no description set)
    Added 0 files, modified 1 files, removed 0 files
    Updated working copy to fresh commit 90f3d42e0bff
    [EOF]
    ");

    insta::assert_snapshot!(get_log_output(&secondary_dir),
    @"
    @  90f3d42e0bff secondary@
    │ ○  3a9b690d6e67 default@
    ├─╯
    ○  b853f7c8b006
    ◆  000000000000
    [EOF]
    ");
}

/// Test a dirty working copy that gets rewritten from another workspace
#[test]
fn test_workspaces_updated_by_other_with_changes_in_working_copy_automatic() {
    let test_env = TestEnvironment::default();
    test_env.add_config("snapshot.auto-update-stale = true\n");

    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");

    main_dir.write_file("file", "contents\n");
    main_dir.run_jj(["new"]).success();

    main_dir
        .run_jj(["workspace", "add", "-r", "@-", "../secondary"])
        .success();

    insta::assert_snapshot!(get_log_output(&main_dir), @"
    @  393250c59e39 default@
    │ ○  547036666102 secondary@
    ├─╯
    ○  9a462e35578a
    ◆  000000000000
    [EOF]
    ");

    // Rewrite all commits from one workspace.
    main_dir.write_file("file", "changed in main\n");
    let output = main_dir.run_jj(["squash"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Rebased 1 descendant commits.
    Working copy  (@) now at: mzvwutvl 3a9b690d (empty) (no description set)
    Parent commit (@-)      : qpvuntsm b853f7c8 (no description set)
    [EOF]
    ");

    // The secondary workspace's working-copy commit was updated.
    insta::assert_snapshot!(get_log_output(&main_dir), @"
    @  3a9b690d6e67 default@
    │ ○  90f3d42e0bff secondary@
    ├─╯
    ○  b853f7c8b006
    ◆  000000000000
    [EOF]
    ");

    // The first working copy gets automatically updated.
    secondary_dir.write_file("file", "modified contents\n");
    let output = secondary_dir.run_jj(["describe", "-m", "modified"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Concurrent modification detected, resolving automatically.
    Rebased 1 descendant commits onto commits rewritten by other operation.
    Working copy  (@) now at: pmmvwywv/2 90f3d42e (divergent) (empty) (no description set)
    Parent commit (@-)      : qpvuntsm b853f7c8 (no description set)
    Added 0 files, modified 1 files, removed 0 files
    Updated working copy to fresh commit 90f3d42e0bff
    Working copy  (@) now at: pmmvwywv/0 c38323e3 (divergent) (empty) modified
    Parent commit (@-)      : qpvuntsm b853f7c8 (no description set)
    [EOF]
    ");

    // The snapshotting of the modified contents happens on top of the old
    // operation. The `describe` operation itself happens on top the reconciled
    // operation.
    let output = main_dir.run_jj(["op", "log", "-Tdescription"]);
    insta::assert_snapshot!(output, @"
    @  describe commit 90f3d42e0bff073721e2640e32c18fb1c386d7ce
    ○    reconcile divergent operations
    ├─╮
    ○ │  squash commits into 9a462e35578a347e6a3951bf7a58ad7146959a8b
    ○ │  snapshot working copy
    │ ○  snapshot working copy
    ├─╯
    ○  create initial working-copy commit in workspace secondary
    ○  add workspace 'secondary'
    ○  new empty commit
    ○  snapshot working copy
    ○  add workspace 'default'
    ○
    [EOF]
    ");

    // We get divergence between the newly described commit and the commit created
    // by snapshotting (the reconciliation happened to point secondary@ to the child
    // of the squashed commit rather than the snapshot commit).
    insta::assert_snapshot!(get_log_output(&secondary_dir),
    @r#"
    @  c38323e3e6f3 secondary@ (divergent) "modified"
    │ ×  48a90f069c8c (divergent)
    ├─╯
    │ ○  3a9b690d6e67 default@
    ├─╯
    ○  b853f7c8b006
    ◆  000000000000
    [EOF]
    "#);
}

#[test_case(false; "manual")]
#[test_case(true; "automatic")]
fn test_workspaces_current_op_discarded_by_other(automatic: bool) {
    let test_env = TestEnvironment::default();
    if automatic {
        test_env.add_config("snapshot.auto-update-stale = true\n");
    }

    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");

    main_dir.write_file("modified", "base\n");
    main_dir.write_file("deleted", "base\n");
    main_dir.write_file("sparse", "base\n");
    main_dir.run_jj(["new"]).success();
    main_dir.write_file("modified", "main\n");
    main_dir.run_jj(["new"]).success();

    main_dir
        .run_jj(["workspace", "add", "-r", "@-", "../secondary"])
        .success();
    // Make unsnapshotted writes in the secondary working copy
    secondary_dir
        .run_jj([
            "sparse",
            "set",
            "--clear",
            "--add=modified",
            "--add=deleted",
            "--add=added",
        ])
        .success();
    secondary_dir.write_file("modified", "secondary\n");
    secondary_dir.remove_file("deleted");
    secondary_dir.write_file("added", "secondary\n");

    // Create an op by abandoning the parent commit. Importantly, that commit also
    // changes the target tree in the secondary workspace.
    main_dir.run_jj(["abandon", "@-"]).success();

    let output = main_dir.run_jj([
        "operation",
        "log",
        "--template",
        r#"id.short(10) ++ " " ++ description"#,
    ]);
    insta::allow_duplicates! {
        insta::assert_snapshot!(output, @"
        @  e56093ccc0 abandon commit de90575a14d8b9198dc0930f9de4a69f846ded36
        ○  dfa0762189 create initial working-copy commit in workspace secondary
        ○  a39530f714 add workspace 'secondary'
        ○  eb6701963b new empty commit
        ○  1d937e1f1e snapshot working copy
        ○  e22ce69861 new empty commit
        ○  48aa617132 snapshot working copy
        ○  f63ee16f95 add workspace 'default'
        ○  0000000000
        [EOF]
        ");
    }

    // Abandon ops, including the one the secondary workspace is currently on.
    main_dir.run_jj(["operation", "abandon", "..@-"]).success();
    main_dir.run_jj(["util", "gc", "--expire=now"]).success();

    insta::allow_duplicates! {
        insta::assert_snapshot!(get_log_output(&main_dir), @"
        @  320bc89effc9 default@
        │ ○  891f00062e10 secondary@
        ├─╯
        ○  367415be5b44
        ◆  000000000000
        [EOF]
        ");
    }

    if automatic {
        // Run a no-op command to set the randomness seed for commit hashes.
        secondary_dir.run_jj(["help"]).success();

        let output = secondary_dir.run_jj(["st"]);
        insta::assert_snapshot!(output, @"
        Working copy changes:
        A added
        D deleted
        M modified
        Working copy  (@) : kmkuslsw 18851b39 RECOVERY COMMIT FROM `jj workspace update-stale`
        Parent commit (@-): rzvqmyuk 891f0006 (empty) (no description set)
        [EOF]
        ------- stderr -------
        Failed to read working copy's current operation; attempting recovery. Error message from read attempt: Object dfa076218911fb4f3adcb8dc66ea39d9dcf159c1b5df633087977a4c25448ac58ddcf809a8f8379f92b2a2f387467d5706d175aa4df9d205e2facbb381adea94 of type operation not found
        Created and checked out recovery commit 866928d1e0fd
        [EOF]
        ");
    } else {
        let output = secondary_dir.run_jj(["st"]);
        insta::assert_snapshot!(output, @"
        ------- stderr -------
        Error: Could not read working copy's operation.
        Hint: Run `jj workspace update-stale` to recover.
        See https://docs.jj-vcs.dev/latest/working-copy/#stale-working-copy for more information.
        [EOF]
        [exit status: 1]
        ");

        let output = secondary_dir.run_jj(["workspace", "update-stale"]);
        insta::assert_snapshot!(output, @"
        ------- stderr -------
        Failed to read working copy's current operation; attempting recovery. Error message from read attempt: Object dfa076218911fb4f3adcb8dc66ea39d9dcf159c1b5df633087977a4c25448ac58ddcf809a8f8379f92b2a2f387467d5706d175aa4df9d205e2facbb381adea94 of type operation not found
        Created and checked out recovery commit 866928d1e0fd
        [EOF]
        ");
    }

    insta::allow_duplicates! {
        insta::assert_snapshot!(get_log_output(&main_dir), @r#"
        @  320bc89effc9 default@
        │ ○  18851b397d09 secondary@ "RECOVERY COMMIT FROM `jj workspace update-stale`"
        │ ○  891f00062e10
        ├─╯
        ○  367415be5b44
        ◆  000000000000
        [EOF]
        "#);
    }

    // The sparse patterns should remain
    let output = secondary_dir.run_jj(["sparse", "list"]);
    insta::allow_duplicates! {
        insta::assert_snapshot!(output, @"
        added
        deleted
        modified
        [EOF]
        ");
    }
    let output = secondary_dir.run_jj(["st"]);
    insta::allow_duplicates! {
        insta::assert_snapshot!(output, @"
        Working copy changes:
        A added
        D deleted
        M modified
        Working copy  (@) : kmkuslsw 18851b39 RECOVERY COMMIT FROM `jj workspace update-stale`
        Parent commit (@-): rzvqmyuk 891f0006 (empty) (no description set)
        [EOF]
        ");
    }
    insta::allow_duplicates! {
        // The modified file should have the same contents it had before (not reset to
        // the base contents)
        insta::assert_snapshot!(secondary_dir.read_file("modified"), @"secondary");
    }

    let output = secondary_dir.run_jj(["evolog"]);
    if automatic {
        insta::assert_snapshot!(output, @"
        @  kmkuslsw test.user@example.com 2001-02-03 08:05:18 secondary@ 18851b39
        │  RECOVERY COMMIT FROM `jj workspace update-stale`
        │  -- operation 0c043bf08fbb snapshot working copy
        ○  kmkuslsw/1 test.user@example.com 2001-02-03 08:05:18 866928d1 (hidden)
           (empty) RECOVERY COMMIT FROM `jj workspace update-stale`
           -- operation 2617bcd8cc4a recovery commit
        [EOF]
        ");
    } else {
        insta::assert_snapshot!(output, @"
        @  kmkuslsw test.user@example.com 2001-02-03 08:05:18 secondary@ 18851b39
        │  RECOVERY COMMIT FROM `jj workspace update-stale`
        │  -- operation c320b2ce39e2 snapshot working copy
        ○  kmkuslsw/1 test.user@example.com 2001-02-03 08:05:18 866928d1 (hidden)
           (empty) RECOVERY COMMIT FROM `jj workspace update-stale`
           -- operation 2617bcd8cc4a recovery commit
        [EOF]
        ");
    }
}

#[test]
fn test_workspaces_update_stale_noop() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    let output = main_dir.run_jj(["workspace", "update-stale"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Attempted recovery, but the working copy is not stale.
    [EOF]
    ");

    let output = main_dir.run_jj(["workspace", "update-stale", "--ignore-working-copy"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: This command must be able to update the working copy.
    Hint: Don't use --ignore-working-copy.
    [EOF]
    [exit status: 1]
    ");

    let output = main_dir.run_jj(["op", "log", "-Tdescription"]);
    insta::assert_snapshot!(output, @"
    @  add workspace 'default'
    ○
    [EOF]
    ");
}

/// If the working copy was last updated to an unpublished operation, it should
/// be reported, even if the latest published operation has the same tree.
#[test]
fn test_workspaces_unpublished_operation_same_tree() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.run_jj(["desc", "-m=A"]).success();
    let a_op_id = main_dir.current_operation_id();
    main_dir.run_jj(["new", "-m=B"]).success();
    let b_op_id = main_dir.current_operation_id();
    // Make the repo forget about the B operation
    main_dir.remove_file(format!(".jj/repo/op_heads/heads/{b_op_id}"));
    main_dir.write_file(format!(".jj/repo/op_heads/heads/{a_op_id}"), "");
    main_dir
        .run_jj(["new", "-m=C", "--ignore-working-copy"])
        .success();
    // The working copy should be stale
    let output = main_dir.run_jj(["status"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Internal error: The repo was loaded at operation eb46e46959f1, which seems to be a sibling of the working copy's operation 2a68fa5a5771
    Hint: Run `jj op integrate 2a68fa5a5771` to add the working copy's operation to the operation log.
    [EOF]
    [exit status: 255]
    ");
    // Test recovery by running `jj workspace update-stale` even though `jj op
    // integrate` is a better solution
    let output = main_dir.run_jj(["workspace", "update-stale"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Working copy  (@) now at: zsuskuln 36a15ac4 (empty) C
    Parent commit (@-)      : qpvuntsm 8777db25 (empty) A
    Updated working copy to fresh commit 36a15ac414e8
    [EOF]
    ");
}

/// Test "update-stale" in a dirty, but not stale working copy.
#[test]
fn test_workspaces_update_stale_snapshot() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");

    main_dir.write_file("file", "changed in main\n");
    main_dir.run_jj(["new"]).success();
    main_dir
        .run_jj(["workspace", "add", "-r", "@-", "../secondary"])
        .success();

    // Record new operation in one workspace.
    main_dir.run_jj(["new"]).success();

    // Snapshot the other working copy, which unfortunately results in concurrent
    // operations, but should be resolved cleanly.
    secondary_dir.write_file("file", "changed in second\n");
    let output = secondary_dir.run_jj(["workspace", "update-stale"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Concurrent modification detected, resolving automatically.
    Attempted recovery, but the working copy is not stale.
    [EOF]
    ");

    insta::assert_snapshot!(get_log_output(&secondary_dir), @"
    @  35d779b3baea secondary@
    │ ○  c9516583d53b default@
    │ ○  f6ae7810ef56
    ├─╯
    ○  7d5738ba9943
    ◆  000000000000
    [EOF]
    ");
}

/// Sets up a repo with a stale workspace in `secondary`, whose file `file`
/// would be updated from "original" to "changed".
fn set_up_stale_secondary_workspace(test_env: &TestEnvironment) {
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    main_dir.write_file("file", "original\n");
    main_dir.run_jj(["new"]).success();
    main_dir
        .run_jj(["workspace", "add", "-r", "@-", "../secondary"])
        .success();
    main_dir.write_file("file", "changed\n");
    main_dir.run_jj(["squash"]).success();
}

#[test]
fn test_workspaces_update_stale_unresolvable_trunk() {
    let test_env = TestEnvironment::default();
    set_up_stale_secondary_workspace(&test_env);
    let secondary_dir = test_env.work_dir("secondary");
    test_env.add_config(
        r#"
        revset-aliases.'trunk()' = 'missing'
        templates.commit_summary = 'if(immutable, "immutable ") ++ commit_id.short()'
        "#,
    );

    // The commit summary template is evaluated with the `trunk()` fallback.
    let output = secondary_dir.run_jj(["workspace", "update-stale"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Warning: Failed to resolve `revset-aliases.trunk()`: Revision `missing` doesn't exist
    The `trunk()` alias is temporarily set to `root()`.
    Hint: Use `jj config edit --repo` to adjust the `trunk()` alias.
    Working copy  (@) now at: 53c589f9f14c
    Parent commit (@-)      : 192ec0a9f219
    Added 0 files, modified 1 files, removed 0 files
    Updated working copy to fresh commit 53c589f9f14c
    [EOF]
    ");
}

#[test]
fn test_workspaces_auto_update_stale_unresolvable_trunk() {
    let test_env = TestEnvironment::default();
    set_up_stale_secondary_workspace(&test_env);
    let secondary_dir = test_env.work_dir("secondary");
    test_env.add_config(
        r#"
        snapshot.auto-update-stale = true
        revset-aliases.'trunk()' = 'missing'
        templates.commit_summary = 'if(immutable, "immutable ") ++ commit_id.short()'
        "#,
    );

    // The commit summary template is evaluated with the `trunk()` fallback.
    let output = secondary_dir.run_jj(["status"]);
    insta::assert_snapshot!(output, @"
    The working copy has no changes.
    Working copy  (@) : 53c589f9f14c
    Parent commit (@-): 192ec0a9f219
    [EOF]
    ------- stderr -------
    Warning: Failed to resolve `revset-aliases.trunk()`: Revision `missing` doesn't exist
    The `trunk()` alias is temporarily set to `root()`.
    Hint: Use `jj config edit --repo` to adjust the `trunk()` alias.
    Working copy  (@) now at: 53c589f9f14c
    Parent commit (@-)      : 192ec0a9f219
    Added 0 files, modified 1 files, removed 0 files
    Updated working copy to fresh commit 53c589f9f14c
    [EOF]
    ");
}

#[test]
fn test_workspaces_auto_update_stale_at_head_operation() {
    let test_env = TestEnvironment::default();
    set_up_stale_secondary_workspace(&test_env);
    let secondary_dir = test_env.work_dir("secondary");
    test_env.add_config("snapshot.auto-update-stale = true\n");
    secondary_dir.write_file("file2", "edited\n");

    // Automatic recovery may merge concurrent operations, so it's disabled when
    // `--at-op=@` is passed, leaving the working copy unsnapshotted.
    let output = secondary_dir.run_jj(["--at-op=@", "status"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: The working copy is stale (not updated since operation 0ad4defe1afa).
    Hint: Run `jj workspace update-stale` to update it.
    See https://docs.jj-vcs.dev/latest/working-copy/#stale-working-copy for more information.
    [EOF]
    [exit status: 1]
    ");
    let output = secondary_dir.run_jj([
        "op",
        "log",
        "--ignore-working-copy",
        "--no-graph",
        "-n1",
        "-Tdescription ++ '\n'",
    ]);
    insta::assert_snapshot!(output, @"
    squash commits into 02a0261f8c478c7505d4f816ebe19d551418f1db
    [EOF]
    ");
}

#[test]
fn test_workspaces_invalid_auto_update_stale_config() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");
    test_env.add_config("snapshot.auto-update-stale = 'yes'\n");

    // The config is only read if the working copy is stale.
    let output = work_dir.run_jj(["status"]);
    insta::assert_snapshot!(output, @"
    The working copy has no changes.
    Working copy  (@) : qpvuntsm e8849ae1 (empty) (no description set)
    Parent commit (@-): zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    ");
}

/// Test that "workspace update-stale" works in colocated repos.
///
/// This is a regression test for a bug introduced in commit 7a296ca1 where
/// the reload-to-HEAD logic (added to fix a race condition) would break
/// "workspace update-stale" by reloading the repo to HEAD before snapshotting,
/// even though recovery intentionally loads at an old operation.
#[test]
fn test_colocated_workspace_update_stale() {
    let test_env = TestEnvironment::default();
    test_env
        .run_jj_in(".", ["git", "init", "--colocate", "main"])
        .success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");
    let git_repo = git::open(main_dir.root());

    main_dir.write_file("file", "contents\n");
    main_dir.run_jj(["new"]).success();

    // Create new bookmarked revision from the main workspace.
    main_dir
        .run_jj(["new", "--no-edit", "root()", "-mold book1"])
        .success();
    main_dir
        .run_jj(["bookmark", "set", "-rsubject('old book1')", "book1"])
        .success();

    main_dir
        .run_jj(["workspace", "add", "-r", "@-", "../secondary"])
        .success();

    // Rewrite the check-out commit from the secondary workspace.
    // This makes the main (colocated) workspace's working copy stale.
    secondary_dir.write_file("file", "changed in secondary\n");
    secondary_dir.run_jj(["squash"]).success();

    // Update and export the bookmark from the secondary workspace.
    secondary_dir
        .run_jj(["new", "--no-edit", "root()", "-mnew book1"])
        .success();
    secondary_dir
        .run_jj([
            "bookmark",
            "set",
            "-rsubject('new book1')",
            "--allow-backwards",
            "book1",
        ])
        .success();
    secondary_dir.run_jj(["git", "export"]).success();

    // Create new Git ref and commit which will be imported later by "jj
    // workspace update-stale".
    git::add_commit(&git_repo, "refs/heads/book2", "file", b"", "book2", &[]);

    insta::assert_snapshot!(get_log_output(&secondary_dir), @r#"
    @  9cb8253861b5 secondary@
    │ ○  f562bf82f2da default@
    ├─╯
    ○  30ed2f28b710
    │ ○  e97ad7861f78 book1 "new book1"
    ├─╯
    │ ○  f656b467890b "old book1"
    ├─╯
    ◆  000000000000
    [EOF]
    "#);

    // The main workspace's working copy is now stale.
    let output = main_dir.run_jj(["st"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: The working copy is stale (not updated since operation 572e45b3fba3).
    Hint: Run `jj workspace update-stale` to update it.
    See https://docs.jj-vcs.dev/latest/working-copy/#stale-working-copy for more information.
    [EOF]
    [exit status: 1]
    ");

    // Before the fix, this would fail with the same "working copy is stale" error
    // because the colocated repo reload logic would reload to HEAD before
    // snapshotting, breaking the recovery.
    let output = main_dir.run_jj(["workspace", "update-stale"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Working copy  (@) now at: rlvkpnrz f562bf82 (empty) (no description set)
    Parent commit (@-)      : qpvuntsm 30ed2f28 (no description set)
    Added 0 files, modified 1 files, removed 0 files
    Updated working copy to fresh commit f562bf82f2da
    Done importing changes from the underlying Git repo.
    [EOF]
    ");

    // Verify the workspace is now up-to-date. New bookmark "book2" should have
    // been imported by the previous command.
    let output = main_dir.run_jj(["st"]);
    insta::assert_snapshot!(output, @"
    The working copy has no changes.
    Working copy  (@) : rlvkpnrz f562bf82 (empty) (no description set)
    Parent commit (@-): qpvuntsm 30ed2f28 (no description set)
    [EOF]
    ");

    // The updated bookmark "book1" shouldn't be re-imported as an external
    // change. If it were, the "old book1" revision would be abandoned.
    insta::assert_snapshot!(get_log_output(&main_dir), @r#"
    @  f562bf82f2da default@
    │ ○  9cb8253861b5 secondary@
    ├─╯
    ○  30ed2f28b710
    │ ○  7fe3ff3b9a60 book2 "book2"
    ├─╯
    │ ○  e97ad7861f78 book1 "new book1"
    ├─╯
    │ ○  f656b467890b "old book1"
    ├─╯
    ◆  000000000000
    [EOF]
    "#);
}

#[test]
fn test_workspaces_update_stale_no_integrate_operation() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    main_dir
        .run_jj(["workspace", "add", "../secondary"])
        .success();
    let secondary_dir = test_env.work_dir("secondary");
    main_dir.run_jj(["new", "-m=base"]).success();

    // `--no-integrate-operation` is rejected before loading snapshot config.
    let output = main_dir.run_jj([
        "workspace",
        "update-stale",
        "--no-integrate-operation",
        "--config=snapshot.auto-track='bad('",
    ]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: This command must be able to update the working copy.
    Hint: Don't use --no-integrate-operation.
    [EOF]
    [exit status: 1]
    ");

    // Abandon the secondary workspace's operation and create concurrent heads
    // sharing the surviving `base` operation.
    main_dir.run_jj(["operation", "abandon", "..@-"]).success();
    main_dir.run_jj(["util", "gc", "--expire=now"]).success();
    main_dir.run_jj(["describe", "-m=one"]).success();
    main_dir
        .run_jj(["describe", "-m=two", "--at-op=@-"])
        .success();

    // `--no-integrate-operation` is rejected before reading the missing
    // working-copy operation or merging concurrent operations.
    let output = secondary_dir.run_jj(["workspace", "update-stale", "--no-integrate-operation"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: This command must be able to update the working copy.
    Hint: Don't use --no-integrate-operation.
    [EOF]
    [exit status: 1]
    ");
    let output = main_dir.run_jj([
        "op",
        "log",
        "--ignore-working-copy",
        "--at-op=@",
        "--no-graph",
        "-n1",
        "-Tdescription ++ '\n'",
    ]);
    insta::assert_snapshot!(output, @r#"
    ------- stderr -------
    Error: The "@" expression resolved to more than one operation
    Hint: Try specifying one of the operations by ID: 71fe27f8cb14, c4174f7a8f38
    [EOF]
    [exit status: 1]
    "#);
}

#[test]
fn test_workspaces_update_stale_at_old_operation() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    main_dir.write_file("file", "contents\n");

    // Recovery requires a writable working copy, so --at-op is rejected.
    let output = main_dir.run_jj(["workspace", "update-stale", "--at-op=@-"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: --at-op is not respected
    [EOF]
    [exit status: 2]
    ");
    // The working copy isn't snapshotted before the error is reported.
    let output = main_dir.run_jj([
        "op",
        "log",
        "--ignore-working-copy",
        "--no-graph",
        "-n1",
        "-Tdescription ++ '\n'",
    ]);
    insta::assert_snapshot!(output, @"
    add workspace 'default'
    [EOF]
    ");
}

#[test]
fn test_workspaces_update_stale_at_head_operation() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    main_dir.run_jj(["describe", "-m=one"]).success();
    main_dir
        .run_jj(["describe", "-m=two", "--at-op=@-"])
        .success();

    // Recovery may merge concurrent operations, so `--at-op=@` is rejected
    // without merging existing divergent operations.
    let output = main_dir.run_jj(["workspace", "update-stale", "--at-op=@"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: --at-op is not respected
    [EOF]
    [exit status: 2]
    ");
    let output = main_dir.run_jj(["op", "log", "--ignore-working-copy", "--at-op=@"]);
    insta::assert_snapshot!(output, @r#"
    ------- stderr -------
    Error: The "@" expression resolved to more than one operation
    Hint: Try specifying one of the operations by ID: 0576c07f0572, 740d981fd6ae
    [EOF]
    [exit status: 1]
    "#);
}

#[test]
fn test_workspaces_update_stale_invalid_summary_template() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");

    main_dir.write_file("file", "original\n");
    main_dir.run_jj(["new"]).success();
    main_dir
        .run_jj(["workspace", "add", "-r", "@-", "../secondary"])
        .success();
    main_dir.write_file("file", "changed\n");
    main_dir.run_jj(["squash"]).success();

    // The summary template is validated before the working copy is updated.
    let output = secondary_dir.run_jj([
        "workspace",
        "update-stale",
        "--config=templates.commit_summary='invalid_function()'",
    ]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: Failed to parse template: Function `invalid_function` doesn't exist
    Caused by:  --> 1:1
      |
    1 | invalid_function()
      | ^--------------^
      |
      = Function `invalid_function` doesn't exist
    Hint: Did you mean `indent`, `if`?
    [EOF]
    [exit status: 1]
    ");
    assert_eq!(secondary_dir.read_file("file"), "original\n");
}

/// Test forgetting workspaces
#[test]
fn test_workspaces_forget() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["new"]).success();

    main_dir
        .run_jj(["workspace", "add", "../secondary"])
        .success();
    let output = main_dir.run_jj(["workspace", "forget"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Warning: The current workspace 'default' no longer exists after this operation. The working copy was left untouched.
    Hint: Restore to an operation that contains the workspace (e.g. `jj undo` or `jj redo`).
    [EOF]
    ");

    // When listing workspaces, only the secondary workspace shows up
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    secondary: ../secondary pmmvwywv 337ba39f (empty) (no description set)
    [EOF]
    ");

    // After forgetting the default, secondary root is still recorded, default no
    // longer exists
    let output = main_dir.run_jj(["workspace", "root", "--name", "secondary"]);
    insta::assert_snapshot!(output, @"
    $TEST_ENV/secondary
    [EOF]
    ");
    let output = main_dir.run_jj(["workspace", "root", "--name", "default"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: No such workspace: default
    [EOF]
    [exit status: 1]
    ");

    // The old working copy doesn't get an "@" in the log output
    // TODO: It seems useful to still have the "secondary@" marker here even though
    // there's only one workspace. We should show it when the command is not run
    // from that workspace.
    insta::assert_snapshot!(get_log_output(&main_dir), @"
    ○  337ba39f440e
    │ ○  006bd1130b84
    ├─╯
    ◆  000000000000
    [EOF]
    ");

    // Revision "@" cannot be used
    let output = main_dir.run_jj(["log", "-r", "@"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: Workspace `default` doesn't have a working-copy commit
    [EOF]
    [exit status: 1]
    ");

    // Try to add back the workspace
    // TODO: We should make this just add it back instead of failing
    let output = main_dir.run_jj(["workspace", "add", "."]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: Workspace `default` doesn't have a working-copy commit
    Hint: Use `--revision` to specify parent revisions.
    [EOF]
    [exit status: 1]
    ");

    // Add a third workspace...
    main_dir
        .run_jj(["workspace", "add", "../third", "-r", "root()"])
        .success();
    // ... and then forget it, a non-existent one, and the secondary workspace too
    let output = main_dir.run_jj(["workspace", "forget", "secondary", "nonexistent", "third"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Warning: No such workspace: nonexistent
    [EOF]
    ");
    assert!(test_env.env_root().join("secondary").is_dir());
    assert!(test_env.env_root().join("third").is_dir());
    // No workspaces left
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output, @"");
}

/// Test forgetting workspace created before workspace store
#[test]
fn test_workspaces_forget_from_before_workspace_store() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.remove_dir_all(".jj/repo/workspace_store");

    let output = main_dir.run_jj(["workspace", "forget"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Warning: The current workspace 'default' no longer exists after this operation. The working copy was left untouched.
    Hint: Restore to an operation that contains the workspace (e.g. `jj undo` or `jj redo`).
    [EOF]
    ");

    // No workspaces left
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output, @"");
}

#[test]
fn test_workspaces_forget_nothing_changed() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let output = main_dir.run_jj(["workspace", "forget", "second", "third"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Warning: No such workspace: second
    Warning: No such workspace: third
    Nothing changed.
    [EOF]
    ");
}

#[test]
fn test_workspaces_forget_multi_transaction() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["new"]).success();

    main_dir.run_jj(["workspace", "add", "../second"]).success();
    main_dir.run_jj(["workspace", "add", "../third"]).success();

    // there should be three workspaces
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . rlvkpnrz f6bf8819 (empty) (no description set)
    second: ../second pmmvwywv 337ba39f (empty) (no description set)
    third: ../third rzvqmyuk 42960ba4 (empty) (no description set)
    [EOF]
    ");

    // delete two at once, in a single tx
    main_dir
        .run_jj(["workspace", "forget", "second", "third", "fourth"])
        .success();
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . rlvkpnrz f6bf8819 (empty) (no description set)
    [EOF]
    ");

    // the op log should have the multiple valid workspaces forgotten in a single tx
    let output = main_dir.run_jj(["op", "log", "--limit", "1"]);
    insta::assert_snapshot!(output, @"
    @  2c8cd84d933f test-username@host.example.com default@ 2001-02-03 04:05:12.000 +07:00 - 2001-02-03 04:05:12.000 +07:00
    │  forget workspaces second, third
    │  args: jj workspace forget second third fourth
    [EOF]
    ");

    // now, undo, and that should restore both workspaces
    main_dir.run_jj(["undo"]).success();

    // finally, there should be three workspaces at the end, with their
    // recorded paths intact
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . rlvkpnrz f6bf8819 (empty) (no description set)
    second: ../second pmmvwywv 337ba39f (empty) (no description set)
    third: ../third rzvqmyuk 42960ba4 (empty) (no description set)
    [EOF]
    ");
}

#[test]
fn test_workspaces_forget_abandon_commits() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");

    main_dir.run_jj(["workspace", "add", "../second"]).success();
    main_dir.run_jj(["workspace", "add", "../third"]).success();
    main_dir.run_jj(["workspace", "add", "../fourth"]).success();
    let third_dir = test_env.work_dir("third");
    third_dir.run_jj(["edit", "second@"]).success();
    let fourth_dir = test_env.work_dir("fourth");
    fourth_dir.run_jj(["edit", "second@"]).success();

    // there should be four workspaces, three of which are at the same empty commit
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . qpvuntsm 006bd113 (no description set)
    fourth: ../fourth uuqppmxq 94f41578 (empty) (no description set)
    second: ../second uuqppmxq 94f41578 (empty) (no description set)
    third: ../third uuqppmxq 94f41578 (empty) (no description set)
    [EOF]
    ");
    insta::assert_snapshot!(get_log_output(&main_dir), @"
    @  006bd1130b84 default@
    │ ○  94f41578a9e1 fourth@ second@ third@
    ├─╯
    ◆  000000000000
    [EOF]
    ");

    // delete the default workspace (should not abandon commit since not empty)
    main_dir
        .run_jj(["workspace", "forget", "default"])
        .success();
    insta::assert_snapshot!(get_log_output(&main_dir), @"
    ○  94f41578a9e1 fourth@ second@ third@
    │ ○  006bd1130b84
    ├─╯
    ◆  000000000000
    [EOF]
    ");

    // delete the second workspace (should not abandon commit since other workspaces
    // still have commit checked out)
    main_dir.run_jj(["workspace", "forget", "second"]).success();
    insta::assert_snapshot!(get_log_output(&main_dir), @"
    ○  94f41578a9e1 fourth@ third@
    │ ○  006bd1130b84
    ├─╯
    ◆  000000000000
    [EOF]
    ");

    // delete the last 2 workspaces (commit should be abandoned now even though
    // forgotten in same tx)
    main_dir
        .run_jj(["workspace", "forget", "third", "fourth"])
        .success();
    insta::assert_snapshot!(get_log_output(&main_dir), @"
    ○  006bd1130b84
    ◆  000000000000
    [EOF]
    ");
}

#[test]
fn test_workspaces_remove_removes_directory() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();

    main_dir
        .run_jj(["workspace", "add", "-r", "@-", "../secondary"])
        .success();
    let secondary_dir = test_env.work_dir("secondary");
    secondary_dir.write_file("secondary_file", "secondary contents");
    secondary_dir.run_jj(["status"]).success();

    assert!(test_env.env_root().join("secondary").is_dir());
    assert!(test_env.env_root().join("secondary/file").is_file());
    assert!(
        test_env
            .env_root()
            .join("secondary/secondary_file")
            .is_file()
    );

    let output = main_dir.run_jj(["workspace", "remove", "secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Removed workspace directory "$TEST_ENV/secondary".
    [EOF]
    "#);

    assert!(!test_env.env_root().join("secondary").exists());

    let output = main_dir.run_jj(["log", "--limit", "3"]);
    insta::assert_snapshot!(output, @"
    @  rlvkpnrz test.user@example.com 2001-02-03 08:05:08 504e3d8c
    │  (empty) (no description set)
    │ ○  pmmvwywv test.user@example.com 2001-02-03 08:05:10 0464fb03
    ├─╯  (no description set)
    ○  qpvuntsm test.user@example.com 2001-02-03 08:05:08 7b22a8cb
    │  initial
    [EOF]
    ");

    main_dir
        .run_jj(["workspace", "add", "-r", "@-", "../secondary"])
        .success();
    assert!(test_env.env_root().join("secondary").is_dir());
}

#[test]
fn test_workspaces_remove_snapshots_before_removal() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();

    main_dir
        .run_jj(["workspace", "add", "../secondary"])
        .success();

    let secondary_dir = test_env.work_dir("secondary");
    secondary_dir.write_file("unsnapshotted.txt", "important data");

    let output = main_dir.run_jj([
        "workspace",
        "remove",
        "secondary",
        "--config=snapshot.max-new-file-size=10",
    ]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    ------- stderr -------
    Warning: Refused to snapshot some files:
      ../secondary/unsnapshotted.txt: 14.0B (14 bytes); the maximum size allowed is 10.0B (10 bytes)
    Hint: This is to prevent large files from being added by accident. To fix this:
      * Add the file(s) to `.gitignore`
      * Run `jj config set --repo snapshot.max-new-file-size 14`
        This will increase the maximum file size allowed for new files, in this repository only.
      * Run `jj --config snapshot.max-new-file-size=14 status`
        This will increase the maximum file size allowed for new files, for this command only.
    Error: Cannot remove workspace 'secondary' with unsnapshotted changes
    [EOF]
    [exit status: 1]
    ");

    assert!(test_env.env_root().join("secondary").exists());

    let output = main_dir.run_jj(["workspace", "remove", "secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Snapshot commit created for workspace 'secondary': 8301ff5c10e7
    Removed workspace directory "$TEST_ENV/secondary".
    [EOF]
    "#);

    assert!(!test_env.env_root().join("secondary").exists());

    let output = main_dir.run_jj(["log", "--summary"]);
    insta::assert_snapshot!(output, @"
    @  rlvkpnrz test.user@example.com 2001-02-03 08:05:08 504e3d8c
    │  (empty) (no description set)
    ○  qpvuntsm test.user@example.com 2001-02-03 08:05:08 7b22a8cb
    │  initial
    │  A file
    │ ○  mzvwutvl test.user@example.com 2001-02-03 08:05:11 8301ff5c
    │ │  SNAPSHOT OF REMOVED WORKSPACE `secondary`
    │ │  A unsnapshotted.txt
    │ ○  pmmvwywv test.user@example.com 2001-02-03 08:05:09 337ba39f
    ├─╯  (empty) (no description set)
    ◆  zzzzzzzz root() 00000000
    [EOF]
    ");
}

#[test]
fn test_workspaces_remove_snapshots_stale_before_removal() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-minitial"]).success();

    main_dir
        .run_jj(["workspace", "add", "-r", "@-", "../secondary"])
        .success();

    let secondary_dir = test_env.work_dir("secondary");
    secondary_dir.write_file("unsnapshotted.txt", "important data");

    main_dir
        .run_jj(["describe", "-rsecondary@", "-mstale"])
        .success();

    let output = main_dir.run_jj(["workspace", "remove", "secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Snapshot commit created for workspace 'secondary': ff0805347b96
    Removed workspace directory "$TEST_ENV/secondary".
    [EOF]
    "#);

    assert!(!test_env.env_root().join("secondary").exists());

    let output = main_dir.run_jj(["log", "--summary"]);
    insta::assert_snapshot!(output, @"
    @  rlvkpnrz test.user@example.com 2001-02-03 08:05:08 504e3d8c
    │  (empty) (no description set)
    │ ○  mzvwutvl test.user@example.com 2001-02-03 08:05:11 ff080534
    │ │  SNAPSHOT OF REMOVED WORKSPACE `secondary`
    │ │  A unsnapshotted.txt
    │ ○  pmmvwywv/1 test.user@example.com 2001-02-03 08:05:09 058f604d (divergent)
    ├─╯  (empty) (no description set)
    │ ○  pmmvwywv/0 test.user@example.com 2001-02-03 08:05:10 8cee6445 (divergent)
    ├─╯  (empty) stale
    ○  qpvuntsm test.user@example.com 2001-02-03 08:05:08 7b22a8cb
    │  initial
    │  A file
    ◆  zzzzzzzz root() 00000000
    [EOF]
    ");
}

#[test]
fn test_workspaces_remove_colocated() {
    let test_env = TestEnvironment::default();
    test_env.add_config("git.colocate = true");
    test_env
        .run_jj_in(".", ["git", "init", "--colocate", "main"])
        .success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();
    main_dir
        .run_jj(["workspace", "add", "../secondary"])
        .success();
    assert!(test_env.env_root().join("secondary/.git").is_file());

    let output = main_dir.run_jj(["workspace", "remove", "secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Removed Git worktree for "$TEST_ENV/secondary".
    Removed workspace directory "$TEST_ENV/secondary".
    [EOF]
    "#);
    assert!(!test_env.env_root().join("secondary").exists());

    let main_repo = git::open(test_env.env_root().join("main"));
    assert_eq!(git_worktree_ids(&main_repo), [] as [String; 0]);
}

#[test]
fn test_workspaces_remove_requires_writable_working_copy() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir
        .run_jj(["workspace", "add", "../secondary"])
        .success();
    let secondary_dir = test_env.work_dir("secondary");
    secondary_dir.write_file("unsnapshotted.txt", "important data");

    let output = main_dir.run_jj(["--ignore-working-copy", "workspace", "remove", "secondary"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: This command must be able to update the working copy.
    Hint: Don't use --ignore-working-copy.
    Hint: Use `jj workspace forget` to stop tracking a workspace without deleting files.
    [EOF]
    [exit status: 1]
    ");
    assert!(
        test_env
            .env_root()
            .join("secondary/unsnapshotted.txt")
            .is_file()
    );

    let output = main_dir.run_jj(["--at-op=@-", "workspace", "remove", "secondary"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: This command must be able to update the working copy.
    Hint: Don't use --at-op.
    Hint: Use `jj workspace forget` to stop tracking a workspace without deleting files.
    [EOF]
    [exit status: 1]
    ");
    assert!(
        test_env
            .env_root()
            .join("secondary/unsnapshotted.txt")
            .is_file()
    );

    let output = main_dir.run_jj([
        "--no-integrate-operation",
        "workspace",
        "remove",
        "secondary",
    ]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: This command must be able to update the working copy.
    Hint: Don't use --no-integrate-operation.
    Hint: Use `jj workspace forget` to stop tracking a workspace without deleting files.
    [EOF]
    [exit status: 1]
    ");
    assert!(
        test_env
            .env_root()
            .join("secondary/unsnapshotted.txt")
            .is_file()
    );
}

#[test]
fn test_workspaces_remove_refuses_main_workspace() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    let output = main_dir.run_jj(["workspace", "remove", "default"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: Cannot remove workspace 'default' because it contains the repository
    [EOF]
    [exit status: 1]
    ");
    assert!(test_env.env_root().join("main/.jj/repo").is_dir());
}

#[test]
fn test_workspaces_remove_refuses_foreign_repository() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();
    main_dir
        .run_jj(["workspace", "add", "../secondary"])
        .success();

    // Replace the recorded workspace directory with an unrelated repository.
    std::fs::remove_dir_all(test_env.env_root().join("secondary")).unwrap();
    test_env
        .run_jj_in(".", ["git", "init", "secondary"])
        .success();

    let output = main_dir.run_jj(["workspace", "remove", "secondary"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: Cannot remove workspace 'secondary' because it belongs to another repository
    Hint: Use `jj workspace forget` to stop tracking a workspace without deleting files.
    [EOF]
    [exit status: 1]
    ");
    assert!(test_env.env_root().join("secondary/.jj").is_dir());
}

#[test]
fn test_workspaces_remove_current_workspace() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir
        .run_jj(["workspace", "add", "../secondary"])
        .success();
    let output = main_dir.run_jj(["-R", "../secondary", "workspace", "remove", "secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Warning: The current workspace 'secondary' no longer exists after this operation. The working copy was left untouched.
    Hint: Restore to an operation that contains the workspace (e.g. `jj undo` or `jj redo`).
    Removed workspace directory "$TEST_ENV/secondary".
    [EOF]
    "#);
    assert!(!test_env.env_root().join("secondary").exists());
}

#[test]
fn test_list_workspaces_template() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();
    main_dir
        .run_jj(["workspace", "add", "--name", "second", "../secondary"])
        .success();

    // Default template
    let output = main_dir.run_jj(["workspace", "list", "--color=always"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    [1m[38;5;2mdefault[39m (current): [39m.[39m [38;5;13mr[38;5;8mlvkpnrz[39m [38;5;12m5[38;5;8m04e3d8c[39m [38;5;10m(empty)[39m [38;5;10m(no description set)[39m[0m
    [38;5;2msecond[39m: [39m../secondary[39m [1m[38;5;5mp[0m[38;5;8mmmvwywv[39m [1m[38;5;4m3[0m[38;5;8m37ba39f[39m [38;5;2m(empty)[39m [38;5;2m(no description set)[39m
    [EOF]
    ");

    let template = indoc! {r#"
        separate(" ",
            name ++ ":",
            target.commit_id().short(),
            if(current_workspace, "(current workspace)"),
            if(target.current_working_copy(), "(current @)"),
        ) ++ "\n"
    "#};

    // "current_working_copy" should point to the workspace we operate on
    let output = main_dir.run_jj(["workspace", "list", "-T", template]);
    insta::assert_snapshot!(output, @"
    default: 504e3d8c1bcd (current workspace) (current @)
    second: 337ba39f440e
    [EOF]
    ");

    let output = secondary_dir.run_jj(["workspace", "list", "-T", template]);
    insta::assert_snapshot!(output, @"
    default: 504e3d8c1bcd
    second: 337ba39f440e (current workspace) (current @)
    [EOF]
    ");

    // Make multiple workspaces point to the same commit.
    secondary_dir.run_jj(["edit", "default@"]).success();

    let output = main_dir.run_jj(["workspace", "list", "-T", template]);
    insta::assert_snapshot!(output, @"
    default: 504e3d8c1bcd (current workspace) (current @)
    second: 504e3d8c1bcd (current @)
    [EOF]
    ");
    let output = secondary_dir.run_jj(["workspace", "list", "-T", template]);
    insta::assert_snapshot!(output, @"
    default: 504e3d8c1bcd (current @)
    second: 504e3d8c1bcd (current workspace) (current @)
    [EOF]
    ");
}

#[test]
fn test_list_workspaces_template_root() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir
        .run_jj(["workspace", "add", "--name", "second", "../secondary"])
        .success();

    let template = r#"name ++ ": " ++ root ++ "\n""#;
    let output = main_dir.run_jj(["workspace", "list", "-T", template]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default: $TEST_ENV/main
    second: $TEST_ENV/secondary
    [EOF]
    ");

    let template = r#"name ++ ": " ++ if(root, root ++ " " ++ root.relative()) ++ "\n""#;
    let output = main_dir.run_jj(["workspace", "list", "-T", template]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default: $TEST_ENV/main .
    second: $TEST_ENV/secondary ../secondary
    [EOF]
    ");

    let template = r#"name ++ ": " ++ if(root, root.relative()) ++ "\n""#;
    let output = main_dir.run_jj(["workspace", "list", "-T", template]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default: .
    second: ../secondary
    [EOF]
    ");
}

#[test]
fn test_list_workspaces_template_root_unavailable() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir
        .run_jj(["workspace", "add", "--name", "second", "../secondary"])
        .success();
    std::fs::remove_dir_all(test_env.env_root().join("secondary")).unwrap();

    let template = r#"name ++ ": " ++ root ++ "\n""#;
    let output = main_dir.run_jj(["workspace", "list", "-T", template]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default: $TEST_ENV/main
    second: $TEST_ENV/secondary
    [EOF]
    ");

    let template = r#"name ++ ": " ++ if(root, root.relative()) ++ "\n""#;
    let output = main_dir.run_jj(["workspace", "list", "-T", template]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default: .
    second: ../secondary
    [EOF]
    ");

    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . qpvuntsm e8849ae1 (empty) (no description set)
    second: ../secondary uuqppmxq 94f41578 (empty) (no description set)
    [EOF]
    ");
}

/// Test getting the workspace root from primary and secondary workspaces
#[test]
fn test_workspaces_root() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");

    let output = main_dir.run_jj(["workspace", "root"]);
    insta::assert_snapshot!(output, @"
    $TEST_ENV/main
    [EOF]
    ");
    let main_subdir_dir = main_dir.create_dir("subdir");
    let output = main_subdir_dir.run_jj(["workspace", "root"]);
    insta::assert_snapshot!(output, @"
    $TEST_ENV/main
    [EOF]
    ");

    main_dir
        .run_jj(["workspace", "add", "--name", "secondary", "../secondary"])
        .success();
    // Explicitly request root of 'secondary' workspace from main workspace
    let output = main_dir.run_jj(["workspace", "root", "--name", "secondary"]);
    insta::assert_snapshot!(output, @"
    $TEST_ENV/secondary
    [EOF]
    ");
    let output = secondary_dir.run_jj(["workspace", "root"]);
    insta::assert_snapshot!(output, @"
    $TEST_ENV/secondary
    [EOF]
    ");
    let secondary_subdir_dir = secondary_dir.create_dir("subdir");
    let output = secondary_subdir_dir.run_jj(["workspace", "root"]);
    insta::assert_snapshot!(output, @"
    $TEST_ENV/secondary
    [EOF]
    ");
}

#[test]
fn test_workspaces_relative_path() -> TestResult {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir
        .run_jj(["workspace", "add", "../secondary"])
        .success();

    let repo_file = test_env.env_root().join("secondary/.jj/repo");
    let repo_path_bytes = std::fs::read(&repo_file)?;
    let stored_path = String::from_utf8(repo_path_bytes)?;
    assert_eq!(stored_path, "../../main/.jj/repo");

    let secondary_dir = test_env.work_dir("secondary");
    let output = secondary_dir.run_jj(["status"]);
    insta::assert_snapshot!(output, @"
    The working copy has no changes.
    Working copy  (@) : uuqppmxq 94f41578 (empty) (no description set)
    Parent commit (@-): zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    ");

    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . qpvuntsm e8849ae1 (empty) (no description set)
    secondary: ../secondary uuqppmxq 94f41578 (empty) (no description set)
    [EOF]
    ");

    let output = secondary_dir.run_jj(["workspace", "root"]);
    insta::assert_snapshot!(output, @"
    $TEST_ENV/secondary
    [EOF]
    ");

    let secondary_subdir = secondary_dir.create_dir("subdir");
    let output = secondary_subdir.run_jj(["workspace", "root"]);
    insta::assert_snapshot!(output, @"
    $TEST_ENV/secondary
    [EOF]
    ");

    let output = main_dir.run_jj(["workspace", "root", "--name", "secondary"]);
    insta::assert_snapshot!(output, @"
    $TEST_ENV/secondary
    [EOF]
    ");
    Ok(())
}

#[test]
fn test_workspaces_root_unavailable() -> TestResult {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir
        .run_jj(["workspace", "add", "../secondary"])
        .success();

    std::fs::remove_dir_all(test_env.env_root().join("secondary"))?;

    let output = main_dir.run_jj(["workspace", "root", "--name", "secondary"]);
    insta::assert_snapshot!(output.normalize_backslash().strip_stderr_last_line(), @"
    $TEST_ENV/secondary
    [EOF]
    ------- stderr -------
    Warning: Cannot access workspace path: $TEST_ENV/secondary
    [EOF]
    ");
    Ok(())
}

#[test]
fn test_debug_snapshot() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    work_dir.write_file("file", "contents");
    work_dir.run_jj(["util", "snapshot"]).success();
    let output = work_dir.run_jj(["op", "log"]);
    insta::assert_snapshot!(output, @"
    @  62b5d8dfab94 test-username@host.example.com default@ 2001-02-03 04:05:08.000 +07:00 - 2001-02-03 04:05:08.000 +07:00
    │  snapshot working copy
    │  args: jj util snapshot
    ○  f63ee16f9553 test-username@host.example.com 2001-02-03 04:05:07.000 +07:00 - 2001-02-03 04:05:07.000 +07:00
    │  add workspace 'default'
    ○  000000000000 root()
    [EOF]
    ");
    work_dir.run_jj(["describe", "-m", "initial"]).success();
    let output = work_dir.run_jj(["op", "log"]);
    insta::assert_snapshot!(output, @"
    @  d90fc7eaed20 test-username@host.example.com default@ 2001-02-03 04:05:10.000 +07:00 - 2001-02-03 04:05:10.000 +07:00
    │  describe commit 006bd1130b84e90ab082adeabd7409270d5a86da
    │  args: jj describe -m initial
    ○  62b5d8dfab94 test-username@host.example.com default@ 2001-02-03 04:05:08.000 +07:00 - 2001-02-03 04:05:08.000 +07:00
    │  snapshot working copy
    │  args: jj util snapshot
    ○  f63ee16f9553 test-username@host.example.com 2001-02-03 04:05:07.000 +07:00 - 2001-02-03 04:05:07.000 +07:00
    │  add workspace 'default'
    ○  000000000000 root()
    [EOF]
    ");
}

#[test]
fn test_workspaces_rename_nothing_changed() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let output = main_dir.run_jj(["workspace", "rename", "default"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Nothing changed.
    [EOF]
    ");
}

#[test]
fn test_workspaces_rename_new_workspace_name_already_used() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    main_dir
        .run_jj(["workspace", "add", "--name", "second", "../secondary"])
        .success();
    let output = main_dir.run_jj(["workspace", "rename", "second"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: Failed to rename a workspace
    Caused by: Workspace second already exists
    [EOF]
    [exit status: 1]
    ");
}

#[test]
fn test_workspaces_remove_undo_readd() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();

    main_dir
        .run_jj(["workspace", "add", "../secondary"])
        .success();
    assert!(test_env.env_root().join("secondary").is_dir());

    main_dir
        .run_jj(["workspace", "remove", "secondary"])
        .success();
    assert!(!test_env.env_root().join("secondary").exists());

    let output = main_dir.run_jj(["undo"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    ------- stderr -------
    Warning: Undoing a workspace removal restores the workspace, but does not restore the workspace directory.
    Hint: Run `jj workspace forget` then `jj workspace add` to recreate the directory.
    Undid operation: 658813fd1183 (2001-02-03 08:05:10) remove workspace secondary
    Restored to operation: 7854baeee5c6 (2001-02-03 08:05:09) create initial working-copy commit in workspace secondary
    [EOF]
    ");

    // Removing a workspace deletes its store path, so undo cannot restore it.
    let output = main_dir.run_jj(["workspace", "root", "--name", "secondary"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: Workspace has no recorded path: secondary
    [EOF]
    [exit status: 1]
    ");

    main_dir
        .run_jj(["workspace", "forget", "secondary"])
        .success();
    main_dir
        .run_jj(["workspace", "add", "../secondary"])
        .success();
    assert!(test_env.env_root().join("secondary").is_dir());

    let output = main_dir.run_jj(["workspace", "root", "--name", "secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    $TEST_ENV/secondary
    [EOF]
    ");
}

#[test]
fn test_workspaces_rename_forgotten_workspace() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    main_dir
        .run_jj(["workspace", "add", "--name", "second", "../secondary"])
        .success();
    main_dir.run_jj(["workspace", "forget", "second"]).success();
    let secondary_dir = test_env.work_dir("secondary");
    let output = secondary_dir.run_jj(["workspace", "rename", "third"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: The current workspace 'second' is not tracked in the repo.
    [EOF]
    [exit status: 1]
    ");
}

#[test]
fn test_workspaces_rename_workspace() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    main_dir
        .run_jj(["workspace", "add", "--name", "second", "../secondary"])
        .success();
    let secondary_dir = test_env.work_dir("secondary");

    // Both workspaces show up when we list them
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . qpvuntsm e8849ae1 (empty) (no description set)
    second: ../secondary uuqppmxq 94f41578 (empty) (no description set)
    [EOF]
    ");

    let output = secondary_dir.run_jj(["workspace", "rename", "third"]);
    insta::assert_snapshot!(output, @"");

    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . qpvuntsm e8849ae1 (empty) (no description set)
    third: ../secondary uuqppmxq 94f41578 (empty) (no description set)
    [EOF]
    ");

    // Can see the working-copy commit in each workspace in the log output.
    insta::assert_snapshot!(get_log_output(&main_dir), @"
    @  e8849ae12c70 default@
    │ ○  94f41578a9e1 third@
    ├─╯
    ◆  000000000000
    [EOF]
    ");
    insta::assert_snapshot!(get_log_output(&secondary_dir), @"
    @  94f41578a9e1 third@
    │ ○  e8849ae12c70 default@
    ├─╯
    ◆  000000000000
    [EOF]
    ");

    // The new workspace root is recorded and accessible
    let output = main_dir.run_jj(["workspace", "root", "--name", "secondary"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: No such workspace: secondary
    [EOF]
    [exit status: 1]
    ");
    let output = main_dir.run_jj(["workspace", "root", "--name", "third"]);
    insta::assert_snapshot!(output, @"
    $TEST_ENV/secondary
    [EOF]
    ");
}

#[test]
fn test_workspaces_rename_workspace_from_before_workspace_store() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.remove_dir_all(".jj/repo/workspace_store");

    let output = main_dir.run_jj(["workspace", "rename", "third"]);
    insta::assert_snapshot!(output, @"");

    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output, @"
    third (current): qpvuntsm e8849ae1 (empty) (no description set)
    [EOF]
    ");

    // The workspace root is not in the store
    let output = main_dir.run_jj(["workspace", "root", "--name", "third"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: Workspace has no recorded path: third
    [EOF]
    [exit status: 1]
    ");

    let output = main_dir.run_jj(["workspace", "list", "-T", r#"name ++ ": " ++ root ++ "\n""#]);
    insta::assert_snapshot!(output, @"
    third: 
    [EOF]
    ");
}

#[test]
fn test_workspaces_add_forget_colocated() {
    let test_env = TestEnvironment::default();
    test_env.add_config("git.colocate = true");
    test_env
        .run_jj_in(".", ["git", "init", "--colocate", "main"])
        .success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();

    // `--no-colocate` overrides the colocated default.
    let output = main_dir.run_jj(["workspace", "add", "--no-colocate", "../flag-off"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "../flag-off"
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: pmmvwywv 337ba39f (empty) (no description set)
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);
    assert!(!test_env.env_root().join("flag-off/.git").exists());

    // So does `git.colocate = false`, even though the main workspace is
    // colocated.
    let output = main_dir.run_jj([
        "workspace",
        "add",
        "--config=git.colocate=false",
        "../config-off",
    ]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "../config-off"
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: rzvqmyuk 42960ba4 (empty) (no description set)
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);
    assert!(!test_env.env_root().join("config-off/.git").exists());

    // ...but `--colocate` overrides that in turn.
    let output = main_dir.run_jj([
        "workspace",
        "add",
        "--config=git.colocate=false",
        "--colocate",
        "../flag-on",
    ]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created Git worktree for the new workspace.
    Created workspace in "../flag-on"
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: zxsnswpr b9671a25 (empty) (no description set)
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);
    assert!(test_env.env_root().join("flag-on/.git").is_file());

    // With neither flag, a colocated main workspace and `git.colocate = true`
    // create a worktree.
    let output = main_dir.run_jj(["workspace", "add", "-r", "@-", "../secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created Git worktree for the new workspace.
    Created workspace in "../secondary"
    Working copy  (@) now at: nppvrztz 0bfa7004 (empty) (no description set)
    Parent commit (@-)      : qpvuntsm 7b22a8cb initial
    Added 1 files, modified 0 files, removed 0 files
    [EOF]
    "#);
    assert!(test_env.env_root().join("secondary/.git").is_file());

    // The new workspace's .jj directory must be excluded, or Git would report
    // it as untracked in the worktree.
    assert!(
        test_env
            .env_root()
            .join("secondary/.jj/.gitignore")
            .is_file()
    );
    let secondary_repo = git::open(test_env.env_root().join("secondary"));
    insta::assert_debug_snapshot!(git::status(&secondary_repo), @r#"
    [
        GitStatus {
            path: ".jj/.gitignore",
            status: Worktree(
                Ignored,
            ),
        },
        GitStatus {
            path: ".jj/repo",
            status: Worktree(
                Ignored,
            ),
        },
        GitStatus {
            path: ".jj/working_copy",
            status: Worktree(
                Ignored,
            ),
        },
    ]
    "#);

    // The child workspace reports itself as colocated.
    let secondary_dir = test_env.work_dir("secondary");
    let output = secondary_dir.run_jj(["git", "colocation", "status", "--quiet"]);
    insta::assert_snapshot!(output, @"
    Workspace 'secondary' is currently colocated with Git.
    Last imported/exported Git HEAD: 7b22a8cbe888adcb4d5ff6dd46a38049e870c6ab
    [EOF]
    ");

    // Forgetting the workspace disconnects the worktree, but leaves the
    // directory contents in place.
    let output = main_dir.run_jj(["workspace", "forget", "secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Removed Git worktree for "$TEST_ENV/secondary".
    [EOF]
    "#);
    assert!(!test_env.env_root().join("secondary/.git").exists());
    assert!(test_env.env_root().join("secondary/file").is_file());

    // Git no longer knows about the worktree, but the others are untouched,
    // and no worktree left behind the branch `git worktree add --orphan`
    // insisted on naming.
    let main_repo = git::open(test_env.env_root().join("main"));
    assert_eq!(git_worktree_ids(&main_repo), ["flag-on"]);
    assert_eq!(local_branches(&main_repo), [] as [String; 0]);
}

#[test]
fn test_workspaces_add_colocated_at_revision() {
    let test_env = TestEnvironment::default();
    test_env.add_config("git.colocate = true");
    test_env
        .run_jj_in(".", ["git", "init", "--colocate", "main"])
        .success();
    let main_dir = test_env.work_dir("main");

    // Build a chain of commits so the target is neither the tip nor the root.
    main_dir.write_file("file1", "one\n");
    main_dir.run_jj(["commit", "-m", "one"]).success();
    main_dir.write_file("file2", "two\n");
    main_dir.run_jj(["commit", "-m", "two"]).success();
    main_dir.write_file("file3", "three\n");
    main_dir.run_jj(["commit", "-m", "three"]).success();

    // `@---` is the commit that added file1.
    let target = main_dir
        .run_jj(["log", "--no-graph", "-r", "@---", "-T", "commit_id"])
        .success()
        .stdout
        .raw()
        .trim()
        .to_owned();

    let output = main_dir.run_jj(["workspace", "add", "-r", "@---", "../secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created Git worktree for the new workspace.
    Created workspace in "../secondary"
    Working copy  (@) now at: nppvrztz 514d6d42 (empty) (no description set)
    Parent commit (@-)      : qpvuntsm 44945a23 one
    Added 1 files, modified 0 files, removed 0 files
    [EOF]
    "#);

    // Git HEAD must be the revision that was asked for, not the main
    // workspace's HEAD.
    let secondary_repo = git::open(test_env.env_root().join("secondary"));
    assert_eq!(git_head(&secondary_repo), target);

    // jj, not git, is what populates the working copy, so only the files that
    // exist at the target revision should be present.
    assert!(test_env.env_root().join("secondary/file1").is_file());
    assert!(!test_env.env_root().join("secondary/file2").exists());
    assert!(!test_env.env_root().join("secondary/file3").exists());

    // Git and jj must agree about the state of that working copy: Git has to
    // read the worktree's own HEAD and index, not the main workspace's.
    let secondary_dir = test_env.work_dir("secondary");
    secondary_dir.write_file("file1", "modified in secondary\n");
    insta::assert_snapshot!(secondary_dir.run_jj(["diff"]), @"
    Modified regular file file1:
       1     : one
            1: modified in secondary
    [EOF]
    ");
    insta::assert_debug_snapshot!(git::status(&secondary_repo), @r#"
    [
        GitStatus {
            path: ".jj/.gitignore",
            status: Worktree(
                Ignored,
            ),
        },
        GitStatus {
            path: ".jj/repo",
            status: Worktree(
                Ignored,
            ),
        },
        GitStatus {
            path: ".jj/working_copy",
            status: Worktree(
                Ignored,
            ),
        },
        GitStatus {
            path: "file1",
            status: Worktree(
                Modified,
            ),
        },
    ]
    "#);
}

#[test]
fn test_workspaces_add_colocated_unborn_head() {
    let test_env = TestEnvironment::default();
    test_env.add_config("git.colocate = true");
    test_env
        .run_jj_in(".", ["git", "init", "--colocate", "main"])
        .success();
    let main_dir = test_env.work_dir("main");

    // A repo with no commits is fine: the worktree is created with an unborn
    // HEAD rather than being refused.
    let output = main_dir.run_jj(["workspace", "add", "../secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created Git worktree for the new workspace.
    Created workspace in "../secondary"
    Working copy  (@) now at: uuqppmxq 94f41578 (empty) (no description set)
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);
    let secondary_repo = git::open(test_env.env_root().join("secondary"));
    assert_eq!(git_head(&secondary_repo), "refs/jj/root");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();

    // Same for a workspace whose working-copy commit has the root commit as
    // its parent: there is no Git commit to point HEAD at, so it must land on
    // jj's unborn placeholder.
    let output = main_dir.run_jj(["workspace", "add", "-r", "root()", "../tertiary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created Git worktree for the new workspace.
    Created workspace in "../tertiary"
    Working copy  (@) now at: rzvqmyuk 42960ba4 (empty) (no description set)
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);
    let tertiary_repo = git::open(test_env.env_root().join("tertiary"));
    assert_eq!(git_head(&tertiary_repo), "refs/jj/root");
    assert!(!test_env.env_root().join("tertiary/file").exists());
}

/// Returns the repo's Git HEAD: the ref name if HEAD points at a ref, or the
/// commit id if HEAD is detached.
fn git_head(repo: &gix::Repository) -> String {
    match repo.head().unwrap().detach_repo() {
        gix::HeadOwned::Unborn(name) => name.as_bstr().to_string(),
        gix::HeadOwned::Symbolic(reference) => reference.name.as_bstr().to_string(),
        gix::HeadOwned::Detached { target, .. } => target.to_string(),
    }
}

fn local_branches(repo: &gix::Repository) -> Vec<String> {
    let mut names = repo
        .references()
        .unwrap()
        .local_branches()
        .unwrap()
        .map(|reference| reference.unwrap().name().as_bstr().to_string())
        .collect::<Vec<_>>();
    names.sort();
    names
}

/// Returns the ids of the linked Git worktrees registered in the repo.
fn git_worktree_ids(repo: &gix::Repository) -> Vec<String> {
    let mut ids = repo
        .worktrees()
        .unwrap()
        .iter()
        .map(|proxy| proxy.id().unwrap().to_string())
        .collect::<Vec<_>>();
    ids.sort();
    ids
}

#[must_use]
fn get_log_output(work_dir: &TestWorkDir) -> CommandOutput {
    let template = r#"
    separate(" ",
      commit_id.short(),
      bookmarks,
      working_copies,
      if(divergent, "(divergent)"),
      surround('"', '"', description.first_line()),
    )
    "#;
    work_dir.run_jj(["log", "-T", template, "-r", "all()"])
}
