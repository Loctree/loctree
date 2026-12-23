# Loctree for VS Code

[![VS Code Marketplace](https://img.shields.io/visual-studio-marketplace/v/libraxis.loctree?label=VS%20Code%20Marketplace&color=c99a3b)](https://marketplace.visualstudio.com/items?itemName=libraxis.loctree)
[![Open VSX](https://img.shields.io/open-vsx/v/libraxis/loctree?label=Open%20VSX&color=3d7a72)](https://open-vsx.org/extension/libraxis/loctree)
![License](https://img.shields.io/badge/license-MIT%20wrapper%20%C2%B7%20BUSL--1.1%20engine-b86a5c)

One-shot full repository context for AI agents, powered by
[loctree](https://loct.io). The main surface is the **Loctree Context panel**:
one query box in your sidebar that answers literal occurrences, symbol bodies,
context packs, and blast-radius navigation directly from a pre-built structural
snapshot — no grepping, no re-reading the repo, no waiting on an LSP index.
Works in VS Code, Cursor, Windsurf, and other VS Code-compatible editors.

## Install

To install the extension from source, start at the repository root.
Use Node.js and npm for the extension. The packager also needs a
`loctree-lsp` binary for your platform. It can build one with Cargo or
use the executable you specify in `LOCTREE_LSP_PATH`.

```bash
cd editors/vscode
npm ci
npm run package
```

In VS Code, choose **Extensions → Install from VSIX…** and select the
generated `.vsix` file. Alternatively, run `code --install-extension`
with the file path. The VSIX includes the server binary, so install it
on a machine with the same operating system and CPU architecture.

## Features

- **Loctree Context panel**: Literal / Find / Body / Impact / Slice / Context Pack
  in one editor-native query surface. This is the main surface.
- **Literal Occurrence Search**: exact identifier-boundary occurrences across the
  codebase (`loct occurrences` / `find --literal`) — grep-precise, no fuzzy noise,
  presented as a navigable list with file, line, and occurrence kind.
- **Symbol Body**: pull the bounded source body of a function/method/symbol
  (`loct body`) into a syntax-highlighted preview, without grepping.
- **Context Pack**: bounded repository context cards for agent work, paginated from
  the LSP instead of pasted from stale files.
- **Findings Explorer**: secondary signal with grouped findings — Dead Exports,
  Circular Imports, Twins, and Hotspots.
- **Blast-radius Navigation**: analyze change impact, find consumers/importers, and
  show a file slice (dependencies + consumers).
- **Code Actions**: loctree-specific quick fixes on diagnostics — cycle and
  dead-export fixes, plus "Open Context Atlas card".
- **Hover**: Loctree can show importer and test counts. Use your language
  server for Go to Definition and Find References.
- **Rich Status Bar**: a Context entry point with stale-snapshot and findings signal
  telemetry. Click it to run a Context Query.

All data comes live from the `loctree-lsp` server (which loads the snapshot from
loctree's cache) — the extension does not depend on files in your workspace.

## Requirements

The extension uses the bundled `loctree-lsp` by default. To prepare a
snapshot with the CLI, follow these steps.

1. Install the `loct` CLI (prebuilt binary — no Rust toolchain required):
   ```bash
   # Signed bundle
   curl -fsSL https://loct.io/install.sh | bash

   # Or via npm
   npm install -g @loctree/loctree

   # Or via Homebrew
   brew install loctree/tap/loct
   ```
   Smoke-test: `loct --version`.

2. Scan your project:
   ```bash
   cd your-project
   loct scan
   ```
   Artifacts land in your OS cache dir by default (override via `LOCT_CACHE_DIR`).

When you open a project with a `.loctree/` directory or cached snapshot,
the extension starts the server automatically. Otherwise, run
**Loctree: Initialize/Scan** or enable `loctree.autoScanOnStartup`.

The runtime resolver uses: configured path → bundled binary → verified cache /
download → `~/.local/bin/loctree-lsp` → `PATH`. Hovering the status entry shows
the exact executable path, its full `--version` build identity, and the resolver
source. If an older Cargo/Homebrew copy appears earlier on `PATH` than the
preferred `~/.local/bin` install, Loctree uses the preferred runtime and emits a
visible PATH-shadowing warning with both paths and identities.

## Usage

### Commands

| Command | What it does |
|---------|--------------|
| **Loctree: Initialize/Scan** | Start the LSP against the current workspace and load/build its snapshot |
| **Loctree: Search Literal Occurrences** | Exact identifier-boundary search; pick a result to jump to it |
| **Loctree: Show Symbol Body** | Open the bounded source body of a symbol |
| **Loctree: Focus Context Pill** | Main Context-King router: Literal / Find / Body / Impact / Slice / Context Pack |
| **Loctree: Copy Agent Context** | Copy the current context pack to the clipboard, ready to paste into an agent |
| **Loctree: Show Findings Health** | Secondary findings report (score, top risks, recommended actions) |
| **Loctree: Analyze Change Impact** | Blast radius — what breaks if you change a file |
| **Loctree: Find Consumers / Find Importers** | Files that depend on the target |
| **Loctree: Show File Slice** | A file's dependencies + consumers |
| **Loctree: Show Circular Imports** | Project cycles |
| **Loctree: Check Dead Exports** | Unused exports |
| **Loctree: Refresh Analysis** | Ask the server to re-read the snapshot |
| **Loctree: Open HTML Report** | Open the interactive report (if generated) |

`Search Literal Occurrences` and `Show Symbol Body` seed from the symbol under the
cursor and are available from the Command Palette.

### Status Bar

`$(type-hierarchy) Loctree Context` is the Context-King entry point. A history
glyph means the snapshot is stale relative to HEAD. Hover for findings telemetry;
click to focus the Context Pill.

### Settings

| Setting | Description | Default |
|---------|-------------|---------|
| `loctree.serverPath` | Path to loctree-lsp binary | (auto-detect) |
| `loctree.autoScanOnStartup` | Scan workspaces without a Loctree signal on startup | `false` |
| `loctree.showStatusBar` | Show status in status bar | `true` |
| `loctree.autoDownload` | Auto-download loctree-lsp | `true` |
| `loctree.downloadBaseUrl` | Override repo URL for downloads | (empty) |
| `loctree.downloadTag` | Release tag to download | (this extension's exact version tag) |
| `loctree.diagnostics.severity` | Override severity by rule code, e.g. `{"dead-export": "hint"}` | `{}` |
| `loctree.diagnostics.highConfidenceOnly` | Show only high-confidence diagnostics | `true` |
| `loctree.codeLens` | Show Loctree inline code lenses | `false` |

Reload the window to apply diagnostic changes. An explicit legacy
`loctree.diagnosticSeverity` still applies to `dead-export` until you set that
code in `loctree.diagnostics.severity`. Other codes retain their own defaults.

As of 0.16, the running language server queues analysis for saved documents
and combines pending refreshes. You can remove `loctree.autoRefresh` from
your settings. It no longer controls saves. Use `loctree.autoScanOnStartup`
to opt into scanning an uninitialized workspace when you open it.

## Supported Languages

TypeScript / JavaScript / TSX / JSX, Rust, Python, Go (literal search and body work
across loctree's full language coverage).

## Development

```bash
# from the repository root
make editors-vscode
```

Press `F5` to launch the Extension Development Host. The bundled `loctree-lsp`
binary (`bin/`) is a build artifact. The packager checks `LOCTREE_LSP_PATH`,
then the repository's release binary. If neither exists, it tries to build
the server with Cargo and finally looks on `PATH`. Packaging fails if it
cannot bundle a server.

## License

This extension is MIT-licensed; the Loctree language server it installs is
licensed under BUSL-1.1.

MIT — 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI
