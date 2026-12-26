`jj workspace add --adopt` turns an existing directory into a workspace
without rewriting the files in it, resetting only files that differ from the
new working-copy commit. Combined with a copy-on-write filesystem, this makes
creating a workspace nearly instantaneous, e.g. by running
`btrfs subvolume snapshot . ../workspace`, removing `../workspace/.jj` and
`../workspace/.git`, and then `jj workspace add --adopt ../workspace`.
