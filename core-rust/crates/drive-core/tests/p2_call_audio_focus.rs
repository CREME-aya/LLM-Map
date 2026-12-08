//! P2 voice suppression and interruption during active phone calls (`call_state.active`)
//! and lost audio focus (`audio_focus_lost`..`audio_focus_gained`), per docs 05 §5.
//!
//! Covers all four canonical P2 templates:
//! - `override_confirm`
//! - `avoid_chip` (including preserving the 1-trip max-5 quota when suppressed)
//! - `override_no_route` (both eval decline and past-divergence commit rejection paths)
//! - `undo_unavailable` (both `user_tap{undo}` / dict `CXL` and `dc_validate_override("CXL")`)
//!
//! For each template and both causes (`CallState { active: true }` and `AudioFocusLost {}`):
//! 1. Pre-speech suppression (already active before trigger, and same-tick / pending unsent).
//! 2. Mid-speech interruption (`VoiceCmd::Stop { token }` for dispatched P2, no duplicate Stop).
//! 3. Post-recovery normal operation (`CallState { active: false }` / `AudioFocusGained {}`).
//! 4. Interactions: overlapping call + focus loss, persistence across route commits, P1 immunity
//!    and `Stop(P2) < Speak(P1)` ordering, and P3 coexistence.
use contracts::facts::{AvoidOfferEvalRequest, AvoidOfferEvalResult, CandidateFacts};
use contracts::horizon::{Arrow, HorizonStatus, ManeuverHorizon};
use contracts::override_types::{
    IntentContract, IntentProfile, RejectCode, SchemaV1, ValidateOverrideRequest,
    ValidateOverrideResult,
};
use contracts::route::{
    HistoryPoi, HistoryVersion, HistoryVersionKind, RouteBundle, RouteCommitRequest,
};
use contracts::tick::{
    DismissReason, Event, EventBody, Fix, PlannerCmd, SaveForLaterReason, SearchOutcome,
    SearchPriority, TapAction, TextClass, TickInput, TickOutput, UiCmd, VoiceCmd, VoiceParamValue,
    VoicePriority,
};
use contracts::{ErrorCode, RouteKey};
use drive_core::avoid::{
    AvoidState, AvoidTargetKind, OVERRIDE_NO_ROUTE_TEMPLATE_ID, UNDO_UNAVAILABLE_TEMPLATE_ID,
};
use drive_core::session::OverrideState;
use drive_core::voice::{
    TEMPLATE_AVOID_CHIP, TEMPLATE_MANEUVER_PREPARE, TEMPLATE_OVERRIDE_CONFIRM,
};
use drive_core::{Session, SessionConfig};
use serde_json::{json, Value};
use std::collections::BTreeMap;

// ---- suppression cause abstraction -------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SuppressionCause {
    Call,
    AudioFocus,
}

impl SuppressionCause {
    const ALL: [Self; 2] = [Self::Call, Self::AudioFocus];

    fn suppress_event(self, at: u64) -> Event {
        Event {
            at_mono_ms: at,
            body: match self {
                Self::Call => EventBody::CallState { active: true },
                Self::AudioFocus => EventBody::AudioFocusLost {},
            },
        }
    }

    fn recover_event(self, at: u64) -> Event {
        Event {
            at_mono_ms: at,
            body: match self {
                Self::Call => EventBody::CallState { active: false },
                Self::AudioFocus => EventBody::AudioFocusGained {},
            },
        }
    }
}

// ---- route & fixture helpers -------------------------------------------------------------

#[derive(Clone, Copy)]
enum ManeuverSpec {
    Plain(Arrow),
    RightUnprotected,
}

/// Straight eastbound route with 100 m segments at `speed_m_s` (e.g. 10 m/s = 10 s / 100 m).
fn build_route(
    total_m: u32,
    speed_m_s: u32,
    maneuvers: Vec<(u32, u32, ManeuverSpec)>,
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
        "trip_id": "t-p2-focus",
        "trip_revision": "1",
        "route_revision": "0",
        "graph_version": "jp-2026.11.0"
    });
    let ms: Vec<Value> = maneuvers
        .into_iter()
        .map(|(ord, along_m, spec)| {
            let shape_idx = along_m / step_m;
            let (arrow, crossing, sig) = match spec {
                ManeuverSpec::Plain(a) => (
                    a,
                    json!({"kind": "confirmed", "value": "no_crossing", "source_ref": "osm:n0"}),
                    json!({"kind": "unknown", "reason": "missing"}),
                ),
                ManeuverSpec::RightUnprotected => (
                    Arrow::Right,
                    json!({"kind": "confirmed", "value": "across_oncoming", "source_ref": "osm:n1"}),
                    json!({"kind": "confirmed", "value": "absent", "source_ref": "osm:n1"}),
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
        }]
    }))
    .unwrap()
}

/// Alternate route starting at `start_edge` (sharing `shared_edges`, then diverging to
/// `alt_edge_base + i`) with optional maneuvers.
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
            let (arrow, crossing, sig) = match spec {
                ManeuverSpec::Plain(a) => (
                    a,
                    json!({"kind": "confirmed", "value": "no_crossing", "source_ref": "osm:n0"}),
                    json!({"kind": "unknown", "reason": "missing"}),
                ),
                ManeuverSpec::RightUnprotected => (
                    Arrow::Right,
                    json!({"kind": "confirmed", "value": "across_oncoming", "source_ref": "osm:n1"}),
                    json!({"kind": "confirmed", "value": "absent", "source_ref": "osm:n1"}),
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

fn p1_speaks(out: &TickOutput) -> Vec<(&str, &str)> {
    out.voice_cmds
        .iter()
        .filter_map(|c| match c {
            VoiceCmd::Speak {
                token,
                priority: VoicePriority::P1,
                template_id,
                ..
            } => Some((token.as_str(), template_id.as_str())),
            _ => None,
        })
        .collect()
}

fn p3_speaks(out: &TickOutput) -> Vec<(&str, &str)> {
    out.voice_cmds
        .iter()
        .filter_map(|c| match c {
            VoiceCmd::SpeakContent { token, content_ref } => {
                Some((token.as_str(), content_ref.as_str()))
            }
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
            intent_contract_id: "ic-p2-focus".into(),
            route_key: rk.clone(),
            profile: IntentProfile::default(),
        },
        utterance_id: format!("u-{at}"),
        utterance_mono_ms: at,
        ref_frame_seq: frame_seq,
        pending_offer_id: None,
    }
}

fn drive_override_to_confirm(
    s: &mut Session,
    rk: &RouteKey,
    t0: u64,
    code_line: &str,
    base_eta_ms: u64,
    alt_eta_ms: u64,
) -> (String, String) {
    let val = s
        .validate_override(validate_ovr_req(code_line, rk, t0, s.frame_seq()))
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

fn drive_override_to_no_route(s: &mut Session, rk: &RouteKey, t0: u64, code_line: &str) {
    let val = s
        .validate_override(validate_ovr_req(code_line, rk, t0, s.frame_seq()))
        .unwrap();
    assert!(matches!(val, ValidateOverrideResult::Applied { .. }));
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
    // Over detour cap -> triggers override_no_route
    let res = s.avoid_offer_eval(&AvoidOfferEvalRequest {
        req_id,
        now_mono_ms: t0 + 500,
        alt_facts: make_facts(&rk.graph_version, 1_200_000, 0, 0),
        base_facts: make_facts(&rk.graph_version, 600_000, 2, 0),
        max_detour_ratio_permille: None,
    });
    assert!(
        matches!(res, AvoidOfferEvalResult::Declined { .. }),
        "expected Declined, got {res:?}"
    );
}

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

// ---- 1. override_confirm -----------------------------------------------------------------

#[test]
fn override_confirm_suppressed_stopped_and_recovered_on_call_and_audio_focus() {
    let b = build_route(
        3_000,
        10,
        vec![
            (0, 2_000, ManeuverSpec::RightUnprotected),
            (1, 3_000, ManeuverSpec::Plain(Arrow::Arrive)),
        ],
    );

    for cause in SuppressionCause::ALL {
        // (a) Already suppressed before avoid_offer_eval -> ShowConfirm shown, 0 P2 Speak, 0 Stop;
        //     recovery does not retroactively speak; dismissing emits 0 Stop.
        let mut s = Session::new(SessionConfig {
            fix_stale_ms: 200_000,
            ..Default::default()
        });
        let rk = commit_initial(&mut s, &b);
        let _ = tick(
            &mut s,
            10_000,
            Some(fix_xy(&b, 10_000, 10_000, 0)),
            vec![cause.suppress_event(10_000)],
        );
        let (_req1, oid1) =
            drive_override_to_confirm(&mut s, &rk, 11_000, "OVR rc=H", 600_000, 720_000);
        let o_sup = tick(&mut s, 11_600, None, vec![]);
        assert!(
            o_sup.ui_cmds.iter().any(
                |u| matches!(u, UiCmd::ShowConfirm { override_id, .. } if override_id == &oid1)
            ),
            "{cause:?}: ShowConfirm must still appear while P2 voice is suppressed"
        );
        assert!(
            p2_speaks(&o_sup).is_empty(),
            "{cause:?}: override_confirm must be suppressed before speech"
        );
        assert!(stops(&o_sup).is_empty());

        // Recover while still Confirming -> must NOT retroactively speak old override_confirm.
        let o_rec1 = tick(&mut s, 12_000, None, vec![cause.recover_event(12_000)]);
        assert!(p2_speaks(&o_rec1).is_empty());
        assert!(stops(&o_rec1).is_empty());

        // Cancel it via SLM NO -> Dismiss{Cancelled} with 0 Stop (never spoke).
        let _ = s
            .validate_override(validate_ovr_req("NO", &rk, 12_500, s.frame_seq()))
            .unwrap();
        let o_cxl = tick(&mut s, 12_600, None, vec![]);
        assert_eq!(
            o_cxl.ui_cmds,
            vec![UiCmd::Dismiss {
                target_id: oid1,
                reason: DismissReason::Cancelled,
            }]
        );
        assert!(stops(&o_cxl).is_empty());

        // (b) After recovery: new override_confirm speaks normally; mid-speech suppression emits Stop.
        let (_req2, oid2) =
            drive_override_to_confirm(&mut s, &rk, 15_000, "OVR rc=H", 600_000, 660_000);
        let o_spk = tick(&mut s, 15_600, None, vec![]);
        let sp = p2_speaks(&o_spk);
        assert_eq!(
            sp.len(),
            1,
            "{cause:?}: override_confirm must speak after recovery"
        );
        assert_eq!(sp[0].1, TEMPLATE_OVERRIDE_CONFIRM);
        assert_eq!(sp[0].2["delta_eta_s"], VoiceParamValue::int(60));
        let tok2 = sp[0].0.to_owned();

        // Suppress while speaking -> Stop(tok2), Confirming stays active.
        let o_stop = tick(&mut s, 16_000, None, vec![cause.suppress_event(16_000)]);
        assert_eq!(stops(&o_stop), vec![tok2.as_str()]);
        assert!(matches!(
            s.override_state(),
            OverrideState::Confirming { .. }
        ));

        // Idempotent second suppression -> 0 duplicate Stop.
        let o_dup = tick(&mut s, 16_200, None, vec![cause.suppress_event(16_200)]);
        assert!(stops(&o_dup).is_empty());

        // Recover -> must NOT re-speak stopped override_confirm.
        let o_rec2 = tick(&mut s, 16_500, None, vec![cause.recover_event(16_500)]);
        assert!(p2_speaks(&o_rec2).is_empty());

        // Cancel Confirming -> Dismiss without duplicate Stop.
        let _ = s
            .validate_override(validate_ovr_req("NO", &rk, 17_000, s.frame_seq()))
            .unwrap();
        let o_cxl2 = tick(&mut s, 17_100, None, vec![]);
        assert_eq!(
            o_cxl2.ui_cmds,
            vec![UiCmd::Dismiss {
                target_id: oid2,
                reason: DismissReason::Cancelled,
            }]
        );
        assert!(
            stops(&o_cxl2).is_empty(),
            "{cause:?}: no duplicate Stop on dismiss"
        );

        // (c) Queued (unsent) override_confirm + same-tick suppression -> removed before dispatch
        //     (ShowConfirm emitted, 0 Speak, 0 Stop).
        let (_req3, oid3) =
            drive_override_to_confirm(&mut s, &rk, 20_000, "OVR rc=H", 600_000, 690_000);
        let o_same = tick(&mut s, 20_600, None, vec![cause.suppress_event(20_600)]);
        assert!(o_same
            .ui_cmds
            .iter()
            .any(|u| matches!(u, UiCmd::ShowConfirm { override_id, .. } if override_id == &oid3)));
        assert!(
            p2_speaks(&o_same).is_empty(),
            "{cause:?}: unsent pending override_confirm must be suppressed on same tick"
        );
        assert!(
            stops(&o_same).is_empty(),
            "{cause:?}: unsent override_confirm must not emit Stop"
        );

        // Recover & cancel, then verify TtsDone prevents redundant Stop on later suppression.
        let _ = tick(&mut s, 21_000, None, vec![cause.recover_event(21_000)]);
        let _ = s
            .validate_override(validate_ovr_req("NO", &rk, 21_100, s.frame_seq()))
            .unwrap();
        let _ = tick(&mut s, 21_200, None, vec![]);

        let (_req4, _oid4) =
            drive_override_to_confirm(&mut s, &rk, 22_000, "OVR rc=H", 600_000, 630_000);
        let o_spk4 = tick(&mut s, 22_600, None, vec![]);
        let tok4 = p2_speaks(&o_spk4)[0].0.to_owned();
        let _ = tick(
            &mut s,
            23_000,
            None,
            vec![Event {
                at_mono_ms: 23_000,
                body: EventBody::TtsDone { token: tok4 },
            }],
        );
        let o_after_done = tick(&mut s, 23_100, None, vec![cause.suppress_event(23_100)]);
        assert!(
            stops(&o_after_done).is_empty(),
            "{cause:?}: no Stop after TtsDone"
        );
    }
}

/// Builds a route with `count` spaced `RightUnprotected` avoid targets at
/// `(i + 1) * 3_000 m`, each followed by 3 plain maneuvers (+100/+200/+300 m) so the next
/// avoid target stays outside `UPCOMING_MAX = 3` and `trigger_eta_ms = 120 s` until the
/// vehicle advances past the previous target.
fn spaced_avoid_route(count: u32) -> RouteBundle {
    let mut ms = Vec::new();
    let mut ord = 0u32;
    for i in 0..count {
        let base_m = (i + 1) * 3_000;
        ms.push((ord, base_m, ManeuverSpec::RightUnprotected));
        ord += 1;
        for step in 1..=3u32 {
            ms.push((ord, base_m + step * 100, ManeuverSpec::Plain(Arrow::Left)));
            ord += 1;
        }
    }
    let total_m = (count + 1) * 3_000;
    ms.push((ord, total_m, ManeuverSpec::Plain(Arrow::Arrive)));
    build_route(total_m, 10, ms)
}

// ---- 2. avoid_chip -----------------------------------------------------------------------

#[test]
fn avoid_chip_suppressed_stopped_and_recovered_on_call_and_audio_focus() {
    let b = spaced_avoid_route(3);

    for cause in SuppressionCause::ALL {
        let mut s = Session::new(SessionConfig {
            fix_stale_ms: 200_000,
            avoid_chip_lookahead: true,
            ..Default::default()
        });
        commit_initial(&mut s, &b);

        // (a) Suppressed before speaking -> expires past deadline without speaking or consuming quota.
        let _ = tick(&mut s, 5_000, None, vec![cause.suppress_event(5_000)]);
        // Target 0 at 3000 m: approach at x = 2500 m (t = 10_000) -> 500 m = 50 s before branch,
        // earliest = 42.5 s <= 60 s, deadline = 10_000 + 42_500 - 20_000 = 32_500.
        let (_req0, off0) = drive_avoid_to_offered(&mut s, &b, 10_000, 250_000, 30_000);
        let o_sup = tick(&mut s, 10_500, None, vec![]);
        assert_eq!(shown_offers(o_sup.horizon.as_ref()).len(), 1);
        assert!(
            p2_speaks(&o_sup).is_empty(),
            "{cause:?}: avoid_chip must be suppressed before speaking"
        );
        assert_eq!(
            s.avoid_voice_count(),
            0,
            "{cause:?}: quota must not be consumed"
        );

        // Let offer expire while still suppressed -> Dismiss{Expired}, quota still 0.
        let o_exp = tick(&mut s, 32_500, None, vec![]);
        assert_eq!(
            o_exp.ui_cmds,
            vec![UiCmd::Dismiss {
                target_id: off0.offer_id,
                reason: DismissReason::Expired,
            }]
        );
        assert!(p2_speaks(&o_exp).is_empty());
        assert!(stops(&o_exp).is_empty());
        assert_eq!(s.avoid_voice_count(), 0);

        // (b) Suppressed before speaking on target 1 (6000 m), then recovered BEFORE deadline ->
        //     speaks once! Then mid-speech suppression -> Stop(tok1), recovery does NOT re-speak.
        // First sample past target 0 + its 3 plain maneuvers (3400 m), then approach target 1 at 5500 m.
        let _ = tick(&mut s, 49_000, Some(fix_xy(&b, 49_000, 340_000, 0)), vec![]);
        let (_req1, off1) = drive_avoid_to_offered(&mut s, &b, 50_000, 550_000, 60_000);
        let o_sup1 = tick(&mut s, 50_500, None, vec![]);
        assert_eq!(shown_offers(o_sup1.horizon.as_ref()).len(), 1);
        assert!(p2_speaks(&o_sup1).is_empty());
        assert_eq!(s.avoid_voice_count(), 0);

        // Recover at t = 51_000 (< deadline 72_500) -> avoid_chip speaks once, count = 1.
        let o_rec1 = tick(&mut s, 51_000, None, vec![cause.recover_event(51_000)]);
        let sp1 = p2_speaks(&o_rec1);
        assert_eq!(
            sp1.len(),
            1,
            "{cause:?}: avoid_chip should speak once upon recovery before deadline"
        );
        assert_eq!(sp1[0].1, TEMPLATE_AVOID_CHIP);
        assert_eq!(sp1[0].2["delta_eta_s"], VoiceParamValue::int(60));
        assert_eq!(s.avoid_voice_count(), 1);
        let tok1 = sp1[0].0.to_owned();

        // Mid-speech suppression -> Stop(tok1).
        let o_stop1 = tick(&mut s, 52_000, None, vec![cause.suppress_event(52_000)]);
        assert_eq!(stops(&o_stop1), vec![tok1.as_str()]);
        assert!(matches!(s.avoid_state(), AvoidState::Offered { .. }));

        // Recover again before deadline -> MUST NOT re-speak stopped avoid_chip (same as P3).
        let o_rec2 = tick(&mut s, 53_000, None, vec![cause.recover_event(53_000)]);
        assert!(
            p2_speaks(&o_rec2).is_empty(),
            "{cause:?}: stopped avoid_chip must not resume on recovery"
        );
        assert_eq!(s.avoid_voice_count(), 1);

        // Expire -> Dismiss{Expired} with 0 duplicate Stop.
        let o_exp1 = tick(&mut s, 72_500, None, vec![]);
        assert_eq!(
            o_exp1.ui_cmds,
            vec![UiCmd::Dismiss {
                target_id: off1.offer_id,
                reason: DismissReason::Expired,
            }]
        );
        assert!(
            !stops(&o_exp1).contains(&tok1.as_str()),
            "{cause:?}: no duplicate Stop for tok1 on expiry"
        );

        // (c) Next avoid_chip offer on target 2 (9000 m) after recovery works normally (count = 2).
        let _ = tick(&mut s, 99_000, Some(fix_xy(&b, 99_000, 640_000, 0)), vec![]);
        let (_req2, _off2) = drive_avoid_to_offered(&mut s, &b, 100_000, 850_000, 45_000);
        let o_spk2 = tick(&mut s, 100_500, None, vec![]);
        let sp2 = p2_speaks(&o_spk2);
        assert_eq!(sp2.len(), 1);
        assert_eq!(sp2[0].1, TEMPLATE_AVOID_CHIP);
        assert_eq!(s.avoid_voice_count(), 2);

        // (d) Offer created earlier than 60 s lead time while suppressed -> next_wake does NOT
        //     schedule announce_at; recovering BEFORE announce_at re-schedules announce_at and
        //     speaks right on time.
        let b_early = build_route(
            3_000,
            10,
            vec![
                (0, 2_000, ManeuverSpec::RightUnprotected),
                (1, 3_000, ManeuverSpec::Plain(Arrow::Arrive)),
            ],
        );
        let mut s_early = Session::new(SessionConfig {
            fix_stale_ms: 200_000,
            avoid_chip_lookahead: true,
            ..Default::default()
        });
        commit_initial(&mut s_early, &b_early);
        // At x = 1000 m (t = 10_000): 1000 m = 100 s before m0 -> earliest = 85_000 ms,
        // announce_at = 10_000 + 85_000 - 60_000 = 35_000, deadline = 10_000 + 85_000 - 20_000 = 75_000.
        let _ = tick(&mut s_early, 9_000, None, vec![cause.suppress_event(9_000)]);
        let (_req_e, off_e) =
            drive_avoid_to_offered(&mut s_early, &b_early, 10_000, 100_000, 30_000);
        let o_wait = tick(&mut s_early, 10_500, None, vec![]);
        assert!(p2_speaks(&o_wait).is_empty());
        assert_ne!(
            o_wait.next_wake_mono_ms,
            Some(35_000),
            "{cause:?}: should not schedule avoid_voice_wake while suppressed"
        );
        // Recover at t = 20_000 (< announce_at 35_000) -> next_wake now includes 35_000!
        let o_rec_e = tick(
            &mut s_early,
            20_000,
            None,
            vec![cause.recover_event(20_000)],
        );
        assert!(p2_speaks(&o_rec_e).is_empty());
        assert_eq!(o_rec_e.next_wake_mono_ms, Some(35_000));
        // At t = 35_000 -> speaks once!
        let o_fire = tick(&mut s_early, 35_000, None, vec![]);
        let sp_e = p2_speaks(&o_fire);
        assert_eq!(sp_e.len(), 1);
        assert_eq!(sp_e[0].1, TEMPLATE_AVOID_CHIP);
        assert_eq!(s_early.avoid_voice_count(), 1);
        assert_eq!(off_e.decision_deadline_monotonic_ms, 75_000);
    }
}

#[test]
fn avoid_chip_suppression_never_consumes_five_per_trip_quota() {
    // 7 spaced right-turn maneuvers (3 km apart + 3 plain buffers each): first 2 suppressed
    // through expiry, remaining 5 must all speak (reaching 5/5).
    let b = spaced_avoid_route(7);

    let mut s = Session::new(SessionConfig {
        fix_stale_ms: 200_000,
        avoid_chip_lookahead: true,
        ..Default::default()
    });
    commit_initial(&mut s, &b);

    // Target 0 (3000 m): suppressed by CallState { active: true } until expiry.
    let _ = tick(
        &mut s,
        5_000,
        None,
        vec![SuppressionCause::Call.suppress_event(5_000)],
    );
    let (_r0, off0) = drive_avoid_to_offered(&mut s, &b, 10_000, 250_000, 30_000);
    let o0 = tick(&mut s, 10_500, None, vec![]);
    assert!(p2_speaks(&o0).is_empty());
    let _ = tick(&mut s, off0.decision_deadline_monotonic_ms, None, vec![]);
    assert_eq!(s.avoid_voice_count(), 0);
    let _ = tick(
        &mut s,
        off0.decision_deadline_monotonic_ms + 100,
        None,
        vec![SuppressionCause::Call.recover_event(off0.decision_deadline_monotonic_ms + 100)],
    );

    // Target 1 (6000 m): suppressed by AudioFocusLost until expiry.
    let t1 = 100_000;
    let _ = tick(
        &mut s,
        t1 - 1_000,
        Some(fix_xy(&b, t1 - 1_000, 340_000, 0)),
        vec![SuppressionCause::AudioFocus.suppress_event(t1 - 1_000)],
    );
    let (_r1, off1) = drive_avoid_to_offered(&mut s, &b, t1, 550_000, 30_000);
    let o1 = tick(&mut s, t1 + 500, None, vec![]);
    assert!(p2_speaks(&o1).is_empty());
    let _ = tick(&mut s, off1.decision_deadline_monotonic_ms, None, vec![]);
    assert_eq!(s.avoid_voice_count(), 0);
    let _ = tick(
        &mut s,
        off1.decision_deadline_monotonic_ms + 100,
        None,
        vec![SuppressionCause::AudioFocus.recover_event(off1.decision_deadline_monotonic_ms + 100)],
    );

    // Targets 2..=6 (5 offers after recovery): all 5 must speak!
    for i in 2..7u32 {
        let t = (u64::from(i) + 1) * 100_000;
        let prev_branch_m = i * 3_000;
        let pass_cm = i64::from((prev_branch_m + 400) * 100);
        let _ = tick(
            &mut s,
            t - 1_000,
            Some(fix_xy(&b, t - 1_000, pass_cm, 0)),
            vec![],
        );
        let anchor_m = (i + 1) * 3_000;
        let x_cm = i64::from((anchor_m - 500) * 100);
        let (_req, off) = drive_avoid_to_offered(&mut s, &b, t, x_cm, 30_000);
        let out = tick(&mut s, t + 500, None, vec![]);
        let sp = p2_speaks(&out);
        assert_eq!(sp.len(), 1, "post-recovery offer #{i} must speak");
        assert_eq!(sp[0].1, TEMPLATE_AVOID_CHIP);
        assert_eq!(s.avoid_voice_count(), i - 1);
        let _ = tick(&mut s, off.decision_deadline_monotonic_ms, None, vec![]);
    }
    assert_eq!(s.avoid_voice_count(), 5);
}

// ---- 3. override_no_route ----------------------------------------------------------------

#[test]
fn override_no_route_suppressed_stopped_and_recovered_on_call_and_audio_focus() {
    let b = build_route(
        3_000,
        10,
        vec![
            (0, 2_000, ManeuverSpec::RightUnprotected),
            (1, 3_000, ManeuverSpec::Plain(Arrow::Arrive)),
        ],
    );

    for cause in SuppressionCause::ALL {
        let mut s = Session::new(SessionConfig {
            fix_stale_ms: 200_000,
            ..Default::default()
        });
        let rk = commit_initial(&mut s, &b);
        let _ = tick(
            &mut s,
            10_000,
            Some(fix_xy(&b, 10_000, 10_000, 0)),
            vec![cause.suppress_event(10_000)],
        );

        // (a) Eval decline while suppressed -> 0 P2 Speak, 0 Stop; recovery does not speak late.
        drive_override_to_no_route(&mut s, &rk, 11_000, "OVR rc=H");
        let o_sup = tick(&mut s, 11_600, None, vec![]);
        assert!(
            p2_speaks(&o_sup).is_empty(),
            "{cause:?}: override_no_route must be suppressed before speech"
        );
        assert!(stops(&o_sup).is_empty());

        let o_rec = tick(&mut s, 12_000, None, vec![cause.recover_event(12_000)]);
        assert!(p2_speaks(&o_rec).is_empty());

        // (b) After recovery: override_no_route speaks normally; mid-speech suppression -> Stop.
        drive_override_to_no_route(&mut s, &rk, 15_000, "OVR nr=H");
        let o_spk = tick(&mut s, 15_600, None, vec![]);
        let sp = p2_speaks(&o_spk);
        assert_eq!(
            sp.len(),
            1,
            "{cause:?}: override_no_route must speak after recovery"
        );
        assert_eq!(sp[0].1, OVERRIDE_NO_ROUTE_TEMPLATE_ID);
        let tok = sp[0].0.to_owned();

        let o_stop = tick(&mut s, 16_000, None, vec![cause.suppress_event(16_000)]);
        assert_eq!(stops(&o_stop), vec![tok.as_str()]);

        // Recover -> must NOT re-speak stopped override_no_route.
        let o_rec2 = tick(&mut s, 16_500, None, vec![cause.recover_event(16_500)]);
        assert!(p2_speaks(&o_rec2).is_empty());

        // (c) Queued (unsent) override_no_route + same-tick suppression -> 0 Speak, 0 Stop.
        drive_override_to_no_route(&mut s, &rk, 20_000, "OVR mg=H");
        let o_same = tick(&mut s, 20_600, None, vec![cause.suppress_event(20_600)]);
        assert!(p2_speaks(&o_same).is_empty());
        assert!(stops(&o_same).is_empty());

        // (d) Past-divergence route_commit rejection path while suppressed -> Stale error, 0 Speak.
        // Recover first so we can get override confirm & consent, then suppress before commit.
        let _ = tick(&mut s, 25_000, None, vec![cause.recover_event(25_000)]);
        let (req_div, oid_div) =
            drive_override_to_confirm(&mut s, &rk, 26_000, "OVR rc=H", 600_000, 660_000);
        let _ = tick(&mut s, 26_600, None, vec![]);
        // Consent via tap
        let _ = tick(
            &mut s,
            27_000,
            None,
            vec![Event {
                at_mono_ms: 27_000,
                body: EventBody::UserTap {
                    target_id: oid_div,
                    action: TapAction::Confirm,
                },
            }],
        );
        // Advance vehicle past divergence (start_progress = 10_000 cm = edge 1; alt shares edge 1
        // and diverges at 20_000 cm; move vehicle to 25_000 cm) and suppress!
        let _ = tick(
            &mut s,
            28_000,
            Some(fix_xy(&b, 28_000, 25_000, 0)),
            vec![cause.suppress_event(28_000)],
        );
        let alt_past = build_alt_route(
            &b,
            1,
            1,
            9_000,
            60_000,
            vec![(0, 2_900, ManeuverSpec::Plain(Arrow::Arrive))],
        );
        let err = s
            .route_commit(&RouteCommitRequest {
                req_id: req_div,
                expected_route_key: Some(rk.clone()),
                bundle: alt_past,
                accepted_avoid_transitions: None,
            })
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Stale);
        let o_div = tick(&mut s, 28_500, None, vec![]);
        assert!(
            p2_speaks(&o_div).is_empty(),
            "{cause:?}: past-divergence override_no_route must be suppressed"
        );
    }
}

// ---- 4. undo_unavailable -----------------------------------------------------------------

#[test]
fn undo_unavailable_suppressed_stopped_and_recovered_on_call_and_audio_focus() {
    let b = build_route(
        3_000,
        10,
        vec![
            (0, 2_000, ManeuverSpec::RightUnprotected),
            (1, 3_000, ManeuverSpec::Plain(Arrow::Arrive)),
        ],
    );

    for cause in SuppressionCause::ALL {
        let mut s = Session::new(SessionConfig {
            fix_stale_ms: 200_000,
            ..Default::default()
        });
        let rk = commit_initial(&mut s, &b);
        let _ = tick(&mut s, 10_000, Some(fix_xy(&b, 10_000, 10_000, 0)), vec![]);

        // (a) Already suppressed -> both UserTap{Undo} and validate_override("CXL") suppress voice.
        let _ = tick(&mut s, 11_000, None, vec![cause.suppress_event(11_000)]);
        let o_tap_sup = tick(
            &mut s,
            12_000,
            None,
            vec![Event {
                at_mono_ms: 12_000,
                body: EventBody::UserTap {
                    target_id: "nonexistent".into(),
                    action: TapAction::Undo,
                },
            }],
        );
        assert!(
            p2_speaks(&o_tap_sup).is_empty(),
            "{cause:?}: UserTap undo_unavailable must be suppressed"
        );
        assert!(stops(&o_tap_sup).is_empty());

        let cxl_res = s
            .validate_override(validate_ovr_req("CXL", &rk, 12_500, s.frame_seq()))
            .unwrap();
        assert_eq!(
            cxl_res,
            ValidateOverrideResult::Rejected {
                code: RejectCode::NoPendingTarget
            }
        );
        let o_cxl_sup = tick(&mut s, 12_600, None, vec![]);
        assert!(
            p2_speaks(&o_cxl_sup).is_empty(),
            "{cause:?}: validate_override CXL undo_unavailable must be suppressed"
        );

        // Recovery must NOT retroactively speak suppressed undo_unavailable.
        let o_rec = tick(&mut s, 13_000, None, vec![cause.recover_event(13_000)]);
        assert!(p2_speaks(&o_rec).is_empty());

        // (b) After recovery -> speaks normally; mid-speech suppression -> Stop(tok).
        let o_spk = tick(
            &mut s,
            14_000,
            None,
            vec![Event {
                at_mono_ms: 14_000,
                body: EventBody::UserTap {
                    target_id: "nonexistent".into(),
                    action: TapAction::Undo,
                },
            }],
        );
        let sp = p2_speaks(&o_spk);
        assert_eq!(
            sp.len(),
            1,
            "{cause:?}: undo_unavailable must speak after recovery"
        );
        assert_eq!(sp[0].1, UNDO_UNAVAILABLE_TEMPLATE_ID);
        let tok = sp[0].0.to_owned();

        let o_stop = tick(&mut s, 14_500, None, vec![cause.suppress_event(14_500)]);
        assert_eq!(stops(&o_stop), vec![tok.as_str()]);

        // Recover -> must NOT re-speak stopped undo_unavailable.
        let o_rec2 = tick(&mut s, 15_000, None, vec![cause.recover_event(15_000)]);
        assert!(p2_speaks(&o_rec2).is_empty());

        // (c) Same-tick: [UserTap{Undo}, suppress] removes unsent Speak -> 0 Speak, 0 Stop.
        let o_same_rev = tick(
            &mut s,
            16_000,
            None,
            vec![
                Event {
                    at_mono_ms: 15_900,
                    body: EventBody::UserTap {
                        target_id: "nonexistent".into(),
                        action: TapAction::Undo,
                    },
                },
                cause.suppress_event(16_000),
            ],
        );
        assert!(p2_speaks(&o_same_rev).is_empty());
        assert!(stops(&o_same_rev).is_empty());

        // (d) Same-tick recovery: [recover, UserTap{Undo}] -> speaks normally!
        let o_same_rec = tick(
            &mut s,
            17_000,
            None,
            vec![
                cause.recover_event(16_900),
                Event {
                    at_mono_ms: 17_000,
                    body: EventBody::UserTap {
                        target_id: "nonexistent".into(),
                        action: TapAction::Undo,
                    },
                },
            ],
        );
        let sp_rec = p2_speaks(&o_same_rec);
        assert_eq!(sp_rec.len(), 1);
        assert_eq!(sp_rec[0].1, UNDO_UNAVAILABLE_TEMPLATE_ID);
        let tok_rec = sp_rec[0].0.to_owned();

        // TtsDone then suppress -> 0 Stop.
        let _ = tick(
            &mut s,
            17_500,
            None,
            vec![Event {
                at_mono_ms: 17_500,
                body: EventBody::TtsDone { token: tok_rec },
            }],
        );
        let o_done = tick(&mut s, 17_600, None, vec![cause.suppress_event(17_600)]);
        assert!(stops(&o_done).is_empty());
        let _ = tick(&mut s, 18_000, None, vec![cause.recover_event(18_000)]);

        // validate_override("CXL") after recovery also speaks undo_unavailable.
        let _ = s
            .validate_override(validate_ovr_req("CXL", &rk, 19_000, s.frame_seq()))
            .unwrap();
        let o_cxl_ok = tick(&mut s, 19_100, None, vec![]);
        let sp_cxl = p2_speaks(&o_cxl_ok);
        assert_eq!(sp_cxl.len(), 1);
        assert_eq!(sp_cxl[0].1, UNDO_UNAVAILABLE_TEMPLATE_ID);

        // (e) Dict CXL ("戻して") refusal (expired 5 s undo window) suppressed while active,
        //     and speaks normally after recovery.
        let (_req_u, oid_u) =
            drive_override_to_confirm(&mut s, &rk, 25_000, "OVR rc=H", 600_000, 660_000);
        let _ = tick(&mut s, 25_600, None, vec![]);
        let _ = tick(
            &mut s,
            26_000,
            None,
            vec![Event {
                at_mono_ms: 26_000,
                body: EventBody::UserTap {
                    target_id: oid_u,
                    action: TapAction::Confirm,
                },
            }],
        );
        // Suppress and let 5 s undo window expire (> 26_000 + 5_000 = 31_000) -> dict "戻して"
        // refuses undo without speaking undo_unavailable.
        let o_dict_sup = tick(
            &mut s,
            32_000,
            None,
            vec![
                cause.suppress_event(31_500),
                Event {
                    at_mono_ms: 32_000,
                    body: EventBody::AsrResult {
                        utterance_id: "u-dict-sup".into(),
                        text_class: TextClass::Dict,
                        dict_norm: Some("戻して".into()),
                    },
                },
            ],
        );
        assert!(
            p2_speaks(&o_dict_sup).is_empty(),
            "{cause:?}: dict CXL undo_unavailable must be suppressed"
        );
        // Recover, create another expired undo window, verify dict "戻して" speaks undo_unavailable.
        let _ = tick(&mut s, 32_500, None, vec![cause.recover_event(32_500)]);
        let (_req_u2, oid_u2) =
            drive_override_to_confirm(&mut s, &rk, 33_000, "OVR rc=H", 600_000, 660_000);
        let _ = tick(&mut s, 33_600, None, vec![]);
        let _ = tick(
            &mut s,
            34_000,
            None,
            vec![Event {
                at_mono_ms: 34_000,
                body: EventBody::UserTap {
                    target_id: oid_u2,
                    action: TapAction::Confirm,
                },
            }],
        );
        let o_dict_ok = tick(
            &mut s,
            40_000,
            None,
            vec![Event {
                at_mono_ms: 40_000,
                body: EventBody::AsrResult {
                    utterance_id: "u-dict-ok".into(),
                    text_class: TextClass::Dict,
                    dict_norm: Some("戻して".into()),
                },
            }],
        );
        let sp_dict = p2_speaks(&o_dict_ok);
        assert_eq!(sp_dict.len(), 1);
        assert_eq!(sp_dict[0].1, UNDO_UNAVAILABLE_TEMPLATE_ID);
    }
}

// ---- 5. Overlap, route change persistence, P1 immunity/ordering, and P3 coexistence ------

#[test]
fn combined_call_and_audio_focus_overlap_route_change_persistence_and_p1_p3_coexistence() {
    // (a) Overlapping call + audio_focus: P2 stays suppressed until BOTH clear.
    {
        let b = build_route(
            3_000,
            10,
            vec![
                (0, 2_000, ManeuverSpec::RightUnprotected),
                (1, 3_000, ManeuverSpec::Plain(Arrow::Arrive)),
            ],
        );
        let mut s = Session::new(SessionConfig {
            fix_stale_ms: 200_000,
            ..Default::default()
        });
        let rk = commit_initial(&mut s, &b);
        let _ = tick(
            &mut s,
            10_000,
            Some(fix_xy(&b, 10_000, 10_000, 0)),
            vec![
                Event {
                    at_mono_ms: 10_000,
                    body: EventBody::CallState { active: true },
                },
                Event {
                    at_mono_ms: 10_000,
                    body: EventBody::AudioFocusLost {},
                },
            ],
        );

        // End call while audio_focus_lost is still active -> P2 stays suppressed.
        let o1 = tick(
            &mut s,
            11_000,
            None,
            vec![
                Event {
                    at_mono_ms: 11_000,
                    body: EventBody::CallState { active: false },
                },
                Event {
                    at_mono_ms: 11_000,
                    body: EventBody::UserTap {
                        target_id: "x".into(),
                        action: TapAction::Undo,
                    },
                },
            ],
        );
        assert!(p2_speaks(&o1).is_empty());

        // Start call again and regain audio focus -> P2 STILL suppressed by call!
        let o2 = tick(
            &mut s,
            12_000,
            None,
            vec![
                Event {
                    at_mono_ms: 12_000,
                    body: EventBody::CallState { active: true },
                },
                Event {
                    at_mono_ms: 12_000,
                    body: EventBody::AudioFocusGained {},
                },
                Event {
                    at_mono_ms: 12_000,
                    body: EventBody::UserTap {
                        target_id: "x".into(),
                        action: TapAction::Undo,
                    },
                },
            ],
        );
        assert!(p2_speaks(&o2).is_empty());

        // Persist across route commit (rev 1 -> rev 2): call_active stays true!
        s.issue_commit_for_test("reroute-1", rk.clone());
        let b2 = build_alt_route(
            &b,
            0,
            1,
            8_000,
            0,
            vec![(0, 3_000, ManeuverSpec::Plain(Arrow::Arrive))],
        );
        let _rk2 = s
            .route_commit(&RouteCommitRequest {
                req_id: "reroute-1".into(),
                expected_route_key: Some(rk),
                bundle: b2,
                accepted_avoid_transitions: None,
            })
            .unwrap()
            .route_key;
        let o3 = tick(
            &mut s,
            13_000,
            None,
            vec![Event {
                at_mono_ms: 13_000,
                body: EventBody::UserTap {
                    target_id: "x".into(),
                    action: TapAction::Undo,
                },
            }],
        );
        // P1 route_changed STILL speaks during active call; P2 undo_unavailable is suppressed!
        assert_eq!(p1_speaks(&o3).len(), 1);
        assert!(p2_speaks(&o3).is_empty());

        // Now end call (both clear) -> P2 speaks normally!
        let o4 = tick(
            &mut s,
            14_000,
            None,
            vec![
                Event {
                    at_mono_ms: 14_000,
                    body: EventBody::CallState { active: false },
                },
                Event {
                    at_mono_ms: 14_000,
                    body: EventBody::UserTap {
                        target_id: "x".into(),
                        action: TapAction::Undo,
                    },
                },
            ],
        );
        assert_eq!(p2_speaks(&o4).len(), 1);
        assert_eq!(p2_speaks(&o4)[0].1, UNDO_UNAVAILABLE_TEMPLATE_ID);
    }

    // (b) P1 maneuver_prepare fires on the same tick as CallState{active: true} while P2 is active:
    //     Stop(P2) emitted ONCE and strictly BEFORE Speak(P1); P1 is NOT suppressed by call.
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
        // At x = 600 m (t = 10_000): 400 m = 40 s before m0 (1000 m) -> prepare_at = 20_000.
        let _ = tick(&mut s, 10_000, Some(fix_xy(&b, 10_000, 60_000, 0)), vec![]);
        let (_req, _oid) =
            drive_override_to_confirm(&mut s, &rk, 10_000, "OVR rc=H", 140_000, 160_000);
        let o_p2 = tick(&mut s, 10_600, None, vec![]);
        let p2_tok = p2_speaks(&o_p2)[0].0.to_owned();

        let o_both = tick(
            &mut s,
            20_000,
            None,
            vec![Event {
                at_mono_ms: 20_000,
                body: EventBody::CallState { active: true },
            }],
        );
        let stop_indices: Vec<usize> = o_both
            .voice_cmds
            .iter()
            .enumerate()
            .filter_map(|(i, c)| {
                matches!(c, VoiceCmd::Stop { token } if *token == p2_tok).then_some(i)
            })
            .collect();
        assert_eq!(
            stop_indices.len(),
            1,
            "P2 must be stopped exactly once (no duplicate Stop from call + P1)"
        );
        let p1_idx = o_both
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
            .expect("P1 maneuver_prepare must still fire during call");
        assert!(stop_indices[0] < p1_idx, "Stop(P2) must precede Speak(P1)");
    }

    // (c) P2 and P3 speaking together -> AudioFocusLost stops BOTH, SaveForLater only for P3.
    {
        let mut b = build_route(
            10_000,
            10,
            vec![(0, 10_000, ManeuverSpec::Plain(Arrow::Arrive))],
        );
        b.history_pois = vec![HistoryPoi {
            poi_id: "castle".into(),
            along_route_cm: 300_000,
            versions: vec![
                HistoryVersion {
                    kind: HistoryVersionKind::Short,
                    content_ref: "pack:castle:short".into(),
                    duration_ms: 10_000,
                },
                HistoryVersion {
                    kind: HistoryVersionKind::Summary,
                    content_ref: "pack:castle:summary".into(),
                    duration_ms: 5_000,
                },
            ],
        }];
        let mut s = Session::new(SessionConfig {
            fix_stale_ms: 200_000,
            ..Default::default()
        });
        commit_initial(&mut s, &b);

        // Start P3 at x = 1500 m (150_000 cm: 1.5 km before POI at 300_000 cm).
        let o_p3 = tick(
            &mut s,
            10_000,
            Some(fix_xy(&b, 10_000, 150_000, 0)),
            vec![Event {
                at_mono_ms: 10_000,
                body: EventBody::HistoryConsent { on: true },
            }],
        );
        assert_eq!(
            o_p3.horizon.as_ref().unwrap().status,
            HorizonStatus::Tracking
        );
        let p3_tok = p3_speaks(&o_p3)[0].0.to_owned();

        // Trigger P2 undo_unavailable while P3 is speaking (P2 does not preempt P3).
        let o_p2 = tick(
            &mut s,
            11_000,
            None,
            vec![Event {
                at_mono_ms: 11_000,
                body: EventBody::UserTap {
                    target_id: "none".into(),
                    action: TapAction::Undo,
                },
            }],
        );
        let p2_tok = p2_speaks(&o_p2)[0].0.to_owned();

        // AudioFocusLost -> stops BOTH P2 and P3; SaveForLater emitted ONLY for P3.
        let o_lost = tick(
            &mut s,
            12_000,
            None,
            vec![Event {
                at_mono_ms: 12_000,
                body: EventBody::AudioFocusLost {},
            }],
        );
        let st = stops(&o_lost);
        assert!(st.contains(&p2_tok.as_str()), "P2 must be stopped");
        assert!(st.contains(&p3_tok.as_str()), "P3 must be stopped");
        assert_eq!(
            o_lost.ui_cmds,
            vec![UiCmd::SaveForLater {
                poi_id: "castle".into(),
                reason: SaveForLaterReason::Interrupted,
            }]
        );
    }
}
