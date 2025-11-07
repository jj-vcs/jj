`jj file untrack` now succeeds even if not all paths matching the fileset are
ignored. This lets you run a command like `jj file untrack '*'` to untrack all
gitignored files in the current directory and its subdirectories. Files that
match the fileset but aren't ignored will not be untracked.
