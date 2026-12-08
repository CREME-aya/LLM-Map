package dev.slmmap.core

import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.boolean
import kotlinx.serialization.json.buildJsonArray
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.contentOrNull
import kotlinx.serialization.json.int
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.long
import kotlinx.serialization.json.longOrNull
import kotlinx.serialization.json.put
import java.io.ByteArrayOutputStream

/**
 * Pure-JVM wire models matching `schema/common.schema.json`, `schema/tick.schema.json`,
 * and `schema/intent-contract.schema.json`.
 *
 * Conventions (docs 02 §2.1, 04 §2, ADR-0008):
 * - Monotonic timestamps (`*_mono_ms`) are JSON integers (`Long`).
 * - Web-reachable u64 identifiers/revisions (`trip_revision`, `route_revision`) are decimal strings.
 * - Enum values are `snake_case`.
 */
data class RouteKey(
    val tripId: String,
    val tripRevision: String,
    val routeRevision: String,
    val graphVersion: String,
)

/**
 * L2 `profile_weights` snapshot passed inside [IntentContract] (docs 03 §4.2 / §5,
 * `schema/intent-contract.schema.json`).
 */
data class IntentProfile(
    val rightTurnPenaltyPermille: Int = DEFAULT_PENALTY_PERMILLE,
    val narrowRoadPenaltyPermille: Int = DEFAULT_PENALTY_PERMILLE,
    val mergePenaltyPermille: Int = DEFAULT_PENALTY_PERMILLE,
    val maxDetourRatioPermille: Int? = null,
) {
    init {
        require(rightTurnPenaltyPermille in PENALTY_PERMILLE_MIN..PENALTY_PERMILLE_MAX) {
            "rightTurnPenaltyPermille out of range ($PENALTY_PERMILLE_MIN..$PENALTY_PERMILLE_MAX): $rightTurnPenaltyPermille"
        }
        require(narrowRoadPenaltyPermille in PENALTY_PERMILLE_MIN..PENALTY_PERMILLE_MAX) {
            "narrowRoadPenaltyPermille out of range ($PENALTY_PERMILLE_MIN..$PENALTY_PERMILLE_MAX): $narrowRoadPenaltyPermille"
        }
        require(mergePenaltyPermille in PENALTY_PERMILLE_MIN..PENALTY_PERMILLE_MAX) {
            "mergePenaltyPermille out of range ($PENALTY_PERMILLE_MIN..$PENALTY_PERMILLE_MAX): $mergePenaltyPermille"
        }
        if (maxDetourRatioPermille != null) {
            require(maxDetourRatioPermille in MAX_DETOUR_RATIO_PERMILLE_MIN..MAX_DETOUR_RATIO_PERMILLE_MAX) {
                "maxDetourRatioPermille out of range ($MAX_DETOUR_RATIO_PERMILLE_MIN..$MAX_DETOUR_RATIO_PERMILLE_MAX): $maxDetourRatioPermille"
            }
        }
    }

    companion object {
        const val DEFAULT_PENALTY_PERMILLE: Int = 1_000
        const val PENALTY_PERMILLE_MIN: Int = 250
        const val PENALTY_PERMILLE_MAX: Int = 4_000
        const val MAX_DETOUR_RATIO_PERMILLE_MIN: Int = 1_000
        const val MAX_DETOUR_RATIO_PERMILLE_MAX: Int = 1_350
    }
}

/**
 * Contract passed by Kotlin into `dc_validate_override` (docs 03 §4.2,
 * `schema/intent-contract.schema.json`).
 *
 * Carries only what Kotlin owns (SQLite L2 [profile] and observed [routeKey]).
 * Driving state, active L3 weights, active detour, and Phase 2 `through_ref` are excluded.
 */
data class IntentContract(
    val intentContractId: String,
    val routeKey: RouteKey,
    val profile: IntentProfile = IntentProfile(),
    val schemaVersion: Int = SCHEMA_VERSION,
) {
    init {
        require(schemaVersion == SCHEMA_VERSION) { "Unsupported IntentContract schemaVersion: $schemaVersion" }
        require(intentContractId.isNotEmpty()) { "intentContractId must not be empty" }
        require(routeKey.tripId.isNotEmpty()) { "routeKey.tripId must not be empty" }
        require(routeKey.graphVersion.isNotEmpty()) { "routeKey.graphVersion must not be empty" }
        require(isValidU64Str(routeKey.tripRevision)) { "routeKey.tripRevision invalid U64Str: ${routeKey.tripRevision}" }
        require(isValidU64Str(routeKey.routeRevision)) { "routeKey.routeRevision invalid U64Str: ${routeKey.routeRevision}" }
    }

    companion object {
        const val SCHEMA_VERSION: Int = 1
        private val U64_STR_REGEX = Regex("^(0|[1-9][0-9]{0,19})$")

        internal fun isValidU64Str(value: String): Boolean =
            U64_STR_REGEX.matches(value) && value.toULongOrNull() != null
    }
}

/**
 * Request for `dc_validate_override` (docs 02 §2.1 #7, 03 §4.2).
 */
data class ValidateOverrideRequest(
    val codeLine: String,
    val contract: IntentContract,
    val utteranceId: String,
    val utteranceMonoMs: Long,
    val refFrameSeq: Long,
    val pendingOfferId: String? = null,
) {
    init {
        require(utteranceId.isNotEmpty()) { "utteranceId must not be empty" }
        require(utteranceMonoMs >= 0L) { "utteranceMonoMs must be >= 0: $utteranceMonoMs" }
        require(refFrameSeq >= 0L) { "refFrameSeq must be >= 0: $refFrameSeq" }
    }
}

/**
 * Integer-only GNSS fix (docs 04 §3.1, ADR-0008).
 * Use [fromDegrees] to round floating-point coordinates once at the boundary.
 */
data class Fix(
    val atMonoMs: Long,
    val latE7: Int,
    val lonE7: Int,
    val accCm: Long,
    val bearingCdeg: Int? = null,
    val speedCmS: Long? = null,
) {
    init {
        require(atMonoMs >= 0L) { "atMonoMs must be >= 0: $atMonoMs" }
        require(latE7 in -900_000_000..900_000_000) { "latE7 out of range: $latE7" }
        require(lonE7 in -1_800_000_000..1_800_000_000) { "lonE7 out of range: $lonE7" }
        require(accCm in 0L..RouteChunk.U32_MAX) { "accCm out of u32 range: $accCm" }
        if (bearingCdeg != null) {
            require(bearingCdeg in 0..35_999) { "bearingCdeg out of range (0..35999): $bearingCdeg" }
        }
        if (speedCmS != null) {
            require(speedCmS in 0L..RouteChunk.U32_MAX) { "speedCmS out of u32 range: $speedCmS" }
        }
    }

    companion object {
        private const val FULL_CIRCLE_CDEG = 36_000L

        /**
         * Rounds floating-point GNSS measurements to deterministic integers once (docs 04 §3.1).
         * Bearing wraps modulo 36000 so 359.996° rounds to 36000 and becomes 0.
         */
        fun fromDegrees(
            atMonoMs: Long,
            latitudeDeg: Double,
            longitudeDeg: Double,
            accuracyMeters: Double,
            bearingDeg: Double? = null,
            speedMetersPerSec: Double? = null,
        ): Fix {
            val latE7 = Math.round(latitudeDeg * 1e7).toInt()
            val lonE7 = Math.round(longitudeDeg * 1e7).toInt()
            val accCm = Math.round(accuracyMeters * 100.0).coerceAtLeast(0L)
            val bearingCdeg = bearingDeg?.let { deg ->
                (((Math.round(deg * 100.0) % FULL_CIRCLE_CDEG) + FULL_CIRCLE_CDEG) % FULL_CIRCLE_CDEG).toInt()
            }
            val speedCmS = speedMetersPerSec?.let { spd ->
                Math.round(spd * 100.0).coerceAtLeast(0L)
            }
            return Fix(
                atMonoMs = atMonoMs,
                latE7 = latE7,
                lonE7 = lonE7,
                accCm = accCm,
                bearingCdeg = bearingCdeg,
                speedCmS = speedCmS,
            )
        }
    }
}

enum class ThermalStatus(val wireValue: String) {
    NONE("none"),
    LIGHT("light"),
    MODERATE("moderate"),
    SEVERE("severe"),
    CRITICAL("critical"),
    EMERGENCY("emergency"),
    SHUTDOWN("shutdown"),
    ;

    companion object {
        fun fromWire(value: String): ThermalStatus =
            entries.firstOrNull { it.wireValue == value }
                ?: throw IllegalArgumentException("Unknown ThermalStatus: $value")
    }
}

enum class SearchOutcome(val wireValue: String) {
    OK("ok"),
    CANCELLED("cancelled"),
    ERROR("error"),
    ;

    companion object {
        fun fromWire(value: String): SearchOutcome =
            entries.firstOrNull { it.wireValue == value }
                ?: throw IllegalArgumentException("Unknown SearchOutcome: $value")
    }
}

enum class SearchPriority(val wireValue: String) {
    REROUTE("reroute"),
    EXPLICIT_PLAN("explicit_plan"),
    OVERRIDE("override"),
    AVOID_CHIP("avoid_chip"),
    COMPARISON("comparison"),
    ;

    companion object {
        fun fromWire(value: String): SearchPriority =
            entries.firstOrNull { it.wireValue == value }
                ?: throw IllegalArgumentException("Unknown SearchPriority: $value")
    }
}

enum class DistanceClass(val wireValue: String) {
    SHORT("short"),
    LONG("long"),
    ;

    companion object {
        fun fromWire(value: String): DistanceClass =
            entries.firstOrNull { it.wireValue == value }
                ?: throw IllegalArgumentException("Unknown DistanceClass: $value")
    }
}

enum class RankReason(val wireValue: String) {
    ALL_DONE("all_done"),
    BUDGET_EXPIRED("budget_expired"),
    ;

    companion object {
        fun fromWire(value: String): RankReason =
            entries.firstOrNull { it.wireValue == value }
                ?: throw IllegalArgumentException("Unknown RankReason: $value")
    }
}

enum class VoicePriority(val wireValue: String) {
    P0("p0"),
    P1("p1"),
    P2("p2"),
    P3("p3"),
    ;

    companion object {
        fun fromWire(value: String): VoicePriority =
            entries.firstOrNull { it.wireValue == value }
                ?: throw IllegalArgumentException("Unknown VoicePriority: $value")
    }
}

enum class DismissReason(val wireValue: String) {
    EXPIRED("expired"),
    CANCELLED("cancelled"),
    ROUTE_CHANGED("route_changed"),
    SUPERSEDED("superseded"),
    ;

    companion object {
        fun fromWire(value: String): DismissReason =
            entries.firstOrNull { it.wireValue == value }
                ?: throw IllegalArgumentException("Unknown DismissReason: $value")
    }
}

enum class SaveForLaterReason(val wireValue: String) {
    INTERRUPTED("interrupted"),
    BMK("bmk"),
    ;

    companion object {
        fun fromWire(value: String): SaveForLaterReason =
            entries.firstOrNull { it.wireValue == value }
                ?: throw IllegalArgumentException("Unknown SaveForLaterReason: $value")
    }
}

enum class UserTapAction(val wireValue: String) {
    CONFIRM("confirm"),
    AVOID("avoid"),
    UNDO("undo"),
    ;

    companion object {
        fun fromWire(value: String): UserTapAction =
            entries.firstOrNull { it.wireValue == value }
                ?: throw IllegalArgumentException("Unknown UserTapAction: $value")
    }
}

enum class AsrTextClass(val wireValue: String) {
    DICT("dict"),
    NATURAL("natural"),
    ;

    companion object {
        fun fromWire(value: String): AsrTextClass =
            entries.firstOrNull { it.wireValue == value }
                ?: throw IllegalArgumentException("Unknown AsrTextClass: $value")
    }
}

enum class OverrideReadyStatus(val wireValue: String) {
    OK("ok"),
    TIMEOUT("timeout"),
    ERROR("error"),
    ;

    companion object {
        fun fromWire(value: String): OverrideReadyStatus =
            entries.firstOrNull { it.wireValue == value }
                ?: throw IllegalArgumentException("Unknown OverrideReadyStatus: $value")
    }
}

/**
 * Payload of an external event entering [NavigationSession].
 * Stamped with `at_mono_ms` when submitted to the inbox.
 */
sealed interface TickEventPayload {
    data class TtsStarted(val token: String) : TickEventPayload {
        init {
            VoiceCmd.requireValidToken(token)
        }
    }

    data class TtsDone(val token: String) : TickEventPayload {
        init {
            VoiceCmd.requireValidToken(token)
        }
    }

    data class TtsStopped(val token: String) : TickEventPayload {
        init {
            VoiceCmd.requireValidToken(token)
        }
    }

    data class AsrStarted(val utteranceId: String) : TickEventPayload
    data class AsrResult(
        val utteranceId: String,
        val textClass: AsrTextClass,
        val dictNorm: String? = null,
    ) : TickEventPayload
    data class AsrFailed(val utteranceId: String) : TickEventPayload

    data class OverrideReady(
        val utteranceId: String,
        val overrideId: String? = null,
        val status: OverrideReadyStatus,
        val confirmScreenId: String,
    ) : TickEventPayload

    data class UserTap(val targetId: String, val action: UserTapAction) : TickEventPayload
    data class Thermal(val status: ThermalStatus) : TickEventPayload
    data object LowMemory : TickEventPayload
    data class InferenceDown(val reason: String) : TickEventPayload
    data class InferenceUp(val tier: Int) : TickEventPayload
    data object AudioFocusLost : TickEventPayload
    data object AudioFocusGained : TickEventPayload
    data class CallState(val active: Boolean) : TickEventPayload

    data class SearchFinished(
        val reqId: String,
        val routeKey: RouteKey,
        val graphVersion: String,
        val outcome: SearchOutcome,
        val factsRef: String? = null,
        val baseFactsRef: String? = null,
        val engineMs: Long,
    ) : TickEventPayload

    data object EngineReset : TickEventPayload
    data class HistoryConsent(val on: Boolean) : TickEventPayload
}

data class StampedTickEvent(
    val atMonoMs: Long,
    val payload: TickEventPayload,
) {
    init {
        require(atMonoMs >= 0L) { "atMonoMs must be >= 0: $atMonoMs" }
    }
}

data class TickInput(
    val nowMonoMs: Long,
    val fix: Fix? = null,
    val events: List<StampedTickEvent> = emptyList(),
) {
    init {
        require(nowMonoMs >= 0L) { "nowMonoMs must be >= 0: $nowMonoMs" }
    }
}

sealed interface VoiceCmd {
    val token: String

    data class SpeakTemplate(
        override val token: String,
        val priority: VoicePriority,
        val templateId: String,
        val params: Map<String, JsonPrimitive>,
    ) : VoiceCmd {
        init {
            requireValidToken(token)
        }
    }

    data class SpeakContent(
        override val token: String,
        val priority: VoicePriority,
        val contentRef: String,
    ) : VoiceCmd {
        init {
            requireValidToken(token)
        }
    }

    data class Stop(override val token: String) : VoiceCmd {
        init {
            requireValidToken(token)
        }
    }

    companion object {
        /** Maximum Unicode code-point length of an opaque `utterance_token` (05 §5.1). */
        const val UTTERANCE_TOKEN_MAX_LEN: Int = 64

        fun requireValidToken(token: String) {
            val len = token.codePointCount(0, token.length)
            require(len in 1..UTTERANCE_TOKEN_MAX_LEN) {
                "utterance_token must be 1..$UTTERANCE_TOKEN_MAX_LEN chars (05 §5.1), got $len"
            }
        }
    }
}

sealed interface UiCmd {
    data class ShowConfirm(
        val confirmScreenId: String,
        val overrideId: String,
        val expiresAtMonoMs: Long,
    ) : UiCmd

    data class Dismiss(
        val targetId: String,
        val reason: DismissReason,
    ) : UiCmd

    data class SaveForLater(
        val poiId: String,
        val reason: SaveForLaterReason,
    ) : UiCmd
}

sealed interface PlannerCmd {
    data class Start(
        val reqId: String,
        val priority: SearchPriority,
        val distanceClass: DistanceClass,
        val routeKey: RouteKey,
        val graphVersion: String,
        val candidateId: String? = null,
        val fix: Fix? = null,
    ) : PlannerCmd

    data class Cancel(val reqId: String) : PlannerCmd

    data class Rank(
        val planRequestId: String,
        val factsRefs: List<String>,
        val reason: RankReason,
    ) : PlannerCmd

    data class Commit(
        val reqId: String,
        val routeKey: RouteKey,
        val undoReqId: String? = null,
    ) : PlannerCmd

    data class CancelCommit(val reqId: String) : PlannerCmd

    data class EvaluateOffer(
        val reqId: String,
        val factsRef: String,
        val baseFactsRef: String,
    ) : PlannerCmd
}

data class LogEvent(
    val atMonoMs: Long,
    val what: String,
    val reqId: String? = null,
    val detail: String? = null,
)

data class TickOutput(
    val horizon: JsonObject?,
    val voiceCmds: List<VoiceCmd>,
    val uiCmds: List<UiCmd>,
    val plannerCmds: List<PlannerCmd>,
    val nextWakeMonoMs: Long?,
    val log: List<LogEvent>,
)

/** Directed edge transition `(edge_in, edge_out)` (U64Str) avoided by a `through_anchor` candidate (03 §3.1). */
data class AvoidTransition(
    val edgeIn: String,
    val edgeOut: String,
)

data class PlanCandidatesOutput(
    val planRequestId: String,
    val plannerCmds: List<PlannerCmd>,
    val nextWakeMonoMs: Long?,
    val log: List<LogEvent>,
    val throughAnchorAvoids: Map<String, AvoidTransition> = emptyMap(),
)

sealed interface DcEnvelope {
    data class Ok(val data: JsonElement) : DcEnvelope
    data class Err(val code: String, val msg: String) : DcEnvelope
}

object DcErrorCodes {
    const val SCHEMA = "E_SCHEMA"
    const val VERSION = "E_VERSION"
    const val STALE = "E_STALE"
    const val REJECTED = "E_REJECTED"
    const val PANIC = "E_PANIC"
    const val INVALID_HANDLE = "E_INVALID_HANDLE"
    const val FORBIDDEN_WHILE_DRIVING = "E_FORBIDDEN_WHILE_DRIVING"
}

/**
 * Pure-JVM JSON serialization/deserialization helpers for the `dc_*` wire contract.
 */
object WireCodec {
    val json: Json = Json {
        ignoreUnknownKeys = false
        explicitNulls = true
    }

    private val ROUTE_KEY_KEYS = setOf("trip_id", "trip_revision", "route_revision", "graph_version")
    private val INTENT_CONTRACT_KEYS = setOf("schema_version", "intent_contract_id", "route_key", "profile")
    private val INTENT_PROFILE_KEYS = setOf(
        "right_turn_penalty_permille",
        "narrow_road_penalty_permille",
        "merge_penalty_permille",
        "max_detour_ratio_permille",
    )
    private val FIX_REQUIRED_KEYS = setOf("at_mono_ms", "lat_e7", "lon_e7", "acc_cm")
    private val FIX_ALLOWED_KEYS = FIX_REQUIRED_KEYS + setOf("bearing_cdeg", "speed_cm_s")
    private val TICK_INPUT_REQUIRED_KEYS = setOf("now_mono_ms")
    private val TICK_INPUT_ALLOWED_KEYS = setOf("now_mono_ms", "fix", "events")
    private val TICK_OUTPUT_REQUIRED_KEYS = setOf("voice_cmds", "ui_cmds", "planner_cmds", "next_wake_mono_ms", "log")
    private val TICK_OUTPUT_ALLOWED_KEYS = TICK_OUTPUT_REQUIRED_KEYS + setOf("horizon")
    private val VOICE_PARAM_ENUM_REGEX = Regex("^[a-z][a-z0-9_]*$")

    fun encodeRouteKey(key: RouteKey): JsonObject = buildJsonObject {
        put("trip_id", key.tripId)
        put("trip_revision", key.tripRevision)
        put("route_revision", key.routeRevision)
        put("graph_version", key.graphVersion)
    }

    fun decodeRouteKey(obj: JsonObject): RouteKey = RouteKey(
        tripId = obj.requireString("trip_id"),
        tripRevision = obj.requireString("trip_revision"),
        routeRevision = obj.requireString("route_revision"),
        graphVersion = obj.requireString("graph_version"),
    )

    internal fun decodeRouteKeyStrict(obj: JsonObject): RouteKey {
        requireExactKeys(obj, ROUTE_KEY_KEYS, "RouteKey")
        val tripId = obj.requireStrictString("trip_id")
        val tripRevision = obj.requireStrictString("trip_revision")
        val routeRevision = obj.requireStrictString("route_revision")
        val graphVersion = obj.requireStrictString("graph_version")
        require(tripId.isNotEmpty()) { "RouteKey.trip_id must not be empty" }
        require(graphVersion.isNotEmpty()) { "RouteKey.graph_version must not be empty" }
        require(IntentContract.isValidU64Str(tripRevision)) { "RouteKey.trip_revision invalid U64Str: $tripRevision" }
        require(IntentContract.isValidU64Str(routeRevision)) { "RouteKey.route_revision invalid U64Str: $routeRevision" }
        return RouteKey(
            tripId = tripId,
            tripRevision = tripRevision,
            routeRevision = routeRevision,
            graphVersion = graphVersion,
        )
    }

    fun encodeIntentProfile(profile: IntentProfile): JsonObject = buildJsonObject {
        put("right_turn_penalty_permille", profile.rightTurnPenaltyPermille)
        put("narrow_road_penalty_permille", profile.narrowRoadPenaltyPermille)
        put("merge_penalty_permille", profile.mergePenaltyPermille)
        if (profile.maxDetourRatioPermille != null) {
            put("max_detour_ratio_permille", profile.maxDetourRatioPermille)
        } else {
            put("max_detour_ratio_permille", JsonNull)
        }
    }

    fun decodeIntentProfile(obj: JsonObject): IntentProfile {
        requireExactKeys(obj, INTENT_PROFILE_KEYS, "IntentProfile")
        val maxDetourEl = obj["max_detour_ratio_permille"]
            ?: throw IllegalArgumentException("Missing field 'max_detour_ratio_permille'")
        val maxDetour = if (maxDetourEl is JsonNull) null else requireStrictIntValue(maxDetourEl, "max_detour_ratio_permille")
        return IntentProfile(
            rightTurnPenaltyPermille = obj.requireStrictInt("right_turn_penalty_permille"),
            narrowRoadPenaltyPermille = obj.requireStrictInt("narrow_road_penalty_permille"),
            mergePenaltyPermille = obj.requireStrictInt("merge_penalty_permille"),
            maxDetourRatioPermille = maxDetour,
        )
    }

    fun encodeIntentContract(contract: IntentContract): JsonObject = buildJsonObject {
        put("schema_version", contract.schemaVersion)
        put("intent_contract_id", contract.intentContractId)
        put("route_key", encodeRouteKey(contract.routeKey))
        put("profile", encodeIntentProfile(contract.profile))
    }

    fun decodeIntentContract(obj: JsonObject): IntentContract {
        requireExactKeys(obj, INTENT_CONTRACT_KEYS, "IntentContract")
        return IntentContract(
            schemaVersion = obj.requireStrictInt("schema_version"),
            intentContractId = obj.requireStrictString("intent_contract_id"),
            routeKey = decodeRouteKeyStrict(obj.requireObject("route_key")),
            profile = decodeIntentProfile(obj.requireObject("profile")),
        )
    }

    fun encodeValidateOverrideRequest(request: ValidateOverrideRequest): ByteArray {
        val obj = buildJsonObject {
            put("code_line", request.codeLine)
            put("contract", encodeIntentContract(request.contract))
            put("utterance_id", request.utteranceId)
            put("utterance_mono_ms", request.utteranceMonoMs)
            put("ref_frame_seq", request.refFrameSeq)
            if (request.pendingOfferId != null) put("pending_offer_id", request.pendingOfferId)
        }
        return obj.toString().toByteArray(Charsets.UTF_8)
    }

    fun encodeFix(fix: Fix): JsonObject = buildJsonObject {
        put("at_mono_ms", fix.atMonoMs)
        put("lat_e7", fix.latE7)
        put("lon_e7", fix.lonE7)
        put("acc_cm", fix.accCm)
        if (fix.bearingCdeg != null) put("bearing_cdeg", fix.bearingCdeg)
        if (fix.speedCmS != null) put("speed_cm_s", fix.speedCmS)
    }

    fun decodeFix(obj: JsonObject): Fix {
        requireKeysInRange(obj, FIX_REQUIRED_KEYS, FIX_ALLOWED_KEYS, "Fix")
        val bearing = if ("bearing_cdeg" in obj) {
            requireStrictInt(obj, "bearing_cdeg")
        } else {
            null
        }
        val speed = if ("speed_cm_s" in obj) {
            requireStrictU32(obj, "speed_cm_s")
        } else {
            null
        }
        return Fix(
            atMonoMs = requireStrictNonNegativeLong(obj, "at_mono_ms"),
            latE7 = requireStrictInt(obj, "lat_e7"),
            lonE7 = requireStrictInt(obj, "lon_e7"),
            accCm = requireStrictU32(obj, "acc_cm"),
            bearingCdeg = bearing,
            speedCmS = speed,
        )
    }

    fun decodeEvent(obj: JsonObject): StampedTickEvent {
        val atMonoMs = requireStrictNonNegativeLong(obj, "at_mono_ms")
        val kind = requireStrictString(obj, "kind")
        val payload: TickEventPayload = when (kind) {
            "tts_started" -> {
                requireExactKeys(obj, setOf("at_mono_ms", "kind", "token"), "Event.tts_started")
                TickEventPayload.TtsStarted(token = requireStrictString(obj, "token"))
            }
            "tts_done" -> {
                requireExactKeys(obj, setOf("at_mono_ms", "kind", "token"), "Event.tts_done")
                TickEventPayload.TtsDone(token = requireStrictString(obj, "token"))
            }
            "tts_stopped" -> {
                requireExactKeys(obj, setOf("at_mono_ms", "kind", "token"), "Event.tts_stopped")
                TickEventPayload.TtsStopped(token = requireStrictString(obj, "token"))
            }
            "asr_started" -> {
                requireExactKeys(obj, setOf("at_mono_ms", "kind", "utterance_id"), "Event.asr_started")
                TickEventPayload.AsrStarted(utteranceId = requireStrictString(obj, "utterance_id"))
            }
            "asr_result" -> {
                requireKeysInRange(
                    obj,
                    required = setOf("at_mono_ms", "kind", "utterance_id", "text_class"),
                    allowed = setOf("at_mono_ms", "kind", "utterance_id", "text_class", "dict_norm"),
                    typeName = "Event.asr_result",
                )
                TickEventPayload.AsrResult(
                    utteranceId = requireStrictString(obj, "utterance_id"),
                    textClass = AsrTextClass.fromWire(requireStrictString(obj, "text_class")),
                    dictNorm = if ("dict_norm" in obj) requireStrictString(obj, "dict_norm") else null,
                )
            }
            "asr_failed" -> {
                requireExactKeys(obj, setOf("at_mono_ms", "kind", "utterance_id"), "Event.asr_failed")
                TickEventPayload.AsrFailed(utteranceId = requireStrictString(obj, "utterance_id"))
            }
            "override_ready" -> {
                requireKeysInRange(
                    obj,
                    required = setOf("at_mono_ms", "kind", "utterance_id", "status", "confirm_screen_id"),
                    allowed = setOf("at_mono_ms", "kind", "utterance_id", "override_id", "status", "confirm_screen_id"),
                    typeName = "Event.override_ready",
                )
                TickEventPayload.OverrideReady(
                    utteranceId = requireStrictString(obj, "utterance_id"),
                    overrideId = if ("override_id" in obj) requireStrictString(obj, "override_id") else null,
                    status = OverrideReadyStatus.fromWire(requireStrictString(obj, "status")),
                    confirmScreenId = requireStrictString(obj, "confirm_screen_id"),
                )
            }
            "user_tap" -> {
                requireExactKeys(obj, setOf("at_mono_ms", "kind", "target_id", "action"), "Event.user_tap")
                TickEventPayload.UserTap(
                    targetId = requireStrictString(obj, "target_id"),
                    action = UserTapAction.fromWire(requireStrictString(obj, "action")),
                )
            }
            "thermal" -> {
                requireExactKeys(obj, setOf("at_mono_ms", "kind", "status"), "Event.thermal")
                TickEventPayload.Thermal(status = ThermalStatus.fromWire(requireStrictString(obj, "status")))
            }
            "low_memory" -> {
                requireExactKeys(obj, setOf("at_mono_ms", "kind"), "Event.low_memory")
                TickEventPayload.LowMemory
            }
            "inference_down" -> {
                requireExactKeys(obj, setOf("at_mono_ms", "kind", "reason"), "Event.inference_down")
                TickEventPayload.InferenceDown(reason = requireStrictString(obj, "reason"))
            }
            "inference_up" -> {
                requireExactKeys(obj, setOf("at_mono_ms", "kind", "tier"), "Event.inference_up")
                val tier = requireStrictInt(obj, "tier")
                require(tier in 0..255) { "Event.inference_up.tier out of range (0..255): $tier" }
                TickEventPayload.InferenceUp(tier = tier)
            }
            "audio_focus_lost" -> {
                requireExactKeys(obj, setOf("at_mono_ms", "kind"), "Event.audio_focus_lost")
                TickEventPayload.AudioFocusLost
            }
            "audio_focus_gained" -> {
                requireExactKeys(obj, setOf("at_mono_ms", "kind"), "Event.audio_focus_gained")
                TickEventPayload.AudioFocusGained
            }
            "call_state" -> {
                requireExactKeys(obj, setOf("at_mono_ms", "kind", "active"), "Event.call_state")
                TickEventPayload.CallState(active = requireStrictBoolean(obj, "active"))
            }
            "search_finished" -> {
                requireKeysInRange(
                    obj,
                    required = setOf("at_mono_ms", "kind", "req_id", "route_key", "graph_version", "outcome", "engine_ms"),
                    allowed = setOf(
                        "at_mono_ms",
                        "kind",
                        "req_id",
                        "route_key",
                        "graph_version",
                        "outcome",
                        "facts_ref",
                        "base_facts_ref",
                        "engine_ms",
                    ),
                    typeName = "Event.search_finished",
                )
                TickEventPayload.SearchFinished(
                    reqId = requireStrictString(obj, "req_id"),
                    routeKey = decodeRouteKeyStrict(requireObject(obj, "route_key")),
                    graphVersion = requireStrictString(obj, "graph_version"),
                    outcome = SearchOutcome.fromWire(requireStrictString(obj, "outcome")),
                    factsRef = if ("facts_ref" in obj) requireStrictString(obj, "facts_ref") else null,
                    baseFactsRef = if ("base_facts_ref" in obj) requireStrictString(obj, "base_facts_ref") else null,
                    engineMs = requireStrictNonNegativeLong(obj, "engine_ms"),
                )
            }
            "engine_reset" -> {
                requireExactKeys(obj, setOf("at_mono_ms", "kind"), "Event.engine_reset")
                TickEventPayload.EngineReset
            }
            "history_consent" -> {
                requireExactKeys(obj, setOf("at_mono_ms", "kind", "on"), "Event.history_consent")
                TickEventPayload.HistoryConsent(on = requireStrictBoolean(obj, "on"))
            }
            else -> throw IllegalArgumentException("Unknown Event kind: $kind")
        }
        return StampedTickEvent(atMonoMs = atMonoMs, payload = payload)
    }

    fun encodeEvent(event: StampedTickEvent): JsonObject = buildJsonObject {
        put("at_mono_ms", event.atMonoMs)
        when (val p = event.payload) {
            is TickEventPayload.TtsStarted -> {
                put("kind", "tts_started")
                put("token", p.token)
            }
            is TickEventPayload.TtsDone -> {
                put("kind", "tts_done")
                put("token", p.token)
            }
            is TickEventPayload.TtsStopped -> {
                put("kind", "tts_stopped")
                put("token", p.token)
            }
            is TickEventPayload.AsrStarted -> {
                put("kind", "asr_started")
                put("utterance_id", p.utteranceId)
            }
            is TickEventPayload.AsrResult -> {
                put("kind", "asr_result")
                put("utterance_id", p.utteranceId)
                put("text_class", p.textClass.wireValue)
                if (p.dictNorm != null) put("dict_norm", p.dictNorm)
            }
            is TickEventPayload.AsrFailed -> {
                put("kind", "asr_failed")
                put("utterance_id", p.utteranceId)
            }
            is TickEventPayload.OverrideReady -> {
                put("kind", "override_ready")
                put("utterance_id", p.utteranceId)
                if (p.overrideId != null) put("override_id", p.overrideId)
                put("status", p.status.wireValue)
                put("confirm_screen_id", p.confirmScreenId)
            }
            is TickEventPayload.UserTap -> {
                put("kind", "user_tap")
                put("target_id", p.targetId)
                put("action", p.action.wireValue)
            }
            is TickEventPayload.Thermal -> {
                put("kind", "thermal")
                put("status", p.status.wireValue)
            }
            TickEventPayload.LowMemory -> {
                put("kind", "low_memory")
            }
            is TickEventPayload.InferenceDown -> {
                put("kind", "inference_down")
                put("reason", p.reason)
            }
            is TickEventPayload.InferenceUp -> {
                put("kind", "inference_up")
                put("tier", p.tier)
            }
            TickEventPayload.AudioFocusLost -> {
                put("kind", "audio_focus_lost")
            }
            TickEventPayload.AudioFocusGained -> {
                put("kind", "audio_focus_gained")
            }
            is TickEventPayload.CallState -> {
                put("kind", "call_state")
                put("active", p.active)
            }
            is TickEventPayload.SearchFinished -> {
                put("kind", "search_finished")
                put("req_id", p.reqId)
                put("route_key", encodeRouteKey(p.routeKey))
                put("graph_version", p.graphVersion)
                put("outcome", p.outcome.wireValue)
                if (p.factsRef != null) put("facts_ref", p.factsRef)
                if (p.baseFactsRef != null) put("base_facts_ref", p.baseFactsRef)
                put("engine_ms", p.engineMs)
            }
            TickEventPayload.EngineReset -> {
                put("kind", "engine_reset")
            }
            is TickEventPayload.HistoryConsent -> {
                put("kind", "history_consent")
                put("on", p.on)
            }
        }
    }

    fun encodeTickInputObject(
        nowMonoMs: Long,
        fix: Fix?,
        events: List<StampedTickEvent>,
        omitEmptyEvents: Boolean = false,
    ): JsonObject = buildJsonObject {
        put("now_mono_ms", nowMonoMs)
        if (fix != null) put("fix", encodeFix(fix))
        if (!omitEmptyEvents || events.isNotEmpty()) {
            put(
                "events",
                buildJsonArray {
                    for (e in events) add(encodeEvent(e))
                },
            )
        }
    }

    fun encodeTickInputObject(input: TickInput, omitEmptyEvents: Boolean = false): JsonObject =
        encodeTickInputObject(input.nowMonoMs, input.fix, input.events, omitEmptyEvents)

    fun encodeTickInput(nowMonoMs: Long, fix: Fix?, events: List<StampedTickEvent>): ByteArray =
        encodeTickInputObject(nowMonoMs, fix, events).toString().toByteArray(Charsets.UTF_8)

    fun encodeTickInput(input: TickInput): ByteArray =
        encodeTickInput(input.nowMonoMs, input.fix, input.events)

    fun decodeTickInput(obj: JsonObject): TickInput {
        requireKeysInRange(obj, TICK_INPUT_REQUIRED_KEYS, TICK_INPUT_ALLOWED_KEYS, "TickInput")
        val nowMonoMs = requireStrictNonNegativeLong(obj, "now_mono_ms")
        val fix = if ("fix" in obj) decodeFix(requireObject(obj, "fix")) else null
        val events = if ("events" in obj) {
            requireArray(obj, "events").map { decodeEvent(it.jsonObject) }
        } else {
            emptyList()
        }
        return TickInput(nowMonoMs = nowMonoMs, fix = fix, events = events)
    }

    fun decodeRouteBundle(obj: JsonObject, requireZeroRevision: Boolean = true): RouteBundle =
        RouteBundleCodec.decode(obj, requireZeroRevision = requireZeroRevision)

    fun encodeRouteBundle(bundle: RouteBundle): JsonObject =
        RouteBundleCodec.encode(bundle)

    fun decodeEnvelope(bytes: ByteArray): DcEnvelope {
        val root = json.parseToJsonElement(String(bytes, Charsets.UTF_8)).jsonObject
        val ok = root["ok"]?.jsonPrimitive?.boolean
            ?: throw IllegalArgumentException("Envelope missing boolean 'ok'")
        return if (ok) {
            DcEnvelope.Ok(root["data"] ?: JsonNull)
        } else {
            val errObj = root["error"]?.jsonObject
                ?: throw IllegalArgumentException("Error envelope missing 'error' object")
            DcEnvelope.Err(
                code = errObj.requireString("code"),
                msg = errObj["msg"]?.jsonPrimitive?.contentOrNull.orEmpty(),
            )
        }
    }

    fun decodeTickOutput(data: JsonElement): TickOutput {
        val obj = data as? JsonObject ?: throw IllegalArgumentException("TickOutput must be a JSON object")
        requireKeysInRange(obj, TICK_OUTPUT_REQUIRED_KEYS, TICK_OUTPUT_ALLOWED_KEYS, "TickOutput")
        val horizon = if ("horizon" in obj) {
            val h = obj["horizon"]!!
            if (h is JsonNull) null else (h as? JsonObject ?: throw IllegalArgumentException("horizon must be a JSON object"))
        } else {
            null
        }
        val voiceCmds = requireArray(obj, "voice_cmds").map { decodeVoiceCmd(it.jsonObject) }
        val uiCmds = requireArray(obj, "ui_cmds").map { decodeUiCmd(it.jsonObject) }
        val plannerCmds = requireArray(obj, "planner_cmds").map { decodePlannerCmd(it.jsonObject) }
        val nextWakeEl = obj["next_wake_mono_ms"]
            ?: throw IllegalArgumentException("TickOutput missing required field 'next_wake_mono_ms'")
        val nextWake = if (nextWakeEl is JsonNull) {
            null
        } else {
            requireStrictNonNegativeLongElement(nextWakeEl, "next_wake_mono_ms")
        }
        val log = requireArray(obj, "log").map { decodeLogEvent(it.jsonObject) }
        return TickOutput(
            horizon = horizon,
            voiceCmds = voiceCmds,
            uiCmds = uiCmds,
            plannerCmds = plannerCmds,
            nextWakeMonoMs = nextWake,
            log = log,
        )
    }

    fun encodeTickOutput(output: TickOutput): JsonObject = buildJsonObject {
        if (output.horizon != null) put("horizon", output.horizon)
        put("voice_cmds", buildJsonArray { output.voiceCmds.forEach { add(encodeVoiceCmd(it)) } })
        put("ui_cmds", buildJsonArray { output.uiCmds.forEach { add(encodeUiCmd(it)) } })
        put("planner_cmds", buildJsonArray { output.plannerCmds.forEach { add(encodePlannerCmd(it)) } })
        if (output.nextWakeMonoMs != null) {
            put("next_wake_mono_ms", output.nextWakeMonoMs)
        } else {
            put("next_wake_mono_ms", JsonNull)
        }
        put("log", buildJsonArray { output.log.forEach { add(encodeLogEvent(it)) } })
    }

    fun decodePlanCandidatesOutput(data: JsonElement): PlanCandidatesOutput {
        val obj = data.jsonObject
        val avoids = LinkedHashMap<String, AvoidTransition>()
        for (candEl in obj["candidates"]?.takeUnless { it is JsonNull }?.jsonArray.orEmpty()) {
            val candObj = candEl.jsonObject
            val avoidObj = candObj["avoid"]?.takeUnless { it is JsonNull }?.jsonObject ?: continue
            val cid = candObj.requireString("candidate_id")
            avoids[cid] = AvoidTransition(
                edgeIn = avoidObj.requireString("edge_in"),
                edgeOut = avoidObj.requireString("edge_out"),
            )
        }
        return PlanCandidatesOutput(
            planRequestId = obj.requireString("plan_request_id"),
            plannerCmds = obj["planner_cmds"]?.jsonArray?.map { decodePlannerCmd(it.jsonObject) }.orEmpty(),
            nextWakeMonoMs = obj["next_wake_mono_ms"]?.takeUnless { it is JsonNull }?.jsonPrimitive?.longOrNull,
            log = obj["log"]?.jsonArray?.map { decodeLogEvent(it.jsonObject) }.orEmpty(),
            throughAnchorAvoids = avoids,
        )
    }

    fun decodeRouteCommitRouteKey(data: JsonElement): RouteKey =
        decodeRouteKey(data.jsonObject.requireObject("route_key"))

    /**
     * Assembles `{req_id, expected_route_key, bundle, accepted_avoid_transitions?}` without
     * re-serializing [bundleJson].
     */
    fun buildRouteCommitRequest(
        reqId: String,
        expectedRouteKey: RouteKey?,
        bundleJson: ByteArray,
        acceptedAvoidTransitions: List<AvoidTransition>? = null,
    ): ByteArray {
        val acceptedJson = acceptedAvoidTransitions?.let(::encodeAvoidTransitionsArray)
        val out = ByteArrayOutputStream(bundleJson.size + (acceptedJson?.size ?: 0) + 224)
        val reqIdLiteral = JsonPrimitive(reqId).toString()
        val expectedLiteral = expectedRouteKey?.let { encodeRouteKey(it).toString() } ?: "null"
        out.write("""{"req_id":$reqIdLiteral,"expected_route_key":$expectedLiteral,"bundle":""".toByteArray(Charsets.UTF_8))
        out.write(bundleJson)
        if (acceptedJson != null) {
            out.write(""","accepted_avoid_transitions":""".toByteArray(Charsets.UTF_8))
            out.write(acceptedJson)
        }
        out.write('}'.code)
        return out.toByteArray()
    }

    private fun encodeAvoidTransitionsArray(transitions: List<AvoidTransition>): ByteArray =
        buildJsonArray {
            for (t in transitions) {
                add(
                    buildJsonObject {
                        put("edge_in", t.edgeIn)
                        put("edge_out", t.edgeOut)
                    },
                )
            }
        }.toString().toByteArray(Charsets.UTF_8)

    /**
     * Assembles `{facts: [...], policy?, profile?, through_anchor_avoids?}` embedding each raw
     * `CandidateFacts` byte slice without re-serializing it (docs 02 §2.1, 03 §3.1).
     */
    fun buildRankRequest(
        factsJsonList: List<ByteArray>,
        policyJson: ByteArray? = null,
        profileJson: ByteArray? = null,
        throughAnchorAvoids: Map<String, AvoidTransition> = emptyMap(),
    ): ByteArray {
        val avoidsJson = if (throughAnchorAvoids.isEmpty()) {
            null
        } else {
            buildJsonObject {
                for ((cid, avoid) in throughAnchorAvoids) {
                    put(
                        cid,
                        buildJsonObject {
                            put("edge_in", avoid.edgeIn)
                            put("edge_out", avoid.edgeOut)
                        },
                    )
                }
            }.toString().toByteArray(Charsets.UTF_8)
        }
        val total = factsJsonList.sumOf { it.size + 1 } +
            (policyJson?.size ?: 0) +
            (profileJson?.size ?: 0) +
            (avoidsJson?.size ?: 0) +
            96
        val out = ByteArrayOutputStream(total)
        out.write("""{"facts":[""".toByteArray(Charsets.UTF_8))
        factsJsonList.forEachIndexed { idx, bytes ->
            if (idx > 0) out.write(','.code)
            out.write(bytes)
        }
        out.write(']'.code)
        if (policyJson != null) {
            out.write(""","policy":""".toByteArray(Charsets.UTF_8))
            out.write(policyJson)
        }
        if (profileJson != null) {
            out.write(""","profile":""".toByteArray(Charsets.UTF_8))
            out.write(profileJson)
        }
        if (avoidsJson != null) {
            out.write(""","through_anchor_avoids":""".toByteArray(Charsets.UTF_8))
            out.write(avoidsJson)
        }
        out.write('}'.code)
        return out.toByteArray()
    }

    /**
     * Assembles `{req_id, now_mono_ms, alt_facts, base_facts, max_detour_ratio_permille?}` without
     * re-serializing either `CandidateFacts` byte slice.
     */
    fun buildAvoidOfferEvalRequest(
        reqId: String,
        nowMonoMs: Long,
        altFactsJson: ByteArray,
        baseFactsJson: ByteArray,
        maxDetourRatioPermille: Int? = null,
    ): ByteArray {
        val out = ByteArrayOutputStream(altFactsJson.size + baseFactsJson.size + 192)
        val reqIdLiteral = JsonPrimitive(reqId).toString()
        out.write("""{"req_id":$reqIdLiteral,"now_mono_ms":$nowMonoMs,"alt_facts":""".toByteArray(Charsets.UTF_8))
        out.write(altFactsJson)
        out.write(""","base_facts":""".toByteArray(Charsets.UTF_8))
        out.write(baseFactsJson)
        if (maxDetourRatioPermille != null) {
            out.write(""","max_detour_ratio_permille":$maxDetourRatioPermille""".toByteArray(Charsets.UTF_8))
        }
        out.write('}'.code)
        return out.toByteArray()
    }

    /**
     * Returns a copy of [bundleJson] with `route_key.route_revision` and every maneuver
     * `id.route_key.route_revision` (plus `group_id.route_key.route_revision` if present)
     * reset to `"0"` as required by `dc_route_commit` when executing an undo (docs 04 §3.2, 03 §3.1).
     */
    fun resetBundleRouteRevisionToZero(bundleJson: ByteArray): ByteArray {
        val root = json.parseToJsonElement(String(bundleJson, Charsets.UTF_8)).jsonObject
        val updated = buildJsonObject {
            for ((k, v) in root) {
                when (k) {
                    "route_key" -> put(k, withRouteRevisionZero(v.jsonObject))
                    "legs" -> put(k, resetLegsRevisionToZero(v.jsonArray))
                    else -> put(k, v)
                }
            }
        }
        return updated.toString().toByteArray(Charsets.UTF_8)
    }

    /**
     * Attaches `"resume": { "route_bundle": ..., "route_key": ..., "accepted_avoid_transitions"?: ... }`
     * to [baseConfigJson] for `E_PANIC` session recreation (docs 04 §3.2 / §4.3 item 5).
     */
    fun buildResumeSessionConfig(
        baseConfigJson: ByteArray,
        routeBundleJson: ByteArray,
        routeKey: RouteKey,
        acceptedAvoidTransitions: List<AvoidTransition>? = null,
    ): ByteArray {
        val baseObj = json.parseToJsonElement(String(baseConfigJson, Charsets.UTF_8)).jsonObject
        val baseWithoutResume = buildJsonObject {
            for ((k, v) in baseObj) {
                if (k != "resume") put(k, v)
            }
        }
        val baseStr = baseWithoutResume.toString()
        check(baseStr.startsWith("{") && baseStr.endsWith("}")) {
            "Session config JSON must be an object"
        }
        val inner = baseStr.substring(1, baseStr.length - 1)
        val acceptedJson = acceptedAvoidTransitions?.let(::encodeAvoidTransitionsArray)
        val out = ByteArrayOutputStream(baseConfigJson.size + routeBundleJson.size + (acceptedJson?.size ?: 0) + 256)
        out.write('{'.code)
        if (inner.isNotEmpty()) {
            out.write(inner.toByteArray(Charsets.UTF_8))
            out.write(','.code)
        }
        out.write(""""resume":{"route_bundle":""".toByteArray(Charsets.UTF_8))
        out.write(routeBundleJson)
        out.write(""","route_key":""".toByteArray(Charsets.UTF_8))
        out.write(encodeRouteKey(routeKey).toString().toByteArray(Charsets.UTF_8))
        if (acceptedJson != null) {
            out.write(""","accepted_avoid_transitions":""".toByteArray(Charsets.UTF_8))
            out.write(acceptedJson)
        }
        out.write("}}".toByteArray(Charsets.UTF_8))
        return out.toByteArray()
    }

    /**
     * Extracts `{route_bundle, route_key}` if the initial config already carries a `resume` block.
     */
    fun extractInitialResume(configJson: ByteArray): Pair<RouteKey, ByteArray>? {
        val root = json.parseToJsonElement(String(configJson, Charsets.UTF_8)).jsonObject
        val resumeObj = root["resume"]?.takeUnless { it is JsonNull }?.jsonObject ?: return null
        val routeKey = decodeRouteKey(resumeObj.requireObject("route_key"))
        val routeBundle = resumeObj.requireObject("route_bundle").toString().toByteArray(Charsets.UTF_8)
        return routeKey to routeBundle
    }

    /**
     * Extracts `resume.accepted_avoid_transitions` if the initial config already carries it.
     */
    fun extractInitialResumeAcceptedAvoidTransitions(configJson: ByteArray): List<AvoidTransition>? {
        val root = json.parseToJsonElement(String(configJson, Charsets.UTF_8)).jsonObject
        val resumeObj = root["resume"]?.takeUnless { it is JsonNull }?.jsonObject ?: return null
        val arr = resumeObj["accepted_avoid_transitions"]?.takeUnless { it is JsonNull }?.jsonArray ?: return null
        return arr.map { el ->
            val obj = el.jsonObject
            AvoidTransition(
                edgeIn = obj.requireString("edge_in"),
                edgeOut = obj.requireString("edge_out"),
            )
        }
    }

    private fun withRouteRevisionZero(routeKeyObj: JsonObject): JsonObject = buildJsonObject {
        for ((k, v) in routeKeyObj) {
            if (k == "route_revision") put(k, "0") else put(k, v)
        }
    }

    private fun resetLegsRevisionToZero(legs: JsonArray): JsonArray = buildJsonArray {
        for (legEl in legs) {
            val legObj = legEl.jsonObject
            add(
                buildJsonObject {
                    for ((k, v) in legObj) {
                        if (k == "maneuvers") {
                            put(k, resetManeuversRevisionToZero(v.jsonArray))
                        } else {
                            put(k, v)
                        }
                    }
                },
            )
        }
    }

    private fun resetManeuversRevisionToZero(maneuvers: JsonArray): JsonArray = buildJsonArray {
        for (mEl in maneuvers) {
            val mObj = mEl.jsonObject
            add(
                buildJsonObject {
                    for ((k, v) in mObj) {
                        when (k) {
                            "id" -> put(k, resetManeuverIdRevisionToZero(v.jsonObject))
                            "group_id" -> {
                                if (v is JsonObject) put(k, resetManeuverIdRevisionToZero(v))
                                else put(k, v)
                            }
                            else -> put(k, v)
                        }
                    }
                },
            )
        }
    }

    private fun resetManeuverIdRevisionToZero(idObj: JsonObject): JsonObject = buildJsonObject {
        for ((k, v) in idObj) {
            if (k == "route_key" && v is JsonObject) {
                put(k, withRouteRevisionZero(v))
            } else {
                put(k, v)
            }
        }
    }

    fun decodeVoiceCmd(obj: JsonObject): VoiceCmd {
        val voice = requireStrictString(obj, "voice")
        val token = requireStrictString(obj, "token")
        return when (voice) {
            "stop" -> {
                requireExactKeys(obj, setOf("voice", "token"), "VoiceCmd.stop")
                VoiceCmd.Stop(token = token)
            }
            "speak" -> {
                val hasTemplate = "template_id" in obj
                val hasContentRef = "content_ref" in obj
                require(hasTemplate xor hasContentRef) {
                    "VoiceCmd.speak must carry either template_id or content_ref (mutually exclusive)"
                }
                val priority = VoicePriority.fromWire(requireStrictString(obj, "priority"))
                if (hasContentRef) {
                    requireExactKeys(obj, setOf("voice", "token", "priority", "content_ref"), "VoiceCmd.speak(content_ref)")
                    require(priority == VoicePriority.P3) {
                        "VoiceCmd.speak with content_ref is restricted to priority p3, got ${priority.wireValue}"
                    }
                    VoiceCmd.SpeakContent(
                        token = token,
                        priority = priority,
                        contentRef = requireStrictString(obj, "content_ref"),
                    )
                } else {
                    requireExactKeys(
                        obj,
                        setOf("voice", "token", "priority", "template_id", "params"),
                        "VoiceCmd.speak(template_id)",
                    )
                    val templateId = requireStrictString(obj, "template_id")
                    val paramsObj = requireObject(obj, "params")
                    val params = LinkedHashMap<String, JsonPrimitive>(paramsObj.size)
                    for ((k, v) in paramsObj) {
                        val prim = v as? JsonPrimitive
                            ?: throw IllegalArgumentException("VoiceCmd.params['$k'] must be a primitive")
                        if (prim is JsonNull) {
                            throw IllegalArgumentException("VoiceCmd.params['$k'] must not be null")
                        }
                        if (prim.isString) {
                            require(VOICE_PARAM_ENUM_REGEX.matches(prim.content)) {
                                "VoiceCmd.params['$k'] string must be snake_case enum, got '${prim.content}'"
                            }
                        } else {
                            require(prim.content.toLongOrNull() != null) {
                                "VoiceCmd.params['$k'] non-string value must be an integer, got '${prim.content}'"
                            }
                        }
                        params[k] = prim
                    }
                    VoiceCmd.SpeakTemplate(
                        token = token,
                        priority = priority,
                        templateId = templateId,
                        params = params,
                    )
                }
            }
            else -> throw IllegalArgumentException("Unknown VoiceCmd tag: $voice")
        }
    }

    fun encodeVoiceCmd(cmd: VoiceCmd): JsonObject = buildJsonObject {
        when (cmd) {
            is VoiceCmd.Stop -> {
                put("voice", "stop")
                put("token", cmd.token)
            }
            is VoiceCmd.SpeakTemplate -> {
                put("voice", "speak")
                put("token", cmd.token)
                put("priority", cmd.priority.wireValue)
                put("template_id", cmd.templateId)
                put("params", buildJsonObject { cmd.params.forEach { (k, v) -> put(k, v) } })
            }
            is VoiceCmd.SpeakContent -> {
                put("voice", "speak")
                put("token", cmd.token)
                put("priority", cmd.priority.wireValue)
                put("content_ref", cmd.contentRef)
            }
        }
    }

    fun decodeUiCmd(obj: JsonObject): UiCmd = when (val ui = requireStrictString(obj, "ui")) {
        "show_confirm" -> {
            requireExactKeys(
                obj,
                setOf("ui", "confirm_screen_id", "override_id", "expires_at_mono_ms"),
                "UiCmd.show_confirm",
            )
            UiCmd.ShowConfirm(
                confirmScreenId = requireStrictString(obj, "confirm_screen_id"),
                overrideId = requireStrictString(obj, "override_id"),
                expiresAtMonoMs = requireStrictNonNegativeLong(obj, "expires_at_mono_ms"),
            )
        }
        "dismiss" -> {
            requireExactKeys(obj, setOf("ui", "target_id", "reason"), "UiCmd.dismiss")
            UiCmd.Dismiss(
                targetId = requireStrictString(obj, "target_id"),
                reason = DismissReason.fromWire(requireStrictString(obj, "reason")),
            )
        }
        "save_for_later" -> {
            requireExactKeys(obj, setOf("ui", "poi_id", "reason"), "UiCmd.save_for_later")
            UiCmd.SaveForLater(
                poiId = requireStrictString(obj, "poi_id"),
                reason = SaveForLaterReason.fromWire(requireStrictString(obj, "reason")),
            )
        }
        else -> throw IllegalArgumentException("Unknown UiCmd tag: $ui")
    }

    fun encodeUiCmd(cmd: UiCmd): JsonObject = buildJsonObject {
        when (cmd) {
            is UiCmd.ShowConfirm -> {
                put("ui", "show_confirm")
                put("confirm_screen_id", cmd.confirmScreenId)
                put("override_id", cmd.overrideId)
                put("expires_at_mono_ms", cmd.expiresAtMonoMs)
            }
            is UiCmd.Dismiss -> {
                put("ui", "dismiss")
                put("target_id", cmd.targetId)
                put("reason", cmd.reason.wireValue)
            }
            is UiCmd.SaveForLater -> {
                put("ui", "save_for_later")
                put("poi_id", cmd.poiId)
                put("reason", cmd.reason.wireValue)
            }
        }
    }

    fun decodePlannerCmd(obj: JsonObject): PlannerCmd = when (val cmd = requireStrictString(obj, "cmd")) {
        "start" -> {
            requireKeysInRange(
                obj,
                required = setOf("cmd", "req_id", "priority", "distance_class", "route_key", "graph_version"),
                allowed = setOf(
                    "cmd",
                    "req_id",
                    "priority",
                    "distance_class",
                    "route_key",
                    "graph_version",
                    "candidate_id",
                    "fix",
                ),
                typeName = "PlannerCmd.start",
            )
            PlannerCmd.Start(
                reqId = requireStrictString(obj, "req_id"),
                priority = SearchPriority.fromWire(requireStrictString(obj, "priority")),
                distanceClass = DistanceClass.fromWire(requireStrictString(obj, "distance_class")),
                routeKey = decodeRouteKeyStrict(requireObject(obj, "route_key")),
                graphVersion = requireStrictString(obj, "graph_version"),
                candidateId = if ("candidate_id" in obj) requireStrictString(obj, "candidate_id") else null,
                fix = if ("fix" in obj) decodeFix(requireObject(obj, "fix")) else null,
            )
        }
        "cancel" -> {
            requireExactKeys(obj, setOf("cmd", "req_id"), "PlannerCmd.cancel")
            PlannerCmd.Cancel(reqId = requireStrictString(obj, "req_id"))
        }
        "rank" -> {
            requireExactKeys(obj, setOf("cmd", "plan_request_id", "facts_refs", "reason"), "PlannerCmd.rank")
            PlannerCmd.Rank(
                planRequestId = requireStrictString(obj, "plan_request_id"),
                factsRefs = requireArray(obj, "facts_refs").mapIndexed { idx, el ->
                    requireStrictStringElement(el, "facts_refs[$idx]")
                },
                reason = RankReason.fromWire(requireStrictString(obj, "reason")),
            )
        }
        "commit" -> {
            requireKeysInRange(
                obj,
                required = setOf("cmd", "req_id", "route_key"),
                allowed = setOf("cmd", "req_id", "route_key", "undo_req_id"),
                typeName = "PlannerCmd.commit",
            )
            PlannerCmd.Commit(
                reqId = requireStrictString(obj, "req_id"),
                routeKey = decodeRouteKeyStrict(requireObject(obj, "route_key")),
                undoReqId = if ("undo_req_id" in obj) requireStrictString(obj, "undo_req_id") else null,
            )
        }
        "cancel_commit" -> {
            requireExactKeys(obj, setOf("cmd", "req_id"), "PlannerCmd.cancel_commit")
            PlannerCmd.CancelCommit(reqId = requireStrictString(obj, "req_id"))
        }
        "evaluate_offer" -> {
            requireExactKeys(obj, setOf("cmd", "req_id", "facts_ref", "base_facts_ref"), "PlannerCmd.evaluate_offer")
            PlannerCmd.EvaluateOffer(
                reqId = requireStrictString(obj, "req_id"),
                factsRef = requireStrictString(obj, "facts_ref"),
                baseFactsRef = requireStrictString(obj, "base_facts_ref"),
            )
        }
        else -> throw IllegalArgumentException("Unknown PlannerCmd tag: $cmd")
    }

    fun encodePlannerCmd(cmd: PlannerCmd): JsonObject = buildJsonObject {
        when (cmd) {
            is PlannerCmd.Start -> {
                put("cmd", "start")
                put("req_id", cmd.reqId)
                put("priority", cmd.priority.wireValue)
                put("distance_class", cmd.distanceClass.wireValue)
                put("route_key", encodeRouteKey(cmd.routeKey))
                put("graph_version", cmd.graphVersion)
                if (cmd.candidateId != null) put("candidate_id", cmd.candidateId)
                if (cmd.fix != null) put("fix", encodeFix(cmd.fix))
            }
            is PlannerCmd.Cancel -> {
                put("cmd", "cancel")
                put("req_id", cmd.reqId)
            }
            is PlannerCmd.Rank -> {
                put("cmd", "rank")
                put("plan_request_id", cmd.planRequestId)
                put("facts_refs", buildJsonArray { cmd.factsRefs.forEach { add(JsonPrimitive(it)) } })
                put("reason", cmd.reason.wireValue)
            }
            is PlannerCmd.Commit -> {
                put("cmd", "commit")
                put("req_id", cmd.reqId)
                put("route_key", encodeRouteKey(cmd.routeKey))
                if (cmd.undoReqId != null) put("undo_req_id", cmd.undoReqId)
            }
            is PlannerCmd.CancelCommit -> {
                put("cmd", "cancel_commit")
                put("req_id", cmd.reqId)
            }
            is PlannerCmd.EvaluateOffer -> {
                put("cmd", "evaluate_offer")
                put("req_id", cmd.reqId)
                put("facts_ref", cmd.factsRef)
                put("base_facts_ref", cmd.baseFactsRef)
            }
        }
    }

    fun decodeLogEvent(obj: JsonObject): LogEvent {
        requireKeysInRange(
            obj,
            required = setOf("at_mono_ms", "what"),
            allowed = setOf("at_mono_ms", "what", "req_id", "detail"),
            typeName = "LogEvent",
        )
        return LogEvent(
            atMonoMs = requireStrictNonNegativeLong(obj, "at_mono_ms"),
            what = requireStrictString(obj, "what"),
            reqId = if ("req_id" in obj) requireStrictString(obj, "req_id") else null,
            detail = if ("detail" in obj) requireStrictString(obj, "detail") else null,
        )
    }

    fun encodeLogEvent(event: LogEvent): JsonObject = buildJsonObject {
        put("at_mono_ms", event.atMonoMs)
        put("what", event.what)
        if (event.reqId != null) put("req_id", event.reqId)
        if (event.detail != null) put("detail", event.detail)
    }

    private fun requireExactKeys(obj: JsonObject, expected: Set<String>, typeName: String) {
        requireKeysInRange(obj, expected, expected, typeName)
    }

    internal fun requireKeysInRange(
        obj: JsonObject,
        required: Set<String>,
        allowed: Set<String>,
        typeName: String,
    ) {
        val unexpected = obj.keys - allowed
        if (unexpected.isNotEmpty()) {
            throw IllegalArgumentException("$typeName has unknown field(s): $unexpected")
        }
        val missing = required - obj.keys
        if (missing.isNotEmpty()) {
            throw IllegalArgumentException("$typeName missing required field(s): $missing")
        }
    }

    internal fun requireStrictString(obj: JsonObject, key: String): String =
        requireStrictStringElement(obj[key], key)

    internal fun requireStrictStringElement(el: JsonElement?, key: String): String {
        if (el == null || el is JsonNull) {
            throw IllegalArgumentException("Missing string field '$key'")
        }
        val prim = el as? JsonPrimitive ?: throw IllegalArgumentException("Field '$key' must be a JSON string")
        require(prim.isString) { "Field '$key' must be a JSON string" }
        return prim.content
    }

    internal fun requireStrictBoolean(obj: JsonObject, key: String): Boolean {
        val el = obj[key] ?: throw IllegalArgumentException("Missing boolean field '$key'")
        if (el is JsonNull) throw IllegalArgumentException("Field '$key' must be a boolean, got null")
        val prim = el as? JsonPrimitive ?: throw IllegalArgumentException("Field '$key' must be a JSON boolean")
        require(!prim.isString) { "Field '$key' must be a JSON boolean, not string" }
        return when (prim.content) {
            "true" -> true
            "false" -> false
            else -> throw IllegalArgumentException("Field '$key' must be a JSON boolean: ${prim.content}")
        }
    }

    internal fun requireStrictInt(obj: JsonObject, key: String): Int {
        val el = obj[key] ?: throw IllegalArgumentException("Missing integer field '$key'")
        return requireStrictIntElement(el, key)
    }

    internal fun requireStrictIntElement(el: JsonElement, key: String): Int {
        if (el is JsonNull) throw IllegalArgumentException("Field '$key' must be an integer, got null")
        val prim = el as? JsonPrimitive ?: throw IllegalArgumentException("Field '$key' must be a JSON integer")
        require(!prim.isString) { "Field '$key' must be a JSON integer, not string" }
        return prim.content.toIntOrNull()
            ?: throw IllegalArgumentException("Field '$key' must be an integer: ${prim.content}")
    }

    internal fun requireStrictNonNegativeLong(obj: JsonObject, key: String): Long {
        val el = obj[key] ?: throw IllegalArgumentException("Missing integer field '$key'")
        return requireStrictNonNegativeLongElement(el, key)
    }

    internal fun requireStrictNonNegativeLongElement(el: JsonElement, key: String): Long {
        if (el is JsonNull) throw IllegalArgumentException("Field '$key' must be an integer, got null")
        val prim = el as? JsonPrimitive ?: throw IllegalArgumentException("Field '$key' must be a JSON integer")
        require(!prim.isString) { "Field '$key' must be a JSON integer, not string" }
        val v = prim.content.toLongOrNull()
            ?: throw IllegalArgumentException("Field '$key' must be an integer: ${prim.content}")
        require(v >= 0L) { "Field '$key' must be >= 0: $v" }
        return v
    }

    internal fun requireStrictU32(obj: JsonObject, key: String): Long {
        val el = obj[key] ?: throw IllegalArgumentException("Missing u32 field '$key'")
        return requireStrictU32Element(el, key)
    }

    internal fun requireStrictU32Element(el: JsonElement, key: String): Long {
        val v = requireStrictNonNegativeLongElement(el, key)
        require(v <= RouteChunk.U32_MAX) { "Field '$key' exceeds u32 max (${RouteChunk.U32_MAX}): $v" }
        return v
    }

    internal fun requireObject(obj: JsonObject, key: String): JsonObject {
        val el = obj[key] ?: throw IllegalArgumentException("Missing object field '$key'")
        return el as? JsonObject ?: throw IllegalArgumentException("Field '$key' must be a JSON object")
    }

    internal fun requireArray(obj: JsonObject, key: String): JsonArray {
        val el = obj[key] ?: throw IllegalArgumentException("Missing array field '$key'")
        return el as? JsonArray ?: throw IllegalArgumentException("Field '$key' must be a JSON array")
    }

    private fun JsonObject.requireStrictString(key: String): String = requireStrictString(this, key)

    private fun JsonObject.requireStrictInt(key: String): Int = requireStrictInt(this, key)

    private fun requireStrictIntValue(el: JsonElement, key: String): Int = requireStrictIntElement(el, key)

    private fun JsonObject.requireString(key: String): String =
        this[key]?.takeUnless { it is JsonNull }?.jsonPrimitive?.content
            ?: throw IllegalArgumentException("Missing string field '$key'")

    private fun JsonObject.requireObject(key: String): JsonObject = requireObject(this, key)
}
