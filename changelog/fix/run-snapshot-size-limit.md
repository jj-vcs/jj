`jj run` now honors `snapshot.max-new-file-size`. Previously, it could drop
the destination of a rename when the file exceeded 64,000 bytes.
[#10830](https://github.com/jj-vcs/jj/issues/10830)
