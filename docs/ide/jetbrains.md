# JetBrains plugin

The Loctree plugin requires an IDE with the native
`com.intellij.modules.lsp` module and a platform build of at least
`252.1`. See the [plugin descriptor](../../editors/jetbrains/src/main/resources/META-INF/plugin.xml)
and [build settings](../../editors/jetbrains/gradle.properties).

## Build and install

Run these commands from the Loctree repository.

```sh
cd editors/jetbrains
./gradlew test buildPlugin
```

In **Settings > Plugins**, choose **Install Plugin from Disk** and select
the ZIP from `editors/jetbrains/build/distributions/`.

## Select a server

Under **Settings > Tools > Loctree**, set **Loctree-LSP Path** to the
[server executable](../integrations/lsp-server.md) to use a specific build.
Without an override, the plugin checks for a bundled binary and a cached
copy before trying a download, local installation directories and `PATH`.
Automatic downloads are enabled by default and can be disabled in the
same settings panel.

Open the project root and use the Loctree tool window to inspect findings.
For Go to Definition and Find References, use the IDE's language support.
