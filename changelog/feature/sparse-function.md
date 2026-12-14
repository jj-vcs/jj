New `sparse()` fileset function matches the paths selected by the sparse
patterns of the current workspace. For example, `jj log -r 'files(sparse())'`
shows only the commits that touch files in the sparse checkout.
[#7816](https://github.com/jj-vcs/jj/issues/7816)
