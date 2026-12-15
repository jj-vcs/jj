In colocated repositories, replacing a tracked file with a directory, or the
reverse, no longer leaves a Git index that `git write-tree` and `git stash`
reject. Git treats the replacement as untracked, so use `git stash -u` to
include it in a stash. [#10776](https://github.com/jj-vcs/jj/issues/10776)
