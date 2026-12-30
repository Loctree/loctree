/*
 * Findings groups and Context Atlas status from the Loctree language server.
 *
 * 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents ⓒ 2025-2026 Vetcoders
 */

package io.loct.intellij.toolwindow

import com.google.gson.JsonElement
import com.google.gson.JsonObject
import io.loct.intellij.protocol.HealthResponse
import java.nio.file.Path

enum class GroupKind { DEAD, CYCLES, TWINS }

data class FindingItem(
    val label: String,
    val description: String? = null,
    val tooltip: String? = null,
    val file: String? = null,
    val line: Int? = null,
    val severity: String = "normal",
)

data class FindingsData(
    val counts: Map<GroupKind, Int>,
    val groups: Map<GroupKind, List<FindingItem>>,
) {
    companion object {
        val EMPTY = FindingsData(
            counts = GroupKind.entries.associateWith { 0 },
            groups = GroupKind.entries.associateWith { emptyList() },
        )
    }
}

data class AtlasStatus(
    val label: String,
    val shortValue: String,
    val tone: ChipTone,
    val tooltip: String? = null,
) {
    companion object {
        val MISSING = AtlasStatus(
            label = "Context not built yet",
            shortValue = "not built",
            tone = ChipTone.MUTED,
            tooltip = "Run Context Pack to build the atlas in Loctree's checkout cache.",
        )
        val LOADING = AtlasStatus(
            label = "Context loading",
            shortValue = "loading",
            tone = ChipTone.WARN,
        )
        val SCANNING = AtlasStatus(
            label = "Context scanning",
            shortValue = "scanning",
            tone = ChipTone.WARN,
            tooltip = "LSP is starting or still building the snapshot.",
        )
    }
}

object AtlasReader {
    fun fromResponse(response: JsonElement?, lspRunning: Boolean): AtlasStatus {
        if (response == null) {
            return if (lspRunning) AtlasStatus.SCANNING else AtlasStatus.MISSING
        }

        val obj = response as? JsonObject
        val message = obj?.stringOrNull("message")
        return when (obj?.stringOrNull("status")) {
            "ready" -> AtlasStatus("Context ready", "ready", ChipTone.LIVE, message)
            "stale" -> AtlasStatus("Context stale", "stale", ChipTone.WARN, message)
            "missing" -> AtlasStatus.MISSING.copy(tooltip = message ?: AtlasStatus.MISSING.tooltip)
            else -> AtlasStatus("Context unknown", "unknown", ChipTone.MUTED, message)
        }
    }
}

object FindingsReader {
    private const val MAX_ITEMS_PER_GROUP = 100

    fun fromResponse(workspaceRoot: Path, health: HealthResponse?): FindingsData? =
        health?.let { runCatching { fromHealth(workspaceRoot, it) }.getOrNull() }

    fun fromHealth(
        workspaceRoot: Path,
        health: HealthResponse,
    ): FindingsData {
        val groups = mapOf(
            GroupKind.DEAD to health.topRisks.filter { it.kind == "dead_export" }.map { risk ->
                FindingItem(
                    label = risk.message.ifBlank { risk.file.ifBlank { "dead export" } },
                    description = risk.file.takeIf { it.isNotBlank() }?.let { toDisplayPath(it, workspaceRoot) },
                    tooltip = listOf(risk.severity.uppercase(), risk.message, risk.file)
                        .filter { it.isNotBlank() }
                        .joinToString("\n"),
                    file = risk.file.takeIf { it.isNotBlank() },
                    line = null,
                    severity = normalizeSeverity(risk.severity),
                )
            }.take(MAX_ITEMS_PER_GROUP),
            GroupKind.CYCLES to health.topRisks.filter { it.kind == "cycle" }.map { risk ->
                FindingItem(
                    label = risk.message.ifBlank { "cycle" },
                    description = risk.file.takeIf { it.isNotBlank() }?.let { toDisplayPath(it, workspaceRoot) },
                    tooltip = risk.message,
                    file = risk.file.takeIf { it.isNotBlank() },
                    severity = "warning",
                )
            }.take(MAX_ITEMS_PER_GROUP),
            GroupKind.TWINS to health.topRisks.filter { it.kind == "twin" }.map { risk ->
                FindingItem(
                    label = risk.message.ifBlank { "twin" },
                    description = risk.file.takeIf { it.isNotBlank() }?.let { toDisplayPath(it, workspaceRoot) },
                    tooltip = risk.message,
                    file = risk.file.takeIf { it.isNotBlank() },
                    severity = normalizeSeverity(risk.severity),
                )
            }.take(MAX_ITEMS_PER_GROUP),
        )

        val counts = mapOf(
            GroupKind.DEAD to health.deadExports,
            GroupKind.CYCLES to health.cycles,
            GroupKind.TWINS to health.twins,
        )

        return FindingsData(counts = counts, groups = groups)
    }

    private fun normalizeSeverity(raw: String?): String {
        if (raw == null) return "normal"
        val value = raw.lowercase()
        return when {
            value.contains("very-high") || value == "high" || value.contains("critical") -> "high"
            value.contains("low") -> "low"
            value.contains("warn") -> "warning"
            else -> "normal"
        }
    }

    private fun toDisplayPath(filePath: String, workspaceRoot: Path): String {
        var candidate = filePath
        if (candidate.startsWith("file://")) {
            candidate = runCatching { Path.of(java.net.URI(candidate)).toString() }
                .getOrDefault(candidate)
        }
        val path = runCatching { Path.of(candidate) }.getOrNull() ?: return candidate
        if (!path.isAbsolute) return candidate
        val relative = runCatching { workspaceRoot.toAbsolutePath().relativize(path) }.getOrNull()
        return if (relative != null && !relative.startsWith("..")) relative.toString() else candidate
    }
}

private fun JsonObject.stringOrNull(key: String): String? {
    val element = get(key) ?: return null
    if (!element.isJsonPrimitive || !element.asJsonPrimitive.isString) return null
    return element.asString.trim().takeIf { it.isNotEmpty() }
}
