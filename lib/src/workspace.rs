// Copyright 2021 The Jujutsu Authors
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

//! Workspaces, which combine a repo with a working copy.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use jj_config::settings::UserSettings;
use jj_core::backend::BackendError;
use jj_core::backend::BackendInitError;
use jj_core::commit::Commit;
use jj_core::merged_tree::MergedTree;
use jj_core::op_heads_store::OpContext;
use jj_core::op_heads_store::OpHeadsKey;
use jj_core::op_heads_store::OpHeadsStoreError;
use jj_core::op_store::OpStoreError;
use jj_core::op_store::OperationId;
use jj_core::op_walk;
use jj_core::operation::Operation;
use jj_core::ref_name::WorkspaceName;
use jj_core::ref_name::WorkspaceNameBuf;
use jj_core::signing::Signer;
use jj_core::workspace_store::WorkspaceStoreError;
use jj_core::workspace_store::WorkspaceType;
#[cfg(feature = "git")]
use jj_git_backend::git_backend::GitBackend;
#[cfg(feature = "git")]
use jj_git_backend::git_backend::canonicalize_git_repo_path;
use jj_local_util::file_util;
use jj_local_util::file_util::BadPathEncoding;
use jj_local_util::file_util::IoResultExt as _;
use jj_local_util::file_util::PathError;
use jj_working_copy::working_copy::CheckoutError;
use jj_working_copy::working_copy::CheckoutStats;
use jj_working_copy::working_copy::LockedWorkingCopy;
use jj_working_copy::working_copy::ResetError;
use jj_working_copy::working_copy::WorkingCopy;
use jj_working_copy::working_copy::WorkingCopyFactory;
use jj_working_copy::working_copy::WorkingCopyStateError;
use thiserror::Error;
use tracing::instrument;

use crate::default_backend_factories::default_backend_initializer;
use crate::default_backend_factories::default_store_initializers;
use crate::default_backend_factories::default_working_copy_factory;
#[cfg(feature = "git")]
use crate::default_backend_factories::git_backend_initializer;
use crate::repo::CheckOutCommitError;
use crate::repo::ReadonlyRepo;
use crate::repo::Repo as _;
use crate::repo::RepoLoader;
use crate::repo::RepoLoaderError;
use crate::repo::RewriteRootCommit;
use crate::signing_factory::SignInitError;
use crate::signing_factory::signer_from_settings;
use crate::store_factories::BackendInitializer;
use crate::store_factories::RepoInitError;
use crate::store_factories::StoreFactories;
use crate::store_factories::StoreInitializers;
use crate::store_factories::StoreLoadError;
use crate::store_factories::read_store_type;
use crate::transaction::TransactionCommitError;

/// Error from initializing a workspace.
#[derive(Error, Debug)]
pub enum WorkspaceInitError {
    /// The `.jj/` directory already exists.
    #[error("The destination repo ({0}) already exists")]
    DestinationExists(PathBuf),
    /// The path to the repo could not be encoded.
    #[error("Repo path could not be encoded")]
    EncodeRepoPath(#[source] BadPathEncoding),
    /// Failed to check out the root commit in the new workspace.
    #[error(transparent)]
    CheckOutCommit(#[from] CheckOutCommitError),
    /// Error from the working copy state.
    #[error(transparent)]
    WorkingCopyState(#[from] WorkingCopyStateError),
    /// Error from a file system operation.
    #[error(transparent)]
    Path(#[from] PathError),
    /// Error from the operation heads store.
    #[error(transparent)]
    OpHeadsStore(OpHeadsStoreError),
    /// Error from the workspace store.
    #[error(transparent)]
    WorkspaceStore(#[from] WorkspaceStoreError),
    /// Error from initializing the commit backend.
    #[error(transparent)]
    Backend(#[from] BackendInitError),
    /// Error from initializing the signing backend.
    #[error(transparent)]
    SignInit(#[from] SignInitError),
    /// Failed to commit the transaction adding the workspace.
    #[error(transparent)]
    TransactionCommit(#[from] TransactionCommitError),
}

/// Error from loading a workspace.
#[derive(Error, Debug)]
pub enum WorkspaceLoadError {
    /// The repo the workspace points to does not exist.
    #[error("The repo appears to no longer be at {0}")]
    RepoDoesNotExist(PathBuf),
    /// There is no `.jj/` directory in the given path.
    #[error("There is no Jujutsu repo in {0}")]
    NoWorkspaceHere(PathBuf),
    /// Error from loading the repo's stores.
    #[error("Cannot read the repo")]
    StoreLoadError(#[from] StoreLoadError),
    /// Error looking up the workspace from the workspace store.
    #[error(transparent)]
    WorkspaceStoreError(#[from] WorkspaceStoreError),
    /// The path to the repo could not be decoded.
    #[error("Repo path could not be decoded")]
    DecodeRepoPath(#[source] BadPathEncoding),
    /// Error from the working copy state.
    #[error(transparent)]
    WorkingCopyState(#[from] WorkingCopyStateError),
    /// Error from a file system operation.
    #[error(transparent)]
    Path(#[from] PathError),
}

/// The combination of a repo and a working copy.
///
/// Represents the combination of a repo and working copy, i.e. what's typically
/// the .jj/ directory and its parent. See
/// <https://github.com/jj-vcs/jj/blob/main/docs/working-copy.md#workspaces>
/// for more information.
pub struct Workspace {
    // Path to the workspace root (typically the parent of a .jj/ directory), which is where
    // working copy files live.
    workspace_root: PathBuf,
    workspace_type: WorkspaceType,
    repo_path: PathBuf,
    repo_loader: RepoLoader,
    working_copy: Box<dyn WorkingCopy>,
}

fn create_jj_dir(workspace_root: &Path) -> Result<PathBuf, WorkspaceInitError> {
    let jj_dir = workspace_root.join(".jj");
    match std::fs::create_dir(&jj_dir).context(&jj_dir) {
        Ok(()) => Ok(jj_dir),
        Err(e) if e.source.kind() == io::ErrorKind::AlreadyExists => {
            Err(WorkspaceInitError::DestinationExists(jj_dir))
        }
        Err(e) => Err(e.into()),
    }
}

/// Adds the workspace to the repo view and initializes its working copy. The
/// operation is attributed to `operation_workspace_name` if given.
async fn init_working_copy(
    repo: &Arc<ReadonlyRepo>,
    workspace_root: &Path,
    jj_dir: &Path,
    working_copy_factory: &dyn WorkingCopyFactory,
    workspace_name: WorkspaceNameBuf,
    operation_workspace_name: Option<&WorkspaceName>,
) -> Result<(Box<dyn WorkingCopy>, Arc<ReadonlyRepo>), WorkspaceInitError> {
    let working_copy_state_path = jj_dir.join("working_copy");
    std::fs::create_dir(&working_copy_state_path).context(&working_copy_state_path)?;

    let mut tx = repo.start_transaction();
    if let Some(operation_workspace_name) = operation_workspace_name {
        tx.set_workspace_name(operation_workspace_name);
    }
    tx.repo_mut()
        .check_out(workspace_name.clone(), &repo.store().root_commit().await)
        .await?;
    let repo = tx
        .commit(format!("add workspace '{}'", workspace_name.as_symbol()))
        .await?;

    let working_copy = working_copy_factory.init_working_copy(
        repo.store().clone(),
        workspace_root.to_path_buf(),
        working_copy_state_path.clone(),
        repo.op_id().clone(),
        workspace_name,
        repo.settings(),
    )?;
    let working_copy_type_path = working_copy_state_path.join("type");
    fs::write(&working_copy_type_path, working_copy.name()).context(&working_copy_type_path)?;
    Ok((working_copy, repo))
}

impl Workspace {
    /// Creates a workspace from its parts, canonicalizing `workspace_root`.
    pub fn new(
        workspace_root: &Path,
        repo_path: PathBuf,
        workspace_type: WorkspaceType,
        working_copy: Box<dyn WorkingCopy>,
        repo_loader: RepoLoader,
    ) -> Result<Self, PathError> {
        let workspace_root = file_util::canonicalize(workspace_root).context(workspace_root)?;
        Ok(Self::new_no_canonicalize(
            workspace_root,
            repo_path,
            workspace_type,
            working_copy,
            repo_loader,
        ))
    }

    /// Creates a workspace from its parts without canonicalizing
    /// `workspace_root`.
    pub fn new_no_canonicalize(
        workspace_root: PathBuf,
        repo_path: PathBuf,
        workspace_type: WorkspaceType,
        working_copy: Box<dyn WorkingCopy>,
        repo_loader: RepoLoader,
    ) -> Self {
        Self {
            workspace_root,
            workspace_type,
            repo_path,
            repo_loader,
            working_copy,
        }
    }

    /// Initializes a workspace with a new repo using the
    /// [`SimpleBackend`](jj_simple_stores::simple_backend::SimpleBackend).
    pub async fn init_simple(
        user_settings: &UserSettings,
        workspace_root: &Path,
        workspace_name: &WorkspaceName,
        workspace_type: WorkspaceType,
    ) -> Result<(Self, Arc<ReadonlyRepo>), WorkspaceInitError> {
        let signer = signer_from_settings(user_settings)?;
        Self::init_with_backend(
            user_settings,
            workspace_root,
            workspace_name,
            workspace_type,
            default_backend_initializer(),
            signer,
        )
        .await
    }

    /// Initializes a workspace with a new Git backend and bare Git repo in
    /// `.jj/repo/store/git`.
    #[cfg(feature = "git")]
    pub async fn init_internal_git(
        user_settings: &UserSettings,
        workspace_root: &Path,
        workspace_name: &WorkspaceName,
        workspace_type: WorkspaceType,
        object_hash: gix::hash::Kind,
    ) -> Result<(Self, Arc<ReadonlyRepo>), WorkspaceInitError> {
        let backend_initializer = git_backend_initializer(|git_settings, store_path| {
            GitBackend::init_internal(git_settings, store_path, object_hash)
        });
        let signer = signer_from_settings(user_settings)?;
        Self::init_with_backend(
            user_settings,
            workspace_root,
            workspace_name,
            workspace_type,
            &backend_initializer,
            signer,
        )
        .await
    }

    /// Initializes a workspace with a new Git backend and Git repo that shares
    /// the same working copy.
    #[cfg(feature = "git")]
    pub async fn init_colocated_git(
        user_settings: &UserSettings,
        workspace_root: &Path,
        workspace_name: &WorkspaceName,
        workspace_type: WorkspaceType,
        object_hash: gix::hash::Kind,
    ) -> Result<(Self, Arc<ReadonlyRepo>), WorkspaceInitError> {
        let backend_initializer = git_backend_initializer(|git_settings, store_path| {
            // TODO: Clean up path normalization. store_path is canonicalized by
            // `StoreInitializers::init_repo()`. workspace_root will be
            // canonicalized by `Workspace::new()`, but it's not yet here.
            let store_relative_workspace_root =
                if let Ok(workspace_root) = file_util::canonicalize(workspace_root) {
                    file_util::relative_path(store_path, &workspace_root)
                } else {
                    workspace_root.to_owned()
                };
            GitBackend::init_colocated(
                git_settings,
                store_path,
                &store_relative_workspace_root,
                object_hash,
            )
        });
        let signer = signer_from_settings(user_settings)?;
        Self::init_with_backend(
            user_settings,
            workspace_root,
            workspace_name,
            workspace_type,
            &backend_initializer,
            signer,
        )
        .await
    }

    /// Initializes a workspace with an existing Git repo at the specified path.
    ///
    /// The `git_repo_path` usually ends with `.git`. It's the path to the Git
    /// repo directory, not the working directory.
    #[cfg(feature = "git")]
    pub async fn init_external_git(
        user_settings: &UserSettings,
        workspace_root: &Path,
        workspace_name: &WorkspaceName,
        workspace_type: WorkspaceType,
        git_repo_path: &Path,
    ) -> Result<(Self, Arc<ReadonlyRepo>), WorkspaceInitError> {
        let backend_initializer = git_backend_initializer(|git_settings, store_path| {
            // If the git repo is inside the workspace, use a relative path to it so the
            // whole workspace can be moved without breaking.
            // TODO: Clean up path normalization. store_path is canonicalized by
            // `StoreInitializers::init_repo()`. workspace_root will be
            // canonicalized by `Workspace::new()`, but it's not yet here.
            let store_relative_git_repo_path = match (
                file_util::canonicalize(workspace_root),
                canonicalize_git_repo_path(git_repo_path),
            ) {
                (Ok(workspace_root), Ok(git_repo_path))
                    if git_repo_path.starts_with(&workspace_root) =>
                {
                    file_util::relative_path(store_path, &git_repo_path)
                }
                _ => git_repo_path.to_owned(),
            };
            GitBackend::init_external(git_settings, store_path, &store_relative_git_repo_path)
        });
        let signer = signer_from_settings(user_settings)?;
        Self::init_with_backend(
            user_settings,
            workspace_root,
            workspace_name,
            workspace_type,
            &backend_initializer,
            signer,
        )
        .await
    }

    /// Initializes a workspace with a new repo, using the given store
    /// initializers and working-copy factory.
    pub async fn init_with_factories(
        user_settings: &UserSettings,
        workspace_root: &Path,
        workspace_name: &WorkspaceName,
        workspace_type: WorkspaceType,
        store_initializers: &StoreInitializers<'_>,
        signer: Signer,
        working_copy_factory: &dyn WorkingCopyFactory,
    ) -> Result<(Self, Arc<ReadonlyRepo>), WorkspaceInitError> {
        let jj_dir = create_jj_dir(workspace_root)?;
        let mut workspace_store = None;
        async {
            let repo_dir = jj_dir.join("repo");
            std::fs::create_dir(&repo_dir).context(&repo_dir)?;
            let repo = store_initializers
                .init_repo(user_settings, &repo_dir, signer)
                .await
                .map_err(|repo_init_err| match repo_init_err {
                    RepoInitError::Backend(err) => WorkspaceInitError::Backend(err),
                    RepoInitError::OpHeadsStore(err) => WorkspaceInitError::OpHeadsStore(err),
                    RepoInitError::Path(err) => WorkspaceInitError::Path(err),
                })?;
            let workspace_root = file_util::canonicalize(workspace_root).context(workspace_root)?;
            let workspace_id = repo.loader().workspace_store().add(
                workspace_name,
                &workspace_root,
                workspace_type,
            )?;
            workspace_store = Some(repo.loader().workspace_store().clone());
            let op_heads_key = match workspace_id {
                Some(workspace_id) => OpHeadsKey::Workspace(workspace_id),
                None => OpHeadsKey::Repo,
            };
            repo.op_heads_store()
                .init_op_heads(&op_heads_key, repo.op_store().root_operation_id())
                .await
                .map_err(WorkspaceInitError::OpHeadsStore)?;
            let (working_copy, repo) = init_working_copy(
                &repo,
                &workspace_root,
                &jj_dir,
                working_copy_factory,
                workspace_name.to_owned(),
                None,
            )
            .await?;
            let repo_loader = repo.loader().clone();
            let repo_dir = file_util::canonicalize(&repo_dir).context(&repo_dir)?;
            let workspace = Self::new_no_canonicalize(
                workspace_root,
                repo_dir,
                workspace_type,
                working_copy,
                repo_loader,
            );
            Ok((workspace, repo))
        }
        .await
        .inspect_err(|_err| {
            workspace_store.map(|ws| ws.forget(&[workspace_name]));
            std::fs::remove_dir_all(jj_dir).ok();
        })
    }

    /// Initializes a workspace with a new repo using the given backend and the
    /// default stores and working copy.
    pub async fn init_with_backend(
        user_settings: &UserSettings,
        workspace_root: &Path,
        workspace_name: &WorkspaceName,
        workspace_type: WorkspaceType,
        backend_initializer: &BackendInitializer<'_>,
        signer: Signer,
    ) -> Result<(Self, Arc<ReadonlyRepo>), WorkspaceInitError> {
        Self::init_with_factories(
            user_settings,
            workspace_root,
            workspace_name,
            workspace_type,
            &StoreInitializers {
                backend: backend_initializer,
                ..default_store_initializers()
            },
            signer,
            &*default_working_copy_factory(),
        )
        .await
    }

    /// Initializes a new workspace at `workspace_root` that shares the existing
    /// repo at `repo_path`.
    pub async fn init_workspace_with_existing_repo(
        workspace_root: &Path,
        repo_path: &Path,
        repo: &Arc<ReadonlyRepo>,
        working_copy_factory: &dyn WorkingCopyFactory,
        workspace_name: WorkspaceNameBuf,
        workspace_type: WorkspaceType,
        operation_workspace_name: Option<&WorkspaceName>,
    ) -> Result<(Self, Arc<ReadonlyRepo>), WorkspaceInitError> {
        let jj_dir = create_jj_dir(workspace_root)?;

        let repo_dir = file_util::canonicalize(repo_path).context(repo_path)?;
        let jj_dir_abs = file_util::canonicalize(&jj_dir).context(&jj_dir)?;
        let path_to_store = file_util::relative_path(&jj_dir_abs, &repo_dir);
        let path_to_store = if path_to_store.is_relative() {
            file_util::slash_path(&path_to_store).into_owned()
        } else {
            path_to_store
        };
        let repo_dir_bytes =
            file_util::path_to_bytes(&path_to_store).map_err(WorkspaceInitError::EncodeRepoPath)?;
        let repo_file_path = jj_dir.join("repo");
        fs::write(&repo_file_path, repo_dir_bytes).context(&repo_file_path)?;

        let workspace_store = repo.loader().workspace_store();
        // TODO: XXX:W we need to call workspace_store.add() here in order to get the workspace_id. What
        // happens if some later call in this method fails? Do we need compensating logic to remove the
        // workspace from workspace_store?
        let workspace_root = file_util::canonicalize(workspace_root).context(workspace_root)?;
        let workspace_id = workspace_store.add(&workspace_name, &workspace_root, workspace_type)?;
        let op_heads_key = match workspace_id {
            Some(workspace_id) => OpHeadsKey::Workspace(workspace_id),
            None => OpHeadsKey::Repo,
        };
        repo.op_heads_store()
            .init_op_heads(&op_heads_key, repo.op_store().root_operation_id())
            .await
            .map_err(WorkspaceInitError::OpHeadsStore)?;
        let (working_copy, repo) = init_working_copy(
            repo,
            &workspace_root,
            &jj_dir,
            working_copy_factory,
            workspace_name,
            operation_workspace_name,
        )
        .await?;
        let repo_loader = repo.loader().clone();
        let workspace = Self::new_no_canonicalize(
            workspace_root,
            repo_dir,
            workspace_type,
            working_copy,
            repo_loader,
        );
        Ok((workspace, repo))
    }

    /// Returns the root of the workspace, where the working-copy files live.
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Returns the name of this workspace.
    pub fn workspace_name(&self) -> &WorkspaceName {
        self.working_copy.workspace_name()
    }

    /// Returns the type of this workspace.
    pub fn workspace_type(&self) -> WorkspaceType {
        self.workspace_type
    }

    /// Returns the operation context for this workspace.
    pub fn op_context(&self) -> OpContext {
        OpContext::Workspace {
            name: self.workspace_name().to_owned(),
            workspace_type: self.workspace_type(),
        }
    }

    /// Returns the path to the repo directory (typically `.jj/repo/`).
    pub fn repo_path(&self) -> &Path {
        &self.repo_path
    }

    /// Returns the loader for the repo.
    pub fn repo_loader(&self) -> &RepoLoader {
        &self.repo_loader
    }

    /// Settings for this workspace.
    pub fn settings(&self) -> &UserSettings {
        self.repo_loader.settings()
    }

    /// Returns the working copy.
    pub fn working_copy(&self) -> &dyn WorkingCopy {
        self.working_copy.as_ref()
    }

    /// Loads the repo at the current operation head(s).
    pub async fn load_at_head(&self) -> Result<Arc<ReadonlyRepo>, RepoLoaderError> {
        self.repo_loader()
            .load_at_head(&OpContext::Workspace {
                name: self.workspace_name().to_owned(),
                workspace_type: self.workspace_type(),
            })
            .await
    }

    /// Loads the repo at the given operation.
    pub async fn load_at(&self, op: &Operation) -> Result<Arc<ReadonlyRepo>, RepoLoaderError> {
        self.repo_loader().load_at(op).await
    }

    /// Locks the working copy and returns a [`LockedWorkspace`] for mutating it.
    pub async fn start_working_copy_mutation(
        &mut self,
    ) -> Result<LockedWorkspace<'_>, WorkingCopyStateError> {
        let locked_wc = self.working_copy.start_mutation().await?;
        Ok(LockedWorkspace {
            base: self,
            locked_wc,
        })
    }

    /// Checks out `commit` in the working copy and records `operation_id` as
    /// the working copy's operation.
    ///
    /// If `old_tree` is given and doesn't match the tree currently recorded
    /// in the working copy, [`CheckoutError::ConcurrentCheckout`] is returned.
    pub async fn check_out(
        &mut self,
        operation_id: OperationId,
        old_tree: Option<&MergedTree>,
        commit: &Commit,
    ) -> Result<CheckoutStats, CheckoutError> {
        let mut locked_ws = self.start_working_copy_mutation().await?;
        // Check if the current working-copy commit has changed on disk compared to what
        // the caller expected. It's safe to check out another commit
        // regardless, but it's probably not what  the caller wanted, so we let
        // them know.
        if let Some(old_tree) = old_tree
            && old_tree.tree_ids_and_labels()
                != locked_ws.locked_wc().old_tree().tree_ids_and_labels()
        {
            return Err(CheckoutError::ConcurrentCheckout);
        }
        let stats = locked_ws.locked_wc().check_out(commit).await?;
        locked_ws
            .finish(operation_id)
            .await
            .map_err(|err| CheckoutError::Other {
                message: "Failed to save the working copy state".to_string(),
                err: err.into(),
            })?;
        Ok(stats)
    }
}

/// A [`Workspace`] whose working copy is locked for mutation.
pub struct LockedWorkspace<'a> {
    base: &'a mut Workspace,
    locked_wc: Box<dyn LockedWorkingCopy>,
}

impl LockedWorkspace<'_> {
    /// Returns the locked working copy.
    pub fn locked_wc(&mut self) -> &mut dyn LockedWorkingCopy {
        self.locked_wc.as_mut()
    }

    /// Saves the working copy state with `operation_id` and releases the lock.
    pub async fn finish(self, operation_id: OperationId) -> Result<(), WorkingCopyStateError> {
        let new_wc = self.locked_wc.finish(operation_id).await?;
        self.base.working_copy = new_wc;
        Ok(())
    }
}

/// Factory for building [`WorkspaceLoader`]s given the workspace root.
pub trait WorkspaceLoaderFactory {
    /// Creates a [`WorkspaceLoader`] for the workspace at `workspace_root`.
    fn create(&self, workspace_root: &Path)
    -> Result<Box<dyn WorkspaceLoader>, WorkspaceLoadError>;
}

/// Returns the factory for the working-copy type used by the workspace.
pub fn get_working_copy_factory<'a>(
    workspace_loader: &dyn WorkspaceLoader,
    working_copy_factories: &'a WorkingCopyFactories,
) -> Result<&'a dyn WorkingCopyFactory, StoreLoadError> {
    let working_copy_type = workspace_loader.get_working_copy_type()?;

    if let Some(factory) = working_copy_factories.get(&working_copy_type) {
        Ok(factory.as_ref())
    } else {
        Err(StoreLoadError::UnsupportedType {
            store: "working copy",
            store_type: working_copy_type.clone(),
        })
    }
}

/// Loader assigned to a specific workspace root that knows how to load a
/// [`Workspace`] object for that path.
pub trait WorkspaceLoader {
    /// Returns the root of the workspace to be loaded.
    fn workspace_root(&self) -> &Path;

    /// Returns the path to the `repo/` directory for this workspace.
    fn repo_path(&self) -> &Path;

    /// Loads the workspace with the provided factories.
    fn load(
        &self,
        user_settings: &UserSettings,
        store_factories: &StoreFactories,
        working_copy_factories: &WorkingCopyFactories,
    ) -> Result<Workspace, WorkspaceLoadError>;

    /// Returns the type identifier of the [`WorkingCopy`] in this workspace.
    fn get_working_copy_type(&self) -> Result<String, StoreLoadError>;

    /// Returns the type identifier of the commit
    /// [`Backend`](jj_core::backend::Backend) for the repository.
    ///
    /// The returned value should match
    /// [`Backend::name`](jj_core::backend::Backend::name). This method is
    /// called eagerly during config resolution, so implementations should
    /// be cheap and avoid loading the repo.
    fn get_commit_backend_type(&self) -> Result<String, StoreLoadError>;
}

/// Creates loaders for workspaces stored in the default on-disk format.
pub struct DefaultWorkspaceLoaderFactory;

impl WorkspaceLoaderFactory for DefaultWorkspaceLoaderFactory {
    fn create(
        &self,
        workspace_root: &Path,
    ) -> Result<Box<dyn WorkspaceLoader>, WorkspaceLoadError> {
        Ok(Box::new(DefaultWorkspaceLoader::new(workspace_root)?))
    }
}

/// Helps create a `Workspace` instance by reading `.jj/repo/` and
/// `.jj/working_copy/` from the file system.
#[derive(Clone, Debug)]
struct DefaultWorkspaceLoader {
    workspace_root: PathBuf,
    repo_path: PathBuf,
    working_copy_state_path: PathBuf,
}

/// Map from working-copy type names to their factories.
pub type WorkingCopyFactories = HashMap<String, Box<dyn WorkingCopyFactory>>;

impl DefaultWorkspaceLoader {
    pub fn new(workspace_root: &Path) -> Result<Self, WorkspaceLoadError> {
        let jj_dir = workspace_root.join(".jj");
        if !jj_dir.is_dir() {
            return Err(WorkspaceLoadError::NoWorkspaceHere(
                workspace_root.to_owned(),
            ));
        }
        let mut repo_dir = jj_dir.join("repo");
        // If .jj/repo is a file, then we interpret its contents as a relative path to
        // the actual repo directory (typically in another workspace).
        if repo_dir.is_file() {
            let buf = fs::read(&repo_dir).context(&repo_dir)?;
            let repo_path =
                file_util::path_from_bytes(&buf).map_err(WorkspaceLoadError::DecodeRepoPath)?;
            repo_dir = file_util::canonicalize(jj_dir.join(repo_path)).context(repo_path)?;
            if !repo_dir.is_dir() {
                return Err(WorkspaceLoadError::RepoDoesNotExist(repo_dir));
            }
        }
        let working_copy_state_path = jj_dir.join("working_copy");
        Ok(Self {
            workspace_root: workspace_root.to_owned(),
            repo_path: repo_dir,
            working_copy_state_path,
        })
    }
}

impl WorkspaceLoader for DefaultWorkspaceLoader {
    fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    fn repo_path(&self) -> &Path {
        &self.repo_path
    }

    fn load(
        &self,
        user_settings: &UserSettings,
        store_factories: &StoreFactories,
        working_copy_factories: &WorkingCopyFactories,
    ) -> Result<Workspace, WorkspaceLoadError> {
        let repo_loader = store_factories.load_repo(user_settings, &self.repo_path)?;
        let workspace_type = if let Some(workspace_metadata) = repo_loader
            .workspace_store()
            .get_workspace_metadata_by_workspace_path(&self.workspace_root)?
        {
            workspace_metadata.workspace_type()
        } else {
            // For now we assume regular workspaces if we cannot find the
            // workspace in the WorkspaceStore.
            WorkspaceType::Regular
        };
        let working_copy_factory = get_working_copy_factory(self, working_copy_factories)?;
        let working_copy = working_copy_factory.load_working_copy(
            repo_loader.store().clone(),
            self.workspace_root.clone(),
            self.working_copy_state_path.clone(),
            user_settings,
        )?;
        let workspace = Workspace::new(
            &self.workspace_root,
            self.repo_path.clone(),
            workspace_type,
            working_copy,
            repo_loader,
        )?;
        Ok(workspace)
    }

    fn get_working_copy_type(&self) -> Result<String, StoreLoadError> {
        read_store_type("working copy", self.working_copy_state_path.join("type"))
    }

    fn get_commit_backend_type(&self) -> Result<String, StoreLoadError> {
        read_store_type("commit", self.repo_path.join("store").join("type"))
    }
}

/// Whether the working copy is stale or not.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkingCopyFreshness {
    /// The working copy isn't stale, and no need to reload the repo.
    Fresh,
    /// The working copy was updated since we loaded the repo. The repo must be
    /// reloaded at the working copy's operation.
    Updated(Box<Operation>),
    /// The working copy is behind the latest operation.
    WorkingCopyStale,
    /// The working copy is a sibling of the latest operation.
    SiblingOperation,
}

impl WorkingCopyFreshness {
    /// Determine the freshness of the provided working copy relative to the
    /// target commit.
    #[instrument(skip_all)]
    pub async fn check_stale(
        locked_wc: &dyn LockedWorkingCopy,
        wc_commit: &Commit,
        repo: &ReadonlyRepo,
    ) -> Result<Self, OpStoreError> {
        // Check if the working copy's operation matches the repo's operation
        if locked_wc.old_operation_id() == repo.op_id() {
            // The working copy isn't stale, and no need to reload the repo.
            Ok(Self::Fresh)
        } else {
            let wc_operation = repo
                .loader()
                .load_operation(locked_wc.old_operation_id())
                .await?;
            let repo_operation = repo.operation();
            let ancestor_ops =
                op_walk::closest_common_ancestors([wc_operation.clone()], [repo_operation.clone()])
                    .await?;
            // TODO: test all operations instead of using only a single common operation
            let ancestor_op = ancestor_ops.into_iter().next().unwrap();
            if ancestor_op.id() == repo_operation.id() {
                // The working copy was updated since we loaded the repo. The repo must be
                // reloaded at the working copy's operation.
                Ok(Self::Updated(Box::new(wc_operation)))
            } else if ancestor_op.id() == wc_operation.id() {
                // The working copy was not updated when some repo operation committed,
                // meaning that it's stale compared to the repo view.
                if locked_wc.old_tree().tree_ids_and_labels()
                    == wc_commit.tree().tree_ids_and_labels()
                {
                    // The working copy doesn't require any changes
                    Ok(Self::Fresh)
                } else {
                    Ok(Self::WorkingCopyStale)
                }
            } else {
                Ok(Self::SiblingOperation)
            }
        }
    }
}

/// An error while recovering a stale working copy.
#[derive(Debug, Error)]
pub enum RecoverWorkspaceError {
    /// Backend error.
    #[error(transparent)]
    Backend(#[from] BackendError),
    /// Error during checkout.
    #[error(transparent)]
    Reset(#[from] ResetError),
    /// Checkout attempted to modify the root commit.
    #[error(transparent)]
    RewriteRootCommit(#[from] RewriteRootCommit),
    /// Error during transaction.
    #[error(transparent)]
    TransactionCommit(#[from] TransactionCommitError),
    /// Working copy commit is missing.
    #[error(r#""{}" doesn't have a working-copy commit"#, .0.as_symbol())]
    WorkspaceMissingWorkingCopy(WorkspaceNameBuf),
}

/// Recover this workspace to its last known checkout.
pub async fn create_and_check_out_recovery_commit(
    locked_wc: &mut dyn LockedWorkingCopy,
    repo: &Arc<ReadonlyRepo>,
    workspace_name: WorkspaceNameBuf,
    description: &str,
) -> Result<(Arc<ReadonlyRepo>, Commit), RecoverWorkspaceError> {
    let mut tx = repo.start_transaction();
    tx.set_workspace_name(&workspace_name);
    let repo_mut = tx.repo_mut();

    let commit_id = repo
        .view()
        .get_wc_commit_id(&workspace_name)
        .ok_or_else(|| {
            RecoverWorkspaceError::WorkspaceMissingWorkingCopy(workspace_name.clone())
        })?;
    let commit = repo.store().get_commit_async(commit_id).await?;
    let new_commit = repo_mut
        .new_commit(vec![commit_id.clone()], commit.tree())
        .set_description(description)
        .write()
        .await?;
    repo_mut.set_wc_commit(workspace_name, new_commit.id().clone())?;

    let repo = tx.commit("recovery commit").await?;
    locked_wc.recover(&new_commit).await?;

    Ok((repo, new_commit))
}
