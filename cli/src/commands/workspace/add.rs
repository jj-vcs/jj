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

use std::fs;

use futures::future::try_join_all;
use itertools::Itertools as _;
use jj_lib::commit::CommitIteratorExt as _;
use jj_lib::file_util;
use jj_lib::file_util::IoResultExt as _;
#[cfg(feature = "git")]
use jj_lib::git::GitSubprocessOptions;
#[cfg(feature = "git")]
use jj_lib::git::create_worktree;
use jj_lib::ref_name::WorkspaceNameBuf;
use jj_lib::repo::Repo as _;
use jj_lib::rewrite::merge_commit_trees;
use jj_lib::workspace::Workspace;
use tracing::instrument;

use crate::cli_util::CommandHelper;
use crate::cli_util::RevisionArg;
use crate::command_error::CommandError;
use crate::command_error::internal_error_with_message;
use crate::command_error::user_error;
#[cfg(feature = "git")]
use crate::commands::git::maybe_add_gitignore;
use crate::description_util::add_trailers;
use crate::description_util::join_message_paragraphs;
use crate::ui::Ui;

/// How to handle sparse patterns when creating a new workspace.
#[derive(clap::ValueEnum, Clone, Debug, Eq, PartialEq)]
pub(crate) enum SparseInheritance {
    /// Copy all sparse patterns from the current workspace.
    Copy,
    /// Include all files in the new workspace.
    Full,
    /// Clear all files from the workspace (it will be empty).
    Empty,
}

/// The type of workspace to create.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, clap::ValueEnum)]
enum WorkspaceType {
    /// The workspace will store operations in the repo op log (alias: normal)
    // We use short names for enum values so that errors say that the possible values are `n, i`.
    #[value(name = "n", alias("normal"))]
    Normal,

    /// The workspace will store operations in its own independent op log
    /// (alias: independent)
    #[value(name = "i", alias("independent"))]
    Independent,
}

/// Add a workspace
///
/// By default, the new workspace inherits the sparse patterns of the current
/// workspace. You can override this with the `--sparse-patterns` option.
#[derive(clap::Args, Clone, Debug)]
pub struct WorkspaceAddArgs {
    /// Where to create the new workspace
    #[arg(value_hint = clap::ValueHint::DirPath)]
    destination: String,

    /// A name for the workspace
    ///
    /// To override the default, which is the basename of the destination
    /// directory.
    #[arg(long)]
    name: Option<WorkspaceNameBuf>,

    /// The type of workspace to create
    #[arg(long, value_enum, default_value_t = WorkspaceType::Normal)]
    workspace_type: WorkspaceType,

    /// A list of parent revisions for the working-copy commit of the newly
    /// created workspace. You may specify nothing, or any number of parents.
    ///
    /// If no revisions are specified, this defaults to the
    /// `revsets.workspace-add` setting, or `heads(::@ & immutable())` if it is
    /// not set. The revset is evaluated in the current workspace, so with the
    /// default setting, the new working-copy commit will be created on top of
    /// the closest immutable ancestors of the current working-copy commit.
    /// That way, the workspaces don't share any mutable commits, which reduces
    /// the risk of making one of them stale or causing divergence when
    /// rewriting commits from the other.
    ///
    /// If any revisions are specified, the new workspace will be created, and
    /// the new working-copy commit will be created with all these revisions as
    /// parents, i.e. the working-copy commit will exist as if you had run `jj
    /// new r1 r2 r3 ...`.
    #[arg(long = "revision", short, value_name = "REVSETS", alias = "revisions")]
    revisions: Vec<RevisionArg>,

    /// The change description to use
    #[arg(long = "message", short, value_name = "MESSAGE")]
    message_paragraphs: Vec<String>,

    /// Create a corresponding Git worktree for this workspace
    ///
    /// By default, a Git worktree is created when the current workspace is
    /// colocated and the [git.colocate config] is `true`.
    ///
    /// [git.colocate config]:
    ///     https://docs.jj-vcs.dev/latest/config/#default-colocation
    #[cfg(feature = "git")]
    #[arg(long, conflicts_with = "no_colocate")]
    colocate: bool,

    /// Do not create a Git worktree for this workspace
    #[cfg(feature = "git")]
    #[arg(long, conflicts_with = "colocate")]
    no_colocate: bool,

    /// How to handle sparse patterns when creating a new workspace.
    #[arg(long, value_enum, default_value_t = SparseInheritance::Copy)]
    sparse_patterns: SparseInheritance,

    /// When adding a new independent workspace, whether to fork the oplog from
    /// the current workspace. If false, the new independent workspace will
    /// start with an empty oplog.
    #[arg(long = "fork-oplog", default_value_t = false)]
    fork_oplog: bool,
}

#[instrument(skip_all)]
pub async fn cmd_workspace_add(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &WorkspaceAddArgs,
) -> Result<(), CommandError> {
    check_new_working_copy_writable(command)?;
    let old_workspace_command = command.workspace_helper(ui).await?;
    let destination_path = command.cwd().join(&args.destination);
    let workspace_name = if let Some(name) = &args.name {
        name.to_owned()
    } else {
        let file_name = destination_path.file_name().ok_or_else(|| {
            user_error("Cannot determine workspace name from destination path")
                .hinted("Use `--name` to specify a workspace name.")
        })?;
        file_name
            .to_str()
            .ok_or_else(|| user_error("Destination path is not valid UTF-8"))?
            .into()
    };
    if workspace_name.as_str().is_empty() {
        return Err(user_error("New workspace name cannot be empty"));
    }

    let workspace_type = match args.workspace_type {
        WorkspaceType::Normal => jj_lib::workspace_store::WorkspaceType::Regular,
        WorkspaceType::Independent => jj_lib::workspace_store::WorkspaceType::Independent,
    };

    if workspace_type == jj_lib::workspace_store::WorkspaceType::Regular
        && old_workspace_command.workspace().workspace_type()
            == jj_lib::workspace_store::WorkspaceType::Independent
    {
        return Err(
            user_error("Cannot create a regular workspace from an independent workspace").hinted(
                "Change your working directory to the main workspace then retry this command. \
                 Alternatively, you can create an independent workspace with \
                 `--workspace-type=independent`.",
            ),
        );
    }

    let repo = old_workspace_command.repo();
    // if repo
    //     .base_repo()
    //     .loader()
    //     .workspace_store()
    //     .get_workspace_metadata_by_workspace_name(&workspace_name)?
    //     .is_some()
    // {
    //     return Err(user_error(format!(
    //         "Workspace named '{name}' already exists",
    //         name = workspace_name.as_symbol()
    //     )));
    // }
    if repo.view().get_wc_commit_id(&workspace_name).is_some() {
        return Err(user_error(format!(
            "Workspace named '{name}' already exists",
            name = workspace_name.as_symbol()
        )));
    }
    // Resolve the parents before creating the workspace so an invalid revset
    // doesn't leave a half-created workspace behind. If no parent revisions are
    // specified, use `revsets.workspace-add`.
    let mut differs_from_wc_parents = false;
    let parent_ids = if !args.revisions.is_empty() {
        old_workspace_command
            .resolve_some_revsets(ui, &args.revisions)
            .await?
    } else {
        let revset = old_workspace_command
            .settings()
            .get_string("revsets.workspace-add")?;
        let parent_ids = old_workspace_command
            .resolve_some_revsets(ui, &[RevisionArg::from(revset)])
            .await
            .map_err(|err| err.hinted("Use `--revision` to specify parent revisions."))?;
        if let Some(old_wc_commit) = old_workspace_command.get_wc_commit().await? {
            // Only tell the user about it if the result differs from the current
            // working copy's parents.
            differs_from_wc_parents = !parent_ids
                .iter()
                .sorted()
                .eq(old_wc_commit.parent_ids().iter().sorted());
        }
        parent_ids
    };
    let parents = try_join_all(
        parent_ids
            .iter()
            .map(|id| repo.store().get_commit_async(id)),
    )
    .await?;

    if !destination_path.exists() {
        fs::create_dir(&destination_path).context(&destination_path)?;
    } else if !file_util::is_empty_dir(&destination_path)? {
        return Err(user_error(
            "Destination path exists and is not an empty directory",
        ));
    }

    #[cfg(feature = "git")]
    {
        let should_colocate = if args.colocate {
            true
        } else if args.no_colocate {
            false
        } else {
            old_workspace_command.working_copy_shared_with_git()
                && old_workspace_command.settings().get_bool("git.colocate")?
        };
        if should_colocate {
            let subprocess_options =
                GitSubprocessOptions::from_settings(old_workspace_command.settings())?;
            create_worktree(repo.store(), subprocess_options, &destination_path)?;
            writeln!(ui.status(), "Created Git worktree for the new workspace.")?;
        }
    }

    let working_copy_factory = command.get_working_copy_factory()?;
    let repo_path = old_workspace_command.repo_path().to_path_buf();

    let sparsity = match args.sparse_patterns {
        SparseInheritance::Full => None,
        SparseInheritance::Empty => Some(vec![]),
        SparseInheritance::Copy => {
            let sparse_patterns = old_workspace_command
                .working_copy()
                .sparse_patterns()?
                .to_vec();
            Some(sparse_patterns)
        }
    };

    // fork_oplog=false is only allowed for independent workspaces (regular
    // workspaces always use the repo's oplog).
    let repo =
        if args.fork_oplog || workspace_type == jj_lib::workspace_store::WorkspaceType::Regular {
            repo.clone()
        } else {
            let root_operation = repo.base_repo().loader().root_operation().await;
            repo.reload_at(&root_operation).await?
        };

    // If we add per-workspace configuration, we'll need to reload settings for
    // the new workspace.
    let (new_workspace, repo) = Workspace::init_workspace_with_existing_repo(
        &destination_path,
        &repo_path,
        &repo,
        working_copy_factory,
        workspace_name.clone(),
        workspace_type,
        Some(old_workspace_command.workspace_name()),
    )
    .await?;
    writeln!(
        ui.status(),
        "Created workspace in \"{}\"",
        file_util::relative_path(command.cwd(), &destination_path).display()
    )?;
    // Show a warning if the user passed a path without a separator, since they
    // may have intended the argument to only be the name for the workspace.
    if !args.destination.contains(std::path::is_separator) {
        writeln!(
            ui.warning_default(),
            r#"Workspace created inside current directory. If this was unintentional, delete the "{}" directory and run `jj workspace forget {name}` to remove it."#,
            args.destination,
            name = workspace_name.as_symbol()
        )?;
    }

    let mut new_workspace_command = command.for_workable_repo(ui, new_workspace, repo)?;
    // Keep the colocated Git worktree from tracking Jujutsu's own files.
    #[cfg(feature = "git")]
    maybe_add_gitignore(&new_workspace_command)?;

    if let Some(sparse_patterns) = sparsity {
        let (mut locked_ws, _wc_commit) =
            new_workspace_command.start_working_copy_mutation().await?;
        locked_ws
            .locked_wc()
            .set_sparse_patterns(sparse_patterns)
            .await
            .map_err(|err| internal_error_with_message("Failed to set sparse patterns", err))?;
        let operation_id = locked_ws.locked_wc().old_operation_id().clone();
        locked_ws.finish(operation_id).await?;
    }

    let mut tx = new_workspace_command.start_transaction();
    // Attribute the operation to the workspace the command was run in, so e.g.
    // `jj undo` there undoes it
    tx.set_workspace_name(old_workspace_command.workspace_name());
    // TODO: Delete this warning in jj 0.54+
    if differs_from_wc_parents {
        writeln!(
            ui.status(),
            "Created working copy on top of `revsets.workspace-add` instead of the current \
             working copy's parents."
        )?;
        writeln!(
            ui.hint_default(),
            "Use `-r @-` to create it on top of the current working copy's parents instead."
        )?;
    }

    let tree = merge_commit_trees(tx.repo(), &parents).await?;
    let parent_ids = parents.iter().ids().cloned().collect_vec();
    let mut commit_builder = tx.repo_mut().new_commit(parent_ids, tree).detach();
    let mut description = join_message_paragraphs(&args.message_paragraphs);
    if !description.is_empty() {
        // The first trailer would become the first line of the description.
        // Also, a commit with no description is treated in a special way in jujutsu: it
        // can be discarded as soon as it's no longer the working copy. Adding a
        // trailer to an empty description would break that logic.
        commit_builder.set_description(description);
        description = add_trailers(ui, &tx, &commit_builder).await?;
    }
    commit_builder.set_description(&description);
    let new_wc_commit = commit_builder.write(tx.repo_mut()).await?;

    tx.edit(&new_wc_commit)?;

    if workspace_type == jj_core::workspace_store::WorkspaceType::Independent {
        tx.repo_mut()
            .set_view_for_new_independent_workspace(&workspace_name, &new_wc_commit)
            .await?;
    }

    tx.finish(
        ui,
        format!(
            "create initial working-copy commit in workspace {name}",
            name = workspace_name.as_symbol()
        ),
    )
    .await?;
    Ok(())
}

// Like check_working_copy_writable(), but --at-op is respected.
fn check_new_working_copy_writable(command: &CommandHelper) -> Result<(), CommandError> {
    let hint = if command.global_args().ignore_working_copy {
        "Don't use --ignore-working-copy."
    } else if command.global_args().no_integrate_operation {
        "Don't use --no-integrate-operation."
    } else {
        return Ok(());
    };
    Err(user_error("This command must be able to update the working copy.").hinted(hint))
}
