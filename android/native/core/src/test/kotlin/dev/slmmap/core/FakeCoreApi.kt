package dev.slmmap.core

import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.buildJsonArray
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.long
import kotlinx.serialization.json.put
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.atomic.AtomicLong

/**
 * Configurable pure-JVM fake [CoreApi] for deterministic tests (no JNI / no Android SDK).
 */
internal class FakeCoreApi : CoreApi {
    private val nextHandle = AtomicLong(100L)
    private val json = Json { ignoreUnknownKeys = false }

    val callThreads = CopyOnWriteArrayList<String>()
    val callThreadIds = CopyOnWriteArrayList<Long>()
    val sessionNewCalls = CopyOnWriteArrayList<SessionNewCall>()
    val freedHandles = CopyOnWriteArrayList<Long>()
    val tickCalls = CopyOnWriteArrayList<TickCall>()
    val routeCommitCalls = CopyOnWriteArrayList<RouteCommitCall>()
    val rankCalls = CopyOnWriteArrayList<JsonObject>()
    val avoidOfferEvalCalls = CopyOnWriteArrayList<AvoidOfferEvalCall>()
    val planCandidatesCalls = CopyOnWriteArrayList<PlanCandidatesCall>()
    val validateOverrideCalls = CopyOnWriteArrayList<ValidateOverrideCall>()
    val callsAfterFree = CopyOnWriteArrayList<String>()

    private val activeHandles = HashSet<Long>()

    var abiVersionValue: Int = CoreApi.EXPECTED_ABI_VERSION
    var onSessionNew: (ByteArray, Long) -> SessionNewResult = { _, h ->
        SessionNewResult(h, okEnvelope(buildJsonObject {}))
    }
    var onTick: (Long, JsonObject) -> ByteArray = { _, _ -> okTickEnvelope() }
    var onRouteCommit: (Long, JsonObject) -> ByteArray = { _, req ->
        val bundleKey = WireCodec.decodeRouteKey(req["bundle"]!!.jsonObject["route_key"]!!.jsonObject)
        val assigned = bundleKey.copy(routeRevision = "1")
        okRouteCommitEnvelope(assigned)
    }
    var onRank: (JsonObject) -> ByteArray = { _ ->
        okEnvelope(
            buildJsonObject {
                put("baseline_id", "c0")
                put("base_eta_ms", 600_000)
                put("ranked", buildJsonArray {})
                put("dropped", buildJsonArray {})
            },
        )
    }
    var onAvoidOfferEval: (Long, JsonObject) -> ByteArray = { _, _ ->
        okEnvelope(buildJsonObject { put("result", "declined"); put("reason", "not_fewer_hazards") })
    }
    var onPlanCandidates: (Long, JsonObject) -> ByteArray = { _, _ ->
        okEnvelope(
            buildJsonObject {
                put("plan_request_id", "plan-1")
                put("distance_class", "short")
                put("candidates", buildJsonArray {})
                put("planner_cmds", buildJsonArray {})
                put("next_wake_mono_ms", JsonNull)
                put("log", buildJsonArray {})
            },
        )
    }
    var onValidateOverride: (Long, JsonObject) -> ByteArray = { _, _ ->
        okEnvelope(buildJsonObject { put("result", "rejected"); put("code", "NO_EFFECT") })
    }
    var onTripScore: (JsonObject) -> ByteArray = { _ ->
        okEnvelope(buildJsonObject { put("score", 0); put("show_card", false) })
    }

    override fun abiVersion(): Int {
        recordThread()
        return abiVersionValue
    }

    override fun sessionNew(configJson: ByteArray): SessionNewResult {
        recordThread()
        val parsed = json.parseToJsonElement(String(configJson, Charsets.UTF_8)).jsonObject
        val candidateHandle = nextHandle.getAndIncrement()
        val res = onSessionNew(configJson, candidateHandle)
        sessionNewCalls.add(SessionNewCall(config = parsed, returnedHandle = res.handle))
        if (res.handle != 0L) {
            activeHandles.add(res.handle)
        }
        return res
    }

    override fun sessionFree(handle: Long) {
        recordThread()
        activeHandles.remove(handle)
        freedHandles.add(handle)
    }

    override fun tick(handle: Long, inputJson: ByteArray): ByteArray {
        recordThread()
        checkLiveHandle("tick", handle)
        val parsed = json.parseToJsonElement(String(inputJson, Charsets.UTF_8)).jsonObject
        tickCalls.add(TickCall(handle = handle, input = parsed))
        return onTick(handle, parsed)
    }

    override fun routeCommit(handle: Long, inputJson: ByteArray): ByteArray {
        recordThread()
        checkLiveHandle("route_commit", handle)
        val parsed = json.parseToJsonElement(String(inputJson, Charsets.UTF_8)).jsonObject
        routeCommitCalls.add(RouteCommitCall(handle = handle, input = parsed))
        return onRouteCommit(handle, parsed)
    }

    override fun rank(inputJson: ByteArray): ByteArray {
        recordThread()
        val parsed = json.parseToJsonElement(String(inputJson, Charsets.UTF_8)).jsonObject
        rankCalls.add(parsed)
        return onRank(parsed)
    }

    override fun avoidOfferEval(handle: Long, inputJson: ByteArray): ByteArray {
        recordThread()
        checkLiveHandle("avoid_offer_eval", handle)
        val parsed = json.parseToJsonElement(String(inputJson, Charsets.UTF_8)).jsonObject
        avoidOfferEvalCalls.add(AvoidOfferEvalCall(handle = handle, input = parsed))
        return onAvoidOfferEval(handle, parsed)
    }

    override fun planCandidates(handle: Long, inputJson: ByteArray): ByteArray {
        recordThread()
        checkLiveHandle("plan_candidates", handle)
        val parsed = json.parseToJsonElement(String(inputJson, Charsets.UTF_8)).jsonObject
        planCandidatesCalls.add(PlanCandidatesCall(handle = handle, input = parsed))
        return onPlanCandidates(handle, parsed)
    }

    override fun validateOverride(handle: Long, inputJson: ByteArray): ByteArray {
        recordThread()
        checkLiveHandle("validate_override", handle)
        val parsed = json.parseToJsonElement(String(inputJson, Charsets.UTF_8)).jsonObject
        validateOverrideCalls.add(ValidateOverrideCall(handle = handle, input = parsed))
        return onValidateOverride(handle, parsed)
    }

    override fun tripScore(inputJson: ByteArray): ByteArray {
        recordThread()
        val parsed = json.parseToJsonElement(String(inputJson, Charsets.UTF_8)).jsonObject
        return onTripScore(parsed)
    }

    private fun recordThread() {
        val current = Thread.currentThread()
        callThreads.add(current.name)
        callThreadIds.add(current.threadId())
    }

    private fun checkLiveHandle(op: String, handle: Long) {
        if (handle !in activeHandles) {
            callsAfterFree.add("$op(handle=$handle)")
        }
    }

    data class SessionNewCall(val config: JsonObject, val returnedHandle: Long)
    data class TickCall(val handle: Long, val input: JsonObject) {
        val nowMonoMs: Long get() = input["now_mono_ms"]!!.jsonPrimitive.long
        val events: List<JsonObject> get() = input["events"]!!.jsonArray.map { it.jsonObject }
    }
    data class RouteCommitCall(val handle: Long, val input: JsonObject)
    data class AvoidOfferEvalCall(val handle: Long, val input: JsonObject)
    data class PlanCandidatesCall(val handle: Long, val input: JsonObject)
    data class ValidateOverrideCall(val handle: Long, val input: JsonObject)
}

internal class RecordingVoiceSink : VoiceSink {
    val events = CopyOnWriteArrayList<String>()
    val commands = CopyOnWriteArrayList<VoiceCmd>()
    var stopAllCount: Int = 0
        private set

    override fun execute(cmd: VoiceCmd) {
        commands.add(cmd)
        events.add("cmd:$cmd")
    }

    override fun stopAll() {
        stopAllCount += 1
        events.add("stopAll")
    }
}

internal class RecordingUiSink : UiSink {
    val horizons = CopyOnWriteArrayList<JsonObject>()
    val commands = CopyOnWriteArrayList<UiCmd>()
    val rankResults = CopyOnWriteArrayList<Pair<String, ByteArray>>()
    var fallbackCount: Int = 0
        private set

    override fun onHorizon(horizon: JsonObject) {
        horizons.add(horizon)
    }

    override fun execute(cmd: UiCmd) {
        commands.add(cmd)
    }

    override fun onRankResult(planRequestId: String, comparisonDataJson: ByteArray) {
        rankResults.add(planRequestId to comparisonDataJson)
    }

    override fun onFallbackOpenGoogleMaps() {
        fallbackCount += 1
    }
}

internal fun okEnvelope(data: JsonElement): ByteArray =
    buildJsonObject {
        put("ok", true)
        put("data", data)
    }.toString().toByteArray(Charsets.UTF_8)

internal fun errEnvelope(code: String, msg: String = code): ByteArray =
    buildJsonObject {
        put("ok", false)
        put(
            "error",
            buildJsonObject {
                put("code", code)
                put("msg", msg)
            },
        )
    }.toString().toByteArray(Charsets.UTF_8)

internal fun okTickEnvelope(
    horizon: JsonObject? = null,
    voiceCmds: List<JsonObject> = emptyList(),
    uiCmds: List<JsonObject> = emptyList(),
    plannerCmds: List<JsonObject> = emptyList(),
    nextWakeMonoMs: Long? = null,
    log: List<JsonObject> = emptyList(),
): ByteArray = okEnvelope(
    buildJsonObject {
        if (horizon != null) put("horizon", horizon)
        put("voice_cmds", buildJsonArray { voiceCmds.forEach(::add) })
        put("ui_cmds", buildJsonArray { uiCmds.forEach(::add) })
        put("planner_cmds", buildJsonArray { plannerCmds.forEach(::add) })
        if (nextWakeMonoMs != null) put("next_wake_mono_ms", nextWakeMonoMs) else put("next_wake_mono_ms", JsonNull)
        put("log", buildJsonArray { log.forEach(::add) })
    },
)

internal fun okRouteCommitEnvelope(routeKey: RouteKey): ByteArray = okEnvelope(
    buildJsonObject {
        put("route_key", WireCodec.encodeRouteKey(routeKey))
        put("legs", 1)
        put("segments", 2)
        put("maneuvers", 1)
    },
)

internal fun sampleRouteKey(
    tripId: String = "trip-1",
    tripRevision: String = "1",
    routeRevision: String = "0",
    graphVersion: String = "jp-2026.11.0",
): RouteKey = RouteKey(
    tripId = tripId,
    tripRevision = tripRevision,
    routeRevision = routeRevision,
    graphVersion = graphVersion,
)

internal fun sampleRouteBundleBytes(
    routeKey: RouteKey = sampleRouteKey(routeRevision = "0"),
    etaMs: Int = 3_000,
    tag: String = "main",
): ByteArray = buildJsonObject {
    put("route_key", WireCodec.encodeRouteKey(routeKey))
    put("eta_ms", etaMs)
    put("length_cm", 30_000)
    put(
        "legs",
        buildJsonArray {
            add(
                buildJsonObject {
                    put("leg_index", 0)
                    put("along_route_start_cm", 0)
                    put("length_cm", 30_000)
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
                                            put("route_key", WireCodec.encodeRouteKey(routeKey))
                                            put("leg_index", 0)
                                            put("ordinal", 0)
                                        },
                                    )
                                    put("arrow", "arrive")
                                    put("junction_name", tag)
                                },
                            )
                        },
                    )
                },
            )
        },
    )
}.toString().toByteArray(Charsets.UTF_8)

internal fun sampleFactsBytes(id: String, etaMs: Int = 600_000): ByteArray =
    buildJsonObject {
        put("candidate_id", id)
        put("eta_ms", etaMs)
    }.toString().toByteArray(Charsets.UTF_8)
