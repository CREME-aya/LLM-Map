//! dc_validate_override request/response, IntentContract, and the expanded PersonalRoutingOverride.
use crate::common::{non_empty_string, MonoMs, RouteKey, U64Str};
use crate::rank::{
    L2_PENALTY_PERMILLE_MAX, L2_PENALTY_PERMILLE_MIN, MAX_DETOUR_RATIO_PERMILLE_MAX,
    MAX_DETOUR_RATIO_PERMILLE_MIN,
};
use serde::{Deserialize, Deserializer, Serialize};

fn l2_penalty_permille<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    let v = u64::deserialize(d)?;
    if !(L2_PENALTY_PERMILLE_MIN..=L2_PENALTY_PERMILLE_MAX).contains(&v) {
        return Err(serde::de::Error::custom(format!(
            "penalty_permille must be in {L2_PENALTY_PERMILLE_MIN}..={L2_PENALTY_PERMILLE_MAX}, got {v}"
        )));
    }
    Ok(v)
}

fn required_opt_detour_ratio_permille<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<u64>, D::Error> {
    match Option::<u64>::deserialize(d)? {
        None => Ok(None),
        Some(v) if (MAX_DETOUR_RATIO_PERMILLE_MIN..=MAX_DETOUR_RATIO_PERMILLE_MAX).contains(&v) => {
            Ok(Some(v))
        }
        Some(v) => Err(serde::de::Error::custom(format!(
            "max_detour_ratio_permille must be in {MAX_DETOUR_RATIO_PERMILLE_MIN}..={MAX_DETOUR_RATIO_PERMILLE_MAX}, got {v}"
        ))),
    }
}

/// Request of dc_validate_override (docs v1.2 02 §2.1 / 03 §4.2:
/// `{code_line, contract, utterance_id, utterance_mono_ms, ref_frame_seq, pending_offer_id?}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValidateOverrideRequest {
    pub code_line: String,
    pub contract: IntentContract,
    /// Required: same id as `asr_started` / `asr_result` (Gate 4 latency matching).
    pub utterance_id: String,
    pub utterance_mono_ms: MonoMs,
    /// `ManeuverHorizon.frame_seq` the refs were read from. JSON number, not U64Str
    /// (04 §2; team agreement 2026-11-24: frame_seq stays numeric).
    pub ref_frame_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_offer_id: Option<String>,
}

/// L2 `profile_weights` snapshot passed inside [`IntentContract`] (03 §4.2 / §5).
/// Ranges match `schema/intent-contract.schema.json` and 03 §5 DDL CHECK constraints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntentProfile {
    #[serde(deserialize_with = "l2_penalty_permille")]
    pub right_turn_penalty_permille: u64,
    #[serde(deserialize_with = "l2_penalty_permille")]
    pub narrow_road_penalty_permille: u64,
    #[serde(deserialize_with = "l2_penalty_permille")]
    pub merge_penalty_permille: u64,
    #[serde(deserialize_with = "required_opt_detour_ratio_permille")]
    pub max_detour_ratio_permille: Option<u64>,
}

impl Default for IntentProfile {
    fn default() -> Self {
        Self {
            right_turn_penalty_permille: 1_000,
            narrow_road_penalty_permille: 1_000,
            merge_penalty_permille: 1_000,
            max_detour_ratio_permille: None,
        }
    }
}

/// Mirror of `schema/intent-contract.schema.json` (03 §4.2).
///
/// Kotlin passes only what Kotlin owns (SQLite L2 `profile` and observed `route_key`).
/// Driving state, active L3 weights, and active detour are owned by the Rust session and
/// forbidden on the wire. `through_ref` is excluded in Phase 1 (`deny_unknown_fields` → `E_SCHEMA`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntentContract {
    pub schema_version: SchemaV1,
    #[serde(deserialize_with = "non_empty_string")]
    pub intent_contract_id: String,
    pub route_key: RouteKey,
    pub profile: IntentProfile,
}

/// Rejection reasons (03 §4.2, 7 kinds). Fixed uppercase strings as written in the docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RejectCode {
    Syntax,
    UnknownRef,
    StaleRevision,
    Expired,
    ForbiddenWhileDriving,
    NoEffect,
    NoPendingTarget,
}

/// `Applied | Rejected` are type names; JSON carries the discriminator
/// `"result": "applied" | "rejected"` (ADR-0008 decision 1, 02 §2.1).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)] // boundary DTO, built once per call
pub enum ValidateOverrideResult {
    Applied {
        override_id: String,
        #[serde(rename = "override")]
        override_: PersonalRoutingOverride,
        #[serde(skip_serializing_if = "Option::is_none")]
        review_proposal: Option<serde_json::Value>,
        route_key: RouteKey,
        expires_at_mono_ms: MonoMs,
    },
    Rejected {
        code: RejectCode,
    },
    /// `CXL` taken as "戻して" of an avoid switch confirmed within 5 s (03 §3.1):
    /// `commit{req_id, route_key: current}` comes with the next `dc_tick` (`req_id` =
    /// `undo-<req_id>`). Before the avoid route was loaded: `cancel_commit{req_id}` instead,
    /// `req_id` = the consent commit's (docs 836a370).
    /// TODO(abi-v1): shape provisional (team decision 2026-11-26 did not name it).
    Undone {
        req_id: String,
    },
    /// L3 `BMK` ("あとで詳しく", 03 §4.1, 05 §6.2): `save_for_later{poi_id, reason: bmk}`
    /// comes with the next `dc_tick`.
    /// TODO(abi-v1): shape provisional (docs do not name the `ValidateOverrideResult` variant).
    Bookmarked {
        poi_id: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Low,
    Normal,
    High,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Detour {
    Standard,
    Tight,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Weights {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub crossing_right: Option<Level>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub narrow_road: Option<Level>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub merge: Option<Level>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JunctionPreference {
    #[serde(rename = "ref")]
    pub ref_: String,
    pub mode: JunctionMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JunctionMode {
    AvoidIfPractical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverrideAction {
    SuggestRoutePreference,
}

/// Mirror of schema/personal-routing-override.schema.json.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonalRoutingOverride {
    pub schema_version: SchemaV1,
    pub intent_contract_id: String,
    pub plan_request_id: String,
    pub trip_revision: U64Str,
    pub action: OverrideAction,
    pub weights: Weights,
    pub junction_preferences: Vec<JunctionPreference>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub through_ref: Option<String>,
    pub detour: Detour,
    pub expires_at_mono_ms: MonoMs,
}

/// `schema_version: 1` (const). Deserialization fails on any other value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SchemaV1;

impl Serialize for SchemaV1 {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u8(1)
    }
}

impl<'de> Deserialize<'de> for SchemaV1 {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match u8::deserialize(d)? {
            1 => Ok(SchemaV1),
            v => Err(serde::de::Error::custom(format!("schema_version {v} != 1"))),
        }
    }
}
