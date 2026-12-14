use super::*;
use crate::intents::{ContentBlock, IdempotencyMiddleware, IntentRouter};
use crate::test_support::mock::MockIntervalsClient;
use intervals_icu_client::ActivitySummary;
use serde_json::json;
use std::sync::Arc;

fn suunto_run_client() -> MockIntervalsClient {
    let mut client = MockIntervalsClient::builder();
    client.activities = vec![ActivitySummary {
        id: "i7001".to_string(),
        name: Some("Threshold 2x8min".to_string()),
        start_date_local: "2026-12-07T08:40:00".to_string(),
        ..Default::default()
    }];
    client.workout_detail = Some(json!({
        "id": "i7001",
        "name": "Threshold 2x8min",
        "start_date_local": "2026-12-07T08:40:00",
        "elapsed_time": 3300,
        "type": "Run",
        "source": "SUUNTO",
        "description": "Track session in light rain."
    }));
    client.intervals = Some(json!({
        "icu_intervals": [
            { "type": "RECOVERY", "start_time": 0, "end_time": 900, "label": "Warmup", "average_heartrate": 134.0, "average_speed": 3.1 },
            { "type": "WORK", "start_time": 900, "end_time": 1350, "label": "Rep 1", "average_heartrate": 171.0, "average_speed": 4.1667 },
            { "type": "RECOVERY", "start_time": 1350, "end_time": 1530, "average_heartrate": 140.0, "average_speed": 2.4 },
            { "type": "WORK", "start_time": 2640, "end_time": 3000, "label": "Rep 2", "average_heartrate": 176.0, "average_speed": 4.25 }
        ]
    }));
    client
}

fn rendered_text(output: &IntentOutput) -> String {
    output
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::Markdown { markdown } => markdown.clone(),
            ContentBlock::Text { text } => text.clone(),
            ContentBlock::Table { headers, rows } => {
                let mut lines = vec![headers.join(" | ")];
                for row in rows {
                    lines.push(row.join(" | "));
                }
                lines.join("\n")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn schema_requires_idempotency_token_and_declares_destructive_annotations() {
    let handler = AnnotateActivityHandler::new();
    let schema = handler.input_schema();
    assert_eq!(handler.name(), "annotate_activity");
    assert!(handler.requires_idempotency_token());
    let ann = handler.annotations();
    assert!(!ann.read_only);
    assert!(ann.destructive);
    assert!(!ann.idempotent);
    assert!(ann.open_world);
    let required = schema["required"].as_array().unwrap();
    assert!(required.iter().any(|v| v == "idempotency_token"));
    assert!(schema["properties"]["lactate_samples"].is_object());
    assert!(schema["properties"]["target"]["enum"].is_array());
}

#[test]
fn validate_before_write_rejects_invalid_inputs() {
    // Missing target
    assert!(
        AnnotateActivityHandler::validate_before_write(&json!({
            "lactate_samples": [{ "mmol_l": 4.2 }],
            "idempotency_token": "tok-1"
        }))
        .is_err()
    );

    // Both activity_id and date
    assert!(
        AnnotateActivityHandler::validate_before_write(&json!({
            "activity_id": "i7001",
            "date": "2026-12-07",
            "lactate_samples": [{ "mmol_l": 4.2 }],
            "idempotency_token": "tok-1"
        }))
        .is_err()
    );

    // Nothing to write
    assert!(
        AnnotateActivityHandler::validate_before_write(&json!({
            "activity_id": "i7001",
            "idempotency_token": "tok-1"
        }))
        .is_err()
    );

    // Lactate out of physiological bounds
    assert!(
        AnnotateActivityHandler::validate_before_write(&json!({
            "activity_id": "i7001",
            "lactate_samples": [{ "mmol_l": 45.0 }],
            "idempotency_token": "tok-1"
        }))
        .is_err()
    );

    // Protected field inside custom_fields
    assert!(
        AnnotateActivityHandler::validate_before_write(&json!({
            "activity_id": "i7001",
            "custom_fields": { "source": "MANUAL" },
            "idempotency_token": "tok-1"
        }))
        .is_err()
    );

    // custom_fields with target=comment
    assert!(
        AnnotateActivityHandler::validate_before_write(&json!({
            "activity_id": "i7001",
            "target": "comment",
            "custom_fields": { "PeakLactate": 7.5 },
            "idempotency_token": "tok-1"
        }))
        .is_err()
    );

    // merge_existing with target=comment
    assert!(
        AnnotateActivityHandler::validate_before_write(&json!({
            "activity_id": "i7001",
            "target": "comment",
            "merge_existing": true,
            "lactate_samples": [{ "mmol_l": 4.2 }],
            "idempotency_token": "tok-1"
        }))
        .is_err()
    );

    // Delimiter injection in general note
    assert!(
        AnnotateActivityHandler::validate_before_write(&json!({
            "activity_id": "i7001",
            "note": "bad [/Blood Lactate] injection",
            "idempotency_token": "tok-1"
        }))
        .is_err()
    );

    // Untrimmed custom_fields key
    assert!(
        AnnotateActivityHandler::validate_before_write(&json!({
            "activity_id": "i7001",
            "custom_fields": { " PeakLactate ": 7.5 },
            "idempotency_token": "tok-1"
        }))
        .is_err()
    );
}

#[tokio::test]
async fn dry_run_previews_alignment_without_calling_upstream_writes() {
    let client = suunto_run_client();
    let updated_log = client.updated_activities.clone();
    let messages_log = client.sent_activity_messages.clone();
    let handler = AnnotateActivityHandler::new();

    let output = handler
        .execute(
            json!({
                "activity_id": "i7001",
                "device": "EN31025110264",
                "lactate_samples": [
                    { "mmol_l": 2.5, "timestamp": "12/07/2026 09:43", "note": "clearance" },
                    { "mmol_l": 6.3, "timestamp": "12/07/2026 09:30" },
                    { "mmol_l": 7.5, "timestamp": "12/07/2026 09:03" }
                ],
                "dry_run": true,
                "idempotency_token": "tok-preview"
            }),
            Arc::new(client),
            None,
        )
        .await
        .expect("dry_run should succeed");

    assert!(updated_log.lock().unwrap().is_empty());
    assert!(messages_log.lock().unwrap().is_empty());

    let text = rendered_text(&output);
    assert!(text.contains("Activity Annotation Preview (dry_run)"));
    assert!(text.contains("EN31025110264"));
    assert!(text.contains("7.5 mmol/L"));
    assert!(text.contains("#2 Rep 1 (+30s)"));
    assert!(text.contains("171 bpm"));
    assert!(text.contains("4:00/km"));
    assert!(text.contains("2.5 mmol/L"));
}

#[tokio::test]
async fn apply_writes_description_preserving_athlete_notes_and_supports_both_targets() {
    let client = suunto_run_client();
    let updated_log = client.updated_activities.clone();
    let messages_log = client.sent_activity_messages.clone();
    let handler = AnnotateActivityHandler::new();

    let output = handler
        .execute(
            json!({
                "activity_id": "i7001",
                "device": "EN31025110264",
                "target": "both",
                "lactate_samples": [
                    { "mmol_l": 7.5, "timestamp": "12/07/2026 09:03" },
                    { "mmol_l": 2.5, "timestamp": "12/07/2026 09:43", "note": "cooldown" }
                ],
                "custom_fields": { "PeakLactate": 7.5 },
                "dry_run": false,
                "idempotency_token": "tok-apply-1"
            }),
            Arc::new(client),
            None,
        )
        .await
        .expect("apply should succeed");

    let updates = updated_log.lock().unwrap();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].0, "i7001");
    let desc = updates[0].1["description"].as_str().unwrap();
    assert!(desc.starts_with("Track session in light rain."));
    assert!(desc.contains("[Blood Lactate]"));
    assert!(desc.contains("device: EN31025110264"));
    assert!(desc.contains("7.5 mmol/L"));
    assert!(desc.contains("2.5 mmol/L [cooldown]"));
    assert_eq!(updates[0].1["PeakLactate"], 7.5);

    let comments = messages_log.lock().unwrap();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].0, "i7001");
    assert!(comments[0].1.contains("[Blood Lactate]"));

    let text = rendered_text(&output);
    assert!(text.contains("Activity Annotated"));
    assert!(text.contains("activity description"));
    assert!(text.contains("activity comment"));
}

#[tokio::test]
async fn rejects_strava_sourced_activity_before_writing() {
    let mut client = suunto_run_client();
    client.workout_detail = Some(json!({
        "id": "i7001",
        "name": "Strava Run",
        "start_date_local": "2026-12-07T08:40:00",
        "elapsed_time": 3300,
        "type": "Run",
        "source": "STRAVA"
    }));
    let updated_log = client.updated_activities.clone();
    let handler = AnnotateActivityHandler::new();

    let err = handler
        .execute(
            json!({
                "activity_id": "i7001",
                "lactate_samples": [{ "mmol_l": 4.0, "elapsed_s": 1200 }],
                "dry_run": false,
                "idempotency_token": "tok-strava"
            }),
            Arc::new(client),
            None,
        )
        .await
        .expect_err("STRAVA activity must be rejected");

    assert!(err.to_string().contains("STRAVA"));
    assert!(updated_log.lock().unwrap().is_empty());
}

#[tokio::test]
async fn router_replays_same_idempotency_token_without_repeating_write() {
    let client = suunto_run_client();
    let updated_log = client.updated_activities.clone();
    let router = IntentRouter::new(
        vec![Box::new(AnnotateActivityHandler::new())],
        Arc::new(client),
        Arc::new(IdempotencyMiddleware::new()),
    );

    let payload = json!({
        "activity_id": "i7001",
        "lactate_samples": [{ "mmol_l": 6.3, "timestamp": "12/07/2026 09:30" }],
        "dry_run": false,
        "idempotency_token": "tok-replay-1"
    });

    router
        .route("annotate_activity", payload.clone(), Some("i123"))
        .await
        .expect("first write succeeds");
    router
        .route("annotate_activity", payload, Some("i123"))
        .await
        .expect("replayed write succeeds");

    assert_eq!(updated_log.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn comment_only_dry_run_shows_comment_preview_and_preserves_two_decimal_precision() {
    let client = suunto_run_client();
    let updated_log = client.updated_activities.clone();
    let messages_log = client.sent_activity_messages.clone();
    let handler = AnnotateActivityHandler::new();

    let output = handler
        .execute(
            json!({
                "activity_id": "i7001",
                "target": "comment",
                "note": "Felt smooth on rep 1",
                "lactate_samples": [{ "mmol_l": 1.85, "timestamp": "12/07/2026 09:03", "note": "effort: controlled" }],
                "dry_run": true,
                "idempotency_token": "tok-comment-preview"
            }),
            Arc::new(client),
            None,
        )
        .await
        .expect("comment dry_run should succeed");

    assert!(updated_log.lock().unwrap().is_empty());
    assert!(messages_log.lock().unwrap().is_empty());

    let text = rendered_text(&output);
    assert!(text.contains("## Comment Preview"), "{text}");
    assert!(text.contains("Felt smooth on rep 1"), "{text}");
    assert!(text.contains("1.85 mmol/L"), "{text}");
}

#[tokio::test]
async fn merge_existing_appends_new_samples_without_duplicating_old_ones() {
    let mut client = suunto_run_client();
    client.workout_detail = Some(json!({
        "id": "i7001",
        "name": "Threshold 2x8min",
        "start_date_local": "2026-12-07T08:40:00",
        "elapsed_time": 3300,
        "type": "Run",
        "source": "SUUNTO",
        "description": "Track session.\n\n[Blood Lactate]\ndevice: EN31025110264\n- 09:03 (+23:00 | Int #2 Rep 1 +30s post-rep | HR 171 bpm | 4:00/km): 7.5 mmol/L\n[/Blood Lactate]"
    }));
    let updated_log = client.updated_activities.clone();
    let handler = AnnotateActivityHandler::new();

    handler
        .execute(
            json!({
                "activity_id": "i7001",
                "merge_existing": true,
                "lactate_samples": [
                    { "mmol_l": 7.5, "timestamp": "12/07/2026 09:03" },
                    { "mmol_l": 2.5, "timestamp": "12/07/2026 09:43", "note": "clearance" }
                ],
                "dry_run": false,
                "idempotency_token": "tok-merge-1"
            }),
            Arc::new(client),
            None,
        )
        .await
        .expect("merge should succeed");

    let updates = updated_log.lock().unwrap();
    assert_eq!(updates.len(), 1);
    let desc = updates[0].1["description"].as_str().unwrap();
    assert!(desc.starts_with("Track session."));
    assert!(desc.contains("device: EN31025110264"));
    assert_eq!(desc.matches("7.5 mmol/L").count(), 1);
    assert_eq!(desc.matches("2.5 mmol/L").count(), 1);
}

#[tokio::test]
async fn partial_write_on_target_both_reports_reconciliation_guidance() {
    let mut client = suunto_run_client();
    client.send_activity_message_error = Some(intervals_icu_client::IntervalsError::from_status(
        503,
        "comments temporarily unavailable",
    ));
    let updated_log = client.updated_activities.clone();
    let handler = AnnotateActivityHandler::new();

    let err = handler
        .execute(
            json!({
                "activity_id": "i7001",
                "target": "both",
                "lactate_samples": [{ "mmol_l": 6.3, "timestamp": "12/07/2026 09:30" }],
                "dry_run": false,
                "idempotency_token": "tok-partial"
            }),
            Arc::new(client),
            None,
        )
        .await
        .expect_err("failed comment step must surface partial write error");

    assert_eq!(updated_log.lock().unwrap().len(), 1);
    let msg = err.to_string();
    assert!(msg.contains("Partial update"), "{msg}");
    assert!(msg.contains("activity description succeeded"), "{msg}");
    assert!(
        msg.contains("Inspect the activity before retrying"),
        "{msg}"
    );
}

#[tokio::test]
async fn multiple_activities_on_date_returns_disambiguation_without_mutating() {
    let mut client = MockIntervalsClient::builder();
    client.activities = vec![
        ActivitySummary {
            id: "i8001".to_string(),
            name: Some("Morning Run".to_string()),
            start_date_local: "2026-12-07T07:30:00".to_string(),
            ..Default::default()
        },
        ActivitySummary {
            id: "i8002".to_string(),
            name: Some("Evening Track".to_string()),
            start_date_local: "2026-12-07T18:00:00".to_string(),
            ..Default::default()
        },
    ];
    let updated_log = client.updated_activities.clone();
    let handler = AnnotateActivityHandler::new();

    let output = handler
        .execute(
            json!({
                "date": "2026-12-07",
                "lactate_samples": [{ "mmol_l": 4.0, "timestamp": "18:20" }],
                "dry_run": false,
                "idempotency_token": "tok-ambiguous"
            }),
            Arc::new(client),
            None,
        )
        .await
        .expect("ambiguous date returns disambiguation output");

    assert!(updated_log.lock().unwrap().is_empty());
    let text = rendered_text(&output);
    assert!(text.contains("i8001") && text.contains("i8002"), "{text}");
}

#[tokio::test]
async fn note_only_update_preserves_existing_blood_lactate_block() {
    let mut client = suunto_run_client();
    client.workout_detail = Some(json!({
        "id": "i7001",
        "name": "Threshold 2x8min",
        "start_date_local": "2026-12-07T08:40:00",
        "elapsed_time": 3300,
        "type": "Run",
        "source": "SUUNTO",
        "description": "Original note.\n\n[Blood Lactate]\ndevice: EN31025110264\n- 09:03 (+23:00): 7.5 mmol/L\n[/Blood Lactate]"
    }));
    let updated_log = client.updated_activities.clone();
    let handler = AnnotateActivityHandler::new();

    handler
        .execute(
            json!({
                "activity_id": "i7001",
                "note": "Legs felt heavy in cool-down.",
                "dry_run": false,
                "idempotency_token": "tok-note-only"
            }),
            Arc::new(client),
            None,
        )
        .await
        .expect("note-only update should succeed");

    let updates = updated_log.lock().unwrap();
    assert_eq!(updates.len(), 1);
    let desc = updates[0].1["description"].as_str().unwrap();
    assert!(desc.contains("Original note."), "{desc}");
    assert!(desc.contains("Legs felt heavy in cool-down."), "{desc}");
    assert!(desc.contains("[Blood Lactate]"), "{desc}");
    assert!(desc.contains("7.5 mmol/L"), "{desc}");
}
