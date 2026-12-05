In templates, `author.email()` and `committer.email()` now return `None` if an
email is empty. Use `try(author.email().local(), "")` to suppress method call
errors.
