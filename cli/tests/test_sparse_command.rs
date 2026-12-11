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

use std::io::Write as _;

use testutils::TestResult;

use crate::common::TestEnvironment;
#[cfg(unix)]
use crate::common::to_toml_value;

#[test]
fn test_sparse_manage_patterns() {
    let mut test_env = TestEnvironment::default();
    let edit_script = test_env.set_up_fake_editor();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    // Write some files to the working copy
    work_dir.write_file("file1", "contents");
    work_dir.write_file("file2", "contents");
    work_dir.write_file("file3", "contents");

    // By default, all files are tracked
    let output = work_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"
    + all()
    [EOF]
    ");

    // Can stop tracking all files
    let output = work_dir.run_jj(["sparse", "set", "--clear"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Added 0 files, modified 0 files, removed 3 files
    [EOF]
    ");
    // The list is now empty
    let output = work_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"");
    // They're removed from the working copy
    assert!(!work_dir.root().join("file1").exists());
    assert!(!work_dir.root().join("file2").exists());
    assert!(!work_dir.root().join("file3").exists());
    // But they're still in the commit
    let output = work_dir.run_jj(["file", "list"]);
    insta::assert_snapshot!(output, @"
    file1
    file2
    file3
    [EOF]
    ");

    // Can `--include` a few files
    let output = work_dir.run_jj(["sparse", "set", "--include", "file2", "--include", "file3"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Added 2 files, modified 0 files, removed 0 files
    [EOF]
    ");
    let output = work_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"
    + file2
    + file3
    [EOF]
    ");
    assert!(!work_dir.root().join("file1").exists());
    assert!(work_dir.root().join("file2").exists());
    assert!(work_dir.root().join("file3").exists());

    // Can combine `--include` and `--exclude`
    let output = work_dir.run_jj([
        "sparse",
        "set",
        "--include",
        "file1",
        "--exclude",
        "file2",
        "--exclude",
        "file3",
    ]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Added 1 files, modified 0 files, removed 2 files
    [EOF]
    ");
    let output = work_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"
    + file1
    [EOF]
    ");
    assert!(work_dir.root().join("file1").exists());
    assert!(!work_dir.root().join("file2").exists());
    assert!(!work_dir.root().join("file3").exists());

    // Can use `--clear` and `--include`
    let output = work_dir.run_jj(["sparse", "set", "--clear", "--include", "file2"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Added 1 files, modified 0 files, removed 1 files
    [EOF]
    ");
    let output = work_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"
    + file2
    [EOF]
    ");
    assert!(!work_dir.root().join("file1").exists());
    assert!(work_dir.root().join("file2").exists());
    assert!(!work_dir.root().join("file3").exists());

    // Run commands in sub directory to ensure that edited patterns are parsed
    // as workspace-relative paths, not cwd-relative ones.
    let sub_dir = work_dir.create_dir("sub");

    // Can reset back to all files
    let output = sub_dir.run_jj(["sparse", "reset"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Added 2 files, modified 0 files, removed 0 files
    [EOF]
    ");
    let output = sub_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"
    + all()
    [EOF]
    ");
    assert!(work_dir.root().join("file1").exists());
    assert!(work_dir.root().join("file2").exists());
    assert!(work_dir.root().join("file3").exists());

    // Can edit with editor
    let edit_patterns = |patterns: &[&str]| {
        let mut file = std::fs::File::create(&edit_script).unwrap();
        file.write_all(b"dump patterns0\0write\n").unwrap();
        for pattern in patterns {
            file.write_all(pattern.as_bytes()).unwrap();
            file.write_all(b"\n").unwrap();
        }
    };
    let read_patterns = || std::fs::read_to_string(test_env.env_root().join("patterns0")).unwrap();

    edit_patterns(&["+ file1"]);
    let output = sub_dir.run_jj(["sparse", "edit"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Added 0 files, modified 0 files, removed 2 files
    [EOF]
    ");
    insta::assert_snapshot!(read_patterns(), @r#"
    + all()
    JJ: Each line adds (+) or removes (-) the files matched by a fileset expression,
    JJ: starting from no files. Paths are relative to the workspace root.
    JJ: Lines starting with "JJ:" are ignored.
    "#);
    let output = sub_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"
    + file1
    [EOF]
    ");

    // Can edit with multiple files
    edit_patterns(&["+ file3", "+file2", "+ file3"]);
    let output = sub_dir.run_jj(["sparse", "edit"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Added 2 files, modified 0 files, removed 1 files
    [EOF]
    ");
    insta::assert_snapshot!(read_patterns(), @r#"
    + file1
    JJ: Each line adds (+) or removes (-) the files matched by a fileset expression,
    JJ: starting from no files. Paths are relative to the workspace root.
    JJ: Lines starting with "JJ:" are ignored.
    "#);
    let output = sub_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"
    + file2
    + file3
    [EOF]
    ");

    // Invalid rules are rejected
    edit_patterns(&["file1"]);
    let output = sub_dir.run_jj(["sparse", "edit"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: Sparse pattern must start with '+' or '-': file1
    [EOF]
    [exit status: 1]
    ");
    edit_patterns(&["+ file1 file2"]);
    let output = sub_dir.run_jj(["sparse", "edit"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: Failed to parse sparse pattern: + file1 file2
    Caused by:  --> 1:7
      |
    1 | file1 file2
      |       ^---
      |
      = expected <EOI>, `|`, `&`, or `~`
    [EOF]
    [exit status: 1]
    ");
    edit_patterns(&["+ ../file1"]);
    let output = sub_dir.run_jj(["sparse", "edit"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Error: Failed to parse sparse pattern: + ../file1
    Caused by:
    1:  --> 1:1
      |
    1 | ../file1
      | ^------^
      |
      = Invalid file pattern
    2: Path "../file1" is not in the repo "."
    3: Invalid component ".." in repo-relative path "../file1"
    [EOF]
    [exit status: 1]
    "#);
}

#[test]
fn test_sparse_set_filesets() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");
    work_dir.write_file("dir/file.md", "");
    work_dir.write_file("dir/file.rs", "");
    work_dir.write_file("dir/sub/file.rs", "");
    work_dir.write_file("other", "");
    let sub_dir = work_dir.dir("dir");

    // Positional arguments replace the patterns. Paths are relative to the
    // current directory.
    let output = sub_dir.run_jj(["sparse", "set", "sub", "glob:*.md"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Added 0 files, modified 0 files, removed 2 files
    [EOF]
    ");
    let output = work_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"
    + dir/sub
    + glob:dir/*.md
    [EOF]
    ");

    // Rules are added in the order they're given
    let output = work_dir.run_jj(["sparse", "set", "--exclude=dir", "--include=dir/sub"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Added 0 files, modified 0 files, removed 1 files
    [EOF]
    ");
    let output = work_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"
    + dir/sub
    [EOF]
    ");
    let output = work_dir.run_jj([
        "sparse",
        "set",
        "--include=all()",
        "--exclude=glob:**/*.rs",
        "--include=dir/sub",
    ]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Added 2 files, modified 0 files, removed 0 files
    [EOF]
    ");
    let output = work_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"
    + all()
    - glob:**/*.rs
    + dir/sub
    [EOF]
    ");

    // Can start from no files
    let output = work_dir.run_jj(["sparse", "set", "--clear", "--include=other"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Added 0 files, modified 0 files, removed 2 files
    [EOF]
    ");
    let output = work_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"
    + other
    [EOF]
    ");

    // `sparse()` refers to the current patterns
    let output = work_dir.run_jj(["sparse", "set", "sparse() | dir ~ dir/sub"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Added 2 files, modified 0 files, removed 0 files
    [EOF]
    ");
    let output = work_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"
    + other
    + dir ~ dir/sub
    [EOF]
    ");
    let output = work_dir.run_jj(["file", "list", "sparse()"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    dir/file.md
    dir/file.rs
    other
    [EOF]
    ");

    // Positional arguments can't be combined with rules
    let output = work_dir.run_jj(["sparse", "set", "dir", "--exclude=dir/sub"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    error: the argument '[FILESETS]...' cannot be used with '--exclude <FILESET>'

    Usage: jj sparse set <FILESETS>...

    For more information, try '--help'.
    [EOF]
    [exit status: 2]
    ");
}

#[test]
fn test_sparse_set_deprecated_flags() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");
    work_dir.write_file("file1", "contents");
    work_dir.write_file("file2", "contents");
    let sub_dir = work_dir.create_dir("sub");

    // Paths are relative to the workspace root, not to the current directory
    let output = sub_dir.run_jj(["sparse", "set", "--add=../file2"]);
    insta::assert_snapshot!(output, @r#"
    ------- stderr -------
    error: invalid value '../file2' for '--add <ADD>': Invalid component ".." in repo-relative path "../file2"

    For more information, try '--help'.
    [EOF]
    [exit status: 2]
    "#);
    let output = sub_dir.run_jj(["sparse", "set", "--clear", "--add=file1", "--add=file2"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Warning: `--add` is deprecated; use `--include` instead
    Hint: `--include` and `--exclude` take fileset expressions with paths relative to the current directory.
    [EOF]
    ");
    let output = sub_dir.run_jj(["sparse", "set", "--remove=file2"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Warning: `--remove` is deprecated; use `--exclude` instead
    Hint: `--include` and `--exclude` take fileset expressions with paths relative to the current directory.
    Added 0 files, modified 0 files, removed 1 files
    [EOF]
    ");
    let output = sub_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"
    + file1
    [EOF]
    ");

    // Can't be combined with the new flags
    let output = sub_dir.run_jj(["sparse", "set", "--add=file2", "--include=../file2"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    error: the argument '--add <ADD>' cannot be used with '--include <FILESET>'

    Usage: jj sparse set [OPTIONS] [FILESETS]...

    For more information, try '--help'.
    [EOF]
    [exit status: 2]
    ");
}

/// Sets up `script` as the editor. The path to the edited file is `$1`.
#[cfg(unix)]
fn set_up_shell_editor(test_env: &TestEnvironment, script: &str) {
    let script_path = test_env.env_root().join("editor.sh");
    std::fs::write(&script_path, script).unwrap();
    let script_path = to_toml_value(script_path.to_str().unwrap());
    test_env.add_config(format!(r#"ui.editor = ["sh", {script_path}]"#));
}

#[cfg(unix)]
#[test]
fn test_sparse_edit_concurrent_change() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");
    work_dir.write_file("file1", "contents");
    work_dir.write_file("file2", "contents");

    // Another command changes the patterns while the editor is open
    let jj_path = assert_cmd::cargo::cargo_bin!("jj");
    set_up_shell_editor(
        &test_env,
        &format!(
            "'{}' sparse set file2\nprintf '+ file1\\n' > \"$1\"\n",
            jj_path.display()
        ),
    );
    let output = work_dir.run_jj(["sparse", "edit"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Added 0 files, modified 0 files, removed 1 files
    Error: Concurrent working copy operation. Try again.
    [EOF]
    [exit status: 1]
    ");
    // The other command's patterns are kept
    let output = work_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"
    + file2
    [EOF]
    ");
}

#[cfg(unix)]
#[test]
fn test_sparse_edit_snapshots_changes_made_while_editing() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");
    work_dir.write_file("file1", "contents");
    work_dir.write_file("file2", "contents");

    // file1 is modified while the editor is open, and removed by the edit
    set_up_shell_editor(
        &test_env,
        "printf modified > file1\nprintf '+ file2\\n' > \"$1\"\n",
    );
    let output = work_dir.run_jj(["sparse", "edit"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Added 0 files, modified 0 files, removed 1 files
    [EOF]
    ");
    assert!(!work_dir.root().join("file1").exists());
    // The modification was recorded before the file was removed
    let output = work_dir.run_jj(["file", "show", "file1"]);
    insta::assert_snapshot!(output, @"modified[EOF]");
}

#[test]
fn test_sparse_edit_rules() {
    let mut test_env = TestEnvironment::default();
    let edit_script = test_env.set_up_fake_editor();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");
    work_dir.write_file("dir/file.md", "");
    work_dir.write_file("dir/file.rs", "");
    work_dir.write_file("dir/sub/file.rs", "");
    work_dir.write_file("other", "");
    let sub_dir = work_dir.dir("dir");

    // Paths are relative to the workspace root, even in a subdirectory
    std::fs::write(
        &edit_script,
        "write\n+ all()\n- dir\n+ dir/sub\n+ glob:dir/*.md\n- other\n",
    )
    .unwrap();
    let output = sub_dir.run_jj(["sparse", "edit"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Added 0 files, modified 0 files, removed 2 files
    [EOF]
    ");
    let output = work_dir.run_jj(["file", "list", "sparse()"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    dir/file.md
    dir/sub/file.rs
    [EOF]
    ");
    let output = work_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"
    + all()
    - dir
    + dir/sub
    + glob:dir/*.md
    - other
    [EOF]
    ");

    // Unchanged rules aren't parsed again, so this alias doesn't change them
    test_env.add_config("fileset-aliases.other = 'dir'");
    std::fs::write(&edit_script, "dump rules").unwrap();
    let output = work_dir.run_jj(["sparse", "edit"]);
    insta::assert_snapshot!(output, @"");
    insta::assert_snapshot!(
        std::fs::read_to_string(test_env.env_root().join("rules")).unwrap(), @r#"
    + all()
    - dir
    + dir/sub
    + glob:dir/*.md
    - other
    JJ: Each line adds (+) or removes (-) the files matched by a fileset expression,
    JJ: starting from no files. Paths are relative to the workspace root.
    JJ: Lines starting with "JJ:" are ignored.
    "#);
    let output = work_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"
    + all()
    - dir
    + dir/sub
    + glob:dir/*.md
    - other
    [EOF]
    ");
}

#[test]
fn test_sparse_editor_avoids_unc() -> TestResult {
    use std::path::PathBuf;

    let mut test_env = TestEnvironment::default();
    let edit_script = test_env.set_up_fake_editor();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    std::fs::write(edit_script, "dump-path path")?;
    work_dir.run_jj(["sparse", "edit"]).success();

    let edited_path = PathBuf::from(std::fs::read_to_string(test_env.env_root().join("path"))?);
    // While `assert!(!edited_path.starts_with("//?/"))` could work here in most
    // cases, it fails when it is not safe to strip the prefix, such as paths
    // over 260 chars.
    assert_eq!(edited_path, dunce::simplified(&edited_path));
    Ok(())
}

#[test]
fn test_sparse_function() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");
    work_dir.write_file("file1", "contents");
    work_dir.write_file("file2", "contents");
    work_dir.run_jj(["sparse", "set", "file1"]).success();

    // `sparse()` matches the paths in the sparse checkout
    let output = work_dir.run_jj(["file", "list", "sparse()"]);
    insta::assert_snapshot!(output, @"
    file1
    [EOF]
    ");
    let output = work_dir.run_jj(["file", "list", "~sparse()"]);
    insta::assert_snapshot!(output, @"
    file2
    [EOF]
    ");
    let output = work_dir.run_jj(["log", "-r", "files(~sparse())", "-T", "description"]);
    insta::assert_snapshot!(output, @"
    @
    │
    ~
    [EOF]
    ");

    // The paths are relative to the workspace root
    let sub_dir = work_dir.create_dir("sub");
    let output = sub_dir.run_jj(["file", "list", "sparse()"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    ../file1
    [EOF]
    ");

    // `sparse()` isn't available in config
    let output = work_dir.run_jj(["status", "--config=snapshot.auto-track='sparse()'"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: Failed to parse fileset: `sparse()` is not available in this context
    Caused by:  --> 1:1
      |
    1 | sparse()
      | ^----^
      |
      = `sparse()` is not available in this context
    [EOF]
    [exit status: 1]
    ");
}
