Legacy per-repo and per-workspace config files (`.jj/repo/config.toml` and
`.jj/workspace-config.toml`) are no longer automatically migrated to the new
location outside the repo. A warning is printed instead, and the contents need
to be moved manually with `jj config edit --repo` or
`jj config edit --workspace`.
