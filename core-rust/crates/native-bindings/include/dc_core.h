/* dc_core.h — narrow pure Rust core, C ABI v1 (12 functions).
 *
 * Source: docs v1.2 — 02 §2.1 (C ABI v1), ADR-0008 (dc_tick v2, canonical type definitions),
 *         03 §3.1 (search slot / search_finished), 03 §4.2 (dc_validate_override), 04 §2.
 * Keep this header and core-rust/README.md in sync.
 *
 * Ownership: dc_in is owned by the caller and valid until the function returns
 *            (UTF-8 JSON, NOT NUL-terminated).
 *            dc_out is allocated by Rust and MUST be released with dc_buf_free (exactly once).
 *            Every dc_out is {"ok":true,"data":...} | {"ok":false,"error":{"code":..,"msg":..}}
 *            code: E_SCHEMA | E_VERSION | E_STALE | E_REJECTED | E_PANIC | E_INVALID_HANDLE
 *                  | E_FORBIDDEN_WHILE_DRIVING
 *                  (+ E_UNIMPLEMENTED: skeleton-only placeholder, TODO remove before ABI freeze)
 * Threads:   dc_session is NOT thread-safe. Call only from the single NavigationSession actor.
 * Time:      *_mono_ms are SystemClock.elapsedRealtime based. Rust never reads a clock.
 * JSON:      *_mono_ms (MonoMs) and other numbers are JSON numbers. Only Web-reachable u64
 *            ids / revisions (trip_revision, route_revision, OSM/Valhalla edge ids) are decimal
 *            strings. Enum values are snake_case.
 * Panics:    caught at the boundary with catch_unwind and returned as E_PANIC
 *            (requires panic = "unwind"; see core-rust/Cargo.toml).
 */
#pragma once
#include <stdint.h>
#include <stddef.h>
#ifdef __cplusplus
extern "C" {
#endif

typedef struct { const uint8_t* ptr; size_t len; } dc_in;
typedef struct { uint8_t* ptr; size_t len; } dc_out;
typedef struct dc_session dc_session;

/* 1  */ uint32_t dc_abi_version(void);                 /* upper 16 bit = ABI, lower 16 bit = schema */
/* 2  */ void     dc_buf_free(dc_out buf);              /* {NULL,0} is a no-op */
/* 3  */ dc_out   dc_session_new(dc_in config_json, dc_session** out_session); /* on failure *out = NULL.
          * Optional config field `resume: {route_bundle, route_key, accepted_avoid_transitions?}`
          * (04 §3.2 / §4.3 item 5, E_PANIC recovery): loads `route_bundle` directly under
          * `route_key` without incrementing `route_revision` (the only entry that preserves
          * route_revision and skips req_id matching); alignment starts in `uncertain`; P3 spoken
          * history / avoid_tried / held results / plan are not carried over. Optional
          * `accepted_avoid_transitions` (`[{edge_in, edge_out}]`, provisional) lets Kotlin
          * re-supply pre-departure accepted transitions. Invalid resume payload -> E_SCHEMA and *out = NULL. */
/* 4  */ void     dc_session_free(dc_session* s);       /* NULL is safe. Double free is undefined.
                                                         * Called on explicit actor close, never from a GC finalizer. */

/* 5  */ dc_out   dc_plan_candidates(dc_session* s, dc_in req_json);
         /* in : {now_mono_ms, eta_estimate_s?, snapshot: TripPlanSnapshot,
          *       baseline_facts?: CandidateFacts[], user_requested_comparison?: bool,
          *       detour_policy?: DetourPolicyConfig, max_detour_ratio_permille?: 1000..=1350|null}
          *      eta_estimate_s = pre-search ETA estimate (< 1800 -> short; >= 1800 or absent -> long)
          *      budget.deadline_ms (optional relative ms, null rejected) may only shorten the
          *      distance-class comparison budget (3 s / 8 s -> comparison_budget_shortened log;
          *      0 expires immediately with rank{[], budget_expired} and no start).
          *      Stage 1 (baseline_facts absent): queues baseline c1 (explicit_plan, up to 2 engine_alternates
          *      when vias is empty). Stage 2 (baseline_facts present for the active plan_request_id):
          *      evaluates 03 §3.1 additional-search triggers (baseline avoid targets -> through_anchor
          *      max 2 closest to origin; < 2 deduplicated candidates within detour cap -> costing_variant
          *      max 2; user_requested_comparison -> all unissued kinds) in order through_anchor ->
          *      costing_variant, capped at 5 requests / 7 accepted candidates and comparison budget.
          * out: {plan_request_id, distance_class: short|long,
          *       candidates[{candidate_id, label, priority, engine_alternates,
          *                   costing_variant?, avoid?: {edge_in, edge_out}}],
          *       planner_cmds[] (start{..., candidate_id} or rank{all_done|budget_expired}),
          *       next_wake_mono_ms: u64|null, log[]}
          * Same plan_request_id without baseline_facts -> class kept, nothing re-queued; a new one
          * supersedes the current plan (its running search gets cancel). Unknown fields -> E_SCHEMA. */
/* 6  */ dc_out   dc_rank(dc_in rank_req_json);
         /* in : {facts: CandidateFacts[], policy?, profile?,
          *       through_anchor_avoids?: {candidate_id: {edge_in, edge_out}}}
          *      (schema/route-comparison.schema.json; 03 §3.1 / §3.2)
          *      profile: *_penalty_permille (250..=4000, default 1000), max_detour_ratio_permille (1000..=1350 | null),
          *      l3_weights, detour. Integer-only 3-axis scoring (no floats), shared DetourPolicy with
          *      dc_avoid_offer_eval (baseline always kept), discards through_anchor candidates whose
          *      avoided (edge_in, edge_out) transition remains in junctions (target_not_avoided),
          *      L2 * L3 / 1000 per-mille weights (L3 low/normal/high = 500/1000/2000),
          *      right_entry (+90 s replacement) and unknown_width_residential_m (+15 s / 100 m),
          *      tiebreak: score_ms -> eta_ms -> unknown_length_m -> fingerprint (lex).
          * out: RouteComparison {baseline_id, base_eta_ms, ranked[], dropped[]}
          *      display holds raw unweighted 3-axis figures (ETA unmodified). Malformed / out-of-range -> E_SCHEMA. */
/* 7  */ dc_out   dc_validate_override(dc_session* s, dc_in req_json);
         /* req: {code_line, contract: IntentContract, utterance_id (required), utterance_mono_ms, ref_frame_seq, pending_offer_id?}
          *      contract follows schema/intent-contract.schema.json (03 §4.2):
          *      {schema_version: 1, intent_contract_id, route_key (required; mismatch -> STALE_REVISION),
          *       profile: {right_turn_penalty_permille, narrow_road_penalty_permille, merge_penalty_permille (250..=4000),
          *                 max_detour_ratio_permille (1000..=1350 | null)}}; additionalProperties:false on every level.
          *      through_ref and session-owned fields (is_driving / current_l3_weights / current_detour) -> E_SCHEMA.
          * -> {"result":"applied", override_id, override, review_proposal?, route_key, expires_at_mono_ms}
          *  | {"result":"rejected", code: SYNTAX|UNKNOWN_REF|STALE_REVISION|EXPIRED
          *                               |FORBIDDEN_WHILE_DRIVING|NO_EFFECT|NO_PENDING_TARGET}
          *  | {"result":"undone", req_id}       (CXL undo within 5 s or dismiss active confirm/offer, 03 §3.1/§4.2)
          *  | {"result":"bookmarked", poi_id}   (L3 BMK targeting Speaking or <= 60 s Completed/Interrupted POI,
          *                                       05 §6.2; emits save_for_later{poi_id, bmk} on next dc_tick;
          *                                       else REJECTED NO_PENDING_TARGET)
          * Applied OVR requiring a route search queues 1 planner_cmds start{priority: override, fix} on the next
          * dc_tick (priority: reroute > explicit_plan > override > avoid_chip > comparison); jp=last alone records
          * review_proposal without changing the route (03 §4.1/§4.2). */
/* 8  */ dc_out   dc_trip_score(dc_in trip_summary_json);
         /* in : {distance_m, eta_s, motorway_ratio_permille (0..=1000), destination_kind,
          *       outside_daily_area, corridor_history_density, recently_declined_similar, is_driving_reroute,
          *       policy?} (schema/trip-score.schema.json; 02 §2.1 #8, 05 §6.1).
          * out: {score, threshold, show_card, suppressed_by_reroute, breakdown}
          *      Integer-only; threshold default 3 (provisional); is_driving_reroute=true -> show_card=false. */
/* 9  */ dc_out   dc_route_commit(dc_session* s, dc_in route_bundle_json);     /* route body only here */
         /* in : {req_id: string, expected_route_key: RouteKey|null, bundle: RouteBundle,
          *       accepted_avoid_transitions?: [{edge_in: U64Str, edge_out: U64Str}]}
          *      (schema/route-bundle.schema.json; 02 §2.1 #9, 04 §4.3 item 5 provisional)
          *      Optional accepted_avoid_transitions: when present (array, null -> E_SCHEMA),
          *      replaces the trip's pre-departure accepted transitions excluded from avoid-chip
          *      offers (badges stay shown); when omitted, preserves the previous set while
          *      trip_id and graph_version match (persists across reroute/undo; reset on different
          *      trip_id or graph_version).
          *      req_id is required (null or omitted -> E_SCHEMA). Accepted only when it names
          *      either (1) an unsettled commit{req_id, route_key} Rust issued with route_key =
          *      expected_route_key (undo-<req_id> for an undo; loading any route settles them
          *      all, cancel_commit withdraws one), or (2) an ok candidate search of the current
          *      plan while its commit window is open (closed when the next plan starts or after
          *      one candidate commits -> E_STALE; closed once driving, >= drive_start_speed_cm_s
          *      [222 cm/s = 8 km/h] continuously for drive_start_hold_ms [3000 ms], reset by
          *      slow / missing-speed / acc_cm > max_acc_cm fixes -> E_FORBIDDEN_WHILE_DRIVING).
          *      Any other req_id -> E_STALE.
          *      expected_route_key = guard: current route's key, or null for the first route.
          *      Must equal the current route (null = none) -> otherwise E_STALE, nothing replaced.
          *      bundle.route_key.route_revision (and every ManeuverId.route_key) must be "0"
          *      -> otherwise E_SCHEMA. Rust assigns current + 1 (the first route: 1; never reset
          *      when trip_revision advances) and rewrites the bundle's route_keys to it. While a
          *      route is current, bundle trip_id / graph_version must match it, and trip_revision
          *      must match it or (only for a plan candidate whose plan has that trip_revision)
          *      equal current + 1 -> otherwise E_STALE. Nothing is replaced on any error.
          *      bundle = {route_key (new, route_revision "0"), eta_ms, length_cm, legs[{leg_index, along_route_start_cm,
          *      length_cm, chunks[{first_shape_index, origin_e7{lat,lon}, k_lat_q16, k_lon_q16,
          *      points_cm[[dx,dy]], seg_along_cm[], bearing_cdeg[]}], edges[{edge_id, from_pt, to_pt,
          *      length_cm, cum_time_ms, flags}], maneuvers[Maneuver]}],
          *      history_pois?[{poi_id, along_route_cm, versions[{kind: short|summary, content_ref, duration_ms}]}]};
          *      invalid -> E_SCHEMA. Replacing the route replaces history_pois while preserving history_consent,
          *      once-per-trip spoken POIs, and the 5-minute P3 interval (05 §6.2).
          * out: {route_key (with the assigned route_revision), legs, segments, maneuvers}. The next dc_tick returns the new horizon
          *      (uncertain until a fix is aligned on the new route). */
/* 10 */ dc_out   dc_tick(dc_session* s, dc_in tick_json);
         /* dc_tick v2:
          * in : {now_mono_ms, fix?{at_mono_ms, lat_e7, lon_e7, acc_cm, bearing_cdeg?, speed_cm_s?},
          *       // integers only (04 §3.1): lat_e7/lon_e7 = Math.round(deg*1e7), acc_cm in cm,
          *       // bearing_cdeg = Math.round(deg*100) % 36000 (0..35999; 36000 -> E_SCHEMA), speed_cm_s
          *       events:[{at_mono_ms, kind, ...}]   // ascending at_mono_ms
          *   kind: tts_started|tts_done|tts_stopped{token}
          *       | asr_started{utterance_id} | asr_result{utterance_id, text_class: dict|natural, dict_norm?}
          *       | asr_failed{utterance_id}
          *       | override_ready{utterance_id, override_id?, status: ok|timeout|error, confirm_screen_id}
          *       | user_tap{target_id, action: confirm|avoid|undo}
          *             // target_id = AvoidOffer.offer_id | override_id | confirm_screen_id
          *       | thermal{status: none|light|moderate|severe|critical|emergency|shutdown}
          *       | low_memory | inference_down{reason} | inference_up{tier}
          *       | audio_focus_lost | audio_focus_gained | call_state{active}
          *       | search_finished{req_id, route_key, graph_version, outcome: ok|cancelled|error,
          *                         facts_ref?, base_facts_ref?, engine_ms}  // exactly one per search
          *             // base_facts_ref: avoid_chip only, CandidateFacts of the current route from
          *             // the search-start position (built with the alternative; no new search)
          *             // no timeout outcome: Rust detects the watchdog deadline from now_mono_ms
          *             // (-> engine_stuck); an ok returned after cancel is discarded_late,
          *             // after engine_stuck discarded_after_stuck
          *       | engine_reset
          *       | history_consent{on: bool} }      // P3 history commentary consent (default OFF; persists across routes)
          * out: {horizon? (only when frame_seq changed),
          *       voice_cmds[speak{token, priority: p0|p1|p2|p3, template_id, params{name: int | snake_case enum}}
          *                 | speak{token, priority: p3, content_ref}   // content_ref is P3-only (ADR-0008, 05 §6.2)
          *                 | stop{token}],
          *       ui_cmds[show_confirm{confirm_screen_id, override_id, expires_at_mono_ms}
          *              | dismiss{target_id, reason: expired|cancelled|route_changed|superseded}
          *              | save_for_later{poi_id, reason: interrupted|bmk}],
          *       planner_cmds[start{req_id, priority, distance_class: short|long, route_key,
          *                    graph_version, candidate_id?, fix?} | cancel{req_id}
          *                  | rank{plan_request_id, facts_refs[], reason: all_done|budget_expired}
          *                  | commit{req_id, route_key, undo_req_id?} | cancel_commit{req_id}
          *                  | evaluate_offer{req_id, facts_ref, base_facts_ref}],
          *   cancel{req_id} also comes for an avoid_chip search still running 1.5 s after its
          *   start (04 §4.3) or when the current route changes (dc_route_commit / off_route /
          *   rerouting); the slot stays occupied until its search_finished (ok -> discarded_late).
          *   evaluate_offer: an avoid_chip ok (valid, tracking) with both refs -> call
          *   dc_avoid_offer_eval with the CandidateFacts behind them. Without both: no offer.
          *   "経路を確認中" is horizon.status off_route / rerouting (show_checking_route is abolished).
          *   start.fix: for a reroute, the fix that confirmed off-route (Rust aligns the vehicle on
          *   the committed route only; Valhalla searches the road network from that position).
          *   commit: only for a reroute / ad-hoc explicit_plan ok with a valid state (not
          *   cancelled / stuck, route_key current, horizon.status not uncertain / finished); Kotlin calls
          *   dc_route_commit with that search's route body (never for plan candidates). For an
          *   avoid_chip search only after consent: user_tap{target_id: offer_id, action: avoid}
          *   or asr_result{text_class: dict, dict_norm: "はい"} (Rust's dictionary, provisional
          *   values; only while an offer is shown) before the offer's deadline, while tracking, route_key unchanged (04 §4.3, 03 §3.1).
          *   That consent commit carries undo_req_id ("undo-<req_id>", provisional): keep the
          *   route body current until then for 5 s under it. "戻して" (user_tap{offer_id, undo}
          *   or CXL via dc_validate_override → {result: undone, req_id}) within 5 s and before
          *   the divergence point → commit{req_id: undo_req_id, route_key: current}: pass the
          *   held body with route_revision set back to "0". An undo within 5 s that arrives
          *   before the avoid route's dc_route_commit → cancel_commit{req_id} instead (CXL:
          *   undone{req_id}): drop the avoid route body held for req_id; its dc_route_commit is
          *   E_STALE from then on (docs 836a370). Whichever reaches the actor first decides. Refused (NO_EFFECT /
          *   NO_PENDING_TARGET) → one speak{template_id: undo_unavailable}.
          *   rank: once per plan; Kotlin calls dc_rank with the CandidateFacts behind facts_refs
          *   (may be empty). The plan is over: no more start for it, a late search_finished
          *   only frees the slot (discarded_late).
          *       next_wake_mono_ms: u64|null, log[]}
          *   next_wake_mono_ms: earliest time the output may change without new input (includes the
          *   search watchdog deadline). Kotlin calls dc_tick by then; null = tick on each Fix only. */
/* 11 */ dc_out   dc_avoid_offer_eval(dc_session* s, dc_in req_json);
          /* {req_id, now_mono_ms, alt_facts: CandidateFacts, base_facts: CandidateFacts,
          *   max_detour_ratio_permille?: 1000..=1350|null}
          *   Call for planner_cmds evaluate_offer{req_id, facts_ref, base_facts_ref}: alt_facts
          *   behind facts_ref, base_facts behind base_facts_ref (docs 2a8a727, 03 §3.2 / §4.2 / §5).
          *   Optional max_detour_ratio_permille (provisional, L2 profile_weights): tightens the
          *   avoid-chip detour cap (null/omitted = policy default 1350; out-of-range -> E_SCHEMA).
          *   summary.avoided.{unprotected_right, narrow_m} report base_facts - alt_facts reductions
          *   (floored at 0, saturated to u8::MAX / u32::MAX; narrow_m = confirmed + inferred, m).
          *   Another req_id than the waiting avoid/override search -> declined{no_pending_result}.
          * → {result: "offered", avoid_offer: AvoidOffer} (avoid_chip: shown on HorizonEntry from next
          *   dc_tick; dismiss{expired} at deadline)
          * | {result: "override_offered", confirm_screen_id, override_id, alt_route_id, delta_eta_ms,
          *    score_improvement_ms, expires_at_mono_ms} (L3 override: same override weights scored via
          *   dc_rank score_ms, >= 30,000 ms improvement, DetourPolicy, jp edge-pair check; emits
          *   ui_cmds show_confirm on next dc_tick; consent via dict "はい" or user_tap{confirm} ->
          *   commit{req_id, route_key, undo_req_id}; 30 s expiry -> dismiss{expired}; failure or
          *   dc_route_commit past divergence -> voice_cmds speak{template_id: override_no_route})
          * | {result: "declined", reason:
          *   no_pending_result|not_tracking|deadline_passed|graph_mismatch|not_legal_or_complete
          *   |target_edges_unknown|target_not_avoided|not_fewer_hazards|over_detour_cap
          *   |insufficient_improvement}. Result shape provisional. */
/* 12 */ dc_out   dc_exchange_validate(dc_in req_json);
         /* in : exchange-v1 JSON (schema/exchange.schema.json; 06 §4.2):
          *      kind = "intent_preset" | "trip_plan" | "drive_diary", schema_version = 1,
          *      additionalProperties: false on every level. Integer lat_e7/lon_e7, U64Str IDs.
          *      Semantic checks shared with Web Zod: IntentPreset hard_soft keys subset of chips,
          *      weights_permille in 250..=4000, DriveDiary total track points across all segments
          *      <= 20,000, non-null t_offset_s non-decreasing across all segments (same second ok,
          *      null skipped). (16 MB expanded zip limit is enforced by Kotlin/Web before extraction.)
          * out: validated exchange-v1 document (or E_SCHEMA). */

#ifdef __cplusplus
}
#endif
