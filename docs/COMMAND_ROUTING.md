# Choosing a query

Start at the repository root with `loct scan`. Replace the example names with
paths or identifiers in your project.

| Question | Command |
| --- | --- |
| Where is a symbol defined? | `loct find --discover Config` |
| Which indexed files mention the identifier? | `loct occurrences Config` |
| What does a file import and who uses it? | `loct slice src/config.rs` |
| Which files might a change affect? | `loct impact src/config.rs` |
| What depends on a directory? | `loct focus src/` |
| Who last changed a line? | `git blame src/config.rs` |

Check the resolved path and coverage before interpreting an empty result.
For arbitrary strings in ignored files or generated output, inspect the files
directly. See [CLI commands](cli/commands.md) for additional queries.
