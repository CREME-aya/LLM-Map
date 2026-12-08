package dev.slmmap.core

import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Deferred
import kotlinx.coroutines.Job
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.selects.select
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import java.io.Closeable
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong

/**
 * Single-actor owner of one Rust `dc_session` (docs 04 §3.2, ADR-0008).
 *
 * Guarantees:
 * - Every `dc_*` call (`sessionNew`, `sessionFree`, `tick`, `routeCommit`, `rank`,
 *   `avoidOfferEval`, `planCandidates`, `validateOverride`) runs exclusively on [actorDispatcher]
 *   (which must be single-threaded / single-lane).
 * - External Fixes and Events are stamped with `at_mono_ms` at submission time, buffered in the
 *   inbox, and passed to `dc_tick` sorted by `at_mono_ms` ascending (arrival order on ties).
 *   `now_mono_ms` is sampled at tick invocation and clamped to `>= max(input at_mono_ms)`.
 * - `dc_tick` is called ONLY on (1) Fix arrival, (2) Event arrival (batched once), and
 *   (3) `next_wake_mono_ms` expiry (single timer, re-armed on every tick, cleared on `null`).
 * - Search execution runs off-actor via [SearchExecutor]; `cancel` signals interruption and
 *   `search_finished` is guaranteed to return to the inbox once per started search.
 * - Route bodies and `CandidateFacts` are retained per `req_id` / `facts_ref` on the actor and
 *   dropped once unused; the previous route body for "戻して" is retained for 5 s and reset to
 *   `route_revision = "0"` before `dc_route_commit`.
 * - On `E_PANIC`: the panicked session is never reused, speech is stopped via [VoiceSink.stopAll],
 *   a fresh session is created with `resume{route_bundle, route_key}`, and current
 *   `history_consent` / `call_state` / `audio_focus` / `thermal` states are re-sent. On a 2nd
 *   consecutive `E_PANIC`, recreation halts and [UiSink.onFallbackOpenGoogleMaps] is triggered
 *   once stopped.
 */
class NavigationSession(
    private val coreApi: CoreApi,
    private val clock: MonotonicClock,
    private val voiceSink: VoiceSink,
    private val uiSink: UiSink,
    private val searchExecutor: SearchExecutor,
    scope: CoroutineScope,
    private val actorDispatcher: CoroutineDispatcher,
    private val config: NavigationSessionConfig = NavigationSessionConfig(),
    private val logger: SessionLogger = SessionLogger.NOOP,
    private val maxDetourRatioPermilleProvider: () -> Int? = { null },
) : Closeable {

    enum class LifecycleState {
        ACTIVE,
        HALTED_AFTER_PANIC,
        CLOSED,
    }

    private sealed interface InboxItem {
        val atMonoMs: Long
        val arrivalSeq: Long

        data class FixItem(
            val fix: Fix,
            override val arrivalSeq: Long,
        ) : InboxItem {
            override val atMonoMs: Long get() = fix.atMonoMs
        }

        data class EventItem(
            val event: StampedTickEvent,
            override val arrivalSeq: Long,
            val searchArtifacts: SearchArtifacts? = null,
            val searchSessionGeneration: Long? = null,
        ) : InboxItem {
            override val atMonoMs: Long get() = event.atMonoMs
        }
    }

    private data class SearchArtifacts(
        val reqId: String,
        val routeBundleJson: ByteArray?,
        val factsRef: String?,
        val factsJson: ByteArray?,
        val baseFactsRef: String?,
        val baseFactsJson: ByteArray?,
    )

    private sealed interface ActorControl {
        data class Wake(val generation: Long) : ActorControl
        data object PruneExpiredUndo : ActorControl
        data class PlanCandidatesCall(
            val requestJson: ByteArray,
            val rankPolicyJson: ByteArray?,
            val rankProfileJson: ByteArray?,
            val result: CompletableDeferred<ByteArray>,
        ) : ActorControl

        data class CommitPlanCandidateCall(
            val reqId: String,
            val acceptedAvoidTransitions: List<AvoidTransition>? = null,
            val result: CompletableDeferred<RouteCommitOutcome>,
        ) : ActorControl

        data class ValidateOverrideCall(
            val requestJson: ByteArray,
            val result: CompletableDeferred<ByteArray>,
        ) : ActorControl

        data class CloseCall(val done: CompletableDeferred<Unit>) : ActorControl
    }

    private data class UndoEntry(
        val bundleJson: ByteArray,
        val expiresAtMonoMs: Long,
    )

    private data class HeldSearch(
        val handle: SearchCancellationHandle,
        val cancelled: Boolean = false,
    )

    /** Tracked persistent environment states re-sent after `E_PANIC` + `resume` (docs 04 §3.2). */
    private data class ResendableState(
        var historyConsentOn: Boolean = false,
        var callActive: Boolean = false,
        var audioFocusGained: Boolean = true,
        var thermalStatus: ThermalStatus = ThermalStatus.NONE,
    )

    private val arrivalSeqCounter = AtomicLong(0L)
    private val inboxQueue = ConcurrentLinkedQueue<InboxItem>()
    private val inboxSignal = Channel<Unit>(Channel.CONFLATED)
    private val controlChannel = Channel<ActorControl>(Channel.UNLIMITED)
    private val closedFlag = AtomicBoolean(false)

    // Actor-confined state (accessed ONLY on actorDispatcher).
    private var sessionHandle: Long = 0L
    private var sessionGeneration: Long = 0L
    private var consecutivePanicCount: Int = 0
    @Volatile
    private var _state: LifecycleState = LifecycleState.ACTIVE
    @Volatile
    private var _currentRouteKey: RouteKey? = null

    private var currentRouteBundle: ByteArray? = null
    private var currentAcceptedAvoidTransitions: List<AvoidTransition>? = null
    private var wakeGeneration: Long = 0L
    private var wakeJob: Job? = null
    private var undoCleanupJob: Job? = null

    private val activeSearches = LinkedHashMap<String, HeldSearch>()
    private val pendingRouteBundles = LinkedHashMap<String, ByteArray>()
    private val factsByRef = LinkedHashMap<String, ByteArray>()
    private val factsRefsByReqId = LinkedHashMap<String, MutableSet<String>>()
    private val undoBundles = LinkedHashMap<String, UndoEntry>()

    // Active plan metadata (for candidate cleanup and optional dc_rank policy/profile).
    private var activePlanRequestId: String? = null
    private val activePlanReqIds = LinkedHashSet<String>()
    private var activePlanRankPolicyJson: ByteArray? = null
    private var activePlanRankProfileJson: ByteArray? = null
    private val activePlanThroughAnchorAvoids = LinkedHashMap<String, AvoidTransition>()

    private val resendableState = ResendableState()
    private var lastFixSpeedCmS: Long? = null
    private var pendingFallbackWhenStopped: Boolean = false
    private var fallbackShown: Boolean = false

    private val actorScopeJob: Job = Job(scope.coroutineContext[Job])
    private val actorScope: CoroutineScope = CoroutineScope(scope.coroutineContext + actorScopeJob + actorDispatcher)
    private val actorJob: Job

    val state: LifecycleState
        get() = _state

    val currentRouteKey: RouteKey?
        get() = _currentRouteKey

    init {
        val initialResume = runCatching { WireCodec.extractInitialResume(config.sessionConfigJson) }.getOrNull()
        if (initialResume != null) {
            _currentRouteKey = initialResume.first
            currentRouteBundle = initialResume.second
            currentAcceptedAvoidTransitions = runCatching {
                WireCodec.extractInitialResumeAcceptedAvoidTransitions(config.sessionConfigJson)
            }.getOrNull()
        }
        actorJob = actorScope.launch(actorDispatcher) {
            runActorLoop()
        }
    }

    /** Enqueues an integer-rounded [Fix] into the inbox and schedules a tick. */
    fun submitFix(fix: Fix) {
        if (closedFlag.get()) return
        inboxQueue.add(InboxItem.FixItem(fix = fix, arrivalSeq = arrivalSeqCounter.getAndIncrement()))
        inboxSignal.trySend(Unit)
    }

    /**
     * Rounds floating-point GNSS measurements once via [Fix.fromDegrees] and enqueues the [Fix].
     */
    fun submitLocation(
        latitudeDeg: Double,
        longitudeDeg: Double,
        accuracyMeters: Double,
        bearingDeg: Double? = null,
        speedMetersPerSec: Double? = null,
        atMonoMs: Long = clock.nowMonoMs(),
    ) {
        submitFix(
            Fix.fromDegrees(
                atMonoMs = atMonoMs,
                latitudeDeg = latitudeDeg,
                longitudeDeg = longitudeDeg,
                accuracyMeters = accuracyMeters,
                bearingDeg = bearingDeg,
                speedMetersPerSec = speedMetersPerSec,
            ),
        )
    }

    /**
     * Stamps [payload] with [atMonoMs] (defaulting to [clock.nowMonoMs] at submission time)
     * and enqueues it into the actor inbox.
     */
    fun submitEvent(payload: TickEventPayload, atMonoMs: Long = clock.nowMonoMs()) {
        if (closedFlag.get()) return
        inboxQueue.add(
            InboxItem.EventItem(
                event = StampedTickEvent(atMonoMs = atMonoMs, payload = payload),
                arrivalSeq = arrivalSeqCounter.getAndIncrement(),
            ),
        )
        inboxSignal.trySend(Unit)
    }

    /** Calls `dc_plan_candidates` on the actor, executes its `planner_cmds`, and updates the wake timer. */
    fun planCandidates(
        requestJson: ByteArray,
        rankPolicyJson: ByteArray? = null,
        rankProfileJson: ByteArray? = null,
    ): Deferred<ByteArray> {
        val result = CompletableDeferred<ByteArray>()
        if (closedFlag.get()) {
            result.completeExceptionally(IllegalStateException("NavigationSession is closed"))
            return result
        }
        controlChannel.trySend(
            ActorControl.PlanCandidatesCall(
                requestJson = requestJson,
                rankPolicyJson = rankPolicyJson,
                rankProfileJson = rankProfileJson,
                result = result,
            ),
        )
        return result
    }

    /** Commits an `ok` candidate search from the current plan chosen by the user. */
    fun commitPlanCandidate(
        reqId: String,
        acceptedAvoidTransitions: List<AvoidTransition>? = null,
    ): Deferred<RouteCommitOutcome> {
        val result = CompletableDeferred<RouteCommitOutcome>()
        if (closedFlag.get()) {
            result.complete(RouteCommitOutcome.SessionUnavailable)
            return result
        }
        controlChannel.trySend(
            ActorControl.CommitPlanCandidateCall(
                reqId = reqId,
                acceptedAvoidTransitions = acceptedAvoidTransitions,
                result = result,
            ),
        )
        return result
    }

    /** Calls `dc_validate_override` on the actor with raw JSON bytes. */
    fun validateOverride(requestJson: ByteArray): Deferred<ByteArray> {
        val result = CompletableDeferred<ByteArray>()
        if (closedFlag.get()) {
            result.completeExceptionally(IllegalStateException("NavigationSession is closed"))
            return result
        }
        controlChannel.trySend(ActorControl.ValidateOverrideCall(requestJson = requestJson, result = result))
        return result
    }

    /** Calls `dc_validate_override` on the actor using a typed [ValidateOverrideRequest]. */
    fun validateOverride(request: ValidateOverrideRequest): Deferred<ByteArray> =
        validateOverride(WireCodec.encodeValidateOverrideRequest(request))

    /**
     * Requests clean actor shutdown and `dc_session_free`. Idempotent.
     * For deterministic test teardown, use [closeAndJoin].
     */
    override fun close() {
        if (closedFlag.compareAndSet(false, true)) {
            controlChannel.trySend(ActorControl.CloseCall(CompletableDeferred()))
        }
    }

    /** Closes the session and suspends until the actor has freed its `dc_session` handle. */
    suspend fun closeAndJoin() {
        val done = CompletableDeferred<Unit>()
        if (closedFlag.compareAndSet(false, true)) {
            controlChannel.trySend(ActorControl.CloseCall(done))
            done.await()
        }
        actorJob.join()
    }

    // --- Test / diagnostic inspection helpers (read-only snapshots) ---

    internal fun hasHeldBundle(reqId: String): Boolean = pendingRouteBundles.containsKey(reqId)
    internal fun hasHeldFacts(factsRef: String): Boolean = factsByRef.containsKey(factsRef)
    internal fun hasHeldUndoBundle(undoReqId: String): Boolean = undoBundles.containsKey(undoReqId)

    // --- Actor loop (strictly confined to actorDispatcher) ---

    private suspend fun runActorLoop() {
        try {
            openInitialSession()
            while (_state != LifecycleState.CLOSED) {
                // Drain inbox before non-close control calls so events submitted prior to
                // commitPlanCandidate / validateOverride / planCandidates are processed in order.
                if (inboxQueue.isNotEmpty()) {
                    inboxSignal.tryReceive()
                    drainInboxAndTick()
                    continue
                }
                val pendingControl = controlChannel.tryReceive().getOrNull()
                if (pendingControl != null) {
                    handleControl(pendingControl)
                    continue
                }
                select<Unit> {
                    inboxSignal.onReceive {
                        drainInboxAndTick()
                    }
                    controlChannel.onReceive { ctrl ->
                        handleControl(ctrl)
                    }
                }
            }
        } finally {
            shutdownOnActor()
        }
    }

    private fun openInitialSession() {
        check(coreApi.abiVersion() == CoreApi.EXPECTED_ABI_VERSION) {
            "dc_core ABI mismatch: expected 0x${CoreApi.EXPECTED_ABI_VERSION.toString(16)}"
        }
        val opened = coreApi.sessionNew(config.sessionConfigJson)
        if (opened.handle == 0L) {
            val errMsg = String(opened.envelope, Charsets.UTF_8)
            logger.onCoreError("session_new", DcErrorCodes.SCHEMA, errMsg)
            throw IllegalArgumentException("dc_session_new failed: $errMsg")
        }
        sessionHandle = opened.handle
        sessionGeneration += 1L
    }

    private fun handleControl(ctrl: ActorControl) {
        when (ctrl) {
            is ActorControl.Wake -> {
                if (ctrl.generation != wakeGeneration || _state != LifecycleState.ACTIVE) return
                wakeJob = null
                // If inbox also accumulated items before wake ran, process them together;
                // otherwise run the scheduled wake tick with no fix and empty events.
                if (inboxQueue.isNotEmpty()) {
                    inboxSignal.tryReceive()
                    drainInboxAndTick()
                } else {
                    executeTick(fix = null, events = emptyList(), isRecoveryResend = false)
                }
            }
            ActorControl.PruneExpiredUndo -> {
                pruneExpiredUndoBundles(clock.nowMonoMs())
            }
            is ActorControl.PlanCandidatesCall -> {
                handlePlanCandidatesCall(ctrl)
            }
            is ActorControl.CommitPlanCandidateCall -> {
                handleCommitPlanCandidateCall(ctrl)
            }
            is ActorControl.ValidateOverrideCall -> {
                handleValidateOverrideCall(ctrl)
            }
            is ActorControl.CloseCall -> {
                _state = LifecycleState.CLOSED
                shutdownOnActor()
                ctrl.done.complete(Unit)
            }
        }
    }

    private fun drainInboxAndTick() {
        val drained = ArrayList<InboxItem>()
        while (true) {
            val item = inboxQueue.poll() ?: break
            drained.add(item)
        }
        if (drained.isEmpty()) return

        if (_state == LifecycleState.HALTED_AFTER_PANIC) {
            // Do not call dc_* after 2 consecutive panics; still observe Fixes so we show
            // "Google Maps で開く" as soon as the vehicle stops (docs 04 §3.2).
            for (item in drained) {
                if (item is InboxItem.FixItem) {
                    lastFixSpeedCmS = item.fix.speedCmS
                    maybeTriggerFallbackIfStopped()
                }
            }
            return
        }
        if (_state != LifecycleState.ACTIVE) return

        val fixes = ArrayList<InboxItem.FixItem>()
        val events = ArrayList<InboxItem.EventItem>()

        for (item in drained) {
            when (item) {
                is InboxItem.FixItem -> fixes.add(item)
                is InboxItem.EventItem -> {
                    // Drop stale search completions belonging to a dead pre-panic session.
                    val gen = item.searchSessionGeneration
                    if (gen != null && gen != sessionGeneration) continue
                    events.add(item)
                }
            }
        }

        fixes.sortWith(compareBy<InboxItem.FixItem> { it.atMonoMs }.thenBy { it.arrivalSeq })
        events.sortWith(compareBy<InboxItem.EventItem> { it.atMonoMs }.thenBy { it.arrivalSeq })

        // Ingest search artifacts and update tracked resendable state before calling dc_tick.
        for (ev in events) {
            ev.searchArtifacts?.let(::ingestSearchArtifacts)
            updateResendableState(ev.event.payload)
        }

        if (fixes.isEmpty()) {
            if (events.isNotEmpty()) {
                executeTick(
                    fix = null,
                    events = events.map { it.event },
                    isRecoveryResend = false,
                )
            }
            return
        }

        if (fixes.size == 1) {
            val fix = fixes[0].fix
            lastFixSpeedCmS = fix.speedCmS
            executeTick(
                fix = fix,
                events = events.map { it.event },
                isRecoveryResend = false,
            )
            return
        }

        // Multiple Fixes queued before the actor ran: preserve every Fix in order (needed for
        // consecutive-fix alignment/off-route confirmation and GPX replay determinism).
        var eventCursor = 0
        for (i in fixes.indices) {
            if (_state != LifecycleState.ACTIVE) break
            val fix = fixes[i].fix
            lastFixSpeedCmS = fix.speedCmS
            val batchEvents = ArrayList<StampedTickEvent>()
            val isLastFix = (i == fixes.lastIndex)
            while (eventCursor < events.size && (isLastFix || events[eventCursor].atMonoMs <= fix.atMonoMs)) {
                batchEvents.add(events[eventCursor].event)
                eventCursor += 1
            }
            executeTick(fix = fix, events = batchEvents, isRecoveryResend = false)
        }
    }

    private fun ingestSearchArtifacts(artifacts: SearchArtifacts) {
        activeSearches.remove(artifacts.reqId)
        if (artifacts.routeBundleJson != null) {
            pendingRouteBundles[artifacts.reqId] = artifacts.routeBundleJson
        }
        val refs = factsRefsByReqId.getOrPut(artifacts.reqId) { LinkedHashSet() }
        if (artifacts.factsRef != null && artifacts.factsJson != null) {
            factsByRef[artifacts.factsRef] = artifacts.factsJson
            refs.add(artifacts.factsRef)
        }
        if (artifacts.baseFactsRef != null && artifacts.baseFactsJson != null) {
            factsByRef[artifacts.baseFactsRef] = artifacts.baseFactsJson
            refs.add(artifacts.baseFactsRef)
        }
        if (refs.isEmpty()) {
            factsRefsByReqId.remove(artifacts.reqId)
        }
    }

    private fun updateResendableState(payload: TickEventPayload) {
        when (payload) {
            is TickEventPayload.HistoryConsent -> resendableState.historyConsentOn = payload.on
            is TickEventPayload.CallState -> resendableState.callActive = payload.active
            TickEventPayload.AudioFocusLost -> resendableState.audioFocusGained = false
            TickEventPayload.AudioFocusGained -> resendableState.audioFocusGained = true
            is TickEventPayload.Thermal -> resendableState.thermalStatus = payload.status
            else -> Unit
        }
    }

    private fun executeTick(
        fix: Fix?,
        events: List<StampedTickEvent>,
        isRecoveryResend: Boolean,
    ) {
        if (_state != LifecycleState.ACTIVE || sessionHandle == 0L) return
        val sampledNow = clock.nowMonoMs()
        var maxInputMonoMs = sampledNow
        if (fix != null && fix.atMonoMs > maxInputMonoMs) maxInputMonoMs = fix.atMonoMs
        for (ev in events) {
            if (ev.atMonoMs > maxInputMonoMs) maxInputMonoMs = ev.atMonoMs
        }
        val nowMonoMs = maxInputMonoMs.coerceAtLeast(0L)
        pruneExpiredUndoBundles(nowMonoMs)

        val tickInputBytes = WireCodec.encodeTickInput(nowMonoMs = nowMonoMs, fix = fix, events = events)
        val rawOutput = coreApi.tick(sessionHandle, tickInputBytes)
        when (val env = WireCodec.decodeEnvelope(rawOutput)) {
            is DcEnvelope.Err -> {
                logger.onCoreError("tick", env.code, env.msg)
                if (env.code == DcErrorCodes.PANIC) {
                    handlePanic("tick")
                }
            }
            is DcEnvelope.Ok -> {
                // Only reset consecutive panic counter after a normal (post-recovery) tick succeeds,
                // so two consecutive panics across recovery still halt session recreation.
                if (!isRecoveryResend) {
                    consecutivePanicCount = 0
                }
                val output = WireCodec.decodeTickOutput(env.data)
                processTickOutput(output, nowMonoMs)
            }
        }
    }

    private fun processTickOutput(output: TickOutput, tickNowMonoMs: Long) {
        // Re-arm the single wake timer on every tick (cancel old; do not arm if null).
        rearmWakeTimer(output.nextWakeMonoMs)

        // 1. Single-source ManeuverHorizon
        if (output.horizon != null) {
            uiSink.onHorizon(output.horizon)
        }

        // 2. voice_cmds in emitted order (Stop does not wait for onStop)
        for (voiceCmd in output.voiceCmds) {
            voiceSink.execute(voiceCmd)
        }

        // 3. ui_cmds in emitted order
        for (uiCmd in output.uiCmds) {
            uiSink.execute(uiCmd)
            if (uiCmd is UiCmd.Dismiss && uiCmd.targetId.startsWith("avoid-")) {
                val reqId = uiCmd.targetId.removePrefix("avoid-")
                dropSearchArtifacts(reqId)
            }
        }

        // 4. log events + discard cleanup
        for (logEvent in output.log) {
            logger.onCoreLog(logEvent)
            val reqId = logEvent.reqId
            if (reqId != null && logEvent.what.startsWith("discarded_")) {
                dropSearchArtifacts(reqId)
            }
        }

        // 5. planner_cmds in emitted order
        for (cmd in output.plannerCmds) {
            if (_state != LifecycleState.ACTIVE) break
            executePlannerCmd(cmd, tickNowMonoMs)
        }
    }

    private fun executePlannerCmd(cmd: PlannerCmd, tickNowMonoMs: Long) {
        when (cmd) {
            is PlannerCmd.Start -> startSearch(cmd)
            is PlannerCmd.Cancel -> cancelSearch(cmd.reqId)
            is PlannerCmd.Commit -> executeCommitCmd(cmd, tickNowMonoMs)
            is PlannerCmd.CancelCommit -> {
                dropSearchArtifacts(cmd.reqId)
            }
            is PlannerCmd.Rank -> executeRankCmd(cmd)
            is PlannerCmd.EvaluateOffer -> executeEvaluateOfferCmd(cmd, tickNowMonoMs)
        }
    }

    private fun startSearch(cmd: PlannerCmd.Start) {
        if (cmd.candidateId != null && activePlanRequestId != null) {
            activePlanReqIds.add(cmd.reqId)
        }
        val gen = sessionGeneration
        val completedOnce = AtomicBoolean(false)

        val onComplete: (SearchExecutionResult) -> Unit = { result ->
            if (completedOnce.compareAndSet(false, true) && !closedFlag.get()) {
                val finishedAt = clock.nowMonoMs()
                val artifacts = if (result.outcome == SearchOutcome.OK) {
                    SearchArtifacts(
                        reqId = cmd.reqId,
                        routeBundleJson = result.routeBundleJson,
                        factsRef = result.factsRef,
                        factsJson = result.factsJson,
                        baseFactsRef = result.baseFactsRef,
                        baseFactsJson = result.baseFactsJson,
                    )
                } else {
                    SearchArtifacts(
                        reqId = cmd.reqId,
                        routeBundleJson = null,
                        factsRef = null,
                        factsJson = null,
                        baseFactsRef = null,
                        baseFactsJson = null,
                    )
                }
                val payload = TickEventPayload.SearchFinished(
                    reqId = cmd.reqId,
                    routeKey = cmd.routeKey,
                    graphVersion = cmd.graphVersion,
                    outcome = result.outcome,
                    factsRef = if (result.outcome == SearchOutcome.OK) result.factsRef else null,
                    baseFactsRef = if (result.outcome == SearchOutcome.OK) result.baseFactsRef else null,
                    engineMs = result.engineMs.coerceAtLeast(0L),
                )
                inboxQueue.add(
                    InboxItem.EventItem(
                        event = StampedTickEvent(atMonoMs = finishedAt, payload = payload),
                        arrivalSeq = arrivalSeqCounter.getAndIncrement(),
                        searchArtifacts = artifacts,
                        searchSessionGeneration = gen,
                    ),
                )
                inboxSignal.trySend(Unit)
            }
        }

        val handle = try {
            searchExecutor.start(cmd, onComplete)
        } catch (t: Throwable) {
            logger.onDiagnostic("search_start_failed", "req_id=${cmd.reqId}: ${t.message}")
            onComplete(SearchExecutionResult(outcome = SearchOutcome.ERROR, engineMs = 0L))
            return
        }

        if (!completedOnce.get()) {
            activeSearches[cmd.reqId] = HeldSearch(handle = handle)
        }
    }

    private fun cancelSearch(reqId: String) {
        val held = activeSearches[reqId] ?: return
        if (!held.cancelled) {
            activeSearches[reqId] = held.copy(cancelled = true)
            held.handle.cancel()
        }
    }

    private fun executeCommitCmd(cmd: PlannerCmd.Commit, nowMonoMs: Long) {
        pruneExpiredUndoBundles(nowMonoMs)

        val undoEntry = undoBundles[cmd.reqId]
        val (rawBundle, isUndo) = when {
            undoEntry != null -> undoEntry.bundleJson to true
            pendingRouteBundles.containsKey(cmd.reqId) -> pendingRouteBundles.getValue(cmd.reqId) to false
            else -> {
                logger.onDiagnostic("commit_missing_bundle", "No held bundle for req_id=${cmd.reqId}")
                return
            }
        }

        // Undo commits MUST carry route_revision "0" so Rust assigns current + 1 (docs 04 §3.2, 03 §3.1).
        val bundleForCommit = if (isUndo) {
            WireCodec.resetBundleRouteRevisionToZero(rawBundle)
        } else {
            rawBundle
        }

        val reqBytes = WireCodec.buildRouteCommitRequest(
            reqId = cmd.reqId,
            expectedRouteKey = cmd.routeKey,
            bundleJson = bundleForCommit,
        )
        val rawResp = coreApi.routeCommit(sessionHandle, reqBytes)
        when (val env = WireCodec.decodeEnvelope(rawResp)) {
            is DcEnvelope.Ok -> {
                val newRouteKey = WireCodec.decodeRouteCommitRouteKey(env.data)
                val previousBundle = currentRouteBundle
                if (cmd.undoReqId != null && previousBundle != null) {
                    val expiresAt = clock.nowMonoMs() + config.undoRetentionMs
                    undoBundles[cmd.undoReqId] = UndoEntry(
                        bundleJson = previousBundle,
                        expiresAtMonoMs = expiresAt,
                    )
                    scheduleUndoCleanup()
                }
                val previousKey = _currentRouteKey
                if (previousKey != null &&
                    (previousKey.tripId != newRouteKey.tripId || previousKey.graphVersion != newRouteKey.graphVersion)
                ) {
                    currentAcceptedAvoidTransitions = null
                }
                _currentRouteKey = newRouteKey
                currentRouteBundle = bundleForCommit
                if (isUndo) {
                    undoBundles.remove(cmd.reqId)
                } else {
                    dropSearchArtifacts(cmd.reqId)
                }
            }
            is DcEnvelope.Err -> {
                logger.onCoreError("route_commit", env.code, env.msg)
                when (env.code) {
                    DcErrorCodes.STALE -> {
                        if (isUndo) undoBundles.remove(cmd.reqId) else dropSearchArtifacts(cmd.reqId)
                    }
                    DcErrorCodes.PANIC -> {
                        handlePanic("route_commit")
                    }
                    else -> Unit
                }
            }
        }
    }

    private fun executeRankCmd(cmd: PlannerCmd.Rank) {
        val factsList = ArrayList<ByteArray>(cmd.factsRefs.size)
        for (ref in cmd.factsRefs) {
            val bytes = factsByRef[ref]
            if (bytes != null) {
                factsList.add(bytes)
            } else {
                logger.onDiagnostic("rank_missing_facts", "Missing CandidateFacts for ref=$ref")
            }
        }

        val reqBytes = WireCodec.buildRankRequest(
            factsJsonList = factsList,
            policyJson = activePlanRankPolicyJson,
            profileJson = activePlanRankProfileJson,
            throughAnchorAvoids = activePlanThroughAnchorAvoids,
        )
        val rawResp = coreApi.rank(reqBytes)
        when (val env = WireCodec.decodeEnvelope(rawResp)) {
            is DcEnvelope.Ok -> {
                val dataBytes = env.data.toString().toByteArray(Charsets.UTF_8)
                uiSink.onRankResult(cmd.planRequestId, dataBytes)
            }
            is DcEnvelope.Err -> {
                logger.onCoreError("rank", env.code, env.msg)
                if (env.code == DcErrorCodes.PANIC) {
                    handlePanic("rank")
                }
            }
        }

        // Plan ranking is finished: release CandidateFacts consumed by this rank call.
        // Candidate route bodies stay held until one is committed or a new plan supersedes them.
        for (ref in cmd.factsRefs) {
            factsByRef.remove(ref)
        }
    }

    private fun executeEvaluateOfferCmd(cmd: PlannerCmd.EvaluateOffer, nowMonoMs: Long) {
        val altFacts = factsByRef[cmd.factsRef]
        val baseFacts = factsByRef[cmd.baseFactsRef]
        if (altFacts == null || baseFacts == null) {
            logger.onDiagnostic(
                "evaluate_offer_missing_facts",
                "req_id=${cmd.reqId}, hasAlt=${altFacts != null}, hasBase=${baseFacts != null}",
            )
            dropSearchArtifacts(cmd.reqId)
            return
        }

        val evalNow = maxOf(clock.nowMonoMs(), nowMonoMs)
        val reqBytes = WireCodec.buildAvoidOfferEvalRequest(
            reqId = cmd.reqId,
            nowMonoMs = evalNow,
            altFactsJson = altFacts,
            baseFactsJson = baseFacts,
            maxDetourRatioPermille = maxDetourRatioPermilleProvider(),
        )
        val rawResp = coreApi.avoidOfferEval(sessionHandle, reqBytes)
        when (val env = WireCodec.decodeEnvelope(rawResp)) {
            is DcEnvelope.Ok -> {
                val resultTag = env.data.jsonObject["result"]?.takeUnless { it is JsonNull }?.jsonPrimitive?.content
                if (resultTag == "declined") {
                    dropSearchArtifacts(cmd.reqId)
                } else {
                    // Offered: keep route body for consent commit, release consumed facts.
                    factsByRef.remove(cmd.factsRef)
                    factsByRef.remove(cmd.baseFactsRef)
                    factsRefsByReqId.remove(cmd.reqId)
                }
            }
            is DcEnvelope.Err -> {
                logger.onCoreError("avoid_offer_eval", env.code, env.msg)
                if (env.code == DcErrorCodes.PANIC) {
                    handlePanic("avoid_offer_eval")
                } else {
                    dropFactsForReq(cmd.reqId)
                }
            }
        }
    }

    private fun handlePlanCandidatesCall(call: ActorControl.PlanCandidatesCall) {
        if (_state != LifecycleState.ACTIVE || sessionHandle == 0L) {
            call.result.completeExceptionally(IllegalStateException("NavigationSession is not active: $_state"))
            return
        }
        val rawResp = coreApi.planCandidates(sessionHandle, call.requestJson)
        when (val env = WireCodec.decodeEnvelope(rawResp)) {
            is DcEnvelope.Ok -> {
                consecutivePanicCount = 0
                val parsed = WireCodec.decodePlanCandidatesOutput(env.data)
                if (activePlanRequestId != null && activePlanRequestId != parsed.planRequestId) {
                    dropActivePlanArtifacts()
                }
                activePlanRequestId = parsed.planRequestId
                activePlanRankPolicyJson = call.rankPolicyJson
                activePlanRankProfileJson = call.rankProfileJson
                activePlanThroughAnchorAvoids.putAll(parsed.throughAnchorAvoids)

                rearmWakeTimer(parsed.nextWakeMonoMs)
                for (logEvent in parsed.log) {
                    logger.onCoreLog(logEvent)
                    val reqId = logEvent.reqId
                    if (reqId != null && logEvent.what.startsWith("discarded_")) {
                        dropSearchArtifacts(reqId)
                    }
                }
                val now = clock.nowMonoMs()
                for (cmd in parsed.plannerCmds) {
                    if (_state != LifecycleState.ACTIVE) break
                    executePlannerCmd(cmd, now)
                }
                call.result.complete(rawResp)
            }
            is DcEnvelope.Err -> {
                logger.onCoreError("plan_candidates", env.code, env.msg)
                if (env.code == DcErrorCodes.PANIC) {
                    handlePanic("plan_candidates")
                }
                call.result.complete(rawResp)
            }
        }
    }

    private fun handleCommitPlanCandidateCall(call: ActorControl.CommitPlanCandidateCall) {
        if (_state != LifecycleState.ACTIVE || sessionHandle == 0L) {
            call.result.complete(RouteCommitOutcome.SessionUnavailable)
            return
        }
        val bundle = pendingRouteBundles[call.reqId]
        if (bundle == null) {
            call.result.complete(RouteCommitOutcome.MissingBundle)
            return
        }
        val reqBytes = WireCodec.buildRouteCommitRequest(
            reqId = call.reqId,
            expectedRouteKey = _currentRouteKey,
            bundleJson = bundle,
            acceptedAvoidTransitions = call.acceptedAvoidTransitions,
        )
        val rawResp = coreApi.routeCommit(sessionHandle, reqBytes)
        when (val env = WireCodec.decodeEnvelope(rawResp)) {
            is DcEnvelope.Ok -> {
                consecutivePanicCount = 0
                val newKey = WireCodec.decodeRouteCommitRouteKey(env.data)
                val previousKey = _currentRouteKey
                val sameTripAndGraph = previousKey != null &&
                    previousKey.tripId == newKey.tripId &&
                    previousKey.graphVersion == newKey.graphVersion
                if (call.acceptedAvoidTransitions != null) {
                    currentAcceptedAvoidTransitions = call.acceptedAvoidTransitions.toList()
                } else if (!sameTripAndGraph) {
                    currentAcceptedAvoidTransitions = null
                }
                _currentRouteKey = newKey
                currentRouteBundle = bundle
                dropSearchArtifacts(call.reqId)
                // Plan commit window closes once one candidate is committed.
                dropActivePlanArtifacts()
                call.result.complete(RouteCommitOutcome.Committed(newKey))
            }
            is DcEnvelope.Err -> {
                logger.onCoreError("route_commit", env.code, env.msg)
                when (env.code) {
                    DcErrorCodes.STALE -> dropSearchArtifacts(call.reqId)
                    DcErrorCodes.PANIC -> handlePanic("route_commit")
                    else -> Unit
                }
                call.result.complete(RouteCommitOutcome.Failed(env.code, env.msg))
            }
        }
    }

    private fun handleValidateOverrideCall(call: ActorControl.ValidateOverrideCall) {
        if (_state != LifecycleState.ACTIVE || sessionHandle == 0L) {
            call.result.completeExceptionally(IllegalStateException("NavigationSession is not active: $_state"))
            return
        }
        val rawResp = coreApi.validateOverride(sessionHandle, call.requestJson)
        when (val env = WireCodec.decodeEnvelope(rawResp)) {
            is DcEnvelope.Ok -> {
                consecutivePanicCount = 0
            }
            is DcEnvelope.Err -> {
                logger.onCoreError("validate_override", env.code, env.msg)
                if (env.code == DcErrorCodes.PANIC) {
                    handlePanic("validate_override")
                }
            }
        }
        call.result.complete(rawResp)
    }

    /**
     * `E_PANIC` recovery (docs 04 §3.2):
     * 1. Never use the panicked session again (free it and clear handle).
     * 2. Cancel timers and active searches, clear non-carried-over state, stop all speech.
     * 3. On 2nd consecutive panic -> halt recreation and trigger "Google Maps で開く" when stopped.
     * 4. Otherwise -> `dc_session_new` with `resume{route_bundle, route_key}` (if a route is active)
     *    and immediately re-send `history_consent`, `call_state`, `audio_focus`, `thermal`.
     */
    private fun handlePanic(sourceOp: String) {
        consecutivePanicCount += 1
        logger.onDiagnostic("panic_recovery", "source=$sourceOp consecutive=$consecutivePanicCount")

        // Dispose panicked handle immediately so it is never called again.
        val deadHandle = sessionHandle
        sessionHandle = 0L
        if (deadHandle != 0L) {
            coreApi.sessionFree(deadHandle)
        }

        // Stop timers, active searches, and non-carried-over transient state.
        cancelWakeTimer()
        cancelUndoCleanupTimer()
        cancelAllActiveSearches()
        clearTransientStateForPanic()

        // Stop all speech before recreating or halting (docs 04 §3.2).
        voiceSink.stopAll()

        if (consecutivePanicCount >= config.maxConsecutivePanics) {
            enterHaltedFallbackState()
            return
        }

        val routeKey = _currentRouteKey
        val routeBundle = currentRouteBundle
        val newConfigJson = if (routeKey != null && routeBundle != null) {
            WireCodec.buildResumeSessionConfig(
                baseConfigJson = config.sessionConfigJson,
                routeBundleJson = routeBundle,
                routeKey = routeKey,
                acceptedAvoidTransitions = currentAcceptedAvoidTransitions,
            )
        } else {
            config.sessionConfigJson
        }

        val reopened = coreApi.sessionNew(newConfigJson)
        if (reopened.handle == 0L) {
            val errMsg = String(reopened.envelope, Charsets.UTF_8)
            logger.onCoreError("session_new_resume", DcErrorCodes.PANIC, errMsg)
            consecutivePanicCount = config.maxConsecutivePanics
            enterHaltedFallbackState()
            return
        }

        sessionHandle = reopened.handle
        sessionGeneration += 1L

        // Immediately re-send the 4 current device/user states as events in one tick.
        val now = clock.nowMonoMs().coerceAtLeast(0L)
        val audioFocusEvent = if (resendableState.audioFocusGained) {
            TickEventPayload.AudioFocusGained
        } else {
            TickEventPayload.AudioFocusLost
        }
        val stateEvents = listOf(
            StampedTickEvent(now, TickEventPayload.HistoryConsent(resendableState.historyConsentOn)),
            StampedTickEvent(now, TickEventPayload.CallState(resendableState.callActive)),
            StampedTickEvent(now, audioFocusEvent),
            StampedTickEvent(now, TickEventPayload.Thermal(resendableState.thermalStatus)),
        )
        executeTick(fix = null, events = stateEvents, isRecoveryResend = true)
    }

    private fun enterHaltedFallbackState() {
        _state = LifecycleState.HALTED_AFTER_PANIC
        pendingFallbackWhenStopped = true
        maybeTriggerFallbackIfStopped()
    }

    private fun maybeTriggerFallbackIfStopped() {
        if (!pendingFallbackWhenStopped || fallbackShown) return
        val speed = lastFixSpeedCmS
        val isStopped = speed == null || speed <= config.stoppedSpeedThresholdCmS
        if (isStopped) {
            fallbackShown = true
            pendingFallbackWhenStopped = false
            uiSink.onFallbackOpenGoogleMaps()
        }
    }

    private fun rearmWakeTimer(nextWakeMonoMs: Long?) {
        cancelWakeTimer()
        if (nextWakeMonoMs == null || _state != LifecycleState.ACTIVE) return
        val gen = wakeGeneration
        val delayMs = (nextWakeMonoMs - clock.nowMonoMs()).coerceAtLeast(0L)
        wakeJob = actorScope.launch(actorDispatcher) {
            delay(delayMs)
            controlChannel.trySend(ActorControl.Wake(gen))
        }
    }

    private fun cancelWakeTimer() {
        wakeGeneration += 1L
        wakeJob?.cancel()
        wakeJob = null
    }

    private fun scheduleUndoCleanup() {
        cancelUndoCleanupTimer()
        if (undoBundles.isEmpty() || _state != LifecycleState.ACTIVE) return
        val earliestExpiry = undoBundles.values.minOf { it.expiresAtMonoMs }
        val delayMs = (earliestExpiry - clock.nowMonoMs()).coerceAtLeast(0L)
        undoCleanupJob = actorScope.launch(actorDispatcher) {
            delay(delayMs)
            controlChannel.trySend(ActorControl.PruneExpiredUndo)
        }
    }

    private fun cancelUndoCleanupTimer() {
        undoCleanupJob?.cancel()
        undoCleanupJob = null
    }

    private fun pruneExpiredUndoBundles(nowMonoMs: Long) {
        if (undoBundles.isEmpty()) return
        val iter = undoBundles.entries.iterator()
        var removed = false
        while (iter.hasNext()) {
            val entry = iter.next()
            if (nowMonoMs >= entry.value.expiresAtMonoMs) {
                iter.remove()
                removed = true
            }
        }
        if (removed) {
            if (undoBundles.isEmpty()) {
                cancelUndoCleanupTimer()
            } else {
                scheduleUndoCleanup()
            }
        }
    }

    private fun dropSearchArtifacts(reqId: String) {
        pendingRouteBundles.remove(reqId)
        activePlanReqIds.remove(reqId)
        dropFactsForReq(reqId)
    }

    private fun dropFactsForReq(reqId: String) {
        val refs = factsRefsByReqId.remove(reqId) ?: return
        for (ref in refs) {
            factsByRef.remove(ref)
        }
    }

    private fun dropActivePlanArtifacts() {
        val toDrop = activePlanReqIds.toList()
        activePlanReqIds.clear()
        for (reqId in toDrop) {
            pendingRouteBundles.remove(reqId)
            dropFactsForReq(reqId)
        }
        activePlanRequestId = null
        activePlanRankPolicyJson = null
        activePlanRankProfileJson = null
        activePlanThroughAnchorAvoids.clear()
    }

    private fun cancelAllActiveSearches() {
        val running = activeSearches.values.toList()
        activeSearches.clear()
        for (held in running) {
            if (!held.cancelled) {
                held.handle.cancel()
            }
        }
    }

    private fun clearTransientStateForPanic() {
        pendingRouteBundles.clear()
        factsByRef.clear()
        factsRefsByReqId.clear()
        undoBundles.clear()
        activePlanReqIds.clear()
        activePlanRequestId = null
        activePlanRankPolicyJson = null
        activePlanRankProfileJson = null
        activePlanThroughAnchorAvoids.clear()
    }

    private fun shutdownOnActor() {
        _state = LifecycleState.CLOSED
        cancelWakeTimer()
        cancelUndoCleanupTimer()
        cancelAllActiveSearches()
        clearTransientStateForPanic()
        val h = sessionHandle
        sessionHandle = 0L
        if (h != 0L) {
            coreApi.sessionFree(h)
        }
        // Fail any control calls that were queued after shutdown began.
        while (true) {
            val ctrl = controlChannel.tryReceive().getOrNull() ?: break
            when (ctrl) {
                is ActorControl.CloseCall -> ctrl.done.complete(Unit)
                is ActorControl.CommitPlanCandidateCall -> ctrl.result.complete(RouteCommitOutcome.SessionUnavailable)
                is ActorControl.PlanCandidatesCall -> ctrl.result.completeExceptionally(
                    IllegalStateException("NavigationSession is closed"),
                )
                is ActorControl.ValidateOverrideCall -> ctrl.result.completeExceptionally(
                    IllegalStateException("NavigationSession is closed"),
                )
                is ActorControl.Wake, ActorControl.PruneExpiredUndo -> Unit
            }
        }
        actorScopeJob.cancel()
    }
}
