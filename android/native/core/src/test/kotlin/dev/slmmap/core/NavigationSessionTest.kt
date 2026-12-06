package dev.slmmap.core

import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.asCoroutineDispatcher
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.boolean
import kotlinx.serialization.json.buildJsonArray
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.long
import kotlinx.serialization.json.put
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNotEquals
import kotlin.test.assertNotNull
import kotlin.test.assertNull
import kotlin.test.assertTrue

@OptIn(ExperimentalCoroutinesApi::class)
class NavigationSessionTest {

    // 1. Event ordering (at_mono_ms ascending, arrival order on ties) and now_mono_ms >= max(at_mono_ms)
    @Test
    fun eventsSortedByAtMonoMsWithArrivalOrderTieBreakAndNowClamped() = runTest {
        val fake = FakeCoreApi()
        val voice = RecordingVoiceSink()
        val ui = RecordingUiSink()
        val dispatcher = StandardTestDispatcher(testScheduler)
        val clock = MonotonicClock { testScheduler.currentTime }

        val session = NavigationSession(
            coreApi = fake,
            clock = clock,
            voiceSink = voice,
            uiSink = ui,
            searchExecutor = SearchExecutor { _, _ -> SearchCancellationHandle {} },
            scope = backgroundScope,
            actorDispatcher = dispatcher,
        )

        advanceTimeBy(150L)
        // Submit out-of-order timestamps plus two events with identical timestamp (100ms).
        session.submitEvent(TickEventPayload.TtsStarted("tok-300"), atMonoMs = 300L)
        session.submitEvent(TickEventPayload.TtsStarted("tok-100-first"), atMonoMs = 100L)
        session.submitEvent(TickEventPayload.TtsDone("tok-100-second"), atMonoMs = 100L)
        session.submitEvent(TickEventPayload.LowMemory, atMonoMs = 50L)

        runCurrent()

        // All 4 events batched into a single dc_tick call.
        assertEquals(1, fake.tickCalls.size)
        val call = fake.tickCalls.single()
        // Clock was 150ms, max event at_mono_ms was 300ms -> now_mono_ms must be >= 300ms.
        assertEquals(300L, call.nowMonoMs)
        val ordered = call.events.map { ev ->
            val kind = ev["kind"]!!.jsonPrimitive.content
            val at = ev["at_mono_ms"]!!.jsonPrimitive.long
            val tok = ev["token"]?.jsonPrimitive?.content
            Triple(at, kind, tok)
        }
        assertEquals(
            listOf(
                Triple(50L, "low_memory", null),
                Triple(100L, "tts_started", "tok-100-first"),
                Triple(100L, "tts_done", "tok-100-second"),
                Triple(300L, "tts_started", "tok-300"),
            ),
            ordered,
        )

        session.closeAndJoin()
    }

    // 2. Wake timer re-arming and null clearing (no periodic ticks)
    @Test
    fun wakeTimerRearmsOnEveryTickAndClearsOnNull() = runTest {
        val fake = FakeCoreApi()
        val voice = RecordingVoiceSink()
        val ui = RecordingUiSink()
        val dispatcher = StandardTestDispatcher(testScheduler)
        val clock = MonotonicClock { testScheduler.currentTime }

        var tickCount = 0
        fake.onTick = { _, _ ->
            tickCount += 1
            when (tickCount) {
                1 -> okTickEnvelope(nextWakeMonoMs = 5_000L)
                2 -> okTickEnvelope(nextWakeMonoMs = 8_000L) // Re-arms from 5000 -> 8000
                3 -> okTickEnvelope(nextWakeMonoMs = null)   // Clears timer
                else -> okTickEnvelope(nextWakeMonoMs = null)
            }
        }

        val session = NavigationSession(
            coreApi = fake,
            clock = clock,
            voiceSink = voice,
            uiSink = ui,
            searchExecutor = SearchExecutor { _, _ -> SearchCancellationHandle {} },
            scope = backgroundScope,
            actorDispatcher = dispatcher,
        )

        // Initial event at t=1000 sets next_wake_mono_ms = 5000.
        advanceTimeBy(1_000L)
        session.submitEvent(TickEventPayload.LowMemory)
        runCurrent()
        assertEquals(1, fake.tickCalls.size)

        // Event at t=2000 re-arms timer from 5000 -> 8000.
        advanceTimeBy(1_000L) // now = 2000
        session.submitEvent(TickEventPayload.EngineReset)
        runCurrent()
        assertEquals(2, fake.tickCalls.size)

        // Passing old deadline (t=5000) and t=7999 must NOT fire any tick.
        advanceTimeBy(5_999L) // now = 7999
        runCurrent()
        assertEquals(2, fake.tickCalls.size)

        // Reaching t=8000 fires the re-armed wake tick exactly once, which returns null.
        advanceTimeBy(1L) // now = 8000
        runCurrent()
        assertEquals(3, fake.tickCalls.size)
        assertEquals(8_000L, fake.tickCalls[2].nowMonoMs)
        assertTrue(fake.tickCalls[2].events.isEmpty())

        // With next_wake_mono_ms = null, advancing 60 seconds must NOT trigger any periodic ticks.
        advanceTimeBy(60_000L)
        runCurrent()
        assertEquals(3, fake.tickCalls.size)

        session.closeAndJoin()
    }

    // 3. search_finished returns exactly once even after cancel (and deduplicates duplicate callbacks)
    @Test
    fun searchFinishedReturnsExactlyOnceAfterCancel() = runTest {
        val fake = FakeCoreApi()
        val voice = RecordingVoiceSink()
        val ui = RecordingUiSink()
        val dispatcher = StandardTestDispatcher(testScheduler)
        val clock = MonotonicClock { testScheduler.currentTime }
        val rk = sampleRouteKey(routeRevision = "1")

        val startedReqIds = mutableListOf<String>()
        val cancelledFlags = mutableMapOf<String, AtomicBoolean>()

        val executor = SearchExecutor { req, onComplete ->
            startedReqIds.add(req.reqId)
            val flag = AtomicBoolean(false)
            cancelledFlags[req.reqId] = flag
            backgroundScope.launch(dispatcher) {
                // Simulate search taking 1500ms before returning even after interrupt flag is set.
                delay(1_500L)
                val outcome = if (flag.get()) SearchOutcome.CANCELLED else SearchOutcome.OK
                val res = SearchExecutionResult(outcome = outcome, engineMs = 1_500L)
                // Deliberately invoke onComplete twice to verify exactly-once guard.
                onComplete(res)
                onComplete(res)
            }
            SearchCancellationHandle { flag.set(true) }
        }

        var step = 0
        fake.onTick = { _, _ ->
            step += 1
            when (step) {
                1 -> okTickEnvelope(
                    plannerCmds = listOf(
                        buildJsonObject {
                            put("cmd", "start")
                            put("req_id", "req-cancel-1")
                            put("priority", "avoid_chip")
                            put("distance_class", "short")
                            put("route_key", WireCodec.encodeRouteKey(rk))
                            put("graph_version", rk.graphVersion)
                        },
                    ),
                )
                2 -> okTickEnvelope(
                    plannerCmds = listOf(
                        buildJsonObject {
                            put("cmd", "cancel")
                            put("req_id", "req-cancel-1")
                        },
                    ),
                )
                else -> okTickEnvelope()
            }
        }

        val session = NavigationSession(
            coreApi = fake,
            clock = clock,
            voiceSink = voice,
            uiSink = ui,
            searchExecutor = executor,
            scope = backgroundScope,
            actorDispatcher = dispatcher,
        )

        // Step 1: start search at t=100
        advanceTimeBy(100L)
        session.submitEvent(TickEventPayload.LowMemory)
        runCurrent()
        assertEquals(listOf("req-cancel-1"), startedReqIds)
        assertFalse(cancelledFlags["req-cancel-1"]!!.get())

        // Step 2: cancel at t=500 -> flag set, but search_finished NOT emitted yet.
        advanceTimeBy(400L) // t=500
        session.submitEvent(TickEventPayload.EngineReset)
        runCurrent()
        assertTrue(cancelledFlags["req-cancel-1"]!!.get())
        assertEquals(2, fake.tickCalls.size)

        // Step 3: search actually finishes at t=1600 -> search_finished arrives exactly once.
        advanceTimeBy(1_100L) // t=1600
        runCurrent()
        assertEquals(3, fake.tickCalls.size)
        val finishedEvents = fake.tickCalls[2].events.filter {
            it["kind"]!!.jsonPrimitive.content == "search_finished"
        }
        assertEquals(1, finishedEvents.size)
        assertEquals("req-cancel-1", finishedEvents[0]["req_id"]!!.jsonPrimitive.content)
        assertEquals("cancelled", finishedEvents[0]["outcome"]!!.jsonPrimitive.content)

        session.closeAndJoin()
    }

    // 4. commit success replaces route_key; E_STALE drops held bundle; cancel_commit drops held bundle
    @Test
    fun commitReplacesRouteKeyOnSuccessAndDropsBundleOnStaleOrCancelCommit() = runTest {
        val fake = FakeCoreApi()
        val voice = RecordingVoiceSink()
        val ui = RecordingUiSink()
        val dispatcher = StandardTestDispatcher(testScheduler)
        val clock = MonotonicClock { testScheduler.currentTime }

        val rk1 = sampleRouteKey(routeRevision = "1")
        val rk2 = sampleRouteKey(routeRevision = "2")
        val bundleA = sampleRouteBundleBytes(sampleRouteKey(routeRevision = "0"), tag = "route-A")
        val bundleB = sampleRouteBundleBytes(sampleRouteKey(routeRevision = "0"), tag = "route-B")
        val bundleC = sampleRouteBundleBytes(sampleRouteKey(routeRevision = "0"), tag = "route-C")

        val bundlesByReq = mapOf("req-ok" to bundleA, "req-stale" to bundleB, "req-cancel" to bundleC)
        val executor = SearchExecutor { req, onComplete ->
            backgroundScope.launch(dispatcher) {
                delay(100L)
                onComplete(
                    SearchExecutionResult(
                        outcome = SearchOutcome.OK,
                        engineMs = 100L,
                        routeBundleJson = bundlesByReq[req.reqId],
                    ),
                )
            }
            SearchCancellationHandle {}
        }

        val pendingTickOutputs = ArrayDeque<ByteArray>()
        fake.onTick = { _, _ -> pendingTickOutputs.removeFirstOrNull() ?: okTickEnvelope() }
        fake.onRouteCommit = { _, req ->
            when (req["req_id"]!!.jsonPrimitive.content) {
                "req-ok" -> okRouteCommitEnvelope(rk2)
                "req-stale" -> errEnvelope(DcErrorCodes.STALE, "route replaced meanwhile")
                else -> errEnvelope(DcErrorCodes.STALE, "unexpected")
            }
        }

        val session = NavigationSession(
            coreApi = fake,
            clock = clock,
            voiceSink = voice,
            uiSink = ui,
            searchExecutor = executor,
            scope = backgroundScope,
            actorDispatcher = dispatcher,
            config = NavigationSessionConfig(
                sessionConfigJson = WireCodec.buildResumeSessionConfig(
                    "{}".toByteArray(),
                    sampleRouteBundleBytes(rk1, tag = "initial"),
                    rk1,
                ),
            ),
        )
        runCurrent()
        assertEquals(rk1, session.currentRouteKey)

        // (a) req-ok: start -> finish -> commit succeeds -> route_key becomes rk2, bundle dropped.
        pendingTickOutputs.addLast(
            okTickEnvelope(
                plannerCmds = listOf(
                    buildJsonObject {
                        put("cmd", "start")
                        put("req_id", "req-ok")
                        put("priority", "reroute")
                        put("distance_class", "short")
                        put("route_key", WireCodec.encodeRouteKey(rk1))
                        put("graph_version", rk1.graphVersion)
                    },
                ),
            ),
        )
        pendingTickOutputs.addLast(
            okTickEnvelope(
                plannerCmds = listOf(
                    buildJsonObject {
                        put("cmd", "commit")
                        put("req_id", "req-ok")
                        put("route_key", WireCodec.encodeRouteKey(rk1))
                    },
                ),
            ),
        )
        session.submitEvent(TickEventPayload.LowMemory)
        advanceTimeBy(100L)
        runCurrent()

        assertEquals(rk2, session.currentRouteKey)
        assertFalse(session.hasHeldBundle("req-ok"))
        assertEquals(1, fake.routeCommitCalls.size)

        // (b) req-stale: start -> finish -> commit returns E_STALE -> route_key stays rk2, bundle dropped.
        pendingTickOutputs.addLast(
            okTickEnvelope(
                plannerCmds = listOf(
                    buildJsonObject {
                        put("cmd", "start")
                        put("req_id", "req-stale")
                        put("priority", "reroute")
                        put("distance_class", "short")
                        put("route_key", WireCodec.encodeRouteKey(rk2))
                        put("graph_version", rk2.graphVersion)
                    },
                ),
            ),
        )
        pendingTickOutputs.addLast(
            okTickEnvelope(
                plannerCmds = listOf(
                    buildJsonObject {
                        put("cmd", "commit")
                        put("req_id", "req-stale")
                        put("route_key", WireCodec.encodeRouteKey(rk2))
                    },
                ),
            ),
        )
        session.submitEvent(TickEventPayload.LowMemory)
        advanceTimeBy(100L)
        runCurrent()

        assertEquals(rk2, session.currentRouteKey)
        assertFalse(session.hasHeldBundle("req-stale"))
        assertEquals(2, fake.routeCommitCalls.size)

        // (c) req-cancel: start -> finish -> cancel_commit -> bundle dropped, NO routeCommit called.
        pendingTickOutputs.addLast(
            okTickEnvelope(
                plannerCmds = listOf(
                    buildJsonObject {
                        put("cmd", "start")
                        put("req_id", "req-cancel")
                        put("priority", "avoid_chip")
                        put("distance_class", "short")
                        put("route_key", WireCodec.encodeRouteKey(rk2))
                        put("graph_version", rk2.graphVersion)
                    },
                ),
            ),
        )
        pendingTickOutputs.addLast(
            okTickEnvelope(
                plannerCmds = listOf(
                    buildJsonObject {
                        put("cmd", "cancel_commit")
                        put("req_id", "req-cancel")
                    },
                ),
            ),
        )
        session.submitEvent(TickEventPayload.LowMemory)
        advanceTimeBy(100L)
        runCurrent()

        assertFalse(session.hasHeldBundle("req-cancel"))
        assertEquals(2, fake.routeCommitCalls.size) // unchanged!

        session.closeAndJoin()
    }

    // 5a. Undo holds previous route body for 5s and resets route_revision back to "0" on commit
    @Test
    fun undoCommitResetsHeldPreviousBundleRevisionToZero() = runTest {
        val fake = FakeCoreApi()
        val voice = RecordingVoiceSink()
        val ui = RecordingUiSink()
        val dispatcher = StandardTestDispatcher(testScheduler)
        val clock = MonotonicClock { testScheduler.currentTime }

        val rk5 = sampleRouteKey(routeRevision = "5")
        val rk6 = sampleRouteKey(routeRevision = "6")
        val rk7 = sampleRouteKey(routeRevision = "7")

        // Previous bundle carries non-"0" route_revision ("5") on both root and maneuver id.
        val prevBundleWithRev5 = sampleRouteBundleBytes(rk5, tag = "original-route")
        val avoidBundle = sampleRouteBundleBytes(sampleRouteKey(routeRevision = "0"), tag = "avoid-route")

        val executor = SearchExecutor { _, onComplete ->
            backgroundScope.launch(dispatcher) {
                delay(50L)
                onComplete(
                    SearchExecutionResult(
                        outcome = SearchOutcome.OK,
                        engineMs = 50L,
                        routeBundleJson = avoidBundle,
                    ),
                )
            }
            SearchCancellationHandle {}
        }

        val tickQueue = ArrayDeque<ByteArray>()
        fake.onTick = { _, _ -> tickQueue.removeFirstOrNull() ?: okTickEnvelope() }
        fake.onRouteCommit = { _, req ->
            when (req["req_id"]!!.jsonPrimitive.content) {
                "req-avoid" -> okRouteCommitEnvelope(rk6)
                "undo-req-avoid" -> okRouteCommitEnvelope(rk7)
                else -> errEnvelope(DcErrorCodes.STALE)
            }
        }

        val session = NavigationSession(
            coreApi = fake,
            clock = clock,
            voiceSink = voice,
            uiSink = ui,
            searchExecutor = executor,
            scope = backgroundScope,
            actorDispatcher = dispatcher,
            config = NavigationSessionConfig(
                sessionConfigJson = WireCodec.buildResumeSessionConfig(
                    "{}".toByteArray(),
                    prevBundleWithRev5,
                    rk5,
                ),
            ),
        )
        runCurrent()

        // Start avoid search, finish, commit with undo_req_id.
        tickQueue.addLast(
            okTickEnvelope(
                plannerCmds = listOf(
                    buildJsonObject {
                        put("cmd", "start")
                        put("req_id", "req-avoid")
                        put("priority", "avoid_chip")
                        put("distance_class", "short")
                        put("route_key", WireCodec.encodeRouteKey(rk5))
                        put("graph_version", rk5.graphVersion)
                    },
                ),
            ),
        )
        tickQueue.addLast(
            okTickEnvelope(
                plannerCmds = listOf(
                    buildJsonObject {
                        put("cmd", "commit")
                        put("req_id", "req-avoid")
                        put("route_key", WireCodec.encodeRouteKey(rk5))
                        put("undo_req_id", "undo-req-avoid")
                    },
                ),
            ),
        )
        session.submitEvent(TickEventPayload.LowMemory)
        advanceTimeBy(50L)
        runCurrent()

        assertEquals(rk6, session.currentRouteKey)
        assertTrue(session.hasHeldUndoBundle("undo-req-avoid"))

        // User requests undo 3 seconds later (< 5 s window).
        advanceTimeBy(3_000L)
        tickQueue.addLast(
            okTickEnvelope(
                plannerCmds = listOf(
                    buildJsonObject {
                        put("cmd", "commit")
                        put("req_id", "undo-req-avoid")
                        put("route_key", WireCodec.encodeRouteKey(rk6))
                    },
                ),
            ),
        )
        session.submitEvent(TickEventPayload.UserTap(targetId = "avoid-req-avoid", action = UserTapAction.UNDO))
        runCurrent()

        assertEquals(rk7, session.currentRouteKey)
        assertFalse(session.hasHeldUndoBundle("undo-req-avoid"))
        assertEquals(2, fake.routeCommitCalls.size)

        val undoCommitReq = fake.routeCommitCalls[1].input
        assertEquals("undo-req-avoid", undoCommitReq["req_id"]!!.jsonPrimitive.content)
        assertEquals("6", undoCommitReq["expected_route_key"]!!.jsonObject["route_revision"]!!.jsonPrimitive.content)
        val undoBundle = undoCommitReq["bundle"]!!.jsonObject
        // Both root route_key.route_revision and maneuver id.route_key.route_revision MUST be reset to "0".
        assertEquals("0", undoBundle["route_key"]!!.jsonObject["route_revision"]!!.jsonPrimitive.content)
        val maneuver = undoBundle["legs"]!!.jsonArray[0].jsonObject["maneuvers"]!!.jsonArray[0].jsonObject
        assertEquals("original-route", maneuver["junction_name"]!!.jsonPrimitive.content)
        assertEquals(
            "0",
            maneuver["id"]!!.jsonObject["route_key"]!!.jsonObject["route_revision"]!!.jsonPrimitive.content,
        )

        session.closeAndJoin()
    }

    // 5b. Held undo route body expires and is dropped after 5s without firing extra dc_tick
    @Test
    fun undoBundleDroppedAfterFiveSecondsWithoutExtraTick() = runTest {
        val fake = FakeCoreApi()
        val voice = RecordingVoiceSink()
        val ui = RecordingUiSink()
        val dispatcher = StandardTestDispatcher(testScheduler)
        val clock = MonotonicClock { testScheduler.currentTime }

        val rk1 = sampleRouteKey(routeRevision = "1")
        val rk2 = sampleRouteKey(routeRevision = "2")

        val executor = SearchExecutor { _, onComplete ->
            backgroundScope.launch(dispatcher) {
                delay(10L)
                onComplete(
                    SearchExecutionResult(
                        outcome = SearchOutcome.OK,
                        engineMs = 10L,
                        routeBundleJson = sampleRouteBundleBytes(sampleRouteKey(routeRevision = "0"), tag = "avoid"),
                    ),
                )
            }
            SearchCancellationHandle {}
        }

        val tickQueue = ArrayDeque<ByteArray>()
        fake.onTick = { _, _ -> tickQueue.removeFirstOrNull() ?: okTickEnvelope() }
        fake.onRouteCommit = { _, _ -> okRouteCommitEnvelope(rk2) }

        val session = NavigationSession(
            coreApi = fake,
            clock = clock,
            voiceSink = voice,
            uiSink = ui,
            searchExecutor = executor,
            scope = backgroundScope,
            actorDispatcher = dispatcher,
            config = NavigationSessionConfig(
                sessionConfigJson = WireCodec.buildResumeSessionConfig(
                    "{}".toByteArray(),
                    sampleRouteBundleBytes(rk1, tag = "orig"),
                    rk1,
                ),
            ),
        )
        runCurrent()

        tickQueue.addLast(
            okTickEnvelope(
                plannerCmds = listOf(
                    buildJsonObject {
                        put("cmd", "start")
                        put("req_id", "req-avoid-exp")
                        put("priority", "avoid_chip")
                        put("distance_class", "short")
                        put("route_key", WireCodec.encodeRouteKey(rk1))
                        put("graph_version", rk1.graphVersion)
                    },
                ),
            ),
        )
        tickQueue.addLast(
            okTickEnvelope(
                plannerCmds = listOf(
                    buildJsonObject {
                        put("cmd", "commit")
                        put("req_id", "req-avoid-exp")
                        put("route_key", WireCodec.encodeRouteKey(rk1))
                        put("undo_req_id", "undo-req-avoid-exp")
                    },
                ),
            ),
        )
        session.submitEvent(TickEventPayload.LowMemory)
        advanceTimeBy(10L)
        runCurrent()

        val ticksBeforeExpiry = fake.tickCalls.size
        assertTrue(session.hasHeldUndoBundle("undo-req-avoid-exp"))

        advanceTimeBy(4_999L)
        runCurrent()
        assertTrue(session.hasHeldUndoBundle("undo-req-avoid-exp"))

        advanceTimeBy(1L) // 5,000 ms elapsed
        runCurrent()
        assertFalse(session.hasHeldUndoBundle("undo-req-avoid-exp"))
        // Dropping expired undo bundle must NOT call dc_tick.
        assertEquals(ticksBeforeExpiry, fake.tickCalls.size)

        session.closeAndJoin()
    }

    // 6. E_PANIC -> never reuse panicked session, stop voice, recreate with resume, resend 4 states;
    //    2nd consecutive E_PANIC -> halt recreation and emit Google Maps fallback
    @Test
    fun panicRecoversWithResumeAndResendsCurrentStatesThenHaltsOnSecondConsecutivePanic() = runTest {
        val fake = FakeCoreApi()
        val voice = RecordingVoiceSink()
        val ui = RecordingUiSink()
        val dispatcher = StandardTestDispatcher(testScheduler)
        val clock = MonotonicClock { testScheduler.currentTime }

        val rk4 = sampleRouteKey(routeRevision = "4")
        val activeBundle = sampleRouteBundleBytes(rk4, tag = "active-route")
        val timeline = mutableListOf<String>()

        val trackingVoice = object : VoiceSink {
            override fun execute(cmd: VoiceCmd) = voice.execute(cmd)
            override fun stopAll() {
                timeline.add("voice.stopAll")
                voice.stopAll()
            }
        }

        val baseSessionNew = fake.onSessionNew
        fake.onSessionNew = { cfg, handle ->
            timeline.add("sessionNew:$handle")
            baseSessionNew(cfg, handle)
        }

        var tickIdx = 0
        fake.onTick = { handle, _ ->
            tickIdx += 1
            timeline.add("tick:$tickIdx:h=$handle")
            when (tickIdx) {
                1 -> okTickEnvelope() // Normal event updating the 4 resendable states
                2 -> errEnvelope(DcErrorCodes.PANIC, "simulated panic #1")
                3 -> okTickEnvelope() // Post-resume state-resend tick succeeds
                4 -> errEnvelope(DcErrorCodes.PANIC, "simulated panic #2 on next tick")
                else -> okTickEnvelope()
            }
        }

        val session = NavigationSession(
            coreApi = fake,
            clock = clock,
            voiceSink = trackingVoice,
            uiSink = ui,
            searchExecutor = SearchExecutor { _, _ -> SearchCancellationHandle {} },
            scope = backgroundScope,
            actorDispatcher = dispatcher,
            config = NavigationSessionConfig(
                sessionConfigJson = WireCodec.buildResumeSessionConfig(
                    """{"fix_stale_ms":2500}""".toByteArray(),
                    activeBundle,
                    rk4,
                ),
            ),
        )
        runCurrent()
        assertEquals(1, fake.sessionNewCalls.size)
        val firstHandle = fake.sessionNewCalls[0].returnedHandle

        // Update all 4 resendable states before panic.
        advanceTimeBy(1_000L)
        session.submitEvent(TickEventPayload.HistoryConsent(on = true))
        session.submitEvent(TickEventPayload.CallState(active = true))
        session.submitEvent(TickEventPayload.AudioFocusLost)
        session.submitEvent(TickEventPayload.Thermal(ThermalStatus.SEVERE))
        runCurrent()
        assertEquals(1, fake.tickCalls.size)

        // Trigger 1st E_PANIC.
        advanceTimeBy(500L)
        session.submitEvent(TickEventPayload.LowMemory)
        runCurrent()

        assertEquals(NavigationSession.LifecycleState.ACTIVE, session.state)
        assertEquals(2, fake.sessionNewCalls.size)
        val secondHandle = fake.sessionNewCalls[1].returnedHandle
        assertNotEquals(firstHandle, secondHandle)
        assertTrue(firstHandle in fake.freedHandles)
        assertTrue(fake.callsAfterFree.isEmpty())

        // Verify stopAll happened BEFORE sessionNew of the resumed session.
        val stopIdx = timeline.indexOf("voice.stopAll")
        val resumeNewIdx = timeline.indexOf("sessionNew:$secondHandle")
        assertTrue(stopIdx >= 0 && resumeNewIdx > stopIdx, "timeline=$timeline")

        // Verify resume config carried exact route_key (rev "4") and preserved base config field.
        val resumeCfg = fake.sessionNewCalls[1].config
        assertEquals(2500L, resumeCfg["fix_stale_ms"]!!.jsonPrimitive.long)
        val resumeObj = resumeCfg["resume"]!!.jsonObject
        assertEquals(rk4, WireCodec.decodeRouteKey(resumeObj["route_key"]!!.jsonObject))
        assertNotNull(resumeObj["route_bundle"])

        // Verify the immediate post-resume tick on secondHandle re-sent all 4 current states.
        assertEquals(3, fake.tickCalls.size)
        assertEquals(secondHandle, fake.tickCalls[2].handle)
        val resentByKind = fake.tickCalls[2].events.associateBy { it["kind"]!!.jsonPrimitive.content }
        assertEquals(true, resentByKind["history_consent"]!!["on"]!!.jsonPrimitive.boolean)
        assertEquals(true, resentByKind["call_state"]!!["active"]!!.jsonPrimitive.boolean)
        assertTrue("audio_focus_lost" in resentByKind)
        assertEquals("severe", resentByKind["thermal"]!!["status"]!!.jsonPrimitive.content)
        assertEquals(0, ui.fallbackCount)

        // Trigger 2nd consecutive E_PANIC (next external tick fails).
        advanceTimeBy(500L)
        session.submitEvent(TickEventPayload.LowMemory)
        runCurrent()

        assertEquals(NavigationSession.LifecycleState.HALTED_AFTER_PANIC, session.state)
        // Must NOT create a 3rd session.
        assertEquals(2, fake.sessionNewCalls.size)
        assertTrue(secondHandle in fake.freedHandles)
        assertEquals(2, voice.stopAllCount)
        // Vehicle is not moving -> "Google Maps で開く" UI emitted immediately.
        assertEquals(1, ui.fallbackCount)

        // Subsequent events must NOT call dc_tick on any handle.
        val tickCallsAfterHalt = fake.tickCalls.size
        session.submitEvent(TickEventPayload.EngineReset)
        runCurrent()
        assertEquals(tickCallsAfterHalt, fake.tickCalls.size)
        assertTrue(fake.callsAfterFree.isEmpty())

        session.closeAndJoin()
    }

    // 6b. 2nd consecutive E_PANIC while driving defers Google Maps fallback until stopped (04 §3.2)
    @Test
    fun secondPanicWhileDrivingShowsGoogleMapsFallbackOnceStopped() = runTest {
        val fake = FakeCoreApi()
        val voice = RecordingVoiceSink()
        val ui = RecordingUiSink()
        val dispatcher = StandardTestDispatcher(testScheduler)
        val clock = MonotonicClock { testScheduler.currentTime }

        var tickIdx = 0
        fake.onTick = { _, _ ->
            tickIdx += 1
            when (tickIdx) {
                1 -> errEnvelope(DcErrorCodes.PANIC, "panic #1")
                2 -> errEnvelope(DcErrorCodes.PANIC, "panic #2 during recovery resend")
                else -> okTickEnvelope()
            }
        }

        val session = NavigationSession(
            coreApi = fake,
            clock = clock,
            voiceSink = voice,
            uiSink = ui,
            searchExecutor = SearchExecutor { _, _ -> SearchCancellationHandle {} },
            scope = backgroundScope,
            actorDispatcher = dispatcher,
        )
        runCurrent()

        // Moving at 10 m/s (1000 cm/s) when 2 consecutive panics occur.
        advanceTimeBy(1_000L)
        session.submitFix(Fix(atMonoMs = 1_000L, latE7 = 356_800_000, lonE7 = 1_397_600_000, accCm = 500, speedCmS = 1_000))
        runCurrent()

        assertEquals(NavigationSession.LifecycleState.HALTED_AFTER_PANIC, session.state)
        assertEquals(0, ui.fallbackCount) // Still driving

        // Still moving -> fallback stays deferred and no dc_tick is called.
        advanceTimeBy(1_000L)
        session.submitFix(Fix(atMonoMs = 2_000L, latE7 = 356_800_100, lonE7 = 1_397_600_000, accCm = 500, speedCmS = 600))
        runCurrent()
        assertEquals(0, ui.fallbackCount)
        assertEquals(2, fake.tickCalls.size)

        // Vehicle stops (speed = 0 cm/s) -> Google Maps fallback appears once.
        advanceTimeBy(1_000L)
        session.submitFix(Fix(atMonoMs = 3_000L, latE7 = 356_800_100, lonE7 = 1_397_600_000, accCm = 500, speedCmS = 0))
        runCurrent()
        assertEquals(1, ui.fallbackCount)
        assertEquals(2, fake.tickCalls.size)

        session.closeAndJoin()
    }

    // 7. Output routing: horizon, voice_cmds (stop + speak order), ui_cmds, evaluate_offer, rank, planCandidates, discard logs
    @Test
    fun routesOutputsAndExecutesEvaluateOfferRankAndArtifactCleanupOnActor() = runTest {
        val fake = FakeCoreApi()
        val voice = RecordingVoiceSink()
        val ui = RecordingUiSink()
        val dispatcher = StandardTestDispatcher(testScheduler)
        val clock = MonotonicClock { testScheduler.currentTime }

        val rk = sampleRouteKey(routeRevision = "1")
        val rkChosen = sampleRouteKey(routeRevision = "2")

        val executor = SearchExecutor { req, onComplete ->
            backgroundScope.launch(dispatcher) {
                delay(50L)
                when (req.reqId) {
                    "req-plan-c0" -> onComplete(
                        SearchExecutionResult(
                            outcome = SearchOutcome.OK,
                            engineMs = 50L,
                            routeBundleJson = sampleRouteBundleBytes(sampleRouteKey(routeRevision = "0"), tag = "c0"),
                            factsRef = "facts-c0",
                            factsJson = sampleFactsBytes("c0", 600_000),
                        ),
                    )
                    "req-plan-c1" -> onComplete(
                        SearchExecutionResult(
                            outcome = SearchOutcome.OK,
                            engineMs = 50L,
                            routeBundleJson = sampleRouteBundleBytes(sampleRouteKey(routeRevision = "0"), tag = "c1"),
                            factsRef = "facts-c1",
                            factsJson = sampleFactsBytes("c1", 650_000),
                        ),
                    )
                    "req-avoid-declined" -> onComplete(
                        SearchExecutionResult(
                            outcome = SearchOutcome.OK,
                            engineMs = 50L,
                            routeBundleJson = sampleRouteBundleBytes(sampleRouteKey(routeRevision = "0"), tag = "avoid-dec"),
                            factsRef = "facts-alt",
                            factsJson = sampleFactsBytes("alt", 700_000),
                            baseFactsRef = "facts-base",
                            baseFactsJson = sampleFactsBytes("base", 600_000),
                        ),
                    )
                    "req-late" -> onComplete(
                        SearchExecutionResult(
                            outcome = SearchOutcome.OK,
                            engineMs = 50L,
                            routeBundleJson = sampleRouteBundleBytes(sampleRouteKey(routeRevision = "0"), tag = "late"),
                            factsRef = "facts-late",
                            factsJson = sampleFactsBytes("late", 800_000),
                        ),
                    )
                    else -> onComplete(SearchExecutionResult(outcome = SearchOutcome.ERROR, engineMs = 50L))
                }
            }
            SearchCancellationHandle {}
        }

        fake.onPlanCandidates = { _, _ ->
            okEnvelope(
                buildJsonObject {
                    put("plan_request_id", "plan-42")
                    put("distance_class", "short")
                    put("candidates", buildJsonArray {})
                    put(
                        "planner_cmds",
                        buildJsonArray {
                            add(
                                buildJsonObject {
                                    put("cmd", "start")
                                    put("req_id", "req-plan-c0")
                                    put("priority", "explicit_plan")
                                    put("distance_class", "short")
                                    put("route_key", WireCodec.encodeRouteKey(rk))
                                    put("graph_version", rk.graphVersion)
                                    put("candidate_id", "c0")
                                },
                            )
                        },
                    )
                    put("next_wake_mono_ms", 3_000L)
                    put("log", buildJsonArray {})
                },
            )
        }

        val tickQueue = ArrayDeque<ByteArray>()
        fake.onTick = { _, _ -> tickQueue.removeFirstOrNull() ?: okTickEnvelope() }
        fake.onRouteCommit = { _, _ -> okRouteCommitEnvelope(rkChosen) }

        val session = NavigationSession(
            coreApi = fake,
            clock = clock,
            voiceSink = voice,
            uiSink = ui,
            searchExecutor = executor,
            scope = backgroundScope,
            actorDispatcher = dispatcher,
        )
        runCurrent()

        // Plan candidates -> start c0 -> finish c0 -> start c1 -> finish c1 -> rank([facts-c0, facts-c1])
        tickQueue.addLast(
            okTickEnvelope(
                horizon = buildJsonObject { put("frame_seq", 1); put("status", "tracking") },
                voiceCmds = listOf(
                    buildJsonObject { put("voice", "stop"); put("token", "t0") },
                    buildJsonObject {
                        put("voice", "speak")
                        put("token", "t1")
                        put("priority", "p1")
                        put("template_id", "turn_left")
                        put("params", buildJsonObject { put("dist_m", 100) })
                    },
                    buildJsonObject {
                        put("voice", "speak")
                        put("token", "t2")
                        put("priority", "p3")
                        put("content_ref", "pack/castle/short")
                    },
                ),
                uiCmds = listOf(
                    buildJsonObject {
                        put("ui", "show_confirm")
                        put("confirm_screen_id", "s1")
                        put("override_id", "ov1")
                        put("expires_at_mono_ms", 30_000L)
                    },
                    buildJsonObject {
                        put("ui", "save_for_later")
                        put("poi_id", "poi-1")
                        put("reason", "bmk")
                    },
                ),
                plannerCmds = listOf(
                    buildJsonObject {
                        put("cmd", "start")
                        put("req_id", "req-plan-c1")
                        put("priority", "comparison")
                        put("distance_class", "short")
                        put("route_key", WireCodec.encodeRouteKey(rk))
                        put("graph_version", rk.graphVersion)
                        put("candidate_id", "c1")
                    },
                ),
            ),
        )
        tickQueue.addLast(
            okTickEnvelope(
                plannerCmds = listOf(
                    buildJsonObject {
                        put("cmd", "rank")
                        put("plan_request_id", "plan-42")
                        put("facts_refs", buildJsonArray { add(kotlinx.serialization.json.JsonPrimitive("facts-c0")); add(kotlinx.serialization.json.JsonPrimitive("facts-c1")) })
                        put("reason", "all_done")
                    },
                ),
            ),
        )

        val planDeferred = session.planCandidates("""{"now_mono_ms":0}""".toByteArray())
        runCurrent()
        assertNotNull(planDeferred.await())

        advanceTimeBy(100L)
        runCurrent()

        // Verify horizon, voice_cmds order, ui_cmds order, rank call & result delivery.
        assertEquals(1, ui.horizons.size)
        assertEquals(3, voice.commands.size)
        assertTrue(voice.commands[0] is VoiceCmd.Stop)
        assertTrue(voice.commands[1] is VoiceCmd.SpeakTemplate)
        assertTrue(voice.commands[2] is VoiceCmd.SpeakContent)
        assertEquals(2, ui.commands.size)
        assertTrue(ui.commands[0] is UiCmd.ShowConfirm)
        assertTrue(ui.commands[1] is UiCmd.SaveForLater)

        assertEquals(1, fake.rankCalls.size)
        val rankedFacts = fake.rankCalls[0]["facts"]!!.jsonArray
        assertEquals(listOf("c0", "c1"), rankedFacts.map { it.jsonObject["candidate_id"]!!.jsonPrimitive.content })
        assertEquals(1, ui.rankResults.size)
        assertEquals("plan-42", ui.rankResults[0].first)
        // CandidateFacts dropped after rank, while candidate bundles remain until user chooses one.
        assertFalse(session.hasHeldFacts("facts-c0"))
        assertFalse(session.hasHeldFacts("facts-c1"))
        assertTrue(session.hasHeldBundle("req-plan-c0"))
        assertTrue(session.hasHeldBundle("req-plan-c1"))

        // User chooses c0 -> commits c0 and drops unused c1 bundle!
        val commitOutcome = session.commitPlanCandidate("req-plan-c0")
        runCurrent()
        assertEquals(RouteCommitOutcome.Committed(rkChosen), commitOutcome.await())
        assertEquals(rkChosen, session.currentRouteKey)
        assertFalse(session.hasHeldBundle("req-plan-c0"))
        assertFalse(session.hasHeldBundle("req-plan-c1"))

        // evaluate_offer declined -> drops avoid bundle & facts
        tickQueue.addLast(
            okTickEnvelope(
                plannerCmds = listOf(
                    buildJsonObject {
                        put("cmd", "start")
                        put("req_id", "req-avoid-declined")
                        put("priority", "avoid_chip")
                        put("distance_class", "short")
                        put("route_key", WireCodec.encodeRouteKey(rkChosen))
                        put("graph_version", rkChosen.graphVersion)
                    },
                ),
            ),
        )
        tickQueue.addLast(
            okTickEnvelope(
                plannerCmds = listOf(
                    buildJsonObject {
                        put("cmd", "evaluate_offer")
                        put("req_id", "req-avoid-declined")
                        put("facts_ref", "facts-alt")
                        put("base_facts_ref", "facts-base")
                    },
                ),
            ),
        )
        session.submitEvent(TickEventPayload.LowMemory)
        advanceTimeBy(50L)
        runCurrent()

        assertEquals(1, fake.avoidOfferEvalCalls.size)
        assertEquals("req-avoid-declined", fake.avoidOfferEvalCalls[0].input["req_id"]!!.jsonPrimitive.content)
        assertFalse(session.hasHeldBundle("req-avoid-declined"))
        assertFalse(session.hasHeldFacts("facts-alt"))
        assertFalse(session.hasHeldFacts("facts-base"))

        // discarded_late log -> drops held bundle & facts for req-late
        tickQueue.addLast(
            okTickEnvelope(
                plannerCmds = listOf(
                    buildJsonObject {
                        put("cmd", "start")
                        put("req_id", "req-late")
                        put("priority", "reroute")
                        put("distance_class", "short")
                        put("route_key", WireCodec.encodeRouteKey(rkChosen))
                        put("graph_version", rkChosen.graphVersion)
                    },
                ),
            ),
        )
        tickQueue.addLast(
            okTickEnvelope(
                log = listOf(
                    buildJsonObject {
                        put("at_mono_ms", 500L)
                        put("what", "discarded_late")
                        put("req_id", "req-late")
                    },
                ),
            ),
        )
        session.submitEvent(TickEventPayload.EngineReset)
        advanceTimeBy(50L)
        runCurrent()
        assertFalse(session.hasHeldBundle("req-late"))
        assertFalse(session.hasHeldFacts("facts-late"))

        // validateOverride runs on actor and returns raw envelope (using typed IntentContract).
        val ovBytes = session.validateOverride(
            ValidateOverrideRequest(
                codeLine = "CXL",
                contract = IntentContract(
                    intentContractId = "ic-nav-1",
                    routeKey = rkChosen,
                    profile = IntentProfile(),
                ),
                utteranceId = "u-cxl",
                utteranceMonoMs = 510L,
                refFrameSeq = 0L,
            ),
        )
        runCurrent()
        val ovJson = Json.parseToJsonElement(String(ovBytes.await(), Charsets.UTF_8)).jsonObject
        assertEquals("rejected", ovJson["data"]!!.jsonObject["result"]!!.jsonPrimitive.content)
        assertEquals(1, fake.validateOverrideCalls.size)
        val sentContract = fake.validateOverrideCalls[0].input["contract"]!!.jsonObject
        assertEquals(1, sentContract["schema_version"]!!.jsonPrimitive.content.toInt())
        assertEquals("ic-nav-1", sentContract["intent_contract_id"]!!.jsonPrimitive.content)
        assertEquals(rkChosen, WireCodec.decodeRouteKey(sentContract["route_key"]!!.jsonObject))

        session.closeAndJoin()
    }

    // 8. Real single-thread actor confinement vs off-actor search thread
    @Test
    fun allCoreApiCallsRunOnSingleActorThreadWhileSearchRunsOffActor() = runTest {
        val actorExecutor = Executors.newSingleThreadExecutor { r -> Thread(r, "nav-actor-test") }
        val searchWorker = Executors.newSingleThreadExecutor { r -> Thread(r, "valhalla-worker-test") }
        try {
            val actorDispatcher = actorExecutor.asCoroutineDispatcher()
            val fake = FakeCoreApi()
            val searchThreadName = AtomicReference<String>()
            val finishedLatch = CountDownLatch(1)
            val tickCounter = AtomicInteger(0)
            val rk = sampleRouteKey(routeRevision = "1")

            fake.onTick = { _, _ ->
                when (tickCounter.incrementAndGet()) {
                    1 -> okTickEnvelope(
                        plannerCmds = listOf(
                            buildJsonObject {
                                put("cmd", "start")
                                put("req_id", "req-threaded")
                                put("priority", "reroute")
                                put("distance_class", "short")
                                put("route_key", WireCodec.encodeRouteKey(rk))
                                put("graph_version", rk.graphVersion)
                            },
                        ),
                    )
                    2 -> {
                        finishedLatch.countDown()
                        okTickEnvelope()
                    }
                    else -> okTickEnvelope()
                }
            }

            val executor = SearchExecutor { _, onComplete ->
                val cancelled = AtomicBoolean(false)
                searchWorker.execute {
                    searchThreadName.set(Thread.currentThread().name)
                    onComplete(
                        SearchExecutionResult(
                            outcome = if (cancelled.get()) SearchOutcome.CANCELLED else SearchOutcome.OK,
                            engineMs = 5L,
                            routeBundleJson = sampleRouteBundleBytes(),
                        ),
                    )
                }
                SearchCancellationHandle { cancelled.set(true) }
            }

            val monoMs = AtomicInteger(1_000)
            val session = NavigationSession(
                coreApi = fake,
                clock = MonotonicClock { monoMs.addAndGet(10).toLong() },
                voiceSink = RecordingVoiceSink(),
                uiSink = RecordingUiSink(),
                searchExecutor = executor,
                scope = backgroundScope,
                actorDispatcher = actorDispatcher,
            )

            session.submitEvent(TickEventPayload.LowMemory)
            assertTrue(finishedLatch.await(5, TimeUnit.SECONDS), "Timed out waiting for off-actor search_finished")
            session.closeAndJoin()

            assertTrue(fake.callThreads.isNotEmpty())
            assertEquals(1, fake.callThreadIds.toSet().size)
            assertTrue(fake.callThreads.all { it.startsWith("nav-actor-test") }, "threads=${fake.callThreads}")
            assertEquals("valhalla-worker-test", searchThreadName.get())
        } finally {
            searchWorker.shutdownNow()
            actorExecutor.shutdownNow()
        }
    }

    // 10. Multiple queued Fixes are all delivered in at_mono_ms order (none silently dropped)
    @Test
    fun multipleQueuedFixesDeliveredInOrderWithoutDroppingAny() = runTest {
        val fake = FakeCoreApi()
        val dispatcher = StandardTestDispatcher(testScheduler)
        val clock = MonotonicClock { testScheduler.currentTime }

        val session = NavigationSession(
            coreApi = fake,
            clock = clock,
            voiceSink = RecordingVoiceSink(),
            uiSink = RecordingUiSink(),
            searchExecutor = SearchExecutor { _, _ -> SearchCancellationHandle {} },
            scope = backgroundScope,
            actorDispatcher = dispatcher,
        )

        advanceTimeBy(400L)
        session.submitFix(Fix(atMonoMs = 300L, latE7 = 356_800_300, lonE7 = 1_397_600_000, accCm = 500))
        session.submitFix(Fix(atMonoMs = 100L, latE7 = 356_800_100, lonE7 = 1_397_600_000, accCm = 500))
        session.submitFix(Fix(atMonoMs = 200L, latE7 = 356_800_200, lonE7 = 1_397_600_000, accCm = 500))
        session.submitEvent(TickEventPayload.LowMemory, atMonoMs = 150L)
        runCurrent()

        assertEquals(3, fake.tickCalls.size)
        val fixTimes = fake.tickCalls.map { it.input["fix"]!!.jsonObject["at_mono_ms"]!!.jsonPrimitive.long }
        assertEquals(listOf(100L, 200L, 300L), fixTimes)
        // Event at 150ms is attached to the 200ms Fix tick.
        assertTrue(fake.tickCalls[0].events.isEmpty())
        assertEquals(listOf("low_memory"), fake.tickCalls[1].events.map { it["kind"]!!.jsonPrimitive.content })
        assertTrue(fake.tickCalls[2].events.isEmpty())

        session.closeAndJoin()
    }

    // 11. Successful normal tick after panic recovery resets consecutive panic counter
    @Test
    fun successfulNormalTickAfterPanicResetsConsecutivePanicCounter() = runTest {
        val fake = FakeCoreApi()
        val voice = RecordingVoiceSink()
        val ui = RecordingUiSink()
        val dispatcher = StandardTestDispatcher(testScheduler)
        val clock = MonotonicClock { testScheduler.currentTime }

        var tickIdx = 0
        fake.onTick = { _, _ ->
            tickIdx += 1
            when (tickIdx) {
                1 -> errEnvelope(DcErrorCodes.PANIC, "first panic")
                2 -> okTickEnvelope() // recovery resend #1
                3 -> okTickEnvelope() // normal tick succeeds -> resets consecutive counter
                4 -> errEnvelope(DcErrorCodes.PANIC, "isolated second panic")
                5 -> okTickEnvelope() // recovery resend #2
                else -> okTickEnvelope()
            }
        }

        val session = NavigationSession(
            coreApi = fake,
            clock = clock,
            voiceSink = voice,
            uiSink = ui,
            searchExecutor = SearchExecutor { _, _ -> SearchCancellationHandle {} },
            scope = backgroundScope,
            actorDispatcher = dispatcher,
        )
        runCurrent()

        // Panic #1 -> recovered (session #2)
        session.submitEvent(TickEventPayload.LowMemory)
        runCurrent()
        assertEquals(NavigationSession.LifecycleState.ACTIVE, session.state)
        assertEquals(2, fake.sessionNewCalls.size)

        // Normal tick succeeds -> resets consecutive panic counter
        session.submitEvent(TickEventPayload.EngineReset)
        runCurrent()
        assertEquals(NavigationSession.LifecycleState.ACTIVE, session.state)

        // Later isolated panic -> recovers again (session #3) instead of halting
        session.submitEvent(TickEventPayload.LowMemory)
        runCurrent()
        assertEquals(NavigationSession.LifecycleState.ACTIVE, session.state)
        assertEquals(3, fake.sessionNewCalls.size)
        assertEquals(0, ui.fallbackCount)

        session.closeAndJoin()
    }

    // 9. Synchronous exception from SearchExecutor.start still reports search_finished(error) once
    @Test
    fun synchronousSearchStartFailureEmitsSearchFinishedErrorOnce() = runTest {
        val fake = FakeCoreApi()
        val dispatcher = StandardTestDispatcher(testScheduler)
        val clock = MonotonicClock { testScheduler.currentTime }
        val rk = sampleRouteKey(routeRevision = "1")

        var step = 0
        fake.onTick = { _, _ ->
            step += 1
            if (step == 1) {
                okTickEnvelope(
                    plannerCmds = listOf(
                        buildJsonObject {
                            put("cmd", "start")
                            put("req_id", "req-boom")
                            put("priority", "reroute")
                            put("distance_class", "short")
                            put("route_key", WireCodec.encodeRouteKey(rk))
                            put("graph_version", rk.graphVersion)
                        },
                    ),
                )
            } else {
                okTickEnvelope()
            }
        }

        val failingExecutor = SearchExecutor { _, _ ->
            throw IllegalStateException("valhalla actor unavailable")
        }

        val session = NavigationSession(
            coreApi = fake,
            clock = clock,
            voiceSink = RecordingVoiceSink(),
            uiSink = RecordingUiSink(),
            searchExecutor = failingExecutor,
            scope = backgroundScope,
            actorDispatcher = dispatcher,
        )

        session.submitEvent(TickEventPayload.LowMemory)
        runCurrent()

        assertEquals(2, fake.tickCalls.size)
        val ev = fake.tickCalls[1].events.single()
        assertEquals("search_finished", ev["kind"]!!.jsonPrimitive.content)
        assertEquals("req-boom", ev["req_id"]!!.jsonPrimitive.content)
        assertEquals("error", ev["outcome"]!!.jsonPrimitive.content)

        session.closeAndJoin()
    }
}
