# Node.js loader fixture

This fixture tests how unused-export analysis handles callbacks invoked by a
runtime. The loader hooks live in `loader.mjs` and test callbacks in
`test-runner.test.js`. Inspect the fixture without running the callbacks.

```sh
# From the repository root
loct dead tools/fixtures/nodejs-loader
loct dead --with-tests tools/fixtures/nodejs-loader
```

Compare the two lists. Test inclusion changes which files are considered.
Check whether any reported exports are registered as runtime hooks before
treating them as unused.
