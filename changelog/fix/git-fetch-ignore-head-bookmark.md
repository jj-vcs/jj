`jj git fetch` now ignores remote branches named `refs/heads/HEAD` instead of
importing an unexportable `HEAD@<remote>` bookmark that caused export warnings
on subsequent commands. [#10774](https://github.com/jj-vcs/jj/issues/10774)
