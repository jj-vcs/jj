`jj git fetch` now passes refspecs via `git fetch --stdin` instead of
command-line arguments, fixing failures on Windows when fetching many tracked
refs (such as thousands of remote tags).
[#11009](https://github.com/jj-vcs/jj/issues/11009)
