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

//! A commit loaded from the [`Store`], with convenient accessors.

use std::cmp::Ordering;
use std::fmt::Debug;
use std::fmt::Error;
use std::fmt::Formatter;
use std::hash::Hash;
use std::hash::Hasher;
use std::mem;
use std::sync::Arc;

use futures::future::try_join_all;
use itertools::Itertools as _;
use tracing::instrument;

use crate::backend;
use crate::backend::BackendError;
use crate::backend::BackendResult;
use crate::backend::ChangeId;
use crate::backend::CommitId;
use crate::backend::Signature;
use crate::backend::TreeId;
use crate::conflict_labels::ConflictLabels;
use crate::index::Index;
use crate::merge::Merge;
use crate::merged_tree::MergedTree;
use crate::signing::SignResult;
use crate::signing::Verification;
use crate::store::Store;

/// A commit object read from the backend, along with its ID and the store it
/// came from.
///
/// Equality, ordering, and hashing are based on the commit ID only.
#[derive(Clone, serde::Serialize)]
pub struct Commit {
    #[serde(skip)]
    store: Arc<Store>,
    #[serde(rename = "commit_id")]
    id: CommitId,
    #[serde(flatten)]
    data: Arc<backend::Commit>,
}

impl Debug for Commit {
    fn fmt(&self, f: &mut Formatter) -> Result<(), Error> {
        f.debug_struct("Commit").field("id", &self.id).finish()
        // We intentionally don't print the `data` field. You can debug-print
        // `commit.store_commit()` to get those details.
        //
        // The reason is that `Commit` objects are debug-printed as part of many
        // other data structures and in tracing.
    }
}

impl PartialEq for Commit {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for Commit {}

impl Ord for Commit {
    fn cmp(&self, other: &Self) -> Ordering {
        self.id.cmp(&other.id)
    }
}

impl PartialOrd for Commit {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Hash for Commit {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

impl Commit {
    /// Creates a commit object from its backend representation.
    pub fn new(store: Arc<Store>, id: CommitId, data: Arc<backend::Commit>) -> Self {
        Self { store, id, data }
    }

    /// The store this commit was loaded from.
    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    /// The commit ID.
    pub fn id(&self) -> &CommitId {
        &self.id
    }

    /// The IDs of the commit's parents.
    pub fn parent_ids(&self) -> &[CommitId] {
        &self.data.parents
    }

    /// The ID of the only parent, or `None` for root and merge commits.
    pub fn single_parent(&self) -> Option<&CommitId> {
        if self.data.parents.len() == 1 {
            Some(&self.data.parents[0])
        } else {
            None
        }
    }

    /// Loads the commit's parents from the store.
    pub async fn parents(&self) -> BackendResult<Vec<Self>> {
        try_join_all(
            self.data
                .parents
                .iter()
                .map(|id| self.store.get_commit_async(id)),
        )
        .await
    }

    /// The commit's (possibly conflicted) root tree.
    pub fn tree(&self) -> MergedTree {
        MergedTree::new(
            self.store.clone(),
            self.data.root_tree.clone(),
            ConflictLabels::from_merge(self.data.conflict_labels.clone()),
        )
    }

    /// The IDs of the terms of the commit's root tree.
    pub fn tree_ids(&self) -> &Merge<TreeId> {
        &self.data.root_tree
    }

    /// Return the parent tree, merging the parent trees if there are multiple
    /// parents.
    pub async fn parent_tree(&self, index: &dyn Index) -> BackendResult<MergedTree> {
        // Avoid merging parent trees if known to be empty. The index could be
        // queried only when parents.len() > 1, but index query would be cheaper
        // than extracting parent commit from the store.
        if is_commit_empty_by_index(index, &self.id).await? == Some(true) {
            return Ok(self.tree());
        }
        let parents = self.parents().await?;
        merge_commit_trees(self.store(), index, &parents).await
    }

    /// Returns the parent tree, merging the parent trees if there are multiple
    /// parents, without resolving conflicts.
    pub async fn parent_tree_no_resolve(&self, index: &dyn Index) -> BackendResult<MergedTree> {
        // Avoid merging parent trees if known to be empty. The index could be
        // queried only when parents.len() > 1, but index query would be cheaper
        // than extracting parent commit from the store.
        if is_commit_empty_by_index(index, &self.id).await? == Some(true) {
            return Ok(self.tree());
        }
        let parents = self.parents().await?;
        merge_commit_trees_no_resolve(self.store(), index, &parents).await
    }

    /// Returns whether commit's content is empty. Commit description is not
    /// taken into consideration.
    pub async fn is_empty(&self, index: &dyn Index) -> BackendResult<bool> {
        if let Some(empty) = is_commit_empty_by_index(index, &self.id).await? {
            return Ok(empty);
        }
        is_backend_commit_empty(index, &self.store, &self.data).await
    }

    /// Returns whether the commit's root tree has conflicts.
    pub fn has_conflict(&self) -> bool {
        !self.tree_ids().is_resolved()
    }

    /// The commit's change ID.
    pub fn change_id(&self) -> &ChangeId {
        &self.data.change_id
    }

    /// The backend representation of the commit.
    pub fn store_commit(&self) -> &Arc<backend::Commit> {
        &self.data
    }

    /// The commit description.
    pub fn description(&self) -> &str {
        &self.data.description
    }

    /// The commit's author.
    pub fn author(&self) -> &Signature {
        &self.data.author
    }

    /// The commit's committer.
    pub fn committer(&self) -> &Signature {
        &self.data.committer
    }

    /// A commit is discardable if it has no change from its parent, and an
    /// empty description.
    pub async fn is_discardable(&self, index: &dyn Index) -> BackendResult<bool> {
        Ok(self.description().is_empty() && self.is_empty(index).await?)
    }

    /// A quick way to just check if a signature is present.
    pub fn is_signed(&self) -> bool {
        self.data.secure_sig.is_some()
    }

    /// A slow (but cached) way to get the full verification.
    pub fn verification(&self) -> SignResult<Option<Verification>> {
        self.data
            .secure_sig
            .as_ref()
            .map(|sig| self.store.signer().verify(&self.id, &sig.data, &sig.sig))
            .transpose()
    }

    /// A string describing the commit to be used in conflict markers. If a
    /// description is set, it will include the first line of the description.
    pub fn conflict_label(&self) -> String {
        if let Some(subject) = self.description().lines().next() {
            // Example: nlqwxzwn 7dd24e73 "first line of description"
            format!(
                "{} \"{}\"",
                self.conflict_label_short(),
                // Control characters shouldn't be written in conflict markers, and '\0' isn't
                // supported by the Git backend, so we just remove them. Unicode characters are
                // supported, so we don't have to remove them.
                subject.trim().replace(char::is_control, "")
            )
        } else {
            self.conflict_label_short()
        }
    }

    /// A short string describing the commit to be used in conflict markers.
    /// Does not include the commit description.
    fn conflict_label_short(&self) -> String {
        // Example: nlqwxzwn 7dd24e73
        format!("{:.8} {:.8}", self.change_id(), self.id())
    }

    /// A string describing the commit's parents to be used in conflict markers.
    pub async fn parents_conflict_label(&self) -> BackendResult<String> {
        let parents = self.parents().await?;
        Ok(conflict_label_for_commits(&parents))
    }
}

/// A string describing `commits` to be used in conflict markers.
///
/// If there is a single commit, returns the detailed conflict label for that
/// commit. If there are multiple commits, joins the short conflict labels of
/// each commit.
pub fn conflict_label_for_commits(commits: &[Commit]) -> String {
    if commits.len() == 1 {
        commits[0].conflict_label()
    } else {
        commits.iter().map(Commit::conflict_label_short).join(", ")
    }
}

/// Merges `commits`, resolving conflicts if possible.
#[instrument(skip(index))]
pub async fn merge_commit_trees(
    store: &Arc<Store>,
    index: &dyn Index,
    commits: &[Commit],
) -> BackendResult<MergedTree> {
    if let [commit] = commits {
        return Ok(commit.tree());
    }
    merge_commit_trees_no_resolve(store, index, commits)
        .await?
        .resolve()
        .await
}

/// Merges `commits` without attempting to resolve file conflicts.
#[instrument(skip(index))]
pub async fn merge_commit_trees_no_resolve(
    store: &Arc<Store>,
    index: &dyn Index,
    commits: &[Commit],
) -> BackendResult<MergedTree> {
    if let [commit] = commits {
        return Ok(commit.tree());
    }
    let commit_ids = commits
        .iter()
        .map(|commit| commit.id().clone())
        .collect_vec();
    let commit_id_merge = find_recursive_merge_commits(store, index, commit_ids).await?;
    let tree_merge: Merge<(MergedTree, String)> = commit_id_merge
        .try_map_async(async |commit_id| {
            let commit = store.get_commit_async(commit_id).await?;
            Ok::<_, BackendError>((commit.tree(), commit.conflict_label()))
        })
        .await?;
    Ok(MergedTree::merge_no_resolve(tree_merge))
}

/// Find the commits to use as input to the recursive merge algorithm.
pub async fn find_recursive_merge_commits(
    store: &Arc<Store>,
    index: &dyn Index,
    commit_ids: Vec<CommitId>,
) -> BackendResult<Merge<CommitId>> {
    #[derive(Debug)]
    struct WorkItem {
        commit_ids: Vec<CommitId>,
        result: Merge<CommitId>,
        pos: usize,
    }

    impl WorkItem {
        fn new(commit_ids: Vec<CommitId>) -> Self {
            let result = Merge::resolved(commit_ids[0].clone());
            Self {
                commit_ids,
                result,
                pos: 1,
            }
        }

        fn merge_next(&mut self, ancestor: Merge<CommitId>) {
            let dummy = Merge::resolved(CommitId::new(vec![]));
            let result = mem::replace(&mut self.result, dummy);
            let other = Merge::resolved(self.commit_ids[self.pos].clone());
            self.result = Merge::from_vec(vec![result, ancestor, other]).flatten();
            self.pos += 1;
        }
    }

    let maybe_resolved = |commit_ids: Vec<CommitId>| match commit_ids.len() {
        0 => Ok(Merge::resolved(store.root_commit_id().clone())),
        1 => Ok(Merge::resolved(commit_ids.into_iter().next().unwrap())),
        _ => Err(commit_ids),
    };

    // Execute recursion without using the call stack:
    // ```
    // let mut result = Merge::resolved(commit_ids[0].clone());
    // for pos in 1..commit_ids.len() {
    //     let ancestor_ids = index.common_ancestors(&commit_ids[0..pos], &commit_ids[pos..][..1])?;
    //     let ancestor = find_recursive_merge_commits(store, index, ancestor_ids)?;
    //     let other = Merge::resolved(commit_ids[pos].clone());
    //     result = Merge::from_vec(vec![result, ancestor, other]).flatten();
    // }
    // ```
    let mut stack = Vec::new();
    match maybe_resolved(commit_ids) {
        Ok(result) => return Ok(result),
        Err(commit_ids) => stack.push(WorkItem::new(commit_ids)),
    }
    loop {
        let top = stack.last_mut().unwrap();
        if top.pos < top.commit_ids.len() {
            let ancestor_ids = index
                .common_ancestors(&top.commit_ids[0..top.pos], &top.commit_ids[top.pos..][..1])
                .await
                // TODO: indexing error shouldn't be a "BackendError"
                .map_err(|err| BackendError::Other(err.into()))?;
            match maybe_resolved(ancestor_ids) {
                Ok(ancestor) => top.merge_next(ancestor),
                Err(ancestor_ids) => stack.push(WorkItem::new(ancestor_ids)),
            }
        } else {
            let ancestor = stack.pop().unwrap();
            let Some(top) = stack.last_mut() else {
                return Ok(ancestor.result);
            };
            top.merge_next(ancestor.result);
        }
    }
}

/// Returns whether the backend commit's tree is the same as its parent tree
/// (the merged parent trees if there are multiple parents).
pub async fn is_backend_commit_empty(
    index: &dyn Index,
    store: &Arc<Store>,
    commit: &backend::Commit,
) -> BackendResult<bool> {
    if let [parent_id] = &*commit.parents {
        return Ok(commit.root_tree == *store.get_commit_async(parent_id).await?.tree_ids());
    }
    let parents = try_join_all(commit.parents.iter().map(|id| store.get_commit_async(id))).await?;
    let parent_tree = merge_commit_trees(store, index, &parents).await?;
    Ok(commit.root_tree == *parent_tree.tree_ids())
}

async fn is_commit_empty_by_index(index: &dyn Index, id: &CommitId) -> BackendResult<Option<bool>> {
    let maybe_paths = index
        .changed_paths_in_commit(id)
        .await
        // TODO: index error shouldn't be a "BackendError"
        .map_err(|err| BackendError::Other(err.into()))?;
    Ok(maybe_paths.map(|mut paths| paths.next().is_none()))
}

/// Extension methods for iterators over [`Commit`]s.
pub trait CommitIteratorExt<'c, I> {
    /// Maps the commits to their IDs.
    fn ids(self) -> impl Iterator<Item = &'c CommitId>;
}

impl<'c, I> CommitIteratorExt<'c, I> for I
where
    I: Iterator<Item = &'c Commit>,
{
    fn ids(self) -> impl Iterator<Item = &'c CommitId> {
        self.map(|commit| commit.id())
    }
}

/// Wrapper to sort `Commit` by committer timestamp.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct CommitByCommitterTimestamp(pub Commit);

impl Ord for CommitByCommitterTimestamp {
    fn cmp(&self, other: &Self) -> Ordering {
        let self_timestamp = &self.0.committer().timestamp.timestamp;
        let other_timestamp = &other.0.committer().timestamp.timestamp;
        self_timestamp
            .cmp(other_timestamp)
            .then_with(|| self.0.cmp(&other.0)) // to comply with Eq
    }
}

impl PartialOrd for CommitByCommitterTimestamp {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
