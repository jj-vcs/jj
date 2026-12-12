Re-running a rewriting command right after `jj undo` no longer fails with
`Internal error: Newly-created commit <id> already exists`. Commit timestamps
have one-second resolution, so retrying within the same second re-created the
commits the undone operation had written.
[#10189](https://github.com/jj-vcs/jj/issues/10189)
