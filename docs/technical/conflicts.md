---
title: First-class conflicts
---

## Introduction

Conflicts can happen when two changes are applied to some state. This document
is about conflicts between changes to files (not about [conflicts between
changes to bookmark targets](concurrency.md), for example).

For example, if you merge two branches in a repo, there may be conflicting
changes between the two branches. Most DVCSs require you to resolve those
conflicts before you can finish the merge operation. Jujutsu instead records
the conflicts in the commit and lets you resolve the conflict when you feel like
it.

## Data model

When a merge conflict happens, it is recorded as an ordered list of tree objects
linked from the commit (instead of the usual single tree per commit). There will
always be an odd number of trees linked from the commit. You can think of the
first tree as a start tree, and the subsequent pairs of trees to apply the diff
between onto the start. Examples:

* If the commit has trees A, B, C, D, and E it means that the contents should be
  calculated as A+(C-B)+(E-D).
* A three-way merge between A and C with B as base can be represented as a
commit with trees A, B, and C, also known as A+(C-B).

The resulting tree contents is calculated on demand. Note that we often don't
need to merge the entire tree. For example, when checking out a commit in the
working copy, we only need to merge parts of the tree that differs from the
tree that was previously checked out in the working copy. As another example,
when listing paths with conflicts, we only need to traverse parts of the tree
that cannot be trivially resolved; if only one side modified `lib/`, then we
don't need to look for conflicts in that sub-tree.

When merging trees, if we can't resolve a sub-tree conflict trivially by looking
at just the tree id, we recurse into the sub-tree. Similarly, if we can't
resolve a file conflict trivially by looking at just the id, we recurse into
the hunks within the file.

See [here](../git-compatibility.md#format-mapping-details) for how conflicts are
stored when using the Git commit backend.

## Conflict simplification

Remember that a 3-way merge can be written `A+(C-B)`. If one of those states is
itself a conflict, then we simply insert the conflict expression there. Then we
simplify by removing canceling terms. These two steps are implemented in
`Merge::flatten()` and `Merge::simplify()` in [`merge.rs`][merge-rs].

For example, let's say commit B is based on A and is rebased to C, where it
results in conflicts (`C+(B-A)`), which the user leaves unresolved. If the
commit is then rebased to D, the result will be `D+((C+(B-A))-C)`. That expression
can be simplified to `D+(B-A)`, which is a regular 3-way merge between D and B
with A as base (no trace of C). This is what lets the user keep old commits
rebased to head without resolving conflicts and still not get messy recursive
conflicts.

As another example, let's go through what happens when you back out a conflicted
commit. Let's say we have the usual `E = C+(B-A)` conflict on top of non-conflict
state C. We then revert that change. The diff of the conflicted commit is then
`E-C = (C+(B-A))-C` which conceptually[^conceptually] simplifies to `B-A`. Reverting
a change means applying its reverse diff, `A-B` in this case. The result is
`(C+(B-A))+(A-B)`, which we can simplify to just `C` (i.e. no conflict).

  [^conceptually]: As implemented, `jj` would not simplify the diff at this
    point. Instead, it would reverse the diff `E-C = (C+(B-A))-C` unsimplified
    to get `C-E = C-(C+(B-A))`. Then, applying that to the conflicted commit
    would result in `C + (B-A) + (C-(C+(B-A))) = C + (B-A) + (C-C) + (A-B)`. At
    this point, `jj` would finally simplify the conflict to just `C`.

    This distinction of when the simplification happens would not matter if `jj`
    only applied the simplification rules described so far. However, in practice
    `jj` does apply additional simplifications, some of which do not perfectly
    fit into the theory we described (TODO: add a section about these). For
    example, if `A` and `C` modify solely disjoint and non-adjacent sections of
    lines in the same file from `B`, `jj` is able to simplify the conflict
    `C+(A-B)` to a new unconflicted commit `D` by merging these changes
    hunk-by-hunk. This simplification goes beyond the theory we described.

## Same-change rule

When all sides of a conflict make the same change, [we automatically consider it
resolved to that value][resolve] by default. We call this "the same-change
rule". This behavior matches what Git and Mercurial do. Darcs, on the other
hand, considers it a conflict. The automatic conflict resolution we do is lossy
in terms of conflict algebra; it means that rebasing a commit onto a commit that
has the same changes (or a subset thereof) and then rebasing it back will lose
changes (for a real-life example see [bug #6369]). We do it because it is more
user-friendly in the vast majority of cases.

You can configure this with the
[`merge.same-change`](../config.md#resolution-of-same-change-conflicts)
setting (`accept` by default, or `keep` to leave same-change conflicts
unresolved).

[bug #6369]: https://github.com/jj-vcs/jj/issues/6369
[merge-rs]: https://github.com/jj-vcs/jj/blob/main/lib/src/merge.rs
[resolve]: https://github.com/jj-vcs/jj/blob/53272510bf879086d83bb5eea1406f75ba31f138/lib/src/merge.rs#L85-L99
