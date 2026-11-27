//! Mirror of `schema/exchange.schema.json` (`exchange-v1`, docs 06 §4.2, PR #22).
//!
//! Serverless exchange payloads shared between Android (`dc_exchange_validate`) and Web (Zod):
//! - `IntentPreset` (`kind: "intent_preset"`)
//! - `TripPlan` (`kind: "trip_plan"`)
//! - `DriveDiary` (`kind: "drive_diary"`)
//!
//! Structural / single-field bounds are checked on deserialization to match JSON Schema;
//! cross-field and cross-segment rules (`hard_soft` keys ⊆ `chips`, total track points
//! <= 20,000, non-decreasing `t_offset_s` across all segments) are enforced by
//! `drive_core::exchange::validate`.

use crate::common::U64Str;
use crate::override_types::{Detour, SchemaV1};
use crate::tick::{LAT_E7_MAX, LON_E7_MAX};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeMap;

/// Provisional limits from docs 06 §4.2 (PR #22).
pub const PRESET_NAME_MAX_CHARS: usize = 40;
pub const PLACE_NAME_MAX_CHARS: usize = 60;
pub const CHIPS_MAX: usize = 8;
pub const VIAS_MAX: usize = 5;
pub const HISTORY_MAX: usize = 200;
pub const TRACK_POINTS_MAX: usize = 20_000;
/// Same range as `profile_weights.*_penalty_permille` (03 §5).
pub const WEIGHT_PERMILLE_MIN: u32 = 250;
pub const WEIGHT_PERMILLE_MAX: u32 = 4_000;

/// Root `exchange-v1` document discriminated by `kind` (`oneOf` in `exchange.schema.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExchangeDocument {
    IntentPreset(IntentPreset),
    TripPlan(TripPlan),
    DriveDiary(DriveDiary),
}

impl ExchangeDocument {
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::IntentPreset(_) => "intent_preset",
            Self::TripPlan(_) => "trip_plan",
            Self::DriveDiary(_) => "drive_diary",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HardSoft {
    Hard,
    Soft,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryMode {
    Off,
    On,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryOutcome {
    Completed,
    Interrupted,
    Saved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WeightsPermille {
    #[serde(deserialize_with = "weight_permille")]
    pub right_turn: u32,
    #[serde(deserialize_with = "weight_permille")]
    pub narrow_road: u32,
    #[serde(deserialize_with = "weight_permille")]
    pub merge: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntentPreset {
    pub schema_version: SchemaV1,
    #[serde(deserialize_with = "non_empty_string")]
    pub preset_id: String,
    #[serde(deserialize_with = "preset_name")]
    pub name: String,
    #[serde(deserialize_with = "chips_vec")]
    pub chips: Vec<String>,
    #[serde(deserialize_with = "hard_soft_map")]
    pub hard_soft: BTreeMap<String, HardSoft>,
    pub detour: Detour,
    pub weights_permille: WeightsPermille,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Place {
    #[serde(deserialize_with = "lat_e7")]
    pub lat_e7: i32,
    #[serde(deserialize_with = "lon_e7")]
    pub lon_e7: i32,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "opt_place_name"
    )]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vehicle_entry_id: Option<U64Str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TripPlan {
    pub schema_version: SchemaV1,
    pub origin: Place,
    #[serde(deserialize_with = "vias_vec")]
    pub vias: Vec<Place>,
    pub destination: Place,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "opt_non_empty_string"
    )]
    pub preset_ref: Option<String>,
    pub history_mode: HistoryMode,
}

/// One track sample serialized as `[lat_e7, lon_e7, t_offset_s | null]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackPoint {
    pub lat_e7: i32,
    pub lon_e7: i32,
    pub t_offset_s: Option<u32>,
}

impl Serialize for TrackPoint {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        (self.lat_e7, self.lon_e7, self.t_offset_s).serialize(s)
    }
}

impl<'de> Deserialize<'de> for TrackPoint {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let (lat_e7, lon_e7, t_offset_s) = <(i32, i32, Option<u32>)>::deserialize(d)?;
        if !(-LAT_E7_MAX..=LAT_E7_MAX).contains(&lat_e7) {
            return Err(serde::de::Error::custom(format!(
                "lat_e7 out of range: {lat_e7}"
            )));
        }
        if !(-LON_E7_MAX..=LON_E7_MAX).contains(&lon_e7) {
            return Err(serde::de::Error::custom(format!(
                "lon_e7 out of range: {lon_e7}"
            )));
        }
        Ok(Self {
            lat_e7,
            lon_e7,
            t_offset_s,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrackSegment {
    #[serde(deserialize_with = "segment_points")]
    pub points: Vec<TrackPoint>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Track {
    pub segments: Vec<TrackSegment>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AvoidedStats {
    pub right_unprotected: u32,
    pub narrow_m: u32,
    pub merges: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryEntry {
    #[serde(deserialize_with = "non_empty_string")]
    pub poi_id: String,
    pub outcome: HistoryOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriveDiary {
    pub schema_version: SchemaV1,
    #[serde(deserialize_with = "non_empty_string")]
    pub trip_id: String,
    pub started_at_unix_s: u64,
    pub track: Track,
    pub avoided: AvoidedStats,
    #[serde(deserialize_with = "history_vec")]
    pub history: Vec<HistoryEntry>,
}

fn non_empty_string<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let s = String::deserialize(d)?;
    if s.is_empty() {
        return Err(serde::de::Error::custom("string must not be empty"));
    }
    Ok(s)
}

fn opt_non_empty_string<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let s = String::deserialize(d)?;
    if s.is_empty() {
        return Err(serde::de::Error::custom("string must not be empty"));
    }
    Ok(Some(s))
}

fn preset_name<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let s = String::deserialize(d)?;
    let n = s.chars().count();
    if n == 0 || n > PRESET_NAME_MAX_CHARS {
        return Err(serde::de::Error::custom(format!(
            "name length {n} out of range (1..={PRESET_NAME_MAX_CHARS})"
        )));
    }
    Ok(s)
}

fn opt_place_name<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let s = String::deserialize(d)?;
    let n = s.chars().count();
    if n == 0 || n > PLACE_NAME_MAX_CHARS {
        return Err(serde::de::Error::custom(format!(
            "place name length {n} out of range (1..={PLACE_NAME_MAX_CHARS})"
        )));
    }
    Ok(Some(s))
}

fn chips_vec<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let v = Vec::<String>::deserialize(d)?;
    if v.len() > CHIPS_MAX {
        return Err(serde::de::Error::custom(format!(
            "chips length {} exceeds {CHIPS_MAX}",
            v.len()
        )));
    }
    if v.iter().any(String::is_empty) {
        return Err(serde::de::Error::custom("chip_id must not be empty"));
    }
    Ok(v)
}

fn hard_soft_map<'de, D: Deserializer<'de>>(d: D) -> Result<BTreeMap<String, HardSoft>, D::Error> {
    let m = BTreeMap::<String, HardSoft>::deserialize(d)?;
    if m.len() > CHIPS_MAX {
        return Err(serde::de::Error::custom(format!(
            "hard_soft entries {} exceeds {CHIPS_MAX}",
            m.len()
        )));
    }
    if m.keys().any(String::is_empty) {
        return Err(serde::de::Error::custom("hard_soft key must not be empty"));
    }
    Ok(m)
}

fn vias_vec<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Place>, D::Error> {
    let v = Vec::<Place>::deserialize(d)?;
    if v.len() > VIAS_MAX {
        return Err(serde::de::Error::custom(format!(
            "vias length {} exceeds {VIAS_MAX}",
            v.len()
        )));
    }
    Ok(v)
}

fn history_vec<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<HistoryEntry>, D::Error> {
    let v = Vec::<HistoryEntry>::deserialize(d)?;
    if v.len() > HISTORY_MAX {
        return Err(serde::de::Error::custom(format!(
            "history length {} exceeds {HISTORY_MAX}",
            v.len()
        )));
    }
    Ok(v)
}

fn segment_points<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<TrackPoint>, D::Error> {
    let v = Vec::<TrackPoint>::deserialize(d)?;
    if v.len() > TRACK_POINTS_MAX {
        return Err(serde::de::Error::custom(format!(
            "segment points {} exceeds {TRACK_POINTS_MAX}",
            v.len()
        )));
    }
    Ok(v)
}

fn weight_permille<'de, D: Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    let v = u32::deserialize(d)?;
    if !(WEIGHT_PERMILLE_MIN..=WEIGHT_PERMILLE_MAX).contains(&v) {
        return Err(serde::de::Error::custom(format!(
            "weight_permille {v} out of range ({WEIGHT_PERMILLE_MIN}..={WEIGHT_PERMILLE_MAX})"
        )));
    }
    Ok(v)
}

fn lat_e7<'de, D: Deserializer<'de>>(d: D) -> Result<i32, D::Error> {
    let v = i32::deserialize(d)?;
    if !(-LAT_E7_MAX..=LAT_E7_MAX).contains(&v) {
        return Err(serde::de::Error::custom(format!(
            "lat_e7 out of range: {v}"
        )));
    }
    Ok(v)
}

fn lon_e7<'de, D: Deserializer<'de>>(d: D) -> Result<i32, D::Error> {
    let v = i32::deserialize(d)?;
    if !(-LON_E7_MAX..=LON_E7_MAX).contains(&v) {
        return Err(serde::de::Error::custom(format!(
            "lon_e7 out of range: {v}"
        )));
    }
    Ok(v)
}
