Several template functions now fail fast on evaluation errors. For example, in
`label(labels, content)`, `content` is no longer labeled if evaluation fails.
In `hyperlink(url, text, fallback)`, errors in `fallback` are now reported
even when the hyperlink would be displayed. In
`replace(pattern, content, replacement)`, evaluation errors now cause the
whole function to fail.
