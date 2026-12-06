package dev.slmmap.core

import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.buildJsonArray
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.put
import java.io.File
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

        val ovReq = WireCodec.encodeValidateOverrideRequest(
            ValidateOverrideRequest(
                codeLine = "CXL",
                contract = IntentContract(
                    intentContractId = "ic-1",
                    routeKey = sampleRouteKey(routeRevision = "1"),
                ),
                utteranceId = "u1",
                utteranceMonoMs = 25L,
                refFrameSeq = 0L,
            ),
        )
        val ovOut = session.validateOverride(ovReq)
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

    @Test
    fun intentContractFixturesMatchWireModelsAndCodec() {
        val fixturesDir = File("../../../schema/fixtures").canonicalFile
        assertTrue(fixturesDir.isDirectory, "Expected schema/fixtures at $fixturesDir")

        val validFiles = File(fixturesDir, "valid")
            .listFiles { f -> f.name.startsWith("intent-contract.") && f.name.endsWith(".json") }
            .orEmpty()
            .sortedBy { it.name }
        assertTrue(validFiles.size >= 3, "Expected >= 3 valid intent-contract fixtures, got ${validFiles.size}")
        for (file in validFiles) {
            val raw = Json.parseToJsonElement(file.readText(Charsets.UTF_8)).jsonObject
            val decoded = WireCodec.decodeIntentContract(raw)
            val reEncoded = WireCodec.encodeIntentContract(decoded)
            assertEquals(raw, reEncoded, "Exact round-trip failed for ${file.name}")
        }

        val invalidFiles = File(fixturesDir, "invalid")
            .listFiles { f -> f.name.startsWith("intent-contract.") && f.name.endsWith(".json") }
            .orEmpty()
            .sortedBy { it.name }
        assertTrue(invalidFiles.size >= 15, "Expected >= 15 invalid intent-contract fixtures, got ${invalidFiles.size}")
        for (file in invalidFiles) {
            val raw = Json.parseToJsonElement(file.readText(Charsets.UTF_8)).jsonObject
            assertFailsWith<IllegalArgumentException>("Expected WireCodec to reject ${file.name}") {
                WireCodec.decodeIntentContract(raw)
            }
        }
    }

    @Test
    fun validateOverrideRequestEncodesIntentContractWithExplicitNullMaxDetour() {
        val rk = sampleRouteKey(routeRevision = "3")
        val req = ValidateOverrideRequest(
            codeLine = "OVR rc=H",
            contract = IntentContract(
                intentContractId = "ic-42",
                routeKey = rk,
                profile = IntentProfile(
                    rightTurnPenaltyPermille = 2_000,
                    narrowRoadPenaltyPermille = 1_500,
                    mergePenaltyPermille = 1_000,
                    maxDetourRatioPermille = null,
                ),
            ),
            utteranceId = "u-42",
            utteranceMonoMs = 12_345L,
            refFrameSeq = 7L,
            pendingOfferId = "offer-1",
        )
        val encoded = Json.parseToJsonElement(
            String(WireCodec.encodeValidateOverrideRequest(req), Charsets.UTF_8),
        ).jsonObject
        assertEquals("OVR rc=H", encoded["code_line"]!!.jsonPrimitive.content)
        assertEquals("u-42", encoded["utterance_id"]!!.jsonPrimitive.content)
        assertEquals(12_345L, encoded["utterance_mono_ms"]!!.jsonPrimitive.content.toLong())
        assertEquals(7L, encoded["ref_frame_seq"]!!.jsonPrimitive.content.toLong())
        assertEquals("offer-1", encoded["pending_offer_id"]!!.jsonPrimitive.content)

        val contractObj = encoded["contract"]!!.jsonObject
        assertEquals(req.contract, WireCodec.decodeIntentContract(contractObj))
        assertEquals(JsonNull, contractObj["profile"]!!.jsonObject["max_detour_ratio_permille"])
        // Ensure no session-owned or Phase 2 fields exist on the wire
        assertTrue("through_ref" !in contractObj)
        assertTrue("current_l3_weights" !in contractObj)
        assertTrue("current_detour" !in contractObj)
        assertTrue("is_driving" !in contractObj)
    }
}
