//! Search slot state machine (docs v1.2 03 §3.1, ADR-0008 decision 6).
//!
//! ```text
//! Idle ──start──▶ Running ──cancel──▶ CancelRequested ──search_finished──▶ Idle
//! Running / CancelRequested ──watchdog deadline (now_mono_ms)──▶ EngineStuck
//! EngineStuck ──search_finished──▶ Idle
//! ```
//! - Exactly one terminal `search_finished` per search. The next `start` is never emitted
//!   before it arrives, so at most one search runs at a time *by construction*.
//! - Lower-priority searches are stopped with `cancel` (Kotlin sets the atomic cancel flag);
//!   re-search starts when the native call has returned (= `search_finished`).
//! - `ok` after `cancel` is discarded (`discarded_late`), it only frees the slot.
//! - The watchdog deadline is detected here from `now_mono_ms` and the `start` time; Kotlin
//!   never reports a timeout (there is no `timeout` outcome). On expiry → `engine_stuck`:
//!   the slot stays occupied until the call physically returns; an `ok` returned then is
//!   discarded (`discarded_after_stuck`). `engine_reset` alone never resumes searching.
//! - Distance class (team decision 2026-11-24): `begin_plan` fixes `short | long` from the
//!   pre-search ETA estimate (`< 1800 s` → short; `>= 1800 s` or none → long) for every
//!   candidate search of that plan_request. It selects the comparison budget (short 3 s /
//!   long 8 s from the plan start) and the watchdog limit (short 5 s / long 10 s from each
//!   `start`).
//! - Distance class outside a plan (reroute / avoid chip; team decision 2026-11-25): fixed
//!   when the search *starts* from the valid remaining ETA on the current route
//!   (`set_route_eta`): `< 1800 s` → short; `>= 1800 s`, unknown or invalidated (e.g. by
//!   off-route, `invalidate_route_eta`) → long. The latest plan's class is never inherited.
//!   Only the watchdog limit (5 s / 10 s) applies to these searches; the comparison budget
//!   (3 s / 8 s) is for plans only. The avoid chip's own compute budget (1.5 s) and the
//!   20 s-before-branch deadline are separate (`crate::avoid`, decided by the session; the
//!   budget passing sends `cancel` through `cancel_search`, the slot stays occupied).
//! - Plan queue (team decision 2026-11-25): `begin_plan_with` queues the plan's candidate
//!   searches (baseline `explicit_plan`, the rest `comparison`); they share the single slot
//!   with ad-hoc requests and start one at a time. The plan ends with exactly one
//!   `rank{plan_request_id, facts_refs, reason}` (Kotlin then calls `dc_rank`):
//!   `all_done` once every queued search returned, or `budget_expired` when the comparison
//!   budget passes first. On expiry the queued searches are dropped (never started) and a
//!   running one of the plan gets `cancel`; it keeps the slot until its `search_finished`
//!   (an `ok` then is `discarded_late`). No `start` is emitted for an ended plan.
//! - Commit (team decision 2026-11-25): a `reroute` / ad-hoc `explicit_plan` search that
//!   returns `ok` while still valid (not cancelled / stuck, `route_key` equal to both its
//!   start key and the current route) yields `commit{req_id, route_key}` (the key at the
//!   search start); Kotlin then calls `dc_route_commit` with that search's route body. An
//!   avoid-chip `ok` is never committed here (it goes through `dc_avoid_offer_eval` and
//!   consent). "経路を確認中" is shown through `horizon.status`, not a UiCmd per result.
//!   The commit additionally needs the session to be following the vehicle with
//!   confidence (`CommitGate`: `uncertain` holds the result, `finished` drops it).
//! - Hold while `uncertain` (04 §3, 07 §1): a committable `reroute` / ad-hoc `explicit_plan`
//!   ok that returns while the session is `uncertain` (`CommitGate::Hold`) is not discarded
//!   but held (one at most; a newer committable ok replaces it, `discarded_hold_replaced`).
//!   Once the session may commit again (status `tracking` / `off_route` / `rerouting`),
//!   `release_held` issues its `commit` if its start-time `route_key` is still the current
//!   route (`discarded_stale_route_key` otherwise). After `commit_hold_ms` (10 s provisional,
//!   04 §3 / 07 §1) it is dropped as `discarded_hold_expired`; if the vehicle is still
//!   confirmed off-route, a normal off-route reroute is requested.
//! - `engine_stuck` emits no UiCmd (docs 03 §3.1, `show_checking_route` is abolished): a
//!   stuck reroute keeps `horizon.status = rerouting` (the slot stays occupied); a stuck
//!   avoid-chip search leaves the status unchanged and is only logged, and no new avoid
//!   chip can start until the slot is freed.

use contracts::plan::{AvoidTransition, CandidateLabel, CandidateRequest, CostingVariant};
use contracts::tick::{
    DistanceClass, Fix, LogEvent, PlannerCmd, RankReason, SearchOutcome, SearchPriority, UiCmd,
};
use contracts::{RouteKey, U64Str};
use std::collections::{BTreeMap, VecDeque};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchReq {
    pub req_id: String,
    pub priority: SearchPriority,
    pub route_key: RouteKey,
    pub distance_class: DistanceClass,
    pub started_at_mono_ms: u64,
    /// Set for a candidate search of a plan.
    pub plan_request_id: Option<String>,
    pub candidate_id: Option<String>,
}

/// Time limits per distance class (03 §3.1, 07 §1; provisional initial values).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchLimits {
    /// Native watchdog limit, counted from each `start` (→ `engine_stuck`).
    pub watchdog_short_ms: u64,
    pub watchdog_long_ms: u64,
    /// Comparison budget, counted from the plan start.
    pub comparison_budget_short_ms: u64,
    pub comparison_budget_long_ms: u64,
    /// How long a result returned while `uncertain` is held for a later commit
    /// (04 §3, 07 §1: 10 s provisional).
    pub commit_hold_ms: u64,
}

impl Default for SearchLimits {
    fn default() -> Self {
        Self {
            watchdog_short_ms: 5_000,
            watchdog_long_ms: 10_000,
            comparison_budget_short_ms: 3_000,
            comparison_budget_long_ms: 8_000,
            commit_hold_ms: 10_000,
        }
    }
}

impl SearchLimits {
    pub fn watchdog_ms(&self, c: DistanceClass) -> u64 {
        match c {
            DistanceClass::Short => self.watchdog_short_ms,
            DistanceClass::Long => self.watchdog_long_ms,
        }
    }

    pub fn comparison_budget_ms(&self, c: DistanceClass) -> u64 {
        match c {
            DistanceClass::Short => self.comparison_budget_short_ms,
            DistanceClass::Long => self.comparison_budget_long_ms,
        }
    }
}

/// A candidate search of a plan that returned `ok` (03 §3.1, 02 §2.1 #9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanOkSearch {
    pub req_id: String,
    pub candidate_id: String,
    pub facts_ref: String,
}

/// Whether candidates of the current plan may still be committed via `dc_route_commit`
/// (02 §2.1 #9, 03 §3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanCommitState {
    /// Candidates in `ok_searches` can be committed.
    Open,
    /// A candidate of this plan was already committed (or the plan was superseded).
    Closed,
    /// The vehicle started driving (`>= drive_start_speed_cm_s` = 222 cm/s continuously for
    /// `drive_start_hold_ms` = 3000 ms, 07 §1); committing a candidate of this plan returns
    /// `E_FORBIDDEN_WHILE_DRIVING`.
    ClosedDriving,
}

/// The current plan_request. Its distance class is fixed at `begin_plan` and never
/// re-evaluated for the candidate searches of the same plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub plan_request_id: String,
    pub distance_class: DistanceClass,
    pub started_at_mono_ms: u64,
    /// Effective comparison budget duration in ms for this plan (03 §3.1):
    /// `min(limits.comparison_budget_ms(distance_class), snapshot.budget.deadline_ms)` when
    /// `deadline_ms` is present, otherwise `limits.comparison_budget_ms(distance_class)`.
    pub comparison_budget_ms: u64,
    /// Key every candidate search of the plan is started with.
    pub route_key: Option<RouteKey>,
    /// `TripPlanSnapshot.trip_revision` of this plan (present when started with a route_key).
    pub trip_revision: Option<U64Str>,
    /// Candidate searches not started yet, in request order.
    pub queue: VecDeque<PlanSearch>,
    /// `facts_ref` of each candidate search that returned `ok`, in request order.
    pub facts_refs: Vec<String>,
    /// Candidate searches of this plan that returned `ok`, in request order.
    pub ok_searches: Vec<PlanOkSearch>,
    /// True after Stage 1 started a plan with `max_requests > 1`, until Stage 2
    /// `dc_plan_candidates(baseline_facts: Some(...))` evaluates the 03 §3.1 additional-search
    /// conditions (or the baseline fails / budget expires). While true, baseline returning
    /// `ok` does not emit `rank` yet.
    pub awaiting_additional_decision: bool,
    /// Total candidate requests issued in this plan so far (capped at `max_requests` <= 5).
    pub requests_issued: usize,
    /// Next numeric suffix for `candidate_id` (`"c1"` is baseline, so `2` after Stage 1).
    pub next_candidate_seq: u32,
    /// Accepted candidates returned by the baseline call (baseline + engine_alternates).
    pub baseline_accepted_count: usize,
    /// Accepted non-baseline candidate searches completed in this plan.
    pub additional_ok_count: usize,
    /// `through_anchor` transitions already issued in this plan.
    pub issued_avoids: Vec<AvoidTransition>,
    /// `costing_variant`s already issued in this plan.
    pub issued_variants: Vec<CostingVariant>,
    /// Map of `candidate_id -> AvoidTransition` for every `through_anchor` issued in this plan.
    pub candidate_avoids: BTreeMap<String, AvoidTransition>,
    /// Whether the user requested comparison on Stage 1 (carried into Stage 2).
    pub user_requested_comparison: bool,
    /// Flag 1 ("新しい探索を始めない"): set once `rank` was emitted (or the plan was
    /// superseded): nothing more starts (unless reopened by explicit user comparison while
    /// `commit_state == Open`).
    pub searches_closed: bool,
    /// Flag 2 ("commit を受け付けない"): closed when a new plan starts, when one of this
    /// plan's candidates is committed, or when the vehicle starts moving.
    pub commit_state: PlanCommitState,
}

impl Plan {
    /// Total accepted candidates counted in this plan (baseline + engine_alternates +
    /// completed additional searches), capped at 7 by 03 §3.1.
    pub fn total_accepted_candidates(&self) -> usize {
        self.baseline_accepted_count
            .saturating_add(self.additional_ok_count)
    }
}

/// A queued candidate search of a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanSearch {
    pub candidate_id: String,
    pub priority: SearchPriority,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Slot {
    Idle,
    Running {
        req: SearchReq,
    },
    CancelRequested {
        req: SearchReq,
    },
    /// Watchdog deadline passed while the native call had not returned. The slot stays
    /// occupied until the real `search_finished`. `cancel_sent` avoids duplicate cancels.
    EngineStuck {
        req: SearchReq,
        cancel_sent: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Pending {
    priority: SearchPriority,
    route_key: RouteKey,
    /// Current position for a reroute (`start.fix`).
    fix: Option<Fix>,
}

/// Whether a committable `ok` may be committed now (decided by the session from
/// `horizon.status`, 04 §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitGate {
    /// `tracking` / `off_route` / `rerouting` (or no geometry yet): commit.
    Allowed,
    /// `uncertain`: hold until the status allows a commit again.
    Hold,
    /// `finished`: discard (`discarded_not_tracking`).
    Denied,
}

/// A committable result returned while the session could not commit (04 §3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldResult {
    pub req_id: String,
    pub priority: SearchPriority,
    /// The current route's key when the search started (the `commit` key).
    pub route_key: RouteKey,
    pub held_at_mono_ms: u64,
}

/// Remaining ETA on a route, as last reported. Valid only for that `route_key` and until
/// invalidated.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RouteEta {
    route_key: RouteKey,
    remaining_eta_s: u64,
}

#[derive(Debug, Default)]
pub struct Effects {
    pub planner_cmds: Vec<PlannerCmd>,
    pub ui_cmds: Vec<UiCmd>,
    pub log: Vec<LogEvent>,
    /// Avoid-chip searches that returned a usable `ok` (not committed: the session waits
    /// for `dc_avoid_offer_eval`, 04 §4.3).
    pub avoid_ready: Vec<AvoidReady>,
    /// L3 override searches that returned a usable `ok` (not committed: evaluated through
    /// `evaluate_offer` -> `dc_avoid_offer_eval` -> `show_confirm` -> consent, 03 §4.2).
    pub override_ready: Vec<AvoidReady>,
}

/// A usable avoid-chip `ok` and the refs it came with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvoidReady {
    pub req_id: String,
    pub facts_ref: Option<String>,
    pub base_facts_ref: Option<String>,
}

#[derive(Debug)]
pub struct SearchPlanner {
    slot: Slot,
    pending: Option<Pending>,
    next_req_seq: u64,
    limits: SearchLimits,
    plan: Option<Plan>,
    route_eta: Option<RouteEta>,
    held: Option<HeldResult>,
}

impl SearchPlanner {
    pub fn new(limits: SearchLimits) -> Self {
        Self {
            slot: Slot::Idle,
            pending: None,
            next_req_seq: 1,
            limits,
            plan: None,
            route_eta: None,
            held: None,
        }
    }

    pub fn held(&self) -> Option<&HeldResult> {
        self.held.as_ref()
    }

    /// Last instant (inclusive) the held result may still be committed.
    fn hold_deadline(&self) -> Option<u64> {
        self.held
            .as_ref()
            .map(|h| h.held_at_mono_ms.saturating_add(self.limits.commit_hold_ms))
    }

    fn replace_held(&mut self, at: u64, new: Option<HeldResult>, fx: &mut Effects) {
        if let Some(old) = self.held.take() {
            log(fx, at, "discarded_hold_replaced", Some(&old.req_id), None);
        }
        self.held = new;
    }

    /// Drops a held result (`discarded_hold_<why>`): "戻して" discards pending results
    /// before going back (03 §3.1).
    pub fn discard_held(&mut self, at: u64, why: &str, fx: &mut Effects) {
        if let Some(h) = self.held.take() {
            log(
                fx,
                at,
                &format!("discarded_hold_{why}"),
                Some(&h.req_id),
                None,
            );
        }
    }

    /// Drops a held result once its 10 s hold limit (inclusive) has passed
    /// (`discarded_hold_expired`, 04 §3 / 07 §1). Called before off-route reroute checks so
    /// an expired hold never blocks starting a normal reroute on the same tick.
    pub fn expire_held(&mut self, now: u64, fx: &mut Effects) {
        if let Some(deadline) = self.hold_deadline() {
            if now > deadline {
                let h = self.held.take().expect("deadline implies hold");
                log(fx, now, "discarded_hold_expired", Some(&h.req_id), None);
            }
        }
    }

    /// Called at the end of every tick: drops an expired hold, or issues the held
    /// `commit` once the session may commit again and the route has not changed.
    pub fn release_held(
        &mut self,
        now: u64,
        gate: CommitGate,
        current_route_key: Option<&RouteKey>,
        fx: &mut Effects,
    ) {
        self.expire_held(now, fx);
        if self.held.is_none() {
            return;
        }
        match gate {
            CommitGate::Hold => return,
            CommitGate::Denied => {
                let h = self.held.take().expect("deadline implies hold");
                log(
                    fx,
                    now,
                    "discarded_not_tracking",
                    Some(&h.req_id),
                    Some("from_hold".into()),
                );
                return;
            }
            CommitGate::Allowed => {}
        }
        let h = self.held.take().expect("deadline implies hold");
        if Some(&h.route_key) == current_route_key {
            fx.planner_cmds.push(PlannerCmd::Commit {
                req_id: h.req_id.clone(),
                route_key: h.route_key,
                undo_req_id: None,
            });
            log(
                fx,
                now,
                "commit_issued",
                Some(&h.req_id),
                Some("from_hold".into()),
            );
        } else {
            log(
                fx,
                now,
                "discarded_stale_route_key",
                Some(&h.req_id),
                Some("from_hold".into()),
            );
        }
    }

    pub fn slot(&self) -> &Slot {
        &self.slot
    }

    pub fn plan(&self) -> Option<&Plan> {
        self.plan.as_ref()
    }

    /// Start (or continue) a plan_request and fix its distance class before searching.
    /// Calling again with the same `plan_request_id` keeps the class and start time that
    /// were fixed first (a later ETA estimate never reclassifies the same plan).
    /// Queues no candidate search (used by tests and by callers that request searches
    /// themselves); see `begin_plan_with`.
    pub fn begin_plan(
        &mut self,
        now: u64,
        plan_request_id: &str,
        eta_estimate_s: Option<u64>,
        fx: &mut Effects,
    ) -> DistanceClass {
        self.begin_plan_with(now, plan_request_id, eta_estimate_s, None, Vec::new(), fx)
    }

    /// `begin_plan` plus the plan's candidate searches, queued in order and started one at
    /// a time with `route_key`. Same id as the current plan → nothing changes (no re-queue).
    /// A different id supersedes the current plan: its queue is dropped and its running
    /// search is cancelled (no `rank` for a superseded plan).
    pub fn begin_plan_with(
        &mut self,
        now: u64,
        plan_request_id: &str,
        eta_estimate_s: Option<u64>,
        route_key: Option<RouteKey>,
        searches: Vec<PlanSearch>,
        fx: &mut Effects,
    ) -> DistanceClass {
        self.begin_plan_inner(
            now,
            plan_request_id,
            eta_estimate_s,
            route_key,
            searches,
            None,
            false,
            false,
            fx,
        )
    }

    /// Stage-1 plan start (03 §3.1): fixes `distance_class`, applies optional
    /// `budget.deadline_ms` (shortening only), queues `baseline` (`c1`), and marks
    /// `awaiting_additional_decision` when `max_requests > 1` so baseline completion waits
    /// for Stage-2 `dc_plan_candidates(baseline_facts: Some(...))`.
    #[allow(clippy::too_many_arguments)]
    pub fn begin_plan_stage1(
        &mut self,
        now: u64,
        plan_request_id: &str,
        eta_estimate_s: Option<u64>,
        route_key: RouteKey,
        baseline: PlanSearch,
        max_requests: u32,
        deadline_ms: Option<u64>,
        user_requested_comparison: bool,
        fx: &mut Effects,
    ) -> DistanceClass {
        self.begin_plan_inner(
            now,
            plan_request_id,
            eta_estimate_s,
            Some(route_key),
            vec![baseline],
            deadline_ms,
            max_requests > 1,
            user_requested_comparison,
            fx,
        )
    }

    /// Starts a fresh plan without queuing baseline (used when Stage-2 `baseline_facts` arrive
    /// for a new `plan_request_id` directly), marking baseline (`c1`) as already issued.
    #[allow(clippy::too_many_arguments)]
    pub fn begin_plan_for_additional(
        &mut self,
        now: u64,
        plan_request_id: &str,
        eta_estimate_s: Option<u64>,
        route_key: RouteKey,
        deadline_ms: Option<u64>,
        user_requested_comparison: bool,
        fx: &mut Effects,
    ) -> DistanceClass {
        let dc = self.begin_plan_inner(
            now,
            plan_request_id,
            eta_estimate_s,
            Some(route_key),
            Vec::new(),
            deadline_ms,
            false,
            user_requested_comparison,
            fx,
        );
        if let Some(p) = self.plan.as_mut() {
            if p.plan_request_id == plan_request_id && !p.searches_closed && p.requests_issued == 0
            {
                p.requests_issued = 1;
                p.next_candidate_seq = 2;
            }
        }
        dc
    }

    /// Resolves effective comparison budget = `min(class_budget_ms, deadline_ms)` (03 §3.1).
    /// Logs `comparison_budget_shortened` only when `deadline_ms` strictly shortens the
    /// distance-class budget.
    fn resolve_comparison_budget(
        &self,
        now: u64,
        plan_request_id: &str,
        distance_class: DistanceClass,
        deadline_ms: Option<u64>,
        fx: &mut Effects,
    ) -> u64 {
        let class_budget_ms = self.limits.comparison_budget_ms(distance_class);
        match deadline_ms {
            Some(dl) if dl < class_budget_ms => {
                let detail = format!(
                    "plan_request_id={plan_request_id} class_budget_ms={class_budget_ms} deadline_ms={dl} effective_budget_ms={dl}"
                );
                log(fx, now, "comparison_budget_shortened", None, Some(detail));
                dl
            }
            _ => class_budget_ms,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn begin_plan_inner(
        &mut self,
        now: u64,
        plan_request_id: &str,
        eta_estimate_s: Option<u64>,
        route_key: Option<RouteKey>,
        searches: Vec<PlanSearch>,
        deadline_ms: Option<u64>,
        awaiting_additional_decision: bool,
        user_requested_comparison: bool,
        fx: &mut Effects,
    ) -> DistanceClass {
        if let Some(p) = self.plan.as_mut() {
            if p.plan_request_id == plan_request_id {
                if !p.searches_closed && user_requested_comparison {
                    p.user_requested_comparison = true;
                }
                return p.distance_class;
            }
            if !p.searches_closed {
                let detail = format!("plan_request_id={}", p.plan_request_id);
                log(fx, now, "plan_superseded", None, Some(detail));
                self.end_plan(now, fx);
            }
        }
        let distance_class = DistanceClass::from_eta_estimate_s(eta_estimate_s);
        log(
            fx,
            now,
            "plan_started",
            None,
            Some(format!(
                "plan_request_id={plan_request_id} distance_class={}",
                class_name(distance_class)
            )),
        );
        let comparison_budget_ms =
            self.resolve_comparison_budget(now, plan_request_id, distance_class, deadline_ms, fx);
        let trip_revision = route_key.as_ref().map(|k| k.trip_revision);
        if comparison_budget_ms == 0 {
            self.plan = Some(Plan {
                plan_request_id: plan_request_id.to_owned(),
                distance_class,
                started_at_mono_ms: now,
                comparison_budget_ms: 0,
                route_key,
                trip_revision,
                queue: VecDeque::new(),
                facts_refs: Vec::new(),
                ok_searches: Vec::new(),
                awaiting_additional_decision: false,
                requests_issued: 0,
                next_candidate_seq: 1,
                baseline_accepted_count: 0,
                additional_ok_count: 0,
                issued_avoids: Vec::new(),
                issued_variants: Vec::new(),
                candidate_avoids: BTreeMap::new(),
                user_requested_comparison,
                searches_closed: false,
                commit_state: PlanCommitState::Open,
            });
            let detail = format!("plan_request_id={plan_request_id}");
            log(fx, now, "comparison_budget_expired", None, Some(detail));
            self.rank(now, RankReason::BudgetExpired, fx);
            return distance_class;
        }
        let head = searches.first().map(|s| s.priority);
        let requests_issued = searches.len();
        let next_candidate_seq = u32::try_from(requests_issued)
            .unwrap_or(u32::MAX)
            .saturating_add(1);
        self.plan = Some(Plan {
            plan_request_id: plan_request_id.to_owned(),
            distance_class,
            started_at_mono_ms: now,
            comparison_budget_ms,
            route_key,
            trip_revision,
            queue: searches.into(),
            facts_refs: Vec::new(),
            ok_searches: Vec::new(),
            awaiting_additional_decision,
            requests_issued,
            next_candidate_seq,
            baseline_accepted_count: 0,
            additional_ok_count: 0,
            issued_avoids: Vec::new(),
            issued_variants: Vec::new(),
            candidate_avoids: BTreeMap::new(),
            user_requested_comparison,
            searches_closed: false,
            commit_state: PlanCommitState::Open,
        });
        if let Some(priority) = head {
            self.preempt_or_start(now, priority, fx);
        }
        distance_class
    }

    fn slot_belongs_to_plan(&self, plan_request_id: &str) -> bool {
        match &self.slot {
            Slot::Idle => false,
            Slot::Running { req }
            | Slot::CancelRequested { req }
            | Slot::EngineStuck { req, .. } => {
                req.plan_request_id.as_deref() == Some(plan_request_id)
            }
        }
    }

    /// Stage-2 follow-up on the current plan (03 §3.1): enqueues additional `through_anchor`
    /// and/or `costing_variant` searches decided from baseline facts, or emits `rank{all_done}`
    /// if none are needed and baseline has already finished. Also supports reopening a closed
    /// plan (`commit_state == Open`) when the user explicitly requests comparison ("ほかの道も見る").
    #[allow(clippy::too_many_arguments)]
    pub fn apply_additional_plan_searches(
        &mut self,
        now: u64,
        plan_request_id: &str,
        candidates: Vec<CandidateRequest>,
        accepted_initial_count: usize,
        deadline_ms: Option<u64>,
        user_requested_comparison: bool,
        fx: &mut Effects,
    ) -> Vec<CandidateRequest> {
        let Some(plan_matches) = self
            .plan
            .as_ref()
            .map(|p| p.plan_request_id == plan_request_id)
        else {
            return Vec::new();
        };
        if !plan_matches {
            return Vec::new();
        }

        // If the plan is still active and its comparison budget has already expired, finish
        // immediately with `budget_expired` instead of starting additional searches (03 §3.1).
        if let Some(budget) = self.comparison_deadline() {
            if now >= budget {
                let detail = format!("plan_request_id={plan_request_id}");
                log(fx, now, "comparison_budget_expired", None, Some(detail));
                self.rank(now, RankReason::BudgetExpired, fx);
                return Vec::new();
            }
        }

        let (was_closed, can_reopen, dc) = {
            let p = self.plan.as_ref().expect("checked");
            (
                p.searches_closed,
                p.searches_closed
                    && p.commit_state == PlanCommitState::Open
                    && user_requested_comparison,
                p.distance_class,
            )
        };
        if was_closed && !can_reopen {
            return Vec::new();
        }
        if can_reopen && candidates.is_empty() {
            return Vec::new();
        }

        let reopened_budget_ms = if can_reopen {
            let budget_ms =
                self.resolve_comparison_budget(now, plan_request_id, dc, deadline_ms, fx);
            if budget_ms == 0 {
                let plan = self.plan.as_mut().expect("checked");
                plan.searches_closed = false;
                plan.started_at_mono_ms = now;
                plan.comparison_budget_ms = 0;
                let detail = format!("plan_request_id={plan_request_id}");
                log(fx, now, "comparison_budget_expired", None, Some(detail));
                self.rank(now, RankReason::BudgetExpired, fx);
                return Vec::new();
            }
            Some(budget_ms)
        } else {
            None
        };

        let mut ta_count = 0usize;
        let mut cv_count = 0usize;
        {
            let plan = self.plan.as_mut().expect("checked");
            if let Some(budget_ms) = reopened_budget_ms {
                plan.searches_closed = false;
                plan.started_at_mono_ms = now;
                plan.comparison_budget_ms = budget_ms;
            }
            plan.awaiting_additional_decision = false;
            plan.baseline_accepted_count = plan.baseline_accepted_count.max(accepted_initial_count);
            plan.user_requested_comparison |= user_requested_comparison;

            for c in &candidates {
                plan.requests_issued = plan.requests_issued.saturating_add(1);
                plan.next_candidate_seq = plan.next_candidate_seq.saturating_add(1);
                match c.label {
                    CandidateLabel::ThroughAnchor => ta_count += 1,
                    CandidateLabel::CostingVariant => cv_count += 1,
                    CandidateLabel::Baseline => {}
                }
                if let Some(avoid) = c.avoid {
                    if !plan.issued_avoids.contains(&avoid) {
                        plan.issued_avoids.push(avoid);
                    }
                    plan.candidate_avoids.insert(c.candidate_id.clone(), avoid);
                }
                if let Some(variant) = c.costing_variant {
                    if !plan.issued_variants.contains(&variant) {
                        plan.issued_variants.push(variant);
                    }
                }
                plan.queue.push_back(PlanSearch {
                    candidate_id: c.candidate_id.clone(),
                    priority: c.priority,
                });
            }
        }

        let detail = format!(
            "plan_request_id={plan_request_id} through_anchor={ta_count} costing_variant={cv_count}"
        );
        log(
            fx,
            now,
            if can_reopen {
                "plan_comparison_reopened"
            } else {
                "plan_additional_decided"
            },
            None,
            Some(detail),
        );

        let head = self
            .plan
            .as_ref()
            .and_then(|p| p.queue.front())
            .map(|s| s.priority);
        match head {
            Some(priority) => self.preempt_or_start(now, priority, fx),
            None => {
                if !self.slot_belongs_to_plan(plan_request_id) {
                    self.rank(now, RankReason::AllDone, fx);
                }
            }
        }
        candidates
    }

    /// Closes the plan's search phase ("新しい探索を始めない"): drops queued searches and
    /// cancels a running one. Does not close `commit_state` so ranked candidates can still be
    /// committed.
    fn end_plan(&mut self, now: u64, fx: &mut Effects) {
        let Some(plan) = self.plan.as_mut() else {
            return;
        };
        plan.searches_closed = true;
        plan.awaiting_additional_decision = false;
        for s in plan.queue.drain(..) {
            log(
                fx,
                now,
                "plan_search_dropped",
                None,
                Some(format!("candidate_id={}", s.candidate_id)),
            );
        }
        let id = plan.plan_request_id.clone();
        let of_plan = |r: &SearchReq| r.plan_request_id.as_deref() == Some(id.as_str());
        match &self.slot {
            Slot::Running { req } if of_plan(req) => {
                let req = req.clone();
                Self::send_cancel(now, &req, fx);
                self.slot = Slot::CancelRequested { req };
            }
            Slot::EngineStuck {
                req,
                cancel_sent: false,
            } if of_plan(req) => {
                let req = req.clone();
                Self::send_cancel(now, &req, fx);
                self.slot = Slot::EngineStuck {
                    req,
                    cancel_sent: true,
                };
            }
            _ => {}
        }
    }

    /// Closes the current plan's commit window after one of its candidates was committed.
    pub fn close_plan_commit_committed(&mut self) {
        if let Some(p) = self.plan.as_mut() {
            if p.commit_state == PlanCommitState::Open {
                p.commit_state = PlanCommitState::Closed;
            }
        }
    }

    /// Closes the current plan's commit window because the vehicle started moving
    /// (`E_FORBIDDEN_WHILE_DRIVING` on any later plan-candidate commit).
    pub fn close_plan_commit_driving(&mut self) {
        if let Some(p) = self.plan.as_mut() {
            if p.commit_state == PlanCommitState::Open {
                p.commit_state = PlanCommitState::ClosedDriving;
            }
        }
    }

    /// Test hook: records an `ok` plan candidate on the current plan (creating a ranked
    /// test plan if none exists), without advancing `next_req_seq`.
    #[doc(hidden)]
    pub fn record_plan_ok_for_test(&mut self, req_id: &str, route_key: RouteKey) {
        let entry = PlanOkSearch {
            req_id: req_id.to_owned(),
            candidate_id: "c1".into(),
            facts_ref: format!("facts-{req_id}"),
        };
        if let Some(p) = self.plan.as_mut() {
            p.route_key.get_or_insert_with(|| route_key.clone());
            p.trip_revision.get_or_insert(route_key.trip_revision);
            p.ok_searches.push(entry);
            p.commit_state = PlanCommitState::Open;
        } else {
            self.plan = Some(Plan {
                plan_request_id: format!("test-plan-{req_id}"),
                distance_class: DistanceClass::Long,
                started_at_mono_ms: 0,
                comparison_budget_ms: self.limits.comparison_budget_ms(DistanceClass::Long),
                trip_revision: Some(route_key.trip_revision),
                route_key: Some(route_key),
                queue: VecDeque::new(),
                facts_refs: vec![entry.facts_ref.clone()],
                ok_searches: vec![entry],
                awaiting_additional_decision: false,
                requests_issued: 1,
                next_candidate_seq: 2,
                baseline_accepted_count: 1,
                additional_ok_count: 0,
                issued_avoids: Vec::new(),
                issued_variants: Vec::new(),
                candidate_avoids: BTreeMap::new(),
                user_requested_comparison: false,
                searches_closed: true,
                commit_state: PlanCommitState::Open,
            });
        }
    }

    /// Emits the plan's single `rank` and closes its search phase (commit window stays open).
    fn rank(&mut self, now: u64, reason: RankReason, fx: &mut Effects) {
        let Some(plan) = self.plan.as_ref().filter(|p| !p.searches_closed) else {
            return;
        };
        fx.planner_cmds.push(PlannerCmd::Rank {
            plan_request_id: plan.plan_request_id.clone(),
            facts_refs: plan.facts_refs.clone(),
            reason,
        });
        let detail = format!(
            "plan_request_id={} reason={reason:?} facts={}",
            plan.plan_request_id,
            plan.facts_refs.len()
        );
        log(fx, now, "plan_ranked", None, Some(detail));
        self.end_plan(now, fx);
    }

    fn active_plan(&self, plan_request_id: &str) -> bool {
        self.plan
            .as_ref()
            .is_some_and(|p| !p.searches_closed && p.plan_request_id == plan_request_id)
    }

    /// Comparison budget deadline of the current plan (None once searches closed / no plan).
    pub fn comparison_deadline(&self) -> Option<u64> {
        self.plan
            .as_ref()
            .filter(|p| !p.searches_closed)
            .map(|p| p.started_at_mono_ms.saturating_add(p.comparison_budget_ms))
    }

    /// Records the remaining ETA on `route_key` (the current route). Used for the distance
    /// class of searches outside a plan when they start.
    pub fn set_route_eta(&mut self, route_key: RouteKey, remaining_eta_s: u64) {
        self.route_eta = Some(RouteEta {
            route_key,
            remaining_eta_s,
        });
    }

    /// The remaining ETA is no longer valid (off-route etc.): searches outside a plan
    /// started from now on are `long` until a new ETA is set.
    pub fn invalidate_route_eta(&mut self) {
        self.route_eta = None;
    }

    /// Distance class of a search outside a plan on `route_key`, decided at its start:
    /// the valid remaining ETA on that route `< 1800 s` → short, otherwise long.
    pub fn adhoc_distance_class(&self, route_key: &RouteKey) -> DistanceClass {
        let eta = self
            .route_eta
            .as_ref()
            .filter(|e| e.route_key == *route_key)
            .map(|e| e.remaining_eta_s);
        DistanceClass::from_eta_estimate_s(eta)
    }

    /// Enqueue a search request into the single priority queue. `fix` is the current
    /// position handed to a reroute (`start.fix`).
    pub fn request(
        &mut self,
        now: u64,
        priority: SearchPriority,
        route_key: RouteKey,
        fix: Option<Fix>,
        fx: &mut Effects,
    ) {
        self.keep_higher(Pending {
            priority,
            route_key,
            fix,
        });
        self.preempt_or_start(now, priority, fx);
    }

    /// A search of `priority` is waiting: start it if the slot is free, or cancel a
    /// lower-priority running search (it keeps the slot until its `search_finished`).
    fn preempt_or_start(&mut self, now: u64, priority: SearchPriority, fx: &mut Effects) {
        match &self.slot {
            Slot::Idle => self.start_next(now, fx),
            Slot::Running { req } if req.priority < priority => {
                let req = req.clone();
                Self::send_cancel(now, &req, fx);
                self.slot = Slot::CancelRequested { req };
            }
            Slot::EngineStuck {
                req,
                cancel_sent: false,
            } if req.priority < priority => {
                let req = req.clone();
                Self::send_cancel(now, &req, fx);
                self.slot = Slot::EngineStuck {
                    req,
                    cancel_sent: true,
                };
            }
            _ => {}
        }
    }

    /// Cancels search `req_id` if it occupies the slot and no cancel was sent yet (the slot
    /// stays occupied until its `search_finished`). Returns whether a cancel went out.
    pub fn cancel_search(&mut self, now: u64, req_id: &str, fx: &mut Effects) -> bool {
        match &self.slot {
            Slot::Running { req } if req.req_id == req_id => {
                let req = req.clone();
                Self::send_cancel(now, &req, fx);
                self.slot = Slot::CancelRequested { req };
                true
            }
            Slot::EngineStuck {
                req,
                cancel_sent: false,
            } if req.req_id == req_id => {
                let req = req.clone();
                Self::send_cancel(now, &req, fx);
                self.slot = Slot::EngineStuck {
                    req,
                    cancel_sent: true,
                };
                true
            }
            _ => false,
        }
    }

    /// Cancels a running (or stuck, not yet cancelled) avoid-chip search in the slot.
    /// The slot stays occupied until its `search_finished`.
    pub fn cancel_avoid_in_slot(&mut self, now: u64, fx: &mut Effects) -> bool {
        self.cancel_priority_in_slot(now, SearchPriority::AvoidChip, fx)
    }

    /// Cancels a running (or stuck, not yet cancelled) override search in the slot.
    /// The slot stays occupied until its `search_finished`.
    pub fn cancel_override_in_slot(&mut self, now: u64, fx: &mut Effects) -> bool {
        self.cancel_priority_in_slot(now, SearchPriority::Override, fx)
    }

    fn cancel_priority_in_slot(
        &mut self,
        now: u64,
        priority: SearchPriority,
        fx: &mut Effects,
    ) -> bool {
        match &self.slot {
            Slot::Running { req } if req.priority == priority => {
                let req = req.clone();
                Self::send_cancel(now, &req, fx);
                self.slot = Slot::CancelRequested { req };
                true
            }
            Slot::EngineStuck {
                req,
                cancel_sent: false,
            } if req.priority == priority => {
                let req = req.clone();
                Self::send_cancel(now, &req, fx);
                self.slot = Slot::EngineStuck {
                    req,
                    cancel_sent: true,
                };
                true
            }
            _ => false,
        }
    }

    /// Whether a request of `priority` is currently pending in the ad-hoc queue.
    pub fn has_pending_priority(&self, priority: SearchPriority) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|p| p.priority == priority)
    }

    /// Drops a pending ad-hoc request of `priority` if waiting.
    pub fn drop_pending_priority(&mut self, priority: SearchPriority) {
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.priority == priority)
        {
            self.pending = None;
        }
    }

    fn send_cancel(now: u64, req: &SearchReq, fx: &mut Effects) {
        fx.planner_cmds.push(PlannerCmd::Cancel {
            req_id: req.req_id.clone(),
        });
        log(fx, now, "search_cancel_requested", Some(&req.req_id), None);
    }

    /// Nothing runs or waits: a search requested now starts at once.
    pub fn is_idle(&self) -> bool {
        self.slot == Slot::Idle
            && self.pending.is_none()
            && !self
                .plan
                .as_ref()
                .is_some_and(|p| !p.searches_closed && !p.queue.is_empty())
    }

    /// A reroute is waiting or occupies the slot (no second one is requested).
    pub fn has_reroute(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|p| p.priority == SearchPriority::Reroute)
            || self.reroute_in_slot()
            || self
                .held
                .as_ref()
                .is_some_and(|h| h.priority == SearchPriority::Reroute)
    }

    /// The slot holds a reroute (running, being cancelled or stuck): `horizon.status`
    /// is `rerouting`.
    pub fn reroute_in_slot(&self) -> bool {
        match &self.slot {
            Slot::Idle => false,
            Slot::Running { req }
            | Slot::CancelRequested { req }
            | Slot::EngineStuck { req, .. } => req.priority == SearchPriority::Reroute,
        }
    }

    /// A new route was committed: waiting / held requests made for another route are
    /// dropped, and a running avoid-chip search for another route gets `cancel` (the slot
    /// stays occupied until its `search_finished`, whose `ok` is then `discarded_late`).
    pub fn on_route_changed(&mut self, now: u64, route_key: &RouteKey, fx: &mut Effects) {
        let cancel_on_change =
            |p: SearchPriority| matches!(p, SearchPriority::AvoidChip | SearchPriority::Override);
        match &self.slot {
            Slot::Running { req }
                if cancel_on_change(req.priority) && req.route_key != *route_key =>
            {
                let req = req.clone();
                Self::send_cancel(now, &req, fx);
                self.slot = Slot::CancelRequested { req };
            }
            Slot::EngineStuck {
                req,
                cancel_sent: false,
            } if cancel_on_change(req.priority) && req.route_key != *route_key => {
                let req = req.clone();
                Self::send_cancel(now, &req, fx);
                self.slot = Slot::EngineStuck {
                    req,
                    cancel_sent: true,
                };
            }
            _ => {}
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.route_key != *route_key)
        {
            let p = self.pending.take().expect("checked");
            let detail = format!("priority={}", priority_name(p.priority));
            log(fx, now, "pending_dropped_route_changed", None, Some(detail));
        }
        if self
            .held
            .as_ref()
            .is_some_and(|h| h.route_key != *route_key)
        {
            let h = self.held.take().expect("checked");
            let detail = "from_hold".to_owned();
            log(
                fx,
                now,
                "discarded_stale_route_key",
                Some(&h.req_id),
                Some(detail),
            );
        }
    }

    fn keep_higher(&mut self, new: Pending) {
        // Same or higher priority replaces (newest wins); lower is dropped.
        // TODO(abi-v1): confirm drop vs. queue for lower-priority requests.
        match &self.pending {
            Some(p) if p.priority > new.priority => {}
            _ => self.pending = Some(new),
        }
    }

    /// Starts the highest waiting search (ad-hoc pending or the plan's next candidate; on a
    /// tie the ad-hoc one, which can only be reroute / avoid chip / explicit request).
    fn start_next(&mut self, now: u64, fx: &mut Effects) {
        if self.slot != Slot::Idle {
            return;
        }
        let plan_head = self
            .plan
            .as_ref()
            .filter(|p| !p.searches_closed && p.route_key.is_some())
            .and_then(|p| p.queue.front())
            .map(|s| s.priority);
        let take_plan = match (&self.pending, plan_head) {
            (Some(p), Some(h)) => h > p.priority,
            (None, Some(_)) => true,
            (_, None) => false,
        };
        let (priority, route_key, distance_class, plan_request_id, candidate_id, fix) = if take_plan
        {
            let plan = self.plan.as_mut().expect("plan head implies plan");
            let s = plan.queue.pop_front().expect("plan head");
            (
                s.priority,
                plan.route_key.clone().expect("checked above"),
                plan.distance_class,
                Some(plan.plan_request_id.clone()),
                Some(s.candidate_id),
                None,
            )
        } else {
            let Some(p) = self.pending.take() else { return };
            // Fixed here, at the start, for the whole native call.
            let class = self.adhoc_distance_class(&p.route_key);
            (p.priority, p.route_key, class, None, None, p.fix)
        };
        let req_id = format!("r{}", self.next_req_seq); // TODO(abi-v1): req_id format provisional
        self.next_req_seq += 1;
        fx.planner_cmds.push(PlannerCmd::Start {
            req_id: req_id.clone(),
            priority,
            distance_class,
            graph_version: route_key.graph_version.clone(),
            route_key: route_key.clone(),
            candidate_id: candidate_id.clone(),
            fix,
        });
        let mut detail = format!("distance_class={}", class_name(distance_class));
        if let Some(c) = &candidate_id {
            detail.push_str(&format!(" candidate_id={c}"));
        }
        log(fx, now, "search_started", Some(&req_id), Some(detail));
        self.slot = Slot::Running {
            req: SearchReq {
                req_id,
                priority,
                route_key,
                distance_class,
                started_at_mono_ms: now,
                plan_request_id,
                candidate_id,
            },
        };
    }

    /// Handle the single terminal event.
    #[allow(clippy::too_many_arguments)]
    pub fn on_search_finished(
        &mut self,
        at: u64,
        req_id: &str,
        route_key: &RouteKey,
        outcome: SearchOutcome,
        facts_ref: Option<&str>,
        base_facts_ref: Option<&str>,
        current_route_key: Option<&RouteKey>,
        gate: CommitGate,
        fx: &mut Effects,
    ) {
        let (req, cancelled, stuck) = match &self.slot {
            Slot::Running { req } if req.req_id == req_id => (req.clone(), false, false),
            Slot::CancelRequested { req } if req.req_id == req_id => (req.clone(), true, false),
            Slot::EngineStuck { req, .. } if req.req_id == req_id => (req.clone(), false, true),
            _ => {
                log(fx, at, "search_finished_unknown_req", Some(req_id), None);
                return;
            }
        };
        let plan_id = req.plan_request_id.as_deref();
        let in_active_plan = plan_id.is_some_and(|id| self.active_plan(id));
        match outcome {
            // engine_stuck wins over an earlier cancel (03 §3.1 state machine).
            SearchOutcome::Ok if stuck => log(fx, at, "discarded_after_stuck", Some(req_id), None),
            SearchOutcome::Ok if cancelled => log(fx, at, "discarded_late", Some(req_id), None),
            // A search of a plan that already ranked (or was superseded) only frees the slot.
            SearchOutcome::Ok if plan_id.is_some() && !in_active_plan => {
                log(fx, at, "discarded_late", Some(req_id), None)
            }
            SearchOutcome::Ok if *route_key != req.route_key => {
                log(fx, at, "discarded_stale_route_key", Some(req_id), None)
            }
            // Candidate search: collected for `rank`, never displayed on its own.
            SearchOutcome::Ok if in_active_plan => {
                let plan = self.plan.as_mut().expect("active plan");
                match facts_ref {
                    Some(f) => {
                        plan.facts_refs.push(f.to_owned());
                        plan.ok_searches.push(PlanOkSearch {
                            req_id: req_id.to_owned(),
                            candidate_id: req.candidate_id.clone().unwrap_or_default(),
                            facts_ref: f.to_owned(),
                        });
                        if req.candidate_id.as_deref() != Some("c1") {
                            plan.additional_ok_count = plan.additional_ok_count.saturating_add(1);
                        }
                        log(fx, at, "candidate_collected", Some(req_id), None);
                    }
                    // TODO(abi-v1): an ok without facts_ref is not specified; not ranked.
                    None => {
                        if plan.awaiting_additional_decision
                            && req.candidate_id.as_deref() == Some("c1")
                        {
                            plan.awaiting_additional_decision = false;
                        }
                        log(fx, at, "candidate_without_facts", Some(req_id), None);
                    }
                }
            }
            SearchOutcome::Ok if Some(route_key) != current_route_key => {
                log(fx, at, "discarded_stale_route_key", Some(req_id), None)
            }
            // 04 §3 / 03 §3.1: commit only while tracking / off_route / rerouting (the state
            // a reroute was started for). `uncertain` holds the result, `finished` drops it.
            // Decided by the session (`gate`).
            SearchOutcome::Ok
                if gate == CommitGate::Denied
                    && matches!(
                        req.priority,
                        SearchPriority::Reroute | SearchPriority::ExplicitPlan
                    ) =>
            {
                log(fx, at, "discarded_not_tracking", Some(req_id), None)
            }
            SearchOutcome::Ok
                if gate == CommitGate::Hold
                    && matches!(
                        req.priority,
                        SearchPriority::Reroute | SearchPriority::ExplicitPlan
                    ) =>
            {
                let held = HeldResult {
                    req_id: req_id.to_owned(),
                    priority: req.priority,
                    route_key: req.route_key.clone(),
                    held_at_mono_ms: at,
                };
                self.replace_held(at, Some(held), fx);
                log(fx, at, "commit_held_uncertain", Some(req_id), None)
            }
            SearchOutcome::Ok
                if matches!(
                    req.priority,
                    SearchPriority::Reroute | SearchPriority::ExplicitPlan
                ) =>
            {
                self.replace_held(at, None, fx);
                fx.planner_cmds.push(PlannerCmd::Commit {
                    req_id: req_id.to_owned(),
                    route_key: req.route_key.clone(),
                    undo_req_id: None,
                });
                log(fx, at, "commit_issued", Some(req_id), None);
            }
            // Never committed here: dc_avoid_offer_eval and consent first (04 §4.3).
            SearchOutcome::Ok if req.priority == SearchPriority::AvoidChip => {
                fx.avoid_ready.push(AvoidReady {
                    req_id: req_id.to_owned(),
                    facts_ref: facts_ref.map(str::to_owned),
                    base_facts_ref: base_facts_ref.map(str::to_owned),
                });
                log(fx, at, "avoid_result_ready", Some(req_id), None)
            }
            // Never committed here: evaluate_offer -> dc_avoid_offer_eval -> show_confirm -> consent (03 §4.2).
            SearchOutcome::Ok if req.priority == SearchPriority::Override => {
                fx.override_ready.push(AvoidReady {
                    req_id: req_id.to_owned(),
                    facts_ref: facts_ref.map(str::to_owned),
                    base_facts_ref: base_facts_ref.map(str::to_owned),
                });
                log(fx, at, "override_result_ready", Some(req_id), None)
            }
            SearchOutcome::Ok => log(fx, at, "search_result_unused", Some(req_id), None),
            other => {
                if in_active_plan {
                    if let Some(plan) = self.plan.as_mut() {
                        if plan.awaiting_additional_decision
                            && req.candidate_id.as_deref() == Some("c1")
                        {
                            plan.awaiting_additional_decision = false;
                        }
                    }
                }
                log(
                    fx,
                    at,
                    "search_ended",
                    Some(req_id),
                    Some(format!("{other:?}").to_lowercase()),
                )
            }
        }
        self.slot = Slot::Idle;
        if in_active_plan
            && self
                .plan
                .as_ref()
                .is_some_and(|p| !p.awaiting_additional_decision && p.queue.is_empty())
        {
            self.rank(at, RankReason::AllDone, fx);
        }
        self.start_next(at, fx);
    }

    pub fn on_engine_reset(&mut self, at: u64, fx: &mut Effects) {
        // Never resumes on its own (03 §3.1): the slot is freed only by search_finished.
        log(fx, at, "engine_reset", None, None);
    }

    /// Watchdog check driven by `now_mono_ms` (Rust has no timer; Kotlin never reports
    /// a timeout). Deadline = `start` time + watchdog limit of the request's distance class.
    /// Also marks the comparison budget of the current plan as expired.
    pub fn on_now(&mut self, now: u64, fx: &mut Effects) {
        if let Some(budget) = self.comparison_deadline() {
            if now >= budget {
                let plan = self.plan.as_ref().expect("deadline implies plan");
                let detail = format!("plan_request_id={}", plan.plan_request_id);
                log(fx, now, "comparison_budget_expired", None, Some(detail));
                // Return what is complete so far; queued searches are dropped and a running
                // one is cancelled (it keeps the slot until its search_finished).
                self.rank(now, RankReason::BudgetExpired, fx);
            }
        }
        let Some(deadline) = self.watchdog_deadline() else {
            return;
        };
        if now < deadline {
            return;
        }
        let (req, cancel_sent) = match &self.slot {
            Slot::Running { req } => (req.clone(), false),
            Slot::CancelRequested { req } => (req.clone(), true),
            _ => return,
        };
        // No UiCmd: a stuck reroute stays `rerouting` (the slot is still occupied); a stuck
        // avoid chip / other search leaves horizon.status unchanged, log only.
        let detail = format!("priority={}", priority_name(req.priority));
        log(fx, now, "engine_stuck", Some(&req.req_id), Some(detail));
        self.slot = Slot::EngineStuck { req, cancel_sent };
    }

    /// Watchdog deadline of the running search, if any. None once stuck: only the real
    /// `search_finished` can change the slot then.
    pub fn watchdog_deadline(&self) -> Option<u64> {
        match &self.slot {
            Slot::Running { req } | Slot::CancelRequested { req } => Some(
                req.started_at_mono_ms
                    .saturating_add(self.limits.watchdog_ms(req.distance_class)),
            ),
            _ => None,
        }
    }

    /// Earliest deadline Kotlin must honour via `next_wake_mono_ms`: the watchdog deadline
    /// or the comparison budget of the current plan, whichever comes first.
    /// Also the first instant a held result counts as expired.
    pub fn next_wake(&self) -> Option<u64> {
        [
            self.watchdog_deadline(),
            self.comparison_deadline(),
            self.hold_deadline().map(|d| d.saturating_add(1)),
        ]
        .into_iter()
        .flatten()
        .min()
    }
}

fn priority_name(p: SearchPriority) -> &'static str {
    match p {
        SearchPriority::Reroute => "reroute",
        SearchPriority::ExplicitPlan => "explicit_plan",
        SearchPriority::Override => "override",
        SearchPriority::AvoidChip => "avoid_chip",
        SearchPriority::Comparison => "comparison",
    }
}

fn class_name(c: DistanceClass) -> &'static str {
    match c {
        DistanceClass::Short => "short",
        DistanceClass::Long => "long",
    }
}

fn log(fx: &mut Effects, at: u64, what: &str, req_id: Option<&str>, detail: Option<String>) {
    fx.log.push(LogEvent {
        at_mono_ms: at,
        what: what.to_owned(),
        req_id: req_id.map(str::to_owned),
        detail,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use contracts::U64Str;

    fn rk() -> RouteKey {
        RouteKey {
            trip_id: "t1".into(),
            trip_revision: U64Str(3),
            route_revision: U64Str(1),
            graph_version: "g".into(),
        }
    }

    /// A reroute ok returned while uncertain is held (04 §3).
    fn planner_with_hold() -> SearchPlanner {
        let mut p = SearchPlanner::new(SearchLimits::default());
        let mut fx = Effects::default();
        p.request(1_000, SearchPriority::Reroute, rk(), None, &mut fx);
        p.on_search_finished(
            2_000,
            "r1",
            &rk(),
            SearchOutcome::Ok,
            None,
            None,
            Some(&rk()),
            CommitGate::Hold,
            &mut fx,
        );
        assert_eq!(p.held().map(|h| h.req_id.as_str()), Some("r1"));
        p
    }

    /// "戻して" drops a held result before going back (03 §3.1): `discarded_hold_<why>`,
    /// once; it is never committed afterwards, and its expiry no longer wakes Kotlin.
    #[test]
    fn discard_held_drops_the_hold_once() {
        let mut p = planner_with_hold();
        assert_eq!(p.next_wake(), Some(2_000 + 10_000 + 1));
        let mut fx = Effects::default();
        p.discard_held(2_500, "undo", &mut fx);
        assert!(p.held().is_none());
        assert_eq!(fx.log.len(), 1);
        assert_eq!(fx.log[0].what, "discarded_hold_undo");
        assert_eq!(fx.log[0].req_id.as_deref(), Some("r1"));
        assert_eq!(fx.log[0].at_mono_ms, 2_500);
        assert_eq!(p.next_wake(), None);
        // nothing held: no log
        let mut fx = Effects::default();
        p.discard_held(2_600, "undo", &mut fx);
        assert!(fx.log.is_empty());
        // tracking again: nothing is committed
        p.release_held(3_000, CommitGate::Allowed, Some(&rk()), &mut fx);
        assert!(fx.planner_cmds.is_empty());
    }
}
