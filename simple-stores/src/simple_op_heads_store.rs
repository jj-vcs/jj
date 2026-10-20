// Copyright 2021-2022 The Jujutsu Authors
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

//! Simple file-based implementation of [`OpHeadsStore`].

use std::fmt::Debug;
use std::fmt::Formatter;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use async_trait::async_trait;
use jj_core::backend::BackendInitError;
use jj_core::backend::WorkspaceId;
use jj_core::hex_util;
use jj_core::object_id::ObjectId as _;
use jj_core::op_heads_store::OpHeadsKey;
use jj_core::op_heads_store::OpHeadsStore;
use jj_core::op_heads_store::OpHeadsStoreError;
use jj_core::op_heads_store::OpHeadsStoreLock;
use jj_core::op_store::OperationId;
use jj_local_util::file_util::IoResultExt as _;
use jj_local_util::file_util::PathError;
use jj_local_util::lock::FileLock;
use thiserror::Error;

/// Error that may occur during [`SimpleOpHeadsStore`] initialization.
#[derive(Debug, Error)]
#[error("Failed to initialize simple operation heads store")]
pub struct SimpleOpHeadsStoreInitError(#[from] pub PathError);

impl From<SimpleOpHeadsStoreInitError> for BackendInitError {
    fn from(err: SimpleOpHeadsStoreInitError) -> Self {
        Self::new(err)
    }
}

/// [`OpHeadsStore`] that stores each op head as an empty file named by the
/// operation ID.
pub struct SimpleOpHeadsStore {
    root_dir: PathBuf,
}

impl Debug for SimpleOpHeadsStore {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SimpleOpHeadsStore")
            .field("root_dir", &self.root_dir)
            .finish()
    }
}

impl SimpleOpHeadsStore {
    /// Name of this op heads store type.
    pub const NAME: &str = "simple_op_heads_store";

    pub fn init_op_heads_store(
        root_dir: &Path,
        root_op_id: &OperationId,
    ) -> Result<Self, SimpleOpHeadsStoreInitError> {
        let store = Self {
            root_dir: root_dir.to_path_buf(),
        };
        store.initialize(root_op_id)?;
        Ok(store)
    }

    /// Initializes a new op heads store in `dir` with `root_op_id` as the only
    /// head.
    fn initialize(&self, root_op_id: &OperationId) -> Result<(), SimpleOpHeadsStoreInitError> {
        let repo_heads_dir = self.repo_heads_dir();
        fs::create_dir(&repo_heads_dir).context(&repo_heads_dir)?;
        let workspace_heads_root = self.root_dir.join("workspace_heads");
        fs::create_dir(&workspace_heads_root).context(&workspace_heads_root)?;
        self.add_op_head(&OpHeadsKey::Repo, root_op_id)?;
        Ok(())
    }

    /// Loads an existing op heads store from `dir`.
    pub fn load(root_dir: &Path) -> Self {
        Self {
            root_dir: root_dir.to_path_buf(),
        }
    }

    fn add_op_head(&self, op_heads_key: &OpHeadsKey, id: &OperationId) -> Result<(), PathError> {
        let dir = self.operations_dir(op_heads_key);
        let path = dir.join(id.hex());
        std::fs::write(&path, "").context(path)
    }

    fn remove_op_head(&self, op_heads_key: &OpHeadsKey, id: &OperationId) -> Result<(), PathError> {
        let dir = self.operations_dir(op_heads_key);
        let path = dir.join(id.hex());
        std::fs::remove_file(&path)
            .or_else(|err| {
                if err.kind() == io::ErrorKind::NotFound {
                    // It's fine if the old head was not found. It probably means
                    // that we're on a distributed file system where the locking
                    // doesn't work. We'll probably end up with two current
                    // heads. We'll detect that next time we load the view.
                    Ok(())
                } else {
                    Err(err)
                }
            })
            .context(path)
    }

    fn operations_dir(&self, op_heads_key: &OpHeadsKey) -> PathBuf {
        match op_heads_key {
            OpHeadsKey::Repo => self.repo_heads_dir(),
            OpHeadsKey::Workspace(workspace_id) => self.workspace_heads_dir(workspace_id),
        }
    }

    fn repo_heads_dir(&self) -> PathBuf {
        self.root_dir.join("heads")
    }

    fn workspace_heads_dir(&self, workspace_id: &WorkspaceId) -> PathBuf {
        self.root_dir
            .join("workspace_heads")
            .join(workspace_id.hex())
    }
}

struct SimpleOpHeadsStoreLock {
    _lock: FileLock,
}

impl OpHeadsStoreLock for SimpleOpHeadsStoreLock {}

#[async_trait]
impl OpHeadsStore for SimpleOpHeadsStore {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn update_op_heads(
        &self,
        op_heads_key: &OpHeadsKey,
        old_ids: &[OperationId],
        new_id: &OperationId,
    ) -> Result<(), OpHeadsStoreError> {
        self.add_op_head(op_heads_key, new_id)
            .map_err(|err| OpHeadsStoreError::Write {
                new_op_id: new_id.clone(),
                source: err.into(),
            })?;
        for old_id in old_ids {
            if old_id == new_id {
                continue;
            }
            self.remove_op_head(op_heads_key, old_id)
                .map_err(|err| OpHeadsStoreError::Write {
                    new_op_id: new_id.clone(),
                    source: err.into(),
                })?;
        }
        Ok(())
    }

    async fn get_op_heads(
        &self,
        op_heads_key: &OpHeadsKey,
    ) -> Result<Vec<OperationId>, OpHeadsStoreError> {
        let mut op_heads = vec![];
        let dir = self.operations_dir(op_heads_key);
        for op_head_entry in
            std::fs::read_dir(&dir).map_err(|err| OpHeadsStoreError::Read(err.into()))?
        {
            let op_head_file_name = op_head_entry
                .map_err(|err| OpHeadsStoreError::Read(err.into()))?
                .file_name();
            let op_head_file_name = op_head_file_name.to_str().ok_or_else(|| {
                OpHeadsStoreError::Read(
                    format!("Non-utf8 in op head file name: {op_head_file_name:?}").into(),
                )
            })?;
            if let Some(op_head) = hex_util::decode_hex(op_head_file_name) {
                op_heads.push(OperationId::new(op_head));
            }
        }
        op_heads.sort();
        if op_heads.is_empty() {
            Err(OpHeadsStoreError::Read(
                "Corrupt repository: no head operation".into(),
            ))
        } else {
            Ok(op_heads)
        }
    }

    async fn init_op_heads(
        &self,
        op_heads_key: &OpHeadsKey,
        root_op_id: &OperationId,
    ) -> Result<(), OpHeadsStoreError> {
        if let OpHeadsKey::Repo = op_heads_key {
            return Ok(());
        }
        let workspace_op_heads_dir = self.operations_dir(op_heads_key);
        fs::create_dir(&workspace_op_heads_dir)
            .context(&workspace_op_heads_dir)
            .map_err(|err| OpHeadsStoreError::Write {
                new_op_id: root_op_id.clone(),
                source: err.into(),
            })?;
        self.add_op_head(op_heads_key, root_op_id)
            .map_err(|err| OpHeadsStoreError::Write {
                new_op_id: root_op_id.clone(),
                source: err.into(),
            })?;
        Ok(())
    }

    async fn lock(
        &self,
        op_heads_key: &OpHeadsKey,
    ) -> Result<Box<dyn OpHeadsStoreLock + '_>, OpHeadsStoreError> {
        let dir = self.operations_dir(op_heads_key);
        let lock =
            FileLock::lock(dir.join("lock")).map_err(|err| OpHeadsStoreError::Lock(err.into()))?;
        Ok(Box::new(SimpleOpHeadsStoreLock { _lock: lock }))
    }
}

#[cfg(test)]
mod tests {

    use std::slice;

    use pollster::FutureExt as _;
    use test_case::test_case;

    use super::*;
    use crate::tests::TestResult;

    struct TestCase {
        op_heads_key: OpHeadsKey,
    }

    fn repo_op_heads() -> TestCase {
        TestCase {
            op_heads_key: OpHeadsKey::Repo,
        }
    }

    fn workspace_op_heads() -> TestCase {
        TestCase {
            op_heads_key: OpHeadsKey::Workspace(WorkspaceId::from_hex("abcd1234")),
        }
    }

    #[test_case(repo_op_heads())]
    #[test_case(workspace_op_heads())]
    fn test_op_heads(case: TestCase) -> TestResult {
        let dir = tempfile::tempdir()?;
        let op_heads_key = &case.op_heads_key;

        let op1 = OperationId::from_hex("1111");
        let op2 = OperationId::from_hex("2222");
        let op3 = OperationId::from_hex("3333");
        let op4 = OperationId::from_hex("4444");

        // Initial op head is respected
        let op_heads_store = SimpleOpHeadsStore::init_op_heads_store(dir.path(), &op1)?;
        op_heads_store
            .init_op_heads(op_heads_key, &op1)
            .block_on()?;

        let op_heads = op_heads_store.get_op_heads(op_heads_key).block_on()?;
        assert_eq!(op_heads, vec![op1.clone()]);

        // Simple replacement
        op_heads_store
            .update_op_heads(op_heads_key, slice::from_ref(&op1), &op2)
            .block_on()?;
        let op_heads = op_heads_store.get_op_heads(op_heads_key).block_on()?;
        assert_eq!(op_heads, vec![op2.clone()]);

        // Duplicating is a no-op
        op_heads_store
            .update_op_heads(op_heads_key, &[], &op2)
            .block_on()?;
        let op_heads = op_heads_store.get_op_heads(op_heads_key).block_on()?;
        assert_eq!(op_heads, vec![op2.clone()]);

        // Deleting non-head is a no-op
        op_heads_store
            .update_op_heads(op_heads_key, slice::from_ref(&op1), &op2)
            .block_on()?;
        let op_heads = op_heads_store.get_op_heads(op_heads_key).block_on()?;
        assert_eq!(op_heads, vec![op2.clone()]);

        // Can create multiple heads
        op_heads_store
            .update_op_heads(op_heads_key, &[], &op3)
            .block_on()?;
        let op_heads = op_heads_store.get_op_heads(op_heads_key).block_on()?;
        assert_eq!(op_heads, vec![op2.clone(), op3.clone()]);

        // Can replace multiple heads
        op_heads_store
            .update_op_heads(op_heads_key, &[op2.clone(), op3.clone()], &op4)
            .block_on()?;
        let op_heads = op_heads_store.get_op_heads(op_heads_key).block_on()?;
        assert_eq!(op_heads, vec![op4.clone()]);

        // Can replace multiple heads by one of the old heads
        op_heads_store
            .update_op_heads(op_heads_key, &[], &op3)
            .block_on()?;
        op_heads_store
            .update_op_heads(op_heads_key, &[op3.clone(), op4.clone()], &op4)
            .block_on()?;
        let op_heads = op_heads_store.get_op_heads(op_heads_key).block_on()?;
        assert_eq!(op_heads, vec![op4.clone()]);

        Ok(())
    }
}
