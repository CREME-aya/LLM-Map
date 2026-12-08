//! Driving-time avoid chip (04 §4.3, 03 §3.1 / §3.2). Integer-only.
//!
//! Flow (one chip at a time; the session drives it from `dc_tick` and `dc_avoid_offer_eval`):
//! 1. Trigger: while `tracking`, an unpassed avoid target (`junction::is_avoid_target`)
//!    among the next 3 maneuvers, or with `eta_range.earliest` <= 120 s ("到達約 120 秒前";
//!    `earliest` is used for every deadline, 04 §2.2). Each maneuver is tried once per route.
//! 2. Start condition: decision deadline = branch `earliest` − 20 s (fixed when the search
//!    starts, from that tick's sample); the search starts only when `now + 1.5 s budget <=
//!    deadline` and the search slot is free (nothing running or waiting), so it starts at
//!    once with priority `avoid_chip`. The remaining ETA then is the `base_eta`. A search
//!    still running at start + budget gets `cancel{req_id}` (04 §4.3 item 1; it keeps the
//!    slot until its `search_finished`, whose `ok` is then `discarded_late`).
//! 3. `search_finished{ok}` (valid: not cancelled / stuck, same `route_key`, `tracking`)
//!    is **not** committed: it waits for `dc_avoid_offer_eval`, which checks the deadline,
//!    the candidate and the detour cap (`DetourPolicy`, the function `dc_rank` uses too)
//!    and builds the `AvoidOffer`; the horizon carries it on that maneuver's `HorizonEntry`.
//!    While `Offered` and `tracking`, a P2 `avoid_chip` voice preannouncement fires once at
//!    about 60 s before the branch (`eta_range.earliest <= voice_lead_ms`, before the 20 s
//!    deadline, max 5 per trip in `SessionConfig`, 04 §4.3 / 05 §5.1); expiry, dismissal,
//!    route change, or P1 stops it.
//! 4. Consent: `user_tap{target_id: offer_id, action: avoid}` before the deadline, with
//!    the offer's `route_key` still the current one, while `tracking` → `planner_cmds:
//!    commit{req_id, route_key}` (req_id = the avoid search, route_key = the route when
//!    it started). The deadline passing removes the offer (`dismiss{expired}`); leaving the
//!    route removes it (`dismiss{route_changed}`). The consent `commit` carries
//!    `undo_req_id` (`undo-<req_id>`, provisional): Kotlin keeps the previous route body
//!    under it for 5 s.
//! 5. "戻して" (03 §3.1; team decision 2026-11-26): the divergence point is computed once,
//!    in the `dc_route_commit` that loads the consented avoid route (Rust then has both the
//!    old route and the new bundle), from the position when the search started
//!    ([`divergence_cm`]); it is kept in the [`UndoWindow`]. `user_tap{offer_id, undo}` or
//!    `CXL` (`dc_validate_override`): more than 5 s after consent → `NO_PENDING_TARGET`;
//!    avoid route not loaded yet → `cancel_commit{req_id}` (docs 836a370: the consent commit
//!    is withdrawn, its late `dc_route_commit` is `E_STALE`; a success, CXL → `undone{req_id}`);
//!    divergence unknown, position not `tracking` (e.g.
//!    `uncertain`), or at / past the divergence point → `NO_EFFECT`; otherwise
//!    `commit{req_id: undo_req_id, route_key: current}` and any held result is dropped.
//!    A refusal also speaks [`UNDO_UNAVAILABLE_TEMPLATE_ID`] once. When the undo's route
//!    (the original body) is loaded, the original route's tried maneuvers are restored
//!    (#22): the junction just undone is not offered again on it.
//!
//! Disabled by default: "停止遅延を実測するまでは、走行中の回避チップ先読みは無効（既定）"
//! (04 §4.3 item 6, 03 §3.1); `SessionConfig::avoid_chip_lookahead` turns it on.
//!
//! Consent also by dictionary matching (`asr_result{text_class: dict, dict_norm}`; 05 §3.2):
//! general `YES` phrases ([`DICT_YES`]) confirm whichever single offer is pending, while
//! [`DICT_AVOID_YES`] ("回避" / "回避して") confirm an active `AvoidOffer` only.
//!
//! Pre-departure accepted spots (04 §4.3 item 5, provisional): directed `(edge_in, edge_out)`
//! transitions passed via `dc_route_commit.accepted_avoid_transitions` (and re-supplied via
//! `SessionConfig.resume.accepted_avoid_transitions` on `E_PANIC` recovery) are skipped as
//! avoid-chip targets while their badges remain on `ManeuverHorizon`. They persist across
//! reroute and undo while `trip_id` and `graph_version` stay the same, are replaced when a
//! `dc_route_commit` carries `accepted_avoid_transitions`, and reset on a different trip or
//! `graph_version`.
//!
//! `AvoidOffer.summary.avoided` (04 §2 / §4.3, provisional): computed in `dc_avoid_offer_eval`
//! from the reduction between `base_facts` and `alt_facts` (`avoided_delta`), floored at 0
//! and saturated to `u8::MAX` (`unprotected_right`) / `u32::MAX` (`narrow_m`, confirmed +
//! inferred), without zeroing the non-target axis.
//!
//! User detour cap `profile_weights.max_detour_ratio_permille` (03 §3.2 / §5, 07 §1,
//! provisional): passed optionally on `dc_avoid_offer_eval` (`1000..=1350 | null`; `E_SCHEMA`
//! out of range; `null`/omitted uses the policy default 1350; tightening only).
//!
//! Known PoC limitation (04 §4.3 item 2 (a)): (a) only sees `alt_facts.junctions`: a pair the
//! alternative passes but C++ does not list there is not caught (`CandidateFacts` carries no
//! edge sequence).
#![deny(clippy::float_arithmetic, clippy::cast_precision_loss)]

use crate::junction::{classify, JunctionClass};
use contracts::facts::{AvoidDeclineReason, CandidateFacts};
use contracts::horizon::{AvoidOffer, AvoidSummary, Avoided, Maneuver, ManeuverId};
use contracts::override_types::{Detour, Weights};
use contracts::RouteKey;

/// `DetourPolicy` (03 §3.2, 07 §1; provisional initial values). Ratios in per-mille.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DetourPolicy {
    pub short_threshold_s: u64,
    pub short_cap_s: u64,
    pub long_cap_s: u64,
    /// 0.15 → 150.
    pub long_cap_ratio_permille: u64,
    /// 1.35 → 1350.
    pub ratio_cap_permille: u64,
    /// 0.5 → 500.
    pub tight_factor_permille: u64,
}

impl Default for DetourPolicy {
    fn default() -> Self {
        Self {
            short_threshold_s: 1_800,
            short_cap_s: 180,
            long_cap_s: 900,
            long_cap_ratio_permille: 150,
            ratio_cap_permille: 1_350,
            tight_factor_permille: 500,
        }
    }
}

impl DetourPolicy {
    /// Allowed extra time (ms) over `base_eta_ms` (03 §3.2):
    /// `min(time_cap, base × (ratio_cap − 1)) × (tight ? tight_factor : 1)`,
    /// `time_cap = base < short_threshold ? short_cap : min(long_cap, base × long_cap_ratio)`.
    /// Products are rounded down (the strict side).
    pub fn cap_ms(&self, base_eta_ms: u64, tight: bool) -> u64 {
        let time_cap = if base_eta_ms < self.short_threshold_s.saturating_mul(1_000) {
            self.short_cap_s.saturating_mul(1_000)
        } else {
            self.long_cap_s
                .saturating_mul(1_000)
                .min(base_eta_ms.saturating_mul(self.long_cap_ratio_permille) / 1_000)
        };
        let ratio =
            base_eta_ms.saturating_mul(self.ratio_cap_permille.saturating_sub(1_000)) / 1_000;
        let cap = time_cap.min(ratio);
        if tight {
            cap.saturating_mul(self.tight_factor_permille) / 1_000
        } else {
            cap
        }
    }

    /// The candidate is within the detour cap: `cand − base <= cap` (a faster candidate
    /// always is). Shared by `dc_rank` and `dc_avoid_offer_eval` (03 §3.2).
    pub fn within(&self, base_eta_ms: u64, cand_eta_ms: u64, tight: bool) -> bool {
        cand_eta_ms.saturating_sub(base_eta_ms) <= self.cap_ms(base_eta_ms, tight)
    }

    /// Returns a copy tightened by optional L2 `profile_weights.max_detour_ratio_permille`
    /// (`1000..=1350`; 03 §3.2 / §5, 07 §1). `None` keeps the policy default unchanged;
    /// values only tighten `ratio_cap_permille` and are clamped to `1000..=1350`.
    pub fn with_user_max_ratio_permille(self, user_max_ratio_permille: Option<u64>) -> Self {
        let mut ratio_cap = self.ratio_cap_permille;
        if let Some(user_ratio) = user_max_ratio_permille {
            let clamped = user_ratio.clamp(
                contracts::rank::MAX_DETOUR_RATIO_PERMILLE_MIN,
                contracts::rank::MAX_DETOUR_RATIO_PERMILLE_MAX,
            );
            ratio_cap = ratio_cap.min(clamped);
        }
        Self {
            ratio_cap_permille: ratio_cap,
            ..self
        }
    }
}

/// Avoid-chip parameters (04 §4.3, 05 §5.1, 07 §1; provisional).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AvoidConfig {
    /// Look-ahead while driving (04 §4.3 item 6: off until the stop latency is measured).
    pub enabled: bool,
    /// Compute budget (1.5 s).
    pub budget_ms: u64,
    /// Decision deadline before the branch (20 s), from `earliest`.
    pub deadline_before_ms: u64,
    /// "到達約 120 秒前" trigger, compared with `earliest`.
    pub trigger_eta_ms: u64,
    /// "戻して" window after consent (5 s; 04 §4.3 item 3, 03 §3.1).
    pub undo_window_ms: u64,
    /// "到達約 60 秒前" P2 `avoid_chip` preannouncement lead time (60 s), from `earliest`.
    pub voice_lead_ms: u64,
    /// Maximum number of P2 `avoid_chip` preannouncements per trip (5; 04 §4.3, 07 §1).
    pub voice_max_per_trip: u32,
}

impl Default for AvoidConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            budget_ms: 1_500,
            deadline_before_ms: 20_000,
            trigger_eta_ms: 120_000,
            undo_window_ms: 5_000,
            voice_lead_ms: 60_000,
            voice_max_per_trip: 5,
        }
    }
}

/// Category of the avoid-chip target for 04 §4.3 (b) comparison (docs `fcacfb1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AvoidTargetKind {
    /// One of `right_unprotected` / `right_signal_unknown_protection` / `right_signal_unknown`.
    RightTurn,
    /// `narrow` only (not one of the right-turn avoid targets).
    Narrow,
    /// Both a right-turn avoid target and `narrow` (e.g. a right turn into a narrow road).
    RightTurnAndNarrow,
}

impl AvoidTargetKind {
    /// Canonical snake_case string used in `VoiceCmd::Speak.params["target_kind"]` (05 §5.1).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RightTurn => "right",
            Self::Narrow => "narrow",
            Self::RightTurnAndNarrow => "right_and_narrow",
        }
    }
}

/// Category of `m` when it is an avoid-chip target (`None` otherwise), for 04 §4.3 (b).
pub fn target_kind(m: &Maneuver) -> Option<AvoidTargetKind> {
    let classes = classify(m);
    let right = classes.iter().any(|c| {
        matches!(
            c,
            JunctionClass::RightUnprotected
                | JunctionClass::RightSignalUnknownProtection
                | JunctionClass::RightSignalUnknown
        )
    });
    let narrow = classes.contains(&JunctionClass::Narrow);
    match (right, narrow) {
        (true, true) => Some(AvoidTargetKind::RightTurnAndNarrow),
        (true, false) => Some(AvoidTargetKind::RightTurn),
        (false, true) => Some(AvoidTargetKind::Narrow),
        (false, false) => None,
    }
}

/// What a chip is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvoidTarget {
    pub maneuver_id: ManeuverId,
    /// The current route when the search started (the `commit` key).
    pub route_key: RouteKey,
    pub deadline_mono_ms: u64,
    /// Remaining ETA on the current route when the search started (`base_eta`, 03 §3.2).
    pub base_eta_ms: u64,
    /// Category of the target maneuver for 04 §4.3 (b).
    pub kind: AvoidTargetKind,
    /// Matched position on the current route when the search started (`along_route_cm`):
    /// the origin of the divergence search (03 §3.1 "探索開始時の位置").
    pub start_progress_cm: u32,
    /// `(edge_in, edge_out)` of the target maneuver on the current route
    /// ([`crate::route::LoadedRoute::edge_pair_at`]); `None` = unknown (no offer).
    pub edge_pair: Option<(u64, u64)>,
}

/// Override-specific L3 state carried across consent / undo so committing an override
/// updates active L3 weights & detour and undoing it restores the previous values (03 §4.2).
#[derive(Debug, Clone, PartialEq)]
pub struct OverrideUndoMeta {
    pub prev_l3_weights: Weights,
    pub new_l3_weights: Weights,
    pub prev_detour: Detour,
    pub new_detour: Detour,
    pub prev_detour_expires_at_mono_ms: Option<u64>,
    pub new_detour_expires_at_mono_ms: Option<u64>,
}

/// Consent given (`commit` issued), the avoid / override route not loaded yet.
#[derive(Debug, Clone, PartialEq)]
pub struct Consent {
    /// The avoid / override search's `req_id` (= the consent `commit`'s; `dc_route_commit` names it).
    pub req_id: String,
    pub offer_id: String,
    pub undo_req_id: String,
    /// The route the search started on (= the consent `commit`'s `route_key`).
    pub from_route_key: RouteKey,
    pub start_progress_cm: u32,
    pub consent_at_mono_ms: u64,
    /// Present for L3 override consents (03 §4.2: divergence check at `dc_route_commit` +
    /// weight/detour state transitions).
    pub override_meta: Option<OverrideUndoMeta>,
}

/// The consented avoid / override route is current; "戻して" is possible until the window ends.
#[derive(Debug, Clone, PartialEq)]
pub struct UndoWindow {
    pub offer_id: String,
    pub undo_req_id: String,
    /// The new route's key (assigned by `dc_route_commit`).
    pub route_key: RouteKey,
    pub consent_at_mono_ms: u64,
    /// Divergence point on the new route (`along_route_cm`); `None` = unknown (no undo).
    pub divergence_cm: Option<u32>,
    /// `avoid_tried` of the original route when the avoid route was loaded (#22): restored
    /// when the undo brings that route back, so its junctions are not offered again.
    pub tried_before: Vec<ManeuverId>,
    pub override_meta: Option<OverrideUndoMeta>,
    /// Signed ETA delta (ms) recorded when the avoid / override route was committed; negated
    /// on undo for P1 `route_changed{reason: "undo", delta_eta_s}` (05 §5.1).
    pub committed_delta_eta_ms: i64,
}

/// The undo `commit` was issued; the original route body comes back with it (#22).
#[derive(Debug, Clone, PartialEq)]
pub struct UndoReturn {
    pub undo_req_id: String,
    pub tried_before: Vec<ManeuverId>,
    pub override_meta: Option<OverrideUndoMeta>,
    pub committed_delta_eta_ms: i64,
}

/// Where the consent stands for "戻して".
#[derive(Debug, Clone, PartialEq)]
pub enum UndoState {
    None,
    Consented(Consent),
    Window(UndoWindow),
}

/// Provisional id of the previous route body Kotlin keeps for the undo (team decision
/// 2026-11-26).
pub fn undo_req_id(avoid_req_id: &str) -> String {
    format!("undo-{avoid_req_id}")
}

/// Canonical P2 template id spoken when "戻して" is refused (`NO_EFFECT` /
/// `NO_PENDING_TARGET`; 03 §3.1, 05 §5.1).
pub const UNDO_UNAVAILABLE_TEMPLATE_ID: &str = crate::voice::TEMPLATE_UNDO_UNAVAILABLE;

/// Canonical P2 template id spoken when an L3 override finds no qualifying route or the
/// vehicle already passed the divergence point at commit time ("この時間内では回避できる経路が
/// ありません", 03 §4.2, 05 §5.1).
pub const OVERRIDE_NO_ROUTE_TEMPLATE_ID: &str = crate::voice::TEMPLATE_OVERRIDE_NO_ROUTE;

/// Canonical P2 template id spoken alongside L3 `show_confirm` (03 §4.2, 05 §5.1).
pub const OVERRIDE_CONFIRM_TEMPLATE_ID: &str = crate::voice::TEMPLATE_OVERRIDE_CONFIRM;

/// Divergence point of `avoid` from `original` (03 §3.1 steps 1–3), returning
/// `(along_cm_on_original, along_cm_on_avoid)`.
/// 1. `avoid[0]` is matched uniquely among `original` edges ending after `start_progress_cm`.
/// 2. Both sequences are compared forward by edge id; the first differing edge gives:
///    - `along_cm_on_original`: end of the last shared edge on `original` (= start of the next
///      original edge if any),
///    - `along_cm_on_avoid`: `along_start` of the first differing edge on `avoid`.
/// 3. No match, ambiguous match (loop), or no difference → `None`.
pub fn divergence_pair_cm(
    original: &[(u64, u32, u32)],
    avoid: &[(u64, u32, u32)],
    start_progress_cm: u32,
) -> Option<(u32, u32)> {
    let first = avoid.first()?.0;
    let mut matches = original
        .iter()
        .enumerate()
        .filter(|(_, e)| e.2 > start_progress_cm && e.0 == first)
        .map(|(i, _)| i);
    let at = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let mut k = 1;
    loop {
        let a = avoid.get(k)?;
        match original.get(at + k) {
            Some(o) if o.0 == a.0 => k += 1,
            _ => {
                let orig_div = original[at + k - 1].2;
                return Some((orig_div, a.1));
            }
        }
    }
}

/// Divergence point of the avoid route from the original one (03 §3.1 steps 1–3), as
/// `along_route_cm` on the avoid route.
pub fn divergence_cm(
    original: &[(u64, u32, u32)],
    avoid: &[(u64, u32, u32)],
    start_progress_cm: u32,
) -> Option<u32> {
    divergence_pair_cm(original, avoid, start_progress_cm).map(|(_, avoid_cm)| avoid_cm)
}

/// Divergence point of an override alternative from the current route (03 §4.2 item 3), as
/// `along_route_cm` on the **original** (current) route, checked in `dc_route_commit` before
/// replacing the route.
pub fn divergence_on_original_cm(
    original: &[(u64, u32, u32)],
    alt: &[(u64, u32, u32)],
    start_progress_cm: u32,
) -> Option<u32> {
    divergence_pair_cm(original, alt, start_progress_cm).map(|(orig_cm, _)| orig_cm)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AvoidState {
    Idle,
    Searching {
        req_id: String,
        target: AvoidTarget,
        /// Start + compute budget (1.5 s): at this instant the search gets `cancel` (it keeps
        /// the slot until its `search_finished`). `None` once the cancel was sent.
        budget_deadline_mono_ms: Option<u64>,
    },
    /// `ok` returned; waiting for `dc_avoid_offer_eval`.
    Ready {
        req_id: String,
        target: AvoidTarget,
    },
    Offered {
        req_id: String,
        target: AvoidTarget,
        offer: AvoidOffer,
        /// True once P2 `avoid_chip` preannouncement has been emitted for this offer.
        voice_spoken: bool,
        /// Utterance token of the P2 `avoid_chip` speech (used to `Stop` on dismiss/expiry).
        voice_token: Option<String>,
    },
}

impl AvoidState {
    pub fn target(&self) -> Option<&AvoidTarget> {
        match self {
            Self::Idle => None,
            Self::Searching { target, .. }
            | Self::Ready { target, .. }
            | Self::Offered { target, .. } => Some(target),
        }
    }

    pub fn offer(&self) -> Option<(&ManeuverId, &AvoidOffer)> {
        match self {
            Self::Offered { target, offer, .. } => Some((&target.maneuver_id, offer)),
            _ => None,
        }
    }
}

/// `summary.avoided` computed from `base_facts` and `alt_facts` (04 §2 / §4.3, provisional):
/// - `unprotected_right`: reduction in avoid-target right turns
///   (`target_count(base) - target_count(alt)`, floored at 0, saturated to `u8::MAX`).
/// - `narrow_m`: reduction in narrow road length (`confirmed + inferred`, m:
///   `narrow_total_m(base) - narrow_total_m(alt)`, floored at 0, saturated to `u32::MAX`).
///
/// Both axes report actual reductions regardless of target kind.
pub fn avoided_delta(base: &CandidateFacts, alt: &CandidateFacts) -> Avoided {
    let right_diff = target_count(base).saturating_sub(target_count(alt));
    let narrow_diff = narrow_total_m(base).saturating_sub(narrow_total_m(alt));
    Avoided {
        unprotected_right: u8::try_from(right_diff).unwrap_or(u8::MAX),
        narrow_m: u32::try_from(narrow_diff).unwrap_or(u32::MAX),
    }
}

/// General dictionary "yes" words that consent to whichever single proposal is pending
/// (`AvoidOffer` or L3 `show_confirm`; `asr_result{text_class: dict, dict_norm}`,
/// ADR-0007 / 05 §3.2; mirrors `schema/slm/expected_codes.json` `exact_matches.YES` minus
/// `context_scoped_matches.AVOID_YES`).
pub const DICT_YES: &[&str] = &["はい", "お願い", "お願いします", "それで", "変更して"];

/// Avoid-chip-only dictionary "yes" words (05 §3.2; mirrors `schema/slm/expected_codes.json`
/// `context_scoped_matches.AVOID_YES.phrases`): accepted ONLY while an `AvoidOffer` is active;
/// never confirms L3 `show_confirm` or any other confirmation (`NO_PENDING_TARGET`).
pub const DICT_AVOID_YES: &[&str] = &["回避", "回避して"];

pub fn is_dict_yes(dict_norm: &str) -> bool {
    DICT_YES.contains(&dict_norm.trim())
}

pub fn is_dict_avoid_yes(dict_norm: &str) -> bool {
    DICT_AVOID_YES.contains(&dict_norm.trim())
}

/// Canonical dictionary phrases for `CXL` (mirrors `schema/slm/expected_codes.json`
/// `deterministic_prefilter.exact_matches.CXL`; 05 §6.2, `94ef3b6`, `fffd429`).
/// Note: while P3 history commentary is `Speaking`, `"やめて"` is intercepted by
/// `history::DICT_STOP` to stop P3 only (without invoking `CXL`); outside P3 speaking,
/// `"やめて"` resolves to `CXL`. The other phrases here always resolve to `CXL`.
pub const DICT_CXL: &[&str] = &[
    "キャンセル",
    "やめて",
    "取り消し",
    "取り消して",
    "戻して",
    "元に戻して",
];

pub fn is_dict_cxl(dict_norm: &str) -> bool {
    DICT_CXL.contains(&dict_norm.trim())
}

/// Canonical template id for the avoid-chip UI summary and P2 voice preannouncement (05 §5.1).
pub const AVOID_TEMPLATE_ID: &str = crate::voice::TEMPLATE_AVOID_CHIP;

/// Number of avoid-chip targets among the right turns of a `CandidateFacts` (04 §2.2 /
/// §4.3: `right_unprotected`, `right_signal_unknown_protection`, `right_signal_unknown`;
/// narrow roads are compared through `narrow_m`).
pub fn target_count(f: &CandidateFacts) -> u64 {
    f.counts
        .right_unprotected
        .saturating_add(f.counts.right_signal_unknown_protection)
        .saturating_add(f.counts.right_signal_unknown)
}

/// Narrow length of a `CandidateFacts` (m): confirmed + inferred.
pub fn narrow_total_m(f: &CandidateFacts) -> u64 {
    f.narrow_m.confirmed.saturating_add(f.narrow_m.inferred)
}

/// 04 §4.3 item 2 (docs `fcacfb1`): is the alternative really better?
/// - (a) the target's `(edge_in, edge_out)` is not among `alt.junctions` (unknown pair →
///   cannot be confirmed);
/// - (b) against `base` (the current route from the search start, also built by C++: same
///   yardstick), the target's own category strictly improves and the other does not worsen:
///   - right-turn target: avoid right-turn count `<` base and `narrow_m` `<=` base;
///   - `narrow` target: `narrow_m` `<` base and avoid right-turn count `<=` base;
///   - both (right turn into narrow road): neither worsens and at least one strictly improves.
pub fn check_alternative(
    target: &AvoidTarget,
    alt: &CandidateFacts,
    base: &CandidateFacts,
) -> Result<(), AvoidDeclineReason> {
    let Some((edge_in, edge_out)) = target.edge_pair else {
        return Err(AvoidDeclineReason::TargetEdgesUnknown);
    };
    if alt
        .junctions
        .iter()
        .any(|j| j.edge_in.0 == edge_in && j.edge_out.0 == edge_out)
    {
        return Err(AvoidDeclineReason::TargetNotAvoided);
    }
    let alt_right = target_count(alt);
    let base_right = target_count(base);
    let alt_narrow = narrow_total_m(alt);
    let base_narrow = narrow_total_m(base);
    let better = match target.kind {
        AvoidTargetKind::RightTurn => alt_right < base_right && alt_narrow <= base_narrow,
        AvoidTargetKind::Narrow => alt_narrow < base_narrow && alt_right <= base_right,
        AvoidTargetKind::RightTurnAndNarrow => {
            alt_right <= base_right
                && alt_narrow <= base_narrow
                && (alt_right < base_right || alt_narrow < base_narrow)
        }
    };
    if !better {
        return Err(AvoidDeclineReason::NotFewerHazards);
    }
    Ok(())
}

/// `dc_avoid_offer_eval` decision for a waiting result (`now` < deadline and tracking are
/// checked by the caller first). Order: graph version (both), legal / complete,
/// [`check_alternative`] (a) then (b), detour cap.
pub fn build_offer(
    req_id: &str,
    target: &AvoidTarget,
    graph_version: &str,
    facts: &CandidateFacts,
    base: &CandidateFacts,
    policy: &DetourPolicy,
    tight: bool,
) -> Result<AvoidOffer, AvoidDeclineReason> {
    if facts.graph_version != graph_version || base.graph_version != graph_version {
        return Err(AvoidDeclineReason::GraphMismatch);
    }
    if !facts.legal || !facts.complete {
        return Err(AvoidDeclineReason::NotLegalOrComplete);
    }
    check_alternative(target, facts, base)?;
    if !policy.within(target.base_eta_ms, facts.eta_ms, tight) {
        return Err(AvoidDeclineReason::OverDetourCap);
    }
    let delta = i64::try_from(facts.eta_ms)
        .unwrap_or(i64::MAX)
        .saturating_sub(i64::try_from(target.base_eta_ms).unwrap_or(i64::MAX));
    Ok(AvoidOffer {
        // TODO(abi-v1): id formats are provisional. alt_route_id is the search's req_id,
        // the key Kotlin holds the route body by (the `commit` names it).
        offer_id: format!("avoid-{req_id}"),
        alt_route_id: req_id.to_owned(),
        delta_eta_ms: delta,
        decision_deadline_monotonic_ms: target.deadline_mono_ms,
        summary: AvoidSummary {
            template_id: AVOID_TEMPLATE_ID.to_owned(),
            delta_eta_ms: delta,
            avoided: avoided_delta(base, facts),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_edge_pair_cannot_be_confirmed() {
        let f: CandidateFacts = serde_json::from_str(include_str!(
            "../../../../schema/fixtures/valid/candidate-facts.min.json"
        ))
        .unwrap();
        let mut base = f.clone();
        base.counts.right_unprotected = f.counts.right_unprotected + 1;
        base.narrow_m.confirmed = f.narrow_m.confirmed + f.narrow_m.inferred;
        let mut alt = f;
        alt.junctions.clear();
        let key = RouteKey {
            trip_id: "t".into(),
            trip_revision: contracts::U64Str(1),
            route_revision: contracts::U64Str(1),
            graph_version: "g".into(),
        };
        let mut t = AvoidTarget {
            maneuver_id: ManeuverId {
                route_key: key.clone(),
                leg_index: 0,
                ordinal: 0,
            },
            route_key: key,
            deadline_mono_ms: 0,
            base_eta_ms: 0,
            kind: AvoidTargetKind::RightTurn,
            start_progress_cm: 0,
            edge_pair: None,
        };
        assert_eq!(
            check_alternative(&t, &alt, &base),
            Err(AvoidDeclineReason::TargetEdgesUnknown)
        );
        t.edge_pair = Some((1, 2));
        assert_eq!(check_alternative(&t, &alt, &base), Ok(()));
    }

    #[test]
    fn check_alternative_b_splits_by_target_kind() {
        let mut base: CandidateFacts = serde_json::from_str(include_str!(
            "../../../../schema/fixtures/valid/candidate-facts.min.json"
        ))
        .unwrap();
        base.junctions.clear();
        base.counts.right_unprotected = 1;
        base.counts.right_signal_unknown_protection = 0;
        base.counts.right_signal_unknown = 0;
        base.narrow_m.confirmed = 100;
        base.narrow_m.inferred = 0;

        let key = RouteKey {
            trip_id: "t".into(),
            trip_revision: contracts::U64Str(1),
            route_revision: contracts::U64Str(1),
            graph_version: "g".into(),
        };
        let target = |kind: AvoidTargetKind| AvoidTarget {
            maneuver_id: ManeuverId {
                route_key: key.clone(),
                leg_index: 0,
                ordinal: 0,
            },
            route_key: key.clone(),
            deadline_mono_ms: 0,
            base_eta_ms: 0,
            kind,
            start_progress_cm: 0,
            edge_pair: Some((1, 2)),
        };
        let alt = |right: u64, narrow: u64| {
            let mut a = base.clone();
            a.counts.right_unprotected = right;
            a.narrow_m.confirmed = narrow;
            a
        };

        // RightTurn: right < base && narrow <= base
        let rt = target(AvoidTargetKind::RightTurn);
        assert_eq!(check_alternative(&rt, &alt(0, 100), &base), Ok(()));
        assert_eq!(check_alternative(&rt, &alt(0, 50), &base), Ok(()));
        assert_eq!(
            check_alternative(&rt, &alt(1, 50), &base),
            Err(AvoidDeclineReason::NotFewerHazards)
        );
        assert_eq!(
            check_alternative(&rt, &alt(0, 101), &base),
            Err(AvoidDeclineReason::NotFewerHazards)
        );

        // Narrow: narrow < base && right <= base
        let nw = target(AvoidTargetKind::Narrow);
        assert_eq!(check_alternative(&nw, &alt(1, 99), &base), Ok(()));
        assert_eq!(check_alternative(&nw, &alt(0, 99), &base), Ok(()));
        assert_eq!(
            check_alternative(&nw, &alt(0, 100), &base),
            Err(AvoidDeclineReason::NotFewerHazards)
        );
        assert_eq!(
            check_alternative(&nw, &alt(2, 50), &base),
            Err(AvoidDeclineReason::NotFewerHazards)
        );

        // RightTurnAndNarrow: neither worsens, at least one strictly improves
        let both = target(AvoidTargetKind::RightTurnAndNarrow);
        assert_eq!(check_alternative(&both, &alt(0, 100), &base), Ok(()));
        assert_eq!(check_alternative(&both, &alt(1, 99), &base), Ok(()));
        assert_eq!(
            check_alternative(&both, &alt(1, 100), &base),
            Err(AvoidDeclineReason::NotFewerHazards)
        );
        assert_eq!(
            check_alternative(&both, &alt(0, 101), &base),
            Err(AvoidDeclineReason::NotFewerHazards)
        );
        assert_eq!(
            check_alternative(&both, &alt(2, 50), &base),
            Err(AvoidDeclineReason::NotFewerHazards)
        );
    }

    #[test]
    fn detour_cap_formula() {
        let p = DetourPolicy::default();
        // short (< 30 min): min(180 s, base × 0.35)
        assert_eq!(p.cap_ms(600_000, false), 180_000);
        assert_eq!(p.cap_ms(300_000, false), 105_000);
        assert_eq!(p.cap_ms(1_799_999, false), 180_000);
        // long: min(900 s, base × 0.15, base × 0.35)
        assert_eq!(p.cap_ms(1_800_000, false), 270_000);
        assert_eq!(p.cap_ms(7_200_000, false), 900_000);
        // tight: × 0.5
        assert_eq!(p.cap_ms(600_000, true), 90_000);
        assert!(p.within(600_000, 780_000, false));
        assert!(!p.within(600_000, 780_001, false));
        assert!(p.within(600_000, 500_000, false));

        // user max_detour_ratio_permille (03 §3.2 / §5, 07 §1): only tightens, 1000..=1350
        assert_eq!(p.with_user_max_ratio_permille(None), p);
        assert_eq!(p.with_user_max_ratio_permille(Some(1_350)), p);
        let p1100 = p.with_user_max_ratio_permille(Some(1_100));
        assert_eq!(p1100.ratio_cap_permille, 1_100);
        // 600 s * 0.10 = 60 s < short_cap 180 s
        assert_eq!(p1100.cap_ms(600_000, false), 60_000);
        // tight halves it -> 30 s
        assert_eq!(p1100.cap_ms(600_000, true), 30_000);
        // 1000 (0% extra time): only same or faster passes
        let p1000 = p.with_user_max_ratio_permille(Some(1_000));
        assert_eq!(p1000.cap_ms(600_000, false), 0);
        assert!(p1000.within(600_000, 600_000, false));
        assert!(!p1000.within(600_000, 600_001, false));
        // never relaxes a stricter policy cap
        let strict = DetourPolicy {
            ratio_cap_permille: 1_150,
            ..p
        };
        assert_eq!(
            strict
                .with_user_max_ratio_permille(Some(1_300))
                .ratio_cap_permille,
            1_150
        );
    }

    #[test]
    fn avoided_delta_computes_saturated_non_negative_reductions() {
        let mut base: CandidateFacts = serde_json::from_str(include_str!(
            "../../../../schema/fixtures/valid/candidate-facts.min.json"
        ))
        .unwrap();
        base.counts.right_unprotected = 2;
        base.counts.right_signal_unknown_protection = 1;
        base.counts.right_signal_unknown = 1;
        base.narrow_m.confirmed = 120;
        base.narrow_m.inferred = 45;

        let mut alt = base.clone();
        alt.counts.right_unprotected = 1;
        alt.counts.right_signal_unknown_protection = 0;
        alt.counts.right_signal_unknown = 0;
        alt.narrow_m.confirmed = 30;
        alt.narrow_m.inferred = 15;

        assert_eq!(
            avoided_delta(&base, &alt),
            Avoided {
                unprotected_right: 3,
                narrow_m: 120,
            }
        );

        // Floor at 0 when alt has more hazards than base (no underflow)
        assert_eq!(
            avoided_delta(&alt, &base),
            Avoided {
                unprotected_right: 0,
                narrow_m: 0,
            }
        );

        // Saturate at u8::MAX and u32::MAX on extreme reductions
        let mut huge_base = base.clone();
        huge_base.counts.right_unprotected = 500;
        huge_base.narrow_m.confirmed = u64::from(u32::MAX) + 100;
        huge_base.narrow_m.inferred = 50;
        let mut zero_alt = base;
        zero_alt.counts.right_unprotected = 0;
        zero_alt.counts.right_signal_unknown_protection = 0;
        zero_alt.counts.right_signal_unknown = 0;
        zero_alt.narrow_m.confirmed = 0;
        zero_alt.narrow_m.inferred = 0;
        assert_eq!(
            avoided_delta(&huge_base, &zero_alt),
            Avoided {
                unprotected_right: u8::MAX,
                narrow_m: u32::MAX,
            }
        );
    }

    fn spans(ids: &[u64], start: u32, len: u32) -> Vec<(u64, u32, u32)> {
        ids.iter()
            .enumerate()
            .map(|(i, id)| {
                let i = i as u32;
                (*id, start + i * len, start + (i + 1) * len)
            })
            .collect()
    }

    #[test]
    fn divergence_point_rules() {
        // original A B1 B2 C, edges of 100; search started at 150 (in B1)
        let orig = spans(&[1, 2, 3, 4], 0, 100);
        // avoid: B1 (partial 50) B2 D → diverges at its own along 150 (original along 300)
        let avoid = vec![(2, 0, 50), (3, 50, 150), (9, 150, 250)];
        assert_eq!(divergence_cm(&orig, &avoid, 150), Some(150));
        assert_eq!(divergence_on_original_cm(&orig, &avoid, 150), Some(300));
        // first edge not ahead of the start position (B1 ended at 200 <= 200)
        assert_eq!(divergence_cm(&orig, &avoid, 200), None);
        // not found
        assert_eq!(divergence_cm(&orig, &[(7, 0, 50)], 150), None);
        // found twice ahead (loop) → unknown
        let looped = spans(&[1, 2, 3, 2, 5], 0, 100);
        assert_eq!(divergence_cm(&looped, &avoid, 150), None);
        // an occurrence behind the start position does not count
        let behind = spans(&[2, 2, 3, 4], 0, 100);
        assert_eq!(divergence_cm(&behind, &avoid, 150), Some(150));
        // identical → unknown; avoid longer than the original → first extra edge
        assert_eq!(divergence_cm(&orig, &[(2, 0, 50), (3, 50, 150)], 150), None);
        let longer = vec![(3, 0, 50), (4, 50, 150), (8, 150, 200)];
        assert_eq!(divergence_cm(&orig, &longer, 250), Some(150));
        assert_eq!(divergence_cm(&orig, &[], 0), None);
    }
}
