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

//! Git attributes parsing and evaluation.
//!
//! This module provides the `GitAttributes` struct for parsing and evaluating
//! `.gitattributes` files. To support reading attributes both from the working
//! copy (disk) and from the repository's tree (store), the loading mechanism is
//! abstracted using the `FileLoader` trait.
//!
//! Depending on the context, we may choose which loader acts as the "primary"
//! source for the `.gitattributes` file via `SearchPriority`:
//!
//! - `SearchPriority::Disk`: Used when operating on the working copy. The
//!   `DiskFileLoader` is checked first to ensure uncommitted changes to
//!   `.gitattributes` are respected.
//! - `SearchPriority::Store`: Useful when the working copy is not a concern
//!   (e.g., historical gitattributes). The `TreeFileLoader` is checked first.
//!   Ignores any working-copy changes on the "primary" read.
//!
//! In either mode, if the `.gitattributes` file is not found by the "primary"
//! loader for a given directory, we fall back to checking the "secondary"
//! loader.
//!
//! Attribute rules are loaded lazily on a per-directory basis. When evaluating
//! a path like `a/b/file.txt`, the system recursively evaluates rules from the
//! repository root down to `a/b/`. Child directories inherit and can override
//! parent rules. Git macros are restricted to the root directory. Parsed rules
//! for each directory are cached. This implementation attempts to follow Git
//! handles attributes.

use std::collections::HashMap;
use std::collections::HashSet;
use std::fs::File;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use futures::AsyncRead;
use futures::AsyncReadExt as _;
use futures::io::AllowStdIo;
use gix_attributes::Search;
use gix_attributes::State;
use gix_attributes::glob::pattern::Case;
use gix_attributes::search::MetadataCollection;
use gix_attributes::search::Outcome;
use jj_core::backend::MergedTreeValueExt as _;
use jj_core::backend::TreeValue;
use jj_core::merge::SameChange;
use jj_core::merged_tree::MergedTree;
use jj_core::repo_path::RepoPath;
use jj_core::repo_path::RepoPathBuf;
use jj_core::repo_path::RepoPathComponent;

/// Git Attributes instance
///
/// This struct handles accessing .gitattributes files
/// and maintains a cache to prevent loading the same file twice.
///
/// It's lazy loaded so .gitattributes files are only accessed
/// if you search for attributes for a given path.
pub struct GitAttributes {
    disk_file_loader: Arc<dyn FileLoader>,
    store_file_loader: Arc<dyn FileLoader>,
    node_cache: Mutex<HashMap<RepoPathBuf, Arc<GitAttributesNode>>>,
}

/// Source of `.gitattributes` file contents.
#[async_trait::async_trait]
pub trait FileLoader: Send + Sync {
    /// Loads a file in a given `path`
    ///
    /// Returns Some(..) if the file was found and None if not
    async fn load(
        &self,
        path: &RepoPath,
    ) -> Result<Option<Box<dyn AsyncRead + Send + Unpin>>, GitAttributesError>;
}

/// Loads `.gitattributes` files from a tree in the store.
pub struct TreeFileLoader {
    tree: MergedTree,
}
impl TreeFileLoader {
    /// Creates a loader that reads from `tree`.
    pub fn new(tree: MergedTree) -> Self {
        Self { tree }
    }
}

#[async_trait::async_trait]
impl FileLoader for TreeFileLoader {
    async fn load(
        &self,
        path: &RepoPath,
    ) -> Result<Option<Box<dyn AsyncRead + Send + Unpin>>, GitAttributesError> {
        let merged_tree_value =
            self.tree
                .path_value(path)
                .await
                .map_err(|err| GitAttributesError {
                    message: "Could not retrieve the value from path".to_string(),
                    source: err.into(),
                })?;
        let maybe_file_merge = merged_tree_value.to_file_id_merge();
        // try to resolve the file
        let id = match maybe_file_merge
            .as_ref()
            .and_then(|files| files.resolve_trivial(SameChange::Accept))
        {
            Some(Some(id)) => id,
            Some(None) => return Ok(None),
            None => {
                // conflict path
                let Some(id) = merged_tree_value.iter().find_map(|tree_value| {
                    let Some(TreeValue::File { id, .. }) = tree_value else {
                        return None;
                    };
                    Some(id)
                }) else {
                    return Ok(None);
                };
                id
            }
        };

        let result =
            self.tree
                .store()
                .read_file(path, id)
                .await
                .map_err(|err| GitAttributesError {
                    message: "Could not retrieve the value from path".to_string(),
                    source: err.into(),
                })?;
        Ok(Some(Box::new(result)))
    }
}

/// Loads `.gitattributes` files from the working copy on disk.
pub struct DiskFileLoader {
    repo_root: PathBuf,
}

impl DiskFileLoader {
    /// Creates a loader that reads files relative to `repo_root`.
    pub fn new(repo_root: PathBuf) -> Self {
        Self { repo_root }
    }
}

#[async_trait::async_trait]
impl FileLoader for DiskFileLoader {
    async fn load(
        &self,
        path: &RepoPath,
    ) -> Result<Option<Box<dyn AsyncRead + Send + Unpin>>, GitAttributesError> {
        let path = path
            .to_fs_path(&self.repo_root)
            .map_err(|err| GitAttributesError {
                message: "Could not convert path into fs path".to_string(),
                source: err.into(),
            })?;

        // we use symlink_metadata to not follow symlinks to follow Git's behavior.
        let metadata = match path.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                return Ok(None);
            }
            Err(err) => {
                return Err(GitAttributesError {
                    message: format!("Failed to obtain the file metadata of {}", path.display()),
                    source: err.into(),
                });
            }
        };
        if !metadata.is_file() {
            return Ok(None);
        }

        let file = match File::open(&path) {
            Ok(file) => file,
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                return Ok(None);
            }
            Err(err) => {
                return Err(GitAttributesError {
                    message: format!("Failed to open the file at {}", path.display()),
                    source: err.into(),
                });
            }
        };
        Ok(Some(Box::new(AllowStdIo::new(file))))
    }
}

struct SearchAndCollection {
    search: Search,
    collection: MetadataCollection,
}

struct GitAttributesNode {
    disk_first: futures::lock::Mutex<Option<Arc<SearchAndCollection>>>,
    store_first: futures::lock::Mutex<Option<Arc<SearchAndCollection>>>,
    disk_file_loader: Arc<dyn FileLoader>,
    store_file_loader: Arc<dyn FileLoader>,
    parent: Option<Arc<Self>>,
    path: RepoPathBuf,
}

impl GitAttributesNode {
    async fn get_disk_first(&self) -> Result<Arc<SearchAndCollection>, GitAttributesError> {
        self.primary_then_secondary(SearchPriority::Disk).await
    }
    async fn get_store_first(&self) -> Result<Arc<SearchAndCollection>, GitAttributesError> {
        self.primary_then_secondary(SearchPriority::Store).await
    }

    fn store(
        &self,
        priority: SearchPriority,
    ) -> &futures::lock::Mutex<Option<Arc<SearchAndCollection>>> {
        match priority {
            SearchPriority::Store => &self.store_first,
            SearchPriority::Disk => &self.disk_first,
        }
    }

    fn primary_loader(&self, priority: SearchPriority) -> &Arc<dyn FileLoader> {
        match priority {
            SearchPriority::Store => &self.store_file_loader,
            SearchPriority::Disk => &self.disk_file_loader,
        }
    }

    fn secondary_loader(&self, priority: SearchPriority) -> &Arc<dyn FileLoader> {
        match priority {
            SearchPriority::Store => &self.disk_file_loader,
            SearchPriority::Disk => &self.store_file_loader,
        }
    }

    async fn primary_then_secondary(
        &self,
        priority: SearchPriority,
    ) -> Result<Arc<SearchAndCollection>, GitAttributesError> {
        let store = self.store(priority);
        let mut guard = store.lock().await;
        if let Some(res) = guard.as_ref() {
            return Ok(res.clone());
        }

        let parent_metadata = match &self.parent {
            // we use pin because this is a recursive call
            Some(parent) => Box::pin(parent.primary_then_secondary(priority)).await?,
            None => {
                let mut search = Search::default();
                let mut collection = MetadataCollection::default();
                // initialize search
                search
                    .add_patterns_buffer(
                        b"[attr]binary -diff -merge -text",
                        "[builtin]".into(),
                        None,
                        &mut collection,
                        true, /* allow macros */
                    )
                    .map_err(|err| GitAttributesError {
                        message: "Could not parse builtin gitattributes".to_string(),
                        source: err.into(),
                    })?;
                Arc::new(SearchAndCollection { search, collection })
            }
        };
        let git_attributes_path =
            self.path
                .join(RepoPathComponent::new(".gitattributes").map_err(|err| {
                    GitAttributesError {
                        message: "Could not join path with .gitattributes".to_string(),
                        source: err.into(),
                    }
                })?);
        let mut async_reader = match self
            .primary_loader(priority)
            .load(&git_attributes_path)
            .await?
        {
            Some(reader) => reader,
            None => {
                // fallback to the secondary loader
                match self
                    .secondary_loader(priority)
                    .load(&git_attributes_path)
                    .await?
                {
                    Some(reader) => reader,
                    None => {
                        *guard = Some(parent_metadata.clone());
                        return Ok(parent_metadata);
                    }
                }
            }
        };
        let mut bytes = Vec::new();
        async_reader
            .read_to_end(&mut bytes)
            .await
            .map_err(|err| GitAttributesError {
                source: err.into(),
                message: "Could not read .gitattributes file".into(),
            })?;
        let mut search = parent_metadata.search.clone();
        let mut collection = parent_metadata.collection.clone();

        search
            .add_patterns_buffer(
                &bytes,
                git_attributes_path
                    .to_fs_path(&PathBuf::new())
                    .map_err(|err| GitAttributesError {
                        message: "Could not convert gitattributes path into PathBuf".to_string(),
                        source: err.into(),
                    })?,
                Some(&PathBuf::new()),
                &mut collection,
                // Macros can only be defined in top-level gitattributes:
                // https://git-scm.com/docs/gitattributes#_defining_macro_attributes
                self.parent.is_none(), /* allow macros */
            )
            .map_err(|err| GitAttributesError {
                message: "Could not parse .gitattributes file".to_string(),
                source: err.into(),
            })?;

        let res = Arc::new(SearchAndCollection { search, collection });
        *guard = Some(res.clone());
        Ok(res)
    }
}

/// Which loader to check first for each `.gitattributes` file.
#[derive(Clone, Copy)]
pub enum SearchPriority {
    /// Prefer the file in the store.
    Store,
    /// Prefer the file on disk.
    Disk,
}

impl GitAttributes {
    /// Creates a new instance with store and disk file loaders.
    pub fn new(
        store_file_loader: impl FileLoader + 'static,
        disk_file_loader: impl FileLoader + 'static,
    ) -> Self {
        Self {
            store_file_loader: Arc::new(store_file_loader),
            disk_file_loader: Arc::new(disk_file_loader),
            node_cache: Default::default(),
        }
    }

    pub(crate) async fn search(
        &self,
        path: &RepoPath,
        attribute_names: impl AsRef<[&str]>,
        priority: SearchPriority,
    ) -> Result<HashMap<String, State>, GitAttributesError> {
        let attributes = self.get_git_attributes_node(path);
        let store = match priority {
            SearchPriority::Store => attributes.get_store_first().await?,
            SearchPriority::Disk => attributes.get_disk_first().await?,
        };
        let SearchAndCollection { search, collection } = &*store;

        let mut out = Outcome::default();
        out.initialize_with_selection(
            collection,
            // From<&str> is implemented for KStringRef
            attribute_names.as_ref().iter().copied(),
        );
        search.pattern_matching_relative_path(
            path.as_internal_file_string().into(),
            Case::Sensitive,
            None,
            &mut out,
        );

        let mut map = out
            .iter_selected()
            .map(|attr| {
                let val = attr.assignment.to_owned();
                (val.name.as_str().to_string(), val.state)
            })
            .collect::<HashMap<String, State>>();

        // go over attributes and mark as unspecified if not set
        for attribute_name in attribute_names.as_ref() {
            map.entry(attribute_name.to_string())
                .or_insert(State::Unspecified);
        }

        Ok(map)
    }

    fn get_git_attributes_node(&self, path: &RepoPath) -> Arc<GitAttributesNode> {
        let path = path.parent().unwrap_or(RepoPath::root());
        let mut val = self.node_cache.lock().expect("Not be poisoned");
        self.inner(&mut val, path)
    }

    fn inner(
        &self,
        map: &mut HashMap<RepoPathBuf, Arc<GitAttributesNode>>,
        path: &RepoPath,
    ) -> Arc<GitAttributesNode> {
        if let Some(node) = map.get(path) {
            return node.clone();
        }
        let parent = path.parent().map(|parent| self.inner(map, parent));
        let new_node = Arc::new(GitAttributesNode {
            disk_first: futures::lock::Mutex::new(None),
            store_first: futures::lock::Mutex::new(None),
            disk_file_loader: self.disk_file_loader.clone(),
            store_file_loader: self.store_file_loader.clone(),
            parent,
            path: path.to_owned(),
        });
        map.insert(path.to_owned(), new_node.clone());
        new_node
    }
}

impl GitAttributes {
    /// Returns whether the given `path` has a `filter` attribute in
    /// .gitattributes whose value is contained in `ignore_filters`.
    pub async fn filter_matches(
        &self,
        path: &RepoPath,
        ignore_filters: &HashSet<String>,
        priority: SearchPriority,
    ) -> Result<bool, GitAttributesError> {
        if ignore_filters.is_empty() {
            return Ok(false);
        }
        let result = self.search(path, ["filter"], priority).await?;

        let Some(State::Value(value)) = result.get("filter") else {
            return Ok(false);
        };
        let value = value.as_ref().as_bstr();
        Ok(ignore_filters.iter().any(|state| value == state.as_str()))
    }
}

/// Errors for GitAttributes
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct GitAttributesError {
    message: String,
    #[source]
    source: Box<dyn std::error::Error + Send + Sync>,
}

#[cfg(test)]
mod tests {

    use futures::io::Cursor;
    use gix_attributes::state::Value;
    use indoc::indoc;
    use pollster::FutureExt as _;

    use super::*;

    type TestStore = HashMap<RepoPathBuf, Result<String, String>>;

    #[async_trait::async_trait]
    impl FileLoader for TestStore {
        async fn load(
            &self,
            path: &RepoPath,
        ) -> Result<Option<Box<dyn AsyncRead + Send + Unpin>>, GitAttributesError> {
            let Some(mocked_result) = self.get(path) else {
                return Ok(None);
            };
            let data = mocked_result.clone();
            match data {
                Ok(data) => Ok(Some(Box::new(Cursor::new(Vec::from(data))))),
                Err(message) => Err(GitAttributesError {
                    message: message.clone(),
                    source: message.into(),
                }),
            }
        }
    }

    fn repo_path(path: &str) -> &RepoPath {
        RepoPath::from_internal_string(path).unwrap()
    }

    fn create_git_attributes(files: &[(&'static str, &'static str)]) -> GitAttributes {
        let data: TestStore = files
            .iter()
            .map(|(key, value)| (repo_path(key).to_owned(), Ok(value.to_string())))
            .collect();

        GitAttributes::new(HashMap::new(), data)
    }

    fn assert_search_output(
        git_attributes: &GitAttributes,
        file: &str,
        attribute: &str,
        expected: State,
    ) {
        assert_search_output_with_priority(
            git_attributes,
            file,
            attribute,
            expected,
            SearchPriority::Disk,
        );
    }

    fn assert_search_output_with_priority(
        git_attributes: &GitAttributes,
        file: &str,
        attribute: &str,
        expected: State,
        search: SearchPriority,
    ) {
        let map = git_attributes
            .search(repo_path(file), &[attribute], search)
            .block_on()
            .unwrap();
        assert_eq!(map.len(), 1);
        assert_eq!(*map.get(attribute).unwrap(), expected);
    }

    fn assert_attribute_output(
        git_attributes_content: &'static str,
        file: &str,
        attribute: &str,
        expected: State,
    ) {
        let git_attributes = create_git_attributes(&[(".gitattributes", git_attributes_content)]);
        assert_search_output(&git_attributes, file, attribute, expected);
    }

    #[test]
    fn test_search_state_set() {
        assert_attribute_output("abc foo", "abc", "foo", State::Set);
    }

    #[test]
    fn test_search_state_eol_lf() {
        assert_attribute_output("foo eol=lf", "foo", "eol", State::Value(Value::from("lf")));
    }

    #[test]
    fn test_search_unset() {
        assert_attribute_output("foo -text", "foo", "text", State::Unset);
    }

    #[test]
    fn test_search_unspecified() {
        assert_attribute_output("foo !text", "foo", "text", State::Unspecified);
    }

    #[test]
    fn test_search_unspecified_no_pattern() {
        assert_attribute_output("foo elo=lf", "bar", "text", State::Unspecified);
        assert_attribute_output("foo elo=lf", "bar", "elo", State::Unspecified);
    }

    #[test]
    fn test_path_and_pattern_matching() {
        // Using https://git-scm.com/docs/gitattributes#_examples as example
        // It's not 1:1 because we don't support $GIT_DIR/info/.gitattributes
        // that would override in-tree settings.
        let git_attributes = create_git_attributes(&[
            (".gitattributes", "abc	foo bar baz"),
            (
                "t/.gitattributes",
                indoc! {"
                    ab*	merge=filfre
                    abc	-foo -bar
                    *.c	frotz
                "},
            ),
        ]);

        assert_search_output(&git_attributes, "t/abc", "foo", State::Unset);
        assert_search_output(&git_attributes, "t/abc", "bar", State::Unset);
        assert_search_output(&git_attributes, "t/abc", "baz", State::Set);
        assert_search_output(
            &git_attributes,
            "t/abc",
            "merge",
            State::Value(Value::from("filfre")),
        );
        assert_search_output(&git_attributes, "t/abc", "frotz", State::Unspecified);
    }

    #[test]
    fn test_glob_matching() {
        assert_attribute_output("*.txt text", "bar.txt", "text", State::Set);
        assert_attribute_output("foo/ text", "foo/bar.txt", "text", State::Unspecified);
        assert_attribute_output("**/bar.rs text", "baz/bar.rs", "text", State::Set);
    }

    #[test]
    fn test_case_sensitive_attr() {
        assert_attribute_output(
            indoc! {"
                foo text
                FOO -text
            "},
            "foo",
            "text",
            State::Set,
        );
        assert_attribute_output(
            indoc! {"
                foo text
                FOO -text
            "},
            "FOO",
            "text",
            State::Unset,
        );
    }

    #[test]
    fn test_subdirectory_override() {
        let git_attributes = create_git_attributes(&[
            (".gitattributes", "abc	!baz"),
            ("t/.gitattributes", "abc baz"),
        ]);
        assert_search_output(&git_attributes, "t/abc", "baz", State::Set);
    }

    #[test]
    fn test_subdirectory_root_match() {
        assert_attribute_output("baz/foo text", "baz/foo", "text", State::Set);
    }

    #[test]
    fn test_directory_shouldnt_match() {
        assert_attribute_output("foo text", "foo/bar.txt", "text", State::Unspecified);
    }

    #[test]
    fn test_subdirectory_attribute() {
        let git_attributes = create_git_attributes(&[("foo/.gitattributes", "bar.txt text")]);
        assert_search_output(&git_attributes, "foo/bar.txt", "text", State::Set);
    }

    #[test]
    fn test_macro_definition() {
        let git_attributes = create_git_attributes(&[
            (
                ".gitattributes",
                indoc! {"
                    [attr]base_macro a
                    [attr]override_macro b
                "},
            ),
            (
                "foo1/.gitattributes",
                indoc! {"
                    # this macro definition shouldn't take effect.
                    [attr]override_macro c
                    # this macro definition shouldn't take effect.
                    [attr]new_macro e
                    bar base_macro override_macro new_macro
                "},
            ),
            (
                "foo2/.gitattributes",
                indoc! {"
                    # this macro definition shouldn't take effect.
                    [attr]override_macro d
                    # this macro definition shouldn't take effect.
                    [attr]new_macro e
                    bar base_macro override_macro new_macro
                "},
            ),
        ]);
        assert_search_output(&git_attributes, "foo1/bar", "a", State::Set);
        assert_search_output(&git_attributes, "foo1/bar", "b", State::Set);
        assert_search_output(&git_attributes, "foo1/bar", "c", State::Unspecified);
        assert_search_output(&git_attributes, "foo1/bar", "d", State::Unspecified);
        assert_search_output(&git_attributes, "foo1/bar", "e", State::Unspecified);
        assert_search_output(&git_attributes, "foo1/bar", "new_macro", State::Set);

        assert_search_output(&git_attributes, "foo2/bar", "a", State::Set);
        assert_search_output(&git_attributes, "foo2/bar", "b", State::Set);
        assert_search_output(&git_attributes, "foo2/bar", "c", State::Unspecified);
        assert_search_output(&git_attributes, "foo2/bar", "d", State::Unspecified);
        assert_search_output(&git_attributes, "foo2/bar", "e", State::Unspecified);
        assert_search_output(&git_attributes, "foo2/bar", "new_macro", State::Set);
    }

    #[test]
    fn test_search_priority_and_fallback() {
        let disk = TestStore::from([(
            repo_path("foo/.gitattributes").to_owned(),
            Ok("*.txt text".to_string()),
        )]);

        let store = TestStore::from([(
            repo_path("bar/.gitattributes").to_owned(),
            Ok("*.txt text".to_string()),
        )]);

        let git_attributes = GitAttributes::new(store, disk);
        assert_search_output_with_priority(
            &git_attributes,
            "foo/bar.txt",
            "text",
            State::Set,
            SearchPriority::Disk,
        );
        assert_search_output_with_priority(
            &git_attributes,
            "foo/bar.txt",
            "text",
            State::Set,
            SearchPriority::Store,
        );
        assert_search_output_with_priority(
            &git_attributes,
            "bar/bar.txt",
            "text",
            State::Set,
            SearchPriority::Store,
        );
        assert_search_output_with_priority(
            &git_attributes,
            "bar/bar.txt",
            "text",
            State::Set,
            SearchPriority::Disk,
        );
    }

    #[test]
    fn test_file_loader_io_error() {
        let store: TestStore = TestStore::from([(
            repo_path(".gitattributes").to_owned(),
            Err("There was an IO error".to_string()),
        )]);

        let git_attributes = GitAttributes::new(store, HashMap::new());
        let result = &git_attributes
            .search(repo_path("foo/bar.txt"), &["text"], SearchPriority::Disk)
            .block_on();
        assert!(result.is_err());
        assert_eq!(
            &result.as_ref().unwrap_err().message,
            "There was an IO error",
        );
    }

    fn matches(input: &str, path: &str) -> bool {
        let data = TestStore::from([(
            RepoPathBuf::from_internal_string(".gitattributes").unwrap(),
            Ok(input.to_string()),
        )]);
        let attributes = GitAttributes::new(HashMap::new(), data);

        attributes
            .filter_matches(
                repo_path(path),
                &HashSet::from(["lfs".to_string()]),
                SearchPriority::Disk,
            )
            .block_on()
            .unwrap()
    }

    // Regression test for a bug found during development.
    //
    // `filter_matches()` is used by snapshot to decide whether a matching file
    // should be omitted. If loading .gitattributes fails, returning false would
    // silently snapshot a file that may be intentionally excluded. Preserve the
    // error so snapshot fails visibly instead.
    #[test]
    fn test_filter_matches_propagates_error() {
        let store: TestStore = TestStore::from([(
            repo_path(".gitattributes").to_owned(),
            Err("There was an IO error".to_string()),
        )]);
        let attributes = GitAttributes::new(store, HashMap::new());

        let error = attributes
            .filter_matches(
                repo_path("file.bin"),
                &HashSet::from(["lfs".to_string()]),
                SearchPriority::Disk,
            )
            .block_on()
            .unwrap_err();

        assert_eq!(error.message, "There was an IO error");
    }

    // Regression test for a bug found during development.
    //
    // This is distinct from `test_filter_matches_propagates_error()`: probing
    // for optional `.gitattributes` files below a path component that is
    // actually a file means no attributes file exists at that path. Treating
    // `NotADirectory` as fatal caused unrelated snapshot operations, such as
    // rename detection, to fail when they evaluated attributes for paths like
    // `file/.gitattributes`.
    #[test]
    fn test_disk_file_loader_ignores_file_in_attributes_path() {
        let temp_dir = tempfile::Builder::new()
            .prefix("jj-test-")
            .tempdir()
            .unwrap();
        std::fs::write(temp_dir.path().join("file"), "contents").unwrap();
        let loader = DiskFileLoader::new(temp_dir.path().to_owned());

        let loaded = loader
            .load(repo_path("file/.gitattributes"))
            .block_on()
            .unwrap();

        assert!(loaded.is_none());
    }

    #[test]
    fn test_gitattributes_empty_file() {
        assert!(!matches("", "foo"));
    }

    #[test]
    fn test_gitattributes_simple_match() {
        assert!(matches("*.bin filter=lfs\n", "file.bin"));
        assert!(!matches("*.bin filter=lfs\n", "file.txt"));
        assert!(!matches("*.bin filter=other\n", "file.bin"));
        assert!(!matches("*.bin filter=other\n", "path/to/file.bin"));
    }

    #[test]
    fn test_gitattributes_directory_match() {
        // patterns that match a directory do not recursively match paths inside that
        // directory (so using the trailing-slash path/ syntax is pointless in
        // an attributes file; use path/** instead)
        // https://git-scm.com/docs/gitattributes#_description
        assert!(!matches("dir/ filter=lfs\n", "dir/file.txt"));
        assert!(!matches("dir/ filter=lfs\n", "other/file.txt"));
        assert!(!matches("dir/ filter=lfs\n", "dir"));
    }

    #[test]
    fn test_gitattributes_path_match() {
        assert!(matches("path/to/file.bin filter=lfs\n", "path/to/file.bin"));
        assert!(!matches("path/to/file.bin filter=lfs\n", "path/file.bin"));
    }

    #[test]
    fn test_gitattributes_wildcard_match() {
        assert!(matches("*.bin filter=lfs\n", "file.bin"));
        assert!(matches("file.* filter=lfs\n", "file.bin"));
        assert!(matches("**/file.bin filter=lfs\n", "path/to/file.bin"));
    }

    #[test]
    fn test_gitattributes_multiple_attributes() {
        let input = "*.bin filter=lfs diff=binary\n";
        assert!(matches(input, "file.bin"));
        assert!(!matches("*.bin diff=binary\n", "file.bin")); // Only testing filter=lfs
    }

    #[test]
    fn test_gitattributes_chained_files() {
        let data = TestStore::from([
            (
                repo_path(".gitattributes").to_owned(),
                Ok("*.bin filter=lfs\n".to_string()),
            ),
            (
                repo_path("subdir/.gitattributes").to_owned(),
                Ok("*.txt filter=text\n".to_string()),
            ),
        ]);
        let attributes = GitAttributes::new(HashMap::new(), data);

        let filters = &HashSet::from(["lfs".to_string(), "text".to_string()]);
        assert!(
            attributes
                .filter_matches(repo_path("file.bin"), filters, SearchPriority::Disk)
                .block_on()
                .unwrap()
        );
        assert!(
            attributes
                .filter_matches(repo_path("subdir/file.txt"), filters, SearchPriority::Disk)
                .block_on()
                .unwrap()
        );
        assert!(
            !attributes
                .filter_matches(repo_path("file.txt"), filters, SearchPriority::Disk)
                .block_on()
                .unwrap()
        ); // Not in subdir
    }

    #[test]
    fn test_gitattributes_negated_pattern() {
        let input = "*.bin filter=lfs\n!important.bin filter=lfs\n";
        assert!(matches(input, "file.bin"));
        // negative patterns are forbidden
        // https://git-scm.com/docs/gitattributes#_description
        assert!(matches(input, "important.bin"));
    }

    #[test]
    fn test_gitattributes_multiple_filters() {
        let data = TestStore::from([
            (
                repo_path(".gitattributes").to_owned(),
                Ok(indoc! {"
                    *.bin filter=lfs
                    *.secret filter=git-crypt
                    *.txt filter=other
                "}
                .to_string()),
            ),
            (
                repo_path("subdir/.gitattributes").to_owned(),
                Ok("*.txt filter=text\n".to_string()),
            ),
        ]);

        // Create a GitAttributesFile with both "lfs" and "git-crypt" as ignore filters
        let attributes = GitAttributes::new(HashMap::new(), data);

        let filters = &HashSet::from(["lfs".to_string(), "git-crypt".to_string()]);

        // Test with lfs filter
        assert!(
            attributes
                .filter_matches(repo_path("file.bin"), filters, SearchPriority::Disk)
                .block_on()
                .unwrap()
        );
        // Test with git-crypt filter
        assert!(
            attributes
                .filter_matches(
                    repo_path("credentials.secret"),
                    filters,
                    SearchPriority::Disk
                )
                .block_on()
                .unwrap()
        );
        // Not In the filter
        assert!(
            !attributes
                .filter_matches(repo_path("file.bin2"), filters, SearchPriority::Disk)
                .block_on()
                .unwrap()
        );
        // Test that other filters don't match
        assert!(
            !attributes
                .filter_matches(repo_path("file.txt"), filters, SearchPriority::Disk)
                .block_on()
                .unwrap()
        );
    }
}
