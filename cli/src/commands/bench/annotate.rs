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

use std::collections::HashMap;
use std::collections::HashSet;
use std::time::Instant;

use criterion::BatchSize;
use criterion::BenchmarkGroup;
use criterion::BenchmarkId;
use criterion::measurement::Measurement;
use jj_lib::annotate::FileAnnotation;
use jj_lib::annotate::FileAnnotator;
use jj_lib::backend::CommitId;
use jj_lib::backend::MergedTreeValueExt as _;
use jj_lib::default_index::DefaultReadonlyIndex;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPath;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::revset::RevsetExpression;
use pollster::FutureExt as _;

use super::CriterionArgs;
use super::new_criterion;
use crate::cli_util::CommandHelper;
use crate::cli_util::RevisionArg;
use crate::cli_util::WorkspaceCommandHelper;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::ui::Ui;

/// Annotate files, without rendering the result
///
/// Whether the changed-path index exists affects the results a lot. Without
/// `--changed-path-index`, the index is used if the repo has one, with a
/// warning, and the benchmark IDs don't say whether it exists. With it, the
/// index must cover every commit, and the IDs are marked, so that those runs
/// keep their own Criterion history.
#[derive(clap::Args, Clone, Debug)]
pub struct BenchAnnotateArgs {
    /// The file to annotate
    #[arg(required_unless_present = "file", value_hint = clap::ValueHint::AnyPath)]
    path: Option<String>,

    /// The revision to start at
    #[arg(long, short, value_name = "REVSET", default_value = "@")]
    revision: RevisionArg,

    /// Read revisions and paths from file
    ///
    /// Each line is a revision and a path relative to the workspace root,
    /// separated by whitespace. Empty lines and lines starting with `#` are
    /// ignored.
    #[arg(long, short = 'f', conflicts_with_all = ["path", "revision"])]
    #[arg(value_hint = clap::ValueHint::FilePath)]
    file: Option<String>,

    /// Benchmark with the changed-path index covering every commit
    ///
    /// Fails if the index is missing or covers only some commits. Use `jj debug
    /// index-changed-paths` to build it.
    #[arg(long)]
    changed_path_index: bool,

    #[command(flatten)]
    criterion: CriterionArgs,
}

/// A file to annotate, and the commit to start at.
///
/// Built by `Case::resolve()`, which checks that `path` is a file in
/// `commit_id`. Commits are content-addressed, so this holds in any repo
/// loaded from the same store; `annotate()` relies on it.
struct Case {
    revision: RevisionArg,
    commit_id: CommitId,
    path: RepoPathBuf,
}

impl Case {
    /// Resolves `revision` to a commit and checks that `path` is a file in it.
    async fn resolve(
        ui: &Ui,
        workspace_command: &WorkspaceCommandHelper,
        revision: RevisionArg,
        path: RepoPathBuf,
    ) -> Result<Self, CommandError> {
        let commit = workspace_command.resolve_single_rev(ui, &revision).await?;
        let value = commit.tree().path_value(&path).await?;
        let ui_path = workspace_command.format_file_path(&path);
        if value.is_absent() {
            return Err(user_error(format!("No such path in {revision}: {ui_path}")));
        }
        if value.to_file_id_merge().is_none() {
            return Err(user_error(format!(
                "Path exists but is not a regular file in {revision}: {ui_path}"
            )));
        }
        Ok(Self {
            revision,
            commit_id: commit.id().clone(),
            path,
        })
    }
}

pub async fn cmd_bench_annotate(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &BenchAnnotateArgs,
) -> Result<(), CommandError> {
    let workspace_command = command.workspace_helper(ui).await?;
    let targets = if let Some(file_path) = &args.file {
        parse_targets(&std::fs::read_to_string(command.cwd().join(file_path))?)?
    } else {
        let path = args.path.as_ref().expect("required by clap");
        vec![(
            args.revision.clone(),
            workspace_command.parse_file_path(path)?,
        )]
    };
    // Resolve everything first so that a bad line fails before any slow
    // benchmark runs.
    let mut cases = vec![];
    for (revision, path) in targets {
        cases.push(Case::resolve(ui, &workspace_command, revision, path).await?);
    }
    let coverage = ChangedPathIndexCoverage::from_repo(&workspace_command);
    if args.changed_path_index {
        coverage.assert_complete()?;
    }
    coverage.display(ui, args.changed_path_index)?;

    let mut criterion = new_criterion(ui, &args.criterion);
    let mut group = criterion.benchmark_group("annotate");
    for case in &cases {
        bench_annotate(
            ui,
            command,
            &workspace_command,
            &mut group,
            case,
            args.changed_path_index,
        )
        .await?;
    }
    group.finish();
    Ok(())
}

/// Runs the annotate benchmark for a single `case`.
async fn bench_annotate<M: Measurement>(
    ui: &mut Ui,
    command: &CommandHelper,
    workspace_command: &WorkspaceCommandHelper,
    group: &mut BenchmarkGroup<'_, M>,
    case: &Case,
    index_flag: bool,
) -> Result<(), CommandError> {
    let path = case.path.as_internal_file_string();
    writeln!(
        ui.status(),
        "----------Testing file: {} {path}----------",
        case.revision
    )?;
    let before = Instant::now();
    let annotation = annotate(workspace_command, &case.commit_id, &case.path).await;
    let elapsed = before.elapsed();
    let num_lines = annotation.lines().count();
    let num_origins = annotation
        .lines()
        .map(|(origin, _)| origin.unwrap_or_else(|commit| commit).id())
        .collect::<HashSet<_>>()
        .len();
    writeln!(
        ui.status(),
        "First run took {elapsed:?} and attributed {num_lines} lines to {num_origins} commits.",
    )?;

    group.bench_with_input(
        // Criterion truncates each component when making directory names, so
        // keep the revision separate from the path, and put the marker before
        // the revision. Without `--changed-path-index`, the ID doesn't depend
        // on whether the index exists, so runs on differently indexed repos
        // can be compared by mistake, hence the warning in
        // `ChangedPathIndexCoverage::display()`.
        BenchmarkId::new(
            if index_flag {
                format!("[changed-path index] {}", case.revision)
            } else {
                case.revision.to_string()
            },
            path,
        ),
        case,
        |bencher, case| {
            bencher.iter_batched(
                // Reload the repo and backend store outside the timed part, so
                // that their caches start cold.
                || command.workspace_helper_no_snapshot(ui).block_on().unwrap(),
                |workspace_command| {
                    let annotation =
                        annotate(&workspace_command, &case.commit_id, &case.path).block_on();
                    // Return the repo too so that dropping it isn't timed.
                    (workspace_command, annotation)
                },
                // A loaded repo, including its index, may consume a fair
                // amount of memory
                BatchSize::LargeInput,
            );
        },
    );
    Ok(())
}

/// Annotates `path` from `commit_id` back to the root, as `jj file annotate`
/// does.
async fn annotate(
    workspace_command: &WorkspaceCommandHelper,
    commit_id: &CommitId,
    path: &RepoPath,
) -> FileAnnotation {
    let repo = workspace_command.repo().as_ref();
    let commit = repo.store().get_commit_async(commit_id).await.unwrap();
    let mut annotator = FileAnnotator::from_commit(&commit, path).await.unwrap();
    annotator
        .compute(repo, &RevsetExpression::all())
        .await
        .unwrap();
    annotator.to_annotation()
}

/// Parses the contents of a `--file` argument into revisions and paths.
///
/// Each line is split at its first whitespace, so paths may contain inner
/// spaces but revisions may not. Paths are repo-internal (relative to the
/// workspace root, `/`-separated). Only the syntax is checked, plus that no
/// target is listed twice, since Criterion panics on duplicate benchmark IDs;
/// `Case::resolve()` checks that the revision and path exist.
fn parse_targets(text: &str) -> Result<Vec<(RevisionArg, RepoPathBuf)>, CommandError> {
    let mut targets = vec![];
    let mut first_line_numbers = HashMap::new();
    for (index, line) in text.lines().enumerate() {
        let line_number = index + 1;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (revision, path) = parse_target(line_number, line)?;
        let key = (revision.as_ref().to_owned(), path.clone());
        if let Some(first) = first_line_numbers.insert(key, line_number) {
            return Err(user_error(format!(
                "Line {line_number}: duplicate of line {first}: `{line}`"
            )));
        }
        targets.push((revision, path));
    }
    Ok(targets)
}

/// Parses a `<revision> <path>` line.
fn parse_target(
    line_number: usize,
    line: &str,
) -> Result<(RevisionArg, RepoPathBuf), CommandError> {
    let (revision, path) = line.split_once(char::is_whitespace).ok_or_else(|| {
        user_error(format!(
            "Line {line_number}: expected `<revision> <path>`, got `{line}`"
        ))
    })?;
    let path = path.trim_start();
    let path = RepoPathBuf::from_internal_string(path).map_err(|_| {
        user_error(format!("Line {line_number}: invalid path `{path}`"))
            .hinted("Paths must be relative to the workspace root and use `/` as the separator.")
    })?;
    Ok((RevisionArg::from(revision.to_owned()), path))
}

/// How much of the history the changed-path index covers, which affects
/// annotate timings a lot.
enum ChangedPathIndexCoverage {
    /// The repo's commit index isn't the default one, so its changed-path
    /// coverage can't be read
    OtherIndexType { index_type: String },
    /// The repo uses the default index, which may have a changed-path index
    DefaultIndex {
        /// Number of commits in the changed-path index
        num_indexed: u32,
        /// Number of commits in the repo
        num_commits: u32,
    },
}

impl ChangedPathIndexCoverage {
    /// Returns the coverage of the repo's index.
    fn from_repo(workspace_command: &WorkspaceCommandHelper) -> Self {
        let index = workspace_command.repo().readonly_index();
        let Some(index) = index.downcast_ref::<DefaultReadonlyIndex>() else {
            let index_store = workspace_command.workspace().repo_loader().index_store();
            return Self::OtherIndexType {
                index_type: index_store.name().to_owned(),
            };
        };
        let stats = index.stats();
        let num_indexed = stats
            .changed_path_commits_range
            .map_or(0, |range| range.end - range.start);
        Self::DefaultIndex {
            num_indexed,
            num_commits: stats.num_commits,
        }
    }

    /// Fails unless the changed-path index covers every commit.
    ///
    /// Called with `--changed-path-index`, before any benchmark runs, so that
    /// runs marked as using the index really use it on every commit.
    fn assert_complete(&self) -> Result<(), CommandError> {
        let (num_indexed, num_commits) = match self {
            Self::OtherIndexType { index_type } => {
                return Err(user_error(format!("Unsupported index type '{index_type}'")));
            }
            Self::DefaultIndex {
                num_indexed,
                num_commits,
            } => (*num_indexed, *num_commits),
        };
        if num_indexed == num_commits {
            return Ok(());
        }
        if num_indexed == 0 {
            return Err(user_error("The repo has no changed-path index")
                .hinted("Run `jj debug index-changed-paths` to index every commit."));
        }
        Err(user_error(format!(
            "The changed-path index covers only {num_indexed} of {num_commits} commits"
        ))
        .hinted(
            "Run `jj debug index-changed-paths` to index every commit, or `jj debug reindex` to \
             remove the index (this rebuilds the whole commit index) and benchmark without \
             `--changed-path-index`.",
        ))
    }

    /// Prints the coverage if there is a changed-path index, since timings with
    /// and without it aren't comparable, and warns if `index_flag`
    /// (`--changed-path-index`) isn't set. With another index type, says that the
    /// coverage can't be checked.
    fn display(&self, ui: &Ui, index_flag: bool) -> std::io::Result<()> {
        let (num_indexed, num_commits) = match self {
            Self::OtherIndexType { index_type } => {
                return writeln!(
                    ui.status(),
                    "Index type '{index_type}' isn't the default, so the changed-path index \
                     coverage can't be checked."
                );
            }
            Self::DefaultIndex {
                num_indexed,
                num_commits,
            } => (*num_indexed, *num_commits),
        };
        if num_indexed == 0 {
            return Ok(());
        }
        writeln!(
            ui.status(),
            "Changed-path index covers {num_indexed} of {num_commits} commits."
        )?;
        if !index_flag {
            writeln!(
                ui.warning_default(),
                "The results depend on the changed-path index, so compare them only with runs on \
                 the same index."
            )?;
            writeln!(
                ui.hint_default(),
                "Index every commit with `jj debug index-changed-paths` and pass \
                 `--changed-path-index`, or run `jj debug reindex` to remove the index (this \
                 rebuilds the whole commit index)."
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command_error::ErrorHint;

    #[test]
    fn test_parse_targets() {
        let targets = parse_targets("# comment\n\nv1.0 dir/file\n  v2.0\t a file \n").unwrap();
        let targets: Vec<_> = targets
            .iter()
            .map(|(revision, path)| (revision.as_ref(), path.as_internal_file_string()))
            .collect();
        assert_eq!(targets, [("v1.0", "dir/file"), ("v2.0", "a file")]);
    }

    /// Renders `err` with its hints, as `jj` would print them.
    fn render_error(err: CommandError) -> String {
        let hints = err.hints.iter().map(|hint| match hint {
            ErrorHint::PlainText(hint) => format!("\nHint: {hint}"),
            ErrorHint::Formatted(_) => panic!("unexpected formatted hint"),
        });
        itertools::chain([err.error.to_string()], hints).collect()
    }

    fn parse_targets_error(text: &str) -> String {
        render_error(parse_targets(text).unwrap_err())
    }

    #[test]
    fn test_parse_targets_invalid() {
        insta::assert_snapshot!(
            parse_targets_error("# comment\nv1.0"),
            @"Line 2: expected `<revision> <path>`, got `v1.0`");
        insta::assert_snapshot!(parse_targets_error("v1.0 /absolute"), @r"
        Line 1: invalid path `/absolute`
        Hint: Paths must be relative to the workspace root and use `/` as the separator.
        ");
        insta::assert_snapshot!(
            parse_targets_error("v1.0 a\n\nv2.0 a\nv1.0  a"),
            @"Line 4: duplicate of line 1: `v1.0  a`");
    }

    #[test]
    fn test_assert_complete() {
        let complete = ChangedPathIndexCoverage::DefaultIndex {
            num_indexed: 5,
            num_commits: 5,
        };
        assert!(complete.assert_complete().is_ok());

        let other = ChangedPathIndexCoverage::OtherIndexType {
            index_type: "custom".to_owned(),
        };
        insta::assert_snapshot!(
            render_error(other.assert_complete().unwrap_err()),
            @"Unsupported index type 'custom'");

        let none = ChangedPathIndexCoverage::DefaultIndex {
            num_indexed: 0,
            num_commits: 5,
        };
        insta::assert_snapshot!(render_error(none.assert_complete().unwrap_err()), @"
        The repo has no changed-path index
        Hint: Run `jj debug index-changed-paths` to index every commit.
        ");

        let partial = ChangedPathIndexCoverage::DefaultIndex {
            num_indexed: 2,
            num_commits: 5,
        };
        insta::assert_snapshot!(render_error(partial.assert_complete().unwrap_err()), @"
        The changed-path index covers only 2 of 5 commits
        Hint: Run `jj debug index-changed-paths` to index every commit, or `jj debug reindex` to remove the index (this rebuilds the whole commit index) and benchmark without `--changed-path-index`.
        ");
    }
}
