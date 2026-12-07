//! `CandidatePlanner` (03 §2 / §3.1): `TripPlanSnapshot` → ordered `CandidateRequest[]`.
//! Pure, deterministic, integer-only (no floating point).
//!
//! Two-stage flow per 03 §3.1:
//! 1. Initial baseline search ([`baseline_request`] / [`candidate_requests`]): default Auto
//!    costing (`explicit_plan`), requesting up to 2 `engine_alternate`s when there are no vias
//!    (Valhalla returns 0 alternates with vias).
//! 2. Additional searches ([`plan_additional_candidates`]), evaluated once the baseline (and
//!    any `engine_alternate`) `CandidateFacts` return:
//!    - Remaining avoid-chip target on baseline (04 §2.2: `right_unprotected`,
//!      `right_signal_unknown_protection`, `right_signal_unknown`, `narrow`) → `through_anchor`
//!      (1 per target, up to 2, closest to origin first, deduplicated by `(edge_in, edge_out)`).
//!    - Lacking diversity: after fingerprint deduplication, fewer than 2 candidates remain
//!      within the detour cap (including the baseline) → `costing_variant` (up to 2).
//!    - Explicit user comparison request ("ほかの道も見る" etc.) → all unissued kinds within cap.
//!
//!    Issued strictly in order `through_anchor` → `costing_variant`, capped at 5 total requests
//!    (`budget.max_requests.clamp(1, 5)`) and 7 accepted candidates. If none of the 3
//!    conditions hold, no additional searches are issued.
//! 3. `through_anchor` result verification ([`contains_avoid_transition`] /
//!    [`is_through_anchor_valid`]): discard any result whose `junctions` still contains its
//!    avoided `(edge_in, edge_out)` transition (same check as avoid chip (a), 03 §3.1 / 04 §4.3).
#![deny(clippy::float_arithmetic, clippy::cast_precision_loss)]

use crate::avoid::DetourPolicy;
use contracts::facts::{CandidateFacts, FactLabel};
use contracts::plan::{
    AvoidTransition, CandidateLabel, CandidateRequest, CostingVariant, TripPlanSnapshot,
};
use contracts::tick::SearchPriority;
use std::collections::BTreeMap;

/// 03 §3.1 item 3: at most 5 search requests in total per plan.
pub const MAX_REQUESTS: u32 = 5;
/// 03 §3.1 item 3: at most 7 accepted candidates in total per plan.
pub const MAX_ACCEPTED_CANDIDATES: usize = 7;
/// 03 §3.1 item 1: at most 2 engine alternates, only without vias.
pub const MAX_ENGINE_ALTERNATES: u8 = 2;
/// 03 §3.1 item 2: at most 2 `through_anchor` searches per plan.
pub const MAX_THROUGH_ANCHORS: usize = 2;
/// 03 §3.1 item 2: fewer than 2 deduplicated candidates within the detour cap triggers
/// `costing_variant`.
pub const MIN_DIVERSE_CANDIDATES: usize = 2;

/// Whether a `CandidateFacts.junctions[].kind` string names an avoid-chip target (04 §2.2 /
/// 03 §3.1): `right_unprotected`, `right_signal_unknown_protection`, `right_signal_unknown`,
/// or `narrow`. (`right_protected`, `right_entry`, `right_entry_unknown`, `merge` are not.)
pub fn is_avoid_target_kind(kind: &str) -> bool {
    matches!(
        kind,
        "right_unprotected" | "right_signal_unknown_protection" | "right_signal_unknown" | "narrow"
    )
}

/// Picks up to [`MAX_THROUGH_ANCHORS`] (2) avoid-chip target transitions from the baseline
/// route's `junctions`, in route order (closest to origin first), deduplicated by
/// `(edge_in, edge_out)` (03 §3.1).
pub fn select_through_anchor_avoids(baseline: &CandidateFacts) -> Vec<AvoidTransition> {
    let mut out = Vec::with_capacity(MAX_THROUGH_ANCHORS);
    for j in &baseline.junctions {
        if !is_avoid_target_kind(&j.kind) {
            continue;
        }
        let avoid = AvoidTransition {
            edge_in: j.edge_in,
            edge_out: j.edge_out,
        };
        if out.contains(&avoid) {
            continue;
        }
        out.push(avoid);
        if out.len() >= MAX_THROUGH_ANCHORS {
            break;
        }
    }
    out
}

/// 03 §3.1 / 04 §4.3 (a): true when `facts.junctions` still contains the directed transition
/// `(avoid.edge_in, avoid.edge_out)`.
pub fn contains_avoid_transition(facts: &CandidateFacts, avoid: AvoidTransition) -> bool {
    facts
        .junctions
        .iter()
        .any(|j| j.edge_in == avoid.edge_in && j.edge_out == avoid.edge_out)
}

/// Verifies a candidate result against its `CandidateRequest` (03 §3.1 item 2 step 3):
/// a `through_anchor` candidate is valid only if it carries an `avoid` transition and that
/// transition does not appear in `facts.junctions`. Non-`through_anchor` requests always pass.
pub fn is_through_anchor_valid(req: &CandidateRequest, facts: &CandidateFacts) -> bool {
    if req.label != CandidateLabel::ThroughAnchor {
        return true;
    }
    let Some(avoid) = req.avoid else {
        return false;
    };
    !contains_avoid_transition(facts, avoid)
}

/// Filters candidate results against their corresponding `CandidateRequest`s, returning
/// `(kept_facts, discarded_candidate_ids)`. Any `through_anchor` candidate whose `avoid`
/// transition remains in `facts.junctions` is discarded (03 §3.1).
pub fn filter_through_anchor_results<'a>(
    requests: &[CandidateRequest],
    facts: &'a [CandidateFacts],
) -> (Vec<&'a CandidateFacts>, Vec<String>) {
    let by_id: BTreeMap<&str, &CandidateRequest> = requests
        .iter()
        .map(|r| (r.candidate_id.as_str(), r))
        .collect();
    let mut kept = Vec::with_capacity(facts.len());
    let mut discarded = Vec::new();
    for f in facts {
        if let Some(req) = by_id.get(f.candidate_id.as_str()) {
            if !is_through_anchor_valid(req, f) {
                discarded.push(f.candidate_id.clone());
                continue;
            }
        }
        kept.push(f);
    }
    (kept, discarded)
}

/// Stage-1 request (03 §3.1 item 1): `baseline` (`explicit_plan`), requesting up to 2
/// `engine_alternate`s only when there are no vias.
pub fn baseline_request(snapshot: &TripPlanSnapshot) -> CandidateRequest {
    CandidateRequest {
        candidate_id: "c1".into(),
        label: CandidateLabel::Baseline,
        priority: SearchPriority::ExplicitPlan,
        engine_alternates: if snapshot.vias.is_empty() {
            MAX_ENGINE_ALTERNATES
        } else {
            0
        },
        costing_variant: None,
        avoid: None,
    }
}

/// Initial Stage-1 `CandidateRequest[]` emitted before the baseline search completes:
/// contains only `baseline` (`c1`). Additional searches (`through_anchor` / `costing_variant`)
/// are decided in Stage 2 via [`plan_additional_candidates`] once baseline facts return
/// (03 §3.1).
pub fn candidate_requests(snapshot: &TripPlanSnapshot) -> Vec<CandidateRequest> {
    vec![baseline_request(snapshot)]
}

/// Counts how many accepted candidates remain after fingerprint deduplication and the shared
/// detour cap (03 §3.1 / §3.2). The minimum-ETA baseline is always retained.
pub fn count_within_detour_cap(
    accepted: &[&CandidateFacts],
    detour_policy: &DetourPolicy,
    tight: bool,
) -> usize {
    if accepted.is_empty() {
        return 0;
    }
    // Same deterministic winner rule per fingerprint as `crate::rank::rank`.
    let mut by_fp: BTreeMap<&str, &CandidateFacts> = BTreeMap::new();
    for &f in accepted {
        match by_fp.get(f.fingerprint.as_str()) {
            None => {
                by_fp.insert(f.fingerprint.as_str(), f);
            }
            Some(&cur) => {
                let f_key = (f.eta_ms, f.label != FactLabel::Baseline, &f.candidate_id);
                let cur_key = (
                    cur.eta_ms,
                    cur.label != FactLabel::Baseline,
                    &cur.candidate_id,
                );
                if f_key < cur_key {
                    by_fp.insert(f.fingerprint.as_str(), f);
                }
            }
        }
    }
    let unique: Vec<&CandidateFacts> = by_fp.into_values().collect();
    // Baseline = minimum-ETA accepted candidate (same deterministic tie-break as `rank::rank`).
    let baseline = *unique
        .iter()
        .min_by(|a, b| {
            (
                a.eta_ms,
                a.label != FactLabel::Baseline,
                a.unknown_length_m,
                a.fingerprint.as_str(),
            )
                .cmp(&(
                    b.eta_ms,
                    b.label != FactLabel::Baseline,
                    b.unknown_length_m,
                    b.fingerprint.as_str(),
                ))
        })
        .expect("unique is non-empty");

    unique
        .iter()
        .filter(|f| {
            f.candidate_id == baseline.candidate_id
                || detour_policy.within(baseline.eta_ms, f.eta_ms, tight)
        })
        .count()
}

/// Inputs for Stage-2 additional-search evaluation (03 §3.1 item 2).
#[derive(Debug)]
pub struct AdditionalSearchContext<'a> {
    pub snapshot: &'a TripPlanSnapshot,
    /// Facts returned by the baseline call (`baseline` + any `engine_alternate`s, and
    /// optionally any already-completed plan candidates on a later comparison follow-up).
    pub initial_facts: &'a [CandidateFacts],
    pub detour_policy: DetourPolicy,
    pub tight: bool,
    pub user_requested_comparison: bool,
    /// Total requests already issued in this plan (e.g. `1` after baseline).
    pub requests_issued: usize,
    /// Total accepted candidates already counted in this plan (prior to or including
    /// `initial_facts`; the planner takes `max(accepted_candidates, accepted_in_initial)`).
    pub accepted_candidates: usize,
    /// Next numeric suffix for `candidate_id` (`"c{n}"`, e.g. `2` after `"c1"`).
    pub next_candidate_seq: u32,
    /// `through_anchor` transitions already issued in this plan (never duplicated).
    pub issued_avoids: &'a [AvoidTransition],
    /// `costing_variant`s already issued in this plan (never duplicated).
    pub issued_variants: &'a [CostingVariant],
    /// Registered `candidate_id -> AvoidTransition` map for any `through_anchor` candidates
    /// that may appear in `initial_facts` (results still containing their `avoid` transition
    /// are discarded before counting accepted candidates or diversity).
    pub candidate_avoids: &'a BTreeMap<String, AvoidTransition>,
}

/// Outcome of Stage-2 additional-search evaluation (03 §3.1 item 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdditionalSearchDecision {
    pub has_avoid_targets: bool,
    pub candidates_within_detour: usize,
    pub lacking_diversity: bool,
    pub user_requested_comparison: bool,
    pub accepted_initial_count: usize,
    pub requests: Vec<CandidateRequest>,
}

/// Evaluates the 3 additional-search conditions of 03 §3.1 item 2 and emits ordered
/// `CandidateRequest[]` (`through_anchor` → `costing_variant`), respecting the 5-request
/// (`budget.max_requests.clamp(1, 5)`) and 7-accepted-candidate caps.
pub fn plan_additional_candidates(ctx: &AdditionalSearchContext<'_>) -> AdditionalSearchDecision {
    let accepted: Vec<&CandidateFacts> = ctx
        .initial_facts
        .iter()
        .filter(|f| f.legal && f.complete && f.graph_version == ctx.snapshot.graph_version)
        .filter(|f| {
            ctx.candidate_avoids
                .get(&f.candidate_id)
                .is_none_or(|&avoid| !contains_avoid_transition(f, avoid))
        })
        .collect();
    let accepted_initial_count = accepted.len();

    let candidates_within_detour =
        count_within_detour_cap(&accepted, &ctx.detour_policy, ctx.tight);
    let lacking_diversity = candidates_within_detour < MIN_DIVERSE_CANDIDATES;

    let baseline_targets = accepted
        .iter()
        .find(|f| f.label == FactLabel::Baseline)
        .map(|b| select_through_anchor_avoids(b))
        .unwrap_or_default();
    let has_avoid_targets = !baseline_targets.is_empty();

    let want_through_anchor = has_avoid_targets || ctx.user_requested_comparison;
    let want_costing_variant = lacking_diversity || ctx.user_requested_comparison;

    let request_cap = ctx.snapshot.budget.max_requests.clamp(1, MAX_REQUESTS) as usize;
    let remaining_requests = request_cap.saturating_sub(ctx.requests_issued);
    let total_accepted = ctx.accepted_candidates.max(accepted_initial_count);
    let remaining_candidates = MAX_ACCEPTED_CANDIDATES.saturating_sub(total_accepted);
    let limit = remaining_requests.min(remaining_candidates);

    let mut requests = Vec::new();
    let mut seq = ctx.next_candidate_seq;

    // 03 §3.1: issue order is strictly `through_anchor` -> `costing_variant`.
    if want_through_anchor {
        for avoid in baseline_targets {
            if requests.len() >= limit {
                break;
            }
            if ctx.issued_avoids.contains(&avoid) {
                continue;
            }
            requests.push(CandidateRequest {
                candidate_id: format!("c{seq}"),
                label: CandidateLabel::ThroughAnchor,
                priority: SearchPriority::Comparison,
                engine_alternates: 0,
                costing_variant: None,
                avoid: Some(avoid),
            });
            seq += 1;
        }
    }

    if want_costing_variant {
        for variant in [CostingVariant::PreferTrunk, CostingVariant::ServicePenalty] {
            if requests.len() >= limit {
                break;
            }
            if ctx.issued_variants.contains(&variant) {
                continue;
            }
            requests.push(CandidateRequest {
                candidate_id: format!("c{seq}"),
                label: CandidateLabel::CostingVariant,
                priority: SearchPriority::Comparison,
                engine_alternates: 0,
                costing_variant: Some(variant),
                avoid: None,
            });
            seq += 1;
        }
    }

    AdditionalSearchDecision {
        has_avoid_targets,
        candidates_within_detour,
        lacking_diversity,
        user_requested_comparison: ctx.user_requested_comparison,
        accepted_initial_count,
        requests,
    }
}
