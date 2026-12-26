---
title: How to do a release
---

## Create release PR

Create a PR with the following steps, and get it reviewed and merged as usual.
See <https://github.com/jj-vcs/jj/pull/10837> for an example, or see
<https://github.com/jj-vcs/jj/pulls?q=is:pr+release+in:title> for all previous
release PRs.

For ease of explanation, the following will use `$OLD_VERSION` and
`$NEW_VERSION` as placeholders. For example, `$OLD_VERSION` could be `0.32.0`
and `$NEW_VERSION` could be `0.33.0`.

### Generate changelog

Start by compiling the changelog notes in `changelog/` into a new section of
`CHANGELOG.md` (requires [`uv`](contributing.md#install-uv)):

```shell
uv run changelog release $NEW_VERSION
```

This script does the following:

- Adds a `## [$NEW_VERSION] - <date>` section above the previous release
  (the date defaults to today; pass `--date YYYY-MM-DD` to override it)
- Fills in its "Contributors" section
- Adds the link comparing `$OLD_VERSION` with `$NEW_VERSION` at the bottom of
  `CHANGELOG.md`
- Deletes the notes from the `changelog/` directory

To see the new release section without modifying any files, run
`uv run changelog preview`.

Note: Listing contributors requires the [GitHub CLI](https://cli.github.com/).

Then copy-edit the new section in order to:

* Add a `### Release highlights` section if relevant, at the top (below
  "Security fixes", if any)
* Add GitHub usernames to contributors if any are missing
* Put more important items first so the reader doesn't miss them
* Make items consistent when it comes to language and formatting
* Catch any miscategorized changelog items, such as a breaking change that was
  filed as a new feature

### Update Cargo versions

Search and replace `$OLD_VERSION` for `$NEW_VERSION` in `Cargo.toml`, then run
`cargo check` to update `Cargo.lock` (don't do that one manually). For example:

```shell
# Escape the dots in the version so it doesn't match as a wildcard.
sed -E -i 's/^(jj-.*)"0\.32\.0"/\1"0.33.0"/g' Cargo.toml
# On macOS, pass an empty 'extension' to `-i`:
sed -E -i '' 's/^(jj-.*)"0\.32\.0"/\1"0.33.0"/g' Cargo.toml
```

The version changes in `Cargo.toml` should update `workspace.package.version`
and all `workspace.dependencies.jj-*.version` values. Make sure to check that
other packages aren't affected.

### Send and merge the PR

Push the commit and send it for review as usual. All `changelog/*/*.md` note
files should be deleted, `Cargo.toml` and `Cargo.lock` should be modified to
`$NEW_VERSION`, and `CHANGELOG.md` should be modified with the new section. The
review will likely be mostly regarding changelog wording fixes or reorders.

If review takes a little bit, make sure to update the date in the version header
to the final date of the release.

## Create a tag and a GitHub release

After the PR has been merged:

1. Go to <https://github.com/jj-vcs/jj/releases> and click "Draft a new release"
2. Click "Select tag" and enter "v0.\<number\>.0" (e.g. "v0.33.0") to create a
   new tag
3. Click "Target", then "Recent commits", and select the commit from your merged
   PR
4. Use the version name with a leading "v" (e.g. "v0.33.0") as "Release title"
5. Paste the following header into the message body. Note that it includes a
   pinned docs link to `$NEW_VERSION` (you should edit it):
   ```md
   ### About

   jj is a Git-compatible version control system that is both simple and powerful.
   See the [installation instructions](https://docs.jj-vcs.dev/v$NEW_VERSION/install-and-setup/) to get started.
   ```
6. After that, paste everything from the changelog for the current version from
   your PR in the rest of the message body (only include the level-3 headings,
   including the contributors list)
7. Keep "Latest" selected for "Release label" (should be default)
8. Check "Create a discussion for this release" (Category: General)
9. Click "Publish release"

## Discord announcement

Any time after the GitHub release, post a message in the Discord
[#announcements] channel with a link to the releases page (e.g.,
<https://github.com/jj-vcs/jj/releases/tag/v0.33.0>).

[#announcements]: https://discord.com/channels/968932220549103686/1245847953726378124

## Publish the crates to crates.io

### Prerequisites

#### API token scopes

To interact with crates via the `cargo` CLI, you should have an API token
(<https://crates.io/settings/tokens>) with the following scopes:

- `change-owners` (in case you need to invite owners on new crates)
- `publish-new` (in case you need to create new crates)
- `publish-update` (to update versions of existing crates)

Run `cargo login` to set your API token in the CLI.

#### Owner on existing crates

You must be an owner of existing crates in order to update them. Check
<https://crates.io/me/pending-invites> for any pending invites from previous
releases. (You only need to accept ownership when a new crate is created, not on
every release.)

### Publish

After the PR has been merged, create a new clone of the repo[^1]:

```shell
cd $(mktemp -d)
jj git clone https://github.com/jj-vcs/jj
cd jj
jj new v0.<number>.0
```

Publish each crate:

```shell
cargo publish --workspace
```

This will update all existing crates and create any new crates.

If this command fails partway through (such as missing permissions due to API
token or not being an owner), you may have to manually run
`cargo publish --package jj-<package>` (repeatable flag) for all the remaining
crates, or `cargo publish --workspace --exclude jj-<package>` to exclude ones
that have already succeeded. To get a list of all the crates we have:

```shell
grep -E -o '^jj-[^ ]+' Cargo.toml
```

[^1]: We recommend publishing from a new clone because `cargo publish` will
      archive ignored files if they match the patterns in `[include]`
      ([example](https://github.com/jj-vcs/jj/blob/b95628c398c6c3d11f41bdf53d0aef11f92ee96d/lib/Cargo.toml#L15-L22)),
      so it's a security risk to run it in an existing clone where you may have
      left sensitive content in an ignored file.

### Invite other maintainers to any new crates

If new crates were created, please invite the other maintainers to those new
crates. You can find the new crates that were added by inspecting:

```shell
# Compare crates in `Cargo.toml` in the previous version with crates currently
# in `Cargo.toml`.
# Replace `jj util diff` with `comm -13` if you want just the new names.
jj util diff \
  <(jj file search -r "remote_tags(exact:v$OLD_VERSION)" -p '^jj-' Cargo.toml | grep -E -o 'jj-[^ ]+' | sort) \
  <(grep -E -o '^jj-[^ ]+' Cargo.toml | sort)
```

You can see the list of current owners with something like (requires the
`crate-owner-invitations` scope on your API token):

```shell
cargo owner jj-cli --list
```

For each new crate, run this command with the maintainer usernames:

```shell
cargo owner jj-<new-crate> --add owner1 --add owner2 --add owner3
```

This command will fail if any given username is already an owner or already
invited. Check `cargo owner jj-<new-crate> --list` first if you've already done
a partial invite.

<!--
We can set a GitHub team as a crate owner instead:
https://doc.rust-lang.org/cargo/reference/publishing.html#cargo-owner. This
would make this process slightly simpler and also cleanly handle maintainer
transitions. We'll look into it; might require org permissions from Google.
-->
