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
        let v = take(dc_validate_override(s, din(br#"{"code_line":"OVR rc=H rc=L","contract":{},"utterance_id":"u1","utterance_mono_ms":1,"ref_frame_seq":1}"#)));
        assert_eq!(
            v["data"],
            serde_json::json!({"result":"rejected","code":"SYNTAX"})
        );
        // utterance_id is required (02 §2.1 / 03 §4.2)
        let v = take(dc_validate_override(
            s,
            din(br#"{"code_line":"YES","contract":{},"utterance_mono_ms":1,"ref_frame_seq":1}"#),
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
fn unimplemented_functions_are_explicit() {
    unsafe {
        for v in [take(dc_rank(din(b"{}"))), take(dc_trip_score(din(b"{}")))] {
            assert_eq!(v["error"]["code"], "E_UNIMPLEMENTED");
        }
        assert_eq!(take(dc_rank(din(b"nope")))["error"]["code"], "E_SCHEMA");
        assert_eq!(
            take(dc_exchange_validate(din(b"{}")))["error"]["code"],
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
        assert!(cases.len() >= 18);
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
        let v = take(dc_validate_override(
            s,
            din(br#"{"code_line":"YES","contract":{},"utterance_id":"u1","utterance_mono_ms":1,"ref_frame_seq":1,"raw_text":"x"}"#),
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

/// dc_plan_candidates(s, {now_mono_ms, eta_estimate_s?, snapshot}) returns the
/// Session::plan_candidates result; the plan's searches continue through dc_tick.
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
        assert_eq!(d["candidates"].as_array().unwrap().len(), 3);
        assert_eq!(d["candidates"][0]["candidate_id"], "c1");
        let cmds = d["planner_cmds"].as_array().unwrap();
        assert_eq!(cmds.len(), 1, "{d}");
        assert_eq!(cmds[0]["cmd"], "start");
        assert_eq!(cmds[0]["candidate_id"], "c1");
        assert_eq!(cmds[0]["distance_class"], "short");
        // short: comparison budget 100 + 3000 before the watchdog 100 + 5000
        assert_eq!(d["next_wake_mono_ms"], 3_100);
        assert!(d["log"].as_array().is_some());
        // c1 returns ok -> the next candidate starts from dc_tick in the same session
        let rk = &cmds[0]["route_key"];
        let t = serde_json::json!({"now_mono_ms": 200, "events": [{"at_mono_ms": 200,
            "kind": "search_finished", "req_id": cmds[0]["req_id"], "route_key": rk,
            "graph_version": "jp-2026.11.0", "outcome": "ok", "facts_ref": "f1", "engine_ms": 100}]});
        let v = take(dc_tick(s, din(&serde_json::to_vec(&t).unwrap())));
        assert_eq!(v["data"]["planner_cmds"][0]["candidate_id"], "c2", "{v}");
        // without an estimate a new plan is long
        let mut snap2 = snapshot.clone();
        snap2["plan_request_id"] = "p2".into();
        let req = serde_json::json!({"now_mono_ms": 300, "snapshot": snap2});
        let v = take(dc_plan_candidates(
            s,
            din(&serde_json::to_vec(&req).unwrap()),
        ));
        assert_eq!(v["data"]["distance_class"], "long", "{v}");
        // schema errors: unknown field, missing snapshot, bad JSON
        for bad in [
            serde_json::to_vec(
                &serde_json::json!({"now_mono_ms": 1, "snapshot": snapshot, "extra": 1}),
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
            "contract": {},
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

/// `dc_exchange_validate` through the C ABI (docs 06 §4.2, PR #22): accepts every valid
/// `schema/fixtures/valid/exchange.*.json` and returns `E_SCHEMA` for every invalid
/// `schema/fixtures/invalid/exchange.*.json` (both schema-invalid and semantic-invalid),
/// plus 20,000 vs 20,001 total points.
#[test]
fn exchange_validate_through_c_abi() {
    unsafe {
        let mut valid_n = 0;
        let mut invalid_n = 0;
        for (kind, want_ok) in [("valid", true), ("invalid", false)] {
            let mut files: Vec<_> = std::fs::read_dir(schema_fixture_dir(kind))
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| {
                    p.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("exchange.")
                })
                .collect();
            files.sort();
            for p in files {
                let bytes = std::fs::read(&p).unwrap();
                let v = take(dc_exchange_validate(din(&bytes)));
                if want_ok {
                    valid_n += 1;
                    assert_eq!(v["ok"], true, "{} -> {v}", p.display());
                    let expected: Value = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(v["data"], expected, "{}", p.display());
                } else {
                    invalid_n += 1;
                    assert_eq!(v["error"]["code"], "E_SCHEMA", "{} -> {v}", p.display());
                }
            }
        }
        assert!(valid_n >= 4, "{valid_n}");
        assert!(invalid_n >= 13, "{invalid_n}");

        // 20,000 points across 2 segments -> ok; 20,001 -> E_SCHEMA
        let make_diary = |n0: usize, n1: usize| {
            let seg0: Vec<Value> = (0..n0)
                .map(|i| serde_json::json!([356_800_000, 1_397_600_000, i]))
                .collect();
            let seg1: Vec<Value> = (n0..n0 + n1)
                .map(|i| serde_json::json!([356_810_000, 1_397_610_000, i]))
                .collect();
            serde_json::to_vec(&serde_json::json!({
                "kind": "drive_diary",
                "schema_version": 1,
                "trip_id": "t-20k",
                "started_at_unix_s": 1_795_660_800u64,
                "track": { "segments": [{ "points": seg0 }, { "points": seg1 }] },
                "avoided": { "right_unprotected": 0, "narrow_m": 0, "merges": 0 },
                "history": []
            }))
            .unwrap()
        };
        let ok_20k = take(dc_exchange_validate(din(&make_diary(10_000, 10_000))));
        assert_eq!(ok_20k["ok"], true, "{ok_20k}");
        let bad_20001 = take(dc_exchange_validate(din(&make_diary(10_000, 10_001))));
        assert_eq!(bad_20001["error"]["code"], "E_SCHEMA", "{bad_20001}");
    }
}

/// `dc_session_new` with `resume: {route_bundle, route_key}` through the C ABI (docs 04 §3.2,
/// PR #23): starts `uncertain`, returns to `tracking` on a matching `Fix` with unchanged
/// `ManeuverId.route_key`, subsequent `dc_route_commit` assigns current + 1, and an invalid
/// `resume` fails with `E_SCHEMA` and sets `*out_session = NULL`.
#[test]
fn session_new_resume_through_c_abi() {
    unsafe {
        let bundle: Value = serde_json::from_slice(
            &std::fs::read(schema_fixture_dir("valid").join("route-bundle.min.json")).unwrap(),
        )
        .unwrap();
        let mut rk7 = bundle["route_key"].clone();
        rk7["route_revision"] = "7".into();

        // Invalid resume (route_revision "0") -> E_SCHEMA and *out_session = NULL.
        let mut bad_s = ptr::dangling_mut();
        let mut bad_rk = rk7.clone();
        bad_rk["route_revision"] = "0".into();
        let bad_cfg = serde_json::json!({"resume": {"route_bundle": bundle, "route_key": bad_rk}});
        let v = take(dc_session_new(
            din(&serde_json::to_vec(&bad_cfg).unwrap()),
            &mut bad_s,
        ));
        assert_eq!(v["error"]["code"], "E_SCHEMA", "{v}");
        assert!(bad_s.is_null());

        // Valid resume at route_revision "7".
        let cfg = serde_json::json!({"resume": {"route_bundle": bundle, "route_key": rk7}});
        let mut s = ptr::null_mut();
        let v = take(dc_session_new(
            din(&serde_json::to_vec(&cfg).unwrap()),
            &mut s,
        ));
        assert_eq!(v, serde_json::json!({"ok": true, "data": {}}));
        assert!(!s.is_null());

        // First tick (no Fix): uncertain, exact route_key & ManeuverId.route_key preserved.
        let o0 = take(dc_tick(s, din(br#"{"now_mono_ms":10}"#)));
        assert_eq!(o0["data"]["horizon"]["status"], "uncertain", "{o0}");
        assert_eq!(o0["data"]["horizon"]["route_key"], rk7);
        assert_eq!(
            o0["data"]["horizon"]["upcoming"][0]["maneuver"]["id"]["route_key"],
            rk7
        );

        // On-route Fix (50 m east of start): transitions to tracking, route_key unchanged.
        let fix_tick = serde_json::json!({
            "now_mono_ms": 20,
            "fix": {"at_mono_ms": 20, "lat_e7": 350000000, "lon_e7": 1390005483, "acc_cm": 300}
        });
        let o1 = take(dc_tick(s, din(&serde_json::to_vec(&fix_tick).unwrap())));
        assert_eq!(o1["data"]["horizon"]["status"], "tracking", "{o1}");
        assert_eq!(o1["data"]["horizon"]["route_key"], rk7);
        assert_eq!(
            o1["data"]["horizon"]["upcoming"][0]["maneuver"]["id"]["route_key"],
            rk7
        );
        assert_eq!(o1["data"]["horizon"]["upcoming"][0]["from_vehicle_m"], 150);

        // 3 off-route fixes -> reroute r1 -> search_finished(ok) -> commit -> dc_route_commit rev 8.
        for t in [30u64, 31, 32] {
            let off = serde_json::json!({
                "now_mono_ms": t,
                "fix": {"at_mono_ms": t, "lat_e7": 350100000, "lon_e7": 1390005483, "acc_cm": 300}
            });
            take(dc_tick(s, din(&serde_json::to_vec(&off).unwrap())));
        }
        let fin = serde_json::json!({
            "now_mono_ms": 40,
            "events": [{
                "at_mono_ms": 40, "kind": "search_finished", "req_id": "r1",
                "route_key": rk7, "graph_version": rk7["graph_version"],
                "outcome": "ok", "engine_ms": 5
            }]
        });
        let o2 = take(dc_tick(s, din(&serde_json::to_vec(&fin).unwrap())));
        assert_eq!(
            o2["data"]["planner_cmds"],
            serde_json::json!([{"cmd": "commit", "req_id": "r1", "route_key": rk7}]),
            "{o2}"
        );
        let commit_req = serde_json::json!({
            "req_id": "r1",
            "expected_route_key": rk7,
            "bundle": bundle
        });
        let committed = take(dc_route_commit(
            s,
            din(&serde_json::to_vec(&commit_req).unwrap()),
        ));
        assert_eq!(committed["ok"], true, "{committed}");
        assert_eq!(committed["data"]["route_key"]["route_revision"], "8");

        dc_session_free(s);
    }
}
