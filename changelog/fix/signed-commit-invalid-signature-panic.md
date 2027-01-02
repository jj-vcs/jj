Writing a signed commit no longer panics when the configured `user.name` or
`user.email` contains `<`, `>`, or a newline. It now fails with the same error
as an unsigned write. [#10775](https://github.com/jj-vcs/jj/issues/10775)
