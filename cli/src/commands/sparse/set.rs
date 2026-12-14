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

use std::slice;

use clap_complete::ArgValueCompleter;
use jj_lib::fileset::FilesetExpression;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::sparse::SparseRule;
use jj_lib::sparse::SparseRuleKind;
use jj_lib::sparse::SparseRules;
use tracing::instrument;

use super::update_sparse_patterns;
use crate::cli_args::merge_args_with;
use crate::cli_util::CommandHelper;
use crate::command_error::CommandError;
use crate::complete;
use crate::ui::Ui;

/// Update the patterns that are present in the working copy
///
/// Patterns are fileset expressions (see `jj help -k filesets`). Like in other
/// commands, paths are relative to the current directory.
///
/// For example, if all you need is the `README.md` and the `lib/` directory,
/// use `jj sparse set README.md lib`. If you then no longer need the
/// `lib/tests/` directory, use `jj sparse set --exclude lib/tests`.
///
/// `--include` and `--exclude` add rules (see `jj sparse --help`) after the
/// current patterns in the order they're given.
#[derive(clap::Args, Clone, Debug)]
pub struct SparseSetArgs {
    /// Replace the patterns with the files matched by these filesets
    #[arg(
        value_name = "FILESETS",
        value_hint = clap::ValueHint::AnyPath,
        conflicts_with_all = ["include", "exclude", "add", "remove", "clear"],
    )]
    #[arg(add = ArgValueCompleter::new(complete::all_revision_files))]
    filesets: Vec<String>,

    /// Add the files matched by this fileset (can be repeated)
    #[arg(
        long,
        value_name = "FILESET",
        value_hint = clap::ValueHint::AnyPath,
        conflicts_with_all = ["add", "remove"],
    )]
    #[arg(add = ArgValueCompleter::new(complete::all_revision_files))]
    include: Vec<String>,

    /// Remove the files matched by this fileset (can be repeated)
    #[arg(
        long,
        value_name = "FILESET",
        value_hint = clap::ValueHint::AnyPath,
        conflicts_with_all = ["add", "remove"],
    )]
    #[arg(add = ArgValueCompleter::new(complete::all_revision_files))]
    exclude: Vec<String>,

    /// Deprecated. Use `--include` instead.
    #[arg(
        long,
        hide = true,
        value_hint = clap::ValueHint::AnyPath,
        value_parser = |s: &str| RepoPathBuf::from_relative_path(s),
    )]
    add: Vec<RepoPathBuf>,

    /// Deprecated. Use `--exclude` instead.
    #[arg(
        long,
        hide = true,
        conflicts_with = "clear",
        value_hint = clap::ValueHint::AnyPath,
        value_parser = |s: &str| RepoPathBuf::from_relative_path(s),
    )]
    remove: Vec<RepoPathBuf>,

    /// Start from no files instead of the current patterns
    #[arg(long)]
    clear: bool,
}

#[instrument(skip_all)]
pub async fn cmd_sparse_set(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &SparseSetArgs,
) -> Result<(), CommandError> {
    if !args.add.is_empty() {
        writeln!(
            ui.warning_default(),
            "`--add` is deprecated; use `--include` instead"
        )?;
    }
    if !args.remove.is_empty() {
        writeln!(
            ui.warning_default(),
            "`--remove` is deprecated; use `--exclude` instead"
        )?;
    }
    if !args.add.is_empty() || !args.remove.is_empty() {
        writeln!(
            ui.hint_default(),
            "`--include` and `--exclude` take fileset expressions with paths relative to the \
             current directory."
        )?;
    }
    let mut workspace_command = command.workspace_helper(ui).await?;
    let old_patterns = workspace_command.working_copy().sparse_patterns()?.clone();
    let mut rules = if args.clear || !args.filesets.is_empty() {
        SparseRules::new()
    } else {
        SparseRules::from_expression(old_patterns.clone())
    };
    if !args.filesets.is_empty() {
        let expression = workspace_command.parse_union_filesets(ui, &args.filesets)?;
        rules.push(SparseRule::include(expression));
    }
    let matches = command
        .matches()
        .subcommand_matches("sparse")
        .and_then(|matches| matches.subcommand_matches("set"))
        .unwrap();
    let rule_args = merge_args_with(
        matches,
        &[("include", &args.include), ("exclude", &args.exclude)],
        |id, value| match id {
            "include" => (SparseRuleKind::Include, value),
            "exclude" => (SparseRuleKind::Exclude, value),
            _ => unreachable!("unexpected id {id:?}"),
        },
    );
    for (kind, value) in rule_args {
        let expression = workspace_command.parse_union_filesets(ui, slice::from_ref(value))?;
        rules.push(SparseRule { kind, expression });
    }
    // Paths relative to the workspace root
    let prefix_path = |path: &RepoPathBuf| FilesetExpression::prefix_path(path.clone());
    rules.extend(args.remove.iter().map(prefix_path).map(SparseRule::exclude));
    rules.extend(args.add.iter().map(prefix_path).map(SparseRule::include));
    let new_patterns = rules.into_expression();
    update_sparse_patterns(ui, &mut workspace_command, &old_patterns, new_patterns).await
}
