/*
 * Findings and Context Atlas status from the Loctree language server.
 *
 * 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents ⓒ 2025-2026 Vetcoders
 */

package io.loct.intellij.toolwindow

import com.google.gson.Gson
import com.google.gson.JsonParser
import com.google.gson.JsonPrimitive
import io.loct.intellij.protocol.HealthResponse
import io.loct.intellij.protocol.RiskItem
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.file.Path

class FindingsReaderTest {
    private val root: Path = Path.of("workspace", "project").toAbsolutePath()

    @Test
    fun emptyHealthYieldsZeroCounts() {
        val data = FindingsReader.fromHealth(root, HealthResponse())
        assertEquals(FindingsData.EMPTY, data)
    }

    @Test
    fun healthCountsAndRisksFillTheFindingsGroups() {
        val health = HealthResponse(
            healthScore = 88,
            status = "green",
            cycles = 2,
            deadExports = 5,
            twins = 1,
            topRisks = listOf(
                RiskItem("dead_export", "src/a.ts", "high", "unused export foo"),
                RiskItem("cycle", "src/b.ts", "warning", "circular imports"),
                RiskItem("twin", "src/c.ts", "low", "duplicate definition"),
            ),
        )
        val data = FindingsReader.fromHealth(root, health)
        assertEquals(5, data.counts.getValue(GroupKind.DEAD))
        assertEquals(2, data.counts.getValue(GroupKind.CYCLES))
        assertEquals(1, data.counts.getValue(GroupKind.TWINS))
        assertEquals("high", data.groups.getValue(GroupKind.DEAD).single().severity)
        assertEquals("src/a.ts", data.groups.getValue(GroupKind.DEAD).single().file)
        assertEquals("circular imports", data.groups.getValue(GroupKind.CYCLES).single().label)
        assertEquals("duplicate definition", data.groups.getValue(GroupKind.TWINS).single().label)
    }

    @Test
    fun countsRemainVisibleWhenHealthOmitsRiskDetails() {
        val data = FindingsReader.fromHealth(root, HealthResponse(deadExports = 12))
        assertEquals(12, data.counts.getValue(GroupKind.DEAD))
        assertTrue(data.groups.getValue(GroupKind.DEAD).isEmpty())
    }

    @Test
    fun malformedFindingsDoNotLookLikeAHealthyEmptyReport() {
        val malformed = Gson().fromJson(
            """{"status":"green","dead_exports":1,"top_risks":[null]}""",
            HealthResponse::class.java,
        )

        assertNull(FindingsReader.fromResponse(root, malformed))
        assertEquals(FindingsData.EMPTY, FindingsReader.fromResponse(root, HealthResponse()))
    }

    @Test
    fun malformedAtlasInputDoesNotLookReady() {
        val response = JsonPrimitive("{not-json")
        val status = AtlasReader.fromResponse(response, lspRunning = true)
        assertEquals("unknown", status.shortValue)
        assertEquals(ChipTone.MUTED, status.tone)
    }

    @Test
    fun atlasReadyStatusComesFromTheServer() {
        val response = JsonParser.parseString("""{"status":"ready","message":"Atlas ready"}""")
        val status = AtlasReader.fromResponse(response, lspRunning = true)
        assertEquals("Context ready", status.label)
        assertEquals("ready", status.shortValue)
        assertEquals(ChipTone.LIVE, status.tone)
        assertEquals("Atlas ready", status.tooltip)
    }

    @Test
    fun missingAtlasDoesNotAppearToBeScanning() {
        val response = JsonParser.parseString("""{"status":"missing","message":"Run Context Pack"}""")
        val status = AtlasReader.fromResponse(response, lspRunning = true)
        assertEquals("not built", status.shortValue)
        assertEquals("Run Context Pack", status.tooltip)
    }

    @Test
    fun noAtlasReplyUsesLspState() {
        assertEquals(AtlasStatus.MISSING, AtlasReader.fromResponse(null, lspRunning = false))
        assertEquals(AtlasStatus.SCANNING, AtlasReader.fromResponse(null, lspRunning = true))
    }

    @Test
    fun anUnrecognizedAtlasReplyDoesNotLookReady() {
        val response = JsonParser.parseString("""{"status":"something_new"}""")
        val status = AtlasReader.fromResponse(response, lspRunning = true)
        assertEquals("unknown", status.shortValue)
        assertEquals(ChipTone.MUTED, status.tone)
    }
}
