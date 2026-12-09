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

mod edit;
mod list;
mod reset;
mod set;

use clap::Subcommand;
use jj_frontend::runner::RunnerError;
use jj_lib::fileset;
use jj_lib::fileset::FilesetExpression;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::sparse::SparseRule;
use jj_lib::sparse::SparseRuleKind;
use tracing::instrument;

use self::edit::SparseEditArgs;
use self::edit::cmd_sparse_edit;
use self::list::SparseListArgs;
use self::list::cmd_sparse_list;
use self::reset::SparseResetArgs;
use self::reset::cmd_sparse_reset;
use self::set::SparseSetArgs;
use self::set::cmd_sparse_set;
use crate::cli_util::CommandHelper;
use crate::cli_util::WorkspaceCommandHelper;
use crate::cli_util::print_checkout_stats;
use crate::command_error::CommandError;
use crate::command_error::internal_error_with_message;
use crate::command_error::user_error;
use crate::ui::Ui;

/// Manage which paths from the working-copy commit are present in the working copy
///
/// The sparse patterns are a fileset expression (see `jj help -k filesets`).
/// They're displayed and edited as a list of rules, which are applied in order
/// starting from no files. Each rule either adds (`+`) or removes (`-`) the files
/// matched by a fileset expression. Paths in the rules are relative to the
/// workspace root. For example, these rules include everything except the
/// `build/` directory, but do include `build/config/`:
///
/// ```text
/// + all()
/// - build
/// + build/config
/// ```
///
/// The `sparse()` fileset function refers to the current sparse patterns.
#[derive(Subcommand, Clone, Debug)]
#[command(verbatim_doc_comment)]
pub(crate) enum SparseCommand {
    Edit(SparseEditArgs),
    List(SparseListArgs),
    Reset(SparseResetArgs),
    Set(SparseSetArgs),
}

#[instrument(skip_all)]
pub(crate) async fn cmd_sparse(
    ui: &mut Ui,
    command: &CommandHelper,
    subcommand: &SparseCommand,
) -> Result<(), CommandError> {
    match subcommand {
        SparseCommand::Edit(args) => cmd_sparse_edit(ui, command, args).await,
        SparseCommand::List(args) => cmd_sparse_list(ui, command, args).await,
        SparseCommand::Reset(args) => cmd_sparse_reset(ui, command, args).await,
        SparseCommand::Set(args) => cmd_sparse_set(ui, command, args).await,
    }
}

/// Replaces the sparse patterns, which were `old_patterns` when they were
/// read, with `new_patterns`, and updates the files in the working copy.
async fn update_sparse_patterns(
    ui: &mut Ui,
    workspace_command: &mut WorkspaceCommandHelper,
    old_patterns: &FilesetExpression,
    new_patterns: FilesetExpression,
) -> Result<(), CommandError> {
    let (mut locked_ws, wc_commit) = workspace_command.start_working_copy_mutation().await?;
    if locked_ws.locked_wc().sparse_patterns()? != old_patterns {
        return Err(RunnerError::ConcurrentWorkingCopyOperation.into());
    }
    let stats = locked_ws
        .locked_wc()
        .set_sparse_patterns(new_patterns)
        .await
        .map_err(|err| internal_error_with_message("Failed to update working copy paths", err))?;
    let operation_id = locked_ws.locked_wc().old_operation_id().clone();
    locked_ws.finish(operation_id).await?;
    print_checkout_stats(ui, &stats, &wc_commit)?;
    Ok(())
}

/// Formats the rule as a line of `jj sparse list` and `jj sparse edit`.
fn format_sparse_rule(rule: &SparseRule) -> String {
    let marker = match rule.kind {
        SparseRuleKind::Include => '+',
        SparseRuleKind::Exclude => '-',
    };
    let expression = fileset::format_workspace_relative(&rule.expression);
    format!("{marker} {expression}")
}

/// Returns the paths of the sparse patterns, which must be path prefixes.
fn sparse_patterns_to_paths(
    patterns: &FilesetExpression,
) -> Result<Vec<RepoPathBuf>, CommandError> {
    let paths = patterns
        .to_prefix_paths()
        .ok_or_else(|| user_error("The sparse patterns aren't a list of paths"))?;
    Ok(paths.into_iter().map(ToOwned::to_owned).collect())
}

/// Returns sparse patterns matching the files under the given paths.
fn sparse_patterns_from_paths(paths: impl IntoIterator<Item = RepoPathBuf>) -> FilesetExpression {
    FilesetExpression::union_all(
        paths
            .into_iter()
            .map(FilesetExpression::prefix_path)
            .collect(),
    )
}
