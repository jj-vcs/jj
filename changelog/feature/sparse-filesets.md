Sparse patterns can now be any fileset expression, so they can use globs and
exclude paths. `jj sparse set` takes filesets as positional arguments to
replace the patterns, and `--include` and `--exclude` to add rules in order.
For example, `jj sparse set --exclude build` checks out everything except the
`build/` directory. [#1896](https://github.com/jj-vcs/jj/issues/1896),
[#7815](https://github.com/jj-vcs/jj/issues/7815)
