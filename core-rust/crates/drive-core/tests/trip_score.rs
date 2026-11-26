//! Unit/integration tests for `dc_trip_score` (docs 05 §6.1).

use contracts::trip_score::{
    DestinationKind, HistoryDensity, TripScoreBreakdown, TripScoreConfig, TripScoreRequest,
};
use drive_core::trip_score::{score, score_with};

fn base_req() -> TripScoreRequest {
    TripScoreRequest {
        length_m: 0,
        eta_s: 0,
        expressway_ratio_permille: 0,
        destination_kind: DestinationKind::Other,
        outside_daily_area: false,
        history_density: HistoryDensity::Normal,
        recently_declined: false,
        is_in_drive_reroute: false,
        config: None,
    }
}

#[test]
fn baseline_all_zeros() {
    let res = score(&base_req());
    assert_eq!(res.score, 0);
    assert_eq!(res.threshold, 3);
    assert!(!res.show_card);
    assert_eq!(
        res.breakdown,
        TripScoreBreakdown {
            distance: 0,
            eta: 0,
            expressway: 0,
            destination: 0,
            outside_daily_area: 0,
            history_density: 0,
            recently_declined: 0,
        }
    );
}

#[test]
fn distance_boundaries_80km_and_150km() {
    for (length_m, want_pts, want_show) in [
        (0, 0, false),
        (79_999, 0, false),
        (80_000, 2, false),
        (149_999, 2, false),
        (150_000, 3, true),
        (300_000, 3, true),
    ] {
        let mut req = base_req();
        req.length_m = length_m;
        let res = score(&req);
        assert_eq!(res.breakdown.distance, want_pts, "length_m={length_m}");
        assert_eq!(res.score, want_pts, "length_m={length_m}");
        assert_eq!(res.show_card, want_show, "length_m={length_m}");
    }
}

#[test]
fn each_individual_factor_awards_expected_points() {
    // ETA: 59:59 -> 0, 60:00 -> +2
    let mut r = base_req();
    r.eta_s = 3_599;
    assert_eq!(score(&r).breakdown.eta, 0);
    r.eta_s = 3_600;
    let res = score(&r);
    assert_eq!(res.breakdown.eta, 2);
    assert_eq!(res.score, 2);
    assert!(!res.show_card);

    // Expressway ratio: 499 permille -> 0, 500 permille -> +1, 1000 -> +1
    let mut r = base_req();
    r.expressway_ratio_permille = 499;
    assert_eq!(score(&r).breakdown.expressway, 0);
    for ratio in [500, 1_000] {
        r.expressway_ratio_permille = ratio;
        let res = score(&r);
        assert_eq!(res.breakdown.expressway, 1, "ratio={ratio}");
        assert_eq!(res.score, 1);
    }

    // Destination kinds: all 5 trip categories -> +2, other -> 0
    for kind in [
        DestinationKind::TouristSpot,
        DestinationKind::HistoricSite,
        DestinationKind::Castle,
        DestinationKind::RoadsideStation,
        DestinationKind::Lodging,
    ] {
        let mut r = base_req();
        r.destination_kind = kind;
        let res = score(&r);
        assert_eq!(res.breakdown.destination, 2, "{kind:?}");
        assert_eq!(res.score, 2);
    }
    let mut r = base_req();
    r.destination_kind = DestinationKind::Other;
    assert_eq!(score(&r).breakdown.destination, 0);

    // Outside daily driving area -> +2
    let mut r = base_req();
    r.outside_daily_area = true;
    let res = score(&r);
    assert_eq!(res.breakdown.outside_daily_area, 2);
    assert_eq!(res.score, 2);

    // Corridor history density: high -> +1, low / normal -> 0
    for (density, want) in [
        (HistoryDensity::Low, 0),
        (HistoryDensity::Normal, 0),
        (HistoryDensity::High, 1),
    ] {
        let mut r = base_req();
        r.history_density = density;
        let res = score(&r);
        assert_eq!(res.breakdown.history_density, want, "{density:?}");
        assert_eq!(res.score, want);
    }

    // Recently declined -> -3
    let mut r = base_req();
    r.recently_declined = true;
    let res = score(&r);
    assert_eq!(res.breakdown.recently_declined, -3);
    assert_eq!(res.score, -3);
    assert!(!res.show_card);
}

#[test]
fn recently_declined_penalty_and_exact_threshold() {
    // 80 km (+2) + expressway 50% (+1) = 3 -> exact default threshold => show_card=true
    let mut r = base_req();
    r.length_m = 80_000;
    r.expressway_ratio_permille = 500;
    let res = score(&r);
    assert_eq!(res.score, 3);
    assert!(res.show_card);

    // Score 2 -> below default threshold 3 => show_card=false
    r.expressway_ratio_permille = 499;
    let res = score(&r);
    assert_eq!(res.score, 2);
    assert!(!res.show_card);

    // +2 (80 km) + +2 (ETA 60m) - 3 (recently_declined) = 1 -> false
    let mut r = base_req();
    r.length_m = 80_000;
    r.eta_s = 3_600;
    r.recently_declined = true;
    let res = score(&r);
    assert_eq!(res.score, 1);
    assert!(!res.show_card);

    // +3 (150 km) + +2 (ETA 60m) + +1 (expressway) - 3 (recently_declined) = 3 -> exact threshold => true
    let mut r = base_req();
    r.length_m = 150_000;
    r.eta_s = 3_600;
    r.expressway_ratio_permille = 500;
    r.recently_declined = true;
    let res = score(&r);
    assert_eq!(res.score, 3);
    assert!(res.show_card);

    // Configurable threshold (e.g. 4): score 3 -> false, score 4 -> true
    let cfg = TripScoreConfig {
        threshold: 4,
        ..Default::default()
    };
    assert!(!score_with(&r, cfg).show_card);
    r.history_density = HistoryDensity::High; // total = 4
    let res = score_with(&r, cfg);
    assert_eq!(res.score, 4);
    assert_eq!(res.threshold, 4);
    assert!(res.show_card);
}

#[test]
fn in_drive_reroute_suppresses_card_even_at_max_score() {
    let mut r = TripScoreRequest {
        length_m: 200_000,
        eta_s: 7_200,
        expressway_ratio_permille: 800,
        destination_kind: DestinationKind::Castle,
        outside_daily_area: true,
        history_density: HistoryDensity::High,
        recently_declined: false,
        is_in_drive_reroute: false,
        config: None,
    };
    // Pre-departure: max possible score 3 + 2 + 1 + 2 + 2 + 1 = 11 -> show_card=true
    let pre = score(&r);
    assert_eq!(pre.score, 11);
    assert!(pre.show_card);

    // In-drive reroute: same score 11, but show_card=false (05 §6.1)
    r.is_in_drive_reroute = true;
    let reroute = score(&r);
    assert_eq!(reroute.score, 11);
    assert!(!reroute.show_card);
}
