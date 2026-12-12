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

use crate::common::TestEnvironment;
use crate::common::create_commit_with_files;

fn set_up_conflict_repo() -> TestEnvironment {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    create_commit_with_files(
        &work_dir,
        "base",
        &[],
        &[("f1", "base\n"), ("f2", "base\n"), ("f3", "base\n")],
    );
    create_commit_with_files(
        &work_dir,
        "a",
        &["base"],
        &[("f1", "a\n"), ("f2", "a\n"), ("f3", "a\n")],
    );
    create_commit_with_files(
        &work_dir,
        "b",
        &["base"],
        &[("f1", "b\n"), ("f2", "b\n"), ("f3", "b\n")],
    );
    create_commit_with_files(&work_dir, "conflict", &["a", "b"], &[]);
    create_commit_with_files(
        &work_dir,
        "fix",
        &["conflict"],
        &[("f1", "resolved\n"), ("new.txt", "new\n")],
    );
    work_dir.remove_file("f2");

    work_dir
        .run_jj(["new", "-m", "partial", "conflict"])
        .success();
    let f3 = work_dir.read_file("f3").to_string();
    let edited_f3 = f3.replacen("\nb\n", "\nb edited\n", 1);
    assert_ne!(f3, edited_f3, "side b not found in f3's conflict:\n{f3}");
    work_dir.write_file("f3", edited_f3);
    work_dir
        .run_jj(["bookmark", "create", "-r@", "partial"])
        .success();

    test_env
}

#[test]
fn test_file_list_conflicted() {
    let test_env = set_up_conflict_repo();
    let work_dir = test_env.work_dir("repo");

    // Every path that was conflicted by the merge
    let output = work_dir.run_jj(["file", "list", "-r", "conflict", "conflicted()"]);
    insta::assert_snapshot!(output, @"
    f1
    f2
    f3
    [EOF]
    ");

    // Only the path that is still conflicted after the partial fix
    let output = work_dir.run_jj(["file", "list", "-r", "fix", "conflicted()"]);
    insta::assert_snapshot!(output, @"
    f3
    [EOF]
    ");

    // A revision with no conflicts has nothing to match
    let output = work_dir.run_jj(["file", "list", "-r", "base", "conflicted()"]);
    insta::assert_snapshot!(output, @"");
}

#[test]
fn test_file_list_not_conflicted() {
    let test_env = set_up_conflict_repo();
    let work_dir = test_env.work_dir("repo");

    // Resolved, untouched, and newly added paths all remain; the deleted f2 is
    // gone from the tree entirely.
    let output = work_dir.run_jj(["file", "list", "-r", "fix", "~conflicted()"]);
    insta::assert_snapshot!(output, @"
    f1
    new.txt
    [EOF]
    ");
}

#[test]
fn test_file_list_resolved() {
    let test_env = set_up_conflict_repo();
    let work_dir = test_env.work_dir("repo");

    let output = work_dir.run_jj(["file", "list", "-r", "fix", "resolved()"]);
    insta::assert_snapshot!(output, @"
    f1
    [EOF]
    ");
}

#[test]
fn test_diff_resolved() {
    let test_env = set_up_conflict_repo();
    let work_dir = test_env.work_dir("repo");

    let output = work_dir.run_jj(["diff", "-r", "fix", "--summary", "resolved()"]);
    insta::assert_snapshot!(output, @"
    M f1
    D f2
    [EOF]
    ");
}

#[test]
fn test_diff_conflicted_unchanged() {
    let test_env = set_up_conflict_repo();
    let work_dir = test_env.work_dir("repo");

    // f3 is still conflicted in `fix`, but `fix` doesn't touch it
    let output = work_dir.run_jj(["diff", "-r", "fix", "--summary", "conflicted()"]);
    insta::assert_snapshot!(output, @"");
}

/// A revision that changes a conflicted path but leaves it conflicted shows
/// that path under `conflicted()`, and not under `resolved()`.
#[test]
fn test_diff_conflicted_changed() {
    let test_env = set_up_conflict_repo();
    let work_dir = test_env.work_dir("repo");

    // Sanity check: f3 is still conflicted in `partial`
    let output = work_dir.run_jj(["file", "list", "-r", "partial", "conflicted()"]);
    insta::assert_snapshot!(output, @"
    f1
    f2
    f3
    [EOF]
    ");

    let output = work_dir.run_jj(["diff", "-r", "partial", "--summary", "conflicted()"]);
    insta::assert_snapshot!(output, @"
    M f3
    [EOF]
    ");

    let output = work_dir.run_jj(["diff", "-r", "partial", "--summary", "resolved()"]);
    insta::assert_snapshot!(output, @"");
}

#[test]
fn test_diff_reversed_direction() {
    let test_env = set_up_conflict_repo();
    let work_dir = test_env.work_dir("repo");

    let output = work_dir.run_jj([
        "diff",
        "--from",
        "fix",
        "--to",
        "conflict",
        "--summary",
        "conflicted()",
    ]);
    insta::assert_snapshot!(output, @"
    M f1
    A f2
    [EOF]
    ");

    let output = work_dir.run_jj([
        "diff",
        "--from",
        "fix",
        "--to",
        "conflict",
        "--summary",
        "resolved()",
    ]);
    insta::assert_snapshot!(output, @"");
}

#[test]
fn test_diff_conflicted_merge() {
    let test_env = set_up_conflict_repo();
    let work_dir = test_env.work_dir("repo");

    let output = work_dir.run_jj(["diff", "-r", "conflict", "--summary", "conflicted()"]);
    insta::assert_snapshot!(output, @"");

    let output = work_dir.run_jj(["diff", "-r", "conflict", "--summary", "resolved()"]);
    insta::assert_snapshot!(output, @"");
}

/// Replaces the first conflict block (from `<<<<<<<` through the line
/// containing `>>>>>>>`) in `content` with `resolution`.
fn resolve_first_conflict_hunk(content: &str, resolution: &str) -> String {
    let start = content.find("<<<<<<<").expect("no conflict start marker");
    let end_marker = start
        + content[start..]
            .find(">>>>>>>")
            .expect("no conflict end marker");
    let end = content[end_marker..]
        .find('\n')
        .map_or(content.len(), |i| end_marker + i + 1);
    format!("{}{resolution}{}", &content[..start], &content[end..])
}

#[test]
fn test_diff_partially_resolved_hunks() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    // Both sides change the first and last lines, so the merge has two
    // separate conflict hunks with "two\nthree\nfour\n" between them.
    create_commit_with_files(
        &work_dir,
        "base",
        &[],
        &[("file", "one\ntwo\nthree\nfour\nfive\n")],
    );
    create_commit_with_files(
        &work_dir,
        "a",
        &["base"],
        &[("file", "one a\ntwo\nthree\nfour\nfive a\n")],
    );
    create_commit_with_files(
        &work_dir,
        "b",
        &["base"],
        &[("file", "one b\ntwo\nthree\nfour\nfive b\n")],
    );
    create_commit_with_files(&work_dir, "conflict", &["a", "b"], &[]);

    // Resolve only the first hunk
    work_dir
        .run_jj(["new", "-m", "first-hunk", "conflict"])
        .success();
    let content = work_dir.read_file("file").to_string();
    work_dir.write_file("file", resolve_first_conflict_hunk(&content, "one\n"));
    work_dir
        .run_jj(["bookmark", "create", "-r@", "first-hunk"])
        .success();

    // Resolve the remaining hunk
    work_dir
        .run_jj(["new", "-m", "last-hunk", "first-hunk"])
        .success();
    let content = work_dir.read_file("file").to_string();
    work_dir.write_file("file", resolve_first_conflict_hunk(&content, "five\n"));
    work_dir
        .run_jj(["bookmark", "create", "-r@", "last-hunk"])
        .success();

    // After resolving one of two hunks, the file is still conflicted
    let output = work_dir.run_jj(["file", "list", "-r", "first-hunk", "conflicted()"]);
    insta::assert_snapshot!(output, @"
    file
    [EOF]
    ");
    let output = work_dir.run_jj(["diff", "-r", "first-hunk", "--summary", "conflicted()"]);
    insta::assert_snapshot!(output, @"
    M file
    [EOF]
    ");
    let output = work_dir.run_jj(["diff", "-r", "first-hunk", "--summary", "resolved()"]);
    insta::assert_snapshot!(output, @"");

    // Resolving the last hunk resolves the file
    let output = work_dir.run_jj(["file", "list", "-r", "last-hunk", "conflicted()"]);
    insta::assert_snapshot!(output, @"");
    let output = work_dir.run_jj(["diff", "-r", "last-hunk", "--summary", "conflicted()"]);
    insta::assert_snapshot!(output, @"");
    let output = work_dir.run_jj(["diff", "-r", "last-hunk", "--summary", "resolved()"]);
    insta::assert_snapshot!(output, @"
    M file
    [EOF]
    ");
}

#[test]
fn test_revset_files_conflict_state() {
    let test_env = set_up_conflict_repo();
    let work_dir = test_env.work_dir("repo");
    let log = |revset: &str| {
        work_dir.run_jj([
            "log",
            "--no-graph",
            "-T",
            r#"description.first_line() ++ "\n""#,
            "-r",
            revset,
        ])
    };

    // Without the changed-path index, `files()` diffs each commit's trees.
    // `conflict` is excluded from `files(conflicted())` because a merge's diff
    // against its auto-merged parents is empty.
    insta::assert_snapshot!(log("files(resolved())"), @"
    fix
    [EOF]
    ");
    insta::assert_snapshot!(log("files(conflicted())"), @"
    partial
    [EOF]
    ");

    // With the changed-path index, the results must be identical.
    work_dir.run_jj(["debug", "index-changed-paths"]).success();
    insta::assert_snapshot!(log("files(resolved())"), @"
    fix
    [EOF]
    ");
    insta::assert_snapshot!(log("files(conflicted())"), @"
    partial
    [EOF]
    ");
}

#[test]
fn test_revset_diff_lines_conflict_state() {
    let test_env = set_up_conflict_repo();
    let work_dir = test_env.work_dir("repo");
    let log = |revset: &str| {
        work_dir.run_jj([
            "log",
            "--no-graph",
            "-T",
            r#"description.first_line() ++ "\n""#,
            "-r",
            revset,
        ])
    };
    // `fix` adds "resolved" to f1 (resolved) and "new" to new.txt (never
    // conflicted). `partial` adds "b edited" to f3 (still conflicted).
    let check = || {
        insta::allow_duplicates! {
            // Text in a resolved path is found
            insta::assert_snapshot!(log(r#"diff_lines("*resolved*", resolved())"#), @"
            fix
            [EOF]
            ");
            // Text in a path that was never conflicted is not
            insta::assert_snapshot!(log(r#"diff_lines("*new*", resolved())"#), @"");
            // Text in a path that is still conflicted is found by conflicted()...
            insta::assert_snapshot!(log(r#"diff_lines("*edited*", conflicted())"#), @"
            partial
            [EOF]
            ");
            // ...but not by resolved()
            insta::assert_snapshot!(log(r#"diff_lines("*edited*", resolved())"#), @"");
        }
    };

    // Without the changed-path index
    check();

    // With the changed-path index, the results must be identical
    work_dir.run_jj(["debug", "index-changed-paths"]).success();
    check();
}

#[test]
fn test_status_conflict_state() {
    let test_env = set_up_conflict_repo();
    let work_dir = test_env.work_dir("repo");

    // `fix` changed no conflicted paths, but f3 is still a conflict in its tree
    work_dir.run_jj(["edit", "fix"]).success();
    let output = work_dir.run_jj(["status", "conflicted()"]);
    insta::assert_snapshot!(output, @"
    Working copy  (@) : znkkpsqq 043bb6c4 fix | (conflict) fix
    Parent commit (@-): vruxwmqv 4a3e8ed5 conflict | (conflict) (empty) conflict
    Warning: There are unresolved conflicts at these paths:
    f3    2-sided conflict
    Hint: To resolve the conflicts, start by creating a commit on top of
    the conflicted commit:
      jj new vruxwmqv
    Then use `jj resolve`, or edit the conflict markers in the file directly.
    Once the conflicts are resolved, you can inspect the result with `jj diff`.
    Then run `jj squash` to move the resolution into the conflicted commit.
    [EOF]
    ");

    // `fix` resolved f1 and f2; there are no conflicts to list
    let output = work_dir.run_jj(["status", "resolved()"]);
    insta::assert_snapshot!(output, @"
    Working copy changes:
    M f1
    D f2
    Working copy  (@) : znkkpsqq 043bb6c4 fix | (conflict) fix
    Parent commit (@-): vruxwmqv 4a3e8ed5 conflict | (conflict) (empty) conflict
    Warning: There are unresolved conflicts at these paths:
    Hint: To resolve the conflicts, start by creating a commit on top of
    the conflicted commit:
      jj new vruxwmqv
    Then use `jj resolve`, or edit the conflict markers in the file directly.
    Once the conflicts are resolved, you can inspect the result with `jj diff`.
    Then run `jj squash` to move the resolution into the conflicted commit.
    [EOF]
    ");

    // `partial` changed f3 and left it conflicted, alongside f1 and f2
    work_dir.run_jj(["edit", "partial"]).success();
    let output = work_dir.run_jj(["status", "conflicted()"]);
    insta::assert_snapshot!(output, @"
    Working copy changes:
    M f3
    Working copy  (@) : kmkuslsw 19cb8daa partial | (conflict) partial
    Parent commit (@-): vruxwmqv 4a3e8ed5 conflict | (conflict) (empty) conflict
    Warning: There are unresolved conflicts at these paths:
    f1    2-sided conflict
    f2    2-sided conflict
    f3    2-sided conflict
    Hint: To resolve the conflicts, start by creating a commit on top of
    the conflicted commit:
      jj new vruxwmqv
    Then use `jj resolve`, or edit the conflict markers in the file directly.
    Once the conflicts are resolved, you can inspect the result with `jj diff`.
    Then run `jj squash` to move the resolution into the conflicted commit.
    [EOF]
    ");

    // `partial` resolved nothing
    let output = work_dir.run_jj(["status", "resolved()"]);
    insta::assert_snapshot!(output, @"
    Working copy  (@) : kmkuslsw 19cb8daa partial | (conflict) partial
    Parent commit (@-): vruxwmqv 4a3e8ed5 conflict | (conflict) (empty) conflict
    Warning: There are unresolved conflicts at these paths:
    Hint: To resolve the conflicts, start by creating a commit on top of
    the conflicted commit:
      jj new vruxwmqv
    Then use `jj resolve`, or edit the conflict markers in the file directly.
    Once the conflicts are resolved, you can inspect the result with `jj diff`.
    Then run `jj squash` to move the resolution into the conflicted commit.
    [EOF]
    ");
}

#[test]
fn test_snapshot_auto_track_conflict_state() {
    let test_env = set_up_conflict_repo();
    let work_dir = test_env.work_dir("repo");

    // `@` is `partial`, which has conflicts
    work_dir.write_file("untracked.txt", "untracked\n");

    let output = work_dir.run_jj([
        "file",
        "list",
        "--config=snapshot.auto-track='conflicted()'",
        "untracked.txt",
    ]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Warning: No matching entries for paths: untracked.txt
    [EOF]
    ");

    let output = work_dir.run_jj([
        "file",
        "list",
        "--config=snapshot.auto-track='resolved()'",
        "untracked.txt",
    ]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Warning: No matching entries for paths: untracked.txt
    [EOF]
    ");

    // Control: with the default auto-track, the file is tracked
    let output = work_dir.run_jj(["file", "list", "untracked.txt"]);
    insta::assert_snapshot!(output, @"
    untracked.txt
    [EOF]
    ");
}

#[test]
fn test_diff_resolved_without_conflicts() {
    let test_env = set_up_conflict_repo();
    let work_dir = test_env.work_dir("repo");

    let output = work_dir.run_jj(["diff", "-r", "a", "--summary", "resolved()"]);
    insta::assert_snapshot!(output, @"");
}
