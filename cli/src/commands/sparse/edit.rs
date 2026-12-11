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

use std::collections::HashMap;

use itertools::Itertools as _;
use jj_lib::fileset;
use jj_lib::fileset::FilesetDiagnostics;
use jj_lib::fileset::FilesetParseContext;
use jj_lib::sparse::SparseRule;
use jj_lib::sparse::SparseRuleKind;
use jj_lib::sparse::SparseRules;
use jj_lib::ui_path::RepoPathUiConverter;
use tracing::instrument;

use super::format_sparse_rule;
use super::update_sparse_patterns;
use crate::cli_util::CommandHelper;
use crate::cli_util::WorkspaceCommandHelper;
use crate::command_error::CommandError;
use crate::command_error::print_parse_diagnostics;
use crate::command_error::user_error;
use crate::command_error::user_error_with_message;
use crate::description_util::LineNumber;
use crate::description_util::TextEditor;
use crate::ui::Ui;

/// Start an editor to update the patterns that are present in the working copy
///
/// The patterns are edited as a list of rules (see `jj sparse --help`). Paths
/// are relative to the workspace root.
#[derive(clap::Args, Clone, Debug)]
pub struct SparseEditArgs {}

#[instrument(skip_all)]
pub async fn cmd_sparse_edit(
    ui: &mut Ui,
    command: &CommandHelper,
    _args: &SparseEditArgs,
) -> Result<(), CommandError> {
    let mut workspace_command = command.workspace_helper(ui).await?;
    // Fail before the user spends time editing
    workspace_command.check_working_copy_writable()?;
    let old_patterns = workspace_command.working_copy().sparse_patterns()?.clone();
    let old_rules = SparseRules::from_expression(old_patterns.clone());
    let content = edit_sparse_rules(&workspace_command.text_editor()?, &old_rules)?;
    let new_rules = parse_sparse_rules(ui, &workspace_command, &content, &old_rules)?;
    // Files may have been changed while the editor was open, and some of them
    // may be about to be removed
    workspace_command.maybe_snapshot(ui).await?;
    let new_patterns = new_rules.into_expression();
    update_sparse_patterns(ui, &mut workspace_command, &old_patterns, new_patterns).await
}

fn edit_sparse_rules(editor: &TextEditor, rules: &SparseRules) -> Result<String, CommandError> {
    let mut content = rules
        .iter()
        .map(|rule| format_sparse_rule(rule) + "\n")
        .join("");
    content.push_str(
        "\
JJ: Each line adds (+) or removes (-) the files matched by a fileset expression,
JJ: starting from no files. Paths are relative to the workspace root.
JJ: Lines starting with \"JJ:\" are ignored.
",
    );
    let content = editor
        .edit_str(content, Some(".jjsparse"), LineNumber::MIN)
        .map_err(|err| err.with_name("sparse patterns"))?;
    Ok(content)
}

/// Parses the edited rules. Lines that weren't changed keep their old rule,
/// so they mean the same even if they'd be parsed differently, such as if a
/// path is also the name of a fileset alias.
fn parse_sparse_rules(
    ui: &Ui,
    workspace_command: &WorkspaceCommandHelper,
    content: &str,
    old_rules: &SparseRules,
) -> Result<SparseRules, CommandError> {
    let old_rules_by_line: HashMap<_, _> = old_rules
        .iter()
        .map(|rule| (format_sparse_rule(rule), rule))
        .collect();
    let workspace_root = workspace_command.workspace_root();
    let path_converter = RepoPathUiConverter::Fs {
        cwd: workspace_root.to_owned(),
        base: workspace_root.to_owned(),
    };
    let context = FilesetParseContext {
        path_converter: &path_converter,
        ..workspace_command.fileset_parse_context()
    };
    let mut diagnostics = FilesetDiagnostics::new();
    let rules = content
        .lines()
        .filter(|line| !line.starts_with("JJ:"))
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .map(|line| {
            if let Some(&rule) = old_rules_by_line.get(line) {
                return Ok(rule.clone());
            }
            let (kind, text) = if let Some(text) = line.strip_prefix('+') {
                (SparseRuleKind::Include, text)
            } else if let Some(text) = line.strip_prefix('-') {
                (SparseRuleKind::Exclude, text)
            } else {
                return Err(user_error(format!(
                    "Sparse pattern must start with '+' or '-': {line}"
                )));
            };
            let expression =
                fileset::parse(&mut diagnostics, text.trim(), &context).map_err(|err| {
                    user_error_with_message(format!("Failed to parse sparse pattern: {line}"), err)
                })?;
            Ok(SparseRule { kind, expression })
        })
        .try_collect()?;
    print_parse_diagnostics(ui, "In sparse pattern", &diagnostics)?;
    Ok(rules)
}
