`jj diff`, `jj status`, and other commands now show a file deleted in a merge
commit if one of the parents had already renamed it. Previously, the deletion
was omitted when the renamed file wasn't changed in the merge commit.
