# VS Code extension

The Loctree extension shows diagnostics and lets you explore imports,
consumers and findings from the Command Palette.

## Build and install

With Node.js, npm and the Rust toolchain available, run these commands
from the repository root.

```sh
cargo build --release -p loctree-lsp
cd editors/vscode
npm ci
npm run package
```

Use **Extensions: Install from VSIX** in VS Code and select the generated
`.vsix` file. To package a different server binary, set `LOCTREE_LSP_PATH`
to its path before running `npm run package`.

## Start analysis

Open the project folder. If the extension finds neither a `.loctree`
directory nor a cached snapshot, run **Loctree: Initialize/Scan**.
Use **Loctree: Refresh Analysis** to update results, **Loctree: Find Consumers**
to inspect usage and **Loctree: Show Findings Health** to review findings.

## Settings

This example selects a local server, enables CodeLens and shows unused
exports as hints. Replace the server path with your own.

```json
{
  "loctree.serverPath": "/path/to/loctree-lsp",
  "loctree.codeLens": true,
  "loctree.diagnostics.severity": { "dead-export": "hint" }
}
```

| Setting | Default | Purpose |
| --- | --- | --- |
| `loctree.serverPath` | Empty | Use a specific server executable. |
| `loctree.autoScanOnStartup` | `false` | Scan even when the folder has no Loctree project data. |
| `loctree.showStatusBar` | `true` | Show the Loctree status bar item. |
| `loctree.autoDownload` | `true` | Allow the extension to download the server. |
| `loctree.downloadBaseUrl` | Empty | Override the download location. |
| `loctree.downloadTag` | Empty | Override the server release tag. |
| `loctree.diagnostics.highConfidenceOnly` | `true` | Limit diagnostics to high-confidence findings. |
| `loctree.diagnostics.severity` | `{}` | Override individual rule severities. |
| `loctree.codeLens` | `false` | Request inline information from the server. |

Reload the window to apply changes to server initialization options.
The deprecated `loctree.diagnosticSeverity` setting applies only when
explicitly set and there is no `dead-export` override.

See the [extension manifest](../../editors/vscode/package.json) for all
commands and [server capabilities](lsp-protocol.md) for hover and diagnostics.
