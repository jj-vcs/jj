A whitespace-only line now ends the trailer group, whether it comes before the
trailers or between two of them, so `foo: bar\n \nbaz: qux` only parses
`baz: qux` as a trailer: the blank line between them stops the search. A line
holding only spaces, tabs, or carriage returns counts as blank, but a form
feed doesn't, like in `git interpret-trailers`. A continuation line indented
with a tab is now part of the previous trailer's value, like one indented with
a space. [#10778](https://github.com/jj-vcs/jj/issues/10778)
