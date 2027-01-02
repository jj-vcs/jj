`jj gerrit upload` will now automatically default to a remote branch pointing
directly to the immutable base commit of the uploaded revisions if neither
`--remote-branch` nor `gerrit.default-remote-branch` is specified.
