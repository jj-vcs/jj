`jj workspace add` and `jj git colocation enable` in a colocated repo no
longer force relative paths for the new Git worktree. With Git 2.48 or later,
relative paths set `extensions.relativeWorktrees` in the repository's config,
and older Git then refused every command in the repository. The paths now
follow Git's `worktree.useRelativePaths` setting, which defaults to absolute
paths.
