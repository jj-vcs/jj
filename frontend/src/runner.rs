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
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use futures::TryStreamExt as _;
use jj_lib::backend::BackendError;
use jj_lib::backend::BackendResult;
use jj_lib::backend::CommitId;
use jj_lib::commit::Commit;
use jj_lib::config::ConfigGetError;
use jj_lib::fileset::FilesetDiagnostics;
use jj_lib::fileset::FilesetParseError;
use jj_lib::gitignore::GitIgnoreError;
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
#[cfg(feature = "git")]
use jj_lib::repo_path::RepoPath;
use jj_lib::revset::ResolvedRevsetExpression;
use jj_lib::revset::RevsetEvaluationError;
use jj_lib::revset::RevsetExpression;
use jj_lib::revset::RevsetResolutionError;
use jj_lib::rewrite::RebaseOptions;
use jj_lib::settings::UserSettings;
use jj_lib::store::Store;
use jj_lib::transaction::Transaction;
use jj_lib::transaction::TransactionCommitError;
use jj_lib::working_copy::CheckoutError;
use jj_lib::working_copy::CheckoutStats;
use jj_lib::working_copy::LockedWorkingCopy;
use jj_lib::working_copy::ResetError;
use jj_lib::working_copy::SnapshotError;
use jj_lib::working_copy::SnapshotOptions;
use jj_lib::working_copy::SnapshotProgress;
use jj_lib::working_copy::SnapshotStats;
use jj_lib::working_copy::WorkingCopyStateError;
use jj_lib::workspace;
use jj_lib::workspace::LockedWorkspace;
use jj_lib::workspace::RecoverWorkspaceError;
use jj_lib::workspace::WorkingCopyFreshness;
use jj_lib::workspace::Workspace;
use thiserror::Error;
use tracing::instrument;

use crate::config_util::RemoteSettingDiagnostics;
use crate::config_util::RemoteSettingParseError;
use crate::workspace_env::AutoTrackError;
use crate::workspace_env::WorkspaceEnvironment;
use crate::workspace_env::WorkspaceEnvironmentDiagnostics;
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

/// Options controlling how a [`WorkspaceOperationRunner`] interacts with the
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

/// Formats the event as a short, plain-text message, without hints about how
/// to act on it.
impl fmt::Display for RunnerEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NothingChanged => write!(f, "Nothing changed."),
            Self::TrunkAliasFallback {
                error,
                fallback,
                env: _,
            } => write!(
                f,
                "Failed to resolve `revset-aliases.trunk()`: {error}. The `trunk()` alias is \
                 temporarily set to `{fallback}`."
            ),
            Self::MergingConcurrentOperations { operations: _ } => {
                write!(
                    f,
                    "Concurrent modification detected, resolving automatically."
                )
            }
            Self::DescendantsRebased {
                num_rebased,
                reason,
            } => match reason {
                RebaseReason::ConcurrentOperations => write!(
                    f,
                    "Rebased {num_rebased} descendant commits onto commits rewritten by other \
                     operation."
                ),
                RebaseReason::RewrittenCommits => {
                    write!(f, "Rebased {num_rebased} descendant commits.")
                }
                RebaseReason::RewrittenInGit => write!(
                    f,
                    "Rebased {num_rebased} descendant commits off of commits rewritten from Git."
                ),
                RebaseReason::WorkingCopySnapshot => {
                    write!(
                        f,
                        "Rebased {num_rebased} descendant commits onto updated working copy."
                    )
                }
            },
            Self::OperationLeftUnpublished { op_id, is_snapshot } => {
                let kind = if *is_snapshot {
                    "Snapshot operation"
                } else {
                    "Operation"
                };
                write!(f, "{kind} left unpublished: {op_id:.12}")
            }
            Self::SnapshotOnImmutableWorkingCopy { new_wc_commit: _ } => write!(
                f,
                "The working-copy commit is immutable; a new commit has been created on top of it."
            ),
            Self::WorkingCopyBecameImmutable { new_wc_commit: _ } => write!(
                f,
                "The working-copy commit became immutable; a new commit has been created on top \
                 of it."
            ),
            Self::WorkingCopyUpdated { new_commit, .. } => {
                write!(f, "Updated working copy to commit {:.12}", new_commit.id())
            }
            Self::TransactionFinished { new_repo, .. } => {
                write!(f, "Finished operation {:.12}", new_repo.repo().op_id())
            }
            Self::UserIdentityNotConfigured {
                missing_name,
                missing_email,
            } => {
                let missing = match (missing_name, missing_email) {
                    (true, true) => "Name and email",
                    (true, false) => "Name",
                    (false, true) => "Email",
                    (false, false) => return write!(f, "Name and email are configured."),
                };
                write!(
                    f,
                    "{missing} not configured. Until configured, your commits will be created \
                     with the empty identity, and can't be pushed to remotes."
                )
            }
            Self::WorkingCopyNotStale => {
                write!(f, "Attempted recovery, but the working copy is not stale.")
            }
            Self::StaleWorkingCopyUpdated { new_commit } => {
                write!(
                    f,
                    "Updated working copy to fresh commit {:.12}",
                    new_commit.id()
                )
            }
            Self::WorkingCopyOperationNotFound(err) => write!(
                f,
                "Failed to read working copy's current operation; attempting recovery. Error \
                 message from read attempt: {err}"
            ),
            Self::RecoveryCommitCreated { commit } => {
                write!(
                    f,
                    "Created and checked out recovery commit {:.12}",
                    commit.id()
                )
            }
            #[cfg(feature = "git")]
            Self::JjConflictFilesInWorkingCopy => write!(
                f,
                "The working copy contains '.jjconflict' files. These files are used by `jj` \
                 internally and should not be present in the working copy."
            ),
            #[cfg(feature = "git")]
            Self::GitHeadImported { first_import } => {
                if *first_import {
                    write!(f, "Imported the working copy parent from Git HEAD.")
                } else {
                    write!(f, "Reset the working copy parent to the new Git HEAD.")
                }
            }
            #[cfg(feature = "git")]
            Self::GitRefsImported(stats) => {
                use itertools::Itertools as _;
                write!(f, "Imported refs from Git")?;
                let details = [
                    (stats.abandoned_commits.len(), "abandoned commits"),
                    (
                        stats.rewritten_commit_ids.len(),
                        "updated rewritten commits",
                    ),
                    (stats.failed_ref_names.len(), "failed refs"),
                ]
                .into_iter()
                .filter(|(count, _)| *count > 0)
                .map(|(count, what)| format!("{count} {what}"))
                .collect_vec();
                if !details.is_empty() {
                    write!(f, " ({})", details.join(", "))?;
                }
                write!(f, ".")
            }
            #[cfg(feature = "git")]
            Self::GitRefsImportFinished => {
                write!(f, "Done importing changes from the underlying Git repo.")
            }
            #[cfg(feature = "git")]
            Self::GitRefsExported(stats) => {
                let num_failed = stats.failed_bookmarks.len() + stats.failed_tags.len();
                if num_failed == 0 {
                    write!(f, "Exported refs to Git.")
                } else {
                    write!(f, "Exported refs to Git ({num_failed} failed refs).")
                }
            }
            #[cfg(feature = "git")]
            Self::GitHeadResetFailed(err) => write!(f, "{err}"),
        }
    }
}

/// Receives [`RunnerEvent`]s from a [`WorkspaceOperationRunner`].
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

/// Error from snapshotting the working copy, importing from or exporting to
/// Git, or finishing a transaction.
#[derive(Debug, Error)]
pub enum RunnerError {
    /// The working copy needs to be updated, but it can't be.
    #[error("The working copy can't be updated")]
    WorkingCopyNotWritable(WorkingCopyNotWritableReason),
    /// The root commit was going to be rewritten.
    #[error("The root commit {commit_id:.12} is immutable")]
    RootCommitImmutable {
        /// ID of the root commit.
        commit_id: CommitId,
    },
    /// An immutable commit was going to be rewritten.
    #[error("Commit {commit_id:.12} is immutable")]
    ImmutableCommit {
        /// ID of one of the immutable commits.
        commit_id: CommitId,
        /// Estimated number of immutable commits that would be rewritten,
        /// including descendants, as a lower bound and an optional upper bound.
        num_immutable: (usize, Option<usize>),
    },
    /// There's no working-copy commit for the workspace.
    #[error("Nothing checked out in this workspace")]
    NothingCheckedOut,
    /// The working copy was changed concurrently.
    #[error("Concurrent working copy operation. Try again.")]
    ConcurrentWorkingCopyOperation,
    /// The transaction passed to
    /// [`WorkspaceOperationRunner::finish_transaction()`] wasn't started on the
    /// runner's current repo.
    #[error("Transaction wasn't started on the runner's current repo")]
    UnrelatedTransaction,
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

/// Runs the operations that commands (or other user interfaces) perform on a
/// workspace before and after modifying the repo: snapshotting the working
/// copy, importing from and exporting to Git, finishing transactions, and
/// updating the working copy.
pub struct WorkspaceOperationRunner {
    workspace: Workspace,
    user_repo: ReadonlyUserRepo,
    env: Arc<WorkspaceEnvironment>,
    options: RunnerOptions,
    /// Whether to snapshot changes from the working copy and Git refs.
    may_snapshot_working_copy: bool,
    /// Whether to export changes back to the working copy and Git refs.
    may_update_working_copy: bool,
}

impl WorkspaceOperationRunner {
    /// Creates a runner for `workspace` with `repo` loaded. The working copy
    /// is only snapshotted if `may_snapshot_working_copy` is true and
    /// [`RunnerOptions::ignore_working_copy`] is false, and only updated if
    /// [`RunnerOptions::integrate_operation`] is also true.
    pub fn new(
        workspace: Workspace,
        repo: Arc<ReadonlyRepo>,
        env: Arc<WorkspaceEnvironment>,
        options: RunnerOptions,
        may_snapshot_working_copy: bool,
    ) -> Self {
        let may_snapshot_working_copy = may_snapshot_working_copy && !options.ignore_working_copy;
        let may_update_working_copy = may_snapshot_working_copy && options.integrate_operation;
        Self {
            workspace,
            user_repo: ReadonlyUserRepo::new(repo, env.new_id_prefix_context()),
            env,
            options,
            may_snapshot_working_copy,
            may_update_working_copy,
        }
    }

    /// Loads the repo for `workspace` at the head operation. If there are
    /// concurrent operations, they're merged and published even if
    /// [`RunnerOptions::integrate_operation`] is false.
    pub async fn load_at_head(
        event_handler: &mut dyn RunnerEventHandler,
        workspace: Workspace,
        env: Arc<WorkspaceEnvironment>,
        options: RunnerOptions,
    ) -> Result<Self, RunnerError> {
        let repo_loader = workspace.repo_loader();
        let op_head = resolve_head_operation(
            event_handler,
            repo_loader,
            workspace.workspace_name(),
            &options,
        )
        .await?;
        let repo = repo_loader.load_at(&op_head).await?;
        let may_snapshot_working_copy = !options.ignore_working_copy;
        Self::load_at(
            event_handler,
            workspace,
            repo,
            env,
            options,
            may_snapshot_working_copy,
        )
        .await
    }

    /// Creates a runner like [`Self::new()`], but first checks that the
    /// `trunk()` revset alias, if defined, can be resolved in `repo`. If it
    /// can't, it's temporarily set to `root()` so revsets that use it can
    /// still be evaluated.
    pub async fn load_at(
        event_handler: &mut dyn RunnerEventHandler,
        workspace: Workspace,
        repo: Arc<ReadonlyRepo>,
        mut env: Arc<WorkspaceEnvironment>,
        options: RunnerOptions,
        may_snapshot_working_copy: bool,
    ) -> Result<Self, RunnerError> {
        apply_trunk_alias_fallback(event_handler, &repo, &mut env).await?;
        Ok(Self::new(
            workspace,
            repo,
            env,
            options,
            may_snapshot_working_copy,
        ))
    }

    /// Reloads the repo at the head operation, e.g. after another process
    /// has modified the repo. Concurrent operations are handled like in
    /// [`Self::load_at_head()`], and the `trunk()` revset alias is checked
    /// like in [`Self::load_at()`].
    pub async fn reload_at_head(
        &mut self,
        event_handler: &mut dyn RunnerEventHandler,
    ) -> Result<(), RunnerError> {
        let repo_loader = self.workspace.repo_loader();
        let op_head = resolve_head_operation(
            event_handler,
            repo_loader,
            self.workspace.workspace_name(),
            &self.options,
        )
        .await?;
        let repo = repo_loader.load_at(&op_head).await?;
        apply_trunk_alias_fallback(event_handler, &repo, &mut self.env).await?;
        self.user_repo = ReadonlyUserRepo::new(repo, self.env.new_id_prefix_context());
        Ok(())
    }

    /// The workspace.
    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    /// The current repo.
    pub fn repo(&self) -> &Arc<ReadonlyRepo> {
        self.user_repo.repo()
    }

    /// The current repo along with its short commit/change ID prefix context.
    pub fn user_repo(&self) -> &ReadonlyUserRepo {
        &self.user_repo
    }

    /// The workspace environment.
    pub fn env(&self) -> &Arc<WorkspaceEnvironment> {
        &self.env
    }

    /// The options this runner was created with.
    pub fn options(&self) -> &RunnerOptions {
        &self.options
    }

    /// Sets [`RunnerOptions::ignore_immutable`], e.g. for a single
    /// transaction where the user has chosen to rewrite immutable commits.
    pub fn set_ignore_immutable(&mut self, ignore_immutable: bool) {
        self.options.ignore_immutable = ignore_immutable;
    }

    /// The name of the workspace.
    pub fn workspace_name(&self) -> &WorkspaceName {
        self.workspace.workspace_name()
    }

    /// The root directory of the workspace.
    pub fn workspace_root(&self) -> &Path {
        self.workspace.workspace_root()
    }

    /// Settings for this workspace.
    pub fn settings(&self) -> &UserSettings {
        self.workspace.settings()
    }

    /// Starts a transaction on the current repo, with this workspace's name
    /// and the operation attributes from [`RunnerOptions`].
    pub fn start_transaction(&self) -> Transaction {
        self.options
            .start_transaction(self.user_repo.repo(), self.workspace.workspace_name())
    }

    /// Finishes a transaction started by [`Self::start_transaction()`]:
    /// rebases descendants of rewritten commits, exports to Git, commits the
    /// operation, and updates the working copy. If the transaction has no
    /// changes, nothing is committed.
    ///
    /// Returns [`RunnerError::UnrelatedTransaction`] if `tx` wasn't started on
    /// the runner's current repo, such as when it was started by another
    /// runner or before the runner moved to a new operation.
    pub async fn finish_transaction(
        &mut self,
        event_handler: &mut dyn RunnerEventHandler,
        mut tx: Transaction,
        description: impl Into<String>,
    ) -> Result<(), RunnerError> {
        if !Arc::ptr_eq(tx.base_repo(), self.repo()) {
            return Err(RunnerError::UnrelatedTransaction);
        }
        if !tx.repo_mut().has_changes().await? {
            event_handler
                .event(RunnerEvent::NothingChanged)
                .await
                .map_err(RunnerError::EventHandling)?;
            return Ok(());
        }
        let num_rebased = self.rebase_mutable_descendants(&mut tx).await?;
        if num_rebased > 0 {
            event_handler
                .event(RunnerEvent::DescendantsRebased {
                    num_rebased,
                    reason: RebaseReason::RewrittenCommits,
                })
                .await
                .map_err(RunnerError::EventHandling)?;
        }
        // Acquire git import/export lock before finishing the transaction to ensure
        // Git HEAD export happens atomically with the transaction commit.
        let git_import_export_lock = self.lock_git_import_export()?;
        self.finish_transaction_locked(event_handler, tx, description, &git_import_export_lock)
            .await
    }

    /// Recovers a stale working copy in `workspace`. See
    /// [`Self::recover_stale()`]. Returns the runner at the head operation and
    /// the stats from snapshotting.
    pub async fn recover_stale_working_copy(
        event_handler: &mut dyn RunnerEventHandler,
        workspace: Workspace,
        env: Arc<WorkspaceEnvironment>,
        options: RunnerOptions,
        config: &SnapshotConfig,
        git_import_export_lock: &GitImportExportLock,
    ) -> Result<(Self, SnapshotStats), RunnerError> {
        // Recovery updates the working copy, so check before reading the
        // working copy's operation (the missing-operation path loads at head,
        // which can merge concurrent operations).
        if options.ignore_working_copy {
            return Err(RunnerError::WorkingCopyNotWritable(
                WorkingCopyNotWritableReason::IgnoringWorkingCopy,
            ));
        }
        if !options.integrate_operation {
            return Err(RunnerError::WorkingCopyNotWritable(
                WorkingCopyNotWritableReason::NotIntegratingOperations,
            ));
        }
        // Start at the working copy's operation if possible, so
        // recover_stale() doesn't have to load the repo again.
        let repo_loader = workspace.repo_loader();
        let op = match repo_loader
            .load_operation(workspace.working_copy().operation_id())
            .await
        {
            Ok(op) => op,
            Err(_) => repo_loader.root_operation().await,
        };
        let repo = repo_loader.load_at(&op).await?;
        let mut runner = Self::new(workspace, repo, env, options, true);
        let stats = runner
            .recover_stale(event_handler, config, git_import_export_lock)
            .await?;
        Ok((runner, stats))
    }

    /// Recovers a stale working copy. The working copy is snapshotted on top
    /// of the operation it was last updated at. Then the repo is loaded at the
    /// head operation and the working copy is updated to the working-copy
    /// commit there. If the working copy's operation can't be found, a
    /// recovery commit with the working copy's contents is created instead.
    /// Returns the stats from snapshotting.
    pub async fn recover_stale(
        &mut self,
        event_handler: &mut dyn RunnerEventHandler,
        config: &SnapshotConfig,
        git_import_export_lock: &GitImportExportLock,
    ) -> Result<SnapshotStats, RunnerError> {
        self.check_working_copy_writable()?;
        let repo_loader = self.workspace.repo_loader();
        let op_id = self.workspace.working_copy().operation_id();
        match repo_loader.load_operation(op_id).await {
            Ok(op) => {
                if self.user_repo.repo().op_id() != op.id() {
                    let repo = repo_loader.load_at(&op).await?;
                    self.user_repo = ReadonlyUserRepo::new(repo, self.env.new_id_prefix_context());
                }

                // Snapshot the current working copy on top of the last known working-copy
                // operation, then merge the divergent operations. The wc_commit_id of the
                // merged repo wouldn't change because the old one wins, but it's probably
                // fine if we picked the new wc_commit_id.
                let stale_stats = self
                    .snapshot_working_copy(event_handler, config, git_import_export_lock)
                    .await?;

                let stale_wc_commit = self.get_wc_commit().await?.unwrap();

                self.reload_at_head(event_handler).await?;
                self.update_stale_working_copy(
                    event_handler,
                    &stale_wc_commit,
                    git_import_export_lock,
                )
                .await?;

                // There may be Git refs to import, so snapshot again. Git HEAD
                // will also be imported if it was updated after the working
                // copy became stale. The result wouldn't be ideal, but there
                // should be no data loss at least.
                let fresh_stats = self
                    .snapshot_impl(event_handler, config, git_import_export_lock)
                    .await?;
                let SnapshotStats {
                    mut untracked_paths,
                    mut invalid_utf8_paths,
                } = stale_stats;
                untracked_paths.extend(fresh_stats.untracked_paths);
                invalid_utf8_paths.extend(fresh_stats.invalid_utf8_paths);
                Ok(SnapshotStats {
                    untracked_paths,
                    invalid_utf8_paths,
                })
            }
            Err(err @ OpStoreError::ObjectNotFound { .. }) => {
                event_handler
                    .event(RunnerEvent::WorkingCopyOperationNotFound(err))
                    .await
                    .map_err(RunnerError::EventHandling)?;
                self.reload_at_head(event_handler).await?;
                self.create_and_check_out_recovery_commit(
                    event_handler,
                    config,
                    git_import_export_lock,
                )
                .await
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Snapshots the working copy if it may be snapshotted. If it's stale and
    /// `auto_update_stale` is set, it's recovered with
    /// [`Self::recover_stale_working_copy()`] instead. Returns the runner and
    /// the stats from snapshotting.
    pub async fn snapshot_or_recover_stale(
        mut self,
        event_handler: &mut dyn RunnerEventHandler,
        config: &SnapshotConfig,
        git_import_export_lock: &GitImportExportLock,
        auto_update_stale: bool,
    ) -> Result<(Self, SnapshotStats), RunnerError> {
        if !self.may_snapshot_working_copy {
            return Ok((self, SnapshotStats::default()));
        }
        match self
            .snapshot_impl(event_handler, config, git_import_export_lock)
            .await
        {
            Ok(stats) => Ok((self, stats)),
            Err(RunnerError::StaleWorkingCopy(_)) if auto_update_stale => {
                // This is done here rather than inside snapshot_working_copy()
                // to avoid recursive locking of the working copy.
                let Self {
                    workspace,
                    env,
                    options,
                    ..
                } = self;
                Self::recover_stale_working_copy(
                    event_handler,
                    workspace,
                    env,
                    options,
                    config,
                    git_import_export_lock,
                )
                .await
            }
            Err(err) => Err(err),
        }
    }

    /// Updates the stale working copy from `stale_wc_commit` to the current
    /// working-copy commit.
    async fn update_stale_working_copy(
        &mut self,
        event_handler: &mut dyn RunnerEventHandler,
        stale_wc_commit: &Commit,
        #[cfg_attr(not(feature = "git"), expect(unused_variables))]
        git_import_export_lock: &GitImportExportLock,
    ) -> Result<(), RunnerError> {
        let desired_wc_commit = self.prepare_working_copy_mutation().await?;
        let mut locked_ws = self.workspace.start_working_copy_mutation().await?;
        match WorkingCopyFreshness::check_stale(
            locked_ws.locked_wc(),
            &desired_wc_commit,
            self.user_repo.repo(),
        )
        .await?
        {
            WorkingCopyFreshness::Fresh | WorkingCopyFreshness::Updated(_) => {
                drop(locked_ws);
                event_handler
                    .event(RunnerEvent::WorkingCopyNotStale)
                    .await
                    .map_err(RunnerError::EventHandling)?;
            }
            WorkingCopyFreshness::WorkingCopyStale | WorkingCopyFreshness::SiblingOperation => {
                // Reset Git HEAD first if the repo is colocated
                #[cfg(feature = "git")]
                if self.env.working_copy_shared_with_git() && self.options.integrate_operation {
                    let workspace_name = self.env.workspace_name();
                    let workspace_root = self.env.workspace_root();
                    let mut tx = self
                        .options
                        .start_transaction(self.user_repo.repo(), workspace_name);
                    try_reset_git_head(
                        event_handler,
                        tx.repo_mut(),
                        workspace_name,
                        workspace_root,
                        (Some(stale_wc_commit), &desired_wc_commit),
                        git_import_export_lock,
                    )
                    .await?;
                    if tx.repo_mut().has_changes().await? {
                        let repo = self
                            .options
                            .maybe_commit_transaction(tx, "reset git head")
                            .await?;
                        self.user_repo =
                            ReadonlyUserRepo::new(repo, self.env.new_id_prefix_context());
                    }
                }

                let stats = update_stale_working_copy(
                    locked_ws,
                    self.user_repo.repo().op_id().clone(),
                    stale_wc_commit,
                    &desired_wc_commit,
                )
                .await?;
                event_handler
                    .event(RunnerEvent::WorkingCopyUpdated {
                        repo: self.user_repo.clone(),
                        old_commit: Some(stale_wc_commit.clone()),
                        new_commit: desired_wc_commit.clone(),
                        stats,
                    })
                    .await
                    .map_err(RunnerError::EventHandling)?;
                event_handler
                    .event(RunnerEvent::StaleWorkingCopyUpdated {
                        new_commit: desired_wc_commit.clone(),
                    })
                    .await
                    .map_err(RunnerError::EventHandling)?;
            }
        }
        Ok(())
    }

    /// Creates a commit with the contents of the working copy on top of the
    /// current working-copy commit and checks it out. This is used when the
    /// operation the working copy was last updated at has been lost.
    async fn create_and_check_out_recovery_commit(
        &mut self,
        event_handler: &mut dyn RunnerEventHandler,
        config: &SnapshotConfig,
        git_import_export_lock: &GitImportExportLock,
    ) -> Result<SnapshotStats, RunnerError> {
        self.check_working_copy_writable()?;

        let workspace_name = self.workspace.workspace_name().to_owned();
        let mut locked_ws = self.workspace.start_working_copy_mutation().await?;
        let (repo, new_commit) = workspace::create_and_check_out_recovery_commit(
            locked_ws.locked_wc(),
            self.user_repo.repo(),
            workspace_name,
            "RECOVERY COMMIT FROM `jj workspace update-stale`

This commit contains changes that were written to the working copy by an
operation that was subsequently lost (or was at least unavailable when you ran
`jj workspace update-stale`). Because the operation was lost, we don't know
what the parent commits are supposed to be. That means that the diff compared
to the current parents may contain changes from multiple commits.
",
        )
        .await?;

        locked_ws.finish(repo.op_id().clone()).await?;
        self.user_repo = ReadonlyUserRepo::new(repo, self.env.new_id_prefix_context());
        event_handler
            .event(RunnerEvent::RecoveryCommitCreated { commit: new_commit })
            .await
            .map_err(RunnerError::EventHandling)?;

        self.snapshot_impl(event_handler, config, git_import_export_lock)
            .await
    }

    /// Returns an error if any of `commits` are immutable, unless
    /// [`RunnerOptions::ignore_immutable`] is set (the root commit is always
    /// immutable).
    pub async fn check_rewritable<'a>(
        &self,
        commits: impl IntoIterator<Item = &'a CommitId>,
    ) -> Result<(), RunnerError> {
        let commit_ids = commits.into_iter().cloned().collect();
        let to_rewrite_expr = RevsetExpression::commits(commit_ids);
        self.check_rewritable_expr(&to_rewrite_expr).await
    }

    /// Returns an error if any of the commits in `to_rewrite_expr` are
    /// immutable, unless [`RunnerOptions::ignore_immutable`] is set (the root
    /// commit is always immutable).
    pub async fn check_rewritable_expr(
        &self,
        to_rewrite_expr: &Arc<ResolvedRevsetExpression>,
    ) -> Result<(), RunnerError> {
        let repo = self.user_repo.repo().as_ref();
        let immutable_expr = self
            .env
            .resolve_immutable_expression(repo, self.options.ignore_immutable)
            .await?;
        let Some(commit_id) = immutable_expr
            .intersection(to_rewrite_expr)
            .evaluate(repo)?
            .stream()
            .try_next()
            .await?
        else {
            return Ok(());
        };
        if &commit_id == repo.store().root_commit_id() {
            return Err(RunnerError::RootCommitImmutable { commit_id });
        }
        let num_immutable = immutable_expr
            .intersection(&to_rewrite_expr.descendants())
            .evaluate(repo)?
            .count_estimate()
            .await?;
        Err(RunnerError::ImmutableCommit {
            commit_id,
            num_immutable,
        })
    }

    /// Rebases descendants of rewritten commits, except those that are
    /// immutable.
    async fn rebase_mutable_descendants(&self, tx: &mut Transaction) -> Result<usize, RunnerError> {
        rebase_mutable_descendants(&self.env, &self.options, tx).await
    }

    /// Returns an error if the working copy can't be updated, e.g. because
    /// [`RunnerOptions::ignore_working_copy`] is set.
    pub fn check_working_copy_writable(&self) -> Result<(), RunnerError> {
        if self.may_update_working_copy {
            Ok(())
        } else {
            let reason = if self.options.ignore_working_copy {
                WorkingCopyNotWritableReason::IgnoringWorkingCopy
            } else if !self.options.integrate_operation {
                WorkingCopyNotWritableReason::NotIntegratingOperations
            } else {
                WorkingCopyNotWritableReason::NotAtHeadOperation
            };
            Err(RunnerError::WorkingCopyNotWritable(reason))
        }
    }

    /// Acquires a lock for git import/export operations if the workspace is
    /// colocated with Git. Returns a token that can be passed to functions
    /// that need to import from or export to Git. For non-colocated repos,
    /// returns a token with no lock inside.
    fn lock_git_import_export(&self) -> Result<GitImportExportLock, RunnerError> {
        self.env.lock_git_import_export(&self.workspace)
    }

    /// Snapshots the working copy if it may be snapshotted, importing Git HEAD
    /// and refs first and after if the working copy is shared with Git.
    /// Otherwise, returns empty stats.
    ///
    /// The returned [`SnapshotStats`] include files that weren't tracked, which
    /// should usually be presented to the user.
    pub async fn maybe_snapshot(
        &mut self,
        event_handler: &mut dyn RunnerEventHandler,
        config: &SnapshotConfig,
    ) -> Result<SnapshotStats, RunnerError> {
        if !self.may_snapshot_working_copy {
            return Ok(SnapshotStats::default());
        }
        let git_import_export_lock = self.lock_git_import_export()?;
        self.snapshot_impl(event_handler, config, &git_import_export_lock)
            .await
    }

    /// Snapshots the working copy, importing Git HEAD and refs first and after
    /// if the working copy is shared with Git.
    ///
    /// The returned [`SnapshotStats`] include files that weren't tracked, which
    /// should usually be presented to the user.
    #[instrument(skip_all)]
    async fn snapshot_impl(
        &mut self,
        event_handler: &mut dyn RunnerEventHandler,
        config: &SnapshotConfig,
        git_import_export_lock: &GitImportExportLock,
    ) -> Result<SnapshotStats, RunnerError> {
        assert!(self.may_snapshot_working_copy);
        #[cfg(feature = "git")]
        if self.env.working_copy_shared_with_git() {
            self.import_git_head(event_handler, git_import_export_lock)
                .await?;
        }
        // Because the Git refs (except HEAD) aren't imported yet, the ref
        // pointing to the new working-copy commit might not be exported.
        // In that situation, the ref would be conflicted anyway, so export
        // failure is okay.
        let stats = self
            .snapshot_working_copy(event_handler, config, git_import_export_lock)
            .await?;

        // import_git_refs() can rebase the working-copy commit.
        #[cfg(feature = "git")]
        if let Some(import_options) = &config.git_import_options {
            self.import_export_git_refs(event_handler, import_options, git_import_export_lock)
                .await?;
        }
        Ok(stats)
    }

    /// Imports new HEAD from the colocated Git repo.
    ///
    /// If the Git HEAD has changed, this function checks out the new Git HEAD.
    /// The old working-copy commit will be abandoned if it's discardable. The
    /// working-copy state will be reset to point to the new Git HEAD. The
    /// working-copy contents won't be updated.
    #[cfg(feature = "git")]
    #[instrument(skip_all)]
    async fn import_git_head(
        &mut self,
        event_handler: &mut dyn RunnerEventHandler,
        git_import_export_lock: &GitImportExportLock,
    ) -> Result<(), RunnerError> {
        assert!(self.may_snapshot_working_copy);
        let workspace_name = self.workspace_name().to_owned();
        let workspace_root = self.workspace_root().to_owned();
        let mut tx = self.start_transaction();
        jj_lib::git::import_head(tx.repo_mut(), &workspace_name, &workspace_root).await?;
        if !tx.repo_mut().has_changes().await? {
            return Ok(());
        }

        let old_git_head = self.repo().view().git_head(&workspace_name).clone();
        let new_git_head = tx.repo().view().git_head(&workspace_name);
        if let Some(new_git_head_id) = new_git_head.as_normal() {
            let new_git_head_commit = tx.repo().store().get_commit_async(new_git_head_id).await?;
            let wc_commit = tx
                .repo_mut()
                .check_out(workspace_name, &new_git_head_commit)
                .await?;
            let mut locked_ws = self.workspace.start_working_copy_mutation().await?;
            // The working copy was presumably updated by the git command that updated
            // HEAD, so we just need to reset our working copy
            // state to it without updating working copy files.
            locked_ws.locked_wc().reset(&wc_commit).await?;
            tx.repo_mut().rebase_descendants().await?;
            let repo = self
                .options
                .maybe_commit_transaction(tx, "import git head")
                .await?;
            self.user_repo = ReadonlyUserRepo::new(repo, self.env.new_id_prefix_context());
            if self.options.integrate_operation {
                locked_ws
                    .finish(self.user_repo.repo().op_id().clone())
                    .await?;
            }
            event_handler
                .event(RunnerEvent::GitHeadImported {
                    first_import: old_git_head.is_absent(),
                })
                .await
                .map_err(RunnerError::EventHandling)?;
            if !self.options.integrate_operation {
                event_handler
                    .event(RunnerEvent::OperationLeftUnpublished {
                        op_id: self.repo().op_id().clone(),
                        is_snapshot: false,
                    })
                    .await
                    .map_err(RunnerError::EventHandling)?;
            }
        } else {
            // Unlikely, but the HEAD ref got deleted by git?
            let num_rebased = tx.repo_mut().rebase_descendants().await?;
            if num_rebased > 0 {
                event_handler
                    .event(RunnerEvent::DescendantsRebased {
                        num_rebased,
                        reason: RebaseReason::RewrittenCommits,
                    })
                    .await
                    .map_err(RunnerError::EventHandling)?;
            }
            self.finish_transaction_locked(
                event_handler,
                tx,
                "import git head",
                git_import_export_lock,
            )
            .await?;
        }
        Ok(())
    }

    /// Imports bookmarks and tags from the underlying Git repo, abandons old
    /// branches, and exports previously modified refs if any.
    ///
    /// If the working-copy branch is rebased, and if update is allowed, the
    /// new working-copy commit will be checked out.
    ///
    /// This function does not import the Git HEAD, but the HEAD may be reset to
    /// the working copy parent if the repository is colocated.
    #[cfg(feature = "git")]
    #[instrument(skip_all)]
    async fn import_export_git_refs(
        &mut self,
        event_handler: &mut dyn RunnerEventHandler,
        import_options: &jj_lib::git::GitImportOptions,
        git_import_export_lock: &GitImportExportLock,
    ) -> Result<(), RunnerError> {
        assert!(self.env.working_copy_shared_with_git());
        let mut tx = self.start_transaction();
        let stats = jj_lib::git::import_refs(tx.repo_mut(), import_options).await?;
        event_handler
            .event(RunnerEvent::GitRefsImported(stats))
            .await
            .map_err(RunnerError::EventHandling)?;

        if !tx.repo_mut().has_changes().await? {
            if self.may_update_working_copy {
                let maybe_wc_commit = tx
                    .repo()
                    .view()
                    .get_wc_commit_id(self.workspace_name())
                    .map(|commit_id| tx.repo().store().get_commit(commit_id))
                    .transpose()?;
                if let Some(wc_commit) = &maybe_wc_commit {
                    try_reset_git_head(
                        event_handler,
                        tx.repo_mut(),
                        self.workspace_name(),
                        self.workspace_root(),
                        (Some(wc_commit), wc_commit),
                        git_import_export_lock,
                    )
                    .await?;
                }
                let stats = jj_lib::git::export_refs(tx.repo_mut())?;
                event_handler
                    .event(RunnerEvent::GitRefsExported(stats))
                    .await
                    .map_err(RunnerError::EventHandling)?;
                if tx.repo_mut().has_changes().await? {
                    let new_repo = tx.commit("export git refs").await?;
                    self.user_repo =
                        ReadonlyUserRepo::new(new_repo, self.env.new_id_prefix_context());
                }
            }
            return Ok(());
        }

        let num_rebased = self.rebase_mutable_descendants(&mut tx).await?;
        if num_rebased > 0 {
            event_handler
                .event(RunnerEvent::DescendantsRebased {
                    num_rebased,
                    reason: RebaseReason::RewrittenInGit,
                })
                .await
                .map_err(RunnerError::EventHandling)?;
        }
        // This also exports previously modified refs if any.
        self.finish_transaction_locked(
            event_handler,
            tx,
            "import git refs",
            git_import_export_lock,
        )
        .await?;
        event_handler
            .event(RunnerEvent::GitRefsImportFinished)
            .await
            .map_err(RunnerError::EventHandling)?;
        Ok(())
    }

    async fn prepare_working_copy_mutation(&self) -> Result<Commit, RunnerError> {
        self.check_working_copy_writable()?;
        self.get_wc_commit()
            .await?
            .ok_or(RunnerError::NothingCheckedOut)
    }

    /// Locks the working copy for modification. Returns the locked workspace
    /// and the working-copy commit.
    pub async fn start_working_copy_mutation(
        &mut self,
    ) -> Result<(LockedWorkspace<'_>, Commit), RunnerError> {
        let wc_commit = self.prepare_working_copy_mutation().await?;
        let mut locked_ws = self.workspace.start_working_copy_mutation().await?;
        if wc_commit.tree().tree_ids_and_labels()
            != locked_ws.locked_wc().old_tree().tree_ids_and_labels()
        {
            return Err(RunnerError::ConcurrentWorkingCopyOperation);
        }
        Ok((locked_ws, wc_commit))
    }

    /// The ID of the workspace's working-copy commit in the current repo.
    pub fn get_wc_commit_id(&self) -> Option<&CommitId> {
        self.repo().view().get_wc_commit_id(self.workspace_name())
    }

    /// The workspace's working-copy commit in the current repo.
    pub async fn get_wc_commit(&self) -> BackendResult<Option<Commit>> {
        if let Some(id) = self.get_wc_commit_id() {
            let commit = self.repo().store().get_commit_async(id).await?;
            Ok(Some(commit))
        } else {
            Ok(None)
        }
    }

    /// Snapshots the working copy without importing from Git. Most callers
    /// should use [`Self::snapshot_impl()`] instead.
    #[instrument(skip_all)]
    async fn snapshot_working_copy(
        &mut self,
        event_handler: &mut dyn RunnerEventHandler,
        config: &SnapshotConfig,
        #[cfg_attr(not(feature = "git"), expect(unused_variables))]
        git_import_export_lock: &GitImportExportLock,
    ) -> Result<SnapshotStats, RunnerError> {
        assert!(self.may_snapshot_working_copy);
        let workspace_name = self.workspace_name().to_owned();
        let repo = self.repo().clone();
        let options = config.snapshot_options();

        // Compare working-copy tree and operation with repo's, and reload as needed.
        let mut locked_ws = self.workspace.start_working_copy_mutation().await?;

        let Some((repo, wc_commit)) =
            handle_stale_working_copy(locked_ws.locked_wc(), repo, &workspace_name).await?
        else {
            // If the workspace has been deleted, it's unclear what to do, so we just skip
            // committing the working copy.
            return Ok(SnapshotStats::default());
        };

        self.user_repo = ReadonlyUserRepo::new(repo, self.env.new_id_prefix_context());
        let (new_tree, stats) = {
            let mut options = options;
            let progress = event_handler.snapshot_progress();
            options.progress = progress.as_deref();
            locked_ws.locked_wc().snapshot(&options).await?
        };
        if new_tree.tree_ids_and_labels() != wc_commit.tree().tree_ids_and_labels() {
            let mut tx = self
                .options
                .start_transaction(self.user_repo.repo(), &workspace_name);
            tx.set_is_snapshot(true);
            let immutable_expr = self
                .env
                .resolve_immutable_expression(tx.repo(), self.options.ignore_immutable)
                .await?;
            let wc_immutable = !immutable_expr
                .intersection(&RevsetExpression::commit(wc_commit.id().clone()))
                .evaluate(tx.repo())?
                .is_empty()
                .await?;
            let mut_repo = tx.repo_mut();
            let new_wc_commit;
            if wc_immutable {
                new_wc_commit = mut_repo
                    .new_commit(vec![wc_commit.id().clone()], new_tree.clone())
                    .write()
                    .await?;
                event_handler
                    .event(RunnerEvent::SnapshotOnImmutableWorkingCopy {
                        new_wc_commit: new_wc_commit.clone(),
                    })
                    .await
                    .map_err(RunnerError::EventHandling)?;
            } else {
                new_wc_commit = mut_repo
                    .rewrite_commit(&wc_commit)
                    .await
                    .set_tree(new_tree.clone())
                    .write()
                    .await?;
            }
            mut_repo.set_wc_commit(workspace_name.clone(), new_wc_commit.id().clone())?;

            // Rebase descendants
            let num_rebased = mut_repo.rebase_descendants().await?;
            if num_rebased > 0 {
                event_handler
                    .event(RunnerEvent::DescendantsRebased {
                        num_rebased,
                        reason: RebaseReason::WorkingCopySnapshot,
                    })
                    .await
                    .map_err(RunnerError::EventHandling)?;
            }

            #[cfg(feature = "git")]
            if self.env.working_copy_shared_with_git() && self.options.integrate_operation {
                try_reset_git_head(
                    event_handler,
                    mut_repo,
                    &workspace_name,
                    self.env.workspace_root(),
                    (Some(&wc_commit), &new_wc_commit),
                    git_import_export_lock,
                )
                .await?;
                let stats = jj_lib::git::export_refs(mut_repo)?;
                event_handler
                    .event(RunnerEvent::GitRefsExported(stats))
                    .await
                    .map_err(RunnerError::EventHandling)?;
            }

            let repo = self
                .options
                .maybe_commit_transaction(tx, "snapshot working copy")
                .await?;
            self.user_repo = ReadonlyUserRepo::new(repo, self.env.new_id_prefix_context());
            if !self.options.integrate_operation {
                event_handler
                    .event(RunnerEvent::OperationLeftUnpublished {
                        op_id: self.user_repo.repo().op_id().clone(),
                        is_snapshot: true,
                    })
                    .await
                    .map_err(RunnerError::EventHandling)?;
            }
        }

        #[cfg(feature = "git")]
        if self.env.working_copy_shared_with_git()
            && !new_tree.has_conflict()
            // Conflicts written by the Git backend always have a
            // `.jjconflict-side-0` directory.
            && new_tree
                .has_dir(RepoPath::from_internal_string(".jjconflict-side-0").unwrap())
                .await?
        {
            event_handler
                .event(RunnerEvent::JjConflictFilesInWorkingCopy)
                .await
                .map_err(RunnerError::EventHandling)?;
        }

        if self.options.integrate_operation {
            locked_ws
                .finish(self.user_repo.repo().op_id().clone())
                .await?;
        }
        Ok(stats)
    }

    /// Like `finish_transaction()`, but for callers that already hold the Git
    /// import/export lock. Descendants of rewritten commits are not rebased,
    /// so the caller is responsible for doing that.
    async fn finish_transaction_locked(
        &mut self,
        event_handler: &mut dyn RunnerEventHandler,
        mut tx: Transaction,
        description: impl Into<String>,
        #[cfg_attr(not(feature = "git"), expect(unused_variables))]
        git_import_export_lock: &GitImportExportLock,
    ) -> Result<(), RunnerError> {
        let old_repo = tx.base_repo().clone();

        let maybe_old_wc_commit = old_repo
            .view()
            .get_wc_commit_id(self.workspace_name())
            .map(|commit_id| tx.base_repo().store().get_commit(commit_id))
            .transpose()?;
        let maybe_new_wc_commit = tx
            .repo()
            .view()
            .get_wc_commit_id(self.workspace_name())
            .map(|commit_id| tx.repo().store().get_commit(commit_id))
            .transpose()?;
        // Create a new mutable working-copy commit to reduce unintended states.
        // This isn't strictly required for correctness, so symbol resolution
        // failures can be ignored. snapshot_working_copy() ensures that the
        // working-copy commit is mutable.
        let maybe_new_wc_commit = if let Some(wc_commit) = &maybe_new_wc_commit
            && let Ok(immutable_expr) = self
                .env
                .resolve_immutable_expression(tx.repo(), self.options.ignore_immutable)
                .await
            && !immutable_expr
                .intersection(&RevsetExpression::commit(wc_commit.id().clone()))
                .evaluate(tx.repo())?
                .is_empty()
                .await?
        {
            let new_wc_commit = tx
                .repo_mut()
                .new_commit(vec![wc_commit.id().clone()], wc_commit.tree())
                .write()
                .await?;
            tx.repo_mut()
                .set_wc_commit(self.workspace_name().to_owned(), new_wc_commit.id().clone())?;
            event_handler
                .event(RunnerEvent::WorkingCopyBecameImmutable {
                    new_wc_commit: new_wc_commit.clone(),
                })
                .await
                .map_err(RunnerError::EventHandling)?;
            Some(new_wc_commit)
        } else {
            maybe_new_wc_commit
        };

        #[cfg(feature = "git")]
        if self.env.working_copy_shared_with_git() && self.may_update_working_copy {
            if let Some(wc_commit) = &maybe_new_wc_commit {
                try_reset_git_head(
                    event_handler,
                    tx.repo_mut(),
                    self.workspace_name(),
                    self.workspace_root(),
                    (maybe_old_wc_commit.as_ref(), wc_commit),
                    git_import_export_lock,
                )
                .await?;
            }
            let stats = jj_lib::git::export_refs(tx.repo_mut())?;
            event_handler
                .event(RunnerEvent::GitRefsExported(stats))
                .await
                .map_err(RunnerError::EventHandling)?;
        }

        let repo = self
            .options
            .maybe_commit_transaction(tx, description)
            .await?;
        self.user_repo = ReadonlyUserRepo::new(repo, self.env.new_id_prefix_context());

        // Update working copy before reporting repo changes, so that
        // potential errors while reporting changes (broken pipe, etc)
        // don't leave the working copy in a stale state.
        if self.may_update_working_copy {
            if let Some(new_commit) = &maybe_new_wc_commit {
                let stats = update_working_copy(
                    self.user_repo.repo(),
                    &mut self.workspace,
                    maybe_old_wc_commit.as_ref(),
                    new_commit,
                )
                .await?;
                event_handler
                    .event(RunnerEvent::WorkingCopyUpdated {
                        repo: self.user_repo.clone(),
                        old_commit: maybe_old_wc_commit.clone(),
                        new_commit: new_commit.clone(),
                        stats,
                    })
                    .await
                    .map_err(RunnerError::EventHandling)?;
            } else {
                // It seems the workspace was deleted, so we shouldn't try to
                // update it.
            }
        }

        event_handler
            .event(RunnerEvent::TransactionFinished {
                old_repo,
                new_repo: self.user_repo.clone(),
            })
            .await
            .map_err(RunnerError::EventHandling)?;

        if !self.options.integrate_operation {
            event_handler
                .event(RunnerEvent::OperationLeftUnpublished {
                    op_id: self.repo().op_id().clone(),
                    is_snapshot: false,
                })
                .await
                .map_err(RunnerError::EventHandling)?;
        }

        let settings = self.settings();
        let missing_name = settings.user_name().is_empty();
        let missing_email = settings.user_email().is_empty();
        if missing_name || missing_email {
            event_handler
                .event(RunnerEvent::UserIdentityNotConfigured {
                    missing_name,
                    missing_email,
                })
                .await
                .map_err(RunnerError::EventHandling)?;
        }
        Ok(())
    }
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

/// Non-fatal problems found while loading a [`SnapshotConfig`].
#[derive(Debug)]
pub struct SnapshotConfigDiagnostics {
    /// Diagnostics from parsing `snapshot.auto-track`.
    pub auto_track: FilesetDiagnostics,
    /// Diagnostics from parsing `remotes.<name>.auto-track-bookmarks`.
    pub remote_settings: Vec<RemoteSettingDiagnostics>,
}

impl SnapshotConfigDiagnostics {
    /// Creates empty diagnostics.
    pub fn new() -> Self {
        Self {
            auto_track: FilesetDiagnostics::new(),
            remote_settings: vec![],
        }
    }
}

impl Default for SnapshotConfigDiagnostics {
    fn default() -> Self {
        Self::new()
    }
}

/// Error from loading a [`SnapshotConfig`].
#[derive(Debug, Error)]
pub enum SnapshotConfigError {
    /// A config value couldn't be read.
    #[error(transparent)]
    Config(#[from] ConfigGetError),
    /// The configured `snapshot.auto-track` couldn't be parsed.
    #[error("Invalid `snapshot.auto-track`")]
    InvalidAutoTrack(#[source] FilesetParseError),
    /// An ignore file couldn't be loaded.
    #[error(transparent)]
    GitIgnore(#[from] GitIgnoreError),
    /// A `remotes.<name>` setting couldn't be parsed.
    #[error(transparent)]
    RemoteSetting(#[from] RemoteSettingParseError),
}

impl SnapshotConfig {
    /// Loads the configuration from the settings of the workspace in `env`.
    ///
    /// `store` is used for finding the Git repo's ignore files (when the `git`
    /// feature is enabled).
    pub fn load(
        diagnostics: &mut SnapshotConfigDiagnostics,
        env: &WorkspaceEnvironment,
        store: &Store,
    ) -> Result<Self, SnapshotConfigError> {
        let auto_tracking_matcher = env
            .auto_tracking_matcher(&mut diagnostics.auto_track)
            .map_err(|err| match err {
                AutoTrackError::Config(err) => SnapshotConfigError::Config(err),
                AutoTrackError::Parse(err) => SnapshotConfigError::InvalidAutoTrack(err),
            })?;
        let base_ignores = env.base_ignores(store)?;
        let max_new_file_size = env.max_new_file_size()?;
        #[cfg(feature = "git")]
        let git_import_options = if env.working_copy_shared_with_git() {
            let settings = env.settings();
            let git_settings = jj_lib::git::GitSettings::from_settings(settings)?;
            let remote_settings = settings.remote_settings()?;
            Some(crate::git_util::load_git_import_options(
                &mut diagnostics.remote_settings,
                &git_settings,
                &remote_settings,
            )?)
        } else {
            None
        };
        Ok(Self {
            auto_tracking_matcher,
            base_ignores,
            max_new_file_size,
            #[cfg(feature = "git")]
            git_import_options,
        })
    }

    /// Creates `SnapshotOptions` from the configuration.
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

/// Exports the working-copy commit to Git HEAD. Failure to update the HEAD ref
/// is reported as a [`RunnerEvent::GitHeadResetFailed`] event.
#[cfg(feature = "git")]
async fn try_reset_git_head(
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

/// Checks that the `trunk()` revset alias can be resolved in `repo`. If it
/// can't, it's temporarily set to `root()` in `env` so revsets that use it can
/// still be evaluated.
async fn apply_trunk_alias_fallback(
    event_handler: &mut dyn RunnerEventHandler,
    repo: &ReadonlyRepo,
    env: &mut Arc<WorkspaceEnvironment>,
) -> Result<(), RunnerError> {
    if let Err(error) =
        crate::revset_util::try_resolve_trunk_alias(repo, &env.revset_parse_context()).await
    {
        // The fallback can be builtin_trunk() if we're willing to support
        // inferred trunk forever. (#7990)
        let fallback = "root()";
        let env_mut = Arc::make_mut(env);
        env_mut
            .revset_aliases_map
            .insert("trunk()", fallback, None)
            .expect("valid syntax");
        // Any warnings were already reported when the expressions were first
        // loaded, and the fallback can't add new ones.
        env_mut.reload_revset_expressions(&mut WorkspaceEnvironmentDiagnostics::new())?;
        event_handler
            .event(RunnerEvent::TrunkAliasFallback {
                error,
                fallback: fallback.to_owned(),
                env: env.clone(),
            })
            .await
            .map_err(RunnerError::EventHandling)?;
    }
    Ok(())
}

/// Rebases descendants of rewritten commits, except those that are immutable.
/// Returns the number of rebased commits.
async fn rebase_mutable_descendants(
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
async fn handle_stale_working_copy(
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
async fn update_stale_working_copy(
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
async fn update_working_copy(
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

#[cfg(test)]
mod tests {
    use itertools::Itertools as _;
    use jj_lib::config::ConfigLayer;
    use jj_lib::config::ConfigSource;
    use jj_lib::fileset::FilesetAliasesMap;
    use jj_lib::revset::RevsetAliasesMap;
    use jj_lib::revset::RevsetExtensions;
    use pollster::FutureExt as _;

    use super::*;

    /// Records which events were reported.
    #[derive(Default)]
    struct RecordingEventHandler(Vec<String>);

    #[async_trait(?Send)]
    impl RunnerEventHandler for RecordingEventHandler {
        async fn event(
            &mut self,
            event: RunnerEvent,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            let name = format!("{event:?}");
            let name = name.split([' ', '(', '{']).next().unwrap().to_owned();
            self.0.push(name);
            Ok(())
        }

        fn snapshot_progress(&self) -> Option<Box<SnapshotProgress<'_>>> {
            None
        }
    }

    fn test_runner_options() -> RunnerOptions {
        RunnerOptions {
            ignore_working_copy: false,
            integrate_operation: true,
            ignore_immutable: false,
            transaction_attributes: vec![],
        }
    }

    /// Creates a workspace with the minimal config the runner needs, and its
    /// environment. `revset_aliases` are added to the default aliases.
    fn test_workspace_and_env(
        revset_aliases: &[(&str, &str)],
    ) -> (testutils::TestWorkspace, Arc<WorkspaceEnvironment>) {
        let mut config = testutils::base_user_config();
        config.add_layer(ConfigLayer::parse(ConfigSource::Default, "revsets.log = '@'").unwrap());
        let settings = testutils::user_settings_from_config(config);
        let test_workspace = testutils::TestWorkspace::init_with_settings(&settings);
        let mut revset_aliases_map = RevsetAliasesMap::new();
        for (decl, definition) in [("immutable_heads()", "none()"), ("trunk()", "root()")]
            .iter()
            .chain(revset_aliases)
        {
            revset_aliases_map.insert(*decl, *definition, None).unwrap();
        }
        let mut diagnostics = WorkspaceEnvironmentDiagnostics::new();
        let env = WorkspaceEnvironment::new(
            &mut diagnostics,
            &test_workspace.workspace,
            test_workspace.workspace.workspace_root(),
            Arc::new(RevsetExtensions::default()),
            FilesetAliasesMap::new(),
            revset_aliases_map,
        )
        .unwrap();
        (test_workspace, Arc::new(env))
    }

    /// Creates a workspace with two concurrent operations, and returns the
    /// workspace, its environment, and the IDs of the operation heads.
    fn workspace_with_concurrent_operations() -> (
        testutils::TestWorkspace,
        Arc<WorkspaceEnvironment>,
        Vec<OperationId>,
    ) {
        let (test_workspace, env) = test_workspace_and_env(&[]);
        let repo = &test_workspace.repo;
        let op_ids = ["operation 1", "operation 2"]
            .map(|description| {
                let tx = repo.start_transaction();
                tx.commit(description).block_on().unwrap().op_id().clone()
            })
            .into_iter()
            .sorted()
            .collect_vec();
        (test_workspace, env, op_ids)
    }

    #[test]
    fn test_load_at_head_concurrent_operations_merged() {
        let (test_workspace, env, op_ids) = workspace_with_concurrent_operations();
        let testutils::TestWorkspace {
            env: _test_env,
            workspace,
            ..
        } = test_workspace;
        let mut event_handler = RecordingEventHandler::default();
        let runner = WorkspaceOperationRunner::load_at_head(
            &mut event_handler,
            workspace,
            env,
            test_runner_options(),
        )
        .block_on()
        .unwrap();
        let parent_op_ids = runner
            .repo()
            .operation()
            .parent_ids()
            .iter()
            .sorted()
            .cloned()
            .collect_vec();
        assert_eq!(parent_op_ids, op_ids);
        assert_eq!(event_handler.0, ["MergingConcurrentOperations"]);
    }

    #[test]
    fn test_load_at_unresolvable_trunk() {
        let (test_workspace, env) = test_workspace_and_env(&[("trunk()", "nonexistent")]);
        let testutils::TestWorkspace {
            env: _test_env,
            workspace,
            repo,
        } = test_workspace;
        let mut event_handler = RecordingEventHandler::default();
        let runner = WorkspaceOperationRunner::load_at(
            &mut event_handler,
            workspace,
            repo,
            env,
            test_runner_options(),
            true,
        )
        .block_on()
        .unwrap();
        assert_eq!(event_handler.0, ["TrunkAliasFallback"]);
        let (_, _, trunk_definition, _) = runner
            .env()
            .revset_aliases_map()
            .get_function("trunk", 0)
            .unwrap();
        assert_eq!(trunk_definition, "root()");
    }

    #[test]
    fn test_load_at_undefined_trunk() {
        let mut config = testutils::base_user_config();
        config.add_layer(ConfigLayer::parse(ConfigSource::Default, "revsets.log = '@'").unwrap());
        let settings = testutils::user_settings_from_config(config);
        let testutils::TestWorkspace {
            env: _test_env,
            workspace,
            repo,
        } = testutils::TestWorkspace::init_with_settings(&settings);
        let mut revset_aliases_map = RevsetAliasesMap::new();
        revset_aliases_map
            .insert("immutable_heads()", "none()", None)
            .unwrap();
        let env = WorkspaceEnvironment::new(
            &mut WorkspaceEnvironmentDiagnostics::new(),
            &workspace,
            workspace.workspace_root(),
            Arc::new(RevsetExtensions::default()),
            FilesetAliasesMap::new(),
            revset_aliases_map,
        )
        .unwrap();
        let mut event_handler = RecordingEventHandler::default();
        let runner = WorkspaceOperationRunner::load_at(
            &mut event_handler,
            workspace,
            repo,
            Arc::new(env),
            test_runner_options(),
            true,
        )
        .block_on()
        .unwrap();
        assert!(event_handler.0.is_empty(), "events: {:?}", event_handler.0);
        assert!(
            runner
                .env()
                .revset_aliases_map()
                .get_function("trunk", 0)
                .is_none()
        );
    }

    #[test]
    fn test_recover_stale_working_copy_not_writable() {
        for (ignore_working_copy, integrate_operation, expected_reason) in [
            (
                true,
                true,
                WorkingCopyNotWritableReason::IgnoringWorkingCopy,
            ),
            (
                false,
                false,
                WorkingCopyNotWritableReason::NotIntegratingOperations,
            ),
            (
                true,
                false,
                WorkingCopyNotWritableReason::IgnoringWorkingCopy,
            ),
        ] {
            let (test_workspace, env) = test_workspace_and_env(&[]);
            let testutils::TestWorkspace {
                env: _test_env,
                workspace,
                repo,
            } = test_workspace;
            let wc_op_id = workspace.working_copy().operation_id().clone();
            // Create a surviving base op so merging the concurrent ops would
            // succeed if the check didn't run before loading at head.
            let base_repo = repo.start_transaction().commit("base").block_on().unwrap();
            let op_ids = ["operation 1", "operation 2"]
                .map(|description| {
                    let tx = base_repo.start_transaction();
                    tx.commit(description).block_on().unwrap().op_id().clone()
                })
                .into_iter()
                .sorted()
                .collect_vec();
            std::fs::remove_file(
                workspace
                    .repo_path()
                    .join("op_store")
                    .join("operations")
                    .join(wc_op_id.hex()),
            )
            .unwrap();

            let op_heads_store = workspace.repo_loader().op_heads_store().clone();
            let lock = env.lock_git_import_export(&workspace).unwrap();
            let config = SnapshotConfig {
                auto_tracking_matcher: Box::new(NothingMatcher),
                base_ignores: GitIgnoreFile::empty(),
                max_new_file_size: u64::MAX,
                #[cfg(feature = "git")]
                git_import_options: None,
            };
            let options = RunnerOptions {
                ignore_working_copy,
                integrate_operation,
                ..test_runner_options()
            };
            let mut event_handler = RecordingEventHandler::default();
            let Err(err) = WorkspaceOperationRunner::recover_stale_working_copy(
                &mut event_handler,
                workspace,
                env,
                options,
                &config,
                &lock,
            )
            .block_on() else {
                panic!("expected recovery to fail");
            };
            assert!(
                matches!(
                    err,
                    RunnerError::WorkingCopyNotWritable(reason) if reason == expected_reason
                ),
                "unexpected error: {err:?}"
            );
            assert!(event_handler.0.is_empty(), "events: {:?}", event_handler.0);
            let actual_op_ids = op_heads_store
                .get_op_heads()
                .block_on()
                .unwrap()
                .into_iter()
                .sorted()
                .collect_vec();
            assert_eq!(actual_op_ids, op_ids);
        }
    }
}
