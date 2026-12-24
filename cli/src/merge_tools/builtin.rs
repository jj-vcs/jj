use std::borrow::Cow;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use bstr::BString;
use futures::StreamExt as _;
use futures::stream::BoxStream;
use itertools::Itertools as _;
use jj_lib::backend::BackendResult;
use jj_lib::backend::CopyId;
use jj_lib::backend::MergedTreeValue;
use jj_lib::backend::MergedTreeValueExt as _;
use jj_lib::backend::TreeValue;
use jj_lib::conflicts;
use jj_lib::conflicts::ConflictMarkerStyle;
use jj_lib::conflicts::ConflictMaterializeOptions;
use jj_lib::conflicts::MIN_CONFLICT_MARKER_LEN;
use jj_lib::conflicts::MaterializedTreeValue;
use jj_lib::conflicts::materialized_diff_stream;
use jj_lib::copies::CopiesTreeDiffEntry;
use jj_lib::copies::CopyRecords;
use jj_lib::diff::ContentDiff;
use jj_lib::diff::DiffHunkKind;
use jj_lib::files::MergeResult;
use jj_lib::matchers::FilesMatcher;
use jj_lib::matchers::Matcher;
use jj_lib::merge::Diff;
use jj_lib::merge::Merge;
use jj_lib::merge::SameChange;
use jj_lib::merged_tree::MergedTree;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPath;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::store::Store;
use thiserror::Error;

use super::MergeToolFile;

#[derive(Debug, Error)]
pub enum BuiltinToolError {
    #[error("Failed to record changes")]
    Record(#[from] scm_record::RecordError),
    #[error("Failed to decode UTF-8 text for item {item} (this should not happen)")]
    DecodeUtf8 {
        source: std::str::Utf8Error,
        item: &'static str,
    },
    #[error("Rendering {item} {id} is unimplemented for the builtin difftool/mergetool")]
    Unimplemented { item: &'static str, id: String },
    #[error("Backend error")]
    BackendError(#[from] jj_lib::backend::BackendError),
}

#[derive(Clone, Debug)]
enum FileContents {
    Absent,
    Text {
        contents: String,
        hash: Option<String>,
        num_bytes: u64,
    },
    Binary {
        hash: Option<String>,
        num_bytes: u64,
    },
}

impl FileContents {
    fn describe(&self) -> Option<String> {
        match self {
            Self::Absent => None,
            Self::Text {
                contents: _,
                hash,
                num_bytes,
            }
            | Self::Binary { hash, num_bytes } => match hash {
                Some(hash) => Some(format!("{hash} ({num_bytes} bytes)")),
                None => Some(format!("({num_bytes} bytes)")),
            },
        }
    }
}

/// Information about a file that was read from disk. Note that the file may not
/// have existed, in which case its contents will be marked as absent.
#[derive(Clone, Debug)]
pub struct FileInfo {
    file_mode: scm_record::FileMode,
    contents: FileContents,
}

/// File modes according to the Git file mode conventions. used for display
/// purposes and equality comparison.
///
/// TODO: let `scm-record` accept strings instead of numbers for file modes? Or
/// figure out some other way to represent file mode changes in a jj-compatible
/// manner?
mod mode {
    pub const ABSENT: scm_record::FileMode = scm_record::FileMode::Absent;
    pub const NORMAL: scm_record::FileMode = scm_record::FileMode::Unix(0o100644);
    pub const EXECUTABLE: scm_record::FileMode = scm_record::FileMode::Unix(0o100755);
    pub const SYMLINK: scm_record::FileMode = scm_record::FileMode::Unix(0o120000);
}

fn buf_to_file_contents(hash: Option<String>, buf: Vec<u8>) -> FileContents {
    let num_bytes: u64 = buf.len().try_into().unwrap();
    let text = if buf.contains(&0) {
        None
    } else {
        String::from_utf8(buf).ok()
    };
    match text {
        Some(text) => FileContents::Text {
            contents: text,
            hash,
            num_bytes,
        },
        None => FileContents::Binary { hash, num_bytes },
    }
}

async fn read_file_contents(
    materialized_value: MaterializedTreeValue,
    path: &RepoPath,
    materialize_options: &ConflictMaterializeOptions,
) -> Result<FileInfo, BuiltinToolError> {
    match materialized_value {
        MaterializedTreeValue::Absent => Ok(FileInfo {
            file_mode: mode::ABSENT,
            contents: FileContents::Absent,
        }),
        MaterializedTreeValue::AccessDenied(err) => Ok(FileInfo {
            file_mode: mode::NORMAL,
            contents: FileContents::Text {
                contents: format!("Access denied: {err}"),
                hash: None,
                num_bytes: 0,
            },
        }),

        MaterializedTreeValue::File(mut file) => {
            let buf = file.read_all(path).await?;
            let file_mode = if file.executable {
                mode::EXECUTABLE
            } else {
                mode::NORMAL
            };
            let contents = buf_to_file_contents(Some(file.id.hex()), buf);
            Ok(FileInfo {
                file_mode,
                contents,
            })
        }

        MaterializedTreeValue::Symlink { id, target } => {
            let file_mode = mode::SYMLINK;
            let num_bytes = target.len().try_into().unwrap();
            Ok(FileInfo {
                file_mode,
                contents: FileContents::Text {
                    contents: target,
                    hash: Some(id.hex()),
                    num_bytes,
                },
            })
        }

        MaterializedTreeValue::Tree(tree_id) => {
            unreachable!("list of changed files included a tree: {tree_id:?}");
        }
        MaterializedTreeValue::GitSubmodule(id) => Err(BuiltinToolError::Unimplemented {
            item: "git submodule",
            id: id.hex(),
        }),
        MaterializedTreeValue::FileConflict(file) => {
            // Since scm_record doesn't support diffs of conflicts, file
            // conflicts are compared in materialized form. The UI would look
            // scary, but it can at least allow squashing resolved hunks.
            let buf = file
                .merge_contents(&materialize_options.merge)
                .materialize_to_bytes(materialize_options.marker_style)
                .into();
            // TODO: Render the ID somehow?
            let contents = buf_to_file_contents(None, buf);
            Ok(FileInfo {
                file_mode: if file.executable == Some(true) {
                    mode::EXECUTABLE
                } else {
                    mode::NORMAL
                },
                contents,
            })
        }
        MaterializedTreeValue::OtherConflict { id, labels } => {
            // TODO: Non-file conflict shouldn't be rendered as a normal file
            // TODO: Render the ID somehow?
            let contents = buf_to_file_contents(None, id.describe(&labels).into_bytes());
            Ok(FileInfo {
                file_mode: mode::NORMAL,
                contents,
            })
        }
    }
}

fn make_section_changed_lines(
    contents: &str,
    change_type: scm_record::ChangeType,
) -> Vec<scm_record::SectionChangedLine<'static>> {
    contents
        .split_inclusive('\n')
        .map(|line| scm_record::SectionChangedLine {
            is_checked: false,
            change_type,
            line: Cow::Owned(line.to_owned()),
        })
        .collect()
}

fn make_diff_sections(
    left_contents: &str,
    right_contents: &str,
) -> Result<Vec<scm_record::Section<'static>>, BuiltinToolError> {
    let diff = ContentDiff::by_line([left_contents.as_bytes(), right_contents.as_bytes()]);
    let mut sections = Vec::new();
    for hunk in diff.hunks() {
        match hunk.kind {
            DiffHunkKind::Matching => {
                debug_assert!(hunk.contents.iter().all_equal());
                let text = hunk.contents[0];
                let text = str::from_utf8(text).map_err(|err| BuiltinToolError::DecodeUtf8 {
                    source: err,
                    item: "matching text in diff hunk",
                })?;
                sections.push(scm_record::Section::Unchanged {
                    lines: text
                        .split_inclusive('\n')
                        .map(|line| Cow::Owned(line.to_owned()))
                        .collect(),
                });
            }
            DiffHunkKind::Different => {
                let sides = &hunk.contents;
                assert_eq!(sides.len(), 2, "only two inputs were provided to the diff");
                let left_side =
                    str::from_utf8(sides[0]).map_err(|err| BuiltinToolError::DecodeUtf8 {
                        source: err,
                        item: "left side of diff hunk",
                    })?;
                let right_side =
                    str::from_utf8(sides[1]).map_err(|err| BuiltinToolError::DecodeUtf8 {
                        source: err,
                        item: "right side of diff hunk",
                    })?;
                sections.push(scm_record::Section::Changed {
                    lines: [
                        make_section_changed_lines(left_side, scm_record::ChangeType::Removed),
                        make_section_changed_lines(right_side, scm_record::ChangeType::Added),
                    ]
                    .concat(),
                });
            }
        }
    }
    Ok(sections)
}

async fn make_diff_files(
    store: &Arc<Store>,
    trees: Diff<&MergedTree>,
    tree_diff: BoxStream<'_, CopiesTreeDiffEntry>,
    marker_style: ConflictMarkerStyle,
) -> Result<(Vec<RepoPathBuf>, Vec<scm_record::File<'static>>), BuiltinToolError> {
    let materialize_options = ConflictMaterializeOptions {
        marker_style,
        merge: store.merge_options().clone(),
    };
    let conflict_labels = trees.map(MergedTree::labels);
    let mut diff_stream = materialized_diff_stream(store, tree_diff, conflict_labels);
    let mut changed_files = Vec::new();
    let mut files = Vec::new();
    while let Some(entry) = diff_stream.next().await {
        let left_path = entry.path.source();
        let right_path = entry.path.target();
        let values = entry.values?;
        let left_info = read_file_contents(values.before, left_path, &materialize_options).await?;
        let right_info = read_file_contents(values.after, right_path, &materialize_options).await?;
        let mut sections = Vec::new();

        if left_info.file_mode != right_info.file_mode {
            sections.push(scm_record::Section::FileMode {
                is_checked: false,
                mode: right_info.file_mode,
            });
        }

        match (left_info.contents, right_info.contents) {
            (FileContents::Absent, FileContents::Absent) => {}
            // In this context, `Absent` means the file doesn't exist. If it only
            // exists on one side, we will render a mode change section above.
            // The next two patterns are to avoid also rendering an empty
            // changed lines section that clutters the UI.
            (
                FileContents::Absent,
                FileContents::Text {
                    contents: _,
                    hash: _,
                    num_bytes: 0,
                },
            ) => {}
            (
                FileContents::Text {
                    contents: _,
                    hash: _,
                    num_bytes: 0,
                },
                FileContents::Absent,
            ) => {}
            (
                FileContents::Absent,
                FileContents::Text {
                    contents,
                    hash: _,
                    num_bytes: _,
                },
            ) => sections.push(scm_record::Section::Changed {
                lines: make_section_changed_lines(&contents, scm_record::ChangeType::Added),
            }),

            (
                FileContents::Text {
                    contents,
                    hash: _,
                    num_bytes: _,
                },
                FileContents::Absent,
            ) => sections.push(scm_record::Section::Changed {
                lines: make_section_changed_lines(&contents, scm_record::ChangeType::Removed),
            }),

            (
                FileContents::Text {
                    contents: old_contents,
                    hash: _,
                    num_bytes: _,
                },
                FileContents::Text {
                    contents: new_contents,
                    hash: _,
                    num_bytes: _,
                },
            ) => {
                sections.extend(make_diff_sections(&old_contents, &new_contents)?);
            }

            (
                FileContents::Binary {
                    hash: Some(left_hash),
                    ..
                },
                FileContents::Binary {
                    hash: Some(right_hash),
                    ..
                },
            ) if left_hash == right_hash => {
                // Binary file contents have not changed.
            }
            (left, right @ FileContents::Binary { .. })
            | (left @ FileContents::Binary { .. }, right) => {
                sections.push(scm_record::Section::Binary {
                    is_checked: false,
                    old_description: left.describe().map(Cow::Owned),
                    new_description: right.describe().map(Cow::Owned),
                });
            }
        }

        files.push(scm_record::File {
            old_path: None,
            // Path for displaying purposes, not for file access.
            path: Cow::Owned(right_path.to_fs_path_unchecked(Path::new(""))),
            file_mode: left_info.file_mode,
            sections,
        });
        changed_files.push(entry.path.target);
    }
    Ok((changed_files, files))
}

fn resolve_file_copy_id(tree_value: &MergedTreeValue) -> Option<CopyId> {
    tree_value.to_copy_id_merge().and_then(|copy_id| {
        copy_id
            .resolve_trivial(SameChange::Accept)
            .cloned()
            .flatten()
    })
}

async fn apply_diff_builtin(
    store: &Arc<Store>,
    left_tree: &MergedTree,
    right_tree: &MergedTree,
    changed_files: Vec<RepoPathBuf>,
    files: &[scm_record::File<'_>],
) -> BackendResult<MergedTree> {
    let selected_values = select_changes(
        changed_files.clone(),
        files,
        async |path| left_tree.path_value(path).await,
        async |path| right_tree.path_value(path).await,
        async |path, contents, executable| {
            let old_value = left_tree.path_value(path).await?;
            let copy_id = resolve_file_copy_id(&old_value).unwrap_or_else(CopyId::placeholder);
            let new_value = if old_value.is_resolved() {
                let id = store.write_file(path, &mut &contents[..]).await?;
                Merge::normal(TreeValue::File {
                    id,
                    executable,
                    copy_id,
                })
            } else if let Some(old_file_ids) = old_value.to_file_id_merge() {
                // TODO: should error out if conflicts couldn't be parsed?
                let new_file_ids = conflicts::update_from_content(
                    &old_file_ids,
                    store,
                    path,
                    contents,
                    MIN_CONFLICT_MARKER_LEN, // TODO: use the materialization parameter
                )
                .await?;
                match new_file_ids.into_resolved() {
                    Ok(id) => Merge::resolved(id.map(|id| TreeValue::File {
                        id,
                        executable,
                        copy_id,
                    })),
                    Err(file_ids) => old_value.with_new_file_ids(&file_ids),
                }
            } else {
                panic!("unexpected content change at {path:?}: {old_value:?}");
            };
            Ok(new_value)
        },
    )
    .await?;

    // The selected values may be conflicts derived from either the left or the
    // right tree, so we apply each of them on top of the tree it was derived
    // from. Changed paths that didn't get a value derived from the right tree
    // are then taken from the left tree by merging in the diff between the
    // right and left trees at those paths. Unmatched paths keep their values
    // from the right tree to match external tool behavior.
    let mut left_tree_builder = MergedTreeBuilder::new(left_tree.clone());
    let mut right_tree_builder = MergedTreeBuilder::new(right_tree.clone());
    let mut right_paths = HashSet::new();
    for (path, selected_value) in selected_values {
        match selected_value {
            SelectedValue::Left(value) => {
                left_tree_builder.set_or_remove_merge(path, value).unwrap();
            }
            SelectedValue::Right(value) => {
                right_paths.insert(path.clone());
                right_tree_builder.set_or_remove_merge(path, value).unwrap();
            }
        }
    }
    let left_paths_matcher = FilesMatcher::new(
        changed_files
            .iter()
            .filter(|path| !right_paths.contains(*path)),
    );
    let new_left_tree = left_tree_builder.write_tree().await?;
    let new_right_tree = right_tree_builder.write_tree().await?;
    MergedTree::merge(Merge::from_vec(vec![
        (new_right_tree, "right side of diff".to_owned()),
        (
            right_tree.filtered(&left_paths_matcher).await?,
            "right side of diff".to_owned(),
        ),
        (
            new_left_tree.filtered(&left_paths_matcher).await?,
            "changes selected from left side of diff".to_owned(),
        ),
    ]))
    .await
}

/// A value selected in the builtin tool, together with which tree it was
/// derived from. Resolved values can be applied to either tree.
enum SelectedValue {
    Left(MergedTreeValue),
    Right(MergedTreeValue),
}

/// Returns the values selected for the `changed_files`. Paths for which the
/// left value was selected without changes are omitted.
async fn select_changes(
    changed_files: Vec<RepoPathBuf>,
    files: &[scm_record::File<'_>],
    select_left: impl AsyncFn(&RepoPath) -> BackendResult<MergedTreeValue>,
    select_right: impl AsyncFn(&RepoPath) -> BackendResult<MergedTreeValue>,
    write_file: impl AsyncFn(&RepoPath, &[u8], bool) -> BackendResult<MergedTreeValue>,
) -> BackendResult<Vec<(RepoPathBuf, SelectedValue)>> {
    assert_eq!(
        changed_files.len(),
        files.len(),
        "result had a different number of files"
    );
    let mut selected_values = vec![];
    // TODO: Write files concurrently
    for (path, file) in changed_files.into_iter().zip(files) {
        let file_mode_change_selected = file
            .sections
            .iter()
            .find_map(|sec| match sec {
                scm_record::Section::FileMode { is_checked, .. } => Some(*is_checked),
                _ => None,
            })
            .unwrap_or(false);

        let (
            scm_record::SelectedChanges {
                contents,
                file_mode,
            },
            _unselected,
        ) = file.get_selected_contents();

        if file_mode == mode::ABSENT {
            // The file is not present in the selected changes.
            // Either a file mode change was selected to delete an existing file, so we
            // should remove it from the tree,
            if file_mode_change_selected {
                selected_values.push((path, SelectedValue::Left(Merge::absent())));
            }
            // or the file's creation has been split out of the change, in which case we
            // don't need to change the tree.
            // In either case, we're done with this file afterwards.
            continue;
        }

        let executable = file_mode == mode::EXECUTABLE;
        match contents {
            scm_record::SelectedContents::Unchanged => {
                if file_mode_change_selected {
                    // File contents haven't changed, but file mode needs to be updated on the tree.
                    let value = override_file_executable_bit(select_left(&path).await?, executable);
                    selected_values.push((path, SelectedValue::Left(value)));
                } else {
                    // Neither file mode, nor contents changed => Do nothing.
                }
            }
            scm_record::SelectedContents::Binary {
                old_description: _,
                new_description: Some(_),
            } => {
                let value = override_file_executable_bit(select_right(&path).await?, executable);
                selected_values.push((path, SelectedValue::Right(value)));
            }
            scm_record::SelectedContents::Binary {
                old_description: _,
                new_description: None,
            } => {
                // File contents emptied out, but file mode is not absent => write empty file.
                let value = write_file(&path, &[], executable).await?;
                selected_values.push((path, SelectedValue::Left(value)));
            }
            scm_record::SelectedContents::Text { contents } => {
                let value = write_file(&path, contents.as_bytes(), executable).await?;
                // `write_file` parses the contents as an update of the left value, so any
                // resulting conflict has the shape of the left value.
                selected_values.push((path, SelectedValue::Left(value)));
            }
        }
    }
    Ok(selected_values)
}

fn override_file_executable_bit(
    mut merged_tree_value: MergedTreeValue,
    new_executable_bit: bool,
) -> MergedTreeValue {
    for tree_value in merged_tree_value.iter_mut().flatten() {
        let TreeValue::File { executable, .. } = tree_value else {
            panic!("incompatible update: expected a TreeValue::File, got {tree_value:?}");
        };
        *executable = new_executable_bit;
    }
    merged_tree_value
}

pub async fn edit_diff_builtin(
    trees: Diff<&MergedTree>,
    matcher: &dyn Matcher,
    conflict_marker_style: ConflictMarkerStyle,
) -> Result<MergedTree, BuiltinToolError> {
    let store = trees.before.store().clone();
    // TODO: handle copy tracking
    let copy_records = CopyRecords::default();
    let tree_diff = trees
        .before
        .diff_with_copies(trees.after, matcher, &copy_records);
    let (changed_files, files) =
        make_diff_files(&store, trees, tree_diff, conflict_marker_style).await?;
    let mut input = scm_record::helpers::CrosstermInput;
    let recorder = scm_record::Recorder::new(
        scm_record::RecordState {
            is_read_only: false,
            files,
            commits: Default::default(),
        },
        &mut input,
    );
    let result = recorder.run().map_err(BuiltinToolError::Record)?;
    apply_diff_builtin(
        &store,
        trees.before,
        trees.after,
        changed_files,
        &result.files,
    )
    .await
    .map_err(BuiltinToolError::BackendError)
}

fn make_merge_sections(
    merge_result: MergeResult,
) -> Result<Vec<scm_record::Section<'static>>, BuiltinToolError> {
    let mut sections = Vec::new();
    match merge_result {
        MergeResult::Resolved(buf) => {
            let contents = buf_to_file_contents(None, buf.into());
            let section = match contents {
                FileContents::Absent => None,
                FileContents::Text {
                    contents,
                    hash: _,
                    num_bytes: _,
                } => Some(scm_record::Section::Unchanged {
                    lines: contents
                        .split_inclusive('\n')
                        .map(|line| Cow::Owned(line.to_owned()))
                        .collect(),
                }),
                FileContents::Binary { .. } => Some(scm_record::Section::Binary {
                    // TODO: Perhaps, this should be an "unchanged" section?
                    is_checked: false,
                    old_description: None,
                    new_description: contents.describe().map(Cow::Owned),
                }),
            };
            if let Some(section) = section {
                sections.push(section);
            }
        }
        MergeResult::Conflict(hunks) => {
            for hunk in hunks {
                let section = match hunk.into_resolved() {
                    Ok(contents) => {
                        let contents = str::from_utf8(&contents).map_err(|err| {
                            BuiltinToolError::DecodeUtf8 {
                                source: err,
                                item: "unchanged hunk",
                            }
                        })?;
                        scm_record::Section::Unchanged {
                            lines: contents
                                .split_inclusive('\n')
                                .map(|line| Cow::Owned(line.to_owned()))
                                .collect(),
                        }
                    }
                    Err(merge) => {
                        let lines: Vec<scm_record::SectionChangedLine> = merge
                            .iter()
                            .zip(
                                [
                                    scm_record::ChangeType::Added,
                                    scm_record::ChangeType::Removed,
                                ]
                                .into_iter()
                                .cycle(),
                            )
                            .map(|(contents, change_type)| -> Result<_, BuiltinToolError> {
                                let contents = str::from_utf8(contents).map_err(|err| {
                                    BuiltinToolError::DecodeUtf8 {
                                        source: err,
                                        item: "conflicting hunk",
                                    }
                                })?;
                                let changed_lines =
                                    make_section_changed_lines(contents, change_type);
                                Ok(changed_lines)
                            })
                            .flatten_ok()
                            .try_collect()?;
                        scm_record::Section::Changed { lines }
                    }
                };
                sections.push(section);
            }
        }
    }
    Ok(sections)
}

fn make_merge_file(
    merge_tool_file: MergeToolFile,
) -> Result<scm_record::File<'static>, BuiltinToolError> {
    let file = &merge_tool_file.file;
    let file_mode = if file.executable.expect("should have been resolved") {
        mode::EXECUTABLE
    } else {
        mode::NORMAL
    };
    let sections = if is_binary_conflict(&file.contents) {
        // Binary contents can't be split into line-based hunks. Show a single
        // binary section describing the side, base, and side instead. Selecting
        // the section keeps the conflict unchanged; use another merge tool or
        // edit the file manually to resolve a binary conflict.
        vec![scm_record::Section::Binary {
            is_checked: false,
            old_description: Some(Cow::Owned(describe_conflict_side(
                file.ids.first().as_ref(),
                file.contents
                    .first()
                    .as_ref()
                    .map_or(0, |content| content.len()),
            ))),
            new_description: Some(describe_binary_conflict(&file.contents, &file.ids)),
        }]
    } else {
        make_merge_sections(MergeResult::Conflict(merge_tool_file.merge_result.hunks))?
    };
    Ok(scm_record::File {
        old_path: None,
        // Path for displaying purposes, not for file access.
        path: Cow::Owned(
            merge_tool_file
                .repo_path
                .to_fs_path_unchecked(Path::new("")),
        ),
        file_mode,
        sections,
    })
}

/// Detects whether the conflict contains binary contents, in the same way as
/// `buf_to_file_contents()` does for a single file: a NUL byte or invalid
/// UTF-8 on any side.
fn is_binary_conflict(contents: &Merge<Option<BString>>) -> bool {
    contents
        .iter()
        .flatten()
        .any(|contents| contents.contains(&0) || str::from_utf8(contents).is_err())
}

/// Formats a description of a conflict side: file id hash and byte length.
fn describe_conflict_side(id: Option<&jj_lib::backend::FileId>, size: usize) -> String {
    match id {
        Some(id) => format!("{id} ({size} bytes)"),
        None => "absent".to_owned(),
    }
}

/// Describes a binary conflict for the UI, e.g.
/// "side 7a1b.. (4 bytes), base 3c9d.. (4 bytes), side 8f0e.. (4 bytes)".
fn describe_binary_conflict(
    contents: &Merge<Option<BString>>,
    ids: &Merge<Option<jj_lib::backend::FileId>>,
) -> Cow<'static, str> {
    let describe =
        |(index, (contents, id)): (usize, (&Option<BString>, &Option<jj_lib::backend::FileId>))| {
            let term = if index % 2 == 0 { "side" } else { "base" };
            let size = contents.as_ref().map_or(0, |contents| contents.len());
            format!("{term} {}", describe_conflict_side(id.as_ref(), size))
        };
    Cow::Owned(
        contents
            .as_slice()
            .iter()
            .zip(ids.as_slice())
            .enumerate()
            .map(describe)
            .join(", "),
    )
}

pub async fn edit_merge_builtin(
    tree_builder: &mut MergedTreeBuilder,
    merge_tool_files: Vec<MergeToolFile>,
) -> Result<(), BuiltinToolError> {
    let mut input = scm_record::helpers::CrosstermInput;
    let paths = merge_tool_files
        .iter()
        .map(|file| file.repo_path.clone())
        .collect_vec();
    let files = merge_tool_files
        .into_iter()
        .map(make_merge_file)
        .try_collect()?;
    let recorder = scm_record::Recorder::new(
        scm_record::RecordState {
            is_read_only: false,
            files,
            commits: Default::default(),
        },
        &mut input,
    );
    let state = recorder.run()?;
    apply_merge_builtin(tree_builder, paths, state.files)
        .await
        .map_err(BuiltinToolError::BackendError)
}

async fn apply_merge_builtin(
    tree_builder: &mut MergedTreeBuilder,
    changed_files: Vec<RepoPathBuf>,
    files: Vec<scm_record::File<'_>>,
) -> BackendResult<()> {
    // FIXME: Let the user choose a side of a binary conflict. The diff tool's
    // left and right trees both refer to the same conflict here, so skip
    // binary files until we can select the actual sides.
    let (changed_files, files): (Vec<_>, Vec<_>) = itertools::zip_eq(changed_files, files)
        .filter(|(_, file)| {
            !file
                .sections
                .iter()
                .any(|section| matches!(section, scm_record::Section::Binary { .. }))
        })
        .unzip();
    let tree = tree_builder.base_tree();
    let selected_values = select_changes(
        changed_files,
        &files,
        async |path| tree.path_value(path).await,
        async |path| tree.path_value(path).await,
        async |path, contents, executable| {
            let id = tree.store().write_file(path, &mut &contents[..]).await?;
            let tree_value = tree.path_value(path).await?;
            let copy_id = resolve_file_copy_id(&tree_value).unwrap_or_else(CopyId::placeholder);
            Ok(Merge::normal(TreeValue::File {
                id,
                executable,
                copy_id,
            }))
        },
    )
    .await?;
    for (path, SelectedValue::Left(value) | SelectedValue::Right(value)) in selected_values {
        tree_builder.set_or_remove_merge(path, value).unwrap();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use hegel::generators;
    use jj_lib::backend::FileId;
    use jj_lib::conflict_labels::ConflictLabels;
    use jj_lib::conflicts::extract_as_single_hunk;
    use jj_lib::matchers::EverythingMatcher;
    use jj_lib::repo::Repo as _;
    use pollster::FutureExt as _;
    use test_case::test_matrix;
    use testutils::TestRepo;
    use testutils::TestResult;
    use testutils::assert_tree_eq;
    use testutils::repo_path;
    use testutils::repo_path_component;
    use testutils::working_copy::WorkingCopyModel;

    use super::*;
    use crate::merge_tools::ConflictResolveError;
    use crate::merge_tools::MergeToolInput;

    fn merge_tool_file_from_tree_and_path(
        tree: &MergedTree,
        repo_path: &RepoPath,
    ) -> Result<MergeToolFile, ConflictResolveError> {
        match MergeToolInput::from_tree_and_path(tree, repo_path).block_on()? {
            MergeToolInput::NeedsTool(merge_tool_file) => Ok(*merge_tool_file),
            MergeToolInput::AlreadyResolved { .. } => {
                panic!("expected {repo_path:?} to need a merge tool")
            }
        }
    }

    fn make_diff(
        store: &Arc<Store>,
        left_tree: &MergedTree,
        right_tree: &MergedTree,
    ) -> (Vec<RepoPathBuf>, Vec<scm_record::File<'static>>) {
        make_diff_with_matcher(store, left_tree, right_tree, &EverythingMatcher)
    }

    fn make_diff_with_matcher(
        store: &Arc<Store>,
        left_tree: &MergedTree,
        right_tree: &MergedTree,
        matcher: &dyn Matcher,
    ) -> (Vec<RepoPathBuf>, Vec<scm_record::File<'static>>) {
        let copy_records = CopyRecords::default();
        let tree_diff = left_tree.diff_with_copies(right_tree, matcher, &copy_records);
        make_diff_files(
            store,
            Diff::new(left_tree, right_tree),
            tree_diff,
            ConflictMarkerStyle::Diff,
        )
        .block_on()
        .unwrap()
    }

    fn apply_diff(
        store: &Arc<Store>,
        left_tree: &MergedTree,
        right_tree: &MergedTree,
        changed_files: &[RepoPathBuf],
        files: &[scm_record::File],
    ) -> MergedTree {
        apply_diff_builtin(store, left_tree, right_tree, changed_files.to_vec(), files)
            .block_on()
            .unwrap()
    }

    #[test]
    fn test_edit_diff_builtin() {
        let test_repo = TestRepo::init();
        let store = test_repo.repo.store();

        let unchanged = repo_path("unchanged");
        let changed_path = repo_path("changed");
        let added_path = repo_path("added");
        let left_tree = testutils::create_tree_with_placeholder_copy_ids(
            &test_repo.repo,
            &[
                (unchanged, "unchanged\n"),
                (changed_path, "line1\nline2\nline3\n"),
            ],
        );
        let right_tree = testutils::create_tree_with_placeholder_copy_ids(
            &test_repo.repo,
            &[
                (unchanged, "unchanged\n"),
                (changed_path, "line1\nchanged1\nchanged2\nline3\nadded1\n"),
                (added_path, "added\n"),
            ],
        );

        let (changed_files, files) = make_diff(store, &left_tree, &right_tree);
        insta::assert_debug_snapshot!(changed_files, @r#"
        [
            "added",
            "changed",
        ]
        "#);
        insta::assert_debug_snapshot!(files, @r#"
        [
            File {
                old_path: None,
                path: "added",
                file_mode: Absent,
                sections: [
                    FileMode {
                        is_checked: false,
                        mode: Unix(
                            33188,
                        ),
                    },
                    Changed {
                        lines: [
                            SectionChangedLine {
                                is_checked: false,
                                change_type: Added,
                                line: "added\n",
                            },
                        ],
                    },
                ],
            },
            File {
                old_path: None,
                path: "changed",
                file_mode: Unix(
                    33188,
                ),
                sections: [
                    Unchanged {
                        lines: [
                            "line1\n",
                        ],
                    },
                    Changed {
                        lines: [
                            SectionChangedLine {
                                is_checked: false,
                                change_type: Removed,
                                line: "line2\n",
                            },
                            SectionChangedLine {
                                is_checked: false,
                                change_type: Added,
                                line: "changed1\n",
                            },
                            SectionChangedLine {
                                is_checked: false,
                                change_type: Added,
                                line: "changed2\n",
                            },
                        ],
                    },
                    Unchanged {
                        lines: [
                            "line3\n",
                        ],
                    },
                    Changed {
                        lines: [
                            SectionChangedLine {
                                is_checked: false,
                                change_type: Added,
                                line: "added1\n",
                            },
                        ],
                    },
                ],
            },
        ]
        "#);

        let no_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(left_tree, no_changes_tree, "no-changes tree was different");

        let mut files = files;
        for file in &mut files {
            file.toggle_all();
        }
        let all_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(
            right_tree,
            all_changes_tree,
            "all-changes tree was different",
        );
    }

    fn create_tree_with_executable(
        store: &Arc<Store>,
        file_path: &RepoPath,
        contents: &[&str],
        executable: bool,
    ) -> MergedTree {
        let tree_ids = contents
            .iter()
            .map(|contents| {
                let mut tree_builder = testutils::TestTreeBuilder::new(store.clone());
                tree_builder
                    .file(file_path, *contents)
                    .executable(executable);
                tree_builder.write_single_tree().id().clone()
            })
            .collect_vec();
        MergedTree::new(
            store.clone(),
            Merge::from_vec(tree_ids),
            ConflictLabels::unlabeled(),
        )
    }

    fn create_resolved_left_tree_with_executable(
        store: &Arc<Store>,
        file_path: &RepoPath,
        executable: bool,
    ) -> MergedTree {
        let contents = ["left\n"];
        create_tree_with_executable(store, file_path, &contents, executable)
    }

    fn create_conflict_left_tree_with_executable(
        store: &Arc<Store>,
        file_path: &RepoPath,
        executable: bool,
    ) -> MergedTree {
        let contents = ["left parent1\n", "", "left parent2\n"];
        create_tree_with_executable(store, file_path, &contents, executable)
    }

    fn create_resolved_right_tree_with_executable(
        store: &Arc<Store>,
        file_path: &RepoPath,
        executable: bool,
    ) -> MergedTree {
        let contents = ["right\n"];
        create_tree_with_executable(store, file_path, &contents, executable)
    }

    fn create_conflict_right_tree_with_executable(
        store: &Arc<Store>,
        file_path: &RepoPath,
        executable: bool,
    ) -> MergedTree {
        let contents = ["right parent1\n", "", "right parent2\n"];
        create_tree_with_executable(store, file_path, &contents, executable)
    }

    #[test_matrix(
        [true, false],
        [create_resolved_left_tree_with_executable, create_conflict_left_tree_with_executable],
        [create_resolved_right_tree_with_executable, create_conflict_right_tree_with_executable]
    )]
    fn test_edit_diff_builtin_no_file_mode_section_when_file_modes_are_the_same(
        executable: bool,
        create_left_tree: impl FnOnce(&Arc<Store>, &RepoPath, bool) -> MergedTree,
        create_right_tree: impl FnOnce(&Arc<Store>, &RepoPath, bool) -> MergedTree,
    ) {
        // In this test, we create 2 trees that consist of only one file under the same
        // path. The executable bits are the same. Either of the left tree and the right
        // tree can be resolved or have conflicts. Regardless of whether the file is
        // resolved or have conflicts, the file has the same executable bit in both
        // trees, so we don't expect a file mode section in the diff.

        let test_repo = TestRepo::init();
        let store = test_repo.repo.store();

        let file_path = repo_path("file");

        let left_tree = create_left_tree(store, file_path, executable);
        let right_tree = create_right_tree(store, file_path, executable);

        let (changed_files, mut files) = make_diff(store, &left_tree, &right_tree);
        assert_eq!(files.len(), 1);
        for section in &files[0].sections {
            let is_file_mode_section = matches!(section, scm_record::Section::FileMode { .. });
            assert!(
                !is_file_mode_section,
                "Expect the diff to not contain a file mode section, but got: {:#?}",
                files[0]
            );
        }

        let get_actual_executables = |tree: &MergedTree| {
            tree.path_value(file_path)
                .block_on()
                .unwrap()
                .to_executable_merge()
                .expect("The path should point to an existing file.")
        };

        let no_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        let actual_executables = get_actual_executables(&no_changes_tree);
        assert_eq!(
            actual_executables.resolve_trivial(SameChange::Accept),
            Some(&Some(executable)),
            "Expect the executable bit before applying any diffs to be trivially resolved to \
             {executable}, but got {actual_executables:?}",
        );

        for file in &mut files {
            file.toggle_all();
        }
        let all_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        let actual_executables = get_actual_executables(&all_changes_tree);
        assert_eq!(
            actual_executables.resolve_trivial(SameChange::Accept),
            Some(&Some(executable)),
            "Expect the executable bit after applying all diffs to be trivially resolved to \
             {executable}, but got {actual_executables:?}",
        );
    }

    fn create_tree_with_copy_id(
        store: &Arc<Store>,
        file_path: &RepoPath,
        contents: &[&str],
        copy_id: &CopyId,
    ) -> MergedTree {
        let tree_ids = contents
            .iter()
            .map(|contents| {
                let mut tree_builder = testutils::TestTreeBuilder::new(store.clone());
                tree_builder
                    .file(file_path, *contents)
                    .copy_id(copy_id.clone());
                tree_builder.write_single_tree().id().clone()
            })
            .collect_vec();
        MergedTree::new(
            store.clone(),
            Merge::from_vec(tree_ids),
            ConflictLabels::unlabeled(),
        )
    }

    fn create_resolved_left_tree_with_copy_id(
        store: &Arc<Store>,
        file_path: &RepoPath,
        copy_id: &CopyId,
    ) -> MergedTree {
        let contents = ["left\n"];
        create_tree_with_copy_id(store, file_path, &contents, copy_id)
    }

    fn create_conflict_left_tree_with_copy_id(
        store: &Arc<Store>,
        file_path: &RepoPath,
        copy_id: &CopyId,
    ) -> MergedTree {
        let contents = ["left parent1\n", "", "left parent2\n"];
        create_tree_with_copy_id(store, file_path, &contents, copy_id)
    }

    fn create_resolved_right_tree_with_copy_id(
        store: &Arc<Store>,
        file_path: &RepoPath,
        copy_id: &CopyId,
    ) -> MergedTree {
        let contents = ["right\n"];
        create_tree_with_copy_id(store, file_path, &contents, copy_id)
    }

    fn create_conflict_right_tree_with_copy_id(
        store: &Arc<Store>,
        file_path: &RepoPath,
        copy_id: &CopyId,
    ) -> MergedTree {
        let contents = ["right parent1\n", "", "right parent2\n"];
        create_tree_with_copy_id(store, file_path, &contents, copy_id)
    }

    #[test_matrix(
        [create_resolved_left_tree_with_copy_id, create_conflict_left_tree_with_copy_id],
        [create_resolved_right_tree_with_copy_id, create_conflict_right_tree_with_copy_id]
    )]
    fn test_edit_diff_builtin_apply_diff_should_preserve_copy_id(
        create_left_tree: impl FnOnce(&Arc<Store>, &RepoPath, &CopyId) -> MergedTree,
        create_right_tree: impl FnOnce(&Arc<Store>, &RepoPath, &CopyId) -> MergedTree,
    ) -> TestResult {
        let test_repo = TestRepo::init();
        let store = test_repo.repo.store();

        // A random unique copy id that is unlikely to collide.
        let copy_id = CopyId::from_bytes(b"\xe6\x64\x40\x71\x52\x94\x4d\xd9\x2d\xb1");
        let file_path = repo_path("file");
        let left_tree = create_left_tree(store, file_path, &copy_id);
        let right_tree = create_right_tree(
            store,
            file_path,
            // Another random unique copy id that is unlikely to collide.
            &CopyId::from_bytes(b"\x02\x91\xeb\xd4\xc0\xed\x71\x33\xeb\xaf"),
        );

        let (changed_files, mut files) = make_diff(store, &left_tree, &right_tree);
        assert_eq!(files.len(), 1);
        for section in &mut files[0].sections {
            // We only modify the contents of the file.
            if matches!(section, scm_record::Section::Changed { .. }) {
                section.toggle_all();
            }
        }
        let tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        let actual_copy_ids = tree.path_value(file_path).block_on()?.map(|tree_value| {
            let Some(TreeValue::File { copy_id, .. }) = tree_value else {
                panic!("The path should point to an existing file.");
            };
            copy_id.clone()
        });
        assert_eq!(
            actual_copy_ids.resolve_trivial(SameChange::Accept),
            Some(&copy_id),
            "Expect the copy id of the file to be resolved to {copy_id:?}, but got \
             {actual_copy_ids:?}."
        );
        Ok(())
    }

    #[test]
    fn test_edit_merge_builtin_should_preserve_copy_id() -> TestResult {
        let test_repo = TestRepo::init();
        let store = test_repo.repo.store();

        let file_path = repo_path("test-file.txt");
        // A random unique copy id that is unlikely to collide.
        let new_copy_id = CopyId::from_bytes(b"\xa3\x2b\x24\x3b\xda\x42\x6b\xe3\x14\x33");
        let mut tree_builder = testutils::TestThreeWayMergeTreeBuilder::new(Arc::clone(store));
        tree_builder
            .base()
            .file(file_path, "")
            // Another random unique copy id that is unlikely to collide.
            .copy_id(CopyId::from_bytes(
                b"\x10\xda\x3e\x78\x6f\x62\x83\x97\x0b\x0f",
            ));
        tree_builder
            .parent1()
            .file(file_path, "left parent1\n")
            .copy_id(new_copy_id.clone());
        tree_builder
            .parent2()
            .file(file_path, "left parent2\n")
            .copy_id(new_copy_id.clone());
        let tree = tree_builder.write_merged_tree();

        let merge_tool_file = merge_tool_file_from_tree_and_path(&tree, file_path)?;
        let merge_file = make_merge_file(merge_tool_file)?;
        let mut tree_builder = MergedTreeBuilder::new(tree);
        apply_merge_builtin(
            &mut tree_builder,
            vec![file_path.to_owned()],
            vec![merge_file],
        )
        .block_on()?;
        let tree = tree_builder.write_tree().block_on()?;

        let actual_copy_ids = tree
            .path_value(file_path)
            .block_on()?
            .into_map(|tree_value| {
                let Some(TreeValue::File { copy_id, .. }) = tree_value else {
                    panic!("The path should point to an existing file.");
                };
                copy_id
            });
        assert_eq!(
            actual_copy_ids.resolve_trivial(SameChange::Accept),
            Some(&new_copy_id),
            "Expect the copy id of the file to be resolved to {new_copy_id:?}, but got \
             {actual_copy_ids:?}."
        );
        Ok(())
    }

    #[test]
    fn test_make_merge_file_binary_conflict() -> TestResult {
        let test_repo = TestRepo::init();
        let store = test_repo.repo.store();
        let path = repo_path("binary");
        let mut builder = testutils::TestThreeWayMergeTreeBuilder::new(Arc::clone(store));
        builder.base().file(path, "base\n");
        builder.parent1().file(path, "left\n");
        // Only the last side contains invalid UTF-8, with no NUL bytes.
        builder.parent2().file(path, b"right\xff\n");
        let tree = builder.write_merged_tree();
        let input = merge_tool_file_from_tree_and_path(&tree, path)?;
        let [Some(left), Some(base), Some(right)] = input.file.ids.as_slice() else {
            panic!("Expected a three-way conflict");
        };
        let (left, base, right) = (left.clone(), base.clone(), right.clone());

        let file = make_merge_file(input)?;

        let [
            scm_record::Section::Binary {
                is_checked: false,
                old_description: Some(old),
                new_description: Some(new),
            },
        ] = file.sections.as_slice()
        else {
            panic!("Expected a single unchecked binary section");
        };
        assert!(old.ends_with("(5 bytes)"));
        assert_eq!(
            new,
            &format!("side {left} (5 bytes), base {base} (5 bytes), side {right} (7 bytes)")
        );
        Ok(())
    }

    #[test]
    fn test_apply_merge_builtin_skips_binary_before_text() -> TestResult {
        let test_repo = TestRepo::init();
        let store = test_repo.repo.store();
        let binary = repo_path("binary");
        let text = repo_path("text");
        let mut builder = testutils::TestThreeWayMergeTreeBuilder::new(Arc::clone(store));
        builder.base().file(binary, "base\0");
        builder.parent1().file(binary, "left\0").executable(true);
        builder.parent2().file(binary, "right\0");
        builder.base().file(text, "base\n");
        builder.parent1().file(text, "left\n");
        builder.parent2().file(text, "right\n");
        let tree = builder.write_merged_tree();
        for checked in [false, true] {
            let binary_input = merge_tool_file_from_tree_and_path(&tree, binary)?;
            let text_input = merge_tool_file_from_tree_and_path(&tree, text)?;
            let binary_conflict = binary_input.conflict.clone();
            let text_conflict = text_input.conflict.clone();
            let mut binary_file = make_merge_file(binary_input)?;
            let mut text_file = make_merge_file(text_input)?;
            let scm_record::Section::Binary { is_checked, .. } = &mut binary_file.sections[0]
            else {
                panic!("Expected a binary section");
            };
            *is_checked = checked;
            let scm_record::Section::Changed { lines } = &mut text_file.sections[0] else {
                panic!("Expected a text conflict");
            };
            // Select the first side and remove the base line.
            lines[0].is_checked = true;
            lines[1].is_checked = true;
            let mut tree_builder = MergedTreeBuilder::new(tree.clone());
            apply_merge_builtin(
                &mut tree_builder,
                vec![binary.to_owned(), text.to_owned()],
                vec![binary_file, text_file],
            )
            .block_on()?;
            let result = tree_builder.write_tree().block_on()?;
            assert_eq!(result.path_value(binary).block_on()?, binary_conflict);
            assert_eq!(
                result.path_value(text).block_on()?,
                Merge::resolved(text_conflict.first().clone())
            );
        }
        Ok(())
    }

    #[test]
    fn test_edit_diff_builtin_add_empty_file() {
        let test_repo = TestRepo::init();
        let store = test_repo.repo.store();

        let added_empty_file_path = repo_path("empty_file");
        let left_tree = testutils::create_tree(&test_repo.repo, &[]);
        let right_tree = testutils::create_tree_with_placeholder_copy_ids(
            &test_repo.repo,
            &[(added_empty_file_path, "")],
        );

        let (changed_files, files) = make_diff(store, &left_tree, &right_tree);
        insta::assert_debug_snapshot!(changed_files, @r#"
        [
            "empty_file",
        ]
        "#);
        insta::assert_debug_snapshot!(files, @r#"
        [
            File {
                old_path: None,
                path: "empty_file",
                file_mode: Absent,
                sections: [
                    FileMode {
                        is_checked: false,
                        mode: Unix(
                            33188,
                        ),
                    },
                ],
            },
        ]
        "#);
        let no_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(left_tree, no_changes_tree, "no-changes tree was different");

        let mut files = files;
        for file in &mut files {
            file.toggle_all();
        }
        let all_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(
            right_tree,
            all_changes_tree,
            "all-changes tree was different",
        );
    }

    #[test]
    fn test_edit_diff_builtin_add_executable_file() {
        let test_repo = TestRepo::init();
        let store = test_repo.repo.store();

        let added_executable_file_path = repo_path("executable_file");
        let left_tree = testutils::create_tree(&test_repo.repo, &[]);
        let right_tree = testutils::create_tree_with(&test_repo.repo, |builder| {
            builder
                .file(added_executable_file_path, "executable")
                .copy_id(CopyId::placeholder())
                .executable(true);
        });

        let (changed_files, files) = make_diff(store, &left_tree, &right_tree);
        insta::assert_debug_snapshot!(changed_files, @r#"
        [
            "executable_file",
        ]
        "#);
        insta::assert_debug_snapshot!(files, @r#"
        [
            File {
                old_path: None,
                path: "executable_file",
                file_mode: Absent,
                sections: [
                    FileMode {
                        is_checked: false,
                        mode: Unix(
                            33261,
                        ),
                    },
                    Changed {
                        lines: [
                            SectionChangedLine {
                                is_checked: false,
                                change_type: Added,
                                line: "executable",
                            },
                        ],
                    },
                ],
            },
        ]
        "#);
        let no_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(left_tree, no_changes_tree, "no-changes tree was different");

        let mut files = files;
        for file in &mut files {
            file.toggle_all();
        }
        let all_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(
            right_tree,
            all_changes_tree,
            "all-changes tree was different",
        );
    }

    #[test]
    fn test_edit_diff_builtin_empty_file_mode_change() {
        let test_repo = TestRepo::init();
        let store = test_repo.repo.store();

        let empty_file_path = repo_path("empty_file");
        let left_tree = testutils::create_tree_with(&test_repo.repo, |builder| {
            builder.file(empty_file_path, vec![]).executable(false);
        });
        let right_tree = testutils::create_tree_with(&test_repo.repo, |builder| {
            builder.file(empty_file_path, vec![]).executable(true);
        });

        let (changed_files, files) = make_diff(store, &left_tree, &right_tree);
        insta::assert_debug_snapshot!(changed_files, @r#"
        [
            "empty_file",
        ]
        "#);
        insta::assert_debug_snapshot!(files, @r#"
        [
            File {
                old_path: None,
                path: "empty_file",
                file_mode: Unix(
                    33188,
                ),
                sections: [
                    FileMode {
                        is_checked: false,
                        mode: Unix(
                            33261,
                        ),
                    },
                ],
            },
        ]
        "#);
        let no_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(left_tree, no_changes_tree, "no-changes tree was different");

        let mut files = files;
        for file in &mut files {
            file.toggle_all();
        }
        let all_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(
            right_tree,
            all_changes_tree,
            "all-changes tree was different",
        );
    }

    #[test]
    fn test_edit_diff_builtin_text_file_mode_change() {
        let test_repo = TestRepo::init();
        let store = test_repo.repo.store();

        let text_file_path = repo_path("text_file");
        let left_tree = testutils::create_tree_with(&test_repo.repo, |builder| {
            builder.file(text_file_path, "text").executable(false);
        });
        let right_tree = testutils::create_tree_with(&test_repo.repo, |builder| {
            builder.file(text_file_path, "text").executable(true);
        });

        let (changed_files, files) = make_diff(store, &left_tree, &right_tree);
        insta::assert_debug_snapshot!(changed_files, @r#"
        [
            "text_file",
        ]
        "#);
        insta::assert_debug_snapshot!(files, @r#"
        [
            File {
                old_path: None,
                path: "text_file",
                file_mode: Unix(
                    33188,
                ),
                sections: [
                    FileMode {
                        is_checked: false,
                        mode: Unix(
                            33261,
                        ),
                    },
                    Unchanged {
                        lines: [
                            "text",
                        ],
                    },
                ],
            },
        ]
        "#);
        let no_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(left_tree, no_changes_tree, "no-changes tree was different");

        let mut files = files;
        for file in &mut files {
            file.toggle_all();
        }
        let all_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(
            right_tree,
            all_changes_tree,
            "all-changes tree was different",
        );
    }

    #[test]
    fn test_edit_diff_builtin_binary_file_mode_change() {
        let test_repo = TestRepo::init();
        let store = test_repo.repo.store();

        let binary_file_path = repo_path("binary_file");
        let left_tree = testutils::create_tree_with(&test_repo.repo, |builder| {
            builder
                .file(binary_file_path, vec![0xff, 0x00])
                .executable(false);
        });
        let right_tree = testutils::create_tree_with(&test_repo.repo, |builder| {
            builder
                .file(binary_file_path, vec![0xff, 0x00])
                .executable(true);
        });

        let (changed_files, files) = make_diff(store, &left_tree, &right_tree);
        insta::assert_debug_snapshot!(changed_files, @r#"
        [
            "binary_file",
        ]
        "#);
        insta::assert_debug_snapshot!(files, @r#"
        [
            File {
                old_path: None,
                path: "binary_file",
                file_mode: Unix(
                    33188,
                ),
                sections: [
                    FileMode {
                        is_checked: false,
                        mode: Unix(
                            33261,
                        ),
                    },
                ],
            },
        ]
        "#);
        let no_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(left_tree, no_changes_tree, "no-changes tree was different");

        let mut files = files;
        for file in &mut files {
            file.toggle_all();
        }
        let all_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(
            right_tree,
            all_changes_tree,
            "all-changes tree was different",
        );
    }

    #[test]
    fn test_edit_diff_builtin_change_binary_file_with_unselected_file_mode_change() {
        let test_repo = TestRepo::init();
        let store = test_repo.repo.store();

        let binary_file_path = repo_path("binary_file");
        let left_tree = testutils::create_tree_with(&test_repo.repo, |builder| {
            builder
                .file(binary_file_path, vec![0xff, 0x00])
                .executable(false);
        });
        let right_tree = testutils::create_tree_with(&test_repo.repo, |builder| {
            builder
                .file(binary_file_path, vec![0xff, 0x01])
                .executable(true);
        });

        let (changed_files, files) = make_diff(store, &left_tree, &right_tree);
        insta::assert_debug_snapshot!(changed_files, @r#"
        [
            "binary_file",
        ]
        "#);
        insta::assert_debug_snapshot!(files, @r#"
        [
            File {
                old_path: None,
                path: "binary_file",
                file_mode: Unix(
                    33188,
                ),
                sections: [
                    FileMode {
                        is_checked: false,
                        mode: Unix(
                            33261,
                        ),
                    },
                    Binary {
                        is_checked: false,
                        old_description: Some(
                            "fb296c879f1852c0dca0 (2 bytes)",
                        ),
                        new_description: Some(
                            "cc429d26cbaec338223b (2 bytes)",
                        ),
                    },
                ],
            },
        ]
        "#);

        // Select only the binary change
        let mut files = files;
        for file in &mut files {
            for section in &mut file.sections {
                if let scm_record::Section::Binary { is_checked, .. } = section {
                    *is_checked = true;
                }
            }
        }

        let expected_tree = testutils::create_tree_with(&test_repo.repo, |builder| {
            builder
                .file(binary_file_path, vec![0xff, 0x01])
                .executable(false);
        });
        let actual_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(expected_tree, actual_tree);
    }

    #[test]
    fn test_edit_diff_builtin_delete_binary_file_with_unselected_file_mode_change() {
        let test_repo = TestRepo::init();
        let store = test_repo.repo.store();

        let binary_file_path = repo_path("binary_file");
        let left_tree = testutils::create_tree_with(&test_repo.repo, |builder| {
            builder.file(binary_file_path, vec![0xff, 0x00]);
        });
        let right_tree = testutils::create_tree(&test_repo.repo, &[]);

        let (changed_files, files) = make_diff(store, &left_tree, &right_tree);
        insta::assert_debug_snapshot!(changed_files, @r#"
        [
            "binary_file",
        ]
        "#);
        insta::assert_debug_snapshot!(files, @r#"
        [
            File {
                old_path: None,
                path: "binary_file",
                file_mode: Unix(
                    33188,
                ),
                sections: [
                    FileMode {
                        is_checked: false,
                        mode: Absent,
                    },
                    Binary {
                        is_checked: false,
                        old_description: Some(
                            "fb296c879f1852c0dca0 (2 bytes)",
                        ),
                        new_description: None,
                    },
                ],
            },
        ]
        "#);

        // Select only the binary change
        let mut files = files;
        for file in &mut files {
            for section in &mut file.sections {
                if let scm_record::Section::Binary { is_checked, .. } = section {
                    *is_checked = true;
                }
            }
        }

        let expected_tree = testutils::create_tree_with(&test_repo.repo, |builder| {
            builder.file(binary_file_path, vec![]);
        });
        let actual_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(expected_tree, actual_tree);
    }

    #[test]
    fn test_edit_diff_builtin_delete_file() {
        let test_repo = TestRepo::init();
        let store = test_repo.repo.store();

        let file_path = repo_path("file_with_content");
        let left_tree = testutils::create_tree(&test_repo.repo, &[(file_path, "content\n")]);
        let right_tree = testutils::create_tree(&test_repo.repo, &[]);

        let (changed_files, files) = make_diff(store, &left_tree, &right_tree);
        insta::assert_debug_snapshot!(changed_files, @r#"
        [
            "file_with_content",
        ]
        "#);
        insta::assert_debug_snapshot!(files, @r#"
        [
            File {
                old_path: None,
                path: "file_with_content",
                file_mode: Unix(
                    33188,
                ),
                sections: [
                    FileMode {
                        is_checked: false,
                        mode: Absent,
                    },
                    Changed {
                        lines: [
                            SectionChangedLine {
                                is_checked: false,
                                change_type: Removed,
                                line: "content\n",
                            },
                        ],
                    },
                ],
            },
        ]
        "#);
        let no_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(left_tree, no_changes_tree, "no-changes tree was different");

        let mut files = files;
        for file in &mut files {
            file.toggle_all();
        }
        let all_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(
            right_tree,
            all_changes_tree,
            "all-changes tree was different",
        );
    }

    #[test]
    fn test_edit_diff_builtin_delete_empty_file() {
        let test_repo = TestRepo::init();
        let store = test_repo.repo.store();

        let added_empty_file_path = repo_path("empty_file");
        let left_tree = testutils::create_tree(&test_repo.repo, &[(added_empty_file_path, "")]);
        let right_tree = testutils::create_tree(&test_repo.repo, &[]);

        let (changed_files, files) = make_diff(store, &left_tree, &right_tree);
        insta::assert_debug_snapshot!(changed_files, @r#"
        [
            "empty_file",
        ]
        "#);
        insta::assert_debug_snapshot!(files, @r#"
        [
            File {
                old_path: None,
                path: "empty_file",
                file_mode: Unix(
                    33188,
                ),
                sections: [
                    FileMode {
                        is_checked: false,
                        mode: Absent,
                    },
                ],
            },
        ]
        "#);
        let no_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(left_tree, no_changes_tree, "no-changes tree was different");

        let mut files = files;
        for file in &mut files {
            file.toggle_all();
        }
        let all_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(
            right_tree,
            all_changes_tree,
            "all-changes tree was different",
        );
    }

    #[test]
    fn test_edit_diff_builtin_modify_empty_file() {
        let test_repo = TestRepo::init();
        let store = test_repo.repo.store();

        let empty_file_path = repo_path("empty_file");
        let left_tree = testutils::create_tree(&test_repo.repo, &[(empty_file_path, "")]);
        let right_tree =
            testutils::create_tree(&test_repo.repo, &[(empty_file_path, "modified\n")]);

        let (changed_files, files) = make_diff(store, &left_tree, &right_tree);
        insta::assert_debug_snapshot!(changed_files, @r#"
        [
            "empty_file",
        ]
        "#);
        insta::assert_debug_snapshot!(files, @r#"
        [
            File {
                old_path: None,
                path: "empty_file",
                file_mode: Unix(
                    33188,
                ),
                sections: [
                    Changed {
                        lines: [
                            SectionChangedLine {
                                is_checked: false,
                                change_type: Added,
                                line: "modified\n",
                            },
                        ],
                    },
                ],
            },
        ]
        "#);
        let no_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(left_tree, no_changes_tree, "no-changes tree was different");

        let mut files = files;
        for file in &mut files {
            file.toggle_all();
        }
        let all_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(
            right_tree,
            all_changes_tree,
            "all-changes tree was different",
        );
    }

    #[test]
    fn test_edit_diff_builtin_make_file_empty() {
        let test_repo = TestRepo::init();
        let store = test_repo.repo.store();

        let file_path = repo_path("file_with_content");
        let left_tree = testutils::create_tree(&test_repo.repo, &[(file_path, "content\n")]);
        let right_tree = testutils::create_tree(&test_repo.repo, &[(file_path, "")]);

        let (changed_files, files) = make_diff(store, &left_tree, &right_tree);
        insta::assert_debug_snapshot!(changed_files, @r#"
        [
            "file_with_content",
        ]
        "#);
        insta::assert_debug_snapshot!(files, @r#"
        [
            File {
                old_path: None,
                path: "file_with_content",
                file_mode: Unix(
                    33188,
                ),
                sections: [
                    Changed {
                        lines: [
                            SectionChangedLine {
                                is_checked: false,
                                change_type: Removed,
                                line: "content\n",
                            },
                        ],
                    },
                ],
            },
        ]
        "#);
        let no_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(left_tree, no_changes_tree, "no-changes tree was different");

        let mut files = files;
        for file in &mut files {
            file.toggle_all();
        }
        let all_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(
            right_tree,
            all_changes_tree,
            "all-changes tree was different",
        );
    }

    #[test]
    fn test_edit_diff_builtin_conflict_file() {
        let test_repo = TestRepo::init();
        let store = test_repo.repo.store();

        let file_path = repo_path("file");
        let left_tree = {
            let base = testutils::create_single_tree(&test_repo.repo, &[(file_path, "")]);
            let left = testutils::create_single_tree(&test_repo.repo, &[(file_path, "1\n")]);
            let right = testutils::create_single_tree(&test_repo.repo, &[(file_path, "2\n")]);
            MergedTree::new(
                store.clone(),
                Merge::from_vec(vec![
                    left.id().clone(),
                    base.id().clone(),
                    right.id().clone(),
                ]),
                ConflictLabels::from_vec(vec!["left".into(), "base".into(), "right".into()]),
            )
        };
        let right_tree = testutils::create_tree(&test_repo.repo, &[(file_path, "resolved\n")]);

        let (changed_files, files) = make_diff(store, &left_tree, &right_tree);
        insta::assert_debug_snapshot!(changed_files, @r#"
        [
            "file",
        ]
        "#);
        insta::assert_debug_snapshot!(files, @r#"
        [
            File {
                old_path: None,
                path: "file",
                file_mode: Unix(
                    33188,
                ),
                sections: [
                    Changed {
                        lines: [
                            SectionChangedLine {
                                is_checked: false,
                                change_type: Removed,
                                line: "<<<<<<< conflict 1 of 1\n",
                            },
                            SectionChangedLine {
                                is_checked: false,
                                change_type: Removed,
                                line: "%%%%%%% diff from: base\n",
                            },
                            SectionChangedLine {
                                is_checked: false,
                                change_type: Removed,
                                line: "\\\\\\\\\\\\\\        to: left\n",
                            },
                            SectionChangedLine {
                                is_checked: false,
                                change_type: Removed,
                                line: "+1\n",
                            },
                            SectionChangedLine {
                                is_checked: false,
                                change_type: Removed,
                                line: "+++++++ right\n",
                            },
                            SectionChangedLine {
                                is_checked: false,
                                change_type: Removed,
                                line: "2\n",
                            },
                            SectionChangedLine {
                                is_checked: false,
                                change_type: Removed,
                                line: ">>>>>>> conflict 1 of 1 ends\n",
                            },
                            SectionChangedLine {
                                is_checked: false,
                                change_type: Added,
                                line: "resolved\n",
                            },
                        ],
                    },
                ],
            },
        ]
        "#);
        let no_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(left_tree, no_changes_tree, "no-changes tree was different");

        let mut files = files;
        for file in &mut files {
            file.toggle_all();
        }
        let all_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(
            right_tree,
            all_changes_tree,
            "all-changes tree was different",
        );
    }

    #[test]
    fn test_edit_diff_builtin_replace_directory_with_file() {
        let test_repo = TestRepo::init();
        let store = test_repo.repo.store();

        let folder_path = repo_path("folder");
        let file_in_folder_path = folder_path.join(repo_path_component("file_in_folder"));
        let left_tree = testutils::create_tree_with(&test_repo.repo, |builder| {
            builder.file(&file_in_folder_path, vec![]);
        });
        let right_tree = testutils::create_tree_with(&test_repo.repo, |builder| {
            builder
                .file(folder_path, vec![])
                .copy_id(CopyId::placeholder());
        });

        let (changed_files, files) = make_diff(store, &left_tree, &right_tree);
        insta::assert_debug_snapshot!(changed_files, @r#"
        [
            "folder",
            "folder/file_in_folder",
        ]
        "#);
        insta::with_settings!({filters => vec![(r"\\\\", "/")]}, {
            insta::assert_debug_snapshot!(files, @r#"
            [
                File {
                    old_path: None,
                    path: "folder",
                    file_mode: Absent,
                    sections: [
                        FileMode {
                            is_checked: false,
                            mode: Unix(
                                33188,
                            ),
                        },
                    ],
                },
                File {
                    old_path: None,
                    path: "folder/file_in_folder",
                    file_mode: Unix(
                        33188,
                    ),
                    sections: [
                        FileMode {
                            is_checked: false,
                            mode: Absent,
                        },
                    ],
                },
            ]
            "#);
        });
        let no_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(left_tree, no_changes_tree, "no-changes tree was different");

        let mut files = files;
        for file in &mut files {
            file.toggle_all();
        }
        let all_changes_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(
            right_tree,
            all_changes_tree,
            "all-changes tree was different",
        );
    }

    #[test]
    fn test_edit_diff_builtin_with_matcher() -> TestResult {
        let test_repo = TestRepo::init();
        let store = test_repo.repo.store();

        let matched_path = repo_path("matched");
        let unmatched_path = repo_path("unmatched");
        let left_tree = testutils::create_tree(
            &test_repo.repo,
            &[
                (matched_path, "left matched\n"),
                (unmatched_path, "left unmatched\n"),
            ],
        );
        let right_tree = testutils::create_tree(
            &test_repo.repo,
            &[
                (matched_path, "right matched\n"),
                (unmatched_path, "right unmatched\n"),
            ],
        );

        let matcher = FilesMatcher::new([matched_path]);

        let (changed_files, files) =
            make_diff_with_matcher(store, &left_tree, &right_tree, &matcher);

        assert_eq!(changed_files, vec![matched_path.to_owned()]);

        let result_tree =
            apply_diff_builtin(store, &left_tree, &right_tree, changed_files, &files).block_on()?;

        assert_eq!(
            result_tree.path_value(matched_path).block_on()?,
            left_tree.path_value(matched_path).block_on()?
        );
        assert_eq!(
            result_tree.path_value(unmatched_path).block_on()?,
            right_tree.path_value(unmatched_path).block_on()?
        );
        Ok(())
    }

    #[test]
    fn test_make_merge_sections() -> TestResult {
        let test_repo = TestRepo::init();
        let store = test_repo.repo.store();

        let path = repo_path("file");
        let base_tree = testutils::create_tree(
            &test_repo.repo,
            &[(path, "base 1\nbase 2\nbase 3\nbase 4\nbase 5\n")],
        );
        let left_tree = testutils::create_tree(
            &test_repo.repo,
            &[(path, "left 1\nbase 2\nbase 3\nbase 4\nleft 5\n")],
        );
        let right_tree = testutils::create_tree(
            &test_repo.repo,
            &[(path, "right 1\nbase 2\nbase 3\nbase 4\nright 5\n")],
        );

        fn to_file_id(tree_value: MergedTreeValue) -> Option<FileId> {
            match tree_value.into_resolved() {
                Ok(Some(TreeValue::File {
                    id,
                    executable: _,
                    copy_id: _,
                })) => Some(id.clone()),
                other => {
                    panic!("merge should have been a FileId: {other:?}")
                }
            }
        }

        let merge = Merge::from_vec(vec![
            to_file_id(left_tree.path_value(path).block_on()?),
            to_file_id(base_tree.path_value(path).block_on()?),
            to_file_id(right_tree.path_value(path).block_on()?),
        ]);
        let content = extract_as_single_hunk(&merge, store, path).block_on()?;
        let merge_result = conflicts::merge_file_hunks(&content, store.merge_options());
        let sections = make_merge_sections(merge_result)?;
        insta::assert_debug_snapshot!(sections, @r#"
        [
            Changed {
                lines: [
                    SectionChangedLine {
                        is_checked: false,
                        change_type: Added,
                        line: "left 1\n",
                    },
                    SectionChangedLine {
                        is_checked: false,
                        change_type: Removed,
                        line: "base 1\n",
                    },
                    SectionChangedLine {
                        is_checked: false,
                        change_type: Added,
                        line: "right 1\n",
                    },
                ],
            },
            Unchanged {
                lines: [
                    "base 2\n",
                    "base 3\n",
                    "base 4\n",
                ],
            },
            Changed {
                lines: [
                    SectionChangedLine {
                        is_checked: false,
                        change_type: Added,
                        line: "left 5\n",
                    },
                    SectionChangedLine {
                        is_checked: false,
                        change_type: Removed,
                        line: "base 5\n",
                    },
                    SectionChangedLine {
                        is_checked: false,
                        change_type: Added,
                        line: "right 5\n",
                    },
                ],
            },
        ]
        "#);
        Ok(())
    }

    /// State machine for property-based test to check that selecting all or
    /// none of the changes in the diff between two working copy states
    /// reproduces the right or the left tree, respectively.
    struct EditDiffBuiltinAllOrNothingPropTest {
        test_repo: TestRepo,
        model: WorkingCopyModel,
        prev_tree: MergedTree,
    }

    #[hegel::state_machine]
    impl EditDiffBuiltinAllOrNothingPropTest {
        #[rule]
        fn commit(&mut self, _: hegel::TestCase) {
            self.prev_tree = self.model.create_tree(&self.test_repo.repo);
        }

        #[rule]
        fn create_entry(&mut self, tc: hegel::TestCase) {
            let transition = self.model.draw_create_transition(&tc);
            self.model.apply(&transition);
        }

        #[rule]
        fn modify_entry(&mut self, tc: hegel::TestCase) {
            tc.assume(!self.model.is_empty());
            let transition = self.model.draw_modify_transition(&tc);
            self.model.apply(&transition);
        }

        #[invariant(always_run)]
        fn all_or_nothing(&self, _: hegel::TestCase) {
            let store = self.test_repo.repo.store();
            let left_tree = &self.prev_tree;
            let right_tree = self.model.create_tree(&self.test_repo.repo);

            let (changed_files, files) = make_diff(store, left_tree, &right_tree);
            let no_changes_tree = apply_diff(store, left_tree, &right_tree, &changed_files, &files);
            assert_tree_eq!(left_tree, no_changes_tree, "no-changes tree was different");

            let mut files = files;
            for file in &mut files {
                file.toggle_all();
            }
            let all_changes_tree =
                apply_diff(store, left_tree, &right_tree, &changed_files, &files);
            assert_tree_eq!(
                right_tree,
                all_changes_tree,
                "all-changes tree was different",
            );
        }
    }

    #[hegel::test]
    fn test_edit_diff_builtin_all_or_nothing_hegel(tc: hegel::TestCase) {
        let test_repo = TestRepo::init();
        let model = WorkingCopyModel::default();
        let prev_tree = model.create_tree(&test_repo.repo);
        hegel::stateful::machine(EditDiffBuiltinAllOrNothingPropTest {
            test_repo,
            model,
            prev_tree,
        })
        .run(tc);
    }

    /// State machine for property-based test to check that after selecting
    /// some of the changes in a diff, applying the remaining changes to the
    /// intermediate tree reproduces the right tree.
    ///
    /// This "roundtrip" property only holds if none of the selected changes
    /// implicitly incurs changes that would conflict with the unselected
    /// ones. An example of this is the deletion of a non-empty file which
    /// is represented by a file mode change to `Absent` and a text or
    /// binary change deleting the contents. When only the file mode change
    /// is selected, the file is still entirely removed. scm_record should
    /// ensure that selecting the file mode change implies the content
    /// change, but we cannot rely on this.
    ///
    /// Another situation arises when a file, e.g. "a", is replaced by a
    /// directory containing another file, e.g. "a/b". Selecting the creation of
    /// "a/b" but not the deletion of "a" will still implicitly replace the file
    /// "a" directory. scm_record currently does not group or enforce selections
    /// of changes in a way to prevent this.
    ///
    /// This test draws a fresh selection for each diff and adjusts it to respect
    /// the dependencies described above.
    struct EditDiffBuiltinPartialSelectionPropTest {
        test_repo: TestRepo,
        model: WorkingCopyModel,
        prev_tree: MergedTree,
        prev_file_list: BTreeSet<RepoPathBuf>,
    }

    #[hegel::state_machine]
    impl EditDiffBuiltinPartialSelectionPropTest {
        #[rule]
        fn commit(&mut self, _: hegel::TestCase) {
            self.prev_tree = self.model.create_tree(&self.test_repo.repo);
            self.prev_file_list = self.model.paths().map(ToOwned::to_owned).collect();
        }

        #[rule]
        fn create_entry(&mut self, tc: hegel::TestCase) {
            let transition = self.model.draw_create_transition(&tc);
            self.model.apply(&transition);
        }

        #[rule]
        fn modify_entry(&mut self, tc: hegel::TestCase) {
            tc.assume(!self.model.is_empty());
            let transition = self.model.draw_modify_transition(&tc);
            self.model.apply(&transition);
        }

        #[invariant(always_run)]
        fn partial_selection_roundtrips(&self, tc: hegel::TestCase) {
            let store = self.test_repo.repo.store();
            let left_tree = &self.prev_tree;
            let right_tree = self.model.create_tree(&self.test_repo.repo);

            let (changed_files, mut files) = make_diff(store, left_tree, &right_tree);

            for (path, file) in changed_files.iter().zip(&mut files) {
                for section in &mut file.sections {
                    match section {
                        scm_record::Section::Changed { lines } => {
                            for line in lines {
                                line.is_checked = tc.draw(generators::booleans());
                            }
                        }
                        scm_record::Section::FileMode { is_checked, .. }
                        | scm_record::Section::Binary { is_checked, .. } => {
                            *is_checked = tc.draw(generators::booleans());
                        }
                        scm_record::Section::Unchanged { .. } => {}
                    }
                }

                // Sanity checks: Does the partial selection make sense on its own?
                if let Some(scm_record::Section::FileMode { is_checked, mode }) =
                    file.sections.first()
                {
                    let did_file_exist = self.prev_file_list.contains(path);
                    let is_anything_selected = file.sections.iter().any(|sec| match sec {
                        scm_record::Section::FileMode { is_checked, .. }
                        | scm_record::Section::Binary { is_checked, .. } => *is_checked,
                        scm_record::Section::Changed { lines } => {
                            lines.iter().any(|line| line.is_checked)
                        }
                        scm_record::Section::Unchanged { .. } => false,
                    });

                    if did_file_exist && *mode == scm_record::FileMode::Absent && *is_checked {
                        // File was removed, so all sections need to be checked.
                        file.set_checked(true);
                    }
                    if !did_file_exist && is_anything_selected {
                        // File was created, so if any changes are selected, then so must the file
                        // mode change.
                        file.sections[0].set_checked(true);
                    }
                }

                if self
                    .prev_file_list
                    .iter()
                    .any(|f| f.ancestors().skip(1).contains(path.as_ref()))
                {
                    // Do not create files which would overwrite directories.
                    file.set_checked(false);
                }

                if path
                    .ancestors()
                    .skip(1)
                    .any(|dir| self.prev_file_list.contains(dir))
                {
                    // Do not create files which would create directories overwriting files.
                    file.set_checked(false);
                }
            }

            let selected_changes_tree =
                apply_diff(store, left_tree, &right_tree, &changed_files, &files);

            // Transform `files` to create the complementary set of changes:
            for file in &mut files {
                // If a file mode change was applied, update the base mode.
                if let Some(scm_record::Section::FileMode { is_checked, mode }) =
                    file.sections.first()
                    && *is_checked
                {
                    file.file_mode = *mode;
                }

                // If the file has been renamed, it's now in its new position.
                file.old_path = None;

                // Only keep sections which weren't selected previously. For text files,
                // transform additions which have already been applied into `Unchanged` hunks.
                file.sections = std::mem::take(&mut file.sections)
                    .into_iter()
                    .flat_map(|sec| {
                        use scm_record::ChangeType::*;
                        use scm_record::Section::*;
                        use scm_record::SectionChangedLine;
                        match sec {
                            Changed { lines } => lines
                                .into_iter()
                                .filter_map(|line_change| match line_change {
                                    SectionChangedLine {
                                        is_checked: true,
                                        change_type: Added,
                                        line,
                                    } => Some(Unchanged { lines: vec![line] }),
                                    SectionChangedLine {
                                        is_checked: true,
                                        change_type: Removed,
                                        line: _,
                                    } => None,
                                    SectionChangedLine {
                                        is_checked: false, ..
                                    } => Some(Changed {
                                        lines: vec![line_change],
                                    }),
                                })
                                .collect(),

                            Unchanged { .. }
                            | FileMode {
                                is_checked: false, ..
                            }
                            | Binary {
                                is_checked: false, ..
                            } => vec![sec],

                            FileMode {
                                is_checked: true, ..
                            }
                            | Binary {
                                is_checked: true, ..
                            } => {
                                vec![]
                            }
                        }
                    })
                    .collect();

                // We want to select all of the remaining changes this time.
                file.set_checked(true);
            }

            let all_changes_tree = apply_diff(
                store,
                &selected_changes_tree,
                &right_tree,
                &changed_files,
                &files,
            );
            assert_tree_eq!(
                right_tree,
                all_changes_tree,
                "applying the remaining changes produced a different tree: {files:#?}",
            );
        }
    }

    #[hegel::test]
    fn test_edit_diff_builtin_partial_selection_hegel(tc: hegel::TestCase) {
        let test_repo = TestRepo::init();
        let model = WorkingCopyModel::default();
        let prev_tree = model.create_tree(&test_repo.repo);
        hegel::stateful::machine(EditDiffBuiltinPartialSelectionPropTest {
            test_repo,
            model,
            prev_tree,
            prev_file_list: BTreeSet::new(),
        })
        .run(tc);
    }

    #[hegel::test]
    fn test_edit_diff_builtin_partial_text_selection(tc: hegel::TestCase) {
        let test_repo = TestRepo::init();
        let store = test_repo.repo.store();
        let path = repo_path("file");

        // Generate one replacement hunk with distinct old and new lines. Build the expected
        // contents from the input lines and choices before asking the diff editor for sections.
        let draw_selection = || tc.draw(generators::vecs(generators::booleans()).max_size(8));
        let removed = draw_selection();
        let added = draw_selection();
        let mut left = String::from("start\n");
        let mut right = left.clone();
        let mut expected = left.clone();
        let mut selected = BTreeSet::new();
        for (index, checked) in removed.into_iter().enumerate() {
            let line = format!("old {index}\n");
            left.push_str(&line);
            if checked {
                selected.insert(line);
            } else {
                expected.push_str(&line);
            }
        }
        for (index, checked) in added.into_iter().enumerate() {
            let line = format!("new {index}\n");
            right.push_str(&line);
            if checked {
                expected.push_str(&line);
                selected.insert(line);
            }
        }
        for contents in [&mut left, &mut right, &mut expected] {
            contents.push_str("end\n");
        }
        let make_tree =
            |contents: &str| testutils::create_tree(&test_repo.repo, &[(path, contents)]);
        let left_tree = make_tree(&left);
        let right_tree = make_tree(&right);
        let expected_tree = make_tree(&expected);

        let (changed_files, mut files) = make_diff(store, &left_tree, &right_tree);
        for file in &mut files {
            for section in &mut file.sections {
                if let scm_record::Section::Changed { lines } = section {
                    for line in lines {
                        line.is_checked = selected.contains(line.line.as_ref());
                    }
                }
            }
        }
        let actual_tree = apply_diff(store, &left_tree, &right_tree, &changed_files, &files);
        assert_tree_eq!(expected_tree, actual_tree, "selected lines: {selected:?}");
    }
}
