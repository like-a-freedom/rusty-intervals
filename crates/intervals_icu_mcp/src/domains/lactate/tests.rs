use super::*;
use chrono::NaiveDate;
use intervals_icu_client::ActivityMessage;
use serde_json::{Map, json};

#[test]
fn validates_lactate_physiological_bounds_and_preserves_two_decimal_precision() {
    assert_eq!(validate_lactate_mmol(0.1).unwrap(), 0.1);
    assert_eq!(validate_lactate_mmol(1.85).unwrap(), 1.85);
    assert_eq!(validate_lactate_mmol(7.5).unwrap(), 7.5);
    assert_eq!(validate_lactate_mmol(15.3).unwrap(), 15.3);
    assert_eq!(validate_lactate_mmol(30.0).unwrap(), 30.0);
    assert_eq!(format_mmol_l(7.5), "7.5");
    assert_eq!(format_mmol_l(2.0), "2.0");
    assert_eq!(format_mmol_l(1.85), "1.85");
    assert!(validate_lactate_mmol(0.05).is_err());
    assert!(validate_lactate_mmol(30.1).is_err());
    assert!(validate_lactate_mmol(f64::NAN).is_err());
    assert!(validate_lactate_mmol(f64::INFINITY).is_err());
}

#[test]
fn parses_meter_csv_iso_eu_rfc3339_and_clock_timestamps() {
    let day = NaiveDate::from_ymd_opt(2026, 12, 7);
    assert_eq!(
        parse_sample_timestamp("12/07/2026 09:43", day).unwrap(),
        NaiveDate::from_ymd_opt(2026, 12, 7)
            .unwrap()
            .and_hms_opt(9, 43, 0)
            .unwrap()
    );
    assert_eq!(
        parse_sample_timestamp("2026-12-07T09:03:00", day).unwrap(),
        NaiveDate::from_ymd_opt(2026, 12, 7)
            .unwrap()
            .and_hms_opt(9, 3, 0)
            .unwrap()
    );
    assert_eq!(
        parse_sample_timestamp("2026-12-07T09:03:00+03:00", day).unwrap(),
        NaiveDate::from_ymd_opt(2026, 12, 7)
            .unwrap()
            .and_hms_opt(9, 3, 0)
            .unwrap()
    );
    assert_eq!(
        parse_sample_timestamp("07.12.2026 09:30", day).unwrap(),
        NaiveDate::from_ymd_opt(2026, 12, 7)
            .unwrap()
            .and_hms_opt(9, 30, 0)
            .unwrap()
    );
    assert_eq!(
        parse_sample_timestamp("09:03", day).unwrap(),
        NaiveDate::from_ymd_opt(2026, 12, 7)
            .unwrap()
            .and_hms_opt(9, 3, 0)
            .unwrap()
    );
    assert!(parse_sample_timestamp("09:03", None).is_err());
    assert!(parse_sample_timestamp("not-a-time", day).is_err());
}

#[test]
fn aligns_real_csv_samples_with_post_rep_attribution_and_post_workout_clearance() {
    let detail = json!({
        "start_date_local": "2026-12-07T08:40:00",
        "elapsed_time": 3300,
        "type": "Run"
    });
    let intervals = json!({
        "icu_intervals": [
            { "type": "RECOVERY", "start_time": 0, "end_time": 900, "label": "Warmup", "average_heartrate": 132.0, "average_speed": 3.2 },
            { "type": "WORK", "start_time": 900, "end_time": 1350, "label": "Rep 1", "average_heartrate": 171.0, "average_speed": 4.1667 },
            { "type": "RECOVERY", "start_time": 1350, "end_time": 1530, "average_heartrate": 138.0, "average_speed": 2.5 },
            { "type": "WORK", "start_time": 2640, "end_time": 3000, "label": "Rep 2", "average_heartrate": 176.0, "average_speed": 4.25 }
        ]
    });
    let ctx = build_timeline_context(Some(&detail), Some(&intervals));

    let samples = vec![
        LactateSampleInput {
            mmol_l: 2.5,
            timestamp: Some("12/07/2026 09:43".to_string()),
            elapsed_s: None,
            interval_index: None,
            note: Some("clearance".to_string()),
        },
        LactateSampleInput {
            mmol_l: 6.3,
            timestamp: Some("12/07/2026 09:30".to_string()),
            elapsed_s: None,
            interval_index: None,
            note: None,
        },
        LactateSampleInput {
            mmol_l: 7.5,
            timestamp: Some("12/07/2026 09:03".to_string()),
            elapsed_s: None,
            interval_index: None,
            note: None,
        },
    ];

    let aligned = align_lactate_samples(&samples, &ctx, None, 0).unwrap();
    assert_eq!(aligned.len(), 3);
    assert_eq!(aligned[0].mmol_l, 7.5);
    assert_eq!(
        aligned[0].phase,
        LactatePhase::InWorkout { elapsed_s: 1380 }
    );
    assert_eq!(aligned[0].interval_index, Some(2));
    assert_eq!(aligned[0].post_rep_offset_s, Some(30));
    assert_eq!(aligned[0].hr_bpm, Some(171));
    assert_eq!(aligned[0].pace_or_power.as_deref(), Some("4:00/km"));

    assert_eq!(aligned[1].mmol_l, 6.3);
    assert_eq!(aligned[1].interval_index, Some(4));
    assert_eq!(aligned[1].hr_bpm, Some(176));

    assert_eq!(aligned[2].mmol_l, 2.5);
    assert_eq!(
        aligned[2].phase,
        LactatePhase::PostWorkout { seconds_after: 480 }
    );
    assert_eq!(aligned[2].note.as_deref(), Some("clearance"));
    assert!(aligned[2].warnings.is_empty());
}

#[test]
fn prefers_work_interval_over_recovery_on_shared_boundary() {
    let detail = json!({
        "start_date_local": "2026-12-07T08:00:00",
        "elapsed_time": 1800,
        "type": "Run"
    });
    let intervals = json!({
        "icu_intervals": [
            { "type": "RECOVERY", "start_time": 0, "end_time": 900, "label": "Warmup", "average_heartrate": 130.0 },
            { "type": "WORK", "start_time": 900, "end_time": 1200, "label": "Rep 1", "average_heartrate": 172.0 }
        ]
    });
    let ctx = build_timeline_context(Some(&detail), Some(&intervals));
    let aligned = align_lactate_samples(
        &[LactateSampleInput {
            mmol_l: 3.1,
            timestamp: None,
            elapsed_s: Some(900),
            interval_index: None,
            note: None,
        }],
        &ctx,
        None,
        0,
    )
    .unwrap();
    assert_eq!(aligned[0].interval_index, Some(2));
    assert_eq!(aligned[0].hr_bpm, Some(172));
}

#[test]
fn ignores_corrupt_intervals_with_end_before_start() {
    let intervals = json!([
        { "type": "WORK", "start_time": 500, "end_time": 200, "label": "Broken" },
        { "type": "WORK", "start_time": 600, "end_time": 900, "label": "Valid" }
    ]);
    let spans = extract_interval_spans(Some(&intervals));
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].label.as_deref(), Some("Valid"));
}

#[test]
fn warns_when_both_elapsed_s_and_timestamp_disagree() {
    let detail = json!({
        "start_date_local": "2026-12-07T08:00:00",
        "elapsed_time": 3600,
        "type": "Run"
    });
    let ctx = build_timeline_context(Some(&detail), None);
    let aligned = align_lactate_samples(
        &[LactateSampleInput {
            mmol_l: 4.5,
            timestamp: Some("2026-12-07T08:40:00".to_string()), // 2400s
            elapsed_s: Some(1200),
            interval_index: None,
            note: None,
        }],
        &ctx,
        None,
        0,
    )
    .unwrap();
    assert_eq!(
        aligned[0].phase,
        LactatePhase::InWorkout { elapsed_s: 1200 }
    );
    assert_eq!(aligned[0].warnings.len(), 1);
    assert!(aligned[0].warnings[0].contains("disagree"));
}

#[test]
fn falls_back_to_stream_window_when_no_intervals_exist() {
    let detail = json!({
        "start_date_local": "2026-12-07T08:00:00",
        "elapsed_time": 1200,
        "type": "Ride"
    });
    let streams = json!({
        "time": [0, 570, 585, 600],
        "heartrate": [120, 160, 164, 166],
        "watts": [150, 280, 290, 300]
    });
    let ctx = build_timeline_context(Some(&detail), None);
    let aligned = align_lactate_samples(
        &[LactateSampleInput {
            mmol_l: 4.1,
            timestamp: None,
            elapsed_s: Some(600),
            interval_index: None,
            note: None,
        }],
        &ctx,
        Some(&streams),
        0,
    )
    .unwrap();
    assert_eq!(aligned[0].hr_bpm, Some(163));
    assert_eq!(aligned[0].pace_or_power.as_deref(), Some("290 W"));
}

#[test]
fn warns_when_timestamp_is_far_outside_activity_window() {
    let detail = json!({
        "start_date_local": "2026-12-07T08:00:00",
        "elapsed_time": 1800,
        "type": "Run"
    });
    let ctx = build_timeline_context(Some(&detail), None);
    let aligned = align_lactate_samples(
        &[LactateSampleInput {
            mmol_l: 3.2,
            timestamp: Some("2026-12-07T11:30:00".to_string()),
            elapsed_s: None,
            interval_index: None,
            note: None,
        }],
        &ctx,
        None,
        0,
    )
    .unwrap();
    assert!(!aligned[0].warnings.is_empty());
}

#[test]
fn round_trips_two_decimal_values_and_notes_with_colons_and_brackets() {
    let detail = json!({
        "start_date_local": "2026-12-07T08:40:00",
        "elapsed_time": 3300,
        "type": "Run"
    });
    let intervals = json!({
        "icu_intervals": [
            { "type": "WORK", "start_time": 900, "end_time": 1350, "label": "Rep 1 | fast (track)", "average_heartrate": 171.0 }
        ]
    });
    let ctx = build_timeline_context(Some(&detail), Some(&intervals));
    let aligned = align_lactate_samples(
        &[LactateSampleInput {
            mmol_l: 1.85,
            timestamp: Some("12/07/2026 09:00".to_string()),
            elapsed_s: None,
            interval_index: None,
            note: Some("effort: easy [finger: left]".to_string()),
        }],
        &ctx,
        None,
        0,
    )
    .unwrap();

    let block = format_lactate_block(Some("Biosen[C-Line]"), &aligned);
    assert!(block.contains("1.85 mmol/L"), "{block}");
    assert!(block.contains("device: BiosenC-Line"), "{block}");

    let parsed = parse_lactate_block(&block, LactateSource::DescriptionBlock).unwrap();
    assert_eq!(parsed.samples.len(), 1);
    assert_eq!(parsed.samples[0].mmol_l, 1.85);
    assert_eq!(
        parsed.samples[0].note.as_deref(),
        Some("effort: easy (finger: left)")
    );
}

#[test]
fn strips_multiple_blocks_and_deduplicates_notes_only_by_exact_paragraph() {
    let desc_with_two_blocks = "Warmup felt good.\n\n\
        [Blood Lactate]\n- 09:00: 2.0 mmol/L\n[/Blood Lactate]\n\n\
        Middle note.\n\n\
        [Blood Lactate]\n- 09:10: 4.0 mmol/L\n[/Blood Lactate]";
    assert_eq!(
        strip_lactate_block(desc_with_two_blocks).as_deref(),
        Some("Warmup felt good.\n\nMiddle note.")
    );

    // Test-only helper to verify that note-only updates preserve an existing `[Blood Lactate]` block.
    let updated = upsert_lactate_block(
        Some(
            "Felt great on the track\n\n[Blood Lactate]\ndevice: EN31025110264\n- 09:03: 7.5 mmol/L\n[/Blood Lactate]",
        ),
        None,
        Some("track"),
    );
    assert!(
        updated.contains("Felt great on the track\n\ntrack"),
        "{updated}"
    );
    assert!(updated.contains("[Blood Lactate]"), "{updated}");
    assert!(updated.contains("7.5 mmol/L"), "{updated}");

    // Identical paragraph IS deduplicated on retry and still preserves the block.
    let retried = upsert_lactate_block(Some(&updated), None, Some("track"));
    assert_eq!(retried, updated);

    // Unclosed `[Blood Lactate]` without closing tag must NOT delete trailing athlete prose.
    let unclosed = "Warmup.\n\n[Blood Lactate]\nAthlete wrote this note manually";
    assert_eq!(strip_lactate_block(unclosed).as_deref(), Some(unclosed));
}

#[test]
fn validates_general_note_and_custom_fields_invariants() {
    assert!(validate_general_note("Good session").is_ok());
    assert!(validate_general_note("bad [Blood Lactate] injection").is_err());
    assert!(validate_general_note("bad [/Blood Lactate] injection").is_err());

    let mut untrimmed = Map::new();
    untrimmed.insert(" PeakLactate ".to_string(), json!(7.5));
    assert!(validate_custom_activity_fields(&untrimmed).is_err());

    let mut protected = Map::new();
    protected.insert("Source".to_string(), json!("SUUNTO"));
    assert!(validate_custom_activity_fields(&protected).is_err());

    let mut nested = Map::new();
    nested.insert("Meta".to_string(), json!({ "a": 1 }));
    assert!(validate_custom_activity_fields(&nested).is_err());

    let mut valid = Map::new();
    valid.insert("PeakLactate".to_string(), json!(7.5));
    assert!(validate_custom_activity_fields(&valid).is_ok());
}

#[test]
fn merge_lactate_blocks_combines_unique_samples_and_preserves_device() {
    let existing = "Notes\n\n[Blood Lactate]\ndevice: EN31025110264\n- 09:03 (+23:00): 7.5 mmol/L\n[/Blood Lactate]";
    let incoming = "[Blood Lactate]\n- 09:03 (+23:00): 7.5 mmol/L\n- 09:43 (+08:00 post): 2.5 mmol/L\n[/Blood Lactate]";
    let merged = merge_lactate_blocks(Some(existing), incoming);
    assert!(merged.contains("device: EN31025110264"));
    assert_eq!(merged.matches("7.5 mmol/L").count(), 1);
    assert_eq!(merged.matches("2.5 mmol/L").count(), 1);
}

#[test]
fn extract_lactate_summary_falls_back_from_description_to_comments_to_native() {
    let msg = ActivityMessage {
        id: 1,
        athlete_id: Some("i1".to_string()),
        name: Some("Athlete".to_string()),
        created: Some("2026-12-07T10:00:00Z".to_string()),
        message_type: Some("TEXT".to_string()),
        content: Some(
            "[Blood Lactate]\n- 09:03 (+23:00): 5.2 mmol/L\n[/Blood Lactate]".to_string(),
        ),
        activity_id: Some("a1".to_string()),
        start_index: None,
        end_index: None,
        attachment_url: None,
        attachment_mime_type: None,
        deleted: None,
    };
    let from_comment = extract_lactate_summary(None, None, None, &[msg]).unwrap();
    assert_eq!(from_comment.source, LactateSource::CommentBlock);
    assert_eq!(from_comment.max_mmol_l, 5.2);

    let native_intervals = json!({
        "icu_intervals": [
            { "start_time": 600, "average_lactate": 3.85, "average_heartrate": 162.0, "label": "LT1" }
        ]
    });
    let from_intervals = extract_lactate_summary(None, Some(&native_intervals), None, &[]).unwrap();
    assert_eq!(from_intervals.source, LactateSource::NativeIntervals);
    assert_eq!(from_intervals.samples[0].mmol_l, 3.85);

    let native_streams = json!({
        "time": [0, 300, 600],
        "lactate": [null, 2.1, 4.4]
    });
    let from_stream = extract_lactate_summary(None, None, Some(&native_streams), &[]).unwrap();
    assert_eq!(from_stream.source, LactateSource::NativeStream);
    assert_eq!(from_stream.samples.len(), 2);
    assert_eq!(from_stream.max_mmol_l, 4.4);
}
