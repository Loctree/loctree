/*
 * Tracks and broadcasts the Loctree status-bar state for a project.
 *
 * States mirror the VS Code status bar plus the verified-download stage:
 * disconnected, downloading, running, healthy, error.
 *
 * 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents ⓒ 2025-2026 Vetcoders
 */

package io.loct.intellij.statusbar

import com.intellij.openapi.components.Service
import com.intellij.openapi.components.service
import com.intellij.openapi.project.Project
import com.intellij.openapi.wm.WindowManager
import io.loct.intellij.binary.BinaryResolver
import io.loct.intellij.binary.ResolvedRuntime
import io.loct.intellij.lsp.LspProcessSupervisor

enum class LoctreeStatus {
    DISCONNECTED,
    DOWNLOADING,
    RUNNING,
    HEALTHY,
    ERROR,
    READY,
    INDEXING,
    STALE,
    SERVER_NOT_FOUND,
    CHECKSUM_FAILED,
    CRASHED,
    TOO_OLD,
}

@Service(Service.Level.PROJECT)
class LoctreeStatusService(private val project: Project) {

    @Volatile
    var status: LoctreeStatus = LoctreeStatus.DISCONNECTED
        private set

    @Volatile
    var runtime: ResolvedRuntime? = null
        private set

    fun updateRuntime(resolved: ResolvedRuntime) {
        runtime = resolved
        status = classify(resolved)
        WindowManager.getInstance().getStatusBar(project)
            ?.updateWidget(LoctreeStatusBarWidgetFactory.ID)
    }

    fun noteCrash(stderrTail: String) {
        supervisor.noteEarlyExit(stderrTail)
        status = LoctreeStatus.CRASHED
        WindowManager.getInstance().getStatusBar(project)
            ?.updateWidget(LoctreeStatusBarWidgetFactory.ID)
    }

    fun shouldRestartServer(): Boolean = supervisor.shouldRestart()

    private val supervisor = LspProcessSupervisor()

    fun update(newStatus: LoctreeStatus) {
        status = newStatus
        WindowManager.getInstance().getStatusBar(project)
            ?.updateWidget(LoctreeStatusBarWidgetFactory.ID)
    }

    companion object {
        fun getInstance(project: Project): LoctreeStatusService = project.service()

        fun classify(resolved: ResolvedRuntime): LoctreeStatus {
            val warning = resolved.warning.orEmpty()
            val bare = !resolved.command.contains("/") && !resolved.command.contains("\\")
            return when {
                resolved.outdated -> LoctreeStatus.TOO_OLD
                warning.contains("checksum", ignoreCase = true) ||
                    warning.contains("sha256", ignoreCase = true) ||
                    warning.contains("sha-256", ignoreCase = true) -> LoctreeStatus.CHECKSUM_FAILED
                warning.contains("crash", ignoreCase = true) -> LoctreeStatus.CRASHED
                bare || warning.contains(BinaryResolver.RUNTIME_MISSING_WARNING) ->
                    LoctreeStatus.SERVER_NOT_FOUND
                warning.contains("stale", ignoreCase = true) -> LoctreeStatus.STALE
                else -> LoctreeStatus.READY
            }
        }
    }
}
