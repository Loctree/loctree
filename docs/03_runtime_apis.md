# Runtime entry points and unused exports

A runtime can call an exported function without a source file importing it.
For example, Node.js can load the `resolve` and `load` hooks of a module loader.
Review how a module is registered before deleting an export with no importers.

Try the [loader fixture](../tools/fixtures/nodejs-loader/README.md) from the
repository root.

```sh
loct dead tools/fixtures/nodejs-loader
loct dead --help
```

Compare the findings with the hooks in `loader.mjs`. A finding is a candidate
for review. Static analysis cannot observe every runtime registration.
