The minimum supported `git` command version is now 2.48.0, up from 2.42.0.
`jj workspace add` and `jj git colocation enable` use
`git worktree add --relative-paths`, which was added in 2.48.0. Git 2.47 and
older cannot read a repository that has such a worktree.
