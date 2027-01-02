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

//! Contains the [`Matcher`] trait which is used for matching against
//! [`RepoPath`]s and guiding walks of directory trees.

use std::collections::HashSet;
use std::fmt;
use std::fmt::Debug;

use globset::Glob;
use globset::GlobBuilder;
use itertools::Itertools as _;
use tracing::instrument;

use crate::repo_path::RepoPath;
use crate::repo_path::RepoPathComponentBuf;
use crate::repo_path::RepoPathTree;

/// Describes which tree entries need to be visited.
#[derive(PartialEq, Eq, Debug)]
pub enum Visit {
    /// Everything in the directory is *guaranteed* to match, no need to check
    /// descendants
    AllRecursively,
    /// Visit only the specified directories or files.
    Specific {
        /// Visit these specific directories.
        dirs: VisitDirs,
        /// Visit these specific files.
        files: VisitFiles,
    },
    /// Nothing in the directory or its subdirectories will match.
    ///
    /// This is the same as `Specific` with no directories or files. Use
    /// `Visit::set()` to get create an instance that's `Specific` or
    /// `Nothing` depending on the values at runtime.
    Nothing,
}

impl Visit {
    /// All entries in the directory need to be visited, but they are not
    /// guaranteed to match.
    const SOME: Self = Self::Specific {
        dirs: VisitDirs::All,
        files: VisitFiles::All,
    };

    /// Visit these sets of `dirs` and `files`.
    pub fn sets(dirs: HashSet<RepoPathComponentBuf>, files: HashSet<RepoPathComponentBuf>) -> Self {
        if dirs.is_empty() && files.is_empty() {
            Self::Nothing
        } else {
            Self::Specific {
                dirs: VisitDirs::Set(dirs),
                files: VisitFiles::Set(files),
            }
        }
    }

    /// Returns true if nothing is matched.
    pub fn is_nothing(&self) -> bool {
        *self == Self::Nothing
    }
}

/// Describes which subdirectories to visit.
#[derive(PartialEq, Eq, Debug)]
pub enum VisitDirs {
    /// Visit all possible directories.
    All,
    /// Visit the specified set of directories.
    Set(HashSet<RepoPathComponentBuf>),
}

/// Describes which files to visit.
#[derive(PartialEq, Eq, Debug)]
pub enum VisitFiles {
    /// Visit all possible files.
    All,
    /// Visit the specified set of files.
    Set(HashSet<RepoPathComponentBuf>),
}

/// How a path is involved in a conflict, as seen by the caller of
/// `Matcher::matches()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictStatus {
    /// The path's contents are an unresolved conflict that isn't between
    /// trees. When comparing two trees, this describes the "after" side.
    Conflicted,
    /// The path was conflicted on the "before" side of a comparison between
    /// two trees and isn't on the "after" side, including when it was deleted.
    /// Only callers that compare two trees can report this.
    Resolved,
}

/// The item a [`Matcher`] decides on: a path, plus any conflict state the
/// caller knows about.
#[derive(Clone, Copy, Debug)]
pub struct Matchee<'a> {
    /// The path being matched.
    path: &'a RepoPath,
    /// How the path is involved in a conflict, or `None` if it isn't, or if
    /// the caller has no conflict state to report (e.g. while snapshotting the
    /// working copy).
    conflict: Option<ConflictStatus>,
}

impl<'a> Matchee<'a> {
    /// Creates a matchee for `path`, ignoring the conflict state.
    pub fn new(path: &'a RepoPath) -> Self {
        Self {
            path,
            conflict: None,
        }
    }

    /// Creates a matchee for `path` with the given conflict state.
    pub fn new_with_conflict(path: &'a RepoPath, conflict: Option<ConflictStatus>) -> Self {
        Self { path, conflict }
    }

    /// Creates a matchee for the repository root.
    pub fn root() -> Self {
        Self {
            path: RepoPath::root(),
            conflict: None,
        }
    }
}

/// A [`Matcher`] matches against `RepoPath`s and helps guide a traversal of a
/// directory files.
pub trait Matcher: Debug + Send + Sync {
    /// Returns true if the `matchee` matches the given criteria.
    fn matches(&self, matchee: Matchee) -> bool;
    /// Returns a `Visit` which specifies how further traversal should commence.
    fn visit(&self, dir: &RepoPath) -> Visit;
}

impl<T: Matcher + ?Sized> Matcher for &T {
    fn matches(&self, matchee: Matchee) -> bool {
        <T as Matcher>::matches(self, matchee)
    }

    fn visit(&self, dir: &RepoPath) -> Visit {
        <T as Matcher>::visit(self, dir)
    }
}

impl<T: Matcher + ?Sized> Matcher for Box<T> {
    fn matches(&self, matchee: Matchee) -> bool {
        <T as Matcher>::matches(self, matchee)
    }

    fn visit(&self, dir: &RepoPath) -> Visit {
        <T as Matcher>::visit(self, dir)
    }
}

/// Matches no paths.
#[derive(PartialEq, Eq, Debug)]
pub struct NothingMatcher;

impl Matcher for NothingMatcher {
    fn matches(&self, _matchee: Matchee) -> bool {
        false
    }

    fn visit(&self, _dir: &RepoPath) -> Visit {
        Visit::Nothing
    }
}

/// Matches all paths.
#[derive(PartialEq, Eq, Debug)]
pub struct EverythingMatcher;

impl Matcher for EverythingMatcher {
    fn matches(&self, _matchee: Matchee) -> bool {
        true
    }

    fn visit(&self, _dir: &RepoPath) -> Visit {
        Visit::AllRecursively
    }
}

/// Matches the specified files.
#[derive(PartialEq, Eq, Debug)]
pub struct FilesMatcher {
    tree: RepoPathTree<FilesNodeKind>,
}

impl FilesMatcher {
    /// Create a new `FilesMatcher` for the given `files`.
    pub fn new(files: impl IntoIterator<Item = impl AsRef<RepoPath>>) -> Self {
        let mut tree = RepoPathTree::default();
        for f in files {
            tree.add(f.as_ref()).set_value(FilesNodeKind::File);
        }
        Self { tree }
    }
}

impl Matcher for FilesMatcher {
    fn matches(&self, matchee: Matchee) -> bool {
        self.tree
            .get(matchee.path)
            .is_some_and(|sub| *sub.value() == FilesNodeKind::File)
    }

    fn visit(&self, dir: &RepoPath) -> Visit {
        self.tree
            .get(dir)
            .map_or(Visit::Nothing, files_tree_to_visit_sets)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum FilesNodeKind {
    /// Represents an intermediate directory.
    #[default]
    Dir,
    /// Represents a file (which might also be an intermediate directory.)
    File,
}

fn files_tree_to_visit_sets(tree: &RepoPathTree<FilesNodeKind>) -> Visit {
    let mut dirs = HashSet::new();
    let mut files = HashSet::new();
    for (name, sub) in tree.children() {
        // should visit only intermediate directories
        if sub.has_children() {
            dirs.insert(name.to_owned());
        }
        if *sub.value() == FilesNodeKind::File {
            files.insert(name.to_owned());
        }
    }
    Visit::sets(dirs, files)
}

/// Matches paths on the given prefixes.
#[derive(Debug)]
pub struct PrefixMatcher {
    tree: RepoPathTree<PrefixNodeKind>,
}

impl PrefixMatcher {
    /// Create a new `PrefixMatcher` for the given `prefixes`.
    #[instrument(skip(prefixes))]
    pub fn new(prefixes: impl IntoIterator<Item = impl AsRef<RepoPath>>) -> Self {
        let mut tree = RepoPathTree::default();
        for prefix in prefixes {
            tree.add(prefix.as_ref()).set_value(PrefixNodeKind::Prefix);
        }
        Self { tree }
    }
}

impl Matcher for PrefixMatcher {
    fn matches(&self, matchee: Matchee) -> bool {
        self.tree
            .walk_to(matchee.path)
            .any(|(sub, _)| *sub.value() == PrefixNodeKind::Prefix)
    }

    fn visit(&self, dir: &RepoPath) -> Visit {
        for (sub, tail_path) in self.tree.walk_to(dir) {
            // ancestor of 'dir' matches prefix paths
            if *sub.value() == PrefixNodeKind::Prefix {
                return Visit::AllRecursively;
            }
            // 'dir' found, and is an ancestor of prefix paths
            if tail_path.is_root() {
                return prefix_tree_to_visit_sets(sub);
            }
        }
        Visit::Nothing
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum PrefixNodeKind {
    /// Represents an intermediate directory.
    #[default]
    Dir,
    /// Represents a file and prefix directory.
    Prefix,
}

fn prefix_tree_to_visit_sets(tree: &RepoPathTree<PrefixNodeKind>) -> Visit {
    let mut dirs = HashSet::new();
    let mut files = HashSet::new();
    for (name, sub) in tree.children() {
        // should visit both intermediate and prefix directories
        dirs.insert(name.to_owned());
        if *sub.value() == PrefixNodeKind::Prefix {
            files.insert(name.to_owned());
        }
    }
    Visit::sets(dirs, files)
}

/// Matches file or prefix paths with glob patterns.
#[derive(Clone, Debug)]
pub struct GlobsMatcher {
    tree: RepoPathTree<Option<regex::bytes::RegexSet>>,
    matches_prefix_paths: bool,
}

impl GlobsMatcher {
    /// Returns new matcher builder.
    pub fn builder<'a>() -> GlobsMatcherBuilder<'a> {
        GlobsMatcherBuilder {
            dir_patterns: vec![],
            matches_prefix_paths: false,
        }
    }
}

impl Matcher for GlobsMatcher {
    fn matches(&self, matchee: Matchee) -> bool {
        // check if any ancestor (dir, patterns) matches 'file'
        self.tree
            .walk_to(matchee.path)
            .take_while(|(_, tail_path)| !tail_path.is_root()) // only dirs
            .any(|(sub, tail_path)| {
                let tail = tail_path.as_internal_file_string().as_bytes();
                sub.value().as_ref().is_some_and(|pat| pat.is_match(tail))
            })
    }

    fn visit(&self, dir: &RepoPath) -> Visit {
        let mut max_visit = Visit::Nothing;
        for (sub, tail_path) in self.tree.walk_to(dir) {
            // ancestor of 'dir' has patterns
            if let Some(pat) = &sub.value() {
                let tail = tail_path.as_internal_file_string().as_bytes();
                if self.matches_prefix_paths && pat.is_match(tail) {
                    // 'dir' matches prefix patterns
                    return Visit::AllRecursively;
                } else {
                    max_visit = Visit::SOME;
                }
                if !self.matches_prefix_paths {
                    break; // can't narrow visit anymore
                }
            }
            // 'dir' found, and is an ancestor of pattern paths
            if tail_path.is_root() && max_visit == Visit::Nothing {
                let sub_dirs = sub.children().map(|(name, _)| name.to_owned()).collect();
                return Visit::sets(sub_dirs, HashSet::new());
            }
        }
        max_visit
    }
}

/// Constructs [`GlobsMatcher`] from patterns.
#[derive(Clone, Debug)]
pub struct GlobsMatcherBuilder<'a> {
    dir_patterns: Vec<(&'a RepoPath, &'a PathGlobPattern)>,
    matches_prefix_paths: bool,
}

impl<'a> GlobsMatcherBuilder<'a> {
    /// Whether or not the matcher will match prefix paths.
    pub fn prefix_paths(mut self, yes: bool) -> Self {
        self.matches_prefix_paths = yes;
        self
    }

    /// Returns true if no patterns have been added yet.
    pub fn is_empty(&self) -> bool {
        self.dir_patterns.is_empty()
    }

    /// Adds `pattern` that should be evaluated relative to `dir`.
    ///
    /// The `dir` should be the longest directory path that contains no glob
    /// meta characters.
    pub fn add(&mut self, dir: &'a RepoPath, pattern: &'a PathGlobPattern) {
        self.dir_patterns.push((dir, pattern));
    }

    /// Compiles matcher.
    pub fn build(self) -> GlobsMatcher {
        let Self {
            mut dir_patterns,
            matches_prefix_paths,
        } = self;
        dir_patterns.sort_unstable_by_key(|&(dir, _)| dir);

        let mut tree: RepoPathTree<Option<regex::bytes::RegexSet>> = Default::default();
        for (dir, chunk) in &dir_patterns.into_iter().chunk_by(|&(dir, _)| dir) {
            // Based on new_regex() in globset. We don't use GlobSet because
            // RepoPath separator should be "/" on all platforms.
            let mut regex_builder = if matches_prefix_paths {
                let regex_patterns = chunk.map(|(_, pattern)| pattern.to_prefix_regex());
                regex::bytes::RegexSetBuilder::new(regex_patterns)
            } else {
                regex::bytes::RegexSetBuilder::new(chunk.map(|(_, pattern)| pattern.as_regex()))
            };
            let regex = regex_builder
                .dot_matches_new_line(true)
                .build()
                .expect("glob regex should be valid");
            let sub = tree.add(dir);
            assert!(sub.value().is_none());
            sub.set_value(Some(regex));
        }

        GlobsMatcher {
            tree,
            matches_prefix_paths,
        }
    }
}

/// Wrapper for a [`Glob`] parsed with `literal_separator = true`.
#[derive(Clone)]
pub struct PathGlobPattern(Glob);

impl Debug for PathGlobPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PathGlobPattern")
            .field("glob", &self.0.glob())
            .field("re", &self.0.regex())
            // Omit opts and tokens
            .finish_non_exhaustive()
    }
}

impl PathGlobPattern {
    /// Parses case-sensitive glob pattern.
    pub fn parse(input: &str) -> Result<Self, globset::Error> {
        Self::parse_inner(input, false)
    }

    /// Parses case-insensitive glob pattern.
    pub fn parse_i(input: &str) -> Result<Self, globset::Error> {
        Self::parse_inner(input, true)
    }

    fn parse_inner(input: &str, icase: bool) -> Result<Self, globset::Error> {
        let glob = GlobBuilder::new(input)
            .literal_separator(true)
            .case_insensitive(icase)
            .build()?;
        Ok(Self(glob))
    }

    /// Returns the original glob pattern.
    pub fn as_str(&self) -> &str {
        self.0.glob()
    }

    /// Returns the regular expression string for this glob.
    pub fn as_regex(&self) -> &str {
        self.0.regex()
    }

    fn to_prefix_regex(&self) -> String {
        // Here we rely on the implementation detail of the globset crate.
        // Alternatively, we can construct an anchored regex automaton and test
        // prefix matching by feeding characters one by one.
        let prefix = self
            .0
            .regex()
            .strip_suffix('$')
            .expect("glob regex should be anchored");
        format!("{prefix}(?:/|$)")
    }
}

/// Matches paths whose conflict was resolved. Never matches when the caller
/// doesn't compare two trees.
#[derive(Clone, Debug)]
pub struct ResolvedMatcher;

impl Matcher for ResolvedMatcher {
    fn matches(&self, matchee: Matchee) -> bool {
        matchee.conflict == Some(ConflictStatus::Resolved)
    }

    fn visit(&self, _dir: &RepoPath) -> Visit {
        Visit::SOME
    }
}

/// Matches paths that are conflicted. Never matches when the caller has no
/// conflict state to report.
#[derive(Clone, Debug)]
pub struct ConflictedMatcher;

impl Matcher for ConflictedMatcher {
    fn matches(&self, matchee: Matchee) -> bool {
        matchee.conflict == Some(ConflictStatus::Conflicted)
    }

    fn visit(&self, _dir: &RepoPath) -> Visit {
        Visit::SOME
    }
}

/// Matches paths that are matched by any of the input matchers.
#[derive(Clone, Debug)]
pub struct UnionMatcher<M1, M2> {
    input1: M1,
    input2: M2,
}

impl<M1: Matcher, M2: Matcher> UnionMatcher<M1, M2> {
    /// Create a `UnionMatcher` matching when either of the inputs match.
    pub fn new(input1: M1, input2: M2) -> Self {
        Self { input1, input2 }
    }
}

impl<M1: Matcher, M2: Matcher> Matcher for UnionMatcher<M1, M2> {
    fn matches(&self, matchee: Matchee) -> bool {
        self.input1.matches(matchee) || self.input2.matches(matchee)
    }

    fn visit(&self, dir: &RepoPath) -> Visit {
        match self.input1.visit(dir) {
            Visit::AllRecursively => Visit::AllRecursively,
            Visit::Nothing => self.input2.visit(dir),
            Visit::Specific {
                dirs: dirs1,
                files: files1,
            } => match self.input2.visit(dir) {
                Visit::AllRecursively => Visit::AllRecursively,
                Visit::Nothing => Visit::Specific {
                    dirs: dirs1,
                    files: files1,
                },
                Visit::Specific {
                    dirs: dirs2,
                    files: files2,
                } => {
                    let dirs = match (dirs1, dirs2) {
                        (VisitDirs::All, _) | (_, VisitDirs::All) => VisitDirs::All,
                        (VisitDirs::Set(dirs1), VisitDirs::Set(dirs2)) => {
                            VisitDirs::Set(dirs1.iter().chain(&dirs2).cloned().collect())
                        }
                    };
                    let files = match (files1, files2) {
                        (VisitFiles::All, _) | (_, VisitFiles::All) => VisitFiles::All,
                        (VisitFiles::Set(files1), VisitFiles::Set(files2)) => {
                            VisitFiles::Set(files1.iter().chain(&files2).cloned().collect())
                        }
                    };
                    Visit::Specific { dirs, files }
                }
            },
        }
    }
}

/// Matches paths that are matched by the first input matcher but not by the
/// second.
#[derive(Clone, Debug)]
pub struct DifferenceMatcher<M1, M2> {
    /// The minuend
    wanted: M1,
    /// The subtrahend
    unwanted: M2,
}

impl<M1: Matcher, M2: Matcher> DifferenceMatcher<M1, M2> {
    /// Create a new `DifferenceMatcher` matching when `wanted` matches and
    /// `unwanted` does not.
    pub fn new(wanted: M1, unwanted: M2) -> Self {
        Self { wanted, unwanted }
    }
}

impl<M1: Matcher, M2: Matcher> Matcher for DifferenceMatcher<M1, M2> {
    fn matches(&self, matchee: Matchee) -> bool {
        self.wanted.matches(matchee) && !self.unwanted.matches(matchee)
    }

    fn visit(&self, dir: &RepoPath) -> Visit {
        match self.unwanted.visit(dir) {
            Visit::AllRecursively => Visit::Nothing,
            Visit::Nothing => self.wanted.visit(dir),
            Visit::Specific { .. } => match self.wanted.visit(dir) {
                Visit::AllRecursively => Visit::SOME,
                wanted_visit => wanted_visit,
            },
        }
    }
}

/// Matches paths that are matched by both input matchers.
#[derive(Clone, Debug)]
pub struct IntersectionMatcher<M1, M2> {
    input1: M1,
    input2: M2,
}

impl<M1: Matcher, M2: Matcher> IntersectionMatcher<M1, M2> {
    /// Create a `IntersectionMatcher` matching when both inputs match.
    pub fn new(input1: M1, input2: M2) -> Self {
        Self { input1, input2 }
    }
}

impl<M1: Matcher, M2: Matcher> Matcher for IntersectionMatcher<M1, M2> {
    fn matches(&self, matchee: Matchee) -> bool {
        self.input1.matches(matchee) && self.input2.matches(matchee)
    }

    fn visit(&self, dir: &RepoPath) -> Visit {
        match self.input1.visit(dir) {
            Visit::AllRecursively => self.input2.visit(dir),
            Visit::Nothing => Visit::Nothing,
            Visit::Specific {
                dirs: dirs1,
                files: files1,
            } => match self.input2.visit(dir) {
                Visit::AllRecursively => Visit::Specific {
                    dirs: dirs1,
                    files: files1,
                },
                Visit::Nothing => Visit::Nothing,
                Visit::Specific {
                    dirs: dirs2,
                    files: files2,
                } => {
                    let dirs = match (dirs1, dirs2) {
                        (VisitDirs::All, VisitDirs::All) => VisitDirs::All,
                        (dirs1, VisitDirs::All) => dirs1,
                        (VisitDirs::All, dirs2) => dirs2,
                        (VisitDirs::Set(dirs1), VisitDirs::Set(dirs2)) => {
                            VisitDirs::Set(dirs1.intersection(&dirs2).cloned().collect())
                        }
                    };
                    let files = match (files1, files2) {
                        (VisitFiles::All, VisitFiles::All) => VisitFiles::All,
                        (files1, VisitFiles::All) => files1,
                        (VisitFiles::All, files2) => files2,
                        (VisitFiles::Set(files1), VisitFiles::Set(files2)) => {
                            VisitFiles::Set(files1.intersection(&files2).cloned().collect())
                        }
                    };
                    match (&dirs, &files) {
                        (VisitDirs::Set(dirs), VisitFiles::Set(files))
                            if dirs.is_empty() && files.is_empty() =>
                        {
                            Visit::Nothing
                        }
                        _ => Visit::Specific { dirs, files },
                    }
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use maplit::hashset;

    use super::*;

    fn repo_path(value: &str) -> &RepoPath {
        RepoPath::from_internal_string(value).unwrap()
    }

    fn path_matchee(value: &str) -> Matchee<'_> {
        Matchee {
            path: RepoPath::from_internal_string(value).unwrap(),
            conflict: None,
        }
    }

    fn repo_path_component_buf(value: &str) -> RepoPathComponentBuf {
        RepoPathComponentBuf::new(value).unwrap()
    }

    fn glob(s: &str) -> PathGlobPattern {
        PathGlobPattern::parse(s).unwrap()
    }

    fn new_file_globs_matcher(dir_patterns: &[(&RepoPath, PathGlobPattern)]) -> GlobsMatcher {
        let mut builder = GlobsMatcher::builder();
        for (dir, pattern) in dir_patterns {
            builder.add(dir, pattern);
        }
        builder.build()
    }

    fn new_prefix_globs_matcher(dir_patterns: &[(&RepoPath, PathGlobPattern)]) -> GlobsMatcher {
        let mut builder = GlobsMatcher::builder().prefix_paths(true);
        for (dir, pattern) in dir_patterns {
            builder.add(dir, pattern);
        }
        builder.build()
    }

    #[test]
    fn test_nothing_matcher() {
        let m = NothingMatcher;
        assert!(!m.matches(Matchee::root()));
        assert!(!m.matches(path_matchee("file")));
        assert!(!m.matches(path_matchee("dir/file")));
        assert_eq!(m.visit(RepoPath::root()), Visit::Nothing);
    }

    #[test]
    fn test_everything_matcher() {
        let m = EverythingMatcher;
        assert!(m.matches(Matchee::root()));
        assert!(m.matches(path_matchee("file")));
        assert!(m.matches(path_matchee("dir/file")));
        assert_eq!(m.visit(RepoPath::root()), Visit::AllRecursively);
    }

    #[test]
    fn test_files_matcher_empty() {
        let m = FilesMatcher::new([] as [&RepoPath; 0]);
        assert!(!m.matches(Matchee::root()));
        assert!(!m.matches(path_matchee("file")));
        assert!(!m.matches(path_matchee("dir/file")));
        assert_eq!(m.visit(RepoPath::root()), Visit::Nothing);
    }

    #[test]
    fn test_files_matcher_root() {
        let m = FilesMatcher::new([RepoPath::root()]);
        assert!(m.matches(Matchee::root()));
        assert!(!m.matches(path_matchee("file")));
        assert!(!m.matches(path_matchee("dir/file")));
        // No sub directories nor files will match
        assert_eq!(m.visit(RepoPath::root()), Visit::Nothing);
        assert_eq!(m.visit(repo_path("dir")), Visit::Nothing);
    }

    #[test]
    fn test_files_matcher_nonempty() {
        let m = FilesMatcher::new([
            repo_path("dir1/subdir1/file1"),
            repo_path("dir1/subdir1/file2"),
            repo_path("dir1/subdir2/file3"),
            repo_path("file4"),
        ]);

        assert!(!m.matches(Matchee::root()));
        assert!(!m.matches(path_matchee("dir1")));
        assert!(!m.matches(path_matchee("dir1/subdir1")));
        assert!(m.matches(path_matchee("dir1/subdir1/file1")));
        assert!(m.matches(path_matchee("dir1/subdir1/file2")));
        assert!(!m.matches(path_matchee("dir1/subdir1/file3")));

        assert_eq!(
            m.visit(RepoPath::root()),
            Visit::sets(
                hashset! {repo_path_component_buf("dir1")},
                hashset! {repo_path_component_buf("file4")}
            )
        );
        assert_eq!(
            m.visit(repo_path("dir1")),
            Visit::sets(
                hashset! {
                    repo_path_component_buf("subdir1"),
                    repo_path_component_buf("subdir2"),
                },
                hashset! {}
            )
        );
        assert_eq!(
            m.visit(repo_path("dir1/subdir1")),
            Visit::sets(
                hashset! {},
                hashset! {
                    repo_path_component_buf("file1"),
                    repo_path_component_buf("file2"),
                },
            )
        );
        assert_eq!(
            m.visit(repo_path("dir1/subdir2")),
            Visit::sets(hashset! {}, hashset! {repo_path_component_buf("file3")})
        );
    }

    #[test]
    fn test_prefix_matcher_empty() {
        let m = PrefixMatcher::new([] as [&RepoPath; 0]);
        assert!(!m.matches(Matchee::root()));
        assert!(!m.matches(path_matchee("file")));
        assert!(!m.matches(path_matchee("dir/file")));
        assert_eq!(m.visit(RepoPath::root()), Visit::Nothing);
    }

    #[test]
    fn test_prefix_matcher_root() {
        let m = PrefixMatcher::new([RepoPath::root()]);
        // Matches all files
        assert!(m.matches(Matchee::root()));
        assert!(m.matches(path_matchee("file")));
        assert!(m.matches(path_matchee("dir/file")));
        // Visits all directories
        assert_eq!(m.visit(RepoPath::root()), Visit::AllRecursively);
        assert_eq!(m.visit(repo_path("foo/bar")), Visit::AllRecursively);
    }

    #[test]
    fn test_prefix_matcher_single_prefix() {
        let m = PrefixMatcher::new([repo_path("foo/bar")]);

        // Parts of the prefix should not match
        assert!(!m.matches(Matchee::root()));
        assert!(!m.matches(path_matchee("foo")));
        assert!(!m.matches(path_matchee("bar")));
        // A file matching the prefix exactly should match
        assert!(m.matches(path_matchee("foo/bar")));
        // Files in subdirectories should match
        assert!(m.matches(path_matchee("foo/bar/baz")));
        assert!(m.matches(path_matchee("foo/bar/baz/qux")));
        // Sibling files should not match
        assert!(!m.matches(path_matchee("foo/foo")));
        // An unrooted "foo/bar" should not match
        assert!(!m.matches(path_matchee("bar/foo/bar")));

        // The matcher should only visit directory foo/ in the root (file "foo"
        // shouldn't be visited)
        assert_eq!(
            m.visit(RepoPath::root()),
            Visit::sets(hashset! {repo_path_component_buf("foo")}, hashset! {})
        );
        // Inside parent directory "foo/", both subdirectory "bar" and file "bar" may
        // match
        assert_eq!(
            m.visit(repo_path("foo")),
            Visit::sets(
                hashset! {repo_path_component_buf("bar")},
                hashset! {repo_path_component_buf("bar")}
            )
        );
        // Inside a directory that matches the prefix, everything matches recursively
        assert_eq!(m.visit(repo_path("foo/bar")), Visit::AllRecursively);
        // Same thing in subdirectories of the prefix
        assert_eq!(m.visit(repo_path("foo/bar/baz")), Visit::AllRecursively);
        // Nothing in directories that are siblings of the prefix can match, so don't
        // visit
        assert_eq!(m.visit(repo_path("bar")), Visit::Nothing);
    }

    #[test]
    fn test_prefix_matcher_nested_prefixes() {
        let m = PrefixMatcher::new([repo_path("foo"), repo_path("foo/bar/baz")]);

        assert!(m.matches(path_matchee("foo")));
        assert!(!m.matches(path_matchee("bar")));
        assert!(m.matches(path_matchee("foo/bar")));
        // Matches because the "foo" pattern matches
        assert!(m.matches(path_matchee("foo/baz/foo")));

        assert_eq!(
            m.visit(RepoPath::root()),
            Visit::sets(
                hashset! {repo_path_component_buf("foo")},
                hashset! {repo_path_component_buf("foo")}
            )
        );
        // Inside a directory that matches the prefix, everything matches recursively
        assert_eq!(m.visit(repo_path("foo")), Visit::AllRecursively);
        // Same thing in subdirectories of the prefix
        assert_eq!(m.visit(repo_path("foo/bar/baz")), Visit::AllRecursively);
    }

    #[test]
    fn test_file_globs_matcher_rooted() {
        let m = new_file_globs_matcher(&[(RepoPath::root(), glob("*.rs"))]);
        assert!(!m.matches(path_matchee("foo")));
        assert!(m.matches(path_matchee("foo.rs")));
        assert!(m.matches(path_matchee("foo\n.rs"))); // "*" matches newline
        assert!(!m.matches(path_matchee("foo.rss")));
        assert!(!m.matches(path_matchee("foo.rs/bar.rs")));
        assert!(!m.matches(path_matchee("foo/bar.rs")));
        assert_eq!(m.visit(RepoPath::root()), Visit::SOME);

        // Multiple patterns at the same directory
        let m = new_file_globs_matcher(&[
            (RepoPath::root(), glob("foo?")),
            (repo_path("other"), glob("")),
            (RepoPath::root(), glob("**/*.rs")),
        ]);
        assert!(!m.matches(path_matchee("foo")));
        assert!(m.matches(path_matchee("foo1")));
        assert!(!m.matches(path_matchee("Foo1")));
        assert!(!m.matches(path_matchee("foo1/foo2")));
        assert!(m.matches(path_matchee("foo.rs")));
        assert!(m.matches(path_matchee("foo.rs/bar.rs")));
        assert!(m.matches(path_matchee("foo/bar.rs")));
        assert_eq!(m.visit(RepoPath::root()), Visit::SOME);
        assert_eq!(m.visit(repo_path("foo")), Visit::SOME);
        assert_eq!(m.visit(repo_path("bar/baz")), Visit::SOME);
    }

    #[test]
    fn test_file_globs_matcher_nested() {
        let m = new_file_globs_matcher(&[
            (repo_path("foo"), glob("**/*.a")),
            (repo_path("foo/bar"), glob("*.b")),
            (repo_path("baz"), glob("?*")),
        ]);
        assert!(!m.matches(path_matchee("foo")));
        assert!(m.matches(path_matchee("foo/x.a")));
        assert!(!m.matches(path_matchee("foo/x.b")));
        assert!(m.matches(path_matchee("foo/bar/x.a")));
        assert!(m.matches(path_matchee("foo/bar/x.b")));
        assert!(m.matches(path_matchee("foo/bar/baz/x.a")));
        assert!(!m.matches(path_matchee("foo/bar/baz/x.b")));
        assert!(!m.matches(path_matchee("baz")));
        assert!(m.matches(path_matchee("baz/x")));
        assert_eq!(
            m.visit(RepoPath::root()),
            Visit::Specific {
                dirs: VisitDirs::Set(hashset! {
                    repo_path_component_buf("foo"),
                    repo_path_component_buf("baz"),
                }),
                files: VisitFiles::Set(hashset! {}),
            }
        );
        assert_eq!(m.visit(repo_path("foo")), Visit::SOME);
        assert_eq!(m.visit(repo_path("foo/bar")), Visit::SOME);
        assert_eq!(m.visit(repo_path("foo/bar/baz")), Visit::SOME);
        assert_eq!(m.visit(repo_path("bar")), Visit::Nothing);
        assert_eq!(m.visit(repo_path("baz")), Visit::SOME);
    }

    #[test]
    fn test_file_globs_matcher_wildcard_any() {
        // It's not obvious whether "*" should match the root directory path.
        // Since "<dir>/*" shouldn't match "<dir>" itself, we can consider that
        // "*" has an implicit "<root>/" prefix, and therefore it makes sense
        // that "*" doesn't match the root. OTOH, if we compare paths as literal
        // strings, "*" matches "". The current implementation is the former.
        let m = new_file_globs_matcher(&[(RepoPath::root(), glob("*"))]);
        assert!(!m.matches(Matchee::root()));
        assert!(m.matches(path_matchee("x")));
        assert!(m.matches(path_matchee("x.rs")));
        assert!(!m.matches(path_matchee("foo/bar.rs")));
        assert_eq!(m.visit(RepoPath::root()), Visit::SOME);

        // "foo/*" shouldn't match "foo"
        let m = new_file_globs_matcher(&[(repo_path("foo"), glob("*"))]);
        assert!(!m.matches(Matchee::root()));
        assert!(!m.matches(path_matchee("foo")));
        assert!(m.matches(path_matchee("foo/x")));
        assert!(!m.matches(path_matchee("foo/bar/baz")));
        assert_eq!(
            m.visit(RepoPath::root()),
            Visit::Specific {
                dirs: VisitDirs::Set(hashset! {repo_path_component_buf("foo")}),
                files: VisitFiles::Set(hashset! {}),
            }
        );
        assert_eq!(m.visit(repo_path("foo")), Visit::SOME);
        assert_eq!(m.visit(repo_path("bar")), Visit::Nothing);
    }

    #[test]
    fn test_prefix_globs_matcher_rooted() {
        let m = new_prefix_globs_matcher(&[(RepoPath::root(), glob("*.rs"))]);
        assert!(!m.matches(path_matchee("foo")));
        assert!(m.matches(path_matchee("foo.rs")));
        assert!(m.matches(path_matchee("foo\n.rs"))); // "*" matches newline
        assert!(!m.matches(path_matchee("foo.rss")));
        assert!(m.matches(path_matchee("foo.rs/bar")));
        assert!(!m.matches(path_matchee("foo/bar.rs")));
        assert_eq!(m.visit(RepoPath::root()), Visit::SOME);
        assert_eq!(m.visit(repo_path("foo.rs")), Visit::AllRecursively);
        assert_eq!(m.visit(repo_path("foo.rs/bar")), Visit::AllRecursively);
        assert_eq!(m.visit(repo_path("foo.rss")), Visit::SOME);
        assert_eq!(m.visit(repo_path("foo.rss/bar")), Visit::SOME);

        // Multiple patterns at the same directory
        let m = new_prefix_globs_matcher(&[
            (RepoPath::root(), glob("foo?")),
            (repo_path("other"), glob("")),
            (RepoPath::root(), glob("**/*.rs")),
        ]);
        assert!(!m.matches(path_matchee("foo")));
        assert!(m.matches(path_matchee("foo1")));
        assert!(!m.matches(path_matchee("Foo1")));
        assert!(m.matches(path_matchee("foo1/foo2")));
        assert!(m.matches(path_matchee("foo.rs")));
        assert!(m.matches(path_matchee("foo.rs/bar.rs")));
        assert!(m.matches(path_matchee("foo/bar.rs")));
        assert_eq!(m.visit(RepoPath::root()), Visit::SOME);
        assert_eq!(m.visit(repo_path("foo")), Visit::SOME);
        assert_eq!(m.visit(repo_path("bar/baz")), Visit::SOME);
    }

    #[test]
    fn test_prefix_globs_matcher_nested() {
        let m = new_prefix_globs_matcher(&[
            (repo_path("foo"), glob("**/*.a")),
            (repo_path("foo/bar"), glob("*.b")),
            (repo_path("baz"), glob("?*")),
        ]);
        assert!(!m.matches(path_matchee("foo")));
        assert!(m.matches(path_matchee("foo/x.a")));
        assert!(!m.matches(path_matchee("foo/x.b")));
        assert!(m.matches(path_matchee("foo/bar/x.a")));
        assert!(m.matches(path_matchee("foo/bar/x.b")));
        assert!(m.matches(path_matchee("foo/bar/x.b/y")));
        assert!(m.matches(path_matchee("foo/bar/baz/x.a")));
        assert!(!m.matches(path_matchee("foo/bar/baz/x.b")));
        assert!(!m.matches(path_matchee("baz")));
        assert!(m.matches(path_matchee("baz/x")));
        assert!(m.matches(path_matchee("baz/x/y")));
        assert_eq!(
            m.visit(RepoPath::root()),
            Visit::Specific {
                dirs: VisitDirs::Set(hashset! {
                    repo_path_component_buf("foo"),
                    repo_path_component_buf("baz"),
                }),
                files: VisitFiles::Set(hashset! {}),
            }
        );
        assert_eq!(m.visit(repo_path("foo")), Visit::SOME);
        assert_eq!(m.visit(repo_path("foo/x.a")), Visit::AllRecursively);
        assert_eq!(m.visit(repo_path("foo/bar")), Visit::SOME);
        assert_eq!(m.visit(repo_path("foo/bar/x.a")), Visit::AllRecursively);
        assert_eq!(m.visit(repo_path("foo/bar/x.b")), Visit::AllRecursively);
        assert_eq!(m.visit(repo_path("foo/bar/baz")), Visit::SOME);
        assert_eq!(m.visit(repo_path("bar")), Visit::Nothing);
        assert_eq!(m.visit(repo_path("baz")), Visit::SOME);
        assert_eq!(m.visit(repo_path("baz/x")), Visit::AllRecursively);
        assert_eq!(m.visit(repo_path("baz/x/y")), Visit::AllRecursively);
    }

    #[test]
    fn test_prefix_globs_matcher_wildcard_any() {
        // It's not obvious whether "*" should match the root directory path.
        // Since "<dir>/*" shouldn't match "<dir>" itself, we can consider that
        // "*" has an implicit "<root>/" prefix, and therefore it makes sense
        // that "*" doesn't match the root. OTOH, if we compare paths as literal
        // strings, "*" matches "". The current implementation is the former.
        let m = new_prefix_globs_matcher(&[(RepoPath::root(), glob("*"))]);
        assert!(!m.matches(Matchee::root()));
        assert!(m.matches(path_matchee("x")));
        assert!(m.matches(path_matchee("x.rs")));
        assert!(m.matches(path_matchee("foo/bar.rs")));
        assert_eq!(m.visit(RepoPath::root()), Visit::AllRecursively);

        // "foo/*" shouldn't match "foo"
        let m = new_prefix_globs_matcher(&[(repo_path("foo"), glob("*"))]);
        assert!(!m.matches(Matchee::root()));
        assert!(!m.matches(path_matchee("foo")));
        assert!(m.matches(path_matchee("foo/x")));
        assert!(m.matches(path_matchee("foo/bar/baz")));
        assert_eq!(
            m.visit(RepoPath::root()),
            Visit::Specific {
                dirs: VisitDirs::Set(hashset! {repo_path_component_buf("foo")}),
                files: VisitFiles::Set(hashset! {}),
            }
        );
        assert_eq!(m.visit(repo_path("foo")), Visit::AllRecursively);
        assert_eq!(m.visit(repo_path("bar")), Visit::Nothing);
    }

    #[test]
    fn test_prefix_globs_matcher_wildcard_suffix() {
        // explicit "/**" in pattern
        let m = new_prefix_globs_matcher(&[(repo_path("foo"), glob("**"))]);
        assert!(!m.matches(path_matchee("foo")));
        assert!(m.matches(path_matchee("foo/bar")));
        assert!(m.matches(path_matchee("foo/bar/baz")));
        assert_eq!(m.visit(repo_path("foo")), Visit::AllRecursively);
        assert_eq!(m.visit(repo_path("foo/bar")), Visit::AllRecursively);
        assert_eq!(m.visit(repo_path("foo/bar/baz")), Visit::AllRecursively);
    }

    #[test]
    fn test_conflicted_matcher() {
        let m = ConflictedMatcher;
        let path = repo_path("dir/file");
        assert!(m.matches(Matchee::new_with_conflict(
            path,
            Some(ConflictStatus::Conflicted)
        )));
        assert!(!m.matches(Matchee::new_with_conflict(
            path,
            Some(ConflictStatus::Resolved)
        )));
        assert!(!m.matches(Matchee::new(path)));
        assert!(!m.matches(Matchee::root()));
        assert_eq!(m.visit(RepoPath::root()), Visit::SOME);
        assert_eq!(m.visit(repo_path("dir")), Visit::SOME);
    }

    #[test]
    fn test_resolved_matcher() {
        let m = ResolvedMatcher;
        let path = repo_path("dir/file");
        assert!(m.matches(Matchee::new_with_conflict(
            path,
            Some(ConflictStatus::Resolved)
        )));
        assert!(!m.matches(Matchee::new_with_conflict(
            path,
            Some(ConflictStatus::Conflicted)
        )));
        assert!(!m.matches(Matchee::new(path)));
        assert!(!m.matches(Matchee::root()));
        assert_eq!(m.visit(RepoPath::root()), Visit::SOME);
        assert_eq!(m.visit(repo_path("dir")), Visit::SOME);
    }

    #[test]
    fn test_conflict_matchers_combined_with_paths() {
        let conflicted =
            |path| Matchee::new_with_conflict(repo_path(path), Some(ConflictStatus::Conflicted));
        let resolved =
            |path| Matchee::new_with_conflict(repo_path(path), Some(ConflictStatus::Resolved));

        // `dir/ & conflicted()`: conflict state is passed through to both sides
        let m = IntersectionMatcher::new(PrefixMatcher::new([repo_path("dir")]), ConflictedMatcher);
        assert!(m.matches(conflicted("dir/file")));
        assert!(!m.matches(resolved("dir/file")));
        assert!(!m.matches(path_matchee("dir/file")));
        assert!(!m.matches(conflicted("other/file")));

        // `~conflicted()`: matches resolved paths and paths without conflict state
        let m = DifferenceMatcher::new(EverythingMatcher, ConflictedMatcher);
        assert!(!m.matches(conflicted("file")));
        assert!(m.matches(resolved("file")));
        assert!(m.matches(path_matchee("file")));

        // `conflicted() | resolved()`
        let m = UnionMatcher::new(ConflictedMatcher, ResolvedMatcher);
        assert!(m.matches(conflicted("file")));
        assert!(m.matches(resolved("file")));
        assert!(!m.matches(path_matchee("file")));
    }

    #[test]
    fn test_union_matcher_concatenate_roots() {
        let m1 = PrefixMatcher::new([repo_path("foo"), repo_path("bar")]);
        let m2 = PrefixMatcher::new([repo_path("bar"), repo_path("baz")]);
        let m = UnionMatcher::new(&m1, &m2);

        assert!(m.matches(path_matchee("foo")));
        assert!(m.matches(path_matchee("foo/bar")));
        assert!(m.matches(path_matchee("bar")));
        assert!(m.matches(path_matchee("bar/foo")));
        assert!(m.matches(path_matchee("baz")));
        assert!(m.matches(path_matchee("baz/foo")));
        assert!(!m.matches(path_matchee("qux")));
        assert!(!m.matches(path_matchee("qux/foo")));

        assert_eq!(
            m.visit(RepoPath::root()),
            Visit::sets(
                hashset! {
                    repo_path_component_buf("foo"),
                    repo_path_component_buf("bar"),
                    repo_path_component_buf("baz"),
                },
                hashset! {
                    repo_path_component_buf("foo"),
                    repo_path_component_buf("bar"),
                    repo_path_component_buf("baz"),
                },
            )
        );
        assert_eq!(m.visit(repo_path("foo")), Visit::AllRecursively);
        assert_eq!(m.visit(repo_path("foo/bar")), Visit::AllRecursively);
        assert_eq!(m.visit(repo_path("bar")), Visit::AllRecursively);
        assert_eq!(m.visit(repo_path("bar/foo")), Visit::AllRecursively);
        assert_eq!(m.visit(repo_path("baz")), Visit::AllRecursively);
        assert_eq!(m.visit(repo_path("baz/foo")), Visit::AllRecursively);
        assert_eq!(m.visit(repo_path("qux")), Visit::Nothing);
        assert_eq!(m.visit(repo_path("qux/foo")), Visit::Nothing);
    }

    #[test]
    fn test_union_matcher_concatenate_subdirs() {
        let m1 = PrefixMatcher::new([repo_path("common/bar"), repo_path("1/foo")]);
        let m2 = PrefixMatcher::new([repo_path("common/baz"), repo_path("2/qux")]);
        let m = UnionMatcher::new(&m1, &m2);

        assert!(!m.matches(path_matchee("common")));
        assert!(!m.matches(path_matchee("1")));
        assert!(!m.matches(path_matchee("2")));
        assert!(m.matches(path_matchee("common/bar")));
        assert!(m.matches(path_matchee("common/bar/baz")));
        assert!(m.matches(path_matchee("common/baz")));
        assert!(m.matches(path_matchee("1/foo")));
        assert!(m.matches(path_matchee("1/foo/qux")));
        assert!(m.matches(path_matchee("2/qux")));
        assert!(!m.matches(path_matchee("2/quux")));

        assert_eq!(
            m.visit(RepoPath::root()),
            Visit::sets(
                hashset! {
                    repo_path_component_buf("common"),
                    repo_path_component_buf("1"),
                    repo_path_component_buf("2"),
                },
                hashset! {},
            )
        );
        assert_eq!(
            m.visit(repo_path("common")),
            Visit::sets(
                hashset! {
                    repo_path_component_buf("bar"),
                    repo_path_component_buf("baz"),
                },
                hashset! {
                    repo_path_component_buf("bar"),
                    repo_path_component_buf("baz"),
                },
            )
        );
        assert_eq!(
            m.visit(repo_path("1")),
            Visit::sets(
                hashset! {repo_path_component_buf("foo")},
                hashset! {repo_path_component_buf("foo")},
            )
        );
        assert_eq!(
            m.visit(repo_path("2")),
            Visit::sets(
                hashset! {repo_path_component_buf("qux")},
                hashset! {repo_path_component_buf("qux")},
            )
        );
        assert_eq!(m.visit(repo_path("common/bar")), Visit::AllRecursively);
        assert_eq!(m.visit(repo_path("1/foo")), Visit::AllRecursively);
        assert_eq!(m.visit(repo_path("2/qux")), Visit::AllRecursively);
        assert_eq!(m.visit(repo_path("2/quux")), Visit::Nothing);
    }

    #[test]
    fn test_difference_matcher_remove_subdir() {
        let m1 = PrefixMatcher::new([repo_path("foo"), repo_path("bar")]);
        let m2 = PrefixMatcher::new([repo_path("foo/bar")]);
        let m = DifferenceMatcher::new(&m1, &m2);

        assert!(m.matches(path_matchee("foo")));
        assert!(!m.matches(path_matchee("foo/bar")));
        assert!(!m.matches(path_matchee("foo/bar/baz")));
        assert!(m.matches(path_matchee("foo/baz")));
        assert!(m.matches(path_matchee("bar")));

        assert_eq!(
            m.visit(RepoPath::root()),
            Visit::sets(
                hashset! {
                    repo_path_component_buf("foo"),
                    repo_path_component_buf("bar"),
                },
                hashset! {
                    repo_path_component_buf("foo"),
                    repo_path_component_buf("bar"),
                },
            )
        );
        assert_eq!(m.visit(repo_path("foo")), Visit::SOME);
        assert_eq!(m.visit(repo_path("foo/bar")), Visit::Nothing);
        assert_eq!(m.visit(repo_path("foo/baz")), Visit::AllRecursively);
        assert_eq!(m.visit(repo_path("bar")), Visit::AllRecursively);
    }

    #[test]
    fn test_difference_matcher_shared_patterns() {
        let m1 = PrefixMatcher::new([repo_path("foo"), repo_path("bar")]);
        let m2 = PrefixMatcher::new([repo_path("foo")]);
        let m = DifferenceMatcher::new(&m1, &m2);

        assert!(!m.matches(path_matchee("foo")));
        assert!(!m.matches(path_matchee("foo/bar")));
        assert!(m.matches(path_matchee("bar")));
        assert!(m.matches(path_matchee("bar/foo")));

        assert_eq!(
            m.visit(RepoPath::root()),
            Visit::sets(
                hashset! {
                    repo_path_component_buf("foo"),
                    repo_path_component_buf("bar"),
                },
                hashset! {
                    repo_path_component_buf("foo"),
                    repo_path_component_buf("bar"),
                },
            )
        );
        assert_eq!(m.visit(repo_path("foo")), Visit::Nothing);
        assert_eq!(m.visit(repo_path("foo/bar")), Visit::Nothing);
        assert_eq!(m.visit(repo_path("bar")), Visit::AllRecursively);
        assert_eq!(m.visit(repo_path("bar/foo")), Visit::AllRecursively);
    }

    #[test]
    fn test_intersection_matcher_intersecting_roots() {
        let m1 = PrefixMatcher::new([repo_path("foo"), repo_path("bar")]);
        let m2 = PrefixMatcher::new([repo_path("bar"), repo_path("baz")]);
        let m = IntersectionMatcher::new(&m1, &m2);

        assert!(!m.matches(path_matchee("foo")));
        assert!(!m.matches(path_matchee("foo/bar")));
        assert!(m.matches(path_matchee("bar")));
        assert!(m.matches(path_matchee("bar/foo")));
        assert!(!m.matches(path_matchee("baz")));
        assert!(!m.matches(path_matchee("baz/foo")));

        assert_eq!(
            m.visit(RepoPath::root()),
            Visit::sets(
                hashset! {repo_path_component_buf("bar")},
                hashset! {repo_path_component_buf("bar")}
            )
        );
        assert_eq!(m.visit(repo_path("foo")), Visit::Nothing);
        assert_eq!(m.visit(repo_path("foo/bar")), Visit::Nothing);
        assert_eq!(m.visit(repo_path("bar")), Visit::AllRecursively);
        assert_eq!(m.visit(repo_path("bar/foo")), Visit::AllRecursively);
        assert_eq!(m.visit(repo_path("baz")), Visit::Nothing);
        assert_eq!(m.visit(repo_path("baz/foo")), Visit::Nothing);
    }

    #[test]
    fn test_intersection_matcher_subdir() {
        let m1 = PrefixMatcher::new([repo_path("foo")]);
        let m2 = PrefixMatcher::new([repo_path("foo/bar")]);
        let m = IntersectionMatcher::new(&m1, &m2);

        assert!(!m.matches(path_matchee("foo")));
        assert!(!m.matches(path_matchee("bar")));
        assert!(m.matches(path_matchee("foo/bar")));
        assert!(m.matches(path_matchee("foo/bar/baz")));
        assert!(!m.matches(path_matchee("foo/baz")));

        assert_eq!(
            m.visit(RepoPath::root()),
            Visit::sets(hashset! {repo_path_component_buf("foo")}, hashset! {})
        );
        assert_eq!(m.visit(repo_path("bar")), Visit::Nothing);
        assert_eq!(
            m.visit(repo_path("foo")),
            Visit::sets(
                hashset! {repo_path_component_buf("bar")},
                hashset! {repo_path_component_buf("bar")}
            )
        );
        assert_eq!(m.visit(repo_path("foo/bar")), Visit::AllRecursively);
    }
}
