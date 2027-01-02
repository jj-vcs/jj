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

//! This file contains the internal implementation of `run`.

use std::cmp::min;
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io;
use std::io::Write as _;
use std::num::NonZeroUsize;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::process::Output;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use futures::TryStreamExt as _;
use itertools::Itertools as _;
use jj_lib::backend::BackendError;
use jj_lib::backend::CommitId;
use jj_lib::commit::Commit;
use jj_lib::commit::CommitIteratorExt as _;
use jj_lib::conflicts::ConflictMarkerStyle;
use jj_lib::fsmonitor::FsmonitorSettings;
use jj_lib::gitignore::GitIgnoreFile;
use jj_lib::local_working_copy::EolConversionMode;
use jj_lib::local_working_copy::ExecChangeSetting;
use jj_lib::local_working_copy::TreeState;
use jj_lib::local_working_copy::TreeStateError;
use jj_lib::local_working_copy::TreeStateSettings;
use jj_lib::lock::FileLock;
use jj_lib::lock::FileLockError;
use jj_lib::matchers::EverythingMatcher;
use jj_lib::matchers::Matcher;
use jj_lib::matchers::NothingMatcher;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::store::Store;
use jj_lib::working_copy::CheckoutError;
use jj_lib::working_copy::SnapshotError;
use jj_lib::working_copy::SnapshotOptions;
use tokio::runtime::Builder;
use tokio::sync::mpsc;
use tokio::sync::mpsc::Sender;
use tokio::task::JoinError;
use tokio::task::JoinSet;
use tokio::time::sleep;

use crate::cli_util::CommandHelper;
use crate::cli_util::RevisionArg;
use crate::cli_util::WorkspaceCommandHelper;
use crate::cli_util::WorkspaceCommandTransaction;
use crate::command_error::CommandError;
use crate::command_error::CommandErrorKind;
use crate::command_error::print_command_warning;
use crate::commands::workspace::SparseInheritance;
use crate::ui::Ui;

#[derive(Debug, thiserror::Error)]
enum RunError {
    #[error("failed to checkout the commit {commit_id}")]
    FailedCheckout {
        commit_id: CommitId,
        #[source]
        source: CheckoutError,
    },
    #[error("failed to snapshot the working copy for commit {commit_id}")]
    FailedSnapshot {
        commit_id: CommitId,
        #[source]
        source: SnapshotError,
    },
    #[error("the command '{}' failed with {}", .0, .1)]
    CommandFailure(String, ExitStatus),
    #[error("the command '{}' failed {} time(s).", .0, .1)]
    MultipleCommandsFailure(String, u64),
    #[error(transparent)]
    IoError(#[from] io::Error),
    #[error("failed to create path {}: {}", .0.to_string_lossy(), .1)]
    PathCreationFailure(PathBuf, io::Error),
    #[error("failed to delete path {}: {}", .0.to_string_lossy(), .1)]
    PathDeletionFailure(PathBuf, io::Error),
    #[error("failed to load a commit's tree")]
    TreeState(#[from] TreeStateError),
    #[error(transparent)]
    Backend(#[from] BackendError),
    #[error(transparent)]
    JobFailure(#[from] JoinError),
    #[error(transparent)]
    FileLock(#[from] FileLockError),
    #[error("invalid value for `run.jobs`: {0} (must be a positive integer)")]
    InvalidJobCount(i64),
}

impl From<RunError> for CommandError {
    fn from(value: RunError) -> Self {
        Self::new(CommandErrorKind::User, Box::new(value))
    }
}

/// A workspace that's ready for a single job to run against.
///
/// Dropping the workspace releases its interprocess lock, freeing the slot for
/// the next worker.
struct RunWorkspace {
    working_copy_dir: PathBuf,
    tree_state: TreeState,
    /// Holds the slot's interprocess lock for the duration of the job.
    ///
    /// Shared via `Arc` so blocking filesystem tasks spawned for this slot
    /// keep the lock held even if the owning async task is canceled.
    lock: Arc<FileLock>,
}

impl RunWorkspace {
    /// Persist the post-snapshot tree state to disk so the next slot
    /// acquisition can diff against it and only touch changed files.
    async fn persist(self) -> Result<(), RunError> {
        tokio::task::spawn_blocking(move || {
            // Move the entire workspace so `lock` stays held until `save()`
            // completes, even if the caller is canceled.
            let mut workspace = self;
            workspace.tree_state.save()?;
            Ok(())
        })
        .await?
    }
}

/// A command, its arguments, and the workspace-relative directory it should
/// run in.
struct CommandSpec {
    program: String,
    args: Vec<String>,
    /// Working directory for the subprocess, relative to the workspace root.
    /// Empty means run from the workspace root.
    subdir: Option<PathBuf>,
}

impl fmt::Display for CommandSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.program)?;
        for arg in &self.args {
            f.write_str(" ")?;
            f.write_str(arg)?;
        }
        Ok(())
    }
}

/// Manages a fixed-size pool of workspaces under `.jj/run/default/`.
///
/// Each workspace lives at `.jj/run/default/N/` with subdirs `working_copy/`
/// and `state/`. Its lockfile is the sibling `.jj/run/default/N.lock`.
/// Workspaces persist between `jj run` invocations so build artifacts can be
/// reused. Acquisition picks the first free workspace, so multiple concurrent
/// `jj run` processes cooperatively share the pool.
struct WorkspacePool {
    base_path: PathBuf,
    size: NonZeroUsize,
    /// Determines which untracked files left in a slot get pulled into the
    /// rewritten commit. Loaded once from `snapshot.auto-track`; essentially
    /// the user's `.gitignore` story for what counts as a build artifact.
    auto_tracking_matcher: Box<dyn Matcher>,
    /// Size limit for new files, from `snapshot.max-new-file-size`.
    max_new_file_size: u64,
    /// When true, wipe each slot's working copy on acquisition so every commit
    /// starts from a freshly checked-out tree (no artifact reuse).
    clean: bool,
    /// Sparse patterns that influence what parts of the tree are materialized
    /// when running the command. If None, whole tree is materialized.
    sparsity: Option<Vec<RepoPathBuf>>,
    /// Settings used when checking out and snapshotting each slot's working
    /// copy, such as the conflict marker style.
    tree_state_settings: TreeStateSettings,
}

impl WorkspacePool {
    fn new(
        repo_path: &Path,
        size: NonZeroUsize,
        auto_tracking_matcher: Box<dyn Matcher>,
        max_new_file_size: u64,
        clean: bool,
        sparsity: Option<Vec<RepoPathBuf>>,
        conflict_marker_style: ConflictMarkerStyle,
    ) -> Result<Self, RunError> {
        // The parent() call is needed to not write under `.jj/repo/`.
        let base_path = repo_path.parent().unwrap().join("run").join("default");
        fs::create_dir_all(&base_path)?;
        Ok(Self {
            base_path,
            size,
            auto_tracking_matcher,
            max_new_file_size,
            clean,
            sparsity,
            tree_state_settings: TreeStateSettings {
                conflict_marker_style,
                eol_conversion_mode: EolConversionMode::None,
                exec_change_setting: ExecChangeSetting::Auto,
                fsmonitor_settings: FsmonitorSettings::None,
            },
        })
    }

    async fn acquire(
        &self,
        commit: &Commit,
        base_ignores: Arc<GitIgnoreFile>,
    ) -> Result<RunWorkspace, RunError> {
        // Find a free slot. The first iteration may fail if another worker
        // (this process or another) holds every slot; sleep and retry.
        let mut cur_sleep = Duration::from_millis(10);
        let max_sleep = Duration::from_millis(250);
        let (slot_index, lock) = loop {
            if let Some(found) = self.try_acquire_any_slot().await? {
                break found;
            }
            sleep(cur_sleep).await;
            cur_sleep = min(cur_sleep.saturating_mul(2), max_sleep);
        };
        let lock = Arc::new(lock);

        let slot_path = slot_path(&self.base_path, slot_index);
        let working_copy_dir = slot_path.join("working_copy");
        let state_dir = slot_path.join("state");

        let (is_reused_workspace, mut tree_state) = {
            let store = commit.store().clone();
            let working_copy_dir = working_copy_dir.clone();
            let settings = self.tree_state_settings.clone();
            let clean = self.clean;
            let lock_guard = lock.clone();
            tokio::task::spawn_blocking(move || {
                let _lock = lock_guard;
                prepare_slot_tree_state(store, working_copy_dir, state_dir, &settings, clean)
            })
            .await??
        };

        if let Some(sparse_patterns) = &self.sparsity {
            tree_state
                .set_sparse_patterns(sparse_patterns.clone())
                .await
                .map_err(|source| RunError::FailedCheckout {
                    commit_id: commit.id().clone(),
                    source,
                })?;
        } else {
            // Users can specify `--sparse-args full` to materialize whole tree,
            // without having to clear the run "workspace" first with `--clean`.
            tree_state
                .set_sparse_patterns(vec![RepoPathBuf::root()])
                .await
                .map_err(|source| RunError::FailedCheckout {
                    commit_id: commit.id().clone(),
                    source,
                })?;
        }

        tree_state
            .check_out(&commit.tree())
            .await
            .map_err(|source| RunError::FailedCheckout {
                commit_id: commit.id().clone(),
                source,
            })?;

        // If we checked out a revision with a completely empty tree,
        // TreeState::check_out() deletes the working_copy directory because it
        // recursively deletes empty directories until it reaches an error. In
        // normal workspaces, the .jj directory prevents the root directory from
        // being deleted, but our slots don't have that. It might be better to
        // make check_out explicitly avoid deleting the root directory, but that
        // needs to be a carefully considered change.
        {
            let working_copy_dir = working_copy_dir.clone();
            let lock_guard = lock.clone();
            tokio::task::spawn_blocking(move || {
                let _lock = lock_guard;
                fs::create_dir_all(&working_copy_dir)
                    .map_err(|e| RunError::PathCreationFailure(working_copy_dir, e))
            })
            .await??;
        }

        // Remove files from a previous run that were ignored in the previous
        // revision but are not ignored in the new commit:
        // - Check out the new revsision
        // - Snapshot to discover any new files in the working copy
        // - Delete any new files
        // - Check out again to reset tree state
        if is_reused_workspace {
            let options = self.snapshot_options(base_ignores);
            tree_state
                .snapshot(&options)
                .await
                .map_err(|source| RunError::FailedSnapshot {
                    commit_id: commit.id().clone(),
                    source,
                })?;
            let post_snapshot_tree = tree_state.current_tree().clone();
            let original_tree = commit.tree();
            let mut diff = original_tree.diff(&post_snapshot_tree, &EverythingMatcher);
            let mut added_paths = Vec::new();
            while let Some(entry) = diff.next().await {
                let values = entry.values?;
                if values.before.is_absent() && values.after.is_present() {
                    added_paths.push(entry.path);
                }
            }
            drop(diff);
            if !added_paths.is_empty() {
                remove_working_copy_files(working_copy_dir.clone(), added_paths, lock.clone())
                    .await?;
                tree_state
                    .check_out(&original_tree)
                    .await
                    .map_err(|source| RunError::FailedCheckout {
                        commit_id: commit.id().clone(),
                        source,
                    })?;
            }
        }

        Ok(RunWorkspace {
            working_copy_dir,
            tree_state,
            lock,
        })
    }

    fn snapshot_options(&self, base_ignores: Arc<GitIgnoreFile>) -> SnapshotOptions<'_> {
        SnapshotOptions {
            base_ignores,
            start_tracking_matcher: self.auto_tracking_matcher.as_ref(),
            progress: None,
            max_new_file_size: self.max_new_file_size,
            force_tracking_matcher: &NothingMatcher,
        }
    }

    /// Try to acquire any slot's lock without blocking. Returns the slot
    /// index and the held lock if one was available, `Ok(None)` if every
    /// slot was contended.
    async fn try_acquire_any_slot(&self) -> Result<Option<(usize, FileLock)>, RunError> {
        let base_path = self.base_path.clone();
        let size = self.size.get();
        tokio::task::spawn_blocking(move || {
            for slot in 1..=size {
                let slot_path = slot_path(&base_path, slot);
                fs::create_dir_all(&slot_path)
                    .map_err(|e| RunError::PathCreationFailure(slot_path, e))?;
                if let Some(lock) = FileLock::try_lock(slot_lock_path(&base_path, slot))? {
                    tracing::debug!(slot, "acquired pool slot");
                    return Ok(Some((slot, lock)));
                }
            }
            Ok(None)
        })
        .await?
    }
}

fn slot_path(base_path: &Path, index: usize) -> PathBuf {
    base_path.join(index.to_string())
}

fn slot_lock_path(base_path: &Path, index: usize) -> PathBuf {
    base_path.join(format!("{index}.lock"))
}

/// Loads a reused slot's `TreeState`, or wipes and recreates the slot
/// directories for a fresh/clean checkout.
///
/// Returns `(is_reused_workspace, tree_state)`.
fn prepare_slot_tree_state(
    store: Arc<Store>,
    working_copy_dir: PathBuf,
    state_dir: PathBuf,
    settings: &TreeStateSettings,
    clean: bool,
) -> Result<(bool, TreeState), RunError> {
    let tree_state_path = state_dir.join("tree_state");
    let is_reused_workspace = !clean && tree_state_path.exists();
    let tree_state = if is_reused_workspace {
        // Load the persisted tree state so `check_out` below can diff
        // against it, only touching files that changed and removing files
        // no longer present in the new tree.
        //
        // Delete `tree_state` from disk before checkout to act as a dirty
        // marker. If we crash between here and the save at the end of the
        // job, the next acquisition will see the file absent and wipe the
        // slot rather than trusting inconsistent state.
        let ts = TreeState::load(store, working_copy_dir, state_dir, settings)?;
        fs::remove_file(&tree_state_path)?;
        ts
    } else {
        // This is the first use of the workspace, the previous job crashed,
        // or --clean was passed. Wipe any leftover working copy so we start
        // from a clean slate, then use an in-memory empty tree state.
        // `tree_state` stays absent on disk until a successful job writes
        // it via `persist()`.
        reset_slot_dirs(&tree_state_path, &working_copy_dir, &state_dir)?;
        TreeState::init_without_saving(store, working_copy_dir, state_dir, settings)
    };
    Ok((is_reused_workspace, tree_state))
}

/// Wipes a slot's `tree_state`, `working_copy`, and `state` directories and
/// recreates empty `working_copy` and `state` directories.
fn reset_slot_dirs(
    tree_state_path: &Path,
    working_copy_dir: &Path,
    state_dir: &Path,
) -> Result<(), RunError> {
    fs::remove_file(tree_state_path).or_else(|e| match e {
        e if e.kind() == io::ErrorKind::NotFound => Ok(()),
        e => Err(RunError::PathDeletionFailure(
            tree_state_path.to_path_buf(),
            e,
        )),
    })?;
    fs::remove_dir_all(working_copy_dir).or_else(|e| match e {
        e if e.kind() == io::ErrorKind::NotFound => Ok(()),
        e => Err(RunError::PathDeletionFailure(
            working_copy_dir.to_path_buf(),
            e,
        )),
    })?;
    fs::remove_dir_all(state_dir).or_else(|e| match e {
        e if e.kind() == io::ErrorKind::NotFound => Ok(()),
        e => Err(RunError::PathDeletionFailure(state_dir.to_path_buf(), e)),
    })?;
    fs::create_dir_all(working_copy_dir)
        .map_err(|e| RunError::PathCreationFailure(working_copy_dir.to_path_buf(), e))?;
    fs::create_dir_all(state_dir)
        .map_err(|e| RunError::PathCreationFailure(state_dir.to_path_buf(), e))?;
    Ok(())
}

/// Removes `paths` under `working_copy_dir` on Tokio's blocking pool, ignoring
/// missing files.
///
/// Holds `lock` until the blocking task finishes so canceling the caller
/// cannot release the slot lock mid-deletion.
async fn remove_working_copy_files(
    working_copy_dir: PathBuf,
    paths: Vec<RepoPathBuf>,
    lock: Arc<FileLock>,
) -> Result<(), RunError> {
    if paths.is_empty() {
        return Ok(());
    }
    tokio::task::spawn_blocking(move || {
        let _lock = lock;
        for path in &paths {
            let abs = path.to_fs_path_unchecked(&working_copy_dir);
            if let Err(err) = fs::remove_file(&abs)
                && err.kind() != io::ErrorKind::NotFound
            {
                return Err(err.into());
            }
        }
        Ok(())
    })
    .await?
}

/// The result of a single command invocation.
struct RunJob {
    /// The old `CommitId` of the commit.
    old_id: CommitId,
    /// The original tree of the commit before the command ran.
    old_tree: MergedTree,
    /// The new tree generated from the commit. `None` when the command wasn't
    /// run (i.e. the commit was skipped). May be a conflicted tree when the
    /// command left conflicts in the working copy.
    new_tree: Option<MergedTree>,
    /// Bytes the subprocess wrote to its stdout, captured in full.
    stdout: Vec<u8>,
    /// Bytes the subprocess wrote to its stderr, captured in full.
    stderr: Vec<u8>,
    /// True if the command wasn't run because the per-commit working directory
    /// (the subdirectory `jj run` was invoked from) didn't exist in this
    /// commit's tree.
    skipped: bool,
    /// Exit status of the command, if it ran.
    status: Option<ExitStatus>,
}

// TODO: make this more revset/commit stream friendly.
#[allow(clippy::too_many_arguments)]
async fn run_inner(
    tx: &WorkspaceCommandTransaction<'_>,
    sender: Sender<RunJob>,
    handle: &tokio::runtime::Handle,
    spec: Arc<CommandSpec>,
    pool: Arc<WorkspacePool>,
    commits: &[Commit],
    jobs: usize,
    passthrough: bool,
    ignore_errors: bool,
    keep_changes: bool,
) -> Result<(), RunError> {
    let base_ignores = tx.base_workspace_helper().base_ignores().unwrap().clone();
    let mut command_futures: JoinSet<Result<RunJob, RunError>> = JoinSet::new();
    let mut commits_iter = commits.iter().fuse();
    loop {
        // Launch commits in order, keeping at most `jobs` in flight so tasks
        // start in commit order and the pool is never oversubscribed.
        while command_futures.len() < jobs {
            let Some(commit) = commits_iter.next() else {
                break;
            };
            let base_ignores = base_ignores.clone();
            let pool = pool.clone();
            let commit = commit.clone();
            let spec = spec.clone();
            command_futures.spawn_on(
                async move {
                    rewrite_commit(base_ignores, pool, commit, spec, passthrough, keep_changes)
                        .await
                },
                handle,
            );
        }

        let Some(res) = command_futures.join_next().await else {
            break;
        };
        let done = match res {
            Ok(rj) => rj?,
            Err(err) => return Err(RunError::JobFailure(err)),
        };
        let failed = done.status.is_some_and(|status| !status.success());
        let should_quit = sender.send(done).await.is_err();
        if should_quit {
            tracing::debug!(
                ?should_quit,
                "receiver is no longer available, exiting loop"
            );
            break;
        }
        if failed && !ignore_errors && !keep_changes {
            // Kill any running processes and wait for them to exit so we don't
            // leave zombie processes, which may not get cleaned up by Tokio
            // before our process exits
            command_futures.shutdown().await;
            break;
        }
    }
    Ok(())
}

/// Run `spec` against `commit`. The caller is responsible for committing any
/// returned new tree to the repo.
async fn rewrite_commit(
    base_ignores: Arc<GitIgnoreFile>,
    pool: Arc<WorkspacePool>,
    commit: Commit,
    spec: Arc<CommandSpec>,
    passthrough: bool,
    keep_changes: bool,
) -> Result<RunJob, RunError> {
    let mut workspace = pool.acquire(&commit, base_ignores.clone()).await?;
    let working_copy_dir = workspace.working_copy_dir.clone();
    let old_id = commit.id().clone();
    let old_tree = commit.tree();

    // Resolve where the command should run. If the subdir doesn't exist in this
    // commit's checked-out tree, skip the commit entirely.
    let exec_dir = if let Some(subdir) = &spec.subdir {
        let exec_dir = working_copy_dir.join(subdir);
        if !tokio::fs::metadata(&exec_dir)
            .await
            .is_ok_and(|m| m.is_dir())
        {
            tracing::debug!(
                ?exec_dir,
                commit = old_id.hex(),
                "subdirectory does not exist in commit; skipping"
            );
            // Persist the post-checkout state so the next pool acquisition
            // can diff from this tree even though no command ran.
            workspace.persist().await?;
            return Ok(RunJob {
                old_id,
                old_tree,
                new_tree: None,
                stdout: Vec::new(),
                stderr: Vec::new(),
                skipped: true,
                status: None,
            });
        }
        exec_dir
    } else {
        working_copy_dir.clone()
    };

    // TODO: Later this should take some trait which allows `run` to integrate with
    // something like Bazels RE protocol.
    // e.g
    // ```
    // let mut executor /* Arc<dyn CommandExecutor> */ = store.get_executor();
    // let command = executor.spawn(...)?; // RE or separate processes depending on impl.
    // ...
    // ```
    tracing::debug!("trying to run command '{}' on commit {}", spec, commit.id());

    let mut command = tokio::process::Command::new(&spec.program);
    command
        .args(&spec.args)
        .current_dir(&exec_dir)
        .env("JJ_WORKSPACE_ROOT", &working_copy_dir)
        .env("JJ_CHANGE_ID", commit.change_id().reverse_hex())
        .env("JJ_COMMIT_ID", commit.id().hex())
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let output = if passthrough {
        // Connect stdout/stderr directly to the terminal so TTY-aware
        // programs work as expected. Capture is not possible; we wait
        // for the process to exit and return empty stdout/stderr.
        command.stdout(Stdio::inherit()).stderr(Stdio::inherit());
        let status = command.status().await?;
        Output {
            status,
            stdout: Vec::new(),
            stderr: Vec::new(),
        }
    } else {
        // Pipe and buffer the subprocess's stdout/stderr so we can emit them
        // atomically to the parent's stdout/stderr after the process exits.
        // Writing concurrently from multiple jobs would interleave output.
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        command.spawn()?.wait_with_output().await?
    };

    let options = pool.snapshot_options(base_ignores);
    tracing::debug!("trying to snapshot the new tree");
    let (dirty, stats) = workspace
        .tree_state
        .snapshot(&options)
        .await
        .map_err(|source| RunError::FailedSnapshot {
            commit_id: commit.id().clone(),
            source,
        })?;
    if !dirty {
        tracing::debug!(
            "commit {} was not modified as the passed command did not modify any tracked files",
            commit.id()
        );
    }

    if !output.status.success() && !keep_changes {
        // Remove non-ignored untracked files left by the command. Ignored paths
        // are absent from `untracked_paths` and survive for build-artifact reuse.
        // This keeps the slot free of stale files that would cause silent
        // `skipped_files` collisions in the next `check_out`.
        remove_working_copy_files(
            working_copy_dir,
            stats.untracked_paths.into_keys().collect_vec(),
            workspace.lock.clone(),
        )
        .await?;
    }

    let new_tree = if output.status.success() || keep_changes {
        // Keep the snapshot as-is. The command may have left (or introduced) a
        // conflict, and jj stores conflicts in the tree, so preserve the whole
        // `MergedTree` rather than assuming it resolved to a single tree.
        Some(workspace.tree_state.current_tree().clone())

        // TODO: Serialize the new tree into /output/{id-tree} for a cache
        // lookup TODO: supersede with a custom workspace implementation
    } else {
        None
    };

    // Persist the post-snapshot tree state so the next pool acquisition can
    // diff against it and only touch files that changed. Done unconditionally
    // so the slot is reusable even when the command failed.
    workspace.persist().await?;

    Ok(RunJob {
        old_id,
        old_tree,
        new_tree,
        stdout: output.stdout,
        stderr: output.stderr,
        skipped: false,
        status: Some(output.status),
    })
}

/// Run a command across a set of revisions.
///
/// Checks out each revision in an isolated working copy, runs the command, then
/// amends the revision with the resulting working copy. By default, descendants
/// are rebased on top of the amended revisions, propagating the diff. Use
/// `--restore-descendants` to keep descendants' content unchanged instead, or
/// `--ignore-changes` to run the command without rewriting any commits.
///
/// The command is executed with the following environment variables set:
///
/// - JJ_CHANGE_ID
/// - JJ_COMMIT_ID
/// - JJ_WORKSPACE_ROOT
///
/// ### Example
///
/// ```shell
/// # Run pre-commit on your local work
/// $ jj run -j 4 -- pre-commit run .github/pre-commit.yaml
/// ```
#[derive(clap::Args, Clone, Debug)]
#[command(verbatim_doc_comment)]
pub struct RunArgs {
    /// Command to run across all selected revisions
    #[arg(value_name = "COMMAND")]
    command: String,

    /// Arguments to pass to the command
    ///
    /// Hint: Use a `--` separator to allow passing arguments starting with `-`.
    /// For example `jj run --revisions=... -- cargo build --release`.
    #[arg(value_name = "ARGS")]
    args: Vec<String>,

    /// The revisions to change
    #[arg(long = "revision", short, value_name = "REVSETS", alias = "revisions")]
    revisions: Vec<RevisionArg>,

    /// A no-op option to match the interface of `git rebase -x`
    #[arg(short = 'x', hide = true)]
    exec: bool,

    /// How many processes should run in parallel
    ///
    /// Overrides the `run.jobs` config setting. Defaults to 1 if neither is
    /// set.
    #[arg(long, short)]
    jobs: Option<usize>,

    /// Run the command from the working-copy root in each commit instead of
    /// from the subdirectory `jj run` was invoked from.
    #[arg(long)]
    root: bool,

    /// Delete each working copy before running the command
    ///
    /// By default `jj run` reuses working copies between invocations so build
    /// artifacts are preserved. With `--clean`, every commit starts from a
    /// freshly checked-out tree.
    #[arg(long)]
    clean: bool,

    /// Preserve the content (not the diff) when rebasing descendants
    #[arg(long)]
    restore_descendants: bool,

    /// Pass through stdout and stderr directly to the terminal
    ///
    /// The command's stdout and stderr are connected directly to the
    /// terminal (instead of being captured), so programs that behave
    /// differently on a TTY (e.g. colored output, progress bars) work
    /// as expected. Stdin is not inherited. Only one job is allowed
    /// since parallel jobs would interleave their output.
    #[arg(long)]
    passthrough: bool,

    /// Run the command without rewriting any commits.
    ///
    /// Each revision is checked out and the command is executed, but changes
    /// made to the working copy are discarded. Useful for read-only checks
    /// (tests, linters).
    ///
    /// This option permits running on immutable commits without passing
    /// `--ignore-immutable`.
    #[arg(long, conflicts_with = "restore_descendants")]
    ignore_changes: bool,

    /// Continue with remaining revisions when a command's exit code indicates
    /// failure
    ///
    /// Any changes made by a failed command will not be saved (unless --keep-changes
    /// is specified), but changes from successful commands are still applied atomically
    /// at the end.
    ///
    /// If a command fails, keep its changes and continue with the remaining
    /// revisions. `jj run` exits with an error if any command failed, unless
    /// --ignore-errors is also specified.
    #[arg(long)]
    ignore_errors: bool,

    /// Keep any changes made by the command, even on failure
    ///
    /// Any changes made by a failed command will be kept as if the command
    /// succeeded. However, the exit code of the failed command will still impact
    /// the exit code of `jj run`.
    #[arg(long)]
    keep_changes: bool,

    /// How to handle sparse patterns when running the command. This is
    /// controlled per `jj run` invocation.
    ///
    /// If sparse patterns were inherited in a run and a subsequent run is
    /// passed `--sparse-args full`, but no `--clean`, then the command will
    /// run in fully materialized workspace together with all artifacts left
    /// from the previous run.
    #[arg(long, value_enum, default_value_t = SparseInheritance::Copy)]
    sparse_patterns: SparseInheritance,
}

/// Precedence: `--jobs`, `run.jobs` config, 1.
fn resolve_jobs(
    workspace_command: &WorkspaceCommandHelper,
    jobs: Option<usize>,
) -> Result<NonZeroUsize, CommandError> {
    if let Some(j) = jobs {
        return NonZeroUsize::new(j).ok_or_else(|| {
            CommandError::new(
                CommandErrorKind::Cli,
                Box::new(RunError::InvalidJobCount(
                    i64::try_from(j).unwrap_or(i64::MAX),
                )),
            )
        });
    }
    if let Ok(size) = workspace_command.settings().get_int("run.jobs") {
        let size: usize = size
            .try_into()
            .map_err(|_| RunError::InvalidJobCount(size))?;
        return NonZeroUsize::new(size).ok_or_else(|| {
            CommandError::new(
                CommandErrorKind::Config,
                Box::new(RunError::InvalidJobCount(0)),
            )
        });
    }
    Ok(NonZeroUsize::MIN)
}

pub async fn cmd_run(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &RunArgs,
) -> Result<(), CommandError> {
    let repo_path = command.workspace_loader()?.repo_path().to_path_buf();
    // TODO: should be stored in a backend and not hardcoded.
    let base_path = repo_path.parent().unwrap().join("run").join("default");
    fs::create_dir_all(&base_path)?;

    let mut workspace_command = command.workspace_helper(ui).await?;
    let mut resolved_commits: Vec<_> = if args.revisions.is_empty() {
        let revs = workspace_command.settings().get_string("revsets.run")?;
        workspace_command
            .parse_revset(ui, &RevisionArg::from(revs))?
            .evaluate_to_commits()
            .await?
            .try_collect()
            .await?
    } else {
        workspace_command
            .parse_union_revsets(ui, &args.revisions)?
            .evaluate_to_commits()
            .await?
            .try_collect()
            .await?
    };
    resolved_commits.reverse();

    if !args.ignore_changes {
        workspace_command
            .check_rewritable(resolved_commits.iter().ids())
            .await?;
    }

    let jobs = resolve_jobs(&workspace_command, args.jobs)?;

    if args.passthrough && jobs.get() > 1 {
        return Err(CommandError::new(
            CommandErrorKind::Cli,
            "cannot use --passthrough with more than one job".to_string(),
        ));
    }

    tracing::debug!(?jobs, "starting `jj run`");

    // Run each command from the subdirectory the user invoked `jj run` from,
    // unless `--root` overrides that. The subdir is relative to the workspace
    // root, which is canonical (per `CommandHelper::cwd` docs).
    let subdir = if args.root {
        None
    } else {
        Some(
            command
                .cwd()
                .strip_prefix(workspace_command.workspace_root())
                .map(Path::to_path_buf)
                .unwrap_or_default(),
        )
    };

    let store = workspace_command.repo().store().clone();
    let auto_tracking_matcher = workspace_command.env().auto_tracking_matcher(ui)?;
    let max_new_file_size = workspace_command.env().max_new_file_size()?;
    let conflict_marker_style = workspace_command.env().conflict_marker_style();

    let sparsity = match args.sparse_patterns {
        SparseInheritance::Full => None,
        SparseInheritance::Empty => Some(vec![]),
        SparseInheritance::Copy => {
            let sparse_patterns = workspace_command.working_copy().sparse_patterns()?.to_vec();
            Some(sparse_patterns)
        }
    };

    let mut tx = workspace_command.start_transaction();

    let rt = {
        let mut builder = Builder::new_multi_thread();
        builder.enable_io();
        builder.enable_time();
        builder.build().unwrap()
    };
    let (sender_tx, mut receiver) = mpsc::channel(jobs.get());

    let pool = Arc::new(WorkspacePool::new(
        &repo_path,
        jobs,
        auto_tracking_matcher,
        max_new_file_size,
        args.clean,
        sparsity,
        conflict_marker_style,
    )?);

    let spec = Arc::new(CommandSpec {
        program: args.command.clone(),
        args: args.args.clone(),
        subdir,
    });
    let mut rewritten_commits = HashMap::new();

    let mut command_error_count = 0;

    // Drive the producer (run_inner) and consumer (receive loop) concurrently
    // so that each subprocess's output is emitted as soon as it finishes rather
    // than after all subprocesses complete.
    futures::try_join!(
        async {
            run_inner(
                &tx,
                sender_tx,
                rt.handle(),
                spec.clone(),
                pool.clone(),
                &resolved_commits,
                jobs.get(),
                args.passthrough,
                args.ignore_errors,
                args.keep_changes,
            )
            .await
            .map_err(CommandError::from)
        },
        async {
            while let Some(res) = receiver.recv().await {
                if res.skipped {
                    writeln!(
                        ui.status(),
                        "Skipped commit {}: directory does not exist: {}",
                        res.old_id.hex(),
                        spec.subdir.as_deref().unwrap_or(Path::new("")).display()
                    )?;
                } else {
                    if let Some(status) = res.status {
                        // Emit the subprocess's captured streams. Acquiring
                        // `ui.stdout()` / `ui.stderr()` for the duration of the
                        // write keeps each commit's output from interleaving with
                        // another's.
                        if !res.stdout.is_empty() {
                            let mut out = ui.stdout();
                            out.write_all(&res.stdout)?;
                        }
                        if !res.stderr.is_empty() {
                            let mut err = ui.stderr();
                            err.write_all(&res.stderr)?;
                        }
                        if !status.success() && !args.ignore_errors {
                            let commit = store.get_commit_async(&res.old_id).await?;
                            let mut error: CommandError =
                                RunError::CommandFailure(spec.to_string(), status).into();
                            error
                                .add_formatted_hint_with(async |formatter| {
                                    write!(formatter, "Failed revision: ")?;
                                    tx.write_commit_summary(formatter, &commit).await
                                })
                                .await;
                            if !args.keep_changes {
                                return Err(error);
                            }

                            print_command_warning(ui, &error)?;
                            command_error_count += 1;
                        }
                    }
                    if let Some(new_tree) = res.new_tree
                        && new_tree.tree_ids_and_labels() != res.old_tree.tree_ids_and_labels()
                    {
                        rewritten_commits.insert(res.old_id.clone(), (res.old_tree, new_tree));
                    }
                }
            }
            Ok::<_, CommandError>(())
        },
    )?;

    // The operation was a no-op, bail.
    if args.ignore_changes || rewritten_commits.is_empty() {
        tx.finish(ui, "run: nothing changed").await?;

        if command_error_count > 0 {
            return Err(
                RunError::MultipleCommandsFailure(spec.to_string(), command_error_count).into(),
            );
        }
        return Ok(());
    }

    // The command did something, so rewrite the commits.
    let restore_descendants = args.restore_descendants;
    let mut count: u32 = 0;
    let mut num_rebased: u32 = 0;
    tx.repo_mut()
        .transform_descendants(
            resolved_commits.iter().ids().cloned().collect_vec(),
            async |rewriter| {
                let old_id = rewriter.old_commit().id().clone();
                match (rewritten_commits.get(&old_id), restore_descendants) {
                    (Some((_, new_tree)), true) => {
                        let builder = rewriter.rebase().await?;
                        count += 1;
                        // Use the command result on top of the commit's
                        // original tree, ignoring rewrites of its ancestors.
                        builder.set_tree(new_tree.clone()).write().await?;
                    }
                    (Some((old_tree, new_tree)), false) => {
                        let builder = rewriter.rebase().await?;
                        count += 1;
                        // Apply the diff the command introduced (new_tree -
                        // old_tree) on top of the rebased tree, propagating
                        // ancestor rewrites via the normal rebase merge.
                        let rebased_tree = builder.tree();
                        let merged = MergedTree::merge(Merge::from_vec(vec![
                            (new_tree.clone(), "command result".to_owned()),
                            (old_tree.clone(), "original commit".to_owned()),
                            (rebased_tree, "rebased".to_owned()),
                        ]))
                        .await?;
                        builder.set_tree(merged).write().await?;
                    }
                    (None, restore_descendants) => {
                        // Descendant outside the run set
                        if rewriter.parents_changed() {
                            if restore_descendants {
                                rewriter.reparent().await.write().await?;
                            } else {
                                rewriter.rebase().await?.write().await?;
                            }
                            num_rebased += 1;
                        }
                    }
                }
                Ok(())
            },
        )
        .await?;
    writeln!(ui.status(), "Rewrote {count} commits.")?;
    if num_rebased > 0 {
        if restore_descendants {
            writeln!(
                ui.status(),
                "Rebased {num_rebased} descendant commits (while preserving their content)."
            )?;
        } else {
            writeln!(ui.status(), "Rebased {num_rebased} descendant commits.")?;
        }
    }
    tx.finish(ui, format!("run: rewrite {count} commits"))
        .await?;

    if command_error_count > 0 {
        return Err(
            RunError::MultipleCommandsFailure(spec.to_string(), command_error_count).into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use testutils::TestRepo;
    use testutils::new_temp_dir;
    use testutils::repo_path_buf;

    use super::*;

    fn test_runtime() -> tokio::runtime::Runtime {
        let mut builder = Builder::new_current_thread();
        builder.enable_io();
        builder.enable_time();
        builder.build().unwrap()
    }

    #[test]
    fn test_reset_slot_dirs_and_error_propagation() {
        let temp_dir = new_temp_dir();
        let slot_dir = temp_dir.path().join("1");
        let wc = slot_dir.join("working_copy");
        let state = slot_dir.join("state");
        let tree_state = state.join("tree_state");

        reset_slot_dirs(&tree_state, &wc, &state).unwrap();
        fs::create_dir_all(wc.join("nested")).unwrap();
        fs::write(wc.join("nested/stale.txt"), "stale").unwrap();
        fs::write(&tree_state, "state").unwrap();

        reset_slot_dirs(&tree_state, &wc, &state).unwrap();
        assert!(fs::read_dir(&wc).unwrap().next().is_none());
        assert!(fs::read_dir(&state).unwrap().next().is_none());

        fs::create_dir_all(&tree_state).unwrap();
        let err = reset_slot_dirs(&tree_state, &wc, &state).unwrap_err();
        assert!(matches!(err, RunError::PathDeletionFailure(ref p, _) if p == &tree_state));
    }

    #[test]
    fn test_remove_working_copy_files_async() {
        let rt = test_runtime();
        let temp_dir = new_temp_dir();
        let wc = temp_dir.path().join("working_copy");
        fs::create_dir_all(wc.join("nested")).unwrap();
        fs::write(wc.join("a.txt"), "a").unwrap();
        fs::write(wc.join("nested/b.txt"), "b").unwrap();
        fs::write(wc.join("keep.txt"), "keep").unwrap();
        let lock = Arc::new(FileLock::lock(temp_dir.path().join("1.lock")).unwrap());

        rt.block_on(async {
            remove_working_copy_files(
                wc.clone(),
                vec![
                    repo_path_buf("a.txt"),
                    repo_path_buf("nested/b.txt"),
                    repo_path_buf("missing.txt"),
                ],
                lock.clone(),
            )
            .await
            .unwrap();
            assert!(!wc.join("a.txt").exists());
            assert!(!wc.join("nested/b.txt").exists());
            assert!(wc.join("keep.txt").exists());

            let err = remove_working_copy_files(wc.clone(), vec![repo_path_buf("nested")], lock)
                .await
                .unwrap_err();
            assert!(matches!(err, RunError::IoError(_)));
        });
    }

    #[test]
    fn test_slot_acquire_persist_and_release_async() {
        let test_repo = TestRepo::init();
        let temp_dir = new_temp_dir();
        let repo_path = temp_dir.path().join(".jj/repo");
        fs::create_dir_all(&repo_path).unwrap();
        let pool = WorkspacePool::new(
            &repo_path,
            NonZeroUsize::new(1).unwrap(),
            Box::new(EverythingMatcher),
            u64::MAX,
            false,
            None,
            ConflictMarkerStyle::Diff,
        )
        .unwrap();

        test_runtime().block_on(async {
            let (slot, lock) = pool.try_acquire_any_slot().await.unwrap().unwrap();
            assert_eq!(slot, 1);
            assert!(pool.try_acquire_any_slot().await.unwrap().is_none());

            let slot_dir = slot_path(&pool.base_path, slot);
            let wc = slot_dir.join("working_copy");
            let state = slot_dir.join("state");
            let (_, tree_state) = prepare_slot_tree_state(
                test_repo.repo.store().clone(),
                wc.clone(),
                state.clone(),
                &pool.tree_state_settings,
                true,
            )
            .unwrap();
            RunWorkspace {
                working_copy_dir: wc,
                tree_state,
                lock: Arc::new(lock),
            }
            .persist()
            .await
            .unwrap();
            assert!(state.join("tree_state").exists());
            assert!(pool.try_acquire_any_slot().await.unwrap().is_some());
        });
    }
}
