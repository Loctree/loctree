# Querying analysis data

Run `loct scan` from the project root. Quote the filter so the shell passes
it to Loctree as a single argument.

```sh
loct '. | keys'
loct '.metadata'
loct '.files | length'
loct '.edges | length'
```

By default the filter reads the structural snapshot. To count unused exports
in the findings artifact, select it explicitly.

```sh
loct '.dead_parrots | length' --artifact findings
```

Use `loct help jq` to see the filter syntax supported by your installed build.
If a field is missing, inspect the keys of the selected artifact before
interpreting the result as an empty collection.
