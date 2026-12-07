Whitespace-only lines (spaces, tabs, or carriage returns, but not form feeds,
like in `git interpret-trailers`) now end the trailer group. A tab-indented
line now continues the previous trailer's value like a space-indented one. An
indented line before the first trailer is now treated as a non-trailer line,
so the paragraph is no longer parsed as a trailer block.
[#10778](https://github.com/jj-vcs/jj/issues/10778)
