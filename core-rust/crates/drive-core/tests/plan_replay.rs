//! Deterministic replay of a plan's candidate searches: `Session::plan_candidates` →
//! one `start` at a time → `rank` (all_done | budget_expired). Team decision 2026-11-25.
use contracts::facts::{CandidateFacts, FactCounts, FactJunction, FactLabel, NarrowMeters};
use contracts::horizon::{Evidence, EvidenceKind, UnknownReason};
use contracts::plan::{
    AvoidTransition, CandidateLabel, CostingVariant, PlanCandidatesRequest, TripPlanSnapshot,
};
use contracts::rank::{RankDropReason, RankRequest};
use contracts::route::{RouteBundle, RouteCommitRequest};
use contracts::tick::{Fix, PlannerCmd, RankReason, SearchPriority, TickInput, TickOutput};
use contracts::{ErrorCode, RouteKey, U64Str};
use drive_core::candidates::{
    candidate_requests, contains_avoid_transition, filter_through_anchor_results,
    is_avoid_target_kind, is_through_anchor_valid, plan_additional_candidates,
    select_through_anchor_avoids, AdditionalSearchContext, MAX_ACCEPTED_CANDIDATES,
};
use drive_core::planner::{PlanCommitState, PlanOkSearch, Slot};
use drive_core::rank::rank;
use drive_core::{Session, SessionConfig};
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn make_fact(id: &str, label: FactLabel, fp: &str, eta_ms: u64) -> CandidateFacts {
    CandidateFacts {
        candidate_id: id.into(),
        label,
        plan_request_id: "p1".into(),
        graph_version: "jp-2026.11.0".into(),
        fingerprint: fp.into(),
        legal: true,
        complete: true,
        eta_ms,
        length_m: 5_000,
        counts: FactCounts {
            right_unprotected: 0,
            right_signal_unknown_protection: 0,
            right_signal_unknown: 0,
            right_protected: 0,
            right_entry: 0,
            right_entry_unknown: 0,
            merges: 0,
        },
        narrow_m: NarrowMeters {
            confirmed: 0,
            inferred: 0,
        },
        unknown_width_residential_m: 0,
        unknown_length_m: 0,
        junctions: Vec::new(),
        through_anchors: Vec::new(),
    }
}

fn make_junction(r: &str, edge_in: u64, edge_out: u64, kind: &str) -> FactJunction {
    FactJunction {
        ref_: r.into(),
        edge_in: U64Str(edge_in),
        edge_out: U64Str(edge_out),
        kind: kind.into(),
        evidence: Evidence {
            kind: EvidenceKind::Unknown,
            value: None,
            source_ref: None,
            observed_at: None,
            rule_id: None,
            source_refs: None,
            reason: Some(UnknownReason::Missing),
        },
    }
}

fn stage2_req(
    now_mono_ms: u64,
    snapshot: &TripPlanSnapshot,
    facts: Vec<CandidateFacts>,
    user_requested_comparison: bool,
) -> PlanCandidatesRequest {
    PlanCandidatesRequest {
        now_mono_ms,
        eta_estimate_s: None,
        snapshot: snapshot.clone(),
        baseline_facts: Some(facts),
        user_requested_comparison,
        detour_policy: None,
        max_detour_ratio_permille: None,
    }
}

fn fixture(name: &str) -> Value {
    let p = format!(
        "{}/../../tests/fixtures/tick/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap()
}

fn snapshot(max_requests: u32, vias: usize) -> TripPlanSnapshot {
    let mut v = fixture("plan-budget-expired.json")["snapshot"].clone();
    v["budget"]["max_requests"] = json!(max_requests);
    v["vias"] = json!(vec![json!({"lat": 35.0, "lon": 139.0}); vias]);
    serde_json::from_value(v).unwrap()
}

fn plan_key() -> Value {
    json!({"trip_id":"t1","trip_revision":"3","route_revision":"0","graph_version":"jp-2026.11.0"})
}

fn finished(now: u64, req_id: &str, outcome: &str, facts: Option<&str>) -> TickInput {
    let mut e = json!({"at_mono_ms": now, "kind": "search_finished", "req_id": req_id,
        "route_key": plan_key(), "graph_version": "jp-2026.11.0", "outcome": outcome, "engine_ms": 1});
    if let Some(f) = facts {
        e["facts_ref"] = json!(f);
    }
    serde_json::from_value(json!({"now_mono_ms": now, "events": [e]})).unwrap()
}

fn at(now: u64) -> TickInput {
    serde_json::from_value(json!({ "now_mono_ms": now })).unwrap()
}

fn whats(log: &[contracts::tick::LogEvent]) -> Vec<&str> {
    log.iter().map(|l| l.what.as_str()).collect()
}

fn starts(cmds: &[PlannerCmd]) -> Vec<(String, SearchPriority, Option<String>)> {
    cmds.iter()
        .filter_map(|c| match c {
            PlannerCmd::Start {
                req_id,
                priority,
                candidate_id,
                ..
            } => Some((req_id.clone(), *priority, candidate_id.clone())),
            _ => None,
        })
        .collect()
}

fn ranks(cmds: &[PlannerCmd]) -> Vec<(Vec<String>, RankReason)> {
    cmds.iter()
        .filter_map(|c| match c {
            PlannerCmd::Rank {
                facts_refs, reason, ..
            } => Some((facts_refs.clone(), *reason)),
            _ => None,
        })
        .collect()
}

#[test]
fn budget_expired_fixture_leaves_no_waiting_search() {
    let fx = fixture("plan-budget-expired.json");
    let mut s = Session::new(SessionConfig::default());
    s.set_current_route_key(serde_json::from_value::<RouteKey>(fx["route_key"].clone()).unwrap());
    let snap: TripPlanSnapshot = serde_json::from_value(fx["snapshot"].clone()).unwrap();
    let (mut running, mut max_running) = (0usize, 0usize);
    let mut logs = Vec::new();
    for (i, step) in fx["steps"].as_array().unwrap().iter().enumerate() {
        let now = step["now_mono_ms"].as_u64();
        let (cmds, log, next_wake) = match step["step"].as_str().unwrap() {
            "plan_candidates" => {
                let baseline_facts: Option<Vec<CandidateFacts>> = step
                    .get("baseline_facts")
                    .map(|v| serde_json::from_value(v.clone()).unwrap());
                let user_req = step
                    .get("user_requested_comparison")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let req = PlanCandidatesRequest {
                    now_mono_ms: now.unwrap(),
                    eta_estimate_s: None,
                    snapshot: snap.clone(),
                    baseline_facts: baseline_facts.clone(),
                    user_requested_comparison: user_req,
                    detour_policy: None,
                    max_detour_ratio_permille: None,
                };
                let o = s.plan_candidates_req(&req);
                if baseline_facts.is_none() {
                    assert_eq!(o.candidates.len(), 1);
                } else {
                    assert_eq!(o.candidates.len(), 2);
                }
                (o.planner_cmds, o.log, o.next_wake_mono_ms)
            }
            "request" => {
                let pr = serde_json::from_value(step["priority"].clone()).unwrap();
                let o = s.request_search(now.unwrap(), pr).unwrap();
                (o.planner_cmds, o.log, o.next_wake_mono_ms)
            }
            "tick" => {
                let o: TickOutput = s.tick(serde_json::from_value(step["input"].clone()).unwrap());
                (o.planner_cmds, o.log, o.next_wake_mono_ms)
            }
            o => panic!("{o}"),
        };
        assert_eq!(
            serde_json::to_value(&cmds).unwrap(),
            step["expect_cmds"],
            "step {i}"
        );
        let fin = step["input"]["events"].as_array().map_or(0, |e| {
            e.iter().filter(|e| e["kind"] == "search_finished").count()
        });
        running -= fin.min(running);
        running += starts(&cmds).len();
        max_running = max_running.max(running);
        logs.push((i, next_wake, log));
    }
    assert_eq!(max_running, 1, "at most one search at a time");
    // plan start → wake at the comparison budget (8000) before the watchdog (10000)
    assert_eq!(logs[0].1, Some(8_000));
    // 8000 (step 4): budget expired, c3 dropped without a start; r2 cancelled but still holds the slot
    let w = whats(&logs[4].2);
    assert!(w.contains(&"comparison_budget_expired"));
    assert!(w.contains(&"plan_ranked"));
    assert_eq!(w.iter().filter(|x| **x == "plan_search_dropped").count(), 1);
    assert_eq!(s.planner().plan().unwrap().queue.len(), 0);
    // watchdog of r2 (started 2000) still drives the wake while it holds the slot
    assert_eq!(logs[4].1, Some(12_000));
    // r2's late ok only frees the slot
    assert!(whats(&logs[6].2).contains(&"discarded_late"));
    assert!(
        matches!(s.planner().slot(), Slot::Running { req } if req.priority == SearchPriority::Reroute)
    );
}

#[test]
fn all_done_ranks_every_ok_in_request_order_and_stops() {
    let mut s = Session::new(SessionConfig::default());
    let snap = snapshot(5, 0);
    let o = s.plan_candidates(0, Some(600), &snap);
    assert_eq!(o.distance_class, contracts::tick::DistanceClass::Short);
    assert_eq!(o.candidates.len(), 1);
    assert_eq!(
        starts(&o.planner_cmds),
        vec![("r1".into(), SearchPriority::ExplicitPlan, Some("c1".into()))]
    );
    // c1 finishes ok -> waits for Stage-2 additional-search decision (max_requests > 1)
    let o = s.tick(finished(500, "r1", "ok", Some("f1")));
    assert!(o.planner_cmds.is_empty());
    // Stage 2: only baseline returned (< 2 candidates within detour cap) -> 2 costing variants
    let o = s.plan_candidates_req(&stage2_req(
        500,
        &snap,
        vec![make_fact("c1", FactLabel::Baseline, "fp-base", 600_000)],
        false,
    ));
    assert_eq!(o.candidates.len(), 2);
    assert_eq!(
        starts(&o.planner_cmds),
        vec![("r2".into(), SearchPriority::Comparison, Some("c2".into()))]
    );
    // an error does not stop the plan and contributes no facts
    let o = s.tick(finished(1_000, "r2", "error", None));
    assert_eq!(
        starts(&o.planner_cmds),
        vec![("r3".into(), SearchPriority::Comparison, Some("c3".into()))]
    );
    let o = s.tick(finished(1_500, "r3", "ok", Some("f3")));
    assert_eq!(
        ranks(&o.planner_cmds),
        vec![(vec!["f1".into(), "f3".into()], RankReason::AllDone)]
    );
    assert!(starts(&o.planner_cmds).is_empty());
    assert!(
        o.ui_cmds.is_empty(),
        "candidate results are never displayed alone"
    );
    assert_eq!(o.next_wake_mono_ms, None, "plan over: no budget wake");
    // budget time passing afterwards emits nothing more
    let o = s.tick(at(10_000));
    assert!(o.planner_cmds.is_empty());
}

#[test]
fn budget_expiry_while_baseline_runs_ranks_empty_and_cancels() {
    let mut s = Session::new(SessionConfig::default());
    s.plan_candidates(0, Some(600), &snapshot(3, 0));
    let o = s.tick(at(3_000));
    assert_eq!(
        ranks(&o.planner_cmds),
        vec![(vec![], RankReason::BudgetExpired)]
    );
    assert!(o.planner_cmds.contains(&PlannerCmd::Cancel {
        req_id: "r1".into()
    }));
    // Only baseline was queued before Stage 2; nothing waited in queue to drop.
    assert_eq!(
        whats(&o.log)
            .iter()
            .filter(|x| **x == "plan_search_dropped")
            .count(),
        0
    );
    assert!(matches!(s.planner().slot(), Slot::CancelRequested { .. }));
    // the running search keeps the slot: watchdog (5000) still requested
    assert_eq!(o.next_wake_mono_ms, Some(5_000));
    // the stuck call keeps the slot until its real return; no new start ever comes for p1
    let o = s.tick(at(5_000));
    assert!(whats(&o.log).contains(&"engine_stuck"));
    assert!(o.planner_cmds.is_empty(), "cancel already sent");
    let o = s.tick(finished(20_000, "r1", "ok", Some("f1")));
    assert!(whats(&o.log).contains(&"discarded_after_stuck"));
    assert!(o.planner_cmds.is_empty());
    assert_eq!(*s.planner().slot(), Slot::Idle);
}

#[test]
fn reroute_preempts_plan_search_and_plan_continues_after() {
    let mut s = Session::new(SessionConfig::default());
    s.set_current_route_key(
        serde_json::from_value(json!({"trip_id":"t1","trip_revision":"3","route_revision":"7","graph_version":"jp-2026.11.0"}))
            .unwrap(),
    );
    let snap = snapshot(2, 0);
    s.plan_candidates(0, None, &snap);
    s.tick(finished(100, "r1", "ok", Some("f1")));
    // Stage 2 queues c2 (1 remaining request under max_requests=2) and starts r2
    let o = s.plan_candidates_req(&stage2_req(
        100,
        &snap,
        vec![make_fact("c1", FactLabel::Baseline, "fp-base", 600_000)],
        false,
    ));
    assert_eq!(
        starts(&o.planner_cmds),
        vec![("r2".into(), SearchPriority::Comparison, Some("c2".into()))]
    );
    let o = s.request_search(200, SearchPriority::Reroute).unwrap();
    assert_eq!(
        o.planner_cmds,
        vec![PlannerCmd::Cancel {
            req_id: "r2".into()
        }]
    );
    let o = s.tick(finished(300, "r2", "cancelled", None));
    // queue empty after c2 → rank all_done, then the reroute takes the slot
    assert_eq!(
        ranks(&o.planner_cmds),
        vec![(vec!["f1".into()], RankReason::AllDone)]
    );
    assert_eq!(
        starts(&o.planner_cmds),
        vec![("r3".into(), SearchPriority::Reroute, None)]
    );
}

#[test]
fn same_plan_request_is_not_requeued_and_new_one_supersedes() {
    let mut s = Session::new(SessionConfig::default());
    s.plan_candidates(0, None, &snapshot(3, 0));
    let o = s.plan_candidates(100, Some(60), &snapshot(3, 0));
    assert!(o.planner_cmds.is_empty());
    assert!(o.candidates.is_empty());
    assert_eq!(o.distance_class, contracts::tick::DistanceClass::Long);
    assert_eq!(s.planner().plan().unwrap().queue.len(), 0);
    assert!(s.planner().plan().unwrap().awaiting_additional_decision);
    let mut p2 = snapshot(1, 0);
    p2.plan_request_id = "p2".into();
    let o = s.plan_candidates(200, None, &p2);
    assert!(whats(&o.log).contains(&"plan_superseded"));
    // p1's running r1 is cancelled (no rank for a superseded plan); p2 waits for the slot
    assert_eq!(
        o.planner_cmds,
        vec![PlannerCmd::Cancel {
            req_id: "r1".into()
        }]
    );
    let o = s.tick(finished(300, "r1", "ok", Some("f1")));
    assert!(whats(&o.log).contains(&"discarded_late"));
    assert_eq!(
        starts(&o.planner_cmds),
        vec![("r2".into(), SearchPriority::ExplicitPlan, Some("c1".into()))]
    );
}

#[test]
fn candidate_requests_follow_caps_and_vias() {
    // Stage 1 only emits baseline (with up to 2 engine alternates when vias is empty).
    let c = candidate_requests(&snapshot(7, 0));
    assert_eq!(c.len(), 1);
    assert_eq!(c[0].candidate_id, "c1");
    assert_eq!(c[0].label, CandidateLabel::Baseline);
    assert_eq!(c[0].priority, SearchPriority::ExplicitPlan);
    assert_eq!(c[0].engine_alternates, 2);
    assert_eq!(c[0].costing_variant, None);
    assert_eq!(c[0].avoid, None);
    assert_eq!(candidate_requests(&snapshot(1, 0)).len(), 1);
    assert_eq!(candidate_requests(&snapshot(2, 1))[0].engine_alternates, 0);
}

// ---- Plan candidate commit by req_id (02 §2.1 #9, 03 §3.1) --------------------------------

fn min_bundle_for(trip_id: &str, trip_rev: u64, graph_version: &str) -> RouteBundle {
    let p = format!(
        "{}/../../../schema/fixtures/valid/route-bundle.min.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let mut b: RouteBundle = serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap();
    b.route_key = RouteKey {
        trip_id: trip_id.into(),
        trip_revision: U64Str(trip_rev),
        route_revision: U64Str(0),
        graph_version: graph_version.into(),
    };
    for leg in &mut b.legs {
        for m in &mut leg.maneuvers {
            m.id.route_key = b.route_key.clone();
        }
    }
    b
}

fn finished_for(now: u64, req_id: &str, trip_rev: u64, facts: &str) -> TickInput {
    let rk = json!({
        "trip_id": "t1",
        "trip_revision": trip_rev.to_string(),
        "route_revision": "0",
        "graph_version": "jp-2026.11.0"
    });
    serde_json::from_value(json!({
        "now_mono_ms": now,
        "events": [{
            "at_mono_ms": now,
            "kind": "search_finished",
            "req_id": req_id,
            "route_key": rk,
            "graph_version": "jp-2026.11.0",
            "outcome": "ok",
            "facts_ref": facts,
            "engine_ms": 10
        }]
    }))
    .unwrap()
}

fn fix_full(at: u64, speed_cm_s: Option<u32>, acc_cm: u32) -> TickInput {
    TickInput {
        now_mono_ms: at,
        fix: Some(Fix {
            at_mono_ms: at,
            lat_e7: 350_000_000,
            lon_e7: 1_390_000_000,
            acc_cm,
            bearing_cdeg: Some(9_000),
            speed_cm_s,
        }),
        events: vec![],
    }
}

fn fix_speed(at: u64, speed_cm_s: u32) -> TickInput {
    fix_full(at, Some(speed_cm_s), 300)
}

/// First route is loaded by the `req_id` of an `ok` candidate of the current plan (even
/// after `rank` closed new searches); once one candidate is committed, the plan's commit
/// window closes and another candidate of the same plan is `E_STALE`.
#[test]
fn first_route_committed_by_plan_candidate_req_id() {
    let mut s = Session::new(SessionConfig::default());
    let snap = snapshot(2, 0);
    let o = s.plan_candidates(100, Some(600), &snap);
    assert_eq!(starts(&o.planner_cmds)[0].0, "r1");
    let o = s.tick(finished_for(200, "r1", 3, "f1"));
    assert!(o.planner_cmds.is_empty());
    let o = s.plan_candidates_req(&stage2_req(
        200,
        &snap,
        vec![make_fact("c1", FactLabel::Baseline, "fp-base", 600_000)],
        false,
    ));
    assert_eq!(starts(&o.planner_cmds)[0].0, "r2");
    let o = s.tick(finished_for(300, "r2", 3, "f2"));
    assert_eq!(
        ranks(&o.planner_cmds),
        vec![(vec!["f1".into(), "f2".into()], RankReason::AllDone)]
    );
    let plan = s.planner().plan().unwrap();
    assert!(plan.searches_closed, "rank closes new searches");
    assert_eq!(plan.commit_state, PlanCommitState::Open);
    assert_eq!(plan.trip_revision, Some(U64Str(3)));
    assert_eq!(
        plan.ok_searches,
        vec![
            PlanOkSearch {
                req_id: "r1".into(),
                candidate_id: "c1".into(),
                facts_ref: "f1".into(),
            },
            PlanOkSearch {
                req_id: "r2".into(),
                candidate_id: "c2".into(),
                facts_ref: "f2".into(),
            },
        ]
    );
    // Unknown req_id is E_STALE
    let b = min_bundle_for("t1", 3, "jp-2026.11.0");
    assert_eq!(
        s.route_commit(&RouteCommitRequest {
            req_id: "r99".into(),
            expected_route_key: None,
            bundle: b.clone(),
            accepted_avoid_transitions: None,
        })
        .unwrap_err()
        .code,
        ErrorCode::Stale
    );
    // Bundle trip_revision mismatching the plan is E_STALE
    assert_eq!(
        s.route_commit(&RouteCommitRequest {
            req_id: "r2".into(),
            expected_route_key: None,
            bundle: min_bundle_for("t1", 4, "jp-2026.11.0"),
            accepted_avoid_transitions: None,
        })
        .unwrap_err()
        .code,
        ErrorCode::Stale
    );
    // Commit r2 (second candidate) as the first route -> rev 1
    let r = s
        .route_commit(&RouteCommitRequest {
            req_id: "r2".into(),
            expected_route_key: None,
            bundle: b.clone(),
            accepted_avoid_transitions: None,
        })
        .unwrap();
    assert_eq!(r.route_key.trip_revision, U64Str(3));
    assert_eq!(r.route_key.route_revision, U64Str(1));
    assert_eq!(
        s.planner().plan().unwrap().commit_state,
        PlanCommitState::Closed
    );
    // Another candidate of the same plan (r1) is now E_STALE
    assert_eq!(
        s.route_commit(&RouteCommitRequest {
            req_id: "r1".into(),
            expected_route_key: Some(r.route_key),
            bundle: b,
            accepted_avoid_transitions: None,
        })
        .unwrap_err()
        .code,
        ErrorCode::Stale
    );
}

/// Mid-trip re-plan (`trip_revision` + 1): allowed only via a plan candidate whose plan
/// carries `current + 1`, and `route_revision` continues at `current + 1` without resetting.
/// Skipping a revision (+2) or mismatching the plan's `trip_revision` returns `E_STALE`.
#[test]
fn mid_trip_replan_advances_trip_revision_without_resetting_route_revision() {
    let mut s = Session::new(SessionConfig::default());
    // Initial plan p1 (trip_revision 3) -> route_revision 1
    s.plan_candidates(0, Some(600), &snapshot(1, 0));
    s.tick(finished_for(100, "r1", 3, "f1"));
    let k1 = s
        .route_commit(&RouteCommitRequest {
            req_id: "r1".into(),
            expected_route_key: None,
            bundle: min_bundle_for("t1", 3, "jp-2026.11.0"),
            accepted_avoid_transitions: None,
        })
        .unwrap()
        .route_key;
    assert_eq!((k1.trip_revision.0, k1.route_revision.0), (3, 1));

    // A reroute (issued commit) keeps trip_revision 3 and bumps route_revision to 2
    s.issue_commit_for_test("rr1", k1.clone());
    // Issued commit cannot advance trip_revision to 4
    assert_eq!(
        s.route_commit(&RouteCommitRequest {
            req_id: "rr1".into(),
            expected_route_key: Some(k1.clone()),
            bundle: min_bundle_for("t1", 4, "jp-2026.11.0"),
            accepted_avoid_transitions: None,
        })
        .unwrap_err()
        .code,
        ErrorCode::Stale
    );
    let k2 = s
        .route_commit(&RouteCommitRequest {
            req_id: "rr1".into(),
            expected_route_key: Some(k1),
            bundle: min_bundle_for("t1", 3, "jp-2026.11.0"),
            accepted_avoid_transitions: None,
        })
        .unwrap()
        .route_key;
    assert_eq!((k2.trip_revision.0, k2.route_revision.0), (3, 2));

    // Mid-trip replan p2 with trip_revision = 4 (current 3 + 1)
    let mut p2 = snapshot(1, 0);
    p2.plan_request_id = "p2".into();
    p2.trip_revision = U64Str(4);
    let o = s.plan_candidates(200, Some(600), &p2);
    let r2 = starts(&o.planner_cmds)[0].0.clone();
    s.tick(finished_for(300, &r2, 4, "f2"));
    // Bundle with trip_revision 3 does not match p2's trip_revision (4) -> E_STALE
    assert_eq!(
        s.route_commit(&RouteCommitRequest {
            req_id: r2.clone(),
            expected_route_key: Some(k2.clone()),
            bundle: min_bundle_for("t1", 3, "jp-2026.11.0"),
            accepted_avoid_transitions: None,
        })
        .unwrap_err()
        .code,
        ErrorCode::Stale
    );
    // Bundle with trip_revision 4 matches p2 and is current + 1 -> route_revision = 3 (not 1!)
    let k3 = s
        .route_commit(&RouteCommitRequest {
            req_id: r2,
            expected_route_key: Some(k2),
            bundle: min_bundle_for("t1", 4, "jp-2026.11.0"),
            accepted_avoid_transitions: None,
        })
        .unwrap()
        .route_key;
    assert_eq!((k3.trip_revision.0, k3.route_revision.0), (4, 3));

    // Replan p3 skipping trip_revision to 6 (current 4 + 2) -> E_STALE
    let mut p3 = snapshot(1, 0);
    p3.plan_request_id = "p3".into();
    p3.trip_revision = U64Str(6);
    let o = s.plan_candidates(400, Some(600), &p3);
    let r3 = starts(&o.planner_cmds)[0].0.clone();
    s.tick(finished_for(500, &r3, 6, "f3"));
    assert_eq!(
        s.route_commit(&RouteCommitRequest {
            req_id: r3,
            expected_route_key: Some(k3.clone()),
            bundle: min_bundle_for("t1", 6, "jp-2026.11.0"),
            accepted_avoid_transitions: None,
        })
        .unwrap_err()
        .code,
        ErrorCode::Stale
    );
    assert_eq!(s.route().unwrap().route_key, k3, "nothing replaced");

    // Replan p4 keeping trip_revision 4 (same as current) -> succeeds, route_revision = 4
    let mut p4 = snapshot(1, 0);
    p4.plan_request_id = "p4".into();
    p4.trip_revision = U64Str(4);
    let o = s.plan_candidates(600, Some(600), &p4);
    let r4 = starts(&o.planner_cmds)[0].0.clone();
    s.tick(finished_for(700, &r4, 4, "f4"));
    let k4 = s
        .route_commit(&RouteCommitRequest {
            req_id: r4,
            expected_route_key: Some(k3),
            bundle: min_bundle_for("t1", 4, "jp-2026.11.0"),
            accepted_avoid_transitions: None,
        })
        .unwrap()
        .route_key;
    assert_eq!((k4.trip_revision.0, k4.route_revision.0), (4, 4));
}

/// Candidates of a superseded (old) plan are rejected with `E_STALE`.
#[test]
fn old_plan_candidate_returns_e_stale() {
    let mut s = Session::new(SessionConfig::default());
    s.plan_candidates(0, Some(600), &snapshot(1, 0));
    s.tick(finished_for(100, "r1", 3, "f1"));

    // A new plan p2 supersedes p1
    let mut p2 = snapshot(1, 0);
    p2.plan_request_id = "p2".into();
    let o = s.plan_candidates(200, Some(600), &p2);
    let r2 = starts(&o.planner_cmds)[0].0.clone();
    s.tick(finished_for(300, &r2, 3, "f2"));

    let b = min_bundle_for("t1", 3, "jp-2026.11.0");
    // Candidate r1 of old plan p1 -> E_STALE
    assert_eq!(
        s.route_commit(&RouteCommitRequest {
            req_id: "r1".into(),
            expected_route_key: None,
            bundle: b.clone(),
            accepted_avoid_transitions: None,
        })
        .unwrap_err()
        .code,
        ErrorCode::Stale
    );
    assert!(s.route().is_none());
    // Candidate r2 of current plan p2 -> succeeds
    let k1 = s
        .route_commit(&RouteCommitRequest {
            req_id: r2,
            expected_route_key: None,
            bundle: b,
            accepted_avoid_transitions: None,
        })
        .unwrap()
        .route_key;
    assert_eq!(k1.route_revision, U64Str(1));
}

/// Soft-mode / drive-start rule (02 §2.1 #9, 03 §3.1, 07 §1):
/// - `>= 8 km/h` (222 cm/s) continuously for 2.9 s (2900 ms) still accepts plan-candidate commit;
/// - at 3.0 s (3000 ms) continuous, plan-candidate commit is refused with
///   `E_FORBIDDEN_WHILE_DRIVING` (both before the first route and during a mid-trip replan),
///   while issued commits (reroute / avoid_chip / undo) still succeed;
/// - dropping below 222 cm/s (e.g. 7 km/h), missing `speed_cm_s`, or low accuracy
///   (`acc_cm > max_acc_cm`) resets the continuous duration.
#[test]
fn plan_candidate_after_driving_returns_forbidden_while_driving() {
    // 1) 2.9 s (2900 ms) at 222 cm/s (8 km/h) -> STILL accepted
    let mut s = Session::new(SessionConfig::default());
    s.plan_candidates(0, Some(600), &snapshot(1, 0));
    s.tick(finished_for(100, "r1", 3, "f1"));
    s.tick(fix_speed(1_000, 222));
    s.tick(fix_speed(2_500, 222));
    s.tick(fix_speed(3_900, 222)); // 2900 ms continuous
    assert_eq!(
        s.planner().plan().unwrap().commit_state,
        PlanCommitState::Open
    );
    let k1 = s
        .route_commit(&RouteCommitRequest {
            req_id: "r1".into(),
            expected_route_key: None,
            bundle: min_bundle_for("t1", 3, "jp-2026.11.0"),
            accepted_avoid_transitions: None,
        })
        .unwrap()
        .route_key;
    assert_eq!(k1.route_revision, U64Str(1));

    // 2) 3.0 s (3000 ms) at 222 cm/s before first route -> E_FORBIDDEN_WHILE_DRIVING
    let mut s = Session::new(SessionConfig::default());
    s.plan_candidates(0, Some(600), &snapshot(1, 0));
    s.tick(finished_for(100, "r1", 3, "f1"));
    s.tick(fix_speed(1_000, 222));
    s.tick(fix_speed(3_900, 222)); // 2900 ms: still open
    assert_eq!(
        s.planner().plan().unwrap().commit_state,
        PlanCommitState::Open
    );
    s.tick(fix_speed(4_000, 222)); // 3000 ms: drive-start reached
    assert_eq!(
        s.planner().plan().unwrap().commit_state,
        PlanCommitState::ClosedDriving
    );
    let err = s
        .route_commit(&RouteCommitRequest {
            req_id: "r1".into(),
            expected_route_key: None,
            bundle: min_bundle_for("t1", 3, "jp-2026.11.0"),
            accepted_avoid_transitions: None,
        })
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ForbiddenWhileDriving);
    assert_eq!(err.code.as_str(), "E_FORBIDDEN_WHILE_DRIVING");
    assert!(s.route().is_none());

    // 3) Mid-trip replan while stopped, then 3.0 s driving -> E_FORBIDDEN_WHILE_DRIVING,
    //    while issued commits (reroute / avoid / undo) still succeed while driving
    let mut s = Session::new(SessionConfig::default());
    s.plan_candidates(0, Some(600), &snapshot(1, 0));
    s.tick(finished_for(100, "r1", 3, "f1"));
    let k1 = s
        .route_commit(&RouteCommitRequest {
            req_id: "r1".into(),
            expected_route_key: None,
            bundle: min_bundle_for("t1", 3, "jp-2026.11.0"),
            accepted_avoid_transitions: None,
        })
        .unwrap()
        .route_key;
    let mut p2 = snapshot(1, 0);
    p2.plan_request_id = "p2".into();
    p2.trip_revision = U64Str(4);
    let o = s.plan_candidates(200, Some(600), &p2);
    let r2 = starts(&o.planner_cmds)[0].0.clone();
    s.tick(finished_for(300, &r2, 4, "f2"));
    s.tick(fix_speed(1_000, 500));
    s.tick(fix_speed(2_500, 500));
    s.tick(fix_speed(4_000, 500)); // 3000 ms continuous -> ClosedDriving
    assert_eq!(
        s.route_commit(&RouteCommitRequest {
            req_id: r2,
            expected_route_key: Some(k1.clone()),
            bundle: min_bundle_for("t1", 4, "jp-2026.11.0"),
            accepted_avoid_transitions: None,
        })
        .unwrap_err()
        .code,
        ErrorCode::ForbiddenWhileDriving
    );
    assert_eq!(s.route().unwrap().route_key, k1, "nothing replaced");
    s.issue_commit_for_test("rr-drive", k1.clone());
    let k2 = s
        .route_commit(&RouteCommitRequest {
            req_id: "rr-drive".into(),
            expected_route_key: Some(k1),
            bundle: min_bundle_for("t1", 3, "jp-2026.11.0"),
            accepted_avoid_transitions: None,
        })
        .unwrap()
        .route_key;
    assert_eq!(k2.route_revision, U64Str(2));
}

/// Dropping below 8 km/h (e.g. 7 km/h = 194 cm/s or 221 cm/s), a fix without speed, or a
/// low-accuracy fix (`acc_cm > max_acc_cm`) breaks the continuous drive-start run so the
/// 3.0 s timer restarts from scratch.
#[test]
fn drive_start_hold_resets_on_slow_missing_speed_or_low_accuracy_fix() {
    let cases: [(&str, TickInput); 4] = [
        ("7 km/h (194 cm/s)", fix_speed(3_000, 194)),
        ("just below 222 cm/s (221)", fix_speed(3_000, 221)),
        ("missing speed", fix_full(3_000, None, 300)),
        (
            "low accuracy (acc_cm > max_acc_cm)",
            fix_full(3_000, Some(500), 3_001),
        ),
    ];
    for (label, breaker) in cases {
        let mut s = Session::new(SessionConfig::default());
        s.plan_candidates(0, Some(600), &snapshot(1, 0));
        s.tick(finished_for(100, "r1", 3, "f1"));
        // 2.0 s of fast driving, then interrupted at t = 3_000
        s.tick(fix_speed(1_000, 222));
        s.tick(fix_speed(2_500, 222));
        s.tick(breaker);
        // Restart fast run at t = 4_000: at t = 6_900 (2.9 s) must STILL be Open
        s.tick(fix_speed(4_000, 222));
        s.tick(fix_speed(5_500, 222));
        s.tick(fix_speed(6_900, 222));
        assert_eq!(
            s.planner().plan().unwrap().commit_state,
            PlanCommitState::Open,
            "{label}: 2.9 s after reset should still be Open"
        );
        // At t = 7_000 (3.0 s continuous after reset) -> ClosedDriving -> E_FORBIDDEN_WHILE_DRIVING
        s.tick(fix_speed(7_000, 222));
        assert_eq!(
            s.planner().plan().unwrap().commit_state,
            PlanCommitState::ClosedDriving,
            "{label}: 3.0 s after reset should be ClosedDriving"
        );
        assert_eq!(
            s.route_commit(&RouteCommitRequest {
                req_id: "r1".into(),
                expected_route_key: None,
                bundle: min_bundle_for("t1", 3, "jp-2026.11.0"),
                accepted_avoid_transitions: None,
            })
            .unwrap_err()
            .code,
            ErrorCode::ForbiddenWhileDriving,
            "{label}"
        );
    }

    // SessionConfig overrides drive_start_speed_cm_s / drive_start_hold_ms via JSON
    let mut s =
        Session::from_json(br#"{"drive_start_speed_cm_s": 300, "drive_start_hold_ms": 1000}"#)
            .unwrap();
    s.plan_candidates(0, Some(600), &snapshot(1, 0));
    s.tick(finished_for(100, "r1", 3, "f1"));
    s.tick(fix_speed(1_000, 299));
    s.tick(fix_speed(5_000, 299));
    assert_eq!(
        s.planner().plan().unwrap().commit_state,
        PlanCommitState::Open
    );
    s.tick(fix_speed(6_000, 300));
    s.tick(fix_speed(6_999, 300));
    assert_eq!(
        s.planner().plan().unwrap().commit_state,
        PlanCommitState::Open
    );
    s.tick(fix_speed(7_000, 300));
    assert_eq!(
        s.planner().plan().unwrap().commit_state,
        PlanCommitState::ClosedDriving
    );
}

// ---- 03 §3.1 additional search triggers & through_anchor ----------------------------------

/// 03 §3.1 item 2: when none of the 3 conditions hold (0 avoid targets on baseline, >= 2
/// deduplicated candidates within the detour cap, and user did not request comparison),
/// no additional searches are issued and Stage 2 immediately emits `rank{all_done}`.
#[test]
fn additional_search_skips_when_no_condition_matches() {
    let mut s = Session::new(SessionConfig::default());
    let snap = snapshot(5, 0);
    let o = s.plan_candidates(0, Some(600), &snap);
    assert_eq!(o.candidates.len(), 1);
    assert_eq!(
        starts(&o.planner_cmds),
        vec![("r1".into(), SearchPriority::ExplicitPlan, Some("c1".into()))]
    );
    let o = s.tick(finished(200, "r1", "ok", Some("f1")));
    assert!(o.planner_cmds.is_empty());

    // Baseline (no avoid targets; non-avoid kinds right_protected/right_entry/merge ignored)
    // + 1 distinct engine_alternate within detour cap (600s + 60s <= 780s).
    let mut base = make_fact("c1", FactLabel::Baseline, "fp-base", 600_000);
    base.junctions = vec![
        make_junction("j1", 10, 11, "right_protected"),
        make_junction("j2", 12, 13, "merge"),
        make_junction("j3", 14, 15, "right_entry"),
        make_junction("j4", 16, 17, "right_entry_unknown"),
    ];
    let alt = make_fact("alt1", FactLabel::EngineAlternate, "fp-alt1", 660_000);

    let o = s.plan_candidates_req(&stage2_req(200, &snap, vec![base, alt], false));
    assert!(o.candidates.is_empty(), "no additional searches");
    assert_eq!(
        ranks(&o.planner_cmds),
        vec![(vec!["f1".into()], RankReason::AllDone)]
    );
    assert!(s.planner().plan().unwrap().searches_closed);
}

/// 03 §3.1 condition 1 (対象の難所が残る): baseline has avoid-chip targets (04 §2.2) while
/// diversity is already sufficient (>= 2 within detour cap) -> issues ONLY `through_anchor`
/// (up to 2, closest to origin first, deduplicated by `(edge_in, edge_out)`), NO `costing_variant`.
#[test]
fn condition1_remaining_avoid_targets_emits_only_through_anchor_max_two_in_origin_order() {
    // Verify the exact 04 §2.2 avoid-chip target predicate.
    for target in [
        "right_unprotected",
        "right_signal_unknown_protection",
        "right_signal_unknown",
        "narrow",
    ] {
        assert!(is_avoid_target_kind(target), "{target} must be a target");
    }
    for non_target in [
        "right_protected",
        "right_entry",
        "right_entry_unknown",
        "merge",
        "other",
    ] {
        assert!(
            !is_avoid_target_kind(non_target),
            "{non_target} must not be a target"
        );
    }

    // Baseline has: non-target, target #1 (duplicated with both right_unprotected and narrow
    // on the same edge pair), non-target, target #2 (> 2^53 u64 IDs), target #3 (must be ignored
    // because max 2 closest to origin).
    let mut base = make_fact("c1", FactLabel::Baseline, "fp-base", 600_000);
    base.junctions = vec![
        make_junction("j1", 1, 2, "right_protected"),
        make_junction("j2", 100, 200, "right_unprotected"),
        make_junction("j3", 100, 200, "narrow"), // same transition as j2 -> deduplicated
        make_junction("j4", 3, 4, "merge"),
        make_junction(
            "j5",
            9_007_199_254_740_993,
            9_007_199_254_740_994,
            "right_signal_unknown",
        ),
        make_junction("j6", 300, 400, "right_signal_unknown_protection"),
    ];
    let selected = select_through_anchor_avoids(&base);
    assert_eq!(
        selected,
        vec![
            AvoidTransition {
                edge_in: U64Str(100),
                edge_out: U64Str(200),
            },
            AvoidTransition {
                edge_in: U64Str(9_007_199_254_740_993),
                edge_out: U64Str(9_007_199_254_740_994),
            },
        ]
    );

    // Drive through Session with >= 2 candidates within detour cap -> through_anchor ONLY.
    let mut s = Session::new(SessionConfig::default());
    let snap = snapshot(5, 0);
    s.plan_candidates(0, Some(600), &snap);
    s.tick(finished(200, "r1", "ok", Some("f1")));

    let alt = make_fact("alt1", FactLabel::EngineAlternate, "fp-alt1", 650_000);
    let o = s.plan_candidates_req(&stage2_req(200, &snap, vec![base, alt], false));
    assert_eq!(o.candidates.len(), 2);
    assert_eq!(o.candidates[0].candidate_id, "c2");
    assert_eq!(o.candidates[0].label, CandidateLabel::ThroughAnchor);
    assert_eq!(o.candidates[0].priority, SearchPriority::Comparison);
    assert_eq!(o.candidates[0].engine_alternates, 0);
    assert_eq!(o.candidates[0].costing_variant, None);
    assert_eq!(
        o.candidates[0].avoid,
        Some(AvoidTransition {
            edge_in: U64Str(100),
            edge_out: U64Str(200),
        })
    );
    assert_eq!(o.candidates[1].candidate_id, "c3");
    assert_eq!(o.candidates[1].label, CandidateLabel::ThroughAnchor);
    assert_eq!(
        o.candidates[1].avoid,
        Some(AvoidTransition {
            edge_in: U64Str(9_007_199_254_740_993),
            edge_out: U64Str(9_007_199_254_740_994),
        })
    );
    // Verify U64Str serialization on CandidateRequest JSON
    let json_val = serde_json::to_value(&o.candidates[1]).unwrap();
    assert_eq!(json_val["label"], "through_anchor");
    assert_eq!(json_val["avoid"]["edge_in"], "9007199254740993");
    assert_eq!(json_val["avoid"]["edge_out"], "9007199254740994");
    assert!(json_val.get("costing_variant").is_none());

    // First through_anchor starts immediately
    assert_eq!(
        starts(&o.planner_cmds),
        vec![("r2".into(), SearchPriority::Comparison, Some("c2".into()))]
    );
    let o = s.tick(finished(400, "r2", "ok", Some("f2")));
    assert_eq!(
        starts(&o.planner_cmds),
        vec![("r3".into(), SearchPriority::Comparison, Some("c3".into()))]
    );
    let o = s.tick(finished(600, "r3", "ok", Some("f3")));
    assert_eq!(
        ranks(&o.planner_cmds),
        vec![(
            vec!["f1".into(), "f2".into(), "f3".into()],
            RankReason::AllDone
        )]
    );
}

/// 03 §3.1 condition 2 (多様性が足りない): < 2 unique candidates remain within the detour cap
/// (including baseline) -> issues ONLY `costing_variant` (`PreferTrunk`, `ServicePenalty`).
/// Covers: (a) duplicate fingerprint with baseline, (b) engine_alternate over detour cap,
/// (c) engine_alternate tightened out by L2 `max_detour_ratio_permille`, (d) at-cap boundary.
#[test]
fn condition2_lacking_diversity_dedup_and_detour_cap_triggers_costing_variant() {
    let snap = snapshot(5, 0);
    // Base ETA 600_000 ms (short < 30 min): default cap = min(180_000, 600_000 * 350/1000) = 180_000 ms.
    let base = make_fact("c1", FactLabel::Baseline, "fp-base", 600_000);

    // (a) Duplicate fingerprint -> only 1 unique candidate -> triggers costing_variant
    {
        let mut s = Session::new(SessionConfig::default());
        s.plan_candidates(0, Some(600), &snap);
        s.tick(finished(100, "r1", "ok", Some("f1")));
        let dup = make_fact("alt1", FactLabel::EngineAlternate, "fp-base", 610_000);
        let o = s.plan_candidates_req(&stage2_req(100, &snap, vec![base.clone(), dup], false));
        assert_eq!(o.candidates.len(), 2);
        assert_eq!(o.candidates[0].label, CandidateLabel::CostingVariant);
        assert_eq!(
            o.candidates[0].costing_variant,
            Some(CostingVariant::PreferTrunk)
        );
        assert_eq!(o.candidates[1].label, CandidateLabel::CostingVariant);
        assert_eq!(
            o.candidates[1].costing_variant,
            Some(CostingVariant::ServicePenalty)
        );
        assert!(o.candidates.iter().all(|c| c.avoid.is_none()));
    }

    // (b) Distinct fingerprint but 1 ms over detour cap (780_001 > 780_000) -> 1 remaining -> costing_variant
    {
        let mut s = Session::new(SessionConfig::default());
        s.plan_candidates(0, Some(600), &snap);
        s.tick(finished(100, "r1", "ok", Some("f1")));
        let over = make_fact("alt1", FactLabel::EngineAlternate, "fp-alt1", 780_001);
        let o = s.plan_candidates_req(&stage2_req(100, &snap, vec![base.clone(), over], false));
        assert_eq!(o.candidates.len(), 2);
        assert!(o
            .candidates
            .iter()
            .all(|c| c.label == CandidateLabel::CostingVariant));
    }

    // (c) Exactly at detour cap (780_000 <= 780_000) -> 2 remaining -> NO additional search
    {
        let mut s = Session::new(SessionConfig::default());
        s.plan_candidates(0, Some(600), &snap);
        s.tick(finished(100, "r1", "ok", Some("f1")));
        let at_cap = make_fact("alt1", FactLabel::EngineAlternate, "fp-alt1", 780_000);
        let o = s.plan_candidates_req(&stage2_req(100, &snap, vec![base.clone(), at_cap], false));
        assert!(o.candidates.is_empty());
        assert_eq!(
            ranks(&o.planner_cmds),
            vec![(vec!["f1".into()], RankReason::AllDone)]
        );
    }

    // (d) Tightened by L2 `max_detour_ratio_permille = 1100` (+60_000 ms cap): alt at 660_001
    // is dropped -> 1 remaining -> triggers costing_variant
    {
        let mut s = Session::new(SessionConfig::default());
        s.plan_candidates(0, Some(600), &snap);
        s.tick(finished(100, "r1", "ok", Some("f1")));
        let tight_over = make_fact("alt1", FactLabel::EngineAlternate, "fp-alt1", 660_001);
        let mut req = stage2_req(100, &snap, vec![base, tight_over], false);
        req.max_detour_ratio_permille = Some(1_100);
        let o = s.plan_candidates_req(&req);
        assert_eq!(o.candidates.len(), 2);
        assert!(o
            .candidates
            .iter()
            .all(|c| c.label == CandidateLabel::CostingVariant));
    }
}

/// 03 §3.1 condition 3 (利用者が比較を求めた): issues both `through_anchor` and
/// `costing_variant` in strict order `through_anchor` -> `costing_variant`, and on a
/// post-rank "ほかの道も見る" request issues ONLY unissued kinds without duplicating already-run
/// requests (respecting `commit_state == Open`).
#[test]
fn condition3_user_comparison_issues_both_and_reopens_only_unissued_kinds() {
    let mut base = make_fact("c1", FactLabel::Baseline, "fp-base", 600_000);
    base.junctions = vec![
        make_junction("j1", 10, 20, "right_unprotected"),
        make_junction("j2", 30, 40, "narrow"),
    ];
    let alt = make_fact("alt1", FactLabel::EngineAlternate, "fp-alt1", 630_000);
    let snap = snapshot(5, 0);

    // (a) user_requested_comparison = true right away -> 2 through_anchor then 2 costing_variant (total 5)
    {
        let mut s = Session::new(SessionConfig::default());
        s.plan_candidates(0, Some(600), &snap);
        s.tick(finished(100, "r1", "ok", Some("f1")));
        let o = s.plan_candidates_req(&stage2_req(
            100,
            &snap,
            vec![base.clone(), alt.clone()],
            true,
        ));
        assert_eq!(o.candidates.len(), 4);
        assert_eq!(o.candidates[0].label, CandidateLabel::ThroughAnchor);
        assert_eq!(
            o.candidates[0].avoid,
            Some(AvoidTransition {
                edge_in: U64Str(10),
                edge_out: U64Str(20)
            })
        );
        assert_eq!(o.candidates[1].label, CandidateLabel::ThroughAnchor);
        assert_eq!(
            o.candidates[1].avoid,
            Some(AvoidTransition {
                edge_in: U64Str(30),
                edge_out: U64Str(40)
            })
        );
        assert_eq!(o.candidates[2].label, CandidateLabel::CostingVariant);
        assert_eq!(
            o.candidates[2].costing_variant,
            Some(CostingVariant::PreferTrunk)
        );
        assert_eq!(o.candidates[3].label, CandidateLabel::CostingVariant);
        assert_eq!(
            o.candidates[3].costing_variant,
            Some(CostingVariant::ServicePenalty)
        );
    }

    // (b) Stage 2 runs only through_anchor (diversity >= 2, user_requested = false) -> ranks.
    // Then user taps "ほかの道も見る" on the comparison screen -> reopens and issues ONLY
    // the 2 unissued costing_variants (c4, c5), NEVER re-issuing c2/c3!
    {
        let mut s = Session::new(SessionConfig::default());
        s.plan_candidates(0, Some(600), &snap);
        s.tick(finished(100, "r1", "ok", Some("f1")));
        let o = s.plan_candidates_req(&stage2_req(
            100,
            &snap,
            vec![base.clone(), alt.clone()],
            false,
        ));
        assert_eq!(o.candidates.len(), 2);
        assert!(o
            .candidates
            .iter()
            .all(|c| c.label == CandidateLabel::ThroughAnchor));
        s.tick(finished(300, "r2", "ok", Some("f2")));
        let o = s.tick(finished(500, "r3", "ok", Some("f3")));
        assert_eq!(
            ranks(&o.planner_cmds),
            vec![(
                vec!["f1".into(), "f2".into(), "f3".into()],
                RankReason::AllDone
            )]
        );

        // User taps "ほかの道も見る" 5 s later on the comparison screen
        let o = s.plan_candidates_req(&stage2_req(
            5_500,
            &snap,
            vec![base.clone(), alt.clone()],
            true,
        ));
        assert_eq!(o.candidates.len(), 2);
        assert_eq!(o.candidates[0].candidate_id, "c4");
        assert_eq!(
            o.candidates[0].costing_variant,
            Some(CostingVariant::PreferTrunk)
        );
        assert_eq!(o.candidates[1].candidate_id, "c5");
        assert_eq!(
            o.candidates[1].costing_variant,
            Some(CostingVariant::ServicePenalty)
        );
        assert_eq!(
            starts(&o.planner_cmds),
            vec![("r4".into(), SearchPriority::Comparison, Some("c4".into()))]
        );
        s.tick(finished(5_700, "r4", "ok", Some("f4")));
        let o = s.tick(finished(5_900, "r5", "ok", Some("f5")));
        assert_eq!(
            ranks(&o.planner_cmds),
            vec![(
                vec![
                    "f1".into(),
                    "f2".into(),
                    "f3".into(),
                    "f4".into(),
                    "f5".into()
                ],
                RankReason::AllDone
            )]
        );

        // Calling again when all 5 requests are spent emits nothing
        let o = s.plan_candidates_req(&stage2_req(
            6_000,
            &snap,
            vec![base.clone(), alt.clone()],
            true,
        ));
        assert!(o.candidates.is_empty());
        assert!(o.planner_cmds.is_empty());

        // After committing a candidate (commit_state = Closed), reopening is refused
        s.route_commit(&RouteCommitRequest {
            req_id: "r1".into(),
            expected_route_key: None,
            bundle: min_bundle_for("t1", 3, "jp-2026.11.0"),
            accepted_avoid_transitions: None,
        })
        .unwrap();
        let o = s.plan_candidates_req(&stage2_req(6_500, &snap, vec![base, alt], true));
        assert!(o.candidates.is_empty());
        assert!(o.planner_cmds.is_empty());
    }
}

/// 03 §3.1 caps: 5 total requests (`budget.max_requests.clamp(1, 5)`) and 7 accepted
/// candidates, keeping `through_anchor` ahead of `costing_variant` when truncated.
#[test]
fn caps_enforce_five_requests_seven_accepted_candidates_and_order() {
    let mut base = make_fact("c1", FactLabel::Baseline, "fp-base", 600_000);
    base.junctions = vec![
        make_junction("j1", 10, 20, "right_unprotected"),
        make_junction("j2", 30, 40, "narrow"),
    ];

    // max_requests = 3 (1 baseline + 2 additional) with 2 avoid targets & lacking diversity:
    // through_anchor comes first, so both additional slots go to through_anchor (0 costing_variant).
    let snap3 = snapshot(3, 0);
    let d = plan_additional_candidates(&AdditionalSearchContext {
        snapshot: &snap3,
        initial_facts: std::slice::from_ref(&base),
        detour_policy: Default::default(),
        tight: false,
        user_requested_comparison: true,
        requests_issued: 1,
        accepted_candidates: 1,
        next_candidate_seq: 2,
        issued_avoids: &[],
        issued_variants: &[],
        candidate_avoids: &BTreeMap::new(),
    });
    assert_eq!(d.requests.len(), 2);
    assert!(d
        .requests
        .iter()
        .all(|r| r.label == CandidateLabel::ThroughAnchor));

    // 7-accepted-candidate cap: if 6 candidates are already accepted, at most 1 request is emitted
    // even when 4 request slots remain.
    let snap5 = snapshot(5, 0);
    let d6 = plan_additional_candidates(&AdditionalSearchContext {
        snapshot: &snap5,
        initial_facts: std::slice::from_ref(&base),
        detour_policy: Default::default(),
        tight: false,
        user_requested_comparison: true,
        requests_issued: 1,
        accepted_candidates: MAX_ACCEPTED_CANDIDATES - 1,
        next_candidate_seq: 2,
        issued_avoids: &[],
        issued_variants: &[],
        candidate_avoids: &BTreeMap::new(),
    });
    assert_eq!(d6.requests.len(), 1);
    assert_eq!(d6.requests[0].label, CandidateLabel::ThroughAnchor);

    // At 7 accepted candidates, 0 additional requests are emitted.
    let d7 = plan_additional_candidates(&AdditionalSearchContext {
        snapshot: &snap5,
        initial_facts: std::slice::from_ref(&base),
        detour_policy: Default::default(),
        tight: false,
        user_requested_comparison: true,
        requests_issued: 1,
        accepted_candidates: MAX_ACCEPTED_CANDIDATES,
        next_candidate_seq: 2,
        issued_avoids: &[],
        issued_variants: &[],
        candidate_avoids: &BTreeMap::new(),
    });
    assert!(d7.requests.is_empty());
}

/// 03 §3.1 step 3: `through_anchor` candidate whose result still contains its `avoid`
/// transition `(edge_in, edge_out)` is discarded (same check as avoid chip (a)) across
/// `candidates` helpers, `Session::verify_through_anchor_candidate`, and `rank`.
#[test]
fn through_anchor_discards_candidate_when_avoid_transition_remains() {
    let mut s = Session::new(SessionConfig::default());
    let snap = snapshot(5, 0);
    s.plan_candidates(0, Some(600), &snap);
    s.tick(finished(100, "r1", "ok", Some("f1")));

    let mut base = make_fact("c1", FactLabel::Baseline, "fp-base", 600_000);
    base.counts.right_unprotected = 2;
    base.junctions = vec![
        make_junction("j1", 100, 200, "right_unprotected"),
        make_junction("j2", 300, 400, "narrow"),
    ];
    let alt = make_fact("alt1", FactLabel::EngineAlternate, "fp-alt1", 640_000);
    let o = s.plan_candidates_req(&stage2_req(100, &snap, vec![base.clone(), alt], false));
    assert_eq!(o.candidates.len(), 2);

    // c2 still passes (100, 200) -> MUST be discarded!
    let mut c2_bad = make_fact("c2", FactLabel::ThroughAnchor, "fp-c2-bad", 590_000);
    c2_bad.junctions = vec![make_junction("j1", 100, 200, "right_unprotected")];
    // c3 avoids (300, 400) (even passes reversed (400, 300)) -> VALID!
    let mut c3_good = make_fact("c3", FactLabel::ThroughAnchor, "fp-c3-good", 615_000);
    c3_good.junctions = vec![make_junction("j1", 400, 300, "narrow")];

    assert!(contains_avoid_transition(
        &c2_bad,
        AvoidTransition {
            edge_in: U64Str(100),
            edge_out: U64Str(200)
        }
    ));
    assert!(!is_through_anchor_valid(&o.candidates[0], &c2_bad));
    assert!(is_through_anchor_valid(&o.candidates[1], &c3_good));

    let ta_results = [c2_bad.clone(), c3_good.clone()];
    let (kept, discarded) = filter_through_anchor_results(&o.candidates, &ta_results);
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].candidate_id, "c3");
    assert_eq!(discarded, vec!["c2".to_owned()]);

    // Session helper checks against the active plan's registered avoids
    assert!(!s.verify_through_anchor_candidate("c2", &c2_bad));
    assert!(s.verify_through_anchor_candidate("c3", &c3_good));
    assert!(s.verify_through_anchor_candidate("c1", &base));

    // Feeding the plan's avoids into `dc_rank` drops c2 as `target_not_avoided` and ranks c3 & c1
    let avoids = s.plan_through_anchor_avoids().unwrap().clone();
    let ranked = rank(&RankRequest {
        facts: vec![base, c2_bad, c3_good],
        through_anchor_avoids: avoids,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(ranked.baseline_id.as_deref(), Some("c1"));
    assert_eq!(
        ranked
            .ranked
            .iter()
            .map(|r| r.candidate_id.as_str())
            .collect::<Vec<_>>(),
        vec!["c3", "c1"]
    );
    assert_eq!(ranked.dropped.len(), 1);
    assert_eq!(ranked.dropped[0].candidate_id, "c2");
    assert_eq!(ranked.dropped[0].reason, RankDropReason::TargetNotAvoided);
}

// ---- Comparison budget shortening via TripPlanSnapshot.budget.deadline_ms (03 §3.1) --------

fn snapshot_with_deadline(max_requests: u32, deadline_ms: Option<u64>) -> TripPlanSnapshot {
    let mut snap = snapshot(max_requests, 0);
    snap.budget.deadline_ms = deadline_ms;
    snap
}

/// 03 §3.1: `budget.deadline_ms` strictly smaller than the distance-class comparison budget
/// (3 s / 8 s) shortens the comparison deadline, logs `comparison_budget_shortened` with
/// original/deadline/effective values, and expires at `started_at + deadline_ms`.
/// A `deadline_ms` larger than the distance-class budget never extends the budget and emits
/// no shortening log.
#[test]
fn budget_deadline_ms_shortens_comparison_budget_and_logs() {
    // (a) Long (8000 ms) shortened by deadline_ms = 2500 -> deadline = 100 + 2500 = 2600
    {
        let mut s = Session::new(SessionConfig::default());
        let snap = snapshot_with_deadline(5, Some(2_500));
        let o = s.plan_candidates(100, None, &snap);
        assert_eq!(o.distance_class, contracts::tick::DistanceClass::Long);
        assert_eq!(s.planner().comparison_deadline(), Some(2_600));
        assert_eq!(o.next_wake_mono_ms, Some(2_600));
        let shortened = o
            .log
            .iter()
            .find(|l| l.what == "comparison_budget_shortened")
            .expect("comparison_budget_shortened log expected");
        assert_eq!(shortened.at_mono_ms, 100);
        let detail = shortened.detail.as_deref().unwrap_or("");
        assert!(detail.contains("plan_request_id=p1"), "{detail}");
        assert!(detail.contains("class_budget_ms=8000"), "{detail}");
        assert!(detail.contains("deadline_ms=2500"), "{detail}");
        assert!(detail.contains("effective_budget_ms=2500"), "{detail}");

        // 1 ms before shortened deadline: not expired yet
        let o = s.tick(at(2_599));
        assert!(o.planner_cmds.is_empty());
        assert!(!whats(&o.log).contains(&"comparison_budget_expired"));

        // Exact shortened deadline: expires and cancels running baseline
        let o = s.tick(at(2_600));
        assert!(whats(&o.log).contains(&"comparison_budget_expired"));
        assert_eq!(
            ranks(&o.planner_cmds),
            vec![(vec![], RankReason::BudgetExpired)]
        );
        assert!(o.planner_cmds.contains(&PlannerCmd::Cancel {
            req_id: "r1".into()
        }));
    }

    // (b) Short (3000 ms) shortened by deadline_ms = 1200 across Stage 1 -> Stage 2
    {
        let mut s = Session::new(SessionConfig::default());
        let snap = snapshot_with_deadline(5, Some(1_200));
        let o = s.plan_candidates(500, Some(600), &snap);
        assert_eq!(o.distance_class, contracts::tick::DistanceClass::Short);
        assert_eq!(s.planner().comparison_deadline(), Some(1_700));
        assert_eq!(o.next_wake_mono_ms, Some(1_700));
        let shortened = o
            .log
            .iter()
            .find(|l| l.what == "comparison_budget_shortened")
            .expect("comparison_budget_shortened log expected");
        let detail = shortened.detail.as_deref().unwrap_or("");
        assert!(detail.contains("class_budget_ms=3000"), "{detail}");
        assert!(detail.contains("deadline_ms=1200"), "{detail}");
        assert!(detail.contains("effective_budget_ms=1200"), "{detail}");

        // Baseline completes at 900; Stage 2 queues c2/c3 and starts r2
        s.tick(finished(900, "r1", "ok", Some("f1")));
        let o = s.plan_candidates_req(&stage2_req(
            900,
            &snap,
            vec![make_fact("c1", FactLabel::Baseline, "fp-base", 600_000)],
            false,
        ));
        assert_eq!(o.candidates.len(), 2);
        assert_eq!(o.next_wake_mono_ms, Some(1_700));
        assert!(!whats(&o.log).contains(&"comparison_budget_shortened"));

        let o = s.tick(at(1_699));
        assert!(o.planner_cmds.is_empty());

        let o = s.tick(at(1_700));
        assert!(whats(&o.log).contains(&"comparison_budget_expired"));
        assert_eq!(
            ranks(&o.planner_cmds),
            vec![(vec!["f1".into()], RankReason::BudgetExpired)]
        );
        assert!(o.planner_cmds.contains(&PlannerCmd::Cancel {
            req_id: "r2".into()
        }));
        assert_eq!(
            whats(&o.log)
                .iter()
                .filter(|x| **x == "plan_search_dropped")
                .count(),
            1
        );
    }

    // (c) deadline_ms larger than class budget NEVER extends and logs no shortening
    for (eta, dl, expected_budget) in [
        (Some(600), 10_000u64, 3_000u64),
        (None, 15_000u64, 8_000u64),
    ] {
        let mut s = Session::new(SessionConfig::default());
        let snap = snapshot_with_deadline(3, Some(dl));
        let o = s.plan_candidates(50, eta, &snap);
        assert_eq!(
            s.planner().comparison_deadline(),
            Some(50 + expected_budget)
        );
        assert_eq!(o.next_wake_mono_ms, Some(50 + expected_budget));
        assert!(!whats(&o.log).contains(&"comparison_budget_shortened"));
    }
}

/// 03 §3.1 boundary ("期限ちょうど"): `deadline_ms` equal to the distance-class comparison
/// budget (short = 3000 ms, long = 8000 ms) does NOT shorten the budget, emits NO
/// `comparison_budget_shortened` log, and expires cleanly at `started_at + class_budget_ms`.
#[test]
fn budget_deadline_ms_exact_class_budget_does_not_shorten() {
    for (eta, class_budget, start_ms) in [(Some(1_799), 3_000u64, 100u64), (None, 8_000u64, 200u64)]
    {
        let mut s = Session::new(SessionConfig::default());
        let snap = snapshot_with_deadline(3, Some(class_budget));
        let o = s.plan_candidates(start_ms, eta, &snap);
        assert_eq!(o.candidates.len(), 1);
        assert_eq!(
            starts(&o.planner_cmds),
            vec![("r1".into(), SearchPriority::ExplicitPlan, Some("c1".into()))]
        );
        assert_eq!(
            s.planner().comparison_deadline(),
            Some(start_ms + class_budget)
        );
        assert_eq!(o.next_wake_mono_ms, Some(start_ms + class_budget));
        assert!(
            !whats(&o.log).contains(&"comparison_budget_shortened"),
            "exact class budget must not log shortening"
        );

        let o = s.tick(at(start_ms + class_budget - 1));
        assert!(o.planner_cmds.is_empty());

        let o = s.tick(at(start_ms + class_budget));
        assert!(whats(&o.log).contains(&"comparison_budget_expired"));
        assert_eq!(
            ranks(&o.planner_cmds),
            vec![(vec![], RankReason::BudgetExpired)]
        );
        assert!(o.planner_cmds.contains(&PlannerCmd::Cancel {
            req_id: "r1".into()
        }));
    }
}

/// 03 §3.1 boundary ("期限切れ"): `deadline_ms == 0` expires immediately at plan start without
/// issuing any `start`, logging `comparison_budget_shortened` + `comparison_budget_expired` +
/// `plan_ranked` and emitting `rank{facts_refs: [], reason: budget_expired}` at once.
#[test]
fn budget_deadline_ms_zero_expires_immediately_without_start() {
    // (a) Stage 1 short and long with deadline_ms = 0
    for (eta, class_budget) in [(Some(600), 3_000u64), (None, 8_000u64)] {
        let mut s = Session::new(SessionConfig::default());
        let snap = snapshot_with_deadline(5, Some(0));
        let o = s.plan_candidates(250, eta, &snap);
        assert!(o.candidates.is_empty(), "no candidates queued when expired");
        assert!(starts(&o.planner_cmds).is_empty(), "no start emitted");
        assert_eq!(
            o.planner_cmds,
            vec![PlannerCmd::Rank {
                plan_request_id: "p1".into(),
                facts_refs: vec![],
                reason: RankReason::BudgetExpired,
            }]
        );
        assert_eq!(o.next_wake_mono_ms, None);
        assert_eq!(*s.planner().slot(), Slot::Idle);
        assert_eq!(s.planner().comparison_deadline(), None);
        let w = whats(&o.log);
        assert!(w.contains(&"plan_started"));
        assert!(w.contains(&"comparison_budget_shortened"));
        assert!(w.contains(&"comparison_budget_expired"));
        assert!(w.contains(&"plan_ranked"));
        let shortened = o
            .log
            .iter()
            .find(|l| l.what == "comparison_budget_shortened")
            .unwrap();
        let detail = shortened.detail.as_deref().unwrap_or("");
        assert!(detail.contains(&format!("class_budget_ms={class_budget}")));
        assert!(detail.contains("deadline_ms=0"));
        assert!(detail.contains("effective_budget_ms=0"));

        // Repeating Stage 1 for the same plan_request_id is idempotent
        let o2 = s.plan_candidates(300, eta, &snap);
        assert!(o2.candidates.is_empty());
        assert!(o2.planner_cmds.is_empty());

        // Subsequent tick emits nothing
        let o3 = s.tick(at(1_000));
        assert!(o3.planner_cmds.is_empty());
    }

    // (b) Superseding an active plan with a new plan that has deadline_ms = 0 cancels the old
    // running search and immediately ranks the new plan empty without starting anything for it.
    {
        let mut s = Session::new(SessionConfig::default());
        let p1 = snapshot_with_deadline(3, None);
        s.plan_candidates(0, Some(600), &p1);
        let mut p2 = snapshot_with_deadline(3, Some(0));
        p2.plan_request_id = "p2".into();
        let o = s.plan_candidates(100, Some(600), &p2);
        assert!(o.candidates.is_empty());
        assert!(starts(&o.planner_cmds).is_empty());
        assert_eq!(
            o.planner_cmds,
            vec![
                PlannerCmd::Cancel {
                    req_id: "r1".into()
                },
                PlannerCmd::Rank {
                    plan_request_id: "p2".into(),
                    facts_refs: vec![],
                    reason: RankReason::BudgetExpired,
                },
            ]
        );
        assert!(whats(&o.log).contains(&"plan_superseded"));
        assert!(whats(&o.log).contains(&"comparison_budget_expired"));
    }

    // (c) Direct Stage-2 call for a brand-new plan_request_id with deadline_ms = 0 and
    // user_requested_comparison = true must NOT reopen or start any search.
    {
        let mut s = Session::new(SessionConfig::default());
        let snap = snapshot_with_deadline(5, Some(0));
        let o = s.plan_candidates_req(&stage2_req(
            100,
            &snap,
            vec![make_fact("c1", FactLabel::Baseline, "fp-base", 600_000)],
            true,
        ));
        assert!(o.candidates.is_empty());
        assert!(starts(&o.planner_cmds).is_empty());
        assert_eq!(
            o.planner_cmds,
            vec![PlannerCmd::Rank {
                plan_request_id: "p1".into(),
                facts_refs: vec![],
                reason: RankReason::BudgetExpired,
            }]
        );
    }

    // (d) Reopening a closed plan ("ほかの道も見る") applies the reopen request's deadline_ms:
    // shortened deadline shortens the reopened window; deadline_ms = 0 expires without starting.
    {
        let mut s = Session::new(SessionConfig::default());
        let snap_none = snapshot_with_deadline(5, None);
        let base = make_fact("c1", FactLabel::Baseline, "fp-base", 600_000);
        let alt = make_fact("alt1", FactLabel::EngineAlternate, "fp-alt1", 630_000);
        s.plan_candidates(0, None, &snap_none);
        s.tick(finished(100, "r1", "ok", Some("f1")));
        // 2 diverse candidates, no avoid targets -> all_done, plan closed (commit_state = Open)
        let o = s.plan_candidates_req(&stage2_req(
            100,
            &snap_none,
            vec![base.clone(), alt.clone()],
            false,
        ));
        assert_eq!(
            ranks(&o.planner_cmds),
            vec![(vec!["f1".into()], RankReason::AllDone)]
        );

        // Reopen with deadline_ms = 0 -> expires immediately with existing facts_refs, no start
        let snap_zero = snapshot_with_deadline(5, Some(0));
        let o = s.plan_candidates_req(&stage2_req(
            500,
            &snap_zero,
            vec![base.clone(), alt.clone()],
            true,
        ));
        assert!(o.candidates.is_empty());
        assert!(starts(&o.planner_cmds).is_empty());
        assert!(whats(&o.log).contains(&"comparison_budget_shortened"));
        assert!(whats(&o.log).contains(&"comparison_budget_expired"));
        assert_eq!(
            ranks(&o.planner_cmds),
            vec![(vec!["f1".into()], RankReason::BudgetExpired)]
        );

        // Reopen with deadline_ms = 1000 -> shortens reopened long (8000 -> 1000) budget
        let snap_short = snapshot_with_deadline(5, Some(1_000));
        let o = s.plan_candidates_req(&stage2_req(600, &snap_short, vec![base, alt], true));
        assert_eq!(o.candidates.len(), 2);
        assert_eq!(o.next_wake_mono_ms, Some(1_600));
        assert!(whats(&o.log).contains(&"comparison_budget_shortened"));
        assert!(whats(&o.log).contains(&"plan_comparison_reopened"));
    }
}

/// 03 §3.1 ("deadline_ms なし"): omitting `budget.deadline_ms` keeps the full distance-class
/// comparison budget (short = 3000 ms, long = 8000 ms) and emits no shortening log.
#[test]
fn budget_deadline_ms_absent_uses_distance_class_budget() {
    for (eta, expected_budget) in [
        (Some(1_799), 3_000u64),
        (Some(1_800), 8_000u64),
        (None, 8_000u64),
    ] {
        let mut s = Session::new(SessionConfig::default());
        let snap = snapshot_with_deadline(3, None);
        assert_eq!(snap.budget.deadline_ms, None);
        let o = s.plan_candidates(100, eta, &snap);
        assert_eq!(o.candidates.len(), 1);
        assert_eq!(
            s.planner().comparison_deadline(),
            Some(100 + expected_budget)
        );
        assert_eq!(o.next_wake_mono_ms, Some(100 + expected_budget));
        assert!(
            !whats(&o.log).contains(&"comparison_budget_shortened"),
            "omitted deadline_ms must not log shortening"
        );

        let o = s.tick(at(100 + expected_budget - 1));
        assert!(o.planner_cmds.is_empty());

        let o = s.tick(at(100 + expected_budget));
        assert!(whats(&o.log).contains(&"comparison_budget_expired"));
        assert_eq!(
            ranks(&o.planner_cmds),
            vec![(vec![], RankReason::BudgetExpired)]
        );
    }
}
