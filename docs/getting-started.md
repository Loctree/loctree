# Your first scan

[Install Loctree](installation.md), open a terminal in your project root and run

```sh
loct --version
loct scan
loct repo-view
loct tree
```

Check that the overview shows your project and the languages you expect.
Pick a source file from the tree. For example, in the Loctree repository run

```sh
loct slice loctree-rs/src/git.rs
loct impact loctree-rs/src/git.rs
```

The slice shows dependencies and consumers. Impact helps identify callers
to inspect before making a change. Use a relative path from your own tree
if you are working in another repository.

For a symbol, compare `loct find --discover Config` with `loct occurrences Config`.
The first command looks for symbols and related matches. The second looks
for the identifier in indexed text. Check the reported scope if a result
is empty. Run `loct doctor` to investigate snapshot problems.

Next, see [choosing a query](COMMAND_ROUTING.md) and [CLI commands](cli/commands.md).
