//! `exchange-v1` validation (docs 06 §4.2, PR #22). Integer-only.
//!
//! Enforces every invariant of `schema/exchange.schema.json` plus the semantic rules that
//! JSON Schema cannot express (shared with Web Zod):
//! - `DriveDiary.track.segments`: total point count across all segments `<= 20_000`.
//! - `DriveDiary.track.segments`: non-null `t_offset_s` values are non-decreasing across the
//!   entire sequence of segments (`null` is skipped, equal consecutive seconds are allowed,
//!   any decrease within or across segments is rejected).
//! - `IntentPreset`: every key in `hard_soft` must appear in `chips`.
//! - `IntentPreset.weights_permille`: each axis in `250..=4000` (same as 03 §5).
#![deny(clippy::float_arithmetic, clippy::cast_precision_loss)]

use crate::CoreError;
use contracts::exchange::{
    DriveDiary, ExchangeDocument, IntentPreset, Place, TripPlan, CHIPS_MAX, HISTORY_MAX,
    PLACE_NAME_MAX_CHARS, PRESET_NAME_MAX_CHARS, TRACK_POINTS_MAX, VIAS_MAX, WEIGHT_PERMILLE_MAX,
    WEIGHT_PERMILLE_MIN,
};
use contracts::tick::{LAT_E7_MAX, LON_E7_MAX};
use contracts::ErrorCode;

/// Parses and validates an `exchange-v1` JSON payload (`dc_exchange_validate`).
pub fn validate_json(input: &[u8]) -> Result<ExchangeDocument, CoreError> {
    let doc: ExchangeDocument = serde_json::from_slice(input)
        .map_err(|e| CoreError::new(ErrorCode::Schema, format!("exchange: {e}")))?;
    validate(&doc)?;
    Ok(doc)
}

/// Validates a parsed or programmatically constructed `ExchangeDocument`.
pub fn validate(doc: &ExchangeDocument) -> Result<(), CoreError> {
    match doc {
        ExchangeDocument::IntentPreset(p) => validate_intent_preset(p),
        ExchangeDocument::TripPlan(t) => validate_trip_plan(t),
        ExchangeDocument::DriveDiary(d) => validate_drive_diary(d),
    }
    .map_err(|msg| CoreError::new(ErrorCode::Schema, format!("exchange: {msg}")))
}

fn validate_intent_preset(p: &IntentPreset) -> Result<(), String> {
    if p.preset_id.is_empty() {
        return Err("preset_id must not be empty".into());
    }
    let name_len = p.name.chars().count();
    if name_len == 0 || name_len > PRESET_NAME_MAX_CHARS {
        return Err(format!(
            "name length {name_len} out of range (1..={PRESET_NAME_MAX_CHARS})"
        ));
    }
    if p.chips.len() > CHIPS_MAX {
        return Err(format!(
            "chips length {} exceeds {CHIPS_MAX}",
            p.chips.len()
        ));
    }
    if p.chips.iter().any(String::is_empty) {
        return Err("chip_id must not be empty".into());
    }
    for key in p.hard_soft.keys() {
        if !p.chips.iter().any(|c| c == key) {
            return Err(format!("hard_soft key `{key}` is not present in chips"));
        }
    }
    for (axis, val) in [
        ("right_turn", p.weights_permille.right_turn),
        ("narrow_road", p.weights_permille.narrow_road),
        ("merge", p.weights_permille.merge),
    ] {
        if !(WEIGHT_PERMILLE_MIN..=WEIGHT_PERMILLE_MAX).contains(&val) {
            return Err(format!(
                "weights_permille.{axis} {val} out of range ({WEIGHT_PERMILLE_MIN}..={WEIGHT_PERMILLE_MAX})"
            ));
        }
    }
    Ok(())
}

fn validate_place(label: &str, place: &Place) -> Result<(), String> {
    if !(-LAT_E7_MAX..=LAT_E7_MAX).contains(&place.lat_e7) {
        return Err(format!("{label}.lat_e7 out of range: {}", place.lat_e7));
    }
    if !(-LON_E7_MAX..=LON_E7_MAX).contains(&place.lon_e7) {
        return Err(format!("{label}.lon_e7 out of range: {}", place.lon_e7));
    }
    if let Some(name) = &place.name {
        let len = name.chars().count();
        if len == 0 || len > PLACE_NAME_MAX_CHARS {
            return Err(format!(
                "{label}.name length {len} out of range (1..={PLACE_NAME_MAX_CHARS})"
            ));
        }
    }
    Ok(())
}

fn validate_trip_plan(t: &TripPlan) -> Result<(), String> {
    validate_place("origin", &t.origin)?;
    if t.vias.len() > VIAS_MAX {
        return Err(format!("vias length {} exceeds {VIAS_MAX}", t.vias.len()));
    }
    for (i, via) in t.vias.iter().enumerate() {
        validate_place(&format!("vias[{i}]"), via)?;
    }
    validate_place("destination", &t.destination)?;
    if let Some(preset_ref) = &t.preset_ref {
        if preset_ref.is_empty() {
            return Err("preset_ref must not be empty".into());
        }
    }
    Ok(())
}

fn validate_drive_diary(d: &DriveDiary) -> Result<(), String> {
    if d.trip_id.is_empty() {
        return Err("trip_id must not be empty".into());
    }
    let mut total_points: usize = 0;
    let mut prev_t: Option<u32> = None;
    for (si, seg) in d.track.segments.iter().enumerate() {
        total_points = total_points.saturating_add(seg.points.len());
        if total_points > TRACK_POINTS_MAX {
            return Err(format!(
                "total track points {total_points} exceeds {TRACK_POINTS_MAX}"
            ));
        }
        for (pi, pt) in seg.points.iter().enumerate() {
            if !(-LAT_E7_MAX..=LAT_E7_MAX).contains(&pt.lat_e7) {
                return Err(format!(
                    "track.segments[{si}].points[{pi}].lat_e7 out of range: {}",
                    pt.lat_e7
                ));
            }
            if !(-LON_E7_MAX..=LON_E7_MAX).contains(&pt.lon_e7) {
                return Err(format!(
                    "track.segments[{si}].points[{pi}].lon_e7 out of range: {}",
                    pt.lon_e7
                ));
            }
            if let Some(t) = pt.t_offset_s {
                if let Some(prev) = prev_t {
                    if t < prev {
                        return Err(format!(
                            "track.segments[{si}].points[{pi}]: t_offset_s regressed ({t} < {prev})"
                        ));
                    }
                }
                prev_t = Some(t);
            }
        }
    }
    if d.history.len() > HISTORY_MAX {
        return Err(format!(
            "history length {} exceeds {HISTORY_MAX}",
            d.history.len()
        ));
    }
    for (hi, h) in d.history.iter().enumerate() {
        if h.poi_id.is_empty() {
            return Err(format!("history[{hi}].poi_id must not be empty"));
        }
    }
    Ok(())
}
