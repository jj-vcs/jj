// Copyright 2022 The Jujutsu Authors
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

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
#[cfg(feature = "git")]
use std::collections::HashSet;
use std::env;
use std::ffi::OsString;
use std::fmt;
use std::fmt::Debug;
use std::io;
use std::io::Write as _;
use std::mem;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use bstr::ByteVec as _;
use clap::ArgMatches;
use clap::Command;
use clap::builder::MapValueParser;
use clap::builder::NonEmptyStringValueParser;
use clap::builder::TypedValueParser as _;
use clap::builder::ValueParserFactory;
use clap::error::ContextKind;
use clap::error::ContextValue;
use futures::StreamExt as _;
use futures::TryStreamExt as _;
use futures::future::try_join_all;
use futures::stream;
use indexmap::IndexMap;
use indexmap::IndexSet;
use indoc::indoc;
use indoc::writedoc;
use itertools::Itertools as _;
use jj_frontend::revset_util::default_ignored_remote_name;
use jj_frontend::runner::GitImportExportLock;
use jj_frontend::runner::ReadonlyUserRepo;
use jj_frontend::runner::RebaseReason;
use jj_frontend::runner::RunnerError;
use jj_frontend::runner::RunnerEvent;
use jj_frontend::runner::RunnerEventHandler;
use jj_frontend::runner::RunnerOptions;
use jj_frontend::runner::SnapshotConfig;
use jj_frontend::runner::StaleWorkingCopyError;
use jj_frontend::runner::WorkingCopyNotWritableReason;
use jj_frontend::runner::resolve_head_operation;
use jj_frontend::workspace_env::WorkspaceEnvironment;
use jj_frontend::workspace_env::WorkspaceEnvironmentDiagnostics;
use jj_lib::backend::BackendResult;
use jj_lib::backend::ChangeId;
use jj_lib::backend::CommitId;
use jj_lib::backend::MergedTreeValue;
use jj_lib::backend::TreeValue;
use jj_lib::commit::Commit;
use jj_lib::config::ConfigGetError;
use jj_lib::config::ConfigLayer;
use jj_lib::config::ConfigMigrationRule;
use jj_lib::config::ConfigNamePathBuf;
use jj_lib::config::ConfigSource;
use jj_lib::config::StackedConfig;
use jj_lib::conflicts::ConflictMarkerStyle;
use jj_lib::default_backend_factories::default_backend_factories;
use jj_lib::default_backend_factories::default_working_copy_factories;
use jj_lib::default_backend_factories::default_workspace_loader_factory;
use jj_lib::fileset;
use jj_lib::fileset::FilesetAliasesMap;
use jj_lib::fileset::FilesetDiagnostics;
use jj_lib::fileset::FilesetExpression;
use jj_lib::fileset::FilesetParseContext;
use jj_lib::gitignore::GitIgnoreError;
use jj_lib::gitignore::GitIgnoreFile;
use jj_lib::id_prefix::IdPrefixContext;
use jj_lib::matchers::Matcher;
use jj_lib::matchers::NothingMatcher;
use jj_lib::merge::Diff;
use jj_lib::merged_tree::MergedTree;
use jj_lib::object_id::HexPrefix;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::OpStoreError;
use jj_lib::op_store::OperationId;
use jj_lib::op_store::RefTarget;
use jj_lib::op_walk;
use jj_lib::op_walk::OpsetEvaluationError;
use jj_lib::operation::Operation;
use jj_lib::ref_name::RefName;
use jj_lib::ref_name::RefNameBuf;
use jj_lib::ref_name::WorkspaceName;
use jj_lib::repo::CheckOutCommitError;
use jj_lib::repo::EditCommitError;
use jj_lib::repo::MutableRepo;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo;
use jj_lib::repo::RepoLoader;
use jj_lib::repo_path::RepoPath;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::revset;
use jj_lib::revset::ResolvedRevsetExpression;
use jj_lib::revset::RevsetAliasesMap;
use jj_lib::revset::RevsetDiagnostics;
use jj_lib::revset::RevsetExpression;
use jj_lib::revset::RevsetExtensions;
use jj_lib::revset::RevsetFilterPredicate;
use jj_lib::revset::RevsetFunction;
use jj_lib::revset::RevsetParseContext;
use jj_lib::revset::RevsetStreamExt as _;
use jj_lib::revset::SymbolResolverExtension;
use jj_lib::revset::UserRevsetExpression;
use jj_lib::rewrite::RebaseOptions;
use jj_lib::rewrite::restore_tree;
use jj_lib::settings::HumanByteSize;
use jj_lib::settings::UserSettings;
use jj_lib::store::Store;
use jj_lib::store_factories::StoreFactories;
use jj_lib::store_factories::StoreLoadError;
use jj_lib::store_factories::merge_factories_map;
use jj_lib::str_util::StringExpression;
use jj_lib::str_util::StringMatcher;
use jj_lib::template_parser;
use jj_lib::template_parser::TemplateAliasesMap;
use jj_lib::template_parser::TemplateDiagnostics;
use jj_lib::transaction::Transaction;
use jj_lib::ui_path::RepoPathUiConverter;
use jj_lib::ui_path::UiPathParseError;
use jj_lib::working_copy::CheckoutStats;
use jj_lib::working_copy::LockedWorkingCopy;
use jj_lib::working_copy::SnapshotOptions;
use jj_lib::working_copy::SnapshotProgress;
use jj_lib::working_copy::SnapshotStats;
use jj_lib::working_copy::UntrackedReason;
use jj_lib::working_copy::WorkingCopy;
use jj_lib::working_copy::WorkingCopyFactory;
use jj_lib::workspace;
use jj_lib::workspace::LockedWorkspace;
use jj_lib::workspace::WorkingCopyFactories;
use jj_lib::workspace::WorkingCopyFreshness;
use jj_lib::workspace::Workspace;
use jj_lib::workspace::WorkspaceLoadError;
use jj_lib::workspace::WorkspaceLoader;
use jj_lib::workspace::WorkspaceLoaderFactory;
use jj_lib::workspace::get_working_copy_factory;
use pollster::FutureExt as _;
use tracing::instrument;
use tracing_chrome::ChromeLayerBuilder;
use tracing_subscriber::prelude::*;

use crate::cli_args::GlobalArgs;
use crate::cli_args::command_name;
use crate::cli_args::expand_args;
use crate::cli_args::expand_args_for_completion;
use crate::cli_args::parse_args;
use crate::cli_args::parse_early_args;
use crate::cli_args::to_string_args;
use crate::cli_args::warn_if_args_mismatch;
use crate::command_error::CommandError;
use crate::command_error::handle_command_result;
use crate::command_error::internal_error;
use crate::command_error::internal_error_with_message;
#[cfg(feature = "git")]
use crate::command_error::print_error_sources;
use crate::command_error::print_parse_diagnostics;
use crate::command_error::user_error;
use crate::commit_templater::CommitTemplateLanguage;
use crate::commit_templater::CommitTemplateLanguageExtension;
use crate::config::ConfigEnv;
use crate::config::RawConfig;
use crate::config::config_from_environment;
use crate::config::load_aliases_map;
use crate::description_util::TextEditor;
use crate::diff_util;
use crate::diff_util::DiffFormat;
use crate::diff_util::DiffFormatArgs;
use crate::diff_util::DiffRenderer;
use crate::formatter::FormatRecorder;
use crate::formatter::Formatter;
use crate::formatter::FormatterExt as _;
#[cfg(feature = "git")]
use crate::git_util::GitWorktreeRepoContext;
#[cfg(feature = "git")]
use crate::git_util::discover_git_worktree_paths;
#[cfg(feature = "git")]
use crate::git_util::git_head_resolves;
#[cfg(feature = "git")]
use crate::git_util::git_worktree_paths;
#[cfg(feature = "git")]
use crate::git_util::repair_jj_repo_link;
#[cfg(feature = "git")]
use crate::git_util::unique_workspace_name;
#[cfg(feature = "git")]
use crate::git_util::workspace_abs_path;
#[cfg(feature = "git")]
use crate::git_util::workspace_name_for_path;
use crate::merge_tools::DiffEditor;
use crate::merge_tools::MergeEditor;
use crate::merge_tools::MergeToolConfigError;
use crate::operation_templater::OperationTemplateLanguage;
use crate::operation_templater::OperationTemplateLanguageExtension;
use crate::revset_util;
use crate::revset_util::RevsetExpressionEvaluator;
use crate::revset_util::parse_union_name_patterns;
use crate::template_builder;
use crate::template_builder::TemplateLanguage;
use crate::template_value::TemplateValue;
use crate::templater::TemplateRenderer;
use crate::text_util;
use crate::ui::Ui;

const SHORT_CHANGE_ID_TEMPLATE_TEXT: &str = "format_short_change_id_with_change_offset(self)";

#[derive(Clone)]
struct ChromeTracingFlushGuard {
    _inner: Option<Rc<tracing_chrome::FlushGuard>>,
}

impl Debug for ChromeTracingFlushGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let Self { _inner } = self;
        f.debug_struct("ChromeTracingFlushGuard")
            .finish_non_exhaustive()
    }
}

/// Handle to initialize or change tracing subscription.
#[derive(Clone, Debug)]
pub struct TracingSubscription {
    reload_log_filter: tracing_subscriber::reload::Handle<
        tracing_subscriber::EnvFilter,
        tracing_subscriber::Registry,
    >,
    _chrome_tracing_flush_guard: ChromeTracingFlushGuard,
}

impl TracingSubscription {
    const ENV_VAR_NAME: &str = "JJ_LOG";

    /// Initializes tracing with the default configuration. This should be
    /// called as early as possible.
    pub fn init() -> Self {
        let filter = tracing_subscriber::EnvFilter::builder()
            .with_default_directive(tracing::metadata::LevelFilter::ERROR.into())
            .with_env_var(Self::ENV_VAR_NAME)
            .from_env_lossy();
        let (filter, reload_log_filter) = tracing_subscriber::reload::Layer::new(filter);

        let (chrome_tracing_layer, chrome_tracing_flush_guard) = match std::env::var("JJ_TRACE") {
            Ok(filename) => {
                let filename = if filename.is_empty() {
                    format!(
                        "jj-trace-{}.json",
                        SystemTime::now()
                            .duration_since(SystemTime::UNIX_EPOCH)
                            .unwrap()
                            .as_secs(),
                    )
                } else {
                    filename
                };
                let include_args = std::env::var("JJ_TRACE_INCLUDE_ARGS").is_ok();
                let (layer, guard) = ChromeLayerBuilder::new()
                    .file(filename)
                    .include_args(include_args)
                    .build();
                (
                    Some(layer),
                    ChromeTracingFlushGuard {
                        _inner: Some(Rc::new(guard)),
                    },
                )
            }
            Err(_) => (None, ChromeTracingFlushGuard { _inner: None }),
        };

        tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::Layer::default()
                    .with_writer(std::io::stderr)
                    .with_filter(filter),
            )
            .with(chrome_tracing_layer)
            .init();
        Self {
            reload_log_filter,
            _chrome_tracing_flush_guard: chrome_tracing_flush_guard,
        }
    }

    pub fn enable_debug_logging(&self) -> Result<(), CommandError> {
        self.reload_log_filter
            .modify(|filter| {
                // The default is INFO.
                // Our own crates are allowlisted for DEBUG logging.
                // This ensures that other crates' logging doesn't show up by default.
                *filter = tracing_subscriber::EnvFilter::builder()
                    .with_default_directive(tracing::metadata::LevelFilter::INFO.into())
                    .with_env_var(Self::ENV_VAR_NAME)
                    .from_env_lossy()
                    .add_directive("jj_cli=debug".parse().unwrap())
                    .add_directive("jj_config=debug".parse().unwrap())
                    .add_directive("jj_core=debug".parse().unwrap())
                    .add_directive("jj_default_index=debug".parse().unwrap())
                    .add_directive("jj_dsl=debug".parse().unwrap())
                    .add_directive("jj_frontend=debug".parse().unwrap())
                    .add_directive("jj_git_backend=debug".parse().unwrap())
                    .add_directive("jj_lib=debug".parse().unwrap())
                    .add_directive("jj_local_util=debug".parse().unwrap())
                    .add_directive("jj_local_working_copy=debug".parse().unwrap())
                    .add_directive("jj_simple_stores=debug".parse().unwrap())
                    .add_directive("jj_working_copy=debug".parse().unwrap());
            })
            .map_err(|err| internal_error_with_message("failed to enable debug logging", err))?;
        tracing::info!("debug logging enabled");
        Ok(())
    }
}

#[derive(Clone)]
pub struct CommandHelper {
    data: Rc<CommandHelperData>,
}

struct CommandHelperData {
    app: Command,
    cwd: PathBuf,
    string_args: Vec<String>,
    matches: ArgMatches,
    global_args: GlobalArgs,
    config_env: ConfigEnv,
    config_migrations: Vec<ConfigMigrationRule>,
    raw_config: RawConfig,
    settings: UserSettings,
    revset_extensions: Arc<RevsetExtensions>,
    commit_template_extensions: Vec<Arc<dyn CommitTemplateLanguageExtension>>,
    operation_template_extensions: Vec<Arc<dyn OperationTemplateLanguageExtension>>,
    maybe_workspace_loader: Result<Box<dyn WorkspaceLoader>, CommandError>,
    store_factories: StoreFactories,
    working_copy_factories: WorkingCopyFactories,
    workspace_loader_factory: Box<dyn WorkspaceLoaderFactory>,
}

impl CommandHelper {
    pub fn app(&self) -> &Command {
        &self.data.app
    }

    /// Canonical form of the current working directory path.
    ///
    /// A loaded `Workspace::workspace_root()` also returns a canonical path, so
    /// relative paths can be easily computed from these paths.
    pub fn cwd(&self) -> &Path {
        &self.data.cwd
    }

    pub fn string_args(&self) -> &Vec<String> {
        &self.data.string_args
    }

    pub fn matches(&self) -> &ArgMatches {
        &self.data.matches
    }

    pub fn global_args(&self) -> &GlobalArgs {
        &self.data.global_args
    }

    pub fn config_env(&self) -> &ConfigEnv {
        &self.data.config_env
    }

    /// Unprocessed (or unresolved) configuration data.
    ///
    /// Use this only if the unmodified config data is needed. For example, `jj
    /// config set` should use this to write updated data back to file.
    pub fn raw_config(&self) -> &RawConfig {
        &self.data.raw_config
    }

    /// Settings for the current command and workspace.
    ///
    /// This may be different from the settings for new workspace created by
    /// e.g. `jj git init`. There may be conditional variables and repo config
    /// loaded for the cwd workspace.
    pub fn settings(&self) -> &UserSettings {
        &self.data.settings
    }

    /// Resolves configuration for a new workspace located at the specified path
    /// and using the given commit backend.
    pub fn settings_for_new_workspace(
        &self,
        ui: &Ui,
        workspace_root: &Path,
        commit_backend_name: &str,
    ) -> Result<(UserSettings, ConfigEnv), CommandError> {
        let mut config_env = self.data.config_env.clone();
        let mut raw_config = self.data.raw_config.clone();
        let repo_path = workspace_root.join(".jj").join("repo");
        config_env.reset_repo_path(&repo_path, Some(commit_backend_name.to_owned()));
        config_env.reload_repo_config(ui, &mut raw_config)?;
        config_env.reset_workspace_path(workspace_root);
        config_env.reload_workspace_config(ui, &mut raw_config)?;
        let mut config = config_env.resolve_config(&raw_config)?;
        // No migration messages here, which would usually be emitted before.
        jj_lib::config::migrate(&mut config, &self.data.config_migrations)?;
        Ok((self.data.settings.with_new_config(config)?, config_env))
    }

    /// Loads text editor from the settings.
    pub fn text_editor(&self) -> Result<TextEditor, ConfigGetError> {
        TextEditor::from_settings(self.settings())
    }

    pub fn revset_extensions(&self) -> &Arc<RevsetExtensions> {
        &self.data.revset_extensions
    }

    /// Parses template of the given language into evaluation tree.
    ///
    /// This function also loads template aliases from the settings. Use
    /// `WorkspaceCommandHelper::parse_template()` if you've already
    /// instantiated the workspace helper.
    pub fn parse_template<'a, C, L>(
        &self,
        ui: &Ui,
        language: &L,
        template_text: &str,
    ) -> Result<TemplateRenderer<'a, C>, CommandError>
    where
        C: Clone + TemplateValue,
        L: TemplateLanguage<'a> + ?Sized,
    {
        let mut diagnostics = TemplateDiagnostics::new();
        let aliases = load_template_aliases(ui, self.settings().config())?;
        let template =
            template_builder::parse(language, &mut diagnostics, template_text, &aliases)?;
        print_parse_diagnostics(ui, "In template expression", &diagnostics)?;
        Ok(template)
    }

    /// Options for the [`WorkspaceCommandHelper`] derived from the global
    /// arguments.
    pub fn runner_options(&self) -> RunnerOptions {
        let global_args = self.global_args();
        RunnerOptions {
            ignore_working_copy: global_args.ignore_working_copy,
            integrate_operation: !global_args.no_integrate_operation,
            ignore_immutable: global_args.ignore_immutable,
            transaction_attributes: command_args_to_transaction_attribute(self.string_args()),
        }
    }

    pub fn workspace_loader(&self) -> Result<&dyn WorkspaceLoader, CommandError> {
        self.data
            .maybe_workspace_loader
            .as_deref()
            .map_err(Clone::clone)
    }

    fn new_workspace_loader_at(
        &self,
        workspace_root: &Path,
    ) -> Result<Box<dyn WorkspaceLoader>, CommandError> {
        self.data
            .workspace_loader_factory
            .create(workspace_root)
            .map_err(|err| map_workspace_load_error(err, None))
    }

    /// Loads workspace and repo, then snapshots the working copy if allowed.
    #[instrument(skip(self, ui))]
    pub async fn workspace_helper(&self, ui: &Ui) -> Result<WorkspaceCommandHelper, CommandError> {
        let (workspace_command, stats, _) = self.workspace_helper_with_stats(ui).await?;
        print_snapshot_stats(ui, &stats, workspace_command.env().path_converter())?;
        Ok(workspace_command)
    }

    /// Loads workspace and repo, then snapshots the working copy if allowed.
    /// Returns [`SnapshotStats`] and a bool indicating if a snapshot was taken.
    ///
    /// Note that unless you have a good reason not to do so, you should always
    /// call [`print_snapshot_stats`] with the [`SnapshotStats`] returned by
    /// this function to present possible untracked files to the user.
    #[instrument(skip(self, ui))]
    pub async fn workspace_helper_with_stats(
        &self,
        ui: &Ui,
    ) -> Result<(WorkspaceCommandHelper, SnapshotStats, bool), CommandError> {
        let auto_sync = self.settings().get_bool("git.auto-sync-worktrees")?;
        let (workspace_command, git_import_export_lock) = loop {
            let workspace = if auto_sync {
                self.load_workspace_or_auto_init_git_worktree(ui).await?
            } else {
                self.load_workspace()?
            };
            let env = self.workspace_environment(ui, &workspace)?;
            // Acquire the lock to ensure that the loaded repo points to the head
            // operation whose refs should be synchronized with the Git repo. This
            // prevents races with other processes during Git HEAD and refs
            // import/export.
            let git_import_export_lock = self
                .is_working_copy_writable()
                .then(|| env.base.lock_git_import_export(&workspace))
                .transpose()?;
            let workspace_command = self.load_from_workspace(ui, workspace, env).await?;
            if auto_sync && workspace_command.ensure_current_workspace_git_worktree(ui)? {
                continue;
            }
            break (workspace_command, git_import_export_lock);
        };
        let mut workspace_command = workspace_command;
        let old_repo = workspace_command.repo().clone();
        if auto_sync && self.is_working_copy_writable() {
            workspace_command.forget_removed_git_worktrees(ui).await?;
        }
        let Some(git_import_export_lock) = git_import_export_lock else {
            let changed = old_repo.op_id() != workspace_command.repo().op_id();
            return Ok((workspace_command, SnapshotStats::default(), changed));
        };

        let snapshot_config = workspace_command.load_snapshot_config(ui)?;
        let (workspace_command, stats) = match workspace_command
            .snapshot_impl(ui, &snapshot_config, &git_import_export_lock)
            .await
        {
            Ok(stats) => (workspace_command, stats),
            Err(err @ RunnerError::StaleWorkingCopy(_)) => {
                // Recovery may merge concurrent operations, which --at-op=@ forbids.
                let auto_update_stale = self.settings().get_bool("snapshot.auto-update-stale")?
                    && self.data.global_args.at_operation.is_none();
                if !auto_update_stale {
                    return Err(err.into());
                }

                // We detected the working copy was stale and the client is configured to
                // auto-update-stale, so let's do that now. We need to do it up here, not at a
                // lower level (e.g. inside snapshot_working_copy()) to avoid recursive locking
                // of the working copy.
                let WorkspaceCommandHelper {
                    runner: WorkspaceOperationRunner { workspace, .. },
                    env,
                    ..
                } = workspace_command;
                self.recover_stale_working_copy_impl(ui, workspace, env, &git_import_export_lock)
                    .await?
            }
            Err(err) => return Err(err.into()),
        };

        let changed = old_repo.op_id() != workspace_command.repo().op_id();
        Ok((workspace_command, stats, changed))
    }

    /// Loads workspace and repo, but never snapshots the working copy. Most
    /// commands should use `workspace_helper()` instead.
    #[instrument(skip(self, ui))]
    pub async fn workspace_helper_no_snapshot(
        &self,
        ui: &Ui,
    ) -> Result<WorkspaceCommandHelper, CommandError> {
        let auto_sync = self.settings().get_bool("git.auto-sync-worktrees")?;
        let mut workspace_command = loop {
            let workspace = if auto_sync {
                self.load_workspace_or_auto_init_git_worktree(ui).await?
            } else {
                self.load_workspace()?
            };
            let env = self.workspace_environment(ui, &workspace)?;
            let workspace_command = self.load_from_workspace(ui, workspace, env).await?;
            if auto_sync && workspace_command.ensure_current_workspace_git_worktree(ui)? {
                continue;
            }
            break workspace_command;
        };
        if auto_sync && self.is_working_copy_writable() {
            workspace_command.forget_removed_git_worktrees(ui).await?;
        }
        Ok(workspace_command)
    }

    pub async fn load_workspace_or_auto_init_git_worktree(
        &self,
        ui: &Ui,
    ) -> Result<Workspace, CommandError> {
        match self.load_workspace() {
            Ok(workspace) => Ok(workspace),
            Err(err) => {
                if self.data.global_args.repository.is_none()
                    && let Some(workspace) = self.auto_init_git_worktree_workspace(ui).await?
                {
                    return Ok(workspace);
                }
                Err(err)
            }
        }
    }

    #[cfg(feature = "git")]
    async fn auto_init_git_worktree_workspace(
        &self,
        ui: &Ui,
    ) -> Result<Option<Workspace>, CommandError> {
        let Some(git_paths) = discover_git_worktree_paths(self.cwd())? else {
            return Ok(None);
        };
        let main_workspace_root = match git_paths.common_git_dir.parent() {
            Some(path) if path.join(".jj").is_dir() => path,
            _ => return Ok(None),
        };
        let main_workspace = self.load_workspace_at(main_workspace_root, self.settings())?;
        let main_loader = self.new_workspace_loader_at(main_workspace_root)?;
        let working_copy_factory =
            get_working_copy_factory(main_loader.as_ref(), &self.data.working_copy_factories)
                .map_err(|err| {
                    map_workspace_load_error(WorkspaceLoadError::StoreLoadError(err), None)
                })?;
        let repo = main_workspace
            .repo_loader()
            .load_at_head(Some(main_workspace.workspace_name()))
            .await?;
        let workspace_store = repo.loader().workspace_store();
        if git_paths.worktree_root.join(".jj").is_dir() {
            repair_jj_repo_link(&git_paths.worktree_root, main_workspace.repo_path())?;
            let workspace = self.load_workspace_at(&git_paths.worktree_root, self.settings())?;
            if workspace.repo_path() == main_workspace.repo_path()
                && repo
                    .view()
                    .get_wc_commit_id(workspace.workspace_name())
                    .is_some()
            {
                workspace_store.add(workspace.workspace_name(), workspace.workspace_root())?;
                writeln!(
                    ui.status(),
                    "Repaired jj workspace at \"{}\".",
                    git_paths.worktree_root.display()
                )?;
                return Ok(Some(workspace));
            }
            return Ok(None);
        }
        if workspace_name_for_path(
            &repo,
            main_workspace.repo_path(),
            workspace_store.as_ref(),
            &git_paths.worktree_root,
        )?
        .is_some()
        {
            return Ok(None);
        }
        let workspace_name = unique_workspace_name(&repo, &git_paths.worktree_root)?;
        let (workspace, _repo) = Workspace::init_workspace_with_existing_repo(
            &git_paths.worktree_root,
            main_workspace.repo_path(),
            &repo,
            working_copy_factory,
            workspace_name,
            Some(main_workspace.workspace_name()),
        )
        .await?;
        writeln!(
            ui.status(),
            "Created jj workspace for Git worktree at \"{}\".",
            git_paths.worktree_root.display()
        )?;
        Ok(Some(workspace))
    }

    #[cfg(not(feature = "git"))]
    async fn auto_init_git_worktree_workspace(
        &self,
        _ui: &Ui,
    ) -> Result<Option<Workspace>, CommandError> {
        Ok(None)
    }

    pub async fn load_from_workspace(
        &self,
        ui: &Ui,
        workspace: Workspace,
        mut env: WorkspaceCommandEnvironment,
    ) -> Result<WorkspaceCommandHelper, CommandError> {
        let Some(op_str) = &self.data.global_args.at_operation else {
            return self.load_at_head_from_workspace(ui, workspace, env).await;
        };
        let options = self.runner_options();
        let mut event_handler = UiRunnerEventHandler { ui };
        let op = op_walk::resolve_op_for_load(workspace.repo_loader(), op_str).await?;
        let repo = workspace.load_at(&op).await?;
        let may_snapshot_working_copy = self.is_working_copy_writable();
        let runner = WorkspaceOperationRunner::load_at(
            &mut event_handler,
            workspace,
            repo,
            env.base.clone(),
            options,
            may_snapshot_working_copy,
        )
        .await?;
        // The runner may have updated the environment.
        env.base = runner.env().clone();
        WorkspaceCommandHelper::new(ui, runner, env)
    }

    /// Loads the repo at the head operation, ignoring `--at-op`.
    async fn load_at_head_from_workspace(
        &self,
        ui: &Ui,
        workspace: Workspace,
        mut env: WorkspaceCommandEnvironment,
    ) -> Result<WorkspaceCommandHelper, CommandError> {
        let options = self.runner_options();
        let mut event_handler = UiRunnerEventHandler { ui };
        let runner = WorkspaceOperationRunner::load_at_head(
            &mut event_handler,
            workspace,
            env.base.clone(),
            options,
        )
        .await?;
        // The runner may have updated the environment.
        env.base = runner.env().clone();
        WorkspaceCommandHelper::new(ui, runner, env)
    }

    pub fn get_working_copy_factory(&self) -> Result<&dyn WorkingCopyFactory, CommandError> {
        self.working_copy_factory_from_loader(
            self.workspace_loader()?,
            self.data.global_args.repository.as_deref(),
        )
    }

    pub fn get_working_copy_factory_at(
        &self,
        workspace_root: &Path,
    ) -> Result<&dyn WorkingCopyFactory, CommandError> {
        self.working_copy_factory_from_loader(
            self.new_workspace_loader_at(workspace_root)?.as_ref(),
            None,
        )
    }

    fn working_copy_factory_from_loader(
        &self,
        loader: &dyn WorkspaceLoader,
        user_wc_path: Option<&str>,
    ) -> Result<&dyn WorkingCopyFactory, CommandError> {
        // We convert StoreLoadError -> WorkspaceLoadError -> CommandError
        let factory: Result<_, WorkspaceLoadError> =
            get_working_copy_factory(loader, &self.data.working_copy_factories)
                .map_err(|e| e.into());
        factory.map_err(|err| map_workspace_load_error(err, user_wc_path))
    }

    /// Loads workspace for the current command.
    #[instrument(skip_all)]
    pub fn load_workspace(&self) -> Result<Workspace, CommandError> {
        let loader = self.workspace_loader()?;
        loader
            .load(
                &self.data.settings,
                &self.data.store_factories,
                &self.data.working_copy_factories,
            )
            .map_err(|err| {
                map_workspace_load_error(err, self.data.global_args.repository.as_deref())
            })
    }

    /// Loads workspace located at the specified path.
    #[instrument(skip(self, settings))]
    pub fn load_workspace_at(
        &self,
        workspace_root: &Path,
        settings: &UserSettings,
    ) -> Result<Workspace, CommandError> {
        let loader = self.new_workspace_loader_at(workspace_root)?;
        loader
            .load(
                settings,
                &self.data.store_factories,
                &self.data.working_copy_factories,
            )
            .map_err(|err| map_workspace_load_error(err, None))
    }

    /// Callers must reject `--at-op` before calling this function, since
    /// recovery cannot preserve the requested operation.
    ///
    /// Note that unless you have a good reason not to do so, you should always
    /// call [`print_snapshot_stats`] with the [`SnapshotStats`] returned by
    /// this function to present possible untracked files to the user.
    pub async fn recover_stale_working_copy(
        &self,
        ui: &Ui,
    ) -> Result<(WorkspaceCommandHelper, SnapshotStats), CommandError> {
        // Recovery updates the working copy, so check that it's writable before
        // snapshotting or loading the repo.
        let global_args = &self.data.global_args;
        let not_writable_reason = if global_args.ignore_working_copy {
            Some(WorkingCopyNotWritableReason::IgnoringWorkingCopy)
        } else if global_args.no_integrate_operation {
            Some(WorkingCopyNotWritableReason::NotIntegratingOperations)
        } else if !self.is_at_head_operation() {
            Some(WorkingCopyNotWritableReason::NotAtHeadOperation)
        } else {
            None
        };
        if let Some(reason) = not_writable_reason {
            return Err(RunnerError::WorkingCopyNotWritable(reason).into());
        }
        let workspace = self.load_workspace()?;
        let env = self.workspace_environment(ui, &workspace)?;
        let git_import_export_lock = env.base.lock_git_import_export(&workspace)?;
        // Load at head first so the `trunk()` fallback is applied and summary
        // templates are validated before modifying the working copy.
        let env = self.load_from_workspace(ui, workspace, env).await?.env;
        let workspace = self.load_workspace()?;
        self.recover_stale_working_copy_impl(ui, workspace, env, &git_import_export_lock)
            .await
    }

    async fn recover_stale_working_copy_impl(
        &self,
        ui: &Ui,
        workspace: Workspace,
        env: WorkspaceCommandEnvironment,
        git_import_export_lock: &GitImportExportLock,
    ) -> Result<(WorkspaceCommandHelper, SnapshotStats), CommandError> {
        let op_id = workspace.working_copy().operation_id();
        match workspace.repo_loader().load_operation(op_id).await {
            Ok(op) => {
                // self.for_workable_repo(), but reuse loaded env.
                let repo = workspace.load_at(&op).await?;
                let options = self.runner_options();
                let may_snapshot_working_copy = !options.ignore_working_copy;
                let runner = WorkspaceOperationRunner::new(
                    workspace,
                    repo,
                    env.base.clone(),
                    options,
                    may_snapshot_working_copy,
                );
                let mut workspace_command = WorkspaceCommandHelper::new(ui, runner, env)?;
                workspace_command.check_working_copy_writable()?;
                let snapshot_config = workspace_command.load_snapshot_config(ui)?;

                // Snapshot the current working copy on top of the last known working-copy
                // operation, then merge the divergent operations. The wc_commit_id of the
                // merged repo wouldn't change because the old one wins, but it's probably
                // fine if we picked the new wc_commit_id.
                let stale_stats = workspace_command
                    .snapshot_working_copy(ui, &snapshot_config, git_import_export_lock)
                    .await?;

                let stale_wc_commit = workspace_command.get_wc_commit().await?.unwrap();

                let WorkspaceCommandHelper {
                    runner: WorkspaceOperationRunner { workspace, .. },
                    env,
                    ..
                } = workspace_command;
                let mut workspace_command =
                    self.load_at_head_from_workspace(ui, workspace, env).await?;
                let repo = workspace_command.runner.user_repo.repo();
                let desired_wc_commit = workspace_command
                    .runner
                    .prepare_working_copy_mutation()
                    .await?;
                let mut locked_ws = workspace_command
                    .runner
                    .workspace
                    .start_working_copy_mutation()
                    .await?;
                match WorkingCopyFreshness::check_stale(
                    locked_ws.locked_wc(),
                    &desired_wc_commit,
                    repo,
                )
                .await?
                {
                    WorkingCopyFreshness::Fresh | WorkingCopyFreshness::Updated(_) => {
                        drop(locked_ws);
                        writeln!(
                            ui.status(),
                            "Attempted recovery, but the working copy is not stale."
                        )?;
                    }
                    WorkingCopyFreshness::WorkingCopyStale
                    | WorkingCopyFreshness::SiblingOperation => {
                        // Reset Git HEAD first if the repo is colocated
                        #[cfg(feature = "git")]
                        if workspace_command.env.base.working_copy_shared_with_git()
                            && workspace_command.runner.options.integrate_operation
                        {
                            let workspace_name = workspace_command.env.workspace_name();
                            let workspace_root = workspace_command.env.workspace_root();
                            let mut tx = workspace_command
                                .runner
                                .options
                                .start_transaction(repo, workspace_name);
                            let mut event_handler =
                                CliRunnerEventHandler::new(ui, &workspace_command.env);
                            try_reset_git_head(
                                &mut event_handler,
                                tx.repo_mut(),
                                workspace_name,
                                workspace_root,
                                (Some(&stale_wc_commit), &desired_wc_commit),
                                git_import_export_lock,
                            )
                            .await?;
                            if tx.repo_mut().has_changes().await? {
                                let repo = workspace_command
                                    .runner
                                    .options
                                    .maybe_commit_transaction(tx, "reset git head")
                                    .await?;
                                workspace_command.runner.user_repo = ReadonlyUserRepo::new(
                                    repo,
                                    workspace_command.runner.env.new_id_prefix_context(),
                                );
                            }
                        }

                        let stats = update_stale_working_copy(
                            locked_ws,
                            workspace_command.runner.user_repo.repo().op_id().clone(),
                            &stale_wc_commit,
                            &desired_wc_commit,
                        )
                        .await?;
                        workspace_command
                            .print_updated_working_copy_stats(
                                ui,
                                Some(&stale_wc_commit),
                                &desired_wc_commit,
                                &stats,
                            )
                            .await?;
                        writeln!(
                            ui.status(),
                            "Updated working copy to fresh commit {}",
                            short_commit_hash(desired_wc_commit.id())
                        )?;
                    }
                }

                // There may be Git refs to import, so snapshot again. Git HEAD
                // will also be imported if it was updated after the working
                // copy became stale. The result wouldn't be ideal, but there
                // should be no data loss at least.
                let fresh_stats = workspace_command
                    .snapshot_impl(ui, &snapshot_config, git_import_export_lock)
                    .await?;
                let merged_stats = {
                    let SnapshotStats {
                        mut untracked_paths,
                        mut invalid_utf8_paths,
                    } = stale_stats;
                    untracked_paths.extend(fresh_stats.untracked_paths);
                    invalid_utf8_paths.extend(fresh_stats.invalid_utf8_paths);
                    SnapshotStats {
                        untracked_paths,
                        invalid_utf8_paths,
                    }
                };
                Ok((workspace_command, merged_stats))
            }
            Err(e @ OpStoreError::ObjectNotFound { .. }) => {
                writeln!(
                    ui.status(),
                    "Failed to read working copy's current operation; attempting recovery. Error \
                     message from read attempt: {e}"
                )?;

                let mut workspace_command =
                    self.load_at_head_from_workspace(ui, workspace, env).await?;
                let snapshot_config = workspace_command.load_snapshot_config(ui)?;
                let stats = workspace_command
                    .create_and_check_out_recovery_commit(
                        ui,
                        &snapshot_config,
                        git_import_export_lock,
                    )
                    .await?;
                Ok((workspace_command, stats))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Loads command environment for the given `workspace`.
    pub fn workspace_environment(
        &self,
        ui: &Ui,
        workspace: &Workspace,
    ) -> Result<WorkspaceCommandEnvironment, CommandError> {
        WorkspaceCommandEnvironment::new(ui, self, workspace)
    }

    /// Returns true if the working copy to be loaded is writable, and therefore
    /// should usually be snapshotted.
    pub fn is_working_copy_writable(&self) -> bool {
        self.is_at_head_operation() && !self.data.global_args.ignore_working_copy
    }

    /// Returns true if the current operation is considered to be the head.
    pub fn is_at_head_operation(&self) -> bool {
        // TODO: should we accept --at-op=<head_id> as the head op? or should we
        // make --at-op=@ imply --ignore-working-copy (i.e. not at the head.)
        matches!(
            self.data.global_args.at_operation.as_deref(),
            None | Some("@")
        )
    }

    /// Resolves the current operation from the command-line argument.
    ///
    /// If no `--at-operation` is specified, the head operations will be
    /// loaded. If there are multiple heads, they'll be merged.
    #[instrument(skip_all)]
    pub fn resolve_operation(
        &self,
        ui: &Ui,
        repo_loader: &RepoLoader,
        workspace_name: &WorkspaceName,
    ) -> Result<Operation, CommandError> {
        if let Some(op_str) = &self.data.global_args.at_operation {
            Ok(op_walk::resolve_op_for_load(repo_loader, op_str).block_on()?)
        } else {
            let mut event_handler = UiRunnerEventHandler { ui };
            let options = self.runner_options();
            Ok(
                resolve_head_operation(&mut event_handler, repo_loader, workspace_name, &options)
                    .block_on()?,
            )
        }
    }

    /// Creates helper for the repo whose view is supposed to be in sync with
    /// the working copy. If `--ignore-working-copy` is not specified, the
    /// returned helper will attempt to update the working copy.
    #[instrument(skip_all)]
    pub fn for_workable_repo(
        &self,
        ui: &Ui,
        workspace: Workspace,
        repo: Arc<ReadonlyRepo>,
    ) -> Result<WorkspaceCommandHelper, CommandError> {
        let env = self.workspace_environment(ui, &workspace)?;
        // No is_at_head_operation() check here because the repo isn't loaded at
        // the specified operation.
        let options = self.runner_options();
        let may_snapshot_working_copy = !options.ignore_working_copy;
        let runner = WorkspaceOperationRunner::new(
            workspace,
            repo,
            env.base.clone(),
            options,
            may_snapshot_working_copy,
        );
        WorkspaceCommandHelper::new(ui, runner, env)
    }
}

/// If `operations` is empty returns the root operation, if it contains a single
/// entry returns that entry, otherwise merges the operations into a single
/// operation. If `ui` is set, reports the number of rebased descendants.
pub async fn merge_operations(
    ui: Option<&Ui>,
    repo_loader: &RepoLoader,
    operations: Vec<Operation>,
    workspace_name: Option<&WorkspaceName>,
    transaction_description: Option<&str>,
    command_args: &[String],
) -> Result<Operation, CommandError> {
    let transaction_attributes = command_args_to_transaction_attribute(command_args);
    let (merged_repo, num_rebased) = repo_loader
        .merge_operations(
            operations,
            workspace_name,
            transaction_description,
            transaction_attributes,
        )
        .await?;
    if let Some(ui) = ui
        && num_rebased > 0
    {
        writeln!(
            ui.status(),
            "Rebased {num_rebased} descendant commits onto commits rewritten by other operation.",
        )?;
    }
    Ok(merged_repo.operation().clone())
}

/// A advanceable bookmark to satisfy the "advance-bookmarks" feature.
///
/// This is a helper for `WorkspaceCommandTransaction`. It provides a
/// type-safe way to separate the work of checking whether a bookmark
/// can be advanced and actually advancing it. Advancing the bookmark
/// never fails, but can't be done until the new `CommitId` is
/// available. Splitting the work in this way also allows us to
/// identify eligible bookmarks without actually moving them and
/// return config errors to the user early.
pub struct AdvanceableBookmark {
    name: RefNameBuf,
    old_commit_id: CommitId,
}

/// Parses advance-bookmarks settings into matcher.
///
/// Settings are configured in the jj config.toml as lists of string matcher
/// expressions for enabled and disabled bookmarks. Example:
/// ```toml
/// [experimental-advance-branches]
/// # Enable the feature for all branches except "main".
/// enabled-branches = ["*"]
/// disabled-branches = ["main"]
/// ```
fn load_advance_bookmarks_matcher(
    ui: &Ui,
    settings: &UserSettings,
) -> Result<Option<StringMatcher>, CommandError> {
    let get_setting = |setting_key: &str| -> Result<Vec<String>, _> {
        let name = ConfigNamePathBuf::from_iter(["experimental-advance-branches", setting_key]);
        settings.get(&name)
    };
    // TODO: When we stabilize this feature, enabled/disabled patterns can be
    // combined into a single matcher expression.
    let enabled_names = get_setting("enabled-branches")?;
    let disabled_names = get_setting("disabled-branches")?;
    let enabled_expr = parse_union_name_patterns(ui, &enabled_names)?;
    let disabled_expr = parse_union_name_patterns(ui, &disabled_names)?;
    if enabled_names.is_empty() {
        Ok(None)
    } else {
        let expr = enabled_expr.intersection(disabled_expr.negated());
        Ok(Some(expr.to_matcher()))
    }
}

fn print_workspace_environment_diagnostics(
    ui: &Ui,
    diagnostics: &WorkspaceEnvironmentDiagnostics,
) -> io::Result<()> {
    let WorkspaceEnvironmentDiagnostics {
        immutable_heads,
        short_prefixes,
    } = diagnostics;
    print_parse_diagnostics(ui, "In `revset-aliases.immutable_heads()`", immutable_heads)?;
    print_parse_diagnostics(ui, "In `revsets.short-prefixes`", short_prefixes)?;
    Ok(())
}

/// [`WorkspaceEnvironment`] plus CLI-specific configuration such as templates.
pub struct WorkspaceCommandEnvironment {
    base: Arc<WorkspaceEnvironment>,
    command: CommandHelper,
    template_aliases_map: TemplateAliasesMap,
    // TODO: Parsed template can be cached if it doesn't capture 'repo lifetime
    commit_summary_template_text: String,
    op_summary_template_text: String,
}

impl WorkspaceCommandEnvironment {
    #[instrument(skip_all)]
    fn new(ui: &Ui, command: &CommandHelper, workspace: &Workspace) -> Result<Self, CommandError> {
        let settings = workspace.settings();
        let fileset_aliases_map = load_fileset_aliases(ui, settings.config())?;
        let revset_aliases_map = load_revset_aliases(ui, settings.config())?;
        let template_aliases_map = load_template_aliases(ui, settings.config())?;
        let commit_summary_template_text = settings.get_string("templates.commit_summary")?;
        let op_summary_template_text = settings.get_string("templates.op_summary")?;
        let mut diagnostics = WorkspaceEnvironmentDiagnostics::new();
        let result = WorkspaceEnvironment::new(
            &mut diagnostics,
            workspace,
            command.cwd(),
            command.revset_extensions().clone(),
            fileset_aliases_map,
            revset_aliases_map,
        );
        print_workspace_environment_diagnostics(ui, &diagnostics)?;
        let base = result?;
        Ok(Self {
            base: Arc::new(base),
            command: command.clone(),
            template_aliases_map,
            commit_summary_template_text,
            op_summary_template_text,
        })
    }

    pub(crate) fn path_converter(&self) -> &RepoPathUiConverter {
        self.base.path_converter()
    }

    pub(crate) fn cwd(&self) -> &Path {
        self.base.cwd()
    }

    pub fn workspace_root(&self) -> &Path {
        self.base.workspace_root()
    }

    pub fn workspace_name(&self) -> &WorkspaceName {
        self.base.workspace_name()
    }

    /// Parsing context for fileset expressions specified by command arguments.
    pub(crate) fn fileset_parse_context(&self) -> FilesetParseContext<'_> {
        self.base.fileset_parse_context()
    }

    /// Parsing context for fileset expressions loaded from config files.
    pub(crate) fn fileset_parse_context_for_config(&self) -> FilesetParseContext<'_> {
        self.base.fileset_parse_context_for_config()
    }

    pub(crate) fn revset_parse_context(&self) -> RevsetParseContext<'_> {
        self.base.revset_parse_context()
    }

    /// Creates fresh new context which manages cache of short commit/change ID
    /// prefixes. New context should be created per repo view (or operation.)
    pub fn new_id_prefix_context(&self) -> IdPrefixContext {
        self.base.new_id_prefix_context()
    }

    /// User-configured expression defining the immutable set.
    pub fn immutable_expression(&self) -> Arc<UserRevsetExpression> {
        self.base.immutable_expression()
    }

    /// User-configured expression defining the heads of the immutable set.
    pub fn immutable_heads_expression(&self) -> &Arc<UserRevsetExpression> {
        self.base.immutable_heads_expression()
    }

    /// User-configured conflict marker style for materializing conflicts
    pub fn conflict_marker_style(&self) -> ConflictMarkerStyle {
        self.base.conflict_marker_style()
    }

    pub fn auto_tracking_matcher(&self, ui: &Ui) -> Result<Box<dyn Matcher>, CommandError> {
        let mut diagnostics = FilesetDiagnostics::new();
        let pattern = self.base.settings().get_string("snapshot.auto-track")?;
        let context = self.fileset_parse_context_for_config();
        let expression = fileset::parse(&mut diagnostics, &pattern, &context)?;
        print_parse_diagnostics(ui, "In `snapshot.auto-track`", &diagnostics)?;
        Ok(expression.to_matcher())
    }

    pub fn snapshot_options_with_start_tracking_matcher<'a>(
        &self,
        store: &Store,
        start_tracking_matcher: &'a dyn Matcher,
    ) -> Result<SnapshotOptions<'a>, CommandError> {
        Ok(SnapshotOptions {
            base_ignores: self.base_ignores(store)?,
            progress: None,
            start_tracking_matcher,
            force_tracking_matcher: &NothingMatcher,
            max_new_file_size: self.max_new_file_size()?,
        })
    }

    /// Size limit for new files to be tracked by snapshots, from
    /// `snapshot.max-new-file-size`.
    pub fn max_new_file_size(&self) -> Result<u64, ConfigGetError> {
        let HumanByteSize(max_new_file_size) = self
            .base
            .settings()
            .get_value_with("snapshot.max-new-file-size", TryInto::try_into)?;
        if max_new_file_size == 0 {
            Ok(u64::MAX)
        } else {
            Ok(max_new_file_size)
        }
    }

    #[cfg(not(feature = "git"))]
    pub fn base_ignores(&self, _store: &Store) -> Result<Arc<GitIgnoreFile>, GitIgnoreError> {
        Ok(GitIgnoreFile::empty())
    }

    #[cfg(feature = "git")]
    #[instrument(skip_all)]
    pub fn base_ignores(&self, store: &Store) -> Result<Arc<GitIgnoreFile>, GitIgnoreError> {
        let get_excludes_file_path = |config: &gix::config::File| -> Option<PathBuf> {
            // TODO: maybe use path() and interpolate(), which can process non-utf-8
            // path on Unix.
            if let Some(value) = config.string("core.excludesFile") {
                let home_dir = self.command.config_env().home_dir();
                let path = str::from_utf8(&value)
                    .ok()
                    .map(|value| jj_lib::file_util::expand_home_path(value, home_dir))?;
                // The configured path is usually absolute, but if it's relative,
                // the "git" command would read the file at the work-tree directory.
                Some(self.workspace_root().join(path))
            } else {
                xdg_config_home().map(|x| x.join("git").join("ignore"))
            }
        };

        fn xdg_config_home() -> Option<PathBuf> {
            if let Ok(x) = std::env::var("XDG_CONFIG_HOME")
                && !x.is_empty()
            {
                return Some(PathBuf::from(x));
            }
            etcetera::home_dir().ok().map(|home| home.join(".config"))
        }

        let mut git_ignores = GitIgnoreFile::empty();
        if let Ok(git_backend) = jj_lib::git::get_git_backend(store) {
            let git_repo = git_backend.git_repo();
            if let Some(excludes_file_path) = get_excludes_file_path(&git_repo.config_snapshot()) {
                git_ignores = git_ignores.chain_with_file(RepoPath::root(), excludes_file_path)?;
            }
            git_ignores = git_ignores.chain_with_file(
                RepoPath::root(),
                git_backend.git_repo_path().join("info").join("exclude"),
            )?;
        } else if let Ok(git_config) = gix::config::File::from_globals()
            && let Some(excludes_file_path) = get_excludes_file_path(&git_config)
        {
            git_ignores = git_ignores.chain_with_file(RepoPath::root(), excludes_file_path)?;
        }
        Ok(git_ignores)
    }

    pub fn template_aliases_map(&self) -> &TemplateAliasesMap {
        &self.template_aliases_map
    }

    /// Parses template that is validated by `WorkspaceCommandHelper::new()`.
    fn reparse_valid_template<'a, C, L>(
        &self,
        language: &L,
        template_text: &str,
    ) -> TemplateRenderer<'a, C>
    where
        C: Clone + TemplateValue,
        L: TemplateLanguage<'a> + ?Sized,
    {
        template_builder::parse(
            language,
            &mut TemplateDiagnostics::new(),
            template_text,
            &self.template_aliases_map,
        )
        .expect("parse error should be confined by WorkspaceCommandHelper::new()")
    }

    /// Parses template of the given language into evaluation tree.
    pub fn parse_template<'a, C, L>(
        &self,
        ui: &Ui,
        language: &L,
        template_text: &str,
    ) -> Result<TemplateRenderer<'a, C>, CommandError>
    where
        C: Clone + TemplateValue,
        L: TemplateLanguage<'a> + ?Sized,
    {
        let mut diagnostics = TemplateDiagnostics::new();
        let template = template_builder::parse(
            language,
            &mut diagnostics,
            template_text,
            &self.template_aliases_map,
        )?;
        print_parse_diagnostics(ui, "In template expression", &diagnostics)?;
        Ok(template)
    }

    /// Creates commit template language environment for this workspace and the
    /// given `repo`.
    pub fn commit_template_language<'a>(
        &'a self,
        repo: &'a dyn Repo,
        id_prefix_context: &'a IdPrefixContext,
    ) -> CommitTemplateLanguage<'a> {
        CommitTemplateLanguage::new(
            repo,
            self.path_converter(),
            self.workspace_name(),
            self.revset_parse_context(),
            id_prefix_context,
            self.immutable_expression(),
            self.conflict_marker_style(),
            &self.command.data.commit_template_extensions,
        )
    }

    pub fn operation_template_extensions(&self) -> &[Arc<dyn OperationTemplateLanguageExtension>] {
        &self.command.data.operation_template_extensions
    }
}

/// Parses template of the given language into evaluation tree and checks
/// whether it is corresponds to a `json(...)` or `... ++ json(...) ++ ...`
/// template. Emitting a warning about `ui.log-word-wrap` possibly mangling
/// the output if so.
///
/// Note that this assumes that `ui.log-word-wrap` is enabled, only use it
/// in contexts where this is true.
pub fn check_json_word_wrap_mangling(
    ui: &Ui,
    env: &WorkspaceCommandEnvironment,
    template_text: &str,
) -> Result<(), CommandError> {
    let node = template_parser::parse(template_text, &env.template_aliases_map)?;
    if template_parser::contains_top_level_json_call(&node.kind) {
        writeln!(
            ui.warning_default(),
            "Using `json` with `ui.log-word-wrap=true` may wrap its output, which might not be \
             desired",
        )?;
    }
    Ok(())
}

/// Prints [`RunnerEvent`]s that don't need templates. This is enough for
/// operations that don't finish transactions or update the working copy, such
/// as resolving the head operation. Use [`CliRunnerEventHandler`] otherwise.
struct UiRunnerEventHandler<'a> {
    ui: &'a Ui,
}

impl UiRunnerEventHandler<'_> {
    async fn print_event(&mut self, event: RunnerEvent) -> Result<(), CommandError> {
        let ui = self.ui;
        match event {
            RunnerEvent::NothingChanged => writeln!(ui.status(), "Nothing changed.")?,
            RunnerEvent::TrunkAliasFallback { error, fallback } => {
                writeln!(
                    ui.warning_default(),
                    "Failed to resolve `revset-aliases.trunk()`: {error}"
                )?;
                writeln!(
                    ui.warning_no_heading(),
                    "The `trunk()` alias is temporarily set to `{fallback}`."
                )?;
                writeln!(
                    ui.hint_default(),
                    "Use `jj config edit --repo` to adjust the `trunk()` alias."
                )?;
            }
            RunnerEvent::MergingConcurrentOperations { operations: _ } => {
                // TODO: It may be helpful to print each operation we're merging here
                writeln!(
                    ui.status(),
                    "Concurrent modification detected, resolving automatically.",
                )?;
            }
            RunnerEvent::DescendantsRebased {
                num_rebased,
                reason,
            } => match reason {
                RebaseReason::ConcurrentOperations => writeln!(
                    ui.status(),
                    "Rebased {num_rebased} descendant commits onto commits rewritten by other \
                     operation.",
                )?,
                RebaseReason::RewrittenCommits => {
                    writeln!(ui.status(), "Rebased {num_rebased} descendant commits.")?;
                }
                RebaseReason::RewrittenInGit => writeln!(
                    ui.status(),
                    "Rebased {num_rebased} descendant commits off of commits rewritten from Git."
                )?,
                RebaseReason::WorkingCopySnapshot => writeln!(
                    ui.status(),
                    "Rebased {num_rebased} descendant commits onto updated working copy."
                )?,
            },
            RunnerEvent::OperationLeftUnpublished { op_id, is_snapshot } => {
                let kind = if is_snapshot {
                    "Snapshot operation"
                } else {
                    "Operation"
                };
                writeln!(
                    ui.status(),
                    "{kind} left uncommitted because --no-integrate-operation was requested: {}",
                    short_operation_hash(&op_id)
                )?;
            }
            RunnerEvent::SnapshotOnImmutableWorkingCopy { new_wc_commit: _ } => writeln!(
                ui.warning_default(),
                "The working-copy commit is immutable; a new commit has been created on top of it.",
            )?,
            RunnerEvent::WorkingCopyBecameImmutable { new_wc_commit: _ } => writeln!(
                ui.warning_default(),
                "The working-copy commit became immutable; a new commit has been created on top \
                 of it.",
            )?,
            RunnerEvent::WorkingCopyUpdated { .. } | RunnerEvent::TransactionFinished { .. } => {
                panic!("WorkingCopyUpdated and TransactionFinished require CliRunnerEventHandler");
            }
            RunnerEvent::UserIdentityNotConfigured {
                missing_name,
                missing_email,
            } => {
                let not_configured_msg = match (missing_name, missing_email) {
                    (true, true) => "Name and email not configured.",
                    (true, false) => "Name not configured.",
                    (false, true) => "Email not configured.",
                    (false, false) => return Ok(()),
                };
                writeln!(
                    ui.warning_default(),
                    "{not_configured_msg} Until configured, your commits will be created with the \
                     empty identity, and can't be pushed to remotes."
                )?;
                writeln!(ui.hint_default(), "To configure, run:")?;
                if missing_name {
                    writeln!(
                        ui.hint_no_heading(),
                        r#"  jj config set --user user.name "Some One""#
                    )?;
                }
                if missing_email {
                    writeln!(
                        ui.hint_no_heading(),
                        r#"  jj config set --user user.email "someone@example.com""#
                    )?;
                }
            }
            #[cfg(feature = "git")]
            RunnerEvent::JjConflictFilesInWorkingCopy => {
                writeln!(
                    ui.warning_default(),
                    "The working copy contains '.jjconflict' files. These files are used by `jj` \
                     internally and should not be present in the working copy."
                )?;
                writeln!(
                    ui.hint_default(),
                    "You may have used a regular `git` command to check out a conflicted commit."
                )?;
                writeln!(
                    ui.hint_default(),
                    "You can use `jj abandon` to discard the working copy changes."
                )?;
            }
            #[cfg(feature = "git")]
            RunnerEvent::GitHeadImported { first_import } => {
                if first_import {
                    // Don't print verbose message on initial checkout.
                } else {
                    writeln!(
                        ui.status(),
                        "Reset the working copy parent to the new Git HEAD."
                    )?;
                }
            }
            #[cfg(feature = "git")]
            RunnerEvent::GitRefsImported(stats) => {
                crate::git_util::print_git_import_stats_summary(ui, &stats)?;
            }
            #[cfg(feature = "git")]
            RunnerEvent::GitRefsImportFinished => writeln!(
                ui.status(),
                "Done importing changes from the underlying Git repo."
            )?,
            #[cfg(feature = "git")]
            RunnerEvent::GitRefsExported(stats) => {
                crate::git_util::print_git_export_stats(ui, &stats)?;
            }
            #[cfg(feature = "git")]
            RunnerEvent::GitHeadResetFailed(err) => {
                use std::error::Error as _;
                writeln!(ui.warning_default(), "{err}")?;
                print_error_sources(ui, err.source())?;
            }
        }
        Ok(())
    }
}

#[async_trait(?Send)]
impl RunnerEventHandler for UiRunnerEventHandler<'_> {
    async fn event(
        &mut self,
        event: RunnerEvent,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.print_event(event)
            .await
            .map_err(|err| CliEventHandlerError(err).into())
    }

    fn snapshot_progress(&self) -> Option<Box<SnapshotProgress<'_>>> {
        let progress = crate::progress::snapshot_progress(self.ui)?;
        Some(Box::new(progress))
    }
}

/// Prints [`RunnerEvent`]s for the CLI, including the ones that are reported
/// using templates.
struct CliRunnerEventHandler<'a> {
    ui_event_handler: UiRunnerEventHandler<'a>,
    reporter: WorkspaceReporter<'a>,
}

impl<'a> CliRunnerEventHandler<'a> {
    fn new(ui: &'a Ui, env: &'a WorkspaceCommandEnvironment) -> Self {
        Self {
            ui_event_handler: UiRunnerEventHandler { ui },
            reporter: WorkspaceReporter { env },
        }
    }

    async fn print_event(&mut self, event: RunnerEvent) -> Result<(), CommandError> {
        let ui = self.ui_event_handler.ui;
        match event {
            RunnerEvent::WorkingCopyUpdated {
                repo,
                old_commit,
                new_commit,
                stats,
            } => {
                self.reporter
                    .print_updated_working_copy_stats(
                        ui,
                        repo.repo().as_ref(),
                        repo.id_prefix_context(),
                        old_commit.as_ref(),
                        &new_commit,
                        &stats,
                    )
                    .await?;
            }
            RunnerEvent::TransactionFinished { old_repo, new_repo } => {
                self.reporter
                    .report_repo_changes(
                        ui,
                        &old_repo,
                        new_repo.repo(),
                        new_repo.id_prefix_context(),
                    )
                    .await?;
            }
            event => self.ui_event_handler.print_event(event).await?,
        }
        Ok(())
    }
}

#[async_trait(?Send)]
impl RunnerEventHandler for CliRunnerEventHandler<'_> {
    async fn event(
        &mut self,
        event: RunnerEvent,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.print_event(event)
            .await
            .map_err(|err| CliEventHandlerError(err).into())
    }

    fn snapshot_progress(&self) -> Option<Box<SnapshotProgress<'_>>> {
        self.ui_event_handler.snapshot_progress()
    }
}

/// [`CommandError`] from the CLI's handling of a [`RunnerEvent`]. It's
/// converted back to the original error when the [`RunnerError`] is converted
/// to a [`CommandError`].
#[derive(Debug)]
pub(crate) struct CliEventHandlerError(pub(crate) CommandError);

impl fmt::Display for CliEventHandlerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0.error, f)
    }
}

impl std::error::Error for CliEventHandlerError {}

/// Runs the operations that commands (or other user interfaces) perform on a
/// workspace before and after modifying the repo: snapshotting the working
/// copy, importing from and exporting to Git, finishing transactions, and
/// updating the working copy.
pub struct WorkspaceOperationRunner {
    workspace: Workspace,
    user_repo: ReadonlyUserRepo,
    env: Arc<WorkspaceEnvironment>,
    options: RunnerOptions,
    /// Whether to snapshot changes from the working copy and Git refs.
    may_snapshot_working_copy: bool,
    /// Whether to export changes back to the working copy and Git refs.
    may_update_working_copy: bool,
}

impl WorkspaceOperationRunner {
    /// Creates a runner for `workspace` with `repo` loaded. If
    /// `may_snapshot_working_copy` is false, the working copy will be neither
    /// snapshotted nor updated.
    pub fn new(
        workspace: Workspace,
        repo: Arc<ReadonlyRepo>,
        env: Arc<WorkspaceEnvironment>,
        options: RunnerOptions,
        may_snapshot_working_copy: bool,
    ) -> Self {
        let may_update_working_copy = may_snapshot_working_copy && options.integrate_operation;
        Self {
            workspace,
            user_repo: ReadonlyUserRepo::new(repo, env.new_id_prefix_context()),
            env,
            options,
            may_snapshot_working_copy,
            may_update_working_copy,
        }
    }

    /// Loads the repo for `workspace` at the head operation. If there are
    /// concurrent operations, they're merged and published even if
    /// [`RunnerOptions::integrate_operation`] is false.
    ///
    /// Panics if the `trunk()` revset alias isn't defined in `env`.
    pub async fn load_at_head(
        event_handler: &mut dyn RunnerEventHandler,
        workspace: Workspace,
        env: Arc<WorkspaceEnvironment>,
        options: RunnerOptions,
    ) -> Result<Self, RunnerError> {
        let repo_loader = workspace.repo_loader();
        let op_head = resolve_head_operation(
            event_handler,
            repo_loader,
            workspace.workspace_name(),
            &options,
        )
        .await?;
        let repo = repo_loader.load_at(&op_head).await?;
        let may_snapshot_working_copy = !options.ignore_working_copy;
        Self::load_at(
            event_handler,
            workspace,
            repo,
            env,
            options,
            may_snapshot_working_copy,
        )
        .await
    }

    /// Creates a runner like [`Self::new()`], but first checks that the
    /// `trunk()` revset alias can be resolved in `repo`. If it can't, it's
    /// temporarily set to `root()` so revsets that use it can still be
    /// evaluated.
    ///
    /// Panics if the `trunk()` revset alias isn't defined in `env`.
    pub async fn load_at(
        event_handler: &mut dyn RunnerEventHandler,
        workspace: Workspace,
        repo: Arc<ReadonlyRepo>,
        mut env: Arc<WorkspaceEnvironment>,
        options: RunnerOptions,
        may_snapshot_working_copy: bool,
    ) -> Result<Self, RunnerError> {
        if let Err(error) = jj_frontend::revset_util::try_resolve_trunk_alias(
            repo.as_ref(),
            &env.revset_parse_context(),
        )
        .await
        {
            // The fallback can be builtin_trunk() if we're willing to support
            // inferred trunk forever. (#7990)
            let fallback = "root()";
            event_handler
                .event(RunnerEvent::TrunkAliasFallback {
                    error,
                    fallback: fallback.to_owned(),
                })
                .await
                .map_err(RunnerError::EventHandling)?;
            let env = Arc::make_mut(&mut env);
            env.revset_aliases_map_mut()
                .insert("trunk()", fallback, None)
                .expect("valid syntax");
            // Any warnings were already reported when the expressions were first
            // loaded, and the fallback can't add new ones.
            env.reload_revset_expressions(&mut WorkspaceEnvironmentDiagnostics::new())?;
        }
        Ok(Self::new(
            workspace,
            repo,
            env,
            options,
            may_snapshot_working_copy,
        ))
    }

    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    pub fn repo(&self) -> &Arc<ReadonlyRepo> {
        self.user_repo.repo()
    }

    pub fn env(&self) -> &Arc<WorkspaceEnvironment> {
        &self.env
    }

    pub fn options(&self) -> &RunnerOptions {
        &self.options
    }

    fn workspace_name(&self) -> &WorkspaceName {
        self.workspace.workspace_name()
    }

    fn workspace_root(&self) -> &Path {
        self.workspace.workspace_root()
    }

    /// Settings for this workspace.
    pub fn settings(&self) -> &UserSettings {
        self.workspace.settings()
    }

    /// Starts a transaction on the current repo, with this workspace's name
    /// and the operation attributes from [`RunnerOptions`].
    fn start_transaction(&self) -> Transaction {
        self.options
            .start_transaction(self.user_repo.repo(), self.workspace.workspace_name())
    }

    /// Finishes a transaction started by [`Self::start_transaction()`]:
    /// rebases descendants of rewritten commits, exports to Git, commits the
    /// operation, and updates the working copy. If the transaction has no
    /// changes, nothing is committed.
    async fn finish_transaction(
        &mut self,
        event_handler: &mut dyn RunnerEventHandler,
        mut tx: Transaction,
        description: impl Into<String>,
    ) -> Result<(), RunnerError> {
        if !tx.repo_mut().has_changes().await? {
            event_handler
                .event(RunnerEvent::NothingChanged)
                .await
                .map_err(RunnerError::EventHandling)?;
            return Ok(());
        }
        let num_rebased = self.rebase_mutable_descendants(&mut tx).await?;
        if num_rebased > 0 {
            event_handler
                .event(RunnerEvent::DescendantsRebased {
                    num_rebased,
                    reason: RebaseReason::RewrittenCommits,
                })
                .await
                .map_err(RunnerError::EventHandling)?;
        }
        // Acquire git import/export lock before finishing the transaction to ensure
        // Git HEAD export happens atomically with the transaction commit.
        let git_import_export_lock = self.lock_git_import_export()?;
        self.finish_transaction_locked(event_handler, tx, description, &git_import_export_lock)
            .await
    }

    /// Rebases descendants of rewritten commits, except those that are
    /// immutable.
    async fn rebase_mutable_descendants(&self, tx: &mut Transaction) -> Result<usize, RunnerError> {
        rebase_mutable_descendants(&self.env, &self.options, tx).await
    }

    pub fn check_working_copy_writable(&self) -> Result<(), RunnerError> {
        if self.may_update_working_copy {
            Ok(())
        } else {
            let reason = if self.options.ignore_working_copy {
                WorkingCopyNotWritableReason::IgnoringWorkingCopy
            } else if !self.options.integrate_operation {
                WorkingCopyNotWritableReason::NotIntegratingOperations
            } else {
                WorkingCopyNotWritableReason::NotAtHeadOperation
            };
            Err(RunnerError::WorkingCopyNotWritable(reason))
        }
    }

    /// Acquires a lock for git import/export operations if the workspace is
    /// colocated with Git. Returns a token that can be passed to functions
    /// that need to import from or export to Git. For non-colocated repos,
    /// returns a token with no lock inside.
    fn lock_git_import_export(&self) -> Result<GitImportExportLock, RunnerError> {
        self.env.lock_git_import_export(&self.workspace)
    }

    /// Note that unless you have a good reason not to do so, you should always
    /// call [`print_snapshot_stats`] with the [`SnapshotStats`] returned by
    /// this function to present possible untracked files to the user.
    #[instrument(skip_all)]
    async fn snapshot_impl(
        &mut self,
        event_handler: &mut dyn RunnerEventHandler,
        config: &SnapshotConfig,
        git_import_export_lock: &GitImportExportLock,
    ) -> Result<SnapshotStats, RunnerError> {
        assert!(self.may_snapshot_working_copy);
        #[cfg(feature = "git")]
        if self.env.working_copy_shared_with_git() {
            self.import_git_head(event_handler, git_import_export_lock)
                .await?;
        }
        // Because the Git refs (except HEAD) aren't imported yet, the ref
        // pointing to the new working-copy commit might not be exported.
        // In that situation, the ref would be conflicted anyway, so export
        // failure is okay.
        let stats = self
            .snapshot_working_copy(event_handler, config, git_import_export_lock)
            .await?;

        // import_git_refs() can rebase the working-copy commit.
        #[cfg(feature = "git")]
        if let Some(import_options) = &config.git_import_options {
            self.import_export_git_refs(event_handler, import_options, git_import_export_lock)
                .await?;
        }
        Ok(stats)
    }

    /// Imports new HEAD from the colocated Git repo.
    ///
    /// If the Git HEAD has changed, this function checks out the new Git HEAD.
    /// The old working-copy commit will be abandoned if it's discardable. The
    /// working-copy state will be reset to point to the new Git HEAD. The
    /// working-copy contents won't be updated.
    #[cfg(feature = "git")]
    #[instrument(skip_all)]
    async fn import_git_head(
        &mut self,
        event_handler: &mut dyn RunnerEventHandler,
        git_import_export_lock: &GitImportExportLock,
    ) -> Result<(), RunnerError> {
        assert!(self.may_snapshot_working_copy);
        let workspace_name = self.workspace_name().to_owned();
        let workspace_root = self.workspace_root().to_owned();
        let mut tx = self.start_transaction();
        jj_lib::git::import_head(tx.repo_mut(), &workspace_name, &workspace_root).await?;
        if !tx.repo_mut().has_changes().await? {
            return Ok(());
        }

        let old_git_head = self.repo().view().git_head(&workspace_name).clone();
        let new_git_head = tx.repo().view().git_head(&workspace_name);
        if let Some(new_git_head_id) = new_git_head.as_normal() {
            let new_git_head_commit = tx.repo().store().get_commit_async(new_git_head_id).await?;
            let wc_commit = tx
                .repo_mut()
                .check_out(workspace_name, &new_git_head_commit)
                .await?;
            let mut locked_ws = self.workspace.start_working_copy_mutation().await?;
            // The working copy was presumably updated by the git command that updated
            // HEAD, so we just need to reset our working copy
            // state to it without updating working copy files.
            locked_ws.locked_wc().reset(&wc_commit).await?;
            tx.repo_mut().rebase_descendants().await?;
            let repo = self
                .options
                .maybe_commit_transaction(tx, "import git head")
                .await?;
            self.user_repo = ReadonlyUserRepo::new(repo, self.env.new_id_prefix_context());
            if self.options.integrate_operation {
                locked_ws
                    .finish(self.user_repo.repo().op_id().clone())
                    .await?;
            }
            event_handler
                .event(RunnerEvent::GitHeadImported {
                    first_import: old_git_head.is_absent(),
                })
                .await
                .map_err(RunnerError::EventHandling)?;
            if !self.options.integrate_operation {
                event_handler
                    .event(RunnerEvent::OperationLeftUnpublished {
                        op_id: self.repo().op_id().clone(),
                        is_snapshot: false,
                    })
                    .await
                    .map_err(RunnerError::EventHandling)?;
            }
        } else {
            // Unlikely, but the HEAD ref got deleted by git?
            let num_rebased = tx.repo_mut().rebase_descendants().await?;
            if num_rebased > 0 {
                event_handler
                    .event(RunnerEvent::DescendantsRebased {
                        num_rebased,
                        reason: RebaseReason::RewrittenCommits,
                    })
                    .await
                    .map_err(RunnerError::EventHandling)?;
            }
            self.finish_transaction_locked(
                event_handler,
                tx,
                "import git head",
                git_import_export_lock,
            )
            .await?;
        }
        Ok(())
    }

    /// Imports bookmarks and tags from the underlying Git repo, abandons old
    /// branches, and exports previously modified refs if any.
    ///
    /// If the working-copy branch is rebased, and if update is allowed, the
    /// new working-copy commit will be checked out.
    ///
    /// This function does not import the Git HEAD, but the HEAD may be reset to
    /// the working copy parent if the repository is colocated.
    #[cfg(feature = "git")]
    #[instrument(skip_all)]
    async fn import_export_git_refs(
        &mut self,
        event_handler: &mut dyn RunnerEventHandler,
        import_options: &jj_lib::git::GitImportOptions,
        git_import_export_lock: &GitImportExportLock,
    ) -> Result<(), RunnerError> {
        assert!(self.env.working_copy_shared_with_git());
        let mut tx = self.start_transaction();
        let stats = jj_lib::git::import_refs(tx.repo_mut(), import_options).await?;
        event_handler
            .event(RunnerEvent::GitRefsImported(stats))
            .await
            .map_err(RunnerError::EventHandling)?;

        if !tx.repo_mut().has_changes().await? {
            if self.may_update_working_copy {
                let maybe_wc_commit = tx
                    .repo()
                    .view()
                    .get_wc_commit_id(self.workspace_name())
                    .map(|commit_id| tx.repo().store().get_commit(commit_id))
                    .transpose()?;
                if let Some(wc_commit) = &maybe_wc_commit {
                    try_reset_git_head(
                        event_handler,
                        tx.repo_mut(),
                        self.workspace_name(),
                        self.workspace_root(),
                        (Some(wc_commit), wc_commit),
                        git_import_export_lock,
                    )
                    .await?;
                }
                let stats = jj_lib::git::export_refs(tx.repo_mut())?;
                event_handler
                    .event(RunnerEvent::GitRefsExported(stats))
                    .await
                    .map_err(RunnerError::EventHandling)?;
                if tx.repo_mut().has_changes().await? {
                    let new_repo = tx.commit("export git refs").await?;
                    self.user_repo =
                        ReadonlyUserRepo::new(new_repo, self.env.new_id_prefix_context());
                }
            }
            return Ok(());
        }

        let num_rebased = self.rebase_mutable_descendants(&mut tx).await?;
        if num_rebased > 0 {
            event_handler
                .event(RunnerEvent::DescendantsRebased {
                    num_rebased,
                    reason: RebaseReason::RewrittenInGit,
                })
                .await
                .map_err(RunnerError::EventHandling)?;
        }
        // This also exports previously modified refs if any.
        self.finish_transaction_locked(
            event_handler,
            tx,
            "import git refs",
            git_import_export_lock,
        )
        .await?;
        event_handler
            .event(RunnerEvent::GitRefsImportFinished)
            .await
            .map_err(RunnerError::EventHandling)?;
        Ok(())
    }

    async fn prepare_working_copy_mutation(&self) -> Result<Commit, RunnerError> {
        self.check_working_copy_writable()?;
        self.get_wc_commit()
            .await?
            .ok_or(RunnerError::NothingCheckedOut)
    }

    pub async fn start_working_copy_mutation(
        &mut self,
    ) -> Result<(LockedWorkspace<'_>, Commit), RunnerError> {
        let wc_commit = self.prepare_working_copy_mutation().await?;
        let mut locked_ws = self.workspace.start_working_copy_mutation().await?;
        if wc_commit.tree().tree_ids_and_labels()
            != locked_ws.locked_wc().old_tree().tree_ids_and_labels()
        {
            return Err(RunnerError::ConcurrentWorkingCopyOperation);
        }
        Ok((locked_ws, wc_commit))
    }

    fn get_wc_commit_id(&self) -> Option<&CommitId> {
        self.repo().view().get_wc_commit_id(self.workspace_name())
    }

    async fn get_wc_commit(&self) -> BackendResult<Option<Commit>> {
        if let Some(id) = self.get_wc_commit_id() {
            let commit = self.repo().store().get_commit_async(id).await?;
            Ok(Some(commit))
        } else {
            Ok(None)
        }
    }

    #[instrument(skip_all)]
    async fn snapshot_working_copy(
        &mut self,
        event_handler: &mut dyn RunnerEventHandler,
        config: &SnapshotConfig,
        #[cfg_attr(not(feature = "git"), expect(unused_variables))]
        git_import_export_lock: &GitImportExportLock,
    ) -> Result<SnapshotStats, RunnerError> {
        assert!(self.may_snapshot_working_copy);
        let workspace_name = self.workspace_name().to_owned();
        let repo = self.repo().clone();
        let options = config.snapshot_options();

        // Compare working-copy tree and operation with repo's, and reload as needed.
        let mut locked_ws = self.workspace.start_working_copy_mutation().await?;

        let Some((repo, wc_commit)) =
            handle_stale_working_copy(locked_ws.locked_wc(), repo, &workspace_name).await?
        else {
            // If the workspace has been deleted, it's unclear what to do, so we just skip
            // committing the working copy.
            return Ok(SnapshotStats::default());
        };

        self.user_repo = ReadonlyUserRepo::new(repo, self.env.new_id_prefix_context());
        let (new_tree, stats) = {
            let mut options = options;
            let progress = event_handler.snapshot_progress();
            options.progress = progress.as_deref();
            locked_ws.locked_wc().snapshot(&options).await?
        };
        if new_tree.tree_ids_and_labels() != wc_commit.tree().tree_ids_and_labels() {
            let mut tx = self
                .options
                .start_transaction(self.user_repo.repo(), &workspace_name);
            tx.set_is_snapshot(true);
            let immutable_expr = self
                .env
                .resolve_immutable_expression(tx.repo(), self.options.ignore_immutable)
                .await?;
            let wc_immutable = !immutable_expr
                .intersection(&RevsetExpression::commit(wc_commit.id().clone()))
                .evaluate(tx.repo())?
                .is_empty()
                .await?;
            let mut_repo = tx.repo_mut();
            let new_wc_commit;
            if wc_immutable {
                new_wc_commit = mut_repo
                    .new_commit(vec![wc_commit.id().clone()], new_tree.clone())
                    .write()
                    .await?;
                event_handler
                    .event(RunnerEvent::SnapshotOnImmutableWorkingCopy {
                        new_wc_commit: new_wc_commit.clone(),
                    })
                    .await
                    .map_err(RunnerError::EventHandling)?;
            } else {
                new_wc_commit = mut_repo
                    .rewrite_commit(&wc_commit)
                    .await
                    .set_tree(new_tree.clone())
                    .write()
                    .await?;
            }
            mut_repo.set_wc_commit(workspace_name.clone(), new_wc_commit.id().clone())?;

            // Rebase descendants
            let num_rebased = mut_repo.rebase_descendants().await?;
            if num_rebased > 0 {
                event_handler
                    .event(RunnerEvent::DescendantsRebased {
                        num_rebased,
                        reason: RebaseReason::WorkingCopySnapshot,
                    })
                    .await
                    .map_err(RunnerError::EventHandling)?;
            }

            #[cfg(feature = "git")]
            if self.env.working_copy_shared_with_git() && self.options.integrate_operation {
                try_reset_git_head(
                    event_handler,
                    mut_repo,
                    &workspace_name,
                    self.env.workspace_root(),
                    (Some(&wc_commit), &new_wc_commit),
                    git_import_export_lock,
                )
                .await?;
                let stats = jj_lib::git::export_refs(mut_repo)?;
                event_handler
                    .event(RunnerEvent::GitRefsExported(stats))
                    .await
                    .map_err(RunnerError::EventHandling)?;
            }

            let repo = self
                .options
                .maybe_commit_transaction(tx, "snapshot working copy")
                .await?;
            self.user_repo = ReadonlyUserRepo::new(repo, self.env.new_id_prefix_context());
            if !self.options.integrate_operation {
                event_handler
                    .event(RunnerEvent::OperationLeftUnpublished {
                        op_id: self.user_repo.repo().op_id().clone(),
                        is_snapshot: true,
                    })
                    .await
                    .map_err(RunnerError::EventHandling)?;
            }
        }

        #[cfg(feature = "git")]
        if self.env.working_copy_shared_with_git()
            && !new_tree.has_conflict()
            // Conflicts written by the Git backend always have a
            // `.jjconflict-side-0` directory.
            && new_tree
                .has_dir(RepoPath::from_internal_string(".jjconflict-side-0").unwrap())
                .await?
        {
            event_handler
                .event(RunnerEvent::JjConflictFilesInWorkingCopy)
                .await
                .map_err(RunnerError::EventHandling)?;
        }

        if self.options.integrate_operation {
            locked_ws
                .finish(self.user_repo.repo().op_id().clone())
                .await?;
        }
        Ok(stats)
    }

    /// Like `finish_transaction()`, but for callers that already hold the Git
    /// import/export lock. Descendants of rewritten commits are not rebased,
    /// so the caller is responsible for doing that.
    async fn finish_transaction_locked(
        &mut self,
        event_handler: &mut dyn RunnerEventHandler,
        mut tx: Transaction,
        description: impl Into<String>,
        #[cfg_attr(not(feature = "git"), expect(unused_variables))]
        git_import_export_lock: &GitImportExportLock,
    ) -> Result<(), RunnerError> {
        let old_repo = tx.base_repo().clone();

        let maybe_old_wc_commit = old_repo
            .view()
            .get_wc_commit_id(self.workspace_name())
            .map(|commit_id| tx.base_repo().store().get_commit(commit_id))
            .transpose()?;
        let maybe_new_wc_commit = tx
            .repo()
            .view()
            .get_wc_commit_id(self.workspace_name())
            .map(|commit_id| tx.repo().store().get_commit(commit_id))
            .transpose()?;
        // Create a new mutable working-copy commit to reduce unintended states.
        // This isn't strictly required for correctness, so symbol resolution
        // failures can be ignored. snapshot_working_copy() ensures that the
        // working-copy commit is mutable.
        let maybe_new_wc_commit = if let Some(wc_commit) = &maybe_new_wc_commit
            && let Ok(immutable_expr) = self
                .env
                .resolve_immutable_expression(tx.repo(), self.options.ignore_immutable)
                .await
            && !immutable_expr
                .intersection(&RevsetExpression::commit(wc_commit.id().clone()))
                .evaluate(tx.repo())?
                .is_empty()
                .await?
        {
            let new_wc_commit = tx
                .repo_mut()
                .new_commit(vec![wc_commit.id().clone()], wc_commit.tree())
                .write()
                .await?;
            tx.repo_mut()
                .set_wc_commit(self.workspace_name().to_owned(), new_wc_commit.id().clone())?;
            event_handler
                .event(RunnerEvent::WorkingCopyBecameImmutable {
                    new_wc_commit: new_wc_commit.clone(),
                })
                .await
                .map_err(RunnerError::EventHandling)?;
            Some(new_wc_commit)
        } else {
            maybe_new_wc_commit
        };

        #[cfg(feature = "git")]
        if self.env.working_copy_shared_with_git() && self.may_update_working_copy {
            if let Some(wc_commit) = &maybe_new_wc_commit {
                try_reset_git_head(
                    event_handler,
                    tx.repo_mut(),
                    self.workspace_name(),
                    self.workspace_root(),
                    (maybe_old_wc_commit.as_ref(), wc_commit),
                    git_import_export_lock,
                )
                .await?;
            }
            let stats = jj_lib::git::export_refs(tx.repo_mut())?;
            event_handler
                .event(RunnerEvent::GitRefsExported(stats))
                .await
                .map_err(RunnerError::EventHandling)?;
        }

        let repo = self
            .options
            .maybe_commit_transaction(tx, description)
            .await?;
        self.user_repo = ReadonlyUserRepo::new(repo, self.env.new_id_prefix_context());

        // Update working copy before reporting repo changes, so that
        // potential errors while reporting changes (broken pipe, etc)
        // don't leave the working copy in a stale state.
        if self.may_update_working_copy {
            if let Some(new_commit) = &maybe_new_wc_commit {
                let stats = update_working_copy(
                    self.user_repo.repo(),
                    &mut self.workspace,
                    maybe_old_wc_commit.as_ref(),
                    new_commit,
                )
                .await?;
                event_handler
                    .event(RunnerEvent::WorkingCopyUpdated {
                        repo: self.user_repo.clone(),
                        old_commit: maybe_old_wc_commit.clone(),
                        new_commit: new_commit.clone(),
                        stats,
                    })
                    .await
                    .map_err(RunnerError::EventHandling)?;
            } else {
                // It seems the workspace was deleted, so we shouldn't try to
                // update it.
            }
        }

        event_handler
            .event(RunnerEvent::TransactionFinished {
                old_repo,
                new_repo: self.user_repo.clone(),
            })
            .await
            .map_err(RunnerError::EventHandling)?;

        if !self.options.integrate_operation {
            event_handler
                .event(RunnerEvent::OperationLeftUnpublished {
                    op_id: self.repo().op_id().clone(),
                    is_snapshot: false,
                })
                .await
                .map_err(RunnerError::EventHandling)?;
        }

        let settings = self.settings();
        let missing_name = settings.user_name().is_empty();
        let missing_email = settings.user_email().is_empty();
        if missing_name || missing_email {
            event_handler
                .event(RunnerEvent::UserIdentityNotConfigured {
                    missing_name,
                    missing_email,
                })
                .await
                .map_err(RunnerError::EventHandling)?;
        }
        Ok(())
    }
}

/// Provides utilities for writing a command that works on a [`Workspace`]
/// (which most commands do).
pub struct WorkspaceCommandHelper {
    runner: WorkspaceOperationRunner,
    env: WorkspaceCommandEnvironment,
}

impl WorkspaceCommandHelper {
    #[cfg(feature = "git")]
    fn git_worktree_repo_context(&self) -> Result<Option<GitWorktreeRepoContext>, CommandError> {
        if jj_lib::git::get_git_repo(self.repo().store()).is_err() {
            return Ok(None);
        }
        let workspace_store = self.repo().loader().workspace_store();
        let Some(main_workspace_root) = workspace_abs_path(
            self.repo_path(),
            workspace_store.as_ref(),
            WorkspaceName::DEFAULT,
        )?
        else {
            return Ok(None);
        };
        if !main_workspace_root.join(".git").exists() {
            return Ok(None);
        }
        // Confirm the recorded main workspace root really is a Git workdir of
        // this repo before assuming its worktrees are ours to manage.
        if jj_lib::git::get_git_backend(self.repo().store()).is_ok_and(|backend| {
            backend
                .open_git_repo_at_workdir(&main_workspace_root)
                .is_err()
        }) {
            return Ok(None);
        }
        let git_settings = jj_lib::git::GitSettings::from_settings(self.settings())?;
        Ok(Some(GitWorktreeRepoContext {
            workspace_store: workspace_store.clone(),
            git_settings,
        }))
    }

    #[cfg(feature = "git")]
    pub fn ensure_current_workspace_git_worktree(&self, ui: &Ui) -> Result<bool, CommandError> {
        if self.env.base.working_copy_shared_with_git()
            || self.workspace_name() == WorkspaceName::DEFAULT
        {
            return Ok(false);
        }
        if self.workspace_root().join(".git").exists() {
            return Ok(false);
        }
        let Some(ctx) = self.git_worktree_repo_context()? else {
            return Ok(false);
        };
        let git_repo = jj_lib::git::get_git_repo(self.repo().store())?;
        if !git_head_resolves(&git_repo) {
            return Ok(false);
        }
        jj_lib::git::create_worktree_at_git_head(
            self.repo().store(),
            ctx.git_settings.to_subprocess_options(),
            self.workspace_root(),
        )?;
        writeln!(
            ui.status(),
            "Created Git worktree for the current workspace."
        )?;
        Ok(true)
    }

    #[cfg(not(feature = "git"))]
    pub fn ensure_current_workspace_git_worktree(&self, _ui: &Ui) -> Result<bool, CommandError> {
        Ok(false)
    }

    #[cfg(feature = "git")]
    pub async fn forget_removed_git_worktrees(&mut self, _ui: &Ui) -> Result<(), CommandError> {
        let Some(ctx) = self.git_worktree_repo_context()? else {
            return Ok(());
        };
        let git_repo = jj_lib::git::get_git_repo(self.repo().store())?;
        let live_worktree_paths = git_worktree_paths(&git_repo)?;
        self.repair_moved_git_worktree_paths(ctx.workspace_store.as_ref(), &live_worktree_paths)?;
        let removed_workspaces = self
            .repo()
            .view()
            .wc_commit_ids()
            .keys()
            .filter(|name| name.as_str() != WorkspaceName::DEFAULT.as_str())
            .filter_map(|name| {
                let path = workspace_abs_path(self.repo_path(), ctx.workspace_store.as_ref(), name)
                    .ok()
                    .flatten()?;
                if !path.exists()
                    || (path.join(".git").is_file() && !live_worktree_paths.contains(&path))
                {
                    Some(name.clone())
                } else {
                    None
                }
            })
            .collect_vec();
        if removed_workspaces.is_empty() {
            return Ok(());
        }

        let description = if let [workspace_name] = removed_workspaces.as_slice() {
            format!(
                "forget removed Git worktree workspace {}",
                workspace_name.as_symbol()
            )
        } else {
            format!(
                "forget removed Git worktree workspaces {}",
                removed_workspaces
                    .iter()
                    .map(|workspace_name| workspace_name.as_symbol())
                    .join(", ")
            )
        };
        let mut tx = start_repo_transaction(
            self.repo(),
            self.workspace_name(),
            self.env.command.string_args(),
        );
        for workspace_name in &removed_workspaces {
            tx.repo_mut().remove_workspace(workspace_name).await?;
        }
        rebase_mutable_descendants(&self.env.base, &self.runner.options, &mut tx).await?;
        ctx.workspace_store.forget(
            &removed_workspaces
                .iter()
                .map(|name| name.as_ref())
                .collect_vec(),
        )?;
        let repo = tx.commit(description).await?;
        self.runner.user_repo = ReadonlyUserRepo::new(repo, IdPrefixContext::default());
        Ok(())
    }

    #[cfg(feature = "git")]
    fn repair_moved_git_worktree_paths(
        &self,
        workspace_store: &dyn jj_lib::workspace_store::WorkspaceStore,
        live_worktree_paths: &HashSet<PathBuf>,
    ) -> Result<(), CommandError> {
        for path in live_worktree_paths {
            if path == self.workspace_root() || !path.join(".jj").is_dir() {
                continue;
            }
            repair_jj_repo_link(path, self.repo_path())?;
            let Ok(workspace) = self.env.command.load_workspace_at(path, self.settings()) else {
                continue;
            };
            if workspace.repo_path() != self.repo_path()
                || self
                    .repo()
                    .view()
                    .get_wc_commit_id(workspace.workspace_name())
                    .is_none()
            {
                continue;
            }
            let old_path = workspace_abs_path(
                self.repo_path(),
                workspace_store,
                workspace.workspace_name(),
            )?;
            if old_path.as_deref() != Some(path) && !old_path.is_some_and(|path| path.exists()) {
                workspace_store.add(workspace.workspace_name(), path)?;
            }
        }
        Ok(())
    }

    #[cfg(not(feature = "git"))]
    pub async fn forget_removed_git_worktrees(&mut self, _ui: &Ui) -> Result<(), CommandError> {
        Ok(())
    }

    #[instrument(skip_all)]
    fn new(
        ui: &Ui,
        runner: WorkspaceOperationRunner,
        env: WorkspaceCommandEnvironment,
    ) -> Result<Self, CommandError> {
        let helper = Self { runner, env };
        // Parse commit_summary template early to report error before starting
        // mutable operation.
        helper.parse_operation_template(ui, &helper.env.op_summary_template_text)?;
        helper.parse_commit_template(ui, &helper.env.commit_summary_template_text)?;
        helper.parse_commit_template(ui, SHORT_CHANGE_ID_TEMPLATE_TEXT)?;
        Ok(helper)
    }

    /// Settings for this workspace.
    pub fn settings(&self) -> &UserSettings {
        self.runner.settings()
    }

    pub fn check_working_copy_writable(&self) -> Result<(), RunnerError> {
        self.runner.check_working_copy_writable()
    }

    pub async fn start_working_copy_mutation(
        &mut self,
    ) -> Result<(LockedWorkspace<'_>, Commit), RunnerError> {
        self.runner.start_working_copy_mutation().await
    }

    pub fn get_wc_commit_id(&self) -> Option<&CommitId> {
        self.runner.get_wc_commit_id()
    }

    pub async fn get_wc_commit(&self) -> BackendResult<Option<Commit>> {
        self.runner.get_wc_commit().await
    }

    /// Snapshots the working copy and imports from Git, printing events to
    /// `ui`. See [`WorkspaceOperationRunner::snapshot_impl()`].
    async fn snapshot_impl(
        &mut self,
        ui: &Ui,
        config: &SnapshotConfig,
        git_import_export_lock: &GitImportExportLock,
    ) -> Result<SnapshotStats, RunnerError> {
        let mut event_handler = CliRunnerEventHandler::new(ui, &self.env);
        self.runner
            .snapshot_impl(&mut event_handler, config, git_import_export_lock)
            .await
    }

    /// Snapshots the working copy without importing from Git, printing events
    /// to `ui`. See [`WorkspaceOperationRunner::snapshot_working_copy()`].
    async fn snapshot_working_copy(
        &mut self,
        ui: &Ui,
        config: &SnapshotConfig,
        git_import_export_lock: &GitImportExportLock,
    ) -> Result<SnapshotStats, RunnerError> {
        let mut event_handler = CliRunnerEventHandler::new(ui, &self.env);
        self.runner
            .snapshot_working_copy(&mut event_handler, config, git_import_export_lock)
            .await
    }

    /// Finishes `tx`, printing events to `ui`. See
    /// [`WorkspaceOperationRunner::finish_transaction()`].
    async fn finish_transaction(
        &mut self,
        ui: &Ui,
        tx: Transaction,
        description: impl Into<String>,
    ) -> Result<(), RunnerError> {
        let mut event_handler = CliRunnerEventHandler::new(ui, &self.env);
        self.runner
            .finish_transaction(&mut event_handler, tx, description)
            .await
    }

    /// Snapshots the working copy if allowed, and synchronizes Git refs if the
    /// working copy is colocated with Git.
    #[instrument(skip_all)]
    pub async fn maybe_snapshot(&mut self, ui: &Ui) -> Result<(), CommandError> {
        if !self.runner.may_snapshot_working_copy {
            return Ok(());
        }
        let config = self.load_snapshot_config(ui)?;
        let git_import_export_lock = self.runner.lock_git_import_export()?;
        let stats = self
            .snapshot_impl(ui, &config, &git_import_export_lock)
            .await?;
        print_snapshot_stats(ui, &stats, self.env().path_converter())?;
        Ok(())
    }

    pub fn repo(&self) -> &Arc<ReadonlyRepo> {
        self.runner.user_repo.repo()
    }

    pub fn repo_path(&self) -> &Path {
        self.runner.workspace.repo_path()
    }

    pub fn workspace(&self) -> &Workspace {
        &self.runner.workspace
    }

    pub fn working_copy(&self) -> &dyn WorkingCopy {
        self.runner.workspace.working_copy()
    }

    pub fn env(&self) -> &WorkspaceCommandEnvironment {
        &self.env
    }

    async fn create_and_check_out_recovery_commit(
        &mut self,
        ui: &Ui,
        snapshot_config: &SnapshotConfig,
        git_import_export_lock: &GitImportExportLock,
    ) -> Result<SnapshotStats, CommandError> {
        self.check_working_copy_writable()?;

        let workspace_name = self.workspace_name().to_owned();
        let mut locked_ws = self.runner.workspace.start_working_copy_mutation().await?;
        let (repo, new_commit) = workspace::create_and_check_out_recovery_commit(
            locked_ws.locked_wc(),
            self.runner.user_repo.repo(),
            workspace_name,
            "RECOVERY COMMIT FROM `jj workspace update-stale`

This commit contains changes that were written to the working copy by an
operation that was subsequently lost (or was at least unavailable when you ran
`jj workspace update-stale`). Because the operation was lost, we don't know
what the parent commits are supposed to be. That means that the diff compared
to the current parents may contain changes from multiple commits.
",
        )
        .await?;

        writeln!(
            ui.status(),
            "Created and checked out recovery commit {}",
            short_commit_hash(new_commit.id())
        )?;
        locked_ws.finish(repo.op_id().clone()).await?;
        self.runner.user_repo =
            ReadonlyUserRepo::new(repo, self.runner.env.new_id_prefix_context());

        let stats = self
            .snapshot_impl(ui, snapshot_config, git_import_export_lock)
            .await?;
        Ok(stats)
    }

    pub fn workspace_root(&self) -> &Path {
        self.runner.workspace.workspace_root()
    }

    pub fn workspace_name(&self) -> &WorkspaceName {
        self.runner.workspace.workspace_name()
    }

    pub fn working_copy_shared_with_git(&self) -> bool {
        self.env.base.working_copy_shared_with_git()
    }

    pub fn format_file_path(&self, file: &RepoPath) -> String {
        self.path_converter().format_file_path(file)
    }

    /// Parses a path relative to cwd into a RepoPath, which is relative to the
    /// workspace root.
    pub fn parse_file_path(&self, input: &str) -> Result<RepoPathBuf, UiPathParseError> {
        self.path_converter().parse_file_path(input)
    }

    /// Parses the given strings as file patterns.
    pub fn parse_file_patterns(
        &self,
        ui: &Ui,
        values: &[String],
    ) -> Result<FilesetExpression, CommandError> {
        // TODO: This function might be superseded by parse_union_filesets(),
        // but it would be weird if parse_union_*() had a special case for the
        // empty arguments.
        if values.is_empty() {
            Ok(FilesetExpression::all())
        } else {
            self.parse_union_filesets(ui, values)
        }
    }

    /// Parses the given fileset expressions and concatenates them all.
    pub fn parse_union_filesets(
        &self,
        ui: &Ui,
        file_args: &[String], // TODO: introduce FileArg newtype?
    ) -> Result<FilesetExpression, CommandError> {
        let mut diagnostics = FilesetDiagnostics::new();
        let context = self.env.fileset_parse_context();
        let expressions: Vec<_> = file_args
            .iter()
            .map(|arg| fileset::parse_maybe_bare(&mut diagnostics, arg, &context))
            .try_collect()?;
        print_parse_diagnostics(ui, "In fileset expression", &diagnostics)?;
        Ok(FilesetExpression::union_all(expressions))
    }

    /// Loads configuration needed by [`Self::snapshot_impl()`].
    fn load_snapshot_config(&self, ui: &Ui) -> Result<SnapshotConfig, CommandError> {
        let auto_tracking_matcher = self.env.auto_tracking_matcher(ui)?;
        let base_ignores = self.base_ignores()?;
        let max_new_file_size = self.env.max_new_file_size()?;
        #[cfg(feature = "git")]
        let git_import_options = if self.env.base.working_copy_shared_with_git() {
            let git_settings = jj_lib::git::GitSettings::from_settings(self.settings())?;
            let remote_settings = self.settings().remote_settings()?;
            Some(crate::git_util::load_git_import_options(
                ui,
                &git_settings,
                &remote_settings,
            )?)
        } else {
            None
        };
        Ok(SnapshotConfig {
            auto_tracking_matcher,
            base_ignores,
            max_new_file_size,
            #[cfg(feature = "git")]
            git_import_options,
        })
    }

    pub fn snapshot_options_with_start_tracking_matcher<'a>(
        &self,
        start_tracking_matcher: &'a dyn Matcher,
    ) -> Result<SnapshotOptions<'a>, CommandError> {
        self.env.snapshot_options_with_start_tracking_matcher(
            self.repo().store(),
            start_tracking_matcher,
        )
    }

    pub(crate) fn path_converter(&self) -> &RepoPathUiConverter {
        self.env.path_converter()
    }

    pub fn base_ignores(&self) -> Result<Arc<GitIgnoreFile>, GitIgnoreError> {
        self.env.base_ignores(self.repo().store())
    }

    /// Creates textual diff renderer of the specified `formats`.
    pub fn diff_renderer(&self, formats: Vec<DiffFormat>) -> DiffRenderer<'_> {
        DiffRenderer::new(
            self.repo().as_ref(),
            self.path_converter(),
            self.env.conflict_marker_style(),
            formats,
        )
    }

    /// Loads textual diff renderer from the settings and command arguments.
    pub fn diff_renderer_for(
        &self,
        args: &DiffFormatArgs,
    ) -> Result<DiffRenderer<'_>, CommandError> {
        let formats = diff_util::diff_formats_for(self.settings(), args)?;
        Ok(self.diff_renderer(formats))
    }

    /// Loads textual diff renderer from the settings and log-like command
    /// arguments. Returns `Ok(None)` if there are no command arguments that
    /// enable patch output.
    pub fn diff_renderer_for_log(
        &self,
        args: &DiffFormatArgs,
        patch: bool,
    ) -> Result<Option<DiffRenderer<'_>>, CommandError> {
        let formats = diff_util::diff_formats_for_log(self.settings(), args, patch)?;
        Ok((!formats.is_empty()).then(|| self.diff_renderer(formats)))
    }

    /// Loads diff editor from the settings.
    ///
    /// If the `tool_name` isn't specified, the default editor will be returned.
    pub fn diff_editor(
        &self,
        ui: &Ui,
        tool_name: Option<&str>,
    ) -> Result<DiffEditor, CommandError> {
        let base_ignores = self.base_ignores()?;
        let conflict_marker_style = self.env.conflict_marker_style();
        if let Some(name) = tool_name {
            Ok(DiffEditor::with_name(
                name,
                self.settings(),
                base_ignores,
                conflict_marker_style,
            )?)
        } else {
            Ok(DiffEditor::from_settings(
                ui,
                self.settings(),
                base_ignores,
                conflict_marker_style,
            )?)
        }
    }

    /// Conditionally loads diff editor from the settings.
    ///
    /// If the `tool_name` is specified, interactive session is implied.
    pub fn diff_selector(
        &self,
        ui: &Ui,
        tool_name: Option<&str>,
        force_interactive: bool,
    ) -> Result<DiffSelector, CommandError> {
        if tool_name.is_some() || force_interactive {
            Ok(DiffSelector::Interactive(self.diff_editor(ui, tool_name)?))
        } else {
            Ok(DiffSelector::NonInteractive)
        }
    }

    /// Loads 3-way merge editor from the settings.
    ///
    /// If the `tool_name` isn't specified, the default editor will be returned.
    pub fn merge_editor(
        &self,
        ui: &Ui,
        tool_name: Option<&str>,
    ) -> Result<MergeEditor, MergeToolConfigError> {
        let conflict_marker_style = self.env.conflict_marker_style();
        if let Some(name) = tool_name {
            MergeEditor::with_name(
                name,
                self.settings(),
                self.path_converter().clone(),
                conflict_marker_style,
            )
        } else {
            MergeEditor::from_settings(
                ui,
                self.settings(),
                self.path_converter().clone(),
                conflict_marker_style,
            )
        }
    }

    /// Loads text editor from the settings.
    pub fn text_editor(&self) -> Result<TextEditor, ConfigGetError> {
        TextEditor::from_settings(self.settings())
    }

    pub fn resolve_single_op(&self, op_str: &str) -> Result<Operation, OpsetEvaluationError> {
        op_walk::resolve_op_with_repo(self.repo(), op_str).block_on()
    }

    /// Resolves a revset to a single revision. Returns an error if the revset
    /// is empty or has multiple revisions.
    pub async fn resolve_single_rev(
        &self,
        ui: &Ui,
        revision_arg: &RevisionArg,
    ) -> Result<Commit, CommandError> {
        let expression = self.parse_revset(ui, revision_arg)?;
        revset_util::evaluate_revset_to_single_commit(&expression)
            .await
            .map_err(|err| {
                err.to_command_error(revision_arg.as_ref(), &self.commit_summary_template())
            })
    }

    /// Evaluates revset expressions to set of commit IDs. The
    /// returned set preserves the order of the input expressions.
    pub async fn resolve_revsets_ordered(
        &self,
        ui: &Ui,
        revision_args: &[RevisionArg],
    ) -> Result<IndexSet<CommitId>, CommandError> {
        let mut all_commits = IndexSet::new();
        for revision_arg in revision_args {
            let expression = self.parse_revset(ui, revision_arg)?;
            let mut stream = expression.evaluate_to_commit_ids().await?;
            while let Some(commit_id) = stream.try_next().await? {
                all_commits.insert(commit_id);
            }
        }
        Ok(all_commits)
    }

    /// Evaluates revset expressions to non-empty set of commit IDs. The
    /// returned set preserves the order of the input expressions.
    pub async fn resolve_some_revsets(
        &self,
        ui: &Ui,
        revision_args: &[RevisionArg],
    ) -> Result<IndexSet<CommitId>, CommandError> {
        let all_commits = self.resolve_revsets_ordered(ui, revision_args).await?;
        if all_commits.is_empty() {
            Err(user_error("Empty revision set"))
        } else {
            Ok(all_commits)
        }
    }

    pub fn parse_revset(
        &self,
        ui: &Ui,
        revision_arg: &RevisionArg,
    ) -> Result<RevsetExpressionEvaluator<'_>, CommandError> {
        let mut diagnostics = RevsetDiagnostics::new();
        let context = self.env.revset_parse_context();
        let expression = revset::parse(&mut diagnostics, revision_arg.as_ref(), &context)?;
        print_parse_diagnostics(ui, "In revset expression", &diagnostics)?;
        Ok(self.attach_revset_evaluator(expression))
    }

    /// Parses the given revset expressions and concatenates them all.
    pub fn parse_union_revsets(
        &self,
        ui: &Ui,
        revision_args: &[RevisionArg],
    ) -> Result<RevsetExpressionEvaluator<'_>, CommandError> {
        let mut diagnostics = RevsetDiagnostics::new();
        let context = self.env.revset_parse_context();
        let expressions: Vec<_> = revision_args
            .iter()
            .map(|arg| revset::parse(&mut diagnostics, arg.as_ref(), &context))
            .try_collect()?;
        print_parse_diagnostics(ui, "In revset expression", &diagnostics)?;
        let expression = RevsetExpression::union_all(&expressions);
        Ok(self.attach_revset_evaluator(expression))
    }

    pub fn attach_revset_evaluator(
        &self,
        expression: Arc<UserRevsetExpression>,
    ) -> RevsetExpressionEvaluator<'_> {
        RevsetExpressionEvaluator::new(
            self.repo().as_ref(),
            self.env.command.revset_extensions().clone(),
            self.id_prefix_context(),
            expression,
        )
    }

    pub fn id_prefix_context(&self) -> &IdPrefixContext {
        self.runner.user_repo.id_prefix_context()
    }

    /// Adds hyperlink overrides for `jj arrange`, since they do not work in the
    /// TUI.
    ///
    /// See <https://github.com/ratatui/ansi-to-tui/issues/82> and the comment
    /// in `cli/src/commands/arrange.rs`. This method should be removed once the
    /// issue is fixed.
    pub fn add_hyperlink_template_overrides_for_arrange(&mut self) {
        self.env
            .template_aliases_map
            .insert("hyperlink(url, text, fallback)", "fallback", None)
            .expect("literal template alias declaration should be valid");
        // Always use the text instead of the URL. If a user doesn't like this
        // and wants the URL to show instead, then they should use the
        // 3-argument version with `fallback`.
        self.env
            .template_aliases_map
            .insert("hyperlink(url, text)", "text", None)
            .expect("literal template alias declaration should be valid");
    }

    /// Parses template of the given language into evaluation tree.
    pub fn parse_template<'a, C, L>(
        &self,
        ui: &Ui,
        language: &L,
        template_text: &str,
    ) -> Result<TemplateRenderer<'a, C>, CommandError>
    where
        C: Clone + TemplateValue,
        L: TemplateLanguage<'a> + ?Sized,
    {
        self.env.parse_template(ui, language, template_text)
    }

    /// Parses commit template into evaluation tree.
    pub fn parse_commit_template(
        &self,
        ui: &Ui,
        template_text: &str,
    ) -> Result<TemplateRenderer<'_, Commit>, CommandError> {
        let language = self.commit_template_language();
        self.parse_template(ui, &language, template_text)
    }

    /// Parses commit template into evaluation tree.
    pub fn parse_operation_template(
        &self,
        ui: &Ui,
        template_text: &str,
    ) -> Result<TemplateRenderer<'_, Operation>, CommandError> {
        let language = self.operation_template_language();
        self.parse_template(ui, &language, template_text)
    }

    /// Creates commit template language environment for this workspace.
    pub fn commit_template_language(&self) -> CommitTemplateLanguage<'_> {
        self.env
            .commit_template_language(self.repo().as_ref(), self.id_prefix_context())
    }

    /// Creates operation template language environment for this workspace.
    pub fn operation_template_language(&self) -> OperationTemplateLanguage {
        OperationTemplateLanguage::new(
            self.runner.workspace.repo_loader(),
            Some(self.repo().op_id()),
            self.env.cwd(),
            self.env.operation_template_extensions(),
        )
    }

    /// Template for one-line summary of a commit.
    pub fn commit_summary_template(&self) -> TemplateRenderer<'_, Commit> {
        let language = self.commit_template_language();
        self.env
            .reparse_valid_template(&language, &self.env.commit_summary_template_text)
            .labeled(["commit"])
    }

    /// Template for one-line summary of an operation.
    pub fn operation_summary_template(&self) -> TemplateRenderer<'_, Operation> {
        let language = self.operation_template_language();
        self.env
            .reparse_valid_template(&language, &self.env.op_summary_template_text)
            .labeled(["operation"])
    }

    pub fn short_change_id_template(&self) -> TemplateRenderer<'_, Commit> {
        let language = self.commit_template_language();
        self.env
            .reparse_valid_template(&language, SHORT_CHANGE_ID_TEMPLATE_TEXT)
            .labeled(["commit"])
    }

    /// Returns one-line summary of the given `commit`.
    ///
    /// Use `write_commit_summary()` to get colorized output. Use
    /// `commit_summary_template()` if you have many commits to process.
    pub fn format_commit_summary(&self, commit: &Commit) -> String {
        let output = self.commit_summary_template().format_plain_text(commit);
        output.into_string_lossy()
    }

    /// Writes one-line summary of the given `commit`.
    ///
    /// Use `commit_summary_template()` if you have many commits to process.
    #[instrument(skip_all)]
    pub fn write_commit_summary(
        &self,
        formatter: &mut dyn Formatter,
        commit: &Commit,
    ) -> std::io::Result<()> {
        self.commit_summary_template().format(commit, formatter)
    }

    pub async fn check_rewritable<'a>(
        &self,
        commits: impl IntoIterator<Item = &'a CommitId>,
    ) -> Result<(), CommandError> {
        let commit_ids = commits.into_iter().cloned().collect_vec();
        let to_rewrite_expr = RevsetExpression::commits(commit_ids);
        self.check_rewritable_expr(&to_rewrite_expr).await
    }

    pub async fn check_rewritable_expr(
        &self,
        to_rewrite_expr: &Arc<ResolvedRevsetExpression>,
    ) -> Result<(), CommandError> {
        let repo = self.repo().as_ref();
        let immutable_expr = self
            .env
            .base
            .resolve_immutable_expression(repo, self.runner.options.ignore_immutable)
            .await?;
        let Some(commit_id) = immutable_expr
            .intersection(to_rewrite_expr)
            .evaluate(repo)?
            .stream()
            .try_next()
            .await?
        else {
            return Ok(());
        };
        let error = if &commit_id == repo.store().root_commit_id() {
            user_error(format!("The root commit {commit_id:.12} is immutable"))
        } else {
            let mut error = user_error(format!("Commit {commit_id:.12} is immutable"));
            let commit = repo.store().get_commit_async(&commit_id).await?;
            error.add_formatted_hint_with(|formatter| {
                write!(formatter, "Could not modify commit: ")?;
                self.write_commit_summary(formatter, &commit)?;
                Ok(())
            });
            error.add_hint("Immutable commits are used to protect shared history.");
            error.add_hint(indoc::indoc! {"
                For more information, see:
                      - https://docs.jj-vcs.dev/latest/config/#set-of-immutable-commits
                      - `jj help -k config`, \"Set of immutable commits\""});

            let (lower_bound, upper_bound) = immutable_expr
                .intersection(&to_rewrite_expr.descendants())
                .evaluate(repo)?
                .count_estimate()
                .await?;
            let exact = upper_bound == Some(lower_bound);
            let or_more = if exact { "" } else { " or more" };
            error.add_hint(format!(
                "This operation would rewrite {lower_bound}{or_more} immutable commits."
            ));

            error
        };
        Err(error)
    }

    fn reporter(&self) -> WorkspaceReporter<'_> {
        WorkspaceReporter { env: &self.env }
    }

    async fn print_updated_working_copy_stats(
        &self,
        ui: &Ui,
        maybe_old_commit: Option<&Commit>,
        new_commit: &Commit,
        stats: &CheckoutStats,
    ) -> Result<(), CommandError> {
        self.reporter()
            .print_updated_working_copy_stats(
                ui,
                self.repo().as_ref(),
                self.id_prefix_context(),
                maybe_old_commit,
                new_commit,
                stats,
            )
            .await
    }

    pub async fn report_repo_conflicts(
        &self,
        ui: &Ui,
        fmt: &mut dyn Formatter,
        repo: &ReadonlyRepo,
        conflicted_commits: Vec<CommitId>,
    ) -> Result<(), CommandError> {
        self.reporter()
            .report_repo_conflicts(ui, fmt, repo, self.id_prefix_context(), conflicted_commits)
            .await
    }

    pub fn start_transaction(&mut self) -> WorkspaceCommandTransaction<'_> {
        let tx = self
            .runner
            .options
            .start_transaction(self.repo(), self.workspace_name());
        let id_prefix_context = self.runner.user_repo.id_prefix_context().clone();
        WorkspaceCommandTransaction {
            helper: self,
            tx,
            id_prefix_context,
        }
    }

    /// Identifies bookmarks which are eligible to be moved automatically
    /// during `jj commit` and `jj new`. Whether a bookmark is eligible is
    /// determined by its target and the user and repo config for
    /// "advance-bookmarks".
    ///
    /// Returns a Vec of bookmarks in `repo` that point to any of the `from`
    /// commits and that are eligible to advance. The `from` commits are
    /// typically the parents of the target commit of `jj commit` or `jj new`.
    ///
    /// Bookmarks are not moved until
    /// `WorkspaceCommandTransaction::advance_bookmarks()` is called with the
    /// `AdvanceableBookmark`s returned by this function.
    ///
    /// Returns an empty `std::Vec` if no bookmarks are eligible to advance.
    pub fn get_advanceable_bookmarks<'a>(
        &self,
        ui: &Ui,
        from: impl IntoIterator<Item = &'a CommitId>,
    ) -> Result<Vec<AdvanceableBookmark>, CommandError> {
        let Some(ab_matcher) = load_advance_bookmarks_matcher(ui, self.settings())? else {
            // Return early if we know that there's no work to do.
            return Ok(Vec::new());
        };

        let mut advanceable_bookmarks = Vec::new();
        for from_commit in from {
            for (name, _) in self.repo().view().local_bookmarks_for_commit(from_commit) {
                if ab_matcher.is_match(name.as_str()) {
                    advanceable_bookmarks.push(AdvanceableBookmark {
                        name: name.to_owned(),
                        old_commit_id: from_commit.clone(),
                    });
                }
            }
        }

        Ok(advanceable_bookmarks)
    }
}

#[cfg(feature = "git")]
pub async fn export_working_copy_changes_to_git(
    ui: &Ui,
    mut_repo: &mut MutableRepo,
    workspace_root: &Path,
    old_tree: &MergedTree,
    new_tree: &MergedTree,
) -> Result<(), CommandError> {
    let repo = mut_repo.base_repo().as_ref();
    jj_lib::git::update_intent_to_add(repo, workspace_root, old_tree, new_tree).await?;
    let stats = jj_lib::git::export_refs(mut_repo)?;
    crate::git_util::print_git_export_stats(ui, &stats)?;
    Ok(())
}
#[cfg(not(feature = "git"))]
pub async fn export_working_copy_changes_to_git(
    _ui: &Ui,
    _mut_repo: &mut MutableRepo,
    _workspace_root: &Path,
    _old_tree: &MergedTree,
    _new_tree: &MergedTree,
) -> Result<(), CommandError> {
    Ok(())
}

#[cfg(feature = "git")]
async fn try_reset_git_head(
    event_handler: &mut dyn RunnerEventHandler,
    mut_repo: &mut MutableRepo,
    workspace_name: &WorkspaceName,
    workspace_root: &Path,
    diff_wc_commit: (Option<&Commit>, &Commit),
    _git_import_export_lock: &GitImportExportLock,
) -> Result<(), RunnerError> {
    // Export Git HEAD while holding the git-head lock to prevent races:
    // - Between two finish_transaction calls updating HEAD
    // - With import_git_head importing HEAD concurrently
    // This can still fail if HEAD was updated concurrently by another jj
    // process (overlapping transaction) or a non-jj process (e.g., git
    // checkout). In that case, the actual state will be imported on the next
    // snapshot.
    match jj_lib::git::reset_head(mut_repo, workspace_name, workspace_root, diff_wc_commit).await {
        Ok(()) => Ok(()),
        Err(err @ jj_lib::git::GitResetHeadError::UpdateHeadRef(_)) => {
            event_handler
                .event(RunnerEvent::GitHeadResetFailed(err))
                .await
                .map_err(RunnerError::EventHandling)?;
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

/// Reports changes to the repo and the working copy using the workspace's
/// templates.
struct WorkspaceReporter<'a> {
    env: &'a WorkspaceCommandEnvironment,
}

impl WorkspaceReporter<'_> {
    fn commit_summary_template<'b>(
        &'b self,
        ui: &Ui,
        repo: &'b dyn Repo,
        id_prefix_context: &'b IdPrefixContext,
    ) -> Result<TemplateRenderer<'b, Commit>, CommandError> {
        let language = self.env.commit_template_language(repo, id_prefix_context);
        let template = self
            .env
            .parse_template(ui, &language, &self.env.commit_summary_template_text)?
            .labeled(["commit"]);
        Ok(template)
    }

    fn short_change_id_template<'b>(
        &'b self,
        ui: &Ui,
        repo: &'b dyn Repo,
        id_prefix_context: &'b IdPrefixContext,
    ) -> Result<TemplateRenderer<'b, Commit>, CommandError> {
        let language = self.env.commit_template_language(repo, id_prefix_context);
        let template = self
            .env
            .parse_template(ui, &language, SHORT_CHANGE_ID_TEMPLATE_TEXT)?
            .labeled(["commit"]);
        Ok(template)
    }

    async fn print_updated_working_copy_stats(
        &self,
        ui: &Ui,
        repo: &dyn Repo,
        id_prefix_context: &IdPrefixContext,
        maybe_old_commit: Option<&Commit>,
        new_commit: &Commit,
        stats: &CheckoutStats,
    ) -> Result<(), CommandError> {
        if Some(new_commit) != maybe_old_commit
            && let Some(mut formatter) = ui.status_formatter()
        {
            let template = self.commit_summary_template(ui, repo, id_prefix_context)?;
            write!(formatter, "Working copy  (@) now at: ")?;
            template.format(new_commit, formatter.as_mut())?;
            writeln!(formatter)?;
            for parent in new_commit.parents().block_on()? {
                //                "Working copy  (@) now at: "
                write!(formatter, "Parent commit (@-)      : ")?;
                template.format(&parent, formatter.as_mut())?;
                writeln!(formatter)?;
            }
        }
        print_checkout_stats(ui, stats, new_commit)?;
        if Some(new_commit) != maybe_old_commit
            && let Some(mut formatter) = ui.status_formatter()
            && new_commit.has_conflict()
        {
            let conflicts = new_commit.tree().conflicts().collect().await;
            writeln!(
                formatter.labeled("warning").with_heading("Warning: "),
                "There are unresolved conflicts at these paths:"
            )?;
            print_conflicted_paths(conflicts, formatter.as_mut(), self.env.path_converter())?;
        }
        Ok(())
    }

    async fn report_repo_changes(
        &self,
        ui: &Ui,
        old_repo: &ReadonlyRepo,
        new_repo: &ReadonlyRepo,
        id_prefix_context: &IdPrefixContext,
    ) -> Result<(), CommandError> {
        let Some(mut fmt) = ui.status_formatter() else {
            return Ok(());
        };
        let old_view = old_repo.view();
        let new_view = new_repo.view();

        let workspace_name = self.env.workspace_name();
        if old_view.wc_commit_ids().contains_key(workspace_name)
            && !new_view.wc_commit_ids().contains_key(workspace_name)
        {
            writeln!(
                fmt.labeled("warning").with_heading("Warning: "),
                "The current workspace '{}' no longer exists after this operation. The working \
                 copy was left untouched.",
                workspace_name.as_symbol(),
            )?;
            writeln!(
                fmt.labeled("hint").with_heading("Hint: "),
                "Restore to an operation that contains the workspace (e.g. `jj undo` or `jj \
                 redo`).",
            )?;
        }

        let old_heads = RevsetExpression::commits(old_view.heads().iter().cloned().collect());
        let new_heads = RevsetExpression::commits(new_view.heads().iter().cloned().collect());
        // Filter the revsets by conflicts instead of reading all commits and doing the
        // filtering here. That way, we can afford to evaluate the revset even if there
        // are millions of commits added to the repo, assuming the revset engine can
        // efficiently skip non-conflicting commits. Filter out empty commits mostly so
        // `jj new <conflicted commit>` doesn't result in a message about new conflicts.
        let conflicts = RevsetExpression::filter(RevsetFilterPredicate::HasConflict)
            .filtered(RevsetFilterPredicate::File(FilesetExpression::all()));
        let removed_conflicts_expr = new_heads.range(&old_heads).intersection(&conflicts);
        let added_conflicts_expr = old_heads.range(&new_heads).intersection(&conflicts);

        let get_commits =
            async |expr: Arc<ResolvedRevsetExpression>| -> Result<Vec<Commit>, CommandError> {
                let commits = expr
                    .evaluate(new_repo)?
                    .stream()
                    .commits(new_repo.store())
                    .try_collect()
                    .await?;
                Ok(commits)
            };
        let removed_conflict_commits = get_commits(removed_conflicts_expr).await?;
        let added_conflict_commits = get_commits(added_conflicts_expr).await?;

        fn commits_by_change_id(commits: &[Commit]) -> IndexMap<&ChangeId, Vec<&Commit>> {
            let mut result: IndexMap<&ChangeId, Vec<&Commit>> = IndexMap::new();
            for commit in commits {
                result.entry(commit.change_id()).or_default().push(commit);
            }
            result
        }
        let removed_conflicts_by_change_id = commits_by_change_id(&removed_conflict_commits);
        let added_conflicts_by_change_id = commits_by_change_id(&added_conflict_commits);
        let mut resolved_conflicts_by_change_id = removed_conflicts_by_change_id.clone();
        resolved_conflicts_by_change_id
            .retain(|change_id, _commits| !added_conflicts_by_change_id.contains_key(change_id));
        let mut new_conflicts_by_change_id = added_conflicts_by_change_id.clone();
        new_conflicts_by_change_id
            .retain(|change_id, _commits| !removed_conflicts_by_change_id.contains_key(change_id));

        // TODO: Also report new divergence and maybe resolved divergence
        if !resolved_conflicts_by_change_id.is_empty() {
            // TODO: Report resolved and abandoned numbers separately. However,
            // that involves resolving the change_id among the visible commits in the new
            // repo, which isn't currently supported by Google's revset engine.
            let num_resolved: usize = resolved_conflicts_by_change_id
                .values()
                .map(|commits| commits.len())
                .sum();
            writeln!(
                fmt,
                "Existing conflicts were resolved or abandoned from {num_resolved} commits."
            )?;
        }
        if !new_conflicts_by_change_id.is_empty() {
            let num_conflicted: usize = new_conflicts_by_change_id
                .values()
                .map(|commits| commits.len())
                .sum();
            writeln!(fmt, "New conflicts appeared in {num_conflicted} commits:")?;
            print_updated_commits(
                fmt.as_mut(),
                &self.commit_summary_template(ui, new_repo, id_prefix_context)?,
                new_conflicts_by_change_id.values().flatten().copied(),
            )?;
        }

        // Hint that the user might want to `jj new` to the first conflict commit to
        // resolve conflicts. Only show the hints if there were any new or resolved
        // conflicts, and only if there are still some conflicts.
        if !(added_conflict_commits.is_empty()
            || resolved_conflicts_by_change_id.is_empty() && new_conflicts_by_change_id.is_empty())
        {
            // If the user just resolved some conflict and squashed them in, there won't be
            // any new conflicts. Clarify to them that there are still some other conflicts
            // to resolve. (We don't mention conflicts in commits that weren't affected by
            // the operation, however.)
            if new_conflicts_by_change_id.is_empty() {
                writeln!(
                    fmt,
                    "There are still unresolved conflicts in rebased descendants.",
                )?;
            }

            self.report_repo_conflicts(
                ui,
                fmt.as_mut(),
                new_repo,
                id_prefix_context,
                added_conflict_commits
                    .iter()
                    .map(|commit| commit.id().clone())
                    .collect(),
            )
            .await?;
        }

        Ok(())
    }

    async fn report_repo_conflicts(
        &self,
        ui: &Ui,
        fmt: &mut dyn Formatter,
        repo: &ReadonlyRepo,
        id_prefix_context: &IdPrefixContext,
        conflicted_commits: Vec<CommitId>,
    ) -> Result<(), CommandError> {
        if !self
            .env
            .base
            .settings()
            .get_bool("hints.resolving-conflicts")?
            || conflicted_commits.is_empty()
        {
            return Ok(());
        }

        let only_one_conflicted_commit = conflicted_commits.len() == 1;
        let root_conflicts_revset = RevsetExpression::commits(conflicted_commits)
            .roots()
            .evaluate(repo)?;

        let root_conflict_commits: Vec<_> = root_conflicts_revset
            .stream()
            .commits(repo.store())
            .try_collect()
            .await?;

        // The common part of these strings is not extracted, to avoid i18n issues.
        let instruction = if only_one_conflicted_commit {
            indoc! {"
            To resolve the conflicts, start by creating a commit on top of
            the conflicted commit:
            "}
        } else if root_conflict_commits.len() == 1 {
            indoc! {"
            To resolve the conflicts, start by creating a commit on top of
            the first conflicted commit:
            "}
        } else {
            indoc! {"
            To resolve the conflicts, start by creating a commit on top of
            one of the first conflicted commits:
            "}
        };
        write!(fmt.labeled("hint").with_heading("Hint: "), "{instruction}")?;
        let format_short_change_id = self.short_change_id_template(ui, repo, id_prefix_context)?;
        {
            let mut fmt = fmt.labeled("hint");
            for commit in &root_conflict_commits {
                write!(fmt, "  jj new ")?;
                format_short_change_id.format(commit, *fmt)?;
                writeln!(fmt)?;
            }
        }
        writedoc!(
            fmt.labeled("hint"),
            "
            Then use `jj resolve`, or edit the conflict markers in the file directly.
            Once the conflicts are resolved, you can inspect the result with `jj diff`.
            Then run `jj squash` to move the resolution into the conflicted commit.
            ",
        )?;
        Ok(())
    }
}

/// An ongoing [`Transaction`] tied to a particular workspace.
///
/// `WorkspaceCommandTransaction`s are created with
/// [`WorkspaceCommandHelper::start_transaction`] and committed with
/// [`WorkspaceCommandTransaction::finish`]. The inner `Transaction` can also be
/// extracted using [`WorkspaceCommandTransaction::into_inner`] in situations
/// where finer-grained control over the `Transaction` is necessary.
#[must_use]
pub struct WorkspaceCommandTransaction<'a> {
    helper: &'a mut WorkspaceCommandHelper,
    tx: Transaction,
    /// Context for the current MutableRepo state. Its index is built lazily.
    id_prefix_context: Arc<IdPrefixContext>,
}

impl WorkspaceCommandTransaction<'_> {
    /// Workspace helper that may use the base repo.
    pub fn base_workspace_helper(&self) -> &WorkspaceCommandHelper {
        self.helper
    }

    /// Settings for this workspace.
    pub fn settings(&self) -> &UserSettings {
        self.helper.settings()
    }

    pub fn base_repo(&self) -> &Arc<ReadonlyRepo> {
        self.tx.base_repo()
    }

    pub fn repo(&self) -> &MutableRepo {
        self.tx.repo()
    }

    pub fn repo_mut(&mut self) -> &mut MutableRepo {
        self.invalidate_id_prefix_context();
        self.tx.repo_mut()
    }

    /// Attributes the operation to the given workspace instead of the
    /// helper's workspace.
    pub fn set_workspace_name(&mut self, workspace_name: &WorkspaceName) {
        self.tx.set_workspace_name(workspace_name);
    }

    pub fn check_out(&mut self, commit: &Commit) -> Result<Commit, CheckOutCommitError> {
        let name = self.helper.workspace_name().to_owned();
        self.invalidate_id_prefix_context();
        self.tx.repo_mut().check_out(name, commit).block_on()
    }

    pub fn edit(&mut self, commit: &Commit) -> Result<(), EditCommitError> {
        let name = self.helper.workspace_name().to_owned();
        self.invalidate_id_prefix_context();
        self.tx.repo_mut().edit(name, commit).block_on()
    }

    fn invalidate_id_prefix_context(&mut self) {
        self.id_prefix_context = Arc::new(self.helper.env.new_id_prefix_context());
    }

    pub fn format_commit_summary(&self, commit: &Commit) -> String {
        let output = self.commit_summary_template().format_plain_text(commit);
        output.into_string_lossy()
    }

    pub fn write_commit_summary(
        &self,
        formatter: &mut dyn Formatter,
        commit: &Commit,
    ) -> std::io::Result<()> {
        self.commit_summary_template().format(commit, formatter)
    }

    /// Template for one-line summary of a commit within transaction.
    pub fn commit_summary_template(&self) -> TemplateRenderer<'_, Commit> {
        let language = self.commit_template_language();
        self.helper
            .env
            .reparse_valid_template(&language, &self.helper.env.commit_summary_template_text)
            .labeled(["commit"])
    }

    /// Creates commit template language environment capturing the current
    /// transaction state.
    pub fn commit_template_language(&self) -> CommitTemplateLanguage<'_> {
        self.helper
            .env
            .commit_template_language(self.tx.repo(), &self.id_prefix_context)
    }

    /// Parses commit template with the current transaction state.
    pub fn parse_commit_template(
        &self,
        ui: &Ui,
        template_text: &str,
    ) -> Result<TemplateRenderer<'_, Commit>, CommandError> {
        let language = self.commit_template_language();
        self.helper.env.parse_template(ui, &language, template_text)
    }

    pub async fn finish(self, ui: &Ui, description: impl Into<String>) -> Result<(), CommandError> {
        let Self { helper, tx, .. } = self;
        helper.finish_transaction(ui, tx, description).await?;
        Ok(())
    }

    /// Returns the wrapped [`Transaction`] for circumstances where
    /// finer-grained control is needed. The caller becomes responsible for
    /// finishing the `Transaction`, including rebasing descendants and updating
    /// the working copy, if applicable.
    pub fn into_inner(self) -> Transaction {
        self.tx
    }

    /// Moves each bookmark in `bookmarks` from an old commit it's associated
    /// with (configured by `get_advanceable_bookmarks`) to the `move_to`
    /// commit. If the bookmark is conflicted before the update, it will
    /// remain conflicted after the update, but the conflict will involve
    /// the `move_to` commit instead of the old commit.
    pub async fn advance_bookmarks(
        &mut self,
        bookmarks: Vec<AdvanceableBookmark>,
        move_to: &CommitId,
    ) -> Result<(), CommandError> {
        for bookmark in bookmarks {
            // This removes the old commit ID from the bookmark's RefTarget and
            // replaces it with the `move_to` ID.
            self.repo_mut()
                .merge_local_bookmark(
                    &bookmark.name,
                    &RefTarget::normal(bookmark.old_commit_id),
                    &RefTarget::normal(move_to.clone()),
                )
                .await?;
        }
        Ok(())
    }
}

pub fn find_workspace_dir(cwd: &Path) -> &Path {
    cwd.ancestors()
        .find(|path| path.join(".jj").is_dir())
        .unwrap_or(cwd)
}

fn map_workspace_load_error(err: WorkspaceLoadError, user_wc_path: Option<&str>) -> CommandError {
    match err {
        WorkspaceLoadError::NoWorkspaceHere(wc_path) => {
            // Prefer user-specified path instead of absolute wc_path if any.
            let short_wc_path = user_wc_path.map_or(wc_path.as_ref(), Path::new);
            let message = format!(r#"There is no jj repo in "{}""#, short_wc_path.display());
            let git_dir = wc_path.join(".git");
            if git_dir.is_dir() {
                user_error(message).hinted(
                    "It looks like this is a git repo. You can create a jj repo backed by it by \
                     running this:
jj git init",
                )
            } else {
                user_error(message)
            }
        }
        WorkspaceLoadError::RepoDoesNotExist(repo_dir) => user_error(format!(
            "The repository directory at {} is missing. Was it moved?",
            repo_dir.display(),
        )),
        WorkspaceLoadError::StoreLoadError(err @ StoreLoadError::UnsupportedType { .. }) => {
            internal_error_with_message(
                "This version of the jj binary doesn't support this type of repo",
                err,
            )
        }
        WorkspaceLoadError::StoreLoadError(
            err @ (StoreLoadError::ReadError { .. } | StoreLoadError::Backend(_)),
        ) => internal_error_with_message("The repository appears broken or inaccessible", err),
        WorkspaceLoadError::StoreLoadError(StoreLoadError::Signing(err)) => user_error(err),
        WorkspaceLoadError::WorkingCopyState(err) => internal_error(err),
        WorkspaceLoadError::DecodeRepoPath(_) | WorkspaceLoadError::Path(_) => user_error(err),
    }
}

pub fn start_repo_transaction(
    repo: &Arc<ReadonlyRepo>,
    workspace_name: &WorkspaceName,
    string_args: &[String],
) -> Transaction {
    let mut tx = repo.start_transaction();
    tx.set_workspace_name(workspace_name);
    for (key, value) in command_args_to_transaction_attribute(string_args) {
        tx.set_attribute(key, value);
    }
    tx
}

fn command_args_to_transaction_attribute(command_args: &[String]) -> Vec<(String, String)> {
    if command_args.is_empty() {
        return vec![];
    }
    // TODO: Either do better shell-escaping here or store the values in some list
    // type (which we currently don't have).
    let shell_escape = |arg: &String| {
        if arg.as_bytes().iter().all(|b| {
            matches!(b,
                b'A'..=b'Z'
                | b'a'..=b'z'
                | b'0'..=b'9'
                | b','
                | b'-'
                | b'.'
                | b'/'
                | b':'
                | b'@'
                | b'_'
            )
        }) {
            arg.clone()
        } else {
            format!("'{}'", arg.replace('\'', "\\'"))
        }
    };
    let mut quoted_strings = vec!["jj".to_string()];
    quoted_strings.extend(command_args.iter().skip(1).map(shell_escape));
    vec![("args".to_string(), quoted_strings.join(" "))]
}

async fn rebase_mutable_descendants(
    env: &WorkspaceEnvironment,
    options: &RunnerOptions,
    tx: &mut Transaction,
) -> Result<usize, RunnerError> {
    // Commands like "jj git fetch" can update immutable commits to reflect the
    // remote changes. Their immutable descendants shouldn't be rebased. We use
    // tx.base_repo() here because we're interested in existing immutable
    // commits that are still reachable.
    let mut num_rebased = 0;
    let immutable = env
        .resolve_immutable_expression(tx.base_repo().as_ref(), options.ignore_immutable)
        .await?;
    tx.repo_mut()
        .rebase_descendants_with_options(
            &immutable,
            &RebaseOptions::default(),
            |_old_commit, _rebased_commit| num_rebased += 1,
        )
        .await?;
    Ok(num_rebased)
}

/// Check if the working copy is stale and reload the repo if the repo is ahead
/// of the working copy.
///
/// Returns Ok(None) if the workspace doesn't exist in the repo (presumably
/// because it was deleted).
async fn handle_stale_working_copy(
    locked_wc: &mut dyn LockedWorkingCopy,
    repo: Arc<ReadonlyRepo>,
    workspace_name: &WorkspaceName,
) -> Result<Option<(Arc<ReadonlyRepo>, Commit)>, RunnerError> {
    let get_wc_commit = |repo: &ReadonlyRepo| -> BackendResult<Option<_>> {
        repo.view()
            .get_wc_commit_id(workspace_name)
            .map(|id| repo.store().get_commit(id))
            .transpose()
    };
    let Some(wc_commit) = get_wc_commit(&repo)? else {
        return Ok(None);
    };
    let old_op_id = locked_wc.old_operation_id().clone();
    match WorkingCopyFreshness::check_stale(locked_wc, &wc_commit, &repo).await {
        Ok(WorkingCopyFreshness::Fresh) => Ok(Some((repo, wc_commit))),
        Ok(WorkingCopyFreshness::Updated(wc_operation)) => {
            let repo = repo.reload_at(&wc_operation).await?;
            if let Some(wc_commit) = get_wc_commit(&repo)? {
                Ok(Some((repo, wc_commit)))
            } else {
                Ok(None)
            }
        }
        Ok(WorkingCopyFreshness::WorkingCopyStale) => Err(StaleWorkingCopyError::Stale {
            wc_op_id: old_op_id,
        }
        .into()),
        Ok(WorkingCopyFreshness::SiblingOperation) => {
            Err(StaleWorkingCopyError::SiblingOperation {
                repo_op_id: repo.op_id().clone(),
                wc_op_id: old_op_id,
            }
            .into())
        }
        Err(err @ OpStoreError::ObjectNotFound { .. }) => {
            Err(StaleWorkingCopyError::OperationNotFound(err).into())
        }
        Err(err) => Err(err.into()),
    }
}

async fn update_stale_working_copy(
    mut locked_ws: LockedWorkspace<'_>,
    op_id: OperationId,
    stale_commit: &Commit,
    new_commit: &Commit,
) -> Result<CheckoutStats, CommandError> {
    // The same check as start_working_copy_mutation(), but with the stale
    // working-copy commit.
    if stale_commit.tree().tree_ids_and_labels()
        != locked_ws.locked_wc().old_tree().tree_ids_and_labels()
    {
        return Err(RunnerError::ConcurrentWorkingCopyOperation.into());
    }
    let stats = locked_ws
        .locked_wc()
        .check_out(new_commit)
        .await
        .map_err(|err| {
            internal_error_with_message(
                format!("Failed to check out commit {}", new_commit.id().hex()),
                err,
            )
        })?;
    locked_ws.finish(op_id).await?;

    Ok(stats)
}

/// Prints a list of commits by the given summary template. The list may be
/// elided. Use this to show created, rewritten, or abandoned commits.
pub fn print_updated_commits<'a>(
    formatter: &mut dyn Formatter,
    template: &TemplateRenderer<Commit>,
    commits: impl IntoIterator<Item = &'a Commit>,
) -> io::Result<()> {
    let mut commits = commits.into_iter().fuse();
    for commit in commits.by_ref().take(10) {
        write!(formatter, "  ")?;
        template.format(commit, formatter)?;
        writeln!(formatter)?;
    }
    if commits.next().is_some() {
        writeln!(formatter, "  ...")?;
    }
    Ok(())
}

#[instrument(skip_all)]
pub fn print_conflicted_paths(
    conflicts: Vec<(RepoPathBuf, BackendResult<MergedTreeValue>)>,
    formatter: &mut dyn Formatter,
    path_converter: &RepoPathUiConverter,
) -> Result<(), CommandError> {
    let formatted_paths = conflicts
        .iter()
        .map(|(path, _conflict)| path_converter.format_file_path(path))
        .collect_vec();
    let max_path_len = formatted_paths.iter().map(|p| p.len()).max().unwrap_or(0);
    let formatted_paths = formatted_paths
        .into_iter()
        .map(|p| format!("{:width$}", p, width = max_path_len.min(32) + 3));

    for ((_, conflict), formatted_path) in std::iter::zip(conflicts, formatted_paths) {
        // TODO: Display the error for the path instead of failing the whole command if
        // `conflict` is an error?
        let conflict = conflict?.simplify();
        let sides = conflict.num_sides();
        let n_adds = conflict.adds().flatten().count();
        let deletions = sides - n_adds;

        let mut seen_objects = BTreeMap::new(); // Sort for consistency and easier testing
        if deletions > 0 {
            seen_objects.insert(
                format!(
                    // Starting with a number sorts this first
                    "{deletions} deletion{}",
                    if deletions > 1 { "s" } else { "" }
                ),
                "normal", // Deletions don't interfere with `jj resolve` or diff display
            );
        }
        // TODO: We might decide it's OK for `jj resolve` to ignore special files in the
        // `removes` of a conflict (see e.g. https://github.com/jj-vcs/jj/pull/978). In
        // that case, `conflict.removes` should be removed below.
        for term in itertools::chain(conflict.removes(), conflict.adds()).flatten() {
            seen_objects.insert(
                match term {
                    TreeValue::File {
                        executable: false, ..
                    } => continue,
                    TreeValue::File {
                        executable: true, ..
                    } => "an executable",
                    TreeValue::Symlink(_) => "a symlink",
                    TreeValue::Tree(_) => "a directory",
                    TreeValue::GitSubmodule(_) => "a git submodule",
                }
                .to_string(),
                "difficult",
            );
        }

        write!(formatter, "{formatted_path} ")?;
        {
            let mut formatter = formatter.labeled("conflict_description");
            let print_pair = |formatter: &mut dyn Formatter, (text, label): &(String, &str)| {
                write!(formatter.labeled(label), "{text}")
            };
            print_pair(
                *formatter,
                &(
                    format!("{sides}-sided"),
                    if sides > 2 { "difficult" } else { "normal" },
                ),
            )?;
            write!(formatter, " conflict")?;

            if !seen_objects.is_empty() {
                write!(formatter, " including ")?;
                let seen_objects = seen_objects.into_iter().collect_vec();
                match &seen_objects[..] {
                    [] => unreachable!(),
                    [only] => print_pair(*formatter, only)?,
                    [first, middle @ .., last] => {
                        print_pair(*formatter, first)?;
                        for pair in middle {
                            write!(formatter, ", ")?;
                            print_pair(*formatter, pair)?;
                        }
                        write!(formatter, " and ")?;
                        print_pair(*formatter, last)?;
                    }
                }
            }
        }
        writeln!(formatter)?;
    }
    Ok(())
}

/// Build human-readable messages explaining why the file was not tracked
fn build_untracked_reason_message(reason: &UntrackedReason) -> Option<String> {
    match reason {
        UntrackedReason::FileTooLarge { size, max_size } => {
            // Show both exact and human bytes sizes to avoid something
            // like '1.0MiB, maximum size allowed is ~1.0MiB'
            let size_approx = HumanByteSize(*size);
            let max_size_approx = HumanByteSize(*max_size);
            Some(format!(
                "{size_approx} ({size} bytes); the maximum size allowed is {max_size_approx} \
                 ({max_size} bytes)",
            ))
        }
        // Paths with UntrackedReason::FileNotAutoTracked shouldn't be warned about
        // every time we make a snapshot. These paths will be printed by
        // "jj status" instead.
        UntrackedReason::FileNotAutoTracked => None,
    }
}

/// Print a warning to the user, listing untracked files that he may care about
pub fn print_untracked_files(
    ui: &Ui,
    untracked_paths: &BTreeMap<RepoPathBuf, UntrackedReason>,
    path_converter: &RepoPathUiConverter,
) -> io::Result<()> {
    let mut untracked_paths = untracked_paths
        .iter()
        .filter_map(|(path, reason)| build_untracked_reason_message(reason).map(|m| (path, m)))
        .peekable();

    if untracked_paths.peek().is_some() {
        writeln!(ui.warning_default(), "Refused to snapshot some files:")?;
        let mut formatter = ui.stderr_formatter();
        for (path, message) in untracked_paths {
            let ui_path = path_converter.format_file_path(path);
            writeln!(formatter, "  {ui_path}: {message}")?;
        }
    }

    Ok(())
}

/// Print a warning listing paths that were skipped because their names aren't
/// valid UTF-8.
fn print_invalid_utf8_paths(
    ui: &Ui,
    paths: &BTreeSet<(RepoPathBuf, OsString)>,
    path_converter: &RepoPathUiConverter,
) -> io::Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    writeln!(
        ui.warning_default(),
        "Skipped some paths because they are not valid UTF-8:"
    )?;
    let mut formatter = ui.stderr_formatter();
    for (dir, name) in paths {
        writeln!(
            formatter,
            "  {}: {name:?}",
            path_converter.format_file_path(dir)
        )?;
    }
    Ok(())
}

pub fn print_snapshot_stats(
    ui: &Ui,
    stats: &SnapshotStats,
    path_converter: &RepoPathUiConverter,
) -> io::Result<()> {
    print_untracked_files(ui, &stats.untracked_paths, path_converter)?;
    print_invalid_utf8_paths(ui, &stats.invalid_utf8_paths, path_converter)?;

    let large_files_sizes = stats
        .untracked_paths
        .values()
        .filter_map(|reason| match reason {
            UntrackedReason::FileTooLarge { size, .. } => Some(size),
            UntrackedReason::FileNotAutoTracked => None,
        });
    if let Some(size) = large_files_sizes.max() {
        print_large_file_hint(ui, *size, None)?;
    }
    Ok(())
}

/// Prints a hint about how to handle large files that were refused during
/// snapshot.
///
/// If `large_files` is provided, the hint will include file-track-specific
/// options like `--include-ignored`. Otherwise, it shows a simpler hint
/// suitable for general snapshot operations.
pub fn print_large_file_hint(
    ui: &Ui,
    max_size: u64,
    large_files: Option<&[String]>,
) -> io::Result<()> {
    let (command, extra) = large_files
        .map(|files| {
            let files_list = files.iter().map(|s| shell_quote(s)).join(" ");
            let command = format!("file track {files_list}");
            let extra = format!(
                r"
  * Run `jj file track --include-ignored {files_list}`
    This will track the file(s) regardless of size."
            );
            (command, extra)
        })
        .unwrap_or(("status".to_string(), String::new()));

    writedoc!(
        ui.hint_default(),
        r"
        This is to prevent large files from being added by accident. To fix this:
          * Add the file(s) to `.gitignore`
          * Run `jj config set --repo snapshot.max-new-file-size {max_size}`
            This will increase the maximum file size allowed for new files, in this repository only.
          * Run `jj --config snapshot.max-new-file-size={max_size} {command}`
            This will increase the maximum file size allowed for new files, for this command only.{extra}
        "
    )?;
    Ok(())
}

pub fn print_checkout_stats(
    ui: &Ui,
    stats: &CheckoutStats,
    new_commit: &Commit,
) -> Result<(), std::io::Error> {
    if stats.added_files > 0 || stats.updated_files > 0 || stats.removed_files > 0 {
        writeln!(
            ui.status(),
            "Added {} files, modified {} files, removed {} files",
            stats.added_files,
            stats.updated_files,
            stats.removed_files
        )?;
    }
    if stats.skipped_files != 0 {
        writeln!(
            ui.warning_default(),
            "{} of those updates were skipped because there were conflicting changes in the \
             working copy.",
            stats.skipped_files
        )?;
        writeln!(
            ui.hint_default(),
            "Inspect the changes compared to the intended target with `jj diff --from {}`.
Discard the conflicting changes with `jj restore --from {}`.",
            short_commit_hash(new_commit.id()),
            short_commit_hash(new_commit.id())
        )?;
    }
    Ok(())
}

/// Prints warning about explicit paths that don't match any of the tree
/// entries.
pub async fn print_unmatched_explicit_paths<'a>(
    ui: &Ui,
    workspace_command: &WorkspaceCommandHelper,
    expression: &FilesetExpression,
    trees: impl IntoIterator<Item = &'a MergedTree>,
) -> Result<(), CommandError> {
    let mut explicit_paths = expression.explicit_paths().collect_vec();
    for tree in trees {
        explicit_paths = stream::iter(explicit_paths)
            .filter_map(|path| async move {
                tree.path_value(path)
                    .await
                    .map(|value| value.is_absent().then_some(path))
                    .transpose()
            })
            .try_collect()
            .await?;
    }

    if !explicit_paths.is_empty() {
        let ui_paths = explicit_paths
            .iter()
            .map(|&path| workspace_command.format_file_path(path))
            .join(", ");
        writeln!(
            ui.warning_default(),
            "No matching entries for paths: {ui_paths}"
        )?;
    }

    Ok(())
}

/// Rebases descendants of rewritten commits, or reparents them if `reparent`
/// is set so that their content is preserved. Reports the number of rebased
/// commits.
pub async fn rebase_or_reparent_descendants(
    ui: &Ui,
    mut_repo: &mut MutableRepo,
    reparent: bool,
) -> Result<(), CommandError> {
    let (num_rebased, extra_msg) = if reparent {
        (
            mut_repo.reparent_descendants().await?,
            " (while preserving their content)",
        )
    } else {
        (mut_repo.rebase_descendants().await?, "")
    };
    if let Some(mut formatter) = ui.status_formatter()
        && num_rebased > 0
    {
        writeln!(
            formatter,
            "Rebased {num_rebased} descendant commits{extra_msg}."
        )?;
    }
    Ok(())
}

pub async fn update_working_copy(
    repo: &Arc<ReadonlyRepo>,
    workspace: &mut Workspace,
    old_commit: Option<&Commit>,
    new_commit: &Commit,
) -> Result<CheckoutStats, RunnerError> {
    let old_tree = old_commit.map(|commit| commit.tree());
    // TODO: CheckoutError::ConcurrentCheckout should probably just result in a
    // warning for most commands (but be an error for the checkout command)
    let stats = workspace
        .check_out(repo.op_id().clone(), old_tree.as_ref(), new_commit)
        .await
        .map_err(|source| RunnerError::CheckOut {
            commit_id: new_commit.id().clone(),
            source,
        })?;
    Ok(stats)
}

/// Whether or not the `bookmark` has any tracked remotes (i.e. is a tracking
/// local bookmark.)
pub fn has_tracked_remote_bookmarks(repo: &dyn Repo, bookmark: &RefName) -> bool {
    let remote_matcher = match default_ignored_remote_name(repo.store()) {
        Some(remote) => StringExpression::exact(remote).negated().to_matcher(),
        None => StringMatcher::all(),
    };
    repo.view()
        .remote_bookmarks_matching(&StringMatcher::exact(bookmark), &remote_matcher)
        .any(|(_, remote_ref)| remote_ref.is_tracked())
}

/// Whether or not the `tag` has any tracked remotes (i.e. is a tracking local
/// tag.)
pub fn has_tracked_remote_tags(repo: &dyn Repo, tag: &RefName) -> bool {
    let remote_matcher = match default_ignored_remote_name(repo.store()) {
        Some(remote) => StringExpression::exact(remote).negated().to_matcher(),
        None => StringMatcher::all(),
    };
    repo.view()
        .remote_tags_matching(&StringMatcher::exact(tag), &remote_matcher)
        .any(|(_, remote_ref)| remote_ref.is_tracked())
}

pub fn load_fileset_aliases(
    ui: &Ui,
    config: &StackedConfig,
) -> Result<FilesetAliasesMap, CommandError> {
    let table_name = ConfigNamePathBuf::from_iter(["fileset-aliases"]);
    load_aliases_map(ui, config, &table_name)
}

pub fn load_revset_aliases(
    ui: &Ui,
    config: &StackedConfig,
) -> Result<RevsetAliasesMap, CommandError> {
    let table_name = ConfigNamePathBuf::from_iter(["revset-aliases"]);
    let aliases_map = load_aliases_map(ui, config, &table_name)?;
    revset_util::warn_user_redefined_builtin(ui, config, &table_name)?;
    Ok(aliases_map)
}

pub fn load_template_aliases(
    ui: &Ui,
    config: &StackedConfig,
) -> Result<TemplateAliasesMap, CommandError> {
    let table_name = ConfigNamePathBuf::from_iter(["template-aliases"]);
    load_aliases_map(ui, config, &table_name)
}

/// Helper to reformat content of log-like commands.
#[derive(Clone, Debug)]
pub struct LogContentFormat {
    width: usize,
    word_wrap: bool,
}

impl LogContentFormat {
    /// Creates new formatting helper for the terminal.
    pub fn new(ui: &Ui, settings: &UserSettings) -> Result<Self, ConfigGetError> {
        Ok(Self {
            width: ui.term_width(),
            word_wrap: settings.get_bool("ui.log-word-wrap")?,
        })
    }

    /// Subtracts the given `width` and returns new formatting helper.
    #[must_use]
    pub fn sub_width(&self, width: usize) -> Self {
        Self {
            width: self.width.saturating_sub(width),
            word_wrap: self.word_wrap,
        }
    }

    /// Current width available to content.
    pub fn width(&self) -> usize {
        self.width
    }

    /// Whether word wrapping is enabled.
    pub fn word_wrap(&self) -> bool {
        self.word_wrap
    }

    /// Writes content which will optionally be wrapped at the current width.
    pub async fn write<E: From<io::Error>>(
        &self,
        formatter: &mut dyn Formatter,
        content_fn: impl AsyncFnOnce(&mut dyn Formatter) -> Result<(), E>,
    ) -> Result<(), E> {
        if self.word_wrap {
            let mut recorder = FormatRecorder::new(formatter.maybe_color());
            content_fn(&mut recorder).await?;
            text_util::write_wrapped(formatter, &recorder, self.width, false)?;
        } else {
            content_fn(formatter).await?;
        }
        Ok(())
    }
}

pub fn short_commit_hash(commit_id: &CommitId) -> String {
    format!("{commit_id:.12}")
}

pub fn short_change_hash(change_id: &ChangeId) -> String {
    format!("{change_id:.12}")
}

/// Parses the response to a prompt asking to choose one of the `candidates`.
///
/// A candidate can be chosen by its 1-based index, or by any other text that
/// `matches` exactly one candidate (e.g. an ID prefix). Indices take
/// precedence over `matches`.
pub fn parse_index_or_match_choice<T>(
    input: &str,
    candidates: &[T],
    mut matches: impl FnMut(&T, &str) -> bool,
) -> Result<usize, &'static str> {
    if let Ok(index) = input.parse::<usize>()
        && input == index.to_string() // reject "01", "+1", etc.
        && (1..=candidates.len()).contains(&index)
    {
        return Ok(index - 1);
    }
    let mut matched = candidates
        .iter()
        .enumerate()
        .filter(|(_, candidate)| matches(candidate, input))
        .map(|(index, _)| index);
    match (matched.next(), matched.next()) {
        (Some(index), None) => Ok(index),
        (Some(_), Some(_)) => Err("ambiguous response: matches more than one choice"),
        (None, _) => Err("unrecognized response"),
    }
}

/// Parses the response to a prompt asking to choose one of the `candidates`
/// by its 1-based index or by a prefix of its change ID.
///
/// See [`parse_index_or_match_choice()`] for details.
pub fn parse_index_or_change_id_choice<T>(
    input: &str,
    candidates: &[T],
    mut change_id: impl FnMut(&T) -> &ChangeId,
) -> Result<usize, &'static str> {
    let prefix = HexPrefix::try_from_reverse_hex(input);
    parse_index_or_match_choice(input, candidates, |candidate, _| {
        prefix
            .as_ref()
            .is_some_and(|prefix| prefix.matches(change_id(candidate)))
    })
}

pub fn short_operation_hash(operation_id: &OperationId) -> String {
    format!("{operation_id:.12}")
}

/// Wrapper around a `DiffEditor` to conditionally start interactive session.
#[derive(Clone, Debug)]
pub enum DiffSelector {
    NonInteractive,
    Interactive(DiffEditor),
}

impl DiffSelector {
    pub fn is_interactive(&self) -> bool {
        matches!(self, Self::Interactive(_))
    }

    /// Restores diffs from the `right_tree` to the `left_tree` by using an
    /// interactive editor if enabled.
    ///
    /// Only files matching the `matcher` will be copied to the new tree.
    pub async fn select(
        &self,
        ui: &Ui,
        trees: Diff<&MergedTree>,
        tree_labels: Diff<String>,
        matcher: &dyn Matcher,
        format_instructions: impl FnOnce() -> String,
    ) -> Result<MergedTree, CommandError> {
        let selected_tree = restore_tree(
            trees.after,
            trees.before,
            tree_labels.after,
            tree_labels.before,
            matcher,
        )
        .await?;
        match self {
            Self::NonInteractive => Ok(selected_tree),
            Self::Interactive(editor) => {
                if selected_tree.tree_ids() == trees.before.tree_ids() {
                    writeln!(ui.warning_default(), "Empty diff - won't run diff editor.")?;
                    Ok(selected_tree)
                } else {
                    // edit_diff_external() is designed to edit the right tree,
                    // whereas we want to update the left tree. Unmatched paths
                    // shouldn't be based off the right tree.
                    Ok(editor
                        .edit(
                            Diff::new(trees.before, &selected_tree),
                            matcher,
                            format_instructions,
                        )
                        .await?)
                }
            }
        }
    }
}

/// Computes the location (new parents and new children) to place commits.
///
/// The `destination` argument is mutually exclusive to the `insert_after` and
/// `insert_before` arguments.
pub async fn compute_commit_location(
    ui: &Ui,
    workspace_command: &WorkspaceCommandHelper,
    destination: Option<&[RevisionArg]>,
    insert_after: Option<&[RevisionArg]>,
    insert_before: Option<&[RevisionArg]>,
    commit_type: &str,
) -> Result<(Vec<CommitId>, Vec<CommitId>), CommandError> {
    let resolve_revisions =
        async |revisions: Option<&[RevisionArg]>| -> Result<Option<Vec<CommitId>>, CommandError> {
            if let Some(revisions) = revisions {
                Ok(Some(
                    workspace_command
                        .resolve_revsets_ordered(ui, revisions)
                        .await?
                        .into_iter()
                        .collect_vec(),
                ))
            } else {
                Ok(None)
            }
        };
    let destination_commit_ids = resolve_revisions(destination).await?;
    let after_commit_ids = resolve_revisions(insert_after).await?;
    let before_commit_ids = resolve_revisions(insert_before).await?;

    let (new_parent_ids, new_child_ids) =
        match (destination_commit_ids, after_commit_ids, before_commit_ids) {
            (Some(destination_commit_ids), None, None) => (destination_commit_ids, vec![]),
            (None, Some(after_commit_ids), Some(before_commit_ids)) => {
                (after_commit_ids, before_commit_ids)
            }
            (None, Some(after_commit_ids), None) => {
                let new_child_ids = RevsetExpression::commits(after_commit_ids.clone())
                    .children()
                    .evaluate(workspace_command.repo().as_ref())?
                    .stream()
                    .try_collect()
                    .await?;

                (after_commit_ids, new_child_ids)
            }
            (None, None, Some(before_commit_ids)) => {
                let before_commits = try_join_all(
                    before_commit_ids
                        .iter()
                        .map(|id| workspace_command.repo().store().get_commit_async(id)),
                )
                .await?;
                // Not using `RevsetExpression::parents` here to persist the order of parents
                // specified in `before_commits`.
                let new_parent_ids = before_commits
                    .iter()
                    .flat_map(|commit| commit.parent_ids())
                    .unique()
                    .cloned()
                    .collect_vec();

                (new_parent_ids, before_commit_ids)
            }
            (Some(_), Some(_), _) | (Some(_), _, Some(_)) => {
                panic!("destination cannot be used with insert_after/insert_before")
            }
            (None, None, None) => {
                panic!("expected at least one of destination or insert_after/insert_before")
            }
        };

    if !new_child_ids.is_empty() {
        workspace_command
            .check_rewritable(new_child_ids.iter())
            .await?;
        ensure_no_commit_loop(
            workspace_command.repo().as_ref(),
            &RevsetExpression::commits(new_child_ids.clone()),
            &RevsetExpression::commits(new_parent_ids.clone()),
            commit_type,
        )
        .await?;
    }

    if new_parent_ids.is_empty() {
        return Err(user_error("No revisions found to use as parent"));
    }

    Ok((new_parent_ids, new_child_ids))
}

/// Ensure that there is no possible cycle between the potential children and
/// parents of the given commits.
async fn ensure_no_commit_loop(
    repo: &ReadonlyRepo,
    children_expression: &Arc<ResolvedRevsetExpression>,
    parents_expression: &Arc<ResolvedRevsetExpression>,
    commit_type: &str,
) -> Result<(), CommandError> {
    if let Some(commit_id) = children_expression
        .dag_range_to(parents_expression)
        .evaluate(repo)?
        .stream()
        .try_next()
        .await?
    {
        return Err(user_error(format!(
            "Refusing to create a loop: commit {} would be both an ancestor and a descendant of \
             the {commit_type}",
            short_commit_hash(&commit_id),
        )));
    }
    Ok(())
}

/// Wrapper around revset expression argument.
///
/// An empty string is rejected early by the CLI value parser, but it's still
/// allowed to construct an empty `RevisionArg` from a config value for
/// example. An empty expression will be rejected by the revset parser.
#[derive(Clone, Debug)]
pub struct RevisionArg(Cow<'static, str>);

impl RevisionArg {
    /// The working-copy symbol, which is the default of the most commands.
    pub const AT: Self = Self(Cow::Borrowed("@"));
}

impl From<String> for RevisionArg {
    fn from(s: String) -> Self {
        Self(s.into())
    }
}

impl AsRef<str> for RevisionArg {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RevisionArg {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl ValueParserFactory for RevisionArg {
    type Parser = MapValueParser<NonEmptyStringValueParser, fn(String) -> Self>;

    fn value_parser() -> Self::Parser {
        NonEmptyStringValueParser::new().map(Self::from)
    }
}

fn handle_shell_completion(
    ui: &Ui,
    app: &Command,
    config: &StackedConfig,
    cwd: &Path,
) -> Result<(), CommandError> {
    let mut orig_args = env::args_os();

    let mut args = vec![];
    // Take the first two arguments as is, they must be passed to clap_complete
    // without any changes. They are usually "jj --".
    args.extend(orig_args.by_ref().take(2));

    // Make sure aliases are expanded before passing them to clap_complete. We
    // skip the first two args ("jj" and "--") for alias resolution, then we
    // stitch the args back together, like clap_complete expects them.
    if orig_args.len() > 0 {
        let complete_index: Option<usize> = env::var("_CLAP_COMPLETE_INDEX")
            .ok()
            .and_then(|s| s.parse().ok());
        let resolved_aliases = if let Some(index) = complete_index {
            // As of clap_complete 4.5.38, zsh completion script doesn't pad an
            // empty arg at the complete position. If the args doesn't include a
            // command name, the default command would be expanded at that
            // position. Therefore, no other command names would be suggested.
            let pad_len = usize::saturating_sub(index + 1, orig_args.len());
            let padded_args = orig_args
                .by_ref()
                .chain(std::iter::repeat_n(OsString::new(), pad_len));

            // Expand aliases left of the completion index.
            let mut expanded_args =
                expand_args_for_completion(ui, app, padded_args.take(index + 1), config)?;

            // Adjust env var to compensate for shift of the completion point in the
            // expanded command line.
            // SAFETY: Program is running single-threaded at this point.
            unsafe {
                env::set_var(
                    "_CLAP_COMPLETE_INDEX",
                    (expanded_args.len() - 1).to_string(),
                );
            }

            // Remove extra padding again to align with clap_complete's expectations for
            // zsh.
            let split_off_padding = expanded_args.split_off(expanded_args.len() - pad_len);
            assert!(
                split_off_padding.iter().all(|s| s.is_empty()),
                "split-off padding should only consist of empty strings but was \
                 {split_off_padding:?}",
            );

            // Append the remaining arguments to the right of the completion point.
            expanded_args.extend(to_string_args(orig_args)?);
            expanded_args
        } else {
            expand_args_for_completion(ui, app, orig_args, config)?
        };
        args.extend(resolved_aliases.into_iter().map(OsString::from));
    }
    let ran_completion = clap_complete::CompleteEnv::with_factory(|| {
        let mut app = app.clone();
        // Dynamic completer can produce completion for hidden aliases, so we
        // can remove short subcommand names from the completion candidates.
        hide_short_subcommand_aliases(&mut app);
        // for completing aliases
        app.allow_external_subcommands(true)
    })
    .try_complete(args.iter(), Some(cwd))?;
    assert!(
        ran_completion,
        "This function should not be called without the COMPLETE variable set."
    );
    Ok(())
}

/// Removes prefix command names (e.g. "c" for "create") from visible aliases,
/// and adds them to (hidden) aliases.
fn hide_short_subcommand_aliases(cmd: &mut Command) {
    for cmd in cmd.get_subcommands_mut() {
        hide_short_subcommand_aliases(cmd);
    }
    let (short_aliases, new_visible_aliases) = cmd
        .get_visible_aliases()
        .map(|name| name.to_owned())
        .partition::<Vec<_>, _>(|name| cmd.get_name().starts_with(name));
    if short_aliases.is_empty() {
        return;
    }
    *cmd = mem::take(cmd)
        // clear existing visible aliases and add new
        .visible_alias(None)
        .visible_aliases(new_visible_aliases)
        // add to hidden aliases
        .aliases(short_aliases);
}

pub fn format_template<C: Clone>(ui: &Ui, arg: &C, template: &TemplateRenderer<C>) -> String {
    let mut output = vec![];
    template
        .format(arg, ui.new_formatter(&mut output).as_mut())
        .expect("write() to vec backed formatter should never fail");
    // Template output is usually UTF-8, but it can contain file content.
    output.into_string_lossy()
}

// Like `BoxFuture<_>`, but doesn't require `Send`.
type BoxedCliDispatchFuture<'a> = Pin<Box<dyn Future<Output = Result<(), CommandError>> + 'a>>;
pub type BoxedAsyncCliDispatch<'a> = Box<dyn AsyncCliDispatch + 'a>;
type BoxedAsyncCliDispatchHook<'a> = Box<dyn AsyncCliDispatchHook + 'a>;

/// Object-safe trait for async command dispatch function.
pub trait AsyncCliDispatch {
    fn call<'a>(
        self: Box<Self>,
        ui: &'a mut Ui,
        command_helper: &'a CommandHelper,
    ) -> BoxedCliDispatchFuture<'a>
    where
        Self: 'a;
}

/// Object-safe trait for async command dispatch hook function.
trait AsyncCliDispatchHook {
    fn call<'a>(
        self: Box<Self>,
        ui: &'a mut Ui,
        command_helper: &'a CommandHelper,
        old_dispatch: BoxedAsyncCliDispatch<'a>,
    ) -> BoxedCliDispatchFuture<'a>
    where
        Self: 'a;
}

/// Object-safe wrapper for async command dispatch function.
struct AsyncCliDispatchFn<F>(F);

impl<F> AsyncCliDispatch for AsyncCliDispatchFn<F>
where
    F: AsyncFnOnce(&mut Ui, &CommandHelper) -> Result<(), CommandError>,
{
    fn call<'a>(
        self: Box<Self>,
        ui: &'a mut Ui,
        command_helper: &'a CommandHelper,
    ) -> BoxedCliDispatchFuture<'a>
    where
        Self: 'a,
    {
        Box::pin((self.0)(ui, command_helper))
    }
}

/// Object-safe wrapper for async command dispatch hook function.
struct AsyncCliDispatchHookFn<F>(F);

impl<F> AsyncCliDispatchHook for AsyncCliDispatchHookFn<F>
where
    F: AsyncFnOnce(&mut Ui, &CommandHelper, BoxedAsyncCliDispatch<'_>) -> Result<(), CommandError>,
{
    fn call<'a>(
        self: Box<Self>,
        ui: &'a mut Ui,
        command_helper: &'a CommandHelper,
        old_dispatch: BoxedAsyncCliDispatch<'a>,
    ) -> BoxedCliDispatchFuture<'a>
    where
        Self: 'a,
    {
        Box::pin((self.0)(ui, command_helper, old_dispatch))
    }
}

/// CLI command builder and runner.
#[must_use]
pub struct CliRunner<'a> {
    tracing_subscription: TracingSubscription,
    app: Command,
    config_layers: Vec<ConfigLayer>,
    config_migrations: Vec<ConfigMigrationRule>,
    store_factories: StoreFactories,
    working_copy_factories: WorkingCopyFactories,
    workspace_loader_factory: Box<dyn WorkspaceLoaderFactory>,
    revset_extensions: RevsetExtensions,
    commit_template_extensions: Vec<Arc<dyn CommitTemplateLanguageExtension>>,
    operation_template_extensions: Vec<Arc<dyn OperationTemplateLanguageExtension>>,
    dispatch: BoxedAsyncCliDispatch<'a>,
    dispatch_hooks: Vec<BoxedAsyncCliDispatchHook<'a>>,
    process_global_args_fns: Vec<ProcessGlobalArgsFn<'a>>,
}

type ProcessGlobalArgsFn<'a> =
    Box<dyn FnOnce(&mut Ui, &ArgMatches) -> Result<(), CommandError> + 'a>;

impl<'a> CliRunner<'a> {
    /// Initializes CLI environment and returns a builder. This should be called
    /// as early as possible.
    pub fn init() -> Self {
        let tracing_subscription = TracingSubscription::init();
        crate::cleanup_guard::init();
        Self {
            tracing_subscription,
            app: crate::commands::default_app(),
            config_layers: crate::config::default_config_layers(),
            config_migrations: crate::config::default_config_migrations(),
            store_factories: default_backend_factories(),
            working_copy_factories: default_working_copy_factories(),
            workspace_loader_factory: default_workspace_loader_factory(),
            revset_extensions: Default::default(),
            commit_template_extensions: vec![],
            operation_template_extensions: vec![],
            dispatch: Box::new(AsyncCliDispatchFn(crate::commands::run_command)),
            dispatch_hooks: vec![],
            process_global_args_fns: vec![],
        }
    }

    /// Set the name of the CLI application to be displayed in help messages.
    pub fn name(mut self, name: &str) -> Self {
        self.app = self.app.name(name.to_string());
        self
    }

    /// Set the about message to be displayed in help messages.
    pub fn about(mut self, about: &str) -> Self {
        self.app = self.app.about(about.to_string());
        self
    }

    /// Set the version to be displayed by `jj version`.
    pub fn version(mut self, version: &str) -> Self {
        self.app = self.app.version(version.to_string());
        self
    }

    /// Adds default configs in addition to the normal defaults.
    ///
    /// The `layer.source` must be `Default`. Other sources such as `User` would
    /// be replaced by loaded configuration.
    pub fn add_extra_config(mut self, layer: ConfigLayer) -> Self {
        assert_eq!(layer.source, ConfigSource::Default);
        self.config_layers.push(layer);
        self
    }

    /// Adds config migration rule in addition to the default rules.
    pub fn add_extra_config_migration(mut self, rule: ConfigMigrationRule) -> Self {
        self.config_migrations.push(rule);
        self
    }

    /// Adds `StoreFactories` to be used.
    pub fn add_store_factories(mut self, store_factories: StoreFactories) -> Self {
        self.store_factories.merge(store_factories);
        self
    }

    /// Adds working copy factories to be used.
    pub fn add_working_copy_factories(
        mut self,
        working_copy_factories: WorkingCopyFactories,
    ) -> Self {
        merge_factories_map(&mut self.working_copy_factories, working_copy_factories);
        self
    }

    pub fn set_workspace_loader_factory(
        mut self,
        workspace_loader_factory: Box<dyn WorkspaceLoaderFactory>,
    ) -> Self {
        self.workspace_loader_factory = workspace_loader_factory;
        self
    }

    pub fn add_symbol_resolver_extension(
        mut self,
        symbol_resolver: Box<dyn SymbolResolverExtension>,
    ) -> Self {
        self.revset_extensions.add_symbol_resolver(symbol_resolver);
        self
    }

    pub fn add_revset_function_extension(
        mut self,
        name: &'static str,
        func: RevsetFunction,
    ) -> Self {
        self.revset_extensions.add_custom_function(name, func);
        self
    }

    pub fn add_commit_template_extension(
        mut self,
        commit_template_extension: Box<dyn CommitTemplateLanguageExtension>,
    ) -> Self {
        self.commit_template_extensions
            .push(commit_template_extension.into());
        self
    }

    pub fn add_operation_template_extension(
        mut self,
        operation_template_extension: Box<dyn OperationTemplateLanguageExtension>,
    ) -> Self {
        self.operation_template_extensions
            .push(operation_template_extension.into());
        self
    }

    /// Add a hook that gets called when it's time to run the command. It is
    /// the hook's responsibility to call the given inner dispatch function to
    /// run the command.
    pub fn add_dispatch_hook<F>(mut self, dispatch_hook_fn: F) -> Self
    where
        F: AsyncFnOnce(&mut Ui, &CommandHelper, BoxedAsyncCliDispatch) -> Result<(), CommandError>
            + 'a,
    {
        self.dispatch_hooks
            .push(Box::new(AsyncCliDispatchHookFn(dispatch_hook_fn)));
        self
    }

    /// Registers new subcommands in addition to the default ones.
    pub fn add_subcommand<C, F>(mut self, custom_dispatch_fn: F) -> Self
    where
        C: clap::Subcommand,
        F: AsyncFnOnce(&mut Ui, &CommandHelper, C) -> Result<(), CommandError> + 'a,
    {
        let old_dispatch = self.dispatch;
        let new_dispatch_fn =
            async move |ui: &mut Ui, command_helper: &CommandHelper| match C::from_arg_matches(
                command_helper.matches(),
            ) {
                Ok(command) => custom_dispatch_fn(ui, command_helper, command).await,
                Err(_) => old_dispatch.call(ui, command_helper).await,
            };
        self.app = C::augment_subcommands(self.app);
        self.dispatch = Box::new(AsyncCliDispatchFn(new_dispatch_fn));
        self
    }

    /// Registers new global arguments in addition to the default ones.
    pub fn add_global_args<A, F>(mut self, process_before: F) -> Self
    where
        A: clap::Args,
        F: FnOnce(&mut Ui, A) -> Result<(), CommandError> + 'a,
    {
        let process_global_args_fn = move |ui: &mut Ui, matches: &ArgMatches| {
            let custom_args = A::from_arg_matches(matches).unwrap();
            process_before(ui, custom_args)
        };
        self.app = A::augment_args(self.app);
        self.process_global_args_fns
            .push(Box::new(process_global_args_fn));
        self
    }

    #[instrument(skip_all)]
    async fn run_internal(
        self,
        ui: &mut Ui,
        mut raw_config: RawConfig,
    ) -> Result<(), CommandError> {
        // `cwd` is canonicalized for consistency with `Workspace::workspace_root()` and
        // to easily compute relative paths between them.
        let cwd = env::current_dir()
            .and_then(dunce::canonicalize)
            .map_err(|_| {
                user_error("Could not determine current directory").hinted(
                    "Did you update to a commit where the directory doesn't exist or can't be \
                     accessed?",
                )
            })?;
        let mut config_env = ConfigEnv::from_environment();
        let mut last_config_migration_descriptions = Vec::new();
        let mut migrate_config = |config: &mut StackedConfig| -> Result<(), CommandError> {
            last_config_migration_descriptions =
                jj_lib::config::migrate(config, &self.config_migrations)?;
            Ok(())
        };

        // Initial load: user, repo, and workspace-level configs for
        // alias/default-command resolution
        // Use cwd-relative workspace configs to resolve default command and
        // aliases. WorkspaceLoader::init() won't do any heavy lifting other
        // than the path resolution.
        let maybe_cwd_workspace_loader = self
            .workspace_loader_factory
            .create(find_workspace_dir(&cwd))
            .map_err(|err| map_workspace_load_error(err, Some(".")));
        config_env.reload_system_config(&mut raw_config)?;
        config_env.reload_user_config(&mut raw_config)?;
        if let Ok(loader) = &maybe_cwd_workspace_loader {
            config_env.reset_repo_path(loader.repo_path(), loader.get_commit_backend_type().ok());
            config_env.reload_repo_config(ui, &mut raw_config)?;
            config_env.reset_workspace_path(loader.workspace_root());
            config_env.reload_workspace_config(ui, &mut raw_config)?;
        }
        let mut config = config_env.resolve_config(&raw_config)?;
        migrate_config(&mut config)?;
        ui.reset(&config)?;

        if env::var_os("COMPLETE").is_some_and(|v| !v.is_empty() && v != "0") {
            return handle_shell_completion(&Ui::null(), &self.app, &config, &cwd);
        }

        let string_args = expand_args(ui, &self.app, env::args_os(), &config)?;
        let (args, config_layers) = parse_early_args(&self.app, &string_args)?;
        if !config_layers.is_empty() {
            raw_config.as_mut().extend_layers(config_layers);
            config = config_env.resolve_config(&raw_config)?;
            migrate_config(&mut config)?;
            ui.reset(&config)?;
        }

        if args.has_config_args() {
            warn_if_args_mismatch(ui, &self.app, &config, &string_args)?;
        }

        let (matches, args) = parse_args(&self.app, &string_args)
            .map_err(|err| map_clap_cli_error(err, ui, &config))?;
        if args.global_args.debug {
            // TODO: set up debug logging as early as possible
            self.tracing_subscription.enable_debug_logging()?;
        }
        for process_global_args_fn in self.process_global_args_fns {
            process_global_args_fn(ui, &matches)?;
        }
        config_env.set_command_name(command_name(&matches));

        let maybe_workspace_loader = if let Some(path) = &args.global_args.repository {
            // TODO: maybe path should be canonicalized by WorkspaceLoader?
            let abs_path = cwd.join(path);
            let abs_path = dunce::canonicalize(&abs_path).unwrap_or(abs_path);
            // Invalid -R path is an error. No need to proceed.
            let loader = self
                .workspace_loader_factory
                .create(&abs_path)
                .map_err(|err| map_workspace_load_error(err, Some(path)))?;
            config_env.reset_repo_path(loader.repo_path(), loader.get_commit_backend_type().ok());
            config_env.reload_repo_config(ui, &mut raw_config)?;
            config_env.reset_workspace_path(loader.workspace_root());
            config_env.reload_workspace_config(ui, &mut raw_config)?;
            Ok(loader)
        } else {
            maybe_cwd_workspace_loader
        };

        // Apply workspace configs, --config arguments, and --when.commands.
        config = config_env.resolve_config(&raw_config)?;
        migrate_config(&mut config)?;
        ui.reset(&config)?;

        // Print only the last migration messages to omit duplicates.
        for (source, desc) in &last_config_migration_descriptions {
            let source_str = match source {
                ConfigSource::Default => "default-provided",
                ConfigSource::System => "system-level",
                ConfigSource::EnvBase | ConfigSource::EnvOverrides => "environment-provided",
                ConfigSource::User => "user-level",
                ConfigSource::Repo => "repo-level",
                ConfigSource::Workspace => "workspace-level",
                ConfigSource::CommandArg => "CLI-provided",
            };
            writeln!(
                ui.warning_default(),
                "Deprecated {source_str} config: {desc}"
            )?;
        }

        if args.global_args.repository.is_some() {
            warn_if_args_mismatch(ui, &self.app, &config, &string_args)?;
        }

        let settings = UserSettings::from_config_and_home_dir(
            config,
            config_env.home_dir().map(ToOwned::to_owned),
        )?;
        let command_helper_data = CommandHelperData {
            app: self.app,
            cwd,
            string_args,
            matches,
            global_args: args.global_args,
            config_env,
            config_migrations: self.config_migrations,
            raw_config,
            settings,
            revset_extensions: self.revset_extensions.into(),
            commit_template_extensions: self.commit_template_extensions,
            operation_template_extensions: self.operation_template_extensions,
            maybe_workspace_loader,
            store_factories: self.store_factories,
            working_copy_factories: self.working_copy_factories,
            workspace_loader_factory: self.workspace_loader_factory,
        };
        let command_helper = CommandHelper {
            data: Rc::new(command_helper_data),
        };
        let dispatch =
            self.dispatch_hooks
                .into_iter()
                .fold(self.dispatch, |old_dispatch, dispatch_hook| {
                    let f = async move |ui: &mut Ui, command_helper: &CommandHelper| {
                        dispatch_hook.call(ui, command_helper, old_dispatch).await
                    };
                    Box::new(AsyncCliDispatchFn(f))
                });
        dispatch.call(ui, &command_helper).await
    }

    #[must_use]
    #[instrument(skip(self))]
    pub fn run(mut self) -> u8 {
        // Tell crossterm to ignore NO_COLOR (we check it ourselves)
        crossterm::style::force_color_output(true);
        let config = config_from_environment(self.config_layers.drain(..));
        // Set up ui assuming the default config has no conditional variables.
        // If it had, the configuration will be fixed by the next ui.reset().
        let mut ui = Ui::with_config(config.as_ref())
            .expect("default config should be valid, env vars are stringly typed");
        let result = self.run_internal(&mut ui, config).block_on();
        let exit_code = handle_command_result(&mut ui, result);
        ui.finalize_pager();
        exit_code
    }
}

fn map_clap_cli_error(err: clap::Error, ui: &Ui, config: &StackedConfig) -> CommandError {
    if let Some(ContextValue::String(cmd)) = err.get(ContextKind::InvalidSubcommand) {
        let remove_useless_error_context = |mut err: clap::Error| {
            // Clap suggests unhelpful subcommands, e.g. `config` for `clone`.
            // We don't want suggestions when we know this isn't a misspelling.
            err.remove(ContextKind::SuggestedSubcommand);
            err.remove(ContextKind::Suggested); // Remove an empty line
            err.remove(ContextKind::Usage); // Also unhelpful for these errors.
            err
        };
        match cmd.as_str() {
            // git commands that a brand-new user might type during their first
            // experiments with `jj`
            "clone" | "init" => {
                let cmd = cmd.clone();
                return CommandError::from(remove_useless_error_context(err))
                    .hinted(format!(
                        "You probably want `jj git {cmd}`. See also `jj help git`."
                    ))
                    .hinted(format!(
                        r#"You can configure `aliases.{cmd} = ["git", "{cmd}"]` if you want `jj {cmd}` to work and always use the Git backend."#
                    ));
            }
            "amend" => {
                return CommandError::from(remove_useless_error_context(err))
                    .hinted(
                        r#"You probably want `jj squash`. You can configure `aliases.amend = ["squash"]` if you want `jj amend` to work."#);
            }
            _ => {}
        }
    }
    if let (Some(ContextValue::String(arg)), Some(ContextValue::String(value))) = (
        err.get(ContextKind::InvalidArg),
        err.get(ContextKind::InvalidValue),
    ) && arg.as_str() == "--template <TEMPLATE>"
        && value.is_empty()
    {
        // Suppress the error, it's less important than the original error.
        if let Ok(template_aliases) = load_template_aliases(ui, config) {
            return CommandError::from(err).hinted(format_template_aliases_hint(&template_aliases));
        }
    }
    CommandError::from(err)
}

fn format_template_aliases_hint(template_aliases: &TemplateAliasesMap) -> String {
    let mut hint = String::from("The following template aliases are defined:\n");
    hint.push_str(
        &template_aliases
            .symbol_names()
            .sorted_unstable()
            .map(|name| format!("- {name}"))
            .join("\n"),
    );
    hint
}

pub fn shell_quote(s: &str) -> Cow<'_, str> {
    // shlex::try_quote fails if `s` has a nul byte, which
    // shouldn't usually happen. Fall back to unquoted on error.
    shlex::try_quote(s).unwrap_or(s.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_index_or_match_choice() {
        let candidates = ["qpvuntsm", "kkmpptxz", "kmkuslsw"];
        let parse = |input: &str| {
            parse_index_or_match_choice(input, &candidates, |candidate, input| {
                candidate.starts_with(&input.to_ascii_lowercase())
            })
        };

        // Indices are 1-based
        assert_eq!(parse("1"), Ok(0));
        assert_eq!(parse("3"), Ok(2));

        // Anything else is passed to the matcher
        assert_eq!(parse("qp"), Ok(0));
        assert_eq!(parse("QP"), Ok(0));
        assert_eq!(parse("kk"), Ok(1));
        // "q" isn't special, and is matched like any other prefix
        assert_eq!(parse("q"), Ok(0));
        assert_eq!(parse("Q"), Ok(0));
        assert_eq!(
            parse("k"),
            Err("ambiguous response: matches more than one choice")
        );
        assert_eq!(parse("z"), Err("unrecognized response"));
        assert_eq!(parse("0"), Err("unrecognized response"));
        assert_eq!(parse("4"), Err("unrecognized response"));
        assert_eq!(parse("01"), Err("unrecognized response"));
        assert_eq!(parse("+1"), Err("unrecognized response"));
    }

    #[test]
    fn test_parse_index_or_match_choice_number_as_match() {
        // Helper contract only (the matcher is supplied by the caller);
        // next/prev and converge never match digits, since change IDs have no
        // digits.
        // Numbers that aren't exact indices can still match a candidate
        let candidates = ["2245ef74", "0133fd16", "9439bf06"];
        let parse = |input: &str| {
            parse_index_or_match_choice(input, &candidates, |candidate, input| {
                candidate.starts_with(input)
            })
        };
        // Indices take precedence over matches
        assert_eq!(parse("2"), Ok(1));
        assert_eq!(parse("22"), Ok(0));
        assert_eq!(parse("01"), Ok(1));
        assert_eq!(parse("9"), Ok(2));
    }

    #[test]
    fn test_parse_index_or_change_id_choice() {
        let change_id = |hex: &str| ChangeId::try_from_reverse_hex(hex).unwrap();
        let parse = |input: &str, candidates: &[ChangeId]| {
            parse_index_or_change_id_choice(input, candidates, |id| id)
        };

        let candidates = [
            change_id("qpvuntsm"),
            change_id("kkmpptxz"),
            change_id("kmkuslsw"),
        ];
        // Indices are 1-based
        assert_eq!(parse("1", &candidates), Ok(0));
        assert_eq!(parse("3", &candidates), Ok(2));
        // Anything else is matched as a change ID prefix, case-insensitively
        assert_eq!(parse("qp", &candidates), Ok(0));
        assert_eq!(parse("QP", &candidates), Ok(0));
        assert_eq!(parse("kk", &candidates), Ok(1));
        assert_eq!(
            parse("k", &candidates),
            Err("ambiguous response: matches more than one choice")
        );
        assert_eq!(parse("z", &candidates), Err("unrecognized response"));
        // With 3 candidates, these are not valid indices and are rejected
        // (change ID prefixes contain no digits)
        assert_eq!(parse("0", &candidates), Err("unrecognized response"));
        assert_eq!(parse("4", &candidates), Err("unrecognized response"));
        assert_eq!(parse("22", &candidates), Err("unrecognized response"));
        assert_eq!(parse("01", &candidates), Err("unrecognized response"));
        assert_eq!(parse("+1", &candidates), Err("unrecognized response"));
        // "a" is outside the change ID alphabet.
        assert_eq!(parse("a", &candidates), Err("unrecognized response"));

        // Whether "22" is rejected depends on the number of candidates: with at
        // least 22 candidates, it's a valid index
        let many_candidates = (0..22)
            .map(|i| ChangeId::new(vec![i; 4]))
            .collect::<Vec<_>>();
        assert_eq!(parse("22", &many_candidates), Ok(21));
        assert_eq!(parse("23", &many_candidates), Err("unrecognized response"));

        // Candidates may share a change ID (e.g. divergent commits); indices
        // still disambiguate.
        let candidates = [
            change_id("qpvuntsm"),
            change_id("qpvuntsm"),
            change_id("zsuskuln"),
        ];
        assert_eq!(
            parse("qpvuntsm", &candidates),
            Err("ambiguous response: matches more than one choice")
        );
        assert_eq!(
            parse("qp", &candidates),
            Err("ambiguous response: matches more than one choice")
        );
        assert_eq!(parse("1", &candidates), Ok(0));
        assert_eq!(parse("2", &candidates), Ok(1));
    }

    /// Records which events were reported.
    #[derive(Default)]
    struct RecordingEventHandler(Vec<String>);

    #[async_trait(?Send)]
    impl RunnerEventHandler for RecordingEventHandler {
        async fn event(
            &mut self,
            event: RunnerEvent,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            let name = format!("{event:?}");
            let name = name.split([' ', '(', '{']).next().unwrap().to_owned();
            self.0.push(name);
            Ok(())
        }

        fn snapshot_progress(&self) -> Option<Box<SnapshotProgress<'_>>> {
            None
        }
    }

    fn test_runner_options() -> RunnerOptions {
        RunnerOptions {
            ignore_working_copy: false,
            integrate_operation: true,
            ignore_immutable: false,
            transaction_attributes: vec![],
        }
    }

    /// Creates a workspace with the CLI's default config, and its environment.
    /// `revset_aliases` override the configured revset aliases.
    fn test_workspace_and_env(
        revset_aliases: &[(&str, &str)],
    ) -> (testutils::TestWorkspace, Arc<WorkspaceEnvironment>) {
        let mut config = testutils::base_user_config();
        config.extend_layers(crate::config::default_config_layers());
        let settings = testutils::user_settings_from_config(config);
        let test_workspace = testutils::TestWorkspace::init_with_settings(&settings);
        let ui = Ui::null();
        let config = settings.config();
        let mut revset_aliases_map = load_revset_aliases(&ui, config).unwrap();
        for (decl, definition) in revset_aliases {
            revset_aliases_map.insert(*decl, *definition, None).unwrap();
        }
        let mut diagnostics = WorkspaceEnvironmentDiagnostics::new();
        let env = WorkspaceEnvironment::new(
            &mut diagnostics,
            &test_workspace.workspace,
            test_workspace.workspace.workspace_root(),
            Arc::new(RevsetExtensions::default()),
            load_fileset_aliases(&ui, config).unwrap(),
            revset_aliases_map,
        )
        .unwrap();
        (test_workspace, Arc::new(env))
    }

    /// Creates a workspace with two concurrent operations, and returns the
    /// workspace, its environment, and the IDs of the operation heads.
    fn workspace_with_concurrent_operations() -> (
        testutils::TestWorkspace,
        Arc<WorkspaceEnvironment>,
        Vec<OperationId>,
    ) {
        let (test_workspace, env) = test_workspace_and_env(&[]);
        let repo = &test_workspace.repo;
        let op_ids = ["operation 1", "operation 2"]
            .map(|description| {
                let tx = repo.start_transaction();
                tx.commit(description).block_on().unwrap().op_id().clone()
            })
            .into_iter()
            .sorted()
            .collect_vec();
        (test_workspace, env, op_ids)
    }

    #[test]
    fn test_load_at_head_concurrent_operations_merged() {
        let (test_workspace, env, op_ids) = workspace_with_concurrent_operations();
        let testutils::TestWorkspace {
            env: _test_env,
            workspace,
            ..
        } = test_workspace;
        let mut event_handler = RecordingEventHandler::default();
        let runner = WorkspaceOperationRunner::load_at_head(
            &mut event_handler,
            workspace,
            env,
            test_runner_options(),
        )
        .block_on()
        .unwrap();
        let parent_op_ids = runner
            .repo()
            .operation()
            .parent_ids()
            .iter()
            .sorted()
            .cloned()
            .collect_vec();
        assert_eq!(parent_op_ids, op_ids);
        assert_eq!(event_handler.0, ["MergingConcurrentOperations"]);
    }

    #[test]
    fn test_load_at_unresolvable_trunk() {
        let (test_workspace, env) = test_workspace_and_env(&[("trunk()", "nonexistent")]);
        let testutils::TestWorkspace {
            env: _test_env,
            workspace,
            repo,
        } = test_workspace;
        let mut event_handler = RecordingEventHandler::default();
        let runner = WorkspaceOperationRunner::load_at(
            &mut event_handler,
            workspace,
            repo,
            env,
            test_runner_options(),
            true,
        )
        .block_on()
        .unwrap();
        assert_eq!(event_handler.0, ["TrunkAliasFallback"]);
        let (_, _, trunk_definition, _) = runner
            .env()
            .revset_aliases_map()
            .get_function("trunk", 0)
            .unwrap();
        assert_eq!(trunk_definition, "root()");
    }
}
