//! Trip-detection score at route confirmation (`dc_trip_score`, docs 05 §6.1, 02 §2.1 #8).
//!
//! Pure integer scoring (no `f32`/`f64`). Sums the 7 factors from the 05 §6.1 table and
//! returns `show_card = true` iff `!is_in_drive_reroute && score >= threshold`.
#![deny(clippy::float_arithmetic, clippy::cast_precision_loss)]

use contracts::trip_score::{
    DestinationKind, HistoryDensity, TripScoreBreakdown, TripScoreConfig, TripScoreRequest,
    TripScoreResult,
};

/// Points awarded per factor (05 §6.1 table).
pub const PTS_DISTANCE_MID: i32 = 2;
pub const PTS_DISTANCE_LONG: i32 = 3;
pub const PTS_ETA: i32 = 2;
pub const PTS_EXPRESSWAY: i32 = 1;
pub const PTS_DESTINATION: i32 = 2;
pub const PTS_OUTSIDE_DAILY_AREA: i32 = 2;
pub const PTS_HISTORY_DENSITY: i32 = 1;
pub const PTS_RECENTLY_DECLINED: i32 = -3;

/// Compute the trip-detection score and whether to present the C01 trip-mode card.
pub fn score(req: &TripScoreRequest) -> TripScoreResult {
    score_with(req, req.config.unwrap_or_default())
}

/// Compute the trip-detection score using an explicit `TripScoreConfig`.
pub fn score_with(req: &TripScoreRequest, cfg: TripScoreConfig) -> TripScoreResult {
    let distance = if req.length_m >= cfg.distance_long_m {
        PTS_DISTANCE_LONG
    } else if req.length_m >= cfg.distance_mid_m {
        PTS_DISTANCE_MID
    } else {
        0
    };
    let eta = if req.eta_s >= cfg.eta_threshold_s {
        PTS_ETA
    } else {
        0
    };
    let expressway = if req.expressway_ratio_permille >= cfg.expressway_threshold_permille {
        PTS_EXPRESSWAY
    } else {
        0
    };
    let destination = match req.destination_kind {
        DestinationKind::TouristSpot
        | DestinationKind::HistoricSite
        | DestinationKind::Castle
        | DestinationKind::RoadsideStation
        | DestinationKind::Lodging => PTS_DESTINATION,
        DestinationKind::Other => 0,
    };
    let outside_daily_area = if req.outside_daily_area {
        PTS_OUTSIDE_DAILY_AREA
    } else {
        0
    };
    let history_density = match req.history_density {
        HistoryDensity::High => PTS_HISTORY_DENSITY,
        HistoryDensity::Low | HistoryDensity::Normal => 0,
    };
    let recently_declined = if req.recently_declined {
        PTS_RECENTLY_DECLINED
    } else {
        0
    };

    let breakdown = TripScoreBreakdown {
        distance,
        eta,
        expressway,
        destination,
        outside_daily_area,
        history_density,
        recently_declined,
    };
    let total = distance
        + eta
        + expressway
        + destination
        + outside_daily_area
        + history_density
        + recently_declined;
    let show_card = !req.is_in_drive_reroute && total >= cfg.threshold;

    TripScoreResult {
        score: total,
        threshold: cfg.threshold,
        show_card,
        breakdown,
    }
}
