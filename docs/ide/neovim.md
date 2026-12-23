# Neovim

The [sample configuration](../../editors/nvim/loctree.lua) starts
`loctree-lsp` through `nvim-lspconfig`. It uses the `lspconfig.configs`
API. If your setup uses a different API, configure the
[server command](../integrations/lsp-server.md) directly in your LSP client.

## Load the sample

Make `loctree-lsp` and `loct` available on `PATH`. After loading
`nvim-lspconfig`, source the sample from your `init.lua`. Replace the
example path with your checkout location.

```lua
dofile("/path/to/loctree/editors/nvim/loctree.lua")
```

To select a specific server, set `vim.g.loctree_lsp_path` to its absolute
path before calling `dofile`. Run `:LoctreeRuntime` to see which binary
the sample selected.

Open a TypeScript, TSX, JavaScript, JSX, Rust, Python or Go file in a
project with a `.git` or `.loctree` root marker.

## Key bindings

| Key | Action |
| --- | --- |
| `K` | Request hover information. Try the first line of a file to see its importer counts. |
| `<leader>ca` | Request code actions for the current position. |
| `<leader>lr` | Run `loct`. |
| `<leader>lh` | Run `loct health`. |
| `<leader>li` | Run `loct impact` for the current file. |

The last three mappings run shell commands in Neovim's working directory.
Use the project root as the working directory. The sample checks server
capabilities before mapping `gd` and `gr`. Loctree does not advertise
definition or reference support, so those bindings depend on your other
language servers or editor configuration.
