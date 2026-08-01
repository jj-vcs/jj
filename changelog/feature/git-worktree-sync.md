`jj git worktree sync` synchronizes jj workspaces with Git worktrees in
colocated repositories: adopting external worktrees, forgetting removed ones,
and repairing moved paths. Set `git.auto-sync-worktrees = true` to run this
automatically on every jj invocation.
