In Git-backed repositories, `jj` now skips files with `filter=lfs` in
`.gitattributes` during snapshot by default, so it no longer records changes
to Git LFS files. Set `git.ignore-filters = []` to get the previous behavior.
[#80](https://github.com/jj-vcs/jj/issues/80)
