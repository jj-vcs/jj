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

//! Running operations on a workspace: snapshotting, importing from and
//! exporting to Git, finishing transactions, and updating the working copy.

use std::fmt;
#[cfg(feature = "git")]
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use jj_lib::backend::BackendError;
use jj_lib::backend::BackendResult;
use jj_lib::backend::CommitId;
use jj_lib::commit::Commit;
use jj_lib::gitignore::GitIgnoreFile;
use jj_lib::id_prefix::IdPrefixContext;
use jj_lib::index::IndexError;
use jj_lib::lock::FileLock;
use jj_lib::lock::FileLockError;
use jj_lib::matchers::Matcher;
use jj_lib::matchers::NothingMatcher;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_heads_store;
use jj_lib::op_heads_store::OpHeadsStoreError;
use jj_lib::op_store::OpStoreError;
use jj_lib::op_store::OperationId;
use jj_lib::operation::Operation;
use jj_lib::ref_name::WorkspaceName;
use jj_lib::repo::CheckOutCommitError;
#[cfg(feature = "git")]
use jj_lib::repo::MutableRepo;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo as _;
use jj_lib::repo::RepoLoader;
use jj_lib::repo::RepoLoaderError;
use jj_lib::repo::RewriteRootCommit;
use jj_lib::revset::RevsetEvaluationError;
use jj_lib::revset::RevsetResolutionError;
use jj_lib::rewrite::RebaseOptions;
use jj_lib::transaction::Transaction;
use jj_lib::transaction::TransactionCommitError;
use jj_lib::working_copy::CheckoutError;
use jj_lib::working_copy::CheckoutStats;
use jj_lib::working_copy::LockedWorkingCopy;
use jj_lib::working_copy::ResetError;
use jj_lib::working_copy::SnapshotError;
use jj_lib::working_copy::SnapshotOptions;
use jj_lib::working_copy::SnapshotProgress;
use jj_lib::working_copy::WorkingCopyStateError;
use jj_lib::workspace::LockedWorkspace;
use jj_lib::workspace::RecoverWorkspaceError;
use jj_lib::workspace::WorkingCopyFreshness;
use jj_lib::workspace::Workspace;
use thiserror::Error;

use crate::workspace_env::WorkspaceEnvironment;
use crate::workspace_env::WorkspaceEnvironmentError;

/// A token that holds a lock for git import/export operations in colocated
/// repositories. For non-colocated repos, this is an empty token (no actual
/// lock held). The lock is automatically released when this token is dropped.
pub struct GitImportExportLock {
    pub(crate) _lock: Option<FileLock>,
}

/// A [`ReadonlyRepo`] along with data derived from it and the user's config.
///
/// The short commit/change ID prefixes in the [`IdPrefixContext`] are indexed
/// lazily, the first time they're needed.
#[derive(Clone)]
pub struct ReadonlyUserRepo {
    repo: Arc<ReadonlyRepo>,
    id_prefix_context: Arc<IdPrefixContext>,
}

impl ReadonlyUserRepo {
    /// Wraps `repo` with `id_prefix_context`, which is usually created by
    /// [`WorkspaceEnvironment::new_id_prefix_context()`]. The
    /// `id_prefix_context` must not have been used with any other repo.
    ///
    /// [`WorkspaceEnvironment::new_id_prefix_context()`]:
    ///     crate::workspace_env::WorkspaceEnvironment::new_id_prefix_context
    pub fn new(repo: Arc<ReadonlyRepo>, id_prefix_context: IdPrefixContext) -> Self {
        Self {
            repo,
            id_prefix_context: Arc::new(id_prefix_context),
        }
    }

    /// The repo.
    pub fn repo(&self) -> &Arc<ReadonlyRepo> {
        &self.repo
    }

    /// Context for resolving and shortening commit and change ID prefixes in
    /// [`Self::repo()`].
    pub fn id_prefix_context(&self) -> &Arc<IdPrefixContext> {
        &self.id_prefix_context
    }
}

impl fmt::Debug for ReadonlyUserRepo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReadonlyUserRepo")
            .field("op_id", self.repo.op_id())
            .finish_non_exhaustive()
    }
}

/// Options controlling how operations on a workspace interact with the
/// working copy and the operation log.
#[derive(Clone, Debug)]
pub struct RunnerOptions {
    /// Don't snapshot or update the working copy.
    pub ignore_working_copy: bool,
    /// Publish new operations to the operation log. If false, operations are
    /// written but left unpublished, and the working copy isn't updated.
    pub integrate_operation: bool,
    /// Allow rewriting immutable commits.
    pub ignore_immutable: bool,
    /// Attributes to record in the metadata of new operations.
    pub transaction_attributes: Vec<(String, String)>,
}

impl RunnerOptions {
    /// Starts a transaction on `repo` for the workspace `workspace_name`, with
    /// the configured operation attributes.
    pub fn start_transaction(
        &self,
        repo: &Arc<ReadonlyRepo>,
        workspace_name: &WorkspaceName,
    ) -> Transaction {
        let mut tx = repo.start_transaction();
        tx.set_workspace_name(workspace_name);
        for (key, value) in &self.transaction_attributes {
            tx.set_attribute(key.clone(), value.clone());
        }
        tx
    }

    /// Writes the operation of `tx`, and publishes it unless
    /// [`Self::integrate_operation`] is false.
    pub async fn maybe_commit_transaction(
        &self,
        tx: Transaction,
        description: impl Into<String>,
    ) -> Result<Arc<ReadonlyRepo>, TransactionCommitError> {
        let unpublished_op = tx.write(description).await?;
        if self.integrate_operation {
            unpublished_op.publish().await
        } else {
            Ok(unpublished_op.leave_unpublished())
        }
    }
}

/// Something noteworthy that happened while snapshotting the working copy,
/// importing from or exporting to Git, or finishing a transaction.
#[derive(Debug)]
pub enum RunnerEvent {
    /// A transaction was not committed because it had no changes.
    NothingChanged,
    /// The `trunk()` revset alias couldn't be resolved in the loaded repo, so
    /// it was temporarily set to `fallback`.
    TrunkAliasFallback {
        /// Why `trunk()` couldn't be resolved.
        error: RevsetResolutionError,
        /// The definition `trunk()` was set to.
        fallback: String,
        /// The environment with the fallback. Later events should be
        /// presented in this environment, e.g. when evaluating revsets that
        /// use `trunk()`.
        env: Arc<WorkspaceEnvironment>,
    },
    /// Concurrent operations were found when loading the repo and are about
    /// to be merged.
    MergingConcurrentOperations {
        /// The concurrent operations.
        operations: Vec<Operation>,
    },
    /// Descendants of rewritten commits were rebased.
    DescendantsRebased {
        /// Number of rebased commits.
        num_rebased: usize,
        /// Why the commits were rebased.
        reason: RebaseReason,
    },
    /// A new operation was written but not published because
    /// [`RunnerOptions::integrate_operation`] is false.
    OperationLeftUnpublished {
        /// ID of the unpublished operation.
        op_id: OperationId,
        /// Whether the operation snapshotted the working copy.
        is_snapshot: bool,
    },
    /// The working copy had changes but the working-copy commit was immutable,
    /// so the changes were snapshotted into a new commit on top of it.
    SnapshotOnImmutableWorkingCopy {
        /// The new working-copy commit.
        new_wc_commit: Commit,
    },
    /// The working-copy commit became immutable, so a new working-copy commit
    /// was created on top of it.
    WorkingCopyBecameImmutable {
        /// The new working-copy commit.
        new_wc_commit: Commit,
    },
    /// The working copy was updated from `old_commit` to `new_commit`.
    WorkingCopyUpdated {
        /// The repo containing the commits.
        repo: ReadonlyUserRepo,
        /// The previous working-copy commit, if any.
        old_commit: Option<Commit>,
        /// The new working-copy commit.
        new_commit: Commit,
        /// Statistics about the files updated in the working copy.
        stats: CheckoutStats,
    },
    /// A transaction was committed, changing the repo from `old_repo` to
    /// `new_repo`.
    TransactionFinished {
        /// The repo before the transaction.
        old_repo: Arc<ReadonlyRepo>,
        /// The repo after the transaction.
        new_repo: ReadonlyUserRepo,
    },
    /// The user's name or email isn't configured, so new commits will have an
    /// empty author and committer.
    UserIdentityNotConfigured {
        /// Whether `user.name` is missing.
        missing_name: bool,
        /// Whether `user.email` is missing.
        missing_email: bool,
    },
    /// Recovery was requested for the working copy, but it wasn't stale (either
    /// it was already up to date, or it was updated before being locked).
    WorkingCopyNotStale,
    /// The stale working copy was updated to `new_commit`.
    StaleWorkingCopyUpdated {
        /// The new working-copy commit.
        new_commit: Commit,
    },
    /// The operation the working copy was last updated at couldn't be found, so
    /// a recovery commit will be created.
    WorkingCopyOperationNotFound(OpStoreError),
    /// A recovery commit with the contents of the working copy was created and
    /// checked out.
    RecoveryCommitCreated {
        /// The recovery commit.
        commit: Commit,
    },
    /// The working copy contains `.jjconflict*` files, which are used to
    /// represent conflicts in Git commits. This likely means that a conflicted
    /// commit was checked out by Git.
    #[cfg(feature = "git")]
    JjConflictFilesInWorkingCopy,
    /// The working-copy commit was moved because Git HEAD had changed.
    #[cfg(feature = "git")]
    GitHeadImported {
        /// Whether Git HEAD hadn't been imported before.
        first_import: bool,
    },
    /// Refs were imported from Git. There may also have been failures.
    #[cfg(feature = "git")]
    GitRefsImported(jj_lib::git::GitImportStats),
    /// Changes imported from Git have been committed.
    #[cfg(feature = "git")]
    GitRefsImportFinished,
    /// Refs were exported to Git. There may also have been failures.
    #[cfg(feature = "git")]
    GitRefsExported(jj_lib::git::GitExportStats),
    /// Git HEAD couldn't be updated to the working-copy commit's parent.
    #[cfg(feature = "git")]
    GitHeadResetFailed(jj_lib::git::GitResetHeadError),
}

/// Why descendant commits were rebased.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RebaseReason {
    /// Commits were rewritten by concurrent operations that were merged.
    ConcurrentOperations,
    /// Commits were rewritten by a transaction.
    RewrittenCommits,
    /// Commits were rewritten in the Git repo.
    RewrittenInGit,
    /// The working-copy commit was rewritten by a snapshot.
    WorkingCopySnapshot,
}

/// Receives [`RunnerEvent`]s from a `WorkspaceOperationRunner`.
#[async_trait(?Send)]
pub trait RunnerEventHandler {
    /// Handles `event`. Returning an error aborts the operation, and the error
    /// is returned from the runner as [`RunnerError::EventHandling`].
    async fn event(
        &mut self,
        event: RunnerEvent,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;

    /// Returns a callback for reporting progress while snapshotting the working
    /// copy.
    fn snapshot_progress(&self) -> Option<Box<SnapshotProgress<'_>>>;
}

/// Resolves the head operation of the operation log. If there are concurrent
/// operations, they're merged and published even if
/// [`RunnerOptions::integrate_operation`] is false.
pub async fn resolve_head_operation(
    event_handler: &mut dyn RunnerEventHandler,
    repo_loader: &RepoLoader,
    workspace_name: &WorkspaceName,
    options: &RunnerOptions,
) -> Result<Operation, RunnerError> {
    op_heads_store::resolve_op_heads(
        repo_loader.op_heads_store().as_ref(),
        repo_loader.op_store(),
        async |op_heads| -> Result<Operation, RunnerError> {
            event_handler
                .event(RunnerEvent::MergingConcurrentOperations {
                    operations: op_heads.clone(),
                })
                .await
                .map_err(RunnerError::EventHandling)?;
            let (merged_repo, num_rebased) = repo_loader
                .merge_operations(
                    op_heads,
                    Some(workspace_name),
                    Some("reconcile divergent operations"),
                    options.transaction_attributes.iter().cloned(),
                )
                .await?;
            if num_rebased > 0 {
                event_handler
                    .event(RunnerEvent::DescendantsRebased {
                        num_rebased,
                        reason: RebaseReason::ConcurrentOperations,
                    })
                    .await
                    .map_err(RunnerError::EventHandling)?;
            }
            Ok(merged_repo.operation().clone())
        },
    )
    .await
}

/// Configuration used when snapshotting the working copy and importing changes
/// from Git.
pub struct SnapshotConfig {
    /// Matches new files that should be tracked automatically.
    pub auto_tracking_matcher: Box<dyn Matcher>,
    /// Ignore patterns in addition to the working copy's `.gitignore` files.
    pub base_ignores: Arc<GitIgnoreFile>,
    /// New files larger than this aren't tracked automatically.
    pub max_new_file_size: u64,
    /// Options for importing Git refs. Only present if the working copy is
    /// shared with Git.
    #[cfg(feature = "git")]
    pub git_import_options: Option<jj_lib::git::GitImportOptions>,
}

impl SnapshotConfig {
    /// Returns the options for snapshotting the working copy with this
    /// configuration.
    pub fn snapshot_options(&self) -> SnapshotOptions<'_> {
        SnapshotOptions {
            base_ignores: self.base_ignores.clone(),
            progress: None,
            start_tracking_matcher: self.auto_tracking_matcher.as_ref(),
            force_tracking_matcher: &NothingMatcher,
            max_new_file_size: self.max_new_file_size,
        }
    }
}

/// Error from snapshotting the working copy, importing from or exporting to
/// Git, or finishing a transaction.
#[derive(Debug, Error)]
pub enum RunnerError {
    /// The working copy needs to be updated, but it can't be.
    #[error("The working copy can't be updated")]
    WorkingCopyNotWritable(WorkingCopyNotWritableReason),
    /// There's no working-copy commit for the workspace.
    #[error("Nothing checked out in this workspace")]
    NothingCheckedOut,
    /// The working copy was changed concurrently.
    #[error("Concurrent working copy operation. Try again.")]
    ConcurrentWorkingCopyOperation,
    /// The lock for importing from and exporting to Git couldn't be taken.
    #[error("Failed to take lock for Git import/export")]
    GitImportExportLock(#[source] FileLockError),
    /// The configured `immutable_heads()` couldn't be resolved.
    #[error("Invalid `revset-aliases.immutable_heads()`")]
    InvalidImmutableHeads(#[source] RevsetResolutionError),
    /// A commit couldn't be checked out in the working copy.
    #[error("Failed to check out commit {}", commit_id.hex())]
    CheckOut {
        /// The commit that was being checked out.
        commit_id: CommitId,
        /// The underlying error.
        #[source]
        source: CheckoutError,
    },
    /// The working copy is stale.
    #[error(transparent)]
    StaleWorkingCopy(#[from] StaleWorkingCopyError),
    /// The workspace environment couldn't be loaded.
    #[error(transparent)]
    Environment(#[from] WorkspaceEnvironmentError),
    /// Error from the commit backend.
    #[error(transparent)]
    Backend(#[from] BackendError),
    /// Error from the index backend.
    #[error(transparent)]
    Index(#[from] IndexError),
    /// Error from the operation store.
    #[error(transparent)]
    OpStore(#[from] OpStoreError),
    /// Error from the operation heads store.
    #[error(transparent)]
    OpHeadsStore(#[from] OpHeadsStoreError),
    /// Error loading the repo.
    #[error(transparent)]
    RepoLoader(#[from] RepoLoaderError),
    /// Error snapshotting the working copy.
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
    /// Error reading or writing the working-copy state.
    #[error(transparent)]
    WorkingCopyState(#[from] WorkingCopyStateError),
    /// Error evaluating a revset.
    #[error(transparent)]
    RevsetEvaluation(#[from] RevsetEvaluationError),
    /// Attempted to rewrite the root commit.
    #[error(transparent)]
    RewriteRootCommit(#[from] RewriteRootCommit),
    /// Error creating a new working-copy commit.
    #[error(transparent)]
    CheckOutCommit(#[from] CheckOutCommitError),
    /// Error resetting the working-copy state.
    #[error(transparent)]
    Reset(#[from] ResetError),
    /// Error creating a recovery commit.
    #[error(transparent)]
    RecoverWorkspace(#[from] RecoverWorkspaceError),
    /// Error committing a transaction.
    #[error(transparent)]
    TransactionCommit(#[from] TransactionCommitError),
    /// Error importing from Git.
    #[cfg(feature = "git")]
    #[error(transparent)]
    GitImport(#[from] jj_lib::git::GitImportError),
    /// Error exporting to Git.
    #[cfg(feature = "git")]
    #[error(transparent)]
    GitExport(#[from] jj_lib::git::GitExportError),
    /// Error resetting Git HEAD.
    #[cfg(feature = "git")]
    #[error(transparent)]
    GitResetHead(#[from] jj_lib::git::GitResetHeadError),
    /// The caller failed to handle a [`RunnerEvent`].
    #[error(transparent)]
    EventHandling(Box<dyn std::error::Error + Send + Sync>),
}

/// The working copy can't be snapshotted because it's not at the repo's
/// operation.
#[derive(Debug, Error)]
pub enum StaleWorkingCopyError {
    /// The working copy was last updated at an operation that's older than the
    /// repo's operation.
    #[error("The working copy is stale (not updated since operation {})", wc_op_id.hex())]
    Stale {
        /// The operation the working copy was last updated at.
        wc_op_id: OperationId,
    },
    /// The working copy was last updated at an operation that's not an
    /// ancestor of the repo's operation. That operation may need to be
    /// integrated into the operation log.
    #[error(
        "The repo was loaded at operation {}, which seems to be a sibling of the working copy's \
         operation {}",
        repo_op_id.hex(),
        wc_op_id.hex()
    )]
    SiblingOperation {
        /// The operation the repo was loaded at.
        repo_op_id: OperationId,
        /// The operation the working copy was last updated at.
        wc_op_id: OperationId,
    },
    /// The working copy's operation couldn't be found.
    #[error("Could not read working copy's operation")]
    OperationNotFound(#[source] OpStoreError),
}

/// Why the working copy can't be updated.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkingCopyNotWritableReason {
    /// [`RunnerOptions::ignore_working_copy`] is set.
    IgnoringWorkingCopy,
    /// [`RunnerOptions::integrate_operation`] is not set.
    NotIntegratingOperations,
    /// The repo was loaded at an operation other than the head operation.
    NotAtHeadOperation,
}

/// Exports the working-copy commit to Git HEAD. Failure to update the HEAD ref
/// is reported as a [`RunnerEvent::GitHeadResetFailed`] event.
#[cfg(feature = "git")]
pub async fn try_reset_git_head(
    event_handler: &mut dyn RunnerEventHandler,
    mut_repo: &mut MutableRepo,
    workspace_name: &WorkspaceName,
    workspace_root: &Path,
    diff_wc_commit: (Option<&Commit>, &Commit),
    _git_import_export_lock: &GitImportExportLock,
) -> Result<(), RunnerError> {
    // Export Git HEAD while holding the git-head lock to prevent races:
    // - Between two finish_transaction calls updating HEAD
    // - With import_git_head importing HEAD concurrently
    // This can still fail if HEAD was updated concurrently by another jj
    // process (overlapping transaction) or a non-jj process (e.g., git
    // checkout). In that case, the actual state will be imported on the next
    // snapshot.
    match jj_lib::git::reset_head(mut_repo, workspace_name, workspace_root, diff_wc_commit).await {
        Ok(()) => Ok(()),
        Err(err @ jj_lib::git::GitResetHeadError::UpdateHeadRef(_)) => {
            event_handler
                .event(RunnerEvent::GitHeadResetFailed(err))
                .await
                .map_err(RunnerError::EventHandling)?;
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

/// Rebases descendants of rewritten commits, except those that are immutable.
/// Returns the number of rebased commits.
pub async fn rebase_mutable_descendants(
    env: &WorkspaceEnvironment,
    options: &RunnerOptions,
    tx: &mut Transaction,
) -> Result<usize, RunnerError> {
    // Commands like "jj git fetch" can update immutable commits to reflect the
    // remote changes. Their immutable descendants shouldn't be rebased. We use
    // tx.base_repo() here because we're interested in existing immutable
    // commits that are still reachable.
    let mut num_rebased = 0;
    let immutable = env
        .resolve_immutable_expression(tx.base_repo().as_ref(), options.ignore_immutable)
        .await?;
    tx.repo_mut()
        .rebase_descendants_with_options(
            &immutable,
            &RebaseOptions::default(),
            |_old_commit, _rebased_commit| num_rebased += 1,
        )
        .await?;
    Ok(num_rebased)
}

/// Check if the working copy is stale and reload the repo if the repo is ahead
/// of the working copy.
///
/// Returns Ok(None) if the workspace doesn't exist in the repo (presumably
/// because it was deleted).
pub async fn handle_stale_working_copy(
    locked_wc: &mut dyn LockedWorkingCopy,
    repo: Arc<ReadonlyRepo>,
    workspace_name: &WorkspaceName,
) -> Result<Option<(Arc<ReadonlyRepo>, Commit)>, RunnerError> {
    let get_wc_commit = |repo: &ReadonlyRepo| -> BackendResult<Option<_>> {
        repo.view()
            .get_wc_commit_id(workspace_name)
            .map(|id| repo.store().get_commit(id))
            .transpose()
    };
    let Some(wc_commit) = get_wc_commit(&repo)? else {
        return Ok(None);
    };
    let old_op_id = locked_wc.old_operation_id().clone();
    match WorkingCopyFreshness::check_stale(locked_wc, &wc_commit, &repo).await {
        Ok(WorkingCopyFreshness::Fresh) => Ok(Some((repo, wc_commit))),
        Ok(WorkingCopyFreshness::Updated(wc_operation)) => {
            let repo = repo.reload_at(&wc_operation).await?;
            if let Some(wc_commit) = get_wc_commit(&repo)? {
                Ok(Some((repo, wc_commit)))
            } else {
                Ok(None)
            }
        }
        Ok(WorkingCopyFreshness::WorkingCopyStale) => Err(StaleWorkingCopyError::Stale {
            wc_op_id: old_op_id,
        }
        .into()),
        Ok(WorkingCopyFreshness::SiblingOperation) => {
            Err(StaleWorkingCopyError::SiblingOperation {
                repo_op_id: repo.op_id().clone(),
                wc_op_id: old_op_id,
            }
            .into())
        }
        Err(err @ OpStoreError::ObjectNotFound { .. }) => {
            Err(StaleWorkingCopyError::OperationNotFound(err).into())
        }
        Err(err) => Err(err.into()),
    }
}

/// Updates the stale working copy from `stale_commit` to `new_commit`.
pub async fn update_stale_working_copy(
    mut locked_ws: LockedWorkspace<'_>,
    op_id: OperationId,
    stale_commit: &Commit,
    new_commit: &Commit,
) -> Result<CheckoutStats, RunnerError> {
    // The same check as start_working_copy_mutation(), but with the stale
    // working-copy commit.
    if stale_commit.tree().tree_ids_and_labels()
        != locked_ws.locked_wc().old_tree().tree_ids_and_labels()
    {
        return Err(RunnerError::ConcurrentWorkingCopyOperation);
    }
    let stats = locked_ws
        .locked_wc()
        .check_out(new_commit)
        .await
        .map_err(|source| RunnerError::CheckOut {
            commit_id: new_commit.id().clone(),
            source,
        })?;
    locked_ws.finish(op_id).await?;

    Ok(stats)
}

/// Updates the working copy of `workspace` from `old_commit` to `new_commit`.
pub async fn update_working_copy(
    repo: &Arc<ReadonlyRepo>,
    workspace: &mut Workspace,
    old_commit: Option<&Commit>,
    new_commit: &Commit,
) -> Result<CheckoutStats, RunnerError> {
    let old_tree = old_commit.map(|commit| commit.tree());
    // TODO: CheckoutError::ConcurrentCheckout should probably just result in a
    // warning for most commands (but be an error for the checkout command)
    let stats = workspace
        .check_out(repo.op_id().clone(), old_tree.as_ref(), new_commit)
        .await
        .map_err(|source| RunnerError::CheckOut {
            commit_id: new_commit.id().clone(),
            source,
        })?;
    Ok(stats)
}
