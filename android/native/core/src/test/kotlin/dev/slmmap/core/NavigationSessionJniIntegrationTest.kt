package dev.slmmap.core

import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonArray
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.int
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.long
import kotlinx.serialization.json.put
import java.io.File
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNotEquals
import kotlin.test.assertNotNull
import kotlin.test.assertTrue

/**
 * End-to-end integration tests running Kotlin [NavigationSession] + [DcNative] ([JniCoreApi])
 * against the real Rust `libdc_core` shared library.
 *
 * Build the host native library first via `bash core-rust/scripts/build-jni-host.sh`
 * (same cargo build as `core-rust/scripts/host-smoke.sh`); Gradle sets `java.library.path`
 * to `core-rust/target/debug` and enables `-Xcheck:jni`.
 */
@OptIn(ExperimentalCoroutinesApi::class)
class NavigationSessionJniIntegrationTest {

    // -------------------------------------------------------------------------
    // 1. Real Rust JNI <-> WireModels <-> schema/fixtures conformance
    // -------------------------------------------------------------------------

    @Test
    fun schemaFixturesAgreeWithRealRustJni() {
        ensureNativeLibraryPresent()
        assertEquals(CoreApi.EXPECTED_ABI_VERSION, JniCoreApi.abiVersion())

        val root = repoRoot()
        val fixturesDir = File(root, "schema/fixtures")

        // (a) TickInput valid fixtures round-trip through real Rust dc_tick, and every returned
        // TickOutput round-trips cleanly through WireCodec.
        DcSession.open("{}".toByteArray(Charsets.UTF_8), JniCoreApi).getOrThrow().use { session ->
            val validTickInputs = File(fixturesDir, "valid")
                .listFiles { f -> f.name.startsWith("tick.input.") && f.name.endsWith(".json") }
                .orEmpty()
                .sortedBy { it.name }
            assertTrue(validTickInputs.size >= 3)
            for (file in validTickInputs) {
                val rawObj = Json.parseToJsonElement(file.readText(Charsets.UTF_8)).jsonObject
                val decoded = WireCodec.decodeTickInput(rawObj)
                val encodedBytes = WireCodec.encodeTickInput(decoded)
                val resp = WireCodec.decodeEnvelope(session.tick(encodedBytes))
                assertTrue(resp is DcEnvelope.Ok, "Real Rust dc_tick rejected valid ${file.name}: $resp")
                val outObj = resp.data.jsonObject
                val decodedOut = WireCodec.decodeTickOutput(outObj)
                assertEquals(outObj, WireCodec.encodeTickOutput(decodedOut), "TickOutput round-trip failed for ${file.name}")
            }

            // Every invalid tick.input fixture is rejected by real Rust with E_SCHEMA.
            val invalidTickInputs = File(fixturesDir, "invalid")
                .listFiles { f -> f.name.startsWith("tick.input.") && f.name.endsWith(".json") }
                .orEmpty()
                .sortedBy { it.name }
            assertTrue(invalidTickInputs.size >= 13)
            for (file in invalidTickInputs) {
                val resp = WireCodec.decodeEnvelope(session.tick(file.readBytes()))
                assertTrue(
                    resp is DcEnvelope.Err && resp.code == DcErrorCodes.SCHEMA,
                    "Expected real Rust E_SCHEMA for ${file.name}, got $resp",
                )
            }

            // (b) IntentContract valid fixtures pass Rust schema parsing in dc_validate_override;
            // invalid fixtures fail with E_SCHEMA.
            val validContracts = File(fixturesDir, "valid")
                .listFiles { f -> f.name.startsWith("intent-contract.") && f.name.endsWith(".json") }
                .orEmpty()
                .sortedBy { it.name }
            assertTrue(validContracts.size >= 3)
            for (file in validContracts) {
                val rawObj = Json.parseToJsonElement(file.readText(Charsets.UTF_8)).jsonObject
                val contract = WireCodec.decodeIntentContract(rawObj)
                val reqBytes = WireCodec.encodeValidateOverrideRequest(
                    ValidateOverrideRequest(
                        codeLine = "CXL",
                        contract = contract,
                        utteranceId = "u-${file.nameWithoutExtension}",
                        utteranceMonoMs = 1_000L,
                        refFrameSeq = 0L,
                    ),
                )
                val resp = WireCodec.decodeEnvelope(session.validateOverride(reqBytes))
                assertTrue(resp is DcEnvelope.Ok, "Expected Rust dc_validate_override ok for ${file.name}, got $resp")
            }

            val invalidContracts = File(fixturesDir, "invalid")
                .listFiles { f -> f.name.startsWith("intent-contract.") && f.name.endsWith(".json") }
                .orEmpty()
                .sortedBy { it.name }
            assertTrue(invalidContracts.size >= 15)
            for (file in invalidContracts) {
                val rawContract = file.readText(Charsets.UTF_8)
                val reqBytes = """{"code_line":"CXL","contract":$rawContract,"utterance_id":"u-bad","utterance_mono_ms":1000,"ref_frame_seq":0}"""
                    .toByteArray(Charsets.UTF_8)
                val resp = WireCodec.decodeEnvelope(session.validateOverride(reqBytes))
                assertTrue(
                    resp is DcEnvelope.Err && resp.code == DcErrorCodes.SCHEMA,
                    "Expected real Rust E_SCHEMA for ${file.name}, got $resp",
                )
            }
        }

        // (c) RouteBundle valid fixtures commit via plan_candidates + dc_route_commit (assigning rev "1");
        // invalid route-bundle fixtures fail with E_SCHEMA.
        val validBundles = File(fixturesDir, "valid")
            .listFiles { f ->
                f.name.startsWith("route-bundle.") &&
                    !f.name.startsWith("route-bundle.commit-request.") &&
                    f.name.endsWith(".json")
            }
            .orEmpty()
            .sortedBy { it.name }
        assertTrue(validBundles.size >= 2)
        for (file in validBundles) {
            val rawObj = Json.parseToJsonElement(file.readText(Charsets.UTF_8)).jsonObject
            val roundTripped = WireCodec.encodeRouteBundle(WireCodec.decodeRouteBundle(rawObj))
            assertEquals(rawObj, roundTripped, "RouteBundle round-trip failed for ${file.name}")
            val rk = WireCodec.decodeRouteKey(rawObj["route_key"]!!.jsonObject)

            DcSession.open("{}".toByteArray(Charsets.UTF_8), JniCoreApi).getOrThrow().use { s ->
                val planReq = buildPlanCandidatesRequestJson(rk, planRequestId = "p-schema", nowMonoMs = 0L)
                val planEnv = WireCodec.decodeEnvelope(s.planCandidates(planReq))
                assertTrue(planEnv is DcEnvelope.Ok, "plan_candidates failed: $planEnv")
                val planOut = WireCodec.decodePlanCandidatesOutput(planEnv.data)
                val firstStart = planOut.plannerCmds.filterIsInstance<PlannerCmd.Start>().first()

                val finTick = WireCodec.encodeTickInput(
                    nowMonoMs = 10L,
                    fix = null,
                    events = listOf(
                        StampedTickEvent(
                            atMonoMs = 10L,
                            payload = TickEventPayload.SearchFinished(
                                reqId = firstStart.reqId,
                                routeKey = firstStart.routeKey,
                                graphVersion = firstStart.graphVersion,
                                outcome = SearchOutcome.OK,
                                factsRef = "facts-${firstStart.reqId}",
                                engineMs = 10L,
                            ),
                        ),
                    ),
                )
                assertTrue(WireCodec.decodeEnvelope(s.tick(finTick)) is DcEnvelope.Ok)

                val commitReq = WireCodec.buildRouteCommitRequest(
                    reqId = firstStart.reqId,
                    expectedRouteKey = null,
                    bundleJson = roundTripped.toString().toByteArray(Charsets.UTF_8),
                )
                val commitEnv = WireCodec.decodeEnvelope(s.routeCommit(commitReq))
                assertTrue(commitEnv is DcEnvelope.Ok, "Real Rust route_commit rejected valid ${file.name}: $commitEnv")
                val committedKey = WireCodec.decodeRouteCommitRouteKey(commitEnv.data)
                assertEquals("1", committedKey.routeRevision)
            }
        }

        val invalidBundles = File(fixturesDir, "invalid")
            .listFiles { f ->
                f.name.startsWith("route-bundle.") &&
                    !f.name.startsWith("route-bundle.commit-request.") &&
                    f.name.endsWith(".json")
            }
            .orEmpty()
            .sortedBy { it.name }
        assertTrue(invalidBundles.size >= 11)
        val validMinRk = WireCodec.decodeRouteKey(
            Json.parseToJsonElement(
                File(fixturesDir, "valid/route-bundle.min.json").readText(Charsets.UTF_8),
            ).jsonObject["route_key"]!!.jsonObject,
        )
        // Open a valid plan candidate req_id first so dc_route_commit passes the E_STALE guard
        // and reaches RouteBundle schema parsing for every invalid fixture.
        DcSession.open("{}".toByteArray(Charsets.UTF_8), JniCoreApi).getOrThrow().use { s ->
            val planReq = buildPlanCandidatesRequestJson(validMinRk, planRequestId = "p-invalid-bundles", nowMonoMs = 0L)
            val planEnv = WireCodec.decodeEnvelope(s.planCandidates(planReq))
            assertTrue(planEnv is DcEnvelope.Ok, "plan_candidates failed: $planEnv")
            val firstStart = WireCodec.decodePlanCandidatesOutput(planEnv.data)
                .plannerCmds
                .filterIsInstance<PlannerCmd.Start>()
                .first()
            val finTick = WireCodec.encodeTickInput(
                nowMonoMs = 10L,
                fix = null,
                events = listOf(
                    StampedTickEvent(
                        atMonoMs = 10L,
                        payload = TickEventPayload.SearchFinished(
                            reqId = firstStart.reqId,
                            routeKey = firstStart.routeKey,
                            graphVersion = firstStart.graphVersion,
                            outcome = SearchOutcome.OK,
                            factsRef = "facts-${firstStart.reqId}",
                            engineMs = 10L,
                        ),
                    ),
                ),
            )
            assertTrue(WireCodec.decodeEnvelope(s.tick(finTick)) is DcEnvelope.Ok)

            for (file in invalidBundles) {
                val commitReq = WireCodec.buildRouteCommitRequest(
                    reqId = firstStart.reqId,
                    expectedRouteKey = null,
                    bundleJson = file.readBytes(),
                )
                val resp = WireCodec.decodeEnvelope(s.routeCommit(commitReq))
                assertTrue(
                    resp is DcEnvelope.Err && resp.code == DcErrorCodes.SCHEMA,
                    "Expected real Rust E_SCHEMA for ${file.name}, got $resp",
                )
            }
        }
    }

    // -------------------------------------------------------------------------
    // 2(a). Gate 7 route fixture replays via NavigationSession + real Rust JNI:
    //       100% screen-vs-voice maneuver ID match & 0 old-revision utterances
    // -------------------------------------------------------------------------

    @Test
    fun gate7RouteFixturesMatchScreenAndVoiceWithZeroOldRevisionSpeech() = runTest {
        ensureNativeLibraryPresent()

        val routeDir = File(repoRoot(), "core-rust/tests/fixtures/route")
        val gate7Files = routeDir
            .listFiles { f -> f.name.startsWith("gate7-") && f.name.endsWith(".json") }
            .orEmpty()
            .sortedBy { it.name }
        assertEquals(9, gate7Files.size, "Expected all 9 gate7 route fixtures")

        var totalP1ManeuverSpeeches = 0
        var totalFramesChecked = 0

        for (file in gate7Files) {
            val fx = Json.parseToJsonElement(file.readText(Charsets.UTF_8)).jsonObject
            val bundleObj = fx["bundle"]!!.jsonObject
            val bundleBytes = bundleObj.toString().toByteArray(Charsets.UTF_8)
            val ticks = fx["ticks"]!!.jsonArray

            val dispatcher = StandardTestDispatcher(testScheduler)
            val clock = MonotonicClock { testScheduler.currentTime }
            val observer = Gate7Observer()
            val rerouteStarts = CopyOnWriteArrayList<PlannerCmd.Start>()
            val initialPlanDone = AtomicBoolean(false)

            val searchExecutor = SearchExecutor { req, onComplete ->
                if (!initialPlanDone.get() && req.candidateId != null) {
                    val facts = buildMinimalFactsBytes(req.candidateId, req.graphVersion, etaMs = 600_000L)
                    onComplete(
                        SearchExecutionResult(
                            outcome = SearchOutcome.OK,
                            engineMs = 1L,
                            routeBundleJson = bundleBytes,
                            factsRef = "facts-${req.reqId}",
                            factsJson = facts,
                        ),
                    )
                } else {
                    if (req.priority == SearchPriority.REROUTE) {
                        rerouteStarts.add(req)
                    }
                    // Keep ad-hoc reroute running during pure alignment replay, matching gate7_alignment.rs.
                }
                SearchCancellationHandle {}
            }

            val session = NavigationSession(
                coreApi = JniCoreApi,
                clock = clock,
                voiceSink = observer,
                uiSink = observer,
                searchExecutor = searchExecutor,
                scope = backgroundScope,
                actorDispatcher = dispatcher,
            )

            try {
                // Commit initial route through production planCandidates -> commitPlanCandidate path.
                val committedKey = commitInitialRouteViaPlan(session, bundleObj, clock.nowMonoMs(), initialPlanDone)
                assertEquals("1", committedKey.routeRevision, "${file.name}: initial commit must assign rev 1")
                observer.activeRouteRevision = committedKey.routeRevision.toLong()
                observer.resetStepTracking()

                var prevFrameSeq = -1L
                val startTimeOffset = testScheduler.currentTime

                for (idx in ticks.indices) {
                    val tickEntry = ticks[idx].jsonObject
                    val rawInput = tickEntry["input"]!!.jsonObject
                    val typedInput = WireCodec.decodeTickInput(rawInput)
                    val targetTime = startTimeOffset + typedInput.nowMonoMs
                    if (targetTime > testScheduler.currentTime) {
                        advanceTimeBy(targetTime - testScheduler.currentTime)
                    }

                    val reroutesBefore = rerouteStarts.size
                    val fix = typedInput.fix?.copy(atMonoMs = startTimeOffset + typedInput.fix.atMonoMs)
                    val events = typedInput.events.map { ev ->
                        ev.copy(atMonoMs = startTimeOffset + ev.atMonoMs)
                    }

                    if (fix != null) {
                        session.submitFix(fix)
                    }
                    for (ev in events) {
                        session.submitEvent(ev.payload, atMonoMs = ev.atMonoMs)
                    }
                    runCurrent()

                    val latestHorizon = observer.lastHorizon
                    if (latestHorizon != null) {
                        val seq = latestHorizon["frame_seq"]!!.jsonPrimitive.long
                        assertTrue(seq >= prevFrameSeq, "${file.name} tick $idx: frame_seq regressed")
                        prevFrameSeq = seq
                        assertTrue(
                            latestHorizon["upcoming"]!!.jsonArray.size <= 3,
                            "${file.name} tick $idx: upcoming > 3",
                        )
                    }

                    val expect = tickEntry["expect"]?.takeUnless { it is JsonNull }?.jsonObject
                    if (expect != null) {
                        val wantStatus = expect["status"]?.takeUnless { it is JsonNull }?.jsonPrimitive?.content
                        if (wantStatus != null) {
                            assertNotNull(latestHorizon, "${file.name} tick $idx: expected horizon for status=$wantStatus")
                            assertEquals(
                                wantStatus,
                                latestHorizon["status"]!!.jsonPrimitive.content,
                                "${file.name} tick $idx (now=${typedInput.nowMonoMs}): status mismatch",
                            )
                        }
                        val wantReroute = expect["reroute"]?.takeUnless { it is JsonNull }?.jsonPrimitive?.content?.toBooleanStrictOrNull()
                        if (wantReroute != null) {
                            val gotReroute = rerouteStarts.size > reroutesBefore
                            assertEquals(
                                wantReroute,
                                gotReroute,
                                "${file.name} tick $idx (now=${typedInput.nowMonoMs}): reroute start mismatch",
                            )
                        }
                    }
                }

                // Gate 7 invariants across the entire replay:
                assertEquals(
                    0,
                    observer.mismatchedScreenVoiceIds.size,
                    "${file.name}: screen/voice maneuver ID mismatches: ${observer.mismatchedScreenVoiceIds}",
                )
                assertEquals(
                    0,
                    observer.oldRevisionUtterances.size,
                    "${file.name}: old-revision utterances detected: ${observer.oldRevisionUtterances}",
                )
                assertEquals(
                    0,
                    observer.duplicateP1Stages.size,
                    "${file.name}: duplicate P1 stages detected: ${observer.duplicateP1Stages}",
                )

                totalP1ManeuverSpeeches += observer.matchedP1ManeuverSpeeches.size
                totalFramesChecked += observer.horizons.size

                when (file.name) {
                    "gate7-chunk-boundary.json" -> {
                        assertEquals(
                            7,
                            observer.matchedP1ManeuverSpeeches.size,
                            "gate7-chunk-boundary must emit 3 turns * 2 + 1 arrive = 7 P1 utterances",
                        )
                        assertEquals("finished", observer.lastHorizon?.get("status")?.jsonPrimitive?.content)
                        assertTrue(rerouteStarts.isEmpty())
                    }
                    "gate7-branch-40m.json", "gate7-lateral-30m-boundary.json" -> {
                        assertEquals(1, rerouteStarts.size, "${file.name} must trigger exactly 1 reroute")
                        assertEquals("rerouting", observer.lastHorizon?.get("status")?.jsonPrimitive?.content)
                    }
                    "gate7-tunnel-recovery.json" -> {
                        assertTrue(
                            observer.horizons.any { it["status"]!!.jsonPrimitive.content == "uncertain" },
                            "gate7-tunnel-recovery must enter uncertain via next_wake_mono_ms timer",
                        )
                        assertEquals("tracking", observer.lastHorizon?.get("status")?.jsonPrimitive?.content)
                        assertTrue(rerouteStarts.isEmpty())
                    }
                    "gate7-jitter-main.json", "gate7-side-road-20m.json",
                    "gate7-off-run-reset.json", "gate7-off-lowacc-alternating.json",
                    "gate7-parallel-ambiguous.json",
                    -> {
                        assertTrue(rerouteStarts.isEmpty(), "${file.name} must have 0 false reroutes")
                    }
                }
            } finally {
                session.closeAndJoin()
            }
        }

        assertTrue(totalP1ManeuverSpeeches >= 7, "Expected >= 7 verified P1 maneuver utterances, got $totalP1ManeuverSpeeches")
        assertTrue(totalFramesChecked >= 100, "Expected >= 100 verified horizon frames, got $totalFramesChecked")
    }

    // -------------------------------------------------------------------------
    // 2(b). Off-route -> reroute -> commit -> route_changed speech (real Rust JNI)
    //       + 0 old-revision utterances after route replacement
    // -------------------------------------------------------------------------

    @Test
    fun offRouteRerouteCommitSpeaksRouteChangedWithZeroOldRevisionSpeech() = runTest {
        ensureNativeLibraryPresent()

        // Use gate7-branch-40m.json: vehicle tracks main line, then branches off to 40m -> off-route confirmed.
        val fxFile = File(repoRoot(), "core-rust/tests/fixtures/route/gate7-branch-40m.json")
        val fx = Json.parseToJsonElement(fxFile.readText(Charsets.UTF_8)).jsonObject
        val origBundleObj = fx["bundle"]!!.jsonObject
        val origBundleBytes = origBundleObj.toString().toByteArray(Charsets.UTF_8)
        // Alternate reroute bundle with 30 s shorter ETA so delta_eta_s is non-zero and route_revision is "0".
        val rerouteBundleObj = rescaleBundleEta(origBundleObj, deltaEtaMs = -30_000L)
        val rerouteBundleBytes = rerouteBundleObj.toString().toByteArray(Charsets.UTF_8)
        val ticks = fx["ticks"]!!.jsonArray

        val dispatcher = StandardTestDispatcher(testScheduler)
        val clock = MonotonicClock { testScheduler.currentTime }
        val observer = Gate7Observer()
        val initialPlanDone = AtomicBoolean(false)
        val rerouteStarted = AtomicBoolean(false)
        val rerouteReqId = AtomicReference<String?>(null)

        val searchExecutor = SearchExecutor { req, onComplete ->
            if (!initialPlanDone.get() && req.candidateId != null) {
                onComplete(
                    SearchExecutionResult(
                        outcome = SearchOutcome.OK,
                        engineMs = 5L,
                        routeBundleJson = origBundleBytes,
                        factsRef = "facts-${req.reqId}",
                        factsJson = buildMinimalFactsBytes(req.candidateId, req.graphVersion, etaMs = 600_000L),
                    ),
                )
            } else if (req.priority == SearchPriority.REROUTE) {
                rerouteStarted.set(true)
                rerouteReqId.set(req.reqId)
                backgroundScope.launch(dispatcher) {
                    delay(200L)
                    onComplete(
                        SearchExecutionResult(
                            outcome = SearchOutcome.OK,
                            engineMs = 200L,
                            routeBundleJson = rerouteBundleBytes,
                            factsRef = "facts-${req.reqId}",
                        ),
                    )
                }
            }
            SearchCancellationHandle {}
        }

        val session = NavigationSession(
            coreApi = JniCoreApi,
            clock = clock,
            voiceSink = observer,
            uiSink = observer,
            searchExecutor = searchExecutor,
            scope = backgroundScope,
            actorDispatcher = dispatcher,
        )

        try {
            val rev1Key = commitInitialRouteViaPlan(session, origBundleObj, clock.nowMonoMs(), initialPlanDone)
            assertEquals("1", rev1Key.routeRevision)
            observer.activeRouteRevision = 1L

            val startOffset = testScheduler.currentTime
            var committedAtTime = -1L

            for (idx in ticks.indices) {
                val rawInput = ticks[idx].jsonObject["input"]!!.jsonObject
                val typedInput = WireCodec.decodeTickInput(rawInput)
                val targetTime = startOffset + typedInput.nowMonoMs
                if (targetTime > testScheduler.currentTime) {
                    advanceTimeBy(targetTime - testScheduler.currentTime)
                }
                val fix = typedInput.fix?.copy(atMonoMs = startOffset + typedInput.fix.atMonoMs)
                if (fix != null) {
                    session.submitFix(fix)
                }
                runCurrent()

                if (rerouteStarted.get() && committedAtTime < 0L) {
                    // Advance past the 200ms reroute search completion -> NavigationSession receives
                    // search_finished -> Rust emits PlannerCmd.Commit -> NavigationSession auto-commits!
                    advanceTimeBy(250L)
                    runCurrent()

                    val committedKey = session.currentRouteKey
                    assertNotNull(committedKey)
                    assertEquals("2", committedKey.routeRevision, "Reroute commit must advance route_revision to 2")
                    observer.activeRouteRevision = 2L
                    committedAtTime = testScheduler.currentTime
                    break
                }
            }

            assertTrue(rerouteStarted.get(), "Off-route must trigger a REROUTE search")
            assertTrue(committedAtTime > 0L, "Reroute search must auto-commit via NavigationSession")
            assertNotNull(rerouteReqId.get())

            // Next tick on the new route (rev 2): Rust emits P1 route_changed{reason: "reroute", delta_eta_s: ...}
            // and ZERO rev-1 utterances!
            val voiceCountBeforePostCommit = observer.commands.size
            val onRouteStartFix = startFixOfBundle(rerouteBundleObj, atMonoMs = testScheduler.currentTime + 1_000L)
            advanceTimeBy(1_000L)
            session.submitFix(onRouteStartFix)
            runCurrent()

            val postCommitSpeaks = observer.commands
                .drop(voiceCountBeforePostCommit)
                .filterIsInstance<VoiceCmd.SpeakTemplate>()

            val routeChangedCmd = postCommitSpeaks.firstOrNull { it.templateId == "route_changed" }
            assertNotNull(routeChangedCmd, "Expected P1 route_changed speech after reroute commit, got: $postCommitSpeaks")
            assertEquals(VoicePriority.P1, routeChangedCmd.priority)
            assertEquals("reroute", routeChangedCmd.params["reason"]?.content)
            assertNotNull(
                routeChangedCmd.params["delta_eta_s"]?.content?.toIntOrNull(),
                "route_changed must carry integer delta_eta_s",
            )
            assertEquals(
                2L,
                parseP1TokenRouteRevision(routeChangedCmd.token),
                "route_changed token must carry new route_revision 2: ${routeChangedCmd.token}",
            )

            // Verify every post-commit P1 utterance belongs strictly to rev 2 (0 old-revision utterances).
            for (speak in postCommitSpeaks.filter { it.priority == VoicePriority.P1 }) {
                assertEquals(
                    2L,
                    parseP1TokenRouteRevision(speak.token),
                    "Old-revision P1 utterance emitted after commit: $speak",
                )
            }
            assertEquals(0, observer.oldRevisionUtterances.size)
            assertEquals(0, observer.mismatchedScreenVoiceIds.size)
        } finally {
            session.closeAndJoin()
        }
    }

    // -------------------------------------------------------------------------
    // 2(b)+tick fixtures: core-rust/tests/fixtures/tick/ replays via NavigationSession + JNI
    // -------------------------------------------------------------------------

    @Test
    fun tickFixturesRerouteHeldUncertainAndHoldExpiredAndPlanBudgetViaRealJni() = runTest {
        ensureNativeLibraryPresent()

        // --- (i) gate7-reroute-held-uncertain.json ---
        run {
            val fxFile = File(repoRoot(), "core-rust/tests/fixtures/tick/gate7-reroute-held-uncertain.json")
            val fx = Json.parseToJsonElement(fxFile.readText(Charsets.UTF_8)).jsonObject
            val steps = fx["steps"]!!.jsonArray
            val initBundleObj = steps[1].jsonObject["bundle"]!!.jsonObject
            val initBundleBytes = initBundleObj.toString().toByteArray(Charsets.UTF_8)
            val rerouteBundleObj = steps[10].jsonObject["bundle"]!!.jsonObject
            val rerouteBundleBytes = rerouteBundleObj.toString().toByteArray(Charsets.UTF_8)

            val dispatcher = StandardTestDispatcher(testScheduler)
            val clock = MonotonicClock { testScheduler.currentTime }
            val observer = Gate7Observer()
            val logs = CopyOnWriteArrayList<LogEvent>()
            val initialPlanDone = AtomicBoolean(false)
            val pendingRerouteCallback = AtomicReference<((SearchExecutionResult) -> Unit)?>(null)
            val rerouteReqId = AtomicReference<String?>(null)

            val searchExecutor = SearchExecutor { req, onComplete ->
                if (!initialPlanDone.get() && req.candidateId != null) {
                    onComplete(
                        SearchExecutionResult(
                            outcome = SearchOutcome.OK,
                            engineMs = 1L,
                            routeBundleJson = initBundleBytes,
                            factsRef = "facts-${req.reqId}",
                            factsJson = buildMinimalFactsBytes(req.candidateId, req.graphVersion, etaMs = 402_002L),
                        ),
                    )
                } else if (req.priority == SearchPriority.REROUTE) {
                    rerouteReqId.set(req.reqId)
                    pendingRerouteCallback.set(onComplete)
                }
                SearchCancellationHandle {}
            }

            val session = NavigationSession(
                coreApi = JniCoreApi,
                clock = clock,
                voiceSink = observer,
                uiSink = observer,
                searchExecutor = searchExecutor,
                scope = backgroundScope,
                actorDispatcher = dispatcher,
                logger = object : SessionLogger {
                    override fun onCoreLog(event: LogEvent) {
                        logs.add(event)
                    }
                },
            )

            try {
                val rev1 = commitInitialRouteViaPlan(session, initBundleObj, clock.nowMonoMs(), initialPlanDone)
                assertEquals("1", rev1.routeRevision)
                observer.activeRouteRevision = 1L
                val offset = testScheduler.currentTime

                // Steps 2..5: t=1000 tracking, t=2000/3000/4000 off-route -> reroute starts at t=4000
                for (stepIdx in 2..5) {
                    val input = WireCodec.decodeTickInput(steps[stepIdx].jsonObject["input"]!!.jsonObject)
                    advanceTimeBy((offset + input.nowMonoMs) - testScheduler.currentTime)
                    session.submitFix(input.fix!!.copy(atMonoMs = offset + input.fix.atMonoMs))
                    runCurrent()
                }
                assertNotNull(rerouteReqId.get(), "Reroute must start after 3 off-route fixes")

                // Step 6: t=5000 ambiguous fix between parallel carriageways -> uncertain
                run {
                    val input = WireCodec.decodeTickInput(steps[6].jsonObject["input"]!!.jsonObject)
                    advanceTimeBy((offset + input.nowMonoMs) - testScheduler.currentTime)
                    session.submitFix(input.fix!!.copy(atMonoMs = offset + input.fix.atMonoMs))
                    runCurrent()
                    assertEquals("uncertain", observer.lastHorizon?.get("status")?.jsonPrimitive?.content)
                }

                // Step 7: t=6000 reroute finishes OK while uncertain -> HELD (not committed yet!)
                run {
                    advanceTimeBy((offset + 6_000L) - testScheduler.currentTime)
                    val cb = pendingRerouteCallback.getAndSet(null)
                    assertNotNull(cb)
                    cb(
                        SearchExecutionResult(
                            outcome = SearchOutcome.OK,
                            engineMs = 2_000L,
                            routeBundleJson = rerouteBundleBytes,
                            factsRef = "facts-${rerouteReqId.get()}",
                        ),
                    )
                    runCurrent()
                    assertEquals("1", session.currentRouteKey?.routeRevision, "Commit must be held while uncertain")
                    assertTrue(
                        logs.any { it.what == "commit_held_uncertain" },
                        "Expected commit_held_uncertain log, got: ${logs.map { it.what }}",
                    )
                }

                // Step 9: t=7000 eastbound 10 m/s fix -> tracking -> Rust emits Commit -> NavigationSession auto-commits rev 2!
                run {
                    val input = WireCodec.decodeTickInput(steps[9].jsonObject["input"]!!.jsonObject)
                    advanceTimeBy((offset + input.nowMonoMs) - testScheduler.currentTime)
                    session.submitFix(input.fix!!.copy(atMonoMs = offset + input.fix.atMonoMs))
                    runCurrent()
                    assertEquals("2", session.currentRouteKey?.routeRevision, "Held reroute must commit on tracking recovery")
                    observer.activeRouteRevision = 2L
                }

                // Step 11: t=8000 next fix -> P1 route_changed(reason=reroute, rev=2), 0 old-revision utterances
                run {
                    val input = WireCodec.decodeTickInput(steps[11].jsonObject["input"]!!.jsonObject)
                    advanceTimeBy((offset + input.nowMonoMs) - testScheduler.currentTime)
                    session.submitFix(input.fix!!.copy(atMonoMs = offset + input.fix.atMonoMs))
                    runCurrent()

                    val rc = observer.commands
                        .filterIsInstance<VoiceCmd.SpeakTemplate>()
                        .firstOrNull { it.templateId == "route_changed" }
                    assertNotNull(rc, "Expected route_changed speech after held reroute commit")
                    assertEquals("reroute", rc.params["reason"]?.content)
                    assertEquals(2L, parseP1TokenRouteRevision(rc.token))
                    assertEquals(0, observer.oldRevisionUtterances.size)
                }
            } finally {
                session.closeAndJoin()
            }
        }

        // --- (ii) gate7-reroute-hold-expired.json ---
        run {
            val fxFile = File(repoRoot(), "core-rust/tests/fixtures/tick/gate7-reroute-hold-expired.json")
            val fx = Json.parseToJsonElement(fxFile.readText(Charsets.UTF_8)).jsonObject
            val steps = fx["steps"]!!.jsonArray
            val initBundleObj = steps[1].jsonObject["bundle"]!!.jsonObject
            val initBundleBytes = initBundleObj.toString().toByteArray(Charsets.UTF_8)

            val dispatcher = StandardTestDispatcher(testScheduler)
            val clock = MonotonicClock { testScheduler.currentTime }
            val observer = Gate7Observer()
            val logs = CopyOnWriteArrayList<LogEvent>()
            val initialPlanDone = AtomicBoolean(false)
            val pendingRerouteCallback = AtomicReference<((SearchExecutionResult) -> Unit)?>(null)
            val rerouteReqId = AtomicReference<String?>(null)

            val searchExecutor = SearchExecutor { req, onComplete ->
                if (!initialPlanDone.get() && req.candidateId != null) {
                    onComplete(
                        SearchExecutionResult(
                            outcome = SearchOutcome.OK,
                            engineMs = 1L,
                            routeBundleJson = initBundleBytes,
                            factsRef = "facts-${req.reqId}",
                            factsJson = buildMinimalFactsBytes(req.candidateId, req.graphVersion, etaMs = 402_002L),
                        ),
                    )
                } else if (req.priority == SearchPriority.REROUTE) {
                    rerouteReqId.set(req.reqId)
                    pendingRerouteCallback.set(onComplete)
                }
                SearchCancellationHandle {}
            }

            val session = NavigationSession(
                coreApi = JniCoreApi,
                clock = clock,
                voiceSink = observer,
                uiSink = observer,
                searchExecutor = searchExecutor,
                scope = backgroundScope,
                actorDispatcher = dispatcher,
                logger = object : SessionLogger {
                    override fun onCoreLog(event: LogEvent) {
                        logs.add(event)
                    }
                },
            )

            try {
                commitInitialRouteViaPlan(session, initBundleObj, clock.nowMonoMs(), initialPlanDone)
                val offset = testScheduler.currentTime

                // t=1000..5000 (off-route -> reroute -> uncertain)
                for (stepIdx in 2..6) {
                    val input = WireCodec.decodeTickInput(steps[stepIdx].jsonObject["input"]!!.jsonObject)
                    advanceTimeBy((offset + input.nowMonoMs) - testScheduler.currentTime)
                    session.submitFix(input.fix!!.copy(atMonoMs = offset + input.fix.atMonoMs))
                    runCurrent()
                }

                // t=6000: reroute completes while uncertain -> held
                advanceTimeBy((offset + 6_000L) - testScheduler.currentTime)
                val rid = rerouteReqId.get()!!
                pendingRerouteCallback.getAndSet(null)!!(
                    SearchExecutionResult(
                        outcome = SearchOutcome.OK,
                        engineMs = 2_000L,
                        routeBundleJson = initBundleBytes,
                        factsRef = "facts-$rid",
                    ),
                )
                runCurrent()
                assertTrue(session.hasHeldBundle(rid), "Bundle should be held while uncertain")

                // Advance to t=16001: next_wake_mono_ms fires automatically -> discarded_hold_expired!
                advanceTimeBy((offset + 16_001L) - testScheduler.currentTime)
                runCurrent()
                assertTrue(
                    logs.any { it.what == "discarded_hold_expired" },
                    "Expected discarded_hold_expired via wake timer, got: ${logs.map { it.what }}",
                )
                assertFalse(session.hasHeldBundle(rid), "Expired held bundle must be dropped")

                // Step 10 (t=17000): back to tracking -> no commit!
                val recoveryInput = WireCodec.decodeTickInput(steps[10].jsonObject["input"]!!.jsonObject)
                advanceTimeBy((offset + recoveryInput.nowMonoMs) - testScheduler.currentTime)
                session.submitFix(recoveryInput.fix!!.copy(atMonoMs = offset + recoveryInput.fix.atMonoMs))
                runCurrent()
                assertEquals("1", session.currentRouteKey?.routeRevision)
            } finally {
                session.closeAndJoin()
            }
        }

        // --- (iii) plan-budget-expired.json (planCandidates -> budget wake -> real Rust dc_rank + cancel c2) ---
        run {
            val fxFile = File(repoRoot(), "core-rust/tests/fixtures/tick/plan-budget-expired.json")
            val fx = Json.parseToJsonElement(fxFile.readText(Charsets.UTF_8)).jsonObject
            val snapshot = fx["snapshot"]!!.jsonObject
            val graphVersion = snapshot["graph_version"]!!.jsonPrimitive.content

            val dispatcher = StandardTestDispatcher(testScheduler)
            val clock = MonotonicClock { testScheduler.currentTime }
            val voice = RecordingVoiceSink()
            val ui = RecordingUiSink()
            val cancelledReqIds = CopyOnWriteArrayList<String>()
            val startedCandidates = CopyOnWriteArrayList<String>()

            val searchExecutor = SearchExecutor { req, onComplete ->
                val cid = req.candidateId ?: req.reqId
                startedCandidates.add(cid)
                if (cid == "c1") {
                    backgroundScope.launch(dispatcher) {
                        delay(2_000L)
                        onComplete(
                            SearchExecutionResult(
                                outcome = SearchOutcome.OK,
                                engineMs = 2_000L,
                                routeBundleJson = File(repoRoot(), "schema/fixtures/valid/route-bundle.min.json").readBytes(),
                                factsRef = "facts-${req.reqId}",
                                factsJson = buildMinimalFactsBytes("c1", graphVersion, etaMs = 600_000L),
                            ),
                        )
                    }
                    SearchCancellationHandle { cancelledReqIds.add(req.reqId) }
                } else {
                    // c2 stalls past the 8000 ms long comparison budget; finishes only after cancel at 9000ms.
                    val cancelled = AtomicBoolean(false)
                    backgroundScope.launch(dispatcher) {
                        delay(7_000L)
                        onComplete(
                            SearchExecutionResult(
                                outcome = if (cancelled.get()) SearchOutcome.CANCELLED else SearchOutcome.OK,
                                engineMs = 7_000L,
                            ),
                        )
                    }
                    SearchCancellationHandle {
                        cancelled.set(true)
                        cancelledReqIds.add(req.reqId)
                    }
                }
            }

            val session = NavigationSession(
                coreApi = JniCoreApi,
                clock = clock,
                voiceSink = voice,
                uiSink = ui,
                searchExecutor = searchExecutor,
                scope = backgroundScope,
                actorDispatcher = dispatcher,
            )

            try {
                val planReqBytes = buildJsonObject {
                    put("now_mono_ms", clock.nowMonoMs())
                    put("snapshot", snapshot)
                }.toString().toByteArray(Charsets.UTF_8)

                val planResp = session.planCandidates(planReqBytes).await()
                assertTrue(WireCodec.decodeEnvelope(planResp) is DcEnvelope.Ok)
                assertEquals(listOf("c1"), startedCandidates.toList())

                // At +2000ms: c1 finishes -> Stage 2 planCandidates with baseline_facts starts c2
                advanceTimeBy(2_000L)
                runCurrent()
                val stage2ReqBytes = buildJsonObject {
                    put("now_mono_ms", clock.nowMonoMs())
                    put("snapshot", snapshot)
                    put(
                        "baseline_facts",
                        buildJsonArray {
                            add(Json.parseToJsonElement(String(buildMinimalFactsBytes("c1", graphVersion, etaMs = 600_000L), Charsets.UTF_8)))
                        },
                    )
                }.toString().toByteArray(Charsets.UTF_8)
                val stage2Resp = session.planCandidates(stage2ReqBytes).await()
                assertTrue(WireCodec.decodeEnvelope(stage2Resp) is DcEnvelope.Ok)
                assertEquals(listOf("c1", "c2"), startedCandidates.toList())
                assertTrue(ui.rankResults.isEmpty())

                // At +8000ms: comparison budget expires automatically via wake timer -> dc_rank called + c2 cancelled!
                advanceTimeBy(6_000L)
                runCurrent()
                assertEquals(1, ui.rankResults.size, "Expected real Rust dc_rank output on budget expiry")
                val (planId, rankBytes) = ui.rankResults.single()
                assertEquals("p1", planId)
                val rankObj = Json.parseToJsonElement(String(rankBytes, Charsets.UTF_8)).jsonObject
                assertEquals("c1", rankObj["baseline_id"]!!.jsonPrimitive.content)
                assertEquals(1, rankObj["ranked"]!!.jsonArray.size)
                assertEquals(listOf("r2"), cancelledReqIds.toList())
            } finally {
                session.closeAndJoin()
            }
        }
    }

    // -------------------------------------------------------------------------
    // 2(c). Fake-injected E_PANIC -> real Rust dc_session_new(resume) recovery
    //       + 2nd consecutive E_PANIC -> halted + Google Maps fallback
    // -------------------------------------------------------------------------

    @Test
    fun injectedPanicRecoversWithRealRustResumeAndPreservesRouteRevision() = runTest {
        ensureNativeLibraryPresent()

        val fxFile = File(repoRoot(), "core-rust/tests/fixtures/route/gate7-chunk-boundary.json")
        val fx = Json.parseToJsonElement(fxFile.readText(Charsets.UTF_8)).jsonObject
        val bundleObj = fx["bundle"]!!.jsonObject
        val bundleBytes = bundleObj.toString().toByteArray(Charsets.UTF_8)
        val ticks = fx["ticks"]!!.jsonArray

        val faultApi = FaultInjectingJniCoreApi(delegate = JniCoreApi)
        val dispatcher = StandardTestDispatcher(testScheduler)
        val clock = MonotonicClock { testScheduler.currentTime }
        val observer = Gate7Observer()
        val initialPlanDone = AtomicBoolean(false)

        val searchExecutor = SearchExecutor { req, onComplete ->
            if (!initialPlanDone.get() && req.candidateId != null) {
                onComplete(
                    SearchExecutionResult(
                        outcome = SearchOutcome.OK,
                        engineMs = 1L,
                        routeBundleJson = bundleBytes,
                        factsRef = "facts-${req.reqId}",
                        factsJson = buildMinimalFactsBytes(req.candidateId, req.graphVersion, etaMs = 600_000L),
                    ),
                )
            }
            SearchCancellationHandle {}
        }

        val session = NavigationSession(
            coreApi = faultApi,
            clock = clock,
            voiceSink = observer,
            uiSink = observer,
            searchExecutor = searchExecutor,
            scope = backgroundScope,
            actorDispatcher = dispatcher,
        )

        try {
            // 1. Load initial route (rev 1) via real Rust JNI.
            val rev1 = commitInitialRouteViaPlan(session, bundleObj, clock.nowMonoMs(), initialPlanDone)
            assertEquals("1", rev1.routeRevision)
            observer.activeRouteRevision = 1L
            assertEquals(1, faultApi.openedHandles.size)
            val firstHandle = faultApi.openedHandles[0]

            // 2. Set the 4 resendable states (history_consent, call_state, audio_focus_lost, thermal).
            val startOffset = testScheduler.currentTime
            session.submitEvent(TickEventPayload.HistoryConsent(true), atMonoMs = startOffset + 100L)
            session.submitEvent(TickEventPayload.CallState(true), atMonoMs = startOffset + 110L)
            session.submitEvent(TickEventPayload.AudioFocusLost, atMonoMs = startOffset + 120L)
            session.submitEvent(TickEventPayload.Thermal(ThermalStatus.SEVERE), atMonoMs = startOffset + 130L)
            advanceTimeBy(150L)
            runCurrent()

            // 3. Replay first 5 fixes normally to enter `tracking` on real Rust.
            for (idx in 1..5) {
                val input = WireCodec.decodeTickInput(ticks[idx].jsonObject["input"]!!.jsonObject)
                advanceTimeBy((startOffset + input.nowMonoMs) - testScheduler.currentTime)
                session.submitFix(input.fix!!.copy(atMonoMs = startOffset + input.fix.atMonoMs))
                runCurrent()
            }
            assertEquals("tracking", observer.lastHorizon?.get("status")?.jsonPrimitive?.content)

            // 4. Arm a single fake E_PANIC on the very next dc_tick call.
            faultApi.remainingTickPanics.set(1)
            val stopAllBefore = observer.stopAllCount
            val horizonsBeforePanic = observer.horizons.size

            val panicTickInput = WireCodec.decodeTickInput(ticks[6].jsonObject["input"]!!.jsonObject)
            advanceTimeBy((startOffset + panicTickInput.nowMonoMs) - testScheduler.currentTime)
            session.submitFix(panicTickInput.fix!!.copy(atMonoMs = startOffset + panicTickInput.fix.atMonoMs))
            runCurrent()

            // Verify real Rust panic recovery + resume semantics:
            // Note: native handles are heap pointers, so the allocator may legally reuse the freed
            // address for the recreated DcSession; assert the exact free-before-recreate sequence instead.
            assertEquals(NavigationSession.LifecycleState.ACTIVE, session.state)
            assertEquals(stopAllBefore + 1, observer.stopAllCount, "VoiceSink.stopAll() must run on E_PANIC")
            assertEquals(2, faultApi.openedHandles.size, "Must open a fresh real Rust session with resume")
            val resumedHandle = faultApi.openedHandles[1]
            assertNotEquals(0L, resumedHandle)
            assertEquals(
                listOf("new:$firstHandle", "free:$firstHandle", "new:$resumedHandle"),
                faultApi.lifecycleEvents.toList(),
                "Panicked handle must be freed before recreating the resumed session",
            )
            assertEquals(0, faultApi.callsOnFreedHandle.size, "Panicked handle must never be reused")

            // Verify the resume config passed to real Rust carried the exact route_key (rev 1) and bundle.
            val resumeConfig = faultApi.sessionNewConfigs[1]
            val resumeObj = resumeConfig["resume"]?.jsonObject
            assertNotNull(resumeObj, "Second dc_session_new must carry resume{route_bundle, route_key}")
            assertEquals(rev1, WireCodec.decodeRouteKey(resumeObj["route_key"]!!.jsonObject))

            // Verify real Rust started the resumed session in `uncertain` preserving route_revision "1"
            // and ManeuverId.route_key == rev 1, and received all 4 re-sent device/user states.
            assertTrue(observer.horizons.size > horizonsBeforePanic, "Resumed session must emit an uncertain horizon")
            val resumedHorizon = observer.lastHorizon!!
            assertEquals("uncertain", resumedHorizon["status"]!!.jsonPrimitive.content)
            assertEquals(rev1, WireCodec.decodeRouteKey(resumedHorizon["route_key"]!!.jsonObject))
            val resumedUpcoming = resumedHorizon["upcoming"]!!.jsonArray
            assertTrue(resumedUpcoming.isNotEmpty())
            for (entry in resumedUpcoming) {
                val mRouteKey = WireCodec.decodeRouteKey(
                    entry.jsonObject["maneuver"]!!.jsonObject["id"]!!.jsonObject["route_key"]!!.jsonObject,
                )
                assertEquals(rev1, mRouteKey, "Resumed ManeuverId.route_key must stay rev 1")
            }

            val resendTick = faultApi.ticksBySessionGeneration[2]?.firstOrNull()
            assertNotNull(resendTick, "Resumed session generation #2 must receive state-resend tick")
            val resentKinds = resendTick["events"]!!.jsonArray.map { it.jsonObject["kind"]!!.jsonPrimitive.content }.toSet()
            assertEquals(
                setOf("history_consent", "call_state", "audio_focus_lost", "thermal"),
                resentKinds,
                "All 4 resendable states must be sent to resumed Rust session",
            )

            // 5. Continue replaying the rest of gate7-chunk-boundary.json on the resumed real Rust session:
            //    returns to `tracking` on the very next fix and finishes cleanly with 100% Gate 7 match!
            for (idx in 7 until ticks.size) {
                val input = WireCodec.decodeTickInput(ticks[idx].jsonObject["input"]!!.jsonObject)
                advanceTimeBy((startOffset + input.nowMonoMs) - testScheduler.currentTime)
                val fix = input.fix?.copy(atMonoMs = startOffset + input.fix.atMonoMs)
                if (fix != null) {
                    session.submitFix(fix)
                }
                runCurrent()
                if (idx == 7) {
                    assertEquals(
                        "tracking",
                        observer.lastHorizon?.get("status")?.jsonPrimitive?.content,
                        "First on-route fix after resume must return real Rust to tracking",
                    )
                }
            }

            assertEquals("finished", observer.lastHorizon?.get("status")?.jsonPrimitive?.content)
            assertEquals("1", session.currentRouteKey?.routeRevision)
            assertEquals(7, observer.matchedP1ManeuverSpeeches.size)
            assertEquals(0, observer.mismatchedScreenVoiceIds.size)
            assertEquals(0, observer.oldRevisionUtterances.size)
            assertEquals(0, observer.duplicateP1Stages.size)
        } finally {
            session.closeAndJoin()
        }

        // 6. Verify 2 consecutive fake E_PANICs halt recreation and trigger Google Maps fallback once stopped.
        run {
            val faultApi2 = FaultInjectingJniCoreApi(delegate = JniCoreApi)
            val dispatcher2 = StandardTestDispatcher(testScheduler)
            val clock2 = MonotonicClock { testScheduler.currentTime }
            val voice2 = RecordingVoiceSink()
            val ui2 = RecordingUiSink()
            val planDone2 = AtomicBoolean(false)

            val session2 = NavigationSession(
                coreApi = faultApi2,
                clock = clock2,
                voiceSink = voice2,
                uiSink = ui2,
                searchExecutor = SearchExecutor { req, onComplete ->
                    if (!planDone2.get() && req.candidateId != null) {
                        onComplete(
                            SearchExecutionResult(
                                outcome = SearchOutcome.OK,
                                engineMs = 1L,
                                routeBundleJson = bundleBytes,
                                factsRef = "facts-${req.reqId}",
                                factsJson = buildMinimalFactsBytes(req.candidateId, req.graphVersion, etaMs = 600_000L),
                            ),
                        )
                    }
                    SearchCancellationHandle {}
                },
                scope = backgroundScope,
                actorDispatcher = dispatcher2,
            )

            try {
                commitInitialRouteViaPlan(session2, bundleObj, clock2.nowMonoMs(), planDone2)
                val offset = testScheduler.currentTime
                // Establish driving speed (> 50 cm/s) first.
                val drivingFix = WireCodec.decodeTickInput(ticks[1].jsonObject["input"]!!.jsonObject).fix!!
                advanceTimeBy(1_000L)
                session2.submitFix(drivingFix.copy(atMonoMs = offset + 1_000L))
                runCurrent()

                // Inject 2 consecutive panics: 1st triggers resume, 2nd (on state-resend tick) halts.
                faultApi2.remainingTickPanics.set(2)
                advanceTimeBy(1_000L)
                session2.submitFix(drivingFix.copy(atMonoMs = offset + 2_000L))
                runCurrent()

                assertEquals(NavigationSession.LifecycleState.HALTED_AFTER_PANIC, session2.state)
                assertEquals(0, ui2.fallbackCount, "Must not show fallback while moving")

                // Vehicle stops -> Google Maps fallback triggered once.
                advanceTimeBy(1_000L)
                session2.submitFix(drivingFix.copy(atMonoMs = offset + 3_000L, speedCmS = 0L))
                runCurrent()
                assertEquals(1, ui2.fallbackCount)
                assertEquals(0, faultApi2.callsOnFreedHandle.size)
            } finally {
                session2.closeAndJoin()
            }
        }
    }

    @Test
    fun planCandidatesBudgetDeadlineMsThroughRealJni() {
        ensureNativeLibraryPresent()

        val noDeadlineSnap = Json.parseToJsonElement(
            File(repoRoot(), "schema/fixtures/valid/trip-plan-snapshot.no-deadline.json").readText(Charsets.UTF_8),
        ).jsonObject
        val nullDeadlineSnap = Json.parseToJsonElement(
            File(repoRoot(), "schema/fixtures/invalid/trip-plan-snapshot.null-deadline.json").readText(Charsets.UTF_8),
        ).jsonObject

        fun snapshotWithDeadline(deadlineMs: Long?): JsonObject = buildJsonObject {
            for ((k, v) in noDeadlineSnap) {
                if (k == "budget") {
                    put(
                        k,
                        buildJsonObject {
                            put("max_requests", 5)
                            if (deadlineMs != null) {
                                put("deadline_ms", deadlineMs)
                            }
                        },
                    )
                } else {
                    put(k, v)
                }
            }
        }

        // 1. Shortened (long 8000 -> 1500): next_wake = now + 1500, comparison_budget_shortened logged, expires at now + 1500
        DcSession.open("{}".toByteArray(Charsets.UTF_8), JniCoreApi).getOrThrow().use { s ->
            val req = buildJsonObject {
                put("now_mono_ms", 100L)
                put("snapshot", snapshotWithDeadline(1_500L))
            }.toString().toByteArray(Charsets.UTF_8)
            val env = WireCodec.decodeEnvelope(s.planCandidates(req))
            assertTrue(env is DcEnvelope.Ok, "shortened plan_candidates failed: $env")
            val data = (env as DcEnvelope.Ok).data.jsonObject
            assertEquals(1_600L, data["next_wake_mono_ms"]!!.jsonPrimitive.long)
            val logWhats = data["log"]!!.jsonArray.map { it.jsonObject["what"]!!.jsonPrimitive.content }
            assertTrue("comparison_budget_shortened" in logWhats, "expected shortening log: $logWhats")

            val tickBefore = WireCodec.decodeEnvelope(
                s.tick(WireCodec.encodeTickInput(nowMonoMs = 1_599L, fix = null, events = emptyList())),
            ) as DcEnvelope.Ok
            assertTrue(tickBefore.data.jsonObject["planner_cmds"]!!.jsonArray.isEmpty())

            val tickAt = WireCodec.decodeEnvelope(
                s.tick(WireCodec.encodeTickInput(nowMonoMs = 1_600L, fix = null, events = emptyList())),
            ) as DcEnvelope.Ok
            val cmds = tickAt.data.jsonObject["planner_cmds"]!!.jsonArray
            assertTrue(
                cmds.any {
                    it.jsonObject["cmd"]?.jsonPrimitive?.content == "rank" &&
                        it.jsonObject["reason"]?.jsonPrimitive?.content == "budget_expired"
                },
                "expected rank budget_expired at 1600: $cmds",
            )
        }

        // 2. Exact class budget (short 3000 == 3000): no shortening log
        DcSession.open("{}".toByteArray(Charsets.UTF_8), JniCoreApi).getOrThrow().use { s ->
            val req = buildJsonObject {
                put("now_mono_ms", 100L)
                put("eta_estimate_s", 1_799L)
                put("snapshot", snapshotWithDeadline(3_000L))
            }.toString().toByteArray(Charsets.UTF_8)
            val env = WireCodec.decodeEnvelope(s.planCandidates(req)) as DcEnvelope.Ok
            val data = env.data.jsonObject
            assertEquals(3_100L, data["next_wake_mono_ms"]!!.jsonPrimitive.long)
            val logWhats = data["log"]!!.jsonArray.map { it.jsonObject["what"]!!.jsonPrimitive.content }
            assertFalse("comparison_budget_shortened" in logWhats, "unexpected shortening log: $logWhats")
        }

        // 3. Expired at start (deadline_ms == 0): immediate rank{[], budget_expired} with no start
        DcSession.open("{}".toByteArray(Charsets.UTF_8), JniCoreApi).getOrThrow().use { s ->
            val req = buildJsonObject {
                put("now_mono_ms", 100L)
                put("snapshot", snapshotWithDeadline(0L))
            }.toString().toByteArray(Charsets.UTF_8)
            val env = WireCodec.decodeEnvelope(s.planCandidates(req)) as DcEnvelope.Ok
            val data = env.data.jsonObject
            assertTrue(data["candidates"]!!.jsonArray.isEmpty())
            val cmds = data["planner_cmds"]!!.jsonArray
            assertEquals(1, cmds.size, "expected only rank command: $cmds")
            assertEquals("rank", cmds[0].jsonObject["cmd"]!!.jsonPrimitive.content)
            assertEquals("budget_expired", cmds[0].jsonObject["reason"]!!.jsonPrimitive.content)
            assertTrue(cmds[0].jsonObject["facts_refs"]!!.jsonArray.isEmpty())
            val logWhats = data["log"]!!.jsonArray.map { it.jsonObject["what"]!!.jsonPrimitive.content }
            assertTrue("comparison_budget_shortened" in logWhats)
            assertTrue("comparison_budget_expired" in logWhats)
        }

        // 4. Omitted deadline_ms: full long 8000 ms budget, no shortening log
        DcSession.open("{}".toByteArray(Charsets.UTF_8), JniCoreApi).getOrThrow().use { s ->
            val req = buildJsonObject {
                put("now_mono_ms", 100L)
                put("snapshot", noDeadlineSnap)
            }.toString().toByteArray(Charsets.UTF_8)
            val env = WireCodec.decodeEnvelope(s.planCandidates(req)) as DcEnvelope.Ok
            val data = env.data.jsonObject
            assertEquals(8_100L, data["next_wake_mono_ms"]!!.jsonPrimitive.long)
            val logWhats = data["log"]!!.jsonArray.map { it.jsonObject["what"]!!.jsonPrimitive.content }
            assertFalse("comparison_budget_shortened" in logWhats)
        }

        // 5. null deadline_ms: rejected with E_SCHEMA
        DcSession.open("{}".toByteArray(Charsets.UTF_8), JniCoreApi).getOrThrow().use { s ->
            val req = buildJsonObject {
                put("now_mono_ms", 100L)
                put("snapshot", nullDeadlineSnap)
            }.toString().toByteArray(Charsets.UTF_8)
            val env = WireCodec.decodeEnvelope(s.planCandidates(req))
            assertTrue(env is DcEnvelope.Err && env.code == "E_SCHEMA", "expected E_SCHEMA for null deadline_ms: $env")
        }
    }

    // -------------------------------------------------------------------------
    // Helpers
    // -------------------------------------------------------------------------

    private suspend fun TestScope.commitInitialRouteViaPlan(
        session: NavigationSession,
        bundleObj: JsonObject,
        nowMonoMs: Long,
        initialPlanDone: AtomicBoolean,
    ): RouteKey {
        val rk = WireCodec.decodeRouteKey(bundleObj["route_key"]!!.jsonObject)
        val planReq = buildPlanCandidatesRequestJson(rk, planRequestId = "plan-init", nowMonoMs = nowMonoMs)
        val planDeferred = session.planCandidates(planReq)
        runCurrent()
        val planEnv = WireCodec.decodeEnvelope(planDeferred.await())
        assertTrue(planEnv is DcEnvelope.Ok, "Initial planCandidates failed: $planEnv")
        val planOut = WireCodec.decodePlanCandidatesOutput(planEnv.data)
        val firstStart = planOut.plannerCmds.filterIsInstance<PlannerCmd.Start>().first()
        runCurrent()
        initialPlanDone.set(true)

        val commitDeferred = session.commitPlanCandidate(firstStart.reqId)
        runCurrent()
        val outcome = commitDeferred.await()
        assertTrue(outcome is RouteCommitOutcome.Committed, "Initial commitPlanCandidate failed: $outcome")
        return outcome.routeKey
    }

    private fun ensureNativeLibraryPresent() {
        val libDir = System.getProperty("dc.core.nativeLibDir")
            ?: File(repoRoot(), "core-rust/target/debug").canonicalFile.absolutePath
        val osName = System.getProperty("os.name").lowercase()
        val libName = if (osName.contains("mac") || osName.contains("darwin")) "libdc_core.dylib" else "libdc_core.so"
        val libFile = File(libDir, libName)
        assertTrue(
            libFile.isFile,
            "Native Rust JNI library not found at ${libFile.absolutePath}. Run `bash core-rust/scripts/build-jni-host.sh` first.",
        )
    }

    private fun repoRoot(): File {
        val fromProp = System.getProperty("dc.core.repoRoot")
        val root = if (!fromProp.isNullOrBlank()) File(fromProp) else File("../../..")
        return root.canonicalFile
    }

    private fun buildPlanCandidatesRequestJson(
        routeKey: RouteKey,
        planRequestId: String,
        nowMonoMs: Long,
        etaEstimateS: Long = 1_200L,
    ): ByteArray = buildJsonObject {
        put("now_mono_ms", nowMonoMs)
        put("eta_estimate_s", etaEstimateS)
        put(
            "snapshot",
            buildJsonObject {
                put("schema_version", 1)
                put("trip_id", routeKey.tripId)
                put("trip_revision", routeKey.tripRevision)
                put("plan_request_id", planRequestId)
                put("graph_version", routeKey.graphVersion)
                put("policy_version", "pol-1")
                put("origin", buildJsonObject { put("lat", 35.0); put("lon", 139.0) })
                put(
                    "destination",
                    buildJsonObject {
                        put("display_point", buildJsonObject { put("lat", 35.1); put("lon", 139.1) })
                    },
                )
                put("vias", buildJsonArray {})
                put(
                    "vehicle",
                    buildJsonObject {
                        put("profile", "standard_car")
                        put("width_mm", 1695)
                        put("height_mm", 1550)
                    },
                )
                put("avoid", buildJsonObject { put("toll", false); put("ferry", true) })
                put("depart_at_unix_s", 1_795_000_000L)
                put(
                    "budget",
                    buildJsonObject {
                        put("max_requests", 1)
                        put("deadline_ms", 3_000)
                    },
                )
            },
        )
    }.toString().toByteArray(Charsets.UTF_8)

    private fun buildMinimalFactsBytes(
        candidateId: String,
        graphVersion: String,
        etaMs: Long,
    ): ByteArray {
        val template = Json.parseToJsonElement(
            File(repoRoot(), "schema/fixtures/valid/candidate-facts.min.json").readText(Charsets.UTF_8),
        ).jsonObject
        val customized = buildJsonObject {
            for ((k, v) in template) {
                when (k) {
                    "candidate_id" -> put(k, candidateId)
                    "graph_version" -> put(k, graphVersion)
                    "eta_ms" -> put(k, etaMs)
                    else -> put(k, v)
                }
            }
        }
        return customized.toString().toByteArray(Charsets.UTF_8)
    }

    private fun rescaleBundleEta(bundleObj: JsonObject, deltaEtaMs: Long): JsonObject {
        val oldEta = bundleObj["eta_ms"]!!.jsonPrimitive.long
        val newEta = (oldEta + deltaEtaMs).coerceAtLeast(10_000L)
        val totalLen = bundleObj["length_cm"]!!.jsonPrimitive.long.coerceAtLeast(1L)
        return buildJsonObject {
            for ((k, v) in bundleObj) {
                when (k) {
                    "eta_ms" -> put(k, newEta)
                    "legs" -> {
                        put(
                            k,
                            buildJsonArray {
                                for (legEl in v.jsonArray) {
                                    val legObj = legEl.jsonObject
                                    val legStart = legObj["along_route_start_cm"]!!.jsonPrimitive.long
                                    val alongByPt = mutableMapOf<Int, Long>()
                                    for (chEl in legObj["chunks"]!!.jsonArray) {
                                        val chObj = chEl.jsonObject
                                        val firstIdx = chObj["first_shape_index"]!!.jsonPrimitive.int
                                        val segAlong = chObj["seg_along_cm"]!!.jsonArray
                                        for (i in segAlong.indices) {
                                            alongByPt[firstIdx + i] = segAlong[i].jsonPrimitive.long
                                        }
                                    }
                                    val edges = legObj["edges"]!!.jsonArray
                                    add(
                                        buildJsonObject {
                                            for ((lk, lv) in legObj) {
                                                if (lk == "edges") {
                                                    put(
                                                        lk,
                                                        buildJsonArray {
                                                            edges.forEachIndexed { idx, edgeEl ->
                                                                val eObj = edgeEl.jsonObject
                                                                val toPt = eObj["to_pt"]!!.jsonPrimitive.int
                                                                val endAlong = legStart + alongByPt.getValue(toPt)
                                                                val cumTime = if (idx == edges.lastIndex && legEl == v.jsonArray.last()) {
                                                                    newEta
                                                                } else {
                                                                    (newEta * endAlong / totalLen).coerceAtLeast(1L)
                                                                }
                                                                add(
                                                                    buildJsonObject {
                                                                        for ((ek, ev) in eObj) {
                                                                            if (ek == "cum_time_ms") put(ek, cumTime) else put(ek, ev)
                                                                        }
                                                                    },
                                                                )
                                                            }
                                                        },
                                                    )
                                                } else {
                                                    put(lk, lv)
                                                }
                                            }
                                        },
                                    )
                                }
                            },
                        )
                    }
                    else -> put(k, v)
                }
            }
        }
    }

    private fun startFixOfBundle(bundleObj: JsonObject, atMonoMs: Long): Fix {
        val origin = bundleObj["legs"]!!.jsonArray[0]
            .jsonObject["chunks"]!!.jsonArray[0]
            .jsonObject["origin_e7"]!!.jsonObject
        return Fix(
            atMonoMs = atMonoMs,
            latE7 = origin["lat"]!!.jsonPrimitive.int,
            lonE7 = origin["lon"]!!.jsonPrimitive.int,
            accCm = 500L,
            bearingCdeg = 9_000,
            speedCmS = 1_500L,
        )
    }

    private data class ParsedP1ManeuverToken(
        val tripId: String,
        val tripRevision: Long,
        val routeRevision: Long,
        val legIndex: Long,
        val ordinal: Long,
        val stage: String,
        val generation: Long,
    )

    private fun parseP1ManeuverToken(token: String): ParsedP1ManeuverToken? {
        if (!token.startsWith("p1:")) return null
        val rest = token.removePrefix("p1:")
        val parts = rest.split(':')
        if (parts.size < 7) return null
        val generation = parts[parts.size - 1].toLongOrNull() ?: return null
        val stage = parts[parts.size - 2]
        if (stage !in setOf("prepare", "now", "arrive")) return null
        val ordinal = parts[parts.size - 3].toLongOrNull() ?: return null
        val legIndex = parts[parts.size - 4].toLongOrNull() ?: return null
        val routeRevision = parts[parts.size - 5].toLongOrNull() ?: return null
        val tripRevision = parts[parts.size - 6].toLongOrNull() ?: return null
        val tripId = parts.subList(0, parts.size - 6).joinToString(":")
        return ParsedP1ManeuverToken(
            tripId = tripId,
            tripRevision = tripRevision,
            routeRevision = routeRevision,
            legIndex = legIndex,
            ordinal = ordinal,
            stage = stage,
            generation = generation,
        )
    }

    private fun parseP1TokenRouteRevision(token: String): Long? {
        parseP1ManeuverToken(token)?.let { return it.routeRevision }
        if (!token.startsWith("p1:")) return null
        val parts = token.removePrefix("p1:").split(':')
        if (parts.size < 6) return null
        if (parts[parts.size - 3] != "route_changed") return null
        return parts[parts.size - 4].toLongOrNull()
    }

    /**
     * Gate 7 observer verifying real-time single-source screen/voice alignment on every emitted command.
     */
    private inner class Gate7Observer : VoiceSink, UiSink {
        val horizons = CopyOnWriteArrayList<JsonObject>()
        val commands = CopyOnWriteArrayList<VoiceCmd>()
        val matchedP1ManeuverSpeeches = CopyOnWriteArrayList<ParsedP1ManeuverToken>()
        val mismatchedScreenVoiceIds = CopyOnWriteArrayList<String>()
        val oldRevisionUtterances = CopyOnWriteArrayList<String>()
        val duplicateP1Stages = CopyOnWriteArrayList<String>()
        private val seenStages = HashSet<String>()

        @Volatile
        var lastHorizon: JsonObject? = null
            private set

        @Volatile
        var activeRouteRevision: Long? = null

        var stopAllCount: Int = 0
            private set

        fun resetStepTracking() {
            horizons.clear()
            commands.clear()
            matchedP1ManeuverSpeeches.clear()
            mismatchedScreenVoiceIds.clear()
            oldRevisionUtterances.clear()
            duplicateP1Stages.clear()
            seenStages.clear()
            lastHorizon = null
        }

        override fun onHorizon(horizon: JsonObject) {
            lastHorizon = horizon
            horizons.add(horizon)
        }

        override fun execute(cmd: VoiceCmd) {
            commands.add(cmd)
            if (cmd is VoiceCmd.SpeakTemplate && cmd.priority == VoicePriority.P1) {
                val activeRev = activeRouteRevision
                val tokenRev = parseP1TokenRouteRevision(cmd.token)
                if (activeRev != null && tokenRev != null && tokenRev != activeRev) {
                    oldRevisionUtterances.add("token=${cmd.token} (expected rev=$activeRev)")
                }
                val parsed = parseP1ManeuverToken(cmd.token)
                if (parsed != null) {
                    val h = lastHorizon
                    val upcoming = h?.get("upcoming")?.jsonArray
                    if (upcoming == null || upcoming.isEmpty()) {
                        mismatchedScreenVoiceIds.add("token=${cmd.token} without upcoming[0]")
                    } else {
                        val headId = upcoming[0].jsonObject["maneuver"]!!.jsonObject["id"]!!.jsonObject
                        val headRev = headId["route_key"]!!.jsonObject["route_revision"]!!.jsonPrimitive.content.toLong()
                        val headLeg = headId["leg_index"]!!.jsonPrimitive.long
                        val headOrd = headId["ordinal"]!!.jsonPrimitive.long
                        if (parsed.routeRevision != headRev || parsed.legIndex != headLeg || parsed.ordinal != headOrd) {
                            mismatchedScreenVoiceIds.add(
                                "voice=(rev=${parsed.routeRevision},leg=${parsed.legIndex},ord=${parsed.ordinal}) " +
                                    "!= screen=(rev=$headRev,leg=$headLeg,ord=$headOrd)",
                            )
                        } else {
                            matchedP1ManeuverSpeeches.add(parsed)
                        }
                    }
                    val stageKey = "${parsed.routeRevision}:${parsed.legIndex}:${parsed.ordinal}:${parsed.stage}"
                    if (!seenStages.add(stageKey)) {
                        duplicateP1Stages.add(cmd.token)
                    }
                }
            }
        }

        override fun stopAll() {
            stopAllCount += 1
        }
    }

    /**
     * Real Rust JNI end-to-end coverage of the remaining 3 avoid-chip items (04 §4.3 / 03 §5):
     * (1) `accepted_avoid_transitions` on `commitPlanCandidate` + `E_PANIC` `resume` re-supply,
     * (2) `avoid_offer.summary.avoided.{unprotected_right, narrow_m}` = `base_facts - alt_facts`,
     * (3) `dc_avoid_offer_eval.max_detour_ratio_permille` tightening + `E_SCHEMA` out of range.
     */
    @Test
    fun avoidChipRemainingThreeItemsThroughRealRustJni() = runTest {
        val fixturesDir = File(repoRoot(), "schema/fixtures")

        // Validate route-bundle.commit-request.* fixtures directly against real Rust dc_route_commit
        val validCommitFixtures = File(fixturesDir, "valid")
            .listFiles { f -> f.name.startsWith("route-bundle.commit-request.") && f.name.endsWith(".json") }
            .orEmpty()
            .sortedBy { it.name }
        assertTrue(validCommitFixtures.size >= 2)
        for (file in validCommitFixtures) {
            val rawObj = Json.parseToJsonElement(file.readText(Charsets.UTF_8)).jsonObject
            val rk = WireCodec.decodeRouteKey(rawObj["bundle"]!!.jsonObject["route_key"]!!.jsonObject)
            DcSession.open("{}".toByteArray(Charsets.UTF_8), JniCoreApi).getOrThrow().use { s ->
                val planReq = buildPlanCandidatesRequestJson(rk, planRequestId = "p-commit-fx", nowMonoMs = 0L)
                val planOut = WireCodec.decodePlanCandidatesOutput(
                    (WireCodec.decodeEnvelope(s.planCandidates(planReq)) as DcEnvelope.Ok).data,
                )
                val firstStart = planOut.plannerCmds.filterIsInstance<PlannerCmd.Start>().first()
                s.tick(
                    WireCodec.encodeTickInput(
                        nowMonoMs = 10L,
                        fix = null,
                        events = listOf(
                            StampedTickEvent(
                                atMonoMs = 10L,
                                payload = TickEventPayload.SearchFinished(
                                    reqId = firstStart.reqId,
                                    routeKey = firstStart.routeKey,
                                    graphVersion = firstStart.graphVersion,
                                    outcome = SearchOutcome.OK,
                                    factsRef = "f-${firstStart.reqId}",
                                    engineMs = 10L,
                                ),
                            ),
                        ),
                    ),
                )
                val patched = buildJsonObject {
                    for ((k, v) in rawObj) {
                        if (k == "req_id") put(k, firstStart.reqId) else put(k, v)
                    }
                }
                val env = WireCodec.decodeEnvelope(s.routeCommit(patched.toString().toByteArray(Charsets.UTF_8)))
                assertTrue(env is DcEnvelope.Ok, "Valid commit fixture ${file.name} failed: $env")
            }
        }
        val invalidCommitFixtures = File(fixturesDir, "invalid")
            .listFiles { f -> f.name.startsWith("route-bundle.commit-request.") && f.name.endsWith(".json") }
            .orEmpty()
            .sortedBy { it.name }
        assertTrue(invalidCommitFixtures.size >= 3)
        for (file in invalidCommitFixtures) {
            val rawObj = Json.parseToJsonElement(file.readText(Charsets.UTF_8)).jsonObject
            val rk = WireCodec.decodeRouteKey(rawObj["bundle"]!!.jsonObject["route_key"]!!.jsonObject)
            DcSession.open("{}".toByteArray(Charsets.UTF_8), JniCoreApi).getOrThrow().use { s ->
                val planReq = buildPlanCandidatesRequestJson(rk, planRequestId = "p-commit-bad", nowMonoMs = 0L)
                val planOut = WireCodec.decodePlanCandidatesOutput(
                    (WireCodec.decodeEnvelope(s.planCandidates(planReq)) as DcEnvelope.Ok).data,
                )
                val firstStart = planOut.plannerCmds.filterIsInstance<PlannerCmd.Start>().first()
                s.tick(
                    WireCodec.encodeTickInput(
                        nowMonoMs = 10L,
                        fix = null,
                        events = listOf(
                            StampedTickEvent(
                                atMonoMs = 10L,
                                payload = TickEventPayload.SearchFinished(
                                    reqId = firstStart.reqId,
                                    routeKey = firstStart.routeKey,
                                    graphVersion = firstStart.graphVersion,
                                    outcome = SearchOutcome.OK,
                                    factsRef = "f-${firstStart.reqId}",
                                    engineMs = 10L,
                                ),
                            ),
                        ),
                    ),
                )
                val patched = buildJsonObject {
                    for ((k, v) in rawObj) {
                        if (k == "req_id") put(k, firstStart.reqId) else put(k, v)
                    }
                }
                val env = WireCodec.decodeEnvelope(s.routeCommit(patched.toString().toByteArray(Charsets.UTF_8)))
                assertTrue(
                    env is DcEnvelope.Err && env.code == DcErrorCodes.SCHEMA,
                    "Expected E_SCHEMA for ${file.name}, got $env",
                )
            }
        }

        // Load Gate 7 route bundle (right turn at maneuver 1, 250_001 cm -> edges[6] "1006" -> edges[7] "1007").
        val fxObj = Json.parseToJsonElement(
            File(repoRoot(), "core-rust/tests/fixtures/route/gate7-side-road-20m.json").readText(Charsets.UTF_8),
        ).jsonObject
        val bundleObj = fxObj["bundle"]!!.jsonObject
        val bundleBytes = bundleObj.toString().toByteArray(Charsets.UTF_8)
        val rk0 = WireCodec.decodeRouteKey(bundleObj["route_key"]!!.jsonObject)
        val edges = bundleObj["legs"]!!.jsonArray[0].jsonObject["edges"]!!.jsonArray
        val m1Accepted = AvoidTransition(
            edgeIn = edges[6].jsonObject["edge_id"]!!.jsonPrimitive.content,
            edgeOut = edges[7].jsonObject["edge_id"]!!.jsonPrimitive.content,
        )
        val ch0 = bundleObj["legs"]!!.jsonArray[0].jsonObject["chunks"]!!.jsonArray[0].jsonObject
        val originLat = ch0["origin_e7"]!!.jsonObject["lat"]!!.jsonPrimitive.int
        val originLon = ch0["origin_e7"]!!.jsonObject["lon"]!!.jsonPrimitive.int
        val kLon = ch0["k_lon_q16"]!!.jsonPrimitive.long
        fun fix100m(at: Long) = Fix(
            atMonoMs = at,
            latE7 = originLat,
            lonE7 = (originLon.toLong() + (10_000L * 65_536L / kLon)).toInt(),
            accCm = 500L,
            bearingCdeg = 9_000,
            speedCmS = 1_500L,
        )

        // (1) NavigationSession: commitPlanCandidate with acceptedAvoidTransitions skips avoid chip,
        // keeps badge on horizon, and re-supplies accepted_avoid_transitions on E_PANIC resume.
        val actor = StandardTestDispatcher(testScheduler)
        var nowMs = 0L
        val clock = MonotonicClock { nowMs }
        val faultApi = FaultInjectingJniCoreApi(JniCoreApi)
        val observer = Gate7Observer()
        val startedPriorities = CopyOnWriteArrayList<SearchPriority>()
        val executor = SearchExecutor { req, onComplete ->
            startedPriorities.add(req.priority)
            onComplete(
                SearchExecutionResult(
                    outcome = SearchOutcome.OK,
                    engineMs = 50L,
                    routeBundleJson = bundleBytes,
                    factsRef = "facts-${req.reqId}",
                    factsJson = buildMinimalFactsBytes("c1", req.graphVersion, 260_000L),
                ),
            )
            SearchCancellationHandle {}
        }
        val session = NavigationSession(
            coreApi = faultApi,
            clock = clock,
            voiceSink = observer,
            uiSink = observer,
            searchExecutor = executor,
            scope = backgroundScope,
            actorDispatcher = actor,
            config = NavigationSessionConfig(
                sessionConfigJson = """{"avoid_chip_lookahead":true,"fix_stale_ms":1000000}""".toByteArray(Charsets.UTF_8),
            ),
        )
        try {
            val planResp = session.planCandidates(
                buildPlanCandidatesRequestJson(rk0, planRequestId = "p-accept", nowMonoMs = 0L),
            )
            runCurrent()
            val planOut = WireCodec.decodePlanCandidatesOutput(
                (WireCodec.decodeEnvelope(planResp.await()) as DcEnvelope.Ok).data,
            )
            val baselineReqId = planOut.plannerCmds.filterIsInstance<PlannerCmd.Start>().first().reqId
            runCurrent()

            val commitDeferred = session.commitPlanCandidate(
                reqId = baselineReqId,
                acceptedAvoidTransitions = listOf(m1Accepted),
            )
            runCurrent()
            val outcome = commitDeferred.await()
            assertTrue(outcome is RouteCommitOutcome.Committed, "Expected Committed, got $outcome")

            startedPriorities.clear()
            nowMs = 1_000L
            session.submitFix(fix100m(1_000L))
            runCurrent()
            assertTrue(
                SearchPriority.AVOID_CHIP !in startedPriorities,
                "Accepted transition must suppress avoid_chip search: $startedPriorities",
            )
            val h1 = observer.lastHorizon
            assertTrue(h1 != null && h1["upcoming"]!!.jsonArray.size >= 2, "Horizon must still list maneuver 1")

            // Trigger E_PANIC and verify Kotlin re-supplies resume.accepted_avoid_transitions
            faultApi.remainingTickPanics.set(1)
            nowMs = 2_000L
            session.submitFix(fix100m(2_000L))
            runCurrent()
            assertEquals(2, faultApi.sessionNewConfigs.size, "Expected panic recovery sessionNew")
            val resumedCfg = faultApi.sessionNewConfigs[1]
            val resumedAccepted = resumedCfg["resume"]!!.jsonObject["accepted_avoid_transitions"]!!.jsonArray
            assertEquals(1, resumedAccepted.size)
            assertEquals(m1Accepted.edgeIn, resumedAccepted[0].jsonObject["edge_in"]!!.jsonPrimitive.content)
            assertEquals(m1Accepted.edgeOut, resumedAccepted[0].jsonObject["edge_out"]!!.jsonPrimitive.content)

            startedPriorities.clear()
            nowMs = 3_000L
            session.submitFix(fix100m(3_000L))
            runCurrent()
            assertTrue(
                SearchPriority.AVOID_CHIP !in startedPriorities,
                "Accepted transition must stay suppressed after E_PANIC resume: $startedPriorities",
            )
        } finally {
            session.closeAndJoin()
        }

        // (2) & (3) Real Rust JNI dc_avoid_offer_eval: avoided.{unprotected_right, narrow_m} diff
        // and max_detour_ratio_permille (tightening + E_SCHEMA out of range).
        fun factsWith(cid: String, etaMs: Long, ru: Long, nc: Long, ni: Long): ByteArray =
            """{"candidate_id":"$cid","label":"through_anchor","plan_request_id":"drive","graph_version":"${rk0.graphVersion}","fingerprint":"$cid","legal":true,"complete":true,"eta_ms":$etaMs,"length_m":4000,"counts":{"right_unprotected":$ru,"right_signal_unknown_protection":0,"right_signal_unknown":0,"right_protected":0,"right_entry":0,"merges":0},"narrow_m":{"confirmed":$nc,"inferred":$ni},"unknown_width_residential_m":0,"unknown_length_m":0,"junctions":[],"through_anchors":[]}"""
                .toByteArray(Charsets.UTF_8)

        var maxDetourSetting: Int? = 1_050 // +5% (~13 s on 260 s base) -> declines +20 s
        val evalSessionActor = StandardTestDispatcher(testScheduler)
        var tMs = 0L
        val evalObserver = Gate7Observer()
        val evalExecutor = SearchExecutor { req, onComplete ->
            if (req.priority == SearchPriority.AVOID_CHIP) {
                onComplete(
                    SearchExecutionResult(
                        outcome = SearchOutcome.OK,
                        engineMs = 100L,
                        routeBundleJson = bundleBytes,
                        factsRef = "alt-${req.reqId}",
                        factsJson = factsWith("alt", 280_000L, ru = 1, nc = 20, ni = 10),
                        baseFactsRef = "base-${req.reqId}",
                        baseFactsJson = factsWith("base", 260_000L, ru = 3, nc = 100, ni = 50),
                    ),
                )
            } else {
                onComplete(
                    SearchExecutionResult(
                        outcome = SearchOutcome.OK,
                        engineMs = 50L,
                        routeBundleJson = bundleBytes,
                        factsRef = "f-${req.reqId}",
                        factsJson = factsWith("base", 260_000L, ru = 3, nc = 100, ni = 50),
                    ),
                )
            }
            SearchCancellationHandle {}
        }

        // First run with maxDetourSetting = 1050 -> declined (no avoid_offer on horizon)
        run {
            val s = NavigationSession(
                coreApi = JniCoreApi,
                clock = MonotonicClock { tMs },
                voiceSink = evalObserver,
                uiSink = evalObserver,
                searchExecutor = evalExecutor,
                scope = backgroundScope,
                actorDispatcher = evalSessionActor,
                config = NavigationSessionConfig(
                    sessionConfigJson = """{"avoid_chip_lookahead":true,"fix_stale_ms":1000000}""".toByteArray(Charsets.UTF_8),
                ),
                maxDetourRatioPermilleProvider = { maxDetourSetting },
            )
            try {
                val p = s.planCandidates(buildPlanCandidatesRequestJson(rk0, "p-detour-1", 0L))
                runCurrent()
                val reqId = WireCodec.decodePlanCandidatesOutput(
                    (WireCodec.decodeEnvelope(p.await()) as DcEnvelope.Ok).data,
                ).plannerCmds.filterIsInstance<PlannerCmd.Start>().first().reqId
                runCurrent()
                val c = s.commitPlanCandidate(reqId)
                runCurrent()
                assertTrue(c.await() is RouteCommitOutcome.Committed)

                tMs = 1_000L
                s.submitFix(fix100m(1_000L))
                runCurrent()
                tMs = 1_500L
                s.submitFix(fix100m(1_500L))
                runCurrent()
                val h = evalObserver.lastHorizon!!
                assertTrue(
                    "avoid_offer" !in h["upcoming"]!!.jsonArray[1].jsonObject,
                    "1050 permille must decline +20 s offer: $h",
                )
            } finally {
                s.closeAndJoin()
            }
        }

        // Second run with maxDetourSetting = null (policy default 1350) -> offered with avoided diff {2, 120}
        maxDetourSetting = null
        evalObserver.resetStepTracking()
        tMs = 0L
        run {
            val s = NavigationSession(
                coreApi = JniCoreApi,
                clock = MonotonicClock { tMs },
                voiceSink = evalObserver,
                uiSink = evalObserver,
                searchExecutor = evalExecutor,
                scope = backgroundScope,
                actorDispatcher = evalSessionActor,
                config = NavigationSessionConfig(
                    sessionConfigJson = """{"avoid_chip_lookahead":true,"fix_stale_ms":1000000}""".toByteArray(Charsets.UTF_8),
                ),
                maxDetourRatioPermilleProvider = { maxDetourSetting },
            )
            try {
                val p = s.planCandidates(buildPlanCandidatesRequestJson(rk0, "p-detour-2", 0L))
                runCurrent()
                val reqId = WireCodec.decodePlanCandidatesOutput(
                    (WireCodec.decodeEnvelope(p.await()) as DcEnvelope.Ok).data,
                ).plannerCmds.filterIsInstance<PlannerCmd.Start>().first().reqId
                runCurrent()
                val c = s.commitPlanCandidate(reqId)
                runCurrent()
                assertTrue(c.await() is RouteCommitOutcome.Committed)

                tMs = 1_000L
                s.submitFix(fix100m(1_000L))
                runCurrent()
                tMs = 1_500L
                s.submitFix(fix100m(1_500L))
                runCurrent()
                val h = evalObserver.lastHorizon!!
                val offer = h["upcoming"]!!.jsonArray[1].jsonObject["avoid_offer"]!!.jsonObject
                val avoided = offer["summary"]!!.jsonObject["avoided"]!!.jsonObject
                assertEquals(2L, avoided["unprotected_right"]!!.jsonPrimitive.long)
                assertEquals(120L, avoided["narrow_m"]!!.jsonPrimitive.long)
            } finally {
                s.closeAndJoin()
            }
        }

        // Out-of-range max_detour_ratio_permille -> E_SCHEMA via real Rust JNI
        DcSession.open("{}".toByteArray(Charsets.UTF_8), JniCoreApi).getOrThrow().use { s ->
            for (bad in listOf(999, 1_351)) {
                val req = WireCodec.buildAvoidOfferEvalRequest(
                    reqId = "r1",
                    nowMonoMs = 1_000L,
                    altFactsJson = factsWith("alt", 260_000L, ru = 0, nc = 0, ni = 0),
                    baseFactsJson = factsWith("base", 260_000L, ru = 1, nc = 0, ni = 0),
                    maxDetourRatioPermille = bad,
                )
                val env = WireCodec.decodeEnvelope(s.avoidOfferEval(req))
                assertTrue(
                    env is DcEnvelope.Err && env.code == DcErrorCodes.SCHEMA,
                    "Expected E_SCHEMA for max_detour_ratio_permille=$bad, got $env",
                )
            }
        }
    }

    /**
     * Thin wrapper around real [JniCoreApi] that injects controlled `E_PANIC` responses on `tick`
     * while delegating all real session lifecycle (`sessionNew` / `resume` / `sessionFree` / `tick` /
     * `routeCommit` / `planCandidates` / `rank`) to the real Rust shared library.
     */
    private class FaultInjectingJniCoreApi(
        private val delegate: CoreApi,
    ) : CoreApi {
        val remainingTickPanics = AtomicInteger(0)
        val openedHandles = CopyOnWriteArrayList<Long>()
        val freedHandles = CopyOnWriteArrayList<Long>()
        val lifecycleEvents = CopyOnWriteArrayList<String>()
        val sessionNewConfigs = CopyOnWriteArrayList<JsonObject>()
        val callsOnFreedHandle = CopyOnWriteArrayList<String>()
        val ticksBySessionGeneration = LinkedHashMap<Int, MutableList<JsonObject>>()
        private val liveHandles = HashSet<Long>()
        private var currentGeneration: Int = 0

        override fun abiVersion(): Int = delegate.abiVersion()

        override fun sessionNew(configJson: ByteArray): SessionNewResult {
            val parsed = Json.parseToJsonElement(String(configJson, Charsets.UTF_8)).jsonObject
            sessionNewConfigs.add(parsed)
            val res = delegate.sessionNew(configJson)
            if (res.handle != 0L) {
                currentGeneration += 1
                openedHandles.add(res.handle)
                liveHandles.add(res.handle)
                lifecycleEvents.add("new:${res.handle}")
            }
            return res
        }

        override fun sessionFree(handle: Long) {
            liveHandles.remove(handle)
            freedHandles.add(handle)
            lifecycleEvents.add("free:$handle")
            delegate.sessionFree(handle)
        }

        override fun tick(handle: Long, inputJson: ByteArray): ByteArray {
            if (handle !in liveHandles) {
                callsOnFreedHandle.add("tick($handle)")
            }
            val parsed = Json.parseToJsonElement(String(inputJson, Charsets.UTF_8)).jsonObject
            ticksBySessionGeneration.getOrPut(currentGeneration) { mutableListOf() }.add(parsed)
            val remaining = remainingTickPanics.getAndUpdate { if (it > 0) it - 1 else 0 }
            if (remaining > 0) {
                return errEnvelope(DcErrorCodes.PANIC, "injected E_PANIC for JNI resume test")
            }
            return delegate.tick(handle, inputJson)
        }

        override fun routeCommit(handle: Long, inputJson: ByteArray): ByteArray {
            if (handle !in liveHandles) callsOnFreedHandle.add("routeCommit($handle)")
            return delegate.routeCommit(handle, inputJson)
        }

        override fun rank(inputJson: ByteArray): ByteArray = delegate.rank(inputJson)

        override fun avoidOfferEval(handle: Long, inputJson: ByteArray): ByteArray {
            if (handle !in liveHandles) callsOnFreedHandle.add("avoidOfferEval($handle)")
            return delegate.avoidOfferEval(handle, inputJson)
        }

        override fun planCandidates(handle: Long, inputJson: ByteArray): ByteArray {
            if (handle !in liveHandles) callsOnFreedHandle.add("planCandidates($handle)")
            return delegate.planCandidates(handle, inputJson)
        }

        override fun validateOverride(handle: Long, inputJson: ByteArray): ByteArray {
            if (handle !in liveHandles) callsOnFreedHandle.add("validateOverride($handle)")
            return delegate.validateOverride(handle, inputJson)
        }

        override fun tripScore(inputJson: ByteArray): ByteArray = delegate.tripScore(inputJson)

        override fun exchangeValidate(inputJson: ByteArray): ByteArray = delegate.exchangeValidate(inputJson)
    }
}
