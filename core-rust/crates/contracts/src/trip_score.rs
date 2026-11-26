//! `dc_trip_score` contract (docs 05 §6.1, 02 §2.1 #8). Mirrors `schema/trip-score.schema.json`.
//!
//! Computes the trip-detection score at route confirmation to decide whether to show the C01
//! trip-mode card once before departure (default OFF; suppressed on in-drive reroutes).
//! Integer-only (no floats).

use serde::{Deserialize, Serialize};

/// Maximum permille ratio (1000 = 100%).
pub const PERMILLE_MAX: u16 = 1_000;

/// Provisional default threshold to show the C01 card (05 §6.1: 3 points).
pub const DEFAULT_THRESHOLD: i32 = 3;
/// Provisional default mid-distance threshold (05 §6.1: 80 km -> +2).
pub const DEFAULT_DISTANCE_MID_M: u64 = 80_000;
/// Provisional default long-distance threshold (05 §6.1: 150 km -> +3).
pub const DEFAULT_DISTANCE_LONG_M: u64 = 150_000;
/// Provisional default ETA threshold (05 §6.1: 60-75 min -> +2; single provisional value: 60 min).
pub const DEFAULT_ETA_THRESHOLD_S: u64 = 3_600;
/// Provisional default expressway share threshold (05 §6.1: 50% -> +1).
pub const DEFAULT_EXPRESSWAY_THRESHOLD_PERMILLE: u16 = 500;

fn permille_u16<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u16, D::Error> {
    let v = u16::deserialize(d)?;
    if v > PERMILLE_MAX {
        return Err(serde::de::Error::custom(format!(
            "permille out of range (0..={PERMILLE_MAX}): {v}"
        )));
    }
    Ok(v)
}

fn default_threshold() -> i32 {
    DEFAULT_THRESHOLD
}

fn default_distance_mid_m() -> u64 {
    DEFAULT_DISTANCE_MID_M
}

fn default_distance_long_m() -> u64 {
    DEFAULT_DISTANCE_LONG_M
}

fn default_eta_threshold_s() -> u64 {
    DEFAULT_ETA_THRESHOLD_S
}

fn default_expressway_threshold_permille() -> u16 {
    DEFAULT_EXPRESSWAY_THRESHOLD_PERMILLE
}

/// Destination category for trip-detection scoring (05 §6.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DestinationKind {
    TouristSpot,
    HistoricSite,
    Castle,
    RoadsideStation,
    Lodging,
    Other,
}

/// Corridor historical-spot density in the local pack (05 §6.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryDensity {
    Low,
    Normal,
    High,
}

/// Provisional configurable thresholds for `dc_trip_score` (05 §6.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TripScoreConfig {
    #[serde(default = "default_threshold")]
    pub threshold: i32,
    #[serde(default = "default_distance_mid_m")]
    pub distance_mid_m: u64,
    #[serde(default = "default_distance_long_m")]
    pub distance_long_m: u64,
    #[serde(default = "default_eta_threshold_s")]
    pub eta_threshold_s: u64,
    #[serde(
        default = "default_expressway_threshold_permille",
        deserialize_with = "permille_u16"
    )]
    pub expressway_threshold_permille: u16,
}

impl Default for TripScoreConfig {
    fn default() -> Self {
        Self {
            threshold: DEFAULT_THRESHOLD,
            distance_mid_m: DEFAULT_DISTANCE_MID_M,
            distance_long_m: DEFAULT_DISTANCE_LONG_M,
            eta_threshold_s: DEFAULT_ETA_THRESHOLD_S,
            expressway_threshold_permille: DEFAULT_EXPRESSWAY_THRESHOLD_PERMILLE,
        }
    }
}

/// Input to `dc_trip_score` (05 §6.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TripScoreRequest {
    pub length_m: u64,
    pub eta_s: u64,
    #[serde(deserialize_with = "permille_u16")]
    pub expressway_ratio_permille: u16,
    pub destination_kind: DestinationKind,
    pub outside_daily_area: bool,
    pub history_density: HistoryDensity,
    pub recently_declined: bool,
    #[serde(default)]
    pub is_in_drive_reroute: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<TripScoreConfig>,
}

/// Per-factor point contributions matching the 05 §6.1 table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TripScoreBreakdown {
    pub distance: i32,
    pub eta: i32,
    pub expressway: i32,
    pub destination: i32,
    pub outside_daily_area: i32,
    pub history_density: i32,
    pub recently_declined: i32,
}

/// Output of `dc_trip_score` (05 §6.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TripScoreResult {
    pub score: i32,
    pub threshold: i32,
    pub show_card: bool,
    pub breakdown: TripScoreBreakdown,
}
