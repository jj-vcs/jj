`jj file chmod` in a colocated repo now updates the executable bit of
intent-to-add entries in the Git index, so `git add` (with
`core.filemode = false`, e.g. on Windows) no longer stages the file with a
stale mode. [#10795](https://github.com/jj-vcs/jj/issues/10795)
