`truncate_end()` and `truncate_start()` no longer return text wider than the
requested width when the text contains an emoji presentation sequence (e.g.,
`❤️`, i.e., a base character followed by U+FE0F). Such grapheme clusters are
now measured as a whole and are not split apart.
[#10790](https://github.com/jj-vcs/jj/issues/10790)
