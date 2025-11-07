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

use crate::common::TestEnvironment;
use crate::common::create_commit_with_files;

#[test]
fn test_track_untrack() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    work_dir.write_file("file1", "initial");
    work_dir.write_file("file1.bak", "initial");
    work_dir.write_file("file2.bak", "initial");
    work_dir.write_file("file3.bak", "initial");
    let target_dir = work_dir.create_dir("target");
    target_dir.write_file("file2", "initial");
    target_dir.write_file("file3", "initial");

    // Run a command so all the files get tracked, then add "*.bak" to the ignore
    // patterns
    work_dir.run_jj(["st"]).success();
    work_dir.write_file(".gitignore", "*.bak\n");
    let files_before = work_dir.run_jj(["file", "list"]).success();

    // Errors out when not run at the head operation
    let output = work_dir.run_jj(["file", "untrack", "file1", "--at-op", "@-"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: This command must be able to update the working copy.
    Hint: Don't use --at-op.
    [EOF]
    [exit status: 1]
    ");
    // Errors out when no path is specified
    let output = work_dir.run_jj(["file", "untrack"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    error: the following required arguments were not provided:
      <FILESETS>...

    Usage: jj file untrack <FILESETS>...

    For more information, try '--help'.
    [EOF]
    [exit status: 2]
    ");
    // Succeeds with a warning when some files are not ignored
    let output = work_dir.run_jj(["file", "untrack", "file1", "file1.bak"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Warning: 'file1' is not ignored and so will not be untracked.
    [EOF]
    ");
    let files_after = work_dir.run_jj(["file", "list"]).success();
    // There should be no changes to the state when there was an error
    insta::assert_snapshot!(files_after.normalize_backslash(), @r"
    .gitignore
    file1
    file2.bak
    file3.bak
    target/file2
    target/file3
    [EOF]
    ");

    // Can untrack a single file
    assert!(files_before.stdout.raw().contains("file2.bak\n"));
    let output = work_dir.run_jj(["file", "untrack", "file2.bak"]);
    insta::assert_snapshot!(output, @"");
    let files_after = work_dir.run_jj(["file", "list"]).success();
    // The file is no longer tracked
    assert!(!files_after.stdout.raw().contains("file2.bak"));
    // Other files that match the ignore pattern are not untracked
    assert!(files_after.stdout.raw().contains("file3.bak"));
    // The files still exist on disk
    assert!(work_dir.root().join("file1.bak").exists());
    assert!(work_dir.root().join("file2.bak").exists());
    assert!(work_dir.root().join("file3.bak").exists());

    // Warns if path doesn't exist
    let output = work_dir.run_jj(["file", "untrack", "nonexistent"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    ------- stderr -------
    Warning: No matching entries for paths: nonexistent
    [EOF]
    ");

    // Errors out when multiple specified files are not ignored
    let output = work_dir.run_jj(["file", "untrack", "target"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    ------- stderr -------
    Warning: 'target/file2' and 1 other files are not ignored and will not be untracked.
    [EOF]
    ");

    // Can untrack after adding to ignore patterns
    work_dir.write_file(".gitignore", "*.bak\ntarget/\n");
    let output = work_dir.run_jj(["file", "untrack", "target"]);
    insta::assert_snapshot!(output, @"");
    let files_after = work_dir.run_jj(["file", "list"]).success();
    assert!(!files_after.stdout.raw().contains("target"));
}

#[test]
fn test_untrack_conflicted_file_not_ignored() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    create_commit_with_files(&work_dir, "base", &[], &[("file", "base\n")]);
    create_commit_with_files(&work_dir, "a", &["base"], &[("file", "a\n")]);
    create_commit_with_files(&work_dir, "b", &["base"], &[("file", "b\n")]);
    create_commit_with_files(&work_dir, "conflict", &["a", "b"], &[]);
    let output = work_dir.run_jj(["resolve", "--list"]);
    insta::assert_snapshot!(output, @"
    file    2-sided conflict
    [EOF]
    ");

    // The file isn't ignored, so it stays tracked, and it must still be a
    // conflict rather than a regular file with materialized conflict markers.
    let output = work_dir.run_jj(["file", "untrack", "file"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Warning: 'file' is not ignored and so will not be untracked.
    [EOF]
    ");
    let output = work_dir.run_jj(["resolve", "--list"]);
    insta::assert_snapshot!(output, @"
    file    2-sided conflict
    [EOF]
    ");
}

#[test]
fn test_track_untrack_sparse() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    work_dir.write_file("file1", "contents");
    work_dir.write_file("file2", "contents");

    // When untracking a file that's not included in the sparse working copy, it
    // doesn't need to be ignored (because it won't be automatically added
    // back).
    let output = work_dir.run_jj(["file", "list"]);
    insta::assert_snapshot!(output, @"
    file1
    file2
    [EOF]
    ");
    work_dir
        .run_jj(["sparse", "set", "--clear", "--add", "file1"])
        .success();
    let output = work_dir.run_jj(["file", "untrack", "file2"]);
    insta::assert_snapshot!(output, @"");
    let output = work_dir.run_jj(["file", "list"]);
    insta::assert_snapshot!(output, @"
    file1
    [EOF]
    ");
    // Trying to manually track a file that's not included in the sparse working has
    // no effect. TODO: At least a warning would be useful
    let output = work_dir.run_jj(["file", "track", "file2"]);
    insta::assert_snapshot!(output, @"");
    let output = work_dir.run_jj(["file", "list"]);
    insta::assert_snapshot!(output, @"
    file1
    [EOF]
    ");
}

#[test]
fn test_auto_track() {
    let test_env = TestEnvironment::default();
    test_env.add_config(r#"snapshot.auto-track = 'glob:*.rs'"#);
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    work_dir.write_file("file1.rs", "initial");
    work_dir.write_file("file2.md", "initial");
    work_dir.write_file("file3.md", "initial");

    // Only configured paths get auto-tracked
    let output = work_dir.run_jj(["file", "list"]);
    insta::assert_snapshot!(output, @"
    file1.rs
    [EOF]
    ");

    // Can manually track paths
    let output = work_dir.run_jj(["file", "track", "file3.md"]);
    insta::assert_snapshot!(output, @"");
    let output = work_dir.run_jj(["file", "list"]);
    insta::assert_snapshot!(output, @"
    file1.rs
    file3.md
    [EOF]
    ");

    // Can manually untrack paths
    let output = work_dir.run_jj(["file", "untrack", "file3.md"]);
    insta::assert_snapshot!(output, @"");
    let output = work_dir.run_jj(["file", "list"]);
    insta::assert_snapshot!(output, @"
    file1.rs
    [EOF]
    ");

    // CWD-relative paths in `snapshot.auto-track` are evaluated from the repo root
    let sub_dir = work_dir.create_dir("sub");
    sub_dir.write_file("file1.rs", "initial");
    let output = sub_dir.run_jj(["file", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    ../file1.rs
    [EOF]
    ");

    // But `jj file track` wants CWD-relative paths
    let output = sub_dir.run_jj(["file", "track", "file1.rs"]);
    insta::assert_snapshot!(output, @"");
    let output = sub_dir.run_jj(["file", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    ../file1.rs
    file1.rs
    [EOF]
    ");
}

#[test]
fn test_untrack_ignored() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    // Add two files
    work_dir.write_file("file1", "initial");
    work_dir.write_file("file1.bak", "initial");
    work_dir.run_jj(["commit", "-m", "add files"]).success();

    // Add one of them to .gitignore
    work_dir.write_file(".gitignore", "*.bak\n");
    work_dir.run_jj(["commit", "-m", "add gitignore"]).success();

    // Ensure the file in .gitignore is still tracked
    let output = work_dir.run_jj(["file", "list"]);
    insta::assert_snapshot!(output, @r"
    .gitignore
    file1
    file1.bak
    [EOF]
    ");

    // Untrack everything, only the bak file is actually removed
    let output = work_dir.run_jj(["file", "untrack", "."]);
    insta::assert_snapshot!(output, @r"
    ------- stderr -------
    Warning: '.gitignore' and 1 other files are not ignored and will not be untracked.
    [EOF]
    ");
    let output = work_dir.run_jj(["file", "list"]);
    insta::assert_snapshot!(output, @r"
    .gitignore
    file1
    [EOF]
    ");

    // Ensure we didn't create divergence
    let output = work_dir.run_jj(["log", "-r", ".."]);
    insta::assert_snapshot!(output, @r"
    @  kkmpptxz test.user@example.com 2001-02-03 08:05:11 c0e4f8ac
    │  (no description set)
    ○  rlvkpnrz test.user@example.com 2001-02-03 08:05:09 29b59692
    │  add gitignore
    ○  qpvuntsm test.user@example.com 2001-02-03 08:05:08 4026498c
    │  add files
    ~
    [EOF]
    ");

    // Untracking shouldn't require a second operation to re-add not-ignored
    // files
    let output = work_dir.run_jj(["op", "log"]);
    insta::assert_snapshot!(output, @r"
    @  a002cace236c test-username@host.example.com default@ 2001-02-03 04:05:11.000 +07:00 - 2001-02-03 04:05:11.000 +07:00
    │  untrack paths
    │  args: jj file untrack .
    ○  6bb2f3a6a9a6 test-username@host.example.com default@ 2001-02-03 04:05:09.000 +07:00 - 2001-02-03 04:05:09.000 +07:00
    │  commit e599c59286bb2b876dfa6826daea38d3557e73a0
    │  args: jj commit -m 'add gitignore'
    ○  d614223c7870 test-username@host.example.com default@ 2001-02-03 04:05:09.000 +07:00 - 2001-02-03 04:05:09.000 +07:00
    │  snapshot working copy
    │  args: jj commit -m 'add gitignore'
    ○  18cc3a0a2d3d test-username@host.example.com default@ 2001-02-03 04:05:08.000 +07:00 - 2001-02-03 04:05:08.000 +07:00
    │  commit 64e525f96fd5eca78f2a57dc08b0f0fe658ad9f4
    │  args: jj commit -m 'add files'
    ○  b3794085fefb test-username@host.example.com default@ 2001-02-03 04:05:08.000 +07:00 - 2001-02-03 04:05:08.000 +07:00
    │  snapshot working copy
    │  args: jj commit -m 'add files'
    ○  f63ee16f9553 test-username@host.example.com 2001-02-03 04:05:07.000 +07:00 - 2001-02-03 04:05:07.000 +07:00
    │  add workspace 'default'
    ○  000000000000 root()
    [EOF]
    ");
}

#[test]
fn test_track_ignored() {
    let test_env = TestEnvironment::default();
    test_env.add_config(r#"snapshot.auto-track = 'none()'"#);
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    // Trackable files exist but auto-tracking is not enabled
    work_dir.write_file(".gitignore", "*.bak\n");
    work_dir.write_file("file1", "initial");
    work_dir.write_file("file1.bak", "initial");
    let output = work_dir.run_jj(["file", "list"]);
    insta::assert_snapshot!(output, @"");

    // Create a descendant, updates will be seen as rebases
    work_dir.run_jj(["new", "--no-edit"]).success();

    // Track an unignored path
    // TODO: fix GH #8298 so tracking is immediate
    let output = work_dir.run_jj(["file", "track", "file1"]);
    insta::assert_snapshot!(output, @"");
    let output = work_dir.run_jj(["file", "list"]);
    insta::assert_snapshot!(output, @"
    file1
    [EOF]
    ------- stderr -------
    Rebased 1 descendant commits onto updated working copy.
    [EOF]
    ");

    // Track another unignored path
    work_dir.write_file("file2", "initial");
    let output = work_dir.run_jj(["file", "track", "file2"]);
    insta::assert_snapshot!(output, @"");
    let output = work_dir.run_jj(["file", "list"]);
    insta::assert_snapshot!(output, @"
    file1
    file2
    [EOF]
    ------- stderr -------
    Rebased 1 descendant commits onto updated working copy.
    [EOF]
    ");

    // Now untrack the file; eviction is immediate and affects descendants
    let output = work_dir.run_jj(["file", "untrack", "file2"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Rebased 1 descendant commits.
    [EOF]
    ");

    // Track an ignored path without --include-ignored (should not work)
    let output = work_dir.run_jj(["file", "track", "file1.bak"]);
    insta::assert_snapshot!(output, @"");
    let output = work_dir.run_jj(["file", "list"]);
    insta::assert_snapshot!(output, @"
    file1
    [EOF]
    ");
}

#[test]
fn test_track_ignored_with_flag() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    work_dir.write_file(".gitignore", "*.ignored\n");
    work_dir.write_file("file1.txt", "content");
    work_dir.write_file("file2.ignored", "ignored content");

    // Test the setup
    let output = work_dir.run_jj(["file", "list"]);
    insta::assert_snapshot!(output, @"
    .gitignore
    file1.txt
    [EOF]
    ");

    // Track ignored file with --include-ignored
    let output = work_dir.run_jj(["file", "track", "--include-ignored", "file2.ignored"]);
    insta::assert_snapshot!(output, @"");
    let output = work_dir.run_jj(["file", "list"]);
    insta::assert_snapshot!(output, @"
    .gitignore
    file1.txt
    file2.ignored
    [EOF]
    ");
}

#[test]
fn test_track_large_file_with_flag() {
    let test_env = TestEnvironment::default();
    test_env.add_config(r#"snapshot.max-new-file-size = "10""#);
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    work_dir.write_file("small.txt", "small");
    work_dir.write_file("large1.txt", "a".repeat(20).as_str());
    work_dir.write_file("large2.txt", "b".repeat(20).as_str());

    // Test the setup - both large files warned
    let output = work_dir.run_jj(["file", "list"]);
    insta::assert_snapshot!(output, @"
    small.txt
    [EOF]
    ------- stderr -------
    Warning: Refused to snapshot some files:
      large1.txt: 20.0B (20 bytes); the maximum size allowed is 10.0B (10 bytes)
      large2.txt: 20.0B (20 bytes); the maximum size allowed is 10.0B (10 bytes)
    Hint: This is to prevent large files from being added by accident. To fix this:
      * Add the file(s) to `.gitignore`
      * Run `jj config set --repo snapshot.max-new-file-size 20`
        This will increase the maximum file size allowed for new files, in this repository only.
      * Run `jj --config snapshot.max-new-file-size=20 status`
        This will increase the maximum file size allowed for new files, for this command only.
    [EOF]
    ");

    // Track only large1.txt - large2.txt should still be warned about
    let output = work_dir.run_jj(["file", "track", "--include-ignored", "large1.txt"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Warning: Refused to snapshot some files:
      large2.txt: 20.0B (20 bytes); the maximum size allowed is 10.0B (10 bytes)
    Hint: This is to prevent large files from being added by accident. To fix this:
      * Add the file(s) to `.gitignore`
      * Run `jj config set --repo snapshot.max-new-file-size 20`
        This will increase the maximum file size allowed for new files, in this repository only.
      * Run `jj --config snapshot.max-new-file-size=20 file track large2.txt`
        This will increase the maximum file size allowed for new files, for this command only.
      * Run `jj file track --include-ignored large2.txt`
        This will track the file(s) regardless of size.
    [EOF]
    ");
    let output = work_dir.run_jj(["file", "list"]);
    insta::assert_snapshot!(output, @"
    large1.txt
    small.txt
    [EOF]
    ------- stderr -------
    Warning: Refused to snapshot some files:
      large2.txt: 20.0B (20 bytes); the maximum size allowed is 10.0B (10 bytes)
    Hint: This is to prevent large files from being added by accident. To fix this:
      * Add the file(s) to `.gitignore`
      * Run `jj config set --repo snapshot.max-new-file-size 20`
        This will increase the maximum file size allowed for new files, in this repository only.
      * Run `jj --config snapshot.max-new-file-size=20 status`
        This will increase the maximum file size allowed for new files, for this command only.
    [EOF]
    ");
}

#[test]
fn test_track_ignored_directory() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    work_dir.write_file(".gitignore", "ignored_dir/\n");
    let ignored_dir = work_dir.create_dir("ignored_dir");
    ignored_dir.write_file("file1.txt", "content1");
    ignored_dir.write_file("file2.txt", "content2");

    // Test the setup
    let output = work_dir.run_jj(["file", "list"]);
    insta::assert_snapshot!(output, @"
    .gitignore
    [EOF]
    ");

    // Track ignored directory with --include-ignored
    let output = work_dir.run_jj(["file", "track", "--include-ignored", "ignored_dir"]);
    insta::assert_snapshot!(output, @"");
    let output = work_dir.run_jj(["file", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    .gitignore
    ignored_dir/file1.txt
    ignored_dir/file2.txt
    [EOF]
    ");
}
