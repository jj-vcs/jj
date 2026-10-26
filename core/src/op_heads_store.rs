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

//! Interface for tracking the heads of the operation log.

use std::any::Any;
use std::collections::HashSet;
use std::fmt::Debug;
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::try_join_all;
use itertools::Itertools as _;
use jj_core::ref_name::WorkspaceName;
use jj_core::ref_name::WorkspaceNameBuf;
use jj_core::workspace_store::WorkspaceStore;
use jj_core::workspace_store::WorkspaceStoreError;
use jj_core::workspace_store::WorkspaceType;
use thiserror::Error;

use crate::backend::WorkspaceId;
use crate::dag_walk_async;
use crate::op_store::OpStore;
use crate::op_store::OpStoreError;
use crate::op_store::OperationId;
use crate::operation::Operation;

/// Error from an [`OpHeadsStore`].
#[derive(Debug, Error)]
pub enum OpHeadsStoreError {
    /// Failed to read the operation heads.
    #[error("Failed to read operation heads")]
    Read(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// Failed to record a new operation head.
    #[error("Failed to record operation head {new_op_id}")]
    Write {
        /// ID of the operation that was to be recorded as a head.
        new_op_id: OperationId,
        /// Underlying error.
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    /// Failed to lock the operation heads store.
    #[error("Failed to lock operation heads store")]
    Lock(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// Lock on an [`OpHeadsStore`], held until dropped.
pub trait OpHeadsStoreLock {}

/// The context in which an operation is running.
#[derive(Debug, Clone)]
pub enum OpContext {
    /// The operation is running outside of any workspace
    Repo,
    /// The operation is running  in a workspace
    Workspace {
	/// The name of the workspace
        name: WorkspaceNameBuf,
	/// The type of the workspace
        workspace_type: WorkspaceType,
    },
}

/// The scope of OpHeads.
#[derive(Debug, Clone)]
pub enum OpHeadsKey {
    /// Refers to the repo-wide OpHeads.
    Repo,
    /// Refers to per-workspace OpHeads.
    Workspace(WorkspaceId),
}

/// Manages the set of current heads of the operation log.
#[async_trait]
pub trait OpHeadsStore: Any + Send + Sync + Debug {
    /// Returns the name of this op heads store implementation.
    fn name(&self) -> &str;

    /// Remove the old op heads and add the new one.
    ///
    /// If the old op heads contains the new one, then the update effectively
    /// removes all specified old operations except for the new one.
    async fn update_op_heads(
        &self,
        op_heads_key: &OpHeadsKey,
        old_ids: &[OperationId],
        new_id: &OperationId,
    ) -> Result<(), OpHeadsStoreError>;

    /// Return the current op heads. The returned list must not be empty; it
    /// must contain the root operation if there are no later op heads.
    async fn get_op_heads(
        &self,
        op_heads_key: &OpHeadsKey,
    ) -> Result<Vec<OperationId>, OpHeadsStoreError>;

    /// Initializes the op heads.
    async fn init_op_heads(
        &self,
        op_heads_key: &OpHeadsKey,
        root_op_id: &OperationId,
    ) -> Result<(), OpHeadsStoreError>;

    /// Optionally takes a lock on the op heads store. The purpose of the lock
    /// is to prevent concurrent processes from resolving the same divergent
    /// operations. It is not needed for correctness; implementations are free
    /// to return a type that doesn't hold a lock.
    async fn lock(
        &self,
        op_heads_key: &OpHeadsKey,
    ) -> Result<Box<dyn OpHeadsStoreLock + '_>, OpHeadsStoreError>;
}

impl dyn OpHeadsStore {
    /// Returns reference of the implementation type.
    pub fn downcast_ref<T: OpHeadsStore>(&self) -> Option<&T> {
        (self as &dyn Any).downcast_ref()
    }
}

/// Fetches the op heads from the given [`OpHeadsStore`] and resolves them
/// down to one operation while holding a lock.
///
/// Heads that are ancestors of other heads are removed. If multiple heads
/// remain, `resolver` is called to merge them into a single operation, which
/// then replaces its parents as op head.
///
/// This routine is defined outside the trait because it must support generics.
pub async fn resolve_op_heads<E>(
    op_heads_store: &dyn OpHeadsStore,
    op_store: &Arc<dyn OpStore>,
    op_heads_key: &OpHeadsKey,
    resolver: impl AsyncFnOnce(Vec<Operation>) -> Result<Operation, E>,
) -> Result<Operation, E>
where
    E: From<OpHeadsStoreError> + From<OpStoreError>,
{
    // This can be empty if the OpHeadsStore doesn't support atomic updates.
    // For example, all entries ahead of a readdir() pointer could be deleted by
    // another concurrent process.
    let mut op_heads = op_heads_store.get_op_heads(op_heads_key).await?;

    if op_heads.len() == 1 {
        let operation_id = op_heads.pop().unwrap();
        let operation = op_store.read_operation(&operation_id).await?;
        return Ok(Operation::new(op_store.clone(), operation_id, operation));
    }

    // There are no/multiple heads. We take a lock, then check if there are
    // still no/multiple heads (it's likely that another process was in the
    // process of deleting on of them). If there are still multiple heads, we
    // attempt to merge all the views into one. We then write that view and a
    // corresponding operation to the op-store.
    // Note that the locking isn't necessary for correctness of merge; we take
    // the lock only to prevent other concurrent processes from doing the same
    // work (and producing another set of divergent heads).
    let _lock = op_heads_store.lock(op_heads_key).await?;
    let op_head_ids = op_heads_store.get_op_heads(op_heads_key).await?;
    assert!(!op_head_ids.is_empty());

    if op_head_ids.len() == 1 {
        let op_head_id = op_head_ids[0].clone();
        let op_head = op_store.read_operation(&op_head_id).await?;
        return Ok(Operation::new(op_store.clone(), op_head_id, op_head));
    }

    let op_heads: Vec<_> = try_join_all(op_head_ids.iter().map(
        async |op_id: &OperationId| -> Result<Operation, OpStoreError> {
            let data = op_store.read_operation(op_id).await?;
            Ok(Operation::new(op_store.clone(), op_id.clone(), data))
        },
    ))
    .await?;
    // Remove ancestors so we don't create merge operation with an operation and its
    // ancestor
    let op_head_ids_before: HashSet<_> = op_heads.iter().map(|op| op.id().clone()).collect();
    let filtered_op_heads = dag_walk_async::heads(
        op_heads,
        |op: &Operation| op.id().clone(),
        async |op: &Operation| op.parents().await,
    )
    .await?;
    let op_head_ids_after: HashSet<_> =
        filtered_op_heads.iter().map(|op| op.id().clone()).collect();
    let ancestor_op_heads = op_head_ids_before
        .difference(&op_head_ids_after)
        .cloned()
        .collect_vec();
    let mut op_heads = filtered_op_heads.into_iter().collect_vec();

    // Return without creating a merge operation
    if let [op_head] = &*op_heads {
        op_heads_store
            .update_op_heads(op_heads_key, &ancestor_op_heads, op_head.id())
            .await?;
        return Ok(op_head.clone());
    }

    // Break ties by id so that the order of the merge's parents, and so its id,
    // doesn't depend on the order the heads were found in.
    op_heads.sort_by_key(|op| (op.metadata().time.end.timestamp, op.id().clone()));
    let new_op = resolver(op_heads).await?;
    let mut old_op_heads = ancestor_op_heads;
    old_op_heads.extend_from_slice(new_op.parent_ids());
    op_heads_store
        .update_op_heads(op_heads_key, &old_op_heads, new_op.id())
        .await?;
    Ok(new_op)
}

/// Returns the key to manipulate op heads for a given (optional) workspace. If no workspace is given the key will refer to the repo-wide op heads.
pub fn get_op_heads_key(
    workspace_store: &Arc<dyn WorkspaceStore>,
    workspace_name: Option<&WorkspaceName>,
) -> Result<OpHeadsKey, WorkspaceStoreError> {
    if let Some(workspace_name) = workspace_name
        && let Some(workspace_metadata) =
            workspace_store.get_workspace_metadata_by_workspace_name(workspace_name)?
        && workspace_metadata.workspace_type() == WorkspaceType::Independent
        && let Some(workspace_id) = workspace_metadata.workspace_id()
    {
        Ok(OpHeadsKey::Workspace(workspace_id))
    } else {
        Ok(OpHeadsKey::Repo)
    }
}

/// Returns the key to manipulate op heads for a given operation context.
pub fn get_op_heads_key_for_opcontext(
    workspace_store: &Arc<dyn WorkspaceStore>,
    op_context: &OpContext,
) -> Result<OpHeadsKey, WorkspaceStoreError> {
    match op_context {
        OpContext::Repo => Ok(OpHeadsKey::Repo),
        OpContext::Workspace {
            name,
            workspace_type: _,
        } => get_op_heads_key(workspace_store, Some(name)),
    }
}
