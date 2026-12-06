package dev.slmmap.core

import kotlinx.serialization.json.JsonObject

/**
 * Injectable monotonic millisecond clock (Android production uses
 * `SystemClock.elapsedRealtimeNanos() / 1_000_000L`; JVM tests use virtual time).
 */
fun interface MonotonicClock {
    fun nowMonoMs(): Long
}

/**
 * Sink for `TickOutput.voice_cmds` and panic silence (docs 04 §3.2, 05 §5).
 */
interface VoiceSink {
    /**
     * Executes one voice command in the order emitted by `dc_tick`.
     * `Stop` must act immediately without waiting for an `onStop` callback before a following P1.
     */
    fun execute(cmd: VoiceCmd)

    /** Silences all speech immediately (invoked before recreating a panicked session). */
    fun stopAll()
}

/**
 * Sink for `TickOutput.horizon`, `TickOutput.ui_cmds`, comparison results, and fatal fallback UI
 * (docs 04 §1, §3.2).
 */
interface UiSink {
    /** Single-source ManeuverHorizon snapshot emitted whenever `frame_seq` advances. */
    fun onHorizon(horizon: JsonObject) {}

    /** Executes one `UiCmd` (`show_confirm`, `dismiss`, `save_for_later`). */
    fun execute(cmd: UiCmd) {}

    /** Delivers raw `dc_rank` result bytes (`RouteComparison` data payload) for a plan. */
    fun onRankResult(planRequestId: String, comparisonDataJson: ByteArray) {}

    /**
     * Shows the "Google Maps で開く" fallback escape hatch after 2 consecutive `E_PANIC` failures
     * (once the vehicle is stopped, docs 04 §3.2 / 07 §2.6).
     */
    fun onFallbackOpenGoogleMaps() {}
}

/**
 * Cancellation handle for one running route search (e.g. Valhalla interrupt flag).
 */
fun interface SearchCancellationHandle {
    /** Requests cooperative interruption. Must be thread-safe and idempotent. */
    fun cancel()
}

/**
 * Result returned by [SearchExecutor] when a search actually finishes (ok, cancelled, or error).
 *
 * When [outcome] is [SearchOutcome.OK], [routeBundleJson] and optional [factsJson] / [baseFactsJson]
 * are transferred to [NavigationSession]'s actor-confined artifact store.
 */
data class SearchExecutionResult(
    val outcome: SearchOutcome,
    val engineMs: Long,
    val routeBundleJson: ByteArray? = null,
    val factsRef: String? = null,
    val factsJson: ByteArray? = null,
    val baseFactsRef: String? = null,
    val baseFactsJson: ByteArray? = null,
)

/**
 * Off-actor executor for `planner_cmds: start` / `cancel` (Valhalla C++ in production;
 * fake/virtual-time executor in JVM tests).
 */
fun interface SearchExecutor {
    /**
     * Starts a search off the actor thread.
     * Implementations MUST invoke [onComplete] when the search actually terminates (even after
     * [SearchCancellationHandle.cancel] was called). [NavigationSession] wraps [onComplete] so
     * `search_finished` is enqueued back into the inbox at most once per started search.
     */
    fun start(
        request: PlannerCmd.Start,
        onComplete: (SearchExecutionResult) -> Unit,
    ): SearchCancellationHandle
}

/**
 * Structured logger for `dc_*` errors and `TickOutput.log` events.
 */
interface SessionLogger {
    fun onCoreLog(event: LogEvent) {}
    fun onCoreError(operation: String, code: String, message: String) {}
    fun onDiagnostic(tag: String, message: String) {}

    companion object {
        val NOOP: SessionLogger = object : SessionLogger {}
    }
}

/**
 * Outcome of an explicit `commitPlanCandidate` or internal `route_commit` call.
 */
sealed interface RouteCommitOutcome {
    data class Committed(val routeKey: RouteKey) : RouteCommitOutcome
    data class Failed(val code: String, val message: String) : RouteCommitOutcome
    data object MissingBundle : RouteCommitOutcome
    data object SessionUnavailable : RouteCommitOutcome
}

/**
 * Tuning parameters for [NavigationSession].
 *
 * Provisional defaults (see docs 04 §3.2, 03 §3.1, 07 §1):
 * - [undoRetentionMs]: 5,000 ms (03 §3.1 / 04 §3.2).
 * - [maxConsecutivePanics]: 2 (04 §3.2: stop recreating on 2nd consecutive `E_PANIC`).
 * - [stoppedSpeedThresholdCmS]: 50 cm/s (~1.8 km/h, provisional threshold for "停車" when showing
 *   the Google Maps fallback after repeated `E_PANIC`).
 */
data class NavigationSessionConfig(
    val sessionConfigJson: ByteArray = "{}".toByteArray(Charsets.UTF_8),
    val undoRetentionMs: Long = DEFAULT_UNDO_RETENTION_MS,
    val maxConsecutivePanics: Int = DEFAULT_MAX_CONSECUTIVE_PANICS,
    val stoppedSpeedThresholdCmS: Long = DEFAULT_STOPPED_SPEED_THRESHOLD_CM_S,
) {
    init {
        require(undoRetentionMs >= 0L) { "undoRetentionMs must be >= 0" }
        require(maxConsecutivePanics >= 1) { "maxConsecutivePanics must be >= 1" }
        require(stoppedSpeedThresholdCmS >= 0L) { "stoppedSpeedThresholdCmS must be >= 0" }
    }

    companion object {
        const val DEFAULT_UNDO_RETENTION_MS: Long = 5_000L
        const val DEFAULT_MAX_CONSECUTIVE_PANICS: Int = 2
        const val DEFAULT_STOPPED_SPEED_THRESHOLD_CM_S: Long = 50L
    }
}
