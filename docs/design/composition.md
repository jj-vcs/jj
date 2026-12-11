# Native repository composition

Author: [Philocalyst](mailto:milestheperson@posteo.net)

Status: Draft (nothing in this design is implemented yet)

## Objective

Our storage format partner today, Git, has a historically high-friction approach to cross-repository work: submodules require manual pointer commits and careful push ordering, `git subtree` synthesizes separate history, etc.

Solutions which lie on top of it, such as [Josh](https://josh-project.dev/), exist and are practically used within large software efforts, such as the Rust project, as a way to make multi-repo development sane and practical. While monorepos currently appear to hold the largest mindshare, reading through company reports and discussions on the subject reveals that this is really a second-order impact of poor UX surrounding multi-repo development, rather than a stance on principle. My goal with this proposal is to avoid the need for secondary tooling to facilitate things which repositories naturally encapsulate: independent release cycles, ownership, and access boundaries, so developers can organize their work in a way which feels elegant to them, rather than what their VCS allows to feel elegant.

I would characterize this split of usability around the difference between storage/ownership (the location in which commit graphs are persisted, and who the people are who contribute to those graphs) and editing (manipulating those commits, and persisting changes from the working copy to those commits). As Martin von Zweigbergk noted on [#7490] (and Emily Shaffer on [#2919]), we should design clean jj-native semantics first and map them onto Git submodules at the backend boundary. To be specific:

1. **Edit and rewrite across repositories in one workspace:** clone a host and its components, edit both in one working copy, and run `diff`, `describe`, `split`, `squash`, `rebase`, `parallelize`, `revert`, `absorb`, `undo`, and `git push` without manual pointer commits. This replaces `Submodules: No` in [git-compatibility.md] and delivers the "Phase ?: An ideal world" workflow in [git-submodules.md] (while deliberately keeping unrelated upstream pin conflicts explicit rather than silently auto-merging them). See [The product merge](#the-product-merge) and [Sealing](#sealing).
2. **Keep local editing non-modal and low-churn:** editing files or commit descriptions should not mint throwaway commits in another repository, trigger signing prompts on every edit, break `jj split`, or leave modal config state behind when checking out an older revision. See [Expansion and snapshot](#expansion-and-snapshot) and [Git projection](#git-projection).
3. **Make selection conflicts first-class:** store competing upstream pins as `Merge<T>` values with clear status and one-command resolution, without silently merging unrelated dependency histories ([#7806]). See [Step 1: history selection](#step-1-history-selection).
4. **Unify mounted components and projected workspaces:** use one invertible prefix-lens model both to mount a slice of a dependency inward and to check out a slice of a monorepo outward ([#2288], [sparse-v2.md]). See [Lenses](#lenses).
5. **Keep one operation log and standard Git artifacts:** one `jj undo` and `jj op restore` scope across stores, command latency proportional to what changed, and published commits made of standard Git objects (readable commits, mode-`160000` gitlinks, and `.gitmodules`). See [One operation log](#one-operation-log) and [Git projection](#git-projection).

### Non-goals

- **Dependency resolution:** it is really easy to fall down the slope of version management with submodules. jj only records exact pins ([#2919]).
- **Atomic pushes across unrelated servers:** I also don't want to turn jj into a distributed systems problem, and this work doesn't change the fact that two Git servers cannot share one transaction. As a consequence of the design however (sealing first, pushing deepest-first, and recording partial results), retries stay safe. See [Publication and partial failure](#publication-and-partial-failure).
- **Server-side history filtering:** If you are a lover of Josh, then know that filtered remotes are feasible! Not in the core, but as export adapters over this model, and trivial enough to not have to spin up a VC-backed company.
- **Access control through lenses:** You'd have to be pretty crafty to consider this, but the scope of a lens is only the working copy. Beyond managing things with separate repositories (which this does make easier), there's work going on with ACL backends like `SecretBackend` ([#10814]).
- **Automatic cross-repository file-history transfer:** This wouldn't be that hard to add, and I would find it intuitive, but it would always be sort of brittle (in the sense of tracking it over time). So moving a file across a boundary is a delete in one store and an add in the other.
- **Changing Git:** published Git artifacts remain standard commits, gitlinks, refs, and `.gitmodules` entries, so nothing special!

### Desired UX

The examples below use an application `app` that mounts a library `parser` at `lib/parser`. Commands and output are illustrative.

#### Cloning and editing across repositories

Cloning fetches components whose URLs are trusted (same-owner HTTPS or explicitly approved, see [Fetching and trust](#fetching-and-trust)) and materializes them into one working copy:

```console
$ jj git clone https://example.org/acme/app
Fetching into new repo in "/home/me/app"
Fetching component "parser" from https://example.org/acme/parser
Working copy  (@) now at: kpqxywon 1a2b3c4d (empty) (no description set)
Parent commit (@-)      : zzzzzzzz 9f8e7d6c main | Release 2.3
Components:
  parser  lib/parser  81ad2c3f (main@origin)
```

Editing files in both repositories feels like editing one repository. Because it is THAT seamless, jj will print a one-time note, so the printout on push isn't a surprise.

```console
$ $EDITOR src/eval.rs lib/parser/src/parse.rs
$ jj describe -m 'Accept multiline expressions'
Note: lib/parser belongs to component "parser". Edits are tracked as unsealed
      local content on 81ad2c3f and sealed into a parser commit on `jj git push`.
Working copy  (@) now at: kpqxywon 5e6f7a8b Accept multiline expressions
$ jj status
Working copy changes:
M src/eval.rs
M lib/parser/src/parse.rs
Working copy  (@) : kpqxywon 5e6f7a8b Accept multiline expressions
Parent commit (@-): zzzzzzzz 9f8e7d6c main | Release 2.3
Components:
  parser  lib/parser  81ad2c3f + local edits (unsealed)
```

Sealed/versus unsealed is the location of the work, if "unsealed" edits to `parser` exist only as extensions of `app`'s commit, not yet "sealed" into a separate `parser` commit. How snapshots route those edits is described in [Expansion and snapshot](#expansion-and-snapshot). The biggest benefit to this is that `jj describe`, `jj split`, `jj squash`, `jj rebase`, `jj parallelize`, `jj revert`, and `jj absorb` operate on visible paths without throwaway commits during iteration (the [worked rewrite cases](#worked-rewrite-cases) show why this falls out for free):

```console
$ jj split lib/parser -m 'parser: accept multiline expressions'
Selected changes : rlvkpnrz 7b8c9d0e [parser*] parser: accept multiline expressions
Remaining changes: kpqxywon 1f2e3d4c [app]     Accept multiline expressions
```

(`*` marks an unsealed local edit; `+` marks a sealed, unpublished commit. See [CLI, revsets, filesets, and templates](#cli-revsets-filesets-and-templates).)

#### Working from a library view or standalone library workspace

Two workspace modes keep cross-repo work and standalone library work separate:

- **Focused view of the cross-repo change (`--project`):** `jj workspace add ../parser-view --project :/lib/parser` exposes `lib/parser` at the workspace root so `Cargo.toml` and `src/` sit at `.` while still editing `app`'s exact change. The same flag works inside any single monorepo (`jj workspace add ../jj-cli --project :/cli`). This is a [lens](#lenses) applied to the workspace rather than to a mount.
- **Standalone library workspace (`--root`):** `jj workspace add ../parser-work --root parser` opens a workspace rooted at `parser`'s own `Store` and `SourceView` under the same `.jj` operation log (see [One operation log](#one-operation-log)), creating ordinary `parser` commits (with `parser`-side `jj log`, bookmarks, and builds) without moving `app`'s pin until `app` runs `jj component update parser --to <rev>`.

#### Missing or untrusted components

An unfetched or untrusted component is explicitly *unavailable*. jj still leaves an empty placeholder directory at the mount path (as it does for gitlinks today), but that directory is never read as the component's contents, so emptying it, deleting it, or never filling it is not snapshotted as a deletion:

```console
$ jj git clone --no-components https://example.org/acme/app
Working copy  (@) now at: nkmpqrst 9f2c1a0b (empty) (no description set)
Unavailable components:
  parser  lib/parser  pin 81ad2c3f  (not fetched)
$ rmdir lib/parser    # error 1 not found
$ jj status
The working copy has no changes.
Unavailable components:
  parser  lib/parser  pin 81ad2c3f  (not fetched; run `jj component fetch parser`)
```

#### Competing dependency selections (fixing `#7806`)

##### More on when this conflict arises (and when it doesn't) is spelled out in [Step 1: history selection](#step-1-history-selection).

In single-repo development, checking out a new branch is seamless, as you have no dependencies on other trees. This concept is strained with the addition of components, as it's not always clear if your intent should be propagated to the dependencies; and this is a feature: you get the freedom to pivot on whichever base you please. The consequences of this are *selection conflicts*. As we're intentionally avoiding guessing user preference, we mark cases where two branches pin unrelated commits of a component, to allow the user to decide how it shakes out:

```console
$ jj new feature-a feature-b
Working copy  (@) now at: mzvwutvl 5d6e7f80 (conflict) (empty) (no description set)
There are unresolved conflicts at these paths:
lib/parser    selection conflict in component "parser"
  base   81ad2c3f  parser 2.3.0
  left   4d5e6f70  main@origin          (from feature-a; shown in working copy)
  right  b42aa619  release/2.x@origin   (from feature-b)
Hint: Pick a side with `jj component select parser --from left|right` or `--to REV`,
      author a merge in parser with `jj component merge parser`,
      or preview a merge with `jj diff --component parser --merged`.
```

Again, in the spirit of ease of iteration, the working copy avoids conflict markers (jj is still aware of course), by taking the opinions of the first side. If the user would like to preempt that decision, they'll want to run `jj component merge parser` to crate an unsealed local merge on top of both pins. Which is displayed and resolved the regular ways. 

I think you could likely add configuration around this for the common cases or to encode these preferences for a given project, but it's not a scope I'm trying to cover explicitly.

#### Sealing and pushing (`jj git push`)

This is where these internal ways of reasoning meet the air of the real world!

On `jj git push`, we seal unsealed mounts in the pushed range into clean, signed `parser` commits, rewrite the root commits to hold plain mode-`160000` gitlinks in one undoable operation, and push deepest-first with compare-and-swap:

```console
$ jj git push -b feature
Sealing 1 component commit:
  parser  rlvkpnrz -> c309d1e2 (parent 81ad2c3f) "parser: accept multiline expressions"
Changes to push to fork (component "parser"):
  Add bookmark feature to c309d1e2
Changes to push to origin:
  Move forward bookmark feature from 4a3b2c1d to 2d3e4f50
Pushed component "parser" to fork.
Warning: The following references unexpectedly moved on the remote:
  refs/heads/feature (reason: stale info)
Hint: Try fetching from the remote, then make the bookmark point to where you want it to be, and push again.
Hint: parser commit c309d1e2 is already sealed and published; retrying `jj git push` will not re-push parser.
Error: Failed to push some bookmarks
```

Wanted to point out a failure case above. Because sealing ran before transport and updated `rlvkpnrz` to pin `c309d1e2`, retrying `jj git push` after `fetch` and `rebase` does not re-seal or re-push `parser`. Users who want finalized commit IDs before pushing can also run `jj component seal [-r REVSET]` explicitly. The mechanics are in [Sealing](#sealing) and [Publication and partial failure](#publication-and-partial-failure).

## State of the feature as of jj 0.48.0

Not totally barren. [git-compatibility.md] marks `Submodules: No`, which isn't totally true!

If you're interested, check out:

- `TreeValue::GitSubmodule(CommitId)` (`core/src/backend.rs`), which round-trips as a mode-`160000` gitlink in `git-backend` (`simple-stores` currently panics on it).
- `LocalWorkingCopy` (`local-working-copy/src/local_working_copy.rs`), which creates an empty placeholder directory on checkout and skips it during snapshot (`test_submodule_ignored`).
- `SubmoduleStore` (`lib/src/submodule_store.rs`), already wired through `StoreFactories` with a strictly loaded `.jj/repo/submodule_store/type` file ([PR #10716]). This proposal reuses it for [on-disk compatibility](#disk).
- `MergedTree` (`core/src/merged_tree.rs`), plus `git-backend`'s existing `jj:trees` / `jj:conflict-labels` headers, which are the precedent for the `jj:mounts` header in [Git projection](#git-projection).
- The CLI template `TreeEntry.normal_value()` method, which exposes Git submodule commit IDs ([PR #10175]).

User-facing gaps are tracked in [#494], [#2919], [#7490], [#7864], [#2288], and [#7806] (where conflicted gitlinks emit a skipped-files `jj restore --from` warning and fail `jj split` with `Rendering Git submodule <id> is unimplemented for the builtin difftool/mergetool`). Unmanaged nested Git repositories inside a jj workspace can also cause `jj` commands to act on the outer repo ([#8285], [PR #9154]).

## Overview: mounted trees

Three terms are used throughout this whole proposal:

- **Source:** The underlying store of the repository and index, managed within `.jj` (`SourceKeyBuf`, `SourceView`). See [Disk](#disk) and [One operation log](#one-operation-log).
- **Mount:** The per-commit entry which places a source at a repository-root path (`MountState`, `MergedTree.mounts`). See [The product merge](#the-product-merge).
- **Component:** the user-facing CLI unit for managing mounts and their sources (`jj component ...`). See [CLI, revsets, filesets, and templates](#cli-revsets-filesets-and-templates).

We need these concepts because cramming everything into the semantics of a gitlink leads to the conflation of two very different structures:

1. **History selection (`CommitId`):** a single point in a repo's commit DAG, ordered by ancestry.
2. **Content state (`TreeId`):** a content-addressed tree in a store, which supports jj's 3-way tree-merge algebra (`Merge<TreeId>`).

To think of these as one forces every edit and `jj describe` to mint commits in another repository. The natural response to that, where you record subtree provenance only within sparse ancestor headers (this is seen in the `jj graft` directory-branching prototype discussed [here](https://discord.com/channels/968932220549103686/1543057165973979227/1543058261568127159)), creates edge cases around `jj split`, criss-cross merges, and directory moves. Resolvable edge cases... (I'd like this to also lead towards development towards that end; see [Alternatives considered](#sparse-commit-header-provenance-jj-graft) and [Future possibilities](#future-possibilities).)

The core idea I'm trying to propose here is **separating the two coordinates in per-commit mount state surfaced through `MergedTree`**:

```rust
pub struct MountState {
    /// A deterministic ID which we derive directly from the component / `.gitmodules` name
    /// (which we need to survive path moves and Git push and fetch round-trips).
    pub mount_id: MountId,
    /// Identifies the source store inside this repository.
    pub source: SourceKeyBuf,
    /// Pinned commit selection in `source`. Resolved to a canonical sorted set
    /// (1 commit normally, N >= 2 after `jj component merge`), or unresolved
    /// on SelectionConflict.
    pub base: Merge<BTreeSet<CommitId>>,
    /// Unsealed local content in `source`. `None` means unmodified (effective
    /// content equals `base`'s merged tree).
    pub tree: Option<Merge<TreeId>>,
    /// Invertible prefix mapping into `source` (conflicted if both sides
    /// changed it differently).
    pub lens: Merge<Lens>,
    /// Optional committed fetch URL hint projected to/from `.gitmodules`.
    pub url: Merge<Option<String>>,
}
```

Git has a one-dimensional understanding of submodules; if it wasn't obvious with my use of the word `pivot` this model brings JJ into *the second dimension*.

You get some pretty interesting results of constructing things this way. Notably:

1. **Product merge:** merging `MountState`s merges `base` through an ancestry fast-forward, merges `tree` with `source`'s `Merge<TreeId>` tree merger, and merges `lens` and `url` via a trivial merge. As unmodified pins are stored as `tree: None` on all sides, they don't even *open* source trees, reading state only to determine resolution (fast-forward or `SelectionConflict`). Say instead your mount *is* edited: a merge is conducted through both coordinates, and as expected, never drops local edits or selection conflicts. It handily will also auto-collapse `tree -> None`, concluding the projection when `base` is a single commit `{P}` (as mode 160000 gitlinks can only store a single hash) and the merged tree equals `*P.tree_ids()` (rendering projection entirely irrelevant). Details in [The product merge](#the-product-merge).
2. **Dense per-commit state:** as this stores mount state on every commit (rather than on sparse ancestor commits), `rebase`, `squash`, `split`, `absorb`, `parallelize`, and `component update` do the exact same product merge, and avoid ancestor scanning. See the [worked rewrite cases](#worked-rewrite-cases).
3. **Pure Merkle-spine lenses:** `Lens`es operate on `TreeId`s, meaning they're abstracted away from information *adjacent to what the lens defines*. You can check out ONLY a particular sub-folder of a HUGE repository, make edits to *just* it, and they'll be seamlessly propagated back to form a valid full-repository tree. All at an `O(depth)` subtree lookup for `get` and path-copying for `put`, where depth is the Merkle spine, the path from your root to a given target folder. In the bigger picture, this also unifies mounted components with [sparse-v2.md] projected workspaces (they'd use the same lens engine) and makes reverse routing automatic (the `MountState.tree` always lies in a ready state) on seal. Details in [Lenses](#lenses).
4. **Deferred sealing, standard Git at publication:** while drafting, edits write only `Tree` and `Blob` objects into the source store (doing it unconnected like this means we need to retain them from GC via `GcRoot::Tree`, see [Garbage collection](#garbage-collection)). At publication (or explicit `jj component seal`), the (kind of expensive) bottom-up topological sealing leads to the finalization and minting of one clean, signed Git commit per touched component and rewrites the root commit back to `tree: None`. This is also the moment that our `jj:mounts` header is scrubbed away if it was in play during work. Details in [Sealing](#sealing).
5. **Backend-owned `.gitmodules` projection:** our crates `jj-core` and `jj-local-working-copy` have no special awareness of `.gitmodules`; they invoke a `TreeProjection` hook implemented by `git-backend` (no-op for native stores). Details in [Git projection](#git-projection).

## Detailed design

### Disk

On disk, enabling components switches `.jj/repo/submodule_store/type` from `"default"` to `"sources"` -- in which we reuse the strict loader hook from [PR #10716] -- leaving older `jj` binaries to fail with `StoreLoadError::UnsupportedType`; this does't disturb `.jj/repo/store/type` or repositories without components.

The backing data for a component is initialized lazily under `.jj/repo/submodule_store/sources/<key>/` (using percent-encoded injective keys so a mount named `a/b` never collides with `b` nested under `a`), which all hold a `lens_cache/` and either a bare `git/` store or a `git_target` pointer -- when multiple mounts share a verified `RepoId` -- who gets paired with per-source index segments (under `).jj/repo/index/sources/<key>/`.

### The product merge

The way jj is constructed has all of the higher-level language of rewrites fall down to the execution layer of an N-way merge of trees.

As mounts add this second dimension, it becomes a merge of tree(ids) *and mounts*.

The two coordinates of a mount can't follow the same semantics as the merging of plain trees (of which of course plain-content are going to follow exactly the same semantics). Namely, history selection is constrained by only conducting fast forwards. 

Practically, I imagine this working like:

[within `merge_mounted_trees`/`merge_commit_trees`]
1. non-mount paths are merged in `tree_ids` with the ordinary `merge_trees`
2. merges `mounts` with Steps 0 to 2 below
3. splices the [derived gitlinks](#git-projection) back into `tree_ids`
4. lets the backend's `TreeProjection` hook reconcile `.gitmodules` (see [Git projection](#git-projection)).

#### Step 0: aligning mounts

Scary thing: mounts can move.

So comparison, you need to do a line-up, of all entries, across all merge terms, by `MountId`. `MountId` is derived deterministically from the component name (the `.gitmodules` section name on Git import/the name chosen at `jj component add`).
This is the trait which lets it survive Git push/fetch round-trips without needing a header. 

Aligned mounts handle four cases:

* **Move plus edit:** Side A moves `lib/parser` to `vendor/parser` while side B edits inside `lib/parser`. Because both share a `MountId`, the merged mount lands at `vendor/parser` and Steps 1–2 carry B's edits along. `jj component move` updates the mount key, derived gitlink, and `.gitmodules` `path` together.
* **Move plus move:** Both sides move the same `MountId` to different paths `p1` and `p2`. We store a remove/add pair at `p1` and `p2` sharing that `MountId`, materialize `p1`, and let `jj component move` resolve it.
* **Remove plus edit:** One side removes `Some(M)` while another edits it. We keep an unresolved `Merge<Option<MountState>>`, resolved via `jj component remove` or `jj restore`.
* **Source change or path collision:** Competing sides change a `MountId`'s `source`, two distinct `MountId`s land at the same path, or plain files replace a mount. All three produce a structural conflict.

#### Step 1: history selection

Given aligned `Some(m_i)` across all terms with matching `(mount_id, source)`:

1. **Metadata:** Merge `lens` and `url` trivially (flatten, simplify, `resolve_trivial`). Competing changes remain unresolved conflicts.
2. **Collect bases:** Flatten and simplify the nested `Merge<Merge<BTreeSet<CommitId>>>` across all `m_i.base`. `BTreeSet` keeps `{M1, M2}` order-independent and hash-stable.
3. **Trivial resolution:** If `Merge::resolve_trivial` yields a single set `S`, take `base' = Merge::resolved(S)`. When only zero or one side touched the pin and every term has `tree: None`, we finish here without opening `source.store` or `source.index_store`.
4. **Ancestry fast-forward:** Otherwise, open `source.index_store`. If every added term is a single commit, **every removed term is an ancestor of every added term**, and one `c_max` descends from all others, take `base' = Merge::resolved({c_max})`. This ancestor check mirrors Git's fast-forward rule so a deliberate pin revert never silently loses to a newer pin. Multi-parent merge mounts rebase the same way: for `bases = [{M3}, {M1}, {M1, M2}]` where `M3` descends from `M1`, substitute `M1 -> M3` and drop redundant ancestors to get `{M3, M2}`.
5. **Selection conflict:** If `base` still cannot resolve to one set, keep it unresolved as a `SelectionConflict`. When all sides also have `tree: None` (pure foreign pins with no local edits), **stop here with `tree' = None`** -- we never auto-merge divergent upstream releases (see [Alternatives considered](#auto-merging-divergent-foreign-pins-by-file-content)).

#### Step 2: content merge

Run only when at least one side has local edits (`tree: Some(_)`), or on an explicit `jj component merge NAME`:

1. **Effective trees:** Compute `eff(m_i)` for each term: `t` if `m_i.tree` is `Some(t)`, or `m_i.base`'s tree in `source.store` (`M.tree_ids()` for one commit, `merge_commit_trees` for a set, or flattened per-set trees if `base` itself is unresolved).
2. **Tree merge:** Merge effective trees via `merge_trees(&source.store, ...)`, honoring `merge.hunk-level` and `merge.same-change`. Because `tree` lives in the source's full path space, paths hidden by a narrow [lens](#lenses) still merge losslessly.
3. **Auto-collapse:** If `base'` resolved to a single commit `{P}` and the merged tree equals `*P.tree_ids()`, set `tree' = None`. This retires local edits automatically once sealed, matched upstream, or inherited from a sealed parent (Case 3 below).
4. **Store draft or conflict:** Otherwise, set `tree' = Some(merged_tree)`. File conflicts stay in `Merge<TreeId>` as-is; checkout expands them under the mount (`MergedTree::new(source.store.clone(), merged_tree, labels, BTreeMap::new())`) so `jj resolve` works on visible paths. If `base'` is also unresolved, both conflicts are preserved with zero lost edits.

#### Worked rewrite cases

The cool thing is that isolating it there means no rewrite command needs to know anything about mounts! `lib/src/rewrite.rs::rebase_commit` already builds `Merge::from_vec([new_base_tree, old_base_tree, old_tree])`, and the remaining semantics are handled by the product merge. Caveat: `base` doesn't have the same cleanliness of reverts and backouts like you'll see for `tree` (they show up as a `SelectionConflict`).

**Case 1: `jj rebase -s B -d main@origin` across a moved upstream pin.**

```txt
old parent A:  (base: {M0}, tree: None)                 eff: T(M0)
commit B:      (base: {M0}, tree: Some(T_B))            eff: T_B
main@origin:   (base: {M1}, tree: None)                 eff: T(M1)

Merge::from_vec([main@origin, A, B]):
  Step 1 (base): Merge([{M1}, {M0}, {M0}]) -> {M1}      (trivial resolution)
  Step 2 (tree): merge_trees([T(M1), T(M0), T_B]) -> T_B'
  Result B':     (base: {M1}, tree: Some(T_B'))
```

Your edits get carried onto the new upstream pin. If `M1` moved or deleted a file that `B` edited, `merge_trees` records a normal modify/delete conflict in `T_B'`, same as anywhere else in jj. Moving `parser` independently of `app` is `jj component update parser [--to REV]`, which runs the same merge with `new_base = REV`. If `parser` has nested child mounts, the update also advances child entries whose `tree` is `None` (and whose `base` matched the old parent gitlink) to the new parent's gitlink, or runs Steps 1 and 2 when the child has local edits.

**Case 2: Reordering or parallelizing a stack of unsealed edits.**

```txt
A: ({M0}, None)  ──>  B: ({M0}, Some(T_B))  ──>  C: ({M0}, Some(T_C))

jj rebase -r C -d A:
  Merge::from_vec([A, B, C]):
    base: Merge([{M0}, {M0}, {M0}]) -> {M0}
    tree: merge_trees([T(M0), T_B, T_C]) -> T_{C - B}
```

Exactly what you'd expect from a single repository: `C` keeps only its own diff. `parser`'s commit graph lies virgin

**Case 3: Descendant inheritance after sealing.**

```txt
before seal:  A ({M0}, None) ─> B ({M0}, Some(T_B)) ─> D ({M0}, Some(T_B))  [D did not edit parser]
seal B -> B': B' becomes ({M_B}, None) where *M_B.tree_ids() == T_B

rebase_descendants on D:
  Merge::from_vec([B', B, D]):
    base: Merge([{M_B}, {M0}, {M0}]) -> {M_B}
    tree: merge_trees([T_B, T_B, T_B]) -> T_B == *M_B.tree_ids()  ==> collapses to None
  Result D': ({M_B}, None)
```

This one is why auto-collapse matters. `D` never touched `parser`, so after sealing `B` it should just point at the sealed commit, and it does, without any special casing in [sealing](#sealing).

**Case 4: Same repository mounted twice at two versions (`v1.8` and `v3.0`).** `mounts["legacy/parser"]` and `mounts["next/parser"]` are independent keys referencing separate `Merge<TreeId>`s in `parser`'s content-addressed store, so editing, squashing, or merging across both just works. This is very difficult in eager-commit designs (see [Alternatives considered](#alternatives-considered)).

#### Conflict matrix

| Scenario | Stored result | Working copy | Resolution |
| --- | --- | --- | --- |
| Side A bumps `llvm`, B bumps `cargo` | Both pins taken | Both updated | None |
| Divergent `parser` pins (no local edits) | `SelectionConflict` (unresolved `base`, `tree: None`) | First side materialized | `jj component select` or `merge` |
| One side bumps `parser`, other edits it | Product merge (fast-forward `base` + merged `tree`) | Merged files / markers | `jj resolve` if file conflicts |
| Divergent `parser` pins, plus local edits | Unresolved `base` + `Some(merged_tree)` | First side + markers | `jj component select` or `merge` |
| One side moves `parser`, other edits it | Aligned by `MountId` at new path | Edited files at new path | None |
| Both sides move `parser` to different paths | Remove/add pair sharing `MountId` | First path materialized | `jj component move parser <PATH>` |
| One side removes `parser`, other edits it | Unresolved `Merge<Option<MountState>>` | Edited files kept read-only | `jj component remove` or `restore` |
| One side narrows `lens`, other edits it | Merged in full source space | Projected through new `lens` | `jj status` notes newly hidden edits |
| One side replaces mount with plain files | Structural mount/file conflict | Plain files materialized | `jj component adopt` or `restore` |
| Required commit or draft tree is missing | `Unavailable(MissingCommit | MissingTree)` | Untouched (no false deletions) | `jj component fetch` or `select` |

### Lenses

Question: which part of the source shows up where?

Oh just to say it, but this would also be wonderful to serve as the base for projected workspaces (`jj workspace add --project`) and [sparse-v2.md]'s `WorkingCopyPatterns` (converting to `WorkingCopyPathBuf` at the working-copy boundary), so these engines aren't duplicated :) 

```rust
pub struct Lens {
    rules: Vec<LensRule>,
}

pub struct LensRule {
    pub source: RepoPathBuf,
    pub visible: RepoPathBuf,
}

impl Lens {
    pub fn identity() -> Self { Self { rules: vec![] } }
    pub fn route(&self, visible: &RepoPath) -> Option<RepoPathBuf>;
    pub fn unroute(&self, source: &RepoPath) -> Option<RepoPathBuf>;
    pub fn compose(&self, inner: &Lens) -> Option<Lens>;
    pub async fn get(&self, store: &Store, source: TreeId)
        -> BackendResult<TreeId>;
    pub async fn put(&self, store: &Store, base: Merge<TreeId>, visible: TreeId)
        -> BackendResult<Merge<TreeId>>;
}
```

To celebrate our ancestors, I borrowed Josh's notation: `:/` (identity), `:/crates/parser` (expose a subtree at the view root), `:/crates/parser:prefix=parser` (re-prefix), and `:[docs=:/docs/p, src=:/crates/p]`.

With disjoint prefix rules, the classic bidirectional-lens laws ([Foster et al.](#related-work)) hold by construction (that's a great paper btw). How the laws translate are as so:

- **GetPut** (`put(resolved(S), get(S)) = resolved(S)`): Saving without editing changes nothing.
- **PutGet** (`get(put(resolved(S), V)) = V`): You read back exactly what you wrote.
- **PutPut** (`put(put(B, V), V') = put(B, V')`): New writes cleanly overwrite old ones.
- **Hidden-path preservation:** Filtered views never touch hidden files.
- **Injective routing:** One edit updates only one place.

Anything that would break those laws (non-injective mappings, content transforms like `:replace`, history filters like `:linear`) is rejected as out of scope for a writable lens.

### Git projection

How things go from the (easy, blissful, joyous) jj interpretation to the (rocky, stormy, flat) git projection is painful! The guiding rule is that a published commit should be **indistinguishable** from one a careful human made with plain `git submodule`.

* **Sealed identity-lens mounts** (`tree: None`, `lens: :/`, and `base` resolved to one commit): Stored as plain mode-`160000` gitlinks plus `.gitmodules`, with **no `jj:mounts` header**. Published commits look completely standard to Git.
* **Draft, conflicted, multi-parent, or filtered mounts** (`tree: Some(_)`, unresolved or multi-commit `base`, or `lens != :/`): The Git tree keeps its derived gitlink, while `git-backend` adds a compact `jj:mounts` commit header (alongside `jj:trees` and `jj:conflict-labels`) recording `(path, mount_id, source, base, tree, lens, url)`. 🚨TRADE-OFF🚨: `extract_root_tree_from_commit` will typically reject `jj:trees` on unconflicted trees so jj and Git always agree on content. Specifically for `jj:mounts` this rule is relaexed *only for local drafts*; [sealing](#sealing) scalps the header on identity-lens mounts, so things are at the same Git parity before push. Published non-identity lenses retain the header because plain Git checkouts expose the full source tree rather than the projected slice.
* **Lazy reads:** Without a `jj:mounts` header, a commit cannot contain mount conflicts or unsealed edits. `git-backend` skips parsing `.gitmodules` unless an operation explicitly expands mounts or inspects a commit that modifies `.gitmodules` or a gitlink—keeping `jj log`, `has_conflict`, and `is_empty` just as fast as today.
* **Stateless `.gitmodules` sync:** `MountState` (including its committed `url` hint) is authoritative, ensuring out-of-repo local config never alters a Git tree hash. On export and merge, `git-backend` updates `.gitmodules` structurally while 3-way merging comments and unknown Git keys per stanza. On snapshot, if you or a Git tool edited `.gitmodules` directly, `TreeProjection` reconciles the changes back into `mounts` and re-runs [trust checks](#fetching-and-trust) on modified URLs—preventing `.gitmodules` from acting as hidden modal state across checkouts.
* **Orphan gitlinks** (missing a `.gitmodules` entry, [#4349], [#8065]): Loaded as `Unavailable(NoDeclaration)` and preserved byte-for-byte.
* **Missing draft trees:** Importing a commit whose `jj:mounts` header references a locally missing `TreeId` yields `Unavailable(MissingTree)` instead of failing or deleting files.

### Sealing

Sealing is when the catapiller becomes the butterfly; it's expensive, as we defer all of this computation to this moment of push so iteration and snapshotting is still crazy cheap.

Order matters here. jj seals commits in **topological order, rewriting and rebasing descendants after each commit `R`**, so a stack `B -> C` of unsealed edits becomes a parent-child stack `M_B -> M_C` in `parser`, not two siblings. Within each commit, mounts are walked **post-order (deepest nested children first)**, because a parent component's tree has to contain its children's final gitlinks:

1. **Seal nested children first.** When a child mount seals to `M_child'`, splice `TreeValue::GitSubmodule(M_child')` into the parent mount `c`'s effective source tree at `c.lens.route(rel_path)` (running `c`'s `TreeProjection` if its `.gitmodules` changed). That promotes `c.tree` from `None` to `Some(...)` even if you never edited a file in `c` directly, which is CORRECT: the pin of the child did change in this process.
2. **Seal the mount.** If `c` has `tree: Some(T)` (unresolved conflicts are rejected up front, and mounts where `T` already equals the single base commit's tree are skipped):
   - **Rewrite in place when it's safe.** Re-pushing a PR branch after review should update the existing `parser` commit, not stack a new one on top. Rewriting `M_old -> M_new` in place (keeping `M_old`'s parents) is allowed only when `base` is exactly `{M_old}`, `M_old` is mutable under `c`'s `immutable_heads()`, `M_old.change_id == expected_change_id(R, c)`, and no retained commit pins a descendant of `M_old` (or every such commit is mutable and gets rebased onto `M_new` in the same transaction). If something immutable depends on `M_old`, we mint `M_new` as a child of `M_old` instead, or abort with an immutability error, rather than orphaning published history.
   - **Otherwise, mint a new commit** with `parents = base`, `root_tree = T`, `author = R.author`, `description = R.description`, and `change_id = R.change_id`, signed with `c`'s signer if one is configured. The one exception is the change ID when `R` edits several mounts of the same `RepoId`, or when the source *is* the root repository: then we use `BLAKE2b-128("jj-mount-v1" || R.change_id || mount_id)` so the same change ID doesn't show up twice and diverge.
3. **Rewrite `R`** so each sealed mount becomes `MountState { base: Merge::resolved({M_new}), tree: None, ... }` with derived gitlink `M_new` (and no `jj:mounts` for identity-lens mounts). Mutable descendants are rebased with `rebase_descendants_with_options`, respecting `immutable_heads()`; if an immutable root commit would need rewriting, sealing fails hard. Then move on to the next commit.
4. **Commit the whole thing as one undoable operation**. If you don't like the result, `jj undo` puts everything back.

Users who really do want a commit on every edit (say, for colocated Git tools inspecting `parser` live) can opt into `components.seal = "eager"`. The default stays on push.

### Publication and partial failure

Nobody who clones your `app` should ever hit a gitlink pointing at a commit they can't fetch (if they got access).

`jj git push` builds a plan from the sealed commits:

1. Separate `commits_to_push` (unpublished commits you authored, per source, deepest-first) from `foreign_pins_to_verify` (upstream pins you didn't author, which are never pushed, only for checking reachability on an approved remote).
2. Resolve each source's push destination from out-of-repo local config `[sources.<key>]`, following [secure-config.md]. `push-to` is `same-name`, `change`, `fork`, or `refuse`. This defaults to `refuse` for unconfigured or `pinned` components, decided before any network traffic.
3. Print the plan (identical to `--dry-run`), then execute it deepest-first with compare-and-swap `GitRefUpdate` batches (`--atomic` per remote where supported), stopping at the first failure.
4. Record every successful remote-tracking update in `View.sources` and `View`, in one operation.

Because sealing already happened, a partial failure (component pushed, root rejected) leaves the root commit pinning `M_new` with `tree: None`, so retrying after `fetch` + `rebase` only pushes the root. That's the failure case in the [push example](#sealing-and-pushing-jj-git-push). And when a forge squash-merges your pushed `C1` into some `C2`, `jj git fetch` observes `C2` without touching your pins, `jj status` notes `landed upstream as C2`, and `jj component update` adopts `C2`, with [auto-collapse](#step-2-content-merge) retiring any matching local edits.

### One operation log

[git-submodule-storage.md] proposed a separate operation log per submodule, but people LOVE `jj undo`, I LOVE `jj undo`, and managing two histories ruins the UX of it! So instead, `View` (`core/src/op_store.rs`) gains `pub sources: BTreeMap<SourceKeyBuf, SourceView>`, serialized in `simple_op_store.proto`:

```rust
pub struct SourceView {
    pub head_ids: HashSet<CommitId>,
    pub local_bookmarks: BTreeMap<RefNameBuf, RefTarget>,
    pub local_tags: BTreeMap<RefNameBuf, RefTarget>,
    pub remote_views: BTreeMap<RemoteNameBuf, RemoteView>,
    /// Working-copy commits for standalone workspaces rooted at this source.
    pub wc_commit_ids: BTreeMap<WorkspaceNameBuf, CommitId>,
}
```

One operation log then governs every store.

`jj op restore --what repo` restores root and source heads, bookmarks, tags, and workspaces together, and `--what remote-tracking` restores root and source `remote_views`. Concurrent operations merge each `SourceView` against they own index. The machinery then takes a SourceKey so workspace names stay unique across the root and every source, making the [`--root` workspace](#working-from-a-library-view-or-standalone-library-workspace) possible.

### Expansion and snapshot

Most commands aren't going to need to look within components. So this is zero-cost to the abstainenants walkers take an `Expansion`:

- `Opaque`: no source stores opened at all. Used by `jj log`.
- `Available { max_depth }`: expand trusted, fetched sources and yield `Unavailable { pin, reason }` for the rest. Used by `jj status` and checkout.
- `Required { max_depth }`: return an actionable error if a source is unavailable. Used by path-scoped commands like `jj diff lib/parser/src/parse.rs`, where silently skipping would be wrong.

Identical `MountState`s short-circuit in `O(1)`, recursion tracks `(SourceKey, CommitId)` to catch cycles, and `CopiesTreeDiffEntry` grows to carry the owning store and path, so `materialized_diff_stream` reads blobs from the right store, displaying moves as specified in the [non-goals](#non-goals)).

Worth noting:
- If you create files inside an unavailable mount directory, snapshot warns and leaves the pin alone, and doesn't delete your files, until you run `jj component fetch` or `jj component adopt`.

### Garbage collection

Deferred sealing introduces one real hazard: unsealed trees live in a source store with no commit pointing at them, so a naive GC would prune your work. To prevent this, **an object in source `S` is retained if it is reachable from**:

1. A `base` commit or unsealed `tree` in any retained commit's `mounts` (computed as a fixpoint across stores, since mounts nest).
2. A commit named by a `Jj-Vendored-Base` trailer on a retained commit.
3. `SourceView` heads, refs, or workspaces in a retained operation.

Because Git allows `refs/jj/keep/<oid>` to point directly at a tree object (surviving `git gc --prune=now` and passing `git fsck --full`), `Backend::gc` (`core/src/backend.rs`) and `git-backend`'s `recreate_no_gc_refs` expand to accept `GcRoot::{Commit(CommitId), Tree(TreeId)}`. Mount-tree writes create their keep ref immediately—just like `write_commit`—closing the race against a concurrent `jj util gc --expire=now`. GC prunes or packs superseded snapshot keep refs so loose refs never accumulate.

To compute the cross-store fixpoint efficiently, each store maintains a **derived, rebuildable** forward component index over operations (lock-free, like the changed-path index). `jj util gc` walks this index, runs GC per store (with `gc.auto` disabled on managed bare source repos), prunes stale index entries, and reclaims removed sources once no retained operation references them. Sources sharing a verified `RepoId` share one bare Git repository via `git_target -> ../<primary>/git`, allowing collection in a single pass.

### Fetching and trust

Because commits can reference URLs you never typed, fetch trust must be explicit:

* **Ref-based fetching:** [Publication](#publication-and-partial-failure) ensures every newly pinned commit is reachable from an advertised ref, so standard branch fetches suffice for `jj git fetch`. Raw-OID fetch serves only as an opportunistic fallback before reporting `Unavailable(MissingCommit)`. Newly discovered components start as `Unavailable(Untrusted)` until approved via `jj component trust`, with recursive discovery bounded by `components.fetch-budget`.
* **Clone trust and identity pinning:** Same-host HTTPS is too permissive on multi-tenant hosts like `github.com`, so `jj git clone` auto-fetches only same-owner/org HTTPS URLs or explicitly approved components (`--components` or `[components] fetch`). `file:` URLs, credentialed URLs, and all other remotes remain `Unavailable(Untrusted)` until trusted. Out-of-repo local config (`[sources.<key>]`, per [secure-config.md]) pins `(SourceKey, repo_id, fetch_url, push_url)` on first use; if a later commit alters `url` or `jj-repo` for a known key, jj flags it as untrusted drift rather than silently redirecting fetches. Relative URLs (`../parser`) resolve against the trusted root remote first.
* **Credentials and filesystem safety:** Each source uses its own Git transport config (SSH keys, credential helpers, `insteadOf`) with serialized credential prompts. Mount paths are validated lexically, every ancestor must be a real directory or active parent mount (never a symlink or regular file, preventing checkout escapes), and checkout rejects case-folding and Unicode collisions across mounts.
* **Vendor and adopt:** `jj component vendor` converts a mount into plain files with provenance trailers (`Jj-Vendored`, `Jj-Vendored-Source`, `Jj-Vendored-Base`). `jj component adopt` reverses this—or splits a directory into a fresh source via `--new-source KEY`, minting an opaque `jj-repo` UUID. Together they cover `git subtree` workflows without synthetic history. Colocated `.git/modules` interop is deferred to M4.

### CLI, revsets, filesets, and templates

Existing commands handle day-to-day workflows, keeping `jj component` small:

| `jj component` verb | Purpose |
| --- | --- |
| `add` / `remove` / `move` | Mount, unmount, or relocate a component (preserving `MountId`) |
| `list` / `show` | Inspect mounts, pins, draft state, trust, and availability |
| `fetch` / `trust` | Fetch missing objects; configure trusted fetch/push URLs and policy |
| `select` / `merge` | Resolve a `SelectionConflict` by picking a pin or merging pins |
| `update` | Advance `base` (`--to REV`, `--pin-only`) and rebase/adopt local edits |
| `seal` | Materialize unsealed mounts in `-r REVSET` into source commits |
| `vendor` / `adopt` | Convert between a component mount and plain vendored files |
| `set` | Update a mount's `lens`, `url`, `policy` (`writable` | `pinned`), or branch |

#### Existing commands

* **Status and conflicts:** `jj status` adds a `Components:` summary (unsealed mounts, newly landed pins, selection conflicts, unavailable or untrusted mounts). `jj resolve --list` includes selection conflicts alongside file conflicts.
* **Push:** `jj git push` [seals](#sealing) mounts automatically by default (`--components=auto|check|only`). `--allow-unpublished-components` permits pushing *sealed* root commits whose component pins are not on a remote yet (useful for private backups); unsealed drafts are never pushed.
* **Workspaces:** `jj workspace add` gains `--project <LENS>` for scoped views and `--root <SOURCE>` for standalone component workspaces (see [Desired UX](#working-from-a-library-view-or-standalone-library-workspace)).
* **History and diffs:** `jj log`, `jj show`, and `jj evolog` gain `--source <SOURCE>`. `jj diff` gains `--components=expand|collapse` and `--component <NAME> --merged`.

#### Queries, templates, and config

* **Filesets:** `FilesetParseContext` (`lib/src/fileset.rs`) receives the active tree's mount map so `component:<name>` composes naturally with standard filesets (e.g., `jj split component:parser`).
* **Revsets:**
* `unsealed()` uses `RevsetFilterPredicate::Extension` (`core/src/revset_backend.rs`), reading only `commit.store_commit().mounts` without opening source stores.
* `touches_component(NAME)` desugars to `RevsetFilterPredicate::File(component:<name>)`.
* `selects(NAME, SOURCE_REVSET)` and `updates(NAME)` evaluate against the source index in `lib/src/revset.rs`, lowering to `RevsetExpression::commits(...)`.


* **Templates:** `Commit.components()` renders compact badges like `[app parser*]` (`*` unsealed, `+` sealed unpublished, `!` conflict, `?` unavailable), plus `(partial)` when viewed through a workspace lens.
* **Local config:** Out-of-repo settings live under `[components]` (`fetch`, `fetch-budget`, `seal`, `push`) and `[sources.<key>]` (`repo-id`, `fetch`, `push`, `push-to`, `immutable-heads`).

## Alternatives considered

### Separate child repositories with independent operation logs

[git-submodule-storage.md] proposed separate child repositories, noting candidly that "there is no association between a superproject operation and a submodule operation." That document also set aside storing Git submodules as alternate Git backends, largely due to operation-log rework and nesting complexity. This proposal revisits that set-aside option: pairing `SourceResolver` with `View.sources` tracks all stores in a single `BTreeMap` on `View`—giving atomic `jj undo` and `jj op restore` across repositories ([One operation log](#one-operation-log))—while repository-root-keyed `MergedTree.mounts` handles arbitrary nesting with zero extra logs.

### Eager derived commits on every snapshot

Minting a real component commit on every snapshot and `jj describe` keeps component history as a 1:1 mirror, so it looks appealing at first. In practice, the costs compound fast: `jj describe` couples to tree hashes, routine edits trigger commit-signing prompts, provisional commits race against GC, and mounting the same repository twice at different versions breaks down ([Case 4](#worked-rewrite-cases)). Splitting unsealed content (`tree`) from sealed history (`base`) sidesteps every one of those traps, while preserving `components.seal = "eager"` ([Sealing](#sealing)) as an opt-in.

### Sparse commit-header provenance (`jj graft`)

Austin Seipp (`thoughtpolice`) has explored a `jj graft` prototype in the [jj Discord](https://discord.com/channels/968932220549103686/1543057165973979227/1543058261568127159), inspired by Sapling's directory branching. It performs 3-way subtree merges via provenance anchor headers on individual commits, vendoring third-party trees as snapshots without separate commit histories (with optional `graft_sources(...)` unfurling). The two designs are complementary: `jj graft` shines when you *want* to drop upstream history or branch directories within a single repository. When separate repositories and their commit graphs remain first-class, the trade-offs shift: dense per-commit `MountState` avoids sparse-anchor edge cases during `jj split` and criss-cross merges, invertible [lenses](#lenses) eliminate manual reverse-path bookkeeping after directory moves, and a backend [`TreeProjection`](#git-projection) hook keeps `.gitmodules` free of modal working-copy state. Ideally, both approaches converge over time (see [intra-repo mounts](#future-possibilities)).

### Auto-merging divergent foreign pins by file content

Auto-merging two unrelated upstream pins whenever their file trees merge cleanly is tempting, but silent tree merges synthesize dependency states that upstream never shipped or tested—leaving breakage to surface at runtime. Restricting automatic pin merges to trivial resolution and ancestry fast-forward ([Step 1](#step-1-history-selection)), while offering explicit `jj component merge` when desired, stays safe and matches Git's own conservatism around gitlinks.

### History-rewriting filters or delta lenses

Josh, `git subtree split`, and hash-preserving prefix filters ([PR #9889]) rewrite commit graphs to expose a subdirectory as a standalone repository. State-based tree lenses achieve the same local workspace slicing without derived histories, synthetic commit IDs, or round-trip invariants—and those graph-rewriting tools still layer cleanly on top as export adapters. Delta lenses backed by persistent file identities are likewise deferred: neither Git nor atomic-save editors provide stable file identities, and intra-store rename tracking already belongs to [copy-tracking.md].

### Open design choices for review

I want second opinions on all of this of course, BUT:

- **Auto-seal on `jj git push`:** sealing prior to transport is awesome! It makes all of this machinery totally transparent to the average user. BUT said machinery will sometimes rewrite commits and meddle in [correct] but perhaps worthy-of-review ways. 
- **CLI noun:** `jj component` avoids Git's `submodule` baggage and doesn't collide with `jj graft`, but who cares! subrepo, bitsy, don't know! 
- **Per-source immutability config:** `cli/src/cli_util.rs` currently reads a zero-argument `immutable_heads()` alias. Per-source immutability could be a `[sources.<key>] immutable-heads` setting or a parameterized revset alias.

## Related work

* **Git submodules** ([gitsubmodules], [gitmodules], `git push --recurse-submodules=on-demand`, fast-forward gitlink merge): Exact commit pins and child-first push ordering, without tree-level content merges or unified history rewriting.
* **`jj graft` and Sapling directory branching** (the jj community prototype inspired by Sapling `subtree`, plus `git-splice`): 3-way subtree merges backed by commit-level provenance, tailored for history-dropping vendoring and intra-repo directory branching. Complementary to multi-repo mounts.
* **Git subtree** (`git-subtree`): Plain vendored files paired with synthetic split history. Component mounts plus `vendor` and `adopt` cover this local-editing workflow without synthetic commits.
* **Josh** ([josh-project.dev](https://josh-project.dev/)) and **prefix-filter views** ([PR #9889]): Reversible tree filters over commit graphs, trading derived histories and round-trip invariants to expose standalone filtered Git remotes.
* **Server-centric monorepos** (Google Piper/CitC): Eliminate multi-repo friction via server-side changesets and virtual mounts for always-online clients. This design targets offline-first Git repositories while keeping the library API open to server-backed stores.
* **Mercurial subrepositories** and **Sapling submodules / MegaRepo**: Cautionary precedent showing how command-by-command recursion accumulates edge cases without unified tree and operation-log semantics.
* **`repo`, `west`, and lockfiles (`Cargo.lock`, `flake.lock`)**: Exact version pinning without text-based lockfile merge conflicts.
* **Gerrit topics** (`change.submitWholeTopic`), **Pijul**, and **Radicle**: Precedents for grouped cross-repo review and atomic submission (Gerrit), stable change identity (Pijul), and decoupling repository identity from transport URLs (Radicle).
* **Bidirectional lenses** (Foster et al., *Combinators for Bi-Directional Tree Transformations*, TOPLAS 2007): Theoretical foundation for the `GetPut`, `PutGet`, and `PutPut` laws in [Lenses](#lenses).
* **Existing jj design docs:** [git-submodules.md], [git-submodule-storage.md], [sparse-v2.md], [copy-tracking.md], [jj-converge-command.md], and [secure-config.md] (alongside [#10814] on `SecretBackend` access control).

## Future possibilities

* **Intra-repo mounts (`source == self`):** Reuse `MountState` and `Lens` inside a single repository for non-modal, `jj split`-safe directory branching—a natural convergence point with `jj graft`.
* **Tracked forge collaboration:** Here I mainly talk about interactive CLI usage, but the primitives established here could allow forges to more precisely monitor relationships between repositories. Not exactly part of the scope of my work here, but I think if the above was implemented *and* the publication plan was public (the system which drives/determines where things belong to), forges could derive relationships. 
* **Per-component review titles:** Synthesize component-scoped PR titles at seal or push time via forge adapters without storing divergent commit descriptions.
* **Versioned workspace view catalog:** Commit an optional `jj-views.toml` mapping named views (e.g., `--project cli`) to `Lens` expressions for shared team and CI workflows.
* **History-preserving cross-boundary moves:** Add `jj component adopt --with-history` or `jj file move --to-component`, recording provenance for `jj file annotate` (deferred in [Non-goals](#non-goals)).
* **Richer read-only lenses and server projections:** Support exclusion and glob lenses alongside projection-aware remotes (`jj serve` or Josh proxy negotiation).
* **Pin content verification:** Store optional expected tree hashes alongside commit pins (akin to `flake.lock`'s `narHash`) to detect untrusted or drifted mirrors.
* **Ecosystem integrations:** Add forge topic adapters (Gerrit topics, linked PRs), cross-component **`jj run`** ([run.md]), and **lockfile export** (`--format=cargo|bazel`).

## Issues addressed

- [#494]: Add support for Git submodules.
- [#2919]: Native submodules and per-submodule config without dependency solving.
- [#7490]: Virtual monorepo with multiple remotes and one operation log.
- [#7806]: Submodule conflicts have no clear resolution and break `jj split` (fixed in M0).
- [#7864]: Tracking what is missing for full Git submodule support.
- [#2288]: Bidirectional path mappings for sparse checkouts.
- [#1402], [#1404]: Submodules milestone tracking issues.
- [#4349], [#8065]: Preserving undeclared or unpopulated gitlinks without data loss.
- [#8285] (and [PR #9154]): Confusion when operating inside nested repositories under a jj workspace.
- [#7815]: Partially addressed via `component:` filesets and lenses.
- [Discussion #9604]: Unified operation-log undo scope across workspaces.
- Builds on [PR #10716] (`store_factories` `.jj/repo/submodule_store/type`) and [PR #10175] (template `TreeEntry.normal_value()`).


[#494]: https://github.com/jj-vcs/jj/issues/494
[#1402]: https://github.com/jj-vcs/jj/issues/1402
[#1404]: https://github.com/jj-vcs/jj/issues/1404
[#2288]: https://github.com/jj-vcs/jj/issues/2288
[#2919]: https://github.com/jj-vcs/jj/issues/2919
[#4349]: https://github.com/jj-vcs/jj/issues/4349
[#7490]: https://github.com/jj-vcs/jj/issues/7490
[#7806]: https://github.com/jj-vcs/jj/issues/7806
[#7815]: https://github.com/jj-vcs/jj/issues/7815
[#7864]: https://github.com/jj-vcs/jj/issues/7864
[#8052]: https://github.com/jj-vcs/jj/issues/8052
[#8065]: https://github.com/jj-vcs/jj/issues/8065
[#8285]: https://github.com/jj-vcs/jj/issues/8285
[#10814]: https://github.com/jj-vcs/jj/issues/10814
[Discussion #9604]: https://github.com/jj-vcs/jj/discussions/9604
[PR #9154]: https://github.com/jj-vcs/jj/pull/9154
[PR #9889]: https://github.com/jj-vcs/jj/pull/9889
[PR #10175]: https://github.com/jj-vcs/jj/pull/10175
[PR #10716]: https://github.com/jj-vcs/jj/pull/10716
[git-compatibility.md]: ../git-compatibility.md
[git-submodules.md]: git-submodules.md
[git-submodule-storage.md]: git-submodule-storage.md
[sparse-v2.md]: sparse-v2.md
[copy-tracking.md]: copy-tracking.md
[jj-converge-command.md]: jj-converge-command.md
[secure-config.md]: secure-config.md
[run.md]: run.md
[gitsubmodules]: https://git-scm.com/docs/gitsubmodules
[gitmodules]: https://git-scm.com/docs/gitmodules
