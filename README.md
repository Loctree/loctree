# Loctree

Loctree maps imports, definitions and references in a codebase. Developers
and coding assistants can use it to find the callers of a function, see what
depends on a file and decide which tests to run before a change.

## Which files import this module?

Try this in a checkout of Loctree with `loct` on your PATH. The sample
TypeScript project has a greeting module and a separate date utility.

```sh
cd loctree-rs/tests/fixtures/simple_ts
loct scan
loct impact src/utils/greeting.ts
```

The first lines of the impact report in Loctree 0.17.3 show the importer.

```text
Impact analysis for: src/utils/greeting.ts

Direct consumers (1 files):
  src/index.ts (import)
```

Open [the entry point](loctree-rs/tests/fixtures/simple_ts/src/index.ts)
to see how it calls `greet`. Run `loct slice src/index.ts` in the same
directory to see both utilities that the entry point imports.

## Install

Choose one package manager. Both options install the CLI, MCP server and
language server.

**Homebrew**

If you use the old `loctree/tools` tap, run `brew untap loctree/tools` before
installing from the current tap.

```sh
brew install loctree/tap/loct
```

**npm**

```sh
npm install -g @loctree/loctree
```

<details>
<summary>Switching from another npm package or seeing EEXIST?</summary>

The packages `loctree`, `@loctree/loct` and `@loctree/loctree` install the
same commands. npm checks who owns those commands before a package's `preinstall` hook runs.
Use `npm ls -g --depth=0` to identify your installed package. If you have
`loctree`, run `npm uninstall -g loctree`. If you have `@loctree/loct`, run
`npm uninstall -g @loctree/loct`. Then run `npm install -g @loctree/loctree`.
If you already use `@loctree/loctree`, reinstall it directly. Avoid
`--force` or deleting executables managed by Cargo or Homebrew.

</details>

To explore your own project, run `loct --version`, change to the project
root and run `loct scan` followed by `loct repo-view`.

## Documentation

- [Installation and upgrades](docs/installation.md) and [your first scan](docs/getting-started.md)
- [Command reference](docs/cli/commands.md) and [CLI options](docs/cli/options.md)
- [Coding assistants over MCP](docs/integrations/mcp-server.md) and [editors over LSP](docs/integrations/lsp-server.md)
- [Changelog](CHANGELOG.md) and [security policy](SECURITY.md)

## Build from source

The CLI, syntax parser, servers and `report-leptos` renderer share a Rust
workspace. Cargo resolves these components through local path dependencies.
Run these commands from the repository root.

```sh
cargo build --locked --release --workspace
cargo test --locked --workspace
```

To try the npm wrapper with your local binaries, run
[`distribution/npm/install-local.sh`](distribution/npm/install-local.sh)
with `--native-bin-dir target/release --dry-run` from the repository root.
Remove `--dry-run` to install globally. Use `--legacy-names` only if you
want to uninstall a previous wrapper that owns the same commands.

See [CONTRIBUTING.md](CONTRIBUTING.md) to contribute. Loctree is licensed
under [BUSL-1.1](LICENSE). See [NOTICE.md](NOTICE.md) for attribution.
