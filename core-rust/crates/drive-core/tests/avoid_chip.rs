//! Driving-time avoid chip (04 §4.3, 03 §3.1 / §3.2; docs f32ae0e): trigger → budget and
//! deadline check → `start{avoid_chip}` → `ok` not committed → `dc_avoid_offer_eval` →
//! `AvoidOffer` on its `HorizonEntry` → consent `user_tap{offer_id, avoid}` → `commit`, or
//! `dismiss{expired}` at the deadline. Gate 7 (07 §2.4) and Gate 4 / 7 (07 §2.5) cases are
//! driven by the real trigger, not by the `request_search` hook.
use contracts::facts::{
    AvoidDeclineReason, AvoidOfferEvalRequest, AvoidOfferEvalResult, CandidateFacts,
};
use contracts::horizon::{AvoidOffer, HorizonStatus, ManeuverHorizon};
use contracts::route::{RouteBundle, RouteCommitRequest};
use contracts::tick::{
    DismissReason, Fix, PlannerCmd, SearchPriority, TickInput, TickOutput, UiCmd,
};
use contracts::RouteKey;
use drive_core::avoid::AvoidState;
use drive_core::{Session, SessionConfig};
use serde_json::{json, Value};

// ---- helpers ---------------------------------------------------------------------------

/// Main line of the Gate 7 fixtures: 4 km east at 15 m/s; left 1.5 km, right 2.5 km (all
/// Evidence unknown → right_signal_unknown, an avoid target), left 3.5 km, arrive 4 km.
fn main_line() -> RouteBundle {
    let p = format!(
        "{}/../../tests/fixtures/route/gate7-side-road-20m.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let v: Value = serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap();
    serde_json::from_value(v["bundle"].clone()).unwrap()
}

fn fix_xy(b: &RouteBundle, at: u64, x_cm: i64, y_cm: i64) -> Fix {
    let ch = &b.legs[0].chunks[0];
    Fix {
        at_mono_ms: at,
        lat_e7: ch.origin_e7.lat + (y_cm * 65_536 / i64::from(ch.k_lat_q16)) as i32,
        lon_e7: ch.origin_e7.lon + (x_cm * 65_536 / i64::from(ch.k_lon_q16)) as i32,
        acc_cm: 500,
        bearing_cdeg: Some(9_000),
        speed_cm_s: Some(1_500),
    }
}

fn config() -> SessionConfig {
    SessionConfig {
        fix_stale_ms: 1_000_000,
        avoid_chip_lookahead: true,
        ..Default::default()
    }
}

fn session_with(b: &RouteBundle, cfg: SessionConfig) -> Session {
    let mut s = Session::new(cfg);
    s.record_plan_ok_for_test("p-init", b.route_key.clone());
    s.route_commit(&RouteCommitRequest {
        req_id: "p-init".into(),
        expected_route_key: None,
        bundle: b.clone(),
        accepted_avoid_transitions: None,
    })
    .unwrap();
    s
}

fn key(s: &Session) -> RouteKey {
    s.route().unwrap().route_key.clone()
}

fn tick(s: &mut Session, now: u64, fix: Option<Fix>, events: Vec<Value>) -> TickOutput {
    let input: TickInput = serde_json::from_value(json!({
        "now_mono_ms": now,
        "fix": fix,
        "events": events,
    }))
    .unwrap();
    s.tick(input)
}

fn finished(at: u64, req_id: &str, key: &RouteKey, outcome: &str) -> Value {
    json!({
        "at_mono_ms": at, "kind": "search_finished", "req_id": req_id,
        "route_key": key, "graph_version": key.graph_version, "outcome": outcome,
        "facts_ref": "facts-1", "base_facts_ref": "base-1", "engine_ms": 300
    })
}

fn tap(at: u64, target_id: &str, action: &str) -> Value {
    json!({"at_mono_ms": at, "kind": "user_tap", "target_id": target_id, "action": action})
}

fn facts(graph_version: &str, eta_ms: u64) -> CandidateFacts {
    serde_json::from_value(json!({
        "candidate_id": "c-avoid", "label": "through_anchor", "plan_request_id": "drive",
        "graph_version": graph_version, "fingerprint": "fp", "legal": true, "complete": true,
        "eta_ms": eta_ms, "length_m": 4300,
        "counts": {"right_unprotected": 0, "right_signal_unknown_protection": 0,
                   "right_signal_unknown": 0, "right_protected": 0, "right_entry": 0, "merges": 0},
        "narrow_m": {"confirmed": 0, "inferred": 0},
        "unknown_width_residential_m": 0, "unknown_length_m": 0,
        "junctions": [], "through_anchors": []
    }))
    .unwrap()
}

/// `base_facts`: the current route from the search start, with the one target right turn
/// (`facts` = the alternative, none). Same yardstick as the alternative (04 §4.3 (b)).
fn base_facts(graph_version: &str, eta_ms: u64) -> CandidateFacts {
    let mut f = facts(graph_version, eta_ms);
    f.candidate_id = "c-base".into();
    f.counts.right_unprotected = 1;
    f
}

fn starts(o: &TickOutput, p: SearchPriority) -> Vec<String> {
    o.planner_cmds
        .iter()
        .filter_map(|c| match c {
            PlannerCmd::Start {
                req_id, priority, ..
            } if *priority == p => Some(req_id.clone()),
            _ => None,
        })
        .collect()
}

fn commits(o: &TickOutput) -> Vec<(String, RouteKey)> {
    o.planner_cmds
        .iter()
        .filter_map(|c| match c {
            PlannerCmd::Commit {
                req_id, route_key, ..
            } => Some((req_id.clone(), route_key.clone())),
            _ => None,
        })
        .collect()
}

fn offers(h: &ManeuverHorizon) -> Vec<&AvoidOffer> {
    h.upcoming
        .iter()
        .filter_map(|e| e.avoid_offer.as_ref())
        .collect()
}

fn logged(o: &TickOutput, what: &str) -> bool {
    o.log.iter().any(|l| l.what == what)
}

fn deadline(s: &Session) -> u64 {
    s.avoid_state().target().unwrap().deadline_mono_ms
}

fn eval(s: &mut Session, now: u64, f: CandidateFacts) -> AvoidOfferEvalResult {
    let req_id = match s.avoid_state() {
        AvoidState::Ready { req_id, .. } => req_id.clone(),
        _ => "r1".into(),
    };
    let base = base_facts(&f.graph_version, 0);
    s.avoid_offer_eval(&AvoidOfferEvalRequest {
        req_id,
        now_mono_ms: now,
        alt_facts: f,
        base_facts: base,
        max_detour_ratio_permille: None,
    })
}

/// Tracking at 100 m: the right turn at 2.5 km (index 1, within the 3 ahead) starts r1.
/// Returns the session, the first frame and the base ETA (remaining ETA at the start).
fn started(cfg: SessionConfig) -> (Session, RouteBundle, ManeuverHorizon) {
    let b = main_line();
    let mut s = session_with(&b, cfg);
    let o = tick(&mut s, 1_000, Some(fix_xy(&b, 1_000, 10_000, 0)), vec![]);
    assert_eq!(starts(&o, SearchPriority::AvoidChip), vec!["r1".to_owned()]);
    (s, b, o.horizon.unwrap())
}

/// r1 started and returned ok, then evaluated with an alternative 60 s slower.
fn offered() -> (Session, RouteBundle, AvoidOffer) {
    let (mut s, b, _) = started(config());
    let k = key(&s);
    tick(&mut s, 1_500, None, vec![finished(1_400, "r1", &k, "ok")]);
    let base = s.avoid_state().target().unwrap().base_eta_ms;
    let AvoidOfferEvalResult::Offered { avoid_offer } =
        eval(&mut s, 1_600, facts(&k.graph_version, base + 60_000))
    else {
        panic!("not offered");
    };
    (s, b, avoid_offer)
}

// ---- trigger, budget and deadline --------------------------------------------------------

/// Off by default (04 §4.3 item 6: until the stop latency is measured).
#[test]
fn look_ahead_is_off_by_default() {
    let b = main_line();
    let mut s = session_with(
        &b,
        SessionConfig {
            fix_stale_ms: 1_000_000,
            ..Default::default()
        },
    );
    let o = tick(&mut s, 1_000, Some(fix_xy(&b, 1_000, 10_000, 0)), vec![]);
    assert_eq!(o.horizon.as_ref().unwrap().status, HorizonStatus::Tracking);
    assert!(o.planner_cmds.is_empty());
    assert_eq!(*s.avoid_state(), AvoidState::Idle);
}

/// The trigger starts one `avoid_chip` search (no fix, no candidate) for the right turn;
/// its deadline is the branch's `earliest` − 20 s (from the sample), not `typical`.
#[test]
fn trigger_starts_an_avoid_chip_search_with_an_earliest_deadline() {
    let (s, _, h) = started(config());
    let e = h.upcoming[1].eta_range_ms.unwrap();
    assert_eq!(h.upcoming[1].maneuver.id.ordinal, 1);
    assert_eq!(u64::from(e.earliest), u64::from(e.typical) * 850 / 1_000);
    let t = s.avoid_state().target().unwrap();
    assert_eq!(t.maneuver_id, h.upcoming[1].maneuver.id);
    assert_eq!(t.deadline_mono_ms, 1_000 + u64::from(e.earliest) - 20_000);
    assert_eq!(t.kind, drive_core::avoid::AvoidTargetKind::RightTurn);
    assert_eq!(t.base_eta_ms, u64::from(s.remaining_eta_ms(1_000).unwrap()));
    assert!(matches!(s.avoid_state(), AvoidState::Searching { req_id, .. } if req_id == "r1"));
}

/// "締切＋計算予算 以上手前" (04 §4.3 item 1): `now + budget <= deadline` starts, one ms
/// more does not (and that maneuver is not tried again on the same route).
#[test]
fn start_condition_boundary_budget_and_deadline() {
    let (s, _, _) = started(config());
    let d = deadline(&s);
    let budget = d - 1_000;
    let (s, b, _) = started(SessionConfig {
        avoid_budget_ms: budget,
        ..config()
    });
    assert_eq!(deadline(&s), d);
    let mut s = session_with(
        &b,
        SessionConfig {
            avoid_budget_ms: budget + 1,
            ..config()
        },
    );
    let o = tick(&mut s, 1_000, Some(fix_xy(&b, 1_000, 10_000, 0)), vec![]);
    assert!(starts(&o, SearchPriority::AvoidChip).is_empty());
    assert!(logged(&o, "avoid_too_close"));
    let o = tick(&mut s, 2_000, Some(fix_xy(&b, 2_000, 11_500, 0)), vec![]);
    assert!(
        starts(&o, SearchPriority::AvoidChip).is_empty(),
        "tried once"
    );
}

/// Too close to the branch for the 20 s deadline: no search.
#[test]
fn no_search_inside_the_deadline() {
    let b = main_line();
    let mut s = session_with(&b, config());
    // 2.5 km − 2.2 km = 300 m: typical 20 s, earliest 17 s < 20 s + 1.5 s
    let o = tick(&mut s, 1_000, Some(fix_xy(&b, 1_000, 220_000, 0)), vec![]);
    assert_eq!(o.horizon.as_ref().unwrap().status, HorizonStatus::Tracking);
    assert!(starts(&o, SearchPriority::AvoidChip).is_empty());
}

/// "3 手先（または到達約 120 秒前）": a target beyond the third maneuver starts once it is
/// among the 3 ahead, or earlier once its `earliest` is within 120 s.
#[test]
fn trigger_three_ahead_or_within_120_s() {
    let mut b = main_line();
    // the right turn at 2.5 km → ordinary left; the arrival at 4 km (4th maneuver) enters
    // a confirmed 3.0 m road: the only target
    let m = &mut b.legs[0].maneuvers;
    assert_eq!(m.len(), 4);
    m[1].arrow = contracts::horizon::Arrow::Left;
    m[3].departure_width_mm =
        serde_json::from_value(json!({"kind": "confirmed", "value": 3_000, "source_ref": "t"}))
            .unwrap();
    // 3 ahead: at 100 m the target is 4th, earliest 221 s > 120 s → nothing
    let mut s = session_with(&b, config());
    let o = tick(&mut s, 1_000, Some(fix_xy(&b, 1_000, 10_000, 0)), vec![]);
    assert!(starts(&o, SearchPriority::AvoidChip).is_empty());
    // at 1.75 km: first left not passed (one sample beyond it); 2.25 km → earliest 127.5 s
    let o = tick(&mut s, 41_000, Some(fix_xy(&b, 41_000, 175_000, 0)), vec![]);
    assert_eq!(
        o.horizon.clone().unwrap().upcoming[0].maneuver.id.ordinal,
        0
    );
    assert!(starts(&o, SearchPriority::AvoidChip).is_empty());
    // at 1.85 km: the first left is passed, the target is 3rd (earliest 121.8 s > 120 s)
    let o = tick(&mut s, 42_000, Some(fix_xy(&b, 42_000, 185_000, 0)), vec![]);
    let h = o.horizon.clone().unwrap();
    assert_eq!(h.upcoming[0].maneuver.id.ordinal, 1);
    assert!(h.upcoming[2].eta_range_ms.unwrap().earliest > 120_000);
    assert_eq!(starts(&o, SearchPriority::AvoidChip), vec!["r1".to_owned()]);
    assert_eq!(s.avoid_state().target().unwrap().maneuver_id.ordinal, 3);
    assert_eq!(
        s.avoid_state().target().unwrap().kind,
        drive_core::avoid::AvoidTargetKind::Narrow
    );
    // 120 s: at 2.1 km with the first left not passed the target is still 4th, but its
    // earliest is 107.7 s
    let mut s = session_with(&b, config());
    tick(&mut s, 1_000, Some(fix_xy(&b, 1_000, 10_000, 0)), vec![]);
    let o = tick(&mut s, 41_000, Some(fix_xy(&b, 41_000, 210_000, 0)), vec![]);
    assert_eq!(
        o.horizon.clone().unwrap().upcoming[0].maneuver.id.ordinal,
        0
    );
    assert_eq!(starts(&o, SearchPriority::AvoidChip), vec!["r1".to_owned()]);
    assert_eq!(s.avoid_state().target().unwrap().maneuver_id.ordinal, 3);
}

// ---- result, evaluation, offer -----------------------------------------------------------

/// `ok` is not committed; `dc_avoid_offer_eval` builds the offer (docs shape, offer_id
/// included) and the next frame carries it on the right turn's entry.
#[test]
fn ok_is_not_committed_and_the_offer_rides_on_its_entry() {
    let (mut s, b, _) = started(config());
    let k = key(&s);
    let o = tick(&mut s, 1_500, None, vec![finished(1_400, "r1", &k, "ok")]);
    assert!(commits(&o).is_empty(), "no commit before consent");
    assert!(logged(&o, "avoid_result_ready"));
    assert!(matches!(s.avoid_state(), AvoidState::Ready { .. }));
    // Kotlin is told to evaluate it with both CandidateFacts (03 §3.1, docs 2a8a727)
    assert_eq!(
        o.planner_cmds,
        vec![PlannerCmd::EvaluateOffer {
            req_id: "r1".into(),
            facts_ref: "facts-1".into(),
            base_facts_ref: "base-1".into(),
        }]
    );
    let v = serde_json::to_value(&o.planner_cmds[0]).unwrap();
    assert_eq!(
        v,
        json!({"cmd": "evaluate_offer", "req_id": "r1", "facts_ref": "facts-1",
               "base_facts_ref": "base-1"})
    );
    let d = deadline(&s);
    // another req_id is not the waiting result: declined, the result keeps waiting
    let base = s.avoid_state().target().unwrap().base_eta_ms;
    let r = s.avoid_offer_eval(&AvoidOfferEvalRequest {
        req_id: "r9".into(),
        now_mono_ms: 1_550,
        alt_facts: facts(&k.graph_version, base),
        base_facts: base_facts(&k.graph_version, base),
        max_detour_ratio_permille: None,
    });
    assert_eq!(
        r,
        AvoidOfferEvalResult::Declined {
            reason: AvoidDeclineReason::NoPendingResult
        }
    );
    assert!(matches!(s.avoid_state(), AvoidState::Ready { .. }));
    let base = s.avoid_state().target().unwrap().base_eta_ms;
    let r = eval(&mut s, 1_600, facts(&k.graph_version, base + 60_000));
    let AvoidOfferEvalResult::Offered { avoid_offer: offer } = r.clone() else {
        panic!("{r:?}")
    };
    assert_eq!(offer.offer_id, "avoid-r1");
    assert_eq!(offer.alt_route_id, "r1");
    assert_eq!(offer.delta_eta_ms, 60_000);
    assert_eq!(offer.decision_deadline_monotonic_ms, d);
    assert_eq!(offer.summary.delta_eta_ms, 60_000);
    assert_eq!(offer.summary.avoided.unprotected_right, 1);
    assert_eq!(offer.summary.avoided.narrow_m, 0);
    // JSON: {"result": "offered", "avoid_offer": {...}}
    let v = serde_json::to_value(&r).unwrap();
    assert_eq!(v["result"], "offered");
    assert_eq!(v["avoid_offer"]["offer_id"], "avoid-r1");
    let back: AvoidOffer = serde_json::from_value(v["avoid_offer"].clone()).unwrap();
    assert_eq!(back, offer);
    let o = tick(&mut s, 1_700, Some(fix_xy(&b, 1_700, 11_000, 0)), vec![]);
    let h = o.horizon.clone().unwrap();
    assert_eq!(h.upcoming[1].avoid_offer.as_ref(), Some(&offer));
    assert_eq!(offers(&h).len(), 1);
    assert!(o.next_wake_mono_ms.unwrap() <= d);
    // a second evaluation has nothing waiting and leaves the offer alone
    let r = eval(&mut s, 1_800, facts(&k.graph_version, base));
    assert_eq!(
        r,
        AvoidOfferEvalResult::Declined {
            reason: AvoidDeclineReason::NoPendingResult
        }
    );
    assert!(s.avoid_state().offer().is_some());
}

/// An `ok` without `facts_ref` or without `base_facts_ref` emits no `evaluate_offer` and
/// makes no offer (04 §4.3 (b) cannot be checked without `base_facts`); logged.
#[test]
fn ok_without_both_refs_makes_no_offer() {
    for (drop, why) in [
        ("base_facts_ref", "no_base_facts_ref"),
        ("facts_ref", "no_facts_ref"),
    ] {
        let (mut s, _, _) = started(config());
        let k = key(&s);
        let mut fin = finished(1_400, "r1", &k, "ok");
        fin.as_object_mut().unwrap().remove(drop);
        let o = tick(&mut s, 1_500, None, vec![fin]);
        assert!(o.planner_cmds.is_empty(), "{drop}: {:?}", o.planner_cmds);
        assert!(
            o.log
                .iter()
                .any(|l| l.what == "avoid_attempt_ended" && l.detail.as_deref() == Some(why)),
            "{drop}"
        );
        assert_eq!(*s.avoid_state(), AvoidState::Idle);
        let r = eval(&mut s, 1_600, facts(&k.graph_version, 0));
        assert_eq!(
            r,
            AvoidOfferEvalResult::Declined {
                reason: AvoidDeclineReason::NoPendingResult
            }
        );
    }
}

fn junction(edge_in: &str, edge_out: &str) -> contracts::facts::FactJunction {
    serde_json::from_value(json!({
        "ref": "j", "edge_in": edge_in, "edge_out": edge_out, "kind": "right_turn",
        "evidence": {"kind": "inferred", "value": "across_oncoming", "rule_id": "r1",
                     "source_refs": []}
    }))
    .unwrap()
}

/// 04 §4.3 item 2: the alternative must (a) not pass the target's `(edge_in, edge_out)`
/// (here 1006 → 1007, the right turn at 2.5 km mid-edge 1006) and (b) against `base_facts`
/// have fewer avoid targets and a `narrow_m` not longer. Otherwise no offer.
#[test]
fn alternative_must_avoid_the_target_and_not_add_hazards() {
    let ready = || {
        let (mut s, _, _) = started(config());
        let k = key(&s);
        tick(&mut s, 1_500, None, vec![finished(1_400, "r1", &k, "ok")]);
        assert_eq!(
            s.avoid_state().target().unwrap().edge_pair,
            Some((1006, 1007))
        );
        let base = s.avoid_state().target().unwrap().base_eta_ms;
        (s, k.graph_version, base)
    };
    let run = |alt: CandidateFacts, base_f: CandidateFacts| {
        let (mut s, _, _) = ready();
        let r = s.avoid_offer_eval(&AvoidOfferEvalRequest {
            req_id: "r1".into(),
            now_mono_ms: 1_600,
            alt_facts: alt,
            base_facts: base_f,
            max_detour_ratio_permille: None,
        });
        match r {
            AvoidOfferEvalResult::Offered { .. } => {
                assert!(s.avoid_state().offer().is_some());
                None
            }
            AvoidOfferEvalResult::Declined { reason } => {
                assert_eq!(*s.avoid_state(), AvoidState::Idle, "dropped");
                Some(reason)
            }
            AvoidOfferEvalResult::OverrideOffered { .. } => {
                panic!("unexpected override offer in avoid chip test")
            }
        }
    };
    let (_, gv, base) = ready();
    let alt = |f: &dyn Fn(&mut CandidateFacts)| {
        let mut a = facts(&gv, base + 30_000);
        f(&mut a);
        a
    };
    let b = |f: &dyn Fn(&mut CandidateFacts)| {
        let mut x = base_facts(&gv, base);
        f(&mut x);
        x
    };
    // (a) the pair is in alt.junctions → declined; same edge_in with another edge_out is fine
    assert_eq!(
        run(
            alt(&|a| a.junctions = vec![junction("1006", "1007")]),
            b(&|_| {})
        ),
        Some(AvoidDeclineReason::TargetNotAvoided)
    );
    assert_eq!(
        run(
            alt(&|a| a.junctions = vec![junction("1006", "2001")]),
            b(&|_| {})
        ),
        None
    );
    assert_eq!(
        run(
            alt(&|a| a.junctions = vec![junction("1007", "1006")]),
            b(&|_| {})
        ),
        None
    );
    // (b) fewer targets (the 3 right-turn classes): equal → declined, whatever the class
    assert_eq!(
        run(alt(&|a| a.counts.right_signal_unknown = 1), b(&|_| {})),
        Some(AvoidDeclineReason::NotFewerHazards)
    );
    assert_eq!(
        run(
            alt(&|a| a.counts.right_signal_unknown_protection = 1),
            b(&|x| x.counts.right_unprotected = 2)
        ),
        None
    );
    // right_protected / merges are not targets
    assert_eq!(
        run(
            alt(&|a| {
                a.counts.right_protected = 5;
                a.counts.merges = 5
            }),
            b(&|_| {})
        ),
        None
    );
    // (b) narrow_m (confirmed + inferred) not longer: equal is fine, longer is declined
    assert_eq!(
        run(
            alt(&|a| a.narrow_m.inferred = 40),
            b(&|x| x.narrow_m.confirmed = 40)
        ),
        None
    );
    assert_eq!(
        run(
            alt(&|a| a.narrow_m.inferred = 41),
            b(&|x| x.narrow_m.confirmed = 40)
        ),
        Some(AvoidDeclineReason::NotFewerHazards)
    );
    // (b) right-turn target: shorter narrow_m alone does not pass when right-turn count is equal
    assert_eq!(
        run(
            alt(&|a| {
                a.counts.right_unprotected = 1;
                a.narrow_m.confirmed = 10;
            }),
            b(&|x| x.narrow_m.confirmed = 100)
        ),
        Some(AvoidDeclineReason::NotFewerHazards)
    );
    // base_facts of another graph version
    assert_eq!(
        run(alt(&|_| {}), b(&|x| x.graph_version = "other".into())),
        Some(AvoidDeclineReason::GraphMismatch)
    );
    // (a) and (b) pass but the detour cap does not: the cap still declines
    assert_eq!(
        run(alt(&|a| a.eta_ms = base + 180_001), b(&|_| {})),
        Some(AvoidDeclineReason::OverDetourCap)
    );
}

/// 04 §4.3 (b) (`fcacfb1`): when the avoid-chip target is `narrow` only, `narrow_m` must be
/// strictly shorter than `base_facts` and avoid right-turn count must be `<=` `base_facts`
/// (same right-turn count passes if `narrow_m` is shorter; fewer right turns alone does not).
#[test]
fn narrow_target_b_rule_checks_narrow_m_strictly_and_right_turns_non_increasing() {
    let narrow_bundle = || {
        let mut b = main_line();
        // Make maneuver 1 a left turn into a confirmed 3.0 m narrow road (narrow only).
        b.legs[0].maneuvers[1].arrow = contracts::horizon::Arrow::Left;
        b.legs[0].maneuvers[1].departure_width_mm =
            serde_json::from_value(json!({"kind": "confirmed", "value": 3_000, "source_ref": "t"}))
                .unwrap();
        b
    };
    let ready = || {
        let b = narrow_bundle();
        let mut s = session_with(&b, config());
        let o = tick(&mut s, 1_000, Some(fix_xy(&b, 1_000, 10_000, 0)), vec![]);
        assert_eq!(starts(&o, SearchPriority::AvoidChip), vec!["r1".to_owned()]);
        let k = key(&s);
        tick(&mut s, 1_500, None, vec![finished(1_400, "r1", &k, "ok")]);
        let t = s.avoid_state().target().unwrap();
        assert_eq!(t.kind, drive_core::avoid::AvoidTargetKind::Narrow);
        let base_eta = t.base_eta_ms;
        (s, k.graph_version, base_eta)
    };
    let run = |alt_fn: &dyn Fn(&mut CandidateFacts), base_fn: &dyn Fn(&mut CandidateFacts)| {
        let (mut s, gv, base_eta) = ready();
        let mut alt = facts(&gv, base_eta + 30_000);
        alt_fn(&mut alt);
        let mut base = facts(&gv, base_eta);
        base.candidate_id = "c-base".into();
        base.counts.right_unprotected = 1;
        base.narrow_m.confirmed = 120;
        base_fn(&mut base);
        match s.avoid_offer_eval(&AvoidOfferEvalRequest {
            req_id: "r1".into(),
            now_mono_ms: 1_600,
            alt_facts: alt,
            base_facts: base,
            max_detour_ratio_permille: None,
        }) {
            AvoidOfferEvalResult::Offered { .. } => None,
            AvoidOfferEvalResult::Declined { reason } => Some(reason),
            AvoidOfferEvalResult::OverrideOffered { .. } => {
                panic!("unexpected override offer in avoid chip test")
            }
        }
    };
    // Narrow shorter (119 < 120) with the same right-turn count (1 == 1) → offered!
    assert_eq!(
        run(
            &|a| {
                a.counts.right_unprotected = 1;
                a.narrow_m.confirmed = 119;
            },
            &|_| {}
        ),
        None
    );
    // Narrow shorter via confirmed + inferred split (40 + 79 = 119 < 120), fewer right turns → offered
    assert_eq!(
        run(
            &|a| {
                a.counts.right_unprotected = 0;
                a.narrow_m.confirmed = 40;
                a.narrow_m.inferred = 79;
            },
            &|_| {}
        ),
        None
    );
    // Narrow equal (120 == 120), even if right-turn count dropped (0 < 1) → not_fewer_hazards
    assert_eq!(
        run(
            &|a| {
                a.counts.right_unprotected = 0;
                a.narrow_m.confirmed = 120;
            },
            &|_| {}
        ),
        Some(AvoidDeclineReason::NotFewerHazards)
    );
    // Narrow shorter (80 < 120), but right-turn count increased (2 > 1) → not_fewer_hazards
    assert_eq!(
        run(
            &|a| {
                a.counts.right_unprotected = 1;
                a.counts.right_signal_unknown = 1;
                a.narrow_m.confirmed = 80;
            },
            &|_| {}
        ),
        Some(AvoidDeclineReason::NotFewerHazards)
    );
    // Narrow longer (121 > 120), right-turn count dropped → not_fewer_hazards
    assert_eq!(
        run(
            &|a| {
                a.counts.right_unprotected = 0;
                a.narrow_m.confirmed = 121;
            },
            &|_| {}
        ),
        Some(AvoidDeclineReason::NotFewerHazards)
    );
}

/// Declines (03 §3.2 / 03 §3.1): detour cap (base = remaining ETA at the start, short:
/// min(180 s, base × 0.35)), graph version, illegal / incomplete, deadline, not tracking.
#[test]
fn evaluation_declines() {
    let decline = |f: &dyn Fn(&RouteKey, u64) -> CandidateFacts, now: u64| {
        let (mut s, _, _) = started(config());
        let k = key(&s);
        tick(&mut s, 1_500, None, vec![finished(1_400, "r1", &k, "ok")]);
        let base = s.avoid_state().target().unwrap().base_eta_ms;
        let now = if now == 0 { deadline(&s) } else { now };
        let r = eval(&mut s, now, f(&k, base));
        if matches!(r, AvoidOfferEvalResult::Declined { .. }) {
            assert_eq!(*s.avoid_state(), AvoidState::Idle, "result dropped");
        }
        r
    };
    let d = |reason| AvoidOfferEvalResult::Declined { reason };
    // base ≈ 266 s → cap = min(180 s, 93.1 s)
    let cap = |base: u64| (base * 350 / 1_000).min(180_000);
    assert_eq!(
        decline(
            &|k, base| facts(&k.graph_version, base + cap(base) + 1),
            1_600
        ),
        d(AvoidDeclineReason::OverDetourCap)
    );
    assert!(matches!(
        decline(&|k, base| facts(&k.graph_version, base + cap(base)), 1_600),
        AvoidOfferEvalResult::Offered { .. }
    ));
    assert_eq!(
        decline(&|_, base| facts("other-graph", base), 1_600),
        d(AvoidDeclineReason::GraphMismatch)
    );
    assert_eq!(
        decline(
            &|k, base| {
                let mut f = facts(&k.graph_version, base);
                f.complete = false;
                f
            },
            1_600
        ),
        d(AvoidDeclineReason::NotLegalOrComplete)
    );
    // at the deadline (now = deadline): too late
    assert_eq!(
        decline(&|k, base| facts(&k.graph_version, base), 0),
        d(AvoidDeclineReason::DeadlinePassed)
    );
    // nothing waiting
    let (mut s, _, _) = started(config());
    let k = key(&s);
    assert_eq!(
        eval(&mut s, 1_100, facts(&k.graph_version, 0)),
        d(AvoidDeclineReason::NoPendingResult)
    );
    assert!(
        matches!(s.avoid_state(), AvoidState::Searching { .. }),
        "kept"
    );
}

/// An `error` / `cancelled` result ends the attempt; a ready result while not tracking is
/// not used either (03 §3.1).
#[test]
fn unusable_results_end_the_attempt() {
    for outcome in ["error", "cancelled"] {
        let (mut s, _, _) = started(config());
        let k = key(&s);
        let o = tick(
            &mut s,
            1_500,
            None,
            vec![finished(1_400, "r1", &k, outcome)],
        );
        assert!(logged(&o, "avoid_attempt_ended"), "{outcome}");
        assert_eq!(*s.avoid_state(), AvoidState::Idle);
    }
    // result for an older route key: discarded_stale_route_key
    let (mut s, _, _) = started(config());
    let mut k = key(&s);
    k.route_revision = contracts::U64Str(99);
    let o = tick(&mut s, 1_500, None, vec![finished(1_400, "r1", &k, "ok")]);
    assert!(logged(&o, "discarded_stale_route_key"));
    assert_eq!(*s.avoid_state(), AvoidState::Idle);
}

// ---- consent and expiry ------------------------------------------------------------------

/// Consent before the deadline → `commit{r1, route_key at the start}` once; the chip leaves
/// the horizon; `dc_route_commit` with that key takes the alternative (revision + 1).
#[test]
fn consent_before_the_deadline_commits() {
    let (mut s, b, offer) = offered();
    let k = key(&s);
    // other targets / actions do not consent
    let o = tick(&mut s, 1_700, None, vec![tap(1_650, "override-1", "avoid")]);
    assert!(commits(&o).is_empty());
    let o = tick(
        &mut s,
        1_750,
        None,
        vec![tap(1_700, &offer.offer_id, "confirm")],
    );
    assert!(commits(&o).is_empty());
    assert!(logged(&o, "avoid_consent_refused"));
    let o = tick(
        &mut s,
        1_800,
        Some(fix_xy(&b, 1_800, 11_200, 0)),
        vec![tap(1_790, &offer.offer_id, "avoid")],
    );
    assert_eq!(commits(&o), vec![("r1".to_owned(), k.clone())]);
    assert!(offers(o.horizon.as_ref().unwrap()).is_empty());
    assert_eq!(*s.avoid_state(), AvoidState::Idle);
    // a second tap does nothing
    let o = tick(
        &mut s,
        1_900,
        None,
        vec![tap(1_850, &offer.offer_id, "avoid")],
    );
    assert!(commits(&o).is_empty());
    // Kotlin: dc_route_commit(expected_route_key = commit.route_key, alternative body)
    let mut alt = b.clone();
    alt.route_key.route_revision = contracts::U64Str(0);
    let r = s
        .route_commit(&RouteCommitRequest {
            req_id: "r1".into(),
            expected_route_key: Some(k.clone()),
            bundle: alt,
            accepted_avoid_transitions: None,
        })
        .unwrap();
    assert_eq!(r.route_key.route_revision.0, k.route_revision.0 + 1);
}

fn asr(at: u64, text_class: &str, dict_norm: Option<&str>) -> Value {
    let mut v = json!({"at_mono_ms": at, "kind": "asr_result", "utterance_id": "u1",
                       "text_class": text_class});
    if let Some(n) = dict_norm {
        v["dict_norm"] = n.into();
    }
    v
}

/// The dictionary "はい" (`asr_result{text_class: dict, dict_norm: "はい"}`, Rust's match;
/// ADR-0007) consents to the offer on screen like the tap: `commit{r1, route_key,
/// undo-r1}`. A natural-language "はい", another dictionary word, no offer on screen or a
/// past deadline change nothing.
#[test]
fn dictionary_yes_consents_to_the_offer_on_screen() {
    // no offer yet (search running): nothing
    let (mut s, _, _) = started(config());
    let o = tick(&mut s, 1_200, None, vec![asr(1_150, "dict", Some("はい"))]);
    assert!(commits(&o).is_empty());
    assert!(matches!(s.avoid_state(), AvoidState::Searching { .. }));

    let (mut s, b, _) = offered();
    let k = key(&s);
    for ev in [
        asr(1_650, "natural", Some("はい")),
        asr(1_660, "natural", None),
        asr(1_670, "dict", Some("いいえ")),
        asr(1_680, "dict", None),
    ] {
        let o = tick(&mut s, 1_700, None, vec![ev.clone()]);
        assert!(commits(&o).is_empty(), "{ev}");
        assert!(s.avoid_state().offer().is_some(), "{ev}");
    }
    let o = tick(
        &mut s,
        1_800,
        Some(fix_xy(&b, 1_800, 11_200, 0)),
        vec![asr(1_790, "dict", Some("はい"))],
    );
    assert_eq!(
        o.planner_cmds,
        vec![PlannerCmd::Commit {
            req_id: "r1".into(),
            route_key: k.clone(),
            undo_req_id: Some("undo-r1".into()),
        }]
    );
    assert!(o.log.iter().any(|l| l.what == "avoid_consent_commit"
        && l.detail.as_deref() == Some("avoid-r1 source=dict_yes")));
    assert_eq!(*s.avoid_state(), AvoidState::Idle);
    assert!(matches!(
        s.undo_state(),
        drive_core::avoid::UndoState::Consented(_)
    ));
    // a second "はい": no offer on screen any more
    let o = tick(&mut s, 1_900, None, vec![asr(1_850, "dict", Some("はい"))]);
    assert!(commits(&o).is_empty());

    // after the deadline: refused
    let (mut s, _, offer) = offered();
    let d = offer.decision_deadline_monotonic_ms;
    let o = tick(&mut s, d - 1, None, vec![asr(d, "dict", Some("はい"))]);
    assert!(commits(&o).is_empty());
    assert!(o.log.iter().any(
        |l| l.what == "avoid_consent_refused" && l.detail.as_deref() == Some("deadline_passed")
    ));
}

/// Gate 4 / 7 "表示後に締切超過" (07 §2.5): at the deadline the chip is removed with
/// `dismiss{offer_id, expired}` and a later tap changes nothing.
#[test]
fn deadline_withdraws_the_offer_and_a_late_tap_is_refused() {
    let (mut s, b, offer) = offered();
    let d = offer.decision_deadline_monotonic_ms;
    let o = tick(&mut s, d - 1, Some(fix_xy(&b, d - 1, 12_000, 0)), vec![]);
    assert_eq!(o.next_wake_mono_ms, Some(d));
    assert!(o.ui_cmds.is_empty());
    let o = tick(&mut s, d, None, vec![]);
    assert_eq!(
        o.ui_cmds,
        vec![UiCmd::Dismiss {
            target_id: offer.offer_id.clone(),
            reason: DismissReason::Expired
        }]
    );
    assert!(offers(o.horizon.as_ref().unwrap()).is_empty());
    let o = tick(
        &mut s,
        d + 10,
        None,
        vec![tap(d + 5, &offer.offer_id, "avoid")],
    );
    assert!(commits(&o).is_empty());
    // a tap stamped at the deadline in the same tick as the expiry is refused too
    let (mut s, _, offer) = offered();
    let d = offer.decision_deadline_monotonic_ms;
    let o = tick(&mut s, d, None, vec![tap(d, &offer.offer_id, "avoid")]);
    assert!(commits(&o).is_empty());
    assert!(logged(&o, "avoid_consent_refused"));
    assert!(matches!(
        &o.ui_cmds[..],
        [UiCmd::Dismiss {
            reason: DismissReason::Expired,
            ..
        }]
    ));
}

/// Gate 4 / 7 "承認直前に逸脱" (07 §2.5): leaving the route removes the chip
/// (`dismiss{route_changed}`) and the tap that follows changes nothing; only the reroute
/// is started.
#[test]
fn deviation_just_before_consent_changes_nothing() {
    let (mut s, b, offer) = offered();
    let mut last = None;
    for i in 0..3 {
        let at = 2_000 + i * 1_000;
        last = Some(tick(
            &mut s,
            at,
            Some(fix_xy(&b, at, 12_000 + i as i64 * 1_500, 5_000)),
            vec![],
        ));
    }
    let o = last.unwrap();
    assert_eq!(starts(&o, SearchPriority::Reroute).len(), 1);
    assert!(o.ui_cmds.contains(&UiCmd::Dismiss {
        target_id: offer.offer_id.clone(),
        reason: DismissReason::RouteChanged
    }));
    let o = tick(
        &mut s,
        4_100,
        None,
        vec![tap(4_050, &offer.offer_id, "avoid")],
    );
    assert!(commits(&o).is_empty());
    assert_eq!(*s.avoid_state(), AvoidState::Idle);
}

/// 04 §4.3 item 1: a search still running 1.5 s after its start gets `cancel{r1}` once
/// (Kotlin wakes for it: `next_wake_mono_ms`); it keeps the slot until its
/// `search_finished`, whose `ok` is `discarded_late` and ends the attempt (no
/// `evaluate_offer`, no offer, the same maneuver is not tried again).
#[test]
fn search_over_the_budget_is_cancelled_and_keeps_the_slot() {
    let (mut s, b, _) = started(config());
    let k = key(&s);
    let o = tick(&mut s, 2_499, Some(fix_xy(&b, 2_499, 11_500, 0)), vec![]);
    assert!(o.planner_cmds.is_empty());
    assert!(o.next_wake_mono_ms.unwrap() <= 2_500);
    let o = tick(&mut s, 2_500, None, vec![]);
    assert_eq!(
        o.planner_cmds,
        vec![PlannerCmd::Cancel {
            req_id: "r1".into()
        }]
    );
    assert!(logged(&o, "avoid_budget_expired"));
    assert!(matches!(s.avoid_state(), AvoidState::Searching { .. }));
    let o = tick(&mut s, 2_600, Some(fix_xy(&b, 2_600, 11_600, 0)), vec![]);
    assert!(o.planner_cmds.is_empty(), "one cancel, nothing starts");
    assert!(!s.planner().is_idle(), "slot held until search_finished");
    let o = tick(&mut s, 2_800, None, vec![finished(2_700, "r1", &k, "ok")]);
    assert!(logged(&o, "discarded_late"));
    assert!(o.planner_cmds.is_empty(), "{:?}", o.planner_cmds);
    assert_eq!(*s.avoid_state(), AvoidState::Idle);
    assert!(s.planner().is_idle());
}

// ---- Gate 7 (07 §2.4) --------------------------------------------------------------------

/// Gate 7 common test data with the real trigger: t0 start{r1, avoid_chip} → t1 off-route
/// → cancel{r1} → t2 search_finished{r1, ok} discarded, start{r2, reroute} → t3
/// search_finished{r2, ok} → commit{r2}. Running ≤ 1; nothing from r1 is shown.
#[test]
fn gate7_avoid_chip_cancelled_by_a_reroute() {
    // the 1.5 s compute budget is widened so that only the reroute cancels r1 here
    let (mut s, b, _) = started(SessionConfig {
        avoid_budget_ms: 10_000,
        ..config()
    });
    let k = key(&s);
    let mut outs = Vec::new();
    // t1: three valid off-route fixes (50 m north)
    for i in 0..3u64 {
        let at = 2_000 + i * 1_000;
        outs.push(tick(
            &mut s,
            at,
            Some(fix_xy(&b, at, 12_000 + i as i64 * 1_500, 5_000)),
            vec![],
        ));
    }
    let t1 = outs.last().unwrap();
    assert_eq!(
        t1.planner_cmds,
        vec![PlannerCmd::Cancel {
            req_id: "r1".into()
        }]
    );
    assert!(
        starts(t1, SearchPriority::Reroute).is_empty(),
        "slot still held by r1"
    );
    // t2: r1 ok after cancel → discarded_late, r2 reroute starts
    let t2 = tick(&mut s, 4_500, None, vec![finished(4_400, "r1", &k, "ok")]);
    assert!(logged(&t2, "discarded_late"));
    assert_eq!(starts(&t2, SearchPriority::Reroute), vec!["r2".to_owned()]);
    assert_eq!(*s.avoid_state(), AvoidState::Idle);
    assert_eq!(
        eval(&mut s, 4_600, facts(&k.graph_version, 1)),
        AvoidOfferEvalResult::Declined {
            reason: AvoidDeclineReason::NoPendingResult
        }
    );
    // t3: r2 ok → commit
    let t3 = tick(&mut s, 5_500, None, vec![finished(5_400, "r2", &k, "ok")]);
    assert_eq!(commits(&t3), vec![("r2".to_owned(), k.clone())]);
    outs.push(t2);
    outs.push(t3);
    for o in &outs {
        assert!(
            o.horizon.as_ref().is_none_or(|h| offers(h).is_empty()),
            "r1 never shown"
        );
        assert!(o.ui_cmds.is_empty());
        assert!(o.voice_cmds.is_empty());
    }
}

/// Gate 7 derived case for the avoid chip: the watchdog passes (short: 5 s) → engine_stuck,
/// status stays tracking; no new avoid chip starts until the real search_finished frees
/// the slot (03 §3.1); its ok is discarded_after_stuck; then the next target starts.
#[test]
fn gate7_stuck_avoid_chip_blocks_new_chips_until_the_slot_frees() {
    let mut b = main_line();
    // second target: the left at 3.5 km enters a confirmed 3.0 m road (narrow)
    b.legs[0].maneuvers[2].departure_width_mm =
        serde_json::from_value(json!({"kind": "confirmed", "value": 3_000, "source_ref": "t"}))
            .unwrap();
    // the compute budget is widened past the watchdog (this case is about engine_stuck)
    let cfg = SessionConfig {
        avoid_budget_ms: 10_000,
        ..config()
    };
    let mut s = session_with(&b, cfg);
    let o = tick(&mut s, 1_000, Some(fix_xy(&b, 1_000, 10_000, 0)), vec![]);
    assert_eq!(starts(&o, SearchPriority::AvoidChip), vec!["r1".to_owned()]);
    let k = key(&s);
    // remaining ≈ 266 s < 30 min → short → watchdog 5 s from the start
    let o = tick(&mut s, 6_000, Some(fix_xy(&b, 6_000, 17_500, 0)), vec![]);
    assert!(logged(&o, "engine_stuck"));
    assert_eq!(o.horizon.as_ref().unwrap().status, HorizonStatus::Tracking);
    assert!(o.planner_cmds.is_empty(), "no new avoid chip while stuck");
    let o = tick(&mut s, 7_000, Some(fix_xy(&b, 7_000, 19_000, 0)), vec![]);
    assert!(o.planner_cmds.is_empty());
    // the call returns: ok discarded, slot freed → the narrow target starts
    let o = tick(&mut s, 8_000, None, vec![finished(7_900, "r1", &k, "ok")]);
    assert!(logged(&o, "discarded_after_stuck"));
    assert!(commits(&o).is_empty());
    assert_eq!(starts(&o, SearchPriority::AvoidChip), vec!["r2".to_owned()]);
    let t = s.avoid_state().target().unwrap();
    assert_eq!(t.maneuver_id.ordinal, 2);
    assert_eq!(t.kind, drive_core::avoid::AvoidTargetKind::Narrow);
}

/// A new route (here: the committed alternative) forgets the old chip and lets the
/// maneuvers of the new route be tried.
#[test]
fn route_commit_resets_the_chip() {
    let (mut s, b, offer) = offered();
    let k = key(&s);
    let mut alt = b.clone();
    alt.route_key.route_revision = contracts::U64Str(0);
    s.issue_commit_for_test("r9", k.clone());
    s.route_commit(&RouteCommitRequest {
        req_id: "r9".into(),
        expected_route_key: Some(k),
        bundle: alt,
        accepted_avoid_transitions: None,
    })
    .unwrap();
    assert_eq!(*s.avoid_state(), AvoidState::Idle);
    let o = tick(&mut s, 2_000, Some(fix_xy(&b, 2_000, 12_000, 0)), vec![]);
    assert!(o.ui_cmds.contains(&UiCmd::Dismiss {
        target_id: offer.offer_id,
        reason: DismissReason::RouteChanged
    }));
    assert_eq!(
        starts(&o, SearchPriority::AvoidChip).len(),
        1,
        "new route, new attempt"
    );
}

/// If the current route changes via `dc_route_commit` while an `avoid_chip` search is
/// running, Rust sends `cancel{req_id}` on the next tick, keeps the slot occupied until
/// `search_finished`, and discards a late `ok` as `discarded_late` with no `evaluate_offer`
/// and no offer.
#[test]
fn avoid_search_is_cancelled_on_route_commit_and_late_ok_is_discarded() {
    let (mut s, b, _) = started(config());
    let k1 = key(&s);
    assert!(matches!(
        s.planner().slot(),
        drive_core::planner::Slot::Running { req } if req.req_id == "r1"
    ));

    // Current route changes via dc_route_commit while r1 is still running.
    let mut next = b.clone();
    next.route_key.route_revision = contracts::U64Str(0);
    s.issue_commit_for_test("c-next", k1.clone());
    let k2 = s
        .route_commit(&RouteCommitRequest {
            req_id: "c-next".into(),
            expected_route_key: Some(k1.clone()),
            bundle: next,
            accepted_avoid_transitions: None,
        })
        .unwrap()
        .route_key;
    assert_eq!(k2.route_revision.0, k1.route_revision.0 + 1);
    assert_eq!(*s.avoid_state(), AvoidState::Idle);
    assert!(matches!(
        s.planner().slot(),
        drive_core::planner::Slot::CancelRequested { req } if req.req_id == "r1"
    ));

    // Next tick emits cancel{r1}; slot is still occupied so no new avoid_chip starts yet.
    let o = tick(&mut s, 1_500, Some(fix_xy(&b, 1_500, 10_000, 0)), vec![]);
    assert_eq!(
        o.planner_cmds,
        vec![PlannerCmd::Cancel {
            req_id: "r1".into()
        }]
    );
    assert!(o.log.iter().any(|l| l.what == "search_cancel_requested"));
    assert!(!s.planner().is_idle(), "slot held until search_finished");
    assert!(starts(&o, SearchPriority::AvoidChip).is_empty());

    // Another tick before search_finished: no duplicate cancel, slot still occupied.
    let o = tick(&mut s, 1_800, Some(fix_xy(&b, 1_800, 11_000, 0)), vec![]);
    assert!(o.planner_cmds.is_empty());
    assert!(!s.planner().is_idle());

    // Late ok for r1 arrives: discarded_late, no evaluate_offer, slot freed (new route may start r2).
    let o = tick(&mut s, 2_000, None, vec![finished(1_900, "r1", &k1, "ok")]);
    assert!(logged(&o, "discarded_late"));
    assert!(
        !o.planner_cmds
            .iter()
            .any(|c| matches!(c, PlannerCmd::EvaluateOffer { .. })),
        "no evaluate_offer for discarded_late r1: {:?}",
        o.planner_cmds
    );
    assert_eq!(
        s.avoid_offer_eval(&AvoidOfferEvalRequest {
            req_id: "r1".into(),
            now_mono_ms: 2_100,
            alt_facts: facts(&k1.graph_version, 1),
            base_facts: base_facts(&k1.graph_version, 1),
            max_detour_ratio_permille: None,
        }),
        AvoidOfferEvalResult::Declined {
            reason: AvoidDeclineReason::NoPendingResult
        }
    );
    // Slot was freed and the new route (tracking) could start its own avoid search r2.
    assert_eq!(starts(&o, SearchPriority::AvoidChip), vec!["r2".to_owned()]);
}

/// Leaving the route (`off_route` / `rerouting`) while an `avoid_chip` search is running
/// cancels it once (without triggering a second budget cancel), holds the slot until
/// `search_finished`, and treats a late `ok` as `discarded_late` with no `evaluate_offer`.
#[test]
fn avoid_search_cancelled_on_off_route_holds_slot_and_emits_no_evaluate_offer() {
    let (mut s, b, _) = started(config()); // default 1.5 s avoid budget
    let k = key(&s);
    // Off-route confirmed at t=2_200 (before the 1.5 s avoid budget at t=2_500).
    let mut last = None;
    for (i, at) in [1_400u64, 1_800, 2_200].into_iter().enumerate() {
        last = Some(tick(
            &mut s,
            at,
            Some(fix_xy(&b, at, 12_000 + i as i64 * 1_000, 5_000)),
            vec![],
        ));
    }
    let o = last.unwrap();
    assert_eq!(s.horizon_status(2_200), Some(HorizonStatus::OffRoute));
    assert_eq!(
        o.planner_cmds,
        vec![PlannerCmd::Cancel {
            req_id: "r1".into()
        }]
    );
    assert!(!s.planner().is_idle());
    // Passing the original 1.5 s avoid budget (2_500) emits no duplicate cancel or budget log.
    let o = tick(&mut s, 2_600, None, vec![]);
    assert!(o.planner_cmds.is_empty());
    assert!(!logged(&o, "avoid_budget_expired"));
    assert!(!s.planner().is_idle());
    // Late ok for r1 arrives: discarded_late, no evaluate_offer, reroute r2 starts (→ rerouting).
    let o = tick(&mut s, 2_800, None, vec![finished(2_700, "r1", &k, "ok")]);
    assert!(logged(&o, "discarded_late"));
    assert!(!o
        .planner_cmds
        .iter()
        .any(|c| matches!(c, PlannerCmd::EvaluateOffer { .. })));
    assert_eq!(starts(&o, SearchPriority::Reroute), vec!["r2".to_owned()]);
    assert_eq!(s.horizon_status(2_800), Some(HorizonStatus::Rerouting));
    assert_eq!(*s.avoid_state(), AvoidState::Idle);
    assert_eq!(
        eval(&mut s, 2_900, facts(&k.graph_version, 1)),
        AvoidOfferEvalResult::Declined {
            reason: AvoidDeclineReason::NoPendingResult
        }
    );
}

/// 05 §3.2 (Item 4): dictionary phrases `"回避"` and `"回避して"` confirm an active
/// `AvoidOffer` (just like `"はい"`), and are rejected with `NO_PENDING_TARGET` when no
/// `AvoidOffer` is active.
#[test]
fn dictionary_avoid_yes_confirms_active_avoid_offer_and_rejects_when_idle() {
    for phrase in ["回避", "回避して", "お願いします", "それで", "変更して"] {
        let (mut s, _b, _offer) = offered();
        let k = key(&s);
        let o = tick(&mut s, 2_500, None, vec![asr(2_500, "dict", Some(phrase))]);
        assert_eq!(
            commits(&o),
            vec![("r1".into(), k)],
            "phrase {phrase:?} must confirm active AvoidOffer"
        );
    }

    // Idle (no AvoidOffer): "回避" / "回避して" / "はい" emit no commit and log NO_PENDING_TARGET.
    for phrase in ["回避", "回避して", "はい"] {
        let b = main_line();
        let mut s = session_with(&b, config());
        tick(&mut s, 1_000, Some(fix_xy(&b, 1_000, 10_000, 0)), vec![]);
        let o = tick(&mut s, 1_500, None, vec![asr(1_500, "dict", Some(phrase))]);
        assert!(o.planner_cmds.is_empty(), "idle {phrase:?} must not commit");
        assert!(
            o.log.iter().any(|l| l.what == "dict_yes_no_target"
                && l.detail.as_deref() == Some("NO_PENDING_TARGET")),
            "idle {phrase:?} must log NO_PENDING_TARGET: {:?}",
            o.log
        );
    }
}

/// 04 §2.2 / §2.3 (Item 8): entering an unknown-width residential road (`edges.flags & 16`
/// with `departure_width_mm: unknown`) opens `next_complex_window` on the horizon, but is NOT
/// an avoid-chip target and starts NO avoid-chip search even with look-ahead enabled.
#[test]
fn unknown_width_residential_opens_complex_window_without_starting_avoid_chip() {
    let mut b = main_line();
    // Make all maneuvers plain left turns (no right-turn or narrow avoid targets),
    // and set maneuver 0's departing edge to EDGE_FLAG_RESIDENTIAL with unknown departure width.
    for m in &mut b.legs[0].maneuvers {
        if m.arrow != contracts::horizon::Arrow::Arrive {
            m.arrow = contracts::horizon::Arrow::Left;
            m.crossing = serde_json::from_value(
                json!({"kind":"confirmed","value":"no_crossing","source_ref":"t"}),
            )
            .unwrap();
            m.approach_signal = serde_json::from_value(
                json!({"kind":"confirmed","value":"present","source_ref":"t"}),
            )
            .unwrap();
            m.right_turn_protection = serde_json::from_value(
                json!({"kind":"confirmed","value":"protected","source_ref":"t"}),
            )
            .unwrap();
            m.departure_width_mm =
                serde_json::from_value(json!({"kind":"confirmed","value":7000,"source_ref":"t"}))
                    .unwrap();
        }
    }
    b.legs[0].maneuvers[0].departure_width_mm =
        serde_json::from_value(json!({"kind":"unknown","reason":"missing"})).unwrap();
    // Mark all edges starting at or after maneuver 0's anchor (150_000 cm) with EDGE_FLAG_RESIDENTIAL.
    let anchor_0 = b.legs[0].maneuvers[0].anchor.along_route_cm;
    let mut cum_len = 0u32;
    for e in &mut b.legs[0].edges {
        let edge_end = cum_len + e.length_cm;
        if edge_end > anchor_0 {
            e.flags |= contracts::route::EDGE_FLAG_RESIDENTIAL;
        }
        cum_len = edge_end;
    }

    let mut s = session_with(&b, config()); // avoid_chip_lookahead = true
                                            // Approach within 120 s of maneuver 0 (at 1500 m, vehicle at 600 m -> ~60 s ahead):
    let o = tick(&mut s, 1_000, Some(fix_xy(&b, 1_000, 60_000, 0)), vec![]);
    let h = o.horizon.as_ref().expect("horizon");
    assert!(
        h.next_complex_window.is_some(),
        "unknown-width residential departure must open next_complex_window"
    );
    assert!(
        starts(&o, SearchPriority::AvoidChip).is_empty(),
        "unknown-width residential road must NOT start an avoid-chip search: {:?}",
        o.planner_cmds
    );
    assert_eq!(*s.avoid_state(), AvoidState::Idle);
}

// ---- Remaining 3 items (04 §4.3 item 5, avoided.narrow_m, max_detour_ratio_permille) -----

/// Helper: route with maneuver 1 as right turn (`right_signal_unknown`) and maneuver 2 as
/// confirmed narrow (`< 4.0 m`), returning `(bundle, m1_pair, m2_pair)`.
fn two_target_route() -> (
    RouteBundle,
    contracts::route::AvoidTransition,
    contracts::route::AvoidTransition,
) {
    let mut b = main_line();
    b.legs[0].maneuvers[2].departure_width_mm =
        serde_json::from_value(json!({"kind": "confirmed", "value": 3_000, "source_ref": "t"}))
            .unwrap();
    let loaded = drive_core::route::LoadedRoute::load(&b).unwrap();
    let p1 = loaded
        .edge_pair_at(b.legs[0].maneuvers[1].anchor.along_route_cm)
        .unwrap();
    let p2 = loaded
        .edge_pair_at(b.legs[0].maneuvers[2].anchor.along_route_cm)
        .unwrap();
    let to_tr = |(a, c)| contracts::route::AvoidTransition {
        edge_in: contracts::U64Str(a),
        edge_out: contracts::U64Str(c),
    };
    (b, to_tr(p1), to_tr(p2))
}

/// 04 §4.3 item 5 (provisional): spots accepted in pre-departure comparison
/// (`accepted_avoid_transitions` on `dc_route_commit`) are excluded from driving-time
/// avoid-chip offers while their maneuver & badge evidence remain on `ManeuverHorizon`,
/// and non-accepted avoid targets on the same route still trigger normally.
#[test]
fn pre_departure_accepted_spot_is_skipped_while_badge_stays_and_other_target_triggers() {
    let (b, p1, _p2) = two_target_route();
    let mut s = Session::new(config());
    s.record_plan_ok_for_test("p-init", b.route_key.clone());
    s.route_commit(&RouteCommitRequest {
        req_id: "p-init".into(),
        expected_route_key: None,
        bundle: b.clone(),
        accepted_avoid_transitions: Some(vec![p1]),
    })
    .unwrap();

    // Tracking at 100 m: maneuver 1 (right turn) is accepted -> skipped, badge stays on horizon;
    // maneuver 2 (narrow, 3rd upcoming) is NOT accepted -> avoid-chip search starts for ordinal 2.
    let o = tick(&mut s, 1_000, Some(fix_xy(&b, 1_000, 10_000, 0)), vec![]);
    let h = o.horizon.as_ref().expect("horizon");
    assert_eq!(h.upcoming[1].maneuver.id.ordinal, 1);
    assert!(
        drive_core::junction::is_avoid_target(&h.upcoming[1].maneuver),
        "badge evidence stays on the horizon maneuver"
    );
    assert!(h.upcoming[1].avoid_offer.is_none());
    assert_eq!(starts(&o, SearchPriority::AvoidChip), vec!["r1".to_owned()]);
    assert_eq!(s.avoid_state().target().unwrap().maneuver_id.ordinal, 2);
}

/// 04 §4.3 item 5 (provisional): `accepted_avoid_transitions` persists across reroute and
/// avoid/undo commits while `trip_id` and `graph_version` stay the same; a commit carrying
/// the field replaces the set (empty array clears it); a different trip / graph resets it.
#[test]
fn accepted_avoid_transitions_lifetime_reroute_undo_replace_and_reset() {
    let (b, p1, p2) = two_target_route();
    let mut s = Session::new(config());
    s.record_plan_ok_for_test("p-init", b.route_key.clone());
    s.route_commit(&RouteCommitRequest {
        req_id: "p-init".into(),
        expected_route_key: None,
        bundle: b.clone(),
        accepted_avoid_transitions: Some(vec![p1]),
    })
    .unwrap();
    assert_eq!(
        s.accepted_avoid_transitions(),
        &std::collections::BTreeSet::from([(p1.edge_in.0, p1.edge_out.0)])
    );

    // 1. Reroute commit (omitted accepted_avoid_transitions, same trip_id & graph_version):
    //    accepted set is preserved and ordinal 1 is still skipped.
    let k1 = key(&s);
    s.issue_commit_for_test("reroute-1", k1.clone());
    s.route_commit(&RouteCommitRequest {
        req_id: "reroute-1".into(),
        expected_route_key: Some(k1),
        bundle: b.clone(),
        accepted_avoid_transitions: None,
    })
    .unwrap();
    assert!(s
        .accepted_avoid_transitions()
        .contains(&(p1.edge_in.0, p1.edge_out.0)));

    // 2. Trigger avoid chip on ordinal 2 (narrow), consent, commit avoid route, then undo
    //    (all omitting accepted_avoid_transitions): p1 stays accepted throughout.
    let o = tick(&mut s, 1_000, Some(fix_xy(&b, 1_000, 10_000, 0)), vec![]);
    assert_eq!(starts(&o, SearchPriority::AvoidChip), vec!["r1".to_owned()]);
    assert_eq!(s.avoid_state().target().unwrap().maneuver_id.ordinal, 2);
    let k2 = key(&s);
    tick(&mut s, 1_500, None, vec![finished(1_400, "r1", &k2, "ok")]);
    let base_eta = s.avoid_state().target().unwrap().base_eta_ms;
    let mut base_f = facts(&k2.graph_version, base_eta);
    base_f.narrow_m.confirmed = 200;
    let mut alt_f = facts(&k2.graph_version, base_eta + 20_000);
    alt_f.narrow_m.confirmed = 50;
    let AvoidOfferEvalResult::Offered { avoid_offer } =
        s.avoid_offer_eval(&AvoidOfferEvalRequest {
            req_id: "r1".into(),
            now_mono_ms: 1_600,
            alt_facts: alt_f,
            base_facts: base_f,
            max_detour_ratio_permille: None,
        })
    else {
        panic!("expected narrow offer");
    };
    let o = tick(
        &mut s,
        1_700,
        None,
        vec![tap(1_700, &avoid_offer.offer_id, "avoid")],
    );
    assert_eq!(commits(&o), vec![("r1".into(), k2.clone())]);

    // Avoid route diverges at its 2nd edge so undo before divergence succeeds.
    let mut alt_b = b.clone();
    alt_b.legs[0].edges[1].edge_id = contracts::U64Str(99_999);
    s.route_commit(&RouteCommitRequest {
        req_id: "r1".into(),
        expected_route_key: Some(k2),
        bundle: alt_b,
        accepted_avoid_transitions: None,
    })
    .unwrap();
    assert!(s
        .accepted_avoid_transitions()
        .contains(&(p1.edge_in.0, p1.edge_out.0)));

    let k3 = key(&s);
    // Align before divergence (at 150 m) and undo within 5 s of consent (at 2_000 ms).
    let o_align = tick(&mut s, 1_900, Some(fix_xy(&b, 1_900, 15_000, 0)), vec![]);
    let started_on_alt = starts(&o_align, SearchPriority::AvoidChip);
    let o = tick(
        &mut s,
        2_000,
        None,
        vec![tap(2_000, &avoid_offer.offer_id, "undo")],
    );
    assert_eq!(commits(&o), vec![("undo-r1".into(), k3.clone())]);
    s.route_commit(&RouteCommitRequest {
        req_id: "undo-r1".into(),
        expected_route_key: Some(k3.clone()),
        bundle: b.clone(),
        accepted_avoid_transitions: None,
    })
    .unwrap();
    // Free the search slot if alt_b started an avoid search at t=1_900 (cancelled on route_commit).
    let cancel_events: Vec<Value> = started_on_alt
        .iter()
        .map(|rid| finished(2_400, rid, &k3, "cancelled"))
        .collect();
    assert!(
        s.accepted_avoid_transitions()
            .contains(&(p1.edge_in.0, p1.edge_out.0)),
        "p1 must remain accepted after undo"
    );
    // After undo, p1 is still accepted and ordinal 2 was tried before undo -> no new search.
    let o = tick(
        &mut s,
        2_500,
        Some(fix_xy(&b, 2_500, 15_000, 0)),
        cancel_events,
    );
    assert!(starts(&o, SearchPriority::AvoidChip).is_empty());

    // 3. Commit carrying accepted_avoid_transitions replaces the set ([p2]): ordinal 1 now triggers!
    let k4 = key(&s);
    s.issue_commit_for_test("replace-1", k4.clone());
    s.route_commit(&RouteCommitRequest {
        req_id: "replace-1".into(),
        expected_route_key: Some(k4),
        bundle: b.clone(),
        accepted_avoid_transitions: Some(vec![p2]),
    })
    .unwrap();
    assert_eq!(
        s.accepted_avoid_transitions(),
        &std::collections::BTreeSet::from([(p2.edge_in.0, p2.edge_out.0)])
    );
    let o = tick(&mut s, 3_000, Some(fix_xy(&b, 3_000, 10_000, 0)), vec![]);
    assert!(!starts(&o, SearchPriority::AvoidChip).is_empty());
    assert_eq!(s.avoid_state().target().unwrap().maneuver_id.ordinal, 1);

    // 4. Commit carrying empty array clears the set completely.
    let k5 = key(&s);
    s.issue_commit_for_test("clear-1", k5.clone());
    s.route_commit(&RouteCommitRequest {
        req_id: "clear-1".into(),
        expected_route_key: Some(k5),
        bundle: b.clone(),
        accepted_avoid_transitions: Some(vec![]),
    })
    .unwrap();
    assert!(s.accepted_avoid_transitions().is_empty());

    // 5. Switching to a different trip_id / graph_version resets the accepted set.
    let k6 = key(&s);
    s.issue_commit_for_test("reseed-1", k6.clone());
    s.route_commit(&RouteCommitRequest {
        req_id: "reseed-1".into(),
        expected_route_key: Some(k6),
        bundle: b,
        accepted_avoid_transitions: Some(vec![p1]),
    })
    .unwrap();
    assert!(!s.accepted_avoid_transitions().is_empty());
    let mut other_trip = key(&s);
    other_trip.trip_id = "trip-other".into();
    s.set_current_route_key(other_trip);
    assert!(s.accepted_avoid_transitions().is_empty());
}

/// 04 §4.3 item 5 / §3.2 (provisional): `E_PANIC` resume does not carry accepted transitions
/// implicitly in Rust; Kotlin re-supplies them via `SessionResume.accepted_avoid_transitions`.
#[test]
fn resume_restores_accepted_avoid_transitions_only_when_resupplied() {
    let (b, p1, _p2) = two_target_route();
    let mut resumed_rk = b.route_key.clone();
    resumed_rk.route_revision = contracts::U64Str(3);

    // Without accepted_avoid_transitions: ordinal 1 triggers avoid chip.
    let mut s_plain = Session::try_new(SessionConfig {
        resume: Some(contracts::route::SessionResume {
            route_bundle: b.clone(),
            route_key: resumed_rk.clone(),
            accepted_avoid_transitions: None,
        }),
        ..config()
    })
    .unwrap();
    assert!(s_plain.accepted_avoid_transitions().is_empty());
    let o = tick(
        &mut s_plain,
        1_000,
        Some(fix_xy(&b, 1_000, 10_000, 0)),
        vec![],
    );
    assert_eq!(starts(&o, SearchPriority::AvoidChip), vec!["r1".to_owned()]);
    assert_eq!(
        s_plain.avoid_state().target().unwrap().maneuver_id.ordinal,
        1
    );

    // With accepted_avoid_transitions: ordinal 1 is skipped and ordinal 2 triggers instead.
    let mut s_resumed = Session::try_new(SessionConfig {
        resume: Some(contracts::route::SessionResume {
            route_bundle: b.clone(),
            route_key: resumed_rk,
            accepted_avoid_transitions: Some(vec![p1]),
        }),
        ..config()
    })
    .unwrap();
    assert!(s_resumed
        .accepted_avoid_transitions()
        .contains(&(p1.edge_in.0, p1.edge_out.0)));
    let o = tick(
        &mut s_resumed,
        1_000,
        Some(fix_xy(&b, 1_000, 10_000, 0)),
        vec![],
    );
    assert_eq!(starts(&o, SearchPriority::AvoidChip), vec!["r1".to_owned()]);
    assert_eq!(
        s_resumed
            .avoid_state()
            .target()
            .unwrap()
            .maneuver_id
            .ordinal,
        2
    );
}

/// 04 §2 / §4.3 (provisional): `AvoidOffer.summary.avoided.{unprotected_right, narrow_m}`
/// reports `base_facts - alt_facts` reductions (confirmed + inferred for `narrow_m`, all
/// avoid-target right-turn counts for `unprotected_right`), without zeroing the non-target
/// axis when the target is right-turn-only or narrow-only.
#[test]
fn avoided_summary_uses_base_minus_alt_diff_for_narrow_m_and_unprotected_right() {
    // Case 1: Right-turn-only target that also reduces narrow_m (confirmed + inferred)
    // and removes 2 avoid-target right turns across the 3 right-turn count buckets.
    {
        let (mut s, _, _) = started(config());
        let k = key(&s);
        tick(&mut s, 1_500, None, vec![finished(1_400, "r1", &k, "ok")]);
        let t = s.avoid_state().target().unwrap();
        assert_eq!(t.kind, drive_core::avoid::AvoidTargetKind::RightTurn);
        let base_eta = t.base_eta_ms;

        let mut base_f = facts(&k.graph_version, base_eta);
        base_f.candidate_id = "c-base".into();
        base_f.counts.right_unprotected = 1;
        base_f.counts.right_signal_unknown_protection = 1;
        base_f.counts.right_signal_unknown = 1;
        base_f.narrow_m.confirmed = 100;
        base_f.narrow_m.inferred = 50;

        let mut alt_f = facts(&k.graph_version, base_eta + 20_000);
        alt_f.counts.right_unprotected = 1;
        alt_f.narrow_m.confirmed = 30;
        alt_f.narrow_m.inferred = 10;

        let AvoidOfferEvalResult::Offered { avoid_offer } =
            s.avoid_offer_eval(&AvoidOfferEvalRequest {
                req_id: "r1".into(),
                now_mono_ms: 1_600,
                alt_facts: alt_f,
                base_facts: base_f,
                max_detour_ratio_permille: None,
            })
        else {
            panic!("expected right-turn offer");
        };
        assert_eq!(avoid_offer.summary.avoided.unprotected_right, 2);
        assert_eq!(avoid_offer.summary.avoided.narrow_m, 110);
    }

    // Case 2: Narrow-only target reducing narrow_m (confirmed + inferred) by 130 m and
    // incidentally reducing 1 avoid-target right turn.
    {
        let mut b = main_line();
        b.legs[0].maneuvers[1].arrow = contracts::horizon::Arrow::Left;
        b.legs[0].maneuvers[1].departure_width_mm =
            serde_json::from_value(json!({"kind": "confirmed", "value": 3_000, "source_ref": "t"}))
                .unwrap();
        let mut s = session_with(&b, config());
        tick(&mut s, 1_000, Some(fix_xy(&b, 1_000, 10_000, 0)), vec![]);
        let k = key(&s);
        tick(&mut s, 1_500, None, vec![finished(1_400, "r1", &k, "ok")]);
        let t = s.avoid_state().target().unwrap();
        assert_eq!(t.kind, drive_core::avoid::AvoidTargetKind::Narrow);
        let base_eta = t.base_eta_ms;

        let mut base_f = facts(&k.graph_version, base_eta);
        base_f.candidate_id = "c-base".into();
        base_f.counts.right_unprotected = 2;
        base_f.narrow_m.confirmed = 120;
        base_f.narrow_m.inferred = 45;

        let mut alt_f = facts(&k.graph_version, base_eta + 15_000);
        alt_f.counts.right_unprotected = 1;
        alt_f.narrow_m.confirmed = 20;
        alt_f.narrow_m.inferred = 15;

        let AvoidOfferEvalResult::Offered { avoid_offer } =
            s.avoid_offer_eval(&AvoidOfferEvalRequest {
                req_id: "r1".into(),
                now_mono_ms: 1_600,
                alt_facts: alt_f,
                base_facts: base_f,
                max_detour_ratio_permille: None,
            })
        else {
            panic!("expected narrow offer");
        };
        assert_eq!(avoid_offer.summary.avoided.unprotected_right, 1);
        assert_eq!(avoid_offer.summary.avoided.narrow_m, 130);
    }
}

/// 03 §3.2 / §5, 07 §1 (provisional): `dc_avoid_offer_eval` accepts optional
/// `max_detour_ratio_permille` (`1000..=1350 | null`). `None` / `null` use policy default
/// 1350; smaller values tighten the detour cap (and combine with L3 `Detour::Tight`).
#[test]
fn avoid_offer_eval_applies_profile_max_detour_ratio_permille() {
    let setup_ready = |tight: bool| {
        let (mut s, _, _) = started(config());
        if tight {
            s.set_active_detour_for_test(contracts::override_types::Detour::Tight, None);
        }
        let k = key(&s);
        tick(&mut s, 1_500, None, vec![finished(1_400, "r1", &k, "ok")]);
        let base_eta = s.avoid_state().target().unwrap().base_eta_ms;
        (s, k.graph_version, base_eta)
    };

    // Policy default (omitted / None = 1350): allows base * 0.35 (≈ 91 s for 260 s base_eta).
    {
        let (mut s, gv, base_eta) = setup_ready(false);
        let cap_1100 = base_eta * 100 / 1_000;
        let r = s.avoid_offer_eval(&AvoidOfferEvalRequest {
            req_id: "r1".into(),
            now_mono_ms: 1_600,
            alt_facts: facts(&gv, base_eta + cap_1100 + 10_000),
            base_facts: base_facts(&gv, base_eta),
            max_detour_ratio_permille: None,
        });
        assert!(matches!(r, AvoidOfferEvalResult::Offered { .. }), "{r:?}");
    }

    // Tightened to 1100 (10%): base + cap_1100 passes, base + cap_1100 + 1 fails OverDetourCap.
    {
        let (mut s, gv, base_eta) = setup_ready(false);
        let cap_1100 = base_eta * 100 / 1_000;
        let r = s.avoid_offer_eval(&AvoidOfferEvalRequest {
            req_id: "r1".into(),
            now_mono_ms: 1_600,
            alt_facts: facts(&gv, base_eta + cap_1100),
            base_facts: base_facts(&gv, base_eta),
            max_detour_ratio_permille: Some(1_100),
        });
        assert!(matches!(r, AvoidOfferEvalResult::Offered { .. }), "{r:?}");
    }
    {
        let (mut s, gv, base_eta) = setup_ready(false);
        let cap_1100 = base_eta * 100 / 1_000;
        let r = s.avoid_offer_eval(&AvoidOfferEvalRequest {
            req_id: "r1".into(),
            now_mono_ms: 1_600,
            alt_facts: facts(&gv, base_eta + cap_1100 + 1),
            base_facts: base_facts(&gv, base_eta),
            max_detour_ratio_permille: Some(1_100),
        });
        assert_eq!(
            r,
            AvoidOfferEvalResult::Declined {
                reason: AvoidDeclineReason::OverDetourCap
            }
        );
    }

    // Boundary 1000 (0% extra detour): equal ETA passes, +1 ms is OverDetourCap.
    {
        let (mut s, gv, base_eta) = setup_ready(false);
        let r = s.avoid_offer_eval(&AvoidOfferEvalRequest {
            req_id: "r1".into(),
            now_mono_ms: 1_600,
            alt_facts: facts(&gv, base_eta),
            base_facts: base_facts(&gv, base_eta),
            max_detour_ratio_permille: Some(1_000),
        });
        assert!(matches!(r, AvoidOfferEvalResult::Offered { .. }), "{r:?}");
    }
    {
        let (mut s, gv, base_eta) = setup_ready(false);
        let r = s.avoid_offer_eval(&AvoidOfferEvalRequest {
            req_id: "r1".into(),
            now_mono_ms: 1_600,
            alt_facts: facts(&gv, base_eta + 1),
            base_facts: base_facts(&gv, base_eta),
            max_detour_ratio_permille: Some(1_000),
        });
        assert_eq!(
            r,
            AvoidOfferEvalResult::Declined {
                reason: AvoidDeclineReason::OverDetourCap
            }
        );
    }

    // Combined with L3 Detour::Tight: 1100 cap is halved (tight_factor 500 permille).
    {
        let (mut s, gv, base_eta) = setup_ready(true);
        let cap_tight = (base_eta * 100 / 1_000) * 500 / 1_000;
        let r = s.avoid_offer_eval(&AvoidOfferEvalRequest {
            req_id: "r1".into(),
            now_mono_ms: 1_600,
            alt_facts: facts(&gv, base_eta + cap_tight),
            base_facts: base_facts(&gv, base_eta),
            max_detour_ratio_permille: Some(1_100),
        });
        assert!(matches!(r, AvoidOfferEvalResult::Offered { .. }), "{r:?}");
    }
    {
        let (mut s, gv, base_eta) = setup_ready(true);
        let cap_tight = (base_eta * 100 / 1_000) * 500 / 1_000;
        let r = s.avoid_offer_eval(&AvoidOfferEvalRequest {
            req_id: "r1".into(),
            now_mono_ms: 1_600,
            alt_facts: facts(&gv, base_eta + cap_tight + 1),
            base_facts: base_facts(&gv, base_eta),
            max_detour_ratio_permille: Some(1_100),
        });
        assert_eq!(
            r,
            AvoidOfferEvalResult::Declined {
                reason: AvoidDeclineReason::OverDetourCap
            }
        );
    }
}
