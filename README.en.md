# Ease-of-Driving Navigation — Design Specifications

[日本語](README.md) | English

> **Status**: Design agreement reached (Rounds 1–6: collaborative design with Codex `gpt-6.2-sol` Medium, Claude `claude-opus-5-5`, and Gemini `gemini-4-hydrogen-medium`). Updated to reflect **integrated design v1.2**.
> **Note**: Many performance targets, storage estimates, and thresholds in `docs/` are **initial design values**, except where verified against primary sources. PoC Gates 0–7 will measure and calibrate these values.

---

## 1. Project Overview

This project aims to design and build **an Android car navigation app, with a companion web version, that covers all 47 prefectures of Japan, prioritizes on-device SLMs, and combines easier everyday driving with discoveries on long drives through stories about local history and place names**.

Established navigation apps such as Google Maps excel at avoiding traffic in real time and finding the fastest route. This project is designed to hand off to those apps when traffic builds up and focuses on the following features.

1. **Route selection that prioritizes ease of driving (two-layer control)**:
   - Avoid maneuvers and road conditions that are demanding in Japan's left-hand traffic, including **unsignalized right turns across oncoming traffic, narrow residential roads, short merges, and shops or parking lots that require a right turn to enter**. Visualize and compare routes along three axes to show trade-offs such as how many unsignalized right turns a few extra minutes can avoid.
   - Use **deterministic logic (L1/L2)** for all basic route search, scoring, and compliance with traffic rules. **LLMs or SLMs (L3)** intervene only when needed for personalization or to convert ambiguous natural-language requests into typed constraints.
2. **Mazda-style preview of up to three upcoming turns (single source: `ManeuverHorizon`)**:
   - Display **up to three upcoming intersections, branches, and hazards**. The display and the audio priority scheduler use the same typed model.
   - As in Google Maps, map interactions remain available while driving. The layout switches to a **soft-adaptive UI** designed to discourage interaction.
3. **Source-cited history radio offered only for long drives and trips**:
   - Keep everyday commutes and shopping trips free of interruptions. Ask for consent once, before departure, when an itinerary is identified as a long drive or trip (off by default). Play pregenerated, source-cited historical commentary only when it fits within a safe playback window.
4. **On-device first, independent of GMS, and free for basic use**:
   - Processing runs on-device by default. The app does not send location data or driving history to external servers. An optional cloud LLM can be used while parked with **BYOK (bring your own API key)**, keeping server operating costs sustainable.

---

## 2. Technology Stack Diagram

![Overall technology stack for Ease-of-Driving Navigation](docs/assets/tech-stack.png)

*(Diagram note: `Maneuver + Horizon` in the image refers to the single data model defined in the specifications as [`ManeuverHorizon`](docs/specs/04-maneuver-horizon-and-hmi.md).)*

---

## 3. Agreed Design Decisions

| Topic | Decision | Detailed specification |
|---|---|---|
| **Coverage and vehicles** | **Japan only, covering all 47 prefectures from the start**. Focus on **standard passenger cars** (large vehicles are out of scope). | [01-product-and-ux.md](docs/specs/01-product-and-ux.md) |
| **Walking** | Phases 1–2 cover **last-mile walking after parking**, with vehicle entrances and pedestrian exits managed separately. Phase 3 adds an **exploration mode**. | [01-product-and-ux.md](docs/specs/01-product-and-ux.md) |
| **Platforms** | **Native Android as the primary platform** (Kotlin + Jetpack Compose) and a **companion web version** (TypeScript + Vite + React + Zod). | [02-architecture-and-stack.md](docs/specs/02-architecture-and-stack.md) |
| **Core, routing, and database** | **A narrowly scoped pure Rust core** with deterministic CPU behavior and state, with no I/O, threads, or clock. **Rust C ABI v1** (12 functions) uses **`dc_tick` as the single event entry point**. The rest of the stack includes **Valhalla C++** (16 KB page support and an mmap-backed attribute sidecar) and **AndroidX `sqlite-bundled`** (`FTS5`/`R*Tree`). | [02-architecture-and-stack.md](docs/specs/02-architecture-and-stack.md) |
| **Two-layer control and AI** | L1 standard comparison (deterministic), L2 personal settings (deterministic), and L3 local SLM (0.5B Q4, isolated in an `:inference` process with dynamic Tier 0/1/2 GPU/NPU switching). While driving, L3 emits a **one-line command code** (GBNF-constrained and parsed in Rust). Route confirmation has **two separate entry points**: dictionary match `dict_norm` and `user_tap`. A common `DetourPolicy` limits detours across L1/L2/L3. | [03-routing-and-two-layer-control.md](docs/specs/03-routing-and-two-layer-control.md), [05-inference-tier-and-audio.md](docs/specs/05-inference-tier-and-audio.md) |
| **Driving HMI and safety** | **No forced map interaction lock** (soft-adaptive UI) and a Mazda-style **preview panel showing three upcoming maneuvers**. | [04-maneuver-horizon-and-hmi.md](docs/specs/04-maneuver-horizon-and-hmi.md) |
| **Location services (GMS)** | Phase 1 is **independent of GMS**. It defaults to the standard `LocationManager`, with optional future additions through the `LocationSource` abstraction. | [02-architecture-and-stack.md](docs/specs/02-architecture-and-stack.md), [adr/0006](docs/adr/0006-gms-optional-and-history-preemption.md) |
| **Nationwide data and distribution** | Generate a single fixed nationwide snapshot on a dedicated Linux or Windows WSL2/Docker setup and distribute by region or corridor through Cloudflare R2. Reuse unchanged chunks by SHA-256 key and switch the signed manifest last. If peak storage for both versions exceeds 9.0 GB, the default is to **keep the current version and defer the update**. | [06-japan-data-packs-and-web.md](docs/specs/06-japan-data-packs-and-web.md) |
| **Development and verification environment** | Use a **Mac M3 (16 GB), an external SSD (`/Volumes/suneast`), and an emulator** for daily development and regional PoCs (**verify the Orca emulator at Gate 0**). Test thermal behavior, GPU, and PSS on two physical devices. | [02-architecture-and-stack.md](docs/specs/02-architecture-and-stack.md) |

---

## 4. Documentation and Reading Order

### Specifications (`docs/specs/`)

Recommended order is `01` → `02` → `03` → `04` → `05` → `06` → `07`. Refer to `glossary.md` as needed.

| Order | File | Main topics |
|---|---|---|
| 1 | [01-product-and-ux.md](docs/specs/01-product-and-ux.md) | Vision, everyday and trip use, transportation modes and walking policy, soft UI without a forced lock, screens S01–S16 and W01–W04, state diagrams, and release and future pricing policy |
| 2 | [02-architecture-and-stack.md](docs/specs/02-architecture-and-stack.md) | Agreed technology stack, monorepo structure, module boundary invariants, Mac M3 and external SSD development setup, and dedicated Linux/Windows release generation environment |
| 3 | [03-routing-and-two-layer-control.md](docs/specs/03-routing-and-two-layer-control.md) | Two-layer control (L1/L2/L3), integration boundaries, Valhalla candidate search, `through` waypoints, three-axis scoring, three-valued evidence, search queue and `search_finished`, `DetourPolicy` detour limit formula, one-line command codes (GBNF), two-stage Safety Gate, rejection reasons and confirmation entry points, and SQLite personal profile DDL (`profile_proposals` and `match_status`) |
| 4 | [04-maneuver-horizon-and-hmi.md](docs/specs/04-maneuver-horizon-and-hmi.md) | Single-source `ManeuverHorizon` v1 type definition (`refs` and `AvoidOffer.summary`), normalization and consecutive grouping rules (120 m in cities, 200 m on expressways, and 12 seconds), NavigationSession atomicity, three-maneuver HMI wireframes (portrait, landscape, and expressway), avoidance chips (compute budget), and interference prevention |
| 5 | [05-inference-tier-and-audio.md](docs/specs/05-inference-tier-and-audio.md) | Separate `:inference` process, Tier 0/1/2 (dynamic GPU/NPU switching and safeguards), reduced operation under thermal constraints via ADPF, latency budget and cold path, boundaries for permitted SLM actions (`WHY` uses templated wording), P0–P3 audio scheduler, trip detection, and history commentary preemption |
| 6 | [06-japan-data-packs-and-web.md](docs/specs/06-japan-data-packs-and-web.md) | Nationwide fixed-snapshot pipeline for Japan (OSM, ABR, and cultural properties), storage estimates, prefectural boundaries, remote islands, rerouting corridors, Cloudflare R2 distribution budget and licensing, companion web version, and sharing without a server via `exchange-v1` |
| 7 | [07-parameters-and-poc-gates.md](docs/specs/07-parameters-and-poc-gates.md) | Canonical table of initial design parameter values (including `DetourPolicy`), quantitative pass/fail criteria for PoC Gates 0–7 (Gate 0 checks, Gate 3 recording format, Gate 4 scoring, and Gate 7 shared test data), the 14-day PoC work sequence (Gate 0 Days 0–3 and fallback paths), and the Phase 1–3 roadmap |
| Reference | [glossary.md](docs/specs/glossary.md) | Glossary of project-specific design terms |

### Architecture Decision Records (`docs/adr/`)

| ADR | Title | Decision |
|---|---|---|
| [ADR-0001](docs/adr/0001-two-layer-deterministic-routing-first.md) | Two-layer control and deterministic routing first | L1/L2 are fully deterministic. LLMs and SLMs only propose typed changes. |
| [ADR-0002](docs/adr/0002-narrow-pure-rust-core.md) | Narrow pure Rust core and standardized AndroidX SQLite | The Rust core has no I/O, database, or asynchronous execution. Use AndroidX `sqlite-bundled` for SQLite. |
| [ADR-0003](docs/adr/0003-valhalla-on-device-and-japan-packs.md) | On-device Valhalla C++ and fixed data snapshots for Japan | Build on `valhalla-mobile` with an extension for retrieving directed edges. Generate one nationwide snapshot and distribute it via R2 by region or corridor. |
| [ADR-0004](docs/adr/0004-isolated-inference-and-hardware-tiers.md) | Inference process isolation and dynamic GPU/NPU tier switching | Isolate `:inference` in a separate process, use CPU as the baseline alongside Tier 0/1/2 with verified GPU/NPU support, and degrade gracefully with ADPF. |
| [ADR-0005](docs/adr/0005-no-hard-lock-and-maneuver-horizon-3.md) | No forced map interaction lock and a single source for the three-maneuver preview | Use a soft-adaptive UI designed to discourage interaction and share `ManeuverHorizon` between the UI and audio. |
| [ADR-0006](docs/adr/0006-gms-optional-and-history-preemption.md) | Phase 1 GMS independence and history commentary preemption | Use `LocationManager` with a `LocationSource` abstraction. Require consent for long drives and stop playback if it is preempted after starting. |
| [ADR-0007](docs/adr/0007-l3-one-line-command-and-confirm-separation.md) | One-line L3 commands while driving and separate confirmation inputs (**Proposed**) | Use one-line L3 command codes while driving. Keep confirmation inputs (a dictionary match for “yes” and a tap) separate. |
| [ADR-0008](docs/adr/0008-dc-tick-single-event-entry.md) | `dc_tick` as the sole event entry point (**Proposed**) | Rust's `dc_tick` accepts events in batches and returns `planner_cmds` and `next_wake_mono_ms`. Rust holds state and has no I/O, threads, or clock. |
