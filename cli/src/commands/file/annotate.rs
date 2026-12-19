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

use std::num::NonZeroUsize;
use std::ops::Range;

use clap_complete::ArgValueCandidates;
use clap_complete::ArgValueCompleter;
use jj_lib::annotate::FileAnnotation;
use jj_lib::annotate::FileAnnotator;
use jj_lib::annotate::LineOrigin;
use jj_lib::backend::MergedTreeValueExt as _;
use jj_lib::repo::Repo;
use jj_lib::revset::RevsetExpression;
use tracing::instrument;

use crate::cli_util::CommandHelper;
use crate::cli_util::RevisionArg;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::commit_templater::AnnotationLine;
use crate::complete;
use crate::templater::TemplateRenderer;
use crate::ui::Ui;

/// Show the source change for each line of the target file.
///
/// Annotates a revision line by line. Each line includes the source change that
/// introduced the associated line. A path to the desired file must be provided.
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct FileAnnotateArgs {
    /// the file to annotate
    #[arg(value_hint = clap::ValueHint::AnyPath)]
    #[arg(add = ArgValueCompleter::new(complete::all_revision_files))]
    path: String,

    /// Only annotate the given range of lines (can be repeated)
    ///
    /// Line numbers start at 1, with START and END inclusive. Omitting either end will
    /// annotate the whole file before / after that point. `START:+COUNT`
    /// selects `COUNT` lines beginning at `START`.
    ///
    /// For example, `-L 5:7` and `-L 5:+3` both annotate lines 5, 6, and 7.
    #[arg(long, short = 'L', value_name = "START:END", value_parser = parse_line_range)]
    lines: Option<Vec<Range<usize>>>,

    /// an optional revision to start at
    #[arg(long, short, value_name = "REVSET")]
    #[arg(add = ArgValueCompleter::new(complete::revset_expression_all))]
    revision: Option<RevisionArg>,

    /// Render each line using the given template
    ///
    /// All 0-argument methods of the [`AnnotationLine` type][AnnotationLine]
    /// are available as keywords in the template expression. See
    /// [`jj help -k templates`][templates] for more information.
    ///
    /// If not specified, this defaults to the `templates.file_annotate`
    /// setting.
    ///
    /// [AnnotationLine]:
    ///     https://docs.jj-vcs.dev/latest/templates/#annotationline-type
    ///
    /// [templates]: https://docs.jj-vcs.dev/latest/templates/
    #[arg(long, short = 'T')]
    #[arg(add = ArgValueCandidates::new(complete::template_aliases))]
    template: Option<String>,
}

#[instrument(skip_all)]
pub(crate) async fn cmd_file_annotate(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &FileAnnotateArgs,
) -> Result<(), CommandError> {
    let workspace_command = command.workspace_helper(ui).await?;
    let repo = workspace_command.repo();
    let starting_commit = workspace_command
        .resolve_single_rev(ui, args.revision.as_ref().unwrap_or(&RevisionArg::AT))
        .await?;
    let file_path = workspace_command.parse_file_path(&args.path)?;
    let file_value = starting_commit.tree().path_value(&file_path).await?;
    let ui_path = workspace_command.format_file_path(&file_path);

    if file_value.is_absent() {
        return Err(user_error(format!("No such path: {ui_path}")));
    }
    if file_value.to_file_id_merge().is_none() {
        return Err(user_error(format!(
            "Path exists but is not a regular file: {ui_path}"
        )));
    }

    let template_text = match &args.template {
        Some(value) => value.clone(),
        None => workspace_command
            .settings()
            .get_string("templates.file_annotate")?,
    };
    let language = workspace_command.commit_template_language();
    let template = workspace_command.parse_template(ui, &language, &template_text)?;

    // TODO: Should we add an option to limit the domain to e.g. recent commits?
    // Note that this is probably different from "--skip REVS", which won't
    // exclude the revisions, but will ignore diffs in those revisions as if
    // ancestor revisions had new content.
    let mut annotator =
        FileAnnotator::from_commit(&starting_commit, &file_path, args.lines.as_deref()).await?;
    annotator
        .compute(repo.as_ref(), &RevsetExpression::all())
        .await?;
    let annotation = annotator.to_annotation();

    render_file_annotation(
        repo.as_ref(),
        ui,
        &template,
        &annotation,
        args.lines.as_deref(),
    )
    .await?;
    Ok(())
}

async fn render_file_annotation(
    repo: &dyn Repo,
    ui: &mut Ui,
    template_render: &TemplateRenderer<'_, AnnotationLine>,
    annotation: &FileAnnotation,
    line_ranges: Option<&[Range<usize>]>,
) -> Result<(), CommandError> {
    ui.request_pager();
    let mut formatter = ui.stdout_formatter();
    let mut last_id = None;
    let mut hunk_number = 0;
    // At least in cases where the repository was jj-initialized shallowly,
    // then unshallow'd with git, some changes will not have a commit id
    // because jj does not import the unshallow'd commits. So we default
    // to the root commit for now.
    let default_line_origin = LineOrigin {
        commit: repo.store().root_commit().await,
        line_number: 0,
    };
    for (line_number, (line_origin, content)) in annotation.line_origins().enumerate() {
        // Filter out this line if applicable.
        if line_ranges.is_some_and(|ranges| !ranges.iter().any(|r| r.contains(&line_number))) {
            // Start a new hunk after a gap.
            last_id = None;
            continue;
        }

        let line_origin = line_origin.unwrap_or(&default_line_origin);
        let first_line_in_hunk = last_id != Some(line_origin.commit.id());
        if first_line_in_hunk {
            hunk_number += 1;
        }
        let annotation_line = AnnotationLine {
            commit: line_origin.commit.clone(),
            content: content.to_owned(),
            line_number: line_number + 1,
            original_line_number: line_origin.line_number + 1,
            first_line_in_hunk,
            hunk_index: hunk_number - 1,
        };
        template_render.format(&annotation_line, formatter.as_mut())?;
        last_id = Some(line_origin.commit.id());
    }

    Ok(())
}

/// Parses a 1-based inclusive line range into a 0-based half-open range.
fn parse_line_range(text: &str) -> Result<Range<usize>, String> {
    let parse_positive = |text: &str| {
        text.parse::<NonZeroUsize>()
            .map(NonZeroUsize::get)
            .map_err(|err| format!("invalid number `{text}`: {err}"))
    };

    let (start_text, end_text) = text
        .split_once(':')
        .ok_or("expected START:END, START:, :END, or START:+COUNT")?;

    // parsing the start index
    let start = if start_text.is_empty() {
        1
    } else {
        parse_positive(start_text)?
    };

    // parsing the end index
    let end = if end_text.is_empty() {
        // No upper limit provided
        usize::MAX
    } else if let Some(count_text) = end_text.strip_prefix('+') {
        // Count provided
        start.saturating_add(parse_positive(count_text)? - 1)
    } else {
        // Regular index provided
        parse_positive(end_text)?
    };

    if end < start {
        return Err(format!("start line {start} is after end line {end}"));
    }

    Ok(start - 1..end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_line_range() {
        assert_eq!(parse_line_range("5:7"), Ok(4..7));
        assert_eq!(parse_line_range("7:7"), Ok(6..7));
        // Open-ended
        assert_eq!(parse_line_range(":3"), Ok(0..3));
        assert_eq!(parse_line_range("3:"), Ok(2..usize::MAX));
        // Line count
        assert_eq!(parse_line_range("10:+3"), Ok(9..12));
        assert_eq!(parse_line_range("10:+1"), Ok(9..10));
        assert_eq!(parse_line_range(":+3"), Ok(0..3));
    }

    #[test]
    fn test_parse_line_range_invalid() {
        // Missing separator
        assert!(parse_line_range("").is_err());
        assert!(parse_line_range("28").is_err());
        // Line numbers and counts start at 1
        assert!(parse_line_range("0:5").is_err());
        assert!(parse_line_range("10:+0").is_err());
        // Not a number
        assert!(parse_line_range("a:3").is_err());
        assert!(parse_line_range("5:-2").is_err());
        // Reversed
        assert_eq!(
            parse_line_range("7:5"),
            Err("start line 7 is after end line 5".to_string())
        );
    }
}
