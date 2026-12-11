# Review: `ywntpz::vmlpzx` (mkdocs → Starlight migration)

## Medium: regressions

- [ ] **10. CI no longer catches broken internal links.**
  - The old `ci.yml` ran `mkdocs build --strict`.
  - `web/plugins/remark-strip-md-extension.mjs` rewrites `.md` links without
    checking that the target exists. A test build with
    `[missing](does-not-exist.md)` and `[x](FAQ.md#nonexistent-anchor)` exited
    0 and emitted dead links.
  - Nothing is broken today: 0 broken internal links in the current build.
  - Fix: add `starlight-links-validator` or a similar check.

  **Round 2 (still open, deferred by author):** When you get to this, also
  look at R2-5 below: include and yaml-table failures are warnings only, so
  they'd pass CI just like broken links do.

- [ ] **R2-4. Local `npm run build` keeps serving stale included content.**
  Verified:
  - I changed `CHANGELOG.md` and rebuilt: the change was absent from
    `dist/changelog/index.html`.
  - I rebuilt with `--force`: the change was present.

  Cause: Astro caches rendered markdown in
  `web/node_modules/.astro/data-store.json`, keyed on the digest of the
  `docs/` stub file. It doesn't look at files pulled in by `::include` or
  `::yaml-table`. This affects `CHANGELOG.md`, changelog notes,
  `GOVERNANCE.md`, `git-command-table.yml`, the CLI snapshot after
  `cargo insta accept`, and `AI_POLICY.md`. The dev server likewise misses
  edits to included files until restarted.
  - Not affected: CI (fresh `npm ci`, no cache) and `docs-build-deploy`
    (uses `--force`).
  - The comment in `docs-build-deploy` gives the wrong reason for
    `--force`: "stale cache when building twice". A change of `--base`
    already invalidates the store through the config digest; the includes
    are what actually need `--force`.
  - Fix: `"build": "astro build --force"` in `web/package.json`, or teach
    the include plugins to register their files as dependencies.

- [ ] **R2-5. Include and yaml-table failures are silent.**
  - `web/plugins/remark-include-markdown.mjs:34,41-44,50-55` and
    `remark-yaml-table.mjs:31,38-55` only call `console.warn` on a missing
    file, missing attribute or bad YAML. The build exits 0 with an empty
    block.
  - A `start` marker that isn't found silently includes the *whole* file.
    For example, if clap ever changes the `# Command-Line Help for \`jj\``
    heading that `cli-reference.md` uses as `start`, the insta front matter
    renders as page text.
  - mkdocs' include-markdown errored on a missing file, and `--strict` turned
    other warnings into failures.
  - Fix: `throw` instead of `console.warn`.
  - Also: the header comment at line 8 says paths are relative to the markdown
    file, but they resolve against the `docs/` root.

### Low

- [ ] **R2-14. Dead code carried into `web/`** (older than the range, which
  only renamed the files).
  - `web/src/components/SocialIcons.astro` isn't referenced anywhere.
  - `rehype-slug`, `rehype-autolink-headings` and `marked` in
    `web/package.json` aren't imported anywhere.
  - `remark-gfm` is redundant, since Astro enables GFM by default.

- [ ] **`versions.json` ordering.** The jq in `docs-build-deploy:64-71` always
  inserts at index 1, which assumes the first entry is `prerelease`.
  - A patch release on an older line (v0.48.1 after v0.49.0) is listed above
    v0.49.0, whereas mike sorts by `LooseVersion`.
  - Moving the `latest` alias to the backport isn't new; the old workflow also
    did it.
  - If `prerelease` isn't first or is missing, the first entry stays above the
    new latest.
  - **Still valid**, re-simulated on the live `versions.json`. A new release and
    a re-run of the same release are both correct; a re-run is byte-identical.
- [ ] **The release-only code path is never exercised before release day.**
  `docs.yml` still claims to act as a test for the release docs job, but the
  `jq`/`versions.json`/double-build branch only runs on release.
  **Still valid** (`docs.yml:13-14`).
- [ ] **No `concurrency:`** on `docs.yml` or the release docs job. A release
  plus the push to main both push gh-pages, and one fails non-fast-forward.
  mike had the same race, but the window is now longer because a release does
  two full Astro builds. **Still valid.**
