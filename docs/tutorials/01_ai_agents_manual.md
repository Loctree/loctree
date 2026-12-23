# Using Loctree with a coding assistant

Start the assistant in the repository root. Ask it to identify the target
module, show its consumers and name the tests that exercise it.

## Gather context

```sh
loct scan
loct repo-view
loct context
```

Check that the reported root matches the checkout you intend to change.
For a narrower query, supply a project directory to `loct focus`.

## Verify a proposed change

For example, to investigate a configuration type, substitute your symbol
and file path in these commands.

```sh
loct find --discover Config
loct occurrences Config
loct slice src/config.rs
loct impact src/config.rs
```

Ask the assistant to separate definitions, imports and incidental text
matches. Read the actual call sites before changing a public interface.
If the analyzer cannot resolve a dependency, check manifests, build scripts
and runtime registration directly.

After editing, inspect the diff and run the project's tests. Include the
commands, results and any unverified consumers in the review.

See the [CLI guide](../cli/commands.md) and [MCP setup](../integrations/mcp-server.md).
