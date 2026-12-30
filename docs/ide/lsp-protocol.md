# Loctree language server protocol

Run `loctree-lsp --capabilities` to print the default `initialize` result as
JSON. When the editor starts the server, use the capabilities in the actual
response. They depend on the client's initialization options.

## Server capabilities

| Feature | Behavior |
| --- | --- |
| Document synchronization | Open and close events, incremental changes, and saves with the full text |
| Diagnostics | The server sends `textDocument/publishDiagnostics`. Clients do not need to poll. |
| Hover | On the first line of a file or a line with an export, Loctree can show importer and test counts. It returns `null` for other positions or when the snapshot has no data for that file. |
| Code actions | Request `textDocument/codeAction` for a range. Available actions depend on the file and diagnostics. |
| CodeLens | Set `initializationOptions.codeLens` to `true` to enable `textDocument/codeLens` and `codeLens/resolve`. |

Use a language-specific server for Go to Definition, Find References and
type information. Loctree does not advertise definition or reference
providers. Its execute-command list is empty.

## Initialization options

This example enables CodeLens, keeps high-confidence diagnostics and
changes the severity of unused exports. Send it as part of the
`initialize` request parameters.

```json
{
  "initializationOptions": {
    "codeLens": true,
    "loctree": {
      "diagnostics": {
        "highConfidenceOnly": true,
        "severity": { "dead-export": "hint" }
      }
    }
  }
}
```

By default CodeLens is off, `highConfidenceOnly` is on and each rule uses
its own severity. Overrides accept `error`, `warning`, `information` (or
`info`) and `hint`. To configure file watching, use
`initializationOptions.loctree.watcher` with `enabled`, `debounceMs`,
`includePatterns` or `excludePatterns`. Restart the server to apply changes.

Workspace startup, watcher refresh and graph requests during refresh use the
same scan acquisition as CLI and MCP. Requests queued before a scan starts can
share its graph. If files change during the scan, LSP logs a warning and uses
the graph for eligible requests only. A transient context pack is returned as
a single page without a saved atlas. The workspace keeps its previously
committed graph for ordinary background editor work. Restart language servers
from earlier versions after upgrading because both versions share the checkout
lock file.

## Loctree requests

Editors can use the following [custom requests](../../loctree-lsp/src/lib.rs)
in addition to standard LSP methods.

| Task | Requests |
| --- | --- |
| Check or refresh the workspace | `loctree/status`, `loctree/workspaces`, `loctree/refresh` |
| Inspect dependencies and changes | `loctree/impact`, `loctree/slice`, `loctree/diff`, `loctree/health` |
| Search code | `loctree/find`, `loctree/follow`, `loctree/body`, `loctree/astQuery` |
| Get context | `loctree/contextAtlas`, `loctree/symbolContext`, `loctree/contextPack`, `loctree/semantic`, `loctree/aicx` |

For `loctree/find` in literal mode, inspect
`literal_trust.absence_trustworthy_for_scanned` and
`literal_matches.universe.exclusions`. The coverage describes the language
server's indexed text. Binary and private paths can be intentionally omitted.
A read or UTF-8 decoding failure makes a zero unreliable.

See [server setup](../integrations/lsp-server.md) for startup options and editor guides.
