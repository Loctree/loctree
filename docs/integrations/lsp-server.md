# Run the Loctree language server

`loctree-lsp` reads a project snapshot and sends diagnostics to your editor.
It can show how many files import the current file when you hover over
its first line or an export. Keep your language-specific server enabled
for definitions, references and types.

## Start with a project snapshot

Use the [installation guide](../installation.md) to set up Loctree.
To build the server from this repository, run
`cargo build --release -p loctree-lsp` and point your editor at
`target/release/loctree-lsp`.

With both binaries on your path, run these checks from the project root.

```sh
loctree-lsp --version
loctree-lsp --capabilities
loct scan
loct snapshot-path
```

The last command shows where Loctree published the snapshot. If results
are missing, check that the editor opened the same project root.

## Connect an editor

Follow the setup guide for [VS Code](../ide/vscode.md),
[JetBrains](../ide/jetbrains.md) or [Neovim](../ide/neovim.md).

For another LSP client, configure it to launch `loctree-lsp --stdio`.
The server uses standard input and output and waits for the client to
initialize it. By default the client supplies the workspace root. Passing
`--root DIR` overrides that choice. Add `--debug` for debug logging.

See [protocol and initialization options](../ide/lsp-protocol.md)
for diagnostic severity, CodeLens and custom requests.
