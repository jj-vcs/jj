`jj workspace forget` no longer unregisters the git worktrees of other
workspaces in colocated repos. Previously, forgetting a workspace pruned all
missing git worktrees, so a sibling workspace on temporarily-unmounted storage
was permanently disconnected from git by an unrelated `jj workspace forget`.
