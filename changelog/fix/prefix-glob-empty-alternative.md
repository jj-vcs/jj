Fileset expressions excluding a `prefix-glob:` pattern that matches the empty
path, such as `~prefix-glob:"{,*.rs}"`, no longer skip the files they should
match.
