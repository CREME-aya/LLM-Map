//! `ManeuverHorizon` v1 (docs 04 §2), the single source for UI and voice.
//! Mirrors `schema/maneuver-horizon.schema.json`; `Maneuver` is also what
//! `schema/route-bundle.schema.json` carries per leg (`$ref`, no separate type).
use crate::common::{MonoMs, RouteKey};
use serde::{Deserialize, Deserializer, Serialize};

/// `ManeuverId = { route_key, leg_index, ordinal }`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManeuverId {
    pub route_key: RouteKey,
    pub leg_index: u32,
    pub ordinal: u32,
}

/// `RouteAnchor = { leg_index, leg_shape_index, along_route_cm: u32 }` (04 §2: u32 cm,
/// about 42,900 km at most). `along_route_cm` is counted from the route start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteAnchor {
    pub leg_index: u32,
    pub leg_shape_index: u32,
    pub along_route_cm: u32,
}

/// `Arrow` (04 §2). Unit variants are bare strings; `roundabout` is
/// `{"roundabout": {"exit_number"?: u8}}` (serde's external tagging = the schema's oneOf).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Arrow {
    Left,
    Right,
    SlightLeft,
    SlightRight,
    SharpLeft,
    SharpRight,
    UTurnLeft,
    UTurnRight,
    KeepLeft,
    KeepRight,
    ForkLeft,
    ForkRight,
    MergeLeft,
    MergeRight,
    Merge,
    ExitLeft,
    ExitRight,
    Exit,
    Roundabout {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_number: Option<u8>,
    },
    FerryBoard,
    FerryLeave,
    StraightDecision,
    Arrive,
    Generic,
}

impl Arrow {
    /// Canonical snake_case enum name used in JSON and `VoiceCmd::Speak.params` (04 §2, 05 §5.1).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::SlightLeft => "slight_left",
            Self::SlightRight => "slight_right",
            Self::SharpLeft => "sharp_left",
            Self::SharpRight => "sharp_right",
            Self::UTurnLeft => "u_turn_left",
            Self::UTurnRight => "u_turn_right",
            Self::KeepLeft => "keep_left",
            Self::KeepRight => "keep_right",
            Self::ForkLeft => "fork_left",
            Self::ForkRight => "fork_right",
            Self::MergeLeft => "merge_left",
            Self::MergeRight => "merge_right",
            Self::Merge => "merge",
            Self::ExitLeft => "exit_left",
            Self::ExitRight => "exit_right",
            Self::Exit => "exit",
            Self::Roundabout { .. } => "roundabout",
            Self::FerryBoard => "ferry_board",
            Self::FerryLeave => "ferry_leave",
            Self::StraightDecision => "straight_decision",
            Self::Arrive => "arrive",
            Self::Generic => "generic",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    Confirmed,
    Inferred,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownReason {
    Missing,
    Conflict,
    DirectionUnclear,
    VersionMismatch,
}

/// `Crossing` (04 §2): `not_applicable | across_oncoming | no_crossing`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Crossing {
    NotApplicable,
    AcrossOncoming,
    NoCrossing,
}

/// `Signal` (04 §2): `present | absent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Signal {
    Present,
    Absent,
}

/// `Protection` (04 §2): `protected | unprotected`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protection {
    Protected,
    Unprotected,
}

/// `Evidence<T>` (04 §2) in the flattened form of common.schema.json, tagged by `kind`:
/// - `confirmed { value: T, source_ref, observed_at? }`
/// - `inferred  { value: T, rule_id, source_refs[] }`
/// - `unknown   { reason }`
///
/// Each kind takes exactly its own fields (others — including explicit `null` — are rejected).
/// Defaults to `T = serde_json::Value` for unconstrained `common.schema.json#/$defs/Evidence`
/// uses (`CandidateFacts`, width fields); typed uses (e.g. `Evidence<Crossing>`) enforce the
/// value enum at deserialization time.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Evidence<T = serde_json::Value> {
    pub kind: EvidenceKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_refs: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<UnknownReason>,
}

fn some_json<'de, D: Deserializer<'de>>(d: D) -> Result<Option<serde_json::Value>, D::Error> {
    serde_json::Value::deserialize(d).map(Some)
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Evidence<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            kind: EvidenceKind,
            #[serde(default, deserialize_with = "some_json")]
            value: Option<serde_json::Value>,
            #[serde(default, deserialize_with = "some_json")]
            source_ref: Option<serde_json::Value>,
            #[serde(default, deserialize_with = "some_json")]
            observed_at: Option<serde_json::Value>,
            #[serde(default, deserialize_with = "some_json")]
            rule_id: Option<serde_json::Value>,
            #[serde(default, deserialize_with = "some_json")]
            source_refs: Option<serde_json::Value>,
            #[serde(default, deserialize_with = "some_json")]
            reason: Option<serde_json::Value>,
        }
        let r = Raw::deserialize(d)?;
        let has_value = r.value.is_some();
        let confirmed_fields = r.source_ref.is_some() || r.observed_at.is_some();
        let inferred_fields = r.rule_id.is_some() || r.source_refs.is_some();
        match r.kind {
            EvidenceKind::Confirmed => {
                if !has_value || r.source_ref.is_none() || inferred_fields || r.reason.is_some() {
                    return Err(D::Error::custom(
                        "Evidence: confirmed needs {value, source_ref, observed_at?} only",
                    ));
                }
                let value = T::deserialize(r.value.unwrap()).map_err(D::Error::custom)?;
                let source_ref =
                    String::deserialize(r.source_ref.unwrap()).map_err(D::Error::custom)?;
                Ok(Evidence {
                    kind: EvidenceKind::Confirmed,
                    value: Some(value),
                    source_ref: Some(source_ref),
                    observed_at: r.observed_at,
                    rule_id: None,
                    source_refs: None,
                    reason: None,
                })
            }
            EvidenceKind::Inferred => {
                if !has_value
                    || r.rule_id.is_none()
                    || r.source_refs.is_none()
                    || confirmed_fields
                    || r.reason.is_some()
                {
                    return Err(D::Error::custom(
                        "Evidence: inferred needs {value, rule_id, source_refs} only",
                    ));
                }
                let value = T::deserialize(r.value.unwrap()).map_err(D::Error::custom)?;
                let rule_id = String::deserialize(r.rule_id.unwrap()).map_err(D::Error::custom)?;
                let source_refs =
                    Vec::<String>::deserialize(r.source_refs.unwrap()).map_err(D::Error::custom)?;
                Ok(Evidence {
                    kind: EvidenceKind::Inferred,
                    value: Some(value),
                    source_ref: None,
                    observed_at: None,
                    rule_id: Some(rule_id),
                    source_refs: Some(source_refs),
                    reason: None,
                })
            }
            EvidenceKind::Unknown => {
                if r.reason.is_none() || has_value || confirmed_fields || inferred_fields {
                    return Err(D::Error::custom(
                        "Evidence: unknown needs {reason} only (no value or other fields)",
                    ));
                }
                let reason =
                    UnknownReason::deserialize(r.reason.unwrap()).map_err(D::Error::custom)?;
                Ok(Evidence {
                    kind: EvidenceKind::Unknown,
                    value: None,
                    source_ref: None,
                    observed_at: None,
                    rule_id: None,
                    source_refs: None,
                    reason: Some(reason),
                })
            }
        }
    }
}

/// `Maneuver` (04 §2). Normalized by C++ (04 §2.1); Rust only orders and selects them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Maneuver {
    pub id: ManeuverId,
    pub anchor: RouteAnchor,
    pub arrow: Arrow,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub junction_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub road_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_ref: Option<String>,
    pub side_of_traffic: SideOfTraffic,
    pub crossing: Evidence<Crossing>,
    pub approach_signal: Evidence<Signal>,
    pub right_turn_protection: Evidence<Protection>,
    pub approach_width_mm: Evidence,
    pub departure_width_mm: Evidence,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roundabout_leave_anchor: Option<RouteAnchor>,
    /// TODO(schema-v1): Flag enum not defined.
    pub advisory_flags: Vec<String>,
}

/// Japan only: `left` (04 §2 `side_of_traffic: left`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SideOfTraffic {
    Left,
}

/// Avoid chip attached to a `HorizonEntry` (04 §2). No display text: Kotlin builds the
/// text from `summary.template_id` + numbers, shared by screen and voice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AvoidOffer {
    /// What `user_tap.target_id` points at for an avoid chip (same treatment as
    /// `alt_route_id` / `override_id`: an opaque String).
    pub offer_id: String,
    pub alt_route_id: String,
    pub delta_eta_ms: i64,
    pub decision_deadline_monotonic_ms: MonoMs,
    pub summary: AvoidSummary,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AvoidSummary {
    pub template_id: String,
    pub delta_eta_ms: i64,
    pub avoided: Avoided,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Avoided {
    pub unprotected_right: u8,
    pub narrow_m: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EtaRange {
    pub earliest: u32,
    pub typical: u32,
    pub latest: u32,
}

/// `HorizonEntry` (04 §2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HorizonEntry {
    pub maneuver: Maneuver,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<ManeuverId>,
    /// First entry: on-route distance from the vehicle (m).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_vehicle_m: Option<u32>,
    /// Second / third entry: distance from the previous maneuver (m).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seg_from_prev_m: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eta_range_ms: Option<EtaRange>,
    pub action_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avoid_offer: Option<AvoidOffer>,
}

/// `status: tracking | uncertain | off_route | rerouting | finished` (04 §2 / §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HorizonStatus {
    Tracking,
    Uncertain,
    OffRoute,
    Rerouting,
    Finished,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComplexWindow {
    pub start_monotonic_ms: MonoMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_monotonic_ms: Option<MonoMs>,
}

/// Junction class derived from a `Maneuver`'s Evidence by drive-core (`junction::classify`;
/// team decision 2026-11-26: no kind field on `Maneuver`). Names follow
/// `CandidateFacts.counts` (snake_case in JSON).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JunctionClass {
    RightUnprotected,
    RightSignalUnknownProtection,
    RightSignalUnknown,
    RightProtected,
    RightEntry,
    Merge,
    Narrow,
}

impl JunctionClass {
    /// The JSON / `CandidateFacts.counts` name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RightUnprotected => "right_unprotected",
            Self::RightSignalUnknownProtection => "right_signal_unknown_protection",
            Self::RightSignalUnknown => "right_signal_unknown",
            Self::RightProtected => "right_protected",
            Self::RightEntry => "right_entry",
            Self::Merge => "merge",
            Self::Narrow => "narrow",
        }
    }

    /// One of the classes that cross oncoming traffic (`right_*`).
    pub fn crosses_oncoming(self) -> bool {
        !matches!(self, Self::Merge | Self::Narrow)
    }
}

/// `JunctionRef` (target of `jp=next`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JunctionRef {
    #[serde(rename = "ref")]
    pub ref_: String,
    pub maneuver_id: ManeuverId,
    pub kind: JunctionClass,
    pub deadline_mono_ms: MonoMs,
}

/// `PassedRef` (target of `jp=last`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PassedRef {
    #[serde(rename = "ref")]
    pub ref_: String,
    pub maneuver_id: ManeuverId,
    pub passed_at_mono_ms: MonoMs,
    pub passed_along_cm: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Refs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<JunctionRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<PassedRef>,
}

/// Maximum number of `upcoming` entries (04 §2 `[HorizonEntry; 0..3]`).
pub const UPCOMING_MAX: usize = 3;

/// `ManeuverHorizon` v1 (04 §2). Returned as `TickOutput.horizon` only when `frame_seq`
/// changed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManeuverHorizon {
    /// Always 1.
    #[serde(deserialize_with = "schema_version_1")]
    pub schema_version: u8,
    pub route_key: RouteKey,
    pub frame_seq: u64,
    pub sampled_at_monotonic_ms: MonoMs,
    pub valid_until_monotonic_ms: MonoMs,
    pub status: HorizonStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_progress_cm: Option<u32>,
    #[serde(deserialize_with = "upcoming_max_3")]
    pub upcoming: Vec<HorizonEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_p1_deadline_monotonic_ms: Option<MonoMs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_complex_window: Option<ComplexWindow>,
    pub refs: Refs,
}

fn schema_version_1<'de, D: Deserializer<'de>>(d: D) -> Result<u8, D::Error> {
    match u8::deserialize(d)? {
        1 => Ok(1),
        v => Err(serde::de::Error::custom(format!("schema_version {v} != 1"))),
    }
}

fn upcoming_max_3<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<HorizonEntry>, D::Error> {
    let v = Vec::<HorizonEntry>::deserialize(d)?;
    if v.len() > UPCOMING_MAX {
        return Err(serde::de::Error::custom(format!(
            "upcoming has {} entries (max {UPCOMING_MAX})",
            v.len()
        )));
    }
    Ok(v)
}
