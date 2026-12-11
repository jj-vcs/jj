`jj sparse set --remove` now excludes the files under the given path even if
the path isn't one of the patterns. For example, with the default patterns,
`jj sparse set --remove build` now removes `build/` from the working copy
instead of doing nothing.
