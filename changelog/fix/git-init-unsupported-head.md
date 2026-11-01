Initializing a workspace from, or importing `HEAD` in, a Git repository that
uses an unsupported reference storage backend such as `reftable` now fails
with an error instead of leaving an incomplete `.jj` directory or treating
`HEAD` as unborn.
