`jj resolve` no longer fails with "Failed to decode UTF-8 text" when a
conflicted file contains binary contents. The failure was specific to the
`:builtin` merge tool, which now shows such conflicts as binary sections; the
conflict can still be resolved with `:ours`/`:theirs`, another merge tool, or
manual edit. [#10371](https://github.com/jj-vcs/jj/issues/10371)
