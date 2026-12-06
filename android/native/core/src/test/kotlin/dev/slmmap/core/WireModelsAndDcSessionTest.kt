package dev.slmmap.core

import kotlinx.serialization.json.Json
import kotlinx.serialization.json.buildJsonArray
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.put
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertTrue

class WireModelsAndDcSessionTest {

    @Test
    fun fixFromDegreesRoundsOnceAndWrapsBearing359996ToZero() {
        val fix = Fix.fromDegrees(
            atMonoMs = 1234L,
            latitudeDeg = 35.681236,
            longitudeDeg = 139.767125,
            accuracyMeters = 4.256,
            bearingDeg = 359.996,
            speedMetersPerSec = 13.889,
        )
        assertEquals(1234L, fix.atMonoMs)
        assertEquals(356_812_360, fix.latE7)
        assertEquals(1_397_671_250, fix.lonE7)
        assertEquals(426L, fix.accCm)
        assertEquals(0, fix.bearingCdeg)
        assertEquals(1_389L, fix.speedCmS)

        // Negative bearing wraps cleanly into 0..35999
        val wrapped = Fix.fromDegrees(
            atMonoMs = 1L,
            latitudeDeg = 0.0,
            longitudeDeg = 0.0,
            accuracyMeters = 1.0,
            bearingDeg = -0.01,
        )
        assertEquals(35_999, wrapped.bearingCdeg)
    }

    @Test
    fun resetBundleRouteRevisionToZeroRewritesRootManeuverIdAndGroupId() {
        val rk = sampleRouteKey(routeRevision = "9")
        val bundle = buildJsonObject {
            put("route_key", WireCodec.encodeRouteKey(rk))
            put("eta_ms", 5_000)
            put("length_cm", 10_000)
            put(
                "legs",
                buildJsonArray {
                    add(
                        buildJsonObject {
                            put("leg_index", 0)
                            put("along_route_start_cm", 0)
                            put("length_cm", 10_000)
                            put("chunks", buildJsonArray {})
                            put("edges", buildJsonArray {})
                            put(
                                "maneuvers",
                                buildJsonArray {
                                    add(
                                        buildJsonObject {
                                            put(
                                                "id",
                                                buildJsonObject {
                                                    put("route_key", WireCodec.encodeRouteKey(rk))
                                                    put("leg_index", 0)
                                                    put("ordinal", 0)
                                                },
                                            )
                                            put(
                                                "group_id",
                                                buildJsonObject {
                                                    put("route_key", WireCodec.encodeRouteKey(rk))
                                                    put("leg_index", 0)
                                                    put("ordinal", 0)
                                                },
                                            )
                                            put("arrow", "right")
                                        },
                                    )
                                },
                            )
                        },
                    )
                },
            )
        }.toString().toByteArray(Charsets.UTF_8)

        val reset = WireCodec.resetBundleRouteRevisionToZero(bundle)
        val parsed = Json.parseToJsonElement(String(reset, Charsets.UTF_8)).jsonObject
        assertEquals("0", parsed["route_key"]!!.jsonObject["route_revision"]!!.jsonPrimitive.content)
        val maneuver = parsed["legs"]!!.jsonArray[0].jsonObject["maneuvers"]!!.jsonArray[0].jsonObject
        assertEquals("0", maneuver["id"]!!.jsonObject["route_key"]!!.jsonObject["route_revision"]!!.jsonPrimitive.content)
        assertEquals("0", maneuver["group_id"]!!.jsonObject["route_key"]!!.jsonObject["route_revision"]!!.jsonPrimitive.content)
    }

    @Test
    fun dcSessionWorksWithFakeCoreApiAndIsIdempotentOnClose() {
        val fake = FakeCoreApi()
        val session = DcSession.open("{}".toByteArray(), fake).getOrThrow()

        val tickOut = session.tick("""{"now_mono_ms":10,"events":[]}""".toByteArray())
        assertTrue(WireCodec.decodeEnvelope(tickOut) is DcEnvelope.Ok)

        val commitOut = session.routeCommit(
            WireCodec.buildRouteCommitRequest("req-1", null, sampleRouteBundleBytes()),
        )
        assertTrue(WireCodec.decodeEnvelope(commitOut) is DcEnvelope.Ok)

        val evalOut = session.avoidOfferEval(
            WireCodec.buildAvoidOfferEvalRequest("req-2", 20L, sampleFactsBytes("a"), sampleFactsBytes("b")),
        )
        assertTrue(WireCodec.decodeEnvelope(evalOut) is DcEnvelope.Ok)

        val planOut = session.planCandidates("""{"now_mono_ms":20}""".toByteArray())
        assertTrue(WireCodec.decodeEnvelope(planOut) is DcEnvelope.Ok)

        val ovOut = session.validateOverride("""{"code_line":"CXL"}""".toByteArray())
        assertTrue(WireCodec.decodeEnvelope(ovOut) is DcEnvelope.Ok)

        val rankOut = DcSession.rank("""{"facts":[]}""".toByteArray(), fake)
        assertTrue(WireCodec.decodeEnvelope(rankOut) is DcEnvelope.Ok)

        val tripScoreOut = DcSession.tripScore("""{}""".toByteArray(), fake)
        assertTrue(WireCodec.decodeEnvelope(tripScoreOut) is DcEnvelope.Ok)

        session.close()
        session.close() // idempotent
        assertEquals(1, fake.freedHandles.size)
        assertFailsWith<IllegalStateException> {
            session.tick("""{"now_mono_ms":30,"events":[]}""".toByteArray())
        }
    }

    @Test
    fun dcSessionOpenRejectsAbiMismatch() {
        val fake = FakeCoreApi().apply { abiVersionValue = 0x0002_0001 }
        assertFailsWith<IllegalStateException> {
            DcSession.open("{}".toByteArray(), fake)
        }
    }
}
