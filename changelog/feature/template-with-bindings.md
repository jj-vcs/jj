In templates, `with(value..., |name...| body)` no longer evaluates the `value`
bindings more than once, making `body` evaluation more efficient.
