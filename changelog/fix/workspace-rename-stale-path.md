`jj workspace rename` now overwrites any stale workspace-store entry left by a
forgotten workspace with the target name, so `jj workspace root --name` and
`jj workspace remove` resolve to the renamed workspace's directory.
[#10773](https://github.com/jj-vcs/jj/issues/10773)
