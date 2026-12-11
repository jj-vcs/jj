# Review: `ywntpz::vmlpzx` (mkdocs → Starlight migration)

Method: both sites were built (old mkdocs: 54 pages, new Starlight: 55) and
diffed page by page (page list, heading ids, internal links, element counts,
word-level prose and code-block diffs). Three parallel reviews covered
deploy/CI, content syntax and contributing/install docs. A fourth pass tried to
refute every finding that only one source had made, by reproducing it in
throwaway git repos and shell simulations; all findings survived (one only
partly).

Line numbers refer to the tip of the range (`vmlpzx`).

Scratch material (builds, comparison scripts, reproductions):
`/tmp/claude-1000/s/327353242629/scratchpad/`. The git worktrees
`/tmp/claude-1000/s/327353242629/scratchpad/old` and
`/tmp/claude-1000/s/327353242629/scratchpad/new` can be removed with
`git worktree remove --force <path>`.

## High: will break on the first deploy or release

- [ ] **1. `/latest/FAQ` and `/latest/governance/GOVERNANCE/` will 404.**
  - Starlight's glob loader lowercases slugs to `faq/` and
    `governance/governance/`.
  - The deploy script `rm -rf`s the old `latest/`, GitHub Pages is
    case-sensitive, and there's no redirect (only `branches.astro` exists).
  - Hard-coded links that break:
    - `cli/src/commands/edit.rs:33` (`jj edit --help`):
      `https://docs.jj-vcs.dev/latest/FAQ#how-do-i-resume-working-on-an-existing-change`.
      It also renders on the docs' own CLI reference page via
      `cli/tests/cli-reference@.md.snap:1139`.
    - `README.md:200`: `https://docs.jj-vcs.dev/latest/FAQ`.
    - Any external link to either old URL.
  - All other `docs.jj-vcs.dev/latest/...#anchor` URLs in the source tree (53)
    resolve in the new build.
  - Fix options: redirect pages for `FAQ` and `governance/GOVERNANCE`, or a
    custom slug in the front matter, plus updating the in-repo links.

- [ ] **2. A failing `jq` empties `versions.json`.**
  - Location: `.github/scripts/docs-build-deploy:64-71`.
  - The script is `#!/bin/sh` with `set -e` and no `pipefail`. If the first
    `jq` fails (file missing, malformed, or an entry without `aliases`), the
    second `jq` gets empty input and exits 0.
  - A 0-byte `versions.json` is then committed and pushed, which kills the
    version switcher on every version, old mike ones included.
  - Reproduced with `sh -ec 'jq ... versions.json | jq . > out.json'`: the
    pipeline succeeds and the output is 0 bytes.
  - Fix: write to a temp file per step, or validate the output (non-empty,
    `jq -e 'type == "array"'`) before the `mv`.

- [ ] **3. The fork-deploy instructions and the local script are broken and
  destructive.**
  - Location: `docs/contributing.mdx`, around 663-711 ("Building the entire
    website"), and `.github/scripts/docs-build-deploy`.
  - The docs say to edit tracked files (`.github/scripts/docs-build-deploy`,
    `web/astro.config.mjs`, `web/src/components/VersionSwitcher.astro`) and
    then run the script. Its `git checkout gh-pages` aborts with "Your local
    changes ... would be overwritten by checkout". In a colocated jj repo, `@`'s
    changes always look dirty to git, so this always fires. Reproduced.
  - Even on a clean tree:
    - The script never switches back, so git HEAD stays on `gh-pages` and the
      next jj command puts `@` on top of it.
    - The tracked `web/.gitignore` is deleted on checkout. gh-pages' root
      `.gitignore` doesn't cover `node_modules`, so jj snapshots about 500 MB
      of `web/node_modules`.
    - `git restore CHANGELOG.md changelog/` runs unconditionally and silently
      throws away a contributor's uncommitted changelog edits. Before, this
      happened only in CI workflow steps.
    - After a failed or aborted run, `<site>-staging/` is left behind. On the
      next run, `mv web/dist "$site-staging"` moves `dist` *inside* the
      existing directory, and the stale top level gets deployed. Reproduced.
  - mike never checked out a branch (it used commit-tree), so none of this
    happened before.
  - Fix options: build the gh-pages commit in a separate `git worktree` instead
    of switching branches, move the `git restore` into the workflows, and
    `rm -rf` staging dirs before use.

- [ ] **4. The npm instructions don't state a Node version, and distro Node is
  too old.**
  - Location: `docs/contributing.mdx:578-603`.
  - It recommends `dnf/apt/pacman install npm` and never names a Node version.
  - `web/node_modules/astro/package.json` has
    `"engines": {"node": ">=22.23.4"}`, and `astro/bin/astro.mjs` refuses to
    run on older versions.
  - Ubuntu 24.04 and Debian 12 ship Node 18; Debian 13 ships Node 20.
  - Fix: state "Node >= 22" and point to nodejs.org, nvm or mise.

## Medium: regressions

- [ ] **5. Nested lists flattened in two design docs.**
  - The parent item is `*   text` (content at column 4) and the child is
    `  *   text` (indented 2). python-markdown with `mdx_truly_sane_lists`
    nested these; CommonMark makes them siblings.
  - `docs/design/managed-config.md`: line 43 (child of 41), and 279-295 (the
    whole "Decision: Trunk vs @" scenario list; every "Here, you want to read
    from ..." answer now reads as a peer of its question).
  - `docs/design/secure-config.md`: 110 (non-goals), 219 (sub-bullets under
    ordered step 6 break out of the `<ol>` into a separate `<ul>`), 321.
  - A scan of every docs file, plus `CHANGELOG.md`, `GOVERNANCE.md`,
    `AI_POLICY.md` and the CLI snapshot, found no other cases.
  - Fix: indent the children 4 spaces.

- [ ] **6. Smartypants turns CLI flags into em dashes.**
  - `docs/design/run.md:217-232`: an unbackticked flag list (`--command`,
    `-j, --jobs`, `--keep-going`, `--clean`, `--error-strategy=...`) renders as
    `—command`, `—jobs`, and so on. mkdocs had no smarty extension.
  - Prose `--` also becomes `—` in `operation-log.md`,
    `technical/concurrency.md`, `revsets.md`, `git-comparison.md` and
    `design/jj-converge-command.md`. That's fine.
  - Fix: backtick the flags in `run.md`, or disable `smartypants`.

- [ ] **7. Heading anchor ids changed site-wide.**
  - github-slugger doesn't collapse runs of `-` and spaces, keeps a trailing
    `-`, and uses `-N` instead of `_N` for duplicates.
  - No internal link or in-repo URL uses the old ids, but inbound deep links
    from outside (and from old mike-built versions) will land at the top of the
    page.
  - Examples (old → new):
    - changelog: every version anchor, e.g. `0480-2026-12-03` →
      `0480---2026-12-03`, plus all `*_N` duplicates (`new-features_1` →
      `new-features-1`).
    - cli-reference: `arguments_1`/`options_1`/`subcommands_1` → `-1`, etc.
    - FAQ:
      - `i-made-a-commit-and-jj-git-push-all-says-nothing-changed-...` → `...jj-git-push---all-says...`
      - `is-there-something-like-git-rebase-interactive-or-hg-histedit` → `...git-rebase---interactive...`
      - `how-do-i-revert-a-merge-commit-jj-revert-r-merge-does-nothing` → `...jj-revert--r-merge...`
      - `how-do-i-deal-with-conflicted-bookmarks-after-bookmark-name` → `...bookmarks--after...`
      - `can-i-interactively-create-...-git-add-p-git-commit-or-hg-commit-i` → `...git-add--p--git-commit-or-hg-commit--i`
    - bookmarks: `automatic-tracking-of-bookmarks-auto-track-bookmarks-option` → `...bookmarks--auto-track...`
    - config:
      - `bookmark-tag-listing-order` → `bookmark--tag-listing-order`
      - `prioritize-revsets-in-the-log-over` → `...-over-`
      - `using-scope-tables` → `using---scope-tables`
      - `default-revisions_1` → `default-revisions-1`
      - `default-template_1` → `default-template-1`
      - `configuration_1` → `configuration` (the h1 no longer takes the base id)
    - community_tools: `gg-gui-for-jj` → `gg---gui-for-jj`
    - windows: `typing-in-powershell` → `typing--in-powershell`
    - guides/cli-revision-options: `special-cases-that-use-r` → `special-cases-that-use--r`
    - project-decisions:
      - `community-aliases-configs-shareables` → `community-aliases--configs--shareables`
      - `jj-commands-in-path` → `jj--commands-in-path`
    - style_guide:
      - `command-argument-option-comments` → `command-argument--option-comments`
      - `fileset-revset-templating-language-functions` → `fileset--revset--templating-language-functions`
    - design/managed-config: `decision-trunk-vs` → `decision-trunk-vs-`
    - design/git-submodules: `phase-an-ideal-world` → `phase--an-ideal-world`
    - install-and-setup: `from-source_1`, `homebrew_1` → `-1`
    - design/sparse-v2: `command-syntax_1`
    - design/git-submodule-storage: two `_1` duplicates
  - Possible mitigation: a custom slugger matching python-markdown's toc
    slugify, or explicit `{#id}` on the most-linked headings (FAQ entries,
    changelog versions).

- [ ] **8. Canonical URLs no longer point to `latest`.**
  - mike's `canonical_version: latest` made every versioned page canonicalise
    to latest (e.g. `git show FETCH_HEAD:v0.48.0/index.html` has
    `<link rel="canonical" href="https://docs.jj-vcs.dev/latest/">`).
  - Starlight emits a self-referential canonical from `site` + `--base`.
    Verified with a `--base /v0.49.0/` build:
    `<link rel="canonical" href="https://docs.jj-vcs.dev/v0.49.0/faq/"/>`.
    `prerelease` is affected the same way.
  - Search engines will index pinned and prerelease copies instead of being
    steered to latest.
  - Fix: override the canonical in a `Head` component override (or `head`
    config) to point at `/latest/<path>`.

- [ ] **9. Version switching degrades.**
  - New → old: `web/src/components/VersionSwitcher.astro:66-71` navigates to
    `${siteBase}${selectedVersion}/${pagePath}` with no existence check and
    drops the hash and query. For example `/latest/faq/` → `/v0.48.0/faq/`
    (mike built `FAQ/`), or any page that didn't exist in the old version, is
    a 404. There is no root `404.html` on gh-pages, so users get GitHub's
    generic 404.
  - Old → new: Material's version selector (in the bundle on gh-pages)
    fetches `sitemap.xml` from the target version to map the current path.
    Starlight produces only `sitemap-index.xml` and `sitemap-0.xml`, so the
    lookup fails and the user lands on the version root instead of the same
    page.
  - Fix options: have the switcher `HEAD`-check the target and fall back to
    the version root; emit a `sitemap.xml` (or copy `sitemap-0.xml` to that
    name) in the deploy script.

- [ ] **10. CI no longer catches broken internal links.**
  - The old `ci.yml` ran `mkdocs build --strict`.
  - `web/plugins/remark-strip-md-extension.mjs` rewrites `.md` links without
    checking that the target exists. A test build with
    `[missing](does-not-exist.md)` and `[x](FAQ.md#nonexistent-anchor)` exited
    0 and emitted dead links.
  - Nothing is broken today: 0 broken internal links in the current build.
  - Fix: add `starlight-links-validator` or a similar check.

- [ ] **11. The release docs tarball no longer works offline.**
  - Location: `.github/workflows/release.yml:118-124`.
  - It used to be built with `MKDOCS_OFFLINE=true` and could be browsed via
    `file://`. The new `npm run build` uses root-absolute `/_astro/...` paths
    and pagefind search, so it only works served at a web server root.
  - `contributing.mdx` already admits this, but the `build:docs` description
    in `.config/mise.toml:48` and the `flake.nix` comment still say "offline".
  - Decide: accept it (and fix the wording), or document "serve with a local
    HTTP server" in the release notes or tarball.

- [ ] **12. `jj help -k` now prints raw front matter and markup.**
  - `cli/src/commands/help.rs:120-150` `include_str!`s `bookmarks.md`,
    `config.md`, `filesets.md`, `glossary.md`, `revsets.md`, `templates.md` and
    `tutorial.md` verbatim.
  - Each now starts with `---\ntitle: ...\n---` instead of `# Title`.
    `revsets.md` has `<details><summary>` blocks, `config.md` and
    `templates.md` have `:::` asides, and `tutorial.md` links
    `install-and-setup.mdx`.
  - `test_help_keyword` compares against the same files, so the tests still
    pass.
  - Fix: strip the front matter (and maybe render the title as `# Title`) in
    `help.rs`.

## Low: lost features, polish and stale references

- [ ] **Edit links gone.** mkdocs had `content.action.edit` with
  `edit_uri: edit/main/docs/`; there's no Starlight `editLink`. If you add one:
  Starlight builds the URL as `baseUrl + entry.filePath`, and `filePath` is
  `../docs/FAQ.md`, so the base has to end in `/web/` (e.g.
  `https://github.com/jj-vcs/jj/edit/main/web/`).
- [ ] **Prerelease looks the same as latest.** The old `docs.yml` set
  `MKDOCS_SITE_NAME="Jujutsu docs (prerelease)"` and
  `MKDOCS_PRIMARY_COLOR="blue grey"`. There's no equivalent now; only the
  dropdown says "prerelease". Consider a banner or title suffix based on the
  base path or an environment variable.
- [ ] **Tabs no longer sync.** mkdocs had `content.tabs.link`, but there's no
  `syncKey` anywhere. The 5 Standard/Dynamic groups in
  `docs/install-and-setup.mdx` (around 269-339) and the groups in
  `contributing.mdx` no longer switch together.
- [ ] **Rebuilding an old release can't work as described.** Location:
  `contributing.mdx:703-711`. `jj new v1.33.1` drops the base-path edits, and
  every existing tag (v0.45.1 through v0.48.0) has the old mike-based
  `docs-build-deploy`. Also, `v1.33.1` is a made-up version.
- [ ] **No `npm install` in the "build the entire website" steps.** Location:
  `contributing.mdx:687-693`. The script only runs `npm run build`; on a fresh
  clone that fails with `astro: not found`.
- [ ] **Wrong preview path.** `contributing.mdx:626-639` says "run while inside
  `web/`" and then `python -m http.server -d web/dist`, a path that doesn't
  exist from `web/`. `npm run preview` already exists. (`python` is often only
  `python3`, too.)
- [ ] **Version switcher location.** `contributing.mdx:208` says "top-left";
  it's now in the right side of the header (`ThemeVersionSelect.astro`).
- [ ] **`flake.nix:110-115`.** The devShell comment still says "For building
  the documentation website" with `uv`, `python3`, `python3Packages.numpy`,
  and there's no `nodejs`. uv and python are still needed for the changelog
  tool and codespell; numpy isn't. `contributing.mdx:518-520` claims the
  devShell covers "any other recommendations in this guide".
- [ ] **`versions.json` ordering.** The jq in `docs-build-deploy:64-71` always
  inserts at index 1, which assumes the first entry is `prerelease`.
  - A patch release on an older line (v0.48.1 after v0.49.0) is listed above
    v0.49.0, whereas mike sorts by `LooseVersion`.
  - Moving the `latest` alias to the backport isn't new; the old workflow also
    did it.
  - If `prerelease` isn't first or is missing, the first entry stays above the
    new latest.
- [ ] **The release-only code path is never exercised before release day.**
  `docs.yml` still claims to act as a test for the release docs job, but the
  `jq`/`versions.json`/double-build branch only runs on release.
- [ ] **No `concurrency:`** on `docs.yml` or the release docs job. A release
  plus the push to main both push gh-pages, and one fails non-fast-forward.
  mike had the same race, but the window is now longer because a release does
  two full Astro builds.
- [ ] **`jj fix` / rumdl.** The `jj fix` config shown at `contributing.mdx:359`
  uses `patterns = ["glob:**/*.md"]`, so it skips the `.mdx` files, while
  `.config/rumdl.toml:17` includes `**/*.mdx`.
- [ ] **Static files no longer published.** `/config.toml`,
  `/git-command-table.yml`, `/images/LICENSE` (logo licence), and
  `/sitemap.xml` (replaced by `sitemap-index.xml` and `sitemap-0.xml`; see #9).
  `technical/types.svg` moved under `_astro/`. Nothing in the repo links to
  these URLs.
- [ ] **Asides relabelled.** `!!! warning` now shows "Caution" and `!!! info`
  shows "Note". Cosmetic.
- [ ] **`.mdx` files.** `contributing.mdx` and `install-and-setup.mdx` no longer
  render as markdown on github.com (`{/* */}` comments and `<Tabs>` show as
  raw text), and the Debian `assets` (`cli/Cargo.toml:164-166`, `docs/*`) now
  ship `.mdx` sources.
- [ ] **Stale files and config:**
  - `pyproject.toml`:
    - Lines 1-2 say the dev group "sets up tools for building jj
      documentation".
    - `name = "jj-docs"`.
    - Line 44 suggests `--skip=./rendered-docs`.
    - The codespell `skip` doesn't include `web/dist`, so a bare
      `uv run codespell` after a build scans minified JS.
  - mise uses Node 24, CI uses Node 22.
  - `.config/mise.toml:4` points to the old `jj-vcs.github.io/jj` domain (older
    than this series; the anchor still exists).
  - The `starlight/` directory is still on gh-pages, still served and indexed
    with self canonicals. Delete it after the switch.
- [ ] **Small cosmetic content diffs.**
  - In the CLI reference, `JJ_EMAIL=foo@bar.com` now gets autolinked as an
    email address (GFM autolink literal).
  - The `<summary>` in `config.md` ("Tips for using `diffedit3-ssh`") shows
    literal backticks. That was already the case with mkdocs.

## Checked and fine

- No leftover mkdocs syntax (`!!!`, `???`, `===`, `{: }`, `--8<--`, `{% %}`,
  emoji shortcodes, `markdown="1"`).
- All 27 asides render with titles; no early or late termination; only
  note/tip/caution/danger were produced.
- The 3 `<details>` blocks in `revsets.md` render their markdown.
- No MDX breakage; `{#id}` custom heading ids work via `remark-heading-id`.
- Frontmatter titles match the old h1s; no h1 is left in any body.
- Includes resolve: changelog, CLI reference, GOVERNANCE, and AI_POLICY with
  `headingOffset`.
- The git-command-table matches: 64 rows and the same code cells.
- The mermaid diagram (1 old, 1 new) and `types.svg` render.
- The sidebar contains exactly the same pages as the old mkdocs nav.
- No broken internal links (the `glossary#colocated-repos` hit works via
  `<a name>`).
- favicon, logo, pagefind search and the `branches` → `bookmarks` redirect all
  work under a versioned `--base`.
- `config-schema.json` is emitted at `<base>/config-schema.json`, JSON-equal to
  `cli/src/config-schema.json`.
- The old hand-maintained Starlight test copy had no manual fixes that the new
  tree lacks.
- About a dozen places render *better* than with mkdocs:
  - fenced code right after a paragraph (CLI reference diagrams, managed-config,
    revsets, templates);
  - markdown inside the config `<details>`;
  - `\<` in `releasing.md`;
  - consecutive testimonial blockquotes no longer merged;
  - the `<added> ... <removed>` example in `config.md`.
