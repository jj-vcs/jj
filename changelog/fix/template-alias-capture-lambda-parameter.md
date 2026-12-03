Arguments to template aliases are now evaluated in the caller's scope rather
than the callee's scope, so that an inner lambda inside an alias can no longer
unintentionally capture a variable from the caller.
