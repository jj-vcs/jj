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

use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::Path;

use jj_lib::file_util::check_symlink_support;
use jj_lib::file_util::symlink_file;
use testutils::TestResult;

use crate::common::TestEnvironment;

fn append_to_file(file_path: &Path, contents: &str) {
    let mut options = OpenOptions::new();
    options.append(true);
    let mut file = options.open(file_path).unwrap();
    writeln!(file, "{contents}").unwrap();
}

#[test]
fn test_annotate_linear() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    work_dir.write_file("file.txt", "line1\n");
    work_dir
        .run_jj(["metaedit", "-m=initial", "--author=Foo <foo@example.org>"])
        .success();

    work_dir.run_jj(["new", "-m=next"]).success();
    append_to_file(
        &work_dir.root().join("file.txt"),
        "new text from new commit",
    );

    let output = work_dir.run_jj(["file", "annotate", "file.txt"]);
    insta::assert_snapshot!(output, @"
    qpvuntsm foo      2001-02-03 08:05:08    1: line1
    kkmpptxz test.use 2001-02-03 08:05:10    2: new text from new commit
    [EOF]
    ");
}

#[test]
fn test_annotate_non_file() -> TestResult {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    let output = work_dir.run_jj(["file", "annotate", "non-existent.txt"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: No such path: non-existent.txt
    [EOF]
    [exit status: 1]
    ");

    work_dir.write_file("dir/file.txt", "");
    let output = work_dir.run_jj(["file", "annotate", "dir"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: Path exists but is not a regular file: dir
    [EOF]
    [exit status: 1]
    ");

    if check_symlink_support()? {
        symlink_file("target", work_dir.root().join("symlink"))?;
        let output = work_dir.run_jj(["file", "annotate", "symlink"]);
        insta::assert_snapshot!(output, @"
        ------- stderr -------
        Error: Path exists but is not a regular file: symlink
        [EOF]
        [exit status: 1]
        ");
    }
    Ok(())
}

#[test]
fn test_annotate_merge() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    work_dir.write_file("file.txt", "line1\n");
    work_dir.run_jj(["describe", "-m=initial"]).success();
    work_dir
        .run_jj(["bookmark", "create", "-r@", "initial"])
        .success();

    work_dir.run_jj(["new", "-m=commit1"]).success();
    append_to_file(
        &work_dir.root().join("file.txt"),
        "new text from new commit 1",
    );
    work_dir
        .run_jj(["bookmark", "create", "-r@", "commit1"])
        .success();

    work_dir.run_jj(["new", "-m=commit2", "initial"]).success();
    append_to_file(
        &work_dir.root().join("file.txt"),
        "new text from new commit 2",
    );
    work_dir
        .run_jj(["bookmark", "create", "-r@", "commit2"])
        .success();

    // create a (conflicted) merge
    work_dir
        .run_jj(["new", "-m=merged", "commit1", "commit2"])
        .success();
    // resolve conflicts
    work_dir.write_file(
        "file.txt",
        "line1\nnew text from new commit 1\nnew text from new commit 2\n",
    );

    let output = work_dir.run_jj(["file", "annotate", "file.txt"]);
    insta::assert_snapshot!(output, @"
    qpvuntsm test.use 2001-02-03 08:05:08    1: line1
    zsuskuln test.use 2001-02-03 08:05:11    2: new text from new commit 1
    royxmykx test.use 2001-02-03 08:05:13    3: new text from new commit 2
    [EOF]
    ");

    // Select lines from both sides of the merge.
    let output = work_dir.run_jj(["file", "annotate", "file.txt", "-L=2:3"]);
    insta::assert_snapshot!(output, @"
    zsuskuln test.use 2001-02-03 08:05:11    2: new text from new commit 1
    royxmykx test.use 2001-02-03 08:05:13    3: new text from new commit 2
    [EOF]
    ");
}

#[test]
fn test_annotate_conflicted() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    work_dir.write_file("file.txt", "line1\n");
    work_dir.run_jj(["describe", "-m=initial"]).success();
    work_dir
        .run_jj(["bookmark", "create", "-r@", "initial"])
        .success();

    work_dir.run_jj(["new", "-m=commit1"]).success();
    append_to_file(
        &work_dir.root().join("file.txt"),
        "new text from new commit 1",
    );
    work_dir
        .run_jj(["bookmark", "create", "-r@", "commit1"])
        .success();

    work_dir.run_jj(["new", "-m=commit2", "initial"]).success();
    append_to_file(
        &work_dir.root().join("file.txt"),
        "new text from new commit 2",
    );
    work_dir
        .run_jj(["bookmark", "create", "-r@", "commit2"])
        .success();

    // create a (conflicted) merge
    work_dir
        .run_jj(["new", "-m=merged", "commit1", "commit2"])
        .success();
    work_dir.run_jj(["new"]).success();

    let output = work_dir.run_jj(["file", "annotate", "file.txt"]);
    insta::assert_snapshot!(output, @r#"
    qpvuntsm test.use 2001-02-03 08:05:08    1: line1
    yostqsxw test.use 2001-02-03 08:05:15    2: <<<<<<< conflict 1 of 1
    yostqsxw test.use 2001-02-03 08:05:15    3: %%%%%%% diff from: qpvuntsm a5daff01 "initial"
    yostqsxw test.use 2001-02-03 08:05:15    4: \\\\\\\        to: zsuskuln 30cd4478 "commit1"
    yostqsxw test.use 2001-02-03 08:05:15    5: +new text from new commit 1
    yostqsxw test.use 2001-02-03 08:05:15    6: +++++++ royxmykx ad312256 "commit2"
    royxmykx test.use 2001-02-03 08:05:13    7: new text from new commit 2
    yostqsxw test.use 2001-02-03 08:05:15    8: >>>>>>> conflict 1 of 1 ends
    [EOF]
    "#);

    // Line numbers count the conflict markers.
    let output = work_dir.run_jj(["file", "annotate", "file.txt", "-L=4:7"]);
    insta::assert_snapshot!(output, @r#"
    yostqsxw test.use 2001-02-03 08:05:15    4: \\\\\\\        to: zsuskuln 30cd4478 "commit1"
    yostqsxw test.use 2001-02-03 08:05:15    5: +new text from new commit 1
    yostqsxw test.use 2001-02-03 08:05:15    6: +++++++ royxmykx ad312256 "commit2"
    royxmykx test.use 2001-02-03 08:05:13    7: new text from new commit 2
    [EOF]
    "#);
}

#[test]
fn test_annotate_merge_one_sided_conflict_resolution() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    work_dir.write_file("file.txt", "line1\n");
    work_dir.run_jj(["describe", "-m=initial"]).success();
    work_dir
        .run_jj(["bookmark", "create", "-r@", "initial"])
        .success();

    work_dir.run_jj(["new", "-m=commit1"]).success();
    append_to_file(
        &work_dir.root().join("file.txt"),
        "new text from new commit 1",
    );
    work_dir
        .run_jj(["bookmark", "create", "-r@", "commit1"])
        .success();

    work_dir.run_jj(["new", "-m=commit2", "initial"]).success();
    append_to_file(
        &work_dir.root().join("file.txt"),
        "new text from new commit 2",
    );
    work_dir
        .run_jj(["bookmark", "create", "-r@", "commit2"])
        .success();

    // create a (conflicted) merge
    work_dir
        .run_jj(["new", "-m=merged", "commit1", "commit2"])
        .success();
    // resolve conflicts
    work_dir.write_file("file.txt", "line1\nnew text from new commit 1\n");

    let output = work_dir.run_jj(["file", "annotate", "file.txt"]);
    insta::assert_snapshot!(output, @"
    qpvuntsm test.use 2001-02-03 08:05:08    1: line1
    zsuskuln test.use 2001-02-03 08:05:11    2: new text from new commit 1
    [EOF]
    ");
}

#[test]
fn test_annotate_abandoned() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    work_dir.write_file("file.txt", "line1\n");
    work_dir.run_jj(["new"]).success();
    work_dir.write_file("file.txt", "line1\nline2\n");
    work_dir.run_jj(["abandon"]).success();

    let output = work_dir.run_jj(["file", "annotate", "-rat_operation(@-, @)", "file.txt"]);
    insta::assert_snapshot!(output, @"
    qpvuntsm test.use 2001-02-03 08:05:08    1: line1
    rlvkpnrz test.use 2001-02-03 08:05:09    2: line2
    [EOF]
    ");
}

#[test]
fn test_annotate_with_template() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    work_dir.write_file("file.txt", "initial 1\ninitial 2\ninitial 3\n");
    work_dir.run_jj(["commit", "-m=initial"]).success();

    work_dir.write_file(
        work_dir.root().join("file.txt"),
        "initial 2\nnew text from new commit 1\nthat splits into multiple lines\n",
    );
    work_dir.run_jj(["commit", "-m=commit1"]).success();

    append_to_file(
        &work_dir.root().join("file.txt"),
        "new text from new commit 2\nalso continuing on a second line\nand a third!",
    );
    work_dir.run_jj(["describe", "-m=commit2"]).success();

    let template = indoc::indoc! {r#"
    if(first_line_in_hunk, "\n" ++ separate("\n",
        commit.change_id().shortest(8)
            ++ " "
            ++ commit.description().first_line(),
        commit_timestamp(commit).local().format('%Y-%m-%d %H:%M:%S')
            ++ " "
            ++ commit.author(),
    ) ++ "\n") ++ separate(" ",
        '#' ++ hunk_index,
        pad_start(4, original_line_number),
        "->",
        pad_start(4, line_number) ++ ":",
        content
    )
    "#};

    let output = work_dir.run_jj(["file", "annotate", "file.txt", "-T", template]);
    insta::assert_snapshot!(output, @"

    qpvuntsm initial
    2001-02-03 08:05:08 Test User <test.user@example.com>
    #0    2 ->    1: initial 2

    rlvkpnrz commit1
    2001-02-03 08:05:09 Test User <test.user@example.com>
    #1    2 ->    2: new text from new commit 1
    #1    3 ->    3: that splits into multiple lines

    kkmpptxz commit2
    2001-02-03 08:05:10 Test User <test.user@example.com>
    #2    4 ->    4: new text from new commit 2
    #2    5 ->    5: also continuing on a second line
    #2    6 ->    6: and a third!
    [EOF]
    ");

    // The gap at line 5 starts a new hunk even though lines 4 and 6 come from
    // the same commit. The adjacent ranges 2:2 and 3:3 have no gap in between.
    let output = work_dir.run_jj([
        "file", "annotate", "file.txt", "-T", template, "-L=2:2", "-L=3:3", "-L=4:4", "-L=6:6",
    ]);
    insta::assert_snapshot!(output, @"

    rlvkpnrz commit1
    2001-02-03 08:05:09 Test User <test.user@example.com>
    #0    2 ->    2: new text from new commit 1
    #0    3 ->    3: that splits into multiple lines

    kkmpptxz commit2
    2001-02-03 08:05:10 Test User <test.user@example.com>
    #1    4 ->    4: new text from new commit 2

    kkmpptxz commit2
    2001-02-03 08:05:10 Test User <test.user@example.com>
    #2    6 ->    6: and a third!
    [EOF]
    ");
}

#[test]
fn test_annotate_with_line_ranges() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    let mut lines: Vec<_> = (1..=20).map(|i| format!("initial {i}")).collect();
    work_dir.write_file("file.txt", lines.join("\n") + "\n");
    work_dir.run_jj(["commit", "-m=initial"]).success();

    lines.splice(5..5, (1..=3).map(|i| format!("inserted {i}")));
    work_dir.write_file("file.txt", lines.join("\n") + "\n");
    work_dir.run_jj(["commit", "-m=insert"]).success();

    // The last line has no trailing newline in this commit.
    lines.splice(14..16, (1..=2).map(|i| format!("modified {i}")));
    work_dir.write_file("file.txt", lines.join("\n"));
    work_dir.run_jj(["commit", "-m=modify"]).success();

    lines.drain(..2);
    lines.extend((1..=2).map(|i| format!("appended {i}")));
    work_dir.write_file("file.txt", lines.join("\n") + "\n");
    work_dir.write_file("empty.txt", "");
    work_dir
        .run_jj(["describe", "-m=delete and append"])
        .success();

    let output = work_dir.run_jj(["file", "annotate", "file.txt", "--lines=5:8"]);
    insta::assert_snapshot!(output, @"
    rlvkpnrz test.use 2001-02-03 08:05:09    5: inserted 2
    rlvkpnrz test.use 2001-02-03 08:05:09    6: inserted 3
    qpvuntsm test.use 2001-02-03 08:05:08    7: initial 6
    qpvuntsm test.use 2001-02-03 08:05:08    8: initial 7
    [EOF]
    ");

    // Single line.
    insta::allow_duplicates!(for range in ["5", "5:5"] {
        let output = work_dir.run_jj(["file", "annotate", "file.txt", "-L", range]);
        insta::assert_snapshot!(output, @"
        rlvkpnrz test.use 2001-02-03 08:05:09    5: inserted 2
        [EOF]
        ");
    });

    // Open-ended ranges.
    let output = work_dir.run_jj(["file", "annotate", "file.txt", "-L=:2"]);
    insta::assert_snapshot!(output, @"
    qpvuntsm test.use 2001-02-03 08:05:08    1: initial 3
    qpvuntsm test.use 2001-02-03 08:05:08    2: initial 4
    [EOF]
    ");
    let output = work_dir.run_jj(["file", "annotate", "file.txt", "-L=21:"]);
    insta::assert_snapshot!(output, @"
    zsuskuln test.use 2001-02-03 08:05:11   21: initial 20
    zsuskuln test.use 2001-02-03 08:05:11   22: appended 1
    zsuskuln test.use 2001-02-03 08:05:11   23: appended 2
    [EOF]
    ");

    // Out-of-order, repeated, and overlapping ranges are printed once in file
    // order, with nothing in place of the gap.
    let output = work_dir.run_jj([
        "file", "annotate", "file.txt", "-L=14:15", "-L=3:5", "-L=4:6", "-L=14:15",
    ]);
    insta::assert_snapshot!(output, @"
    qpvuntsm test.use 2001-02-03 08:05:08    3: initial 5
    rlvkpnrz test.use 2001-02-03 08:05:09    4: inserted 1
    rlvkpnrz test.use 2001-02-03 08:05:09    5: inserted 2
    rlvkpnrz test.use 2001-02-03 08:05:09    6: inserted 3
    kkmpptxz test.use 2001-02-03 08:05:10   14: modified 2
    qpvuntsm test.use 2001-02-03 08:05:08   15: initial 14
    [EOF]
    ");

    // Line numbers refer to the file at the given revision.
    let output = work_dir.run_jj(["file", "annotate", "file.txt", "-r=@-", "-L=1:3"]);
    insta::assert_snapshot!(output, @"
    qpvuntsm test.use 2001-02-03 08:05:08    1: initial 1
    qpvuntsm test.use 2001-02-03 08:05:08    2: initial 2
    qpvuntsm test.use 2001-02-03 08:05:08    3: initial 3
    [EOF]
    ");

    // Ranges past the end of the file are truncated, here at a revision whose
    // last line has no trailing newline.
    let output = work_dir.run_jj(["file", "annotate", "file.txt", "-r=@-", "-L=22:100"]);
    insta::assert_snapshot!(output, @"
    qpvuntsm test.use 2001-02-03 08:05:08   22: initial 19
    kkmpptxz test.use 2001-02-03 08:05:10   23: initial 20[EOF]
    ");
    let output = work_dir.run_jj(["file", "annotate", "file.txt", "-r=@-", "-L=24:30"]);
    insta::assert_snapshot!(output, @"");
    let output = work_dir.run_jj(["file", "annotate", "empty.txt", "-L=1:3"]);
    insta::assert_snapshot!(output, @"");

    // Invalid ranges.
    let output = work_dir.run_jj(["file", "annotate", "file.txt", "-L=7:5"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    error: invalid value '7:5' for '--lines <RANGE>': start line 7 is after end line 5

    For more information, try '--help'.
    [EOF]
    [exit status: 2]
    ");
    let output = work_dir.run_jj(["file", "annotate", "file.txt", "-L=0:3"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    error: invalid value '0:3' for '--lines <RANGE>': line numbers start at 1

    For more information, try '--help'.
    [EOF]
    [exit status: 2]
    ");
    let output = work_dir.run_jj(["file", "annotate", "file.txt", "-L=:"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    error: invalid value ':' for '--lines <RANGE>': expected N, START:END, START:, or :END

    For more information, try '--help'.
    [EOF]
    [exit status: 2]
    ");
    let output = work_dir.run_jj(["file", "annotate", "file.txt", "-L=5,7"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    error: invalid value '5,7' for '--lines <RANGE>': expected N, START:END, START:, or :END

    For more information, try '--help'.
    [EOF]
    [exit status: 2]
    ");
    let output = work_dir.run_jj(["file", "annotate", "file.txt", "-L=5:+3"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    error: invalid value '5:+3' for '--lines <RANGE>': invalid number `+3`

    For more information, try '--help'.
    [EOF]
    [exit status: 2]
    ");
    let output = work_dir.run_jj(["file", "annotate", "file.txt", "-L=+5:7"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    error: invalid value '+5:7' for '--lines <RANGE>': invalid number `+5`

    For more information, try '--help'.
    [EOF]
    [exit status: 2]
    ");
    let output = work_dir.run_jj(["file", "annotate", "file.txt", "-L=5:0"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    error: invalid value '5:0' for '--lines <RANGE>': line numbers start at 1

    For more information, try '--help'.
    [EOF]
    [exit status: 2]
    ");
    let output = work_dir.run_jj(["file", "annotate", "file.txt", "-L=5:7:9"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    error: invalid value '5:7:9' for '--lines <RANGE>': expected N, START:END, START:, or :END

    For more information, try '--help'.
    [EOF]
    [exit status: 2]
    ");
    let output = work_dir.run_jj(["file", "annotate", "file.txt", "-L=a:b"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    error: invalid value 'a:b' for '--lines <RANGE>': invalid number `a`

    For more information, try '--help'.
    [EOF]
    [exit status: 2]
    ");
}
