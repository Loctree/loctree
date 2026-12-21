/*
 * One-click runtime repair. Resolution and downloads run off the EDT.
 */

package io.loct.intellij.actions

import com.intellij.openapi.actionSystem.AnActionEvent
import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.fileChooser.FileChooser
import com.intellij.openapi.fileChooser.FileChooserDescriptor
import com.intellij.openapi.fileEditor.FileEditorManager
import com.intellij.openapi.progress.ProgressIndicator
import com.intellij.openapi.progress.ProgressManager
import com.intellij.openapi.progress.Task
import com.intellij.openapi.project.Project
import com.intellij.openapi.vfs.LocalFileSystem
import com.intellij.platform.lsp.api.LspServerManager
import io.loct.intellij.binary.BinaryResolver
import io.loct.intellij.binary.ResolvedRuntime
import io.loct.intellij.lsp.LoctreeLspServerDescriptor
import io.loct.intellij.lsp.LoctreeLspServerSupportProvider
import io.loct.intellij.settings.LoctreeSettingsState
import io.loct.intellij.statusbar.LoctreeStatusService
import io.loct.intellij.util.LoctreeNotifier
import java.nio.file.Paths

class LoctreeDownloadRepairAction : LoctreeProjectAction() {
    override fun perform(project: Project, e: AnActionEvent) {
        ProgressManager.getInstance().run(object : Task.Backgroundable(project, "Repair Loctree runtime", false) {
            override fun run(indicator: ProgressIndicator) {
                val resolved = BinaryResolver().resolve()
                LoctreeStatusService.getInstance(project).updateRuntime(resolved)
                LoctreeNotifier.info(project, resolved.warning ?: "Loctree runtime: ${resolved.identity}")
            }
        })
    }
}

class LoctreeChooseBinaryAction : LoctreeProjectAction() {
    override fun perform(project: Project, e: AnActionEvent) {
        val descriptor = FileChooserDescriptor(true, false, false, false, false, false)
        val chosen = FileChooser.chooseFile(descriptor, project, null) ?: return
        val path = chosen.path
        ProgressManager.getInstance().run(object : Task.Backgroundable(project, "Check Loctree binary", false) {
            override fun run(indicator: ProgressIndicator) {
                LoctreeSettingsState.getInstance().serverPath = path
                val resolved = BinaryResolver().resolve()
                LoctreeStatusService.getInstance(project).updateRuntime(resolved)
            }
        })
    }
}

class LoctreeRestartLspAction : LoctreeProjectAction() {
    override fun perform(project: Project, e: AnActionEvent) {
        ProgressManager.getInstance().run(object : Task.Backgroundable(project, "Restart Loctree", false) {
            override fun run(indicator: ProgressIndicator) {
                val service = LoctreeStatusService.getInstance(project)
                if (!service.shouldRestartServer()) {
                    LoctreeNotifier.warn(project, "Loctree stopped restarting after repeated crashes")
                    return
                }
                val resolved = BinaryResolver().resolve()
                ApplicationManager.getApplication().invokeLater {
                    if (!project.isDisposed) {
                        restartLoctreeServer(project, LspServerManager.getInstance(project), resolved)
                    }
                }
            }
        })
    }
}

internal fun restartLoctreeServer(project: Project, manager: LspServerManager, resolved: ResolvedRuntime) {
    val provider = LoctreeLspServerSupportProvider::class.java
    val replacement = LoctreeLspServerDescriptor(project, resolved)
    manager.stopServers(provider)
    manager.ensureServerStarted(provider, replacement)
}

class LoctreeOpenLogAction : LoctreeProjectAction() {
    override fun perform(project: Project, e: AnActionEvent) {
        val log = Paths.get(
            com.intellij.openapi.application.PathManager.getLogPath(),
            "idea.log",
        ).toFile()
        val virtual = LocalFileSystem.getInstance().refreshAndFindFileByIoFile(log) ?: run {
            LoctreeNotifier.warn(project, "Loctree log was not found at ${log.path}")
            return
        }
        FileEditorManager.getInstance(project).openFile(virtual, true)
    }
}
