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

    private fun repoRoot(): File {
        val fromProp = System.getProperty("dc.core.repoRoot")
        val root = if (!fromProp.isNullOrBlank()) File(fromProp) else File("../../..")
        return root.canonicalFile
    }

    @Test
    fun intentContractFixturesMatchWireModelsAndCodec() {
        val fixturesDir = File(repoRoot(), "schema/fixtures").canonicalFile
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
    fun tickInputFixturesRoundTripAndRejectInvalid() {
        val root = repoRoot()
        val fixturesDir = File(root, "schema/fixtures")

        val validFiles = File(fixturesDir, "valid")
            .listFiles { f -> f.name.startsWith("tick.input.") && f.name.endsWith(".json") }
            .orEmpty()
            .sortedBy { it.name }
        assertTrue(validFiles.size >= 3, "Expected >= 3 valid tick.input fixtures, got ${validFiles.size}")
        for (file in validFiles) {
            val raw = Json.parseToJsonElement(file.readText(Charsets.UTF_8)).jsonObject
            val decoded = WireCodec.decodeTickInput(raw)
            val reEncoded = WireCodec.encodeTickInputObject(decoded, omitEmptyEvents = !raw.containsKey("events"))
            assertEquals(raw, reEncoded, "Exact TickInput round-trip failed for ${file.name}")
            // Explicit-events encoding also round-trips back to the same typed model.
            val withEvents = WireCodec.encodeTickInputObject(decoded, omitEmptyEvents = false)
            assertEquals(decoded, WireCodec.decodeTickInput(withEvents), "Decoded equality failed for ${file.name}")
        }

        val invalidFiles = File(fixturesDir, "invalid")
            .listFiles { f -> f.name.startsWith("tick.input.") && f.name.endsWith(".json") }
            .orEmpty()
            .sortedBy { it.name }
        assertTrue(invalidFiles.size >= 13, "Expected >= 13 invalid tick.input fixtures, got ${invalidFiles.size}")
        for (file in invalidFiles) {
            val raw = Json.parseToJsonElement(file.readText(Charsets.UTF_8)).jsonObject
            assertFailsWith<IllegalArgumentException>("Expected WireCodec.decodeTickInput to reject ${file.name}") {
                WireCodec.decodeTickInput(raw)
            }
        }

        // Also round-trip every TickInput inside core-rust/tests/fixtures/tick and route fixtures.
        var replayTickInputs = 0
        val tickReplayFiles = File(root, "core-rust/tests/fixtures/tick")
            .listFiles { f -> f.name.endsWith(".json") }
            .orEmpty()
            .sortedBy { it.name }
        assertTrue(tickReplayFiles.size >= 9, "Expected >= 9 tick replay fixtures")
        for (file in tickReplayFiles) {
            val fx = Json.parseToJsonElement(file.readText(Charsets.UTF_8)).jsonObject
            for (stepEl in fx["steps"]!!.jsonArray) {
                val step = stepEl.jsonObject
                if (step["step"]!!.jsonPrimitive.content == "tick") {
                    val rawInput = step["input"]!!.jsonObject
                    val decoded = WireCodec.decodeTickInput(rawInput)
                    val reEncoded = WireCodec.encodeTickInputObject(decoded, omitEmptyEvents = !rawInput.containsKey("events"))
                    assertEquals(rawInput, reEncoded, "Tick replay input round-trip failed in ${file.name}")
                    replayTickInputs += 1
                }
            }
        }
        val routeReplayFiles = File(root, "core-rust/tests/fixtures/route")
            .listFiles { f -> f.name.endsWith(".json") }
            .orEmpty()
            .sortedBy { it.name }
        assertTrue(routeReplayFiles.size >= 10, "Expected >= 10 route fixtures")
        for (file in routeReplayFiles) {
            val fx = Json.parseToJsonElement(file.readText(Charsets.UTF_8)).jsonObject
            val ticks = fx["ticks"]?.jsonArray ?: continue
            for (tickEl in ticks) {
                val rawInput = tickEl.jsonObject["input"]!!.jsonObject
                val decoded = WireCodec.decodeTickInput(rawInput)
                val reEncoded = WireCodec.encodeTickInputObject(decoded, omitEmptyEvents = !rawInput.containsKey("events"))
                assertEquals(rawInput, reEncoded, "Route replay input round-trip failed in ${file.name}")
                replayTickInputs += 1
            }
        }
        assertTrue(replayTickInputs >= 1000, "Expected >= 1000 replay TickInputs checked, got $replayTickInputs")
    }

    @Test
    fun tickOutputFixturesRoundTripAndRejectInvalid() {
        val root = repoRoot()
        val fixturesDir = File(root, "schema/fixtures")

        val validFiles = File(fixturesDir, "valid")
            .listFiles { f -> f.name.startsWith("tick.output.") && f.name.endsWith(".json") }
            .orEmpty()
            .sortedBy { it.name }
        assertTrue(validFiles.size >= 2, "Expected >= 2 valid tick.output fixtures, got ${validFiles.size}")
        for (file in validFiles) {
            val raw = Json.parseToJsonElement(file.readText(Charsets.UTF_8)).jsonObject
            val decoded = WireCodec.decodeTickOutput(raw)
            val reEncoded = WireCodec.encodeTickOutput(decoded)
            assertEquals(raw, reEncoded, "Exact TickOutput round-trip failed for ${file.name}")
        }

        val invalidFiles = File(fixturesDir, "invalid")
            .listFiles { f -> f.name.startsWith("tick.output.") && f.name.endsWith(".json") }
            .orEmpty()
            .sortedBy { it.name }
        assertTrue(invalidFiles.size >= 23, "Expected >= 23 invalid tick.output fixtures, got ${invalidFiles.size}")
        for (file in invalidFiles) {
            val raw = Json.parseToJsonElement(file.readText(Charsets.UTF_8)).jsonObject
            assertFailsWith<IllegalArgumentException>("Expected WireCodec.decodeTickOutput to reject ${file.name}") {
                WireCodec.decodeTickOutput(raw)
            }
        }

        // Also round-trip every expect_cmds PlannerCmd in core-rust/tests/fixtures/tick/*.json.
        var plannerCmdCount = 0
        val tickReplayFiles = File(root, "core-rust/tests/fixtures/tick")
            .listFiles { f -> f.name.endsWith(".json") }
            .orEmpty()
            .sortedBy { it.name }
        for (file in tickReplayFiles) {
            val fx = Json.parseToJsonElement(file.readText(Charsets.UTF_8)).jsonObject
            for (stepEl in fx["steps"]!!.jsonArray) {
                val expectCmds = stepEl.jsonObject["expect_cmds"]?.jsonArray ?: continue
                for (cmdEl in expectCmds) {
                    val rawCmd = cmdEl.jsonObject
                    val decoded = WireCodec.decodePlannerCmd(rawCmd)
                    val reEncoded = WireCodec.encodePlannerCmd(decoded)
                    assertEquals(rawCmd, reEncoded, "PlannerCmd round-trip failed in ${file.name}")
                    plannerCmdCount += 1
                }
            }
        }
        assertTrue(plannerCmdCount >= 6, "Expected >= 6 PlannerCmd fixtures checked, got $plannerCmdCount")
    }

    @Test
    fun routeBundleFixturesRoundTripAndRejectInvalid() {
        val root = repoRoot()
        val fixturesDir = File(root, "schema/fixtures")

        val validFiles = File(fixturesDir, "valid")
            .listFiles { f ->
                f.name.startsWith("route-bundle.") &&
                    !f.name.startsWith("route-bundle.commit-request.") &&
                    f.name.endsWith(".json")
            }
            .orEmpty()
            .sortedBy { it.name }
        assertTrue(validFiles.size >= 2, "Expected >= 2 valid route-bundle fixtures, got ${validFiles.size}")
        for (file in validFiles) {
            val raw = Json.parseToJsonElement(file.readText(Charsets.UTF_8)).jsonObject
            val decoded = WireCodec.decodeRouteBundle(raw)
            val reEncoded = WireCodec.encodeRouteBundle(decoded)
            assertEquals(raw, reEncoded, "Exact RouteBundle round-trip failed for ${file.name}")
        }

        // Round-trip every bundle inside core-rust/tests/fixtures/route/*.json as well.
        val routeFixtureFiles = File(root, "core-rust/tests/fixtures/route")
            .listFiles { f -> f.name.endsWith(".json") }
            .orEmpty()
            .sortedBy { it.name }
        assertTrue(routeFixtureFiles.size >= 10, "Expected >= 10 route fixture bundles")
        for (file in routeFixtureFiles) {
            val fx = Json.parseToJsonElement(file.readText(Charsets.UTF_8)).jsonObject
            val rawBundle = fx["bundle"]!!.jsonObject
            val decoded = WireCodec.decodeRouteBundle(rawBundle)
            val reEncoded = WireCodec.encodeRouteBundle(decoded)
            assertEquals(rawBundle, reEncoded, "Route fixture bundle round-trip failed for ${file.name}")
        }

        // Verify resetBundleRouteRevisionToZero restores route-bundle.min.json after stamping revision "7".
        val minRaw = Json.parseToJsonElement(File(fixturesDir, "valid/route-bundle.min.json").readText(Charsets.UTF_8)).jsonObject
        val minTyped = WireCodec.decodeRouteBundle(minRaw)
        val stampedRev7 = minTyped.copy(
            routeKey = minTyped.routeKey.copy(routeRevision = "7"),
            legs = minTyped.legs.map { leg ->
                leg.copy(
                    maneuvers = leg.maneuvers.map { m ->
                        m.copy(id = m.id.copy(routeKey = m.id.routeKey.copy(routeRevision = "7")))
                    },
                )
            },
        )
        val stampedBytes = WireCodec.encodeRouteBundle(stampedRev7).toString().toByteArray(Charsets.UTF_8)
        assertFailsWith<IllegalArgumentException>("Non-zero revision bundle must fail strict decode") {
            WireCodec.decodeRouteBundle(Json.parseToJsonElement(String(stampedBytes, Charsets.UTF_8)).jsonObject)
        }
        val resetBytes = WireCodec.resetBundleRouteRevisionToZero(stampedBytes)
        val resetObj = Json.parseToJsonElement(String(resetBytes, Charsets.UTF_8)).jsonObject
        assertEquals(minRaw, resetObj)
        assertEquals(minTyped, WireCodec.decodeRouteBundle(resetObj))

        val invalidFiles = File(fixturesDir, "invalid")
            .listFiles { f ->
                f.name.startsWith("route-bundle.") &&
                    !f.name.startsWith("route-bundle.commit-request.") &&
                    f.name.endsWith(".json")
            }
            .orEmpty()
            .sortedBy { it.name }
        assertTrue(invalidFiles.size >= 11, "Expected >= 11 invalid route-bundle fixtures, got ${invalidFiles.size}")
        for (file in invalidFiles) {
            val raw = Json.parseToJsonElement(file.readText(Charsets.UTF_8)).jsonObject
            assertFailsWith<IllegalArgumentException>("Expected WireCodec.decodeRouteBundle to reject ${file.name}") {
                WireCodec.decodeRouteBundle(raw)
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

    @Test
    fun planCandidatesDecodesThroughAnchorAvoidsAndBuildRankRequestSerializesThem() {
        val raw = """
            {
              "plan_request_id": "p1",
              "distance_class": "short",
              "candidates": [
                {
                  "candidate_id": "c2",
                  "label": "through_anchor",
                  "priority": "comparison",
                  "engine_alternates": 0,
                  "avoid": { "edge_in": "9007199254740993", "edge_out": "9007199254740994" }
                },
                {
                  "candidate_id": "c3",
                  "label": "costing_variant",
                  "priority": "comparison",
                  "engine_alternates": 0,
                  "costing_variant": "prefer_trunk"
                }
              ],
              "planner_cmds": [],
              "next_wake_mono_ms": null,
              "log": []
            }
        """.trimIndent()
        val parsed = WireCodec.decodePlanCandidatesOutput(Json.parseToJsonElement(raw))
        assertEquals(
            mapOf("c2" to AvoidTransition("9007199254740993", "9007199254740994")),
            parsed.throughAnchorAvoids,
        )

        val rankBytes = WireCodec.buildRankRequest(
            factsJsonList = listOf("""{"candidate_id":"c2"}""".toByteArray()),
            throughAnchorAvoids = parsed.throughAnchorAvoids,
        )
        val rankObj = Json.parseToJsonElement(String(rankBytes, Charsets.UTF_8)).jsonObject
        val avoidObj = rankObj["through_anchor_avoids"]!!.jsonObject["c2"]!!.jsonObject
        assertEquals("9007199254740993", avoidObj["edge_in"]!!.jsonPrimitive.content)
        assertEquals("9007199254740994", avoidObj["edge_out"]!!.jsonPrimitive.content)

        // When empty, through_anchor_avoids is omitted
        val plainRankBytes = WireCodec.buildRankRequest(factsJsonList = emptyList())
        val plainRankObj = Json.parseToJsonElement(String(plainRankBytes, Charsets.UTF_8)).jsonObject
        assertTrue("through_anchor_avoids" !in plainRankObj)
    }

    @Test
    fun avoidChipWireBuildersEncodeAcceptedTransitionsResumeAndMaxDetour() {
        val rk = sampleRouteKey(routeRevision = "2")
        val bundleBytes = """{"route_key":{"trip_id":"t1","trip_revision":"1","route_revision":"0","graph_version":"g1"}}"""
            .toByteArray(Charsets.UTF_8)
        val accepted = listOf(AvoidTransition("100", "200"))

        val commitWithAccepted = Json.parseToJsonElement(
            String(
                WireCodec.buildRouteCommitRequest(
                    reqId = "r1",
                    expectedRouteKey = null,
                    bundleJson = bundleBytes,
                    acceptedAvoidTransitions = accepted,
                ),
                Charsets.UTF_8,
            ),
        ).jsonObject
        assertEquals(
            "100",
            commitWithAccepted["accepted_avoid_transitions"]!!.jsonArray[0].jsonObject["edge_in"]!!.jsonPrimitive.content,
        )
        assertEquals(
            "200",
            commitWithAccepted["accepted_avoid_transitions"]!!.jsonArray[0].jsonObject["edge_out"]!!.jsonPrimitive.content,
        )

        val commitWithoutAccepted = Json.parseToJsonElement(
            String(
                WireCodec.buildRouteCommitRequest(
                    reqId = "r1",
                    expectedRouteKey = rk,
                    bundleJson = bundleBytes,
                ),
                Charsets.UTF_8,
            ),
        ).jsonObject
        assertTrue("accepted_avoid_transitions" !in commitWithoutAccepted)

        val resumeCfg = WireCodec.buildResumeSessionConfig(
            baseConfigJson = """{"avoid_chip_lookahead":true}""".toByteArray(Charsets.UTF_8),
            routeBundleJson = bundleBytes,
            routeKey = rk,
            acceptedAvoidTransitions = accepted,
        )
        assertEquals(accepted, WireCodec.extractInitialResumeAcceptedAvoidTransitions(resumeCfg))

        val evalWithMaxDetour = Json.parseToJsonElement(
            String(
                WireCodec.buildAvoidOfferEvalRequest(
                    reqId = "r2",
                    nowMonoMs = 1_600L,
                    altFactsJson = """{"candidate_id":"alt"}""".toByteArray(Charsets.UTF_8),
                    baseFactsJson = """{"candidate_id":"base"}""".toByteArray(Charsets.UTF_8),
                    maxDetourRatioPermille = 1_100,
                ),
                Charsets.UTF_8,
            ),
        ).jsonObject
        assertEquals(1_100, evalWithMaxDetour["max_detour_ratio_permille"]!!.jsonPrimitive.content.toInt())

        val evalWithoutMaxDetour = Json.parseToJsonElement(
            String(
                WireCodec.buildAvoidOfferEvalRequest(
                    reqId = "r2",
                    nowMonoMs = 1_600L,
                    altFactsJson = """{"candidate_id":"alt"}""".toByteArray(Charsets.UTF_8),
                    baseFactsJson = """{"candidate_id":"base"}""".toByteArray(Charsets.UTF_8),
                ),
                Charsets.UTF_8,
            ),
        ).jsonObject
        assertTrue("max_detour_ratio_permille" !in evalWithoutMaxDetour)
    }
}
