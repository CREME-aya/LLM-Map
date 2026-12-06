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
        require(accCm >= 0L) { "accCm must be >= 0: $accCm" }
        if (bearingCdeg != null) {
            require(bearingCdeg in 0..35_999) { "bearingCdeg out of range (0..35999): $bearingCdeg" }
        }
        if (speedCmS != null) {
            require(speedCmS >= 0L) { "speedCmS must be >= 0: $speedCmS" }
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
}

enum class AsrTextClass(val wireValue: String) {
    DICT("dict"),
    NATURAL("natural"),
}

enum class OverrideReadyStatus(val wireValue: String) {
    OK("ok"),
    TIMEOUT("timeout"),
    ERROR("error"),
}

/**
 * Payload of an external event entering [NavigationSession].
 * Stamped with `at_mono_ms` when submitted to the inbox.
 */
sealed interface TickEventPayload {
    data class TtsStarted(val token: String) : TickEventPayload
    data class TtsDone(val token: String) : TickEventPayload
    data class TtsStopped(val token: String) : TickEventPayload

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
)

sealed interface VoiceCmd {
    val token: String

    data class SpeakTemplate(
        override val token: String,
        val priority: VoicePriority,
        val templateId: String,
        val params: Map<String, JsonPrimitive>,
    ) : VoiceCmd

    data class SpeakContent(
        override val token: String,
        val priority: VoicePriority,
        val contentRef: String,
    ) : VoiceCmd

    data class Stop(override val token: String) : VoiceCmd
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

data class PlanCandidatesOutput(
    val planRequestId: String,
    val plannerCmds: List<PlannerCmd>,
    val nextWakeMonoMs: Long?,
    val log: List<LogEvent>,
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

    private fun decodeRouteKeyStrict(obj: JsonObject): RouteKey {
        requireExactKeys(obj, ROUTE_KEY_KEYS, "RouteKey")
        return RouteKey(
            tripId = obj.requireStrictString("trip_id"),
            tripRevision = obj.requireStrictString("trip_revision"),
            routeRevision = obj.requireStrictString("route_revision"),
            graphVersion = obj.requireStrictString("graph_version"),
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

    fun decodeFix(obj: JsonObject): Fix = Fix(
        atMonoMs = obj.requireLong("at_mono_ms"),
        latE7 = obj.requireInt("lat_e7"),
        lonE7 = obj.requireInt("lon_e7"),
        accCm = obj.requireLong("acc_cm"),
        bearingCdeg = obj["bearing_cdeg"]?.takeUnless { it is JsonNull }?.jsonPrimitive?.int,
        speedCmS = obj["speed_cm_s"]?.takeUnless { it is JsonNull }?.jsonPrimitive?.long,
    )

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

    fun encodeTickInput(nowMonoMs: Long, fix: Fix?, events: List<StampedTickEvent>): ByteArray {
        val obj = buildJsonObject {
            put("now_mono_ms", nowMonoMs)
            if (fix != null) put("fix", encodeFix(fix))
            put(
                "events",
                buildJsonArray {
                    for (e in events) add(encodeEvent(e))
                },
            )
        }
        return obj.toString().toByteArray(Charsets.UTF_8)
    }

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
        val obj = data.jsonObject
        val horizon = obj["horizon"]?.takeUnless { it is JsonNull }?.jsonObject
        val voiceCmds = obj["voice_cmds"]?.jsonArray?.map { decodeVoiceCmd(it.jsonObject) }.orEmpty()
        val uiCmds = obj["ui_cmds"]?.jsonArray?.map { decodeUiCmd(it.jsonObject) }.orEmpty()
        val plannerCmds = obj["planner_cmds"]?.jsonArray?.map { decodePlannerCmd(it.jsonObject) }.orEmpty()
        val nextWake = obj["next_wake_mono_ms"]?.takeUnless { it is JsonNull }?.jsonPrimitive?.longOrNull
        val log = obj["log"]?.jsonArray?.map { decodeLogEvent(it.jsonObject) }.orEmpty()
        return TickOutput(
            horizon = horizon,
            voiceCmds = voiceCmds,
            uiCmds = uiCmds,
            plannerCmds = plannerCmds,
            nextWakeMonoMs = nextWake,
            log = log,
        )
    }

    fun decodePlanCandidatesOutput(data: JsonElement): PlanCandidatesOutput {
        val obj = data.jsonObject
        return PlanCandidatesOutput(
            planRequestId = obj.requireString("plan_request_id"),
            plannerCmds = obj["planner_cmds"]?.jsonArray?.map { decodePlannerCmd(it.jsonObject) }.orEmpty(),
            nextWakeMonoMs = obj["next_wake_mono_ms"]?.takeUnless { it is JsonNull }?.jsonPrimitive?.longOrNull,
            log = obj["log"]?.jsonArray?.map { decodeLogEvent(it.jsonObject) }.orEmpty(),
        )
    }

    fun decodeRouteCommitRouteKey(data: JsonElement): RouteKey =
        decodeRouteKey(data.jsonObject.requireObject("route_key"))

    /**
     * Assembles `{req_id, expected_route_key, bundle}` without re-serializing [bundleJson].
     */
    fun buildRouteCommitRequest(
        reqId: String,
        expectedRouteKey: RouteKey?,
        bundleJson: ByteArray,
    ): ByteArray {
        val out = ByteArrayOutputStream(bundleJson.size + 192)
        val reqIdLiteral = JsonPrimitive(reqId).toString()
        val expectedLiteral = expectedRouteKey?.let { encodeRouteKey(it).toString() } ?: "null"
        out.write("""{"req_id":$reqIdLiteral,"expected_route_key":$expectedLiteral,"bundle":""".toByteArray(Charsets.UTF_8))
        out.write(bundleJson)
        out.write('}'.code)
        return out.toByteArray()
    }

    /**
     * Assembles `{facts: [...], policy?, profile?}` embedding each raw `CandidateFacts` byte slice
     * without re-serializing it (docs 02 §2.1).
     */
    fun buildRankRequest(
        factsJsonList: List<ByteArray>,
        policyJson: ByteArray? = null,
        profileJson: ByteArray? = null,
    ): ByteArray {
        val total = factsJsonList.sumOf { it.size + 1 } + (policyJson?.size ?: 0) + (profileJson?.size ?: 0) + 64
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
        out.write('}'.code)
        return out.toByteArray()
    }

    /**
     * Assembles `{req_id, now_mono_ms, alt_facts, base_facts}` without re-serializing either
     * `CandidateFacts` byte slice.
     */
    fun buildAvoidOfferEvalRequest(
        reqId: String,
        nowMonoMs: Long,
        altFactsJson: ByteArray,
        baseFactsJson: ByteArray,
    ): ByteArray {
        val out = ByteArrayOutputStream(altFactsJson.size + baseFactsJson.size + 128)
        val reqIdLiteral = JsonPrimitive(reqId).toString()
        out.write("""{"req_id":$reqIdLiteral,"now_mono_ms":$nowMonoMs,"alt_facts":""".toByteArray(Charsets.UTF_8))
        out.write(altFactsJson)
        out.write(""","base_facts":""".toByteArray(Charsets.UTF_8))
        out.write(baseFactsJson)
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
     * Attaches `"resume": { "route_bundle": ..., "route_key": ... }` to [baseConfigJson]
     * for `E_PANIC` session recreation (docs 04 §3.2).
     */
    fun buildResumeSessionConfig(
        baseConfigJson: ByteArray,
        routeBundleJson: ByteArray,
        routeKey: RouteKey,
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
        val out = ByteArrayOutputStream(baseConfigJson.size + routeBundleJson.size + 192)
        out.write('{'.code)
        if (inner.isNotEmpty()) {
            out.write(inner.toByteArray(Charsets.UTF_8))
            out.write(','.code)
        }
        out.write(""""resume":{"route_bundle":""".toByteArray(Charsets.UTF_8))
        out.write(routeBundleJson)
        out.write(""","route_key":""".toByteArray(Charsets.UTF_8))
        out.write(encodeRouteKey(routeKey).toString().toByteArray(Charsets.UTF_8))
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

    private fun decodeVoiceCmd(obj: JsonObject): VoiceCmd {
        val voice = obj.requireString("voice")
        val token = obj.requireString("token")
        return when (voice) {
            "stop" -> VoiceCmd.Stop(token = token)
            "speak" -> {
                val priority = VoicePriority.fromWire(obj.requireString("priority"))
                val contentRef = obj["content_ref"]?.takeUnless { it is JsonNull }?.jsonPrimitive?.contentOrNull
                if (contentRef != null) {
                    VoiceCmd.SpeakContent(token = token, priority = priority, contentRef = contentRef)
                } else {
                    val templateId = obj.requireString("template_id")
                    val params = obj["params"]?.jsonObject?.mapValues { (_, v) -> v.jsonPrimitive }.orEmpty()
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

    private fun decodeUiCmd(obj: JsonObject): UiCmd = when (val ui = obj.requireString("ui")) {
        "show_confirm" -> UiCmd.ShowConfirm(
            confirmScreenId = obj.requireString("confirm_screen_id"),
            overrideId = obj.requireString("override_id"),
            expiresAtMonoMs = obj.requireLong("expires_at_mono_ms"),
        )
        "dismiss" -> UiCmd.Dismiss(
            targetId = obj.requireString("target_id"),
            reason = DismissReason.fromWire(obj.requireString("reason")),
        )
        "save_for_later" -> UiCmd.SaveForLater(
            poiId = obj.requireString("poi_id"),
            reason = SaveForLaterReason.fromWire(obj.requireString("reason")),
        )
        else -> throw IllegalArgumentException("Unknown UiCmd tag: $ui")
    }

    private fun decodePlannerCmd(obj: JsonObject): PlannerCmd = when (val cmd = obj.requireString("cmd")) {
        "start" -> PlannerCmd.Start(
            reqId = obj.requireString("req_id"),
            priority = SearchPriority.fromWire(obj.requireString("priority")),
            distanceClass = DistanceClass.fromWire(obj.requireString("distance_class")),
            routeKey = decodeRouteKey(obj.requireObject("route_key")),
            graphVersion = obj.requireString("graph_version"),
            candidateId = obj["candidate_id"]?.takeUnless { it is JsonNull }?.jsonPrimitive?.contentOrNull,
            fix = obj["fix"]?.takeUnless { it is JsonNull }?.jsonObject?.let(::decodeFix),
        )
        "cancel" -> PlannerCmd.Cancel(reqId = obj.requireString("req_id"))
        "rank" -> PlannerCmd.Rank(
            planRequestId = obj.requireString("plan_request_id"),
            factsRefs = obj["facts_refs"]?.jsonArray?.map { it.jsonPrimitive.content }.orEmpty(),
            reason = RankReason.fromWire(obj.requireString("reason")),
        )
        "commit" -> PlannerCmd.Commit(
            reqId = obj.requireString("req_id"),
            routeKey = decodeRouteKey(obj.requireObject("route_key")),
            undoReqId = obj["undo_req_id"]?.takeUnless { it is JsonNull }?.jsonPrimitive?.contentOrNull,
        )
        "cancel_commit" -> PlannerCmd.CancelCommit(reqId = obj.requireString("req_id"))
        "evaluate_offer" -> PlannerCmd.EvaluateOffer(
            reqId = obj.requireString("req_id"),
            factsRef = obj.requireString("facts_ref"),
            baseFactsRef = obj.requireString("base_facts_ref"),
        )
        else -> throw IllegalArgumentException("Unknown PlannerCmd tag: $cmd")
    }

    private fun decodeLogEvent(obj: JsonObject): LogEvent = LogEvent(
        atMonoMs = obj.requireLong("at_mono_ms"),
        what = obj.requireString("what"),
        reqId = obj["req_id"]?.takeUnless { it is JsonNull }?.jsonPrimitive?.contentOrNull,
        detail = obj["detail"]?.takeUnless { it is JsonNull }?.jsonPrimitive?.contentOrNull,
    )

    private fun requireExactKeys(obj: JsonObject, expected: Set<String>, typeName: String) {
        val unexpected = obj.keys - expected
        if (unexpected.isNotEmpty()) {
            throw IllegalArgumentException("$typeName has unknown field(s): $unexpected")
        }
        val missing = expected - obj.keys
        if (missing.isNotEmpty()) {
            throw IllegalArgumentException("$typeName missing required field(s): $missing")
        }
    }

    private fun JsonObject.requireStrictString(key: String): String {
        val prim = this[key]?.takeUnless { it is JsonNull }?.jsonPrimitive
            ?: throw IllegalArgumentException("Missing string field '$key'")
        require(prim.isString) { "Field '$key' must be a JSON string" }
        return prim.content
    }

    private fun JsonObject.requireStrictInt(key: String): Int {
        val el = this[key] ?: throw IllegalArgumentException("Missing integer field '$key'")
        return requireStrictIntValue(el, key)
    }

    private fun requireStrictIntValue(el: JsonElement, key: String): Int {
        if (el is JsonNull) throw IllegalArgumentException("Field '$key' must be an integer, got null")
        val prim = el.jsonPrimitive
        require(!prim.isString) { "Field '$key' must be a JSON integer, not string" }
        return prim.content.toIntOrNull()
            ?: throw IllegalArgumentException("Field '$key' must be an integer: ${prim.content}")
    }

    private fun JsonObject.requireString(key: String): String =
        this[key]?.takeUnless { it is JsonNull }?.jsonPrimitive?.content
            ?: throw IllegalArgumentException("Missing string field '$key'")

    private fun JsonObject.requireLong(key: String): Long =
        this[key]?.takeUnless { it is JsonNull }?.jsonPrimitive?.long
            ?: throw IllegalArgumentException("Missing long field '$key'")

    private fun JsonObject.requireInt(key: String): Int =
        this[key]?.takeUnless { it is JsonNull }?.jsonPrimitive?.int
            ?: throw IllegalArgumentException("Missing int field '$key'")

    private fun JsonObject.requireObject(key: String): JsonObject =
        this[key]?.takeUnless { it is JsonNull }?.jsonObject
            ?: throw IllegalArgumentException("Missing object field '$key'")
}
