# macOS

See the [installation guide](../../docs/installation.md) for Homebrew and npm instructions. To check a locally built release for non-system library dependencies, run the following command at the workspace root.

```sh
make smoke-release-macos-arm64 SMOKE_BIN_DIR=/path/to/staged/bin
```
