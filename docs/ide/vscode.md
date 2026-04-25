# VSCode Extension

> **Part of [Loctree](https://github.com/Loctree/loctree)**
> The LSP server and editor integrations ship with the development repository.
> Install the free CLI with `cargo install --locked loctree`, then upgrade to suite for IDE features.

The Loctree VSCode extension provides real-time dead code detection, circular import warnings, and code navigation powered by the Loctree language server.

## Installation

### From the development repository

```bash
cd loctree/editors/vscode
npm install
npm run compile
```

Then in VSCode: `F1` → "Developer: Install Extension from Location" → select `editors/vscode`

### VSIX (Recommended for forks like Cursor/Windsurf)

```bash
cd loctree/editors/vscode
LOCTREE_LSP_PATH=/path/to/suite-language-server npm run package
```

### From Marketplace (Coming Soon)

```
ext install libraxis.loctree
```

## Features

### Diagnostics

The extension shows warnings directly in your editor:

| Diagnostic | Severity | Description |
|------------|----------|-------------|
| Dead Export | Warning | Export has 0 imports across codebase |
| Circular Import | Warning | File is part of an import cycle |
| Twin Symbol | Information | Symbol exported from multiple files |

### Hover Information

Hover over any export to see:
- Import count across the codebase
- Top consumer files
- Export location details

### Go to Definition

`F12` or `Ctrl+Click` on imports to jump to:
- Original export location
- Re-export chain resolution
- Cross-language definitions (TS → Rust for Tauri)

### Code Actions

`Ctrl+.` on diagnostics to access quick fixes:
- **Remove unused export** - Delete the export keyword
- **Add to .loctignore** - Suppress this warning
- **Show in HTML report** - Open detailed analysis

## Configuration

In VSCode settings (`Ctrl+,`):

```json
{
  "loctree.serverPath": "/custom/path/to/suite-language-server",
  "loctree.autoRefresh": false,
  "loctree.trace.server": "verbose"
}
```

| Setting | Default | Description |
|---------|---------|-------------|
| `serverPath` | auto-detect | Path to the Loctree language server binary |
| `autoRefresh` | `false` | Re-scan on file save |
| `autoDownload` | `true` | Download the Loctree language server if missing |
| `downloadBaseUrl` | (empty) | Override repo URL for downloads |
| `downloadTag` | `latest` | Release tag for downloads |
| `trace.server` | `off` | LSP message logging |

## Status Bar

The status bar shows loctree status:

- 🌳 **Loctree: healthy** - No issues detected
- 🌳 **Loctree: 5 dead** - Number of dead exports
- 🌳 **Loctree: loading** - Scanning in progress

Click to open the Output panel for details.

## Commands

Open command palette (`F1`) and search for "Loctree":

| Command | Description |
|---------|-------------|
| `Loctree: Refresh` | Re-run `loct` and update diagnostics |
| `Loctree: Open Report` | Open HTML report in browser |
| `Loctree: Show Health` | Display health score summary |

## Requirements

- [Loctree](https://github.com/Loctree/loctree) with the language server binary
- Loctree CLI installed (`cargo install --locked loctree`)
- Run `loct` once in the project root (writes snapshot to cache; set `LOCT_CACHE_DIR=.loctree` for repo-local artifacts)

## Troubleshooting

### No diagnostics appearing

1. Check Output panel → "Loctree" for errors
2. Ensure a snapshot exists (run `loct` once)
3. Run `loct` in project root

### Server not starting

```bash
# Check if your language server binary is in PATH
which <suite-language-server-binary>

# Or set custom path in settings
"loctree.serverPath": "/path/to/suite-language-server"
```

### Stale diagnostics

Click status bar → "Loctree: Refresh" or run `loct` in terminal.

---

𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents ⓒ 2025-2026 Loctree Team
