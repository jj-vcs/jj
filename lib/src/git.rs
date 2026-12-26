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

//! Git interoperability functions.
//!
//! # Reference handling
//!
//! * `jj git import` applies the diff between the backing Git repo and jj's
//!   `git_refs`, and updates jj's `remotes` view.
//! * `jj git export` copies jj's `remotes` view back to the Git repo. If a ref
//!   in the Git repo has been updated since the last import, the ref isn't
//!   exported.
//! * `jj op restore` never rolls back `git_refs`. This means the restored state
//!   can be exported to Git but not re-imported.

use std::borrow::Borrow;
use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::HashSet;
use std::default::Default;
use std::ffi::OsString;
use std::fs::File;
use std::iter;
use std::num::NonZeroU32;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use bstr::BStr;
use bstr::BString;
use futures::StreamExt as _;
use futures::TryStreamExt as _;
use futures::stream;
use gix::refspec::Instruction;
use itertools::Itertools as _;
use jj_config::config::ConfigGetError;
use jj_config::settings::UserSettings;
use jj_core::backend::BackendError;
use jj_core::backend::ChangeId;
use jj_core::backend::CommitId;
use jj_core::backend::TreeValue;
use jj_core::commit::Commit;
use jj_core::index::IndexError;
use jj_core::matchers::EverythingMatcher;
use jj_core::merge::Diff;
use jj_core::merged_tree::MergedTree;
use jj_core::merged_tree::TreeDiffEntry;
use jj_core::object_id::ObjectId as _;
use jj_core::op_store::ABSENT_REF_TARGET;
use jj_core::op_store::ABSENT_REMOTE_REF;
use jj_core::op_store::RefTarget;
use jj_core::op_store::RefTargetOptionExt as _;
use jj_core::op_store::RemoteRef;
use jj_core::op_store::RemoteRefState;
use jj_core::ref_name::GitRefName;
use jj_core::ref_name::GitRefNameBuf;
pub use jj_core::ref_name::REMOTE_NAME_FOR_LOCAL_GIT_REPO;
use jj_core::ref_name::RefName;
use jj_core::ref_name::RefNameBuf;
use jj_core::ref_name::RemoteName;
use jj_core::ref_name::RemoteNameBuf;
use jj_core::ref_name::RemoteRefSymbol;
use jj_core::ref_name::RemoteRefSymbolBuf;
use jj_core::ref_name::WorkspaceName;
use jj_core::repo_path::RepoPath;
use jj_core::revset_backend::RevsetEvaluationError;
use jj_core::revset_backend::RevsetStreamExt as _;
use jj_core::store::Store;
use jj_core::str_util::StringExpression;
use jj_core::str_util::StringMatcher;
use jj_core::str_util::StringPattern;
use jj_core::view::View;
use jj_git_backend::git_backend::GitBackend;
use jj_git_backend::git_backend::GitRepoAtWorkdirError;
use jj_local_util::file_util::IoResultExt as _;
use jj_local_util::file_util::PathError;
use jj_local_util::file_util::is_empty_dir;
use tempfile::TempDir;
use thiserror::Error;

use crate::git_subprocess::GitFetchStatus;
pub use crate::git_subprocess::GitProgress;
pub use crate::git_subprocess::GitSidebandLineTerminator;
pub use crate::git_subprocess::GitSubprocessCallback;
use crate::git_subprocess::GitSubprocessContext;
use crate::git_subprocess::GitSubprocessError;
use crate::repo::MutableRepo;
use crate::repo::Repo;
use crate::revset::ResolvedRevsetExpression;
use crate::revset::RevsetExpression;

/// Git ref prefix that would conflict with the reserved "git" remote.
pub const RESERVED_REMOTE_REF_NAMESPACE: &str = "refs/remotes/git/";
/// Git ref prefix where remote bookmarks are stored.
const REMOTE_BOOKMARK_REF_NAMESPACE: &str = "refs/remotes/";
/// Git ref prefix where remote refs will be temporarily fetched.
const FETCH_BOOKMARK_REF_NAMESPACE: &str = "refs/jj/remote-bookmarks/";
/// Git ref prefix where remote tags will be temporarily fetched.
const REMOTE_TAG_REF_NAMESPACE: &str = "refs/jj/remote-tags/";
/// Git ref prefix for one-off raw ref fetches.
const TEMPORARY_FETCH_REF_NAMESPACE: &str = "refs/jj/fetch/";
/// Ref name used as a placeholder to unset HEAD without a commit.
///
/// This is not a normal branch ref, and is deliberately left unborn: HEAD is
/// pointed at it symbolically while the ref itself is kept nonexistent. That
/// is how jj represents "HEAD has no commit yet".
const UNBORN_ROOT_REF_NAME: &str = "refs/jj/root";
/// Dummy file to be added to the index to indicate that the user is editing a
/// commit with a conflict that isn't represented in the Git index.
const INDEX_DUMMY_CONFLICT_FILE: &str = ".jj-do-not-resolve-this-conflict";

/// Git-related settings.
#[derive(Clone, Debug)]
pub struct GitSettings {
    /// Whether to abandon commits that became unreachable in Git.
    pub abandon_unreachable_commits: bool,
    /// Path to the `git` executable.
    pub executable_path: PathBuf,
    /// Whether to generate synthetic predecessors for fetched/imported commits.
    pub record_synthetic_predecessors: bool,
    /// Whether to store the change ID in a header of Git commit objects.
    pub write_change_id_header: bool,
}

impl GitSettings {
    /// Loads the Git settings from the user settings.
    pub fn from_settings(settings: &UserSettings) -> Result<Self, ConfigGetError> {
        Ok(Self {
            abandon_unreachable_commits: settings.get_bool("git.abandon-unreachable-commits")?,
            executable_path: settings.get("git.executable-path")?,
            record_synthetic_predecessors: settings
                .get_bool("git.record-synthetic-predecessors")?,
            write_change_id_header: settings.get("git.write-change-id-header")?,
        })
    }

    /// Returns options for spawning a Git subprocess with these settings.
    pub fn to_subprocess_options(&self) -> GitSubprocessOptions {
        GitSubprocessOptions {
            executable_path: self.executable_path.clone(),
            environment: HashMap::new(),
        }
    }
}

/// Configuration for a Git subprocess.
#[derive(Clone, Debug)]
pub struct GitSubprocessOptions {
    /// Path to the `git` executable.
    pub executable_path: PathBuf,
    /// Used by consumers of jj-lib to set environment variables like
    /// GIT_ASKPASS (for authentication callbacks) or GIT_TRACE (for debugging).
    /// Setting per-subcommand environment variables avoids the need for unsafe
    /// code and process-wide state.
    pub environment: HashMap<OsString, OsString>,
}

impl GitSubprocessOptions {
    /// Loads the subprocess options from the user settings.
    pub fn from_settings(settings: &UserSettings) -> Result<Self, ConfigGetError> {
        Ok(Self {
            executable_path: settings.get("git.executable-path")?,
            environment: HashMap::new(),
        })
    }
}

/// Error indicating that a Git remote name is not usable by jj.
#[derive(Debug, Error)]
pub enum GitRemoteNameError {
    /// The name is reserved for the backing Git repo.
    #[error(
        "Git remote named '{name}' is reserved for local Git repository",
        name = REMOTE_NAME_FOR_LOCAL_GIT_REPO.as_symbol()
    )]
    ReservedForLocalGitRepo,
    /// The name contains a slash.
    #[error("Git remotes with slashes are incompatible with jj: {}", .0.as_symbol())]
    WithSlash(RemoteNameBuf),
    /// The name is not a valid Git remote name.
    #[error("Invalid Git remote name")]
    InvalidName(#[from] gix::Error),
}

fn validate_remote_name(name: &RemoteName) -> Result<(), GitRemoteNameError> {
    gix::remote::name::validated(name.as_str())?;
    if name == REMOTE_NAME_FOR_LOCAL_GIT_REPO {
        Err(GitRemoteNameError::ReservedForLocalGitRepo)
    } else if name.as_str().contains('/') {
        Err(GitRemoteNameError::WithSlash(name.to_owned()))
    } else {
        Ok(())
    }
}

/// Converts [`CommitId`] of valid length to [`gix::oid`].
fn oid_from_commit_id(id: &CommitId) -> &gix::oid {
    gix::oid::from_bytes_unchecked(id.as_bytes())
}

/// Converts [`CommitId`] of valid length to [`gix::ObjectId`].
fn owned_oid_from_commit_id(id: &CommitId) -> gix::ObjectId {
    gix::ObjectId::from_bytes_or_panic(id.as_bytes())
}

/// Type of Git ref to be imported or exported.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum GitRefKind {
    /// Bookmark (`refs/heads/` in the local repo, `refs/remotes/` for remotes).
    Bookmark,
    /// Tag (`refs/tags/`).
    Tag,
}

/// Stats from a git push
#[derive(Debug, Default)]
pub struct GitPushStats {
    /// reference accepted by the remote
    pub pushed: Vec<GitRefNameBuf>,
    /// rejected reference, due to lease failure, with an optional reason
    pub rejected: Vec<(GitRefNameBuf, Option<String>)>,
    /// reference rejected by the remote, with an optional reason
    pub remote_rejected: Vec<(GitRefNameBuf, Option<String>)>,
}

impl GitPushStats {
    /// Returns true if no refs were rejected.
    pub fn all_ok(&self) -> bool {
        self.rejected.is_empty() && self.remote_rejected.is_empty()
    }
}

/// Newtype to look up `HashMap` entry by key of shorter lifetime.
///
/// https://users.rust-lang.org/t/unexpected-lifetime-issue-with-hashmap-remove/113961/6
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct RemoteRefKey<'a>(RemoteRefSymbol<'a>);

impl<'a: 'b, 'b> Borrow<RemoteRefSymbol<'b>> for RemoteRefKey<'a> {
    fn borrow(&self) -> &RemoteRefSymbol<'b> {
        &self.0
    }
}

/// Representation of a Git refspec
///
/// It is often the case that we need only parts of the refspec,
/// Passing strings around and repeatedly parsing them is sub-optimal, confusing
/// and error prone
#[derive(Debug, Hash, PartialEq, Eq)]
pub(crate) struct RefSpec {
    forced: bool,
    // Source and destination may be fully-qualified ref name, glob pattern, or
    // object ID. The GitRefNameBuf type shouldn't be used.
    source: Option<String>,
    destination: String,
}

impl RefSpec {
    fn forced(source: impl Into<String>, destination: impl Into<String>) -> Self {
        Self {
            forced: true,
            source: Some(source.into()),
            destination: destination.into(),
        }
    }

    fn delete(destination: impl Into<String>) -> Self {
        // We don't force push on branch deletion
        Self {
            forced: false,
            source: None,
            destination: destination.into(),
        }
    }

    pub(crate) fn to_git_format(&self) -> String {
        format!(
            "{}{}",
            if self.forced { "+" } else { "" },
            self.to_git_format_not_forced()
        )
    }

    /// Format git refspec without the leading force flag '+'
    ///
    /// When independently setting --force-with-lease, having the
    /// leading flag overrides the lease, so we need to print it
    /// without it
    pub(crate) fn to_git_format_not_forced(&self) -> String {
        if let Some(s) = &self.source {
            format!("{}:{}", s, self.destination)
        } else {
            format!(":{}", self.destination)
        }
    }
}

/// Representation of a negative Git refspec
#[derive(Debug)]
#[repr(transparent)]
pub(crate) struct NegativeRefSpec {
    source: String,
}

impl NegativeRefSpec {
    fn new(source: impl Into<String>) -> Self {
        Self {
            source: source.into(),
        }
    }

    pub(crate) fn to_git_format(&self) -> String {
        format!("^{}", self.source)
    }
}

/// Helper struct that matches a refspec with its expected location in the
/// remote it's being pushed to
pub(crate) struct RefToPush<'a> {
    pub(crate) refspec: &'a RefSpec,
    pub(crate) expected_location: Option<&'a gix::oid>,
}

impl<'a> RefToPush<'a> {
    fn new(
        refspec: &'a RefSpec,
        expected_locations: &'a HashMap<&GitRefName, Option<&gix::oid>>,
    ) -> Self {
        let expected_location = *expected_locations
            .get(GitRefName::new(&refspec.destination))
            .expect(
                "The refspecs and the expected locations were both constructed from the same \
                 source of truth. This means the lookup should always work.",
            );

        Self {
            refspec,
            expected_location,
        }
    }

    pub(crate) fn to_git_lease(&self) -> String {
        format!(
            "{}:{}",
            self.refspec.destination,
            self.expected_location
                .map(|x| x.to_string())
                .as_deref()
                .unwrap_or("")
        )
    }
}

/// Translates Git ref name to jj's `name@remote` symbol. Returns `None` if the
/// ref cannot be represented in jj.
pub fn parse_git_ref(full_name: &GitRefName) -> Option<(GitRefKind, RemoteRefSymbol<'_>)> {
    if let Some(name) = full_name.as_str().strip_prefix("refs/heads/") {
        // Git CLI says 'HEAD' is not a valid branch name
        if name == "HEAD" {
            return None;
        }
        let name = RefName::new(name);
        let remote = REMOTE_NAME_FOR_LOCAL_GIT_REPO;
        Some((GitRefKind::Bookmark, RemoteRefSymbol { name, remote }))
    } else if let Some(remote_and_name) = full_name
        .as_str()
        .strip_prefix(REMOTE_BOOKMARK_REF_NAMESPACE)
    {
        let (remote, name) = remote_and_name.split_once('/')?;
        // "refs/remotes/origin/HEAD" isn't a real remote-tracking branch
        if remote == REMOTE_NAME_FOR_LOCAL_GIT_REPO || name == "HEAD" {
            return None;
        }
        let name = RefName::new(name);
        let remote = RemoteName::new(remote);
        Some((GitRefKind::Bookmark, RemoteRefSymbol { name, remote }))
    } else if let Some(name) = full_name.as_str().strip_prefix("refs/tags/") {
        let name = RefName::new(name);
        let remote = REMOTE_NAME_FOR_LOCAL_GIT_REPO;
        Some((GitRefKind::Tag, RemoteRefSymbol { name, remote }))
    } else {
        None
    }
}

fn parse_fetched_ref(full_name: &GitRefName) -> Option<(GitRefKind, RemoteRefSymbol<'_>)> {
    let (kind, remote_and_name) = [
        (GitRefKind::Bookmark, FETCH_BOOKMARK_REF_NAMESPACE),
        (GitRefKind::Tag, REMOTE_TAG_REF_NAMESPACE),
    ]
    .into_iter()
    .find_map(|(kind, prefix)| Some((kind, full_name.as_str().strip_prefix(prefix)?)))?;
    let (remote, name) = remote_and_name.split_once('/')?;
    if remote == REMOTE_NAME_FOR_LOCAL_GIT_REPO {
        return None;
    }
    let name = RefName::new(name);
    let remote = RemoteName::new(remote);
    Some((kind, RemoteRefSymbol { name, remote }))
}

fn to_git_ref_name(kind: GitRefKind, symbol: RemoteRefSymbol<'_>) -> Option<GitRefNameBuf> {
    let RemoteRefSymbol { name, remote } = symbol;
    let name = name.as_str();
    let remote = remote.as_str();
    if name.is_empty() || remote.is_empty() {
        return None;
    }
    match kind {
        GitRefKind::Bookmark => {
            if name == "HEAD" {
                return None;
            }
            if remote == REMOTE_NAME_FOR_LOCAL_GIT_REPO {
                Some(format!("refs/heads/{name}").into())
            } else {
                Some(format!("{REMOTE_BOOKMARK_REF_NAMESPACE}{remote}/{name}").into())
            }
        }
        GitRefKind::Tag => {
            // Only local tags are mapped. Remote tags don't exist in Git world.
            (remote == REMOTE_NAME_FOR_LOCAL_GIT_REPO).then(|| format!("refs/tags/{name}").into())
        }
    }
}

fn to_git_or_remote_tag_ref_name(symbol: RemoteRefSymbol<'_>) -> GitRefNameBuf {
    let RemoteRefSymbol { name, remote } = symbol;
    let name = name.as_str();
    let remote = remote.as_str();
    if remote == REMOTE_NAME_FOR_LOCAL_GIT_REPO {
        format!("refs/tags/{name}").into()
    } else {
        format!("{REMOTE_TAG_REF_NAMESPACE}{remote}/{name}").into()
    }
}

/// Error indicating that the repo is not backed by a [`GitBackend`].
#[derive(Debug, Error)]
#[error("The repo is not backed by a Git repo")]
pub struct UnexpectedGitBackendError;

/// Returns the underlying `GitBackend` implementation.
pub fn get_git_backend(store: &Store) -> Result<&GitBackend, UnexpectedGitBackendError> {
    store.backend_impl().ok_or(UnexpectedGitBackendError)
}

/// Returns new thread-local instance to access to the underlying Git repo.
pub fn get_git_repo(store: &Store) -> Result<gix::Repository, UnexpectedGitBackendError> {
    get_git_backend(store).map(|backend| backend.git_repo())
}

/// Checks if `git_ref` points to a Git commit object, and returns its id.
///
/// If the ref points to the previously `known_commit_oid` (i.e. unchanged),
/// this should be faster than `git_ref.into_fully_peeled_id()`.
fn resolve_git_ref_to_commit_id(
    git_ref: &gix::Reference,
    known_commit_oid: Option<&gix::oid>,
) -> Option<gix::ObjectId> {
    let mut peeling_ref = Cow::Borrowed(git_ref);

    // Try fast path if we have a candidate id which is known to be a commit object.
    if let Some(known_oid) = known_commit_oid {
        let raw_ref = git_ref.inner();
        if let Some(oid) = raw_ref.target.try_id()
            && oid == known_oid
        {
            return Some(oid.to_owned());
        }
        if let Some(oid) = raw_ref.peeled
            && oid == known_oid
        {
            // Perhaps an annotated tag stored in packed-refs file, and pointing to the
            // already known target commit.
            return Some(oid);
        }
        // A tag (according to ref name.) Try to peel one more level. This is slightly
        // faster than recurse into into_fully_peeled_id(). If we recorded a tag oid, we
        // could skip this at all.
        if raw_ref.peeled.is_none() && git_ref.name().as_bstr().starts_with(b"refs/tags/") {
            let maybe_tag = git_ref
                .try_id()
                .and_then(|id| id.object().ok())
                .and_then(|object| object.try_into_tag().ok());
            if let Some(oid) = maybe_tag.as_ref().and_then(|tag| tag.target_id().ok()) {
                let oid = oid.detach();
                if oid == known_oid {
                    // An annotated tag pointing to the already known target commit.
                    return Some(oid);
                }
                // Unknown id. Recurse from the current state. A tag may point to
                // non-commit object.
                peeling_ref.to_mut().inner_mut().target = gix::refs::Target::Object(oid);
            }
        }
    }

    // Alternatively, we might want to inline the first half of the peeling
    // loop. into_fully_peeled_id() looks up the target object to see if it's
    // a tag or not, and we need to check if it's a commit object.
    let peeled_id = peeling_ref.into_owned().into_fully_peeled_id().ok()?;
    let is_commit = peeled_id
        .object()
        .is_ok_and(|object| object.kind.is_commit());
    is_commit.then_some(peeled_id.detach())
}

/// Error from importing Git refs.
#[derive(Error, Debug)]
pub enum GitImportError {
    /// Failed to read the commit pointed to by Git HEAD.
    #[error("Failed to read Git HEAD target commit {id}")]
    MissingHeadTarget {
        /// ID of the commit Git HEAD points to.
        id: CommitId,
        /// Underlying error.
        #[source]
        err: BackendError,
    },
    /// Failed to read an ancestor of an imported ref.
    #[error("Ancestor of Git ref {symbol} is missing")]
    MissingRefAncestor {
        /// Ref whose ancestor is missing.
        symbol: RemoteRefSymbolBuf,
        /// Underlying error.
        #[source]
        err: BackendError,
    },
    /// Error from the commit backend.
    #[error(transparent)]
    Backend(#[from] BackendError),
    /// Error from the commit index.
    #[error(transparent)]
    Index(#[from] IndexError),
    /// Error from evaluating a revset.
    #[error(transparent)]
    RevsetEvaluation(#[from] RevsetEvaluationError),
    /// Error from the Git repo.
    #[error(transparent)]
    Git(#[from] gix::Error),
    /// Error opening the worktree repository.
    #[error(transparent)]
    GitRepoAtWorkdir(#[from] GitRepoAtWorkdirError),
    /// The repo is not backed by a [`GitBackend`].
    #[error(transparent)]
    UnexpectedBackend(#[from] UnexpectedGitBackendError),
}

/// Options for [`import_refs()`].
#[derive(Debug)]
pub struct GitImportOptions {
    /// Whether to abandon commits that became unreachable in Git.
    pub abandon_unreachable_commits: bool,
    /// Whether to generate synthetic predecessors for imported commits.
    pub record_synthetic_predecessors: bool,
    /// Per-remote patterns whether to track bookmarks automatically.
    pub remote_auto_track_bookmarks: HashMap<RemoteNameBuf, StringMatcher>,
}

/// Update of a remote ref imported from Git.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitImportRefUpdate {
    /// Remote ref that was updated.
    pub symbol: RemoteRefSymbolBuf,
    /// Remote ref before the update.
    pub old_remote_ref: RemoteRef,
    /// New target of the remote ref.
    pub new_target: RefTarget,
}

impl GitImportRefUpdate {
    /// Creates a new update.
    pub fn new(
        symbol: RemoteRefSymbolBuf,
        old_remote_ref: RemoteRef,
        new_target: RefTarget,
    ) -> Self {
        Self {
            symbol,
            old_remote_ref,
            new_target,
        }
    }
}

/// Describes changes made by `import_refs()` or `fetch()`.
#[derive(Clone, Debug, Eq, PartialEq, Default)]
pub struct GitImportStats {
    /// Commits that are no longer reachable nor rewritten to the new commits.
    pub abandoned_commits: Vec<Commit>,
    /// Commits that have been rewritten to the new commits.
    pub rewritten_commit_ids: HashSet<CommitId>,
    /// Remote bookmark updates to be merged in to the local bookmarks, sorted
    /// by `symbol`.
    pub changed_remote_bookmarks: Vec<GitImportRefUpdate>,
    /// Remote tag updates to be merged in to the local tags, sorted by
    /// `symbol`.
    pub changed_remote_tags: Vec<GitImportRefUpdate>,
    /// Git ref names that couldn't be imported, sorted by name.
    ///
    /// This list doesn't include refs that are supposed to be ignored, such as
    /// refs pointing to non-commit objects.
    pub failed_ref_names: Vec<BString>,
}

#[derive(Debug)]
struct RefsToImport {
    /// Git ref `(full_name, new_target)`s to be copied to the view, sorted by
    /// `full_name`.
    changed_git_refs: Vec<(GitRefNameBuf, RefTarget)>,
    /// Remote bookmark updates to be merged in to the local bookmarks, sorted
    /// by `symbol`.
    changed_remote_bookmarks: Vec<GitImportRefUpdate>,
    /// Remote tag updates to be merged in to the local tags, sorted by
    /// `symbol`.
    changed_remote_tags: Vec<GitImportRefUpdate>,
    /// Git ref names that couldn't be imported, sorted by name.
    failed_ref_names: Vec<BString>,
}

/// Reflect changes made in the underlying Git repo in the Jujutsu repo.
///
/// This function detects conflicts (if both Git and jj modified a bookmark) and
/// records them in jj's view.
pub async fn import_refs(
    mut_repo: &mut MutableRepo,
    options: &GitImportOptions,
) -> Result<GitImportStats, GitImportError> {
    import_some_refs(mut_repo, options, |_, _| true).await
}

/// Reflect changes made in the underlying Git repo in the Jujutsu repo.
///
/// Only bookmarks and tags whose remote symbol pass the filter will be
/// considered for addition, update, or deletion.
pub async fn import_some_refs(
    mut_repo: &mut MutableRepo,
    options: &GitImportOptions,
    git_ref_filter: impl Fn(GitRefKind, RemoteRefSymbol<'_>) -> bool,
) -> Result<GitImportStats, GitImportError> {
    let git_repo = get_git_repo(mut_repo.store())?;

    // Allocate views for new remotes configured externally. There may be
    // remotes with no refs, but the user might still want to "track" absent
    // remote refs.
    for remote_name in iter_remote_names(&git_repo) {
        mut_repo.ensure_remote(&remote_name);
    }

    // Exclude real remote tags, which should never be updated by Git.
    let refs_to_import = diff_refs_to_import(mut_repo.view(), &git_repo, git_ref_filter)?;
    import_refs_inner(mut_repo, refs_to_import, options).await
}

async fn import_refs_inner(
    mut_repo: &mut MutableRepo,
    refs_to_import: RefsToImport,
    options: &GitImportOptions,
) -> Result<GitImportStats, GitImportError> {
    let store = mut_repo.store();
    let git_backend = get_git_backend(store).expect("backend type should have been tested");

    let RefsToImport {
        changed_git_refs,
        changed_remote_bookmarks,
        changed_remote_tags,
        failed_ref_names,
    } = refs_to_import;

    let iter_changed_refs = || itertools::chain(&changed_remote_bookmarks, &changed_remote_tags);
    // List of changed old/new ref heads, which may include duplicates.
    let (old_referenced_heads, new_referenced_heads) = {
        let mut old_heads = Vec::new();
        let mut new_heads = Vec::new();
        for update in iter_changed_refs() {
            old_heads.extend(update.old_remote_ref.target.present_adds().cloned());
            new_heads.extend(update.new_target.present_adds().cloned());
        }
        (old_heads, new_heads)
    };
    let old_visible_heads = mut_repo.view().heads().iter().cloned().collect_vec();

    // Bulk-import all reachable Git commits to the backend to reduce overhead
    // of table merging and ref updates.
    //
    // changed_git_refs aren't respected because changed_remote_bookmarks/tags
    // should include all heads that will become reachable in jj.
    let index = mut_repo.index();
    let missing_head_ids: Vec<&CommitId> = stream::iter(&new_referenced_heads)
        .map(async move |id| (id, index.has_id(id).await))
        .buffered(mut_repo.store().concurrency())
        .filter_map(async move |m| match m {
            (id, Ok(false)) => Some(Ok(id)),
            (_, Ok(true)) => None,
            (_, Err(err)) => Some(Err(GitImportError::Index(err))),
        })
        .try_collect()
        .await?;
    let heads_imported = git_backend.import_head_commits(missing_head_ids).is_ok();

    // Import new remote heads
    let mut head_commits = Vec::new();
    let get_commit = async |id: &CommitId, symbol: &RemoteRefSymbolBuf| {
        let missing_ref_err = |err| GitImportError::MissingRefAncestor {
            symbol: symbol.clone(),
            err,
        };
        // If bulk-import failed, try again to find bad head or ref.
        if !heads_imported && !index.has_id(id).await? {
            git_backend
                .import_head_commits([id])
                .map_err(missing_ref_err)?;
        }
        store.get_commit_async(id).await.map_err(missing_ref_err)
    };
    // Uses iter_changed_refs() instead of new_referenced_heads to report error
    // with ref name.
    for update in iter_changed_refs() {
        for id in update.new_target.present_adds() {
            let commit = get_commit(id, &update.symbol).await?;
            head_commits.push(commit);
        }
    }
    // It's unlikely the imported commits were missing, but I/O-related error
    // can still occur.
    let imported_commits = mut_repo.index_commits(&head_commits).await?;
    mut_repo.add_heads(&head_commits).await?;

    // Apply the change that happened in git since last time we imported refs.
    for (full_name, new_target) in changed_git_refs {
        mut_repo.set_git_ref_target(&full_name, new_target);
    }
    for update in &changed_remote_bookmarks {
        let symbol = update.symbol.as_ref();
        let base_target = update.old_remote_ref.tracked_target();
        let new_remote_ref = RemoteRef {
            target: update.new_target.clone(),
            state: if update.old_remote_ref != ABSENT_REMOTE_REF {
                update.old_remote_ref.state
            } else {
                default_remote_ref_state_for(GitRefKind::Bookmark, symbol, options)
            },
        };
        if new_remote_ref.is_tracked() {
            mut_repo
                .merge_local_bookmark(symbol.name, base_target, &new_remote_ref.target)
                .await?;
        }
        // Remote-tracking branch is the last known state of the branch in the remote.
        // It shouldn't diverge even if we had inconsistent view.
        mut_repo.set_remote_bookmark(symbol, new_remote_ref);
    }
    for update in &changed_remote_tags {
        let symbol = update.symbol.as_ref();
        let base_target = update.old_remote_ref.tracked_target();
        let new_remote_ref = RemoteRef {
            target: update.new_target.clone(),
            state: if update.old_remote_ref != ABSENT_REMOTE_REF {
                update.old_remote_ref.state
            } else {
                default_remote_ref_state_for(GitRefKind::Tag, symbol, options)
            },
        };
        if new_remote_ref.is_tracked() {
            mut_repo
                .merge_local_tag(symbol.name, base_target, &new_remote_ref.target)
                .await?;
        }
        // Remote-tracking tag is the last known state of the tag in the remote.
        // It shouldn't diverge even if we had inconsistent view.
        mut_repo.set_remote_tag(symbol, new_remote_ref);
    }

    let any_old_referenced = !old_referenced_heads.is_empty();
    let any_new_referenced = !new_referenced_heads.is_empty();
    let old_visible_heads = RevsetExpression::commits(old_visible_heads);
    let old_referenced_heads = RevsetExpression::commits(old_referenced_heads);
    let new_referenced_heads = RevsetExpression::commits(new_referenced_heads);
    let mut abandoned_commits = if options.abandon_unreachable_commits && any_old_referenced {
        abandon_unreachable_commits(mut_repo, &old_referenced_heads).await?
    } else {
        vec![]
    };
    let rewritten_commit_ids = if options.record_synthetic_predecessors && any_new_referenced {
        record_synthetic_predecessors(
            mut_repo,
            &old_visible_heads,
            Diff::new(&old_referenced_heads, &new_referenced_heads),
            &imported_commits,
            // TODO: Maybe enable rewriting unconditionally? This should be more
            // reliable than reachability-based heuristic.
            options.abandon_unreachable_commits,
        )
        .await?
    } else {
        HashSet::new()
    };
    abandoned_commits.retain(|commit| !rewritten_commit_ids.contains(commit.id()));
    let stats = GitImportStats {
        abandoned_commits,
        rewritten_commit_ids,
        changed_remote_bookmarks,
        changed_remote_tags,
        failed_ref_names,
    };
    Ok(stats)
}

/// Imports a single commit from the underlying Git repo into the Jujutsu repo.
pub async fn import_commit(
    mut_repo: &mut MutableRepo,
    commit_id: CommitId,
) -> Result<Commit, GitImportError> {
    let store = mut_repo.store();
    let git_backend = get_git_backend(store)?;
    let index = mut_repo.index();
    if !index.has_id(&commit_id).await? {
        git_backend.import_head_commits([&commit_id])?;
    }
    let commit = store.get_commit_async(&commit_id).await?;
    mut_repo.add_head(&commit).await?;
    Ok(commit)
}

/// Finds commits that used to be reachable in git that no longer are reachable.
/// Those commits will be recorded as abandoned in the `MutableRepo`.
async fn abandon_unreachable_commits(
    mut_repo: &mut MutableRepo,
    hidable_git_heads: &Arc<ResolvedRevsetExpression>,
) -> Result<Vec<Commit>, GitImportError> {
    let pinned_expression = RevsetExpression::union_all(&[
        // Local refs are usually visible, no need to filter out hidden
        RevsetExpression::commits(pinned_commit_ids(mut_repo.view())),
        RevsetExpression::commits(remotely_pinned_commit_ids(mut_repo.view()))
            // Hidden remote refs should not contribute to pinning
            .intersection(&RevsetExpression::visible_heads().ancestors()),
        RevsetExpression::root(),
    ]);
    let abandoned_expression = pinned_expression
        .range(hidable_git_heads)
        // Don't include already-abandoned commits in GitImportStats
        .intersection(&RevsetExpression::visible_heads().ancestors());
    let abandoned_commits: Vec<_> = abandoned_expression
        .evaluate(mut_repo)?
        .stream()
        .commits(mut_repo.store())
        .try_collect()
        .await?;
    for commit in &abandoned_commits {
        mut_repo.record_abandoned_commit(commit);
    }
    Ok(abandoned_commits)
}

/// Deduces predecessors of `old_visible_heads..new_referenced_heads` based on
/// change IDs, records synthetic predecessors, and updates parent mappings.
///
/// The `imported_commits` should exclude any pre-existing commits, including
/// those that were previously hidden.
///
/// Returns old commit IDs that have been mapped to the new commits.
async fn record_synthetic_predecessors(
    mut_repo: &mut MutableRepo,
    old_visible_heads: &Arc<ResolvedRevsetExpression>,
    Diff {
        before: old_referenced_heads,
        after: new_referenced_heads,
    }: Diff<&Arc<ResolvedRevsetExpression>>,
    imported_commits: &[Commit],
    rewrite_commits: bool,
) -> Result<HashSet<CommitId>, GitImportError> {
    let build_change_to_commit_ids_map = async |expr: Arc<ResolvedRevsetExpression>| {
        let mut change_to_commit_ids: HashMap<ChangeId, Vec<CommitId>> = HashMap::new();
        let mut stream = expr.evaluate(mut_repo)?.commit_change_ids();
        while let Some((commit_id, change_id)) = stream.try_next().await? {
            let commit_ids = change_to_commit_ids.entry(change_id).or_default();
            commit_ids.push(commit_id);
        }
        Ok::<_, GitImportError>(change_to_commit_ids)
    };
    let old_referenced_change_to_commit_ids =
        build_change_to_commit_ids_map(new_referenced_heads.range(old_referenced_heads)).await?;
    let new_referenced_change_to_commit_ids =
        build_change_to_commit_ids_map(old_visible_heads.range(new_referenced_heads)).await?;
    let imported_commit_ids: HashSet<_> = imported_commits.iter().map(Commit::id).collect();
    let rewritable_commit_ids: HashSet<_> = if rewrite_commits {
        // Similar to old_referenced_change_to_commit_ids, but doesn't include
        // previously abandoned commits, which shouldn't be rewritten again.
        new_referenced_heads
            .range(old_referenced_heads)
            .intersection(&old_visible_heads.ancestors())
            .evaluate(mut_repo)?
            .stream()
            .try_collect()
            .await?
    } else {
        HashSet::new()
    };

    let mut rewritten_commit_ids = HashSet::new();
    for (change_id, new_commit_ids) in &new_referenced_change_to_commit_ids {
        let predecessor_id: Option<CommitId>;
        let rewrite_source_ids: &[CommitId];
        if let Some(old_commit_ids) = old_referenced_change_to_commit_ids.get(change_id) {
            // Pick the latest one if previously diverged. Divergence isn't
            // usually resolved by "squashing" the commits.
            predecessor_id = Some(old_commit_ids[0].clone());
            rewrite_source_ids = old_commit_ids;
        } else {
            // Record as newly created commit
            predecessor_id = None;
            rewrite_source_ids = &[];
        }
        // Predecessors are recorded only for newly imported commits to prevent
        // cycles in the evolution graph. While this restriction can be lifted
        // later, note that the existing predecessor chain may be more detailed
        // than "imported from Git" if the original commits were created locally.
        for new_commit_id in new_commit_ids
            .iter()
            .filter(|&id| imported_commit_ids.contains(id))
        {
            mut_repo.set_predecessors(new_commit_id.clone(), predecessor_id.as_slice().to_vec());
        }
        let rewrite_source_ids = rewrite_source_ids
            .iter()
            .filter(|id| rewritable_commit_ids.contains(id));
        if let [new_commit_id] = &**new_commit_ids {
            for old_commit_id in rewrite_source_ids {
                mut_repo.set_rewritten_commit(old_commit_id.clone(), new_commit_id.clone());
                rewritten_commit_ids.insert(old_commit_id.clone());
            }
        } else {
            for old_commit_id in rewrite_source_ids {
                mut_repo
                    .set_divergent_rewrite(old_commit_id.clone(), new_commit_ids.iter().cloned());
                rewritten_commit_ids.insert(old_commit_id.clone());
            }
        }
    }

    Ok(rewritten_commit_ids)
}

/// Calculates diff of local and remote Git refs to import.
fn diff_refs_to_import(
    view: &View,
    git_repo: &gix::Repository,
    git_ref_filter: impl Fn(GitRefKind, RemoteRefSymbol<'_>) -> bool,
) -> Result<RefsToImport, GitImportError> {
    let mut known_git_refs = view
        .git_refs()
        .iter()
        .filter_map(|(full_name, target)| {
            // Ignore unparsable refs. If the parsing rules are relaxed in newer
            // versions, older versions will leave them unmodified.
            let (kind, symbol) = parse_git_ref(full_name)?;
            git_ref_filter(kind, symbol).then_some((full_name.as_ref(), target))
        })
        .collect();

    let mut changed_git_refs = Vec::new();
    let mut failed_ref_names = Vec::new();
    let actual = git_repo.references()?;
    collect_changed_git_refs_to_import(
        actual.local_branches()?,
        &mut known_git_refs,
        &mut changed_git_refs,
        &mut failed_ref_names,
        &git_ref_filter,
    )?;
    collect_changed_git_refs_to_import(
        actual.remote_branches()?,
        &mut known_git_refs,
        &mut changed_git_refs,
        &mut failed_ref_names,
        &git_ref_filter,
    )?;
    collect_changed_git_refs_to_import(
        actual.tags()?,
        &mut known_git_refs,
        &mut changed_git_refs,
        &mut failed_ref_names,
        &git_ref_filter,
    )?;
    for full_name in known_git_refs.into_keys() {
        changed_git_refs.push((full_name.to_owned(), RefTarget::absent()));
    }

    let mut changed_remote_bookmarks = Vec::new();
    let mut changed_remote_tags = Vec::new();
    for (full_name, new_target) in &changed_git_refs {
        let (kind, symbol) = parse_git_ref(full_name).expect("should be parsed before");
        let (changes, old_remote_ref) = match kind {
            GitRefKind::Bookmark => (
                &mut changed_remote_bookmarks,
                view.get_remote_bookmark(symbol),
            ),
            GitRefKind::Tag => (&mut changed_remote_tags, view.get_remote_tag(symbol)),
        };
        if *new_target != old_remote_ref.target {
            changes.push(GitImportRefUpdate::new(
                symbol.to_owned(),
                old_remote_ref.clone(),
                new_target.clone(),
            ));
        }
    }

    // Stabilize merge order and output.
    changed_git_refs.sort_unstable_by(|(name1, _), (name2, _)| name1.cmp(name2));
    changed_remote_bookmarks
        .sort_unstable_by(|update1, update2| update1.symbol.cmp(&update2.symbol));
    changed_remote_tags.sort_unstable_by(|update1, update2| update1.symbol.cmp(&update2.symbol));
    failed_ref_names.sort_unstable();
    Ok(RefsToImport {
        changed_git_refs,
        changed_remote_bookmarks,
        changed_remote_tags,
        failed_ref_names,
    })
}

/// Calculates diff of fetched refs to import.
fn diff_fetched_refs_to_import(
    view: &View,
    git_repo: &gix::Repository,
    git_ref_filter: impl Fn(GitRefKind, RemoteRefSymbol<'_>) -> bool,
) -> Result<RefsToImport, GitImportError> {
    let mut known_remote_bookmarks = view
        .all_remote_bookmarks()
        .filter(|&(symbol, _)| git_ref_filter(GitRefKind::Bookmark, symbol))
        .map(|(symbol, remote_ref)| (RemoteRefKey(symbol), remote_ref))
        .collect();
    let mut known_remote_tags = view
        .all_remote_tags()
        .filter(|&(symbol, _)| git_ref_filter(GitRefKind::Tag, symbol))
        .map(|(symbol, remote_ref)| (RemoteRefKey(symbol), remote_ref))
        .collect();

    // TODO: Refactor git_ref_filter in a way that uninteresting refs don't have
    // to be scanned. For example, if the caller imports bookmark changes from a
    // specific remote, we only need to walk refs/jj/remote-{kind}/{remote}.
    let mut changed_remote_bookmarks = Vec::new();
    let mut changed_remote_tags = Vec::new();
    let mut failed_ref_names = Vec::new();
    let actual = git_repo.references()?;
    collect_changed_fetched_refs_to_import(
        actual.prefixed(FETCH_BOOKMARK_REF_NAMESPACE)?,
        &mut known_remote_bookmarks,
        &mut changed_remote_bookmarks,
        &mut failed_ref_names,
        &git_ref_filter,
    )?;
    collect_changed_fetched_refs_to_import(
        actual.prefixed(REMOTE_TAG_REF_NAMESPACE)?,
        &mut known_remote_tags,
        &mut changed_remote_tags,
        &mut failed_ref_names,
        &git_ref_filter,
    )?;
    for (RemoteRefKey(symbol), old) in known_remote_bookmarks {
        if old.is_present() {
            changed_remote_bookmarks.push(GitImportRefUpdate::new(
                symbol.to_owned(),
                old.clone(),
                RefTarget::absent(),
            ));
        }
    }
    for (RemoteRefKey(symbol), old) in known_remote_tags {
        if old.is_present() {
            changed_remote_tags.push(GitImportRefUpdate::new(
                symbol.to_owned(),
                old.clone(),
                RefTarget::absent(),
            ));
        }
    }

    // Stabilize merge order and output.
    changed_remote_bookmarks
        .sort_unstable_by(|update1, update2| update1.symbol.cmp(&update2.symbol));
    changed_remote_tags.sort_unstable_by(|update1, update2| update1.symbol.cmp(&update2.symbol));
    failed_ref_names.sort_unstable();
    Ok(RefsToImport {
        changed_git_refs: vec![],
        changed_remote_bookmarks,
        changed_remote_tags,
        failed_ref_names,
    })
}

fn collect_changed_git_refs_to_import(
    actual_git_refs: gix::reference::iter::Iter,
    known_git_refs: &mut HashMap<&GitRefName, &RefTarget>,
    changed_git_refs: &mut Vec<(GitRefNameBuf, RefTarget)>,
    failed_ref_names: &mut Vec<BString>,
    git_ref_filter: impl Fn(GitRefKind, RemoteRefSymbol<'_>) -> bool,
) -> Result<(), GitImportError> {
    for git_ref in actual_git_refs {
        let git_ref = git_ref?;
        let full_name_bytes = git_ref.name().as_bstr();
        let Ok(full_name) = str::from_utf8(full_name_bytes) else {
            // Non-utf8 refs cannot be imported.
            failed_ref_names.push(full_name_bytes.to_owned());
            continue;
        };
        if full_name.starts_with(RESERVED_REMOTE_REF_NAMESPACE) {
            failed_ref_names.push(full_name_bytes.to_owned());
            continue;
        }
        let full_name = GitRefName::new(full_name);
        let Some((kind, symbol)) = parse_git_ref(full_name) else {
            // Skip special refs such as refs/remotes/*/HEAD.
            continue;
        };
        if !git_ref_filter(kind, symbol) {
            continue;
        }
        let old_git_target = known_git_refs.get(full_name).copied().flatten();
        let old_git_oid = old_git_target.as_normal().map(oid_from_commit_id);
        let Some(oid) = resolve_git_ref_to_commit_id(&git_ref, old_git_oid) else {
            // Skip (or remove existing) invalid refs.
            continue;
        };
        let new_target = RefTarget::normal(CommitId::from_bytes(oid.as_bytes()));
        known_git_refs.remove(full_name);
        if new_target != *old_git_target {
            changed_git_refs.push((full_name.to_owned(), new_target));
        }
    }
    Ok(())
}

/// Similar to [`collect_changed_git_refs_to_import()`], but compares remote
/// refs. Fetched refs should be managed solely by jj.
fn collect_changed_fetched_refs_to_import(
    actual_git_refs: gix::reference::iter::Iter,
    known_remote_refs: &mut HashMap<RemoteRefKey<'_>, &RemoteRef>,
    changed_remote_refs: &mut Vec<GitImportRefUpdate>,
    failed_ref_names: &mut Vec<BString>,
    git_ref_filter: impl Fn(GitRefKind, RemoteRefSymbol<'_>) -> bool,
) -> Result<(), GitImportError> {
    for git_ref in actual_git_refs {
        let git_ref = git_ref?;
        let full_name_bytes = git_ref.name().as_bstr();
        let Ok(full_name) = str::from_utf8(full_name_bytes) else {
            // Non-utf8 refs cannot be imported.
            failed_ref_names.push(full_name_bytes.to_owned());
            continue;
        };
        let full_name = GitRefName::new(full_name);
        let Some((kind, symbol)) = parse_fetched_ref(full_name) else {
            // Skip invalid ref names.
            continue;
        };
        if !git_ref_filter(kind, symbol) {
            continue;
        }
        let old_remote_ref = known_remote_refs
            .get(&symbol)
            .copied()
            .unwrap_or(&ABSENT_REMOTE_REF);
        let old_git_oid = old_remote_ref.target.as_normal().map(oid_from_commit_id);
        let Some(oid) = resolve_git_ref_to_commit_id(&git_ref, old_git_oid) else {
            // Skip (or remove existing) invalid refs.
            continue;
        };
        let new_target = RefTarget::normal(CommitId::from_bytes(oid.as_bytes()));
        known_remote_refs.remove(&symbol);
        if new_target != old_remote_ref.target {
            changed_remote_refs.push(GitImportRefUpdate::new(
                symbol.to_owned(),
                old_remote_ref.clone(),
                new_target,
            ));
        }
    }
    Ok(())
}

fn default_remote_ref_state_for(
    kind: GitRefKind,
    symbol: RemoteRefSymbol<'_>,
    options: &GitImportOptions,
) -> RemoteRefState {
    match kind {
        GitRefKind::Bookmark => {
            if symbol.remote == REMOTE_NAME_FOR_LOCAL_GIT_REPO
                || options
                    .remote_auto_track_bookmarks
                    .get(symbol.remote)
                    .is_some_and(|matcher| matcher.is_match(symbol.name.as_str()))
            {
                RemoteRefState::Tracked
            } else {
                RemoteRefState::New
            }
        }
        // TODO: add option to not track tags by default?
        GitRefKind::Tag => RemoteRefState::Tracked,
    }
}

/// Commits referenced by local branches or tags.
///
/// On `import_refs()`, this is similar to collecting commits referenced by
/// `view.git_refs()`. Main difference is that local branches can be moved by
/// tracking remotes, and such mutation isn't applied to `view.git_refs()` yet.
fn pinned_commit_ids(view: &View) -> Vec<CommitId> {
    itertools::chain(view.local_bookmarks(), view.local_tags())
        .flat_map(|(_, target)| target.present_adds())
        .cloned()
        .collect()
}

/// Commits referenced by untracked remote bookmarks/tags including hidden ones.
///
/// Tracked remote refs aren't included because they should have been merged
/// into the local counterparts, and the changes pulled from one remote should
/// propagate to the other remotes on later push. OTOH, untracked remote refs
/// are considered independent refs.
fn remotely_pinned_commit_ids(view: &View) -> Vec<CommitId> {
    itertools::chain(view.all_remote_bookmarks(), view.all_remote_tags())
        .filter(|(_, remote_ref)| !remote_ref.is_tracked())
        .map(|(_, remote_ref)| &remote_ref.target)
        .flat_map(|target| target.present_adds())
        .cloned()
        .collect()
}

/// Imports HEAD from the underlying Git repo.
///
/// Unlike `import_refs()`, the old HEAD branch is not abandoned because HEAD
/// move doesn't always mean the old HEAD branch has been rewritten.
///
/// Unlike `reset_head()`, this function doesn't move the working-copy commit to
/// the child of the new HEAD revision.
pub async fn import_head(
    mut_repo: &mut MutableRepo,
    workspace_name: &WorkspaceName,
    workspace_root: &Path,
) -> Result<(), GitImportError> {
    let store = mut_repo.store();
    let git_backend = get_git_backend(store)?;
    let git_repo = git_backend.open_git_repo_at_workdir(workspace_root)?;

    let old_git_head = mut_repo.view().git_head(workspace_name);
    let new_git_head_id = git_repo
        .head()?
        .try_into_peeled_id()?
        .map(|oid| CommitId::from_bytes(oid.as_bytes()));
    if old_git_head.as_resolved() == Some(&new_git_head_id) {
        return Ok(());
    }

    // Import new head
    if let Some(head_id) = &new_git_head_id {
        let index = mut_repo.index();
        if !index.has_id(head_id).await? {
            git_backend.import_head_commits([head_id]).map_err(|err| {
                GitImportError::MissingHeadTarget {
                    id: head_id.clone(),
                    err,
                }
            })?;
        }
        // It's unlikely the imported commits were missing, but I/O-related
        // error can still occur.
        let commit = store.get_commit_async(head_id).await?;
        mut_repo.add_head(&commit).await?;
    }

    mut_repo.set_git_head_target(workspace_name, RefTarget::resolved(new_git_head_id));
    Ok(())
}

/// Imports the HEAD commit without updating the view.
pub async fn import_head_commit(
    mut_repo: &mut MutableRepo,
) -> Result<Option<Commit>, GitImportError> {
    let store = mut_repo.store();
    let git_backend = get_git_backend(store)?;
    let git_repo = git_backend.git_repo();

    let Some(oid) = git_repo.head()?.try_into_peeled_id()? else {
        return Ok(None);
    };
    let head_id = CommitId::from_bytes(oid.as_bytes());

    let index = mut_repo.index();
    if !index.has_id(&head_id).await? {
        git_backend.import_head_commits([&head_id]).map_err(|err| {
            GitImportError::MissingHeadTarget {
                id: head_id.clone(),
                err,
            }
        })?;
    }
    // It's unlikely the imported commits were missing, but I/O-related error
    // can still occur.
    let commit = store.get_commit_async(&head_id).await?;
    mut_repo.add_head(&commit).await?;
    Ok(Some(commit))
}

/// Error from exporting refs to Git.
#[derive(Error, Debug)]
pub enum GitExportError {
    /// Error from the Git repo.
    #[error(transparent)]
    Git(#[from] gix::Error),
    /// The repo is not backed by a [`GitBackend`].
    #[error(transparent)]
    UnexpectedBackend(#[from] UnexpectedGitBackendError),
}

/// The reason we failed to export a ref to Git.
#[derive(Debug, Error)]
pub enum FailedRefExportReason {
    /// The name is not allowed in Git.
    #[error("Name is not allowed in Git")]
    InvalidGitName,
    /// The ref was in a conflicted state from the last import. A re-import
    /// should fix it.
    #[error("Ref was in a conflicted state from the last import")]
    ConflictedOldState,
    /// The ref points to the root commit, which Git doesn't have.
    #[error("Ref cannot point to the root commit in Git")]
    OnRootCommit,
    /// We wanted to delete it, but it had been modified in Git.
    #[error("Deleted ref had been modified in Git")]
    DeletedInJjModifiedInGit,
    /// We wanted to add it, but Git had added it with a different target
    #[error("Added ref had been added with a different target in Git")]
    AddedInJjAddedInGit,
    /// We wanted to modify it, but Git had deleted it
    #[error("Modified ref had been deleted in Git")]
    ModifiedInJjDeletedInGit,
    /// Failed to delete the ref from the Git repo
    #[error("Failed to delete")]
    FailedToDelete(#[source] gix::Error),
    /// Failed to set the ref in the Git repo
    #[error("Failed to set")]
    FailedToSet(#[source] gix::Error),
}

/// Describes changes made by [`export_refs()`].
#[derive(Debug)]
pub struct GitExportStats {
    /// Remote bookmarks that couldn't be exported, sorted by `symbol`.
    pub failed_bookmarks: Vec<(RemoteRefSymbolBuf, FailedRefExportReason)>,
    /// Remote tags that couldn't be exported, sorted by `symbol`.
    ///
    /// Since Git doesn't have remote tags, this list only contains `@git` tags.
    pub failed_tags: Vec<(RemoteRefSymbolBuf, FailedRefExportReason)>,
}

#[derive(Debug)]
struct AllRefsToExport {
    bookmarks: RefsToExport,
    tags: RefsToExport,
}

#[derive(Debug)]
struct RefsToExport {
    /// Remote `(symbol, (old_oid, new_oid))`s to update, sorted by `symbol`.
    to_update: Vec<(RemoteRefSymbolBuf, (Option<gix::ObjectId>, gix::ObjectId))>,
    /// Remote `(symbol, old_oid)`s to delete, sorted by `symbol`.
    ///
    /// Deletion has to be exported first to avoid conflict with new refs on
    /// file-system.
    to_delete: Vec<(RemoteRefSymbolBuf, gix::ObjectId)>,
    /// Remote refs that couldn't be exported, sorted by `symbol`.
    failed: Vec<(RemoteRefSymbolBuf, FailedRefExportReason)>,
}

/// Export changes to bookmarks and tags made in the Jujutsu repo compared to
/// our last seen view of the Git repo in `mut_repo.view().git_refs()`.
///
/// We ignore changed refs that are conflicted (were also changed in the Git
/// repo compared to our last remembered view of the Git repo). These will be
/// marked conflicted by the next `jj git import`.
///
/// New/updated tags are exported as Git lightweight tags.
pub fn export_refs(mut_repo: &mut MutableRepo) -> Result<GitExportStats, GitExportError> {
    export_some_refs(mut_repo, |_, _| true)
}

/// Like [`export_refs()`], but only exports refs matching `git_ref_filter`.
pub fn export_some_refs(
    mut_repo: &mut MutableRepo,
    git_ref_filter: impl Fn(GitRefKind, RemoteRefSymbol<'_>) -> bool,
) -> Result<GitExportStats, GitExportError> {
    fn get<'a, V>(map: &'a [(RemoteRefSymbolBuf, V)], key: RemoteRefSymbol<'_>) -> Option<&'a V> {
        debug_assert!(map.is_sorted_by_key(|(k, _)| k));
        let index = map.binary_search_by_key(&key, |(k, _)| k.as_ref()).ok()?;
        let (_, value) = &map[index];
        Some(value)
    }

    let AllRefsToExport { bookmarks, tags } = diff_refs_to_export(
        mut_repo.view(),
        mut_repo.store().root_commit_id(),
        &git_ref_filter,
    );

    let check_and_detach_head = |git_repo: &gix::Repository| -> Result<(), GitExportError> {
        let Some(head_ref) = git_repo.try_find_reference("HEAD")? else {
            return Ok(());
        };
        let old_target = head_ref.target();
        if let Some(target_name) = old_target.try_name()
            && let Ok(target_name_str) = str::from_utf8(target_name.as_bstr())
            && let Some((kind, symbol)) = parse_git_ref(target_name_str.as_ref())
        {
            // Unborn ref is mapped to None (= absent)
            let maybe_target_ref = git_repo.try_find_reference(target_name)?;
            let current_oid = maybe_target_ref
                .map(|target_ref| target_ref.into_fully_peeled_id())
                .transpose()?
                .map(|id| id.detach());
            let refs = match kind {
                GitRefKind::Bookmark => &bookmarks,
                GitRefKind::Tag => &tags,
            };
            let new_oid = if let Some((_old_oid, new_oid)) = get(&refs.to_update, symbol) {
                Some(new_oid)
            } else if get(&refs.to_delete, symbol).is_some() {
                None
            } else {
                current_oid.as_ref()
            };
            if new_oid != current_oid.as_ref() {
                update_git_head(
                    git_repo,
                    gix::refs::transaction::PreviousValue::MustExistAndMatch(
                        old_target.into_owned(),
                    ),
                    current_oid,
                )?;
            }
        }
        Ok(())
    };

    let git_repo = get_git_repo(mut_repo.store())?;

    check_and_detach_head(&git_repo)?;
    for worktree in git_repo.worktrees()? {
        if let Ok(worktree_repo) = worktree.into_repo_with_possibly_inaccessible_worktree() {
            check_and_detach_head(&worktree_repo)?;
        }
    }

    let failed_bookmarks = export_refs_to_git(mut_repo, &git_repo, GitRefKind::Bookmark, bookmarks);
    let failed_tags = export_refs_to_git(mut_repo, &git_repo, GitRefKind::Tag, tags);

    copy_exportable_local_bookmarks_to_remote_view(
        mut_repo,
        REMOTE_NAME_FOR_LOCAL_GIT_REPO,
        |name| {
            let symbol = name.to_remote_symbol(REMOTE_NAME_FOR_LOCAL_GIT_REPO);
            git_ref_filter(GitRefKind::Bookmark, symbol) && get(&failed_bookmarks, symbol).is_none()
        },
    );
    copy_exportable_local_tags_to_remote_view(mut_repo, REMOTE_NAME_FOR_LOCAL_GIT_REPO, |name| {
        let symbol = name.to_remote_symbol(REMOTE_NAME_FOR_LOCAL_GIT_REPO);
        git_ref_filter(GitRefKind::Tag, symbol) && get(&failed_tags, symbol).is_none()
    });

    Ok(GitExportStats {
        failed_bookmarks,
        failed_tags,
    })
}

fn export_refs_to_git(
    mut_repo: &mut MutableRepo,
    git_repo: &gix::Repository,
    kind: GitRefKind,
    refs: RefsToExport,
) -> Vec<(RemoteRefSymbolBuf, FailedRefExportReason)> {
    let mut failed = refs.failed;
    let mut edits = Vec::with_capacity(refs.to_delete.len() + refs.to_update.len());

    let mut to_delete = Vec::with_capacity(refs.to_delete.len());
    for (symbol, old_oid) in refs.to_delete {
        let Some(git_ref_name) = to_git_ref_name(kind, symbol.as_ref()) else {
            failed.push((symbol, FailedRefExportReason::InvalidGitName));
            continue;
        };
        let Ok(git_full_name) = git_ref_name.as_str().try_into() else {
            failed.push((symbol, FailedRefExportReason::InvalidGitName));
            continue;
        };
        edits.push(ref_edit_for_delete(git_full_name, old_oid));
        to_delete.push((symbol, git_ref_name, old_oid));
    }

    let mut to_update = Vec::with_capacity(refs.to_update.len());
    for (symbol, (old_commit_oid, new_commit_oid)) in refs.to_update {
        let Some(git_ref_name) = to_git_ref_name(kind, symbol.as_ref()) else {
            failed.push((symbol, FailedRefExportReason::InvalidGitName));
            continue;
        };
        let Ok(git_full_name) = git_ref_name.as_str().try_into() else {
            failed.push((symbol, FailedRefExportReason::InvalidGitName));
            continue;
        };
        let new_ref_oid = match kind {
            GitRefKind::Bookmark => None,
            // Copy existing tag ref, which may point to annotated tag object.
            GitRefKind::Tag => {
                let remote_matcher = StringMatcher::all();
                find_git_tag_oid_to_copy(
                    mut_repo.view(),
                    git_repo,
                    &symbol.name,
                    &remote_matcher,
                    &new_commit_oid,
                )
            }
        };
        let new_oid = new_ref_oid.unwrap_or(new_commit_oid);
        edits.push(ref_edit_for_update(git_full_name, old_commit_oid, new_oid));
        to_update.push((
            symbol,
            git_ref_name,
            old_commit_oid,
            new_commit_oid,
            new_ref_oid,
        ));
    }

    let bulk_edited = git_repo
        .edit_references(edits)
        .inspect_err(|err| tracing::warn!(?err, "failed to update multiple refs"))
        .is_ok();
    for (symbol, git_ref_name, old_oid) in to_delete {
        if !bulk_edited {
            let name = git_ref_name.as_str().try_into().expect("validated above");
            if let Err(reason) = delete_git_ref(git_repo, name, old_oid) {
                failed.push((symbol, reason));
                continue;
            }
        }
        mut_repo.set_git_ref_target(&git_ref_name, RefTarget::absent());
    }
    for (symbol, git_ref_name, old_commit_oid, new_commit_oid, new_ref_oid) in to_update {
        if !bulk_edited {
            let name = git_ref_name.as_str().try_into().expect("validated above");
            if let Err(reason) =
                update_git_ref(git_repo, name, old_commit_oid, new_commit_oid, new_ref_oid)
            {
                failed.push((symbol, reason));
                continue;
            }
        }
        let new_target = RefTarget::normal(CommitId::from_bytes(new_commit_oid.as_bytes()));
        mut_repo.set_git_ref_target(&git_ref_name, new_target);
    }

    // Stabilize output, allow binary search.
    failed.sort_unstable_by(|(name1, _), (name2, _)| name1.cmp(name2));
    failed
}

fn copy_exportable_local_bookmarks_to_remote_view(
    mut_repo: &mut MutableRepo,
    remote: &RemoteName,
    name_filter: impl Fn(&RefName) -> bool,
) {
    let new_local_bookmarks = mut_repo
        .view()
        .local_remote_bookmarks(remote)
        .filter_map(|(name, targets)| {
            // TODO: filter out untracked bookmarks (if we add support for untracked @git
            // bookmarks)
            let old_target = &targets.remote_ref.target;
            let new_target = targets.local_target;
            (new_target.is_resolved() && old_target != new_target).then_some((name, new_target))
        })
        .filter(|&(name, _)| name_filter(name))
        .map(|(name, new_target)| (name.to_owned(), new_target.clone()))
        .collect_vec();
    for (name, new_target) in new_local_bookmarks {
        let new_remote_ref = RemoteRef {
            target: new_target,
            state: RemoteRefState::Tracked,
        };
        mut_repo.set_remote_bookmark(name.to_remote_symbol(remote), new_remote_ref);
    }
}

fn copy_exportable_local_tags_to_remote_view(
    mut_repo: &mut MutableRepo,
    remote: &RemoteName,
    name_filter: impl Fn(&RefName) -> bool,
) {
    let new_local_tags = mut_repo
        .view()
        .local_remote_tags(remote)
        .filter_map(|(name, targets)| {
            // TODO: filter out untracked tags (if we add support for untracked @git tags)
            let old_target = &targets.remote_ref.target;
            let new_target = targets.local_target;
            (new_target.is_resolved() && old_target != new_target).then_some((name, new_target))
        })
        .filter(|&(name, _)| name_filter(name))
        .map(|(name, new_target)| (name.to_owned(), new_target.clone()))
        .collect_vec();
    for (name, new_target) in new_local_tags {
        let new_remote_ref = RemoteRef {
            target: new_target,
            state: RemoteRefState::Tracked,
        };
        mut_repo.set_remote_tag(name.to_remote_symbol(remote), new_remote_ref);
    }
}

/// Calculates diff of bookmarks and tags to be exported.
fn diff_refs_to_export(
    view: &View,
    root_commit_id: &CommitId,
    git_ref_filter: impl Fn(GitRefKind, RemoteRefSymbol<'_>) -> bool,
) -> AllRefsToExport {
    // Local targets will be copied to the "git" remote if successfully exported. So
    // the local refs are considered to be the new "git" remote refs.
    let mut all_bookmark_targets: HashMap<RemoteRefSymbol, (&RefTarget, &RefTarget)> =
        itertools::chain(
            view.local_bookmarks().map(|(name, target)| {
                let symbol = name.to_remote_symbol(REMOTE_NAME_FOR_LOCAL_GIT_REPO);
                (symbol, target)
            }),
            view.all_remote_bookmarks()
                .filter(|&(symbol, _)| symbol.remote != REMOTE_NAME_FOR_LOCAL_GIT_REPO)
                .map(|(symbol, remote_ref)| (symbol, &remote_ref.target)),
        )
        .filter(|&(symbol, _)| git_ref_filter(GitRefKind::Bookmark, symbol))
        .map(|(symbol, new_target)| (symbol, (&ABSENT_REF_TARGET, new_target)))
        .collect();
    // Remote tags aren't included because Git has no such concept.
    let mut all_tag_targets: HashMap<RemoteRefSymbol, (&RefTarget, &RefTarget)> = view
        .local_tags()
        .map(|(name, target)| {
            let symbol = name.to_remote_symbol(REMOTE_NAME_FOR_LOCAL_GIT_REPO);
            (symbol, target)
        })
        .filter(|&(symbol, _)| git_ref_filter(GitRefKind::Tag, symbol))
        .map(|(symbol, new_target)| (symbol, (&ABSENT_REF_TARGET, new_target)))
        .collect();
    let known_git_refs = view
        .git_refs()
        .iter()
        .filter_map(|(full_name, target)| {
            // Ignore unparsable refs. If the parsing rules are relaxed in newer
            // versions, older versions will try to re-export them and warn.
            let (kind, symbol) = parse_git_ref(full_name)?;
            Some(((kind, symbol), target))
        })
        // There are two situations where remote refs get out of sync:
        // 1. `jj bookmark forget --include-remotes`
        // 2. `jj op revert`/`restore` in colocated repo
        .filter(|&((kind, symbol), _)| git_ref_filter(kind, symbol));
    for ((kind, symbol), target) in known_git_refs {
        let ref_targets = match kind {
            GitRefKind::Bookmark => &mut all_bookmark_targets,
            GitRefKind::Tag => &mut all_tag_targets,
        };
        ref_targets
            .entry(symbol)
            .and_modify(|(old_target, _)| *old_target = target)
            .or_insert((target, &ABSENT_REF_TARGET));
    }

    let root_commit_target = RefTarget::normal(root_commit_id.clone());
    let bookmarks = collect_changed_refs_to_export(&all_bookmark_targets, &root_commit_target);
    let tags = collect_changed_refs_to_export(&all_tag_targets, &root_commit_target);
    AllRefsToExport { bookmarks, tags }
}

fn collect_changed_refs_to_export(
    old_new_ref_targets: &HashMap<RemoteRefSymbol, (&RefTarget, &RefTarget)>,
    root_commit_target: &RefTarget,
) -> RefsToExport {
    let mut to_update = Vec::new();
    let mut to_delete = Vec::new();
    let mut failed = Vec::new();
    for (&symbol, &(old_target, new_target)) in old_new_ref_targets {
        if new_target == old_target {
            continue;
        }
        if new_target == root_commit_target {
            // Git doesn't have a root commit
            failed.push((symbol.to_owned(), FailedRefExportReason::OnRootCommit));
            continue;
        }
        let old_oid = if let Some(id) = old_target.as_normal() {
            Some(owned_oid_from_commit_id(id))
        } else if !old_target.is_resolved() {
            // The old git ref should only be a conflict if there were concurrent import
            // operations while the value changed. Don't overwrite these values.
            failed.push((symbol.to_owned(), FailedRefExportReason::ConflictedOldState));
            continue;
        } else {
            assert!(old_target.is_absent());
            None
        };
        if let Some(id) = new_target.as_normal() {
            let new_oid = owned_oid_from_commit_id(id);
            to_update.push((symbol.to_owned(), (old_oid, new_oid)));
        } else if !new_target.is_resolved() {
            // Skip conflicts and leave the old value in git_refs
            continue;
        } else {
            assert!(new_target.is_absent());
            to_delete.push((symbol.to_owned(), old_oid.unwrap()));
        }
    }

    // Stabilize export order and output, allow binary search.
    to_update.sort_unstable_by(|(sym1, _), (sym2, _)| sym1.cmp(sym2));
    to_delete.sort_unstable_by(|(sym1, _), (sym2, _)| sym1.cmp(sym2));
    failed.sort_unstable_by(|(sym1, _), (sym2, _)| sym1.cmp(sym2));
    RefsToExport {
        to_update,
        to_delete,
        failed,
    }
}

/// Looks up tracked remote tag refs and returns the ref target object ID if
/// peeled to the given commit ID.
fn find_git_tag_oid_to_copy(
    view: &View,
    git_repo: &gix::Repository,
    name: &RefName,
    remote_matcher: &StringMatcher,
    commit_oid: &gix::oid,
) -> Option<gix::ObjectId> {
    // Filter candidates by tag name and known commit id first
    view.remote_tags_matching(&StringMatcher::exact(name), remote_matcher)
        .filter(|(_, remote_ref)| {
            let maybe_id = remote_ref.tracked_target().as_normal();
            maybe_id.is_some_and(|id| id.as_bytes() == commit_oid.as_bytes())
        })
        // Query existing Git ref and tag object
        .filter_map(|(symbol, _)| {
            let git_ref_name = to_git_or_remote_tag_ref_name(symbol);
            git_repo.find_reference(git_ref_name.as_str()).ok()
        })
        // This usually holds because remote tags are managed by jj, but jj's
        // view may be updated independently by undo/redo commands.
        .filter(|git_ref| {
            resolve_git_ref_to_commit_id(git_ref, Some(commit_oid)).as_deref() == Some(commit_oid)
        })
        .find_map(|git_ref| git_ref.try_id().map(|id| id.detach()))
}

/// Returns an edit for deleting the ref.
fn ref_edit_for_delete(
    name: &gix::refs::FullNameRef,
    old_oid: gix::ObjectId,
) -> gix::refs::transaction::RefEdit {
    let constraint = gix::refs::transaction::PreviousValue::MustExistAndMatch(old_oid.into());
    gix::refs::transaction::RefEdit::delete(name.into(), constraint)
}

/// Returns an edit for creating or moving the ref to `new_oid`.
fn ref_edit_for_update(
    name: &gix::refs::FullNameRef,
    old_oid: Option<gix::ObjectId>,
    new_oid: gix::ObjectId,
) -> gix::refs::transaction::RefEdit {
    let constraint = match old_oid {
        Some(oid) => gix::refs::transaction::PreviousValue::MustExistAndMatch(oid.into()),
        None => gix::refs::transaction::PreviousValue::MustNotExist,
    };
    gix::refs::transaction::RefEdit::update(name.into(), new_oid, constraint, "export from jj")
}

/// Deletes an existing ref pointing to `old_oid` or the peeled oid.
fn delete_git_ref(
    git_repo: &gix::Repository,
    name: &gix::refs::FullNameRef,
    old_oid: gix::ObjectId,
) -> Result<(), FailedRefExportReason> {
    let edit = ref_edit_for_delete(name, old_oid);
    if git_repo.edit_reference(edit).is_ok() {
        return Ok(());
    }
    let Some(git_ref) = git_repo
        .try_find_reference(name)
        .map_err(FailedRefExportReason::FailedToDelete)?
    else {
        // The ref is already deleted
        return Ok(());
    };
    let git_commit_oid = resolve_git_ref_to_commit_id(&git_ref, Some(&old_oid));
    if git_commit_oid == Some(old_oid) {
        // The reference would point to annotated tag, try again
        git_ref
            .delete()
            .map_err(FailedRefExportReason::FailedToDelete)
    } else {
        // The ref was updated by git
        Err(FailedRefExportReason::DeletedInJjModifiedInGit)
    }
}

/// Creates new ref pointing to `new_ref_oid` or (peeled) `new_commit_oid`.
fn create_git_ref(
    git_repo: &gix::Repository,
    name: &gix::refs::FullNameRef,
    new_commit_oid: gix::ObjectId,
    new_ref_oid: Option<gix::ObjectId>,
) -> Result<(), FailedRefExportReason> {
    let new_oid = new_ref_oid.unwrap_or(new_commit_oid);
    let edit = ref_edit_for_update(name, None, new_oid);
    let Err(set_err) = git_repo.edit_reference(edit) else {
        return Ok(());
    };
    let Some(git_ref) = git_repo
        .try_find_reference(name)
        .map_err(FailedRefExportReason::FailedToSet)?
    else {
        return Err(FailedRefExportReason::FailedToSet(set_err));
    };
    // The ref was added in jj and in git. We're good if and only if git
    // pointed it to our desired target.
    if resolve_git_ref_to_commit_id(&git_ref, None) == Some(new_commit_oid) {
        Ok(())
    } else {
        Err(FailedRefExportReason::AddedInJjAddedInGit)
    }
}

/// Updates existing ref to point to `new_ref_oid` or (peeled) `new_commit_oid`.
fn move_git_ref(
    git_repo: &gix::Repository,
    name: &gix::refs::FullNameRef,
    old_commit_oid: gix::ObjectId,
    new_commit_oid: gix::ObjectId,
    new_ref_oid: Option<gix::ObjectId>,
) -> Result<(), FailedRefExportReason> {
    let new_oid = new_ref_oid.unwrap_or(new_commit_oid);
    let edit = ref_edit_for_update(name, Some(old_commit_oid), new_oid);
    let Err(set_err) = git_repo.edit_reference(edit) else {
        return Ok(());
    };
    // The reference was probably updated in git
    let Some(git_ref) = git_repo
        .try_find_reference(name)
        .map_err(FailedRefExportReason::FailedToSet)?
    else {
        // The reference was deleted in git and moved in jj
        return Err(FailedRefExportReason::ModifiedInJjDeletedInGit);
    };
    // We still consider this a success if it was updated to our desired target
    let git_commit_oid = resolve_git_ref_to_commit_id(&git_ref, Some(&old_commit_oid));
    if git_commit_oid == Some(new_commit_oid) {
        Ok(())
    } else if git_commit_oid == Some(old_commit_oid) {
        // The reference would point to annotated tag, try again
        let constraint =
            gix::refs::transaction::PreviousValue::MustExistAndMatch(git_ref.detach().target);
        git_repo
            .reference(name, new_oid, constraint, "export from jj")
            .map_err(FailedRefExportReason::FailedToSet)?;
        Ok(())
    } else {
        Err(FailedRefExportReason::FailedToSet(set_err))
    }
}

fn update_git_ref(
    git_repo: &gix::Repository,
    name: &gix::refs::FullNameRef,
    old_commit_oid: Option<gix::ObjectId>,
    new_commit_oid: gix::ObjectId,
    new_ref_oid: Option<gix::ObjectId>,
) -> Result<(), FailedRefExportReason> {
    match old_commit_oid {
        None => create_git_ref(git_repo, name, new_commit_oid, new_ref_oid),
        Some(old_oid) => move_git_ref(git_repo, name, old_oid, new_commit_oid, new_ref_oid),
    }
}

/// Ensures Git HEAD is detached and pointing to the `new_oid`. If `new_oid`
/// is `None` (meaning absent), dummy placeholder ref will be set.
fn update_git_head(
    git_repo: &gix::Repository,
    expected_ref: gix::refs::transaction::PreviousValue,
    new_oid: Option<gix::ObjectId>,
) -> gix::Result<()> {
    let mut ref_edits = Vec::new();
    let new_target = if let Some(oid) = new_oid {
        gix::refs::Target::Object(oid)
    } else {
        // Can't detach HEAD without a commit. Use placeholder ref to nullify
        // the HEAD. The placeholder ref isn't a normal branch ref. Git CLI
        // appears to deal with that, and can move the placeholder ref. So we
        // need to ensure that the ref doesn't exist.
        ref_edits.push(gix::refs::transaction::RefEdit {
            change: gix::refs::transaction::Change::Delete {
                expected: gix::refs::transaction::PreviousValue::Any,
                log: gix::refs::transaction::RefLog::AndReference,
            },
            name: UNBORN_ROOT_REF_NAME.try_into().unwrap(),
            deref: false,
        });
        gix::refs::Target::Symbolic(UNBORN_ROOT_REF_NAME.try_into().unwrap())
    };
    ref_edits.push(gix::refs::transaction::RefEdit {
        change: gix::refs::transaction::Change::Update {
            log: gix::refs::transaction::LogChange {
                message: "export from jj".into(),
                ..Default::default()
            },
            expected: expected_ref,
            new: new_target,
        },
        name: "HEAD".try_into().unwrap(),
        deref: false,
    });
    git_repo.edit_references(ref_edits)?;
    Ok(())
}

/// Error from [`create_worktree()`].
#[derive(Debug, Error)]
pub enum GitCreateWorktreeError {
    /// Error from the Git subprocess.
    #[error(transparent)]
    Subprocess(#[from] GitSubprocessError),
    /// Failed to inspect the destination directory.
    #[error("Failed to inspect the Git worktree destination")]
    Destination(#[source] PathError),
    /// Failed to create a temporary directory.
    #[error("Failed to create temporary directory for Git worktree")]
    TempDir(#[source] std::io::Error),
    /// The destination already contains a `.git` file or directory.
    #[error("A .git file or directory already exists in the Git worktree destination")]
    ExistingGitLink,
    /// Failed to move the `.git` gitlink file into place.
    #[error("Failed to move .git gitlink file into place")]
    MoveGitLink(#[source] PathError),
    /// Error from the Git repo.
    #[error(transparent)]
    Git(#[from] gix::Error),
    /// Error opening the worktree repository.
    #[error(transparent)]
    GitRepoAtWorkdir(#[from] GitRepoAtWorkdirError),
    /// The repo is not backed by a [`GitBackend`].
    #[error(transparent)]
    UnexpectedBackend(#[from] UnexpectedGitBackendError),
}

/// Creates a Git worktree at `destination` to back a jj workspace.
///
/// Nothing is checked out: the worktree is created with HEAD unborn, so jj
/// remains responsible for the working-copy contents. `destination` may
/// already hold a populated jj workspace, as it does when colocation is
/// enabled after the fact.
///
/// For a new workspace, the subsequent HEAD export (see [`reset_head()`])
/// points HEAD at the parent of the new working-copy commit. Git is only
/// responsible for the `.git` gitlink and the worktree bookkeeping under
/// `.git/worktrees/`.
pub fn create_worktree(
    store: &Store,
    subprocess_options: GitSubprocessOptions,
    destination: &Path,
) -> Result<(), GitCreateWorktreeError> {
    let git_backend = get_git_backend(store)?;

    // The unborn branch `git worktree add --orphan` insists on naming gets a
    // random name: any name we could derive from the destination may already
    // be taken by an exported bookmark.
    let branch_name = format!("jj-worktree-{:016x}", rand::random::<u64>());
    let git_ctx = GitSubprocessContext::from_git_backend(git_backend, subprocess_options);

    let destination_is_populated = destination.exists()
        && !is_empty_dir(destination).map_err(GitCreateWorktreeError::Destination)?;
    if destination_is_populated {
        add_worktree_to_populated_dir(&git_ctx, destination, &branch_name)?;
    } else {
        git_ctx.spawn_worktree_add(destination, &branch_name)?;
    }

    // Must run after the gitlink at `destination` resolves, i.e. after any
    // `git worktree repair` above.
    //
    // Nullifying HEAD puts the worktree in the same "HEAD has no commit yet"
    // state jj uses everywhere else, so that a `git commit` in the new
    // worktree can't materialize the branch nobody asked for. If the
    // working-copy commit turns out to have a real parent, the HEAD export
    // replaces this with a detached HEAD.
    let git_repo = git_backend.open_git_repo_at_workdir(destination)?;
    let unborn_branch = gix::refs::Target::Symbolic(
        format!("refs/heads/{branch_name}")
            .try_into()
            .expect("valid ref name"),
    );
    update_git_head(
        &git_repo,
        gix::refs::transaction::PreviousValue::MustExistAndMatch(unborn_branch),
        None,
    )?;
    Ok(())
}

/// Adds a worktree for a directory that already has contents.
///
/// `git worktree add` refuses to use a non-empty directory, so the worktree is
/// created in a temporary directory inside `destination`, its gitlink moved
/// into place, and the recorded paths repaired.
fn add_worktree_to_populated_dir(
    git_ctx: &GitSubprocessContext,
    destination: &Path,
    branch_name: &str,
) -> Result<(), GitCreateWorktreeError> {
    let dot_git = destination.join(".git");
    if dot_git.exists() {
        return Err(GitCreateWorktreeError::ExistingGitLink);
    }
    let tmp_dir = TempDir::new_in(destination).map_err(GitCreateWorktreeError::TempDir)?;
    let tmp_path = tmp_dir.path();
    git_ctx.spawn_worktree_add(tmp_path, branch_name)?;

    std::fs::rename(tmp_path.join(".git"), &dot_git)
        .context(&dot_git)
        .map_err(GitCreateWorktreeError::MoveGitLink)?;
    if let Err(err) = git_ctx.spawn_worktree_repair(destination) {
        std::fs::remove_file(&dot_git).ok();
        return Err(err.into());
    }
    Ok(())
}

/// Error from [`unlink_worktree()`].
#[derive(Debug, Error)]
pub enum GitUnlinkWorktreeError {
    /// Failed to remove the `.git` gitlink file.
    #[error("Failed to remove .git gitlink file")]
    RemoveGitLink(#[source] PathError),
    /// Error from the Git subprocess.
    #[error(transparent)]
    Subprocess(#[from] GitSubprocessError),
    /// The repo is not backed by a [`GitBackend`].
    #[error(transparent)]
    UnexpectedBackend(#[from] UnexpectedGitBackendError),
}

/// Disconnects the Git worktree at `worktree_path` from the repository.
///
/// Returns `false` if there was no Git worktree to disconnect.
///
/// The worktree directory and its contents are left in place: only the `.git`
/// gitlink and Git's bookkeeping under `.git/worktrees/` are removed. This is
/// the inverse of [`create_worktree()`], which likewise only sets those up.
///
/// The gitlink is removed before the bookkeeping is pruned, so an error means
/// either that nothing was done, or that the worktree is already disconnected
/// and only stale metadata remains. Neither is worth failing a command over,
/// so callers may treat all errors as non-fatal.
pub fn unlink_worktree(
    store: &Store,
    subprocess_options: GitSubprocessOptions,
    worktree_path: &Path,
) -> Result<bool, GitUnlinkWorktreeError> {
    let dot_git = worktree_path.join(".git");
    if !dot_git.is_file() {
        return Ok(false);
    }
    let git_backend = get_git_backend(store)?;
    // `git worktree remove` isn't used because it deletes the directory
    // contents, and forgetting a workspace should preserve its files.
    std::fs::remove_file(&dot_git)
        .context(&dot_git)
        .map_err(GitUnlinkWorktreeError::RemoveGitLink)?;
    // TODO: `git worktree prune` removes metadata for all worktrees whose
    // working directories are missing, not just the one we removed. Ideally
    // we'd target only the specific worktree.
    let git_ctx = GitSubprocessContext::from_git_backend(git_backend, subprocess_options);
    git_ctx.spawn_worktree_prune()?;
    Ok(true)
}

/// Error from resetting Git HEAD and index.
#[derive(Debug, Error)]
pub enum GitResetHeadError {
    /// Error from the commit backend.
    #[error(transparent)]
    Backend(#[from] BackendError),
    /// Error from the Git repo.
    #[error(transparent)]
    Git(#[from] gix::Error),
    /// Error opening the worktree repository.
    #[error(transparent)]
    GitRepoAtWorkdir(#[from] GitRepoAtWorkdirError),
    /// Error accessing files.
    #[error(transparent)]
    Path(#[from] PathError),
    /// Failed to update the Git HEAD ref.
    #[error("Failed to update Git HEAD ref")]
    UpdateHeadRef(#[source] gix::Error),
    /// The repo is not backed by a [`GitBackend`].
    #[error(transparent)]
    UnexpectedBackend(#[from] UnexpectedGitBackendError),
}

/// Sets Git HEAD to the first parent of `new_wc_commit`.
///
/// Resets the Git index to the merged parent tree and clears any in-progress
/// Git operation when switching working-copy changes, changing their parents,
/// or updating the recorded Git HEAD target. If only the working-copy tree
/// changes, updates intent-to-add entries while preserving staged changes.
///
/// Pass `None` for `old_wc_commit` to force a reset when the previous commit is
/// unknown.
pub async fn reset_head(
    mut_repo: &mut MutableRepo,
    workspace_name: &WorkspaceName,
    workspace_root: &Path,
    (old_wc_commit, new_wc_commit): (Option<&Commit>, &Commit),
) -> Result<(), GitResetHeadError> {
    let git_backend = get_git_backend(mut_repo.store())?;
    let git_repo = git_backend.open_git_repo_at_workdir(workspace_root)?;

    let first_parent_id = &new_wc_commit.parent_ids()[0];
    let new_head_target = if first_parent_id != mut_repo.store().root_commit_id() {
        RefTarget::normal(first_parent_id.clone())
    } else {
        RefTarget::absent()
    };

    // If the first parent of the working copy has changed, reset the Git HEAD.
    let old_head_target = mut_repo.git_head(workspace_name);
    let head_changed = *old_head_target != new_head_target;
    if head_changed {
        let expected_ref = if let Some(id) = old_head_target.as_normal() {
            // We have to check the actual HEAD state because we don't record a
            // symbolic ref as such.
            let actual_head = git_repo.head()?;
            if actual_head.is_detached() {
                let id = owned_oid_from_commit_id(id);
                gix::refs::transaction::PreviousValue::MustExistAndMatch(id.into())
            } else {
                // Just overwrite symbolic ref, which is unusual. Alternatively,
                // maybe we can test the target ref by issuing noop edit.
                gix::refs::transaction::PreviousValue::MustExist
            }
        } else {
            // Just overwrite if unborn (or conflict), which is also unusual.
            gix::refs::transaction::PreviousValue::MustExist
        };
        let new_oid = new_head_target.as_normal().map(owned_oid_from_commit_id);
        update_git_head(&git_repo, expected_ref, new_oid)
            .map_err(GitResetHeadError::UpdateHeadRef)?;
        mut_repo.set_git_head_target(workspace_name, new_head_target);
    }

    let wc_changed = old_wc_commit.is_none_or(|old| {
        let parents_changed = old.parent_ids() != new_wc_commit.parent_ids();
        let wc_switched = old.change_id() != new_wc_commit.change_id();
        parents_changed || wc_switched
    });
    if head_changed || wc_changed {
        if git_repo.state().is_some() {
            clear_operation_state(&git_repo)?;
        }
        reset_index(mut_repo, &git_repo, new_wc_commit).await?;
    } else if let Some(old) = old_wc_commit
        && old.tree_ids() != new_wc_commit.tree_ids()
    {
        let lock = lock_index(&git_repo)?;
        let mut index = open_index_or_empty(&git_repo)?;
        update_intent_to_add_impl(&git_repo, &mut index, &old.tree(), &new_wc_commit.tree())
            .await?;
        debug_assert!(index.verify_entries().is_ok());
        write_locked_index(&index, lock)?;
    }
    Ok(())
}

// TODO: Polish and upstream this to `gix`.
fn clear_operation_state(git_repo: &gix::Repository) -> Result<(), GitResetHeadError> {
    // Based on the files `git2::Repository::cleanup_state` deletes; when
    // upstreaming this logic should probably become more elaborate to match
    // `git(1)` behavior.
    const STATE_FILE_NAMES: &[&str] = &[
        "MERGE_HEAD",
        "MERGE_MODE",
        "MERGE_MSG",
        "REVERT_HEAD",
        "CHERRY_PICK_HEAD",
        "BISECT_LOG",
    ];
    const STATE_DIR_NAMES: &[&str] = &["rebase-merge", "rebase-apply", "sequencer"];
    let handle_err = |err: PathError| match err.source.kind() {
        std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(err),
    };
    for file_name in STATE_FILE_NAMES {
        let path = git_repo.path().join(file_name);
        std::fs::remove_file(&path)
            .context(&path)
            .or_else(handle_err)?;
    }
    for dir_name in STATE_DIR_NAMES {
        let path = git_repo.path().join(dir_name);
        std::fs::remove_dir_all(&path)
            .context(&path)
            .or_else(handle_err)?;
    }
    Ok(())
}

async fn reset_index(
    repo: &dyn Repo,
    git_repo: &gix::Repository,
    wc_commit: &Commit,
) -> Result<(), GitResetHeadError> {
    let parent_tree = wc_commit.parent_tree(repo.index()).await?;
    // Use the merged parent tree as the Git index, allowing `git diff` to show the
    // same changes as `jj diff`. If the merged parent tree has conflicts, then the
    // Git index will also be conflicted.
    let mut index = if let Some(tree_id) = parent_tree.tree_ids().as_resolved() {
        if tree_id == repo.store().empty_tree_id() {
            // If the tree is empty, gix can fail to load the object (since Git doesn't
            // require the empty tree to actually be present in the object database), so we
            // just use an empty index directly.
            gix::index::File::from_state(
                gix::index::State::new(git_repo.object_hash()),
                git_repo.index_path(),
            )
        } else {
            // If the parent tree is resolved, we can use gix's `index_from_tree` method.
            // This is more efficient than iterating over the tree and adding each entry.
            git_repo.index_from_tree(&gix::ObjectId::from_bytes_or_panic(tree_id.as_bytes()))?
        }
    } else {
        build_index_from_merged_tree(git_repo, &parent_tree).await?
    };

    let wc_tree = wc_commit.tree();
    update_intent_to_add_impl(git_repo, &mut index, &parent_tree, &wc_tree).await?;

    // Match entries in the new index with entries in the old index, and copy stat
    // information if the entry didn't change. The lock is held from here so the
    // index can't be replaced after we read the stat information from it.
    let lock = lock_index(git_repo)?;
    let old_index = open_index_or_empty(git_repo)?;
    index
        .entries_mut_with_paths()
        .merge_join_by(old_index.entries(), |(entry, path), old_entry| {
            gix::index::Entry::cmp_filepaths(path, old_entry.path(&old_index))
                .then_with(|| entry.stage().cmp(&old_entry.stage()))
        })
        .filter_map(|merged| merged.both())
        .map(|((entry, _), old_entry)| (entry, old_entry))
        .filter(|(entry, old_entry)| entry.id == old_entry.id && entry.mode == old_entry.mode)
        .for_each(|(entry, old_entry)| entry.stat = old_entry.stat);

    debug_assert!(index.verify_entries().is_ok());

    write_locked_index(&index, lock)
}

async fn build_index_from_merged_tree(
    git_repo: &gix::Repository,
    merged_tree: &MergedTree,
) -> Result<gix::index::File, GitResetHeadError> {
    let mut index = gix::index::File::from_state(
        gix::index::State::new(git_repo.object_hash()),
        git_repo.index_path(),
    );

    let mut push_index_entry =
        |path: &RepoPath, maybe_entry: &Option<TreeValue>, stage: gix::index::entry::Stage| {
            let Some(entry) = maybe_entry else {
                return;
            };

            let (id, mode) = match entry {
                TreeValue::File {
                    id,
                    executable,
                    copy_id: _,
                } => {
                    if *executable {
                        (id.as_bytes(), gix::index::entry::Mode::FILE_EXECUTABLE)
                    } else {
                        (id.as_bytes(), gix::index::entry::Mode::FILE)
                    }
                }
                TreeValue::Symlink(id) => (id.as_bytes(), gix::index::entry::Mode::SYMLINK),
                TreeValue::Tree(_) => {
                    // This case is only possible if there is a file-directory conflict, since
                    // `MergedTree::entries` handles the recursion otherwise. We only
                    // materialize a file in the working copy for file-directory conflicts, so we
                    // don't add the tree to the index here either.
                    return;
                }
                TreeValue::GitSubmodule(id) => (id.as_bytes(), gix::index::entry::Mode::COMMIT),
            };

            let path = BStr::new(path.as_internal_file_string());

            // It is safe to push the entry because we ensure that we only add each path to
            // a stage once, and we sort the entries after we finish adding them.
            index.dangerously_push_entry(
                gix::index::entry::Stat::default(),
                gix::ObjectId::from_bytes_or_panic(id),
                gix::index::entry::Flags::from_stage(stage),
                mode,
                path,
            );
        };

    let mut has_many_sided_conflict = false;

    let mut entries = merged_tree.entries();
    while let Some((path, entry)) = entries.next().await {
        let entry = entry?;
        if let Some(resolved) = entry.as_resolved() {
            push_index_entry(&path, resolved, gix::index::entry::Stage::Unconflicted);
            continue;
        }

        let conflict = entry.simplify();
        if let [left, base, right] = conflict.as_slice() {
            // 2-sided conflicts can be represented in the Git index
            push_index_entry(&path, left, gix::index::entry::Stage::Ours);
            push_index_entry(&path, base, gix::index::entry::Stage::Base);
            push_index_entry(&path, right, gix::index::entry::Stage::Theirs);
        } else {
            // We can't represent many-sided conflicts in the Git index, so just add the
            // first side as staged. This is preferable to adding the first 2 sides as a
            // conflict, since some tools rely on being able to resolve conflicts using the
            // index, which could lead to an incorrect conflict resolution if the index
            // didn't contain all of the conflict sides. Instead, we add a dummy conflict of
            // a file named ".jj-do-not-resolve-this-conflict" to prevent the user from
            // accidentally committing the conflict markers.
            has_many_sided_conflict = true;
            push_index_entry(
                &path,
                conflict.first(),
                gix::index::entry::Stage::Unconflicted,
            );
        }
    }

    // Required after `dangerously_push_entry` for correctness. We use do a lookup
    // in the index after this, so it must be sorted before we do the lookup.
    index.sort_entries();

    // If the conflict had an unrepresentable conflict and the dummy file path isn't
    // already added in the index, add a dummy file as a conflict.
    if has_many_sided_conflict
        && index
            .entry_index_by_path(INDEX_DUMMY_CONFLICT_FILE.into())
            .is_err()
    {
        let file_blob = git_repo.write_blob(
            b"The working copy commit contains conflicts which cannot be resolved using Git.\n",
        )?;
        index.dangerously_push_entry(
            gix::index::entry::Stat::default(),
            file_blob.detach(),
            gix::index::entry::Flags::from_stage(gix::index::entry::Stage::Ours),
            gix::index::entry::Mode::FILE,
            INDEX_DUMMY_CONFLICT_FILE.into(),
        );
        // We need to sort again for correctness before writing the index file since we
        // added a new entry.
        index.sort_entries();
    }

    Ok(index)
}

/// Diff `old_tree` to `new_tree` and mark added files as intent-to-add in the
/// Git index. Also removes current intent-to-add entries in the index if they
/// were removed in the diff.
///
/// Should be called when the diff between the working-copy commit and its
/// parent(s) has changed.
pub async fn update_intent_to_add(
    repo: &dyn Repo,
    workspace_root: &Path,
    old_tree: &MergedTree,
    new_tree: &MergedTree,
) -> Result<(), GitResetHeadError> {
    let git_backend = get_git_backend(repo.store())?;
    let git_repo = git_backend.open_git_repo_at_workdir(workspace_root)?;
    let lock = lock_index(&git_repo)?;
    let mut index = open_index_or_empty(&git_repo)?;
    update_intent_to_add_impl(&git_repo, &mut index, old_tree, new_tree).await?;
    debug_assert!(index.verify_entries().is_ok());
    write_locked_index(&index, lock)
}

/// How long to wait for a concurrent process to release `index.lock`.
const INDEX_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// Acquires `index.lock` for the Git index, the same lock Git takes when
/// updating the index.
///
/// Take the lock before reading the index and hold it until the modified index
/// is written by `write_locked_index()`. Otherwise, changes made by Git (e.g.
/// `git add`) between our read and write would be lost.
///
/// If the lock is already held, retries for a short while. Git commands such as
/// `git status`, which IDEs often run in the background, briefly take the lock
/// to refresh stat information.
fn lock_index(git_repo: &gix::Repository) -> Result<gix::lock::File, GitResetHeadError> {
    let lock = gix::lock::File::acquire_to_update_resource(
        git_repo.index_path(),
        gix::lock::acquire::Fail::AfterDurationWithBackoff(INDEX_LOCK_TIMEOUT),
        None,
        Default::default(),
    )?;
    Ok(lock)
}

/// Writes `index` to the lock file and atomically replaces the Git index with
/// it.
fn write_locked_index(
    index: &gix::index::File,
    lock: gix::lock::File,
) -> Result<(), GitResetHeadError> {
    debug_assert_eq!(lock.resource_path(), index.path());
    let mut out = std::io::BufWriter::new(lock);
    index.write_to(&mut out, gix::index::write::Options::default())?;
    let lock = out.into_inner().map_err(|err| {
        let (source, out) = err.into_parts();
        let path = out.get_ref().lock_path().to_owned();
        PathError { path, source }
    })?;
    lock.commit()
        .map_err(|err| err.error)
        .context(index.path())?;
    Ok(())
}

/// Reads the Git index from disk, or returns an empty index if there's none.
///
/// Unlike `gix::Repository::index_or_empty()`, this bypasses the index cache
/// shared by all handles of the repository. That cache is invalidated based on
/// the file's mtime, which may not change between writes made in quick
/// succession (notably on Windows), so `index_or_empty()` may return stale
/// entries. Callers that modify the index and write it back must not lose
/// concurrent changes such as entries staged by `git add`.
pub fn open_index_or_empty(
    git_repo: &gix::Repository,
) -> Result<gix::index::File, GitResetHeadError> {
    match git_repo.open_index() {
        Ok(index) => Ok(index),
        Err(err)
            if err
                .downcast_any_ref::<gix::index::file::init::OpenError>()
                .is_some_and(|err| {
                    err.source.kind() == std::io::ErrorKind::NotFound
                        && err.path == git_repo.index_path()
                }) =>
        {
            Ok(gix::index::File::from_state(
                gix::index::State::new(git_repo.object_hash()),
                git_repo.index_path(),
            ))
        }
        Err(err) => Err(err.into()),
    }
}

async fn update_intent_to_add_impl(
    git_repo: &gix::Repository,
    index: &mut gix::index::File,
    old_tree: &MergedTree,
    new_tree: &MergedTree,
) -> Result<(), GitResetHeadError> {
    let mut diff_stream = old_tree.diff(new_tree, &EverythingMatcher);
    let mut added_paths = vec![];
    let mut removed_paths = HashSet::new();
    let mut mode_changed_paths = vec![];
    while let Some(TreeDiffEntry { path, values }) = diff_stream.next().await {
        let values = values?;
        if values.before.is_absent() {
            let executable = match values.after.as_normal() {
                Some(TreeValue::File {
                    id: _,
                    executable,
                    copy_id: _,
                }) => *executable,
                Some(TreeValue::Symlink(_)) => false,
                _ => {
                    continue;
                }
            };
            if index
                .entry_index_by_path(BStr::new(path.as_internal_file_string()))
                .is_err()
            {
                added_paths.push((BString::from(path.into_internal_string()), executable));
            }
        } else if values.after.is_absent() {
            removed_paths.insert(BString::from(path.into_internal_string()));
        } else if let (Some(before), Some(after)) =
            (values.before.as_normal(), values.after.as_normal())
            && let (
                TreeValue::File {
                    executable: before_executable,
                    ..
                },
                TreeValue::File {
                    executable: after_executable,
                    ..
                },
            ) = (before, after)
            && before_executable != after_executable
        {
            mode_changed_paths.push((
                BString::from(path.into_internal_string()),
                *after_executable,
            ));
        }
    }

    if added_paths.is_empty() && removed_paths.is_empty() && mode_changed_paths.is_empty() {
        return Ok(());
    }

    for (path, executable) in mode_changed_paths {
        // Update the mode of an existing intent-to-add entry. jj doesn't
        // maintain a copy of the Git index, so entries the user may have
        // modified (including conflicted ones) are left untouched; the
        // mode would be corrected by the next full index reset.
        if let Ok(entry_index) = index.entry_index_by_path(BStr::new(&path)) {
            let entry = &mut index.entries_mut()[entry_index];
            if entry.stage() == gix::index::entry::Stage::Unconflicted
                && entry
                    .flags
                    .contains(gix::index::entry::Flags::INTENT_TO_ADD)
            {
                entry.mode = if executable {
                    gix::index::entry::Mode::FILE_EXECUTABLE
                } else {
                    gix::index::entry::Mode::FILE
                };
            }
        }
    }

    if !added_paths.is_empty() {
        // We need to write the empty blob, otherwise `jj util gc` will report an error.
        let empty_blob = git_repo.write_blob(b"")?.detach();
        for (path, executable) in added_paths {
            // We have checked that the index doesn't have this entry
            index.dangerously_push_entry(
                gix::index::entry::Stat::default(),
                empty_blob,
                gix::index::entry::Flags::INTENT_TO_ADD | gix::index::entry::Flags::EXTENDED,
                if executable {
                    gix::index::entry::Mode::FILE_EXECUTABLE
                } else {
                    gix::index::entry::Mode::FILE
                },
                path.as_ref(),
            );
        }
    }
    if !removed_paths.is_empty() {
        index.remove_entries(|_size, path, entry| {
            entry
                .flags
                .contains(gix::index::entry::Flags::INTENT_TO_ADD)
                && removed_paths.contains(path)
        });
    }

    index.sort_entries();

    // The entry mutations above (`dangerously_push_entry`, `remove_entries`,
    // `sort_entries`) do not invalidate the cache-tree (TREE) extension loaded
    // from disk, and `gix::index::File::write()` re-emits it as-is. Its own
    // docs prescribe this discard: "Until the tree-cache is updated on write
    // (see gitoxide#2421), remove it with `State::remove_tree()` before writing
    // whenever entries were changed." Otherwise the written index carries a
    // stale, under-counted cache-tree; an external `git add` that later
    // rebuilds it trusts those child counts and emits a doubled subtree entry,
    // which `git fsck` reports as duplicateEntries.
    index.remove_tree();

    Ok(())
}

/// Error from adding, removing, or modifying Git remotes.
#[derive(Debug, Error)]
pub enum GitRemoteManagementError {
    /// No remote with the given name exists.
    #[error("No git remote named '{}'", .0.as_symbol())]
    NoSuchRemote(RemoteNameBuf),
    /// A remote with the given name already exists.
    #[error("Git remote named '{}' already exists", .0.as_symbol())]
    RemoteAlreadyExists(RemoteNameBuf),
    /// The remote name is not usable by jj.
    #[error(transparent)]
    RemoteName(#[from] GitRemoteNameError),
    /// The remote has configuration that jj cannot update.
    #[error("Git remote named '{}' has nonstandard configuration", .0.as_symbol())]
    NonstandardConfiguration(RemoteNameBuf),
    /// Failed to save the Git config.
    #[error("Error saving Git configuration")]
    GitConfigSaveError(#[source] std::io::Error),
    /// Unexpected error from the Git repo.
    #[error("Unexpected Git error when managing remotes")]
    InternalGitError(#[from] gix::Error),
    /// The repo is not backed by a [`GitBackend`].
    #[error(transparent)]
    UnexpectedBackend(#[from] UnexpectedGitBackendError),
    /// Failed to expand ref patterns to refspecs.
    #[error(transparent)]
    RefExpansionError(#[from] GitRefExpansionError),
}

fn default_fetch_refspec(remote: &RemoteName) -> String {
    format!(
        "+refs/heads/*:{REMOTE_BOOKMARK_REF_NAMESPACE}{remote}/*",
        remote = remote.as_str()
    )
}

fn add_ref(
    name: gix::refs::FullName,
    target: gix::refs::Target,
    message: BString,
) -> gix::refs::transaction::RefEdit {
    gix::refs::transaction::RefEdit {
        change: gix::refs::transaction::Change::Update {
            log: gix::refs::transaction::LogChange {
                mode: gix::refs::transaction::RefLog::AndReference,
                force_create_reflog: false,
                message,
            },
            expected: gix::refs::transaction::PreviousValue::MustNotExist,
            new: target,
        },
        name,
        deref: false,
    }
}

fn remove_ref(reference: gix::Reference) -> gix::refs::transaction::RefEdit {
    gix::refs::transaction::RefEdit {
        change: gix::refs::transaction::Change::Delete {
            expected: gix::refs::transaction::PreviousValue::MustExistAndMatch(
                reference.target().into_owned(),
            ),
            log: gix::refs::transaction::RefLog::AndReference,
        },
        name: reference.name().to_owned(),
        deref: false,
    }
}

/// Save an edited [`gix::config::File`] to its original location on disk.
///
/// Note that the resulting configuration changes are *not* persisted to the
/// originating [`gix::Repository`]! The repository must be reloaded with the
/// new configuration if necessary.
pub fn save_git_config(config: &gix::config::File) -> std::io::Result<()> {
    let mut config_file = File::create(
        config
            .meta()
            .path
            .as_ref()
            .expect("Git repository to have a config file"),
    )?;
    config.write_to_filter(&mut config_file, |section| section.meta() == config.meta())
}

fn save_remote(
    config: &mut gix::config::File,
    remote_name: &RemoteName,
    remote: &mut gix::Remote,
) -> Result<(), GitRemoteManagementError> {
    // Work around the gitoxide remote management bug
    // <https://github.com/GitoxideLabs/gitoxide/issues/1951> by adding
    // an empty section.
    //
    // Note that this will produce useless empty sections if we ever
    // support remote configuration keys other than `fetch` and `url`.
    config.new_section("remote", remote_name.as_str())?;
    remote.save_as_to(remote_name.as_str(), config)?;
    Ok(())
}

fn git_config_branch_section_ids_by_remote(
    config: &gix::config::File,
    remote_name: &RemoteName,
) -> Result<Vec<gix::config::file::SectionId>, GitRemoteManagementError> {
    config
        .sections_by_name("branch")
        .into_iter()
        .flatten()
        .filter_map(|section| {
            let remote_values = section.values("remote");
            let push_remote_values = section.values("pushRemote");
            if !remote_values
                .iter()
                .chain(push_remote_values.iter())
                .any(|branch_remote_name| branch_remote_name == remote_name.as_str())
            {
                return None;
            }
            // https://github.com/jj-vcs/jj/issues/6984#issuecomment-3073761797
            let is_supported_key = |name: &str| -> bool {
                name.eq_ignore_ascii_case("remote")
                    || name.eq_ignore_ascii_case("merge")
                    || name.eq_ignore_ascii_case("rebase")
            };
            if remote_values.len() > 1
                || push_remote_values.len() > 1
                || !section.value_names().all(|name| is_supported_key(&name))
            {
                return Some(Err(GitRemoteManagementError::NonstandardConfiguration(
                    remote_name.to_owned(),
                )));
            }
            Some(Ok(section.id()))
        })
        .collect()
}

fn rename_remote_in_git_branch_config_sections(
    config: &mut gix::config::File,
    old_remote_name: &RemoteName,
    new_remote_name: &RemoteName,
) -> Result<(), GitRemoteManagementError> {
    for id in git_config_branch_section_ids_by_remote(config, old_remote_name)? {
        config
            .section_mut_by_id(id)
            .expect("found section to exist")
            .set("remote", new_remote_name.as_str())
            .expect("'remote' to be a valid value name");
    }
    Ok(())
}

fn remove_remote_git_branch_config_sections(
    config: &mut gix::config::File,
    remote_name: &RemoteName,
) -> Result<(), GitRemoteManagementError> {
    for id in git_config_branch_section_ids_by_remote(config, remote_name)? {
        config
            .remove_section_by_id(id)
            .expect("removed section to exist");
    }
    Ok(())
}

fn remove_remote_git_config_sections(
    config: &mut gix::config::File,
    remote_name: &RemoteName,
) -> Result<(), GitRemoteManagementError> {
    let section_ids_to_remove: Vec<_> = config
        .sections_by_name("remote")
        .into_iter()
        .flatten()
        .filter(|section| {
            section.header().subsection_name() == Some(BStr::new(remote_name.as_str()))
        })
        .map(|section| {
            if section.value_names().any(|name| {
                !name.eq_ignore_ascii_case("url")
                    && !name.eq_ignore_ascii_case("fetch")
                    && !name.eq_ignore_ascii_case("tagOpt")
            }) {
                return Err(GitRemoteManagementError::NonstandardConfiguration(
                    remote_name.to_owned(),
                ));
            }
            Ok(section.id())
        })
        .try_collect()?;
    for id in section_ids_to_remove {
        config
            .remove_section_by_id(id)
            .expect("removed section to exist");
    }
    Ok(())
}

/// Returns a sorted list of configured remote names.
pub fn get_all_remote_names(
    store: &Store,
) -> Result<Vec<RemoteNameBuf>, UnexpectedGitBackendError> {
    let git_repo = get_git_repo(store)?;
    Ok(iter_remote_names(&git_repo).collect())
}

fn iter_remote_names(git_repo: &gix::Repository) -> impl Iterator<Item = RemoteNameBuf> {
    git_repo
        .remote_names()
        .into_iter()
        // ignore non-UTF-8 remote names which we don't support
        .filter_map(|name| String::from_utf8(name.into()).ok())
        .map(RemoteNameBuf::from)
        // exclude empty [remote "<name>"] section
        .filter(|name| try_find_active_remote_inner(git_repo, name).is_some())
}

/// Finds a configured remote with the given `name`. Returns `None` if it
/// doesn't exist or has no fetch or push URLs.
pub fn try_find_active_remote<'a>(
    git_repo: &'a gix::Repository,
    name: &RemoteName,
) -> Result<Option<gix::Remote<'a>>, GitRemoteManagementError> {
    try_find_active_remote_inner(git_repo, name)
        .transpose()
        .map_err(GitRemoteManagementError::InternalGitError)
}

fn try_find_active_remote_inner<'a>(
    git_repo: &'a gix::Repository,
    name: &RemoteName,
) -> Option<gix::Result<gix::Remote<'a>>> {
    // Since gix v0.86.0, try_find_remote() no longer filters out remotes
    // without configured URLs.
    git_repo
        .try_find_remote(name.as_str())
        .filter(|result| match result {
            Ok(remote) => {
                remote.url(gix::remote::Direction::Fetch).is_some()
                    || remote.url(gix::remote::Direction::Push).is_some()
            }
            Err(_) => true,
        })
}

/// Adds a Git remote with the given fetch URL and optional push URL.
pub fn add_remote(
    mut_repo: &mut MutableRepo,
    remote_name: &RemoteName,
    url: &str,
    push_url: Option<&str>,
) -> Result<(), GitRemoteManagementError> {
    let git_repo = get_git_repo(mut_repo.store())?;

    validate_remote_name(remote_name)?;

    if try_find_active_remote_inner(&git_repo, remote_name).is_some() {
        return Err(GitRemoteManagementError::RemoteAlreadyExists(
            remote_name.to_owned(),
        ));
    }

    let mut remote = git_repo
        .remote_at(url)?
        .with_refspecs(
            [default_fetch_refspec(remote_name).as_bytes()],
            gix::remote::Direction::Fetch,
        )
        .expect("default refspec to be valid");

    if let Some(push_url) = push_url {
        remote = remote.with_push_url(push_url)?;
    }

    let mut config = git_repo.config_snapshot().clone();
    save_remote(&mut config, remote_name, &mut remote)?;
    save_git_config(&config).map_err(GitRemoteManagementError::GitConfigSaveError)?;

    mut_repo.ensure_remote(remote_name);

    Ok(())
}

/// Removes a Git remote along with its remote bookmarks and tags.
pub fn remove_remote(
    mut_repo: &mut MutableRepo,
    remote_name: &RemoteName,
) -> Result<(), GitRemoteManagementError> {
    let mut git_repo = get_git_repo(mut_repo.store())?;

    if try_find_active_remote_inner(&git_repo, remote_name).is_none() {
        return Err(GitRemoteManagementError::NoSuchRemote(
            remote_name.to_owned(),
        ));
    }

    let mut config = git_repo.config_snapshot().clone();
    remove_remote_git_branch_config_sections(&mut config, remote_name)?;
    remove_remote_git_config_sections(&mut config, remote_name)?;
    save_git_config(&config).map_err(GitRemoteManagementError::GitConfigSaveError)?;

    remove_remote_git_refs(&mut git_repo, remote_name)?;

    if remote_name != REMOTE_NAME_FOR_LOCAL_GIT_REPO {
        remove_remote_refs(mut_repo, remote_name);
    }

    Ok(())
}

fn remove_remote_git_refs(git_repo: &mut gix::Repository, remote: &RemoteName) -> gix::Result<()> {
    let bookmark_prefix = format!(
        "{REMOTE_BOOKMARK_REF_NAMESPACE}{remote}/",
        remote = remote.as_str()
    );
    let fetch_bookmark_prefix = format!(
        "{FETCH_BOOKMARK_REF_NAMESPACE}{remote}/",
        remote = remote.as_str()
    );
    let tag_prefix = format!(
        "{REMOTE_TAG_REF_NAMESPACE}{remote}/",
        remote = remote.as_str()
    );
    let refs = git_repo.references()?;
    let edits: Vec<_> = itertools::chain!(
        refs.prefixed(bookmark_prefix.as_str())?.map_ok(remove_ref),
        refs.prefixed(fetch_bookmark_prefix.as_str())?
            .map_ok(remove_ref),
        refs.prefixed(tag_prefix.as_str())?.map_ok(remove_ref),
    )
    .try_collect()?;
    git_repo.edit_references(edits)?;
    Ok(())
}

fn remove_remote_refs(mut_repo: &mut MutableRepo, remote: &RemoteName) {
    mut_repo.remove_remote(remote);
    let prefix = format!(
        "{REMOTE_BOOKMARK_REF_NAMESPACE}{remote}/",
        remote = remote.as_str()
    );
    let git_refs_to_delete = mut_repo
        .view()
        .git_refs()
        .keys()
        .filter(|&r| r.as_str().starts_with(&prefix))
        .cloned()
        .collect_vec();
    for git_ref in git_refs_to_delete {
        mut_repo.set_git_ref_target(&git_ref, RefTarget::absent());
    }
}

/// Renames a Git remote along with its remote bookmarks and tags.
pub fn rename_remote(
    mut_repo: &mut MutableRepo,
    old_remote_name: &RemoteName,
    new_remote_name: &RemoteName,
) -> Result<(), GitRemoteManagementError> {
    let mut git_repo = get_git_repo(mut_repo.store())?;

    validate_remote_name(new_remote_name)?;

    let mut remote = try_find_active_remote(&git_repo, old_remote_name)?
        .ok_or_else(|| GitRemoteManagementError::NoSuchRemote(old_remote_name.to_owned()))?;

    if try_find_active_remote_inner(&git_repo, new_remote_name).is_some() {
        return Err(GitRemoteManagementError::RemoteAlreadyExists(
            new_remote_name.to_owned(),
        ));
    }

    match (
        remote.refspecs(gix::remote::Direction::Fetch),
        remote.refspecs(gix::remote::Direction::Push),
    ) {
        ([refspec], [])
            if refspec.to_ref().to_bstring()
                == default_fetch_refspec(old_remote_name).as_bytes() => {}
        _ => {
            return Err(GitRemoteManagementError::NonstandardConfiguration(
                old_remote_name.to_owned(),
            ));
        }
    }

    remote
        .replace_refspecs(
            [default_fetch_refspec(new_remote_name).as_bytes()],
            gix::remote::Direction::Fetch,
        )
        .expect("default refspec to be valid");

    let mut config = git_repo.config_snapshot().clone();
    save_remote(&mut config, new_remote_name, &mut remote)?;
    rename_remote_in_git_branch_config_sections(&mut config, old_remote_name, new_remote_name)?;
    remove_remote_git_config_sections(&mut config, old_remote_name)?;
    save_git_config(&config).map_err(GitRemoteManagementError::GitConfigSaveError)?;

    rename_remote_git_refs(&mut git_repo, old_remote_name, new_remote_name)?;

    if old_remote_name != REMOTE_NAME_FOR_LOCAL_GIT_REPO {
        rename_remote_refs(mut_repo, old_remote_name, new_remote_name);
    }

    Ok(())
}

fn rename_remote_git_refs(
    git_repo: &mut gix::Repository,
    old_remote_name: &RemoteName,
    new_remote_name: &RemoteName,
) -> gix::Result<()> {
    let to_prefixes = |namespace: &str| {
        (
            format!("{namespace}{remote}/", remote = old_remote_name.as_str()),
            format!("{namespace}{remote}/", remote = new_remote_name.as_str()),
        )
    };
    let to_rename_edits = {
        let ref_log_message = BString::from(format!(
            "renamed remote {old_remote_name} to {new_remote_name}",
            old_remote_name = old_remote_name.as_symbol(),
            new_remote_name = new_remote_name.as_symbol(),
        ));
        move |old_prefix: &str, new_prefix: &str, old_ref: gix::Reference| {
            let new_name = BString::new(
                [
                    new_prefix.as_bytes(),
                    &old_ref.name().as_bstr()[old_prefix.len()..],
                ]
                .concat(),
            );
            [
                add_ref(
                    new_name.try_into().expect("new ref name to be valid"),
                    old_ref.target().into_owned(),
                    ref_log_message.clone(),
                ),
                remove_ref(old_ref),
            ]
        }
    };

    let (old_bookmark_prefix, new_bookmark_prefix) = to_prefixes(REMOTE_BOOKMARK_REF_NAMESPACE);
    let (old_fetch_bookmark_prefix, new_fetch_bookmark_prefix) =
        to_prefixes(FETCH_BOOKMARK_REF_NAMESPACE);
    let (old_tag_prefix, new_tag_prefix) = to_prefixes(REMOTE_TAG_REF_NAMESPACE);
    let refs = git_repo.references()?;
    let edits: Vec<_> = itertools::chain!(
        refs.prefixed(old_bookmark_prefix.as_str())?
            .map_ok(|old_ref| to_rename_edits(&old_bookmark_prefix, &new_bookmark_prefix, old_ref)),
        refs.prefixed(old_fetch_bookmark_prefix.as_str())?
            .map_ok(|old_ref| to_rename_edits(
                &old_fetch_bookmark_prefix,
                &new_fetch_bookmark_prefix,
                old_ref
            )),
        refs.prefixed(old_tag_prefix.as_str())?
            .map_ok(|old_ref| to_rename_edits(&old_tag_prefix, &new_tag_prefix, old_ref)),
    )
    .flatten_ok()
    .try_collect()?;
    git_repo.edit_references(edits)?;
    Ok(())
}

/// Sets the new URLs on the remote. If a URL of given kind is not provided, it
/// is not changed. I.e. it is not possible to remove a fetch/push URL from a
/// remote using this method.
pub fn set_remote_urls(
    store: &Store,
    remote_name: &RemoteName,
    new_url: Option<&str>,
    new_push_url: Option<&str>,
) -> Result<(), GitRemoteManagementError> {
    // quick sanity check
    if new_url.is_none() && new_push_url.is_none() {
        return Ok(());
    }

    let git_repo = get_git_repo(store)?;

    validate_remote_name(remote_name)?;

    let Some(result) = git_repo.try_find_remote_without_url_rewrite(remote_name.as_str()) else {
        return Err(GitRemoteManagementError::NoSuchRemote(
            remote_name.to_owned(),
        ));
    };
    let mut remote = result?;

    if let Some(url) = new_url {
        remote = remote.with_url(url)?;
    }

    if let Some(url) = new_push_url {
        remote = remote.with_push_url(url)?;
    }

    let mut config = git_repo.config_snapshot().clone();
    save_remote(&mut config, remote_name, &mut remote)?;
    save_git_config(&config).map_err(GitRemoteManagementError::GitConfigSaveError)?;

    Ok(())
}

fn rename_remote_refs(
    mut_repo: &mut MutableRepo,
    old_remote_name: &RemoteName,
    new_remote_name: &RemoteName,
) {
    mut_repo.rename_remote(old_remote_name.as_ref(), new_remote_name.as_ref());
    let prefix = format!(
        "{REMOTE_BOOKMARK_REF_NAMESPACE}{remote}/",
        remote = old_remote_name.as_str()
    );
    let git_refs = mut_repo
        .view()
        .git_refs()
        .iter()
        .filter_map(|(old, target)| {
            old.as_str().strip_prefix(&prefix).map(|p| {
                let new: GitRefNameBuf = format!(
                    "{REMOTE_BOOKMARK_REF_NAMESPACE}{remote}/{p}",
                    remote = new_remote_name.as_str()
                )
                .into();
                (old.clone(), new, target.clone())
            })
        })
        .collect_vec();
    for (old, new, target) in git_refs {
        mut_repo.set_git_ref_target(&old, RefTarget::absent());
        mut_repo.set_git_ref_target(&new, target);
    }
}

const INVALID_REFSPEC_CHARS: [char; 5] = [':', '^', '?', '[', ']'];

/// Error from [`GitFetch`].
#[derive(Error, Debug)]
pub enum GitFetchError {
    /// No remote with the given name exists.
    #[error("No git remote named '{}'", .0.as_symbol())]
    NoSuchRemote(RemoteNameBuf),
    /// The fetch source is not a valid Git ref name or full commit ID.
    #[error("Invalid Git ref or commit ID: {fetch_source}")]
    InvalidSource {
        /// The source supplied by the caller.
        fetch_source: String,
    },
    /// The remote has no matching ref or commit ID.
    #[error("Git remote '{}' has no ref or commit ID matching '{fetch_source}'", remote.as_symbol())]
    NoSuchSource {
        /// The remote queried for the source.
        remote: RemoteNameBuf,
        /// The requested ref or commit ID.
        fetch_source: String,
    },
    /// The fetched object could not be peeled to a commit.
    #[error("Ref or object ID '{fetch_source}' on Git remote '{}' does not resolve to a commit", remote.as_symbol())]
    NotACommit {
        /// The remote that provided the object.
        remote: RemoteNameBuf,
        /// The requested ref or object ID.
        fetch_source: String,
    },
    /// Failed to remove the temporary refs used for the fetch.
    #[error("Failed to clean up temporary Git refs")]
    TemporaryRefCleanup(#[source] gix::Error),
    /// The remote name is not usable by jj.
    #[error(transparent)]
    RemoteName(#[from] GitRemoteNameError),
    /// Failed to expand ref patterns to refspecs.
    #[error(transparent)]
    RefExpansion(#[from] GitRefExpansionError),
    /// The repo is not backed by a [`GitBackend`].
    #[error(transparent)]
    UnexpectedBackend(#[from] UnexpectedGitBackendError),
    /// Git rejected updates of the listed refs.
    #[error("Failed to update refs: {}", .0.iter().map(|n| n.as_symbol()).join(", "))]
    RejectedUpdates(Vec<GitRefNameBuf>),
    /// Failed to delete stale refs.
    #[error("Failed to prune stale refs")]
    FailedToPrune(#[source] gix::Error),
    /// Error from the Git subprocess.
    #[error(transparent)]
    Subprocess(#[from] GitSubprocessError),
}

impl GitFetchError {
    /// Returns true if the fetch failed because the remote repository uses a
    /// different object format.
    pub fn is_object_format_mismatch(&self) -> bool {
        matches!(
            self,
            Self::Subprocess(GitSubprocessError::ObjectFormatMismatch)
        )
    }
}

/// Error from [`load_default_fetch_bookmarks()`].
#[derive(Error, Debug)]
pub enum GitDefaultRefspecError {
    /// No remote with the given name exists.
    #[error("No git remote named '{}'", .0.as_symbol())]
    NoSuchRemote(RemoteNameBuf),
    /// The remote's configuration is invalid.
    #[error("Invalid configuration for remote `{}`", .0.as_symbol())]
    InvalidRemoteConfiguration(RemoteNameBuf, #[source] gix::Error),
}

struct FetchedRefs {
    remote: RemoteNameBuf,
    bookmark_matcher: StringMatcher,
    tag_matcher: StringMatcher,
}

/// Name patterns that will be transformed to Git refspecs.
#[derive(Clone, Debug)]
pub struct GitFetchRefExpression {
    /// Matches bookmark or branch names.
    pub bookmark: StringExpression,
    /// Matches tag names.
    ///
    /// Tags matching this expression will be fetched as "remote tags" and
    /// merged with tracking local tags. This is different from `git fetch`,
    /// which would directly update local tags.
    pub tag: StringExpression,
}

/// Error from converting ref patterns to Git refspecs.
#[derive(Error, Debug)]
pub enum GitRefExpansionError {
    /// Error in the structure of the pattern expression.
    #[error(transparent)]
    Expression(#[from] GitRefExpressionError),
    /// A pattern cannot be represented as a Git refspec glob.
    #[error(
        "Invalid branch pattern provided. When fetching, branch names and globs may not contain the characters `{chars}`, and a glob may contain at most one `*`",
        chars = INVALID_REFSPEC_CHARS.iter().join("`, `")
    )]
    InvalidBranchPattern(StringPattern),
}

/// Expand a list of branch string patterns to refspecs to fetch
fn expand_fetch_refspecs(
    remote: &RemoteName,
    expr: &GitFetchRefExpression,
) -> Result<(Vec<RefSpec>, Vec<NegativeRefSpec>), GitRefExpansionError> {
    let (positive_bookmarks, negative_bookmarks) =
        split_into_positive_negative_patterns(&expr.bookmark)?;
    let (positive_tags, negative_tags) = split_into_positive_negative_patterns(&expr.tag)?;

    let refspecs = itertools::chain(
        positive_bookmarks
            .iter()
            .map(|&pattern| pattern_to_refspec_glob(pattern))
            .map_ok(|glob| {
                RefSpec::forced(
                    format!("refs/heads/{glob}"),
                    format!(
                        "{FETCH_BOOKMARK_REF_NAMESPACE}{remote}/{glob}",
                        remote = remote.as_str(),
                    ),
                )
            }),
        positive_tags
            .iter()
            .map(|&pattern| pattern_to_refspec_glob(pattern))
            .map_ok(|glob| {
                RefSpec::forced(
                    format!("refs/tags/{glob}"),
                    format!(
                        "{REMOTE_TAG_REF_NAMESPACE}{remote}/{glob}",
                        remote = remote.as_str()
                    ),
                )
            }),
    )
    .try_collect()?;

    let negative_refspecs = itertools::chain(
        negative_bookmarks
            .iter()
            .map(|&pattern| pattern_to_refspec_glob(pattern))
            .map_ok(|glob| NegativeRefSpec::new(format!("refs/heads/{glob}"))),
        negative_tags
            .iter()
            .map(|&pattern| pattern_to_refspec_glob(pattern))
            .map_ok(|glob| NegativeRefSpec::new(format!("refs/tags/{glob}"))),
    )
    .try_collect()?;

    Ok((refspecs, negative_refspecs))
}

fn pattern_to_refspec_glob(pattern: &StringPattern) -> Result<Cow<'_, str>, GitRefExpansionError> {
    pattern
        .to_glob()
        // This triggered by non-glob `*`s in addition to INVALID_REFSPEC_CHARS
        // because `to_glob()` escapes such `*`s as `[*]`.
        .filter(|glob| !glob.contains(INVALID_REFSPEC_CHARS))
        // `*`s escaped by `to_glob()` as `[*]` have already been rejected above,
        // so count the remaining `*`s; git refspecs allow at most one.
        .filter(|glob| glob.matches('*').count() <= 1)
        .ok_or_else(|| GitRefExpansionError::InvalidBranchPattern(pattern.clone()))
}

/// Error indicating that a string expression cannot be expressed as Git refspecs.
#[derive(Debug, Error)]
pub enum GitRefExpressionError {
    /// `~` was used in a sub-expression.
    #[error("Cannot use `~` in sub expression")]
    NestedNotIn,
    /// `&` was used in a sub-expression.
    #[error("Cannot use `&` in sub expression")]
    NestedIntersection,
    /// `&` was used between positive expressions.
    #[error("Cannot use `&` for positive expressions")]
    PositiveIntersection,
}

/// Splits string matcher expression into Git-compatible `(positive | ...) &
/// ~(negative | ...)` form.
fn split_into_positive_negative_patterns(
    expr: &StringExpression,
) -> Result<(Vec<&StringPattern>, Vec<&StringPattern>), GitRefExpressionError> {
    static ALL: StringPattern = StringPattern::all();

    // Outer expression is considered an intersection of
    // - zero or one union of positive expressions
    // - zero or more unions of negative expressions
    // e.g.
    // - `a`                (1+)
    // - `~a&~b`            (1-, 1-)
    // - `(a|b)&~(c|d)&~e`  (2+, 2-, 1-)
    //
    // No negation nor intersection is allowed under union or not-in nodes.
    // - `a|~b`             (incompatible with Git refspecs)
    // - `~(~a&~b)`         (equivalent to `a|b`, but unsupported)
    // - `(a&~b)&(~c&~d)`   (equivalent to `a&~b&~c&~d`, but unsupported)

    fn visit_positive<'a>(
        expr: &'a StringExpression,
        positives: &mut Vec<&'a StringPattern>,
        negatives: &mut Vec<&'a StringPattern>,
    ) -> Result<(), GitRefExpressionError> {
        match expr {
            StringExpression::Pattern(pattern) => {
                positives.push(pattern);
                Ok(())
            }
            StringExpression::NotIn(complement) => {
                positives.push(&ALL);
                visit_negative(complement, negatives)
            }
            StringExpression::Union(expr1, expr2) => visit_union(expr1, expr2, positives),
            StringExpression::Intersection(expr1, expr2) => {
                match (expr1.as_ref(), expr2.as_ref()) {
                    (other, StringExpression::NotIn(complement))
                    | (StringExpression::NotIn(complement), other) => {
                        visit_positive(other, positives, negatives)?;
                        visit_negative(complement, negatives)
                    }
                    _ => Err(GitRefExpressionError::PositiveIntersection),
                }
            }
        }
    }

    fn visit_negative<'a>(
        expr: &'a StringExpression,
        negatives: &mut Vec<&'a StringPattern>,
    ) -> Result<(), GitRefExpressionError> {
        match expr {
            StringExpression::Pattern(pattern) => {
                negatives.push(pattern);
                Ok(())
            }
            StringExpression::NotIn(_) => Err(GitRefExpressionError::NestedNotIn),
            StringExpression::Union(expr1, expr2) => visit_union(expr1, expr2, negatives),
            StringExpression::Intersection(_, _) => Err(GitRefExpressionError::NestedIntersection),
        }
    }

    fn visit_union<'a>(
        expr1: &'a StringExpression,
        expr2: &'a StringExpression,
        patterns: &mut Vec<&'a StringPattern>,
    ) -> Result<(), GitRefExpressionError> {
        visit_union_sub(expr1, patterns)?;
        visit_union_sub(expr2, patterns)
    }

    fn visit_union_sub<'a>(
        expr: &'a StringExpression,
        patterns: &mut Vec<&'a StringPattern>,
    ) -> Result<(), GitRefExpressionError> {
        match expr {
            StringExpression::Pattern(pattern) => {
                patterns.push(pattern);
                Ok(())
            }
            StringExpression::NotIn(_) => Err(GitRefExpressionError::NestedNotIn),
            StringExpression::Union(expr1, expr2) => visit_union(expr1, expr2, patterns),
            StringExpression::Intersection(_, _) => Err(GitRefExpressionError::NestedIntersection),
        }
    }

    let mut positives = Vec::new();
    let mut negatives = Vec::new();
    visit_positive(expr, &mut positives, &mut negatives)?;
    // Don't generate uninteresting patterns for `~*` (= none). `x~*`, `~(x|*)`,
    // etc. aren't special-cased because `x` may be Git-incompatible pattern.
    if positives.iter().all(|pattern| pattern.is_all())
        && !negatives.is_empty()
        && negatives.iter().all(|pattern| pattern.is_all())
    {
        Ok((vec![], vec![]))
    } else {
        Ok((positives, negatives))
    }
}

/// A list of fetch refspecs configured within a remote that were ignored during
/// an expansion. Callers should consider displaying these in the UI as
/// appropriate.
#[derive(Debug)]
#[must_use = "warnings should be surfaced in the UI"]
pub struct IgnoredRefspecs(pub Vec<IgnoredRefspec>);

/// A fetch refspec configured within a remote that was ignored during
/// expansion.
#[derive(Debug)]
pub struct IgnoredRefspec {
    /// The ignored refspec
    pub refspec: BString,
    /// The reason why it was ignored
    pub reason: &'static str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FetchRefSpecKind {
    Positive,
    Negative,
}

/// Loads the remote's fetch branch or bookmark patterns from Git config.
pub fn load_default_fetch_bookmarks(
    remote_name: &RemoteName,
    git_repo: &gix::Repository,
) -> Result<(IgnoredRefspecs, StringExpression), GitDefaultRefspecError> {
    let remote = try_find_active_remote_inner(git_repo, remote_name)
        .ok_or_else(|| GitDefaultRefspecError::NoSuchRemote(remote_name.to_owned()))?
        .map_err(|e| {
            GitDefaultRefspecError::InvalidRemoteConfiguration(remote_name.to_owned(), e)
        })?;

    let remote_refspecs = remote.refspecs(gix::remote::Direction::Fetch);
    let mut ignored_refspecs = Vec::with_capacity(remote_refspecs.len());
    let mut positive_bookmarks = Vec::with_capacity(remote_refspecs.len());
    let mut negative_bookmarks = Vec::new();
    for refspec in remote_refspecs {
        let refspec = refspec.to_ref();
        match parse_fetch_refspec(remote_name, refspec) {
            Ok((FetchRefSpecKind::Positive, bookmark)) => {
                positive_bookmarks.push(StringExpression::pattern(bookmark));
            }
            Ok((FetchRefSpecKind::Negative, bookmark)) => {
                negative_bookmarks.push(StringExpression::pattern(bookmark));
            }
            Err(reason) => {
                let refspec = refspec.to_bstring();
                ignored_refspecs.push(IgnoredRefspec { refspec, reason });
            }
        }
    }

    let mut bookmark_expr = StringExpression::union_all(positive_bookmarks);
    // Avoid double negation `~~*` when no negative patterns are provided.
    if !negative_bookmarks.is_empty() {
        bookmark_expr =
            bookmark_expr.intersection(StringExpression::union_all(negative_bookmarks).negated());
    }

    Ok((IgnoredRefspecs(ignored_refspecs), bookmark_expr))
}

fn parse_fetch_refspec(
    remote_name: &RemoteName,
    refspec: gix::refspec::RefSpecRef<'_>,
) -> Result<(FetchRefSpecKind, StringPattern), &'static str> {
    let ensure_utf8 = |s| str::from_utf8(s).map_err(|_| "invalid UTF-8");

    let (src, positive_dst) = match refspec.instruction() {
        Instruction::Push(_) => panic!("push refspec should be filtered out by caller"),
        Instruction::Fetch(fetch) => match fetch {
            gix::refspec::instruction::Fetch::Only { src: _ } => {
                return Err("fetch-only refspecs are not supported");
            }
            gix::refspec::instruction::Fetch::AndUpdate {
                src,
                dst,
                allow_non_fast_forward,
            } => {
                if !allow_non_fast_forward {
                    return Err("non-forced refspecs are not supported");
                }
                (ensure_utf8(src)?, Some(ensure_utf8(dst)?))
            }
            gix::refspec::instruction::Fetch::Exclude { src } => (ensure_utf8(src)?, None),
        },
    };

    let src_branch = src
        .strip_prefix("refs/heads/")
        .ok_or("only refs/heads/ is supported for refspec sources")?;
    let branch = StringPattern::glob(src_branch).map_err(|_| "invalid pattern")?;

    if let Some(dst) = positive_dst {
        let dst_without_prefix = dst
            .strip_prefix(REMOTE_BOOKMARK_REF_NAMESPACE)
            .ok_or("only refs/remotes/ is supported for fetch destinations")?;
        let dst_branch = dst_without_prefix
            .strip_prefix(remote_name.as_str())
            .and_then(|d| d.strip_prefix("/"))
            .ok_or("remote renaming not supported")?;
        if src_branch != dst_branch {
            return Err("renaming is not supported");
        }
        Ok((FetchRefSpecKind::Positive, branch))
    } else {
        Ok((FetchRefSpecKind::Negative, branch))
    }
}

/// Helper struct to execute multiple `git fetch` operations
pub struct GitFetch<'a> {
    mut_repo: &'a mut MutableRepo,
    git_repo: Box<gix::Repository>,
    git_ctx: GitSubprocessContext,
    import_options: &'a GitImportOptions,
    fetched: Vec<FetchedRefs>,
}

impl<'a> GitFetch<'a> {
    /// Creates a new fetch helper for the given repo.
    pub fn new(
        mut_repo: &'a mut MutableRepo,
        subprocess_options: GitSubprocessOptions,
        import_options: &'a GitImportOptions,
    ) -> Result<Self, UnexpectedGitBackendError> {
        let git_backend = get_git_backend(mut_repo.store())?;
        let git_repo = Box::new(git_backend.git_repo());
        let git_ctx = GitSubprocessContext::from_git_backend(git_backend, subprocess_options);
        Ok(GitFetch {
            mut_repo,
            git_repo,
            git_ctx,
            import_options,
            fetched: vec![],
        })
    }

    /// Perform a `git fetch` on the local git repo, updating the
    /// remote-tracking branches in the git repo.
    ///
    /// Keeps track of the {branch_names, remote_name} pair the refs can be
    /// subsequently imported into the `jj` repo by calling `import_refs()`.
    #[tracing::instrument(skip(self, callback))]
    pub fn fetch(
        &mut self,
        remote_name: &RemoteName,
        expr: &GitFetchRefExpression,
        callback: &mut dyn GitSubprocessCallback,
        depth: Option<NonZeroU32>,
    ) -> Result<(), GitFetchError> {
        validate_remote_name(remote_name)?;

        // check the remote exists
        if try_find_active_remote_inner(&self.git_repo, remote_name).is_none() {
            return Err(GitFetchError::NoSuchRemote(remote_name.to_owned()));
        }

        let (mut remaining_refspecs, negative_refspecs) = expand_fetch_refspecs(remote_name, expr)?;
        if remaining_refspecs.is_empty() {
            // Don't fall back to the base refspecs.
            return Ok(());
        }

        // git unfortunately errors out if one of the many refspecs is not found
        //
        // our approach is to filter out failures and retry,
        // until either all have failed or an attempt has succeeded
        //
        // even more unfortunately, git errors out one refspec at a time,
        // meaning that the below cycle runs in O(#failed refspecs)
        let updates = loop {
            let status = self.git_ctx.spawn_fetch(
                remote_name,
                &remaining_refspecs,
                &negative_refspecs,
                callback,
                depth,
            )?;
            let failing_refspec = match status {
                GitFetchStatus::Updates(updates) => break updates,
                GitFetchStatus::NoRemoteRef(failing_refspec) => failing_refspec,
            };
            tracing::debug!(failing_refspec, "failed to fetch ref");
            for refspec in
                remaining_refspecs.extract_if(.., |r| r.source.as_ref() == Some(&failing_refspec))
            {
                // Even with --prune, an explicit ref won't be deleted during fetch.
                if let Some(git_ref) = self
                    .git_repo
                    .try_find_reference(&refspec.destination)
                    .map_err(GitFetchError::FailedToPrune)?
                {
                    git_ref.delete().map_err(GitFetchError::FailedToPrune)?;
                }
            }
        };

        // Since remote refs are "force" updated, there should usually be no
        // rejected refs. One exception is implicit tag updates.
        if !updates.rejected.is_empty() {
            let names = updates.rejected.into_iter().map(|(name, _)| name).collect();
            return Err(GitFetchError::RejectedUpdates(names));
        }

        self.fetched.push(FetchedRefs {
            remote: remote_name.to_owned(),
            bookmark_matcher: expr.bookmark.to_matcher(),
            tag_matcher: expr.tag.to_matcher(),
        });
        Ok(())
    }

    /// Queries remote for the default branch name.
    #[tracing::instrument(skip(self))]
    pub fn get_default_branch(
        &self,
        remote_name: &RemoteName,
    ) -> Result<Option<RefNameBuf>, GitFetchError> {
        if try_find_active_remote_inner(&self.git_repo, remote_name).is_none() {
            return Err(GitFetchError::NoSuchRemote(remote_name.to_owned()));
        }
        let default_branch = self.git_ctx.spawn_remote_show(remote_name)?;
        tracing::debug!(?default_branch);
        Ok(default_branch)
    }

    /// Import the previously fetched remote-tracking branches and tags into the
    /// jj repo and update jj's local bookmarks and tags.
    ///
    /// Clears all yet-to-be-imported {branch/tag_names, remote_name} pairs
    /// after the import. If `fetch()` has not been called since the last time
    /// `import_refs()` was called then this will be a no-op.
    #[tracing::instrument(skip(self))]
    pub async fn import_refs(&mut self) -> Result<GitImportStats, GitImportError> {
        tracing::debug!("import_refs");
        let refs_to_import =
            diff_fetched_refs_to_import(self.mut_repo.view(), &self.git_repo, |kind, symbol| {
                match kind {
                    GitRefKind::Bookmark => self
                        .fetched
                        .iter()
                        .filter(|fetched| fetched.remote == symbol.remote)
                        .any(|fetched| fetched.bookmark_matcher.is_match(symbol.name.as_str())),
                    GitRefKind::Tag => self
                        .fetched
                        .iter()
                        .filter(|fetched| fetched.remote == symbol.remote)
                        .any(|fetched| fetched.tag_matcher.is_match(symbol.name.as_str())),
                }
            })?;
        let import_stats =
            import_refs_inner(self.mut_repo, refs_to_import, self.import_options).await?;

        self.fetched.clear();

        Ok(import_stats)
    }
}

/// Fetches the commits identified by raw refs or full commit IDs.
///
/// IDs follow source order and no persistent refs are created
///
/// Temporary ref cleanup is attempted even if fetching fails, but cleanup errors
/// are reported only when fetching otherwise succeeded
#[tracing::instrument(skip(store, subprocess_options, callback))]
pub fn fetch_commits(
    store: &Store,
    subprocess_options: GitSubprocessOptions,
    remote_name: &RemoteName,
    sources: &[&str],
    callback: &mut dyn GitSubprocessCallback,
    depth: Option<NonZeroU32>,
) -> Result<Vec<CommitId>, GitFetchError> {
    validate_remote_name(remote_name)?;
    for &source in sources {
        // The source may be an object ID rather than a ref name. Full hexadecimal
        // object IDs are valid partial ref names too, so this validation accepts
        // both supported forms while rejecting malformed fetch input.
        if gix::validate::reference::name_partial(BStr::new(source)).is_err() {
            return Err(GitFetchError::InvalidSource {
                fetch_source: source.to_owned(),
            });
        }
    }

    let git_backend = get_git_backend(store)?;
    let git_repo = git_backend.git_repo();
    if try_find_active_remote_inner(&git_repo, remote_name).is_none() {
        return Err(GitFetchError::NoSuchRemote(remote_name.to_owned()));
    }
    let git_ctx = GitSubprocessContext::from_git_backend(git_backend, subprocess_options);

    // Use unique destinations so concurrent fetches can't share or delete the
    // same temporary refs. This also avoids overwriting pre-existing internal
    // refs.
    let refspecs = sources
        .iter()
        .map(|&source| {
            let random_bytes = rand::random::<[u8; 16]>();
            let destination = format!(
                "{TEMPORARY_FETCH_REF_NAMESPACE}{}",
                crate::hex_util::encode_hex(&random_bytes)
            );
            RefSpec::forced(source, destination)
        })
        .collect_vec();
    let fetch_result = (|| {
        let updates = match git_ctx.spawn_fetch(remote_name, &refspecs, &[], callback, depth)? {
            GitFetchStatus::Updates(updates) => updates,
            GitFetchStatus::NoRemoteRef(fetch_source) => {
                return Err(GitFetchError::NoSuchSource {
                    remote: remote_name.to_owned(),
                    fetch_source,
                });
            }
        };
        if !updates.rejected.is_empty() {
            let names = updates.rejected.into_iter().map(|(name, _)| name).collect();
            return Err(GitFetchError::RejectedUpdates(names));
        }

        sources
            .iter()
            .zip(&refspecs)
            .map(|(&source, refspec)| {
                let reference = git_repo
                    .find_reference(refspec.destination.as_str())
                    .map_err(|_| GitFetchError::NoSuchSource {
                        remote: remote_name.to_owned(),
                        fetch_source: source.to_owned(),
                    })?;
                let commit_id =
                    resolve_git_ref_to_commit_id(&reference, None).ok_or_else(|| {
                        GitFetchError::NotACommit {
                            remote: remote_name.to_owned(),
                            fetch_source: source.to_owned(),
                        }
                    })?;
                Ok(CommitId::from_bytes(commit_id.as_bytes()))
            })
            .collect()
    })();
    // Delete only this fetch's destinations, including any created before an
    // error. A ref transaction also handles destinations that don't exist.
    let cleanup_result = git_repo.edit_references(refspecs.into_iter().map(|refspec| {
        gix::refs::transaction::RefEdit::delete(
            refspec.destination.try_into().unwrap(),
            gix::refs::transaction::PreviousValue::Any,
        )
    }));
    let commit_ids = fetch_result?;
    cleanup_result.map_err(GitFetchError::TemporaryRefCleanup)?;
    Ok(commit_ids)
}

/// Error from pushing to a Git remote.
#[derive(Error, Debug)]
pub enum GitPushError {
    /// No remote with the given name exists.
    #[error("No git remote named '{}'", .0.as_symbol())]
    NoSuchRemote(RemoteNameBuf),
    /// The remote name is not usable by jj.
    #[error(transparent)]
    RemoteName(#[from] GitRemoteNameError),
    /// Error from the Git subprocess.
    #[error(transparent)]
    Subprocess(#[from] GitSubprocessError),
    /// The repo is not backed by a [`GitBackend`].
    #[error(transparent)]
    UnexpectedBackend(#[from] UnexpectedGitBackendError),
}

impl GitPushError {
    /// Returns true if the push failed because the remote repository uses a
    /// different object format.
    pub fn is_object_format_mismatch(&self) -> bool {
        matches!(
            self,
            Self::Subprocess(GitSubprocessError::ObjectFormatMismatch)
        )
    }
}

/// Bookmarks and tags to push, as expected and new targets.
#[derive(Clone, Debug, Default)]
pub struct GitPushRefTargets {
    /// Bookmark or branch `(name, [expected_target, new_target])`s to push.
    pub bookmarks: Vec<(RefNameBuf, Diff<Option<CommitId>>)>,
    /// Tag `(name, [expected_target, new_target])`s to push.
    pub tags: Vec<(RefNameBuf, Diff<Option<CommitId>>)>,
}

/// Git ref to push, with its expected and new targets.
pub struct GitRefUpdate {
    /// Fully qualified Git ref name, such as `refs/heads/main`.
    pub qualified_name: GitRefNameBuf,
    /// Expected position on the remote and new position to push.
    ///
    /// The expected position is sourced from the local remote-tracking branch.
    /// This should be `None` if we expect the ref to not exist on the remote.
    pub targets: Diff<Option<gix::ObjectId>>,
}

/// Miscellaneous options for Git push command.
#[derive(Clone, Debug, Default)]
pub struct GitPushOptions {
    /// `--push-option` arguments.
    pub remote_push_options: Vec<String>,
}

/// Pushes the specified refs and updates the repo view accordingly.
pub fn push_refs(
    mut_repo: &mut MutableRepo,
    subprocess_options: GitSubprocessOptions,
    remote: &RemoteName,
    targets: &GitPushRefTargets,
    callback: &mut dyn GitSubprocessCallback,
    options: &GitPushOptions,
) -> Result<GitPushStats, GitPushError> {
    validate_remote_name(remote)?;

    let git_repo = get_git_repo(mut_repo.store())?;
    let to_tag_target = |name: &RefName, remote: &RemoteName, id: &CommitId| {
        let remote_matcher = StringMatcher::exact(remote);
        let oid = owned_oid_from_commit_id(id);
        find_git_tag_oid_to_copy(mut_repo.view(), &git_repo, name, &remote_matcher, &oid)
            .unwrap_or(oid)
    };
    let ref_updates = itertools::chain(
        targets.bookmarks.iter().map(|(name, update)| GitRefUpdate {
            qualified_name: format!("refs/heads/{name}", name = name.as_str()).into(),
            targets: update
                .as_ref()
                .map(|id| id.as_ref().map(owned_oid_from_commit_id)),
        }),
        targets.tags.iter().map(|(name, update)| GitRefUpdate {
            qualified_name: format!("refs/tags/{name}", name = name.as_str()).into(),
            targets: Diff {
                before: update
                    .before
                    .as_ref()
                    .map(|id| to_tag_target(name, remote, id)),
                after: update
                    .after
                    .as_ref()
                    .map(|id| to_tag_target(name, REMOTE_NAME_FOR_LOCAL_GIT_REPO, id)),
            },
        }),
    )
    .collect_vec();

    let push_stats = push_updates(
        mut_repo,
        subprocess_options,
        remote,
        &ref_updates,
        callback,
        options,
    )?;
    tracing::debug!(?push_stats);

    let pushed: HashSet<&GitRefName> = push_stats.pushed.iter().map(AsRef::as_ref).collect();
    let pushed_bookmark_updates = || {
        iter::zip(&targets.bookmarks, &ref_updates[..targets.bookmarks.len()])
            .filter(|(_, ref_update)| pushed.contains(&*ref_update.qualified_name))
            .map(|((name, update), ref_update)| (&**name, update, ref_update))
    };
    let pushed_tag_updates = || {
        iter::zip(&targets.tags, &ref_updates[targets.bookmarks.len()..])
            .filter(|(_, ref_update)| pushed.contains(&*ref_update.qualified_name))
            .map(|((name, update), ref_update)| (&**name, update, ref_update))
    };

    // Update fetched refs to reduce path conflicts on subsequent fetches and
    // allow looking up annotated tag oid without fetching. Since these refs
    // should never be imported without fetching from the remote, update failure
    // isn't a hard error.
    for (name, _, ref_update) in pushed_bookmark_updates() {
        let symbol = name.to_remote_symbol(remote);
        let edit = to_fetched_ref_update(GitRefKind::Bookmark, symbol, ref_update.targets.after);
        if let Err(err) = git_repo.edit_reference(edit) {
            tracing::warn!(?symbol, ?err, "failed to update fetched bookmark ref");
        }
    }
    for (name, _, ref_update) in pushed_tag_updates() {
        let symbol = name.to_remote_symbol(remote);
        let edit = to_fetched_ref_update(GitRefKind::Tag, symbol, ref_update.targets.after);
        if let Err(err) = git_repo.edit_reference(edit) {
            tracing::warn!(?symbol, ?err, "failed to update remote tag ref");
        }
    }

    for (name, update, _) in pushed_bookmark_updates() {
        let new_remote_ref = RemoteRef {
            target: RefTarget::resolved(update.after.clone()),
            state: RemoteRefState::Tracked,
        };
        mut_repo.set_remote_bookmark(name.to_remote_symbol(remote), new_remote_ref);
    }
    for (name, update, _) in pushed_tag_updates() {
        let new_remote_ref = RemoteRef {
            target: RefTarget::resolved(update.after.clone()),
            state: RemoteRefState::Tracked,
        };
        mut_repo.set_remote_tag(name.to_remote_symbol(remote), new_remote_ref);
    }

    Ok(push_stats)
}

/// Pushes the specified Git refs without updating the repo view.
pub fn push_updates(
    repo: &dyn Repo,
    subprocess_options: GitSubprocessOptions,
    remote_name: &RemoteName,
    updates: &[GitRefUpdate],
    callback: &mut dyn GitSubprocessCallback,
    options: &GitPushOptions,
) -> Result<GitPushStats, GitPushError> {
    let mut qualified_remote_refs_expected_locations = HashMap::new();
    let mut refspecs = vec![];
    for update in updates {
        qualified_remote_refs_expected_locations.insert(
            update.qualified_name.as_ref(),
            update.targets.before.as_deref(),
        );
        if let Some(new_target) = &update.targets.after {
            // We always force-push. We use the push_negotiation callback in
            // `push_refs` to check that the refs did not unexpectedly move on
            // the remote.
            refspecs.push(RefSpec::forced(
                new_target.to_string(),
                &update.qualified_name,
            ));
        } else {
            // Prefixing this with `+` to force-push or not should make no
            // difference. The push negotiation happens regardless, and wouldn't
            // allow creating a branch if it's not a fast-forward.
            refspecs.push(RefSpec::delete(&update.qualified_name));
        }
    }

    let git_backend = get_git_backend(repo.store())?;
    let git_repo = git_backend.git_repo();
    let git_ctx = GitSubprocessContext::from_git_backend(git_backend, subprocess_options);

    // check the remote exists
    if try_find_active_remote_inner(&git_repo, remote_name).is_none() {
        return Err(GitPushError::NoSuchRemote(remote_name.to_owned()));
    }

    let refs_to_push: Vec<RefToPush> = refspecs
        .iter()
        .map(|full_refspec| RefToPush::new(full_refspec, &qualified_remote_refs_expected_locations))
        .collect();

    let mut push_stats = git_ctx.spawn_push(remote_name, &refs_to_push, callback, options)?;
    push_stats.pushed.sort();
    push_stats.rejected.sort();
    push_stats.remote_rejected.sort();
    Ok(push_stats)
}

/// Constructs `RefEdit` to update pushed ref in the fetch namespace.
fn to_fetched_ref_update(
    kind: GitRefKind,
    symbol: RemoteRefSymbol<'_>,
    new_oid: Option<gix::ObjectId>,
) -> gix::refs::transaction::RefEdit {
    // No constraint on existing ref because fetched ref shouldn't be moved
    // externally, and should always point to the actual remote ref.
    let expected = gix::refs::transaction::PreviousValue::Any;
    let change = match new_oid {
        Some(oid) => gix::refs::transaction::Change::Update {
            log: gix::refs::transaction::LogChange::default(),
            expected,
            new: oid.into(),
        },
        None => gix::refs::transaction::Change::Delete {
            expected,
            log: gix::refs::transaction::RefLog::AndReference,
        },
    };
    let namespace = match kind {
        GitRefKind::Bookmark => FETCH_BOOKMARK_REF_NAMESPACE,
        GitRefKind::Tag => REMOTE_TAG_REF_NAMESPACE,
    };
    let name = format!(
        "{namespace}{remote}/{name}",
        remote = symbol.remote.as_str(),
        name = symbol.name.as_str()
    );
    gix::refs::transaction::RefEdit {
        change,
        name: name.try_into().expect("pushed ref name should be valid"),
        deref: false,
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use jj_dsl::revset_parser::RevsetDiagnostics;

    use super::*;
    use crate::revset;

    #[test]
    fn test_split_positive_negative_patterns() {
        fn split(text: &str) -> (Vec<StringPattern>, Vec<StringPattern>) {
            try_split(text).unwrap()
        }

        fn try_split(
            text: &str,
        ) -> Result<(Vec<StringPattern>, Vec<StringPattern>), GitRefExpressionError> {
            let mut diagnostics = RevsetDiagnostics::new();
            let expr = revset::parse_string_expression(&mut diagnostics, text).unwrap();
            let (positives, negatives) = split_into_positive_negative_patterns(&expr)?;
            Ok((
                positives.into_iter().cloned().collect(),
                negatives.into_iter().cloned().collect(),
            ))
        }

        insta::assert_compact_debug_snapshot!(
            split("a"),
            @r#"([Exact("a")], [])"#);
        insta::assert_compact_debug_snapshot!(
            split("~a"),
            @r#"([Substring("")], [Exact("a")])"#);
        insta::assert_compact_debug_snapshot!(
            split("~a~b"),
            @r#"([Substring("")], [Exact("a"), Exact("b")])"#);
        insta::assert_compact_debug_snapshot!(
            split("~(a|b)"),
            @r#"([Substring("")], [Exact("a"), Exact("b")])"#);
        insta::assert_compact_debug_snapshot!(
            split("a|b"),
            @r#"([Exact("a"), Exact("b")], [])"#);
        insta::assert_compact_debug_snapshot!(
            split("(a|b)&~c"),
            @r#"([Exact("a"), Exact("b")], [Exact("c")])"#);
        insta::assert_compact_debug_snapshot!(
            split("~a&b"),
            @r#"([Exact("b")], [Exact("a")])"#);
        insta::assert_compact_debug_snapshot!(
            split("a&~b&~c"),
            @r#"([Exact("a")], [Exact("b"), Exact("c")])"#);
        insta::assert_compact_debug_snapshot!(
            split("~a&b&~c"),
            @r#"([Exact("b")], [Exact("a"), Exact("c")])"#);
        insta::assert_compact_debug_snapshot!(
            split("a&~(b|c)"),
            @r#"([Exact("a")], [Exact("b"), Exact("c")])"#);
        insta::assert_compact_debug_snapshot!(
            split("((a|b)|c)&~(d|(e|f))"),
            @r#"([Exact("a"), Exact("b"), Exact("c")], [Exact("d"), Exact("e"), Exact("f")])"#);
        assert_matches!(
            try_split("a&b"),
            Err(GitRefExpressionError::PositiveIntersection)
        );
        assert_matches!(try_split("a|~b"), Err(GitRefExpressionError::NestedNotIn));
        assert_matches!(
            try_split("a&~(b&~c)"),
            Err(GitRefExpressionError::NestedIntersection)
        );
        assert_matches!(
            try_split("(a|b)&c"),
            Err(GitRefExpressionError::PositiveIntersection)
        );
        assert_matches!(
            try_split("(a&~b)&(~c&~d)"),
            Err(GitRefExpressionError::PositiveIntersection)
        );
        assert_matches!(try_split("a&~~b"), Err(GitRefExpressionError::NestedNotIn));
        assert_matches!(
            try_split("a&~b|c&~d"),
            Err(GitRefExpressionError::NestedIntersection)
        );

        // `~*` should generate empty patterns. `a~*` and `~(a|*)` don't because
        // `a` may be incompatible with Git refspecs.
        insta::assert_compact_debug_snapshot!(
            split("*"),
            @r#"([Glob(GlobPattern("*"))], [])"#);
        insta::assert_compact_debug_snapshot!(
            split("~*"),
            @"([], [])");
        insta::assert_compact_debug_snapshot!(
            split("a~*"),
            @r#"([Exact("a")], [Glob(GlobPattern("*"))])"#);
        insta::assert_compact_debug_snapshot!(
            split("~(a|*)"),
            @r#"([Substring("")], [Exact("a"), Glob(GlobPattern("*"))])"#);
    }

    #[test]
    fn test_pattern_to_refspec_glob() {
        fn refspec_glob(pattern: &StringPattern) -> Result<String, GitRefExpansionError> {
            pattern_to_refspec_glob(pattern).map(|glob| glob.into_owned())
        }

        assert_eq!(refspec_glob(&StringPattern::exact("main")).unwrap(), "main");
        assert_eq!(
            refspec_glob(&StringPattern::glob("ma*").unwrap()).unwrap(),
            "ma*"
        );
        // Git refspecs allow at most one `*`.
        assert_matches!(
            refspec_glob(&StringPattern::substring("main")),
            Err(GitRefExpansionError::InvalidBranchPattern(_))
        );
        assert_matches!(
            refspec_glob(&StringPattern::glob("*ai*").unwrap()),
            Err(GitRefExpansionError::InvalidBranchPattern(_))
        );
        // Literal `*` is escaped as `[*]`, which is rejected.
        assert_matches!(
            refspec_glob(&StringPattern::exact("a*")),
            Err(GitRefExpansionError::InvalidBranchPattern(_))
        );
    }
}
