package io.loct.intellij.lsp

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.nio.file.Files
import java.security.MessageDigest

class LoctreeLspStartupActivityTest {
    @get:Rule val temp = TemporaryFolder()

    @Test
    fun recognizesLegacyCacheAfterDatabaseMiss() {
        val root = temp.newFolder("root").toPath().toRealPath()
        val cache = temp.newFolder("cache").toPath()
        val id = MessageDigest.getInstance("SHA-256").digest(root.toString().toByteArray())
            .take(8).joinToString("") { "%02x".format(it) }
        val startup = LoctreeLspStartupActivity()
        fun signal() = startup.hasProjectSignal(root.toString(), cache.toString())

        assertFalse(signal())
        val checkout = Files.createDirectories(cache.resolve("checkouts/$id"))
        Files.createFile(checkout.resolve("snapshot-v123.db-wal"))
        assertFalse(signal())
        for (name in listOf("snapshot-v15.db", "snapshot-v123.db")) {
            val db = Files.createFile(checkout.resolve(name))
            assertTrue(signal())
            Files.delete(db)
        }
        val legacy = Files.createDirectories(cache.resolve("projects/$id")).resolve("snapshot.json")
        Files.createFile(legacy)
        assertTrue(signal())
        Files.createFile(Files.createDirectory(root.resolve("custom")).resolve("snapshot.json"))
        assertTrue(startup.hasProjectSignal(root.toString(), "custom"))
    }
}
