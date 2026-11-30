## Commit guidelines

- Each commit should be separately reviewable and do one thing. Commits are reviewed individually and PRs are not squash-merged.
- Each commit should build, be formatted properly, pass tests and clippy.
  - Build: `cargo build`
  - Tests: `cargo nextest run --workspace`, or `cargo insta test --workspace --test-runner nextest`
  - Formatting: `cargo +nightly fmt`
  - Clippy: `cargo clippy --workspace --all-targets`
- Refactor in a separate commit from the commit that uses it, don't refactor and implement a new feature in one commit.
- Include tests and documentation in the same commit as the code they cover.
- Squash fix-ups and review feedback into the original commits, do not add "fixup" commits. Update commit messages as appropriate.

## Commit message guidelines

- Commit messages should describe WHY, not HOW.
- Explain the reason for the change unless it's obvious. Put the explanation in the commit message, not just the PR description.
- Start commit message with `<topic>: `, do not use "Conventional Commits".
  - Good: `cli:`, `revset:`, `docs:`, or a command name like `next/prev:`
  - Bad: `chore:`, `feat:`, `fix(docs):`
- Add `Closes #<issue-number>` or `Fixes #<issue-number>` at the end if it resolves an open issue.

## Changelog entries

- Add an entry for changes users should know about: new features, fixed bugs, behavior changes, deprecations, removed limitations.
- No entry for changes users won't notice or don't need to know about ahead of time: reworded messages, refactors, documentation.
- Never add to `CHANGELOG.md` directly. Add a note file in the same commit as the change.
- `uv run changelog new` is interactive. Write the file directly instead: `changelog/<type>/<name>.md`, where `<type>` is `feature`, `fix`, `breaking`, `deprecation`, `packaging`, or `security`.
  - The file contains only the entry text: no leading bullet, Markdown wrapped at 78 columns.
  - Link the issue if there is one: `[#1234](https://github.com/jj-vcs/jj/issues/1234)`.
  - One note per user-visible change. A breaking change that is also a feature or fix gets one note in each directory.
- Validate with `uv run changelog check`.

## Deprecations and removals

- Never remove or rename a command, flag, or config option outright. Keep it working, print a deprecation warning, and remove it 6 releases later (releases are monthly).
  - Mark the code with `// TODO: Delete in jj 0.<N>+`, where `<N>` is the next release's minor version plus 6. The root `Cargo.toml` `version` is the latest release.
  - Config option renames: add a `ConfigMigrationRule` to `default_config_migrations()` in `cli/src/config.rs`.
  - Add a `changelog/deprecation/` note.
- Repo format changes (anything stored in `.jj/`) must stay backwards-compatible for at least 12 releases. Consider forwards compatibility too. Ask the user before changing the repo format.

## Style guide

- No panics. `.unwrap()` and indexing are fine only when earlier checks or documented invariants guarantee them.
- Prefer `jj-lib` tests over end-to-end `jj` CLI tests (about 100x faster). Use CLI tests for the command itself, e.g. that a flag is respected.
- Use Itertools `collect_vec()` and `try_collect()` instead of `.collect::<Vec<_>>()` or `let x: Vec<_> = ....collect()`.
- User-facing messages (`ui.status()`, `ui.warning_default()`, etc.):
  - End with a period, unless the message ends with an interpolated value, ID, or symbol.
  - Always use the plural with counts: `"Rebased {n} descendant commits."`, never `commit(s)` or singular/plural branching.
- Doc comments follow Rust RFC 1574: a one-line summary, then a blank `///` line before any more text. Functions use third person ("Returns ...").
- `jj` subcommand docs go on the `*Args` struct.
  - First line: imperative, no trailing period, e.g. "Create a new bookmark". Subcommand groups: "Manage ...".
  - Commands with a default alias in `cli/src/config/misc.toml` end the first line with `[default alias: <alias>]`.
  - Explain complex behavior in the doc comment itself, not only on the website. Headings must be level 3 (`###`) or deeper.
- Argument and option docs:
  - First line has no trailing period. Nouns answer "what is it", verbs use imperative mood.
  - Repeatable arguments: singular name, and end the first line with "(can be repeated)".
  - Mention the default, or the config setting it comes from (not that setting's value).
- After changing command or argument docs, update `cli/tests/cli-reference@.md.snap`: `cargo insta test --accept --workspace -- test_generate_md_cli_help`.
- Revset, fileset, and template function docs:
  - Signatures: `parents(x, [depth])`, `remote_bookmarks([name_pattern], [[remote=]remote_pattern])`, `concat(content: Template...) -> Template`. Types only in the template language.
  - First sentence: fileset and template functions use third person ("Matches ...", "Serializes ..."). Revset functions describe the resulting set, without "Returns" ("No commits.").
  - Refer to arguments in backticks. Mention defaults for optional arguments and edge cases.
- Markdown and TOML: wrap at 80 columns. Check Markdown with `uvx rumdl check .`.
- Built-in config TOML (`cli/src/config/`):
  - Longer `[revsets]` and `[templates]` defaults delegate to a `builtin_...` function alias.
  - `[revset-aliases]`: no non-function aliases (they can conflict with bookmark and tag names).
  - `[template-aliases]`: non-function aliases start with `builtin_`; function aliases preferably start with `format_`.
  - `[colors]`: define colors for semantic labels (`author`, `conflict`), never for color names. Avoid `"bright yellow"`.

## Development environment

- Code must compile with the MSRV: `rust-version` in the root `Cargo.toml`. Formatting needs the nightly toolchain.
- Required tools: `cargo-nextest`, `cargo-insta`, `uv` (changelog), `npm` (docs).
- CLI output is covered by `insta` snapshot tests. After an intended output change, run `cargo insta test --workspace --test-runner nextest --accept` and review the `.snap` diffs.
- Debug builds and tests can fill `target/` with tens of GB. Run `cargo clean` if the disk fills up.

## Profiling

- Tracing: `JJ_TRACE=/tmp/trace.json jj <args>` writes a Chrome trace (open in https://ui.perfetto.dev/). Add `JJ_TRACE_INCLUDE_ARGS=1` to record argument values.
  - Only functions with `#[instrument]` or explicit `trace_span!` appear. Add `#[instrument]` to profile uninstrumented code.
- Sampling, which also covers uninstrumented code and dependencies like gitoxide: `samply record jj <args>` or `cargo flamegraph --bin jj -- <args>`.

## Documentation

- Run docs commands from the `web/` directory. Run `npm install` first if `web/node_modules/` doesn't exist.
- Build the docs: `npm run build`
- Run web server on localhost:4321: `npm run dev`
