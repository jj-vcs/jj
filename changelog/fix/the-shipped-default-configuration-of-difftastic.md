The shipped default configuration of difftastic now invokes `difft` file by
file since difftastic does not detect moved files. A downside of this is that
difftastic cannot compute diffs in parallel now.
