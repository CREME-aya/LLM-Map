//! `dc_session` state. Single-threaded: called only from the NavigationSession actor.

use crate::align::{AlignConfig, AlignStats, Aligner, FixResult, Mode};
use crate::avoid::{
    self, AvoidConfig, AvoidState, AvoidTarget, Consent, DetourPolicy, OverrideUndoMeta,
    UndoReturn, UndoState, UndoWindow,
};
use crate::command_line::{self, Command, JpRef, OvrArgs};
use crate::history::{self, HistoryConfig, HistoryScheduler, PoiState, StepContext};
use crate::horizon::{arrived, eta_range, EtaFactors, HorizonFrames};
use crate::planner::{
    CommitGate, Effects, PlanCommitState, PlanSearch, SearchLimits, SearchPlanner,
};
use crate::rank;
use crate::route::LoadedRoute;
use crate::voice::{
    ms_to_signed_s, RouteChangeReason, VoiceConfig, VoiceScheduler, TEMPLATE_AVOID_CHIP,
    TEMPLATE_OVERRIDE_CONFIRM,
};
use contracts::facts::{
    AvoidDeclineReason, AvoidOfferEvalRequest, AvoidOfferEvalResult, CandidateFacts,
};
use contracts::horizon::{HorizonStatus, ManeuverHorizon, ManeuverId, UPCOMING_MAX};
use contracts::override_types::{
    Detour, IntentContract, JunctionMode, JunctionPreference, OverrideAction,
    PersonalRoutingOverride, RejectCode, SchemaV1, ValidateOverrideRequest, ValidateOverrideResult,
    Weights,
};
use contracts::plan::{AvoidTransition, PlanCandidates, PlanCandidatesRequest, TripPlanSnapshot};
use contracts::rank::{
    DetourPolicyConfig, L3LevelScale, PenaltyPolicy, L2_PENALTY_PERMILLE_MAX,
    L2_PENALTY_PERMILLE_MIN, MAX_DETOUR_RATIO_PERMILLE_MAX, MAX_DETOUR_RATIO_PERMILLE_MIN,
};
use contracts::route::{RouteCommitRequest, RouteCommitResult, SessionResume};
use contracts::tick::{
    DismissReason, DistanceClass, EventBody, Fix, LogEvent, PlannerCmd, SaveForLaterReason,
    SearchPriority, TapAction, TextClass, ThermalStatus, TickInput, TickOutput, UiCmd, VoiceCmd,
    VoiceParamValue, VoicePriority,
};
use contracts::{ErrorCode, RouteKey};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

/// `dc_session_new` config. TODO(abi-v1): config contents are not specified anywhere;
/// the provisional search limits (03 §3.1 / 07 §1) and the off-route thresholds (07 §1,
/// 04 §3.1: policy values, not per route) can be overridden, each defaulting to the 07 §1
/// initial value. Unknown fields are rejected.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SessionConfig {
    /// Native watchdog limit from each `start`, short / long distance (5 s / 10 s).
    pub watchdog_short_ms: u64,
    pub watchdog_long_ms: u64,
    /// Comparison budget from the plan start, short / long distance (3 s / 8 s).
    pub comparison_budget_short_ms: u64,
    pub comparison_budget_long_ms: u64,
    /// Lateral tolerance for "on the route" (cm; 3000 = 30 m, provisional).
    pub lateral_tol_cm: u32,
    /// Heading tolerance (degrees; 60, provisional), compared in centidegrees.
    pub heading_tol_deg: u16,
    /// Below this speed the bearing is not used (cm/s; 140 = 1.4 m/s).
    pub heading_min_speed_cm_s: u32,
    /// Consecutive valid off-route fixes to confirm off-route; also the number of
    /// consecutive low-accuracy fixes that make the position uncertain (3, provisional).
    pub confirm_fixes: u32,
    /// Fixes with `acc_cm` above this are not used (default: `lateral_tol_cm`).
    pub max_acc_cm: Option<u32>,
    /// Fix freshness limit (ms; 07 §1: 2.5 s).
    pub fix_stale_ms: u64,
    /// How long a reroute / explicit-plan ok returned while `uncertain` is held for a
    /// later commit (ms; 04 §3 / 07 §1: 10 s, provisional).
    pub commit_hold_ms: u64,
    /// `eta_range_ms` factors in per-mille of the remaining time (04 §2.2, provisional:
    /// earliest 850 = × 0.85, latest 1250 = × 1.25; no basis yet, Gate 2 / 3 calibrate).
    pub eta_earliest_permille: u32,
    pub eta_latest_permille: u32,
    /// Driving-time avoid-chip look-ahead (04 §4.3 item 6 / 03 §3.1: off by default until
    /// the stop latency is measured).
    pub avoid_chip_lookahead: bool,
    /// Avoid-chip compute budget (ms; 07 §1: 1.5 s, provisional).
    pub avoid_budget_ms: u64,
    /// Avoid-chip decision deadline before the branch (ms; 07 §1: 20 s), from `earliest`.
    pub avoid_deadline_before_ms: u64,
    /// "到達約 120 秒前" avoid-chip trigger (ms; 04 §4.3), compared with `earliest`.
    pub avoid_trigger_eta_ms: u64,
    /// "戻して" window after consent (ms; 04 §4.3 item 3: 5 s).
    pub avoid_undo_window_ms: u64,
    /// "到達約 60 秒前" P2 `avoid_chip` preannouncement lead time (ms; 04 §4.3 / 05 §5.1, provisional).
    pub avoid_voice_lead_ms: u64,
    /// Maximum P2 `avoid_chip` voice preannouncements per trip (5; 04 §4.3 / 05 §5.1 / 07 §1, provisional).
    pub avoid_voice_max_per_trip: u32,
    /// Soft-mode / drive-start speed threshold (cm/s; 07 §1: 8 km/h = 222 cm/s, provisional).
    pub drive_start_speed_cm_s: u32,
    /// Continuous duration at `>= drive_start_speed_cm_s` before drive-start closes the plan
    /// commit window (ms; 07 §1: 3 s = 3000 ms, provisional).
    pub drive_start_hold_ms: u64,
    /// P3 history commentary corridor far bound ahead of POI (cm; 05 §6.2: 2 km, provisional).
    pub p3_corridor_far_cm: u32,
    /// P3 history commentary corridor near bound ahead of POI (cm; 05 §6.2: 0.5 km, provisional).
    pub p3_corridor_near_cm: u32,
    /// P3 max duration in `Pending` before expiring (ms; 05 §6.2: 30 s, provisional).
    pub p3_pending_timeout_ms: u64,
    /// P3 minimum interval between utterance starts (ms; 05 §6.2: 5 min, provisional).
    pub p3_min_interval_ms: u64,
    /// Estimated TTS preparation time for P3 available window (ms; 05 §6.2: 800 ms, provisional).
    pub p3_tts_prep_ms: u64,
    /// Safety margin before P1 deadline / complex window (ms; 05 §6.2: 5 s, provisional).
    pub p3_safety_margin_ms: u64,
    /// Window after `Completed` / `Interrupted` for L3 `BMK` (ms; 05 §6.2: 60 s, provisional).
    pub p3_bmk_window_ms: u64,
    /// Minimum `score_ms` improvement required for an L3 override alternative to be offered
    /// (ms; 03 §4.2 / 07 §1: 30 s = 30,000 ms, provisional).
    pub override_min_improvement_ms: u64,
    /// Lifetime of an L3 override utterance / confirmation screen (ms; 03 §4.2: 30 s = 30,000 ms).
    pub override_expiry_ms: u64,
    /// Optional `E_PANIC` session recovery payload (04 §3.2, PR #23): loads `route_bundle`
    /// directly under the given `route_key` without incrementing `route_revision` or checking
    /// `req_id`. Alignment starts in `uncertain`; P3 spoken log, `avoid_tried`, held results
    /// and plan state are not carried over.
    #[serde(default)]
    pub resume: Option<SessionResume>,
}

impl Default for SessionConfig {
    fn default() -> Self {
        let l = SearchLimits::default();
        let a = AlignConfig::default();
        let e = EtaFactors::default();
        let v = AvoidConfig::default();
        let h = HistoryConfig::default();
        Self {
            watchdog_short_ms: l.watchdog_short_ms,
            watchdog_long_ms: l.watchdog_long_ms,
            comparison_budget_short_ms: l.comparison_budget_short_ms,
            comparison_budget_long_ms: l.comparison_budget_long_ms,
            lateral_tol_cm: a.lateral_tol_cm,
            heading_tol_deg: a.heading_tol_deg,
            heading_min_speed_cm_s: a.heading_min_speed_cm_s,
            confirm_fixes: a.confirm_fixes,
            max_acc_cm: None,
            fix_stale_ms: a.fix_stale_ms,
            commit_hold_ms: l.commit_hold_ms,
            eta_earliest_permille: e.earliest_permille,
            eta_latest_permille: e.latest_permille,
            avoid_chip_lookahead: v.enabled,
            avoid_budget_ms: v.budget_ms,
            avoid_deadline_before_ms: v.deadline_before_ms,
            avoid_trigger_eta_ms: v.trigger_eta_ms,
            avoid_undo_window_ms: v.undo_window_ms,
            avoid_voice_lead_ms: v.voice_lead_ms,
            avoid_voice_max_per_trip: v.voice_max_per_trip,
            drive_start_speed_cm_s: 222,
            drive_start_hold_ms: 3_000,
            p3_corridor_far_cm: h.corridor_far_cm,
            p3_corridor_near_cm: h.corridor_near_cm,
            p3_pending_timeout_ms: h.pending_timeout_ms,
            p3_min_interval_ms: h.min_interval_ms,
            p3_tts_prep_ms: h.tts_prep_ms,
            p3_safety_margin_ms: h.safety_margin_ms,
            p3_bmk_window_ms: h.bmk_window_ms,
            override_min_improvement_ms: 30_000,
            override_expiry_ms: 30_000,
            resume: None,
        }
    }
}

impl SessionConfig {
    pub fn align(&self) -> AlignConfig {
        AlignConfig {
            lateral_tol_cm: self.lateral_tol_cm,
            heading_tol_deg: self.heading_tol_deg,
            heading_min_speed_cm_s: self.heading_min_speed_cm_s,
            confirm_fixes: self.confirm_fixes,
            max_acc_cm: self.max_acc_cm.unwrap_or(self.lateral_tol_cm),
            fix_stale_ms: self.fix_stale_ms,
        }
    }

    fn validate(&self) -> Result<(), String> {
        if self.confirm_fixes == 0 {
            return Err("confirm_fixes must be >= 1".into());
        }
        if self.heading_tol_deg > 180 {
            return Err("heading_tol_deg must be <= 180".into());
        }
        if self.eta_earliest_permille > 1_000 || self.eta_latest_permille < 1_000 {
            return Err("eta factors need earliest_permille <= 1000 <= latest_permille".into());
        }
        if self.p3_corridor_far_cm < self.p3_corridor_near_cm {
            return Err("p3_corridor_far_cm must be >= p3_corridor_near_cm".into());
        }
        Ok(())
    }

    pub fn history(&self) -> HistoryConfig {
        HistoryConfig {
            corridor_far_cm: self.p3_corridor_far_cm,
            corridor_near_cm: self.p3_corridor_near_cm,
            pending_timeout_ms: self.p3_pending_timeout_ms,
            min_interval_ms: self.p3_min_interval_ms,
            tts_prep_ms: self.p3_tts_prep_ms,
            safety_margin_ms: self.p3_safety_margin_ms,
            bmk_window_ms: self.p3_bmk_window_ms,
        }
    }

    pub fn eta_factors(&self) -> EtaFactors {
        EtaFactors {
            earliest_permille: self.eta_earliest_permille,
            latest_permille: self.eta_latest_permille,
        }
    }

    pub fn avoid(&self) -> AvoidConfig {
        AvoidConfig {
            enabled: self.avoid_chip_lookahead,
            budget_ms: self.avoid_budget_ms,
            deadline_before_ms: self.avoid_deadline_before_ms,
            trigger_eta_ms: self.avoid_trigger_eta_ms,
            undo_window_ms: self.avoid_undo_window_ms,
            voice_lead_ms: self.avoid_voice_lead_ms,
            voice_max_per_trip: self.avoid_voice_max_per_trip,
        }
    }

    fn limits(&self) -> SearchLimits {
        SearchLimits {
            watchdog_short_ms: self.watchdog_short_ms,
            watchdog_long_ms: self.watchdog_long_ms,
            comparison_budget_short_ms: self.comparison_budget_short_ms,
            comparison_budget_long_ms: self.comparison_budget_long_ms,
            commit_hold_ms: self.commit_hold_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreError {
    pub code: ErrorCode,
    pub msg: String,
}

impl CoreError {
    pub fn new(code: ErrorCode, msg: impl Into<String>) -> Self {
        Self {
            code,
            msg: msg.into(),
        }
    }
}

/// Thermal state collapsed in Rust: `critical | emergency | shutdown` → one level (#44 item 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ThermalLevel {
    None,
    Light,
    Moderate,
    Severe,
    CriticalOrAbove,
}

impl From<ThermalStatus> for ThermalLevel {
    fn from(s: ThermalStatus) -> Self {
        match s {
            ThermalStatus::None => Self::None,
            ThermalStatus::Light => Self::Light,
            ThermalStatus::Moderate => Self::Moderate,
            ThermalStatus::Severe => Self::Severe,
            ThermalStatus::Critical | ThermalStatus::Emergency | ThermalStatus::Shutdown => {
                Self::CriticalOrAbove
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CommitSource {
    /// Rust emitted `planner_cmds: commit{req_id, route_key}` (reroute / avoid_chip /
    /// override / undo / ad-hoc explicit_plan).
    Issued(RouteChangeReason),
    /// User selected an `ok` candidate of the current plan (`Plan.ok_searches`).
    PlanCandidate {
        trip_id: String,
        trip_revision: contracts::U64Str,
        graph_version: String,
    },
}

/// Metadata for a pending L3 override route search / confirmation (03 §4.2).
#[derive(Debug, Clone, PartialEq)]
pub struct OverrideTarget {
    pub override_id: String,
    pub confirm_screen_id: String,
    pub route_key: RouteKey,
    pub expires_at_mono_ms: u64,
    pub w_right: u64,
    pub w_narrow: u64,
    pub w_merge: u64,
    pub prev_l3_weights: Weights,
    pub new_l3_weights: Weights,
    pub prev_detour: Detour,
    pub new_detour: Detour,
    pub prev_detour_expires_at_mono_ms: Option<u64>,
    pub new_detour_expires_at_mono_ms: Option<u64>,
    pub max_detour_ratio_permille: Option<u64>,
    pub has_jp_next: bool,
    pub jp_edge_pair: Option<(u64, u64)>,
    /// Branch decision deadline (`next_ref.deadline_mono_ms`, 20 s before the branch) when
    /// `jp=next` was specified; enforced through search, evaluation, withdrawal, and consent.
    pub jp_deadline_mono_ms: Option<u64>,
    pub start_progress_cm: u32,
}

impl OverrideTarget {
    /// True once either the 30 s override deadline (`>`) or the `jp=next` branch decision
    /// deadline (`>=`) has passed.
    pub fn is_expired(&self, t: u64) -> bool {
        t > self.expires_at_mono_ms || self.jp_deadline_mono_ms.is_some_and(|d| t >= d)
    }

    /// Earliest monotonic instant at which this target becomes expired.
    pub fn expiry_wake_mono_ms(&self) -> u64 {
        let base = self.expires_at_mono_ms.saturating_add(1);
        self.jp_deadline_mono_ms.map_or(base, |d| base.min(d))
    }
}

/// Lifecycle of an L3 override that requires a route search (03 §4.2):
/// `Queued` (from `dc_validate_override`) → `WaitingSlot` / `Searching` (`start{priority: override}`)
/// → `Ready` (`evaluate_offer`) → `Confirming` (`show_confirm`, waiting for dict "はい" / `user_tap{confirm}`).
#[derive(Debug, Clone, PartialEq)]
pub enum OverrideState {
    Idle,
    Queued {
        target: OverrideTarget,
    },
    WaitingSlot {
        target: OverrideTarget,
    },
    Searching {
        req_id: String,
        target: OverrideTarget,
    },
    Ready {
        req_id: String,
        target: OverrideTarget,
    },
    Confirming {
        req_id: String,
        target: OverrideTarget,
        /// Utterance token of P2 `override_confirm` emitted alongside `show_confirm`.
        voice_token: Option<String>,
    },
}

impl OverrideState {
    pub fn target(&self) -> Option<&OverrideTarget> {
        match self {
            Self::Idle => None,
            Self::Queued { target }
            | Self::WaitingSlot { target }
            | Self::Searching { target, .. }
            | Self::Ready { target, .. }
            | Self::Confirming { target, .. } => Some(target),
        }
    }
}

/// Validation and L3-state metadata for an issued override `commit{req_id}` that has not
/// yet been settled by `dc_route_commit` or withdrawn by `cancel_commit` (03 §4.2).
/// Retained independently of `Session::undo` so an expired undo attempt (> 5 s) never
/// drops the divergence check or the new L3 weights/detour installation.
#[derive(Debug, Clone, PartialEq)]
struct PendingOverrideCommit {
    offer_id: String,
    start_progress_cm: u32,
    meta: OverrideUndoMeta,
}

#[derive(Debug)]
pub struct Session {
    planner: SearchPlanner,
    last_now_mono_ms: Option<u64>,
    current_route_key: Option<RouteKey>,
    thermal: ThermalLevel,
    align_cfg: AlignConfig,
    /// Geometry of the current route (set by `route_commit`).
    route: Option<LoadedRoute>,
    aligner: Aligner,
    finished: bool,
    frames: HorizonFrames,
    /// `at_mono_ms` of the latest fix used (horizon `sampled_at_monotonic_ms`).
    last_fix_at: Option<u64>,
    /// Latest non-out-of-order `Fix` received (attached to `start{priority: override}`, 03 §4.2).
    last_fix: Option<Fix>,
    avoid_cfg: AvoidConfig,
    detour: DetourPolicy,
    avoid: AvoidState,
    /// Maneuvers of the current route an avoid chip was tried for (once each).
    avoid_tried: Vec<ManeuverId>,
    /// Directed `(edge_in, edge_out)` transitions accepted by the user in pre-departure
    /// comparison (04 §4.3 item 5, provisional): excluded from driving-time avoid-chip offers
    /// while badges stay shown. Persists across reroute and undo while `trip_id` and
    /// `graph_version` match; replaced by a `dc_route_commit` carrying
    /// `accepted_avoid_transitions`, and reset on a different trip or `graph_version`.
    accepted_avoid_transitions: BTreeSet<(u64, u64)>,
    /// Number of P2 `avoid_chip` preannouncements emitted in this session/trip (persists
    /// across reroute / avoid / override / undo commits; capped at `avoid_cfg.voice_max_per_trip`).
    avoid_voice_count: u32,
    /// Earliest future monotonic instant when the current `AvoidState::Offered` reaches its
    /// 60 s voice preannouncement lead time (for `next_wake_mono_ms`).
    avoid_voice_wake_ms: Option<u64>,
    /// Pending L3 override route search / confirmation state (03 §4.2).
    override_state: OverrideState,
    /// Active L3 weights and detour applied to the session (updated on override commit / undo).
    active_l3_weights: Weights,
    active_detour: Detour,
    /// Monotonic deadline (`expires_at_mono_ms`, inclusive) after which `active_detour == Detour::Tight`
    /// automatically reverts to `Detour::Standard`. `None` when `active_detour == Detour::Standard`.
    active_detour_expires_at_mono_ms: Option<u64>,
    next_override_seq: u64,
    override_min_improvement_ms: u64,
    override_expiry_ms: u64,
    /// "戻して" state of the last consent (03 §3.1, §4.2).
    undo: UndoState,
    /// UiCmds raised outside `dc_tick` (a route commit removing an offer, show_confirm, etc.),
    /// sent with the next tick.
    pending_ui: Vec<UiCmd>,
    /// Voice / planner commands raised outside `dc_tick` (`CXL` / override eval / divergence refusal),
    /// sent with the next tick.
    pending_voice: Vec<VoiceCmd>,
    pending_planner: Vec<PlannerCmd>,
    pending_log: Vec<LogEvent>,
    /// `commit{req_id, route_key}` Rust emitted and `dc_route_commit` has not settled yet
    /// (provisional req_id check, proposed to the team). Cleared when a route is loaded:
    /// every one of them was issued against the route that was current until then.
    issued_commits: Vec<(String, RouteKey, RouteChangeReason)>,
    /// Override divergence-check and L3-weight metadata for unsettled override commits,
    /// tracked independently of the 5 s `undo` window.
    pending_override_commits: BTreeMap<String, PendingOverrideCommit>,
    /// The undo `commit` issued, its route not loaded yet (#22).
    undo_return: Option<UndoReturn>,
    /// Soft-mode / drive-start speed threshold (cm/s; 07 §1: 222 = 8 km/h, provisional).
    drive_start_speed_cm_s: u32,
    /// Continuous duration at `>= drive_start_speed_cm_s` to trigger drive-start (ms; 3000).
    drive_start_hold_ms: u64,
    /// `fix.at_mono_ms` when the current unbroken run of valid fast fixes started.
    drive_fast_since_mono_ms: Option<u64>,
    /// Latest `fix.at_mono_ms` seen by drive-start tracking (out-of-order fixes ignored).
    drive_last_fix_at_mono_ms: Option<u64>,
    /// True once drive-start threshold has been met (8 km/h for 3 s, 07 §1).
    is_driving: bool,
    /// P3 history commentary scheduler (05 §6.2).
    history: HistoryScheduler,
    /// P1 maneuver guidance & P1/P2 arbitration scheduler (05 §5, 05 §5.1).
    voice: VoiceScheduler,
    /// Latest on-route fix satisfied `lateral_cm <= lateral_tol_cm` (reset on off/low-acc/route change).
    last_fix_lateral_ok: bool,
    /// Latest on-route fix had `acc_cm <= max_acc_cm` and usable bearing (speed >= heading_min_speed_cm_s).
    last_fix_acc_and_bearing_ok: bool,
    /// Active proposal id (`override_id` or `AvoidOffer.offer_id`) captured on `asr_started`
    /// per `utterance_id`, so dict "はい" consent never transfers to a proposal that appeared
    /// or replaced the original during speech (03 §4.2, ADR-0007).
    asr_targets: BTreeMap<String, Option<String>>,
}

impl Session {
    pub fn new(config: SessionConfig) -> Self {
        Self::try_new(config).expect("invalid SessionConfig")
    }

    /// Builds a session, validating `config` and optionally loading `config.resume`
    /// (`{route_bundle, route_key}`, 04 §3.2) without incrementing `route_revision`.
    pub fn try_new(config: SessionConfig) -> Result<Self, CoreError> {
        config
            .validate()
            .map_err(|e| CoreError::new(ErrorCode::Schema, format!("config: {e}")))?;
        let align_cfg = config.align();
        let history_cfg = config.history();
        let avoid_cfg = config.avoid();
        let mut session = Self {
            planner: SearchPlanner::new(config.limits()),
            last_now_mono_ms: None,
            current_route_key: None,
            thermal: ThermalLevel::None,
            align_cfg,
            route: None,
            aligner: Aligner::new(align_cfg),
            finished: false,
            frames: HorizonFrames::new(config.eta_factors(), avoid_cfg.deadline_before_ms),
            last_fix_at: None,
            last_fix: None,
            avoid_cfg,
            detour: DetourPolicy::default(),
            avoid: AvoidState::Idle,
            avoid_tried: Vec::new(),
            accepted_avoid_transitions: BTreeSet::new(),
            avoid_voice_count: 0,
            avoid_voice_wake_ms: None,
            override_state: OverrideState::Idle,
            active_l3_weights: Weights::default(),
            active_detour: Detour::Standard,
            active_detour_expires_at_mono_ms: None,
            next_override_seq: 1,
            override_min_improvement_ms: config.override_min_improvement_ms,
            override_expiry_ms: config.override_expiry_ms,
            undo: UndoState::None,
            pending_ui: Vec::new(),
            pending_voice: Vec::new(),
            pending_planner: Vec::new(),
            pending_log: Vec::new(),
            issued_commits: Vec::new(),
            pending_override_commits: BTreeMap::new(),
            undo_return: None,
            drive_start_speed_cm_s: config.drive_start_speed_cm_s,
            drive_start_hold_ms: config.drive_start_hold_ms,
            drive_fast_since_mono_ms: None,
            drive_last_fix_at_mono_ms: None,
            is_driving: false,
            history: HistoryScheduler::new(history_cfg),
            voice: VoiceScheduler::new(VoiceConfig::default()),
            last_fix_lateral_ok: false,
            last_fix_acc_and_bearing_ok: false,
            asr_targets: BTreeMap::new(),
        };
        if let Some(resume) = config.resume {
            let mut loaded = Self::load_resume(&resume)?;
            loaded.assign_route_key(resume.route_key.clone());
            session.current_route_key = Some(loaded.route_key.clone());
            if let Some(accepted) = resume.accepted_avoid_transitions {
                session.accepted_avoid_transitions = accepted
                    .into_iter()
                    .map(|t| (t.edge_in.0, t.edge_out.0))
                    .collect();
            }
            // Load corridor POIs into fresh history scheduler (consent OFF, 0 spoken).
            session.history.on_route_changed(
                0,
                &loaded.history_pois,
                &mut session.pending_voice,
                &mut session.pending_ui,
                &mut session.pending_log,
            );
            session.voice.on_resume(&loaded.route_key);
            session.route = Some(loaded);
        }
        Ok(session)
    }

    fn load_resume(resume: &SessionResume) -> Result<LoadedRoute, CoreError> {
        if resume.route_key.route_revision.0 == 0 {
            return Err(CoreError::new(
                ErrorCode::Schema,
                "resume.route_key.route_revision must be >= 1",
            ));
        }
        let b_rk = &resume.route_bundle.route_key;
        if b_rk.trip_id != resume.route_key.trip_id
            || b_rk.trip_revision != resume.route_key.trip_revision
            || b_rk.graph_version != resume.route_key.graph_version
        {
            return Err(CoreError::new(
                ErrorCode::Schema,
                "resume.route_bundle.route_key does not match resume.route_key",
            ));
        }
        if b_rk.route_revision.0 != 0 && b_rk.route_revision != resume.route_key.route_revision {
            return Err(CoreError::new(
                ErrorCode::Schema,
                format!(
                    "resume.route_bundle.route_key.route_revision must be \"0\" or \"{}\", got \"{}\"",
                    resume.route_key.route_revision.0, b_rk.route_revision.0
                ),
            ));
        }
        LoadedRoute::load(&resume.route_bundle)
            .map_err(|e| CoreError::new(ErrorCode::Schema, format!("resume.route_bundle: {e}")))
    }

    pub fn from_json(config_json: &[u8]) -> Result<Self, CoreError> {
        let cfg: SessionConfig = serde_json::from_slice(config_json)
            .map_err(|e| CoreError::new(ErrorCode::Schema, format!("config: {e}")))?;
        Self::try_new(cfg)
    }

    pub fn aligner(&self) -> &Aligner {
        &self.aligner
    }

    pub fn align_stats(&self) -> AlignStats {
        self.aligner.stats()
    }

    pub fn route(&self) -> Option<&LoadedRoute> {
        self.route.as_ref()
    }

    pub fn frame_seq(&self) -> u64 {
        self.frames.frame_seq()
    }

    /// `horizon.status` at `now` (`None` without route geometry).
    pub fn horizon_status(&self, now: u64) -> Option<HorizonStatus> {
        self.route.as_ref()?;
        Some(if self.finished {
            HorizonStatus::Finished
        } else if self.aligner.off_confirmed() {
            if self.planner.reroute_in_slot() {
                HorizonStatus::Rerouting
            } else {
                HorizonStatus::OffRoute
            }
        } else if self.aligner.tracking(now) {
            HorizonStatus::Tracking
        } else {
            HorizonStatus::Uncertain
        })
    }

    /// Remaining ETA on the current route at `now` (ms), only while tracking.
    pub fn remaining_eta_ms(&self, now: u64) -> Option<u32> {
        let r = self.route.as_ref()?;
        if self.horizon_status(now) != Some(HorizonStatus::Tracking) {
            return None;
        }
        self.aligner.progress_cm().map(|p| r.remaining_ms(p))
    }

    /// Reroute and ad-hoc explicit plan results may commit while tracking, off route,
    /// or rerouting (03 §3.1 / 04 §3). Without geometry there is no horizon to gate on.
    /// `uncertain` holds a result (planner `release_held`), `finished` drops it.
    fn commit_gate(&self, now: u64) -> CommitGate {
        match self.horizon_status(now) {
            Some(HorizonStatus::Uncertain) => CommitGate::Hold,
            Some(HorizonStatus::Finished) => CommitGate::Denied,
            _ => CommitGate::Allowed,
        }
    }

    /// The remaining ETA the planner uses for the distance class of searches outside a
    /// plan: valid only while tracking the current route (otherwise invalidated → long).
    fn refresh_eta(&mut self, now: u64) {
        match (self.remaining_eta_ms(now), &self.current_route_key) {
            (Some(ms), Some(k)) => self.planner.set_route_eta(k.clone(), u64::from(ms) / 1000),
            _ => self.planner.invalidate_route_eta(),
        }
    }

    pub fn planner(&self) -> &SearchPlanner {
        &self.planner
    }

    pub fn thermal(&self) -> ThermalLevel {
        self.thermal
    }

    pub fn history_consent(&self) -> bool {
        self.history.consent()
    }

    pub fn history_poi_state(&self, poi_id: &str) -> Option<&PoiState> {
        self.history.poi_state(poi_id)
    }

    pub fn history_has_spoken(&self, poi_id: &str) -> bool {
        self.history.has_spoken(poi_id)
    }

    pub fn history_spoken_count(&self) -> usize {
        self.history.spoken_count()
    }

    /// Test hook: replaces the current route key without geometry (stands in for a
    /// `dc_route_commit` in planner tests). Any loaded geometry is dropped.
    #[doc(hidden)]
    pub fn set_current_route_key(&mut self, key: RouteKey) {
        let same_trip_and_graph = self.current_route_key.as_ref().is_some_and(|cur| {
            cur.trip_id == key.trip_id && cur.graph_version == key.graph_version
        });
        if !same_trip_and_graph {
            self.accepted_avoid_transitions.clear();
        }
        self.current_route_key = Some(key);
        self.route = None;
        self.aligner = Aligner::new(self.align_cfg);
        self.finished = false;
        self.frames.reset_route();
        self.last_fix_at = None;
        self.last_fix = None;
        self.last_fix_lateral_ok = false;
        self.last_fix_acc_and_bearing_ok = false;
        self.reset_avoid();
        self.reset_override();
        self.active_detour = Detour::Standard;
        self.active_detour_expires_at_mono_ms = None;
        self.undo = UndoState::None;
        self.issued_commits.clear();
        self.pending_override_commits.clear();
        self.undo_return = None;
        let now = self.last_now_mono_ms.unwrap_or(0);
        self.history.on_route_changed(
            now,
            &[],
            &mut self.pending_voice,
            &mut self.pending_ui,
            &mut self.pending_log,
        );
        if let Some(rk) = self.current_route_key.clone() {
            self.voice.on_route_changed(
                now,
                &rk,
                None,
                &mut self.pending_voice,
                &mut self.pending_log,
            );
        }
    }

    /// Test hook: records `commit{req_id, route_key}` as if a `dc_tick` had emitted it, so a
    /// test can replace the current route through `route_commit` without driving a search.
    #[doc(hidden)]
    pub fn issue_commit_for_test(&mut self, req_id: &str, route_key: RouteKey) {
        self.issued_commits
            .push((req_id.to_owned(), route_key, RouteChangeReason::Reroute));
    }

    /// Test hook: records an `ok` plan candidate on the current plan (or a synthetic ranked
    /// plan) so non-plan tests can load a first route through `route_commit` without driving
    /// a full `plan_candidates` cycle or advancing `next_req_seq`.
    #[doc(hidden)]
    pub fn record_plan_ok_for_test(&mut self, req_id: &str, route_key: RouteKey) {
        self.planner.record_plan_ok_for_test(req_id, route_key);
    }

    /// Test hook: sets the session's active L3 override weights (replaces the removed
    /// provisional `IntentContract.current_l3_weights` wire field, 03 §4.2).
    #[doc(hidden)]
    pub fn set_active_l3_weights_for_test(&mut self, weights: Weights) {
        self.active_l3_weights = weights;
    }

    /// Test hook: sets the session's active L3 detour setting and optional expiry
    /// (replaces the removed provisional `IntentContract.current_detour` wire field, 03 §4.2).
    #[doc(hidden)]
    pub fn set_active_detour_for_test(&mut self, detour: Detour, expires_at_mono_ms: Option<u64>) {
        self.active_detour = detour;
        self.active_detour_expires_at_mono_ms = match detour {
            Detour::Tight => expires_at_mono_ms,
            Detour::Standard => None,
        };
    }

    /// `commit` req_ids Rust emitted that no `dc_route_commit` has settled yet.
    pub fn issued_commits(&self) -> impl Iterator<Item = &str> {
        self.issued_commits.iter().map(|(r, _, _)| r.as_str())
    }

    /// The avoid chip state (04 §4.3).
    pub fn avoid_state(&self) -> &AvoidState {
        &self.avoid
    }

    /// Directed `(edge_in, edge_out)` transitions accepted in pre-departure comparison and
    /// excluded from driving-time avoid-chip offers (04 §4.3 item 5, provisional).
    pub fn accepted_avoid_transitions(&self) -> &BTreeSet<(u64, u64)> {
        &self.accepted_avoid_transitions
    }

    /// Number of P2 `avoid_chip` voice preannouncements spoken in this trip (04 §4.3, 05 §5.1).
    pub fn avoid_voice_count(&self) -> u32 {
        self.avoid_voice_count
    }

    /// The pending L3 override state (03 §4.2).
    pub fn override_state(&self) -> &OverrideState {
        &self.override_state
    }

    /// Active L3 weights applied to the session (03 §4.2).
    pub fn active_l3_weights(&self) -> &Weights {
        &self.active_l3_weights
    }

    /// Active L3 detour setting applied to the session (03 §4.2).
    pub fn active_detour(&self) -> Detour {
        self.active_detour
    }

    /// Inclusive monotonic deadline until which `active_detour == Detour::Tight` applies.
    pub fn active_detour_expires_at_mono_ms(&self) -> Option<u64> {
        self.active_detour_expires_at_mono_ms
    }

    fn active_detour_wake_mono_ms(&self) -> Option<u64> {
        if self.active_detour == Detour::Tight {
            self.active_detour_expires_at_mono_ms
                .map(|exp| exp.saturating_add(1))
        } else {
            None
        }
    }

    /// Reverts `active_detour` to `Detour::Standard` once the override's `expires_at_mono_ms`
    /// (inclusive) has passed or the trip has finished.
    fn expire_active_detour(&mut self, now: u64, log: &mut Vec<LogEvent>) {
        if self.active_detour != Detour::Tight {
            self.active_detour_expires_at_mono_ms = None;
            return;
        }
        let expired = self
            .active_detour_expires_at_mono_ms
            .is_some_and(|exp| now > exp);
        if expired || self.finished {
            let reason = if self.finished {
                "route_finished"
            } else {
                "expired"
            };
            self.active_detour = Detour::Standard;
            self.active_detour_expires_at_mono_ms = None;
            log.push(log_at(now, "active_detour_reset", Some(reason.to_owned())));
        }
    }

    fn reject_pending_override_commit(
        &mut self,
        now: u64,
        req_id: &str,
        offer_id: &str,
        log_what: &str,
        msg: &str,
    ) -> CoreError {
        self.issued_commits.retain(|(r, _, _)| r != req_id);
        self.pending_override_commits.remove(req_id);
        if matches!(&self.undo, UndoState::Consented(c) if c.req_id == req_id) {
            self.undo = UndoState::None;
        }
        self.speak_override_no_route(now);
        self.pending_log
            .push(log_req(now, log_what, req_id, offer_id));
        CoreError::new(ErrorCode::Stale, msg)
    }

    /// The "戻して" state of the last consent (03 §3.1).
    pub fn undo_state(&self) -> &UndoState {
        &self.undo
    }

    fn stop_p2_if_active(&mut self, token: Option<&str>) {
        if let Some(tok) = token {
            self.voice.stop_p2(tok, &mut self.pending_voice);
        }
    }

    /// A new route: the chip of the old one is gone (`dismiss{route_changed}` with the next
    /// tick when it was shown) and every maneuver may be tried again.
    fn reset_avoid(&mut self) {
        let mut stop_tok = None;
        if let AvoidState::Offered {
            offer, voice_token, ..
        } = &self.avoid
        {
            self.pending_ui.push(UiCmd::Dismiss {
                target_id: offer.offer_id.clone(),
                reason: DismissReason::RouteChanged,
            });
            stop_tok = voice_token.clone();
        }
        self.stop_p2_if_active(stop_tok.as_deref());
        self.avoid = AvoidState::Idle;
        self.avoid_tried.clear();
        self.avoid_voice_wake_ms = None;
    }

    /// A new route: any pending override confirmation is dismissed (`dismiss{route_changed}`).
    fn reset_override(&mut self) {
        let mut stop_tok = None;
        if let OverrideState::Confirming {
            target,
            voice_token,
            ..
        } = &self.override_state
        {
            self.pending_ui.push(UiCmd::Dismiss {
                target_id: target.override_id.clone(),
                reason: DismissReason::RouteChanged,
            });
            stop_tok = voice_token.clone();
        }
        self.stop_p2_if_active(stop_tok.as_deref());
        self.override_state = OverrideState::Idle;
    }

    /// Speak "この時間内では回避できる経路がありません" once (03 §4.2, 05 §5).
    fn speak_override_no_route(&mut self, at: u64) {
        if let Some(token) = self.voice.emit_p2(
            at,
            self.current_route_key.as_ref(),
            avoid::OVERRIDE_NO_ROUTE_TEMPLATE_ID,
            BTreeMap::new(),
            &mut self.pending_voice,
            &mut self.pending_log,
        ) {
            self.history.note_p2_token(&token);
        }
    }

    /// `dc_route_commit` guard (team decision 2026-11-25): `route_key` is the one from
    /// `commit{req_id, route_key}`, i.e. the current route's key when that search started.
    /// If the current route is no longer that one (replaced after the commit was issued,
    /// or none), the late route is refused with `E_STALE` and nothing is replaced, so it
    /// never reaches the horizon or voice_cmds.
    /// Only the `route_key` half of the guard (see [`Self::check_route_guard`] for the
    /// `req_id` half).
    pub fn check_route_commit(&self, route_key: &RouteKey) -> Result<(), CoreError> {
        self.check_route_key(Some(route_key))
    }

    fn check_route_key(&self, route_key: Option<&RouteKey>) -> Result<(), CoreError> {
        if self.current_route_key.as_ref() == route_key {
            Ok(())
        } else {
            Err(CoreError::new(
                ErrorCode::Stale,
                "route_key no longer matches the current route",
            ))
        }
    }

    fn classify_commit_guard(
        &self,
        req_id: &str,
        route_key: Option<&RouteKey>,
    ) -> Result<CommitSource, CoreError> {
        self.check_route_key(route_key)?;
        if let Some(k) = route_key {
            if let Some((_, _, reason)) = self
                .issued_commits
                .iter()
                .find(|(r, rk, _)| r == req_id && rk == k)
            {
                return Ok(CommitSource::Issued(*reason));
            }
        }
        if let Some(plan) = self.planner.plan() {
            if plan.ok_searches.iter().any(|s| s.req_id == req_id) {
                return match plan.commit_state {
                    PlanCommitState::Open => {
                        let Some(plan_rk) = plan.route_key.as_ref() else {
                            return Err(CoreError::new(
                                ErrorCode::Stale,
                                "plan has no route_key for candidate commit",
                            ));
                        };
                        Ok(CommitSource::PlanCandidate {
                            trip_id: plan_rk.trip_id.clone(),
                            trip_revision: plan.trip_revision.unwrap_or(plan_rk.trip_revision),
                            graph_version: plan_rk.graph_version.clone(),
                        })
                    }
                    PlanCommitState::ClosedDriving => Err(CoreError::new(
                        ErrorCode::ForbiddenWhileDriving,
                        "committing a plan candidate is forbidden while driving",
                    )),
                    PlanCommitState::Closed => Err(CoreError::new(
                        ErrorCode::Stale,
                        "plan candidate commit window is already closed",
                    )),
                };
            }
        }
        Err(CoreError::new(
            ErrorCode::Stale,
            "req_id does not name an issued commit or an ok candidate of the current plan",
        ))
    }

    /// The full `dc_route_commit` guard (02 §2.1 #9): `expected_route_key` equals the
    /// current route (`None` only when no route is committed yet), and `req_id` names either
    /// an unsettled `commit{req_id, route_key}` Rust issued for that `route_key`, or an `ok`
    /// candidate search of the current plan while its commit window is open
    /// (`E_FORBIDDEN_WHILE_DRIVING` if closed by driving, `E_STALE` otherwise).
    pub fn check_route_guard(
        &self,
        req_id: &str,
        route_key: Option<&RouteKey>,
    ) -> Result<(), CoreError> {
        self.classify_commit_guard(req_id, route_key).map(|_| ())
    }

    /// `dc_route_commit` body (02 §2.1 #9, 04 §3.1): re-checks the guard
    /// (`expected_route_key` + `req_id` → `E_STALE` / `E_FORBIDDEN_WHILE_DRIVING`, nothing
    /// replaced), validates and indexes the bundle (`E_SCHEMA`), then makes it the current
    /// route. Alignment starts over (status `uncertain` until a fix matches; the first fix
    /// is located through the spatial index). The next `dc_tick` returns the new horizon.
    ///
    /// Revision rule: the bundle always carries `route_revision` "0" (`E_SCHEMA` otherwise)
    /// and Rust assigns current + 1 (the first route of the session: 1; never reset when
    /// `trip_revision` advances). The assigned key replaces the bundle's `route_key` and
    /// every `ManeuverId.route_key` in it, and is returned in the result. While a route is
    /// current, the bundle's `trip_id` and `graph_version` must equal the current route's
    /// (06 §3: pinned while driving), and `trip_revision` must equal current or — only for a
    /// plan candidate whose plan has that `trip_revision` — equal current + 1 (`E_STALE`
    /// otherwise). Order of checks: guard (`E_STALE` / `E_FORBIDDEN_WHILE_DRIVING`), revision
    /// "0" (`E_SCHEMA`), trip_id / trip_revision / graph_version (`E_STALE`), bundle body
    /// (`E_SCHEMA`); nothing is replaced on any error.
    pub fn route_commit(
        &mut self,
        req: &RouteCommitRequest,
    ) -> Result<RouteCommitResult, CoreError> {
        let source = self.classify_commit_guard(&req.req_id, req.expected_route_key.as_ref())?;
        let bundle_key = &req.bundle.route_key;
        if bundle_key.route_revision.0 != 0 {
            return Err(CoreError::new(
                ErrorCode::Schema,
                format!(
                    "bundle route_revision must be \"0\" (Rust assigns it), got {}",
                    bundle_key.route_revision.0
                ),
            ));
        }
        if let CommitSource::PlanCandidate {
            trip_id,
            trip_revision,
            graph_version,
        } = &source
        {
            if bundle_key.trip_id != *trip_id {
                return Err(CoreError::new(
                    ErrorCode::Stale,
                    format!("bundle trip_id {} != plan {}", bundle_key.trip_id, trip_id),
                ));
            }
            if bundle_key.trip_revision != *trip_revision {
                return Err(CoreError::new(
                    ErrorCode::Stale,
                    format!(
                        "bundle trip_revision {} != plan {}",
                        bundle_key.trip_revision.0, trip_revision.0
                    ),
                ));
            }
            if bundle_key.graph_version != *graph_version {
                return Err(CoreError::new(
                    ErrorCode::Stale,
                    format!(
                        "bundle graph_version {} != plan {}",
                        bundle_key.graph_version, graph_version
                    ),
                ));
            }
        }
        let revision = match &self.current_route_key {
            None => 1,
            Some(cur) => {
                if bundle_key.trip_id != cur.trip_id {
                    return Err(CoreError::new(
                        ErrorCode::Stale,
                        format!(
                            "bundle trip_id {} != current {}",
                            bundle_key.trip_id, cur.trip_id
                        ),
                    ));
                }
                let trip_rev_ok = match &source {
                    CommitSource::Issued(_) => bundle_key.trip_revision == cur.trip_revision,
                    CommitSource::PlanCandidate { trip_revision, .. } => {
                        bundle_key.trip_revision == *trip_revision
                            && (bundle_key.trip_revision == cur.trip_revision
                                || cur.trip_revision.0.checked_add(1)
                                    == Some(bundle_key.trip_revision.0))
                    }
                };
                if !trip_rev_ok {
                    return Err(CoreError::new(
                        ErrorCode::Stale,
                        format!(
                            "bundle trip_revision {} not allowed for current {}",
                            bundle_key.trip_revision.0, cur.trip_revision.0
                        ),
                    ));
                }
                if bundle_key.graph_version != cur.graph_version {
                    return Err(CoreError::new(
                        ErrorCode::Stale,
                        format!(
                            "bundle graph_version {} != current {}",
                            bundle_key.graph_version, cur.graph_version
                        ),
                    ));
                }
                cur.route_revision
                    .0
                    .checked_add(1)
                    .ok_or_else(|| CoreError::new(ErrorCode::Stale, "route_revision exhausted"))?
            }
        };
        let mut loaded = LoadedRoute::load(&req.bundle)
            .map_err(|e| CoreError::new(ErrorCode::Schema, format!("route_bundle: {e}")))?;
        let now = self.last_now_mono_ms.unwrap_or(0);
        // 03 §4.2 item 3: for a consented L3 override, re-verify tracking status (deviation
        // or stale/uncertain alignment cannot safely apply an old-origin alternative) and
        // determine the divergence point here (CandidateFacts carries no edge sequence).
        // If not tracking or the vehicle has already reached/passed the divergence point on
        // the current route, keep the current route unchanged and notify with
        // "この時間内では回避できる経路がありません".
        let committed_override_meta =
            if let Some(pending) = self.pending_override_commits.get(&req.req_id).cloned() {
                if self.horizon_status(now) != Some(HorizonStatus::Tracking) {
                    return Err(self.reject_pending_override_commit(
                        now,
                        &req.req_id,
                        &pending.offer_id,
                        "override_commit_not_tracking",
                        "override commit requires tracking status",
                    ));
                }
                if let Some(old) = self.route.as_ref() {
                    let div_orig = avoid::divergence_on_original_cm(
                        &old.edge_spans(),
                        &loaded.edge_spans(),
                        pending.start_progress_cm,
                    );
                    let past_divergence = div_orig
                        .is_some_and(|d| self.aligner.progress_cm().is_some_and(|p| p >= d));
                    if past_divergence {
                        return Err(self.reject_pending_override_commit(
                            now,
                            &req.req_id,
                            &pending.offer_id,
                            "override_commit_past_divergence",
                            "override divergence point already passed",
                        ));
                    }
                }
                Some(pending.meta)
            } else {
                None
            };
        loaded.assign_route_key(RouteKey {
            route_revision: contracts::U64Str(revision),
            ..bundle_key.clone()
        });
        let result = RouteCommitResult {
            route_key: loaded.route_key.clone(),
            legs: req.bundle.legs.len() as u32,
            segments: loaded.segs.len() as u32,
            maneuvers: loaded.maneuvers.len() as u32,
        };
        let old_remaining_ms = self.route.as_ref().map(|old| {
            self.aligner
                .progress_cm()
                .map_or(old.eta_ms, |p| old.remaining_ms(p))
        });
        let route_change = match source {
            CommitSource::Issued(reason) => {
                let delta_eta_ms = if reason == RouteChangeReason::Undo {
                    self.undo_return
                        .as_ref()
                        .filter(|r| r.undo_req_id == req.req_id)
                        .map(|r| -r.committed_delta_eta_ms)
                        .unwrap_or_else(|| {
                            old_remaining_ms
                                .map_or(0, |old| i64::from(loaded.eta_ms) - i64::from(old))
                        })
                } else {
                    old_remaining_ms.map_or(0, |old| i64::from(loaded.eta_ms) - i64::from(old))
                };
                Some((reason, delta_eta_ms))
            }
            CommitSource::PlanCandidate { .. } => None,
        };
        let undo_delta_ms = route_change.map_or(0, |(_, d)| d);
        let undo = self.undo_window_for(&req.req_id, &loaded, undo_delta_ms);
        let mut fx = Effects::default();
        self.planner
            .on_route_changed(now, &loaded.route_key, &mut fx);
        self.pending_planner.extend(fx.planner_cmds);
        self.pending_log.extend(fx.log);
        self.planner.invalidate_route_eta();
        if matches!(source, CommitSource::PlanCandidate { .. }) {
            self.planner.close_plan_commit_committed();
        }
        let was_finished = self.finished;
        let same_trip_and_graph = self.current_route_key.as_ref().is_some_and(|cur| {
            cur.trip_id == loaded.route_key.trip_id
                && cur.graph_version == loaded.route_key.graph_version
        });
        let trip_rev_changed = self
            .current_route_key
            .as_ref()
            .is_some_and(|cur| cur.trip_revision != loaded.route_key.trip_revision);
        if let Some(accepted) = &req.accepted_avoid_transitions {
            self.accepted_avoid_transitions = accepted
                .iter()
                .map(|t| (t.edge_in.0, t.edge_out.0))
                .collect();
        } else if !same_trip_and_graph {
            self.accepted_avoid_transitions.clear();
        }
        self.current_route_key = Some(loaded.route_key.clone());
        self.history.on_route_changed(
            now,
            &loaded.history_pois,
            &mut self.pending_voice,
            &mut self.pending_ui,
            &mut self.pending_log,
        );
        self.voice.on_route_changed(
            now,
            &loaded.route_key,
            route_change,
            &mut self.pending_voice,
            &mut self.pending_log,
        );
        self.route = Some(loaded);
        self.aligner = Aligner::new(self.align_cfg);
        self.finished = false;
        self.frames.reset_route();
        self.last_fix_at = None;
        self.last_fix_lateral_ok = false;
        self.last_fix_acc_and_bearing_ok = false;
        self.reset_avoid();
        self.reset_override();
        if was_finished || trip_rev_changed {
            self.active_detour = Detour::Standard;
            self.active_detour_expires_at_mono_ms = None;
        }
        if let Some(meta) = committed_override_meta {
            self.active_l3_weights = meta.new_l3_weights;
            self.active_detour = meta.new_detour;
            self.active_detour_expires_at_mono_ms = meta.new_detour_expires_at_mono_ms;
        }
        // #22: the undo brings the original route back (the same body, by ordinal): its
        // junctions already tried stay tried, so the one just undone is not offered again.
        if let Some(r) = self.undo_return.take() {
            if req.req_id == r.undo_req_id {
                let key = &self.current_route_key;
                self.avoid_tried = r
                    .tried_before
                    .into_iter()
                    .map(|mut id| {
                        if let Some(k) = key {
                            id.route_key = k.clone();
                        }
                        id
                    })
                    .collect();
                if let Some(meta) = r.override_meta {
                    self.active_l3_weights = meta.prev_l3_weights;
                    self.active_detour = meta.prev_detour;
                    self.active_detour_expires_at_mono_ms = meta.prev_detour_expires_at_mono_ms;
                }
            }
        }
        let mut detour_log = Vec::new();
        self.expire_active_detour(now, &mut detour_log);
        self.pending_log.extend(detour_log);
        self.undo = undo;
        self.issued_commits.clear();
        self.pending_override_commits.clear();
        Ok(result)
    }

    /// The undo state after loading `loaded` (03 §3.1, team decision 2026-11-26): when this
    /// commit loads the consented avoid / override route (its `req_id` is the consent
    /// commit's, so a reroute committed against the same guard is never taken for it), the
    /// divergence point is computed once, here, from the old route and the new one and kept
    /// for "戻して". Any other commit (including the undo itself) ends the window.
    fn undo_window_for(
        &self,
        req_id: &str,
        loaded: &LoadedRoute,
        committed_delta_eta_ms: i64,
    ) -> UndoState {
        let UndoState::Consented(c) = &self.undo else {
            return UndoState::None;
        };
        let Some(old) = self.route.as_ref() else {
            return UndoState::None;
        };
        if req_id != c.req_id {
            return UndoState::None;
        }
        UndoState::Window(UndoWindow {
            offer_id: c.offer_id.clone(),
            undo_req_id: c.undo_req_id.clone(),
            route_key: loaded.route_key.clone(),
            consent_at_mono_ms: c.consent_at_mono_ms,
            divergence_cm: avoid::divergence_cm(
                &old.edge_spans(),
                &loaded.edge_spans(),
                c.start_progress_cm,
            ),
            tried_before: self.avoid_tried.clone(),
            override_meta: c.override_meta.clone(),
            committed_delta_eta_ms,
        })
    }

    /// "戻して" (`user_tap{offer_id, undo}` at `at`, or `CXL` spoken at `at`), 03 §3.1.
    /// Ok: `commit{req_id: undo_req_id, route_key: current}` pushed to `cmds` and the held
    /// result dropped. Before the avoid route is loaded (consent `commit` not settled yet):
    /// `cancel_commit{req_id}` instead (docs 836a370) — Rust stops waiting for that commit at
    /// once, so a `dc_route_commit` for it arriving later is `E_STALE`; also a success.
    /// Err: the reject code; the caller speaks the refusal.
    fn try_undo(
        &mut self,
        now: u64,
        at: u64,
        target_id: Option<&str>,
        cmds: &mut Vec<PlannerCmd>,
        log: &mut Vec<LogEvent>,
    ) -> Result<String, RejectCode> {
        let (offer_id, consent_at) = match &self.undo {
            UndoState::None => return Err(RejectCode::NoPendingTarget),
            UndoState::Consented(c) => (&c.offer_id, c.consent_at_mono_ms),
            UndoState::Window(w) => (&w.offer_id, w.consent_at_mono_ms),
        };
        if target_id.is_some_and(|t| t != offer_id) {
            return Err(RejectCode::NoPendingTarget);
        }
        if at.saturating_sub(consent_at) > self.avoid_cfg.undo_window_ms {
            self.undo = UndoState::None;
            return Err(RejectCode::NoPendingTarget);
        }
        // Consent given but the avoid route is not loaded yet: withdraw the commit.
        if let UndoState::Consented(c) = &self.undo {
            let req_id = c.req_id.clone();
            let offer_id = c.offer_id.clone();
            self.issued_commits.retain(|(r, _, _)| *r != req_id);
            self.pending_override_commits.remove(&req_id);
            let mut fx = Effects::default();
            self.planner.discard_held(at, "undo", &mut fx);
            log.append(&mut fx.log);
            cmds.push(PlannerCmd::CancelCommit {
                req_id: req_id.clone(),
            });
            log.push(log_req(at, "avoid_commit_cancelled", &req_id, &offer_id));
            self.undo = UndoState::None;
            return Ok(req_id);
        }
        let UndoState::Window(w) = &self.undo else {
            return Err(RejectCode::NoPendingTarget);
        };
        if self.current_route_key.as_ref() != Some(&w.route_key) {
            return Err(RejectCode::NoPendingTarget);
        }
        let Some(divergence) = w.divergence_cm else {
            return Err(RejectCode::NoEffect);
        };
        // uncertain (or off route): whether the divergence was passed is unknown → safe side.
        if self.horizon_status(now) != Some(HorizonStatus::Tracking) {
            return Err(RejectCode::NoEffect);
        }
        match self.aligner.progress_cm() {
            Some(p) if p < divergence => {}
            _ => return Err(RejectCode::NoEffect),
        }
        let req_id = w.undo_req_id.clone();
        let mut fx = Effects::default();
        self.planner.discard_held(at, "undo", &mut fx);
        log.append(&mut fx.log);
        cmds.push(PlannerCmd::Commit {
            req_id: req_id.clone(),
            route_key: w.route_key.clone(),
            undo_req_id: None,
        });
        log.push(log_req(at, "avoid_undo_commit", &req_id, &w.offer_id));
        self.undo_return = Some(UndoReturn {
            undo_req_id: req_id.clone(),
            tried_before: w.tried_before.clone(),
            override_meta: w.override_meta.clone(),
            committed_delta_eta_ms: w.committed_delta_eta_ms,
        });
        self.undo = UndoState::None;
        Ok(req_id)
    }

    /// The short fixed phrase for a refused "戻して" (03 §3.1, 05 §5).
    fn undo_refused(&mut self, at: u64, code: RejectCode, log: &mut Vec<LogEvent>) {
        let code_name = match code {
            RejectCode::NoEffect => "NO_EFFECT",
            _ => "NO_PENDING_TARGET",
        };
        log.push(log_at(at, "avoid_undo_refused", Some(code_name.to_owned())));
        if let Some(token) = self.voice.emit_p2(
            at,
            self.current_route_key.as_ref(),
            avoid::UNDO_UNAVAILABLE_TEMPLATE_ID,
            BTreeMap::new(),
            &mut self.pending_voice,
            log,
        ) {
            self.history.note_p2_token(&token);
        }
    }

    /// `dc_plan_candidates` Stage-1 convenience wrapper (`baseline_facts: None`,
    /// `user_requested_comparison: false`). See [`Session::plan_candidates_req`] for the full
    /// 2-stage 03 §3.1 contract.
    pub fn plan_candidates(
        &mut self,
        now_mono_ms: u64,
        eta_estimate_s: Option<u64>,
        snapshot: &TripPlanSnapshot,
    ) -> PlanCandidates {
        let req = PlanCandidatesRequest {
            now_mono_ms,
            eta_estimate_s,
            snapshot: snapshot.clone(),
            baseline_facts: None,
            user_requested_comparison: false,
            detour_policy: None,
            max_detour_ratio_permille: None,
        };
        self.plan_candidates_req(&req)
    }

    /// `dc_plan_candidates` body (02 §2.1 #5, 03 §3.1):
    /// - Stage 1 (`req.baseline_facts` is `None`): fixes `distance_class`, applies optional
    ///   `snapshot.budget.deadline_ms` (`min(class_budget_ms, deadline_ms)`, shortening only),
    ///   queues `baseline` (`c1`, `explicit_plan`) with `route_key {trip_id, trip_revision,
    ///   route_revision: "0", graph_version}` (03 §3.1), and returns the first `start` (or
    ///   immediate `rank{budget_expired}` without `start` when `deadline_ms == Some(0)`). Same
    ///   `plan_request_id` as the current plan is idempotent (keeps `distance_class`, does not
    ///   re-queue).
    /// - Stage 2 (`req.baseline_facts` is `Some(facts)`): evaluates the 3 additional-search
    ///   conditions of 03 §3.1 (`through_anchor` → `costing_variant`, capped at 5 requests /
    ///   7 accepted candidates and comparison budget). If none apply and baseline finished,
    ///   emits `rank{all_done}`. Also reopens a closed plan (`commit_state == Open`) when
    ///   `user_requested_comparison == true` to issue any unissued candidate kinds.
    pub fn plan_candidates_req(&mut self, req: &PlanCandidatesRequest) -> PlanCandidates {
        let mut fx = Effects::default();
        let mut extra_log = Vec::new();
        let now = self.clamp_now(req.now_mono_ms, &mut extra_log);
        self.refresh_eta(now);
        let snapshot = &req.snapshot;
        let route_key = RouteKey {
            trip_id: snapshot.trip_id.clone(),
            trip_revision: snapshot.trip_revision,
            route_revision: contracts::U64Str(0),
            graph_version: snapshot.graph_version.clone(),
        };
        let same_plan = self
            .planner
            .plan()
            .is_some_and(|p| p.plan_request_id == snapshot.plan_request_id);

        let (distance_class, candidates) = match &req.baseline_facts {
            None => {
                let baseline = crate::candidates::baseline_request(snapshot);
                let max_requests = snapshot
                    .budget
                    .max_requests
                    .clamp(1, crate::candidates::MAX_REQUESTS);
                let dc = self.planner.begin_plan_stage1(
                    now,
                    &snapshot.plan_request_id,
                    req.eta_estimate_s,
                    route_key,
                    PlanSearch {
                        candidate_id: baseline.candidate_id.clone(),
                        priority: baseline.priority,
                    },
                    max_requests,
                    snapshot.budget.deadline_ms,
                    req.user_requested_comparison,
                    &mut fx,
                );
                let closed = self.planner.plan().is_none_or(|p| p.searches_closed);
                let out_candidates = if same_plan || closed {
                    Vec::new()
                } else {
                    vec![baseline]
                };
                (dc, out_candidates)
            }
            Some(initial_facts) => {
                let dc = if same_plan {
                    self.planner.plan().expect("same_plan").distance_class
                } else {
                    self.planner.begin_plan_for_additional(
                        now,
                        &snapshot.plan_request_id,
                        req.eta_estimate_s,
                        route_key,
                        snapshot.budget.deadline_ms,
                        req.user_requested_comparison,
                        &mut fx,
                    )
                };
                if !same_plan && self.planner.plan().is_some_and(|p| p.searches_closed) {
                    (dc, Vec::new())
                } else {
                    let detour_cfg = req.detour_policy.unwrap_or_default();
                    let detour_policy =
                        rank::effective_detour_policy(&detour_cfg, req.max_detour_ratio_permille);
                    let plan = self.planner.plan().expect("plan initialized");
                    let user_req = plan.user_requested_comparison || req.user_requested_comparison;
                    let decision = crate::candidates::plan_additional_candidates(
                        &crate::candidates::AdditionalSearchContext {
                            snapshot,
                            initial_facts,
                            detour_policy,
                            tight: false,
                            user_requested_comparison: user_req,
                            requests_issued: plan.requests_issued,
                            accepted_candidates: plan.total_accepted_candidates(),
                            next_candidate_seq: plan.next_candidate_seq,
                            issued_avoids: &plan.issued_avoids,
                            issued_variants: &plan.issued_variants,
                            candidate_avoids: &plan.candidate_avoids,
                        },
                    );
                    let emitted = self.planner.apply_additional_plan_searches(
                        now,
                        &snapshot.plan_request_id,
                        decision.requests,
                        decision.accepted_initial_count,
                        snapshot.budget.deadline_ms,
                        user_req,
                        &mut fx,
                    );
                    (dc, emitted)
                }
            }
        };

        let out = self.finish(now, fx, extra_log);
        PlanCandidates {
            plan_request_id: snapshot.plan_request_id.clone(),
            distance_class,
            candidates,
            planner_cmds: out.planner_cmds,
            next_wake_mono_ms: out.next_wake_mono_ms,
            log: out.log,
        }
    }

    /// Map of `candidate_id -> AvoidTransition` for every `through_anchor` search issued in
    /// the current plan (03 §3.1).
    pub fn plan_through_anchor_avoids(&self) -> Option<&BTreeMap<String, AvoidTransition>> {
        self.planner.plan().map(|p| &p.candidate_avoids)
    }

    /// Verifies a `through_anchor` candidate result against its registered `avoid` transition
    /// on the current plan (03 §3.1 item 2 step 3): returns `false` if the avoided
    /// `(edge_in, edge_out)` transition is still present in `facts.junctions`.
    pub fn verify_through_anchor_candidate(
        &self,
        candidate_id: &str,
        facts: &CandidateFacts,
    ) -> bool {
        let Some(avoid) = self
            .planner
            .plan()
            .and_then(|p| p.candidate_avoids.get(candidate_id))
            .copied()
        else {
            return true;
        };
        !crate::candidates::contains_avoid_transition(facts, avoid)
    }

    /// Planner hook: fix the distance class of a plan_request without queueing candidate
    /// searches (replay tests drive the searches themselves). Same id → class kept.
    pub fn begin_plan(
        &mut self,
        now_mono_ms: u64,
        plan_request_id: &str,
        eta_estimate_s: Option<u64>,
    ) -> (DistanceClass, TickOutput) {
        let mut fx = Effects::default();
        let c = self
            .planner
            .begin_plan(now_mono_ms, plan_request_id, eta_estimate_s, &mut fx);
        (c, self.finish(now_mono_ms, fx, Vec::new()))
    }

    /// Internal hook for triggers that are not wired yet (avoid-chip look-ahead, explicit
    /// requests). Effects are returned as a TickOutput fragment so the deterministic replay
    /// tests can drive the planner. Reroutes come from the alignment inside `tick`.
    pub fn request_search(
        &mut self,
        now_mono_ms: u64,
        priority: SearchPriority,
    ) -> Result<TickOutput, CoreError> {
        let key = self
            .current_route_key
            .clone()
            .ok_or_else(|| CoreError::new(ErrorCode::Stale, "no committed route"))?;
        let mut fx = Effects::default();
        self.refresh_eta(now_mono_ms);
        self.planner
            .request(now_mono_ms, priority, key, None, &mut fx);
        Ok(self.finish(now_mono_ms, fx, Vec::new()))
    }

    /// Pure state transition: `TickInput → TickOutput`.
    pub fn tick(&mut self, input: TickInput) -> TickOutput {
        let mut fx = Effects::default();
        let mut tick_voice: Vec<VoiceCmd> = Vec::new();
        let mut extra_log: Vec<LogEvent> = Vec::new();

        // Time never goes backwards inside the core: clamp to the previous value and
        // record clock_regression (02 §2.1 / team decision 2026-11-24).
        let now = self.clamp_now(input.now_mono_ms, &mut extra_log);
        // Apply this tick's fix to alignment first so consent, undo, and search-finish
        // checks inside `input.events` see the current tracking state and progress (never
        // accepting consent on a tick whose fix confirms off-route or finishes the route).
        // Reroute requests stay after `input.events` so a finishing search can settle first.
        let tick_fix = input.fix;
        if let Some(fix) = tick_fix {
            self.on_fix_align(now, fix, &mut extra_log);
        }
        self.expire_active_detour(now, &mut extra_log);
        self.refresh_eta(now);
        let gate = self.commit_gate(now);

        let mut prev_at: Option<u64> = None;
        for ev in input.events {
            // Events must be in at_mono_ms ascending order. Not re-sorted: an out-of-order
            // event is clamped to the previous value and clock_regression is recorded.
            let raw_at = ev.at_mono_ms;
            let at = match prev_at {
                Some(p) if raw_at < p => {
                    extra_log.push(log_at(
                        p,
                        "clock_regression",
                        Some(format!("event at_mono_ms {raw_at}<{p}")),
                    ));
                    p
                }
                _ => raw_at,
            };
            prev_at = Some(at);
            // TODO(abi-v1): events later than now_mono_ms are not checked (not specified).
            match ev.body {
                EventBody::SearchFinished {
                    req_id,
                    route_key,
                    outcome,
                    facts_ref,
                    base_facts_ref,
                    ..
                } => {
                    self.planner.on_search_finished(
                        at,
                        &req_id,
                        &route_key,
                        outcome,
                        facts_ref.as_deref(),
                        base_facts_ref.as_deref(),
                        self.current_route_key.as_ref(),
                        gate,
                        &mut fx,
                    );
                    self.on_avoid_finished(now, at, &req_id, &mut fx, &mut extra_log);
                    self.on_override_finished(now, at, &req_id, &mut fx, &mut extra_log);
                }
                EventBody::UserTap { target_id, action } => {
                    self.on_user_tap(now, at, &target_id, action, &mut fx, &mut extra_log);
                }
                EventBody::AsrStarted { utterance_id } => {
                    let active_id = self.active_confirm_target_id();
                    if self.asr_targets.len() >= 16 {
                        if let Some(first) = self.asr_targets.keys().next().cloned() {
                            self.asr_targets.remove(&first);
                        }
                    }
                    self.asr_targets.insert(utterance_id, active_id);
                }
                EventBody::AsrFailed { utterance_id } => {
                    self.asr_targets.remove(&utterance_id);
                }
                EventBody::AsrResult {
                    utterance_id,
                    text_class: TextClass::Dict,
                    dict_norm: Some(norm),
                } if avoid::is_dict_yes(&norm) => {
                    let captured = self.asr_targets.remove(&utterance_id);
                    // Consent to the confirmation / offer on screen only (03 §4.2, 04 §4.3, 05 §3.2).
                    // If `asr_started` recorded the proposal active at speech start, consent
                    // never transfers to a proposal that replaced it or appeared afterwards.
                    if let OverrideState::Confirming { req_id, target, .. } = &self.override_state {
                        if let Some(expected) = &captured {
                            if expected.as_deref() != Some(target.override_id.as_str()) {
                                extra_log.push(log_req(
                                    at,
                                    "override_consent_refused",
                                    req_id,
                                    "proposal_changed",
                                ));
                                continue;
                            }
                        }
                        self.consent_override(now, at, "dict_yes", &mut fx, &mut extra_log);
                    } else if let AvoidState::Offered { req_id, offer, .. } = &self.avoid {
                        if let Some(expected) = &captured {
                            if expected.as_deref() != Some(offer.offer_id.as_str()) {
                                extra_log.push(log_req(
                                    at,
                                    "avoid_consent_refused",
                                    req_id,
                                    "proposal_changed",
                                ));
                                continue;
                            }
                        }
                        self.consent(now, at, "dict_yes", &mut fx, &mut extra_log);
                    } else {
                        extra_log.push(log_at(
                            at,
                            "dict_yes_no_target",
                            Some("NO_PENDING_TARGET".to_owned()),
                        ));
                    }
                }
                EventBody::AsrResult {
                    utterance_id,
                    text_class: TextClass::Dict,
                    dict_norm: Some(norm),
                } if avoid::is_dict_avoid_yes(&norm) => {
                    let captured = self.asr_targets.remove(&utterance_id);
                    // 05 §3.2: "回避 / 回避して" are accepted ONLY when an AvoidOffer is active;
                    // never for L3 show_confirm or any other confirmation (NO_PENDING_TARGET).
                    if let AvoidState::Offered { req_id, offer, .. } = &self.avoid {
                        if let Some(expected) = &captured {
                            if expected.as_deref() != Some(offer.offer_id.as_str()) {
                                extra_log.push(log_req(
                                    at,
                                    "avoid_consent_refused",
                                    req_id,
                                    "proposal_changed",
                                ));
                                continue;
                            }
                        }
                        self.consent(now, at, "dict_yes", &mut fx, &mut extra_log);
                    } else {
                        extra_log.push(log_at(
                            at,
                            "dict_yes_no_target",
                            Some("NO_PENDING_TARGET".to_owned()),
                        ));
                    }
                }
                EventBody::AsrResult {
                    utterance_id,
                    text_class: TextClass::Dict,
                    dict_norm: Some(norm),
                } if self.history.is_speaking() && history::is_dict_stop(&norm) => {
                    self.asr_targets.remove(&utterance_id);
                    // 05 §6.2 (94ef3b6 / fffd429): while P3 is Speaking, P3_STOP phrases
                    // ("やめて" / "止めて" / "とめて" / "ストップ") stop P3 only and never
                    // trigger CXL (no undo / no offer dismissal).
                    self.history
                        .on_user_stop(at, &mut tick_voice, &mut extra_log);
                }
                EventBody::AsrResult {
                    utterance_id,
                    text_class: TextClass::Dict,
                    dict_norm: Some(norm),
                } if avoid::is_dict_cxl(&norm) => {
                    self.asr_targets.remove(&utterance_id);
                    // 05 §6.2 (94ef3b6 / fffd429): "キャンセル" / "取り消し" / "取り消して" /
                    // "戻して" / "元に戻して" are always CXL (never stop P3); "やめて" also
                    // falls through here when P3 is not Speaking.
                    self.on_dict_cxl(now, at, &mut fx, &mut extra_log);
                }
                EventBody::AsrResult { utterance_id, .. } => {
                    self.asr_targets.remove(&utterance_id);
                }
                EventBody::TtsStarted { token } => {
                    self.history.on_tts_started(
                        at,
                        &token,
                        &mut tick_voice,
                        &mut fx.ui_cmds,
                        &mut extra_log,
                    );
                }
                EventBody::TtsDone { token } => {
                    self.voice.on_tts_finished(&token);
                    self.history.on_tts_done(at, &token, &mut extra_log);
                }
                EventBody::TtsStopped { token } => {
                    self.voice.on_tts_finished(&token);
                    self.history.on_tts_stopped(at, &token, &mut extra_log);
                }
                EventBody::CallState { active } => {
                    self.voice.on_call_state(
                        at,
                        active,
                        &mut self.pending_voice,
                        &mut tick_voice,
                        &mut extra_log,
                    );
                    self.history.on_call_state(
                        at,
                        active,
                        &mut tick_voice,
                        &mut fx.ui_cmds,
                        &mut extra_log,
                    );
                }
                EventBody::AudioFocusLost {} => {
                    self.voice.on_audio_focus_lost(
                        at,
                        &mut self.pending_voice,
                        &mut tick_voice,
                        &mut extra_log,
                    );
                    self.history.on_audio_focus_lost(
                        at,
                        &mut tick_voice,
                        &mut fx.ui_cmds,
                        &mut extra_log,
                    );
                }
                EventBody::AudioFocusGained {} => {
                    self.voice.on_audio_focus_gained();
                    self.history.on_audio_focus_gained(at, &mut extra_log);
                }
                EventBody::HistoryConsent { on } => {
                    self.history
                        .on_consent(at, on, &mut tick_voice, &mut extra_log);
                }
                EventBody::EngineReset {} => self.planner.on_engine_reset(at, &mut fx),
                EventBody::Thermal { status } => {
                    let lvl = ThermalLevel::from(status);
                    if lvl != self.thermal {
                        extra_log.push(log_at(at, "thermal_changed", Some(format!("{lvl:?}"))));
                        self.thermal = lvl;
                    }
                }
                // TODO(drive-core): natural-language ASR / override_ready, inference tier, low memory.
                _ => {}
            }
        }
        // Drop an expired hold (> 10 s, 04 §3) before checking off-route reroute so a
        // confirmed off-route on the expiry tick immediately starts a normal reroute.
        self.planner.expire_held(now, &mut fx);
        if let Some(fix) = tick_fix {
            self.maybe_request_reroute(now, fix, &mut fx);
        }
        self.planner.on_now(now, &mut fx);
        self.avoid_budget(now, &mut fx, &mut extra_log);
        // A result held while uncertain is committed once the session may commit again.
        let gate = self.commit_gate(now);
        self.planner
            .release_held(now, gate, self.current_route_key.as_ref(), &mut fx);
        self.refresh_eta(now);
        self.override_step(now, &mut fx, &mut extra_log);
        self.avoid_step(now, &mut fx, &mut extra_log);
        let horizon = self.next_horizon(now);
        let mut p1_voice = Vec::new();
        self.voice_step(now, &mut p1_voice, &mut extra_log);
        let has_maneuver_p1_speak = p1_voice
            .iter()
            .any(|c| matches!(c.priority(), Some(VoicePriority::P0 | VoicePriority::P1)));
        let mut preempt_stops = Vec::new();
        if has_maneuver_p1_speak {
            self.voice.preempt_p2_for_p1(
                now,
                &mut self.pending_voice,
                &mut preempt_stops,
                &mut extra_log,
            );
        }
        let has_p0_or_p1_speak = has_maneuver_p1_speak
            || self
                .pending_voice
                .iter()
                .any(|c| matches!(c.priority(), Some(VoicePriority::P0 | VoicePriority::P1)));
        self.avoid_voice_step(now, has_p0_or_p1_speak, &mut extra_log);
        let mut p3_voice = Vec::new();
        self.history_step(
            now,
            &p1_voice,
            &tick_voice,
            &mut p3_voice,
            &mut fx.ui_cmds,
            &mut extra_log,
        );
        // Strict voice output ordering: every `Stop` before any `Speak` / `SpeakContent`,
        // so Kotlin silences preempted P2/P3 or old-revision speech before starting P1.
        let pending_voice = std::mem::take(&mut self.pending_voice);
        let mut ordered_voice = Vec::new();
        for cmd in pending_voice
            .iter()
            .chain(tick_voice.iter())
            .chain(preempt_stops.iter())
            .chain(p1_voice.iter())
            .chain(p3_voice.iter())
        {
            if matches!(cmd, VoiceCmd::Stop { .. }) {
                ordered_voice.push(cmd.clone());
            }
        }
        for cmd in pending_voice
            .into_iter()
            .chain(p1_voice)
            .chain(tick_voice)
            .chain(p3_voice)
        {
            if !matches!(cmd, VoiceCmd::Stop { .. }) {
                ordered_voice.push(cmd);
            }
        }
        self.finish_with_horizon(now, horizon, fx, ordered_voice, extra_log)
    }

    fn voice_step(&mut self, now: u64, p1_voice: &mut Vec<VoiceCmd>, log: &mut Vec<LogEvent>) {
        let sampled = self.last_fix_at.unwrap_or(now);
        self.voice.step(
            now,
            self.route.as_ref(),
            self.frames.last(),
            sampled,
            p1_voice,
            log,
        );
    }

    fn history_step(
        &mut self,
        now: u64,
        p1_voice: &[VoiceCmd],
        tick_voice: &[VoiceCmd],
        p3_voice: &mut Vec<VoiceCmd>,
        ui_cmds: &mut Vec<UiCmd>,
        log: &mut Vec<LogEvent>,
    ) {
        let has_p0_or_p1_speak = self
            .pending_voice
            .iter()
            .chain(p1_voice.iter())
            .chain(tick_voice.iter())
            .any(|c| matches!(c.priority(), Some(VoicePriority::P0 | VoicePriority::P1)));
        let has_any_other_speak = self
            .pending_voice
            .iter()
            .chain(p1_voice.iter())
            .chain(tick_voice.iter())
            .any(|c| matches!(c, VoiceCmd::Speak { .. }));
        let status = self.horizon_status(now);
        let last_h = self.frames.last();
        let next_p1_deadline_mono_ms = last_h.and_then(|h| h.next_p1_deadline_monotonic_ms);
        let next_complex_window = last_h.and_then(|h| h.next_complex_window.as_ref());
        let ctx = StepContext {
            now,
            route_key: self.current_route_key.as_ref(),
            status,
            progress_cm: self.aligner.progress_cm(),
            next_p1_deadline_mono_ms,
            next_complex_window,
            lateral_ok: self.last_fix_lateral_ok,
            acc_and_bearing_ok: self.last_fix_acc_and_bearing_ok,
            thermal_ok: self.thermal <= ThermalLevel::Light,
            has_p0_or_p1_speak,
            has_any_other_speak,
        };
        self.history.step(&ctx, p3_voice, ui_cmds, log);
    }

    /// The avoid-chip search `req_id` ended: a usable `ok` with both `facts_ref` and
    /// `base_facts_ref` (only while tracking, 03 §3.1) emits `evaluate_offer` and waits for
    /// `dc_avoid_offer_eval`; a missing ref (no `base_facts` → (b) cannot be checked, 04 §4.3)
    /// or anything else ends the attempt, logged.
    fn on_avoid_finished(
        &mut self,
        now: u64,
        at: u64,
        req_id: &str,
        fx: &mut Effects,
        log: &mut Vec<LogEvent>,
    ) {
        let AvoidState::Searching {
            req_id: r, target, ..
        } = &self.avoid
        else {
            return;
        };
        if r != req_id {
            return;
        }
        let ready = fx.avoid_ready.iter().find(|a| a.req_id == req_id);
        let tracking = self.horizon_status(now) == Some(HorizonStatus::Tracking);
        let refs = ready.and_then(|a| Some((a.facts_ref.clone()?, a.base_facts_ref.clone()?)));
        self.avoid = if let (Some((facts_ref, base_facts_ref)), true) = (refs, tracking) {
            fx.planner_cmds.push(PlannerCmd::EvaluateOffer {
                req_id: r.clone(),
                facts_ref,
                base_facts_ref,
            });
            AvoidState::Ready {
                req_id: r.clone(),
                target: target.clone(),
            }
        } else {
            let why = match ready {
                None => "search_unused",
                Some(_) if !tracking => "not_tracking",
                Some(a) if a.facts_ref.is_none() => "no_facts_ref",
                Some(_) => "no_base_facts_ref",
            };
            log.push(log_req(at, "avoid_attempt_ended", req_id, why));
            AvoidState::Idle
        };
    }

    /// Active proposal id on screen (`override_id` or `AvoidOffer.offer_id`) for binding
    /// `asr_started` -> `asr_result` dictionary confirmation (03 §4.2, ADR-0007).
    fn active_confirm_target_id(&self) -> Option<String> {
        if let OverrideState::Confirming { target, .. } = &self.override_state {
            return Some(target.override_id.clone());
        }
        if let AvoidState::Offered { offer, .. } = &self.avoid {
            return Some(offer.offer_id.clone());
        }
        None
    }

    /// The L3 override search `req_id` ended (03 §4.2): a usable `ok` with both `facts_ref`
    /// and `base_facts_ref` while tracking and before expiry emits `evaluate_offer` and waits
    /// for `dc_avoid_offer_eval`. Otherwise ends the attempt cleanly.
    fn on_override_finished(
        &mut self,
        now: u64,
        at: u64,
        req_id: &str,
        fx: &mut Effects,
        log: &mut Vec<LogEvent>,
    ) {
        let OverrideState::Searching {
            req_id: r, target, ..
        } = &self.override_state
        else {
            return;
        };
        if r != req_id {
            return;
        }
        let ready = fx.override_ready.iter().find(|a| a.req_id == req_id);
        let tracking = self.horizon_status(now) == Some(HorizonStatus::Tracking);
        let expired = target.is_expired(now);
        let refs = ready.and_then(|a| Some((a.facts_ref.clone()?, a.base_facts_ref.clone()?)));
        self.override_state =
            if let (Some((facts_ref, base_facts_ref)), true, false) = (refs, tracking, expired) {
                fx.planner_cmds.push(PlannerCmd::EvaluateOffer {
                    req_id: r.clone(),
                    facts_ref,
                    base_facts_ref,
                });
                OverrideState::Ready {
                    req_id: r.clone(),
                    target: target.clone(),
                }
            } else {
                let why = match ready {
                    None => "search_unused",
                    Some(_) if expired => "expired",
                    Some(_) if !tracking => "not_tracking",
                    Some(a) if a.facts_ref.is_none() => "no_facts_ref",
                    Some(_) => "no_base_facts_ref",
                };
                log.push(log_req(at, "override_attempt_ended", req_id, why));
                OverrideState::Idle
            };
    }

    /// Dictionary `CXL` (`asr_result{text_class: dict}` matching `avoid::DICT_CXL`,
    /// when not intercepted as `P3_STOP` during P3 Speaking): dismisses an active override
    /// confirm or avoid offer, or triggers the 5 s undo (`try_undo`). Never stops P3 history
    /// commentary.
    fn on_dict_cxl(&mut self, now: u64, at: u64, fx: &mut Effects, log: &mut Vec<LogEvent>) {
        if let OverrideState::Confirming {
            req_id,
            target,
            voice_token,
        } = &self.override_state
        {
            let override_id = target.override_id.clone();
            let req_id = req_id.clone();
            let stop_tok = voice_token.clone();
            fx.ui_cmds.push(UiCmd::Dismiss {
                target_id: override_id.clone(),
                reason: DismissReason::Cancelled,
            });
            log.push(log_req(
                at,
                "override_confirm_cancelled",
                &req_id,
                &override_id,
            ));
            self.stop_p2_if_active(stop_tok.as_deref());
            self.override_state = OverrideState::Idle;
            return;
        }
        if let AvoidState::Offered {
            req_id,
            offer,
            voice_token,
            ..
        } = &self.avoid
        {
            let offer_id = offer.offer_id.clone();
            let req_id = req_id.clone();
            let stop_tok = voice_token.clone();
            fx.ui_cmds.push(UiCmd::Dismiss {
                target_id: offer_id.clone(),
                reason: DismissReason::Cancelled,
            });
            log.push(log_req(at, "avoid_offer_cancelled", &req_id, &offer_id));
            self.stop_p2_if_active(stop_tok.as_deref());
            self.avoid = AvoidState::Idle;
            self.avoid_voice_wake_ms = None;
            return;
        }
        if !matches!(self.undo, UndoState::None) {
            if let Err(code) = self.try_undo(now, at, None, &mut fx.planner_cmds, log) {
                self.undo_refused(at, code, log);
            }
            return;
        }
        log.push(log_at(
            at,
            "dict_cxl_no_target",
            Some("NO_PENDING_TARGET".to_owned()),
        ));
    }

    /// Consent via `user_tap`: `undo` for 5 s undo, `confirm` for an L3 override confirm
    /// screen (`target_id = override_id | confirm_screen_id`), `avoid` for an avoid chip.
    fn on_user_tap(
        &mut self,
        now: u64,
        at: u64,
        target_id: &str,
        action: TapAction,
        fx: &mut Effects,
        log: &mut Vec<LogEvent>,
    ) {
        if action == TapAction::Undo {
            if let Err(code) = self.try_undo(now, at, Some(target_id), &mut fx.planner_cmds, log) {
                self.undo_refused(at, code, log);
            }
            return;
        }
        if action == TapAction::Confirm {
            if let OverrideState::Confirming { target, .. } = &self.override_state {
                if target.override_id == target_id || target.confirm_screen_id == target_id {
                    self.consent_override(now, at, "tap", fx, log);
                    return;
                }
            }
        }
        let AvoidState::Offered { offer, .. } = &self.avoid else {
            return;
        };
        if offer.offer_id != target_id {
            return;
        }
        if action != TapAction::Avoid {
            let req_id = self.avoid_req_id().unwrap_or_default();
            log.push(log_req(at, "avoid_consent_refused", &req_id, "action"));
            return;
        }
        self.consent(now, at, "tap", fx, log);
    }

    /// Consent to the L3 override confirmation on screen at `at` (`user_tap{override_id |
    /// confirm_screen_id, confirm}` or dictionary "はい"; 03 §4.2, ADR-0007): re-validates
    /// deadline, tracking status, and `route_key`, then emits `commit{req_id, route_key,
    /// undo_req_id}`.
    fn consent_override(
        &mut self,
        now: u64,
        at: u64,
        source: &str,
        fx: &mut Effects,
        log: &mut Vec<LogEvent>,
    ) {
        let OverrideState::Confirming {
            req_id,
            target,
            voice_token,
        } = &self.override_state
        else {
            return;
        };
        let refused = if target.is_expired(at) || target.is_expired(now) {
            Some("deadline_passed")
        } else if self.horizon_status(now) != Some(HorizonStatus::Tracking) {
            Some("not_tracking")
        } else if self.current_route_key.as_ref() != Some(&target.route_key) {
            Some("route_key")
        } else {
            None
        };
        if let Some(why) = refused {
            log.push(log_req(at, "override_consent_refused", req_id, why));
            return;
        }
        let stop_tok = voice_token.clone();
        let undo_req_id = avoid::undo_req_id(req_id);
        fx.planner_cmds.push(PlannerCmd::Commit {
            req_id: req_id.clone(),
            route_key: target.route_key.clone(),
            undo_req_id: Some(undo_req_id.clone()),
        });
        log.push(log_req(
            at,
            "override_consent_commit",
            req_id,
            &format!("{} source={source}", target.override_id),
        ));
        let override_meta = OverrideUndoMeta {
            prev_l3_weights: target.prev_l3_weights.clone(),
            new_l3_weights: target.new_l3_weights.clone(),
            prev_detour: target.prev_detour,
            new_detour: target.new_detour,
            prev_detour_expires_at_mono_ms: target.prev_detour_expires_at_mono_ms,
            new_detour_expires_at_mono_ms: target.new_detour_expires_at_mono_ms,
        };
        self.pending_override_commits.insert(
            req_id.clone(),
            PendingOverrideCommit {
                offer_id: target.override_id.clone(),
                start_progress_cm: target.start_progress_cm,
                meta: override_meta.clone(),
            },
        );
        self.undo = UndoState::Consented(Consent {
            req_id: req_id.clone(),
            offer_id: target.override_id.clone(),
            undo_req_id,
            from_route_key: target.route_key.clone(),
            start_progress_cm: target.start_progress_cm,
            consent_at_mono_ms: at,
            override_meta: Some(override_meta),
        });
        self.stop_p2_if_active(stop_tok.as_deref());
        self.override_state = OverrideState::Idle;
    }

    /// End-of-tick L3 override state machine (03 §4.2):
    /// - cancels/dismisses on off-route / finished or 30 s expiry (`dismiss{expired}`),
    /// - starts queued override search via `planner_cmds: start{priority: override, fix}` (1本),
    /// - binds a delayed `Start{priority: override}` emitted after preempting lower priority.
    fn override_step(&mut self, now: u64, fx: &mut Effects, log: &mut Vec<LogEvent>) {
        let status = self.horizon_status(now);
        let off = matches!(
            status,
            Some(HorizonStatus::OffRoute | HorizonStatus::Rerouting | HorizonStatus::Finished)
        );
        if off {
            if let OverrideState::Searching { req_id, .. } = &self.override_state {
                let req_id = req_id.clone();
                self.planner.cancel_search(now, &req_id, fx);
            }
            self.planner.cancel_override_in_slot(now, fx);
            self.planner.drop_pending_priority(SearchPriority::Override);
            // Withdraw any already-consented override commit whose route has not loaded yet
            // so an old-origin alternative cannot replace the route after confirmed deviation.
            if !self.pending_override_commits.is_empty() {
                let pending = std::mem::take(&mut self.pending_override_commits);
                for (req_id, p) in pending {
                    self.issued_commits.retain(|(r, _, _)| r != &req_id);
                    if matches!(&self.undo, UndoState::Consented(c) if c.req_id == req_id) {
                        self.undo = UndoState::None;
                    }
                    fx.planner_cmds.push(PlannerCmd::CancelCommit {
                        req_id: req_id.clone(),
                    });
                    let reason = if status == Some(HorizonStatus::Finished) {
                        "finished"
                    } else {
                        "off_route"
                    };
                    log.push(log_req(
                        now,
                        "override_commit_cancelled",
                        &req_id,
                        &format!("{} {reason}", p.offer_id),
                    ));
                }
            }
        }
        if let Some(target) = self.override_state.target() {
            let expired = target.is_expired(now);
            let route_mismatch = self.current_route_key.as_ref() != Some(&target.route_key);
            if expired || off || route_mismatch {
                if let OverrideState::Searching { req_id, .. } = &self.override_state {
                    let req_id = req_id.clone();
                    self.planner.cancel_search(now, &req_id, fx);
                }
                self.planner.drop_pending_priority(SearchPriority::Override);
                let reason = if expired {
                    DismissReason::Expired
                } else {
                    DismissReason::RouteChanged
                };
                let mut stop_tok = None;
                if let OverrideState::Confirming {
                    target,
                    voice_token,
                    ..
                } = &self.override_state
                {
                    fx.ui_cmds.push(UiCmd::Dismiss {
                        target_id: target.override_id.clone(),
                        reason,
                    });
                    stop_tok = voice_token.clone();
                }
                self.stop_p2_if_active(stop_tok.as_deref());
                let what = if expired {
                    "override_expired"
                } else {
                    "override_withdrawn"
                };
                log.push(log_at(now, what, None));
                self.override_state = OverrideState::Idle;
                return;
            }
        }
        match std::mem::replace(&mut self.override_state, OverrideState::Idle) {
            OverrideState::Queued { mut target } => {
                if let Some(p) = self.aligner.progress_cm() {
                    target.start_progress_cm = p;
                }
                let before = fx.planner_cmds.len();
                self.planner.request(
                    now,
                    SearchPriority::Override,
                    target.route_key.clone(),
                    self.last_fix,
                    fx,
                );
                let started = fx.planner_cmds[before..].iter().find_map(|c| match c {
                    PlannerCmd::Start {
                        req_id,
                        priority: SearchPriority::Override,
                        ..
                    } => Some(req_id.clone()),
                    _ => None,
                });
                self.override_state = if let Some(req_id) = started {
                    OverrideState::Searching { req_id, target }
                } else if self.planner.has_pending_priority(SearchPriority::Override) {
                    OverrideState::WaitingSlot { target }
                } else {
                    OverrideState::Idle
                };
            }
            OverrideState::WaitingSlot { mut target } => {
                let started = fx.planner_cmds.iter().find_map(|c| match c {
                    PlannerCmd::Start {
                        req_id,
                        priority: SearchPriority::Override,
                        ..
                    } => Some(req_id.clone()),
                    _ => None,
                });
                self.override_state = if let Some(req_id) = started {
                    if let Some(p) = self.aligner.progress_cm() {
                        target.start_progress_cm = p;
                    }
                    OverrideState::Searching { req_id, target }
                } else if self.planner.has_pending_priority(SearchPriority::Override) {
                    OverrideState::WaitingSlot { target }
                } else {
                    OverrideState::Idle
                };
            }
            other => self.override_state = other,
        }
    }

    fn avoid_req_id(&self) -> Option<String> {
        match &self.avoid {
            AvoidState::Searching { req_id, .. }
            | AvoidState::Ready { req_id, .. }
            | AvoidState::Offered { req_id, .. } => Some(req_id.clone()),
            AvoidState::Idle => None,
        }
    }

    /// Consent to the offer on screen at `at` (`user_tap{offer_id, avoid}` or the dictionary
    /// "はい", ADR-0007: the only two confirming inputs): before the deadline, while
    /// tracking, on the route the search started on → `commit{req_id, route_key,
    /// undo_req_id}`. Otherwise refused (logged, nothing changes).
    fn consent(
        &mut self,
        now: u64,
        at: u64,
        source: &str,
        fx: &mut Effects,
        log: &mut Vec<LogEvent>,
    ) {
        let AvoidState::Offered {
            req_id,
            target,
            offer,
            voice_token,
            ..
        } = &self.avoid
        else {
            return;
        };
        let refused = if at >= target.deadline_mono_ms {
            Some("deadline_passed")
        } else if self.horizon_status(now) != Some(HorizonStatus::Tracking) {
            Some("not_tracking")
        } else if self.current_route_key.as_ref() != Some(&target.route_key) {
            Some("route_key")
        } else {
            None
        };
        if let Some(why) = refused {
            log.push(log_req(at, "avoid_consent_refused", req_id, why));
            return;
        }
        let stop_tok = voice_token.clone();
        let undo_req_id = avoid::undo_req_id(req_id);
        fx.planner_cmds.push(PlannerCmd::Commit {
            req_id: req_id.clone(),
            route_key: target.route_key.clone(),
            undo_req_id: Some(undo_req_id.clone()),
        });
        log.push(log_req(
            at,
            "avoid_consent_commit",
            req_id,
            &format!("{} source={source}", offer.offer_id),
        ));
        self.undo = UndoState::Consented(Consent {
            req_id: req_id.clone(),
            offer_id: offer.offer_id.clone(),
            undo_req_id,
            from_route_key: target.route_key.clone(),
            start_progress_cm: target.start_progress_cm,
            consent_at_mono_ms: at,
            override_meta: None,
        });
        self.stop_p2_if_active(stop_tok.as_deref());
        self.avoid = AvoidState::Idle;
        self.avoid_voice_wake_ms = None;
    }

    /// The avoid search outlived its compute budget (1.5 s, 04 §4.3 item 1): `cancel` once.
    /// The slot stays occupied until `search_finished` (03 §3.1), which ends the attempt.
    fn avoid_budget(&mut self, now: u64, fx: &mut Effects, log: &mut Vec<LogEvent>) {
        let AvoidState::Searching {
            req_id,
            budget_deadline_mono_ms: budget,
            ..
        } = &mut self.avoid
        else {
            return;
        };
        if !budget.is_some_and(|at| now >= at) {
            return;
        }
        *budget = None;
        let req_id = req_id.clone();
        if self.planner.cancel_search(now, &req_id, fx) {
            log.push(log_req(now, "avoid_budget_expired", &req_id, "cancel"));
        }
    }

    /// End of a tick: removes a chip past its deadline or off the route, cancels any running
    /// avoid-chip search if the vehicle left the route, then looks for a new avoid target
    /// (see `crate::avoid`).
    fn avoid_step(&mut self, now: u64, fx: &mut Effects, log: &mut Vec<LogEvent>) {
        let status = self.horizon_status(now);
        let off = matches!(
            status,
            Some(HorizonStatus::OffRoute | HorizonStatus::Rerouting | HorizonStatus::Finished)
        );
        if off {
            if let AvoidState::Searching {
                req_id,
                budget_deadline_mono_ms,
                ..
            } = &mut self.avoid
            {
                *budget_deadline_mono_ms = None;
                let req_id = req_id.clone();
                self.planner.cancel_search(now, &req_id, fx);
            }
            self.planner.cancel_avoid_in_slot(now, fx);
        }
        if let Some(t) = self.avoid.target() {
            let expired = now >= t.deadline_mono_ms;
            // A search still running ends through its own search_finished.
            let searching = matches!(self.avoid, AvoidState::Searching { .. });
            if expired || (off && !searching) {
                let reason = if expired {
                    DismissReason::Expired
                } else {
                    DismissReason::RouteChanged
                };
                let mut stop_tok = None;
                if let AvoidState::Offered {
                    offer, voice_token, ..
                } = &self.avoid
                {
                    fx.ui_cmds.push(UiCmd::Dismiss {
                        target_id: offer.offer_id.clone(),
                        reason,
                    });
                    stop_tok = voice_token.clone();
                }
                self.stop_p2_if_active(stop_tok.as_deref());
                let what = if expired {
                    "deadline_passed"
                } else {
                    "left_route"
                };
                log.push(log_at(now, "avoid_withdrawn", Some(what.to_owned())));
                self.avoid = AvoidState::Idle;
                self.avoid_voice_wake_ms = None;
            }
        }
        if !self.avoid_cfg.enabled
            || self.avoid != AvoidState::Idle
            || status != Some(HorizonStatus::Tracking)
            || !self.planner.is_idle()
        {
            return;
        }
        let (Some(route), Some(progress), Some(key)) = (
            self.route.as_ref(),
            self.aligner.progress_cm(),
            self.current_route_key.clone(),
        ) else {
            return;
        };
        let sampled = self.last_fix_at.unwrap_or(now);
        let current = route.time_at(progress);
        let factors = self.frames.eta_factors();
        let first = self.frames.first_unpassed(route);
        let mut found = None;
        for (k, m) in route.maneuvers.iter().enumerate().skip(first) {
            let earliest =
                u64::from(eta_range(route, m.anchor.along_route_cm, current, factors).earliest);
            if k - first >= UPCOMING_MAX && earliest > self.avoid_cfg.trigger_eta_ms {
                break;
            }
            let Some(kind) = avoid::target_kind(m) else {
                continue;
            };
            let edge_pair = route.edge_pair_at(m.anchor.along_route_cm);
            if edge_pair.is_some_and(|pair| self.accepted_avoid_transitions.contains(&pair)) {
                continue;
            }
            if self.avoid_tried.contains(&m.id) {
                continue;
            }
            self.avoid_tried.push(m.id.clone());
            let deadline = sampled
                .saturating_add(earliest)
                .saturating_sub(self.avoid_cfg.deadline_before_ms);
            if now.saturating_add(self.avoid_cfg.budget_ms) > deadline {
                let detail = format!("ordinal={} deadline={deadline}", m.id.ordinal);
                log.push(log_at(now, "avoid_too_close", Some(detail)));
                continue;
            }
            found = Some(AvoidTarget {
                maneuver_id: m.id.clone(),
                route_key: key.clone(),
                deadline_mono_ms: deadline,
                base_eta_ms: u64::from(route.remaining_ms(progress)),
                kind,
                start_progress_cm: progress,
                edge_pair,
            });
            break;
        }
        let Some(target) = found else { return };
        let before = fx.planner_cmds.len();
        self.planner
            .request(now, SearchPriority::AvoidChip, key, None, fx);
        let started = fx.planner_cmds[before..].iter().find_map(|c| match c {
            PlannerCmd::Start {
                req_id,
                priority: SearchPriority::AvoidChip,
                ..
            } => Some(req_id.clone()),
            _ => None,
        });
        if let Some(req_id) = started {
            self.avoid = AvoidState::Searching {
                req_id,
                target,
                budget_deadline_mono_ms: Some(now.saturating_add(self.avoid_cfg.budget_ms)),
            };
        }
    }

    /// P2 `avoid_chip` voice preannouncement (04 §4.3, 05 §5.1):
    /// fires once per `AvoidState::Offered` at about 60 s (`avoid_cfg.voice_lead_ms`, using
    /// `eta_range.earliest`) before the target branch, strictly before `deadline_mono_ms`
    /// (20 s before branch), capped at `avoid_cfg.voice_max_per_trip` (5) per session/trip.
    /// Schedules `avoid_voice_wake_ms` for `next_wake_mono_ms` when still earlier than 60 s.
    fn avoid_voice_step(&mut self, now: u64, has_p0_or_p1_speak: bool, log: &mut Vec<LogEvent>) {
        self.avoid_voice_wake_ms = None;
        if self.avoid_voice_count >= self.avoid_cfg.voice_max_per_trip {
            return;
        }
        if self.horizon_status(now) != Some(HorizonStatus::Tracking) {
            return;
        }
        let (Some(route), Some(progress)) = (self.route.as_ref(), self.aligner.progress_cm())
        else {
            return;
        };
        let (
            target_maneuver_id,
            target_route_key,
            deadline_mono_ms,
            target_kind,
            delta_eta_ms,
            offer_id,
        ) = match &self.avoid {
            AvoidState::Offered {
                target,
                offer,
                voice_spoken: false,
                ..
            } => (
                target.maneuver_id.clone(),
                target.route_key.clone(),
                target.deadline_mono_ms,
                target.kind,
                offer.delta_eta_ms,
                offer.offer_id.clone(),
            ),
            _ => return,
        };
        if now >= deadline_mono_ms {
            return;
        }
        if self.current_route_key.as_ref() != Some(&target_route_key)
            || self.voice.route_revision() != Some(target_route_key.route_revision.0)
        {
            return;
        }
        let first_unpassed = self.frames.first_unpassed(route);
        let Some(m_idx) = route
            .maneuvers
            .iter()
            .position(|m| m.id == target_maneuver_id)
        else {
            return;
        };
        if m_idx < first_unpassed {
            return;
        }
        let anchor_along_cm = route.maneuvers[m_idx].anchor.along_route_cm;
        if progress > anchor_along_cm {
            return;
        }
        let sampled = self.last_fix_at.unwrap_or(now);
        let current = route.time_at(progress);
        let earliest = u64::from(
            eta_range(route, anchor_along_cm, current, self.frames.eta_factors()).earliest,
        );
        let announce_at = sampled
            .saturating_add(earliest)
            .saturating_sub(self.avoid_cfg.voice_lead_ms);
        if now < announce_at {
            if announce_at < deadline_mono_ms && !self.voice.is_p2_suppressed() {
                self.avoid_voice_wake_ms = Some(announce_at);
            }
            return;
        }
        if has_p0_or_p1_speak {
            log.push(log_at(
                now,
                "avoid_voice_deferred_by_p1",
                Some(format!("offer_id={offer_id}")),
            ));
            return;
        }
        let delta_eta_s = ms_to_signed_s(delta_eta_ms);
        let mut params = BTreeMap::new();
        params.insert("delta_eta_s".to_owned(), VoiceParamValue::from(delta_eta_s));
        params.insert(
            "target_kind".to_owned(),
            VoiceParamValue::enum_str(target_kind.as_str()),
        );
        let Some(token) = self.voice.emit_p2(
            now,
            Some(&target_route_key),
            TEMPLATE_AVOID_CHIP,
            params,
            &mut self.pending_voice,
            log,
        ) else {
            return;
        };
        self.history.note_p2_token(&token);
        if let AvoidState::Offered {
            voice_spoken,
            voice_token,
            ..
        } = &mut self.avoid
        {
            *voice_spoken = true;
            *voice_token = Some(token);
        }
        self.avoid_voice_count = self.avoid_voice_count.saturating_add(1);
        log.push(log_at(
            now,
            "p2_avoid_chip_speak",
            Some(format!(
                "offer_id={offer_id} delta_eta_s={delta_eta_s} target_kind={} count={}/{} rev={}",
                target_kind.as_str(),
                self.avoid_voice_count,
                self.avoid_cfg.voice_max_per_trip,
                target_route_key.route_revision.0,
            )),
        ));
    }

    fn avoid_voice_wake(&self, now: u64) -> Option<u64> {
        if matches!(
            self.avoid,
            AvoidState::Offered {
                voice_spoken: false,
                ..
            }
        ) && self.avoid_voice_count < self.avoid_cfg.voice_max_per_trip
            && !self.voice.is_p2_suppressed()
        {
            self.avoid_voice_wake_ms.filter(|&t| t > now)
        } else {
            None
        }
    }

    /// `dc_avoid_offer_eval(s, {req_id, now_mono_ms, alt_facts, base_facts})` (02 §2.1 #11,
    /// 03 §4.2): evaluates a waiting avoid-chip or L3 override search result from
    /// `evaluate_offer`.
    /// - For an avoid chip: turns it into `AvoidOffer` on its `HorizonEntry` (04 §4.3).
    /// - For an L3 override (03 §4.2): scores `base_facts` and `alt_facts` with the same
    ///   override weights (`rank::score_candidate`), requires `base_score_ms - alt_score_ms >=
    ///   override_min_improvement_ms` (30,000 ms provisional), within the override's
    ///   `DetourPolicy`, and if `jp=next` was specified, not passing the target's
    ///   `(edge_in, edge_out)`. On pass: queues `ui_cmds: show_confirm` for the next `dc_tick`.
    ///   On failure: speaks `override_no_route` ("この時間内では回避できる経路がありません").
    pub fn avoid_offer_eval(&mut self, req: &AvoidOfferEvalRequest) -> AvoidOfferEvalResult {
        let now = self
            .last_now_mono_ms
            .map_or(req.now_mono_ms, |p| p.max(req.now_mono_ms));
        let mut detour_log = Vec::new();
        self.expire_active_detour(now, &mut detour_log);
        self.pending_log.extend(detour_log);
        let declined = |reason| AvoidOfferEvalResult::Declined { reason };
        if matches!(&self.override_state, OverrideState::Ready { req_id, .. } if *req_id == req.req_id)
        {
            return self.eval_override_offer(now, req);
        }
        // A search still running, an offer already shown, or another search's req_id is
        // left as it is.
        if !matches!(&self.avoid, AvoidState::Ready { req_id, .. } if *req_id == req.req_id) {
            return declined(AvoidDeclineReason::NoPendingResult);
        }
        let AvoidState::Ready { req_id, target } =
            std::mem::replace(&mut self.avoid, AvoidState::Idle)
        else {
            unreachable!("checked above");
        };
        if self.current_route_key.as_ref() != Some(&target.route_key)
            || self.voice.route_revision() != Some(target.route_key.route_revision.0)
        {
            return declined(AvoidDeclineReason::NoPendingResult);
        }
        if self.horizon_status(now) != Some(HorizonStatus::Tracking) {
            return declined(AvoidDeclineReason::NotTracking);
        }
        if now >= target.deadline_mono_ms {
            return declined(AvoidDeclineReason::DeadlinePassed);
        }
        let detour_policy = self
            .detour
            .with_user_max_ratio_permille(req.max_detour_ratio_permille);
        match avoid::build_offer(
            &req_id,
            &target,
            &target.route_key.graph_version,
            &req.alt_facts,
            &req.base_facts,
            &detour_policy,
            self.active_detour == Detour::Tight,
        ) {
            Ok(offer) => {
                self.avoid = AvoidState::Offered {
                    req_id,
                    target,
                    offer: offer.clone(),
                    voice_spoken: false,
                    voice_token: None,
                };
                AvoidOfferEvalResult::Offered { avoid_offer: offer }
            }
            Err(reason) => declined(reason),
        }
    }

    fn eval_override_offer(
        &mut self,
        now: u64,
        req: &AvoidOfferEvalRequest,
    ) -> AvoidOfferEvalResult {
        let OverrideState::Ready { req_id, target } =
            std::mem::replace(&mut self.override_state, OverrideState::Idle)
        else {
            unreachable!("checked by caller");
        };
        if self.current_route_key.as_ref() != Some(&target.route_key)
            || self.voice.route_revision() != Some(target.route_key.route_revision.0)
        {
            return AvoidOfferEvalResult::Declined {
                reason: AvoidDeclineReason::NoPendingResult,
            };
        }
        if self.horizon_status(now) != Some(HorizonStatus::Tracking) {
            return AvoidOfferEvalResult::Declined {
                reason: AvoidDeclineReason::NotTracking,
            };
        }
        if target.is_expired(now) {
            return AvoidOfferEvalResult::Declined {
                reason: AvoidDeclineReason::DeadlinePassed,
            };
        }
        if req.alt_facts.graph_version != target.route_key.graph_version
            || req.base_facts.graph_version != target.route_key.graph_version
        {
            return AvoidOfferEvalResult::Declined {
                reason: AvoidDeclineReason::GraphMismatch,
            };
        }
        let fail_no_route = |this: &mut Self, reason: AvoidDeclineReason| {
            this.speak_override_no_route(now);
            this.pending_log.push(log_req(
                now,
                "override_eval_declined",
                &req_id,
                &format!("{reason:?}"),
            ));
            AvoidOfferEvalResult::Declined { reason }
        };
        if !req.alt_facts.legal || !req.alt_facts.complete {
            return fail_no_route(self, AvoidDeclineReason::NotLegalOrComplete);
        }
        if target.has_jp_next {
            let Some((edge_in, edge_out)) = target.jp_edge_pair else {
                return fail_no_route(self, AvoidDeclineReason::TargetEdgesUnknown);
            };
            if req
                .alt_facts
                .junctions
                .iter()
                .any(|j| j.edge_in.0 == edge_in && j.edge_out.0 == edge_out)
            {
                return fail_no_route(self, AvoidDeclineReason::TargetNotAvoided);
            }
        }
        let detour_policy = rank::effective_detour_policy(
            &DetourPolicyConfig::default(),
            target.max_detour_ratio_permille,
        );
        let tight = target.new_detour == Detour::Tight;
        if !detour_policy.within(req.base_facts.eta_ms, req.alt_facts.eta_ms, tight) {
            return fail_no_route(self, AvoidDeclineReason::OverDetourCap);
        }
        let penalties = PenaltyPolicy::default();
        let (base_score_ms, _) = rank::score_candidate(
            &req.base_facts,
            &penalties,
            target.w_right,
            target.w_narrow,
            target.w_merge,
        );
        let (alt_score_ms, _) = rank::score_candidate(
            &req.alt_facts,
            &penalties,
            target.w_right,
            target.w_narrow,
            target.w_merge,
        );
        let improvement_ms = base_score_ms.saturating_sub(alt_score_ms);
        if improvement_ms < self.override_min_improvement_ms {
            return fail_no_route(self, AvoidDeclineReason::InsufficientImprovement);
        }
        let delta_eta_ms = i64::try_from(req.alt_facts.eta_ms)
            .unwrap_or(i64::MAX)
            .saturating_sub(i64::try_from(req.base_facts.eta_ms).unwrap_or(i64::MAX));
        let delta_eta_s = ms_to_signed_s(delta_eta_ms);
        let confirm_screen_id = target.confirm_screen_id.clone();
        let override_id = target.override_id.clone();
        let expires_at_mono_ms = target.expires_at_mono_ms;
        self.pending_ui.push(UiCmd::ShowConfirm {
            confirm_screen_id: confirm_screen_id.clone(),
            override_id: override_id.clone(),
            expires_at_mono_ms,
        });
        let mut voice_params = BTreeMap::new();
        voice_params.insert("delta_eta_s".to_owned(), VoiceParamValue::from(delta_eta_s));
        let voice_token = self.voice.emit_p2(
            now,
            Some(&target.route_key),
            TEMPLATE_OVERRIDE_CONFIRM,
            voice_params,
            &mut self.pending_voice,
            &mut self.pending_log,
        );
        if let Some(ref tok) = voice_token {
            self.history.note_p2_token(tok);
        }
        self.pending_log.push(log_req(
            now,
            "override_confirm_offered",
            &req_id,
            &format!("{override_id} improvement_ms={improvement_ms} delta_eta_s={delta_eta_s}"),
        ));
        self.override_state = OverrideState::Confirming {
            req_id: req_id.clone(),
            target,
            voice_token,
        };
        AvoidOfferEvalResult::OverrideOffered {
            confirm_screen_id,
            override_id,
            alt_route_id: req_id,
            delta_eta_ms,
            score_improvement_ms: improvement_ms,
            expires_at_mono_ms,
        }
    }

    /// Soft-mode entry / drive-start tracking (02 §2.1 #9, 03 §3.1, 07 §1):
    /// `speed_cm_s >= drive_start_speed_cm_s` (default 222 cm/s = 8 km/h) continuously for
    /// `drive_start_hold_ms` (default 3000 ms) closes the current plan's commit window
    /// (`E_FORBIDDEN_WHILE_DRIVING`). A fix without speed, below threshold, or with
    /// `acc_cm > max_acc_cm` resets the continuous run; an out-of-order fix is ignored.
    fn observe_drive_start(&mut self, fix: &Fix) {
        let at = fix.at_mono_ms;
        if self.drive_last_fix_at_mono_ms.is_some_and(|prev| at < prev) {
            return;
        }
        self.drive_last_fix_at_mono_ms = Some(at);
        let fast = fix.acc_cm <= self.align_cfg.max_acc_cm
            && fix
                .speed_cm_s
                .is_some_and(|s| s >= self.drive_start_speed_cm_s);
        if !fast {
            self.drive_fast_since_mono_ms = None;
            return;
        }
        let since = *self.drive_fast_since_mono_ms.get_or_insert(at);
        if at.saturating_sub(since) >= self.drive_start_hold_ms {
            self.is_driving = true;
            self.planner.close_plan_commit_driving();
        }
    }

    /// On-route alignment of one fix (04 §3.1); updates tracking / off-route / drive-start
    /// state before this tick's events are evaluated.
    fn on_fix_align(&mut self, now: u64, fix: Fix, log: &mut Vec<LogEvent>) {
        // Tracked even before the first route is committed.
        self.observe_drive_start(&fix);
        if self
            .last_fix
            .is_none_or(|prev| fix.at_mono_ms >= prev.at_mono_ms)
        {
            self.last_fix = Some(fix);
        }
        let Some(route) = self.route.as_ref() else {
            return;
        };
        if self.finished {
            return;
        }
        let was_tracking = self.aligner.tracking(now);
        let at = fix.at_mono_ms;
        let r = self.aligner.on_fix(route, &fix);
        if matches!(r, FixResult::OnRoute { .. }) {
            self.last_fix_at = Some(at);
        }
        if r != FixResult::OutOfOrder && (!was_tracking || !matches!(r, FixResult::OnRoute { .. }))
        {
            self.frames.observe_sample(route, at, None);
        }
        match r {
            FixResult::OnRoute {
                along_cm,
                lateral_cm,
                mode,
            } => {
                self.last_fix_lateral_ok = lateral_cm <= u64::from(self.align_cfg.lateral_tol_cm);
                self.last_fix_acc_and_bearing_ok = fix.acc_cm <= self.align_cfg.max_acc_cm
                    && fix.bearing_cdeg.is_some()
                    && fix
                        .speed_cm_s
                        .is_some_and(|v| v >= self.align_cfg.heading_min_speed_cm_s);
                if !was_tracking {
                    let how = if mode == Mode::Grid { "grid" } else { "local" };
                    log.push(log_at(
                        at,
                        "align_acquired",
                        Some(format!("mode={how} along_cm={along_cm}")),
                    ));
                }
                if self
                    .frames
                    .observe_sample(route, at, Some(along_cm))
                    .is_some_and(|p| arrived(route, p))
                {
                    self.finished = true;
                    log.push(log_at(at, "route_finished", None));
                }
            }
            FixResult::Ambiguous { parts } => {
                self.last_fix_lateral_ok = false;
                self.last_fix_acc_and_bearing_ok = false;
                if was_tracking || parts > 1 {
                    log.push(log_at(
                        at,
                        "align_ambiguous",
                        Some(format!("parts={parts}")),
                    ));
                }
            }
            FixResult::Off { run, confirmed_now } => {
                self.last_fix_lateral_ok = false;
                self.last_fix_acc_and_bearing_ok = false;
                if confirmed_now {
                    log.push(log_at(
                        at,
                        "off_route_confirmed",
                        Some(format!("run={run}")),
                    ));
                }
            }
            FixResult::LowAccuracy { run } => {
                self.last_fix_lateral_ok = false;
                self.last_fix_acc_and_bearing_ok = false;
                if run == self.align_cfg.confirm_fixes {
                    log.push(log_at(at, "fix_low_accuracy", Some(format!("run={run}"))));
                }
            }
            FixResult::OutOfOrder => log.push(log_at(at, "fix_out_of_order", None)),
        }
        // Off-route invalidates the remaining ETA before the reroute starts (→ long).
        self.refresh_eta(now);
    }

    /// Requests a reroute with `fix` as the new origin once off-route is confirmed and no
    /// reroute is already in flight (called after `input.events` so a finishing search can
    /// settle before any new reroute starts).
    fn maybe_request_reroute(&mut self, now: u64, fix: Fix, fx: &mut Effects) {
        if self.route.is_none() || self.finished {
            return;
        }
        if self.aligner.off_confirmed() && !self.planner.has_reroute() {
            if let Some(key) = self.current_route_key.clone() {
                self.planner
                    .request(now, SearchPriority::Reroute, key, Some(fix), fx);
            }
        }
    }

    /// Clamp `now_mono_ms` to the previous value (time never goes backwards in the core).
    fn clamp_now(&mut self, raw_now: u64, extra_log: &mut Vec<LogEvent>) -> u64 {
        let now = match self.last_now_mono_ms {
            Some(prev) if raw_now < prev => {
                extra_log.push(log_at(
                    prev,
                    "clock_regression",
                    Some(format!("now_mono_ms {raw_now}<{prev}")),
                ));
                prev
            }
            _ => raw_now,
        };
        self.last_now_mono_ms = Some(now);
        now
    }

    fn finish(&mut self, now: u64, fx: Effects, extra_log: Vec<LogEvent>) -> TickOutput {
        let horizon = self.next_horizon(now);
        self.finish_with_horizon(now, horizon, fx, Vec::new(), extra_log)
    }

    fn finish_with_horizon(
        &mut self,
        now: u64,
        horizon: Option<ManeuverHorizon>,
        fx: Effects,
        tick_voice: Vec<VoiceCmd>,
        mut extra_log: Vec<LogEvent>,
    ) -> TickOutput {
        let mut log = std::mem::take(&mut self.pending_log);
        log.extend(fx.log);
        log.append(&mut extra_log);
        log.sort_by_key(|l| l.at_mono_ms); // stable: deterministic order
                                           // The freshness limit can turn tracking into uncertain without new input.
        let stale_at = self.route.as_ref().and_then(|_| self.aligner.stale_at(now));
        let mut ui_cmds = std::mem::take(&mut self.pending_ui);
        ui_cmds.extend(fx.ui_cmds);
        let mut voice_cmds = std::mem::take(&mut self.pending_voice);
        voice_cmds.extend(tick_voice);
        if !voice_cmds.is_empty() {
            self.voice.mark_all_dispatched();
        }
        let mut planner_cmds = std::mem::take(&mut self.pending_planner);
        planner_cmds.extend(fx.planner_cmds);
        // In order: a consent and its cancel in the same output leave nothing waiting.
        for c in &planner_cmds {
            match c {
                PlannerCmd::Commit {
                    req_id, route_key, ..
                } => {
                    let reason = if self
                        .undo_return
                        .as_ref()
                        .is_some_and(|u| u.undo_req_id == *req_id)
                    {
                        RouteChangeReason::Undo
                    } else if self.pending_override_commits.contains_key(req_id) {
                        RouteChangeReason::Override
                    } else if matches!(&self.undo, UndoState::Consented(c) if c.req_id == *req_id) {
                        RouteChangeReason::Avoid
                    } else {
                        RouteChangeReason::Reroute
                    };
                    self.issued_commits
                        .push((req_id.clone(), route_key.clone(), reason));
                }
                PlannerCmd::CancelCommit { req_id } => {
                    self.issued_commits.retain(|(r, _, _)| r != req_id);
                    self.pending_override_commits.remove(req_id);
                }
                _ => {}
            }
        }
        let next_wake_mono_ms = [
            self.planner.next_wake(),
            self.avoid.target().map(|t| t.deadline_mono_ms),
            self.avoid_voice_wake(now),
            match &self.avoid {
                AvoidState::Searching {
                    budget_deadline_mono_ms,
                    ..
                } => *budget_deadline_mono_ms,
                _ => None,
            },
            self.override_state
                .target()
                .map(OverrideTarget::expiry_wake_mono_ms),
            self.active_detour_wake_mono_ms(),
            stale_at,
            self.frames.last_ref_expires_at(),
            self.frames.window_expires_at(),
            self.history.next_wake(now),
            self.voice.next_wake(now),
        ]
        .into_iter()
        .flatten()
        .min();
        TickOutput {
            horizon,
            voice_cmds,
            ui_cmds,
            planner_cmds,
            next_wake_mono_ms,
            log,
        }
    }

    /// The horizon frame for `now`, only when its content changed.
    fn next_horizon(&mut self, now: u64) -> Option<ManeuverHorizon> {
        let status = self.horizon_status(now)?;
        let route = self.route.as_ref()?;
        let progress = self.aligner.progress_cm();
        let sampled = self.last_fix_at.unwrap_or(now);
        self.frames.next(
            route,
            status,
            progress,
            sampled,
            self.align_cfg.fix_stale_ms,
            now,
            self.avoid.offer(),
        )
    }

    /// `dc_validate_override` (02 §2.1 #7, 03 §4.1 / §4.2): deterministic Safety Gate for the
    /// SLM's 1-line command code.
    /// - Note: SLM `YES` never confirms a route change (consent = Rust dictionary match "はい"
    ///   or `user_tap`, ADR-0007).
    pub fn validate_override(
        &mut self,
        req: ValidateOverrideRequest,
    ) -> Result<ValidateOverrideResult, CoreError> {
        validate_intent_contract(&req.contract)?;
        let rejected = |code| Ok(ValidateOverrideResult::Rejected { code });
        let cmd = match command_line::parse(&req.code_line) {
            Ok(c) => c,
            Err(_) => return rejected(RejectCode::Syntax),
        };
        let at = req.utterance_mono_ms;
        let now = self.last_now_mono_ms.map_or(at, |p| p.max(at));
        let mut detour_log = Vec::new();
        self.expire_active_detour(now, &mut detour_log);
        self.pending_log.extend(detour_log);
        if let Some(ref current_rk) = self.current_route_key {
            if req.contract.route_key != *current_rk {
                return rejected(RejectCode::StaleRevision);
            }
        }
        match cmd {
            Command::Cxl => self.handle_cxl_override(now, at, req.pending_offer_id.as_deref()),
            // L3 BMK ("あとで詳しく", 03 §4.1, 05 §6.2): target is the currently Speaking POI,
            // otherwise the most recent Completed / Interrupted POI within p3_bmk_window_ms
            // (default 60 s). Never guesses another POI -> NO_PENDING_TARGET.
            Command::Bmk => match self.history.resolve_bmk_target(at) {
                Some(poi_id) => {
                    self.pending_ui.push(UiCmd::SaveForLater {
                        poi_id: poi_id.clone(),
                        reason: SaveForLaterReason::Bmk,
                    });
                    self.pending_log.push(log_at(
                        at,
                        "p3_bmk_saved",
                        Some(format!("poi_id={poi_id}")),
                    ));
                    Ok(ValidateOverrideResult::Bookmarked { poi_id })
                }
                None => {
                    self.pending_log.push(log_at(
                        at,
                        "p3_bmk_rejected",
                        Some("NO_PENDING_TARGET".to_owned()),
                    ));
                    rejected(RejectCode::NoPendingTarget)
                }
            },
            // SLM YES never confirms anything (03 §4.2, ADR-0007).
            Command::Yes => {
                let has_target = req.pending_offer_id.is_some()
                    || matches!(self.override_state, OverrideState::Confirming { .. })
                    || matches!(self.avoid, AvoidState::Offered { .. });
                if !has_target {
                    rejected(RejectCode::NoPendingTarget)
                } else {
                    self.pending_log.push(log_at(
                        at,
                        "slm_yes_ignored",
                        Some("reconfirm_only".into()),
                    ));
                    rejected(RejectCode::NoEffect)
                }
            }
            Command::No => {
                if let Some(res) = self.dismiss_active_confirm(at, req.pending_offer_id.as_deref())
                {
                    return Ok(res);
                }
                rejected(RejectCode::NoPendingTarget)
            }
            Command::Noop | Command::Why => rejected(RejectCode::NoEffect),
            Command::Ovr(args) => self.validate_ovr(now, req, args),
        }
    }

    fn dismiss_active_confirm(
        &mut self,
        at: u64,
        pending_offer_id: Option<&str>,
    ) -> Option<ValidateOverrideResult> {
        if let OverrideState::Confirming {
            req_id,
            target,
            voice_token,
        } = &self.override_state
        {
            if pending_offer_id
                .is_none_or(|p| p == target.override_id || p == target.confirm_screen_id)
            {
                let override_id = target.override_id.clone();
                let req_id = req_id.clone();
                let stop_tok = voice_token.clone();
                self.pending_ui.push(UiCmd::Dismiss {
                    target_id: override_id.clone(),
                    reason: DismissReason::Cancelled,
                });
                self.pending_log.push(log_req(
                    at,
                    "override_confirm_cancelled",
                    &req_id,
                    &override_id,
                ));
                self.stop_p2_if_active(stop_tok.as_deref());
                self.override_state = OverrideState::Idle;
                return Some(ValidateOverrideResult::Undone { req_id });
            }
        }
        if let AvoidState::Offered {
            req_id,
            offer,
            voice_token,
            ..
        } = &self.avoid
        {
            if pending_offer_id.is_none_or(|p| p == offer.offer_id) {
                let offer_id = offer.offer_id.clone();
                let req_id = req_id.clone();
                let stop_tok = voice_token.clone();
                self.pending_ui.push(UiCmd::Dismiss {
                    target_id: offer_id.clone(),
                    reason: DismissReason::Cancelled,
                });
                self.pending_log
                    .push(log_req(at, "avoid_offer_cancelled", &req_id, &offer_id));
                self.stop_p2_if_active(stop_tok.as_deref());
                self.avoid = AvoidState::Idle;
                self.avoid_voice_wake_ms = None;
                return Some(ValidateOverrideResult::Undone { req_id });
            }
        }
        None
    }

    fn handle_cxl_override(
        &mut self,
        now: u64,
        at: u64,
        pending_offer_id: Option<&str>,
    ) -> Result<ValidateOverrideResult, CoreError> {
        if let Some(res) = self.dismiss_active_confirm(at, pending_offer_id) {
            return Ok(res);
        }
        if pending_offer_id.is_none() {
            // Cancel an in-flight override search if one exists.
            match std::mem::replace(&mut self.override_state, OverrideState::Idle) {
                OverrideState::Searching { req_id, .. } => {
                    let mut fx = Effects::default();
                    self.planner.cancel_search(now, &req_id, &mut fx);
                    self.pending_planner.extend(fx.planner_cmds);
                    self.pending_log.extend(fx.log);
                    return Ok(ValidateOverrideResult::Undone { req_id });
                }
                OverrideState::Queued { target } | OverrideState::WaitingSlot { target } => {
                    self.planner.drop_pending_priority(SearchPriority::Override);
                    return Ok(ValidateOverrideResult::Undone {
                        req_id: target.override_id,
                    });
                }
                OverrideState::Ready { req_id, .. } => {
                    return Ok(ValidateOverrideResult::Undone { req_id });
                }
                OverrideState::Idle | OverrideState::Confirming { .. } => {}
            }
            // Otherwise: "戻して" of an avoid / override switch confirmed within 5 s (03 §3.1).
            let mut cmds = Vec::new();
            let mut log = Vec::new();
            let r = self.try_undo(now, at, None, &mut cmds, &mut log);
            if let Err(code) = r {
                self.undo_refused(at, code, &mut log);
            }
            self.pending_planner.extend(cmds);
            self.pending_log.extend(log);
            return match r {
                Ok(req_id) => Ok(ValidateOverrideResult::Undone { req_id }),
                Err(code) => Ok(ValidateOverrideResult::Rejected { code }),
            };
        }
        Ok(ValidateOverrideResult::Rejected {
            code: RejectCode::NoPendingTarget,
        })
    }

    fn validate_ovr(
        &mut self,
        now: u64,
        req: ValidateOverrideRequest,
        args: OvrArgs,
    ) -> Result<ValidateOverrideResult, CoreError> {
        let rejected = |code| Ok(ValidateOverrideResult::Rejected { code });
        let contract = req.contract;
        let l2_rc = contract.profile.right_turn_penalty_permille;
        let l2_nr = contract.profile.narrow_road_penalty_permille;
        let l2_mg = contract.profile.merge_penalty_permille;

        // 1. STALE_REVISION on route_key (always checked, 03 §4.2).
        let Some(current_rk) = self.current_route_key.clone() else {
            return rejected(RejectCode::StaleRevision);
        };
        if contract.route_key != current_rk {
            return rejected(RejectCode::StaleRevision);
        }

        // 2. EXPIRED: now_mono_ms > utterance_mono_ms + 30 s (03 §4.2).
        let expires_at_mono_ms = req
            .utterance_mono_ms
            .saturating_add(self.override_expiry_ms);
        if now > expires_at_mono_ms {
            return rejected(RejectCode::Expired);
        }

        // 3. jp=next / jp=last resolution and ref_frame_seq staleness (03 §4.1 / §4.2).
        // `ref_frame_seq` is checked ONLY when `jp` is specified AND the referenced `refs`
        // entry changed since `ref_frame_seq`. Weight/detour-only OVR never fails on frame_seq.
        let mut junction_preferences = Vec::new();
        let mut jp_edge_pair: Option<(u64, u64)> = None;
        let mut jp_deadline_mono_ms: Option<u64> = None;
        let mut review_proposal: Option<serde_json::Value> = None;
        match args.jp {
            Some(JpRef::Next) => {
                let cur_next = self.frames.refs().and_then(|r| r.next.as_ref()).cloned();
                if req.ref_frame_seq != self.frames.frame_seq() {
                    let Some(old_refs) = self.frames.refs_at(req.ref_frame_seq) else {
                        return rejected(RejectCode::StaleRevision);
                    };
                    let old_id = old_refs.next.as_ref().map(|j| (&j.ref_, &j.maneuver_id));
                    let cur_id = cur_next.as_ref().map(|j| (&j.ref_, &j.maneuver_id));
                    if old_id != cur_id {
                        return rejected(RejectCode::StaleRevision);
                    }
                }
                let Some(next_ref) = cur_next else {
                    return rejected(RejectCode::UnknownRef);
                };
                if now >= next_ref.deadline_mono_ms
                    || req.utterance_mono_ms >= next_ref.deadline_mono_ms
                {
                    return rejected(RejectCode::Expired);
                }
                jp_deadline_mono_ms = Some(next_ref.deadline_mono_ms);
                jp_edge_pair = self.route.as_ref().and_then(|r| {
                    r.maneuvers
                        .iter()
                        .find(|m| m.id == next_ref.maneuver_id)
                        .and_then(|m| r.edge_pair_at(m.anchor.along_route_cm))
                });
                junction_preferences.push(JunctionPreference {
                    ref_: next_ref.ref_,
                    mode: JunctionMode::AvoidIfPractical,
                });
            }
            Some(JpRef::Last) => {
                let cur_last = self.frames.refs().and_then(|r| r.last.as_ref()).cloned();
                if req.ref_frame_seq != self.frames.frame_seq() {
                    let Some(old_refs) = self.frames.refs_at(req.ref_frame_seq) else {
                        return rejected(RejectCode::StaleRevision);
                    };
                    let old_id = old_refs.last.as_ref().map(|p| (&p.ref_, &p.maneuver_id));
                    let cur_id = cur_last.as_ref().map(|p| (&p.ref_, &p.maneuver_id));
                    if old_id != cur_id {
                        return rejected(RejectCode::StaleRevision);
                    }
                }
                // 03 §4.1: jp=last missing is not an error — simply produce no review_proposal.
                if let Some(passed) = cur_last {
                    review_proposal = Some(serde_json::json!({
                        "origin": "jp_last",
                        "ref": passed.ref_,
                        "maneuver_id": passed.maneuver_id,
                        "passed_at_mono_ms": passed.passed_at_mono_ms,
                        "passed_along_cm": passed.passed_along_cm,
                    }));
                }
            }
            None => {}
        }

        // 4. NO_EFFECT: expanded 3-axis weights equal current (L2 × active L3), detour
        // unchanged, and no `jp` specified (03 §4.2).
        let scale = L3LevelScale::default();
        let cur_l3 = self.active_l3_weights.clone();
        let cur_detour = self.active_detour;
        let prev_detour_expires_at_mono_ms = if cur_detour == Detour::Tight {
            self.active_detour_expires_at_mono_ms
        } else {
            None
        };
        let new_l3 = Weights {
            crossing_right: args.rc.or(cur_l3.crossing_right),
            narrow_road: args.nr.or(cur_l3.narrow_road),
            merge: args.mg.or(cur_l3.merge),
        };
        let new_detour = args.dt.unwrap_or(cur_detour);
        let new_detour_expires_at_mono_ms = match (args.dt, new_detour) {
            (Some(Detour::Tight), _) => Some(expires_at_mono_ms),
            (_, Detour::Tight) => prev_detour_expires_at_mono_ms.or(Some(expires_at_mono_ms)),
            (_, Detour::Standard) => None,
        };
        let cur_w = (
            rank::combined_weight_permille(l2_rc, cur_l3.crossing_right, &scale),
            rank::combined_weight_permille(l2_nr, cur_l3.narrow_road, &scale),
            rank::combined_weight_permille(l2_mg, cur_l3.merge, &scale),
        );
        let new_w = (
            rank::combined_weight_permille(l2_rc, new_l3.crossing_right, &scale),
            rank::combined_weight_permille(l2_nr, new_l3.narrow_road, &scale),
            rank::combined_weight_permille(l2_mg, new_l3.merge, &scale),
        );
        let weights_changed = new_w != cur_w;
        let detour_changed = new_detour != cur_detour;
        let has_jp_next = args.jp == Some(JpRef::Next);
        if !weights_changed && !detour_changed && args.jp.is_none() {
            return rejected(RejectCode::NoEffect);
        }

        let override_id = format!("ovr-{}", self.next_override_seq);
        self.next_override_seq += 1;
        let plan_request_id = self
            .planner
            .plan()
            .map(|p| p.plan_request_id.clone())
            .unwrap_or_else(|| "drive".to_owned());
        let override_ = PersonalRoutingOverride {
            schema_version: SchemaV1,
            intent_contract_id: contract.intent_contract_id,
            plan_request_id,
            trip_revision: current_rk.trip_revision,
            action: OverrideAction::SuggestRoutePreference,
            weights: new_l3.clone(),
            junction_preferences,
            through_ref: None,
            detour: new_detour,
            expires_at_mono_ms,
        };

        // 5. Route search needed? `jp=last` alone records S12 proposal without changing route.
        let needs_route_search = weights_changed || detour_changed || has_jp_next;
        if needs_route_search {
            // Supersede any previous pending override (consent never carries over, ADR-0007).
            match std::mem::replace(&mut self.override_state, OverrideState::Idle) {
                OverrideState::Confirming {
                    target,
                    voice_token,
                    ..
                } => {
                    self.pending_ui.push(UiCmd::Dismiss {
                        target_id: target.override_id,
                        reason: DismissReason::Superseded,
                    });
                    self.stop_p2_if_active(voice_token.as_deref());
                }
                OverrideState::Searching { req_id, .. } => {
                    let mut fx = Effects::default();
                    self.planner.cancel_search(now, &req_id, &mut fx);
                    self.pending_planner.extend(fx.planner_cmds);
                    self.pending_log.extend(fx.log);
                }
                OverrideState::WaitingSlot { .. } | OverrideState::Queued { .. } => {
                    self.planner.drop_pending_priority(SearchPriority::Override);
                }
                OverrideState::Idle | OverrideState::Ready { .. } => {}
            }
            let confirm_screen_id = format!("confirm-{override_id}");
            self.override_state = OverrideState::Queued {
                target: OverrideTarget {
                    override_id: override_id.clone(),
                    confirm_screen_id,
                    route_key: current_rk.clone(),
                    expires_at_mono_ms,
                    w_right: new_w.0,
                    w_narrow: new_w.1,
                    w_merge: new_w.2,
                    prev_l3_weights: cur_l3,
                    new_l3_weights: new_l3,
                    prev_detour: cur_detour,
                    new_detour,
                    prev_detour_expires_at_mono_ms,
                    new_detour_expires_at_mono_ms,
                    max_detour_ratio_permille: contract.profile.max_detour_ratio_permille,
                    has_jp_next,
                    jp_edge_pair,
                    jp_deadline_mono_ms,
                    start_progress_cm: self.aligner.progress_cm().unwrap_or(0),
                },
            };
        }

        self.pending_log.push(log_at(
            req.utterance_mono_ms,
            "override_applied",
            Some(format!(
                "override_id={override_id} utterance_id={} search={needs_route_search}",
                req.utterance_id
            )),
        ));
        Ok(ValidateOverrideResult::Applied {
            override_id,
            override_,
            review_proposal,
            route_key: current_rk,
            expires_at_mono_ms,
        })
    }
}

fn validate_intent_contract(contract: &IntentContract) -> Result<(), CoreError> {
    if contract.intent_contract_id.is_empty() {
        return Err(CoreError::new(
            ErrorCode::Schema,
            "validate_override: intent_contract_id must not be empty",
        ));
    }
    if contract.route_key.trip_id.is_empty() || contract.route_key.graph_version.is_empty() {
        return Err(CoreError::new(
            ErrorCode::Schema,
            "validate_override: route_key.trip_id and graph_version must not be empty",
        ));
    }
    let l2_range = L2_PENALTY_PERMILLE_MIN..=L2_PENALTY_PERMILLE_MAX;
    if !l2_range.contains(&contract.profile.right_turn_penalty_permille)
        || !l2_range.contains(&contract.profile.narrow_road_penalty_permille)
        || !l2_range.contains(&contract.profile.merge_penalty_permille)
    {
        return Err(CoreError::new(
            ErrorCode::Schema,
            "validate_override: L2 *_penalty_permille must be in 250..=4000",
        ));
    }
    if let Some(r) = contract.profile.max_detour_ratio_permille {
        if !(MAX_DETOUR_RATIO_PERMILLE_MIN..=MAX_DETOUR_RATIO_PERMILLE_MAX).contains(&r) {
            return Err(CoreError::new(
                ErrorCode::Schema,
                "validate_override: max_detour_ratio_permille must be in 1000..=1350",
            ));
        }
    }
    Ok(())
}

fn log_req(at: u64, what: &str, req_id: &str, detail: &str) -> LogEvent {
    LogEvent {
        at_mono_ms: at,
        what: what.to_owned(),
        req_id: Some(req_id.to_owned()),
        detail: Some(detail.to_owned()),
    }
}

fn log_at(at: u64, what: &str, detail: Option<String>) -> LogEvent {
    LogEvent {
        at_mono_ms: at,
        what: what.to_owned(),
        req_id: None,
        detail,
    }
}
