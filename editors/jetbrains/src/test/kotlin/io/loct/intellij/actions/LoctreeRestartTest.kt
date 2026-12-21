package io.loct.intellij.actions

import com.intellij.platform.lsp.api.LspServerManager
import com.intellij.testFramework.fixtures.BasePlatformTestCase
import io.loct.intellij.binary.ResolutionSource
import io.loct.intellij.binary.ResolvedRuntime
import io.loct.intellij.lsp.LoctreeLspServerDescriptor
import io.loct.intellij.lsp.LoctreeLspServerSupportProvider
import java.lang.reflect.Proxy

class LoctreeRestartTest : BasePlatformTestCase() {
    fun testStopsProviderBeforeLaunchingSelectedBinary() {
        val calls = mutableListOf<String>()
        lateinit var replacement: LoctreeLspServerDescriptor
        val manager = Proxy.newProxyInstance(
            javaClass.classLoader, arrayOf(LspServerManager::class.java),
        ) { _, method, args ->
            assertEquals(LoctreeLspServerSupportProvider::class.java, args[0])
            calls.add(method.name)
            if (method.name == "ensureServerStarted") {
                replacement = args[1] as LoctreeLspServerDescriptor
            }
            null
        } as LspServerManager
        val selected = ResolvedRuntime("/chosen runtime/loctree-lsp", ResolutionSource.CONFIGURED, "test")
        restartLoctreeServer(project, manager, selected)

        assertEquals(listOf("stopServers", "ensureServerStarted"), calls)
        val command = replacement.createCommandLine()
        assertEquals(selected.command, command.exePath)
        assertEquals(listOf("--root", project.basePath), command.parametersList.list)
        assertEquals(project.basePath, command.workDirectory?.path)
    }
}
