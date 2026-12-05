`jj git fetch` and `jj git clone` now report jj's "Invalid branch pattern"
error for `--branch` and `--tag` patterns that would become a Git refspec glob
with more than one `*`, such as `substring:main` or `glob:*ai*`. Previously,
Git rejected them with a raw `fatal: invalid refspec` error.
[#10793](https://github.com/jj-vcs/jj/issues/10793)
