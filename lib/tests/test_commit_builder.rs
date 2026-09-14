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

use std::assert_matches;

use futures::StreamExt as _;
use indoc::indoc;
use jj_config::config::ConfigLayer;
use jj_config::config::ConfigSource;
use jj_config::config::StackedConfig;
use jj_core::backend::BackendError;
use jj_core::backend::ChangeId;
use jj_core::backend::MillisSinceEpoch;
use jj_core::backend::Signature;
use jj_core::backend::Timestamp;
use jj_core::matchers::EverythingMatcher;
use jj_core::merged_tree::MergedTree;
use jj_core::repo_path::RepoPath;
use jj_core::repo_path::RepoPathBuf;
use jj_core::time_util;
use jj_lib::repo::Repo as _;
use jj_lib::rewrite::RebaseOptions;
use pollster::FutureExt as _;
use test_case::test_case;
use testutils::CommitBuilderExt as _;
use testutils::TestRepo;
use testutils::TestRepoBackend;
use testutils::TestResult;
use testutils::assert_rebased_onto;
use testutils::assert_tree_eq;
use testutils::create_tree;
use testutils::rebase_descendants_with_options_return_map;
use testutils::repo_path;
use testutils::write_random_commit;
use testutils::write_random_commit_with_parents;

fn config_with_commit_timestamp(timestamp: &str) -> StackedConfig {
    let mut config = testutils::base_user_config();
    let mut layer = ConfigLayer::empty(ConfigSource::User);
    layer
        .set_value("debug.commit-timestamp", timestamp)
        .unwrap();
    config.add_layer(layer);
    config
}

fn diff_paths(from_tree: &MergedTree, to_tree: &MergedTree) -> Vec<RepoPathBuf> {
    from_tree
        .diff(to_tree, &EverythingMatcher)
        .map(|diff| {
            diff.values.unwrap();
            diff.path
        })
        .collect()
        .block_on()
}

fn to_owned_path_vec(paths: &[&RepoPath]) -> Vec<RepoPathBuf> {
    paths.iter().map(|&path| path.to_owned()).collect()
}

#[test_case(TestRepoBackend::Simple ; "simple backend")]
#[test_case(TestRepoBackend::Git ; "git backend")]
fn test_initial(backend: TestRepoBackend) -> TestResult {
    let test_repo = TestRepo::init_with_backend(backend);
    let repo = &test_repo.repo;
    let store = repo.store();

    let root_file_path = repo_path("file");
    let dir_file_path = repo_path("dir/file");
    let tree = create_tree(
        repo,
        &[
            (root_file_path, "file contents"),
            (dir_file_path, "dir/file contents"),
        ],
    );

    let mut tx = repo.start_transaction();
    let author_signature = Signature {
        name: "author name".to_string(),
        email: "author email".to_string(),
        timestamp: Timestamp {
            timestamp: MillisSinceEpoch(1000),
            tz_offset: 60,
        },
    };
    let committer_signature = Signature {
        name: "committer name".to_string(),
        email: "committer email".to_string(),
        timestamp: Timestamp {
            timestamp: MillisSinceEpoch(2000),
            tz_offset: -60,
        },
    };
    let change_id = ChangeId::new(vec![100u8; 16]);
    let builder = tx
        .repo_mut()
        .new_commit(vec![store.root_commit_id().clone()], tree.clone())
        .set_change_id(change_id.clone())
        .set_description("description")
        .set_author(author_signature.clone())
        .set_committer(committer_signature.clone());
    assert_eq!(builder.parents(), &[store.root_commit_id().clone()]);
    assert_eq!(builder.predecessors(), &[]);
    assert_tree_eq!(builder.tree(), tree);
    assert_eq!(builder.change_id(), &change_id);
    assert_eq!(builder.author(), &author_signature);
    assert_eq!(builder.committer(), &committer_signature);
    let commit = builder.write_unwrap();
    let repo = tx.commit("test").block_on()?;

    let parents = commit.parents().block_on()?;
    assert_eq!(parents, vec![store.root_commit().block_on()]);
    assert!(commit.store_commit().predecessors.is_empty());
    assert_eq!(commit.description(), "description");
    assert_eq!(commit.author(), &author_signature);
    assert_eq!(commit.committer(), &committer_signature);
    assert_eq!(
        diff_paths(&store.root_commit().block_on().tree(), &commit.tree()),
        to_owned_path_vec(&[dir_file_path, root_file_path]),
    );
    assert_matches!(
        repo.operation().predecessors_for_commit(commit.id()),
        Some([])
    );
    Ok(())
}

#[test_case(TestRepoBackend::Simple ; "simple backend")]
#[test_case(TestRepoBackend::Git ; "git backend")]
fn test_rewrite(backend: TestRepoBackend) -> TestResult {
    let settings = testutils::user_settings();
    let test_repo = TestRepo::init_with_backend_and_settings(backend, &settings);
    let test_env = &test_repo.env;
    let repo = &test_repo.repo;
    let store = repo.store();

    let root_file_path = repo_path("file");
    let dir_file_path = repo_path("dir/file");
    let initial_tree = create_tree(
        repo,
        &[
            (root_file_path, "file contents"),
            (dir_file_path, "dir/file contents"),
        ],
    );

    let mut tx = repo.start_transaction();
    let initial_commit = tx
        .repo_mut()
        .new_commit(vec![store.root_commit_id().clone()], initial_tree)
        .write_unwrap();
    let repo = tx.commit("test").block_on()?;

    let rewritten_tree = create_tree(
        &repo,
        &[
            (root_file_path, "file contents"),
            (dir_file_path, "updated dir/file contents"),
        ],
    );

    let mut config = StackedConfig::with_defaults();
    config.add_layer(ConfigLayer::parse(
        ConfigSource::User,
        indoc! {"
                user.name = 'Rewrite User'
                user.email = 'rewrite.user@example.com'
            "},
    )?);
    let rewrite_settings = testutils::user_settings_from_config(config);
    let repo = test_env.load_repo_at_head(&rewrite_settings, test_repo.repo_path());
    let store = repo.store();
    // We have a new store instance, so we need to associate the old tree with the
    // new store instance.
    let (tree_ids, labels) = rewritten_tree.into_tree_ids_and_labels();
    let rewritten_tree = MergedTree::new(store.clone(), tree_ids, labels);
    let initial_commit = store.get_commit(initial_commit.id())?;
    let mut tx = repo.start_transaction();
    let rewritten_commit = tx
        .repo_mut()
        .rewrite_commit(&initial_commit)
        .block_on()
        .set_tree(rewritten_tree)
        .write_unwrap();
    tx.repo_mut().rebase_descendants().block_on()?;
    let repo = tx.commit("test").block_on()?;
    let parents = rewritten_commit.parents().block_on()?;
    assert_eq!(parents, vec![store.root_commit().block_on()]);
    assert_eq!(
        rewritten_commit.store_commit().predecessors,
        [initial_commit.id().clone()]
    );
    assert_eq!(rewritten_commit.author().name, settings.user_name());
    assert_eq!(rewritten_commit.author().email, settings.user_email());
    assert_eq!(
        rewritten_commit.committer().name,
        rewrite_settings.user_name()
    );
    assert_eq!(
        rewritten_commit.committer().email,
        rewrite_settings.user_email()
    );
    assert_eq!(
        diff_paths(
            &store.root_commit().block_on().tree(),
            &rewritten_commit.tree()
        ),
        to_owned_path_vec(&[dir_file_path, root_file_path]),
    );
    assert_eq!(
        diff_paths(&initial_commit.tree(), &rewritten_commit.tree()),
        to_owned_path_vec(&[dir_file_path]),
    );
    assert_matches!(
        repo.operation().predecessors_for_commit(rewritten_commit.id()),
        Some([id]) if id == initial_commit.id()
    );
    assert_matches!(
        repo.operation()
            .predecessors_for_commit(initial_commit.id()),
        None
    );
    Ok(())
}

// An author field with an empty name/email should get filled in on rewrite
#[test_case(TestRepoBackend::Simple ; "simple backend")]
#[test_case(TestRepoBackend::Git ; "git backend")]
fn test_rewrite_update_missing_user(backend: TestRepoBackend) -> TestResult {
    let missing_user_settings =
        testutils::user_settings_from_config(StackedConfig::with_defaults());
    let test_repo = TestRepo::init_with_backend_and_settings(backend, &missing_user_settings);
    let test_env = &test_repo.env;
    let repo = &test_repo.repo;

    let mut tx = repo.start_transaction();
    let initial_commit = tx
        .repo_mut()
        .new_commit(
            vec![repo.store().root_commit_id().clone()],
            repo.store().empty_merged_tree(),
        )
        .write_unwrap();
    assert_eq!(initial_commit.author().name, "");
    assert_eq!(initial_commit.author().email, "");
    assert_eq!(initial_commit.committer().name, "");
    assert_eq!(initial_commit.committer().email, "");
    tx.commit("test").block_on()?;

    let mut config = StackedConfig::with_defaults();
    config.add_layer(ConfigLayer::parse(
        ConfigSource::User,
        indoc! {"
                user.name = 'Configured User'
                user.email = 'configured.user@example.com'
            "},
    )?);
    let settings = testutils::user_settings_from_config(config);
    let repo = test_env.load_repo_at_head(&settings, test_repo.repo_path());
    let initial_commit = repo.store().get_commit(initial_commit.id())?;
    let mut tx = repo.start_transaction();
    let rewritten_commit = tx
        .repo_mut()
        .rewrite_commit(&initial_commit)
        .block_on()
        .write_unwrap();

    assert_eq!(rewritten_commit.author().name, "Configured User");
    assert_eq!(
        rewritten_commit.author().email,
        "configured.user@example.com"
    );
    assert_eq!(rewritten_commit.committer().name, "Configured User");
    assert_eq!(
        rewritten_commit.committer().email,
        "configured.user@example.com"
    );
    Ok(())
}

#[test_case(TestRepoBackend::Simple ; "simple backend")]
#[test_case(TestRepoBackend::Git ; "git backend")]
fn test_rewrite_resets_author_timestamp(backend: TestRepoBackend) -> TestResult {
    let test_repo = TestRepo::init_with_backend(backend);
    let test_env = &test_repo.env;

    // Create discardable commit
    let initial_timestamp = "2001-02-03T04:05:06+07:00";
    let settings =
        testutils::user_settings_from_config(config_with_commit_timestamp(initial_timestamp));
    let repo = test_env.load_repo_at_head(&settings, test_repo.repo_path());
    let mut tx = repo.start_transaction();
    let initial_commit = tx
        .repo_mut()
        .new_commit(
            vec![repo.store().root_commit_id().clone()],
            repo.store().empty_merged_tree(),
        )
        .write_unwrap();
    tx.commit("test").block_on()?;

    let initial_timestamp = time_util::parse_datetime(initial_timestamp)?;
    assert_eq!(initial_commit.author().timestamp, initial_timestamp);
    assert_eq!(initial_commit.committer().timestamp, initial_timestamp);

    // Rewrite discardable commit to no longer be discardable
    let new_timestamp_1 = "2002-03-04T05:06:07+08:00";
    let settings =
        testutils::user_settings_from_config(config_with_commit_timestamp(new_timestamp_1));
    let repo = test_env.load_repo_at_head(&settings, test_repo.repo_path());
    let initial_commit = repo.store().get_commit(initial_commit.id())?;
    let mut tx = repo.start_transaction();
    let rewritten_commit_1 = tx
        .repo_mut()
        .rewrite_commit(&initial_commit)
        .block_on()
        .set_description("No longer discardable")
        .write_unwrap();
    tx.repo_mut().rebase_descendants().block_on()?;
    tx.commit("test").block_on()?;

    let new_timestamp_1 = time_util::parse_datetime(new_timestamp_1)?;
    assert_ne!(new_timestamp_1, initial_timestamp);

    assert_eq!(rewritten_commit_1.author().timestamp, new_timestamp_1);
    assert_eq!(rewritten_commit_1.committer().timestamp, new_timestamp_1);
    assert_eq!(rewritten_commit_1.author(), rewritten_commit_1.committer());

    // Rewrite non-discardable commit
    let new_timestamp_2 = "2003-04-05T06:07:08+09:00";
    let settings =
        testutils::user_settings_from_config(config_with_commit_timestamp(new_timestamp_2));
    let repo = test_env.load_repo_at_head(&settings, test_repo.repo_path());
    let rewritten_commit_1 = repo.store().get_commit(rewritten_commit_1.id())?;
    let mut tx = repo.start_transaction();
    let rewritten_commit_2 = tx
        .repo_mut()
        .rewrite_commit(&rewritten_commit_1)
        .block_on()
        .set_description("New description")
        .write_unwrap();
    tx.repo_mut().rebase_descendants().block_on()?;
    tx.commit("test").block_on()?;

    let new_timestamp_2 = time_util::parse_datetime(new_timestamp_2)?;
    assert_ne!(new_timestamp_2, new_timestamp_1);

    assert_eq!(rewritten_commit_2.author().timestamp, new_timestamp_1);
    assert_eq!(rewritten_commit_2.committer().timestamp, new_timestamp_2);
    Ok(())
}

#[test_case(TestRepoBackend::Simple ; "simple backend")]
#[test_case(TestRepoBackend::Git ; "git backend")]
fn test_rewrite_to_identical_commit(backend: TestRepoBackend) -> TestResult {
    let timestamp = "2001-02-03T04:05:06+07:00";
    let settings = testutils::user_settings_from_config(config_with_commit_timestamp(timestamp));
    let test_repo = TestRepo::init_with_backend_and_settings(backend, &settings);
    let repo = test_repo.repo;
    let store = repo.store();

    let mut tx = repo.start_transaction();
    let commit1 = tx
        .repo_mut()
        .new_commit(
            vec![store.root_commit_id().clone()],
            store.empty_merged_tree(),
        )
        .write_unwrap();
    let repo = tx.commit("test").block_on()?;

    // Create commit identical to the original
    let mut tx = repo.start_transaction();
    let mut builder = tx.repo_mut().rewrite_commit(&commit1).block_on().detach();
    builder.set_predecessors(vec![]);
    // Writing to the store should work
    let commit2 = builder.write_hidden().block_on()?;
    assert_eq!(commit1, commit2);
    // Writing to the repo shouldn't work, which would create cycle in
    // predecessors/parent mappings
    let result = builder.write(tx.repo_mut()).block_on();
    assert_matches!(result, Err(BackendError::Other(_)));
    tx.repo_mut().rebase_descendants().block_on()?;
    tx.commit("test").block_on()?;

    // Create two rewritten commits of the same content and metadata
    let mut tx = repo.start_transaction();
    tx.repo_mut()
        .rewrite_commit(&commit1)
        .block_on()
        .set_description("rewritten")
        .write_unwrap();
    let result = tx
        .repo_mut()
        .rewrite_commit(&commit1)
        .block_on()
        .set_description("rewritten")
        .write()
        .block_on();
    assert_matches!(result, Err(BackendError::Other(_)));
    tx.repo_mut().rebase_descendants().block_on()?;
    tx.commit("test").block_on()?;
    Ok(())
}

#[test_case(TestRepoBackend::Simple ; "simple backend")]
#[test_case(TestRepoBackend::Git ; "git backend")]
fn test_rewrite_to_identical_commit_after_undo(backend: TestRepoBackend) -> TestResult {
    // The commit timestamp is fixed, so redoing a rewrite re-creates the same
    // commit. That also happens in practice if a rewrite is undone and retried
    // within the same second, since the Git backend stores commit timestamps
    // with one-second resolution.
    let timestamp = "2001-02-03T04:05:06+07:00";
    let settings = testutils::user_settings_from_config(config_with_commit_timestamp(timestamp));
    let test_repo = TestRepo::init_with_backend_and_settings(backend, &settings);
    let repo = test_repo.repo;
    let store = repo.store();

    let mut tx = repo.start_transaction();
    let commit1 = tx
        .repo_mut()
        .new_commit(
            vec![store.root_commit_id().clone()],
            store.empty_merged_tree(),
        )
        .write_unwrap();
    let repo = tx.commit("test").block_on()?;
    let base_view = repo.operation().view().block_on()?.store_view().clone();

    let mut tx = repo.start_transaction();
    let rewritten1 = tx
        .repo_mut()
        .rewrite_commit(&commit1)
        .block_on()
        .set_description("rewritten")
        .write_unwrap();
    tx.repo_mut().rebase_descendants().block_on()?;
    let repo = tx.commit("test").block_on()?;

    // Undo the rewrite. The rewritten commit is no longer visible, but it is
    // still known to the index.
    let mut tx = repo.start_transaction();
    tx.repo_mut().set_view(base_view);
    let repo = tx.commit("test").block_on()?;
    assert!(!repo.view().heads().contains(rewritten1.id()));
    assert!(repo.index().has_id(rewritten1.id()).block_on().unwrap());

    // Redoing the rewrite re-creates the same commit. That should be allowed
    // because the operation history already records the same rewrite, so no
    // edge is added to the predecessors graph.
    let mut tx = repo.start_transaction();
    let rewritten2 = tx
        .repo_mut()
        .rewrite_commit(&commit1)
        .block_on()
        .set_description("rewritten")
        .write_unwrap();
    assert_eq!(rewritten2.id(), rewritten1.id());
    tx.repo_mut().rebase_descendants().block_on()?;
    let repo = tx.commit("test").block_on()?;
    assert!(repo.view().heads().contains(rewritten1.id()));
    Ok(())
}

#[test_case(TestRepoBackend::Simple ; "simple backend")]
// #[test_case(TestRepoBackend::Git ; "git backend")]
fn test_commit_builder_descendants(backend: TestRepoBackend) -> TestResult {
    let test_repo = TestRepo::init_with_backend(backend);
    let repo = &test_repo.repo;
    let store = repo.store().clone();

    let mut tx = repo.start_transaction();
    let commit1 = write_random_commit(tx.repo_mut());
    let commit2 = write_random_commit_with_parents(tx.repo_mut(), &[&commit1]);
    let commit3 = write_random_commit_with_parents(tx.repo_mut(), &[&commit2]);
    let repo = tx.commit("test").block_on()?;

    // Test with for_new_commit()
    let mut tx = repo.start_transaction();
    tx.repo_mut()
        .new_commit(
            vec![store.root_commit_id().clone()],
            store.empty_merged_tree(),
        )
        .write_unwrap();
    let rebase_map =
        rebase_descendants_with_options_return_map(tx.repo_mut(), &RebaseOptions::default());
    assert_eq!(rebase_map.len(), 0);

    // Test with for_rewrite_from()
    let mut tx = repo.start_transaction();
    let commit4 = tx
        .repo_mut()
        .rewrite_commit(&commit2)
        .block_on()
        .write_unwrap();
    let rebase_map =
        rebase_descendants_with_options_return_map(tx.repo_mut(), &RebaseOptions::default());
    assert_rebased_onto(tx.repo_mut(), &rebase_map, &commit3, &[commit4.id()]);
    assert_eq!(rebase_map.len(), 1);

    // Test with for_rewrite_from() but new change id
    let mut tx = repo.start_transaction();
    tx.repo_mut()
        .rewrite_commit(&commit2)
        .block_on()
        .clear_rewrite_source()
        .generate_new_change_id()
        .write_unwrap();
    let rebase_map =
        rebase_descendants_with_options_return_map(tx.repo_mut(), &RebaseOptions::default());
    assert!(rebase_map.is_empty());
    Ok(())
}
