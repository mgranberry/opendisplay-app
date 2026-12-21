package org.opendisplay.opendisplay_studio

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.File
import java.io.FilterReader
import java.io.StringReader

/**
 * JVM unit tests for [MirrorWakePlanReader] (`OD-145`):
 * - Streams `schemaVersion`, `stateGeneration`, and `wakePlan` without reading
 *   the trailing `state` object.
 * - Fails closed on unsupported future schemas and malformed headers.
 * - Separates package admission eligibility from global pending deadline.
 */
class MirrorWakePlanReaderTest {
    private class CountingReader(src: String) : FilterReader(StringReader(src)) {
        var charsRead = 0
        override fun read(): Int {
            val c = super.read()
            if (c >= 0) charsRead++
            return c
        }
    }

    @Test
    fun streamsWakePlanHeaderWithoutReadingTrailingState() {
        val hugeState = "\"padding\":\"" + "x".repeat(4096) + "\""
        val json = """
            {
              "schemaVersion": 1,
              "stateGeneration": 7,
              "wakePlan": {
                "schemaVersion": 1,
                "stateGeneration": 7,
                "hasEnabledRules": true,
                "notificationsEnabled": true,
                "widgetsEnabled": false,
                "nextGlobalWakeAtMs": 300000,
                "packageEligibilityAtMs": {
                  "com.dexcom.g7": 60000
                }
              },
              "state": {$hugeState}
            }
        """.trimIndent()

        val counting = CountingReader(json)
        val result = MirrorWakePlanReader.parseHeader(counting)
        assertTrue(result is WakePlanReadResult.Valid)
        val plan = (result as WakePlanReadResult.Valid).plan
        assertEquals(1, plan.schemaVersion)
        assertEquals(7L, plan.stateGeneration)
        assertTrue(plan.hasEnabledRules)
        assertTrue(plan.notificationsEnabled)
        assertFalse(plan.widgetsEnabled)
        assertEquals(300_000L, plan.nextGlobalWakeAtMs)
        assertEquals(60_000L, plan.packageEligibilityAtMs["com.dexcom.g7"])
        // Must have stopped reading right after wakePlan, never scanning hugeState!
        assertTrue("Expected streaming stop before state, read ${counting.charsRead} of ${json.length}", counting.charsRead < 500)
    }

    @Test
    fun failsClosedOnUnsupportedFutureSchemaAndCorruptHeader() {
        val future = """{"schemaVersion":99,"stateGeneration":2,"wakePlan":{},"state":{}}"""
        val r1 = MirrorWakePlanReader.parseHeaderFromString(future)
        assertTrue(r1 is WakePlanReadResult.FailedClosed)

        val corrupt = """{"schemaVersion":1,"wakePlan":not_json}"""
        val r2 = MirrorWakePlanReader.parseHeaderFromString(corrupt)
        assertTrue(r2 is WakePlanReadResult.FailedClosed)
    }

    @Test
    fun fileReadHandlesMissingValidAndNullGlobalDeadline() {
        val tmp = File.createTempFile("od145_plan_", ".json")
        tmp.delete()
        try {
            MirrorWakePlanReader.invalidateCache()
            assertEquals(WakePlanReadResult.Missing, MirrorWakePlanReader.readFile(tmp))

            tmp.writeText(
                """{"schemaVersion":1,"stateGeneration":3,"wakePlan":{"schemaVersion":1,"stateGeneration":3,"hasEnabledRules":true,"notificationsEnabled":true,"widgetsEnabled":true,"packageEligibilityAtMs":{"pkg.a":0}},"state":{}}""",
            )
            val read = MirrorWakePlanReader.readFile(tmp)
            assertTrue(read is WakePlanReadResult.Valid)
            val plan = (read as WakePlanReadResult.Valid).plan
            assertEquals(3L, plan.stateGeneration)
            assertNull(plan.nextGlobalWakeAtMs)
            assertEquals(0L, plan.packageEligibilityAtMs["pkg.a"])
        } finally {
            tmp.delete()
        }
    }
}
