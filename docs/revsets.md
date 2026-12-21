---
title: Revsets
---

Jujutsu supports a functional language for selecting a set of revisions.
Expressions in this language are called "revsets" (the idea comes from
[Mercurial](https://www.mercurial-scm.org/repo/hg/help/revsets)). The language
consists of symbols, operators, and functions.

Most `jj` commands accept a revset (or multiple). Many commands, such as
`jj edit <revset>` expect the revset to resolve to a single commit; it is an
error to pass a revset that resolves to more than one commit (or zero commits)
to such commands.

The words "revisions" and "commits" are used interchangeably in this document.

## Hidden revisions

Most revsets search only the [visible commits](glossary.md#visible-commits).
Other commits are only included if you explicitly mention them (e.g. by commit
ID, `<name>@<remote>` symbol, or `at_operation()` function).

If hidden commits are specified, their ancestors also become available to the
search space. They are included in `all()`, `x..`, `~x`, etc., but not in
`..visible_heads()`, etc. For example, `hidden_id | all()` is equivalent to
`hidden_id | ::(hidden_id | visible_heads())`.

## Symbols

The `@` expression refers to the working copy commit in the current workspace.
Use `<workspace name>@` to refer to the working-copy commit in another
workspace. Use `<name>@<remote>` to refer to a remote-tracking tag / bookmark.

A full commit ID refers to a single commit. A unique prefix of the full commit
ID can also be used. It is an error to use a non-unique prefix.

A full change ID refers to a visible commit with that change ID. A unique prefix
of the full change ID can also be used. It is an error to use a non-unique
prefix or [a divergent change ID][divergent-change]. To refer to a
[hidden](#hidden-revisions) commit or [divergent change][divergent-change], a
[change offset][change-offset] can be added using `<change ID>/<offset>` syntax.

Use [single or double quotes][string-literals] to prevent a symbol from being
interpreted as an expression. For example, `"x-"` is the symbol `x-`, not the
parents of symbol `x`. Taking shell quoting into account, you may need to use
something like `jj log -r '"x-"'`.

[divergent-change]: glossary.md#divergent-change
[change-offset]: glossary.md#change-offset
[string-literals]: templates.md#stringliteral-type

### Priority

Jujutsu attempts to resolve a symbol in the following order:

1. Tag name
2. Bookmark name
3. Commit ID or change ID

To override the priority, use the appropriate [revset function](#functions). For
example, to resolve `abc` as a commit ID even if there happens to be a bookmark
by the same name, use `commit_id(abc)`. This is particularly useful in scripts.

## Operators

The following operators are supported. `x` and `y` below can be any revset, not
only symbols.

Operators are listed in order of binding power from strongest to weakest, e.g.
`x | y & z` is interpreted as `x | (y & z)` since `&` has stronger binding power
than `|`. Infix operators of the same binding power are parsed from left to
right, e.g. `x ~ y & z` is interpreted as `(x ~ y) & z` rather than `x ~ (y &
z)`.

As seen above, parentheses can be used to control evaluation order, e.g. `(x &
y) | z` or `x & (y | z)`.

<!-- The following list is based on `PRATT` in `revset_parser.rs`. -->

1. * `f(x)`: Function call.

2. * `x-`: Parents of `x`, can be empty.
   * `x+`: Children of `x`, can be empty.

     <details>
     <summary>Example (<code>x-</code>, <code>x+</code>)</summary>

     ```
       A-         B-        D-        root()-   none()-    (A|D)-     (B|C)-

       D          D         D          D         D          D          D
       |\         |\        | \        |\        |\         | \        |\
       B C        B C      [B] [C]     B C       B C       [B] [C]     B C
       |/         |/        | /        |/        |/         | /        |/
       A         [A]        A          A         A          A         [A]
       |          |         |          |         |          |          |
     [root()]    root()    root()     root()    root()    [root()]    root()

     {root()}     {A}      {B,C}       {}        {}     {root(),B,C}   {A}
     ```

     ```
      A+         B+        D+       root()+   none()+   (A|D)+    (B|C)+

      D         [D]        D         D         D         D        [D]
      | \        |\        |\        |\        |\        | \       |\
     [B] [C]     B C       B C       B C       B C      [B] [C]    B C
      | /        |/        |/        |/        |/        | /       |/
      A          A         A        [A]        A         A         A
      |          |         |         |         |         |         |
     root()     root()    root()    root()    root()    root()    root()

     {B,C}       {D}       {}        {A}       {}       {B,C}      {D}
     ```

     </details>

3. * `p:x`: String/date pattern or pattern alias named `p`.

4. * `x::`: Descendants of `x`, including the commits in `x` itself. Equivalent to
     `x::visible_heads()` if no hidden revisions are mentioned.
   * `::x`: Ancestors of `x`, including the commits in `x` itself. Shorthand for
     `root()::x`.

     <details>
     <summary>Example (<code>x::</code>, <code>::x</code>)</summary>

     ```
       A::        B::       D::       root()::   none()::  (A|D)::    (B|C)::

      [D]        [D]       [D]        [D]         D        [D]        [D]
       | \        | \       |\         | \        |\        | \        | \
      [B] [C]    [B] C      B C       [B] [C]     B C      [B] [C]    [B] [C]
       | /        | /       |/         | /        |/        | /        | /
      [A]         A         A         [A]         A        [A]         A
       |          |         |          |          |         |          |
      root()     root()    root()    [root()]    root()    root()     root()

     {A,B,C,D}   {B,D}      {D}      {root(),     {}      {A,B,C,D}   {B,C,D}
                                      A,B,C,D}
     ```

     ```
       ::A         ::B         ::D       ::root()   ::none()   ::(A|D)     ::(B|C)

       D           D          [D]          D          D         [D]          D
       |\          | \         | \         |\         |\         | \         | \
       B C        [B] C       [B] [C]      B C        B C       [B] [C]     [B] [C]
       |/          | /         | /         |/         |/         | /         | /
      [A]         [A]         [A]          A          A         [A]         [A]
       |           |           |           |          |          |           |
     [root()]    [root()]    [root()]    [root()]    root()    [root()]    [root()]

     {root(),    {root(),    {root(),    {root()}     {}       {root(),    {root(),
      A}          A,B}        A,B,C,D}                          A,B,C,D}    A,B,C}
     ```

     </details>

   * `x..`: Revisions that are not ancestors of `x`. Equivalent to `~::x`, and
     `x..visible_heads()` if no hidden revisions are mentioned.
   * `..x`: Ancestors of `x`, including the commits in `x` itself, but excluding
     the root commit. Shorthand for `root()..x`. Equivalent to `::x ~ root()`.

     <details>
     <summary>Example (<code>x..</code>, <code>..x</code>)</summary>

     ```
      A..        B..       D..      root()..    none()..   (A|D)..   (B|C)..

     [D]        [D]        D        [D]         [D]         D        [D]
      | \        | \       |\        | \         | \        |\        |\
     [B] [C]     B [C]     B C      [B] [C]     [B] [C]     B C       B C
      | /        | /       |/        | /         | /        |/        |/
      A          A         A        [A]         [A]         A         A
      |          |         |         |           |          |         |
     root()     root()    root()    root()     [root()]    root()    root()

     {B,C,D}    {C,D}      {}      {A,B,C,D}   {root(),     {}        {D}
                                                A,B,C,D}
     ```

     ```
      ..A       ..B       ..D     ..root()  ..none()    ..(A|D)    ..(B|C)

      D         D        [D]         D         D        [D]         D
      |\        | \       | \        |\        |\        | \        | \
      B C      [B] C     [B] [C]     B C       B C      [B] [C]    [B] [C]
      |/        | /       | /        |/        |/        | /        | /
     [A]       [A]       [A]         A         A        [A]        [A]
      |         |         |          |         |         |          |
     root()    root()    root()     root()    root()    root()     root()

      {A}      {A,B}    {A,B,C,D}    {}        {}      {A,B,C,D}   {A,B,C}
     ```

     </details>

   * `x::y`: Descendants of `x` that are also ancestors of `y`. Equivalent
     to `x:: & ::y`. For single commits `x` and `y`, this is similar to
     `git log --ancestry-path x..y`, except that Git excludes `x` itself.

     This is called the DAG (directed acyclic graph) range operator.

     <details>
     <summary>Example (<code>x::y</code>)</summary>

     ```
      A::D       B::C      B::D      D::B      D::D    root()::D   none()::D  (B|C)::(B|C)

      [D]         D        [D]        D        [D]        [D]         D         D
       | \        |\        | \       |\        |\         | \        |\        | \
      [B] [C]     B C      [B] C      B C       B C       [B] [C]     B C      [B] [C]
       | /        |/        | /       |/        |/         | /        |/        | /
      [A]         A         A         A         A         [A]         A         A
       |          |         |         |         |          |          |         |
      root()     root()    root()    root()    root()    [root()]    root()    root()

     {A,B,C,D}    {}       {B,D}      {}        {D}      {root(),     {}       {B,C}
                                                          A,B,C,D}
     ```

     </details>

   * `x..y`: Ancestors of `y` that are not also ancestors of `x`. Equivalent to
     `::y ~ ::x`. This is what `git log` calls `x..y` (i.e. the same as we call it).
     Note that this is *not* a "path" between `x` and `y` in the commit graph -- `x`
     and `y` do not need to be related by ancestry.

     This is called the range operator.

     <details>
     <summary>Example (<code>x..y</code>)</summary>

     ```
     A..D       B..C      B..D      D..B      D..D    root()..D   none()..D   (B|C)..(B|C)

     [D]         D        [D]        D         D        [D]         [D]         D
      | \        | \       | \       |\        |\        | \         | \        |\
     [B] [C]     B [C]     B [C]     B C       B C      [B] [C]     [B] [C]     B C
      | /        | /       | /       |/        |/        | /         | /        |/
      A          A         A         A         A        [A]         [A]         A
      |          |         |         |         |         |           |          |
     root()     root()    root()    root()    root()    root()     [root()]    root()

     {B,C,D}     {C}      {C,D}      {}        {}      {A,B,C,D}   {root(),     {}
                                                                    A,B,C,D}
     ```

     </details>

   * `::`: All visible commits in the repo. Equivalent to `all()`, and
     `root()::visible_heads()` if no hidden revisions are mentioned.
   * `..`: All visible commits in the repo, but excluding the root commit.
     Equivalent to `~root()`, and `root()..visible_heads()` if no hidden revisions
     are mentioned.

5. * `~x`: Revisions that are not in `x`.

6. * `x & y`: Revisions that are in both `x` and `y`.
   * `x ~ y`: Revisions that are in `x` but not in `y`.

7. * `x | y`: Revisions that are in either `x` or `y` (or both).

**Note:** The `..` operator does not distribute over union (`|`) on its left
side. For example, `(A | B)..` is **not** equivalent to `A.. | B..`. The
expression `(A | B)..` means "commits that are not ancestors of A *and* not
ancestors of B", while `A.. | B..` means "commits that are not ancestors of A
*or* not ancestors of B". In fact, `(A | B).. = A.. & B..`. See the example
below for concrete illustrations.

<details>
<summary>Example</summary>

```
 B..         C..       B.. | C..   B.. & C..    (B|C)..

[D]         [D]         [D]          [D]         [D]
 | \         | \         | \          |\          |\
 B [C]      [B] C       [B] [C]       B C         B C
 | /         | /         | /          |/          |/
 A           A           A            A           A
 |           |           |            |           |
root()      root()      root()       root()      root()

{C,D}       {B,D}       {B,C,D}       {D}         {D}
```

</details>

## Functions

You can also specify revisions by using functions. Some functions take other
revsets (expressions) as arguments.

<details>
<summary>Function argument syntax</summary>

In this documentation, optional arguments are indicated with square
brackets like `[arg]`. Some arguments also have an optional label which can
be used to specify that argument without specifying all previous arguments.

For instance, `remote_bookmarks([name_pattern], [[remote=]remote_pattern])`
indicates that all of the following usages are valid:

* `remote_bookmarks()`
* `remote_bookmarks("main")`
* `remote_bookmarks("main", "origin")`
* `remote_bookmarks("main", remote="origin")`
* `remote_bookmarks(remote="origin")`

</details>

* `parents(x, [depth])`: `parents(x)` is the same as `x-`.
  `parents(x, depth)` returns the parents of `x` at the given `depth`. For
  instance, `parents(x, 3)` is equivalent to `x---`.

* `children(x, [depth])`: `children(x)` is the same as `x+`.
  `children(x, depth)` returns the children of `x` at the given `depth`. For
  instance, `children(x, 3)` is equivalent to `x+++`.

* `ancestors(x, [depth])`: `ancestors(x)` is the same as `::x`.
  `ancestors(x, depth)` returns the ancestors of `x` limited to the given
  `depth`.

* `descendants(x, [depth])`: `descendants(x)` is the same as `x::`.
  `descendants(x, depth)` returns the descendants of `x` limited to the given
  `depth`.

  <details>
  <summary>Example (<code>parents</code>, <code>children</code>, <code>ancestors</code>, <code>descendants</code>)</summary>

  ```
  parents(D,1)  parents(D,2)    children(A,1)  children(A,2)

     E             E                E             [E]
     |   D         |  D             |   D          | [D]
     | / |         | /|             | / |          | /|
    [B] [C]        B  C            [B] [C]         B  C
     | /           | /              | /            | /
     A            [A]               A              A
     |             |                |              |
    root()        root()           root()         root()

    {B,C}          {A}             {B,C}          {D,E}
  ```

  ```
  ancestors(D,1)  ancestors(D,2)    descendants(A,1)  descendants(A,2)

      E               E                   E                 E
      | [D]           |  [D]              |  D              |   D
      | /|            | / |               | /|              | / |
      B  C           [B] [C]              B  C             [B] [C]
      | /             | /                 | /               | /
      A               A                  [A]               [A]
      |               |                   |                 |
     root()          root()              root()            root()

      {D}            {B,C,D}              {A}              {A,B,C}
  ```

  </details>

* `first_parent(x, [depth])`: `first_parent(x)` is similar to `parents(x)`, but
  for merges, it only returns the first parent instead of returning all parents.
  The `depth` argument also works similarly, so `first_parent(x, 2)` is
  equivalent to `first_parent(first_parent(x))`.

* `first_ancestors(x, [depth])`: Similar to `ancestors(x, [depth])`, but only
  traverses the first parent of each commit. In Git, the first parent of a merge
  commit is conventionally the branch into which changes are being merged, so
  `first_ancestors()` can be used to exclude changes made on other branches.

  <details>
  <summary>Example (<code>first_parent</code>, <code>first_ancestors</code>)</summary>

  ```
  first_parent(D)  first_parent(D,2)    first_ancestors(D)  first_ancestors(D,2)

        E                E                    E                   E
        |  D             |  D                 | [D]               | [D]
        | /|             | /|                 | /|                | /|
       [B] C             B  C                [B] C               [B] C
        | /              | /                  | /                 | /
        A               [A]                  [A]                  A
        |                |                    |                   |
       root()           root()              [root()]             root()

        {B}              {A}             {root(),A,B,D}          {B,D}
  ```

  </details>

* `reachable(srcs, domain)`: All commits reachable from `srcs`, traversing all
  parent and child edges, such that the entire path is within `domain`. This is
  useful for finding all related commits in a branch or feature without
  traversing outside a defined scope. For example, `reachable(@, mutable())`
  returns the stack of commits you are working on.

  <details>
  <summary>Example (<code>reachable</code>)</summary>

  ```
  reachable(B,A..)    reachable(A,A..)    reachable(C,B..)    reachable(C|E,B..)
   A.. = {B,C,D,E}     A.. = {B,C,D,E}      B.. = {C,D,E}        B.. = {C,D,E}

      [E]                  E                    E                   [E]
       |  [D]              |  D                 | [D]                | [D]
       | / |               | /|                 | /|                 | /|
      [B] [C]              B  C                 B [C]                B [C]
       | /                 | /                  | /                  | /
       A                   A                    A                    A
       |                   |                    |                    |
      root()              root()               root()               root()

     {B,C,D,E}             {}                  {C,D}                {C,D,E}
  ```

  </details>

* `connected(x)`: Same as `x::x`. Useful when `x` includes several commits.

  <details>
  <summary>Example (<code>connected</code>)</summary>

  ```
  connected(A)  connected(A|D)  connected(A|E)

      E             E              [E]
      |  D          |  [D]          |  D
      | /|          | / |           | /|
      B  C         [B] [C]         [B] C
      | /           | /             | /
     [A]           [A]             [A]
      |             |               |
     root()        root()          root()

      {A}         {A,B,C,D}        {A,B,E}
  ```

  </details>

* `all()`: All visible commits and ancestors of commits explicitly mentioned.

* `none()`: No commits. This function is rarely useful; it is provided for
  completeness.

* `change_id(prefix)`: Commits with the given change ID prefix. If the specified
  change is divergent, this resolves to multiple commits. It is an error to use a
  non-unique prefix. Unmatched prefix isn't an error.

* `commit_id(prefix)`: Commits with the given commit ID prefix. It is an error
  to use a non-unique prefix. Unmatched prefix isn't an error.

* `bookmarks([pattern])`: All local bookmark targets. If `pattern` is specified,
  this selects the bookmarks whose name match the given [string
  pattern](#string-patterns). For example, `bookmarks(*push*)` would match the
  bookmarks `push-123` and `repushed` but not the bookmark `main`. If a bookmark
  is in a conflicted state, all its possible targets are included.

* `remote_bookmark(name@remote)`: The target of a single remote bookmark.
  Unlike `name@remote`, this never matches a tag. It is an error if the
  bookmark does not exist or is conflicted. The literal `name@remote` form
  inside `remote_bookmark()` is not subject to alias expansion.

* `remote_bookmarks([name_pattern], [[remote=]remote_pattern])`: All remote
  bookmarks targets across all remotes. If just the `name_pattern` is specified,
  the bookmarks whose names match the given [string pattern](#string-patterns)
  across all remotes are selected. If both `name_pattern` and `remote_pattern`
  are specified, the selection is further restricted to just the remotes whose
  names match `remote_pattern`.

  For example, `remote_bookmarks(*push*, *ri*)` would match the bookmarks
  `push-123@origin` and `repushed@private` but not `push-123@upstream` or
  `main@origin` or `main@upstream`. If a bookmark is in a conflicted state, all
  its possible targets are included.

  Git-tracking bookmarks are excluded by default. Use `remote="git"` or
  `remote="*"` to select bookmarks including `@git` ones.

* `tracked_remote_bookmarks([name_pattern], [[remote=]remote_pattern])`: All
  targets of tracked remote bookmarks. Supports the same optional arguments as
  `remote_bookmarks()`.

* `untracked_remote_bookmarks([name_pattern], [[remote=]remote_pattern])`: All
  targets of untracked remote bookmarks. Supports the same optional arguments as
  `remote_bookmarks()`.

* `tags([pattern])`: All tag targets. If `pattern` is specified, this selects
  the tags whose name match the given [string pattern](#string-patterns). For
  example, `tags(*v1*)` would match the tags `v123` and `rev1` but not the tag
  `v2`. If a tag is in a conflicted state, all its possible targets are
  included.

* `remote_tags([name_pattern], [[remote=]remote_pattern])`: All remote tags
  targets across all remotes. See `remote_bookmarks()` for arguments.

* `tracked_remote_tags([name_pattern], [[remote=]remote_pattern])`: All targets
  of tracked remote tags. Supports the same optional arguments as
  `remote_tags()`.

* `untracked_remote_tags([name_pattern], [[remote=]remote_pattern])`: All
  targets of untracked remote tags. Supports the same optional arguments as
  `remote_tags()`.

* `visible_heads()`: All visible heads (same as `heads(all())` if no hidden
  revisions are mentioned).

* `root()`: The virtual commit that is the oldest ancestor of all other commits.

* `heads(x)`: Commits in `x` that are not ancestors of other commits in `x`.
  Equivalent to `x ~ ::x-`. Note that this is different from
  [Mercurial's](https://repo.mercurial-scm.org/hg/help/revsets) `heads(x)`
  function, which is equivalent to `x ~ x-`.

* `roots(x)`: Commits in `x` that are not descendants of other commits in `x`.
  Equivalent to `x ~ x+::`. Note that this is different from
  [Mercurial's](https://repo.mercurial-scm.org/hg/help/revsets) `roots(x)`
  function, which is equivalent to `x ~ x+`.

  <details>
  <summary>Example (<code>heads</code>, <code>roots</code>)</summary>

  ```
  heads(A)  heads(A|E)  heads(B|E)  heads(C|E)  heads(D|E)

    E         [E]         [E]         [E]         [E]
    |  D       |  D        |  D        |  D        | [D]
    | /|       | /|        | /|        | /|        | /|
    B  C       B  C        B  C        B [C]       B  C
    | /        | /         | /         | /         | /
   [A]         A           A           A           A
    |          |           |           |           |
   root()     root()      root()      root()      root()

    {A}        {E}         {E}        {C,E}       {D,E}
  ```

  ```
  roots(A)  roots(A|E)  roots(B|E)  roots(C|E)  roots(D|E)

    E          E           E          [E]         [E]
    |  D       |  D        |  D        |  D        | [D]
    | /|       | /|        | /|        | /|        | /|
    B  C       B  C       [B] C        B [C]       B  C
    | /        | /         | /         | /         | /
   [A]        [A]          A           A           A
    |          |           |           |           |
   root()     root()      root()      root()      root()

    {A}        {A}         {B}        {C,E}       {D,E}
  ```

  </details>

* `latest(x, [count])`: Latest `count` commits in `x`, based on committer
  timestamp. The default `count` is 1.

* `fork_point(x)`: The fork point of all commits in `x`. The fork point is the
  common ancestor(s) of all commits in `x` which do not have any descendants
  that are also common ancestors of all commits in `x`. It is equivalent to
  the revset `heads(::x_1 & ::x_2 & ... & ::x_N)`, where `x_{1..N}` are commits
  in `x`. If `x` resolves to a single commit, `fork_point(x)` resolves to `x`.

  `fork_point(x | y)` is what `git merge-base x y` calculates (but unlike `git
  merge-base --fork-point`, the `fork_point()` function does *not* take a
  bookmark's history into account).

* `merge_point(x)`: The merge point of all commits in `x`. Similar to the fork
  point, the merge point is the common descendant(s) of all commits in `x` which
  do not have any ancestors that are also common descendants of all commits in
  `x`. It is equivalent to the revset `roots(x_1:: & x_2:: & ... & x_N::)`,
  where `x_{1..N}` are commits in `x`. If `x` resolves to a single commit,
  `merge_point(x)` resolves to `x`.

  <details>
  <summary>Example (<code>fork_point</code>, <code>merge_point</code>)</summary>

  ```
  fork_point(A)  fork_point(A|E)  fork_point(B|C)  fork_point(C|D)  fork_point(D|E)

       E              E                E                E                E
       |  D           |  D             |  D             |  D             |  D
       | /|           | /|             | /|             | /|             | /|
       B  C           B  C             B  C             B [C]           [B] C
       | /            | /              | /              | /              | /
      [A]            [A]              [A]               A                A
       |              |                |                |                |
      root()         root()           root()           root()           root()

       {A}            {A}              {A}              {C}              {B}
  ```

  ```
  merge_point(A)  merge_point(A|E)  merge_point(B|C)  merge_point(C|D)  merge_point(D|E)

        E              [E]                E                 E                 E
        |  D            |  D              | [D]             | [D]             |  D
        | /|            | /|              | /|              | /|              | /|
        B  C            B  C              B  C              B  C              B  C
        | /             | /               | /               | /               | /
       [A]              A                 A                 A                 A
        |               |                 |                 |                 |
       root()          root()            root()            root()            root()

        {A}             {E}               {D}               {D}               {}
  ```

  </details>

* `bisect(x)`: Finds commits in the input set for which about half of the input
  set are descendants. The current implementation deals somewhat poorly with
  non-linear history.

  <details>
  <summary>Example (<code>bisect</code>)</summary>

  ```
    ..E      bisect(..E)            ..D       bisect(..D)

    [E]          E
     |           |
    [D]          D                  E             E
     |           |                  |  [D]        |  D
    [C]   -->   [C]                 | / |         | /|
     |           |                 [B] [C]  -->  [B] C
    [B]          B                  | /           | /
     |           |                 [A]            A
    [A]          A                  |             |
     |           |                 root()        root()
    root()      root()

  {A,B,C,D,E}    {C}              {A,B,C,D}       {B}
  ```

  </details>

* `exactly(x, count)`: Evaluates `x`, and errors if it is not of exactly size
  `count`. Otherwise, returns `x`. This is useful in particular with `count=1`
  when you want to ensure that some revset expression has exactly one target.

* `merges()`: Merge commits.

* `forks()`: Fork commits, i.e. those with more than 1 child.

  <details>
  <summary>Example (<code>merges</code>, <code>forks</code>)</summary>

  ```
  merges()        forks()

    E               E
    | [D]           |  D
    | /|            | /|
    B  C           [B] C
    | /             | /
    A              [A]
    |               |
   root()          root()

    {D}            {A,B}
  ```

  </details>

* `description(pattern)`: Commits that have a description matching the given
  [string pattern](#string-patterns).

  A non-empty description is usually terminated with newline character. For
  example, `description("")` matches commits without description, and
  `description("foo\n")` matches commits with description `"foo\n"`.

* `subject(pattern)`: Commits that have a subject matching the given [string
  pattern](#string-patterns). A subject is the first line of the description
  (without newline character.)

* `author(pattern)`: Commits with the author's name or email matching the given
  [string pattern](#string-patterns). Equivalent to `author_name(pattern) |
  author_email(pattern)`.

* `author_name(pattern)`: Commits with the author's name matching the given
  [string pattern](#string-patterns).

* `author_email(pattern)`: Commits with the author's email matching the given
  [string pattern](#string-patterns).

* `author_date(pattern)`: Commits with [author dates](glossary.md#author-date)
  matching the specified [date pattern](#date-patterns).

* `mine()`: Commits where the author's email matches the email of the current
  user. Equivalent to `author_email(exact-i:<user-email>)`

* `committer(pattern)`: Commits with the committer's name or email matching the
  given [string pattern](#string-patterns). Equivalent to
  `committer_name(pattern) | committer_email(pattern)`.

* `committer_name(pattern)`: Commits with the committer's name matching the
  given [string pattern](#string-patterns).

* `committer_email(pattern)`: Commits with the committer's email matching the
  given [string pattern](#string-patterns).

* `committer_date(pattern)`: Commits with
  [committer dates](glossary.md#committer-date) matching the specified [date
  pattern](#date-patterns).

* `signed()`: Commits that are cryptographically signed.

* `empty()`: Commits modifying no files. This also includes `merges()` without
  user modifications and `root()`.

* `files(expression)`: Commits modifying paths matching the given [fileset
  expression](filesets.md).

  Paths are relative to the directory `jj` was invoked from. A directory name
  will match all files in that directory and its subdirectories.

  For example, `files(foo)` will match files `foo`, `foo/bar`, `foo/bar/baz`.
  It will *not* match `foobar` or `bar/foo`.

  Some file patterns might need quoting because the `expression` must also be
  parsable as a revset. For example, `.` has to be quoted in `files(".")`.

* `diff_lines(text, [files])`: Commits containing diffs matching the given
  `text` pattern line by line.

  The search paths can be narrowed by the `files` expression. All modified files
  are scanned by default, but it is likely to change in future version to
  respect the command line path arguments.

  For example, `diff_lines("*TODO*", "src")` will search revisions where "TODO"
  is added to or removed from files under "src".

* `diff_lines_added(text, [files])`: like `diff_lines()` above, but matches only
  the "added" side of the diff.

* `diff_lines_removed(text, [files])`: like `diff_lines()` above, but matches
  only the "removed" side of the diff.

* `conflicts()`: Commits that have files in a conflicted state.

* `divergent()`: Commits that are [divergent](glossary.md#divergent-change).

* `present(x)`: Same as `x`, but evaluated to `none()` if any of the commits
  in `x` doesn't exist (e.g. is an unknown bookmark name.)

* `coalesce(revsets...)`: Commits in the first revset in the list of `revsets`
  which does not evaluate to `none()`. If all revsets evaluate to `none()`, then
  the result of `coalesce` will also be `none()`.

* `working_copies()`: The working copy commits across all the workspaces.

* `at_operation(op, x)`: Evaluates `x` at the specified [operation][]. For
  example, `at_operation(@-, visible_heads())` will return all heads which were
  visible at the previous operation.

  Since `at_operation(op, x)` brings all commits that were visible at the
  operation to the search space, `at_operation(op, x) | all()` is equivalent to
  `at_operation(op, x) | ::(at_operation(op, x | visible_heads()) |
  visible_heads())`.

[operation]: glossary.md#operation

## String patterns

Functions that perform string matching support the following pattern syntax (the
quotes are optional).

By default, `"string"` is parsed as a `glob:` pattern.

* `exact:"string"`: Matches strings exactly equal to `string`.
* `glob:"pattern"`: Matches strings with Unix-style shell [wildcard
  `pattern`](https://docs.rs/globset/latest/globset/#syntax).
* `regex:"pattern"`: Matches substrings with [regular
  expression `pattern`](https://docs.rs/regex/latest/regex/#syntax).
* `substring:"string"`: Matches strings that contain `string`.

You can append `-i` after the kind to match case‐insensitively (e.g.
`glob-i:"fix*jpeg*"`).

String patterns can be combined by using logical operators
(e.g. `bookmarks(~glob:"ci/*")`):

* `~x`: Matches everything but `x`.
* `x & y`: Matches both `x` and `y`.
* `x ~ y`: Matches `x` but not `y`.
* `x | y`: Matches either `x` or `y` (or both).

## Date patterns

Functions that perform date matching support the following pattern syntax:

* `after:"string"`: Matches dates exactly at or after the given date.
* `before:"string"`: Matches dates before, but not including, the given date.

Date strings can be specified in several forms, including:

* 2024-02-01
* 2024-02-01T12:00:00
* 2024-02-01T12:00:00-08:00
* 2024-02-01 12:00:00
* 2 days ago
* 5 minutes ago
* yesterday
* yesterday 5pm
* yesterday 10:30
* yesterday 15:30

## Aliases

New symbols, functions, and `<name>:<value>` patterns can be defined in the
config file, by using any combination of the predefined symbols/functions and
other aliases.

Alias functions can be overloaded by the number of parameters. However, builtin
function will be shadowed by name, and can't co-exist with aliases.

For example:

```toml
[revset-aliases]
HEAD = '@-'
'user()' = 'user("me@example.org")'
'user(x)' = 'author(x) | committer(x)'
'grep:x' = 'description(regex:x)'
```

### Alias descriptions

Alias descriptions can be surfaced in shell completions by defining the alias
as a table with `.doc` and `.definition` properties. For example:

```toml
[revset-aliases]
HEAD = { definition = '@-', doc = 'The parent of the working-copy commit' }
```

You can also use the dotted key syntax:

```toml
[revset-aliases]
HEAD.definition = '@-'
HEAD.doc = 'The parent of the working-copy commit'
```

### Built-in Aliases

The following aliases are built-in and used for certain operations. These functions
are defined as aliases in order to allow you to overwrite them as needed.
See [revsets.toml](https://github.com/jj-vcs/jj/blob/main/cli/src/config/revsets.toml)
for a comprehensive list.

* `trunk()`: Resolves to the head commit for the default bookmark of the default
  remote, or the remote named `upstream` or `origin`. This is set at the
  repository level upon initialization of a Jujutsu repository.

  If the default bookmark cannot be resolved during initialization, the default
  global configuration tries the bookmarks `main`, `master`, and `trunk` on the
  `upstream` and `origin` remotes. If more than one potential trunk commit
  exists, the newest one is chosen. If none of the bookmarks exist, the revset
  evaluates to `root()`.

  You can [override](./config.md) this as appropriate. If you do, make sure it
  always resolves to exactly one commit. For example:

  ```toml
  [revset-aliases]
  'trunk()' = 'your-bookmark@your-remote'
  ```

* `builtin_log()`: Resolves to `present(@) |
  ancestors(immutable_heads().., 2) | trunk()`. It is used as the default value
  for `revsets.log`, which is the set of revisions shown by `jj log` if no
  revisions or paths are specified.

* `builtin_immutable_heads()`: Resolves to `trunk() | tags() |
  untracked_remote_bookmarks() | untracked_remote_tags()`. It is used as the
  default definition for `immutable_heads()` below. It is not recommended to
  redefine this alias. Prefer to redefine `immutable_heads()` instead.

* `immutable_heads()`: The heads of the set of immutable commits (not "heads
  that are immutable"). Resolves to `trunk() | tags() |
  untracked_remote_bookmarks() | untracked_remote_tags()` by default. It is
  actually defined as `builtin_immutable_heads()`, and can be overridden as
  required. The full set of immutable commits is `::immutable_heads()` (i.e.,
  `immutable()`). See [here](config.md#set-of-immutable-commits) for details.

* `immutable()`: The set of commits that `jj` treats as immutable. This is
  equivalent to `::(immutable_heads() | root())`. It is not recommended to redefine
  this alias. Note that modifying this will *not* change whether a commit is immutable.
  To do that, edit `immutable_heads()`.

* `mutable()`: The set of commits that `jj` treats as mutable. This is
  equivalent to `~immutable()`. It is not recommended to redefine this alias.
  Note that modifying this will *not* change whether a commit is immutable.
  To do that, edit `immutable_heads()`.

* `visible()`: The set of visible commits. Resolves to `::visible_heads()`.
  This is equal to `all()` unless your revset includes
  [hidden revisions](#hidden-revisions).

* `hidden()`: The set of hidden commits. Resolves to `~visible()`. This is empty
  unless your revset includes [hidden revisions](#hidden-revisions). Note that
  this is *not* [the set of all previously visible
  commits](https://github.com/jj-vcs/jj/issues/2623).

## Examples

Show the parent(s) of the working-copy commit (like `git log -1 HEAD`):

```shell
jj log -r @-
```

Show all ancestors of the working copy (like plain `git log`)

```shell
jj log -r ::@
```

Show commits not on any remote bookmark:

```shell
jj log -r 'remote_bookmarks()..'
```

Show commits not on `origin` (if you have other remotes like `fork`):

```shell
jj log -r 'remote_bookmarks(remote=origin)..'
```

Show the initial commits in the repo (the ones Git calls "root commits"):

```shell
jj log -r 'root()+'
```

Show some important commits (like `git log --simplify-by-decoration`):

```shell
jj log -r 'tags() | bookmarks()'
```

Show local commits leading up to the working copy, as well as descendants of
those commits:

```shell
jj log -r '(remote_bookmarks()..@)::'
```

Show commits authored by "martinvonz" and containing the word "reset" in the
description:

```shell
jj log -r 'author(*martinvonz*) & description(*reset*)'
```
