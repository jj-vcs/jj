`jj git clone` now strips trailing slashes before removing the `.git` suffix
when deriving the default destination directory, so URLs like
`https://github.com/user/repo.git/` clone into `repo` instead of `repo.git`.
