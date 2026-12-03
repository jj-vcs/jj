Template aliases can no longer reference lambda parameters from the call
site's scope. Pass values explicitly as alias arguments instead. In general,
lambda parameters and alias parameters can only be used within their direct
body expression and will not leak into nested aliases.
