# Choosing CLI options

Use `loct --version` to identify the installed build and `loct --help-full`
to see the available commands. Options vary by command. Run `loct find --help`
or `loct dead --help` for the relevant list.

## Search scope

```sh
loct find Config --file src/config.rs
loct find Config --paths-only
loct find Config --count-only
loct find --discover Config
```

Replace the example path and identifier with ones from your project. The
default search respects identifier boundaries. Counts refer to occurrences,
so multiple matches on one line contribute separately. Discovery includes
related symbol matches.

## Unused exports

```sh
loct dead --confidence high
loct dead --with-tests
loct dead --full
```

The confidence filter narrows the findings. Include tests to examine test
files and use `--full` to remove the default result limit.

See [query mode](../02_query_mode.md) for filters over snapshot data.
