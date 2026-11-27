//! `dc_session_new` `resume{route_bundle, route_key}` tests (docs 04 §3.2, PR #23).

use contracts::horizon::HorizonStatus;
use contracts::route::{RouteBundle, RouteCommitRequest};
use contracts::tick::{Event, EventBody, Fix, PlannerCmd, SearchOutcome, TickInput, VoiceCmd};
use contracts::{ErrorCode, RouteKey, U64Str};
use drive_core::avoid::{AvoidState, UndoState};
use drive_core::history::PoiState;
use drive_core::{ResumeConfig, Session, SessionConfig};
use serde_json::Value;
use std::path::PathBuf;

fn valid_fixture(name: &str) -> Value {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../schema/fixtures/valid")
        .join(name);
    serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
}

fn min_bundle() -> RouteBundle {
    serde_json::from_value(valid_fixture("route-bundle.min.json")).unwrap()
}

fn resumed_key(bundle: &RouteBundle, rev: u64) -> RouteKey {
    RouteKey {
        route_revision: U64Str(rev),
        ..bundle.route_key.clone()
    }
}

/// Resuming loads the route at the given `route_key` without incrementing `route_revision`,
/// starts alignment from `uncertain`, preserves every `ManeuverId.route_key`, and returns to
/// `tracking` as soon as an on-route `Fix` arrives.
#[test]
fn resume_starts_uncertain_then_tracks_on_fix_keeping_maneuver_route_key() {
    let bundle = min_bundle();
    let rk = resumed_key(&bundle, 7);
    let mut s = Session::try_new(SessionConfig {
        resume: Some(ResumeConfig {
            route_bundle: bundle.clone(),
            route_key: rk.clone(),
        }),
        ..Default::default()
    })
    .unwrap();

    // Starts uncertain without requiring req_id or dc_route_commit.
    assert_eq!(s.horizon_status(1_000), Some(HorizonStatus::Uncertain));
    assert_eq!(s.route().unwrap().route_key, rk);

    // First tick without a Fix emits an uncertain horizon carrying the exact resumed route_key.
    let o0 = s.tick(TickInput {
        now_mono_ms: 1_000,
        fix: None,
        events: vec![],
    });
    let h0 = o0.horizon.expect("initial horizon after resume");
    assert_eq!(h0.status, HorizonStatus::Uncertain);
    assert_eq!(h0.route_key, rk);
    assert!(!h0.upcoming.is_empty());
    for entry in &h0.upcoming {
        assert_eq!(entry.maneuver.id.route_key, rk);
    }

    // On-route Fix (50 m east of start on segment 0) moves alignment to tracking
    // while keeping the exact same ManeuverId.route_key (route_revision = "7").
    let o1 = s.tick(TickInput {
        now_mono_ms: 1_100,
        fix: Some(Fix {
            at_mono_ms: 1_100,
            lat_e7: 350_000_000,
            lon_e7: 1_390_005_483,
            acc_cm: 300,
            bearing_cdeg: Some(9_000),
            speed_cm_s: Some(1_000),
        }),
        events: vec![],
    });
    let h1 = o1.horizon.expect("horizon transitions to tracking");
    assert_eq!(h1.status, HorizonStatus::Tracking);
    assert_eq!(h1.route_key, rk);
    assert_eq!(h1.upcoming[0].from_vehicle_m, Some(150));
    for entry in &h1.upcoming {
        assert_eq!(entry.maneuver.id.route_key, rk);
    }
    assert_eq!(s.horizon_status(1_100), Some(HorizonStatus::Tracking));
}

/// After `resume` at revision N, a subsequent normal `dc_route_commit` (reroute or plan
/// candidate) assigns revision N + 1, and `dc_route_commit`'s normal `req_id` and
/// `expected_route_key` guards still apply.
#[test]
fn resume_next_route_commit_is_revision_plus_one_and_guards_still_apply() {
    let bundle = min_bundle();
    let rk7 = resumed_key(&bundle, 7);
    let mut s = Session::try_new(SessionConfig {
        resume: Some(ResumeConfig {
            route_bundle: bundle.clone(),
            route_key: rk7.clone(),
        }),
        ..Default::default()
    })
    .unwrap();

    // expected_route_key: null is E_STALE because a route is already current.
    assert_eq!(
        s.route_commit(&RouteCommitRequest {
            req_id: "any".into(),
            expected_route_key: None,
            bundle: bundle.clone(),
        })
        .unwrap_err()
        .code,
        ErrorCode::Stale
    );
    // Unissued req_id with matching expected_route_key is still E_STALE (req_id bypass is
    // strictly for resume, not dc_route_commit).
    assert_eq!(
        s.route_commit(&RouteCommitRequest {
            req_id: "unissued".into(),
            expected_route_key: Some(rk7.clone()),
            bundle: bundle.clone(),
        })
        .unwrap_err()
        .code,
        ErrorCode::Stale
    );

    // Confirm tracking, then 3 off-route fixes trigger a reroute carrying rk7.
    s.tick(TickInput {
        now_mono_ms: 100,
        fix: Some(Fix {
            at_mono_ms: 100,
            lat_e7: 350_000_000,
            lon_e7: 1_390_005_483,
            acc_cm: 300,
            bearing_cdeg: Some(9_000),
            speed_cm_s: Some(1_000),
        }),
        events: vec![],
    });
    let mut reroute_req_id = None;
    for t in [200u64, 300, 400] {
        let out = s.tick(TickInput {
            now_mono_ms: t,
            fix: Some(Fix {
                at_mono_ms: t,
                lat_e7: 350_100_000,
                lon_e7: 1_390_005_483,
                acc_cm: 300,
                bearing_cdeg: None,
                speed_cm_s: None,
            }),
            events: vec![],
        });
        for cmd in out.planner_cmds {
            if let PlannerCmd::Start {
                req_id, route_key, ..
            } = cmd
            {
                assert_eq!(route_key, rk7);
                reroute_req_id = Some(req_id);
            }
        }
    }
    let req_id = reroute_req_id.expect("off-route starts reroute");
    let fin = s.tick(TickInput {
        now_mono_ms: 500,
        fix: None,
        events: vec![Event {
            at_mono_ms: 500,
            body: EventBody::SearchFinished {
                req_id: req_id.clone(),
                route_key: rk7.clone(),
                graph_version: rk7.graph_version.clone(),
                outcome: SearchOutcome::Ok,
                facts_ref: None,
                base_facts_ref: None,
                engine_ms: 50,
            },
        }],
    });
    assert!(fin.planner_cmds.iter().any(
        |c| matches!(c, PlannerCmd::Commit { req_id: r, route_key, .. } if r == &req_id && route_key == &rk7)
    ));

    // Normal dc_route_commit after resume assigns current + 1 (= 8).
    let committed = s
        .route_commit(&RouteCommitRequest {
            req_id,
            expected_route_key: Some(rk7.clone()),
            bundle: bundle.clone(),
        })
        .unwrap();
    assert_eq!(committed.route_key.route_revision, U64Str(8));
    assert_eq!(s.route().unwrap().route_key.route_revision, U64Str(8));
    for m in &s.route().unwrap().maneuvers {
        assert_eq!(m.id.route_key.route_revision, U64Str(8));
    }
}

/// Resuming does not carry over P3 spoken history, avoid-chip attempts, held results, or
/// active plans; `history_pois` from `route_bundle` are loaded cleanly with consent OFF.
#[test]
fn resume_does_not_carry_over_p3_avoid_held_or_plan_state() {
    let mut bundle_val = valid_fixture("route-bundle.history-pois.json");
    bundle_val["eta_ms"] = serde_json::json!(60_000);
    bundle_val["legs"][0]["edges"][0]["cum_time_ms"] = serde_json::json!(40_000);
    bundle_val["legs"][0]["edges"][1]["cum_time_ms"] = serde_json::json!(60_000);
    let bundle: RouteBundle = serde_json::from_value(bundle_val).unwrap();
    let rk = resumed_key(&bundle, 4);

    let mut s = Session::try_new(SessionConfig {
        p3_corridor_far_cm: 25_000,
        p3_corridor_near_cm: 5_000,
        resume: Some(ResumeConfig {
            route_bundle: bundle,
            route_key: rk,
        }),
        ..Default::default()
    })
    .unwrap();

    // No carried-over P3, avoid, undo, held commit, or plan state.
    assert!(!s.history_consent());
    assert_eq!(s.history_spoken_count(), 0);
    assert!(!s.history_has_spoken("poi-castle"));
    assert_eq!(
        s.history_poi_state("poi-castle"),
        Some(&PoiState::NotReached)
    );
    assert!(matches!(s.avoid_state(), AvoidState::Idle));
    assert!(matches!(s.undo_state(), UndoState::None));
    assert!(s.planner().plan().is_none());
    assert_eq!(s.issued_commits().count(), 0);

    // Once Kotlin re-sends history_consent{on: true} and a tracking Fix arrives, P3 works
    // cleanly on the resumed route's POIs.
    let out = s.tick(TickInput {
        now_mono_ms: 1_000,
        fix: Some(Fix {
            at_mono_ms: 1_000,
            lat_e7: 350_000_000,
            lon_e7: 1_390_000_000,
            acc_cm: 300,
            bearing_cdeg: Some(9_000),
            speed_cm_s: Some(500),
        }),
        events: vec![Event {
            at_mono_ms: 1_000,
            body: EventBody::HistoryConsent { on: true },
        }],
    });
    assert!(out.voice_cmds.iter().any(|c| matches!(
        c,
        VoiceCmd::SpeakContent { content_ref, .. } if content_ref == "pack:castle:short"
    )));
}

/// Invalid `resume` payloads (revision 0, non-0 bundle, mismatched trip/graph, broken
/// bundle geometry, unknown fields) are rejected with `E_SCHEMA`.
#[test]
fn resume_rejects_invalid_inputs_with_e_schema() {
    let bundle_val = valid_fixture("route-bundle.min.json");
    let mut rk_val = bundle_val["route_key"].clone();
    rk_val["route_revision"] = "5".into();

    // Valid JSON baseline works.
    let valid_cfg = serde_json::json!({
        "resume": { "route_bundle": bundle_val, "route_key": rk_val }
    });
    assert!(Session::from_json(&serde_json::to_vec(&valid_cfg).unwrap()).is_ok());

    // 1. resume.route_key.route_revision == "0"
    let mut rev0 = valid_cfg.clone();
    rev0["resume"]["route_key"]["route_revision"] = "0".into();

    // 2. resume.route_bundle.route_key.route_revision != "0"
    let mut nonzero_bundle = valid_cfg.clone();
    nonzero_bundle["resume"]["route_bundle"]["route_key"]["route_revision"] = "5".into();

    // 3. Mismatched trip_id / trip_revision / graph_version
    let mut bad_trip = valid_cfg.clone();
    bad_trip["resume"]["route_key"]["trip_id"] = "other-trip".into();

    let mut bad_trip_rev = valid_cfg.clone();
    bad_trip_rev["resume"]["route_key"]["trip_revision"] = "99".into();

    let mut bad_graph = valid_cfg.clone();
    bad_graph["resume"]["route_key"]["graph_version"] = "other-graph".into();

    // 4. Broken route_bundle geometry
    let mut broken_bundle = valid_cfg.clone();
    broken_bundle["resume"]["route_bundle"]["length_cm"] = 1.into();

    // 5. Unknown field inside resume
    let mut extra_field = valid_cfg.clone();
    extra_field["resume"]["extra"] = true.into();

    // 6. Empty trip_id / graph_version
    let mut empty_trip = valid_cfg.clone();
    empty_trip["resume"]["route_key"]["trip_id"] = "".into();
    empty_trip["resume"]["route_bundle"]["route_key"]["trip_id"] = "".into();

    for bad in [
        rev0,
        nonzero_bundle,
        bad_trip,
        bad_trip_rev,
        bad_graph,
        broken_bundle,
        extra_field,
        empty_trip,
    ] {
        let err = Session::from_json(&serde_json::to_vec(&bad).unwrap())
            .expect_err(&format!("should reject: {bad}"));
        assert_eq!(err.code, ErrorCode::Schema, "{bad} -> {err:?}");
    }
}
