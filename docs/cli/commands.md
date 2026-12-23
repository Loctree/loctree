# Loctree CLI commands

Run `loct --help-full` for the commands in your installed build. Use
`loct <command> --help` for its arguments, filters and supported output formats.

## Explore a repository

```sh
loct scan
loct repo-view
loct tree
loct info
```

Start in the repository root. Scan builds the snapshot. The overview and tree
show where to look, and info identifies the snapshot being queried.

## Investigate a change

Substitute your own symbol, directory and file paths.

```sh
loct find --discover Config
loct occurrences Config
loct focus src/
loct slice src/config.rs
loct impact src/config.rs
loct diff --since HEAD
```

Check the scope of each answer. A text occurrence may be a comment, while
a structural consumer depends on a relationship the analyzer can resolve.

## Review findings

```sh
loct findings
loct cycles
loct dead
loct twins
loct doctor
```

Inspect the files behind each finding before editing. For example, a plugin
entry point can be called at runtime without appearing in the import graph.
Use [options](options.md) to narrow a query and
[query mode](../02_query_mode.md) to inspect snapshot data.
