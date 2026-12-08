//! C ABI v1 through the exported symbols (same code path as a C caller).
use dc_core::abi::*;
use serde_json::Value;
use std::ptr;

fn din(s: &[u8]) -> DcIn {
    DcIn {
        ptr: s.as_ptr(),
        len: s.len(),
    }
}

/// Copy out, free, parse.
unsafe fn take(o: DcOut) -> Value {
    assert!(!o.ptr.is_null());
    let v = serde_json::from_slice(std::slice::from_raw_parts(o.ptr, o.len)).unwrap();
    dc_buf_free(o);
    v
}

#[test]
fn abi_version_word() {
    assert_eq!(dc_abi_version(), 0x0001_0001);
}

fn sample_intent_contract() -> Value {
    serde_json::json!({
        "schema_version": 1,
        "intent_contract_id": "ic-1",
        "route_key": {
            "trip_id": "t1",
            "trip_revision": "1",
            "route_revision": "1",
            "graph_version": "g1"
        },
        "profile": {
            "right_turn_penalty_permille": 1000,
            "narrow_road_penalty_permille": 1000,
            "merge_penalty_permille": 1000,
            "max_detour_ratio_permille": null
        }
    })
}

#[test]
fn session_lifecycle_and_tick() {
    unsafe {
        let mut s = ptr::null_mut();
        let v = take(dc_session_new(din(b"{}"), &mut s));
        assert_eq!(v, serde_json::json!({"ok": true, "data": {}}));
        assert!(!s.is_null());
        // input is NOT NUL-terminated: pass a slice of a larger buffer
        let buf = br#"{"now_mono_ms":42}garbage"#;
        let v = take(dc_tick(
            s,
            DcIn {
                ptr: buf.as_ptr(),
                len: 18,
            },
        ));
        assert_eq!(v["ok"], true, "{v}");
        assert_eq!(v["data"]["planner_cmds"], serde_json::json!([]));
        assert_eq!(v["data"]["next_wake_mono_ms"], Value::Null);
        let syntax_req = serde_json::json!({
            "code_line": "OVR rc=H rc=L",
            "contract": sample_intent_contract(),
            "utterance_id": "u1",
            "utterance_mono_ms": 1,
            "ref_frame_seq": 1
        });
        let v = take(dc_validate_override(
            s,
            din(&serde_json::to_vec(&syntax_req).unwrap()),
        ));
        assert_eq!(
            v["data"],
            serde_json::json!({"result":"rejected","code":"SYNTAX"})
        );
        // utterance_id is required (02 §2.1 / 03 §4.2)
        let no_uid = serde_json::json!({
            "code_line": "YES",
            "contract": sample_intent_contract(),
            "utterance_mono_ms": 1,
            "ref_frame_seq": 1
        });
        let v = take(dc_validate_override(
            s,
            din(&serde_json::to_vec(&no_uid).unwrap()),
        ));
        assert_eq!(v["error"]["code"], "E_SCHEMA", "{v}");
        dc_session_free(s);
    }
}

#[test]
fn session_new_failure_sets_null() {
    unsafe {
        let mut s = ptr::dangling_mut();
        let v = take(dc_session_new(din(br#"{"unknown":1}"#), &mut s));
        assert_eq!(v["error"]["code"], "E_SCHEMA");
        assert!(s.is_null());
        let v = take(dc_session_new(din(b"{}"), ptr::null_mut()));
        assert_eq!(v["error"]["code"], "E_INVALID_HANDLE");
    }
}

#[test]
fn null_handle_and_bad_json() {
    unsafe {
        let v = take(dc_tick(ptr::null_mut(), din(br#"{"now_mono_ms":1}"#)));
        assert_eq!(v["error"]["code"], "E_INVALID_HANDLE");
        let mut s = ptr::null_mut();
        take(dc_session_new(din(b"{}"), &mut s));
        for bad in [
            &b""[..],
            b"{",
            br#"{"now_mono_ms":"1"}"#,
            br#"{"now_mono_ms":1,"events":[{"at_mono_ms":1,"kind":"search_cancelled"}]}"#,
        ] {
            let v = take(dc_tick(s, din(bad)));
            assert_eq!(
                v["error"]["code"],
                "E_SCHEMA",
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
        let v = take(dc_tick(
            s,
            DcIn {
                ptr: ptr::null(),
                len: 0,
            },
        ));
        assert_eq!(v["error"]["code"], "E_SCHEMA");
        dc_session_free(s);
        dc_session_free(ptr::null_mut()); // NULL is safe
        dc_buf_free(DcOut {
            ptr: ptr::null_mut(),
            len: 0,
        }); // no-op
    }
}

#[test]
fn stateless_errors_and_invalid_handles() {
    unsafe {
        assert_eq!(
            take(dc_exchange_validate(din(b"{}")))["error"]["code"],
            "E_SCHEMA"
        );
        assert_eq!(
            take(dc_exchange_validate(din(b"nope")))["error"]["code"],
            "E_SCHEMA"
        );
        assert_eq!(take(dc_rank(din(b"{}")))["error"]["code"], "E_SCHEMA");
        assert_eq!(take(dc_rank(din(b"nope")))["error"]["code"], "E_SCHEMA");
        assert_eq!(take(dc_trip_score(din(b"{}")))["error"]["code"], "E_SCHEMA");
        assert_eq!(
            take(dc_trip_score(din(b"nope")))["error"]["code"],
            "E_SCHEMA"
        );
        assert_eq!(
            take(dc_route_commit(ptr::null_mut(), din(b"{}")))["error"]["code"],
            "E_INVALID_HANDLE"
        );
        assert_eq!(
            take(dc_avoid_offer_eval(ptr::null_mut(), din(b"{}")))["error"]["code"],
            "E_INVALID_HANDLE"
        );
        assert_eq!(
            take(dc_plan_candidates(ptr::null_mut(), din(b"{}")))["error"]["code"],
            "E_INVALID_HANDLE"
        );
    }
}

/// dc_exchange_validate through the C ABI: accepts valid IntentPreset / TripPlan / DriveDiary
/// fixtures and rejects schema-invalid and semantic-invalid payloads with E_SCHEMA.
#[test]
fn exchange_validate_through_c_abi() {
    unsafe {
        for f in [
            "exchange.intent-preset.min.json",
            "exchange.trip-plan.min.json",
            "exchange.drive-diary.min.json",
        ] {
            let raw = std::fs::read(schema_fixture_dir("valid").join(f)).unwrap();
            let v = take(dc_exchange_validate(din(&raw)));
            assert_eq!(v["ok"], true, "{f}: {v}");
            assert_eq!(v["data"]["schema_version"], 1, "{f}: {v}");
        }
        for f in [
            "exchange.unknown-field.json",
            "exchange.weights-out-of-range.json",
            "exchange.name-too-long.json",
            "exchange.chips-over-max.json",
            "exchange.vias-over-max.json",
            "exchange.point-negative-offset.json",
            "exchange.vehicle-entry-id-number.json",
        ] {
            let raw = std::fs::read(schema_fixture_dir("invalid").join(f)).unwrap();
            let v = take(dc_exchange_validate(din(&raw)));
            assert_eq!(v["error"]["code"], "E_SCHEMA", "{f}: {v}");
        }
        // Semantic invalid: hard_soft key not in chips -> E_SCHEMA
        let bad_hs = br#"{"kind":"intent_preset","schema_version":1,"preset_id":"p1","name":"n","chips":["c1"],"hard_soft":{"c2":"hard"},"detour":"standard","weights_permille":{"right_turn":1000,"narrow_road":1000,"merge":1000}}"#;
        assert_eq!(
            take(dc_exchange_validate(din(bad_hs)))["error"]["code"],
            "E_SCHEMA"
        );
        // Semantic invalid: cross-segment timestamp regression -> E_SCHEMA
        let bad_ts = br#"{"kind":"drive_diary","schema_version":1,"trip_id":"t1","started_at_unix_s":100,"track":{"segments":[{"points":[[350000000,1390000000,10]]},{"points":[[350000000,1390000000,9]]}]},"avoided":{"right_unprotected":0,"narrow_m":0,"merges":0},"history":[]}"#;
        assert_eq!(
            take(dc_exchange_validate(din(bad_ts)))["error"]["code"],
            "E_SCHEMA"
        );
    }
}

/// dc_trip_score through the C ABI: scores 05 §6.1 factors, enforces driving-reroute
/// suppression, and rejects out-of-range motorway_ratio_permille with E_SCHEMA.
#[test]
fn trip_score_through_c_abi() {
    unsafe {
        let req =
            std::fs::read(schema_fixture_dir("valid").join("trip-score.request.min.json")).unwrap();
        let v = take(dc_trip_score(din(&req)));
        assert_eq!(v["ok"], true, "{v}");
        assert_eq!(v["data"]["score"], 10);
        assert_eq!(v["data"]["threshold"], 3);
        assert_eq!(v["data"]["show_card"], true);
        assert_eq!(v["data"]["suppressed_by_reroute"], false);

        // Driving reroute suppresses show_card even with high score
        let mut reroute: Value = serde_json::from_slice(&req).unwrap();
        reroute["is_driving_reroute"] = serde_json::json!(true);
        let vr = take(dc_trip_score(din(&serde_json::to_vec(&reroute).unwrap())));
        assert_eq!(vr["ok"], true, "{vr}");
        assert_eq!(vr["data"]["score"], 10);
        assert_eq!(vr["data"]["show_card"], false);
        assert_eq!(vr["data"]["suppressed_by_reroute"], true);

        // Invalid fixture (motorway_ratio_permille = 1001) -> E_SCHEMA
        let bad = std::fs::read(
            schema_fixture_dir("invalid").join("trip-score.request.ratio-over-1000.json"),
        )
        .unwrap();
        assert_eq!(take(dc_trip_score(din(&bad)))["error"]["code"], "E_SCHEMA");
    }
}

/// dc_rank through the C ABI: scores candidates, drops over-detour-cap (keeping baseline),
/// applies L2 * L3 weights, outputs raw unweighted 3-axis display figures, and validates schema.
#[test]
fn rank_through_c_abi() {
    unsafe {
        let req =
            std::fs::read(schema_fixture_dir("valid").join("route-comparison.request.full.json"))
                .unwrap();
        let v = take(dc_rank(din(&req)));
        assert_eq!(v["ok"], true, "{v}");
        assert_eq!(v["data"]["baseline_id"], "c1");
        assert_eq!(v["data"]["base_eta_ms"], 600_000);
        let r0 = &v["data"]["ranked"][0];
        assert_eq!(r0["rank"], 1);
        assert_eq!(r0["is_baseline"], true);
        // Display values are raw and unweighted even though L2*L3 weights are active
        assert_eq!(r0["display"]["eta_ms"], 600_000);
        assert_eq!(r0["display"]["delta_eta_ms"], 0);
        assert_eq!(r0["display"]["right_turns"]["right_entry"], 1);
        assert_eq!(r0["display"]["right_turns"]["right_entry_unknown"], 1);
        assert_eq!(r0["display"]["narrow"]["unknown_width_residential_m"], 200);
        // Out-of-range L2 weight (249 / 4001) and max_detour_ratio_permille (999 / 1351) -> E_SCHEMA
        for fixture in [
            "route-comparison.request.zero-l2-weight.json",
            "route-comparison.request.l2-weight-over-max.json",
            "route-comparison.request.detour-ratio-over-max.json",
            "route-comparison.request.detour-ratio-below-min.json",
        ] {
            let bad = std::fs::read(schema_fixture_dir("invalid").join(fixture)).unwrap();
            assert_eq!(
                take(dc_rank(din(&bad)))["error"]["code"],
                "E_SCHEMA",
                "{fixture}"
            );
        }
    }
}

#[test]
fn same_input_same_bytes() {
    // Determinism: identical input + identical now_mono_ms → identical output bytes.
    unsafe fn run() -> Vec<u8> {
        let mut s = ptr::null_mut();
        take(dc_session_new(din(b"{}"), &mut s));
        let o = dc_tick(s, din(br#"{"now_mono_ms":7,"events":[{"at_mono_ms":5,"kind":"thermal","status":"critical"}]}"#));
        let v = std::slice::from_raw_parts(o.ptr, o.len).to_vec();
        dc_buf_free(o);
        dc_session_free(s);
        v
    }
    unsafe { assert_eq!(run(), run()) };
}

fn schema_fixture_dir(kind: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../schema/fixtures")
        .join(kind)
}

/// Unknown fields (schema `additionalProperties: false`) are rejected with E_SCHEMA at the
/// boundary: TickInput, Fix, every Event kind (including field-less kinds), the
/// dc_validate_override request and the session config.
#[test]
fn unknown_fields_are_e_schema() {
    unsafe {
        let mut s = ptr::null_mut();
        take(dc_session_new(din(b"{}"), &mut s));
        let all: Value = serde_json::from_slice(
            &std::fs::read(schema_fixture_dir("valid").join("tick.input.all-events.json")).unwrap(),
        )
        .unwrap();
        let mut cases: Vec<Value> = vec![
            serde_json::json!({"now_mono_ms": 1, "extra": 1}),
            serde_json::json!({"now_mono_ms": 1, "fix": {"at_mono_ms": 1, "lat_e7": 0, "lon_e7": 0, "acc_cm": 100, "alt": 1}}),
        ];
        for e in all["events"].as_array().unwrap() {
            // sanity: the event alone is accepted
            let ok = serde_json::json!({"now_mono_ms": 1_000_000, "events": [e]});
            let v = take(dc_tick(s, din(&serde_json::to_vec(&ok).unwrap())));
            assert_eq!(v["ok"], true, "{e} {v}");
            let mut bad = e.clone();
            bad["unexpected"] = Value::Bool(true);
            cases.push(serde_json::json!({"now_mono_ms": 1_000_000, "events": [bad]}));
        }
        assert!(cases.len() >= 20);
        for c in cases {
            let v = take(dc_tick(s, din(&serde_json::to_vec(&c).unwrap())));
            assert_eq!(v["error"]["code"], "E_SCHEMA", "{c} -> {v}");
        }
        // duplicate keys in an event are rejected too
        let v = take(dc_tick(
            s,
            din(br#"{"now_mono_ms":1,"events":[{"at_mono_ms":1,"at_mono_ms":2,"kind":"low_memory"}]}"#),
        ));
        assert_eq!(v["error"]["code"], "E_SCHEMA", "{v}");
        let extra_ovr = serde_json::json!({
            "code_line": "YES",
            "contract": sample_intent_contract(),
            "utterance_id": "u1",
            "utterance_mono_ms": 1,
            "ref_frame_seq": 1,
            "raw_text": "x"
        });
        let v = take(dc_validate_override(
            s,
            din(&serde_json::to_vec(&extra_ovr).unwrap()),
        ));
        assert_eq!(v["error"]["code"], "E_SCHEMA", "{v}");
        dc_session_free(s);
        let mut s2 = ptr::null_mut();
        let v = take(dc_session_new(
            din(br#"{"watchdog_short_ms":5000,"extra":1}"#),
            &mut s2,
        ));
        assert_eq!(v["error"]["code"], "E_SCHEMA");
        assert!(s2.is_null());
    }
}

/// schema/fixtures/{valid,invalid}/tick.input.*: dc_tick accepts exactly the valid ones and
/// returns E_SCHEMA for every invalid one (schema and serde agree at the ABI boundary).
#[test]
fn tick_input_fixtures_agree_with_dc_tick() {
    unsafe {
        let mut n = 0;
        for (kind, want_ok) in [("valid", true), ("invalid", false)] {
            let mut files: Vec<_> = std::fs::read_dir(schema_fixture_dir(kind))
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| {
                    p.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("tick.input.")
                })
                .collect();
            files.sort();
            for p in files {
                let mut s = ptr::null_mut();
                take(dc_session_new(din(b"{}"), &mut s));
                let v = take(dc_tick(s, din(&std::fs::read(&p).unwrap())));
                dc_session_free(s);
                if want_ok {
                    assert_eq!(v["ok"], true, "{} {v}", p.display());
                } else {
                    assert_eq!(v["error"]["code"], "E_SCHEMA", "{} {v}", p.display());
                }
                n += 1;
            }
        }
        assert!(n >= 9, "{n}");
    }
}

/// dc_route_commit `{req_id, expected_route_key, bundle}` (02 §2.1 #9): `req_id` is
/// mandatory (`null` / omitted → `E_SCHEMA`). The first route is committed with the `req_id`
/// of an `ok` plan candidate (`expected_route_key: null`), then the next `dc_tick` returns
/// its horizon and a fix aligns it (`tracking`). The bundle carries `route_revision` "0" and
/// Rust assigns current + 1 (first route: 1), returned in `data.route_key` and used by the
/// horizon and every ManeuverId. A replacement needs an unsettled commit Rust issued or an
/// open plan candidate (`E_STALE` otherwise; `E_FORBIDDEN_WHILE_DRIVING` for a plan candidate
/// after driving starts); a non-"0" revision or broken bundle is `E_SCHEMA`; a bundle
/// `trip_id` / `trip_revision` (other than +1 from a plan) / `graph_version` differing from
/// the current route is `E_STALE`.
#[test]
fn route_commit_loads_the_bundle() {
    unsafe {
        let bundle: Value = serde_json::from_slice(
            &std::fs::read(schema_fixture_dir("valid").join("route-bundle.min.json")).unwrap(),
        )
        .unwrap();
        let mut snapshot: Value = serde_json::from_slice(
            &std::fs::read(schema_fixture_dir("valid").join("trip-plan-snapshot.min.json"))
                .unwrap(),
        )
        .unwrap();
        snapshot["trip_id"] = bundle["route_key"]["trip_id"].clone();
        snapshot["trip_revision"] = bundle["route_key"]["trip_revision"].clone();
        snapshot["graph_version"] = bundle["route_key"]["graph_version"].clone();
        snapshot["budget"]["max_requests"] = 1.into();
        assert_eq!(bundle["route_key"]["route_revision"], "0");
        let mut rk = bundle["route_key"].clone();
        rk["route_revision"] = "1".into();
        let mut s = ptr::null_mut();
        take(dc_session_new(din(b"{}"), &mut s));
        // req_id: null is E_SCHEMA even before the first route
        let null_req =
            serde_json::json!({"req_id": null, "expected_route_key": null, "bundle": bundle});
        let v = take(dc_route_commit(
            s,
            din(&serde_json::to_vec(&null_req).unwrap()),
        ));
        assert_eq!(v["error"]["code"], "E_SCHEMA", "{v}");
        // Run plan_candidates -> search_finished(ok) so r1 is a committable plan candidate
        let plan_req = serde_json::json!({"now_mono_ms": 1, "snapshot": snapshot});
        let pv = take(dc_plan_candidates(
            s,
            din(&serde_json::to_vec(&plan_req).unwrap()),
        ));
        assert_eq!(pv["ok"], true, "{pv}");
        let plan_req_id = pv["data"]["planner_cmds"][0]["req_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let plan_rk = pv["data"]["planner_cmds"][0]["route_key"].clone();
        let fin_tick = serde_json::json!({"now_mono_ms": 5, "events": [{
            "at_mono_ms": 5, "kind": "search_finished", "req_id": plan_req_id,
            "route_key": plan_rk, "graph_version": plan_rk["graph_version"],
            "outcome": "ok", "facts_ref": "f-plan-1", "engine_ms": 4
        }]});
        let tv = take(dc_tick(s, din(&serde_json::to_vec(&fin_tick).unwrap())));
        assert_eq!(tv["data"]["planner_cmds"][0]["cmd"], "rank", "{tv}");
        let req = serde_json::json!({
            "req_id": plan_req_id, "expected_route_key": null, "bundle": bundle
        });
        let v = take(dc_route_commit(s, din(&serde_json::to_vec(&req).unwrap())));
        assert_eq!(v["ok"], true, "{v}");
        assert_eq!(v["data"]["route_key"], rk, "Rust assigns rev 1");
        assert_eq!(v["data"]["segments"], 3);
        assert_eq!(v["data"]["maneuvers"], 2);
        // fix on the first segment, 50 m east of the start
        let tick = serde_json::json!({"now_mono_ms": 10, "fix": {"at_mono_ms": 10,
            "lat_e7": 350000000, "lon_e7": 1390005483, "acc_cm": 300}});
        let v = take(dc_tick(s, din(&serde_json::to_vec(&tick).unwrap())));
        let h = &v["data"]["horizon"];
        assert_eq!(h["status"], "tracking", "{v}");
        assert_eq!(h["route_key"], rk);
        assert_eq!(h["upcoming"][0]["maneuver"]["id"]["route_key"], rk);
        assert_eq!(h["upcoming"][0]["maneuver"]["arrow"], "left");
        assert_eq!(h["upcoming"][0]["from_vehicle_m"], 150);
        // again with expected_route_key null: a route is current now → E_STALE
        let v = take(dc_route_commit(s, din(&serde_json::to_vec(&req).unwrap())));
        assert_eq!(v["error"]["code"], "E_STALE", "{v}");
        // a replacement needs a commit Rust issued or an open plan candidate → E_STALE
        let mut unissued = req.clone();
        unissued["expected_route_key"] = rk.clone();
        unissued["req_id"] = "r2".into();
        let v = take(dc_route_commit(
            s,
            din(&serde_json::to_vec(&unissued).unwrap()),
        ));
        assert_eq!(v["error"]["code"], "E_STALE", "{v}");
        // three fixes 1.1 km north confirm off-route → reroute r2; its ok → commit{r2, rk}
        for t in [20, 21, 22] {
            let tick = serde_json::json!({"now_mono_ms": t, "fix": {"at_mono_ms": t,
                "lat_e7": 350100000, "lon_e7": 1390005483, "acc_cm": 300}});
            take(dc_tick(s, din(&serde_json::to_vec(&tick).unwrap())));
        }
        let tick = serde_json::json!({"now_mono_ms": 30, "events": [{"at_mono_ms": 30,
            "kind": "search_finished", "req_id": "r2", "route_key": rk, "graph_version":
            rk["graph_version"], "outcome": "ok", "engine_ms": 5}]});
        let v = take(dc_tick(s, din(&serde_json::to_vec(&tick).unwrap())));
        assert_eq!(
            v["data"]["planner_cmds"],
            serde_json::json!([{"cmd": "commit", "req_id": "r2", "route_key": rk}]),
            "{v}"
        );
        // req_id: a number or null → E_SCHEMA (before the guard)
        for bad_req in [serde_json::json!(1), Value::Null] {
            unissued["req_id"] = bad_req;
            let v = take(dc_route_commit(
                s,
                din(&serde_json::to_vec(&unissued).unwrap()),
            ));
            assert_eq!(v["error"]["code"], "E_SCHEMA", "{v}");
        }
        // right guard, broken body → E_SCHEMA; wrong guard with a broken body → E_STALE
        let mut broken = req.clone();
        broken["expected_route_key"] = rk.clone();
        broken["req_id"] = "r2".into();
        broken["bundle"]["length_cm"] = 1.into();
        let v = take(dc_route_commit(
            s,
            din(&serde_json::to_vec(&broken).unwrap()),
        ));
        assert_eq!(v["error"]["code"], "E_SCHEMA", "{v}");
        broken["expected_route_key"]["route_revision"] = "0".into();
        let v = take(dc_route_commit(
            s,
            din(&serde_json::to_vec(&broken).unwrap()),
        ));
        assert_eq!(v["error"]["code"], "E_STALE", "{v}");
        // right guard, valid body with a revision other than "0" (even current + 1) → E_SCHEMA
        for rev in ["1", "2"] {
            let mut nonzero = req.clone();
            nonzero["expected_route_key"] = rk.clone();
            nonzero["req_id"] = "r2".into();
            nonzero["bundle"]["route_key"]["route_revision"] = rev.into();
            for m in nonzero["bundle"]["legs"][0]["maneuvers"]
                .as_array_mut()
                .unwrap()
            {
                m["id"]["route_key"]["route_revision"] = rev.into();
            }
            let v = take(dc_route_commit(
                s,
                din(&serde_json::to_vec(&nonzero).unwrap()),
            ));
            assert_eq!(v["error"]["code"], "E_SCHEMA", "{rev}: {v}");
        }
        // right guard, bundle trip_id / trip_revision / graph_version differing from the
        // current → E_STALE
        for (field, value) in [
            ("trip_id", "t-other"),
            ("trip_revision", "4"),
            ("graph_version", "jp-2026.12.0"),
        ] {
            let mut other = req.clone();
            other["expected_route_key"] = rk.clone();
            other["req_id"] = "r2".into();
            other["bundle"]["route_key"][field] = value.into();
            for m in other["bundle"]["legs"][0]["maneuvers"]
                .as_array_mut()
                .unwrap()
            {
                m["id"]["route_key"][field] = value.into();
            }
            let v = take(dc_route_commit(
                s,
                din(&serde_json::to_vec(&other).unwrap()),
            ));
            assert_eq!(v["error"]["code"], "E_STALE", "{field}: {v}");
        }
        // unknown field in the request
        let mut extra = req.clone();
        extra["expected_route_key"] = rk.clone();
        extra["req_id"] = "r2".into();
        extra["x"] = 1.into();
        let v = take(dc_route_commit(
            s,
            din(&serde_json::to_vec(&extra).unwrap()),
        ));
        assert_eq!(v["error"]["code"], "E_SCHEMA", "{v}");
        // the valid replacement: rev 2
        let mut next = req.clone();
        next["expected_route_key"] = rk.clone();
        next["req_id"] = "r2".into();
        let v = take(dc_route_commit(s, din(&serde_json::to_vec(&next).unwrap())));
        assert_eq!(v["data"]["route_key"]["route_revision"], "2", "{v}");
        // r2 is settled: the same req_id with the new key → E_STALE
        let rk2 = v["data"]["route_key"].clone();
        next["expected_route_key"] = rk2.clone();
        let v = take(dc_route_commit(s, din(&serde_json::to_vec(&next).unwrap())));
        assert_eq!(v["error"]["code"], "E_STALE", "{v}");
        // Mid-trip replan (trip_revision + 1) closed by driving → E_FORBIDDEN_WHILE_DRIVING
        let mut snap2 = snapshot.clone();
        snap2["plan_request_id"] = "p2".into();
        snap2["trip_revision"] = "4".into();
        let pv2 = take(dc_plan_candidates(
            s,
            din(
                &serde_json::to_vec(&serde_json::json!({"now_mono_ms": 40, "snapshot": snap2}))
                    .unwrap(),
            ),
        ));
        let p2_req = pv2["data"]["planner_cmds"][0]["req_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let p2_rk = pv2["data"]["planner_cmds"][0]["route_key"].clone();
        take(dc_tick(
            s,
            din(&serde_json::to_vec(&serde_json::json!({
                "now_mono_ms": 45,
                "events": [{
                    "at_mono_ms": 45, "kind": "search_finished", "req_id": p2_req,
                    "route_key": p2_rk, "graph_version": p2_rk["graph_version"],
                    "outcome": "ok", "facts_ref": "f-plan-2", "engine_ms": 5
                }]
            }))
            .unwrap()),
        ));
        // Vehicle drives at >= 8 km/h (222 cm/s) continuously for 3.0 s (3000 ms)
        for t in [50u64, 1_550, 3_050] {
            take(dc_tick(
                s,
                din(&serde_json::to_vec(&serde_json::json!({
                    "now_mono_ms": t,
                    "fix": {"at_mono_ms": t, "lat_e7": 350000000, "lon_e7": 1390005483,
                            "acc_cm": 300, "speed_cm_s": 222}
                }))
                .unwrap()),
            ));
        }
        let mut replan_bundle = bundle.clone();
        replan_bundle["route_key"]["trip_revision"] = "4".into();
        for m in replan_bundle["legs"][0]["maneuvers"]
            .as_array_mut()
            .unwrap()
        {
            m["id"]["route_key"]["trip_revision"] = "4".into();
        }
        let driving_commit = serde_json::json!({
            "req_id": p2_req,
            "expected_route_key": rk2,
            "bundle": replan_bundle,
        });
        let v = take(dc_route_commit(
            s,
            din(&serde_json::to_vec(&driving_commit).unwrap()),
        ));
        assert_eq!(v["error"]["code"], "E_FORBIDDEN_WHILE_DRIVING", "{v}");
        dc_session_free(s);
    }
}

/// dc_route_commit re-checks the `commit` route_key (the current route's key at the search
/// start): no / another current route → E_STALE, nothing replaced. Missing or malformed
/// route_key or req_id (including null) → E_SCHEMA.
#[test]
fn route_commit_rechecks_route_key() {
    unsafe {
        let mut s = ptr::null_mut();
        take(dc_session_new(din(b"{}"), &mut s));
        let v = take(dc_route_commit(
            s,
            din(br#"{"req_id":"r1","expected_route_key":{"trip_id":"t","trip_revision":"1","route_revision":"1","graph_version":"g"}}"#),
        ));
        assert_eq!(v["error"]["code"], "E_STALE", "{v}");
        for bad in [
            &br#"{"route_key":null,"bundle":{}}"#[..],
            &b"{}"[..],
            b"{",
            br#"{"req_id":"r1","expected_route_key":{"trip_id":"t"}}"#,
            br#"{"expected_route_key":null,"bundle":{}}"#,
            br#"{"req_id":null,"expected_route_key":null,"bundle":{}}"#,
        ] {
            let v = take(dc_route_commit(s, din(bad)));
            assert_eq!(v["error"]["code"], "E_SCHEMA", "{v}");
        }
        dc_session_free(s);
    }
}

/// dc_plan_candidates(s, {now_mono_ms, eta_estimate_s?, snapshot, baseline_facts?, ...})
/// runs Stage 1 (baseline) and Stage 2 (03 §3.1 additional-search triggers + through_anchor
/// avoid verification in dc_rank) end-to-end through the C ABI.
#[test]
fn plan_candidates_through_the_session() {
    unsafe {
        let snapshot: Value = serde_json::from_slice(
            &std::fs::read(schema_fixture_dir("valid").join("trip-plan-snapshot.min.json"))
                .unwrap(),
        )
        .unwrap();
        let mut s = ptr::null_mut();
        take(dc_session_new(din(b"{}"), &mut s));
        let req =
            serde_json::json!({"now_mono_ms": 100, "eta_estimate_s": 1799, "snapshot": snapshot});
        let v = take(dc_plan_candidates(
            s,
            din(&serde_json::to_vec(&req).unwrap()),
        ));
        assert_eq!(v["ok"], true, "{v}");
        let d = &v["data"];
        assert_eq!(d["plan_request_id"], "p1");
        assert_eq!(d["distance_class"], "short");
        assert_eq!(d["candidates"].as_array().unwrap().len(), 1);
        assert_eq!(d["candidates"][0]["candidate_id"], "c1");
        assert_eq!(d["candidates"][0]["label"], "baseline");
        let cmds = d["planner_cmds"].as_array().unwrap();
        assert_eq!(cmds.len(), 1, "{d}");
        assert_eq!(cmds[0]["cmd"], "start");
        assert_eq!(cmds[0]["candidate_id"], "c1");
        assert_eq!(cmds[0]["distance_class"], "short");
        // short: comparison budget 100 + 3000 before the watchdog 100 + 5000
        assert_eq!(d["next_wake_mono_ms"], 3_100);
        assert!(d["log"].as_array().is_some());
        // c1 returns ok -> waits for Stage-2 baseline_facts decision
        let rk = &cmds[0]["route_key"];
        let t = serde_json::json!({"now_mono_ms": 200, "events": [{"at_mono_ms": 200,
            "kind": "search_finished", "req_id": cmds[0]["req_id"], "route_key": rk,
            "graph_version": "jp-2026.11.0", "outcome": "ok", "facts_ref": "f1", "engine_ms": 100}]});
        let v = take(dc_tick(s, din(&serde_json::to_vec(&t).unwrap())));
        assert_eq!(
            v["data"]["planner_cmds"].as_array().unwrap().len(),
            0,
            "{v}"
        );

        // Stage 2: baseline has 1 avoid target (right_unprotected) and < 2 candidates ->
        // emits c2 (through_anchor with U64Str avoid), c3 (prefer_trunk), c4 (service_penalty)
        // in strict order through_anchor -> costing_variant under max_requests = 5.
        let base_facts = serde_json::json!({
            "candidate_id": "c1", "label": "baseline", "plan_request_id": "p1",
            "graph_version": "jp-2026.11.0", "fingerprint": "fp-base",
            "legal": true, "complete": true, "eta_ms": 600000, "length_m": 5000,
            "counts": {"right_unprotected": 1, "right_signal_unknown_protection": 0,
                "right_signal_unknown": 0, "right_protected": 0, "right_entry": 0, "merges": 0},
            "narrow_m": {"confirmed": 0, "inferred": 0},
            "unknown_width_residential_m": 0, "unknown_length_m": 0,
            "junctions": [{
                "ref": "j1", "edge_in": "100", "edge_out": "200",
                "kind": "right_unprotected",
                "evidence": {"kind": "unknown", "reason": "missing"}
            }],
            "through_anchors": []
        });
        let stage2 = serde_json::json!({
            "now_mono_ms": 200,
            "snapshot": snapshot,
            "baseline_facts": [base_facts]
        });
        let v2 = take(dc_plan_candidates(
            s,
            din(&serde_json::to_vec(&stage2).unwrap()),
        ));
        assert_eq!(v2["ok"], true, "{v2}");
        let cands2 = v2["data"]["candidates"].as_array().unwrap();
        assert_eq!(cands2.len(), 3, "{v2}");
        assert_eq!(cands2[0]["candidate_id"], "c2");
        assert_eq!(cands2[0]["label"], "through_anchor");
        assert_eq!(cands2[0]["avoid"]["edge_in"], "100");
        assert_eq!(cands2[0]["avoid"]["edge_out"], "200");
        assert_eq!(cands2[1]["candidate_id"], "c3");
        assert_eq!(cands2[1]["label"], "costing_variant");
        assert_eq!(cands2[1]["costing_variant"], "prefer_trunk");
        assert_eq!(cands2[2]["candidate_id"], "c4");
        assert_eq!(cands2[2]["label"], "costing_variant");
        assert_eq!(cands2[2]["costing_variant"], "service_penalty");
        assert_eq!(v2["data"]["planner_cmds"][0]["candidate_id"], "c2", "{v2}");

        // Verify dc_rank discards a through_anchor candidate whose avoid transition remains
        let mut bad_ta = base_facts.clone();
        bad_ta["candidate_id"] = "c2".into();
        bad_ta["label"] = "through_anchor".into();
        bad_ta["fingerprint"] = "fp-ta-bad".into();
        bad_ta["eta_ms"] = serde_json::json!(590000);
        let rank_req = serde_json::json!({
            "facts": [base_facts, bad_ta],
            "through_anchor_avoids": {
                "c2": {"edge_in": "100", "edge_out": "200"}
            }
        });
        let rv = take(dc_rank(din(&serde_json::to_vec(&rank_req).unwrap())));
        assert_eq!(rv["ok"], true, "{rv}");
        assert_eq!(rv["data"]["ranked"].as_array().unwrap().len(), 1, "{rv}");
        assert_eq!(rv["data"]["ranked"][0]["candidate_id"], "c1");
        assert_eq!(rv["data"]["dropped"][0]["candidate_id"], "c2");
        assert_eq!(rv["data"]["dropped"][0]["reason"], "target_not_avoided");

        // without an estimate a new plan is long
        let mut snap2 = snapshot.clone();
        snap2["plan_request_id"] = "p2".into();
        let req = serde_json::json!({"now_mono_ms": 300, "snapshot": snap2});
        let v = take(dc_plan_candidates(
            s,
            din(&serde_json::to_vec(&req).unwrap()),
        ));
        assert_eq!(v["data"]["distance_class"], "long", "{v}");
        // schema errors: unknown field, missing snapshot, bad JSON, out-of-range detour ratio
        for bad in [
            serde_json::to_vec(
                &serde_json::json!({"now_mono_ms": 1, "snapshot": snapshot, "extra": 1}),
            )
            .unwrap(),
            serde_json::to_vec(
                &serde_json::json!({"now_mono_ms": 1, "snapshot": snapshot, "max_detour_ratio_permille": 1351}),
            )
            .unwrap(),
            br#"{"now_mono_ms":1}"#.to_vec(),
            b"{".to_vec(),
        ] {
            let v = take(dc_plan_candidates(s, din(&bad)));
            assert_eq!(v["error"]["code"], "E_SCHEMA", "{v}");
        }
        dc_session_free(s);
    }
}

/// Gate 7 case 5 (07 §2.4): Kotlin's `Math.round(359.996 * 100) % 36000` = 0 is accepted;
/// an unwrapped 36000 is E_SCHEMA through dc_tick.
#[test]
fn fix_bearing_range_through_dc_tick() {
    unsafe {
        let mut s = ptr::null_mut();
        take(dc_session_new(din(b"{}"), &mut s));
        for (bearing, ok) in [(0u32, true), (35_999, true), (36_000, false)] {
            let t = serde_json::json!({"now_mono_ms": 1, "fix": {"at_mono_ms": 1,
                "lat_e7": 350000000, "lon_e7": 1390000000, "acc_cm": 300,
                "bearing_cdeg": bearing, "speed_cm_s": 1000}});
            let v = take(dc_tick(s, din(&serde_json::to_vec(&t).unwrap())));
            if ok {
                assert_eq!(v["ok"], true, "{bearing}: {v}");
            } else {
                assert_eq!(v["error"]["code"], "E_SCHEMA", "{bearing}: {v}");
            }
        }
        dc_session_free(s);
    }
}

/// P3 history commentary end-to-end through the C ABI: history_pois + history_consent ->
/// voice_cmds speak{priority: p3, content_ref}, L3 BMK -> bookmarked + ui_cmds save_for_later{bmk}.
#[test]
fn p3_history_and_bmk_through_c_abi() {
    unsafe {
        let mut s = ptr::null_mut();
        take(dc_session_new(
            din(br#"{"p3_corridor_far_cm": 25000, "p3_corridor_near_cm": 5000}"#),
            &mut s,
        ));
        let mut bundle: Value = serde_json::from_slice(
            &std::fs::read(schema_fixture_dir("valid").join("route-bundle.history-pois.json"))
                .unwrap(),
        )
        .unwrap();
        // Give enough ETA so the 11 s short version fits before the turn at 200 m (20_000 cm)
        bundle["eta_ms"] = serde_json::json!(60_000);
        bundle["legs"][0]["edges"][0]["cum_time_ms"] = serde_json::json!(40_000);
        bundle["legs"][0]["edges"][1]["cum_time_ms"] = serde_json::json!(60_000);

        let mut snapshot: Value = serde_json::from_slice(
            &std::fs::read(schema_fixture_dir("valid").join("trip-plan-snapshot.min.json"))
                .unwrap(),
        )
        .unwrap();
        snapshot["trip_id"] = bundle["route_key"]["trip_id"].clone();
        snapshot["trip_revision"] = bundle["route_key"]["trip_revision"].clone();
        snapshot["graph_version"] = bundle["route_key"]["graph_version"].clone();
        let plan_req = serde_json::json!({"now_mono_ms": 100, "snapshot": snapshot});
        let plan_res = take(dc_plan_candidates(
            s,
            din(&serde_json::to_vec(&plan_req).unwrap()),
        ));
        let req_id = plan_res["data"]["planner_cmds"][0]["req_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let plan_rk = plan_res["data"]["planner_cmds"][0]["route_key"].clone();
        let fin = serde_json::json!({
            "now_mono_ms": 200,
            "events": [{
                "at_mono_ms": 200, "kind": "search_finished",
                "req_id": req_id, "route_key": plan_rk,
                "graph_version": "jp-2026.11.0", "outcome": "ok",
                "facts_ref": "f1", "engine_ms": 10
            }]
        });
        take(dc_tick(s, din(&serde_json::to_vec(&fin).unwrap())));

        let commit = serde_json::json!({
            "req_id": req_id,
            "expected_route_key": null,
            "bundle": bundle
        });
        let committed = take(dc_route_commit(
            s,
            din(&serde_json::to_vec(&commit).unwrap()),
        ));
        assert_eq!(committed["ok"], true, "{committed}");

        // Consent ON + fix at origin (0 cm, 250 m before poi-castle at 25_000 cm -> inside [5000, 25000])
        let t1 = serde_json::json!({
            "now_mono_ms": 1_000,
            "fix": {
                "at_mono_ms": 1_000,
                "lat_e7": 350_000_000,
                "lon_e7": 1_390_000_000,
                "acc_cm": 300,
                "bearing_cdeg": 9_000,
                "speed_cm_s": 500
            },
            "events": [{"at_mono_ms": 1_000, "kind": "history_consent", "on": true}]
        });
        let o1 = take(dc_tick(s, din(&serde_json::to_vec(&t1).unwrap())));
        assert_eq!(o1["ok"], true, "{o1}");
        let vc = o1["data"]["voice_cmds"].as_array().unwrap();
        assert_eq!(vc.len(), 1, "{o1}");
        assert_eq!(vc[0]["voice"], "speak");
        assert_eq!(vc[0]["priority"], "p3");
        assert_eq!(vc[0]["content_ref"], "pack:castle:short");
        assert!(vc[0].get("template_id").is_none());

        // L3 BMK while speaking -> bookmarked + next tick emits save_for_later{poi-castle, bmk}
        let bmk_req = serde_json::json!({
            "code_line": "BMK\n",
            "contract": {
                "schema_version": 1,
                "intent_contract_id": "ic-bmk",
                "route_key": committed["data"]["route_key"],
                "profile": {
                    "right_turn_penalty_permille": 1000,
                    "narrow_road_penalty_permille": 1000,
                    "merge_penalty_permille": 1000,
                    "max_detour_ratio_permille": null
                }
            },
            "utterance_id": "u-bmk",
            "utterance_mono_ms": 1_500,
            "ref_frame_seq": o1["data"]["horizon"]["frame_seq"]
        });
        let bmk_res = take(dc_validate_override(
            s,
            din(&serde_json::to_vec(&bmk_req).unwrap()),
        ));
        assert_eq!(bmk_res["ok"], true, "{bmk_res}");
        assert_eq!(bmk_res["data"]["result"], "bookmarked");
        assert_eq!(bmk_res["data"]["poi_id"], "poi-castle");

        let t2 = serde_json::json!({"now_mono_ms": 1_600});
        let o2 = take(dc_tick(s, din(&serde_json::to_vec(&t2).unwrap())));
        assert_eq!(
            o2["data"]["ui_cmds"],
            serde_json::json!([{"ui": "save_for_later", "poi_id": "poi-castle", "reason": "bmk"}])
        );

        dc_session_free(s);
    }
}

/// dc_session_new with optional `resume: {route_bundle, route_key}` (04 §3.2):
/// loads the route preserving route_revision (no req_id check), starts uncertain,
/// transitions to tracking on an on-route fix, and increments route_revision on next commit.
/// Invalid resume returns E_SCHEMA and sets *out_session = NULL.
#[test]
fn session_new_resume_through_c_abi() {
    unsafe {
        let bundle: Value = serde_json::from_slice(
            &std::fs::read(schema_fixture_dir("valid").join("route-bundle.min.json")).unwrap(),
        )
        .unwrap();
        let mut resumed_rk = bundle["route_key"].clone();
        resumed_rk["route_revision"] = "4".into();
        let cfg = serde_json::json!({
            "resume": {
                "route_bundle": bundle,
                "route_key": resumed_rk,
            }
        });
        let mut s = ptr::null_mut();
        let v = take(dc_session_new(
            din(&serde_json::to_vec(&cfg).unwrap()),
            &mut s,
        ));
        assert_eq!(v, serde_json::json!({"ok": true, "data": {}}));
        assert!(!s.is_null());

        // First tick without fix -> uncertain, route_revision preserved as "4"
        let o1 = take(dc_tick(s, din(br#"{"now_mono_ms": 100}"#)));
        assert_eq!(o1["data"]["horizon"]["status"], "uncertain", "{o1}");
        assert_eq!(o1["data"]["horizon"]["route_key"], resumed_rk);
        assert_eq!(
            o1["data"]["horizon"]["upcoming"][0]["maneuver"]["id"]["route_key"],
            resumed_rk
        );

        // On-route fix -> tracking with same route_key ("4")
        let o2 = take(dc_tick(
            s,
            din(br#"{"now_mono_ms": 200, "fix": {"at_mono_ms": 200, "lat_e7": 350000000, "lon_e7": 1390005483, "acc_cm": 300}}"#),
        ));
        assert_eq!(o2["data"]["horizon"]["status"], "tracking", "{o2}");
        assert_eq!(o2["data"]["horizon"]["route_key"], resumed_rk);
        dc_session_free(s);

        // Invalid resume (route_revision "0") -> E_SCHEMA and *out_session = NULL
        let bad_cfg = serde_json::json!({
            "resume": {
                "route_bundle": bundle,
                "route_key": bundle["route_key"],
            }
        });
        let mut s_bad = ptr::dangling_mut();
        let v_bad = take(dc_session_new(
            din(&serde_json::to_vec(&bad_cfg).unwrap()),
            &mut s_bad,
        ));
        assert_eq!(v_bad["error"]["code"], "E_SCHEMA", "{v_bad}");
        assert!(s_bad.is_null());
    }
}

/// P1 TBT voice guidance through C ABI (05 §5.1): `maneuver_now` emits snake_case `arrow`
/// string param and encodes `route_revision` in `token`.
#[test]
fn p1_voice_guidance_through_c_abi() {
    unsafe {
        let bundle: Value = serde_json::from_slice(
            &std::fs::read(schema_fixture_dir("valid").join("route-bundle.min.json")).unwrap(),
        )
        .unwrap();
        let mut resumed_rk = bundle["route_key"].clone();
        resumed_rk["route_revision"] = "5".into();
        let cfg = serde_json::json!({
            "resume": {
                "route_bundle": bundle,
                "route_key": resumed_rk,
            }
        });
        let mut s = ptr::null_mut();
        assert_eq!(
            take(dc_session_new(
                din(&serde_json::to_vec(&cfg).unwrap()),
                &mut s,
            ))["ok"],
            true
        );
        // route-bundle.min.json has a Left turn at 200 m (2000 ms); fix at ~50 m is < 2 s before it,
        // so P1 `maneuver_now` fires immediately with arrow = "left" and route_revision 5 in token!
        let o = take(dc_tick(
            s,
            din(br#"{"now_mono_ms": 200, "fix": {"at_mono_ms": 200, "lat_e7": 350000000, "lon_e7": 1390005483, "acc_cm": 300}}"#),
        ));
        assert_eq!(o["ok"], true, "{o}");
        let vc = o["data"]["voice_cmds"].as_array().unwrap();
        assert_eq!(vc.len(), 1, "{o}");
        assert_eq!(vc[0]["voice"], "speak");
        assert_eq!(vc[0]["priority"], "p1");
        assert_eq!(vc[0]["template_id"], "maneuver_now");
        assert_eq!(vc[0]["params"], serde_json::json!({"arrow": "left"}));
        let tok = vc[0]["token"].as_str().unwrap();
        assert!(
            tok.contains(":5:0:0:now:"),
            "token must carry rev 5 and maneuver id: {tok}"
        );
        dc_session_free(s);
    }
}

/// schema/fixtures/{valid,invalid}/intent-contract.*.json: dc_validate_override accepts
/// every valid IntentContract (matching route -> Applied, differing route -> STALE_REVISION)
/// and rejects every invalid fixture (including `through_ref`, `current_l3_weights`,
/// `current_detour`, `is_driving`, missing `route_key`, out-of-range profile) plus `{}` with
/// `E_SCHEMA`.
#[test]
fn intent_contract_fixtures_agree_with_dc_validate_override() {
    unsafe {
        let mut s = ptr::null_mut();
        let bundle: Value = serde_json::from_slice(
            &std::fs::read(schema_fixture_dir("valid").join("route-bundle.min.json")).unwrap(),
        )
        .unwrap();
        let mut loaded_rk = bundle["route_key"].clone();
        loaded_rk["route_revision"] = "1".into();
        let cfg = serde_json::json!({
            "resume": {
                "route_bundle": bundle,
                "route_key": loaded_rk,
            }
        });
        assert_eq!(
            take(dc_session_new(
                din(&serde_json::to_vec(&cfg).unwrap()),
                &mut s,
            ))["ok"],
            true
        );

        let mut seen_valid = 0;
        let mut seen_invalid = 0;
        for (kind, want_ok) in [("valid", true), ("invalid", false)] {
            let mut files: Vec<_> = std::fs::read_dir(schema_fixture_dir(kind))
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| {
                    p.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("intent-contract.")
                })
                .collect();
            files.sort();
            for p in files {
                let contract: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
                let req = serde_json::json!({
                    "code_line": "OVR rc=H",
                    "contract": contract,
                    "utterance_id": "u-ic",
                    "utterance_mono_ms": 1_000,
                    "ref_frame_seq": 0
                });
                let v = take(dc_validate_override(
                    s,
                    din(&serde_json::to_vec(&req).unwrap()),
                ));
                if want_ok {
                    seen_valid += 1;
                    assert_eq!(v["ok"], true, "{} -> {v}", p.display());
                    // Fixture route_key differs from loaded route-bundle.min -> STALE_REVISION
                    assert_eq!(v["data"]["result"], "rejected", "{} -> {v}", p.display());
                    assert_eq!(
                        v["data"]["code"],
                        "STALE_REVISION",
                        "{} -> {v}",
                        p.display()
                    );
                } else {
                    seen_invalid += 1;
                    assert_eq!(v["ok"], false, "{} -> {v}", p.display());
                    assert_eq!(v["error"]["code"], "E_SCHEMA", "{} -> {v}", p.display());
                }
            }
        }
        assert!(seen_valid >= 3, "{seen_valid}");
        assert!(seen_invalid >= 15, "{seen_invalid}");

        // Matching route_key with valid contract -> Applied, intent_contract_id propagated
        let mut matching = serde_json::from_slice::<Value>(
            &std::fs::read(schema_fixture_dir("valid").join("intent-contract.min.json")).unwrap(),
        )
        .unwrap();
        matching["route_key"] = loaded_rk.clone();
        let ok_req = serde_json::json!({
            "code_line": "OVR rc=H",
            "contract": matching,
            "utterance_id": "u-ok",
            "utterance_mono_ms": 1_000,
            "ref_frame_seq": 0
        });
        let ok_v = take(dc_validate_override(
            s,
            din(&serde_json::to_vec(&ok_req).unwrap()),
        ));
        assert_eq!(ok_v["ok"], true, "{ok_v}");
        assert_eq!(ok_v["data"]["result"], "applied", "{ok_v}");
        assert_eq!(ok_v["data"]["override"]["intent_contract_id"], "ic-1");

        // Empty `{}` contract is no longer accepted -> E_SCHEMA
        let empty_req = serde_json::json!({
            "code_line": "YES",
            "contract": {},
            "utterance_id": "u-empty",
            "utterance_mono_ms": 1_000,
            "ref_frame_seq": 0
        });
        let empty_v = take(dc_validate_override(
            s,
            din(&serde_json::to_vec(&empty_req).unwrap()),
        ));
        assert_eq!(empty_v["error"]["code"], "E_SCHEMA", "{empty_v}");

        dc_session_free(s);
    }
}

/// 03 §3.1 `TripPlanSnapshot.budget.deadline_ms` through C ABI:
/// - shortened (`long` 8000 ms -> 1500 ms) logs `comparison_budget_shortened` and wakes at now + 1500
/// - exact class budget (`short` 3000 ms == 3000 ms) does not shorten or log
/// - `deadline_ms: 0` immediately emits `rank{[], budget_expired}` with no `start`
/// - omitted `deadline_ms` keeps the full distance-class budget
/// - `deadline_ms: null` is rejected with `E_SCHEMA`
#[test]
fn plan_candidates_budget_deadline_ms_through_c_abi() {
    unsafe {
        let base_snap: Value = serde_json::from_slice(
            &std::fs::read(schema_fixture_dir("valid").join("trip-plan-snapshot.no-deadline.json"))
                .unwrap(),
        )
        .unwrap();

        // 1. Shortened (long 8000 -> 1500)
        {
            let mut s = ptr::null_mut();
            take(dc_session_new(din(b"{}"), &mut s));
            let mut snap = base_snap.clone();
            snap["budget"]["deadline_ms"] = serde_json::json!(1_500);
            let req = serde_json::json!({"now_mono_ms": 100, "snapshot": snap});
            let v = take(dc_plan_candidates(
                s,
                din(&serde_json::to_vec(&req).unwrap()),
            ));
            assert_eq!(v["ok"], true, "{v}");
            assert_eq!(v["data"]["distance_class"], "long");
            assert_eq!(v["data"]["next_wake_mono_ms"], 1_600);
            assert!(v["data"]["log"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["what"] == "comparison_budget_shortened"));
            dc_session_free(s);
        }

        // 2. Exact class budget (short 3000 == 3000) -> no shortening log
        {
            let mut s = ptr::null_mut();
            take(dc_session_new(din(b"{}"), &mut s));
            let mut snap = base_snap.clone();
            snap["budget"]["deadline_ms"] = serde_json::json!(3_000);
            let req = serde_json::json!({
                "now_mono_ms": 100,
                "eta_estimate_s": 1_799,
                "snapshot": snap
            });
            let v = take(dc_plan_candidates(
                s,
                din(&serde_json::to_vec(&req).unwrap()),
            ));
            assert_eq!(v["ok"], true, "{v}");
            assert_eq!(v["data"]["next_wake_mono_ms"], 3_100);
            assert!(!v["data"]["log"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["what"] == "comparison_budget_shortened"));
            dc_session_free(s);
        }

        // 3. Expired at start (deadline_ms == 0) -> rank{[], budget_expired}, no start
        {
            let mut s = ptr::null_mut();
            take(dc_session_new(din(b"{}"), &mut s));
            let mut snap = base_snap.clone();
            snap["budget"]["deadline_ms"] = serde_json::json!(0);
            let req = serde_json::json!({"now_mono_ms": 100, "snapshot": snap});
            let v = take(dc_plan_candidates(
                s,
                din(&serde_json::to_vec(&req).unwrap()),
            ));
            assert_eq!(v["ok"], true, "{v}");
            assert_eq!(v["data"]["candidates"].as_array().unwrap().len(), 0);
            let cmds = v["data"]["planner_cmds"].as_array().unwrap();
            assert_eq!(cmds.len(), 1, "{v}");
            assert_eq!(cmds[0]["cmd"], "rank");
            assert_eq!(cmds[0]["reason"], "budget_expired");
            assert_eq!(cmds[0]["facts_refs"].as_array().unwrap().len(), 0);
            assert!(v["data"]["next_wake_mono_ms"].is_null());
            dc_session_free(s);
        }

        // 4. Omitted deadline_ms -> full long 8000 ms budget, no shortening log
        {
            let mut s = ptr::null_mut();
            take(dc_session_new(din(b"{}"), &mut s));
            let req = serde_json::json!({"now_mono_ms": 100, "snapshot": base_snap});
            let v = take(dc_plan_candidates(
                s,
                din(&serde_json::to_vec(&req).unwrap()),
            ));
            assert_eq!(v["ok"], true, "{v}");
            assert_eq!(v["data"]["distance_class"], "long");
            assert_eq!(v["data"]["next_wake_mono_ms"], 8_100);
            assert!(!v["data"]["log"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["what"] == "comparison_budget_shortened"));
            dc_session_free(s);
        }

        // 5. null deadline_ms -> E_SCHEMA
        {
            let mut s = ptr::null_mut();
            take(dc_session_new(din(b"{}"), &mut s));
            let null_snap: Value = serde_json::from_slice(
                &std::fs::read(
                    schema_fixture_dir("invalid").join("trip-plan-snapshot.null-deadline.json"),
                )
                .unwrap(),
            )
            .unwrap();
            let req = serde_json::json!({"now_mono_ms": 100, "snapshot": null_snap});
            let v = take(dc_plan_candidates(
                s,
                din(&serde_json::to_vec(&req).unwrap()),
            ));
            assert_eq!(v["ok"], false, "{v}");
            assert_eq!(v["error"]["code"], "E_SCHEMA", "{v}");
            dc_session_free(s);
        }
    }
}

/// C ABI coverage for the remaining 3 avoid-chip items (04 §4.3 / 03 §5):
/// (1) `dc_route_commit.accepted_avoid_transitions` & `resume.accepted_avoid_transitions` (valid + E_SCHEMA),
/// (2) `dc_avoid_offer_eval` `summary.avoided.{unprotected_right, narrow_m}` = `base_facts - alt_facts`,
/// (3) `dc_avoid_offer_eval.max_detour_ratio_permille` (`1000..=1350 | null`, out-of-range -> E_SCHEMA).
#[test]
fn avoid_chip_remaining_three_items_through_c_abi() {
    unsafe {
        let fx_path = format!(
            "{}/../../tests/fixtures/route/gate7-side-road-20m.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let fx: Value = serde_json::from_slice(&std::fs::read(fx_path).unwrap()).unwrap();
        let bundle = fx["bundle"].clone();
        // Maneuver 1 (right turn at 250_001 cm) lies on edges[6] ("1006") -> edges[7] ("1007").
        let m1_edge_in = bundle["legs"][0]["edges"][6]["edge_id"].clone();
        let m1_edge_out = bundle["legs"][0]["edges"][7]["edge_id"].clone();

        let make_plan_and_ok = |s: *mut dc_core::ops::DcSession| -> (String, Value) {
            let mut snap: Value = serde_json::from_slice(
                &std::fs::read(schema_fixture_dir("valid").join("trip-plan-snapshot.min.json"))
                    .unwrap(),
            )
            .unwrap();
            snap["trip_id"] = bundle["route_key"]["trip_id"].clone();
            snap["trip_revision"] = bundle["route_key"]["trip_revision"].clone();
            snap["graph_version"] = bundle["route_key"]["graph_version"].clone();
            let p = take(dc_plan_candidates(
                s,
                din(&serde_json::to_vec(
                    &serde_json::json!({"now_mono_ms": 100, "snapshot": snap}),
                )
                .unwrap()),
            ));
            let req_id = p["data"]["planner_cmds"][0]["req_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let rk = p["data"]["planner_cmds"][0]["route_key"].clone();
            let fin = serde_json::json!({
                "now_mono_ms": 200,
                "events": [{
                    "at_mono_ms": 200, "kind": "search_finished",
                    "req_id": req_id, "route_key": rk,
                    "graph_version": bundle["route_key"]["graph_version"],
                    "outcome": "ok", "facts_ref": "f1", "engine_ms": 10
                }]
            });
            take(dc_tick(s, din(&serde_json::to_vec(&fin).unwrap())));
            (req_id, rk)
        };

        let ch = &bundle["legs"][0]["chunks"][0];
        let k_lon = ch["k_lon_q16"].as_i64().unwrap();
        let origin_lat = ch["origin_e7"]["lat"].as_i64().unwrap();
        let origin_lon = ch["origin_e7"]["lon"].as_i64().unwrap();
        let fix_100m = |at: u64| {
            serde_json::json!({
                "at_mono_ms": at,
                "lat_e7": origin_lat,
                "lon_e7": origin_lon + (10_000 * 65_536 / k_lon),
                "acc_cm": 500,
                "bearing_cdeg": 9_000,
                "speed_cm_s": 1_500
            })
        };

        // (1a) Invalid accepted_avoid_transitions on dc_route_commit -> E_SCHEMA
        {
            let mut s = ptr::null_mut();
            take(dc_session_new(
                din(br#"{"avoid_chip_lookahead":true,"fix_stale_ms":1000000}"#),
                &mut s,
            ));
            let (req_id, _) = make_plan_and_ok(s);
            for bad_field in [
                serde_json::json!(null),
                serde_json::json!([{"edge_in": 1, "edge_out": "2"}]),
                serde_json::json!([{"edge_in": "1", "edge_out": "2", "extra": 1}]),
            ] {
                let req = serde_json::json!({
                    "req_id": req_id,
                    "expected_route_key": null,
                    "bundle": bundle,
                    "accepted_avoid_transitions": bad_field
                });
                let v = take(dc_route_commit(s, din(&serde_json::to_vec(&req).unwrap())));
                assert_eq!(v["ok"], false, "{v}");
                assert_eq!(v["error"]["code"], "E_SCHEMA", "{v}");
            }

            // Valid accepted_avoid_transitions skips the right turn at ordinal 1.
            let ok_req = serde_json::json!({
                "req_id": req_id,
                "expected_route_key": null,
                "bundle": bundle,
                "accepted_avoid_transitions": [{"edge_in": m1_edge_in, "edge_out": m1_edge_out}]
            });
            let v = take(dc_route_commit(
                s,
                din(&serde_json::to_vec(&ok_req).unwrap()),
            ));
            assert_eq!(v["ok"], true, "{v}");
            let t = take(dc_tick(
                s,
                din(&serde_json::to_vec(&serde_json::json!({
                    "now_mono_ms": 1_000,
                    "fix": fix_100m(1_000),
                    "events": []
                }))
                .unwrap()),
            ));
            assert_eq!(t["ok"], true, "{t}");
            assert!(
                t["data"]["planner_cmds"].as_array().unwrap().is_empty(),
                "accepted transition must suppress avoid_chip start: {t}"
            );
            dc_session_free(s);
        }

        // (1c) resume.accepted_avoid_transitions invalid -> E_SCHEMA; valid -> skips target
        {
            let mut resumed_rk = bundle["route_key"].clone();
            resumed_rk["route_revision"] = serde_json::json!("2");
            let bad_cfg = serde_json::json!({
                "avoid_chip_lookahead": true,
                "resume": {
                    "route_bundle": bundle,
                    "route_key": resumed_rk,
                    "accepted_avoid_transitions": null
                }
            });
            let mut s = ptr::null_mut();
            let v = take(dc_session_new(
                din(&serde_json::to_vec(&bad_cfg).unwrap()),
                &mut s,
            ));
            assert_eq!(v["ok"], false, "{v}");
            assert_eq!(v["error"]["code"], "E_SCHEMA", "{v}");
            assert!(s.is_null());

            let ok_cfg = serde_json::json!({
                "avoid_chip_lookahead": true,
                "fix_stale_ms": 1_000_000,
                "resume": {
                    "route_bundle": bundle,
                    "route_key": resumed_rk,
                    "accepted_avoid_transitions": [{"edge_in": m1_edge_in, "edge_out": m1_edge_out}]
                }
            });
            let v = take(dc_session_new(
                din(&serde_json::to_vec(&ok_cfg).unwrap()),
                &mut s,
            ));
            assert_eq!(v["ok"], true, "{v}");
            let t = take(dc_tick(
                s,
                din(&serde_json::to_vec(&serde_json::json!({
                    "now_mono_ms": 1_000,
                    "fix": fix_100m(1_000),
                    "events": []
                }))
                .unwrap()),
            ));
            assert!(
                t["data"]["planner_cmds"].as_array().unwrap().is_empty(),
                "resumed accepted transition must suppress avoid_chip start: {t}"
            );
            dc_session_free(s);
        }

        // (2) & (3) dc_avoid_offer_eval: avoided.{unprotected_right, narrow_m} diff +
        // max_detour_ratio_permille validation (E_SCHEMA) & tightening & null default.
        let gv = bundle["route_key"]["graph_version"].as_str().unwrap();
        let mk_facts = |cid: &str, eta_ms: u64, ru: u64, nc: u64, ni: u64| {
            serde_json::json!({
                "candidate_id": cid, "label": "through_anchor", "plan_request_id": "drive",
                "graph_version": gv, "fingerprint": cid, "legal": true, "complete": true,
                "eta_ms": eta_ms, "length_m": 4000,
                "counts": {"right_unprotected": ru, "right_signal_unknown_protection": 0,
                           "right_signal_unknown": 0, "right_protected": 0, "right_entry": 0, "merges": 0},
                "narrow_m": {"confirmed": nc, "inferred": ni},
                "unknown_width_residential_m": 0, "unknown_length_m": 0,
                "junctions": [], "through_anchors": []
            })
        };

        let start_ready_session = || -> (*mut dc_core::ops::DcSession, String) {
            let mut s = ptr::null_mut();
            take(dc_session_new(
                din(br#"{"avoid_chip_lookahead":true,"fix_stale_ms":1000000}"#),
                &mut s,
            ));
            let (plan_req_id, _) = make_plan_and_ok(s);
            let committed = take(dc_route_commit(
                s,
                din(&serde_json::to_vec(&serde_json::json!({
                    "req_id": plan_req_id,
                    "expected_route_key": null,
                    "bundle": bundle
                }))
                .unwrap()),
            ));
            assert_eq!(committed["ok"], true, "{committed}");
            let rk = committed["data"]["route_key"].clone();
            let t1 = take(dc_tick(
                s,
                din(&serde_json::to_vec(&serde_json::json!({
                    "now_mono_ms": 1_000,
                    "fix": fix_100m(1_000),
                    "events": []
                }))
                .unwrap()),
            ));
            let avoid_req_id = t1["data"]["planner_cmds"][0]["req_id"]
                .as_str()
                .unwrap()
                .to_owned();
            take(dc_tick(
                s,
                din(&serde_json::to_vec(&serde_json::json!({
                    "now_mono_ms": 1_500,
                    "events": [{
                        "at_mono_ms": 1_400, "kind": "search_finished",
                        "req_id": avoid_req_id, "route_key": rk, "graph_version": gv,
                        "outcome": "ok", "facts_ref": "alt-1", "base_facts_ref": "base-1",
                        "engine_ms": 200
                    }]
                }))
                .unwrap()),
            ));
            (s, avoid_req_id)
        };

        // Invalid max_detour_ratio_permille -> E_SCHEMA (and leaves Ready state intact!)
        {
            let (s, avoid_req_id) = start_ready_session();
            let base = mk_facts("base", 260_000, 3, 100, 50);
            let alt = mk_facts("alt", 280_000, 1, 20, 10);
            for bad in [
                serde_json::json!(999),
                serde_json::json!(1351),
                serde_json::json!(1100.5),
                serde_json::json!("1100"),
            ] {
                let req = serde_json::json!({
                    "req_id": avoid_req_id,
                    "now_mono_ms": 1_600,
                    "alt_facts": alt,
                    "base_facts": base,
                    "max_detour_ratio_permille": bad
                });
                let v = take(dc_avoid_offer_eval(
                    s,
                    din(&serde_json::to_vec(&req).unwrap()),
                ));
                assert_eq!(v["ok"], false, "{bad}: {v}");
                assert_eq!(v["error"]["code"], "E_SCHEMA", "{bad}: {v}");
            }

            // Explicit null uses policy default 1350 -> Offered, with base - alt avoided diff.
            let ok_req = serde_json::json!({
                "req_id": avoid_req_id,
                "now_mono_ms": 1_600,
                "alt_facts": alt,
                "base_facts": base,
                "max_detour_ratio_permille": null
            });
            let v = take(dc_avoid_offer_eval(
                s,
                din(&serde_json::to_vec(&ok_req).unwrap()),
            ));
            assert_eq!(v["ok"], true, "{v}");
            assert_eq!(v["data"]["result"], "offered", "{v}");
            assert_eq!(
                v["data"]["avoid_offer"]["summary"]["avoided"]["unprotected_right"],
                2
            );
            assert_eq!(
                v["data"]["avoid_offer"]["summary"]["avoided"]["narrow_m"],
                120
            );
            dc_session_free(s);
        }

        // Tightened max_detour_ratio_permille (1050 = +5% ≈ +13 s on 260 s base) declines +20 s
        {
            let (s, avoid_req_id) = start_ready_session();
            let base = mk_facts("base", 260_000, 2, 0, 0);
            let alt = mk_facts("alt", 280_000, 0, 0, 0);
            let req = serde_json::json!({
                "req_id": avoid_req_id,
                "now_mono_ms": 1_600,
                "alt_facts": alt,
                "base_facts": base,
                "max_detour_ratio_permille": 1050
            });
            let v = take(dc_avoid_offer_eval(
                s,
                din(&serde_json::to_vec(&req).unwrap()),
            ));
            assert_eq!(v["ok"], true, "{v}");
            assert_eq!(v["data"]["result"], "declined", "{v}");
            assert_eq!(v["data"]["reason"], "over_detour_cap", "{v}");
            dc_session_free(s);
        }
    }
}
