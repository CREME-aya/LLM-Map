//! P2 fixed-template voice tests for `override_confirm` and `avoid_chip`
//! (docs 04 §4.3, 03 §4.2, 05 §5, 05 §5.1, 07 §1).
//!
//! Covers:
//! 1. `override_confirm` emitted on the same tick as `ui_cmds: show_confirm` with signed
//!    `delta_eta_s` (positive, negative, zero), and `Stop` on every dismiss path
//!    (`expired`, `cancelled` via dict CXL / SLM NO / SLM CXL, `superseded`, `route_changed`,
//!    and no redundant `Stop` after `tts_done`).
//! 2. `avoid_chip` 20 s deadline boundary (`d - 1 ms` displays & speaks; `d` and `d + 1 ms`
//!    produce 0 display and 0 new speak; late wake timer never resurrects).
//! 3. `avoid_chip` ~60 s preannouncement timer (`next_wake_mono_ms`), wire JSON & params
//!    (`delta_eta_s` signed i32, `target_kind`: `right` / `narrow` / `right_and_narrow`),
//!    unchanged `AvoidSummary.delta_eta_ms`, single emission across repeated ticks, and
//!    `Stop` on expiry / cancel / off-route.
//! 4. 1-trip voice cap (max 5): 6 spaced valid offers -> 1..=5 speak once each, 6th displays
//!    with 0 voice; persists across `reroute`, `avoid`, `override`, and `undo` commits in the
//!    same trip; resets in a new trip (`Session`); `override_confirm` does not consume it.
//! 5. Route revision change: old offer active (both before speaking and while speaking) ->
//!    `Stop` on old token, late timer / old `search_finished` / old `avoid_offer_eval` /
//!    old consent produce 0 old-revision display, 0 old P2 speak, 0 commit; new revision's
//!    valid chip works normally; simultaneous P1 respects 05 §5 priority (`P1 > P2`).
//! 6. Every canonical `template_id` in `drive-core` (and emitted at runtime) is listed in
//!    the `05 §5.1` table in `docs/specs/05-inference-tier-and-audio.md`.
use contracts::facts::{AvoidOfferEvalRequest, AvoidOfferEvalResult, CandidateFacts};
use contracts::horizon::{Arrow, HorizonStatus, ManeuverHorizon};
use contracts::override_types::{
    IntentContract, IntentProfile, SchemaV1, ValidateOverrideRequest, ValidateOverrideResult,
};
use contracts::route::{RouteBundle, RouteCommitRequest};
use contracts::tick::{
    DismissReason, Event, EventBody, Fix, PlannerCmd, SearchOutcome, SearchPriority, TapAction,
    TextClass, TickInput, TickOutput, UiCmd, VoiceCmd, VoiceParamValue, VoicePriority,
};
use contracts::{RouteKey, U64Str};
use drive_core::avoid::{
    AvoidState, AvoidTargetKind, AVOID_TEMPLATE_ID, OVERRIDE_CONFIRM_TEMPLATE_ID,
    OVERRIDE_NO_ROUTE_TEMPLATE_ID, UNDO_UNAVAILABLE_TEMPLATE_ID,
};
use drive_core::voice::{
    p2_token_route_revision, CANONICAL_TEMPLATE_IDS, TEMPLATE_AVOID_CHIP,
    TEMPLATE_MANEUVER_PREPARE, TEMPLATE_OVERRIDE_CONFIRM, TEMPLATE_ROUTE_CHANGED,
};
use drive_core::{Session, SessionConfig};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

// ---- route & fixture helpers -------------------------------------------------------------

#[derive(Clone, Copy)]
enum ManeuverSpec {
    Plain(Arrow),
    RightUnprotected,
    Narrow,
    RightAndNarrow,
}

/// Straight eastbound route with 100 m segments at `speed_m_s` (e.g. 10 m/s = 10 s / 100 m).
fn build_route(
    total_m: u32,
    speed_m_s: u32,
    maneuvers: Vec<(u32, u32, ManeuverSpec)>, // (ordinal, along_m, spec)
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
        edges.push(json!({
            "edge_id": (1_000 + i).to_string(),
            "from_pt": i,
            "to_pt": i + 1,
            "length_cm": step_m * 100,
            "cum_time_ms": cum_ms,
            "flags": 0
        }));
    }
    let rk = json!({
        "trip_id": "t-p2",
        "trip_revision": "1",
        "route_revision": "0",
        "graph_version": "jp-2026.11.0"
    });
    let ms: Vec<Value> = maneuvers
        .into_iter()
        .map(|(ord, along_m, spec)| {
            let shape_idx = along_m / step_m;
            let (arrow, crossing, sig, dep_width) = match spec {
                ManeuverSpec::Plain(a) => (
                    a,
                    json!({"kind": "confirmed", "value": "no_crossing", "source_ref": "osm:n0"}),
                    json!({"kind": "unknown", "reason": "missing"}),
                    json!({"kind": "unknown", "reason": "missing"}),
                ),
                ManeuverSpec::RightUnprotected => (
                    Arrow::Right,
                    json!({"kind": "confirmed", "value": "across_oncoming", "source_ref": "osm:n1"}),
                    json!({"kind": "confirmed", "value": "absent", "source_ref": "osm:n1"}),
                    json!({"kind": "unknown", "reason": "missing"}),
                ),
                ManeuverSpec::Narrow => (
                    Arrow::Left,
                    json!({"kind": "confirmed", "value": "no_crossing", "source_ref": "osm:n2"}),
                    json!({"kind": "unknown", "reason": "missing"}),
                    json!({"kind": "confirmed", "value": 3_000, "source_ref": "osm:w2"}),
                ),
                ManeuverSpec::RightAndNarrow => (
                    Arrow::Right,
                    json!({"kind": "confirmed", "value": "across_oncoming", "source_ref": "osm:n3"}),
                    json!({"kind": "confirmed", "value": "absent", "source_ref": "osm:n3"}),
                    json!({"kind": "confirmed", "value": 3_200, "source_ref": "osm:w3"}),
                ),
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
                "departure_width_mm": dep_width,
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
        }]
    }))
    .unwrap()
}

/// Alternate route starting at `start_edge` (sharing `shared_edges`, then diverging to new
/// edge IDs >= `alt_edge_base`) with custom maneuvers.
fn build_alt_route(
    orig: &RouteBundle,
    start_edge: usize,
    shared_edges: usize,
    alt_edge_base: u64,
    extra_eta_ms: i64,
    maneuvers: Vec<(u32, u32, ManeuverSpec)>,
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
            alt_edge_base + i as u64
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
        .map(|(ord, along_m, spec)| {
            let (arrow, crossing, sig, dep_width) = match spec {
                ManeuverSpec::Plain(a) => (
                    a,
                    json!({"kind": "confirmed", "value": "no_crossing", "source_ref": "osm:n0"}),
                    json!({"kind": "unknown", "reason": "missing"}),
                    json!({"kind": "unknown", "reason": "missing"}),
                ),
                ManeuverSpec::RightUnprotected => (
                    Arrow::Right,
                    json!({"kind": "confirmed", "value": "across_oncoming", "source_ref": "osm:n1"}),
                    json!({"kind": "confirmed", "value": "absent", "source_ref": "osm:n1"}),
                    json!({"kind": "unknown", "reason": "missing"}),
                ),
                ManeuverSpec::Narrow => (
                    Arrow::Left,
                    json!({"kind": "confirmed", "value": "no_crossing", "source_ref": "osm:n2"}),
                    json!({"kind": "unknown", "reason": "missing"}),
                    json!({"kind": "confirmed", "value": 3_000, "source_ref": "osm:w2"}),
                ),
                ManeuverSpec::RightAndNarrow => (
                    Arrow::Right,
                    json!({"kind": "confirmed", "value": "across_oncoming", "source_ref": "osm:n3"}),
                    json!({"kind": "confirmed", "value": "absent", "source_ref": "osm:n3"}),
                    json!({"kind": "confirmed", "value": 3_200, "source_ref": "osm:w3"}),
                ),
            };
            json!({
                "id": {"route_key": rk, "leg_index": 0, "ordinal": ord},
                "anchor": {
                    "leg_index": 0,
                    "leg_shape_index": along_m / 100,
                    "along_route_cm": along_m * 100
                },
                "arrow": serde_json::to_value(arrow).unwrap(),
                "side_of_traffic": "left",
                "crossing": crossing,
                "approach_signal": sig,
                "right_turn_protection": {"kind": "unknown", "reason": "missing"},
                "approach_width_mm": {"kind": "unknown", "reason": "missing"},
                "departure_width_mm": dep_width,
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

fn make_facts(
    graph_version: &str,
    eta_ms: u64,
    right_unprotected: u64,
    narrow_confirmed: u64,
) -> CandidateFacts {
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
    f.narrow_m.confirmed = narrow_confirmed;
    f.narrow_m.inferred = 0;
    f.unknown_width_residential_m = 0;
    f.junctions.clear();
    f
}

fn search_ok(at: u64, req_id: &str, rk: &RouteKey) -> Event {
    Event {
        at_mono_ms: at,
        body: EventBody::SearchFinished {
            req_id: req_id.to_owned(),
            route_key: rk.clone(),
            graph_version: rk.graph_version.clone(),
            outcome: SearchOutcome::Ok,
            facts_ref: Some(format!("alt-{req_id}")),
            base_facts_ref: Some(format!("base-{req_id}")),
            engine_ms: 200,
        },
    }
}

fn p2_speaks(out: &TickOutput) -> Vec<(&str, &str, &BTreeMap<String, VoiceParamValue>)> {
    out.voice_cmds
        .iter()
        .filter_map(|c| match c {
            VoiceCmd::Speak {
                token,
                priority: VoicePriority::P2,
                template_id,
                params,
            } => Some((token.as_str(), template_id.as_str(), params)),
            _ => None,
        })
        .collect()
}

fn p1_speaks(out: &TickOutput) -> Vec<(&str, &str, &BTreeMap<String, VoiceParamValue>)> {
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

fn shown_offers(h: Option<&ManeuverHorizon>) -> Vec<&contracts::horizon::AvoidOffer> {
    h.into_iter()
        .flat_map(|h| h.upcoming.iter())
        .filter_map(|e| e.avoid_offer.as_ref())
        .collect()
}

fn validate_ovr_req(
    code_line: &str,
    rk: &RouteKey,
    at: u64,
    frame_seq: u64,
) -> ValidateOverrideRequest {
    ValidateOverrideRequest {
        code_line: code_line.to_owned(),
        contract: IntentContract {
            schema_version: SchemaV1,
            intent_contract_id: "ic-p2".into(),
            route_key: rk.clone(),
            profile: IntentProfile::default(),
        },
        utterance_id: format!("u-{at}"),
        utterance_mono_ms: at,
        ref_frame_seq: frame_seq,
        pending_offer_id: None,
    }
}

/// Drives an L3 override to `OverrideOffered` (returning `(req_id, override_id)`).
fn drive_override_to_confirm(
    s: &mut Session,
    rk: &RouteKey,
    t0: u64,
    base_eta_ms: u64,
    alt_eta_ms: u64,
) -> (String, String) {
    let val = s
        .validate_override(validate_ovr_req("OVR rc=H", rk, t0, s.frame_seq()))
        .unwrap();
    let override_id = match val {
        ValidateOverrideResult::Applied { override_id, .. } => override_id,
        other => panic!("expected Applied, got {other:?}"),
    };
    let o_start = tick(s, t0 + 100, None, vec![]);
    let req_id = o_start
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
        .expect("override start");
    let _ = tick(s, t0 + 400, None, vec![search_ok(t0 + 400, &req_id, rk)]);
    let res = s.avoid_offer_eval(&AvoidOfferEvalRequest {
        req_id: req_id.clone(),
        now_mono_ms: t0 + 500,
        alt_facts: make_facts(&rk.graph_version, alt_eta_ms, 0, 0),
        base_facts: make_facts(&rk.graph_version, base_eta_ms, 2, 0),
        max_detour_ratio_permille: None,
    });
    assert!(
        matches!(res, AvoidOfferEvalResult::OverrideOffered { .. }),
        "expected OverrideOffered, got {res:?}"
    );
    (req_id, override_id)
}

/// Starts and evaluates one avoid-chip offer at `(t0, x_cm)`, returning `(req_id, offer)`.
fn drive_avoid_to_offered(
    s: &mut Session,
    b: &RouteBundle,
    t0: u64,
    x_cm: i64,
    delta_eta_ms: i64,
) -> (String, contracts::horizon::AvoidOffer) {
    let rk = s.route().unwrap().route_key.clone();
    let o_start = tick(s, t0, Some(fix_xy(b, t0, x_cm, 0)), vec![]);
    let req_id = o_start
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
        .expect("avoid_chip start");
    let _ = tick(s, t0 + 300, None, vec![search_ok(t0 + 300, &req_id, &rk)]);
    let base_eta = s.avoid_state().target().unwrap().base_eta_ms;
    let alt_eta = (i64::try_from(base_eta).unwrap() + delta_eta_ms).max(1_000) as u64;
    let kind = s.avoid_state().target().unwrap().kind;
    let (base_right, base_narrow) = match kind {
        AvoidTargetKind::RightTurn => (1, 0),
        AvoidTargetKind::Narrow => (0, 200),
        AvoidTargetKind::RightTurnAndNarrow => (1, 200),
    };
    let eval = s.avoid_offer_eval(&AvoidOfferEvalRequest {
        req_id: req_id.clone(),
        now_mono_ms: t0 + 400,
        alt_facts: make_facts(&rk.graph_version, alt_eta, 0, 0),
        base_facts: make_facts(&rk.graph_version, base_eta, base_right, base_narrow),
        max_detour_ratio_permille: None,
    });
    match eval {
        AvoidOfferEvalResult::Offered { avoid_offer } => (req_id, avoid_offer),
        other => panic!("expected Offered, got {other:?}"),
    }
}

// ---- 1. override_confirm (P2): same tick as show_confirm, signed delta_eta_s, stop on dismiss ----

#[test]
fn override_confirm_emits_with_show_confirm_signed_delta_and_stops_on_all_dismiss_paths() {
    let b = build_route(
        3_000,
        10,
        vec![
            (0, 2_000, ManeuverSpec::RightUnprotected),
            (1, 3_000, ManeuverSpec::Plain(Arrow::Arrive)),
        ],
    );

    // (a) Positive delta_eta_s (+120 s) + dismiss{expired} -> Stop(token)
    let mut s = Session::new(SessionConfig {
        fix_stale_ms: 100_000,
        ..Default::default()
    });
    let rk = commit_initial(&mut s, &b);
    let _ = tick(&mut s, 10_000, Some(fix_xy(&b, 10_000, 10_000, 0)), vec![]);
    let (_req_id, override_id) = drive_override_to_confirm(&mut s, &rk, 10_000, 600_000, 720_000);

    let o_show = tick(&mut s, 10_600, None, vec![]);
    assert!(o_show
        .ui_cmds
        .iter()
        .any(|u| matches!(u, UiCmd::ShowConfirm { override_id: id, .. } if id == &override_id)));
    let sp = p2_speaks(&o_show);
    assert_eq!(sp.len(), 1);
    assert_eq!(sp[0].1, TEMPLATE_OVERRIDE_CONFIRM);
    assert_eq!(sp[0].2.len(), 1);
    assert_eq!(sp[0].2["delta_eta_s"], VoiceParamValue::int(120));
    assert_eq!(p2_token_route_revision(sp[0].0), Some(1));
    let tok_exp = sp[0].0.to_owned();

    // Wire JSON check
    let wire = serde_json::to_value(&o_show.voice_cmds[0]).unwrap();
    assert_eq!(wire["voice"], "speak");
    assert_eq!(wire["priority"], "p2");
    assert_eq!(wire["template_id"], "override_confirm");
    assert_eq!(wire["params"], json!({"delta_eta_s": 120}));

    // Expire at 40_001 -> Dismiss{Expired} + Stop(tok_exp)
    let o_exp = tick(&mut s, 40_001, None, vec![]);
    assert_eq!(
        o_exp.ui_cmds,
        vec![UiCmd::Dismiss {
            target_id: override_id,
            reason: DismissReason::Expired,
        }]
    );
    assert_eq!(stops(&o_exp), vec![tok_exp.as_str()]);

    // (b) Negative delta_eta_s (-30 s) + dismiss{cancelled} via dict CXL -> Stop(token)
    let mut s = Session::new(SessionConfig {
        fix_stale_ms: 100_000,
        ..Default::default()
    });
    let rk = commit_initial(&mut s, &b);
    let _ = tick(&mut s, 10_000, Some(fix_xy(&b, 10_000, 10_000, 0)), vec![]);
    let (_req_id, override_id) = drive_override_to_confirm(&mut s, &rk, 10_000, 600_000, 570_000);
    let o_show = tick(&mut s, 10_600, None, vec![]);
    let sp = p2_speaks(&o_show);
    assert_eq!(sp.len(), 1);
    assert_eq!(sp[0].1, TEMPLATE_OVERRIDE_CONFIRM);
    assert_eq!(sp[0].2["delta_eta_s"], VoiceParamValue::int(-30));
    let tok_cxl = sp[0].0.to_owned();

    let o_cxl = tick(
        &mut s,
        12_000,
        None,
        vec![Event {
            at_mono_ms: 12_000,
            body: EventBody::AsrResult {
                utterance_id: "u-cxl".into(),
                text_class: TextClass::Dict,
                dict_norm: Some("キャンセル".into()),
            },
        }],
    );
    assert_eq!(
        o_cxl.ui_cmds,
        vec![UiCmd::Dismiss {
            target_id: override_id,
            reason: DismissReason::Cancelled,
        }]
    );
    assert_eq!(stops(&o_cxl), vec![tok_cxl.as_str()]);

    // (c) Zero delta_eta_s (0 s) + dismiss{cancelled} via SLM NO -> Stop(token)
    let mut s = Session::new(SessionConfig {
        fix_stale_ms: 100_000,
        ..Default::default()
    });
    let rk = commit_initial(&mut s, &b);
    let _ = tick(&mut s, 10_000, Some(fix_xy(&b, 10_000, 10_000, 0)), vec![]);
    let (_req_id, override_id) = drive_override_to_confirm(&mut s, &rk, 10_000, 600_000, 600_000);
    let o_show = tick(&mut s, 10_600, None, vec![]);
    let sp = p2_speaks(&o_show);
    assert_eq!(sp[0].2["delta_eta_s"], VoiceParamValue::int(0));
    let tok_no = sp[0].0.to_owned();

    let res = s
        .validate_override(validate_ovr_req("NO", &rk, 12_000, s.frame_seq()))
        .unwrap();
    assert!(matches!(res, ValidateOverrideResult::Undone { .. }));
    let o_no = tick(&mut s, 12_100, None, vec![]);
    assert_eq!(
        o_no.ui_cmds,
        vec![UiCmd::Dismiss {
            target_id: override_id,
            reason: DismissReason::Cancelled,
        }]
    );
    assert_eq!(stops(&o_no), vec![tok_no.as_str()]);

    // (d) Superseded by a newer OVR -> Dismiss{Superseded} + Stop(old token)
    let mut s = Session::new(SessionConfig {
        fix_stale_ms: 100_000,
        ..Default::default()
    });
    let rk = commit_initial(&mut s, &b);
    let _ = tick(&mut s, 10_000, Some(fix_xy(&b, 10_000, 10_000, 0)), vec![]);
    let (_req1, oid1) = drive_override_to_confirm(&mut s, &rk, 10_000, 600_000, 630_000);
    let o_show1 = tick(&mut s, 10_600, None, vec![]);
    let tok1 = p2_speaks(&o_show1)[0].0.to_owned();
    let res2 = s
        .validate_override(validate_ovr_req("OVR nr=H", &rk, 11_000, s.frame_seq()))
        .unwrap();
    assert!(matches!(res2, ValidateOverrideResult::Applied { .. }));
    let o_sup = tick(&mut s, 11_100, None, vec![]);
    assert!(o_sup.ui_cmds.contains(&UiCmd::Dismiss {
        target_id: oid1,
        reason: DismissReason::Superseded,
    }));
    assert_eq!(stops(&o_sup), vec![tok1.as_str()]);

    // (e) Dismiss before dispatch (e.g., expired before the tick that would emit ShowConfirm) ->
    //     unsent override_confirm Speak is dropped (neither Speak nor Stop).
    let mut s = Session::new(SessionConfig {
        fix_stale_ms: 100_000,
        ..Default::default()
    });
    let rk = commit_initial(&mut s, &b);
    let _ = tick(&mut s, 10_000, Some(fix_xy(&b, 10_000, 10_000, 0)), vec![]);
    let (_req_id, _override_id) = drive_override_to_confirm(&mut s, &rk, 10_000, 600_000, 660_000);
    let o_late = tick(&mut s, 40_001, None, vec![]);
    assert!(
        p2_speaks(&o_late).is_empty(),
        "unsent override_confirm must be suppressed on expiry"
    );
    assert!(stops(&o_late).is_empty());

    // (f) After TtsDone arrives, subsequent Dismiss does NOT emit a redundant Stop.
    let mut s = Session::new(SessionConfig {
        fix_stale_ms: 100_000,
        ..Default::default()
    });
    let rk = commit_initial(&mut s, &b);
    let _ = tick(&mut s, 10_000, Some(fix_xy(&b, 10_000, 10_000, 0)), vec![]);
    let (_req_id, _override_id) = drive_override_to_confirm(&mut s, &rk, 10_000, 600_000, 660_000);
    let o_show = tick(&mut s, 10_600, None, vec![]);
    let tok_done = p2_speaks(&o_show)[0].0.to_owned();
    let _ = tick(
        &mut s,
        15_000,
        None,
        vec![Event {
            at_mono_ms: 15_000,
            body: EventBody::TtsDone { token: tok_done },
        }],
    );
    let o_exp = tick(&mut s, 40_001, None, vec![]);
    assert!(stops(&o_exp).is_empty(), "already finished via TtsDone");

    // (g) Route revision change (rev 1 -> rev 2) while `override_confirm` is speaking:
    //     Stop(rev-1 token) precedes P1 route_changed, Dismiss{RouteChanged}, and stale rev-1
    //     confirm tap / eval produces 0 old P2 and 0 commit.
    let mut s = Session::new(SessionConfig {
        fix_stale_ms: 100_000,
        ..Default::default()
    });
    let rk1 = commit_initial(&mut s, &b);
    let _ = tick(&mut s, 10_000, Some(fix_xy(&b, 10_000, 10_000, 0)), vec![]);
    let (req1, oid1) = drive_override_to_confirm(&mut s, &rk1, 10_000, 600_000, 660_000);
    let o_show = tick(&mut s, 10_600, None, vec![]);
    let tok_rc = p2_speaks(&o_show)[0].0.to_owned();
    assert_eq!(p2_token_route_revision(&tok_rc), Some(1));

    s.issue_commit_for_test("reroute-ovr", rk1.clone());
    let mut b2 = b.clone();
    b2.route_key.route_revision = U64Str(0);
    let _rk2 = s
        .route_commit(&RouteCommitRequest {
            req_id: "reroute-ovr".into(),
            expected_route_key: Some(rk1.clone()),
            bundle: b2,
            accepted_avoid_transitions: None,
        })
        .unwrap()
        .route_key;
    let o_rc = tick(
        &mut s,
        11_000,
        None,
        vec![Event {
            at_mono_ms: 11_000,
            body: EventBody::UserTap {
                target_id: oid1.clone(),
                action: TapAction::Confirm,
            },
        }],
    );
    let stop_idx = o_rc
        .voice_cmds
        .iter()
        .position(|c| matches!(c, VoiceCmd::Stop { token } if *token == tok_rc))
        .expect("old override_confirm token must be stopped on route change");
    let p1_idx = o_rc
        .voice_cmds
        .iter()
        .position(|c| {
            matches!(
                c,
                VoiceCmd::Speak {
                    priority: VoicePriority::P1,
                    template_id,
                    ..
                } if template_id == TEMPLATE_ROUTE_CHANGED
            )
        })
        .expect("route_changed P1 must fire");
    assert!(stop_idx < p1_idx);
    assert!(o_rc.ui_cmds.contains(&UiCmd::Dismiss {
        target_id: oid1,
        reason: DismissReason::RouteChanged,
    }));
    assert!(p2_speaks(&o_rc).is_empty());
    assert!(o_rc.planner_cmds.is_empty());
    assert_eq!(
        s.avoid_offer_eval(&AvoidOfferEvalRequest {
            req_id: req1,
            now_mono_ms: 11_100,
            alt_facts: make_facts(&rk1.graph_version, 660_000, 0, 0),
            base_facts: make_facts(&rk1.graph_version, 600_000, 2, 0),
            max_detour_ratio_permille: None,
        }),
        AvoidOfferEvalResult::Declined {
            reason: contracts::facts::AvoidDeclineReason::NoPendingResult,
        }
    );
}

// ---- 2. avoid_chip 20 s deadline boundary (d-1 / d / d+1 & late timer no resurrection) ----

#[test]
fn avoid_chip_20s_deadline_boundary_d_minus_1_d_and_d_plus_1_and_no_resurrection() {
    // 2500 m route at 10 m/s: unprotected right at 1500 m, arrive at 2500 m.
    // From x = 100 m (t = 10_000): remaining to right(1500 m) = 1400 m ->
    //   typical = 140_000 ms, earliest = 119_000 ms (<= 120 s).
    //   deadline d = 10_000 + 119_000 - 20_000 = 109_000.
    //   announce_at = 10_000 + 119_000 - 60_000 = 69_000.
    let b = build_route(
        2_500,
        10,
        vec![
            (0, 1_500, ManeuverSpec::RightUnprotected),
            (1, 2_500, ManeuverSpec::Plain(Arrow::Arrive)),
        ],
    );
    let setup = || {
        let mut s = Session::new(SessionConfig {
            fix_stale_ms: 200_000,
            avoid_chip_lookahead: true,
            ..Default::default()
        });
        commit_initial(&mut s, &b);
        let (_req, offer) = drive_avoid_to_offered(&mut s, &b, 10_000, 10_000, 45_000);
        let d = offer.decision_deadline_monotonic_ms;
        assert_eq!(d, 109_000, "d = 10_000 + earliest(119_000) - 20_000");
        (s, offer, d)
    };

    // (a) d - 1 ms: still valid -> chip IS displayed AND avoid_chip P2 speaks!
    //     (Note: at d - 1 = 108_999, P1 maneuver_prepare is at 10_000 + 140_000 - 30_000 = 120_000 > d,
    //      so no P1 interference at d - 1.)
    {
        let (mut s, offer, d) = setup();
        let o = tick(&mut s, d - 1, None, vec![]);
        let offers = shown_offers(o.horizon.as_ref());
        assert_eq!(offers.len(), 1, "chip must be shown at d - 1 ms");
        assert_eq!(offers[0].offer_id, offer.offer_id);
        let sp = p2_speaks(&o);
        assert_eq!(sp.len(), 1, "avoid_chip P2 must speak at d - 1 ms");
        assert_eq!(sp[0].1, TEMPLATE_AVOID_CHIP);
        assert_eq!(sp[0].2["delta_eta_s"], VoiceParamValue::int(45));
        assert_eq!(sp[0].2["target_kind"], VoiceParamValue::enum_str("right"));
        let tok = sp[0].0.to_owned();

        // At exact d: dismissed AND active speak is stopped, 0 new speak!
        let o_d = tick(&mut s, d, None, vec![]);
        assert_eq!(
            o_d.ui_cmds,
            vec![UiCmd::Dismiss {
                target_id: offer.offer_id,
                reason: DismissReason::Expired,
            }]
        );
        assert!(shown_offers(o_d.horizon.as_ref()).is_empty());
        assert!(p2_speaks(&o_d).is_empty());
        assert_eq!(stops(&o_d), vec![tok.as_str()]);
    }

    // (b) Exact d ms (unspoken chip evaluated at d): 0 display, 0 new speak, Dismiss{Expired}.
    {
        let (mut s, offer, d) = setup();
        let o = tick(&mut s, d, None, vec![]);
        assert_eq!(
            o.ui_cmds,
            vec![UiCmd::Dismiss {
                target_id: offer.offer_id,
                reason: DismissReason::Expired,
            }]
        );
        assert!(shown_offers(o.horizon.as_ref()).is_empty());
        assert!(p2_speaks(&o).is_empty(), "must not speak at exact d");
        assert_eq!(s.avoid_voice_count(), 0);
        // Late wake timer after d: must NOT resurrect!
        let o_late = tick(&mut s, d + 5_000, None, vec![]);
        assert!(shown_offers(o_late.horizon.as_ref()).is_empty());
        assert!(p2_speaks(&o_late).is_empty());
        assert_eq!(*s.avoid_state(), AvoidState::Idle);
    }

    // (c) d + 1 ms (unspoken chip evaluated at d + 1): 0 display, 0 new speak, no resurrection.
    {
        let (mut s, offer, d) = setup();
        let o = tick(&mut s, d + 1, None, vec![]);
        assert_eq!(
            o.ui_cmds,
            vec![UiCmd::Dismiss {
                target_id: offer.offer_id,
                reason: DismissReason::Expired,
            }]
        );
        assert!(shown_offers(o.horizon.as_ref()).is_empty());
        assert!(p2_speaks(&o).is_empty(), "must not speak at d + 1 ms");
        assert_eq!(s.avoid_voice_count(), 0);
        let o_later = tick(&mut s, d + 2_000, None, vec![]);
        assert!(shown_offers(o_later.horizon.as_ref()).is_empty());
        assert!(p2_speaks(&o_later).is_empty());
        assert_eq!(*s.avoid_state(), AvoidState::Idle);
    }
}

// ---- 3. avoid_chip ~60 s wake timer, all 3 target_kinds, signed delta, once per offer ----

#[test]
fn avoid_chip_60s_wake_timer_all_target_kinds_signed_delta_and_once_per_offer() {
    let cases = [
        (ManeuverSpec::RightUnprotected, "right", 60_000i64, 60i64),
        (ManeuverSpec::Narrow, "narrow", -15_000i64, -15i64),
        (ManeuverSpec::RightAndNarrow, "right_and_narrow", 0i64, 0i64),
    ];

    for (spec, expected_kind, delta_ms, expected_s) in cases {
        let b = build_route(
            2_500,
            10,
            vec![
                (0, 1_500, spec),
                (1, 2_500, ManeuverSpec::Plain(Arrow::Arrive)),
            ],
        );
        let mut s = Session::new(SessionConfig {
            fix_stale_ms: 200_000,
            avoid_chip_lookahead: true,
            ..Default::default()
        });
        commit_initial(&mut s, &b);
        let (_req, offer) = drive_avoid_to_offered(&mut s, &b, 10_000, 10_000, delta_ms);
        // AvoidSummary (UI) keeps delta_eta_ms untouched.
        assert_eq!(offer.summary.delta_eta_ms, delta_ms);
        assert_eq!(offer.summary.template_id, AVOID_TEMPLATE_ID);

        // From x = 100 m (t = 10_000): typical = 140 s, earliest = 119 s ->
        //   announce_at = 10_000 + 119_000 - 60_000 = 69_000.
        let expected_announce = 69_000u64;
        let o_early = tick(&mut s, 11_000, None, vec![]);
        assert_eq!(shown_offers(o_early.horizon.as_ref()).len(), 1);
        assert!(p2_speaks(&o_early).is_empty(), "too early for 60 s voice");
        assert_eq!(
            o_early.next_wake_mono_ms,
            Some(expected_announce),
            "next_wake_mono_ms must schedule the 60 s preannouncement"
        );

        // 1 ms before announce_at -> still silent.
        let o_before = tick(&mut s, expected_announce - 1, None, vec![]);
        assert!(p2_speaks(&o_before).is_empty());
        assert_eq!(o_before.next_wake_mono_ms, Some(expected_announce));

        // Exact announce_at -> P2 avoid_chip speaks once!
        let o_at = tick(&mut s, expected_announce, None, vec![]);
        let sp = p2_speaks(&o_at);
        assert_eq!(sp.len(), 1, "kind={expected_kind}");
        assert_eq!(sp[0].1, TEMPLATE_AVOID_CHIP);
        assert_eq!(sp[0].2.len(), 2);
        assert_eq!(sp[0].2["delta_eta_s"], VoiceParamValue::int(expected_s));
        assert_eq!(
            sp[0].2["target_kind"],
            VoiceParamValue::enum_str(expected_kind)
        );
        assert_eq!(p2_token_route_revision(sp[0].0), Some(1));
        assert_eq!(s.avoid_voice_count(), 1);

        // Verify exact wire JSON structure.
        let wire = serde_json::to_value(&o_at.voice_cmds[0]).unwrap();
        assert_eq!(wire["voice"], "speak");
        assert_eq!(wire["priority"], "p2");
        assert_eq!(wire["template_id"], "avoid_chip");
        assert_eq!(
            wire["params"],
            json!({"delta_eta_s": expected_s, "target_kind": expected_kind})
        );
        let tok = sp[0].0.to_owned();

        // Repeated ticks for the same offer before deadline emit ZERO duplicate speaks!
        for t in [expected_announce + 1, expected_announce + 5_000, 100_000] {
            let o_rep = tick(&mut s, t, None, vec![]);
            assert!(
                p2_speaks(&o_rep).is_empty(),
                "must speak at most once per offer (t={t})"
            );
        }

        // Cancel via dict CXL while active -> Dismiss{Cancelled} + Stop(tok).
        let o_cxl = tick(
            &mut s,
            101_000,
            None,
            vec![Event {
                at_mono_ms: 101_000,
                body: EventBody::AsrResult {
                    utterance_id: "u-cxl".into(),
                    text_class: TextClass::Dict,
                    dict_norm: Some("キャンセル".into()),
                },
            }],
        );
        assert_eq!(
            o_cxl.ui_cmds,
            vec![UiCmd::Dismiss {
                target_id: offer.offer_id,
                reason: DismissReason::Cancelled,
            }]
        );
        assert_eq!(stops(&o_cxl), vec![tok.as_str()]);
    }
}

// ---- 4. 1-trip max 5 cap: 6 spaced offers, persists across commits/undo, new trip resets,
//         override_confirm does not consume avoid voice quota ----

#[test]
fn avoid_chip_max_5_per_trip_persists_across_route_changes_resets_new_trip_and_independent_of_override_confirm(
) {
    // 20 km route at 10 m/s with 6 spaced unprotected right turns (every 3 km), separated by
    // 3 plain maneuvers each so the next target is beyond 3-ahead and > 120 s away until approached.
    let mut maneuvers = Vec::new();
    let mut ord = 0u32;
    for i in 0..6u32 {
        let branch_m = (i + 1) * 3_000;
        maneuvers.push((ord, branch_m, ManeuverSpec::RightUnprotected));
        ord += 1;
        if i < 5 {
            for offset in [100u32, 200, 300] {
                maneuvers.push((ord, branch_m + offset, ManeuverSpec::Plain(Arrow::Left)));
                ord += 1;
            }
        }
    }
    maneuvers.push((ord, 20_000, ManeuverSpec::Plain(Arrow::Arrive)));
    let b = build_route(20_000, 10, maneuvers);
    let mut s = Session::new(SessionConfig {
        fix_stale_ms: 200_000,
        avoid_chip_lookahead: true,
        ..Default::default()
    });
    let rk1 = commit_initial(&mut s, &b);

    // Encounter all 6 spaced avoid targets (each approached at 500 m before branch ->
    // typical = 50 s, earliest = 42.5 s <= 60 s, > 20 s deadline, and > 30 s P1 prepare!).
    let mut now = 10_000u64;
    for i in 0..6u32 {
        let branch_m = (i + 1) * 3_000;
        let approach_cm = i64::from((branch_m - 500) * 100);
        // First sample past previous target + its 3 plain maneuvers (+100..+300 m);
        // `drive_avoid_to_offered` sends the 2nd sample at `branch_m - 500 m`, confirming
        // passage and immediately starting the search for target `i`.
        if i > 0 {
            let prev_branch_m = i * 3_000;
            let p1 = i64::from((prev_branch_m + 400) * 100);
            let _ = tick(&mut s, now, Some(fix_xy(&b, now, p1, 0)), vec![]);
            now += 1_000;
        }
        // Trigger and evaluate avoid offer for target i.
        let (_req_id, offer) = drive_avoid_to_offered(&mut s, &b, now, approach_cm, 30_000);
        now += 500;
        let o_speak = tick(&mut s, now, None, vec![]);
        // All 6 offers MUST be displayed on horizon!
        assert_eq!(
            shown_offers(o_speak.horizon.as_ref()).len(),
            1,
            "offer #{i} must be displayed"
        );
        assert_eq!(
            shown_offers(o_speak.horizon.as_ref())[0].offer_id,
            offer.offer_id
        );
        let sp = p2_speaks(&o_speak);
        if i < 5 {
            assert_eq!(sp.len(), 1, "offer #{} must speak once", i + 1);
            assert_eq!(sp[0].1, TEMPLATE_AVOID_CHIP);
            assert_eq!(s.avoid_voice_count(), i + 1);
            // Dismiss cleanly via TtsDone + expiry before moving on.
            let tok = sp[0].0.to_owned();
            now += 1_000;
            let _ = tick(
                &mut s,
                now,
                None,
                vec![Event {
                    at_mono_ms: now,
                    body: EventBody::TtsDone { token: tok },
                }],
            );
        } else {
            assert!(
                sp.is_empty(),
                "6th offer must be displayed with 0 avoid_chip voice"
            );
            assert_eq!(s.avoid_voice_count(), 5);
        }
        // Cancel the offer before advancing to the next target.
        now += 500;
        let _ = tick(
            &mut s,
            now,
            None,
            vec![Event {
                at_mono_ms: now,
                body: EventBody::AsrResult {
                    utterance_id: format!("cxl-{i}"),
                    text_class: TextClass::Dict,
                    dict_norm: Some("キャンセル".into()),
                },
            }],
        );
        now += 1_000;

        // After offer #1 (while count == 1), emit an `override_confirm` and cancel it:
        // must NOT consume any of the 5 avoid-chip voice slots (offers #2..#5 still speak!).
        if i == 0 {
            let (_ovr_req0, _ovr_id0) =
                drive_override_to_confirm(&mut s, &rk1, now, 1_750_000, 1_780_000);
            now += 600;
            let o_ovr0 = tick(&mut s, now, None, vec![]);
            assert_eq!(p2_speaks(&o_ovr0).len(), 1);
            assert_eq!(p2_speaks(&o_ovr0)[0].1, TEMPLATE_OVERRIDE_CONFIRM);
            assert_eq!(
                s.avoid_voice_count(),
                1,
                "override_confirm must not consume avoid_chip voice quota"
            );
            now += 200;
            let _ = tick(
                &mut s,
                now,
                None,
                vec![Event {
                    at_mono_ms: now,
                    body: EventBody::AsrResult {
                        utterance_id: "u-cxl0".into(),
                        text_class: TextClass::Dict,
                        dict_norm: Some("キャンセル".into()),
                    },
                }],
            );
            now += 500;
        }
    }

    // Even after 5 avoid_chip speeches, `override_confirm` STILL speaks!
    let (_ovr_req1, _ovr_id1) = drive_override_to_confirm(&mut s, &rk1, now, 300_000, 320_000);
    now += 600;
    let o_ovr_after5 = tick(&mut s, now, None, vec![]);
    let sp_ovr = p2_speaks(&o_ovr_after5);
    assert_eq!(sp_ovr.len(), 1);
    assert_eq!(sp_ovr[0].1, TEMPLATE_OVERRIDE_CONFIRM);
    assert_eq!(s.avoid_voice_count(), 5);

    // ---- Same trip: reroute, avoid commit, undo, override commit MUST NOT reset count (5) ----
    // (a) Reroute commit
    let reroute_bundle = build_route(
        3_000,
        10,
        vec![
            (0, 1_500, ManeuverSpec::RightUnprotected),
            (1, 3_000, ManeuverSpec::Plain(Arrow::Arrive)),
        ],
    );
    now += 1_000;
    let mut reroute_req = None;
    for k in 0..3u64 {
        let t = now + k * 1_000;
        let o_off = tick(&mut s, t, Some(fix_xy(&b, t, 1_750_000, 5_000)), vec![]);
        if let Some(id) = o_off.planner_cmds.iter().find_map(|c| match c {
            PlannerCmd::Start {
                req_id,
                priority: SearchPriority::Reroute,
                ..
            } => Some(req_id.clone()),
            _ => None,
        }) {
            reroute_req = Some(id);
        }
    }
    now += 3_000;
    let reroute_req = reroute_req.expect("reroute search must start");
    let o_rf = tick(&mut s, now, None, vec![search_ok(now, &reroute_req, &rk1)]);
    assert!(o_rf
        .planner_cmds
        .iter()
        .any(|c| matches!(c, PlannerCmd::Commit { req_id, .. } if req_id == &reroute_req)));
    let rk2 = s
        .route_commit(&RouteCommitRequest {
            req_id: reroute_req,
            expected_route_key: Some(rk1),
            bundle: reroute_bundle.clone(),
            accepted_avoid_transitions: None,
        })
        .unwrap()
        .route_key;
    assert_eq!(s.avoid_voice_count(), 5, "reroute must not reset count");
    now += 500;
    let _ = tick(&mut s, now, None, vec![]); // flush route_changed P1

    // (b) Avoid offer on reroute_bundle: displayed, 0 voice, then consent -> avoid commit -> undo!
    now += 500;
    let (av_req, av_offer) = drive_avoid_to_offered(&mut s, &reroute_bundle, now, 100_000, 30_000);
    now += 500;
    let o_av_disp = tick(&mut s, now, None, vec![]);
    assert_eq!(shown_offers(o_av_disp.horizon.as_ref()).len(), 1);
    assert!(
        p2_speaks(&o_av_disp).is_empty(),
        "after reroute in same trip, avoid_chip voice stays capped at 5"
    );
    now += 500;
    let o_con = tick(
        &mut s,
        now,
        None,
        vec![Event {
            at_mono_ms: now,
            body: EventBody::UserTap {
                target_id: av_offer.offer_id.clone(),
                action: TapAction::Avoid,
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
    let av_bundle = build_alt_route(
        &reroute_bundle,
        10,
        3,
        80_000,
        30_000,
        vec![(0, 2_000, ManeuverSpec::Plain(Arrow::Arrive))],
    );
    let rk3 = s
        .route_commit(&RouteCommitRequest {
            req_id: av_req,
            expected_route_key: Some(rk2),
            bundle: av_bundle.clone(),
            accepted_avoid_transitions: None,
        })
        .unwrap()
        .route_key;
    assert_eq!(
        s.avoid_voice_count(),
        5,
        "avoid commit must not reset count"
    );
    now += 500;
    let _ = tick(&mut s, now, Some(fix_xy(&av_bundle, now, 5_000, 0)), vec![]);

    // Undo ("戻して") within 5 s -> commit original back!
    now += 500;
    let o_un = tick(
        &mut s,
        now,
        None,
        vec![Event {
            at_mono_ms: now,
            body: EventBody::UserTap {
                target_id: av_offer.offer_id,
                action: TapAction::Undo,
            },
        }],
    );
    assert!(o_un
        .planner_cmds
        .iter()
        .any(|c| matches!(c, PlannerCmd::Commit { req_id, .. } if req_id == &undo_req_id)));
    let rk4 = s
        .route_commit(&RouteCommitRequest {
            req_id: undo_req_id,
            expected_route_key: Some(rk3),
            bundle: reroute_bundle.clone(),
            accepted_avoid_transitions: None,
        })
        .unwrap()
        .route_key;
    assert_eq!(s.avoid_voice_count(), 5, "undo commit must not reset count");
    now += 500;
    let _ = tick(
        &mut s,
        now,
        Some(fix_xy(&reroute_bundle, now, 10_000, 0)),
        vec![],
    );

    // (c) Override commit in the same trip -> count still 5!
    let (ovr_req2, ovr_id2) = drive_override_to_confirm(&mut s, &rk4, now, 290_000, 310_000);
    now += 600;
    let _ = tick(&mut s, now, None, vec![]);
    now += 200;
    let o_oc = tick(
        &mut s,
        now,
        None,
        vec![Event {
            at_mono_ms: now,
            body: EventBody::UserTap {
                target_id: ovr_id2,
                action: TapAction::Confirm,
            },
        }],
    );
    assert!(o_oc
        .planner_cmds
        .iter()
        .any(|c| matches!(c, PlannerCmd::Commit { req_id, .. } if req_id == &ovr_req2)));
    let ovr_bundle = build_alt_route(
        &reroute_bundle,
        1,
        3,
        90_000,
        20_000,
        vec![
            (0, 1_500, ManeuverSpec::RightUnprotected),
            (1, 2_900, ManeuverSpec::Plain(Arrow::Arrive)),
        ],
    );
    let _rk5 = s
        .route_commit(&RouteCommitRequest {
            req_id: ovr_req2,
            expected_route_key: Some(rk4),
            bundle: ovr_bundle.clone(),
            accepted_avoid_transitions: None,
        })
        .unwrap()
        .route_key;
    assert_eq!(
        s.avoid_voice_count(),
        5,
        "override commit must not reset count"
    );
    now += 500;
    let _ = tick(&mut s, now, None, vec![]); // flush route_changed
    now += 500;
    let (_r_after, _off_after) = drive_avoid_to_offered(&mut s, &ovr_bundle, now, 100_000, 20_000);
    now += 500;
    let o_after = tick(&mut s, now, None, vec![]);
    assert_eq!(shown_offers(o_after.horizon.as_ref()).len(), 1);
    assert!(
        p2_speaks(&o_after).is_empty(),
        "still capped at 5 after reroute/avoid/undo/override in same trip"
    );

    // ---- New trip (fresh Session) -> count starts at 0 and speaks again! ----
    let mut new_trip = Session::new(SessionConfig {
        fix_stale_ms: 200_000,
        avoid_chip_lookahead: true,
        ..Default::default()
    });
    commit_initial(&mut new_trip, &reroute_bundle);
    assert_eq!(new_trip.avoid_voice_count(), 0);
    let (_req_new, _off_new) =
        drive_avoid_to_offered(&mut new_trip, &reroute_bundle, 10_000, 100_000, 30_000);
    let o_new = tick(&mut new_trip, 10_500, None, vec![]);
    let sp_new = p2_speaks(&o_new);
    assert_eq!(sp_new.len(), 1, "new trip can speak avoid_chip again");
    assert_eq!(sp_new[0].1, TEMPLATE_AVOID_CHIP);
    assert_eq!(new_trip.avoid_voice_count(), 1);
}

// ---- 5. Route revision change: old offer active (speaking & unspoken), late events ignored,
//         new revision chip works normally, simultaneous P1 respects 05 §5 priority ----

#[test]
fn route_revision_change_stops_old_p2_blocks_stale_events_and_allows_new_revision() {
    let b1 = build_route(
        2_500,
        10,
        vec![
            (0, 1_500, ManeuverSpec::RightUnprotected),
            (1, 2_500, ManeuverSpec::Plain(Arrow::Arrive)),
        ],
    );
    let mut s = Session::new(SessionConfig {
        fix_stale_ms: 200_000,
        avoid_chip_lookahead: true,
        ..Default::default()
    });
    let rk1 = commit_initial(&mut s, &b1);
    assert_eq!(rk1.route_revision.0, 1);

    // At x = 1000 m (50 s before right turn at 1500 m): offer starts, evaluates, and SPEAKS on rev 1!
    let (old_req, old_offer) = drive_avoid_to_offered(&mut s, &b1, 10_000, 100_000, 40_000);
    let old_deadline = old_offer.decision_deadline_monotonic_ms;
    let o_speak1 = tick(&mut s, 10_500, None, vec![]);
    let sp1 = p2_speaks(&o_speak1);
    assert_eq!(sp1.len(), 1);
    assert_eq!(sp1[0].1, TEMPLATE_AVOID_CHIP);
    assert_eq!(p2_token_route_revision(sp1[0].0), Some(1));
    let old_p2_tok = sp1[0].0.to_owned();

    // Now replace route rev 1 -> rev 2 while old_p2_tok is STILL speaking (no TtsDone yet)!
    s.issue_commit_for_test("reroute-rev2", rk1.clone());
    let b2 = build_route(
        3_000,
        10,
        vec![
            (0, 2_000, ManeuverSpec::Narrow),
            (1, 3_000, ManeuverSpec::Plain(Arrow::Arrive)),
        ],
    );
    let rk2 = s
        .route_commit(&RouteCommitRequest {
            req_id: "reroute-rev2".into(),
            expected_route_key: Some(rk1.clone()),
            bundle: b2.clone(),
            accepted_avoid_transitions: None,
        })
        .unwrap()
        .route_key;
    assert_eq!(rk2.route_revision.0, 2);

    // First tick after rev 2 commit:
    // - Stop(old_p2_tok) MUST precede Speak(P1 route_changed for rev 2)
    // - Dismiss{old_offer.offer_id, RouteChanged}
    // - 0 old-revision display, 0 old-revision P2 speak!
    let o_rev2 = tick(&mut s, 11_000, None, vec![]);
    let stop_idx = o_rev2
        .voice_cmds
        .iter()
        .position(|c| matches!(c, VoiceCmd::Stop { token } if *token == old_p2_tok))
        .expect("old rev-1 P2 token must be stopped on route revision change");
    let rc_idx = o_rev2
        .voice_cmds
        .iter()
        .position(|c| {
            matches!(
                c,
                VoiceCmd::Speak {
                    priority: VoicePriority::P1,
                    template_id,
                    ..
                } if template_id == TEMPLATE_ROUTE_CHANGED
            )
        })
        .expect("rev-2 route_changed P1 must fire");
    assert!(stop_idx < rc_idx, "Stop(old P2) must precede Speak(P1)");
    assert!(o_rev2.ui_cmds.contains(&UiCmd::Dismiss {
        target_id: old_offer.offer_id.clone(),
        reason: DismissReason::RouteChanged,
    }));
    assert!(shown_offers(o_rev2.horizon.as_ref()).is_empty());
    assert!(p2_speaks(&o_rev2).is_empty());

    // Feed stale rev-1 events: old search_finished, old consent tap, old dict "はい",
    // old avoid_offer_eval, and late timer ticks at old_deadline - 1 & old_deadline!
    let o_stale = tick(
        &mut s,
        old_deadline - 1,
        None,
        vec![
            search_ok(12_000, &old_req, &rk1),
            Event {
                at_mono_ms: 12_100,
                body: EventBody::UserTap {
                    target_id: old_offer.offer_id.clone(),
                    action: TapAction::Avoid,
                },
            },
            Event {
                at_mono_ms: 12_200,
                body: EventBody::AsrResult {
                    utterance_id: "u-stale-yes".into(),
                    text_class: TextClass::Dict,
                    dict_norm: Some("はい".into()),
                },
            },
        ],
    );
    assert!(shown_offers(o_stale.horizon.as_ref()).is_empty());
    assert!(p2_speaks(&o_stale).is_empty());
    assert!(o_stale.planner_cmds.is_empty());
    assert_eq!(
        s.avoid_offer_eval(&AvoidOfferEvalRequest {
            req_id: old_req,
            now_mono_ms: old_deadline - 1,
            alt_facts: make_facts(&rk1.graph_version, 100_000, 0, 0),
            base_facts: make_facts(&rk1.graph_version, 100_000, 1, 0),
            max_detour_ratio_permille: None,
        }),
        AvoidOfferEvalResult::Declined {
            reason: contracts::facts::AvoidDeclineReason::NoPendingResult,
        }
    );
    let o_stale_d = tick(&mut s, old_deadline, None, vec![]);
    assert!(shown_offers(o_stale_d.horizon.as_ref()).is_empty());
    assert!(p2_speaks(&o_stale_d).is_empty());
    assert!(o_stale_d.planner_cmds.is_empty());

    // Now on rev 2: track on b2 and trigger a valid rev-2 narrow avoid chip -> works normally!
    let (_req2, offer2) =
        drive_avoid_to_offered(&mut s, &b2, old_deadline + 1_000, 150_000, 25_000);
    let o_new2 = tick(&mut s, old_deadline + 1_500, None, vec![]);
    assert_eq!(shown_offers(o_new2.horizon.as_ref()).len(), 1);
    assert_eq!(
        shown_offers(o_new2.horizon.as_ref())[0].offer_id,
        offer2.offer_id
    );
    let sp2 = p2_speaks(&o_new2);
    assert_eq!(sp2.len(), 1);
    assert_eq!(sp2[0].1, TEMPLATE_AVOID_CHIP);
    assert_eq!(sp2[0].2["delta_eta_s"], VoiceParamValue::int(25));
    assert_eq!(sp2[0].2["target_kind"], VoiceParamValue::enum_str("narrow"));
    assert_eq!(p2_token_route_revision(sp2[0].0), Some(2));
}

#[test]
fn route_revision_change_while_unspoken_old_offer_pending_emits_zero_old_p2() {
    let b1 = build_route(
        2_500,
        10,
        vec![
            (0, 1_500, ManeuverSpec::RightUnprotected),
            (1, 2_500, ManeuverSpec::Plain(Arrow::Arrive)),
        ],
    );
    let mut s = Session::new(SessionConfig {
        fix_stale_ms: 200_000,
        avoid_chip_lookahead: true,
        ..Default::default()
    });
    let rk1 = commit_initial(&mut s, &b1);

    // Trigger offer far enough away (119 s earliest -> announce_at = 69_000, unspoken at 11_000).
    let (_old_req, old_offer) = drive_avoid_to_offered(&mut s, &b1, 10_000, 10_000, 30_000);
    let o_pre = tick(&mut s, 11_000, None, vec![]);
    assert_eq!(o_pre.next_wake_mono_ms, Some(69_000));
    assert!(p2_speaks(&o_pre).is_empty());

    // Replace route before 69_000.
    s.issue_commit_for_test("reroute-early", rk1.clone());
    let mut b2 = b1.clone();
    b2.route_key.route_revision = U64Str(0);
    let _rk2 = s
        .route_commit(&RouteCommitRequest {
            req_id: "reroute-early".into(),
            expected_route_key: Some(rk1),
            bundle: b2,
            accepted_avoid_transitions: None,
        })
        .unwrap()
        .route_key;

    let o_sw = tick(&mut s, 12_000, None, vec![]);
    assert!(o_sw.ui_cmds.contains(&UiCmd::Dismiss {
        target_id: old_offer.offer_id,
        reason: DismissReason::RouteChanged,
    }));
    assert!(p2_speaks(&o_sw).is_empty());

    // Late wake at the old 69_000 timer: ZERO old P2 speak!
    let o_late = tick(&mut s, 69_000, None, vec![]);
    assert!(p2_speaks(&o_late).is_empty());
    assert!(shown_offers(o_late.horizon.as_ref()).is_empty());
}

// ---- 6. P1 preemption of both `override_confirm` and `avoid_chip` (05 §5: P1 > P2) ----

#[test]
fn p1_preempts_active_and_same_tick_override_confirm_and_avoid_chip() {
    // (a) Active `override_confirm` (dispatched) -> P1 maneuver_prepare stops it BEFORE P1 Speak.
    {
        let b = build_route(
            2_000,
            10,
            vec![
                (0, 1_000, ManeuverSpec::RightUnprotected),
                (1, 2_000, ManeuverSpec::Plain(Arrow::Arrive)),
            ],
        );
        let mut s = Session::new(SessionConfig {
            fix_stale_ms: 200_000,
            ..Default::default()
        });
        let rk = commit_initial(&mut s, &b);
        // At x = 600 m (t = 10_000): 400 m = 40 s before turn -> prepare_at = 20_000.
        let _ = tick(&mut s, 10_000, Some(fix_xy(&b, 10_000, 60_000, 0)), vec![]);
        let (_req, _oid) = drive_override_to_confirm(&mut s, &rk, 10_000, 140_000, 160_000);
        let o_show = tick(&mut s, 10_600, None, vec![]);
        let ovr_tok = p2_speaks(&o_show)[0].0.to_owned();

        // At t = 20_000: P1 maneuver_prepare fires -> Stop(ovr_tok) BEFORE Speak(P1)!
        let o_p1 = tick(&mut s, 20_000, None, vec![]);
        let stop_idx = o_p1
            .voice_cmds
            .iter()
            .position(|c| matches!(c, VoiceCmd::Stop { token } if *token == ovr_tok))
            .expect("override_confirm P2 must be stopped by P1");
        let p1_idx = o_p1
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
            .expect("P1 maneuver_prepare must fire");
        assert!(stop_idx < p1_idx, "Stop(P2) must precede Speak(P1)");
    }

    // (b) Same-tick P1 + pending `override_confirm`: P1 suppresses unsent P2 (05 §5).
    {
        let b = build_route(
            2_000,
            10,
            vec![
                (0, 1_000, ManeuverSpec::RightUnprotected),
                (1, 2_000, ManeuverSpec::Plain(Arrow::Arrive)),
            ],
        );
        let mut s = Session::new(SessionConfig {
            fix_stale_ms: 200_000,
            ..Default::default()
        });
        let rk = commit_initial(&mut s, &b);
        let _ = tick(&mut s, 10_000, Some(fix_xy(&b, 10_000, 60_000, 0)), vec![]);
        let (_req, _oid) = drive_override_to_confirm(&mut s, &rk, 10_000, 140_000, 160_000);
        // Jump straight to P1 prepare_at (20_000): P1 wins, pending override_confirm is suppressed!
        let o_same = tick(&mut s, 20_000, None, vec![]);
        assert_eq!(p1_speaks(&o_same).len(), 1);
        assert!(
            p2_speaks(&o_same).is_empty(),
            "same-tick P1 must suppress pending override_confirm P2"
        );
    }

    // (c) Active `avoid_chip` (dispatched) -> P1 maneuver_prepare stops it BEFORE P1 Speak.
    {
        let b = build_route(
            2_500,
            10,
            vec![
                (0, 1_500, ManeuverSpec::RightUnprotected),
                (1, 2_500, ManeuverSpec::Plain(Arrow::Arrive)),
            ],
        );
        let mut s = Session::new(SessionConfig {
            fix_stale_ms: 200_000,
            avoid_chip_lookahead: true,
            ..Default::default()
        });
        commit_initial(&mut s, &b);
        // At x = 1000 m (t = 10_000): 500 m = 50 s before right turn ->
        //   earliest = 42.5 s (<= 60 s), prepare_at = 10_000 + 50_000 - 30_000 = 30_000.
        let (_req, _offer) = drive_avoid_to_offered(&mut s, &b, 10_000, 100_000, 30_000);
        let o_av = tick(&mut s, 10_500, None, vec![]);
        let av_tok = p2_speaks(&o_av)[0].0.to_owned();

        // At t = 30_000: P1 maneuver_prepare fires -> Stop(av_tok) BEFORE Speak(P1)!
        let o_p1 = tick(&mut s, 30_000, None, vec![]);
        let stop_idx = o_p1
            .voice_cmds
            .iter()
            .position(|c| matches!(c, VoiceCmd::Stop { token } if *token == av_tok))
            .expect("avoid_chip P2 must be stopped by P1");
        let p1_idx = o_p1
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
            .expect("P1 maneuver_prepare must fire");
        assert!(stop_idx < p1_idx, "Stop(P2) must precede Speak(P1)");
    }

    // (d) Same-tick P1 + `avoid_chip`: P1 wins on that tick without wasting avoid voice quota;
    //     on a subsequent non-P1 tick before deadline, avoid_chip can still speak once.
    {
        let b = build_route(
            2_500,
            10,
            vec![
                (0, 1_500, ManeuverSpec::RightUnprotected),
                (1, 2_500, ManeuverSpec::Plain(Arrow::Arrive)),
            ],
        );
        let mut s = Session::new(SessionConfig {
            fix_stale_ms: 200_000,
            avoid_chip_lookahead: true,
            ..Default::default()
        });
        commit_initial(&mut s, &b);
        // At x = 1000 m (t = 10_000): prepare_at = 30_000, deadline = 10_000 + 42_500 - 20_000 = 32_500.
        let (_req, _offer) = drive_avoid_to_offered(&mut s, &b, 10_000, 100_000, 30_000);
        // First tick after eval happens right at P1 prepare_at (30_000)!
        let o_same = tick(&mut s, 30_000, None, vec![]);
        assert_eq!(p1_speaks(&o_same).len(), 1);
        assert!(
            p2_speaks(&o_same).is_empty(),
            "same-tick P1 takes priority over avoid_chip P2"
        );
        assert_eq!(s.avoid_voice_count(), 0, "deferred avoid_chip keeps quota");

        // Next non-P1 tick before deadline (31_000 < 32_500): avoid_chip speaks once!
        let o_next = tick(&mut s, 31_000, None, vec![]);
        let sp = p2_speaks(&o_next);
        assert_eq!(sp.len(), 1);
        assert_eq!(sp[0].1, TEMPLATE_AVOID_CHIP);
        assert_eq!(s.avoid_voice_count(), 1);
    }
}

// ---- 7. Every template_id is in the 05 §5.1 canonical table ----

#[test]
fn all_template_ids_exist_in_spec_05_section_5_1_table() {
    let spec_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../docs/specs/05-inference-tier-and-audio.md");
    let spec = std::fs::read_to_string(&spec_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", spec_path.display()));

    let mut in_section_5_1 = false;
    let mut table_ids = BTreeSet::new();
    for line in spec.lines() {
        if line.starts_with("### 5.1 ") {
            in_section_5_1 = true;
            continue;
        }
        if in_section_5_1 && (line.starts_with("## ") || line.starts_with("### ")) {
            break;
        }
        if !in_section_5_1 || !line.starts_with("| `") {
            continue;
        }
        // Row format: `| `template_id` | P1/P2 | ...`
        let first_cell = line.split('|').nth(1).unwrap_or("").trim();
        if let Some(id) = first_cell
            .strip_prefix('`')
            .and_then(|s| s.strip_suffix('`'))
        {
            if id != "template_id" {
                table_ids.insert(id.to_owned());
            }
        }
    }

    assert!(
        !table_ids.is_empty(),
        "parsed zero template_ids from 05 §5.1 table"
    );
    for id in CANONICAL_TEMPLATE_IDS {
        assert!(
            table_ids.contains(*id),
            "canonical template_id `{id}` missing from 05 §5.1 table: {table_ids:?}"
        );
    }
    for id in [
        AVOID_TEMPLATE_ID,
        OVERRIDE_CONFIRM_TEMPLATE_ID,
        OVERRIDE_NO_ROUTE_TEMPLATE_ID,
        UNDO_UNAVAILABLE_TEMPLATE_ID,
    ] {
        assert!(
            table_ids.contains(id),
            "P2 template_id `{id}` missing from 05 §5.1 table: {table_ids:?}"
        );
    }
    // Exact 1-to-1 match between Rust catalogue and 05 §5.1 table.
    let rust_ids: BTreeSet<String> = CANONICAL_TEMPLATE_IDS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    assert_eq!(rust_ids, table_ids);
}

// ---- 8. Uncertain suppression, off-route Stop, and SessionConfig JSON overrides ----

#[test]
fn avoid_chip_suppressed_while_uncertain_stopped_on_off_route_and_configurable_via_json() {
    let b = build_route(
        2_500,
        10,
        vec![
            (0, 1_500, ManeuverSpec::RightUnprotected),
            (1, 2_500, ManeuverSpec::Plain(Arrow::Arrive)),
        ],
    );

    // (a) Uncertain suppresses avoid_chip voice; OffRoute stops active avoid_chip voice.
    let mut s = Session::new(SessionConfig {
        fix_stale_ms: 2_500,
        avoid_chip_lookahead: true,
        ..Default::default()
    });
    commit_initial(&mut s, &b);
    let (_req, offer) = drive_avoid_to_offered(&mut s, &b, 10_000, 100_000, 30_000);
    // Let fix go stale (10_000 + 2_501 = 12_501 -> Uncertain) before first display tick:
    // must NOT speak while Uncertain!
    let o_unc = tick(&mut s, 12_501, None, vec![]);
    assert_eq!(
        o_unc.horizon.as_ref().unwrap().status,
        HorizonStatus::Uncertain
    );
    assert!(
        p2_speaks(&o_unc).is_empty(),
        "no avoid_chip voice while uncertain"
    );
    assert_eq!(s.avoid_voice_count(), 0);

    // Regain tracking -> avoid_chip speaks once.
    let o_trk = tick(&mut s, 13_000, Some(fix_xy(&b, 13_000, 101_000, 0)), vec![]);
    assert_eq!(
        o_trk.horizon.as_ref().unwrap().status,
        HorizonStatus::Tracking
    );
    let sp = p2_speaks(&o_trk);
    assert_eq!(sp.len(), 1);
    let tok = sp[0].0.to_owned();

    // Go off-route (3 fixes 50 m north) -> Dismiss{RouteChanged} + Stop(tok)!
    let _ = tick(
        &mut s,
        14_000,
        Some(fix_xy(&b, 14_000, 102_000, 5_000)),
        vec![],
    );
    let _ = tick(
        &mut s,
        15_000,
        Some(fix_xy(&b, 15_000, 103_000, 5_000)),
        vec![],
    );
    let o_off = tick(
        &mut s,
        16_000,
        Some(fix_xy(&b, 16_000, 104_000, 5_000)),
        vec![],
    );
    assert_eq!(
        o_off.horizon.as_ref().unwrap().status,
        HorizonStatus::Rerouting
    );
    assert!(o_off.ui_cmds.contains(&UiCmd::Dismiss {
        target_id: offer.offer_id,
        reason: DismissReason::RouteChanged,
    }));
    assert!(stops(&o_off).contains(&tok.as_str()));

    // (b) SessionConfig JSON: avoid_voice_max_per_trip = 0 suppresses avoid_chip voice even when offered.
    let mut s0 = Session::from_json(
        br#"{"fix_stale_ms": 200000, "avoid_chip_lookahead": true, "avoid_voice_max_per_trip": 0, "avoid_voice_lead_ms": 90000}"#,
    )
    .unwrap();
    commit_initial(&mut s0, &b);
    let (_req0, _off0) = drive_avoid_to_offered(&mut s0, &b, 10_000, 100_000, 30_000);
    let o0 = tick(&mut s0, 10_500, None, vec![]);
    assert_eq!(shown_offers(o0.horizon.as_ref()).len(), 1);
    assert!(p2_speaks(&o0).is_empty());
    assert_eq!(s0.avoid_voice_count(), 0);
}
