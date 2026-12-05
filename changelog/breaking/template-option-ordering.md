In templates, a missing `Option<Integer>` value is now incomparable with an
integer value. Previously, `None`s were ordered before `Some` integers. For
example, `None < 42` and `None >= 42` now both evaluate to `false`.
