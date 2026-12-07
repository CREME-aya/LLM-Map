//! `dc_tick` v2 contract. Canonical: docs v1.2 ADR-0008 (decision 2/3/6), 03 §3.1.
//!
//! ```text
//! TickInput  = { now_mono_ms, fix?: Fix, events: [Event] }   // events in at_mono_ms ascending order
//! TickOutput = { horizon?, voice_cmds, ui_cmds, planner_cmds, next_wake_mono_ms: u64 | null, log }
//! ```
//! - `*_mono_ms` (`MonoMs`) are JSON numbers; enum values are snake_case.
//! - `reroute_result` / `search_cancelled` are abolished: one `search_finished` per search.
//! - There is no `timeout` outcome: the watchdog deadline is detected in Rust from
//!   `now_mono_ms` (→ `engine_stuck`); Kotlin only calls `dc_tick` by `next_wake_mono_ms`.
use crate::common::{required_nullable, MonoMs, RouteKey};
use crate::horizon::ManeuverHorizon;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TickInput {
    pub now_mono_ms: MonoMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<Fix>,
    #[serde(default)]
    pub events: Vec<Event>,
}

/// GNSS fix, integers only (docs 04 §3.1, ADR-0008): Kotlin rounds the `Location` doubles
/// once, so everything from here on is deterministic integer arithmetic.
/// - `lat_e7` / `lon_e7` = `Math.round(deg * 1e7)` (WGS84 degrees * 1e7).
/// - `acc_cm` = horizontal accuracy in cm.
/// - `bearing_cdeg` = `Math.round(deg * 100) % 36000` (centidegrees clockwise from north,
///   `0..=35999`; 359.996° rounds to 36000 and wraps to 0). 36000 or more is rejected.
/// - `speed_cm_s` = ground speed in cm/s.
///
/// Out-of-range values are rejected at parse time (→ `E_SCHEMA`), like the schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Fix {
    pub at_mono_ms: MonoMs,
    #[serde(deserialize_with = "lat_e7")]
    pub lat_e7: i32,
    #[serde(deserialize_with = "lon_e7")]
    pub lon_e7: i32,
    pub acc_cm: u32,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "bearing_cdeg"
    )]
    pub bearing_cdeg: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed_cm_s: Option<u32>,
}

/// `|lat_e7| <= 900_000_000`.
pub const LAT_E7_MAX: i32 = 900_000_000;
/// `|lon_e7| <= 1_800_000_000`.
pub const LON_E7_MAX: i32 = 1_800_000_000;
/// Bearings are `0..BEARING_CDEG_FULL` (36000 = 360.00°).
pub const BEARING_CDEG_FULL: u16 = 36_000;

fn ranged_i32<'de, D: serde::Deserializer<'de>>(
    d: D,
    max: i32,
    what: &str,
) -> Result<i32, D::Error> {
    let v = i32::deserialize(d)?;
    if v < -max || v > max {
        return Err(serde::de::Error::custom(format!(
            "{what} out of range: {v}"
        )));
    }
    Ok(v)
}

fn lat_e7<'de, D: serde::Deserializer<'de>>(d: D) -> Result<i32, D::Error> {
    ranged_i32(d, LAT_E7_MAX, "lat_e7")
}

fn lon_e7<'de, D: serde::Deserializer<'de>>(d: D) -> Result<i32, D::Error> {
    ranged_i32(d, LON_E7_MAX, "lon_e7")
}

fn bearing_cdeg<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u16>, D::Error> {
    let v = u16::deserialize(d)?;
    if v >= BEARING_CDEG_FULL {
        return Err(serde::de::Error::custom(format!(
            "bearing_cdeg out of range (0..=35999): {v}"
        )));
    }
    Ok(Some(v))
}

/// `Event = { at_mono_ms } & (kind-specific fields)`.
///
/// Unknown fields are rejected like `additionalProperties: false` in tick.schema.json.
/// serde cannot combine `#[serde(flatten)]` with `deny_unknown_fields`, so `Deserialize`
/// is hand-written: it reads the object once (duplicate keys rejected), takes
/// `at_mono_ms`, and hands the rest to `EventBody`, whose variants each reject unknown
/// fields (`deny_unknown_fields` on the internally tagged enum; field-less kinds are
/// `{}` struct variants because unit variants would silently ignore extra fields).
/// `Serialize` still uses `flatten` (only deserialization has the restriction).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Event {
    pub at_mono_ms: MonoMs,
    #[serde(flatten)]
    pub body: EventBody,
}

impl<'de> Deserialize<'de> for Event {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let mut obj = d.deserialize_map(StrictObject)?;
        let at = obj
            .remove("at_mono_ms")
            .ok_or_else(|| D::Error::missing_field("at_mono_ms"))?;
        let at_mono_ms = MonoMs::deserialize(at).map_err(D::Error::custom)?;
        let body =
            EventBody::deserialize(serde_json::Value::Object(obj)).map_err(D::Error::custom)?;
        Ok(Event { at_mono_ms, body })
    }
}

/// JSON object reader that rejects duplicate keys (derived structs do the same; a plain
/// `serde_json::Map` would keep the last value silently).
struct StrictObject;

impl<'de> serde::de::Visitor<'de> for StrictObject {
    type Value = serde_json::Map<String, serde_json::Value>;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("an event object")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut m: A) -> Result<Self::Value, A::Error> {
        let mut out = serde_json::Map::new();
        while let Some(k) = m.next_key::<String>()? {
            if out.contains_key(&k) {
                return Err(serde::de::Error::custom(format!("duplicate field `{k}`")));
            }
            let v: serde_json::Value = m.next_value()?;
            out.insert(k, v);
        }
        Ok(out)
    }
}

/// Maximum length of an opaque `utterance_token` in Unicode characters (05 §5.1).
pub const UTTERANCE_TOKEN_MAX_LEN: usize = 64;

fn utterance_token<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let s = String::deserialize(d)?;
    let len = s.chars().count();
    if len == 0 || len > UTTERANCE_TOKEN_MAX_LEN {
        return Err(serde::de::Error::custom(format!(
            "utterance_token must be 1..={UTTERANCE_TOKEN_MAX_LEN} chars, got {len}"
        )));
    }
    Ok(s)
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum EventBody {
    // TODO(abi-v1): utterance_id / tier / reason value types are not specified (strings/u8 provisional).
    TtsStarted {
        #[serde(deserialize_with = "utterance_token")]
        token: String,
    },
    TtsDone {
        #[serde(deserialize_with = "utterance_token")]
        token: String,
    },
    TtsStopped {
        #[serde(deserialize_with = "utterance_token")]
        token: String,
    },
    AsrStarted {
        utterance_id: String,
    },
    /// Dictionary matching ("はい" etc.) is done in Rust; only the normalized string comes in.
    /// Raw utterance text is never logged (only text_class + dictionary id).
    AsrResult {
        utterance_id: String,
        text_class: TextClass,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dict_norm: Option<String>,
    },
    AsrFailed {
        utterance_id: String,
    },
    OverrideReady {
        utterance_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        override_id: Option<String>,
        status: OverrideReadyStatus,
        confirm_screen_id: String,
    },
    /// Only taps come from Kotlin as consent; dict "yes" consent is produced inside Rust.
    /// `target_id` = `AvoidOffer.offer_id` (avoid chip) | `override_id` | `confirm_screen_id`
    /// (ADR-0008, 03 §4.2). Re-validated on confirm; never carried over to a replaced offer.
    UserTap {
        target_id: String,
        action: TapAction,
    },
    Thermal {
        status: ThermalStatus,
    },
    LowMemory {},
    InferenceDown {
        reason: String,
    },
    InferenceUp {
        tier: u8,
    },
    AudioFocusLost {},
    AudioFocusGained {},
    CallState {
        active: bool,
    },
    /// The single terminal event: exactly one per started search.
    SearchFinished {
        req_id: String,
        route_key: RouteKey,
        graph_version: String,
        outcome: SearchOutcome,
        /// Reference to the CandidateFacts JSON C++ produced once for this search (Kotlin
        /// keeps the bytes; Rust only collects the refs and hands them back in `rank`).
        /// Renamed from `comparison_ref` (team decision 2026-11-25; docs still say comparison_ref).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        facts_ref: Option<String>,
        /// Avoid-chip search only, optional (docs 2a8a727, 04 §4.3): the `CandidateFacts` C++
        /// builds with the alternative for the current route from the search-start position
        /// to the destination (no new search). Without it no offer is made.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_facts_ref: Option<String>,
        /// Wall time of the Valhalla call (measurement only, never used for decisions).
        engine_ms: u64,
    },
    /// Kotlin re-created the Valhalla actor. Does NOT by itself resume searching
    /// (03 §3.1: the slot is freed only by the real `search_finished`).
    EngineReset {},
    /// User consent for P3 history commentary (05 §6.2, ADR-0008). Default OFF; persists
    /// across route changes.
    HistoryConsent {
        on: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TextClass {
    Dict,
    Natural,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OverrideReadyStatus {
    Ok,
    Timeout,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TapAction {
    Confirm,
    Avoid,
    Undo,
}

/// Android THERMAL_STATUS_* (7 levels; to be confirmed in Gate 0).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ThermalStatus {
    None,
    Light,
    Moderate,
    Severe,
    Critical,
    Emergency,
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchOutcome {
    Ok,
    Cancelled,
    Error,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TickOutput {
    /// Only present when `frame_seq` changed (04 §2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub horizon: Option<ManeuverHorizon>,
    /// Instructions to Kotlin's single TTS queue (05 §5).
    pub voice_cmds: Vec<VoiceCmd>,
    pub ui_cmds: Vec<UiCmd>,
    pub planner_cmds: Vec<PlannerCmd>,
    /// Earliest mono time at which the output may change without new input, including the
    /// search watchdog deadline. Kotlin calls dc_tick by then (earlier is fine).
    /// `null` = nothing to wait for (tick on each Fix only). ADR-0008 decision 3.
    /// Always present on the wire (explicit `null`), so a missing field is rejected.
    #[serde(deserialize_with = "required_nullable")]
    pub next_wake_mono_ms: Option<MonoMs>,
    pub log: Vec<LogEvent>,
}

/// `planner_cmds: start{req_id, priority, distance_class, route_key, graph_version,
/// candidate_id?} | cancel{req_id} | rank{plan_request_id, facts_refs, reason}
/// | commit{req_id, route_key}` (03 §3.1; `rank`, `candidate_id` and `commit` are team
/// decisions 2026-11-25, not in docs yet).
/// `distance_class` is required: for a plan's candidate search, the class the Planner fixed
/// for the plan before searching; for a search outside a plan (reroute / avoid chip), the
/// class fixed at its start from the valid remaining ETA on the current route (`< 1800 s` →
/// short; `>= 1800 s`, unknown or invalidated by off-route → long; team decision 2026-11-25).
/// Tag field name `cmd` is canonical (05 §5.1, ADR-0008).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case", deny_unknown_fields)]
pub enum PlannerCmd {
    Start {
        req_id: String,
        priority: SearchPriority,
        distance_class: DistanceClass,
        route_key: RouteKey,
        graph_version: String,
        /// Which `CandidateRequest` of the current plan to run (`Session::plan_candidates`
        /// output). Absent for searches outside a plan (reroute / avoid chip).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        candidate_id: Option<String>,
        /// Current position for a `reroute` (04 §3.1: Rust decided the vehicle left the
        /// route and hands the fix that confirmed it to Valhalla as the new origin).
        /// Absent for other searches.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fix: Option<Fix>,
    },
    Cancel {
        req_id: String,
    },
    /// Rank the plan's completed candidates now: Kotlin calls `dc_rank` with the
    /// CandidateFacts behind `facts_refs` (the `facts_ref` of every search of this plan that
    /// returned `ok`, in request order; may be empty). After `rank` the plan is over: no
    /// more `start` for it, and its late `search_finished` only frees the slot
    /// (`discarded_late`). Emitted even when `facts_refs` is empty.
    /// Team decision 2026-11-25 (not in docs yet).
    Rank {
        plan_request_id: String,
        facts_refs: Vec<String>,
        reason: RankReason,
    },
    /// Commit the route found by search `req_id`: Kotlin calls `dc_route_commit` with the
    /// route body of that search. Emitted only for a `reroute` / ad-hoc `explicit_plan`
    /// search that returned `ok` with a still valid state (not cancelled / stuck, its
    /// `route_key` equal to the current route). For an avoid-chip search only after
    /// consent (`dc_avoid_offer_eval` put its `AvoidOffer` on the horizon, then
    /// `user_tap{target_id: offer_id, action: avoid}` arrived before the deadline with the
    /// offer's `route_key` still current; 03 §3.1 / 04 §4.3). Never for a plan's candidate
    /// (→ `rank`).
    /// `route_key` is the current route's key *when the search started* (not the new
    /// route's); `dc_route_commit` re-checks it against the current route and returns
    /// `E_STALE` without replacing anything when the route changed meanwhile.
    /// Team decision 2026-11-25 (not in docs yet).
    ///
    /// Avoid chip "戻して" (03 §3.1; team decision 2026-11-26): the consent `commit` carries
    /// `undo_req_id` (provisional `undo-<avoid search req_id>`). Kotlin, when it commits
    /// that avoid route, keeps the route body that was current until then for 5 s under
    /// `undo_req_id`. An undo within 5 s of consent is `commit{req_id: undo_req_id,
    /// route_key: <the current (avoid) route's key>}` without `undo_req_id`; Kotlin sets
    /// the held body's `route_revision` back to "0" and passes it to `dc_route_commit`
    /// (Rust assigns current + 1; docs 0aaeee6).
    Commit {
        req_id: String,
        route_key: RouteKey,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        undo_req_id: Option<String>,
    },
    /// Withdraw the consent `commit{req_id}` before its route was loaded (docs 836a370,
    /// 03 §3.1 draft): "戻して" within 5 s of consent that arrives before the avoid route's
    /// `dc_route_commit`. Kotlin drops the avoid route body it holds for `req_id`; Rust no
    /// longer waits for it (`dc_route_commit` with that `req_id` → `E_STALE`). The actor
    /// is serial, so whichever comes first decides: the route commit first → a normal undo
    /// later; the undo first → this cancel.
    CancelCommit {
        req_id: String,
    },
    /// An avoid-chip search returned a usable `ok` with both refs (03 §3.1, docs 2a8a727):
    /// Kotlin calls `dc_avoid_offer_eval {req_id, now_mono_ms, alt_facts, base_facts}` with
    /// the `CandidateFacts` behind `facts_ref` (the alternative) and `base_facts_ref` (the
    /// current route from the search-start position). Not emitted without both refs.
    EvaluateOffer {
        req_id: String,
        facts_ref: String,
        base_facts_ref: String,
    },
}

/// Why `rank` was emitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RankReason {
    /// Every candidate search of the plan has returned.
    AllDone,
    /// The comparison budget (03 §3.1 item 3: short 3 s / long 8 s from the plan start)
    /// passed first: remaining queued candidates are dropped, a running one is cancelled.
    BudgetExpired,
}

/// Single priority queue order (03 §3.1 table, §4.2; team decision 2026-11-24 for the JSON names).
/// Highest first: `reroute` (逸脱再探索) > `explicit_plan` (明示計画) > `override`
/// (L3 音声上書き探索) > `avoid_chip` (回避チップ) > `comparison` (比較探索).
/// `Ord` follows the same order (higher wins); variant order below is therefore lowest → highest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchPriority {
    Comparison,
    AvoidChip,
    Override,
    ExplicitPlan,
    Reroute,
}

/// Distance class fixed by the Planner *before* searching (team decision 2026-11-24).
/// It selects the comparison budget (03 §3.1 item 3, 07 §1: short 3 s / long 8 s, counted
/// from the plan start) and the native watchdog limit (03 §3.1, 07 §1: short 5 s /
/// long 10 s, counted from each native call's start). Fixed for all candidate searches of
/// the same plan_request.
/// Outside a plan (reroute / avoid chip) it is fixed at each search start from the valid
/// remaining ETA on the current route and selects only the watchdog limit (team decision
/// 2026-11-25).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DistanceClass {
    Short,
    Long,
}

impl DistanceClass {
    /// Pre-search ETA estimate threshold: `< 1800 s` (30 min) → short.
    pub const SHORT_ETA_LIMIT_S: u64 = 1800;

    /// `eta_estimate_s < 1800` → short; `>= 1800` or no estimate → long.
    pub fn from_eta_estimate_s(eta_estimate_s: Option<u64>) -> Self {
        match eta_estimate_s {
            Some(s) if s < Self::SHORT_ETA_LIMIT_S => Self::Short,
            _ => Self::Long,
        }
    }
}

/// Minimal UI catalogue: only what docs v1.2 names. Drawing state that already lives in
/// `ManeuverHorizon` (3-ahead cards, `HorizonEntry.avoid_offer` chip, "経路を確認中" =
/// `horizon.status` off_route / rerouting) is NOT repeated here: the horizon is the single
/// source (04 §1, ADR-0005), returned as `TickOutput.horizon`. The former
/// `show_checking_route` is abolished (ADR-0008).
/// Tag field name `ui` is canonical (05 §5.1, ADR-0008); see core-rust/README.md for the items
/// docs do not define yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "ui", rename_all = "snake_case", deny_unknown_fields)]
pub enum UiCmd {
    /// Present a validated override on the confirm screen Kotlin opened (05 §3.2: only
    /// while `route_key` matches and that screen is still valid; ADR-0007: confirmation
    /// itself only comes from dict `yes` or `user_tap`). `expires_at_mono_ms` is the
    /// `Applied.expires_at_mono_ms` of dc_validate_override (03 §4.2 item 4: ≤ 30 s).
    ShowConfirm {
        confirm_screen_id: String,
        override_id: String,
        expires_at_mono_ms: MonoMs,
    },
    /// Remove a shown offer / confirmation at once. `target_id` uses the `user_tap`
    /// namespace: `AvoidOffer.offer_id` | `override_id` | `confirm_screen_id` (ADR-0008).
    Dismiss {
        target_id: String,
        reason: DismissReason,
    },
    /// Save a history commentary POI to the "save for later" list (05 §6.2, ADR-0008).
    SaveForLater {
        poi_id: String,
        reason: SaveForLaterReason,
    },
}

/// Why a history commentary POI was saved for later (05 §6.2, ADR-0008).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SaveForLaterReason {
    /// P3 history commentary stopped by P0 / P1 interruption.
    Interrupted,
    /// User requested L3 `BMK` ("あとで詳しく").
    Bmk,
}

/// Why a shown item is removed; only the cases docs v1.2 name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DismissReason {
    /// Deadline / expiry passed (04 §4.3 item 3 "締切経過後は即座に消す", 05 §3.2 期限切れ).
    Expired,
    /// Cancelled (05 §3.2 取消, 03 §4.1 `CXL`).
    Cancelled,
    /// The route changed meanwhile (05 §3.2 経路更新後, Gate 4/7 "承認直前に逸脱").
    RouteChanged,
    /// Replaced by a newer proposal; consent never carries over (ADR-0007 decision 7).
    Superseded,
}

/// Fixed-template parameter value (05 §5.1): either a signed integer (e.g. `distance_m`,
/// `delta_eta_s`) or a schema-defined snake_case enum string (e.g. `arrow`, `then_arrow`,
/// `reason`, `target_kind`). Raw display text is forbidden.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum VoiceParamValue {
    Int(i64),
    Enum(String),
}

impl VoiceParamValue {
    pub fn int(v: i64) -> Self {
        Self::Int(v)
    }

    pub fn enum_str(s: impl Into<String>) -> Self {
        Self::Enum(s.into())
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(v) => Some(*v),
            Self::Enum(_) => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Int(_) => None,
            Self::Enum(s) => Some(s.as_str()),
        }
    }
}

impl From<i64> for VoiceParamValue {
    fn from(v: i64) -> Self {
        Self::Int(v)
    }
}

impl From<i32> for VoiceParamValue {
    fn from(v: i32) -> Self {
        Self::Int(i64::from(v))
    }
}

impl From<u32> for VoiceParamValue {
    fn from(v: u32) -> Self {
        Self::Int(i64::from(v))
    }
}

/// Matches schema pattern `^[a-z][a-z0-9_]*$`.
fn is_snake_case_enum(s: &str) -> bool {
    let mut bytes = s.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_lowercase()
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

impl<'de> Deserialize<'de> for VoiceParamValue {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = VoiceParamValue;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a signed integer or snake_case enum string")
            }

            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(VoiceParamValue::Int(v))
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                i64::try_from(v)
                    .map(VoiceParamValue::Int)
                    .map_err(|_| E::custom(format!("integer out of i64 range: {v}")))
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                if !is_snake_case_enum(v) {
                    return Err(E::custom(format!(
                        "voice param string must be snake_case enum (`^[a-z][a-z0-9_]*$`), got `{v}`"
                    )));
                }
                Ok(VoiceParamValue::Enum(v.to_owned()))
            }

            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                if !is_snake_case_enum(&v) {
                    return Err(E::custom(format!(
                        "voice param string must be snake_case enum (`^[a-z][a-z0-9_]*$`), got `{v}`"
                    )));
                }
                Ok(VoiceParamValue::Enum(v))
            }
        }
        d.deserialize_any(Visitor)
    }
}

/// Voice command for Kotlin's single TTS queue (05 §5, 05 §5.1, 05 §6.2, ADR-0008). Raw text never
/// crosses the boundary: `speak` carries either `(template_id, params)` for fixed templates
/// or `content_ref` for P3 history pack entries (`priority: p3` only, enforced at both the
/// Rust type level and JSON schema / serde level).
/// Tag field name `voice` is canonical (05 §5.1, ADR-0008).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceCmd {
    /// Start a fixed-template utterance (`template_id` + integer / snake_case enum `params`,
    /// any priority). Kotlin reports `tts_started` / `tts_done` / `tts_stopped` with the same
    /// `token`; callbacks of older generations are ignored (05 §5).
    Speak {
        token: String,
        priority: VoicePriority,
        template_id: String,
        /// Signed integers or snake_case enum strings only (05 §5.1). Sorted keys: deterministic.
        params: std::collections::BTreeMap<String, VoiceParamValue>,
    },
    /// Start a P3 history commentary utterance referencing Kotlin's history pack (05 §6.2).
    /// Wire format: `{"voice":"speak","token":...,"priority":"p3","content_ref":...}`.
    SpeakContent { token: String, content_ref: String },
    /// Silence the utterance now (P3 on P0/P1 / call / off-route / stop operation, 05 §5).
    /// Kotlin must not wait for `onStop` before the next P1 (05 §5 TTS safety rule).
    Stop { token: String },
}

impl VoiceCmd {
    pub fn token(&self) -> &str {
        match self {
            Self::Speak { token, .. } | Self::SpeakContent { token, .. } | Self::Stop { token } => {
                token
            }
        }
    }

    pub fn priority(&self) -> Option<VoicePriority> {
        match self {
            Self::Speak { priority, .. } => Some(*priority),
            Self::SpeakContent { .. } => Some(VoicePriority::P3),
            Self::Stop { .. } => None,
        }
    }
}

impl Serialize for VoiceCmd {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        match self {
            Self::Speak {
                token,
                priority,
                template_id,
                params,
            } => {
                let mut m = s.serialize_map(Some(5))?;
                m.serialize_entry("voice", "speak")?;
                m.serialize_entry("token", token)?;
                m.serialize_entry("priority", priority)?;
                m.serialize_entry("template_id", template_id)?;
                m.serialize_entry("params", params)?;
                m.end()
            }
            Self::SpeakContent { token, content_ref } => {
                let mut m = s.serialize_map(Some(4))?;
                m.serialize_entry("voice", "speak")?;
                m.serialize_entry("token", token)?;
                m.serialize_entry("priority", &VoicePriority::P3)?;
                m.serialize_entry("content_ref", content_ref)?;
                m.end()
            }
            Self::Stop { token } => {
                let mut m = s.serialize_map(Some(2))?;
                m.serialize_entry("voice", "stop")?;
                m.serialize_entry("token", token)?;
                m.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for VoiceCmd {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct SpeakTemplateWire {
            #[serde(deserialize_with = "utterance_token")]
            token: String,
            priority: VoicePriority,
            template_id: String,
            params: std::collections::BTreeMap<String, VoiceParamValue>,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct SpeakContentWire {
            #[serde(deserialize_with = "utterance_token")]
            token: String,
            priority: VoicePriority,
            content_ref: String,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct StopWire {
            #[serde(deserialize_with = "utterance_token")]
            token: String,
        }

        let mut obj = d.deserialize_map(StrictObject)?;
        let voice_val = obj
            .remove("voice")
            .ok_or_else(|| D::Error::missing_field("voice"))?;
        let voice = String::deserialize(voice_val).map_err(D::Error::custom)?;
        match voice.as_str() {
            "stop" => {
                let w = StopWire::deserialize(serde_json::Value::Object(obj))
                    .map_err(D::Error::custom)?;
                Ok(Self::Stop { token: w.token })
            }
            "speak" => {
                let has_content = obj.contains_key("content_ref");
                let has_template = obj.contains_key("template_id") || obj.contains_key("params");
                match (has_content, has_template) {
                    (true, true) => Err(D::Error::custom(
                        "speak must carry either (template_id, params) or content_ref, not both",
                    )),
                    (true, false) => {
                        let w = SpeakContentWire::deserialize(serde_json::Value::Object(obj))
                            .map_err(D::Error::custom)?;
                        if w.priority != VoicePriority::P3 {
                            return Err(D::Error::custom(
                                "speak with content_ref is only allowed for priority p3",
                            ));
                        }
                        Ok(Self::SpeakContent {
                            token: w.token,
                            content_ref: w.content_ref,
                        })
                    }
                    (false, _) => {
                        let w = SpeakTemplateWire::deserialize(serde_json::Value::Object(obj))
                            .map_err(D::Error::custom)?;
                        Ok(Self::Speak {
                            token: w.token,
                            priority: w.priority,
                            template_id: w.template_id,
                            params: w.params,
                        })
                    }
                }
            }
            other => Err(D::Error::custom(format!("unknown voice command `{other}`"))),
        }
    }
}

/// `P0 > P1 > P2 > P3` (05 §5). `Ord` follows it (higher wins); variant order below is
/// therefore lowest → highest. JSON names are snake_case `p0`..`p3`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoicePriority {
    /// 長距離同意済みの歴史・地名解説.
    P3,
    /// 許可済み音声コマンド応答・回避提案予告.
    P2,
    /// 右左折・分岐・再探索案内 (ManeuverHorizon 連動).
    P1,
    /// 案内継続に必要な緊急状態・危険注意.
    P0,
}

/// Structured, privacy-safe log (no raw utterance text).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogEvent {
    pub at_mono_ms: MonoMs,
    pub what: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub req_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub detail: Option<String>,
}
