//! P1 turn-by-turn voice guidance and P1/P2/P3 arbitration (docs 04 §4.1, 05 §5, 05 §5.1).
//! Integer-only (enforced by clippy lints and `tests/no_float.rs`).
//!
//! Single-source principle (04 §1, Gate 7):
//! - Maneuver announcements read ONLY from the current `ManeuverHorizon` (`upcoming[0]`, plus
//!   `upcoming[1]` when it shares the same `group_id`). Voice never re-derives grouping
//!   thresholds; it inspects `HorizonEntry.group_id` alone (04 §2.1, 05 §5).
//! - Timing (04 §4.1, 05 §5.1):
//!   - `maneuver_prepare`: ordinary 30 s / motorway 60 s before anchor, judged by
//!     `eta_range.typical`, with `distance_m` rounded per 04 §4.1.
//!   - `maneuver_now`: ordinary 8 s / motorway 20 s before anchor, judged by
//!     `eta_range.earliest` (so arriving earlier than typical does not delay guidance).
//!   - `arrive`: waypoint (`via: true` → `params.stop = "via"`) or final destination
//!     (`params.stop = "destination"`) at the `maneuver_now` timing (no `maneuver_prepare`).
//!   - Roundabout (`arrow = "roundabout"`): includes `params.exit_number` (integer >= 1) when
//!     `Maneuver.roundabout_exit_number` is present, omitted when unknown (04 §2.1 #6, 05 §5.1).
//!   - `route_changed`: immediately after `dc_route_commit` replaces the route, with
//!     `reason: reroute | avoid | override | undo` and signed `delta_eta_s: i32`.
//! - Arbitration & revision safety (05 §5, 05 §5.1, Gate 7):
//!   - Every utterance token is an opaque string `<= 64` chars, never reused within a session.
//!   - P1 preempts active P2/P3 (`Stop` emitted before `Speak`).
//!   - Active phone calls (`call_state.active`) and lost audio focus
//!     (`audio_focus_lost`..`audio_focus_gained`) suppress new P2 utterances and `Stop` active P2
//!     utterances (matching P3; P1 is unaffected).
//!   - Route change stops active utterances from the old revision and clears un-spoken state so
//!     old revisions produce zero speech.
//!   - Deduplicated per `speech_key = group_id.unwrap_or(maneuver.id)` on the current route.
#![deny(clippy::float_arithmetic, clippy::cast_precision_loss)]

use crate::route::LoadedRoute;
use contracts::horizon::{Arrow, HorizonStatus, ManeuverHorizon, ManeuverId};
use contracts::tick::{
    LogEvent, VoiceCmd, VoiceParamValue, VoicePriority, UTTERANCE_TOKEN_MAX_LEN,
};
use contracts::RouteKey;
use std::collections::{BTreeMap, BTreeSet};

/// Provisional P1 maneuver guidance lead times (04 §4.1, 05 §5.1, 07 §1).
pub const PREPARE_CITY_MS: u64 = 30_000;
pub const PREPARE_MOTORWAY_MS: u64 = 60_000;
pub const NOW_CITY_MS: u64 = 8_000;
pub const NOW_MOTORWAY_MS: u64 = 20_000;

/// Canonical P1 template IDs (05 §5.1).
pub const TEMPLATE_MANEUVER_PREPARE: &str = "maneuver_prepare";
pub const TEMPLATE_MANEUVER_NOW: &str = "maneuver_now";
pub const TEMPLATE_ARRIVE: &str = "arrive";
pub const TEMPLATE_ROUTE_CHANGED: &str = "route_changed";

/// Canonical P2 template IDs (05 §5.1).
pub const TEMPLATE_AVOID_CHIP: &str = "avoid_chip";
pub const TEMPLATE_OVERRIDE_CONFIRM: &str = "override_confirm";
pub const TEMPLATE_OVERRIDE_NO_ROUTE: &str = "override_no_route";
pub const TEMPLATE_UNDO_UNAVAILABLE: &str = "undo_unavailable";

/// All canonical fixed-template IDs defined in 05 §5.1.
pub const CANONICAL_TEMPLATE_IDS: &[&str] = &[
    TEMPLATE_MANEUVER_PREPARE,
    TEMPLATE_MANEUVER_NOW,
    TEMPLATE_ARRIVE,
    TEMPLATE_ROUTE_CHANGED,
    TEMPLATE_AVOID_CHIP,
    TEMPLATE_OVERRIDE_CONFIRM,
    TEMPLATE_OVERRIDE_NO_ROUTE,
    TEMPLATE_UNDO_UNAVAILABLE,
];

/// Why a route replacement (`dc_route_commit`) occurred (05 §5.1 `route_changed.reason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RouteChangeReason {
    Reroute,
    Avoid,
    Override,
    Undo,
}

impl RouteChangeReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reroute => "reroute",
            Self::Avoid => "avoid",
            Self::Override => "override",
            Self::Undo => "undo",
        }
    }
}

/// P1 maneuver guidance lead-time configuration (04 §4.1 / 07 §1 defaults).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceConfig {
    pub prepare_city_ms: u64,
    pub prepare_motorway_ms: u64,
    pub now_city_ms: u64,
    pub now_motorway_ms: u64,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            prepare_city_ms: PREPARE_CITY_MS,
            prepare_motorway_ms: PREPARE_MOTORWAY_MS,
            now_city_ms: NOW_CITY_MS,
            now_motorway_ms: NOW_MOTORWAY_MS,
        }
    }
}

/// Distance rounding for `distance_m` / `then_distance_m` (04 §4.1):
/// - `>= 1000 m`: 100 m (0.1 km) steps
/// - `300..1000 m`: 50 m steps
/// - `< 300 m`: 10 m steps
///
/// Provisional rounding mode: integer half-up `(d + step / 2) / step * step`.
pub fn round_distance_m(distance_m: u32) -> u32 {
    let step = if distance_m >= 1_000 {
        100
    } else if distance_m >= 300 {
        50
    } else {
        10
    };
    distance_m.saturating_add(step / 2) / step * step
}

/// Converts a signed millisecond ETA delta into signed `i32` seconds (`delta_eta_s`, 05 §5.1).
/// Integer half-away-from-zero rounding, clamped to `i32::MIN..=i32::MAX`.
pub fn ms_to_signed_s(delta_ms: i64) -> i32 {
    let rounded = if delta_ms >= 0 {
        delta_ms.saturating_add(500) / 1_000
    } else {
        delta_ms.saturating_sub(500) / 1_000
    };
    rounded.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// Parsed fields of a P1 maneuver utterance token emitted by [`VoiceScheduler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct P1ManeuverToken<'a> {
    pub trip_id: &'a str,
    pub trip_revision: u64,
    pub route_revision: u64,
    pub leg_index: u32,
    pub ordinal: u32,
    pub stage: &'a str,
    pub generation: u64,
}

/// Parses a P1 maneuver token (`p1:{trip_id}:{trip_rev}:{route_rev}:{leg}:{ord}:{stage}:{gen}`).
/// Returns `None` for non-maneuver tokens (e.g. `route_changed`, P2, P3).
pub fn parse_p1_maneuver_token(token: &str) -> Option<P1ManeuverToken<'_>> {
    let rest = token.strip_prefix("p1:")?;
    let mut parts = rest.rsplitn(7, ':');
    let generation = parts.next()?.parse().ok()?;
    let stage = parts.next()?;
    if !matches!(stage, "prepare" | "now" | "arrive") {
        return None;
    }
    let ordinal = parts.next()?.parse().ok()?;
    let leg_index = parts.next()?.parse().ok()?;
    let route_revision = parts.next()?.parse().ok()?;
    let trip_revision = parts.next()?.parse().ok()?;
    let trip_id = parts.next()?;
    Some(P1ManeuverToken {
        trip_id,
        trip_revision,
        route_revision,
        leg_index,
        ordinal,
        stage,
        generation,
    })
}

/// Parses the `route_revision` encoded in any P1 token (maneuver or `route_changed`).
pub fn p1_token_route_revision(token: &str) -> Option<u64> {
    if let Some(m) = parse_p1_maneuver_token(token) {
        return Some(m.route_revision);
    }
    let rest = token.strip_prefix("p1:")?;
    let mut parts = rest.rsplitn(6, ':');
    let _generation: u64 = parts.next()?.parse().ok()?;
    let _reason = parts.next()?;
    if parts.next()? != "route_changed" {
        return None;
    }
    let route_revision: u64 = parts.next()?.parse().ok()?;
    let _trip_revision: u64 = parts.next()?.parse().ok()?;
    let _trip_id = parts.next()?;
    Some(route_revision)
}

/// Parses the `route_revision` encoded in any P2 token
/// (`p2:{trip_id}:{route_rev}:{template_id}:{gen}`).
pub fn p2_token_route_revision(token: &str) -> Option<u64> {
    let rest = token.strip_prefix("p2:")?;
    let mut parts = rest.rsplitn(4, ':');
    let _generation: u64 = parts.next()?.parse().ok()?;
    let _template_id = parts.next()?;
    let route_revision: u64 = parts.next()?.parse().ok()?;
    let _trip_id = parts.next()?;
    Some(route_revision)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveUtterance {
    token: String,
    is_maneuver: bool,
    /// `false` while queued in `pending_voice` before a `dc_tick` has sent it to Kotlin;
    /// `true` once included in a `TickOutput.voice_cmds`.
    dispatched: bool,
}

/// Single Rust P1 guidance & P1/P2 arbitration state held by `Session` (05 §5).
#[derive(Debug, Clone)]
pub struct VoiceScheduler {
    cfg: VoiceConfig,
    /// Monotonic generation counter across the entire session (never reset on route change).
    generation: u64,
    /// Current route's `route_revision` (set on commit / resume).
    route_revision: Option<u64>,
    /// `(leg_index, ordinal)` of each `speech_key` (`group_id.unwrap_or(maneuver.id)`) on the
    /// current route that has already emitted `maneuver_prepare` (or been superseded by `now`).
    spoken_prepare: BTreeSet<(u32, u32)>,
    /// `(leg_index, ordinal)` of each `speech_key` on the current route that has already
    /// emitted `maneuver_now` or `arrive`.
    spoken_now: BTreeSet<(u32, u32)>,
    /// Active (not yet `tts_done` / `tts_stopped` / stopped) P1 utterances.
    active_p1: Vec<ActiveUtterance>,
    /// Active P2 utterances (preempted with `Stop` when P1, call, or audio focus loss arrives).
    active_p2: Vec<ActiveUtterance>,
    /// Phone call active (`EventBody::CallState { active }`; 05 §5: suppresses/stops P2).
    call_active: bool,
    /// Audio focus lost (`EventBody::AudioFocusLost`..`AudioFocusGained`; 05 §5: suppresses/stops P2).
    audio_focus_lost: bool,
    /// Earliest future (`> now`) P1 maneuver speech time for `next_wake_mono_ms`.
    next_p1_wake_ms: Option<u64>,
}

impl VoiceScheduler {
    pub fn new(cfg: VoiceConfig) -> Self {
        Self {
            cfg,
            generation: 0,
            route_revision: None,
            spoken_prepare: BTreeSet::new(),
            spoken_now: BTreeSet::new(),
            active_p1: Vec::new(),
            active_p2: Vec::new(),
            call_active: false,
            audio_focus_lost: false,
            next_p1_wake_ms: None,
        }
    }

    /// True while phone call is active or audio focus is lost (05 §5: P2 suppressed).
    pub fn is_p2_suppressed(&self) -> bool {
        self.call_active || self.audio_focus_lost
    }

    /// Current suppression reason for logging (`None` when P2 may speak).
    pub fn p2_suppression_reason(&self) -> Option<&'static str> {
        match (self.call_active, self.audio_focus_lost) {
            (true, true) => Some("call_active+audio_focus_lost"),
            (true, false) => Some("call_active"),
            (false, true) => Some("audio_focus_lost"),
            (false, false) => None,
        }
    }

    /// Current committed route revision tracked by the voice scheduler.
    pub fn route_revision(&self) -> Option<u64> {
        self.route_revision
    }

    /// `dc_session_new` with `resume`: adopts the resumed route's revision without emitting
    /// `route_changed`.
    pub fn on_resume(&mut self, route_key: &RouteKey) {
        self.route_revision = Some(route_key.route_revision.0);
        self.spoken_prepare.clear();
        self.spoken_now.clear();
        self.active_p1.clear();
        self.active_p2.clear();
        self.next_p1_wake_ms = None;
    }

    /// Route replaced (`dc_route_commit` succeeded) or test key changed:
    /// - stops any dispatched utterances from the old route (and drops un-dispatched ones),
    /// - resets per-route spoken state so un-spoken old-revision maneuvers can never fire,
    /// - if `change` is `Some((reason, delta_eta_ms))`, queues P1 `route_changed`.
    pub fn on_route_changed(
        &mut self,
        now: u64,
        new_key: &RouteKey,
        change: Option<(RouteChangeReason, i64)>,
        pending_voice: &mut Vec<VoiceCmd>,
        log: &mut Vec<LogEvent>,
    ) {
        for u in self.active_p1.drain(..).chain(self.active_p2.drain(..)) {
            if u.dispatched {
                pending_voice.push(VoiceCmd::Stop { token: u.token });
            } else {
                remove_unsent_speak(pending_voice, &u.token);
            }
        }
        self.spoken_prepare.clear();
        self.spoken_now.clear();
        self.next_p1_wake_ms = None;
        self.route_revision = Some(new_key.route_revision.0);

        if let Some((reason, delta_eta_ms)) = change {
            let delta_eta_s = ms_to_signed_s(delta_eta_ms);
            let token = self.next_route_changed_token(new_key, reason);
            let mut params = BTreeMap::new();
            params.insert(
                "reason".to_owned(),
                VoiceParamValue::enum_str(reason.as_str()),
            );
            params.insert("delta_eta_s".to_owned(), VoiceParamValue::from(delta_eta_s));
            pending_voice.push(VoiceCmd::Speak {
                token: token.clone(),
                priority: VoicePriority::P1,
                template_id: TEMPLATE_ROUTE_CHANGED.to_owned(),
                params,
            });
            self.active_p1.push(ActiveUtterance {
                token,
                is_maneuver: false,
                dispatched: false,
            });
            log.push(log_at(
                now,
                "p1_route_changed",
                Some(format!(
                    "reason={} delta_eta_s={delta_eta_s} rev={}",
                    reason.as_str(),
                    new_key.route_revision.0
                )),
            ));
        }
    }

    /// Queue a P2 fixed-template utterance unless suppressed by an active phone call or lost
    /// audio focus (05 §5). Returns `Some(token)` when queued, or `None` when suppressed.
    pub fn emit_p2(
        &mut self,
        at: u64,
        route_key: Option<&RouteKey>,
        template_id: &str,
        params: BTreeMap<String, VoiceParamValue>,
        pending_voice: &mut Vec<VoiceCmd>,
        log: &mut Vec<LogEvent>,
    ) -> Option<String> {
        if let Some(reason) = self.p2_suppression_reason() {
            log.push(log_at(
                at,
                "p2_suppressed",
                Some(format!("template={template_id} reason={reason}")),
            ));
            return None;
        }
        let token = self.next_p2_token(route_key, template_id);
        pending_voice.push(VoiceCmd::Speak {
            token: token.clone(),
            priority: VoicePriority::P2,
            template_id: template_id.to_owned(),
            params,
        });
        self.active_p2.push(ActiveUtterance {
            token: token.clone(),
            is_maneuver: false,
            dispatched: false,
        });
        Some(token)
    }

    /// Stop a specific active P2 utterance (e.g. when its confirmation or avoid chip is
    /// dismissed, expired, cancelled, superseded, or consented).
    /// Dispatched utterances receive `Stop`; un-dispatched utterances queued in `pending_voice`
    /// are removed so they are never spoken.
    pub fn stop_p2(&mut self, token: &str, pending_voice: &mut Vec<VoiceCmd>) -> bool {
        let Some(pos) = self.active_p2.iter().position(|u| u.token == token) else {
            return false;
        };
        let u = self.active_p2.remove(pos);
        if u.dispatched {
            pending_voice.push(VoiceCmd::Stop { token: u.token });
        } else {
            remove_unsent_speak(pending_voice, &u.token);
        }
        true
    }

    /// `EventBody::CallState { active }` (05 §5): while active, stop any dispatched P2
    /// utterances and suppress any unsent P2 utterances queued in `pending_voice`.
    pub fn on_call_state(
        &mut self,
        at: u64,
        active: bool,
        pending_voice: &mut Vec<VoiceCmd>,
        stops: &mut Vec<VoiceCmd>,
        log: &mut Vec<LogEvent>,
    ) {
        self.call_active = active;
        if active {
            self.stop_or_suppress_all_p2(at, "call_active", pending_voice, stops, log);
        }
    }

    /// `EventBody::AudioFocusLost {}` (05 §5): stop any dispatched P2 utterances and suppress
    /// any unsent P2 utterances queued in `pending_voice`.
    pub fn on_audio_focus_lost(
        &mut self,
        at: u64,
        pending_voice: &mut Vec<VoiceCmd>,
        stops: &mut Vec<VoiceCmd>,
        log: &mut Vec<LogEvent>,
    ) {
        self.audio_focus_lost = true;
        self.stop_or_suppress_all_p2(at, "audio_focus_lost", pending_voice, stops, log);
    }

    /// `EventBody::AudioFocusGained {}` (05 §5): restores P2 eligibility (never resumes a
    /// previously stopped utterance).
    pub fn on_audio_focus_gained(&mut self) {
        self.audio_focus_lost = false;
    }

    /// Preempt active P2 utterances when P1 is speaking on this tick (05 §5: P1 > P2 > P3).
    /// Dispatched P2 utterances receive `Stop`; un-dispatched P2 utterances queued on the same
    /// tick are dropped so P2 never plays over or right before P1.
    pub fn preempt_p2_for_p1(
        &mut self,
        now: u64,
        pending_voice: &mut Vec<VoiceCmd>,
        stops: &mut Vec<VoiceCmd>,
        log: &mut Vec<LogEvent>,
    ) {
        self.stop_or_suppress_all_p2(now, "p1", pending_voice, stops, log);
    }

    fn stop_or_suppress_all_p2(
        &mut self,
        at: u64,
        reason: &str,
        pending_voice: &mut Vec<VoiceCmd>,
        stops: &mut Vec<VoiceCmd>,
        log: &mut Vec<LogEvent>,
    ) {
        for u in self.active_p2.drain(..) {
            if u.dispatched {
                log.push(log_at(
                    at,
                    &format!("p2_stopped_by_{reason}"),
                    Some(format!("token={}", u.token)),
                ));
                stops.push(VoiceCmd::Stop { token: u.token });
            } else {
                remove_unsent_speak(pending_voice, &u.token);
                log.push(log_at(
                    at,
                    &format!("p2_suppressed_by_{reason}"),
                    Some(format!("token={}", u.token)),
                ));
            }
        }
    }

    /// `EventBody::TtsDone { token }` or `EventBody::TtsStopped { token }`.
    pub fn on_tts_finished(&mut self, token: &str) {
        self.active_p1.retain(|u| u.token != token);
        self.active_p2.retain(|u| u.token != token);
    }

    /// Called once `TickOutput.voice_cmds` is finalized so any newly emitted utterances are
    /// marked as dispatched to Kotlin.
    pub fn mark_all_dispatched(&mut self) {
        for u in &mut self.active_p1 {
            u.dispatched = true;
        }
        for u in &mut self.active_p2 {
            u.dispatched = true;
        }
    }

    /// Earliest future monotonic time when the next P1 maneuver announcement will fire without
    /// new input (`None` when not tracking or no un-spoken maneuver is scheduled).
    pub fn next_wake(&self, now: u64) -> Option<u64> {
        self.next_p1_wake_ms.filter(|&t| t > now)
    }

    /// Evaluate P1 maneuver guidance against the current `ManeuverHorizon` (single source).
    pub fn step(
        &mut self,
        now: u64,
        route: Option<&LoadedRoute>,
        horizon: Option<&ManeuverHorizon>,
        sampled_at_mono_ms: u64,
        voice_cmds: &mut Vec<VoiceCmd>,
        log: &mut Vec<LogEvent>,
    ) {
        self.next_p1_wake_ms = None;
        let (Some(route), Some(horizon)) = (route, horizon) else {
            return;
        };

        // Off-route / rerouting: withhold old direction guidance and stop any active maneuver
        // speech of the current route (04 §3).
        if matches!(
            horizon.status,
            HorizonStatus::OffRoute | HorizonStatus::Rerouting
        ) {
            self.stop_active_maneuver_p1(voice_cmds);
            return;
        }
        if horizon.status != HorizonStatus::Tracking {
            return;
        }

        let Some(first) = horizon.upcoming.first() else {
            return;
        };
        if !first.action_required {
            return;
        }
        // Revision guard: never speak for a maneuver whose revision differs from the committed route.
        if self.route_revision != Some(first.maneuver.id.route_key.route_revision.0) {
            return;
        }
        // Do not emit stale guidance for a maneuver already behind the vehicle (e.g. first fix
        // after tunnel exit before the second confirmation sample drops it from `upcoming`).
        if let Some(progress_cm) = horizon.matched_progress_cm {
            if progress_cm > first.maneuver.anchor.along_route_cm {
                return;
            }
        }
        let Some(eta) = first.eta_range_ms else {
            return;
        };

        let is_motorway = route.motorway_approach(first.maneuver.anchor.along_route_cm);
        let prepare_lead_ms = if is_motorway {
            self.cfg.prepare_motorway_ms
        } else {
            self.cfg.prepare_city_ms
        };
        let now_lead_ms = if is_motorway {
            self.cfg.now_motorway_ms
        } else {
            self.cfg.now_city_ms
        };

        // Confirmed spec (3) / 05 §5.1:
        // - `maneuver_prepare` uses `eta_range.typical`.
        // - `maneuver_now` / `arrive` uses `eta_range.earliest`.
        let prepare_at = sampled_at_mono_ms
            .saturating_add(u64::from(eta.typical))
            .saturating_sub(prepare_lead_ms);
        let now_at = sampled_at_mono_ms
            .saturating_add(u64::from(eta.earliest))
            .saturating_sub(now_lead_ms);

        // Voice inspects ONLY `HorizonEntry.group_id` (04 §2.1, 05 §5).
        let key_id = first.group_id.as_ref().unwrap_or(&first.maneuver.id);
        let speech_key = (key_id.leg_index, key_id.ordinal);
        let second_in_group = first.group_id.as_ref().and_then(|gid| {
            horizon
                .upcoming
                .get(1)
                .filter(|e| e.action_required && e.group_id.as_ref() == Some(gid))
        });

        let is_arrive = first.maneuver.arrow == Arrow::Arrive;
        let now_spoken = self.spoken_now.contains(&speech_key);
        let prepare_spoken = self.spoken_prepare.contains(&speech_key);

        if !now_spoken && now >= now_at {
            // Urgent/stale protection: once `now_at` is reached, skip `maneuver_prepare` and
            // emit `maneuver_now` (or `arrive`) directly.
            self.stop_dispatched_p1(voice_cmds);
            let (template_id, stage, params) = if is_arrive {
                let mut params = BTreeMap::new();
                params.insert(
                    "stop".to_owned(),
                    VoiceParamValue::enum_str(if first.maneuver.via {
                        "via"
                    } else {
                        "destination"
                    }),
                );
                (TEMPLATE_ARRIVE, "arrive", params)
            } else {
                let mut params = BTreeMap::new();
                params.insert(
                    "arrow".to_owned(),
                    VoiceParamValue::enum_str(first.maneuver.arrow.as_str()),
                );
                if first.maneuver.arrow == Arrow::Roundabout {
                    if let Some(exit_num) = first.maneuver.roundabout_exit_number {
                        params.insert(
                            "exit_number".to_owned(),
                            VoiceParamValue::from(u32::from(exit_num)),
                        );
                    }
                }
                if let Some(sec) = second_in_group {
                    params.insert(
                        "then_arrow".to_owned(),
                        VoiceParamValue::enum_str(sec.maneuver.arrow.as_str()),
                    );
                }
                (TEMPLATE_MANEUVER_NOW, "now", params)
            };
            let token = self.next_maneuver_token(&first.maneuver.id, stage);
            voice_cmds.push(VoiceCmd::Speak {
                token: token.clone(),
                priority: VoicePriority::P1,
                template_id: template_id.to_owned(),
                params,
            });
            self.active_p1.push(ActiveUtterance {
                token,
                is_maneuver: true,
                dispatched: false,
            });
            self.spoken_prepare.insert(speech_key);
            self.spoken_now.insert(speech_key);
            log.push(log_at(
                now,
                "p1_maneuver_speak",
                Some(format!(
                    "template={template_id} leg={} ord={} rev={}",
                    first.maneuver.id.leg_index,
                    first.maneuver.id.ordinal,
                    first.maneuver.id.route_key.route_revision.0
                )),
            ));
            return;
        }

        if !is_arrive && !prepare_spoken && now >= prepare_at {
            self.stop_dispatched_p1(voice_cmds);
            let distance_m = round_distance_m(first.from_vehicle_m.unwrap_or(0));
            let mut params = BTreeMap::new();
            params.insert(
                "arrow".to_owned(),
                VoiceParamValue::enum_str(first.maneuver.arrow.as_str()),
            );
            params.insert("distance_m".to_owned(), VoiceParamValue::from(distance_m));
            if first.maneuver.arrow == Arrow::Roundabout {
                if let Some(exit_num) = first.maneuver.roundabout_exit_number {
                    params.insert(
                        "exit_number".to_owned(),
                        VoiceParamValue::from(u32::from(exit_num)),
                    );
                }
            }
            if let Some(sec) = second_in_group {
                params.insert(
                    "then_arrow".to_owned(),
                    VoiceParamValue::enum_str(sec.maneuver.arrow.as_str()),
                );
                if let Some(seg_m) = sec.seg_from_prev_m {
                    params.insert(
                        "then_distance_m".to_owned(),
                        VoiceParamValue::from(round_distance_m(seg_m)),
                    );
                }
            }
            let token = self.next_maneuver_token(&first.maneuver.id, "prepare");
            voice_cmds.push(VoiceCmd::Speak {
                token: token.clone(),
                priority: VoicePriority::P1,
                template_id: TEMPLATE_MANEUVER_PREPARE.to_owned(),
                params,
            });
            self.active_p1.push(ActiveUtterance {
                token,
                is_maneuver: true,
                dispatched: false,
            });
            self.spoken_prepare.insert(speech_key);
            log.push(log_at(
                now,
                "p1_maneuver_speak",
                Some(format!(
                    "template={TEMPLATE_MANEUVER_PREPARE} leg={} ord={} rev={} distance_m={distance_m}",
                    first.maneuver.id.leg_index,
                    first.maneuver.id.ordinal,
                    first.maneuver.id.route_key.route_revision.0
                )),
            ));
            if now_at > now {
                self.next_p1_wake_ms = Some(now_at);
            }
            return;
        }

        // Neither fired yet: schedule the earliest future P1 speech time in `next_wake_mono_ms`.
        if !is_arrive && !prepare_spoken {
            let next_t = prepare_at.min(now_at);
            if next_t > now {
                self.next_p1_wake_ms = Some(next_t);
            }
        } else if !now_spoken && now_at > now {
            self.next_p1_wake_ms = Some(now_at);
        }
    }

    fn stop_dispatched_p1(&mut self, voice_cmds: &mut Vec<VoiceCmd>) {
        let mut kept = Vec::new();
        for u in self.active_p1.drain(..) {
            if u.dispatched {
                voice_cmds.push(VoiceCmd::Stop { token: u.token });
            } else {
                kept.push(u);
            }
        }
        self.active_p1 = kept;
    }

    fn stop_active_maneuver_p1(&mut self, voice_cmds: &mut Vec<VoiceCmd>) {
        let mut kept = Vec::new();
        for u in self.active_p1.drain(..) {
            if u.is_maneuver && u.dispatched {
                voice_cmds.push(VoiceCmd::Stop { token: u.token });
            } else if !u.is_maneuver {
                kept.push(u);
            }
        }
        self.active_p1 = kept;
    }

    fn next_maneuver_token(&mut self, id: &ManeuverId, stage: &str) -> String {
        self.generation += 1;
        let suffix = format!(
            ":{}:{}:{}:{}:{}:{}",
            id.route_key.trip_revision.0,
            id.route_key.route_revision.0,
            id.leg_index,
            id.ordinal,
            stage,
            self.generation
        );
        let fallback = format!("p1:g{}", self.generation);
        bounded_token("p1:", &id.route_key.trip_id, &suffix, &fallback)
    }

    fn next_route_changed_token(&mut self, key: &RouteKey, reason: RouteChangeReason) -> String {
        self.generation += 1;
        let suffix = format!(
            ":{}:{}:route_changed:{}:{}",
            key.trip_revision.0,
            key.route_revision.0,
            reason.as_str(),
            self.generation
        );
        let fallback = format!("p1:rc:{}", self.generation);
        bounded_token("p1:", &key.trip_id, &suffix, &fallback)
    }

    fn next_p2_token(&mut self, key: Option<&RouteKey>, template_id: &str) -> String {
        self.generation += 1;
        let fallback = format!("p2:g{}", self.generation);
        match key {
            Some(rk) => {
                let suffix = format!(
                    ":{}:{}:{}",
                    rk.route_revision.0, template_id, self.generation
                );
                bounded_token("p2:", &rk.trip_id, &suffix, &fallback)
            }
            None => {
                let suffix = format!(":{}", self.generation);
                bounded_token("p2:0:0:", template_id, &suffix, &fallback)
            }
        }
    }
}

/// Ensures an opaque utterance token stays within `UTTERANCE_TOKEN_MAX_LEN` (64 chars, 05 §5.1)
/// while keeping the monotonic generation suffix intact so tokens are never reused in a session.
fn bounded_token(prefix: &str, mid: &str, suffix: &str, fallback: &str) -> String {
    let full_len = prefix.chars().count() + mid.chars().count() + suffix.chars().count();
    if full_len <= UTTERANCE_TOKEN_MAX_LEN {
        return format!("{prefix}{mid}{suffix}");
    }
    let fixed_len = prefix.chars().count() + suffix.chars().count();
    if fixed_len <= UTTERANCE_TOKEN_MAX_LEN {
        let keep = UTTERANCE_TOKEN_MAX_LEN - fixed_len;
        let truncated: String = mid.chars().take(keep).collect();
        return format!("{prefix}{truncated}{suffix}");
    }
    fallback.chars().take(UTTERANCE_TOKEN_MAX_LEN).collect()
}

fn remove_unsent_speak(pending_voice: &mut Vec<VoiceCmd>, token: &str) {
    pending_voice.retain(|cmd| !matches!(cmd, VoiceCmd::Speak { token: t, .. } if t == token));
}

fn log_at(at: u64, what: &str, detail: Option<String>) -> LogEvent {
    LogEvent {
        at_mono_ms: at,
        what: what.to_owned(),
        req_id: None,
        detail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_distance_m_follows_04_4_1_steps() {
        // < 300 m: 10 m step
        assert_eq!(round_distance_m(0), 0);
        assert_eq!(round_distance_m(4), 0);
        assert_eq!(round_distance_m(5), 10);
        assert_eq!(round_distance_m(80), 80);
        assert_eq!(round_distance_m(84), 80);
        assert_eq!(round_distance_m(85), 90);
        assert_eq!(round_distance_m(294), 290);
        assert_eq!(round_distance_m(295), 300);
        // 300..1000 m: 50 m step
        assert_eq!(round_distance_m(300), 300);
        assert_eq!(round_distance_m(324), 300);
        assert_eq!(round_distance_m(325), 350);
        assert_eq!(round_distance_m(974), 950);
        assert_eq!(round_distance_m(975), 1000);
        // >= 1000 m: 100 m (0.1 km) step
        assert_eq!(round_distance_m(1000), 1000);
        assert_eq!(round_distance_m(1249), 1200);
        assert_eq!(round_distance_m(1250), 1300);
    }

    #[test]
    fn ms_to_signed_s_rounds_symmetrically_and_clamps() {
        assert_eq!(ms_to_signed_s(0), 0);
        assert_eq!(ms_to_signed_s(499), 0);
        assert_eq!(ms_to_signed_s(500), 1);
        assert_eq!(ms_to_signed_s(-499), 0);
        assert_eq!(ms_to_signed_s(-500), -1);
        assert_eq!(ms_to_signed_s(120_000), 120);
        assert_eq!(ms_to_signed_s(-120_000), -120);
        assert_eq!(ms_to_signed_s(i64::MAX), i32::MAX);
        assert_eq!(ms_to_signed_s(i64::MIN), i32::MIN);
    }

    #[test]
    fn parse_p1_tokens_handles_colons_in_trip_id() {
        let tok = "p1:trip:a:b:3:7:1:4:prepare:9";
        let parsed = parse_p1_maneuver_token(tok).unwrap();
        assert_eq!(parsed.trip_id, "trip:a:b");
        assert_eq!(parsed.trip_revision, 3);
        assert_eq!(parsed.route_revision, 7);
        assert_eq!(parsed.leg_index, 1);
        assert_eq!(parsed.ordinal, 4);
        assert_eq!(parsed.stage, "prepare");
        assert_eq!(parsed.generation, 9);
        assert_eq!(p1_token_route_revision(tok), Some(7));

        let rc = "p1:trip:a:b:3:8:route_changed:undo:10";
        assert!(parse_p1_maneuver_token(rc).is_none());
        assert_eq!(p1_token_route_revision(rc), Some(8));

        let p2 = "p2:trip:a:b:12:avoid_chip:15";
        assert_eq!(p2_token_route_revision(p2), Some(12));
        assert_eq!(p2_token_route_revision(rc), None);
    }
}
