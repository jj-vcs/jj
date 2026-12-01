Lambda parameters in the templating language now shadow template aliases and
enclosing alias parameters within the lambda body. Previously, defining
`template-aliases.x = 'change_id'` caused `|x| x` to expand to
`|x| change_id`.
