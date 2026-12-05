## Commit guidelines

- Each commit should be separately reviewable and do one thing.
- Each commit should build, be formatted properly, pass tests and clippy.
  - Build: `cargo build`
  - Tests: `cargo nextest run --workspace`, or `cargo insta test --workspace --test-runner nextest`
  - Formatting: `cargo +nightly fmt`
  - Clippy: `cargo clippy --workspace --all-targets`
- Refactor in a separate commit from the commit that uses it, don't refactor and implement a new feature in one commit.
- Squash fix-ups and review feedback into the original commits, do not add "fixup" commits. Update commit messages as appropriate.

## Commit message guidelines

- Commit messages should describe WHY, not HOW.
- Explain the reason for the change unless it's obvious.
- Start commit message with `<topic>: `, do not use "Conventional Commits".
  - Good: `cli:`, `revset:`, `docs:`
  - Bad: `chore:`, `feat:`, `fix(docs):`
- Add `Closes #<issue-number>` or `Fixes #<issue-number>` at the end if it resolves an open issue.

## Changelog entries

- Add changelog entries in a commit for these reasons:
  - Teach existing users about changes that affect their behavior. For example new features or fixed bugs would be good to know, as well as deprecations.
  - Attract new users. Maybe there was some limitation (lack of support for something they needed), or maybe a shiny new feature really spoke to them.
  - Avoid changelog entries for changes that don't affect user behavior. Examples: Reworded error message, backend refactors, documentation updates.
- Read `changelog/README.md` for instructions when adding an entry.

## Documentation

- Build the docs: `uv run mkdocs build`
- Run web server on 127.0.0.1:8000: `uv run mkdocs serve`
