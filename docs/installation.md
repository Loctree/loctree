# Installation

For Loctree 0.17.4, choose one of the prebuilt packages below. Each includes
the CLI, the MCP server and the language server. You only need Rust if you
[build from source](#building-from-source) or use Cargo.

## Pick a path

| Package | Platforms |
| --- | --- |
| [Signed bundle](#curl-install-recommended) | macOS on Apple silicon or Intel, Linux x86-64 |
| [Windows release archive](https://github.com/Loctree/loctree-release/releases/tag/v0.17.4) | Windows x86-64 |
| [npm](#npm) | macOS on Apple silicon or Intel, Linux x86-64 with glibc, Windows x86-64 |
| [Homebrew](#homebrew) | macOS on Apple silicon or Intel, Linux x86-64 with glibc |

## curl install (recommended)

```bash
curl -fsSL https://loct.io/install.sh | bash
```

The installer checks the SHA-256 checksum and the GPG signature.
On a Mac without `gpg`, it checks the checksum and requires a valid Apple
Developer ID signature from the Loctree team on every program instead.
On Linux, install `gpg` first (for example `sudo apt-get install gnupg`).
If a check fails, nothing is installed.

It writes binaries to `~/.local/bin`. Add that directory to your `PATH`.
Set `INSTALL_DIR` to choose another location or `LOCTREE_VERSION` to select
a release in the environment where Bash runs the script.

The [0.17.4 release](https://loctree.com/releases/0.17.4/manifest.json)
includes `loct`, `loctree`, `loctree-mcp` and `loctree-lsp`. Archives for
Apple silicon, Linux x86-64 with glibc and Windows also include `aicx` and
`aicx-mcp` 0.17.6. The Intel Mac and `x86_64-unknown-linux-musl-core` archives
contain only the four Loctree binaries.

## npm

```bash
npm install -g @loctree/loctree
```

Keep optional dependencies enabled. The [npm package](https://www.npmjs.com/package/@loctree/loctree)
uses them to select the binaries for your platform.

### Switching npm wrapper names

Run `npm ls -g --depth=0` to identify the installed wrapper. If you have
`loctree`, run `npm uninstall -g loctree`. If you have `@loctree/loct`, run
`npm uninstall -g @loctree/loct`. Then run `npm install -g @loctree/loctree`.
Removing the previous wrapper first prevents conflicts over command names.

## Homebrew

```bash
brew install loctree/tap/loct
```

The [loct formula](https://github.com/Loctree/homebrew-tap/blob/main/Formula/loct.rb)
includes both servers. If you only need one server, install
`loctree/tap/loct-mcp` or `loctree/tap/loct-lsp` instead.

## Cargo

The [loctree crate](https://crates.io/crates/loctree) has a separate
release schedule. Version 0.15.2 provides the CLI and Rust library.
To compile that version, install Rust 1.93 or later and the Protocol
Buffers compiler (`protoc`).

| Goal | Command |
| --- | --- |
| Install the CLI | `cargo install --locked --version 0.15.2 loctree` |
| Add the library to a Rust project | `cargo add loctree@0.15.2` |

## Building from source

Install Rust 1.93 or later and the Protocol Buffers compiler (`protoc`).
From the repository root, build the workspace and check the CLI version.

```bash
cargo build --locked --workspace
target/debug/loct --version
```

## Which binary do I use?

| Binary | Purpose |
| --- | --- |
| `loct` or `loctree` | Scan a project, inspect dependencies and generate reports. Use `loct` for new scripts. The older `loctree` name runs the same CLI. |
| `loctree-mcp` | Query the project from an MCP client. |
| `loctree-lsp` | Get structural diagnostics in an editor. |
| `aicx` | Search session history. |
| `aicx-mcp` | Query AICX from an MCP client. |

Check the versions after installing a prebuilt package.

```bash
loct --version
loctree --version
loctree-mcp --version
loctree-lsp --version
```

## C-Family Deep-Mode (Opt-In)

For SCIP support, build with `deep-index`. On macOS, add
`deep-index-macos` to enable IndexStore integration as well.

```bash
cargo build --locked --release -p loctree --features deep-index,deep-index-macos
```

## MCP server setup

With `loctree-mcp` on your `PATH`, add this entry to a client that uses
`mcpServers` configuration.

```json
{
  "mcpServers": {
    "loctree": {
      "command": "loctree-mcp",
      "args": []
    }
  }
}
```

Run `tools/list` in your client to verify the connection. In 0.17.4 the
server exposes [12 tools](./integrations/mcp-server.md#tool-surface).

## LSP server setup

`loctree-lsp` communicates over standard input and output. See the setup
guide for your editor.

- [VS Code](./ide/vscode.md)
- [Neovim](./ide/neovim.md)
- [Generic LSP protocol notes](./ide/lsp-protocol.md)

## License Notice

See the [license](../LICENSE) for terms and conditions.
