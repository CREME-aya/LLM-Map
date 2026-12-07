package dev.slmmap.core

import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonArray
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.put

/**
 * Pure-JVM wire models for `schema/route-bundle.schema.json` (plus the embedded `Maneuver`
 * and `Evidence` definitions from `maneuver-horizon.schema.json` / `common.schema.json`).
 *
 * On the hot path (`NavigationSession`), route bundles are passed through as raw UTF-8
 * `ByteArray` slices without re-serialization (docs 02 §2.1). These typed models and codec
 * exist for schema conformance round-trip verification and structured inspection.
 */
data class OriginE7(
    val lat: Int,
    val lon: Int,
) {
    init {
        require(lat in -900_000_000..900_000_000) { "origin_e7.lat out of range: $lat" }
        require(lon in -1_800_000_000..1_800_000_000) { "origin_e7.lon out of range: $lon" }
    }
}

data class PointCm(
    val dxCm: Int,
    val dyCm: Int,
)

data class RouteChunk(
    val firstShapeIndex: Long,
    val originE7: OriginE7,
    val kLatQ16: Int,
    val kLonQ16: Int,
    val pointsCm: List<PointCm>,
    val segAlongCm: List<Long>,
    val bearingCdeg: List<Int>,
) {
    init {
        require(firstShapeIndex in 0L..U32_MAX) { "firstShapeIndex out of u32 range: $firstShapeIndex" }
        require(kLatQ16 in 1..K_Q16_MAX) { "kLatQ16 out of range (1..$K_Q16_MAX): $kLatQ16" }
        require(kLonQ16 in 1..K_Q16_MAX) { "kLonQ16 out of range (1..$K_Q16_MAX): $kLonQ16" }
        require(pointsCm.size >= 2) { "pointsCm must have at least 2 points" }
        require(segAlongCm.size >= 2) { "segAlongCm must have at least 2 entries" }
        for (a in segAlongCm) {
            require(a in 0L..U32_MAX) { "segAlongCm out of u32 range: $a" }
        }
        require(bearingCdeg.isNotEmpty()) { "bearingCdeg must not be empty" }
        for (b in bearingCdeg) {
            require(b in 0..35_999) { "bearingCdeg out of range (0..35999): $b" }
        }
    }

    companion object {
        const val U32_MAX: Long = 4_294_967_295L
        const val K_Q16_MAX: Int = 1_048_576
    }
}

data class RouteEdge(
    val edgeId: String,
    val fromPt: Long,
    val toPt: Long,
    val lengthCm: Long,
    val cumTimeMs: Long,
    val flags: Long,
) {
    init {
        require(IntentContract.isValidU64Str(edgeId)) { "edgeId invalid U64Str: $edgeId" }
        require(fromPt in 0L..RouteChunk.U32_MAX) { "fromPt out of u32 range: $fromPt" }
        require(toPt in 0L..RouteChunk.U32_MAX) { "toPt out of u32 range: $toPt" }
        require(lengthCm in 0L..RouteChunk.U32_MAX) { "lengthCm out of u32 range: $lengthCm" }
        require(cumTimeMs in 0L..RouteChunk.U32_MAX) { "cumTimeMs out of u32 range: $cumTimeMs" }
        require(flags in 0L..EDGE_FLAGS_KNOWN_MASK) {
            "edges.flags has unknown bit(s) >= 32 (04 §2.3): $flags"
        }
    }

    companion object {
        const val FLAG_TUNNEL: Long = 1L shl 0
        const val FLAG_MOTORWAY: Long = 1L shl 1
        const val FLAG_TOLL: Long = 1L shl 2
        const val FLAG_FERRY: Long = 1L shl 3
        const val FLAG_RESIDENTIAL: Long = 1L shl 4
        const val EDGE_FLAGS_KNOWN_MASK: Long =
            FLAG_TUNNEL or FLAG_MOTORWAY or FLAG_TOLL or FLAG_FERRY or FLAG_RESIDENTIAL
    }
}

data class ManeuverId(
    val routeKey: RouteKey,
    val legIndex: Long,
    val ordinal: Long,
) {
    init {
        require(legIndex >= 0L) { "legIndex must be >= 0: $legIndex" }
        require(ordinal >= 0L) { "ordinal must be >= 0: $ordinal" }
    }
}

data class RouteAnchor(
    val legIndex: Long,
    val legShapeIndex: Long,
    val alongRouteCm: Long,
) {
    init {
        require(legIndex >= 0L) { "legIndex must be >= 0: $legIndex" }
        require(legShapeIndex >= 0L) { "legShapeIndex must be >= 0: $legShapeIndex" }
        require(alongRouteCm in 0L..RouteChunk.U32_MAX) { "alongRouteCm out of u32 range: $alongRouteCm" }
    }
}

/**
 * Maneuver arrow (04 §2 / §2.1 #6): all variants including `"roundabout"` are bare snake_case strings;
 * optional roundabout exit number lives on [RouteManeuver.roundaboutExitNumber].
 */
data class ManeuverArrow(val wireValue: String) {
    init {
        require(wireValue in VALID_ARROWS) { "Unknown ManeuverArrow: $wireValue" }
    }

    companion object {
        val VALID_ARROWS: Set<String> = setOf(
            "left",
            "right",
            "slight_left",
            "slight_right",
            "sharp_left",
            "sharp_right",
            "u_turn_left",
            "u_turn_right",
            "keep_left",
            "keep_right",
            "fork_left",
            "fork_right",
            "merge_left",
            "merge_right",
            "merge",
            "exit_left",
            "exit_right",
            "exit",
            "roundabout",
            "ferry_board",
            "ferry_leave",
            "straight_decision",
            "arrive",
            "generic",
        )
    }
}

enum class EvidenceUnknownReason(val wireValue: String) {
    MISSING("missing"),
    CONFLICT("conflict"),
    DIRECTION_UNCLEAR("direction_unclear"),
    VERSION_MISMATCH("version_mismatch"),
    ;

    companion object {
        fun fromWire(value: String): EvidenceUnknownReason =
            entries.firstOrNull { it.wireValue == value }
                ?: throw IllegalArgumentException("Unknown EvidenceUnknownReason: $value")
    }
}

sealed interface Evidence {
    data class Confirmed(
        val value: JsonElement,
        val sourceRef: String,
        val observedAt: Long? = null,
    ) : Evidence {
        init {
            if (observedAt != null) {
                require(observedAt >= 0L) { "Evidence.observed_at must be >= 0 (UnixS): $observedAt" }
            }
        }
    }

    data class Inferred(
        val value: JsonElement,
        val ruleId: String,
        val sourceRefs: List<String>,
    ) : Evidence

    data class Unknown(
        val reason: EvidenceUnknownReason,
    ) : Evidence
}

data class RouteManeuver(
    val id: ManeuverId,
    val anchor: RouteAnchor,
    val arrow: ManeuverArrow,
    val sideOfTraffic: String,
    val crossing: Evidence,
    val approachSignal: Evidence,
    val rightTurnProtection: Evidence,
    val approachWidthMm: Evidence,
    val departureWidthMm: Evidence,
    val advisoryFlags: List<String>,
    val junctionName: String? = null,
    val roadName: String? = null,
    val routeRef: String? = null,
    val roundaboutLeaveAnchor: RouteAnchor? = null,
    val roundaboutExitNumber: Int? = null,
    val via: Boolean = false,
) {
    init {
        require(sideOfTraffic == "left") { "side_of_traffic must be 'left', got: $sideOfTraffic" }
        if (via) {
            require(arrow.wireValue == "arrive") { "Maneuver.via=true requires arrow='arrive', got '${arrow.wireValue}'" }
        }
        if (roundaboutExitNumber != null) {
            require(roundaboutExitNumber in 1..255) {
                "Maneuver.roundabout_exit_number must be in 1..255, got $roundaboutExitNumber"
            }
            require(arrow.wireValue == "roundabout") {
                "Maneuver.roundabout_exit_number requires arrow='roundabout', got '${arrow.wireValue}'"
            }
        }
    }
}

enum class HistoryVersionKind(val wireValue: String) {
    SHORT("short"),
    SUMMARY("summary"),
    ;

    companion object {
        fun fromWire(value: String): HistoryVersionKind =
            entries.firstOrNull { it.wireValue == value }
                ?: throw IllegalArgumentException("Unknown HistoryVersionKind: $value")
    }
}

data class HistoryVersion(
    val kind: HistoryVersionKind,
    val contentRef: String,
    val durationMs: Long,
) {
    init {
        require(durationMs in 0L..RouteChunk.U32_MAX) { "durationMs out of u32 range: $durationMs" }
    }
}

data class HistoryPoi(
    val poiId: String,
    val alongRouteCm: Long,
    val versions: List<HistoryVersion>,
) {
    init {
        require(alongRouteCm in 0L..RouteChunk.U32_MAX) { "alongRouteCm out of u32 range: $alongRouteCm" }
        require(versions.isNotEmpty()) { "history_pois[].versions must not be empty" }
    }
}

data class RouteLeg(
    val legIndex: Long,
    val alongRouteStartCm: Long,
    val lengthCm: Long,
    val chunks: List<RouteChunk>,
    val edges: List<RouteEdge>,
    val maneuvers: List<RouteManeuver>,
) {
    init {
        require(legIndex in 0L..RouteChunk.U32_MAX) { "legIndex out of u32 range: $legIndex" }
        require(alongRouteStartCm in 0L..RouteChunk.U32_MAX) { "alongRouteStartCm out of u32 range: $alongRouteStartCm" }
        require(lengthCm in 0L..RouteChunk.U32_MAX) { "lengthCm out of u32 range: $lengthCm" }
        require(chunks.isNotEmpty()) { "legs[].chunks must not be empty" }
        require(edges.isNotEmpty()) { "legs[].edges must not be empty" }
    }
}

data class RouteBundle(
    val routeKey: RouteKey,
    val etaMs: Long,
    val lengthCm: Long,
    val legs: List<RouteLeg>,
    val historyPois: List<HistoryPoi>? = null,
) {
    init {
        require(etaMs in 0L..RouteChunk.U32_MAX) { "etaMs out of u32 range: $etaMs" }
        require(lengthCm in 0L..RouteChunk.U32_MAX) { "lengthCm out of u32 range: $lengthCm" }
        require(legs.isNotEmpty()) { "legs must not be empty" }
    }
}

/**
 * Strict JSON codec for `schema/route-bundle.schema.json`.
 */
object RouteBundleCodec {
    private val BUNDLE_REQUIRED = setOf("route_key", "eta_ms", "length_cm", "legs")
    private val BUNDLE_ALLOWED = BUNDLE_REQUIRED + setOf("history_pois")
    private val LEG_KEYS = setOf("leg_index", "along_route_start_cm", "length_cm", "chunks", "edges", "maneuvers")
    private val CHUNK_KEYS = setOf(
        "first_shape_index",
        "origin_e7",
        "k_lat_q16",
        "k_lon_q16",
        "points_cm",
        "seg_along_cm",
        "bearing_cdeg",
    )
    private val ORIGIN_KEYS = setOf("lat", "lon")
    private val EDGE_KEYS = setOf("edge_id", "from_pt", "to_pt", "length_cm", "cum_time_ms", "flags")
    private val MANEUVER_ID_KEYS = setOf("route_key", "leg_index", "ordinal")
    private val ANCHOR_KEYS = setOf("leg_index", "leg_shape_index", "along_route_cm")
    private val MANEUVER_REQUIRED = setOf(
        "id",
        "anchor",
        "arrow",
        "side_of_traffic",
        "crossing",
        "approach_signal",
        "right_turn_protection",
        "approach_width_mm",
        "departure_width_mm",
        "advisory_flags",
    )
    private val MANEUVER_ALLOWED = MANEUVER_REQUIRED + setOf(
        "junction_name",
        "road_name",
        "route_ref",
        "roundabout_leave_anchor",
        "roundabout_exit_number",
        "via",
    )
    private val HISTORY_POI_KEYS = setOf("poi_id", "along_route_cm", "versions")
    private val HISTORY_VERSION_KEYS = setOf("kind", "content_ref", "duration_ms")

    private val CROSSING_VALUES = setOf("not_applicable", "across_oncoming", "no_crossing")
    private val SIGNAL_VALUES = setOf("present", "absent")
    private val PROTECTION_VALUES = setOf("protected", "unprotected")

    fun decode(obj: JsonObject, requireZeroRevision: Boolean = true): RouteBundle {
        WireCodec.requireKeysInRange(obj, BUNDLE_REQUIRED, BUNDLE_ALLOWED, "RouteBundle")
        val routeKey = WireCodec.decodeRouteKeyStrict(WireCodec.requireObject(obj, "route_key"))
        if (requireZeroRevision) {
            require(routeKey.routeRevision == "0") {
                "RouteBundle.route_key.route_revision must be \"0\", got \"${routeKey.routeRevision}\""
            }
        }
        val legs = WireCodec.requireArray(obj, "legs").map { decodeLeg(it.jsonObject) }
        val historyPois = if ("history_pois" in obj) {
            WireCodec.requireArray(obj, "history_pois").map { decodeHistoryPoi(it.jsonObject) }
        } else {
            null
        }
        return RouteBundle(
            routeKey = routeKey,
            etaMs = WireCodec.requireStrictU32(obj, "eta_ms"),
            lengthCm = WireCodec.requireStrictU32(obj, "length_cm"),
            legs = legs,
            historyPois = historyPois,
        )
    }

    fun encode(bundle: RouteBundle): JsonObject = buildJsonObject {
        put("route_key", WireCodec.encodeRouteKey(bundle.routeKey))
        put("eta_ms", bundle.etaMs)
        put("length_cm", bundle.lengthCm)
        put("legs", buildJsonArray { bundle.legs.forEach { add(encodeLeg(it)) } })
        if (bundle.historyPois != null) {
            put("history_pois", buildJsonArray { bundle.historyPois.forEach { add(encodeHistoryPoi(it)) } })
        }
    }

    private fun decodeLeg(obj: JsonObject): RouteLeg {
        WireCodec.requireKeysInRange(obj, LEG_KEYS, LEG_KEYS, "Leg")
        return RouteLeg(
            legIndex = WireCodec.requireStrictU32(obj, "leg_index"),
            alongRouteStartCm = WireCodec.requireStrictU32(obj, "along_route_start_cm"),
            lengthCm = WireCodec.requireStrictU32(obj, "length_cm"),
            chunks = WireCodec.requireArray(obj, "chunks").map { decodeChunk(it.jsonObject) },
            edges = WireCodec.requireArray(obj, "edges").map { decodeEdge(it.jsonObject) },
            maneuvers = WireCodec.requireArray(obj, "maneuvers").map { decodeManeuver(it.jsonObject) },
        )
    }

    private fun encodeLeg(leg: RouteLeg): JsonObject = buildJsonObject {
        put("leg_index", leg.legIndex)
        put("along_route_start_cm", leg.alongRouteStartCm)
        put("length_cm", leg.lengthCm)
        put("chunks", buildJsonArray { leg.chunks.forEach { add(encodeChunk(it)) } })
        put("edges", buildJsonArray { leg.edges.forEach { add(encodeEdge(it)) } })
        put("maneuvers", buildJsonArray { leg.maneuvers.forEach { add(encodeManeuver(it)) } })
    }

    private fun decodeChunk(obj: JsonObject): RouteChunk {
        WireCodec.requireKeysInRange(obj, CHUNK_KEYS, CHUNK_KEYS, "Chunk")
        val originObj = WireCodec.requireObject(obj, "origin_e7")
        WireCodec.requireKeysInRange(originObj, ORIGIN_KEYS, ORIGIN_KEYS, "OriginE7")
        val origin = OriginE7(
            lat = WireCodec.requireStrictInt(originObj, "lat"),
            lon = WireCodec.requireStrictInt(originObj, "lon"),
        )
        val points = WireCodec.requireArray(obj, "points_cm").mapIndexed { idx, el ->
            val arr = el as? JsonArray
                ?: throw IllegalArgumentException("points_cm[$idx] must be a 2-element array")
            require(arr.size == 2) { "points_cm[$idx] must have 2 elements, got ${arr.size}" }
            PointCm(
                dxCm = WireCodec.requireStrictIntElement(arr[0], "points_cm[$idx][0]"),
                dyCm = WireCodec.requireStrictIntElement(arr[1], "points_cm[$idx][1]"),
            )
        }
        val segAlong = WireCodec.requireArray(obj, "seg_along_cm").mapIndexed { idx, el ->
            WireCodec.requireStrictU32Element(el, "seg_along_cm[$idx]")
        }
        val bearings = WireCodec.requireArray(obj, "bearing_cdeg").mapIndexed { idx, el ->
            WireCodec.requireStrictIntElement(el, "bearing_cdeg[$idx]")
        }
        return RouteChunk(
            firstShapeIndex = WireCodec.requireStrictU32(obj, "first_shape_index"),
            originE7 = origin,
            kLatQ16 = WireCodec.requireStrictInt(obj, "k_lat_q16"),
            kLonQ16 = WireCodec.requireStrictInt(obj, "k_lon_q16"),
            pointsCm = points,
            segAlongCm = segAlong,
            bearingCdeg = bearings,
        )
    }

    private fun encodeChunk(chunk: RouteChunk): JsonObject = buildJsonObject {
        put("first_shape_index", chunk.firstShapeIndex)
        put(
            "origin_e7",
            buildJsonObject {
                put("lat", chunk.originE7.lat)
                put("lon", chunk.originE7.lon)
            },
        )
        put("k_lat_q16", chunk.kLatQ16)
        put("k_lon_q16", chunk.kLonQ16)
        put(
            "points_cm",
            buildJsonArray {
                chunk.pointsCm.forEach { pt ->
                    add(buildJsonArray { add(JsonPrimitive(pt.dxCm)); add(JsonPrimitive(pt.dyCm)) })
                }
            },
        )
        put("seg_along_cm", buildJsonArray { chunk.segAlongCm.forEach { add(JsonPrimitive(it)) } })
        put("bearing_cdeg", buildJsonArray { chunk.bearingCdeg.forEach { add(JsonPrimitive(it)) } })
    }

    private fun decodeEdge(obj: JsonObject): RouteEdge {
        WireCodec.requireKeysInRange(obj, EDGE_KEYS, EDGE_KEYS, "Edge")
        return RouteEdge(
            edgeId = WireCodec.requireStrictString(obj, "edge_id"),
            fromPt = WireCodec.requireStrictU32(obj, "from_pt"),
            toPt = WireCodec.requireStrictU32(obj, "to_pt"),
            lengthCm = WireCodec.requireStrictU32(obj, "length_cm"),
            cumTimeMs = WireCodec.requireStrictU32(obj, "cum_time_ms"),
            flags = WireCodec.requireStrictU32(obj, "flags"),
        )
    }

    private fun encodeEdge(edge: RouteEdge): JsonObject = buildJsonObject {
        put("edge_id", edge.edgeId)
        put("from_pt", edge.fromPt)
        put("to_pt", edge.toPt)
        put("length_cm", edge.lengthCm)
        put("cum_time_ms", edge.cumTimeMs)
        put("flags", edge.flags)
    }

    private fun decodeManeuver(obj: JsonObject): RouteManeuver {
        WireCodec.requireKeysInRange(obj, MANEUVER_REQUIRED, MANEUVER_ALLOWED, "Maneuver")
        val idObj = WireCodec.requireObject(obj, "id")
        WireCodec.requireKeysInRange(idObj, MANEUVER_ID_KEYS, MANEUVER_ID_KEYS, "ManeuverId")
        val id = ManeuverId(
            routeKey = WireCodec.decodeRouteKeyStrict(WireCodec.requireObject(idObj, "route_key")),
            legIndex = WireCodec.requireStrictNonNegativeLong(idObj, "leg_index"),
            ordinal = WireCodec.requireStrictNonNegativeLong(idObj, "ordinal"),
        )
        val anchor = decodeAnchor(WireCodec.requireObject(obj, "anchor"))
        val arrowEl = obj["arrow"] ?: throw IllegalArgumentException("Missing field 'arrow'")
        val arrow = decodeArrow(arrowEl)
        val leaveAnchor = if ("roundabout_leave_anchor" in obj) {
            decodeAnchor(WireCodec.requireObject(obj, "roundabout_leave_anchor"))
        } else {
            null
        }
        val roundaboutExitNumber = if ("roundabout_exit_number" in obj) {
            WireCodec.requireStrictInt(obj, "roundabout_exit_number")
        } else {
            null
        }
        val via = if ("via" in obj) {
            val v = WireCodec.requireStrictBoolean(obj, "via")
            require(v) { "Maneuver.via must be true when present (omit for non-via)" }
            true
        } else {
            false
        }
        val flags = WireCodec.requireArray(obj, "advisory_flags").mapIndexed { idx, el ->
            WireCodec.requireStrictStringElement(el, "advisory_flags[$idx]")
        }
        return RouteManeuver(
            id = id,
            anchor = anchor,
            arrow = arrow,
            sideOfTraffic = WireCodec.requireStrictString(obj, "side_of_traffic"),
            crossing = decodeEvidence(WireCodec.requireObject(obj, "crossing"), CROSSING_VALUES),
            approachSignal = decodeEvidence(WireCodec.requireObject(obj, "approach_signal"), SIGNAL_VALUES),
            rightTurnProtection = decodeEvidence(WireCodec.requireObject(obj, "right_turn_protection"), PROTECTION_VALUES),
            approachWidthMm = decodeEvidence(WireCodec.requireObject(obj, "approach_width_mm"), allowedStringValues = null),
            departureWidthMm = decodeEvidence(WireCodec.requireObject(obj, "departure_width_mm"), allowedStringValues = null),
            advisoryFlags = flags,
            junctionName = if ("junction_name" in obj) WireCodec.requireStrictString(obj, "junction_name") else null,
            roadName = if ("road_name" in obj) WireCodec.requireStrictString(obj, "road_name") else null,
            routeRef = if ("route_ref" in obj) WireCodec.requireStrictString(obj, "route_ref") else null,
            roundaboutLeaveAnchor = leaveAnchor,
            roundaboutExitNumber = roundaboutExitNumber,
            via = via,
        )
    }

    private fun encodeManeuver(m: RouteManeuver): JsonObject = buildJsonObject {
        put(
            "id",
            buildJsonObject {
                put("route_key", WireCodec.encodeRouteKey(m.id.routeKey))
                put("leg_index", m.id.legIndex)
                put("ordinal", m.id.ordinal)
            },
        )
        put("anchor", encodeAnchor(m.anchor))
        put("arrow", encodeArrow(m.arrow))
        if (m.junctionName != null) put("junction_name", m.junctionName)
        if (m.roadName != null) put("road_name", m.roadName)
        if (m.routeRef != null) put("route_ref", m.routeRef)
        put("side_of_traffic", m.sideOfTraffic)
        put("crossing", encodeEvidence(m.crossing))
        put("approach_signal", encodeEvidence(m.approachSignal))
        put("right_turn_protection", encodeEvidence(m.rightTurnProtection))
        put("approach_width_mm", encodeEvidence(m.approachWidthMm))
        put("departure_width_mm", encodeEvidence(m.departureWidthMm))
        if (m.roundaboutLeaveAnchor != null) {
            put("roundabout_leave_anchor", encodeAnchor(m.roundaboutLeaveAnchor))
        }
        if (m.roundaboutExitNumber != null) {
            put("roundabout_exit_number", m.roundaboutExitNumber)
        }
        if (m.via) {
            put("via", true)
        }
        put("advisory_flags", buildJsonArray { m.advisoryFlags.forEach { add(JsonPrimitive(it)) } })
    }

    private fun decodeAnchor(obj: JsonObject): RouteAnchor {
        WireCodec.requireKeysInRange(obj, ANCHOR_KEYS, ANCHOR_KEYS, "RouteAnchor")
        return RouteAnchor(
            legIndex = WireCodec.requireStrictNonNegativeLong(obj, "leg_index"),
            legShapeIndex = WireCodec.requireStrictNonNegativeLong(obj, "leg_shape_index"),
            alongRouteCm = WireCodec.requireStrictU32(obj, "along_route_cm"),
        )
    }

    private fun encodeAnchor(anchor: RouteAnchor): JsonObject = buildJsonObject {
        put("leg_index", anchor.legIndex)
        put("leg_shape_index", anchor.legShapeIndex)
        put("along_route_cm", anchor.alongRouteCm)
    }

    private fun decodeArrow(el: JsonElement): ManeuverArrow {
        val prim = el as? JsonPrimitive
            ?: throw IllegalArgumentException("Arrow must be a snake_case string (04 §2.1 #6), got: $el")
        require(prim.isString) { "Arrow primitive must be a string: $el" }
        return ManeuverArrow(prim.content)
    }

    private fun encodeArrow(arrow: ManeuverArrow): JsonElement = JsonPrimitive(arrow.wireValue)

    private fun decodeEvidence(obj: JsonObject, allowedStringValues: Set<String>?): Evidence {
        val kind = WireCodec.requireStrictString(obj, "kind")
        return when (kind) {
            "confirmed" -> {
                WireCodec.requireKeysInRange(
                    obj,
                    required = setOf("kind", "value", "source_ref"),
                    allowed = setOf("kind", "value", "source_ref", "observed_at"),
                    typeName = "Evidence.Confirmed",
                )
                val value = obj["value"]!!
                validateEvidenceValue(value, allowedStringValues)
                Evidence.Confirmed(
                    value = value,
                    sourceRef = WireCodec.requireStrictString(obj, "source_ref"),
                    observedAt = if ("observed_at" in obj) WireCodec.requireStrictNonNegativeLong(obj, "observed_at") else null,
                )
            }
            "inferred" -> {
                WireCodec.requireKeysInRange(
                    obj,
                    required = setOf("kind", "value", "rule_id", "source_refs"),
                    allowed = setOf("kind", "value", "rule_id", "source_refs"),
                    typeName = "Evidence.Inferred",
                )
                val value = obj["value"]!!
                validateEvidenceValue(value, allowedStringValues)
                val refs = WireCodec.requireArray(obj, "source_refs").mapIndexed { idx, el ->
                    WireCodec.requireStrictStringElement(el, "source_refs[$idx]")
                }
                Evidence.Inferred(
                    value = value,
                    ruleId = WireCodec.requireStrictString(obj, "rule_id"),
                    sourceRefs = refs,
                )
            }
            "unknown" -> {
                WireCodec.requireKeysInRange(
                    obj,
                    required = setOf("kind", "reason"),
                    allowed = setOf("kind", "reason"),
                    typeName = "Evidence.Unknown",
                )
                Evidence.Unknown(
                    reason = EvidenceUnknownReason.fromWire(WireCodec.requireStrictString(obj, "reason")),
                )
            }
            else -> throw IllegalArgumentException("Unknown Evidence kind: $kind")
        }
    }

    private fun validateEvidenceValue(value: JsonElement, allowedStringValues: Set<String>?) {
        if (allowedStringValues == null) return
        val prim = value as? JsonPrimitive
            ?: throw IllegalArgumentException("Expected string enum value in Evidence, got: $value")
        require(prim.isString && prim.content in allowedStringValues) {
            "Invalid Evidence enum value '${prim.content}', expected one of $allowedStringValues"
        }
    }

    private fun encodeEvidence(ev: Evidence): JsonObject = buildJsonObject {
        when (ev) {
            is Evidence.Confirmed -> {
                put("kind", "confirmed")
                put("value", ev.value)
                put("source_ref", ev.sourceRef)
                if (ev.observedAt != null) put("observed_at", ev.observedAt)
            }
            is Evidence.Inferred -> {
                put("kind", "inferred")
                put("value", ev.value)
                put("rule_id", ev.ruleId)
                put("source_refs", buildJsonArray { ev.sourceRefs.forEach { add(JsonPrimitive(it)) } })
            }
            is Evidence.Unknown -> {
                put("kind", "unknown")
                put("reason", ev.reason.wireValue)
            }
        }
    }

    private fun decodeHistoryPoi(obj: JsonObject): HistoryPoi {
        WireCodec.requireKeysInRange(obj, HISTORY_POI_KEYS, HISTORY_POI_KEYS, "HistoryPoi")
        val versions = WireCodec.requireArray(obj, "versions").map { vEl ->
            val vObj = vEl.jsonObject
            WireCodec.requireKeysInRange(vObj, HISTORY_VERSION_KEYS, HISTORY_VERSION_KEYS, "HistoryVersion")
            HistoryVersion(
                kind = HistoryVersionKind.fromWire(WireCodec.requireStrictString(vObj, "kind")),
                contentRef = WireCodec.requireStrictString(vObj, "content_ref"),
                durationMs = WireCodec.requireStrictU32(vObj, "duration_ms"),
            )
        }
        return HistoryPoi(
            poiId = WireCodec.requireStrictString(obj, "poi_id"),
            alongRouteCm = WireCodec.requireStrictU32(obj, "along_route_cm"),
            versions = versions,
        )
    }

    private fun encodeHistoryPoi(poi: HistoryPoi): JsonObject = buildJsonObject {
        put("poi_id", poi.poiId)
        put("along_route_cm", poi.alongRouteCm)
        put(
            "versions",
            buildJsonArray {
                poi.versions.forEach { v ->
                    add(
                        buildJsonObject {
                            put("kind", v.kind.wireValue)
                            put("content_ref", v.contentRef)
                            put("duration_ms", v.durationMs)
                        },
                    )
                }
            },
        )
    }
}
