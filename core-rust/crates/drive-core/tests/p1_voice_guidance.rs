//! P1 turn-by-turn voice guidance, `route_changed`, arbitration, and Gate 7 tests
//! (docs 04 §2.1, 04 §4.1, 05 §5, 05 §5.1, 07 §2).
use contracts::facts::{AvoidOfferEvalRequest, AvoidOfferEvalResult, CandidateFacts};
use contracts::horizon::{Arrow, HorizonStatus, Maneuver, ManeuverHorizon, ManeuverId};
use contracts::override_types::{ValidateOverrideRequest, ValidateOverrideResult};
use contracts::route::{RouteBundle, RouteCommitRequest, EDGE_FLAG_MOTORWAY};
use contracts::tick::{
    Event, EventBody, Fix, PlannerCmd, SaveForLaterReason, SearchPriority, TickInput, TickOutput,
    UiCmd, VoiceCmd, VoiceParamValue, VoicePriority,
};
use contracts::RouteKey;
use drive_core::avoid::AvoidTargetKind;
use drive_core::history::PoiState;
use drive_core::voice::{
    p1_token_route_revision, parse_p1_maneuver_token, round_distance_m, TEMPLATE_ARRIVE,
    TEMPLATE_MANEUVER_NOW, TEMPLATE_MANEUVER_PREPARE, TEMPLATE_ROUTE_CHANGED,
};
use drive_core::{Session, SessionConfig};
use serde_json::{json, Value};

/// Straight eastbound route with 100 m segments, 10 m/s (10 s per 100 m) by default,
/// or custom speed_m_s, optional motorway flag on specified edges, and custom maneuvers.
fn build_route(
    total_m: u32,
    speed_m_s: u32,
    motorway_from_edge: Option<usize>,
    maneuvers: Vec<(u32, u32, Arrow, bool)>, // (ordinal, along_m, arrow, unprotected_right)
    history_pois: Vec<Value>,
) -> RouteBundle {
    let step_m = 100u32;
    assert_eq!(total_m % step_m, 0);
    let n_segs = (total_m / step_m) as usize;
    let pts: Vec<[i32; 2]> = (0..=n_segs)
        .map(|i| [(i as u32 * step_m * 100) as i32, 0])
        .collect();
    let seg_along: Vec<u32> = (0..=n_segs).map(|i| i as u32 * step_m * 100).collect();
    let bearings: Vec<u16> = vec![9_000; n_segs];
    let ms_per_seg = step_m * 1_000 / speed_m_s;
    let mut edges = Vec::with_capacity(n_segs);
    let mut cum_ms = 0u32;
    for i in 0..n_segs {
        cum_ms += ms_per_seg;
        let flags = if motorway_from_edge.is_some_and(|m| i >= m) {
            EDGE_FLAG_MOTORWAY
        } else {
            0
        };
        edges.push(json!({
            "edge_id": (1000 + i).to_string(),
            "from_pt": i,
            "to_pt": i + 1,
            "length_cm": step_m * 100,
            "cum_time_ms": cum_ms,
            "flags": flags
        }));
    }
    let rk = json!({
        "trip_id": "t1",
        "trip_revision": "1",
        "route_revision": "0",
        "graph_version": "jp-2026.11.0"
    });
    let ms: Vec<Value> = maneuvers
        .into_iter()
        .map(|(ord, along_m, arrow, unprotected_right)| {
            let shape_idx = along_m / step_m;
            let (crossing, sig) = if unprotected_right {
                (
                    json!({"kind": "confirmed", "value": "across_oncoming", "source_ref": "osm:n1"}),
                    json!({"kind": "confirmed", "value": "absent", "source_ref": "osm:n1"}),
                )
            } else {
                (
                    json!({"kind": "confirmed", "value": "no_crossing", "source_ref": "osm:n0"}),
                    json!({"kind": "unknown", "reason": "missing"}),
                )
            };
            json!({
                "id": {"route_key": rk, "leg_index": 0, "ordinal": ord},
                "anchor": {
                    "leg_index": 0,
                    "leg_shape_index": shape_idx,
                    "along_route_cm": along_m * 100
                },
                "arrow": serde_json::to_value(arrow).unwrap(),
                "side_of_traffic": "left",
                "crossing": crossing,
                "approach_signal": sig,
                "right_turn_protection": {"kind": "unknown", "reason": "missing"},
                "approach_width_mm": {"kind": "unknown", "reason": "missing"},
                "departure_width_mm": {"kind": "unknown", "reason": "missing"},
                "advisory_flags": []
            })
        })
        .collect();
    serde_json::from_value(json!({
        "route_key": rk,
        "eta_ms": cum_ms,
        "length_cm": total_m * 100,
        "legs": [{
            "leg_index": 0,
            "along_route_start_cm": 0,
            "length_cm": total_m * 100,
            "chunks": [{
                "first_shape_index": 0,
                "origin_e7": {"lat": 350_000_000, "lon": 1_390_000_000},
                "k_lat_q16": 72_955,
                "k_lon_q16": 59_762,
                "points_cm": pts,
                "seg_along_cm": seg_along,
                "bearing_cdeg": bearings
            }],
            "edges": edges,
            "maneuvers": ms
        }],
        "history_pois": history_pois
    }))
    .unwrap()
}

/// Alternate route starting at `start_edge` (sharing `shared_edges` then diverging onto new edge IDs),
/// with a configurable total ETA (`eta_ms`).
fn build_alt_route(
    orig: &RouteBundle,
    start_edge: usize,
    shared_edges: usize,
    extra_eta_ms: i64,
    maneuvers: Vec<(u32, u32, Arrow)>,
) -> RouteBundle {
    let leg = &orig.legs[0];
    let ch = &leg.chunks[0];
    let start_cm = leg.edges[start_edge].from_pt * 10_000;
    let total_edges = leg.edges.len() - start_edge;
    let pts: Vec<[i32; 2]> = (0..=total_edges)
        .map(|i| [(i as u32 * 10_000) as i32, 0])
        .collect();
    let seg_along: Vec<u32> = (0..=total_edges).map(|i| i as u32 * 10_000).collect();
    let base_rem = orig.eta_ms
        - if start_edge == 0 {
            0
        } else {
            leg.edges[start_edge - 1].cum_time_ms
        };
    let new_eta = (i64::from(base_rem) + extra_eta_ms).max(total_edges as i64 * 1_000) as u32;
    let mut edges = Vec::with_capacity(total_edges);
    for i in 0..total_edges {
        let edge_id = if i < shared_edges {
            leg.edges[start_edge + i].edge_id.0
        } else {
            90_000 + i as u64
        };
        let cum = (u64::from(new_eta) * (i as u64 + 1) / total_edges as u64) as u32;
        edges.push(json!({
            "edge_id": edge_id.to_string(),
            "from_pt": i,
            "to_pt": i + 1,
            "length_cm": 10_000,
            "cum_time_ms": cum,
            "flags": 0
        }));
    }
    let rk = json!({
        "trip_id": orig.route_key.trip_id,
        "trip_revision": orig.route_key.trip_revision.0.to_string(),
        "route_revision": "0",
        "graph_version": orig.route_key.graph_version
    });
    let origin_lon =
        ch.origin_e7.lon + (i64::from(start_cm) * 65_536 / i64::from(ch.k_lon_q16)) as i32;
    let ms: Vec<Value> = maneuvers
        .into_iter()
        .map(|(ord, along_m, arrow)| {
            json!({
                "id": {"route_key": rk, "leg_index": 0, "ordinal": ord},
                "anchor": {
                    "leg_index": 0,
                    "leg_shape_index": along_m / 100,
                    "along_route_cm": along_m * 100
                },
                "arrow": serde_json::to_value(arrow).unwrap(),
                "side_of_traffic": "left",
                "crossing": {"kind": "confirmed", "value": "no_crossing", "source_ref": "osm:n0"},
                "approach_signal": {"kind": "unknown", "reason": "missing"},
                "right_turn_protection": {"kind": "unknown", "reason": "missing"},
                "approach_width_mm": {"kind": "unknown", "reason": "missing"},
                "departure_width_mm": {"kind": "unknown", "reason": "missing"},
                "advisory_flags": []
            })
        })
        .collect();
    serde_json::from_value(json!({
        "route_key": rk,
        "eta_ms": new_eta,
        "length_cm": total_edges as u32 * 10_000,
        "legs": [{
            "leg_index": 0,
            "along_route_start_cm": 0,
            "length_cm": total_edges as u32 * 10_000,
            "chunks": [{
                "first_shape_index": 0,
                "origin_e7": {"lat": ch.origin_e7.lat, "lon": origin_lon},
                "k_lat_q16": ch.k_lat_q16,
                "k_lon_q16": ch.k_lon_q16,
                "points_cm": pts,
                "seg_along_cm": seg_along,
                "bearing_cdeg": vec![9_000; total_edges]
            }],
            "edges": edges,
            "maneuvers": ms
        }]
    }))
    .unwrap()
}

fn fix_xy(b: &RouteBundle, at: u64, x_cm: i64, y_cm: i64) -> Fix {
    let ch = &b.legs[0].chunks[0];
    let dlon = (x_cm * 65_536 + 32_768) / i64::from(ch.k_lon_q16);
    let dlat = (y_cm * 65_536 + 32_768) / i64::from(ch.k_lat_q16);
    Fix {
        at_mono_ms: at,
        lat_e7: ch.origin_e7.lat + dlat as i32,
        lon_e7: ch.origin_e7.lon + dlon as i32,
        acc_cm: 500,
        bearing_cdeg: Some(9_000),
        speed_cm_s: Some(1_000),
    }
}

fn commit_initial(s: &mut Session, b: &RouteBundle) -> RouteKey {
    s.record_plan_ok_for_test("p-init", b.route_key.clone());
    s.route_commit(&RouteCommitRequest {
        req_id: "p-init".into(),
        expected_route_key: None,
        bundle: b.clone(),
        accepted_avoid_transitions: None,
    })
    .unwrap()
    .route_key
}

fn tick(s: &mut Session, now: u64, fix: Option<Fix>, events: Vec<Event>) -> TickOutput {
    s.tick(TickInput {
        now_mono_ms: now,
        fix,
        events,
    })
}

fn p1_speaks(
    out: &TickOutput,
) -> Vec<(
    &str,
    &str,
    &std::collections::BTreeMap<String, VoiceParamValue>,
)> {
    out.voice_cmds
        .iter()
        .filter_map(|c| match c {
            VoiceCmd::Speak {
                token,
                priority: VoicePriority::P1,
                template_id,
                params,
            } => Some((token.as_str(), template_id.as_str(), params)),
            _ => None,
        })
        .collect()
}

fn stops(out: &TickOutput) -> Vec<&str> {
    out.voice_cmds
        .iter()
        .filter_map(|c| match c {
            VoiceCmd::Stop { token } => Some(token.as_str()),
            _ => None,
        })
        .collect()
}

fn make_facts(graph_version: &str, eta_ms: u64, right_unprotected: u64) -> CandidateFacts {
    let mut f: CandidateFacts = serde_json::from_str(include_str!(
        "../../../../schema/fixtures/valid/candidate-facts.min.json"
    ))
    .unwrap();
    f.graph_version = graph_version.to_owned();
    f.eta_ms = eta_ms;
    f.legal = true;
    f.complete = true;
    f.counts.right_unprotected = right_unprotected;
    f.counts.right_signal_unknown_protection = 0;
    f.counts.right_signal_unknown = 0;
    f.counts.right_protected = 0;
    f.counts.right_entry = 0;
    f.counts.right_entry_unknown = 0;
    f.counts.merges = 0;
    f.narrow_m.confirmed = 0;
    f.narrow_m.inferred = 0;
    f.unknown_width_residential_m = 0;
    f.junctions.clear();
    f
}

/// 1. Ordinary road timing (30 s prepare by typical, 8 s now by earliest) + wake scheduling +
///    exact distance rounding + snake_case arrow + destination `arrive` + zero duplicates.
#[test]
fn ordinary_road_prepare_now_arrive_timing_and_no_duplicates() {
    // 1000 m route at 10 m/s (100 s total): Right at 600 m (60 s), Arrive at 1000 m (100 s).
    let b = build_route(
        1_000,
        10,
        None,
        vec![
            (0, 600, Arrow::Right, false),
            (1, 1_000, Arrow::Arrive, false),
        ],
        vec![],
    );
    let mut s = Session::new(SessionConfig {
        fix_stale_ms: 100_000,
        ..Default::default()
    });
    commit_initial(&mut s, &b);

    // At x = 200 m (t = 10_000): remaining to Right(600 m) is 400 m -> typical = 40_000 ms,
    // earliest = 34_000 ms.
    // prepare_at = 10_000 + 40_000 - 30_000 = 20_000.
    let o0 = tick(&mut s, 10_000, Some(fix_xy(&b, 10_000, 20_000, 0)), vec![]);
    assert!(p1_speaks(&o0).is_empty(), "too early for prepare");
    assert_eq!(o0.next_wake_mono_ms, Some(20_000));

    // 1 ms before prepare_at: still nothing.
    let o1 = tick(&mut s, 19_999, None, vec![]);
    assert!(p1_speaks(&o1).is_empty());
    assert_eq!(o1.next_wake_mono_ms, Some(20_000));

    // At exact prepare_at (20_000): maneuver_prepare fires with snake_case arrow + rounded distance_m!
    let o2 = tick(&mut s, 20_000, None, vec![]);
    let sp = p1_speaks(&o2);
    assert_eq!(sp.len(), 1);
    assert_eq!(sp[0].1, TEMPLATE_MANEUVER_PREPARE);
    assert_eq!(sp[0].2["arrow"], VoiceParamValue::enum_str("right"));
    assert_eq!(sp[0].2["distance_m"], VoiceParamValue::int(400));
    assert!(!sp[0].2.contains_key("then_arrow"));
    let tok_prep = sp[0].0.to_owned();
    let parsed = parse_p1_maneuver_token(&tok_prep).unwrap();
    assert_eq!(
        (
            parsed.route_revision,
            parsed.leg_index,
            parsed.ordinal,
            parsed.stage
        ),
        (1, 0, 0, "prepare")
    );

    // Next wake must be maneuver_now: 10_000 + earliest(34_000) - 8_000 = 36_000!
    assert_eq!(o2.next_wake_mono_ms, Some(36_000));

    // Repeating ticks between prepare and now must NOT duplicate maneuver_prepare.
    let o_mid = tick(
        &mut s,
        30_000,
        Some(fix_xy(&b, 30_000, 40_000, 0)),
        vec![Event {
            at_mono_ms: 25_000,
            body: EventBody::TtsDone { token: tok_prep },
        }],
    );
    assert!(p1_speaks(&o_mid).is_empty());

    // At x = 400 m (t = 30_000): remaining = 200 m -> typical = 20_000, earliest = 17_000.
    // now_at = 30_000 + 17_000 - 8_000 = 39_000.
    assert_eq!(o_mid.next_wake_mono_ms, Some(39_000));
    let o_pre_now = tick(&mut s, 38_999, None, vec![]);
    assert!(p1_speaks(&o_pre_now).is_empty());

    // At 39_000: maneuver_now fires once with arrow = "right".
    let o_now = tick(&mut s, 39_000, None, vec![]);
    let sp_now = p1_speaks(&o_now);
    assert_eq!(sp_now.len(), 1);
    assert_eq!(sp_now[0].1, TEMPLATE_MANEUVER_NOW);
    assert_eq!(sp_now[0].2["arrow"], VoiceParamValue::enum_str("right"));
    assert_eq!(sp_now[0].2.len(), 1);
    let tok_now = sp_now[0].0.to_owned();

    // Another tick while still before the turn: ZERO duplicates!
    let o_dup = tick(
        &mut s,
        40_000,
        Some(fix_xy(&b, 40_000, 55_000, 0)),
        vec![Event {
            at_mono_ms: 39_500,
            body: EventBody::TtsDone { token: tok_now },
        }],
    );
    assert!(p1_speaks(&o_dup).is_empty());

    // Pass ordinal 0 (2 consecutive fixes >= 600 m): now Arrive (1000 m) is upcoming[0].
    let _ = tick(&mut s, 50_000, Some(fix_xy(&b, 50_000, 62_000, 0)), vec![]);
    let o_after = tick(&mut s, 51_000, Some(fix_xy(&b, 51_000, 75_000, 0)), vec![]);
    // At x = 750 m, remaining to Arrive(1000 m) = 250 m -> typical = 25 s <= 30 s, earliest = 21.25 s.
    // Arrive does NOT emit maneuver_prepare; waits for arrive at earliest - 8 s = 51_000 + 21_250 - 8_000 = 64_250!
    assert!(
        p1_speaks(&o_after).is_empty(),
        "arrive must not emit maneuver_prepare"
    );
    assert_eq!(o_after.next_wake_mono_ms, Some(64_250));

    let o_arr = tick(&mut s, 64_250, None, vec![]);
    let sp_arr = p1_speaks(&o_arr);
    assert_eq!(sp_arr.len(), 1);
    assert_eq!(sp_arr[0].1, TEMPLATE_ARRIVE);
    assert_eq!(
        sp_arr[0].2.get("stop"),
        Some(&VoiceParamValue::enum_str("destination")),
        "destination arrive carries stop=destination"
    );
    assert_eq!(sp_arr[0].2.len(), 1);
    let parsed_arr = parse_p1_maneuver_token(sp_arr[0].0).unwrap();
    assert_eq!(
        (
            parsed_arr.route_revision,
            parsed_arr.ordinal,
            parsed_arr.stage
        ),
        (1, 1, "arrive")
    );

    // No duplicate arrive on subsequent ticks.
    let o_arr2 = tick(&mut s, 65_000, Some(fix_xy(&b, 65_000, 95_000, 0)), vec![]);
    assert!(p1_speaks(&o_arr2).is_empty());
}

/// 2. Motorway timing (60 s prepare by typical, 20 s now by earliest) + 0.1 km (100 m) distance rounding.
#[test]
fn motorway_prepare_60s_and_now_20s_with_100m_rounding() {
    // 3000 m motorway route at 20 m/s (150 s total): ExitRight at 2000 m (100 s), Arrive at 3000 m.
    let b = build_route(
        3_000,
        20,
        Some(0),
        vec![
            (0, 2_000, Arrow::ExitRight, false),
            (1, 3_000, Arrow::Arrive, false),
        ],
        vec![],
    );
    let mut s = Session::new(SessionConfig {
        fix_stale_ms: 100_000,
        ..Default::default()
    });
    commit_initial(&mut s, &b);

    // At x = 750 m (t = 10_000): remaining = 1250 m -> typical = 62_500 ms, earliest = 53_125 ms.
    // prepare_at = 10_000 + 62_500 - 60_000 = 12_500.
    let o0 = tick(&mut s, 10_000, Some(fix_xy(&b, 10_000, 75_000, 0)), vec![]);
    assert!(p1_speaks(&o0).is_empty());
    assert_eq!(o0.next_wake_mono_ms, Some(12_500));

    // At 12_500: maneuver_prepare fires with exit_right and distance_m rounded to 100 m step (1250 -> 1300)!
    let o1 = tick(&mut s, 12_500, None, vec![]);
    let sp = p1_speaks(&o1);
    assert_eq!(sp.len(), 1);
    assert_eq!(sp[0].1, TEMPLATE_MANEUVER_PREPARE);
    assert_eq!(sp[0].2["arrow"], VoiceParamValue::enum_str("exit_right"));
    assert_eq!(
        sp[0].2["distance_m"],
        VoiceParamValue::from(round_distance_m(1_250))
    );
    assert_eq!(sp[0].2["distance_m"], VoiceParamValue::int(1_300));

    // Motorway maneuver_now: 10_000 + earliest(53_125) - 20_000 = 43_125.
    assert_eq!(o1.next_wake_mono_ms, Some(43_125));
    let o_pre = tick(&mut s, 43_124, None, vec![]);
    assert!(p1_speaks(&o_pre).is_empty());
    let o_now = tick(&mut s, 43_125, None, vec![]);
    let sp_now = p1_speaks(&o_now);
    assert_eq!(sp_now.len(), 1);
    assert_eq!(sp_now[0].1, TEMPLATE_MANEUVER_NOW);
    assert_eq!(
        sp_now[0].2["arrow"],
        VoiceParamValue::enum_str("exit_right")
    );
}

/// 3. Arriving faster than typical: `maneuver_now` is judged by `eta_range.earliest` (not `typical`),
///    so even when actual travel is 15% faster than typical, `maneuver_now` is NOT delayed.
#[test]
fn maneuver_now_uses_earliest_so_faster_arrival_is_never_late() {
    // 1000 m ordinary road at 10 m/s: Left at 600 m, Arrive at 1000 m.
    let b = build_route(
        1_000,
        10,
        None,
        vec![
            (0, 600, Arrow::Left, false),
            (1, 1_000, Arrow::Arrive, false),
        ],
        vec![],
    );
    let mut s = Session::new(SessionConfig {
        fix_stale_ms: 100_000,
        eta_earliest_permille: 850,
        ..Default::default()
    });
    commit_initial(&mut s, &b);

    // Prepare first at x = 300 m (typical = 30 s).
    let o_prep = tick(&mut s, 10_000, Some(fix_xy(&b, 10_000, 30_000, 0)), vec![]);
    assert_eq!(p1_speaks(&o_prep)[0].1, TEMPLATE_MANEUVER_PREPARE);
    let prep_tok = p1_speaks(&o_prep)[0].0.to_owned();

    // Vehicle approaches at x = 510 m (90 m from turn):
    //   typical  = 9_000 ms (> 8_000 ms -> typical would NOT fire yet!)
    //   earliest = 9_000 * 850 / 1000 = 7_650 ms (<= 8_000 ms -> MUST fire immediately!)
    let o_now = tick(
        &mut s,
        20_000,
        Some(fix_xy(&b, 20_000, 51_000, 0)),
        vec![Event {
            at_mono_ms: 19_000,
            body: EventBody::TtsDone { token: prep_tok },
        }],
    );
    let h = o_now.horizon.as_ref().unwrap();
    let eta = h.upcoming[0].eta_range_ms.unwrap();
    assert!(eta.typical > 8_000, "typical {} > 8000", eta.typical);
    assert!(eta.earliest <= 8_000, "earliest {} <= 8000", eta.earliest);
    let sp = p1_speaks(&o_now);
    assert_eq!(sp.len(), 1);
    assert_eq!(sp[0].1, TEMPLATE_MANEUVER_NOW);
    assert_eq!(sp[0].2["arrow"], VoiceParamValue::enum_str("left"));
}

/// 4. Grouped consecutive maneuvers (`group_id` shared by M0 & M1):
///    combined into ONE `maneuver_prepare` (`then_arrow` + `then_distance_m`) and ONE `maneuver_now`
///    (`then_arrow`), and M1 is NOT re-spoken after passing M0.
#[test]
fn grouped_maneuvers_speak_once_combined_and_do_not_repeat_second() {
    // 1000 m city road at 10 m/s:
    //   ord 0: Right at 500 m
    //   ord 1: Left at 600 m (100 m after ord 0 <= 120 m -> same group_id = ord 0!)
    //   ord 2: Arrive at 1000 m
    let b = build_route(
        1_000,
        10,
        None,
        vec![
            (0, 500, Arrow::Right, false),
            (1, 600, Arrow::Left, false),
            (2, 1_000, Arrow::Arrive, false),
        ],
        vec![],
    );
    let mut s = Session::new(SessionConfig {
        fix_stale_ms: 100_000,
        ..Default::default()
    });
    commit_initial(&mut s, &b);

    // At x = 200 m (300 m = 30 s before ord 0): combined maneuver_prepare!
    let o_prep = tick(&mut s, 10_000, Some(fix_xy(&b, 10_000, 20_000, 0)), vec![]);
    let h = o_prep.horizon.as_ref().unwrap();
    assert!(h.upcoming[0].group_id.is_some());
    assert_eq!(h.upcoming[0].group_id, h.upcoming[1].group_id);

    let sp = p1_speaks(&o_prep);
    assert_eq!(sp.len(), 1);
    assert_eq!(sp[0].1, TEMPLATE_MANEUVER_PREPARE);
    assert_eq!(sp[0].2["arrow"], VoiceParamValue::enum_str("right"));
    assert_eq!(sp[0].2["distance_m"], VoiceParamValue::int(300));
    assert_eq!(sp[0].2["then_arrow"], VoiceParamValue::enum_str("left"));
    assert_eq!(sp[0].2["then_distance_m"], VoiceParamValue::int(100));
    let prep_tok = sp[0].0.to_owned();

    // At x = 420 m (80 m before ord 0, earliest = 6.8 s <= 8 s): combined maneuver_now!
    let o_now = tick(
        &mut s,
        20_000,
        Some(fix_xy(&b, 20_000, 42_000, 0)),
        vec![Event {
            at_mono_ms: 15_000,
            body: EventBody::TtsDone { token: prep_tok },
        }],
    );
    let sp_now = p1_speaks(&o_now);
    assert_eq!(sp_now.len(), 1);
    assert_eq!(sp_now[0].1, TEMPLATE_MANEUVER_NOW);
    assert_eq!(sp_now[0].2["arrow"], VoiceParamValue::enum_str("right"));
    assert_eq!(sp_now[0].2["then_arrow"], VoiceParamValue::enum_str("left"));
    assert!(!sp_now[0].2.contains_key("then_distance_m"));
    let now_tok = sp_now[0].0.to_owned();

    // Pass ord 0 (2 fixes >= 500 m, still before ord 1 at 600 m): ord 1 becomes upcoming[0],
    // sharing the SAME group_id -> must NOT speak ord 1 again!
    let _ = tick(
        &mut s,
        25_000,
        Some(fix_xy(&b, 25_000, 51_000, 0)),
        vec![Event {
            at_mono_ms: 22_000,
            body: EventBody::TtsDone { token: now_tok },
        }],
    );
    let o_m1 = tick(&mut s, 26_000, Some(fix_xy(&b, 26_000, 55_000, 0)), vec![]);
    let h_m1 = o_m1.horizon.as_ref().unwrap();
    assert_eq!(h_m1.upcoming[0].maneuver.id.ordinal, 1);
    assert!(
        p1_speaks(&o_m1).is_empty(),
        "second maneuver of already-spoken group must not repeat"
    );
}

/// 5. P1 preempts Speaking P3 (`Stop` before P1 `Speak` + `save_for_later{interrupted}`)
///    AND P1 preempts active P2 (`Stop` before P1 `Speak`).
#[test]
fn p1_preempts_p3_and_p2_with_stop_before_speak() {
    // 5000 m route at 10 m/s (500 s): Left at 2000 m, Arrive at 5000 m; POI at 3000 m.
    let b = build_route(
        5_000,
        10,
        None,
        vec![
            (0, 2_000, Arrow::Left, false),
            (1, 5_000, Arrow::Arrive, false),
        ],
        vec![json!({
            "poi_id": "poi-castle",
            "along_route_cm": 300_000,
            "versions": [
                {"kind": "short", "content_ref": "pack:castle:short", "duration_ms": 10_000},
                {"kind": "summary", "content_ref": "pack:castle:summary", "duration_ms": 5_000}
            ]
        })],
    );
    let mut s = Session::new(SessionConfig {
        fix_stale_ms: 100_000,
        ..Default::default()
    });
    commit_initial(&mut s, &b);

    // At x = 1500 m (50 s before Left): inside POI corridor [1000 m, 2500 m], plenty of time -> P3 speaks!
    let o0 = tick(
        &mut s,
        10_000,
        Some(fix_xy(&b, 10_000, 150_000, 0)),
        vec![Event {
            at_mono_ms: 10_000,
            body: EventBody::HistoryConsent { on: true },
        }],
    );
    let p3_tok = o0
        .voice_cmds
        .iter()
        .find_map(|c| match c {
            VoiceCmd::SpeakContent { token, .. } => Some(token.clone()),
            _ => None,
        })
        .expect("P3 must start speaking");
    assert_eq!(
        s.history_poi_state("poi-castle"),
        Some(&PoiState::Speaking {
            token: p3_tok.clone(),
            started_at_mono_ms: 10_000
        })
    );

    // Now trigger a P2 (`undo_unavailable`) via refused CXL while P3 is not targeted, wait:
    // Actually trigger P2 via a refused `user_tap{undo}` so P2 is active too!
    let o_p2 = tick(
        &mut s,
        11_000,
        None,
        vec![Event {
            at_mono_ms: 11_000,
            body: EventBody::UserTap {
                target_id: "nonexistent".into(),
                action: contracts::tick::TapAction::Undo,
            },
        }],
    );
    let p2_tok = o_p2
        .voice_cmds
        .iter()
        .find_map(|c| match c {
            VoiceCmd::Speak {
                token,
                priority: VoicePriority::P2,
                template_id,
                ..
            } if template_id == "undo_unavailable" => Some(token.clone()),
            _ => None,
        })
        .expect("P2 undo_unavailable must fire");

    // Advance to x = 1700 m (30 s before Left -> P1 maneuver_prepare fires!):
    // Both P2 and P3 MUST receive Stop BEFORE P1 Speak, and P3 gets save_for_later{interrupted}!
    let o_p1 = tick(&mut s, 20_000, Some(fix_xy(&b, 20_000, 170_000, 0)), vec![]);
    let stop_idx_p2 = o_p1
        .voice_cmds
        .iter()
        .position(|c| matches!(c, VoiceCmd::Stop { token } if *token == p2_tok))
        .expect("P2 must be stopped by P1");
    let stop_idx_p3 = o_p1
        .voice_cmds
        .iter()
        .position(|c| matches!(c, VoiceCmd::Stop { token } if *token == p3_tok))
        .expect("P3 must be stopped by P1");
    let speak_idx_p1 = o_p1
        .voice_cmds
        .iter()
        .position(|c| {
            matches!(
                c,
                VoiceCmd::Speak {
                    priority: VoicePriority::P1,
                    template_id,
                    ..
                } if template_id == TEMPLATE_MANEUVER_PREPARE
            )
        })
        .expect("P1 maneuver_prepare must speak");
    assert!(
        stop_idx_p2 < speak_idx_p1,
        "Stop(P2) must precede Speak(P1)"
    );
    assert!(
        stop_idx_p3 < speak_idx_p1,
        "Stop(P3) must precede Speak(P1)"
    );
    assert!(o_p1.ui_cmds.contains(&UiCmd::SaveForLater {
        poi_id: "poi-castle".into(),
        reason: SaveForLaterReason::Interrupted
    }));
}

/// 6. Route change stops active old-revision P1 and emits ZERO old-revision utterances afterwards,
///    and covers all 4 `route_changed` reasons (`reroute`, `avoid`, `override`, `undo`) with signed `delta_eta_s`.
#[test]
fn route_changed_all_four_reasons_signed_delta_and_zero_old_revision_speech() {
    // ---- (a) reroute (with active old-rev P1 stopped & negative delta_eta_s when shorter) ----
    let b1 = build_route(
        1_000,
        10,
        None,
        vec![
            (0, 500, Arrow::Right, false),
            (1, 1_000, Arrow::Arrive, false),
        ],
        vec![],
    );
    let mut s = Session::new(SessionConfig {
        fix_stale_ms: 100_000,
        ..Default::default()
    });
    let rk1 = commit_initial(&mut s, &b1);
    assert_eq!(rk1.route_revision.0, 1);

    // At x = 200 m (remaining = 80 s), maneuver_prepare fires for rev 1 (not yet TtsDone!).
    let o_prep = tick(&mut s, 10_000, Some(fix_xy(&b1, 10_000, 20_000, 0)), vec![]);
    let rev1_tok = p1_speaks(&o_prep)[0].0.to_owned();
    assert_eq!(p1_token_route_revision(&rev1_tok), Some(1));

    // Confirm off-route (3 fixes 40 m north) -> reroute starts.
    let _ = tick(
        &mut s,
        11_000,
        Some(fix_xy(&b1, 11_000, 21_000, 4_000)),
        vec![],
    );
    let _ = tick(
        &mut s,
        12_000,
        Some(fix_xy(&b1, 12_000, 22_000, 4_000)),
        vec![],
    );
    let o_off = tick(
        &mut s,
        13_000,
        Some(fix_xy(&b1, 13_000, 23_000, 4_000)),
        vec![],
    );
    assert_eq!(
        o_off.horizon.as_ref().unwrap().status,
        HorizonStatus::Rerouting
    );
    // Active rev-1 maneuver P1 stopped on off-route!
    assert!(stops(&o_off).contains(&rev1_tok.as_str()));
    let reroute_req_id = o_off
        .planner_cmds
        .iter()
        .find_map(|c| match c {
            PlannerCmd::Start {
                req_id,
                priority: SearchPriority::Reroute,
                ..
            } => Some(req_id.clone()),
            _ => None,
        })
        .unwrap();

    // Reroute finishes ok -> commit issued.
    let o_fin = tick(
        &mut s,
        14_000,
        None,
        vec![Event {
            at_mono_ms: 14_000,
            body: EventBody::SearchFinished {
                req_id: reroute_req_id.clone(),
                route_key: rk1.clone(),
                graph_version: rk1.graph_version.clone(),
                outcome: contracts::tick::SearchOutcome::Ok,
                facts_ref: Some("f-r".into()),
                base_facts_ref: None,
                engine_ms: 500,
            },
        }],
    );
    assert!(o_fin
        .planner_cmds
        .iter()
        .any(|c| matches!(c, PlannerCmd::Commit { req_id, .. } if *req_id == reroute_req_id)));

    // Commit a 30 s FASTER route (old remaining = 80 s, new eta = 50 s -> delta_eta_s = -30).
    let b2 = build_alt_route(&b1, 2, 0, -30_000, vec![(0, 800, Arrow::Arrive)]);
    let rk2 = s
        .route_commit(&RouteCommitRequest {
            req_id: reroute_req_id,
            expected_route_key: Some(rk1),
            bundle: b2.clone(),
            accepted_avoid_transitions: None,
        })
        .unwrap()
        .route_key;
    assert_eq!(rk2.route_revision.0, 2);

    let o_rc = tick(&mut s, 15_000, None, vec![]);
    let sp_rc = p1_speaks(&o_rc);
    assert_eq!(sp_rc.len(), 1);
    assert_eq!(sp_rc[0].1, TEMPLATE_ROUTE_CHANGED);
    assert_eq!(sp_rc[0].2["reason"], VoiceParamValue::enum_str("reroute"));
    assert_eq!(sp_rc[0].2["delta_eta_s"], VoiceParamValue::int(-30));
    assert_eq!(p1_token_route_revision(sp_rc[0].0), Some(2));
    // Verify ZERO rev-1 utterances ever appear after commit.
    for cmd in &o_rc.voice_cmds {
        if let VoiceCmd::Speak { token, .. } = cmd {
            assert_eq!(p1_token_route_revision(token), Some(2));
        }
    }

    // ---- (b) avoid + (c) undo (positive delta on avoid, negated delta on undo) ----
    let orig = build_route(
        1_500,
        10,
        None,
        vec![
            (0, 800, Arrow::Right, true), // unprotected right -> avoid target
            (1, 1_500, Arrow::Arrive, false),
        ],
        vec![],
    );
    let mut sa = Session::new(SessionConfig {
        fix_stale_ms: 100_000,
        avoid_chip_lookahead: true,
        ..Default::default()
    });
    let rk_a1 = commit_initial(&mut sa, &orig);

    // Track at x = 100 m (140 s remaining; right at 800 m is 70 s away -> triggers avoid chip!).
    let o_t = tick(
        &mut sa,
        10_000,
        Some(fix_xy(&orig, 10_000, 10_000, 0)),
        vec![],
    );
    let avoid_req = o_t
        .planner_cmds
        .iter()
        .find_map(|c| match c {
            PlannerCmd::Start {
                req_id,
                priority: SearchPriority::AvoidChip,
                ..
            } => Some(req_id.clone()),
            _ => None,
        })
        .expect("avoid chip search must start");

    let _ = tick(
        &mut sa,
        10_500,
        None,
        vec![Event {
            at_mono_ms: 10_500,
            body: EventBody::SearchFinished {
                req_id: avoid_req.clone(),
                route_key: rk_a1.clone(),
                graph_version: rk_a1.graph_version.clone(),
                outcome: contracts::tick::SearchOutcome::Ok,
                facts_ref: Some("f-alt".into()),
                base_facts_ref: Some("f-base".into()),
                engine_ms: 300,
            },
        }],
    );
    let offer = match sa.avoid_offer_eval(&AvoidOfferEvalRequest {
        req_id: avoid_req.clone(),
        now_mono_ms: 10_600,
        alt_facts: make_facts(&rk_a1.graph_version, 175_000, 0),
        base_facts: make_facts(&rk_a1.graph_version, 140_000, 1),
        max_detour_ratio_permille: None,
    }) {
        AvoidOfferEvalResult::Offered { avoid_offer } => avoid_offer,
        other => panic!("expected Offered, got {other:?}"),
    };

    // Consent via tap -> commit issued.
    let o_con = tick(
        &mut sa,
        11_000,
        None,
        vec![Event {
            at_mono_ms: 11_000,
            body: EventBody::UserTap {
                target_id: offer.offer_id.clone(),
                action: contracts::tick::TapAction::Avoid,
            },
        }],
    );
    let undo_req_id = o_con
        .planner_cmds
        .iter()
        .find_map(|c| match c {
            PlannerCmd::Commit { undo_req_id, .. } => undo_req_id.clone(),
            _ => None,
        })
        .unwrap();

    // Commit avoid route (+45 s longer than 140 s remaining -> 185 s; shares first 3 edges then diverges).
    let avoid_bundle = build_alt_route(&orig, 1, 3, 45_000, vec![(0, 1_400, Arrow::Arrive)]);
    let rk_a2 = sa
        .route_commit(&RouteCommitRequest {
            req_id: avoid_req,
            expected_route_key: Some(rk_a1),
            bundle: avoid_bundle.clone(),
            accepted_avoid_transitions: None,
        })
        .unwrap()
        .route_key;
    assert_eq!(rk_a2.route_revision.0, 2);

    // Next tick emits route_changed{reason: "avoid", delta_eta_s: 45} and aligns before divergence.
    let o_av = tick(
        &mut sa,
        12_000,
        Some(fix_xy(&avoid_bundle, 12_000, 5_000, 0)),
        vec![],
    );
    let sp_av = p1_speaks(&o_av);
    assert_eq!(sp_av.len(), 1);
    assert_eq!(sp_av[0].1, TEMPLATE_ROUTE_CHANGED);
    assert_eq!(sp_av[0].2["reason"], VoiceParamValue::enum_str("avoid"));
    assert_eq!(sp_av[0].2["delta_eta_s"], VoiceParamValue::int(45));
    let av_tok = sp_av[0].0.to_owned();

    // Within 5 s and before divergence -> tap undo ("戻して")!
    let o_un = tick(
        &mut sa,
        13_000,
        None,
        vec![Event {
            at_mono_ms: 13_000,
            body: EventBody::UserTap {
                target_id: offer.offer_id,
                action: contracts::tick::TapAction::Undo,
            },
        }],
    );
    assert!(o_un
        .planner_cmds
        .iter()
        .any(|c| matches!(c, PlannerCmd::Commit { req_id, .. } if *req_id == undo_req_id)));

    // Commit original route back -> rev 3; stops active rev-2 route_changed and emits reason: "undo", delta_eta_s: -45!
    let rk_a3 = sa
        .route_commit(&RouteCommitRequest {
            req_id: undo_req_id,
            expected_route_key: Some(rk_a2),
            bundle: orig.clone(),
            accepted_avoid_transitions: None,
        })
        .unwrap()
        .route_key;
    assert_eq!(rk_a3.route_revision.0, 3);

    let o_undone = tick(&mut sa, 13_500, None, vec![]);
    assert!(stops(&o_undone).contains(&av_tok.as_str()));
    let sp_un = p1_speaks(&o_undone);
    assert_eq!(sp_un.len(), 1);
    assert_eq!(sp_un[0].1, TEMPLATE_ROUTE_CHANGED);
    assert_eq!(sp_un[0].2["reason"], VoiceParamValue::enum_str("undo"));
    assert_eq!(sp_un[0].2["delta_eta_s"], VoiceParamValue::int(-45));
    assert_eq!(p1_token_route_revision(sp_un[0].0), Some(3));

    // ---- (d) override ----
    let mut so = Session::new(SessionConfig {
        fix_stale_ms: 100_000,
        ..Default::default()
    });
    let rk_o1 = commit_initial(&mut so, &orig);
    let _ = tick(
        &mut so,
        10_000,
        Some(fix_xy(&orig, 10_000, 10_000, 0)),
        vec![],
    );
    let val = so
        .validate_override(ValidateOverrideRequest {
            code_line: "OVR rc=H".into(),
            contract: contracts::override_types::IntentContract {
                schema_version: contracts::override_types::SchemaV1,
                intent_contract_id: "ic-1".into(),
                route_key: rk_o1.clone(),
                profile: contracts::override_types::IntentProfile::default(),
            },
            utterance_id: "u1".into(),
            utterance_mono_ms: 10_100,
            ref_frame_seq: so.frame_seq(),
            pending_offer_id: None,
        })
        .unwrap();
    let override_id = match val {
        ValidateOverrideResult::Applied { override_id, .. } => override_id,
        other => panic!("expected Applied, got {other:?}"),
    };
    let o_start = tick(&mut so, 10_200, None, vec![]);
    let ovr_req = o_start
        .planner_cmds
        .iter()
        .find_map(|c| match c {
            PlannerCmd::Start {
                req_id,
                priority: SearchPriority::Override,
                ..
            } => Some(req_id.clone()),
            _ => None,
        })
        .unwrap();
    let _ = tick(
        &mut so,
        10_500,
        None,
        vec![Event {
            at_mono_ms: 10_500,
            body: EventBody::SearchFinished {
                req_id: ovr_req.clone(),
                route_key: rk_o1.clone(),
                graph_version: rk_o1.graph_version.clone(),
                outcome: contracts::tick::SearchOutcome::Ok,
                facts_ref: Some("f-oa".into()),
                base_facts_ref: Some("f-ob".into()),
                engine_ms: 200,
            },
        }],
    );
    assert!(matches!(
        so.avoid_offer_eval(&AvoidOfferEvalRequest {
            req_id: ovr_req.clone(),
            now_mono_ms: 10_600,
            alt_facts: make_facts(&rk_o1.graph_version, 160_000, 0),
            base_facts: make_facts(&rk_o1.graph_version, 140_000, 1),
            max_detour_ratio_permille: None,
        }),
        AvoidOfferEvalResult::OverrideOffered { .. }
    ));
    let _ = tick(&mut so, 10_700, None, vec![]);
    let o_oc = tick(
        &mut so,
        11_000,
        None,
        vec![Event {
            at_mono_ms: 11_000,
            body: EventBody::UserTap {
                target_id: override_id,
                action: contracts::tick::TapAction::Confirm,
            },
        }],
    );
    assert!(o_oc
        .planner_cmds
        .iter()
        .any(|c| matches!(c, PlannerCmd::Commit { req_id, .. } if *req_id == ovr_req)));

    // Commit override route (+20 s longer than 140 s remaining).
    let ovr_bundle = build_alt_route(&orig, 1, 3, 20_000, vec![(0, 1_400, Arrow::Arrive)]);
    let rk_o2 = so
        .route_commit(&RouteCommitRequest {
            req_id: ovr_req,
            expected_route_key: Some(rk_o1),
            bundle: ovr_bundle,
            accepted_avoid_transitions: None,
        })
        .unwrap()
        .route_key;
    assert_eq!(rk_o2.route_revision.0, 2);
    let o_ovr_rc = tick(&mut so, 11_500, None, vec![]);
    let sp_ovr = p1_speaks(&o_ovr_rc);
    assert_eq!(sp_ovr.len(), 1);
    assert_eq!(sp_ovr[0].1, TEMPLATE_ROUTE_CHANGED);
    assert_eq!(sp_ovr[0].2["reason"], VoiceParamValue::enum_str("override"));
    assert_eq!(sp_ovr[0].2["delta_eta_s"], VoiceParamValue::int(20));
    assert_eq!(p1_token_route_revision(sp_ovr[0].0), Some(2));
}

/// 7. Gate 7 single-source check: every P1 maneuver utterance ID matches the current screen
///    `horizon.upcoming[0].maneuver.id` 100%, with 0 old-revision utterances across a mid-route switch.
#[test]
fn gate7_ui_and_voice_maneuver_ids_match_100_percent() {
    let mut b1 = build_route(
        1_500,
        10,
        None,
        vec![
            (0, 400, Arrow::Right, false),
            (1, 900, Arrow::Roundabout, false),
            (2, 1_500, Arrow::Arrive, false),
        ],
        vec![],
    );
    b1.legs[0].maneuvers[1].roundabout_exit_number = Some(2);
    let mut s = Session::new(SessionConfig::default());
    let rk1 = commit_initial(&mut s, &b1);

    let mut current_horizon: Option<ManeuverHorizon> = None;
    let mut total_maneuver_speaks = 0usize;
    let mut matched_maneuver_speaks = 0usize;
    let mut seen_stages = std::collections::BTreeSet::new();

    // Drive along b1 from x = 0 to 1500 m in 1 s / 10 m steps.
    for step in 0..=155u64 {
        let now = 1_000 + step * 1_000;
        let x_cm = (step * 1_000).min(150_000) as i64;
        let out = tick(&mut s, now, Some(fix_xy(&b1, now, x_cm, 0)), vec![]);
        if let Some(h) = out.horizon.clone() {
            current_horizon = Some(h);
        }
        for cmd in &out.voice_cmds {
            if let VoiceCmd::Speak {
                token,
                priority: VoicePriority::P1,
                template_id,
                params,
            } = cmd
            {
                if let Some(parsed) = parse_p1_maneuver_token(token) {
                    total_maneuver_speaks += 1;
                    let h = current_horizon.as_ref().expect("horizon present");
                    let head: &Maneuver = &h.upcoming[0].maneuver;
                    let expected_id: &ManeuverId = &head.id;
                    assert_eq!(parsed.route_revision, rk1.route_revision.0);
                    assert_eq!(
                        parsed.route_revision,
                        expected_id.route_key.route_revision.0
                    );
                    assert_eq!(parsed.leg_index, expected_id.leg_index);
                    assert_eq!(parsed.ordinal, expected_id.ordinal);
                    if template_id != TEMPLATE_ARRIVE {
                        assert_eq!(
                            params.get("arrow").and_then(VoiceParamValue::as_str),
                            Some(head.arrow.as_str())
                        );
                    }
                    assert!(
                        seen_stages.insert((
                            parsed.route_revision,
                            parsed.leg_index,
                            parsed.ordinal,
                            parsed.stage.to_owned()
                        )),
                        "duplicate P1 stage for {token}"
                    );
                    matched_maneuver_speaks += 1;
                }
            }
        }
    }

    // 2 turns * (prepare + now) + 1 arrive = 5 P1 maneuver announcements, 100% matched!
    assert_eq!(total_maneuver_speaks, 5);
    assert_eq!(matched_maneuver_speaks, total_maneuver_speaks);
}

/// 8. Jumping directly into the `maneuver_now` window skips stale `maneuver_prepare`.
#[test]
fn entering_inside_now_window_skips_stale_prepare() {
    let b = build_route(
        500,
        10,
        None,
        vec![
            (0, 200, Arrow::SlightLeft, false),
            (1, 500, Arrow::Arrive, false),
        ],
        vec![],
    );
    let mut s = Session::new(SessionConfig::default());
    commit_initial(&mut s, &b);

    // First fix is already 50 m (typical 5 s, earliest 4.25 s <= 8 s) before SlightLeft!
    let o = tick(&mut s, 10_000, Some(fix_xy(&b, 10_000, 15_000, 0)), vec![]);
    let sp = p1_speaks(&o);
    assert_eq!(sp.len(), 1);
    assert_eq!(sp[0].1, TEMPLATE_MANEUVER_NOW);
    assert_eq!(sp[0].2["arrow"], VoiceParamValue::enum_str("slight_left"));

    // Subsequent tick must NOT emit a late maneuver_prepare or duplicate maneuver_now.
    let o2 = tick(&mut s, 11_000, Some(fix_xy(&b, 11_000, 16_000, 0)), vec![]);
    assert!(p1_speaks(&o2).is_empty());
}

/// 9. Confirmed spec (1): `Arrow::as_str` and `AvoidTargetKind::as_str` are snake_case strings.
#[test]
fn arrow_and_target_kind_snake_case_strings() {
    assert_eq!(Arrow::Right.as_str(), "right");
    assert_eq!(Arrow::UTurnLeft.as_str(), "u_turn_left");
    assert_eq!(Arrow::Roundabout.as_str(), "roundabout");
    assert_eq!(Arrow::StraightDecision.as_str(), "straight_decision");
    assert_eq!(Arrow::Arrive.as_str(), "arrive");

    assert_eq!(AvoidTargetKind::RightTurn.as_str(), "right");
    assert_eq!(AvoidTargetKind::Narrow.as_str(), "narrow");
    assert_eq!(
        AvoidTargetKind::RightTurnAndNarrow.as_str(),
        "right_and_narrow"
    );
}

/// 10. Item 3 (04 §2.1 #5 & #6, 05 §5.1):
/// - Multi-leg waypoint (`arrive` + `via: true`) speaks `arrive` with `params.stop = "via"`
///   (and no `maneuver_prepare`), then continues on leg 1 to speak destination `arrive` with
///   `params.stop = "destination"`.
/// - Roundabout with `roundabout_exit_number: Some(2)` includes `params.exit_number = 2` on both
///   `maneuver_prepare` and `maneuver_now`; roundabout without exit number omits `exit_number`.
#[test]
fn voice_params_stop_for_via_and_exit_number_for_roundabout() {
    // Part A: Multi-leg via + roundabout with exit_number = 2 + destination
    let multi_json =
        include_str!("../../../../schema/fixtures/valid/route-bundle.multi-leg-via.json");
    let mut b: RouteBundle = serde_json::from_str(multi_json).unwrap();
    // Scale times to 10 m/s (1 cm = 1 ms) so prepare (30 s) and now (8 s) windows are distinct:
    // leg 0: 0..150 m (15 s) Left, 150..300 m (30 s) Arrive(via=true)
    // leg 1: 300..900 m (90 s) Roundabout(exit=2), 900..1500 m (150 s) Arrive(destination)
    b.eta_ms = 150_000;
    b.length_cm = 150_000;
    b.legs[0].length_cm = 30_000;
    b.legs[0].edges[0].cum_time_ms = 15_000;
    b.legs[0].edges[1].cum_time_ms = 30_000;
    b.legs[1].along_route_start_cm = 30_000;
    b.legs[1].length_cm = 120_000;
    b.legs[1].chunks[0].points_cm = vec![[0, 0], [60_000, 0], [120_000, 0]];
    b.legs[1].chunks[0].seg_along_cm = vec![0, 60_000, 120_000];
    b.legs[1].edges[0].length_cm = 60_000;
    b.legs[1].edges[0].cum_time_ms = 90_000;
    b.legs[1].edges[0].flags = 0; // ordinary road so prepare=30 s / now=8 s
    b.legs[1].edges[1].length_cm = 60_000;
    b.legs[1].edges[1].cum_time_ms = 150_000;
    b.legs[1].maneuvers[0].anchor.along_route_cm = 90_000;
    b.legs[1].maneuvers[1].anchor.along_route_cm = 150_000;

    let mut s = Session::new(SessionConfig {
        fix_stale_ms: 200_000,
        ..Default::default()
    });
    commit_initial(&mut s, &b);

    // Pass leg 0 Left (150 m) with 2 fixes at 160 m, 170 m -> upcoming[0] is leg 0 Arrive(via=true) at 300 m.
    // Remaining at 170 m = 130 m -> typical 13 s (<= 30 s), earliest 11.05 s (> 8 s):
    // arrive must NOT emit maneuver_prepare!
    tick(&mut s, 10_000, Some(fix_xy(&b, 10_000, 16_000, 0)), vec![]);
    let o_no_prep = tick(&mut s, 11_000, Some(fix_xy(&b, 11_000, 17_000, 0)), vec![]);
    assert!(
        p1_speaks(&o_no_prep).is_empty(),
        "via arrive must not emit maneuver_prepare"
    );

    // Move to 230 m (remaining 70 m -> earliest = 5.95 s <= 8 s) -> arrive{stop: "via"}!
    let o_via = tick(&mut s, 12_000, Some(fix_xy(&b, 12_000, 23_000, 0)), vec![]);
    let sp_via = p1_speaks(&o_via);
    assert_eq!(sp_via.len(), 1);
    assert_eq!(sp_via[0].1, TEMPLATE_ARRIVE);
    assert_eq!(sp_via[0].2.len(), 1);
    assert_eq!(sp_via[0].2["stop"], VoiceParamValue::enum_str("via"));

    // Pass leg 0 via-arrive (300 m) with 2 fixes at 350 m, 360 m -> upcoming[0] is Roundabout(exit=2) at 900 m.
    tick(&mut s, 20_000, Some(fix_xy(&b, 20_000, 35_000, 0)), vec![]);
    tick(&mut s, 21_000, Some(fix_xy(&b, 21_000, 36_000, 0)), vec![]);

    // At 650 m (remaining 250 m -> typical 25 s <= 30 s, earliest 21.25 s > 8 s) -> maneuver_prepare with exit_number=2!
    let o_rb_prep = tick(&mut s, 22_000, Some(fix_xy(&b, 22_000, 65_000, 0)), vec![]);
    let sp_rb_prep = p1_speaks(&o_rb_prep);
    assert_eq!(sp_rb_prep.len(), 1);
    assert_eq!(sp_rb_prep[0].1, TEMPLATE_MANEUVER_PREPARE);
    assert_eq!(
        sp_rb_prep[0].2["arrow"],
        VoiceParamValue::enum_str("roundabout")
    );
    assert_eq!(sp_rb_prep[0].2["exit_number"], VoiceParamValue::from(2u32));

    // At 830 m (remaining 70 m -> earliest 5.95 s <= 8 s) -> maneuver_now with exit_number=2!
    let o_rb_now = tick(&mut s, 23_000, Some(fix_xy(&b, 23_000, 83_000, 0)), vec![]);
    let sp_rb_now = p1_speaks(&o_rb_now);
    assert_eq!(sp_rb_now.len(), 1);
    assert_eq!(sp_rb_now[0].1, TEMPLATE_MANEUVER_NOW);
    assert_eq!(
        sp_rb_now[0].2["arrow"],
        VoiceParamValue::enum_str("roundabout")
    );
    assert_eq!(sp_rb_now[0].2["exit_number"], VoiceParamValue::from(2u32));

    // Pass Roundabout (900 m) -> at 1430 m (remaining 70 m to destination 1500 m) -> arrive{stop: "destination"}!
    tick(&mut s, 30_000, Some(fix_xy(&b, 30_000, 95_000, 0)), vec![]);
    tick(&mut s, 31_000, Some(fix_xy(&b, 31_000, 96_000, 0)), vec![]);
    let o_dest = tick(&mut s, 32_000, Some(fix_xy(&b, 32_000, 143_000, 0)), vec![]);
    let sp_dest = p1_speaks(&o_dest);
    assert_eq!(sp_dest.len(), 1);
    assert_eq!(sp_dest[0].1, TEMPLATE_ARRIVE);
    assert_eq!(sp_dest[0].2.len(), 1);
    assert_eq!(
        sp_dest[0].2["stop"],
        VoiceParamValue::enum_str("destination")
    );

    // Part B: Roundabout WITHOUT roundabout_exit_number -> exit_number omitted in both prepare & now!
    let b_no_exit = build_route(
        1_000,
        10,
        None,
        vec![
            (0, 600, Arrow::Roundabout, false),
            (1, 1_000, Arrow::Arrive, false),
        ],
        vec![],
    );
    assert_eq!(b_no_exit.legs[0].maneuvers[0].roundabout_exit_number, None);
    let mut s2 = Session::new(SessionConfig::default());
    commit_initial(&mut s2, &b_no_exit);
    let o_p = tick(
        &mut s2,
        10_000,
        Some(fix_xy(&b_no_exit, 10_000, 35_000, 0)),
        vec![],
    );
    let sp_p = p1_speaks(&o_p);
    assert_eq!(sp_p.len(), 1);
    assert_eq!(sp_p[0].1, TEMPLATE_MANEUVER_PREPARE);
    assert_eq!(sp_p[0].2["arrow"], VoiceParamValue::enum_str("roundabout"));
    assert!(
        !sp_p[0].2.contains_key("exit_number"),
        "exit_number must be omitted when unknown"
    );
    let o_n = tick(
        &mut s2,
        11_000,
        Some(fix_xy(&b_no_exit, 11_000, 53_000, 0)),
        vec![],
    );
    let sp_n = p1_speaks(&o_n);
    assert_eq!(sp_n.len(), 1);
    assert_eq!(sp_n[0].1, TEMPLATE_MANEUVER_NOW);
    assert_eq!(sp_n[0].2["arrow"], VoiceParamValue::enum_str("roundabout"));
    assert!(
        !sp_n[0].2.contains_key("exit_number"),
        "exit_number must be omitted when unknown"
    );
}

/// Item 7 (05 §5.1): even with an 80-char `trip_id`, every generated P1/P2 `utterance_token`
/// is `1..=64` chars and strictly unique (never reused) across the session.
#[test]
fn utterance_tokens_stay_within_64_chars_and_unique_for_long_trip_id() {
    use std::collections::BTreeSet;

    let mut b = build_route(
        1_000,
        10,
        None,
        vec![
            (0, 600, Arrow::Right, false),
            (1, 1_000, Arrow::Arrive, false),
        ],
        vec![],
    );
    let long_trip = "trip-".to_owned() + &"x".repeat(80);
    b.route_key.trip_id = long_trip.clone();
    for leg in &mut b.legs {
        for m in &mut leg.maneuvers {
            m.id.route_key.trip_id = long_trip.clone();
        }
    }

    let mut s = Session::new(SessionConfig::default());
    let rk1 = commit_initial(&mut s, &b);
    let mut seen = BTreeSet::new();

    let mut check_tokens = |o: &TickOutput| {
        for cmd in &o.voice_cmds {
            let tok = match cmd {
                VoiceCmd::Speak { token, .. } | VoiceCmd::SpeakContent { token, .. } => token,
                VoiceCmd::Stop { token } => {
                    assert!(
                        !token.is_empty() && token.chars().count() <= 64,
                        "stop token len={}: {token}",
                        token.chars().count()
                    );
                    continue;
                }
            };
            assert!(
                !tok.is_empty() && tok.chars().count() <= 64,
                "speak token len={}: {tok}",
                tok.chars().count()
            );
            assert!(seen.insert(tok.clone()), "token reused in session: {tok}");
        }
    };

    // P1 prepare -> P1 now -> P1 arrive
    let o1 = tick(&mut s, 10_000, Some(fix_xy(&b, 10_000, 35_000, 0)), vec![]);
    check_tokens(&o1);
    let o2 = tick(&mut s, 11_000, Some(fix_xy(&b, 11_000, 53_000, 0)), vec![]);
    check_tokens(&o2);
    tick(&mut s, 12_000, Some(fix_xy(&b, 12_000, 65_000, 0)), vec![]);
    tick(&mut s, 13_000, Some(fix_xy(&b, 13_000, 66_000, 0)), vec![]);
    let o3 = tick(&mut s, 14_000, Some(fix_xy(&b, 14_000, 93_000, 0)), vec![]);
    check_tokens(&o3);

    // P1 route_changed on replacement with the same 85-char trip_id
    let b2 = build_alt_route(&b, 1, 0, 15_000, vec![(0, 800, Arrow::Arrive)]);
    s.issue_commit_for_test("r-long", rk1.clone());
    s.route_commit(&RouteCommitRequest {
        req_id: "r-long".into(),
        expected_route_key: Some(rk1),
        bundle: b2,
        accepted_avoid_transitions: None,
    })
    .unwrap();
    let o4 = tick(&mut s, 15_000, None, vec![]);
    check_tokens(&o4);
    assert!(
        seen.len() >= 4,
        "expected >= 4 unique P1 tokens, got {}",
        seen.len()
    );
}
