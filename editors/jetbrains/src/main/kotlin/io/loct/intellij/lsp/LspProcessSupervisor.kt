/*
 * Bounded restart budget for a loctree-lsp process that exits early.
 *
 * The IntelliJ LSP platform does not currently hand this plugin the
 * server's stderr or the process exit. noteEarlyExit is the hook for
 * that signal. Until the platform calls it, the widget stays on the
 * resolver's own state and this counter stays at zero.
 */

package io.loct.intellij.lsp

class LspProcessSupervisor {
    private val exits = ArrayDeque<Long>()
    var stderrTail: String = ""
        private set

    /** Returns true when further automatic restarts must stop. */
    fun noteEarlyExit(stderrTail: String): Boolean {
        this.stderrTail = stderrTail.takeLast(TAIL_CHARS)
        val now = System.currentTimeMillis()
        exits.addLast(now)
        prune(now)
        return !shouldRestart()
    }

    fun shouldRestart(): Boolean {
        prune(System.currentTimeMillis())
        return exits.size < MAX_CRASHES
    }

    private fun prune(now: Long) {
        while (exits.isNotEmpty() && now - exits.first() > WINDOW_MS) {
            exits.removeFirst()
        }
    }

    companion object {
        private const val WINDOW_MS = 60_000L
        private const val MAX_CRASHES = 3
        private const val TAIL_CHARS = 4_000
    }
}
