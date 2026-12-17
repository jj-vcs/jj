Fixed a bug in histogram diffing where lines occurring more than 100 times
could still be matched as anchors, causing unnecessary recursion and stack
overflows on large repetitive files.
[#10963](https://github.com/jj-vcs/jj/pull/10963)
