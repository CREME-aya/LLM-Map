//! `exchange-v1` validation tests (docs 06 §4.2, PR #22).

use contracts::exchange::{
    AvoidedStats, DriveDiary, ExchangeDocument, HardSoft, HistoryEntry, HistoryMode,
    HistoryOutcome, IntentPreset, Place, Track, TrackPoint, TrackSegment, TripPlan,
    WeightsPermille, TRACK_POINTS_MAX,
};
use contracts::override_types::{Detour, SchemaV1};
use contracts::ErrorCode;
use drive_core::exchange::{validate, validate_json};
use std::collections::BTreeMap;
use std::path::PathBuf;

fn schema_fixtures(kind: &str) -> Vec<PathBuf> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../schema/fixtures")
        .join(kind);
    let mut files: Vec<_> = std::fs::read_dir(dir)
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
    files
}

fn sample_diary(segments: Vec<TrackSegment>) -> DriveDiary {
    DriveDiary {
        schema_version: SchemaV1,
        trip_id: "trip-1".into(),
        started_at_unix_s: 1_795_660_800,
        track: Track { segments },
        avoided: AvoidedStats {
            right_unprotected: 0,
            narrow_m: 0,
            merges: 0,
        },
        history: Vec::new(),
    }
}

fn pt(lat_e7: i32, lon_e7: i32, t_offset_s: Option<u32>) -> TrackPoint {
    TrackPoint {
        lat_e7,
        lon_e7,
        t_offset_s,
    }
}

#[test]
fn shared_fixtures_match_rust_validator() {
    let valid = schema_fixtures("valid");
    assert!(valid.len() >= 4, "valid exchange fixtures: {}", valid.len());
    for path in valid {
        let bytes = std::fs::read(&path).unwrap();
        let doc = validate_json(&bytes)
            .unwrap_or_else(|e| panic!("{} should be valid: {e:?}", path.display()));
        // Round-trip through JSON remains valid.
        let back = serde_json::to_vec(&doc).unwrap();
        assert_eq!(validate_json(&back).unwrap(), doc, "{}", path.display());
    }

    let invalid = schema_fixtures("invalid");
    assert!(
        invalid.len() >= 13,
        "invalid exchange fixtures: {}",
        invalid.len()
    );
    for path in invalid {
        let bytes = std::fs::read(&path).unwrap();
        let err =
            validate_json(&bytes).expect_err(&format!("{} should be rejected", path.display()));
        assert_eq!(err.code, ErrorCode::Schema, "{}: {err:?}", path.display());
    }
}

#[test]
fn track_points_20000_accepted_and_20001_rejected() {
    // 20,000 points in a single segment -> accepted.
    let single_ok = ExchangeDocument::DriveDiary(sample_diary(vec![TrackSegment {
        points: (0..TRACK_POINTS_MAX)
            .map(|i| pt(356_800_000, 1_397_600_000, Some(i as u32)))
            .collect(),
    }]));
    assert!(validate(&single_ok).is_ok());
    let json_ok = serde_json::to_vec(&single_ok).unwrap();
    assert!(validate_json(&json_ok).is_ok());

    // 20,000 points split across 2 segments (10,000 + 10,000) -> accepted.
    let split_ok = ExchangeDocument::DriveDiary(sample_diary(vec![
        TrackSegment {
            points: (0..10_000)
                .map(|i| pt(356_800_000, 1_397_600_000, Some(i)))
                .collect(),
        },
        TrackSegment {
            points: (10_000..20_000)
                .map(|i| pt(356_810_000, 1_397_610_000, Some(i)))
                .collect(),
        },
    ]));
    assert!(validate(&split_ok).is_ok());
    assert!(validate_json(&serde_json::to_vec(&split_ok).unwrap()).is_ok());

    // 20,001 points in a single segment -> rejected.
    let single_over = ExchangeDocument::DriveDiary(sample_diary(vec![TrackSegment {
        points: (0..=TRACK_POINTS_MAX)
            .map(|i| pt(356_800_000, 1_397_600_000, Some(i as u32)))
            .collect(),
    }]));
    assert_eq!(validate(&single_over).unwrap_err().code, ErrorCode::Schema);
    assert_eq!(
        validate_json(&serde_json::to_vec(&single_over).unwrap())
            .unwrap_err()
            .code,
        ErrorCode::Schema
    );

    // 20,001 points split across 2 segments (10,000 + 10,001) -> rejected.
    let split_over = ExchangeDocument::DriveDiary(sample_diary(vec![
        TrackSegment {
            points: (0..10_000)
                .map(|i| pt(356_800_000, 1_397_600_000, Some(i)))
                .collect(),
        },
        TrackSegment {
            points: (10_000..=20_000)
                .map(|i| pt(356_810_000, 1_397_610_000, Some(i)))
                .collect(),
        },
    ]));
    assert_eq!(validate(&split_over).unwrap_err().code, ErrorCode::Schema);
    assert_eq!(
        validate_json(&serde_json::to_vec(&split_over).unwrap())
            .unwrap_err()
            .code,
        ErrorCode::Schema
    );
}

#[test]
fn track_time_order_within_and_across_segments() {
    // Same second within a segment and across segments, with nulls interspersed -> accepted.
    let same_sec = ExchangeDocument::DriveDiary(sample_diary(vec![
        TrackSegment {
            points: vec![
                pt(350_000_000, 1_390_000_000, None),
                pt(350_000_100, 1_390_000_100, Some(10)),
                pt(350_000_200, 1_390_000_200, Some(10)),
                pt(350_000_300, 1_390_000_300, None),
            ],
        },
        TrackSegment { points: vec![] },
        TrackSegment {
            points: vec![
                pt(350_000_400, 1_390_000_400, None),
                pt(350_000_500, 1_390_000_500, Some(10)),
                pt(350_000_600, 1_390_000_600, Some(25)),
            ],
        },
    ]));
    assert!(validate(&same_sec).is_ok());

    // All-null timestamps -> accepted.
    let all_null = ExchangeDocument::DriveDiary(sample_diary(vec![
        TrackSegment {
            points: vec![pt(350_000_000, 1_390_000_000, None)],
        },
        TrackSegment {
            points: vec![pt(350_000_100, 1_390_000_100, None)],
        },
    ]));
    assert!(validate(&all_null).is_ok());

    // Regression within a segment (adjacent) -> rejected.
    let regress_adj = ExchangeDocument::DriveDiary(sample_diary(vec![TrackSegment {
        points: vec![
            pt(350_000_000, 1_390_000_000, Some(5)),
            pt(350_000_100, 1_390_000_100, Some(4)),
        ],
    }]));
    assert_eq!(validate(&regress_adj).unwrap_err().code, ErrorCode::Schema);

    // Regression within a segment across null -> rejected.
    let regress_null = ExchangeDocument::DriveDiary(sample_diary(vec![TrackSegment {
        points: vec![
            pt(350_000_000, 1_390_000_000, Some(10)),
            pt(350_000_100, 1_390_000_100, None),
            pt(350_000_200, 1_390_000_200, Some(9)),
        ],
    }]));
    assert_eq!(validate(&regress_null).unwrap_err().code, ErrorCode::Schema);

    // Regression across segments (including empty intermediate segment and leading null) -> rejected.
    let regress_across = ExchangeDocument::DriveDiary(sample_diary(vec![
        TrackSegment {
            points: vec![
                pt(350_000_000, 1_390_000_000, Some(0)),
                pt(350_000_100, 1_390_000_100, Some(30)),
            ],
        },
        TrackSegment { points: vec![] },
        TrackSegment {
            points: vec![
                pt(350_000_200, 1_390_000_200, None),
                pt(350_000_300, 1_390_000_300, Some(29)),
            ],
        },
    ]));
    assert_eq!(
        validate(&regress_across).unwrap_err().code,
        ErrorCode::Schema
    );
}

#[test]
fn intent_preset_hard_soft_and_weights_rules() {
    let mut hs = BTreeMap::new();
    hs.insert("c1".to_string(), HardSoft::Hard);

    // Subset of chips + boundary weights 250 / 4000 -> accepted.
    let ok = ExchangeDocument::IntentPreset(IntentPreset {
        schema_version: SchemaV1,
        preset_id: "p1".into(),
        name: "あ".repeat(40),
        chips: vec!["c1".into(), "c2".into()],
        hard_soft: hs.clone(),
        detour: Detour::Tight,
        weights_permille: WeightsPermille {
            right_turn: 250,
            narrow_road: 4_000,
            merge: 1_000,
        },
    });
    assert!(validate(&ok).is_ok());
    assert!(validate_json(&serde_json::to_vec(&ok).unwrap()).is_ok());

    // hard_soft key not in chips -> rejected.
    let mut bad_hs = hs;
    bad_hs.insert("missing_chip".to_string(), HardSoft::Soft);
    let bad = ExchangeDocument::IntentPreset(IntentPreset {
        schema_version: SchemaV1,
        preset_id: "p1".into(),
        name: "テスト".into(),
        chips: vec!["c1".into()],
        hard_soft: bad_hs,
        detour: Detour::Standard,
        weights_permille: WeightsPermille {
            right_turn: 1_000,
            narrow_road: 1_000,
            merge: 1_000,
        },
    });
    assert_eq!(validate(&bad).unwrap_err().code, ErrorCode::Schema);
    assert_eq!(
        validate_json(&serde_json::to_vec(&bad).unwrap())
            .unwrap_err()
            .code,
        ErrorCode::Schema
    );

    // Weights out of 250..=4000 -> rejected even when constructed programmatically.
    for (r, n, m) in [
        (249, 1_000, 1_000),
        (4_001, 1_000, 1_000),
        (1_000, 0, 1_000),
        (1_000, 1_000, 4_001),
    ] {
        let doc = ExchangeDocument::IntentPreset(IntentPreset {
            schema_version: SchemaV1,
            preset_id: "p1".into(),
            name: "テスト".into(),
            chips: vec![],
            hard_soft: BTreeMap::new(),
            detour: Detour::Standard,
            weights_permille: WeightsPermille {
                right_turn: r,
                narrow_road: n,
                merge: m,
            },
        });
        assert_eq!(validate(&doc).unwrap_err().code, ErrorCode::Schema);
    }

    // 41-char Japanese name -> rejected.
    let long_name = ExchangeDocument::IntentPreset(IntentPreset {
        schema_version: SchemaV1,
        preset_id: "p1".into(),
        name: "あ".repeat(41),
        chips: vec![],
        hard_soft: BTreeMap::new(),
        detour: Detour::Standard,
        weights_permille: WeightsPermille {
            right_turn: 1_000,
            narrow_road: 1_000,
            merge: 1_000,
        },
    });
    assert_eq!(validate(&long_name).unwrap_err().code, ErrorCode::Schema);
}

#[test]
fn trip_plan_and_history_limits_and_unknown_keys() {
    // Boundary limits: 5 vias, 60-char place name -> accepted; 6 vias / 61-char name -> rejected.
    let place = |name_len: usize| Place {
        lat_e7: 356_812_360,
        lon_e7: 1_397_671_250,
        name: Some("駅".repeat(name_len)),
        vehicle_entry_id: None,
    };
    let ok_plan = ExchangeDocument::TripPlan(TripPlan {
        schema_version: SchemaV1,
        origin: place(60),
        vias: vec![place(10); 5],
        destination: place(1),
        preset_ref: None,
        history_mode: HistoryMode::Off,
    });
    assert!(validate(&ok_plan).is_ok());

    let too_many_vias = ExchangeDocument::TripPlan(TripPlan {
        schema_version: SchemaV1,
        origin: place(1),
        vias: vec![place(1); 6],
        destination: place(1),
        preset_ref: None,
        history_mode: HistoryMode::Off,
    });
    assert_eq!(
        validate(&too_many_vias).unwrap_err().code,
        ErrorCode::Schema
    );

    // History: 200 entries accepted, 201 entries rejected.
    let mut diary_200 = sample_diary(vec![]);
    diary_200.history = (0..200)
        .map(|i| HistoryEntry {
            poi_id: format!("poi-{i}"),
            outcome: HistoryOutcome::Saved,
        })
        .collect();
    assert!(validate(&ExchangeDocument::DriveDiary(diary_200.clone())).is_ok());
    diary_200.history.push(HistoryEntry {
        poi_id: "poi-200".into(),
        outcome: HistoryOutcome::Completed,
    });
    assert_eq!(
        validate(&ExchangeDocument::DriveDiary(diary_200))
            .unwrap_err()
            .code,
        ErrorCode::Schema
    );

    // Unknown keys at nested levels are rejected.
    for bad in [
        r#"{"kind":"intent_preset","schema_version":1,"preset_id":"p","name":"n","chips":[],"hard_soft":{},"detour":"standard","weights_permille":{"right_turn":1000,"narrow_road":1000,"merge":1000,"extra":1}}"#,
        r#"{"kind":"trip_plan","schema_version":1,"origin":{"lat_e7":0,"lon_e7":0,"extra":1},"vias":[],"destination":{"lat_e7":0,"lon_e7":0},"history_mode":"off"}"#,
        r#"{"kind":"trip_plan","schema_version":1,"origin":{"lat_e7":0,"lon_e7":0},"vias":[],"destination":{"lat_e7":0,"lon_e7":0},"history_mode":"off","polyline":"abc"}"#,
        r#"{"kind":"drive_diary","schema_version":1,"trip_id":"t","started_at_unix_s":1,"track":{"segments":[],"extra":1},"avoided":{"right_unprotected":0,"narrow_m":0,"merges":0},"history":[]}"#,
        r#"{"kind":"drive_diary","schema_version":1,"trip_id":"t","started_at_unix_s":1,"track":{"segments":[{"points":[],"extra":1}]},"avoided":{"right_unprotected":0,"narrow_m":0,"merges":0},"history":[]}"#,
        r#"{"kind":"drive_diary","schema_version":1,"trip_id":"t","started_at_unix_s":1,"track":{"segments":[]},"avoided":{"right_unprotected":0,"narrow_m":0,"merges":0,"extra":1},"history":[]}"#,
        r#"{"kind":"drive_diary","schema_version":1,"trip_id":"t","started_at_unix_s":1,"track":{"segments":[]},"avoided":{"right_unprotected":0,"narrow_m":0,"merges":0},"history":[{"poi_id":"p","outcome":"saved","extra":1}]}"#,
    ] {
        assert_eq!(
            validate_json(bad.as_bytes()).unwrap_err().code,
            ErrorCode::Schema,
            "should reject: {bad}"
        );
    }
}
