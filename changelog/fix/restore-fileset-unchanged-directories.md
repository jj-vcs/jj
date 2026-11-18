`jj restore`, `jj squash`, `jj split`, `jj commit`, and `jj absorb` no longer
read directories that are the same in both revisions when given filesets,
which speeds up patterns like `glob:**/*.rs` in large repositories.
