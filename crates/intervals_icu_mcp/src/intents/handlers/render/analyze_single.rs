use serde_json::Value;

use super::presentation::*;
use crate::content::date::data_availability_block;
use crate::engines::analysis_fetch::ACTIVITY_MESSAGES_UNAVAILABLE_WARNING;
use crate::engines::analyze_training::shared::*;

mod interval;
mod sections;
mod workout_evidence;

use interval::append_interval_section;
use sections::{
    append_context_sections, append_derived_metric_sections, append_execution_sections,
    append_histogram_sections, append_quality_findings, append_z2_stability_section,
    build_output_with_guidance,
};

pub(crate) fn render_single(report: SingleReport) -> crate::intents::IntentOutput {
    let SingleReport {
        date,
        activity_id,
        activity_name,
        mode: analysis_mode,
        requested,
        include_hist,
        fetched,
        context: mut workout_context,
        metrics: analysis_metrics,
        grade: workout_grade,
        grade_basis,
        intervals,
        plan_comparison,
        workout_evidence,
    } = report;
    let date = date.as_str();
    let workout_detail = fetched.workout_detail.as_ref();
    let mut content = Vec::new();
    content.push(single_header_block(
        &activity_name,
        date,
        &activity_id,
        analysis_mode.as_str(),
    ));
    content.push(workout_grade_block(&workout_grade));

    let grade_basis = match grade_basis {
        GradeBasis::HeartRateDrift(drift) => {
            format!("The grade uses the workout-level heart-rate drift estimate ({drift:.1}%).")
        }
        GradeBasis::AerobicDecoupling(proxy) => format!(
            "The grade uses aerobic decoupling ({proxy:.1}%) as a proxy because recorded heart-rate drift was unavailable."
        ),
        GradeBasis::DefaultNoEvidence => {
            "Heart-rate drift and aerobic decoupling were unavailable, so B is the default grade."
                .into()
        }
    };
    let plan_grade = if plan_comparison.is_some() {
        "The grade is independent of the calendar comparison."
    } else {
        "No training plan was compared."
    };
    let mut insights = vec![format!(
        "Grade basis: {grade_basis} {plan_grade} This grade does not verify repetition completion or target pace."
    )];
    if !analysis_mode.show_interval_section()
        && let Some(variance) = analysis_metrics.pace_variance_percent
    {
        insights.push(format!("Workout-level pace variation: {variance:.1}%."));
    }
    if let Some(block) = insights_block(&insights) {
        content.push(block);
    }

    let rows = build_basic_workout_metric_rows(workout_detail);
    if !rows.is_empty() {
        content.push(basic_metrics_table_block(rows));
    }

    if let Some(block) = render_etvs_section(workout_context.metrics.etvs.as_ref()) {
        content.push(block);
    }

    if !requested.is_empty() {
        let rows = build_requested_single_metric_rows(
            workout_detail.and_then(Value::as_object),
            &requested,
            workout_context.metrics.etvs.as_ref(),
        );
        content.extend(requested_single_metrics_blocks(rows));
    }

    if analysis_mode.show_detailed_breakdown() {
        let rows = build_detailed_workout_rows(workout_detail);
        if !rows.is_empty() {
            content.extend(detailed_breakdown_blocks(rows));
        }
        if let Some(notes_block) = build_workout_notes_block(workout_detail) {
            content.push(notes_block);
        }
        let hr_zone_rows = build_hr_zone_times_rows(workout_detail);
        if !hr_zone_rows.is_empty() {
            content.extend(hr_zone_distribution_blocks(hr_zone_rows));
        }
    }

    if let Some(lactate_summary) = crate::domains::lactate::extract_lactate_summary(
        workout_detail,
        fetched.intervals.as_ref(),
        fetched.streams.as_ref(),
        &fetched.activity_messages,
    ) {
        content.extend(build_blood_lactate_blocks(&lactate_summary));
    }

    let activity_message_rows = build_activity_message_rows(&fetched.activity_messages);
    if !activity_message_rows.is_empty() {
        content.extend(workout_comments_blocks(activity_message_rows));
    }
    if let Some(warning) = fetched
        .fetch_warnings
        .iter()
        .find(|warning| warning.as_str() == ACTIVITY_MESSAGES_UNAVAILABLE_WARNING)
    {
        content.push(crate::intents::ContentBlock::markdown(format!(
            "Workout Comments Warning\n{warning}"
        )));
    }

    append_execution_sections(
        &mut content,
        analysis_mode,
        &analysis_metrics,
        &workout_context,
    );

    append_derived_metric_sections(
        &mut content,
        &workout_context,
        workout_detail,
        fetched.streams.as_ref(),
    );

    if analysis_mode.show_interval_section()
        && let Some(intervals) = intervals.as_ref()
    {
        append_interval_section(&mut content, &fetched, intervals);
    }

    append_histogram_sections(&mut content, &fetched, include_hist);

    if let Some(best) = fetched.best_efforts.as_ref() {
        append_best_efforts_section(&mut content, best);
    }

    if analysis_mode.show_stream_section() {
        append_stream_insights(&mut content, fetched.streams.as_ref());
    }

    append_quality_findings(
        &mut content,
        analysis_mode,
        &workout_context,
        workout_detail,
        fetched.streams.as_ref(),
    );

    append_z2_stability_section(
        &mut content,
        analysis_mode,
        &mut workout_context,
        workout_detail,
        fetched.streams.as_ref(),
    );

    append_context_sections(&mut content, workout_detail, &workout_context);

    if analysis_mode.show_data_availability()
        && let Some(block) = data_availability_block(
            &workout_context.audit.degraded_mode_reasons,
            workout_context.audit.all_available(),
        )
    {
        content.push(block);
    }

    let mut output = build_output_with_guidance(content, &workout_context.guidance);
    if let Some(evidence) = &workout_evidence {
        workout_evidence::append(&mut output, evidence);
    }
    if let Some(comparison) = plan_comparison.as_ref() {
        super::plan_comparison::append(
            &mut output,
            &activity_id,
            analysis_mode.as_str(),
            comparison,
        );
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domains::coach::{
        AnalysisKind, AnalysisWindow, CoachContext, DecouplingMetrics, EspeDerivedMetrics,
        EspePowerAnchors, FitnessMetrics, WdrMetrics, WorkoutMetricsContext,
    };
    use crate::engines::analysis::{WorkoutGrade, WorkoutMetrics};
    use crate::engines::analysis_fetch::{FetchedAnalysisData, SourceFetchState};
    use crate::intents::ContentBlock;
    use chrono::NaiveDate;

    fn canonical_streams() -> Value {
        serde_json::json!({
            "time": [0.0, 1.0, 2.0],
            "velocity_smooth": [3.0, 3.5, 4.0],
            "heartrate": [140.0, 145.0, 150.0],
            "watts": [200.0, 225.0, 250.0]
        })
    }

    fn report_with(fetched: FetchedAnalysisData) -> SingleReport {
        SingleReport {
            date: "2026-03-01".to_string(),
            activity_id: "12345".to_string(),
            activity_name: "Test Workout".to_string(),
            mode: SingleAnalysisMode::Intervals,
            requested: Vec::new(),
            include_hist: false,
            intervals: Some(SingleIntervalAnalysis::select(&fetched)),
            plan_comparison: None,
            workout_evidence: None,
            fetched,
            context: CoachContext::new(
                AnalysisKind::TrainingSingle,
                AnalysisWindow::new(
                    NaiveDate::from_ymd_opt(2026, 3, 1).unwrap(),
                    NaiveDate::from_ymd_opt(2026, 3, 7).unwrap(),
                ),
            ),
            metrics: WorkoutMetrics::default(),
            grade: WorkoutGrade::B,
            grade_basis: GradeBasis::DefaultNoEvidence,
        }
    }

    fn rendered_markdown(output: crate::intents::IntentOutput) -> String {
        output
            .content
            .iter()
            .map(|block| match block {
                ContentBlock::Markdown { markdown } => markdown.clone(),
                ContentBlock::Text { text } => text.clone(),
                ContentBlock::Table { .. } => String::new(),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn interval_section_runs_local_detection_when_streams_available() {
        let fetched = FetchedAnalysisData {
            streams: Some(serde_json::json!({
                "time": (0..60).collect::<Vec<_>>(),
                "velocity_smooth": vec![3.0; 60],
            })),
            streams_state: SourceFetchState::Available,
            ..Default::default()
        };

        let rendered = rendered_markdown(render_single(report_with(fetched)));

        assert!(
            rendered.contains("Interval Analysis"),
            "local detection header missing: {rendered}"
        );
        assert!(
            !rendered.contains("Interval detection unavailable"),
            "available streams must not report unavailable: {rendered}"
        );
    }

    #[test]
    fn interval_section_reports_unavailable_when_payload_missing() {
        // State says Available but the payload is absent: must not panic and
        // must fall through to the unavailable branch instead of detection.
        let fetched = FetchedAnalysisData {
            streams_state: SourceFetchState::Available,
            ..Default::default()
        };

        let rendered = rendered_markdown(render_single(report_with(fetched)));

        assert!(
            rendered.contains("Interval detection unavailable"),
            "missing payload should report unavailable: {rendered}"
        );
        assert!(
            !rendered.contains("Interval Analysis\n  Stream data insufficient"),
            "detection must not run without a payload: {rendered}"
        );
    }

    #[test]
    fn interval_section_skips_local_detection_when_state_not_available() {
        // Payload is present but the fetch state says it is unusable.
        let fetched = FetchedAnalysisData {
            streams: Some(canonical_streams()),
            streams_state: SourceFetchState::Failed {
                reason: "boom".to_string(),
            },
            ..Default::default()
        };

        let rendered = rendered_markdown(render_single(report_with(fetched)));

        assert!(
            rendered.contains("Interval detection unavailable"),
            "unusable state must skip local detection: {rendered}"
        );
        assert!(
            !rendered.contains("Local detection completed as fallback"),
            "fallback warning requires a failed upstream interval fetch: {rendered}"
        );
    }

    #[test]
    fn execution_context_and_stream_metrics_render_in_detailed_mode() {
        let mut report = report_with(FetchedAnalysisData::default());
        report.mode = SingleAnalysisMode::Detailed;
        report.metrics.hr_drift_percent = Some(4.5);
        report.metrics.pace_variance_percent = Some(2.0);
        report.context.metrics.workout = Some(WorkoutMetricsContext {
            execution_notes: vec!["Structured session with 3 detected work intervals.".into()],
            efficiency_factor: Some(2.1),
            aerobic_decoupling: Some(DecouplingMetrics {
                decoupling_pct: 3.2,
                state: "moderate".into(),
                ..Default::default()
            }),
            ..Default::default()
        });

        let rendered = rendered_markdown(render_single(report));

        assert!(rendered.contains("Execution Context"), "{rendered}");
        assert!(
            rendered.contains("Efficiency Factor: 2.10 (power/HR, higher = fresher)"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Aerobic Decoupling: 3.2% (moderate)"),
            "{rendered}"
        );
        assert!(rendered.contains("Stream Metrics"), "{rendered}");
        assert!(rendered.contains("HR Drift: 4.5%"), "{rendered}");
        assert!(rendered.contains("Pace Variance: 2.0%"), "{rendered}");
    }

    #[test]
    fn quality_findings_render_interval_count_hr_and_output() {
        let mut report = report_with(FetchedAnalysisData {
            workout_detail: Some(serde_json::json!({"average_watts": 220.0})),
            ..Default::default()
        });
        report.mode = SingleAnalysisMode::Detailed;
        report.context.metrics.workout = Some(WorkoutMetricsContext {
            interval_count: Some(6),
            avg_hr: Some(152.0),
            ..Default::default()
        });

        let rendered = rendered_markdown(render_single(report));

        assert!(rendered.contains("Quality Findings"), "{rendered}");
        assert!(
            rendered.contains("Detected 6 intervals for quality review."),
            "{rendered}"
        );
        assert!(
            rendered.contains("Average heart rate held at 152 bpm."),
            "{rendered}"
        );
        assert!(
            rendered.contains("Average power tracked at 220 W."),
            "{rendered}"
        );
    }

    #[test]
    fn histograms_render_hr_and_flag_missing_power_when_requested() {
        let mut report = report_with(FetchedAnalysisData {
            hr_histogram: Some(serde_json::json!({"zones": {"z1": 600, "z2": 300}})),
            ..Default::default()
        });
        report.include_hist = true;

        let rendered = rendered_markdown(render_single(report));

        assert!(rendered.contains("HR Histogram"), "{rendered}");
        assert!(
            rendered.contains("Power histogram unavailable"),
            "requested power histogram must be flagged when absent: {rendered}"
        );
    }

    #[test]
    fn z2_stability_section_renders_from_streams_and_zone_bounds() {
        let hr: Vec<f64> = (0..12).map(|i| 125.0 + i as f64).collect();
        let mut report = report_with(FetchedAnalysisData {
            workout_detail: Some(serde_json::json!({
                "hr_zone_2_lower": 120.0,
                "hr_zone_2_upper": 150.0
            })),
            streams: Some(serde_json::json!({"heartrate": hr})),
            ..Default::default()
        });
        report.mode = SingleAnalysisMode::Detailed;
        report.context.metrics.workout = Some(WorkoutMetricsContext {
            aerobic_decoupling: Some(DecouplingMetrics::default()),
            ..Default::default()
        });

        let rendered = rendered_markdown(render_single(report));

        assert!(rendered.contains("Z2 HR Stability"), "{rendered}");
        assert!(rendered.contains("Z2 Range: 120–150 bpm"), "{rendered}");
        assert!(rendered.contains("HR Variance: 11.9 bpm²"), "{rendered}");
        assert!(rendered.contains("Assessment: stable"), "{rendered}");
    }

    #[test]
    fn context_sections_render_terrain_nutrition_and_curve_profile() {
        let mut report = report_with(FetchedAnalysisData {
            workout_detail: Some(serde_json::json!({
                "elevation_gain": 300.0,
                "distance": 10000.0,
                "moving_time": 3600,
                "icu_intensity_factor": 0.75,
                "weighted_average_pace": 300.0
            })),
            ..Default::default()
        });
        report.context.metrics.espe_derived = Some(EspeDerivedMetrics {
            supported: true,
            p1m: Some(600.0),
            p5m: Some(400.0),
            p20m: Some(300.0),
            p60m: Some(250.0),
            ..Default::default()
        });

        let rendered = rendered_markdown(render_single(report));

        assert!(rendered.contains("Terrain Context"), "{rendered}");
        assert!(rendered.contains("Nutrition Context"), "{rendered}");
        assert!(rendered.contains("Power/Running Profile"), "{rendered}");
    }

    #[test]
    fn derived_metric_sections_render_espe_wdrm_isdm_and_fitness() {
        let mut report = report_with(FetchedAnalysisData::default());
        report.context.metrics.espe_anchors = Some(EspePowerAnchors {
            eftp: Some(250.0),
            w_prime: Some(18_000.0),
            p_max: None,
            source: "test".into(),
            supported: true,
        });
        report.context.metrics.espe_derived = Some(EspeDerivedMetrics::default());
        report.context.metrics.wdrm = Some(WdrMetrics {
            supported: true,
            max_wbal_depletion: Some(5_000.0),
            ..Default::default()
        });
        report.context.metrics.fitness = Some(FitnessMetrics {
            ctl: Some(100.0),
            atl: Some(80.0),
            tsb: Some(20.0),
            ..Default::default()
        });
        report.context.metrics.workout = Some(WorkoutMetricsContext {
            aerobic_decoupling: Some(DecouplingMetrics {
                decoupling_pct: 2.0,
                state: "stable".into(),
                ..Default::default()
            }),
            ..Default::default()
        });

        let rendered = rendered_markdown(render_single(report));

        assert!(rendered.contains("Power-Duration Anchors"), "{rendered}");
        assert!(rendered.contains("eFTP: 250 W"), "{rendered}");
        assert!(rendered.contains("W′ Depletion (WDRM)"), "{rendered}");
        assert!(rendered.contains("Aerobic Decoupling (ISDM)"), "{rendered}");
        assert!(rendered.contains("Fitness Snapshot"), "{rendered}");
        assert!(rendered.contains("TSB: 20 (Fresh)"), "{rendered}");
    }

    #[test]
    fn output_carries_suggestions_and_dedups_next_actions() {
        let mut report = report_with(FetchedAnalysisData::default());
        report.context.guidance.suggestions = vec!["Keep easy days easy.".into()];
        report.context.guidance.next_actions = vec![
            "To analyze training load: assess_recovery".into(),
            "To review sleep trends: assess_recovery".into(),
        ];

        let output = render_single(report);

        assert_eq!(output.suggestions, vec!["Keep easy days easy.".to_string()]);
        assert_eq!(
            output.next_actions,
            vec![
                "To compare with similar workouts: compare_periods".to_string(),
                "To analyze training load: assess_recovery".to_string(),
                "To view period summary: analyze_training with target_type: period".to_string(),
                "To review sleep trends: assess_recovery".to_string(),
            ]
        );
    }

    fn rendered_all_content(output: &crate::intents::IntentOutput) -> String {
        output
            .content
            .iter()
            .map(|block| match block {
                ContentBlock::Markdown { markdown } => markdown.clone(),
                ContentBlock::Text { text } => text.clone(),
                ContentBlock::Table { headers, rows } => {
                    let mut out = vec![headers.join(" | ")];
                    for row in rows {
                        out.push(row.join(" | "));
                    }
                    out.join("\n")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn terrain_section_reads_total_elevation_gain() {
        let report = report_with(FetchedAnalysisData {
            workout_detail: Some(serde_json::json!({
                "total_elevation_gain": 420.0,
                "distance": 10_000.0,
                "moving_time": 3600
            })),
            ..Default::default()
        });

        let rendered = rendered_markdown(render_single(report));

        assert!(
            rendered.contains("Terrain Context"),
            "total_elevation_gain should trigger Terrain Context: {rendered}"
        );
        assert!(
            rendered.contains("Terrain Index: 42 m/km"),
            "expected terrain index 42 m/km: {rendered}"
        );
    }

    #[test]
    fn detailed_mode_renders_extended_activity_fields_and_hr_zones() {
        let mut report = report_with(FetchedAnalysisData {
            workout_detail: Some(serde_json::json!({
                "type": "Run",
                "sub_type": "RACE",
                "trainer": true,
                "race": true,
                "description": "Strong threshold effort on rolling hills",
                "tags": ["marathon-prep", "hills"],
                "feel": 4,
                "icu_rpe": 7,
                "perceived_exertion": 7.5,
                "session_rpe": 450,
                "max_heartrate": 182,
                "icu_weighted_avg_watts": 285,
                "icu_intensity": 0.91,
                "icu_variability_index": 1.04,
                "gap": 4.0,
                "icu_hr_zone_times": [120, 600, 900, 300, 60],
                "paired_event_id": 778899,
                "moving_time": 1980,
                "distance": 8000.0
            })),
            ..Default::default()
        });
        report.mode = SingleAnalysisMode::Detailed;

        let output = render_single(report);
        let full = rendered_all_content(&output);

        for expected in [
            "Run",
            "RACE",
            "Trainer",
            "Race",
            "Strong threshold effort on rolling hills",
            "marathon-prep, hills",
            "4",
            "7",
            "7.5",
            "450",
            "182 bpm",
            "285 W",
            "0.91",
            "1.04",
            "4:10 /km",
            "778899",
            "Z1",
            "Z3",
            "15:00",
        ] {
            assert!(
                full.contains(expected),
                "detailed output missing '{expected}':\n{full}"
            );
        }
    }

    #[test]
    fn detailed_mode_omits_absent_extended_fields() {
        let mut report = report_with(FetchedAnalysisData {
            workout_detail: Some(serde_json::json!({
                "moving_time": 1800,
                "distance": 5000.0
            })),
            ..Default::default()
        });
        report.mode = SingleAnalysisMode::Detailed;

        let full = rendered_all_content(&render_single(report));
        assert!(!full.contains("Workout Notes"), "{full}");
        assert!(!full.contains("HR Zone Distribution"), "{full}");
        assert!(!full.contains("Paired Event"), "{full}");
    }

    #[test]
    fn renders_blood_lactate_section_and_strips_raw_block_from_workout_notes() {
        let detail = serde_json::json!({
            "moving_time": 3300,
            "distance": 12000.0,
            "description": "Felt controlled on the track.\n\n[Blood Lactate]\ndevice: EN31025110264\n- 09:03 (+23:00 | Int #2 | HR 171 bpm | 4:00/km): 7.5 mmol/L\n- 09:43 (+08:00 post): 2.5 mmol/L [clearance]\n[/Blood Lactate]"
        });

        let mut summary_report = report_with(FetchedAnalysisData {
            workout_detail: Some(detail.clone()),
            ..Default::default()
        });
        summary_report.mode = SingleAnalysisMode::Summary;
        let summary_text = rendered_all_content(&render_single(summary_report));
        assert!(summary_text.contains("Blood Lactate (2 sample(s), 2.5–7.5 mmol/L"));
        assert!(summary_text.contains("Device: EN31025110264"));
        assert!(summary_text.contains("7.5 mmol/L"));
        assert!(summary_text.contains("clearance"));

        let mut detailed_report = report_with(FetchedAnalysisData {
            workout_detail: Some(detail),
            ..Default::default()
        });
        detailed_report.mode = SingleAnalysisMode::Detailed;
        let detailed_text = rendered_all_content(&render_single(detailed_report));
        assert!(detailed_text.contains("Workout Notes\n  Felt controlled on the track."));
        assert!(!detailed_text.contains("[/Blood Lactate]"));
        assert!(detailed_text.contains("Blood Lactate (2 sample(s), 2.5–7.5 mmol/L"));

        // Comment-stored [Blood Lactate] is surfaced in the Blood Lactate table and stripped from Workout Comments.
        let comment_report = report_with(FetchedAnalysisData {
            workout_detail: Some(serde_json::json!({
                "moving_time": 1800,
                "distance": 6000.0
            })),
            activity_messages: vec![intervals_icu_client::ActivityMessage {
                id: 10,
                athlete_id: Some("i1".to_string()),
                name: Some("Athlete".to_string()),
                created: Some("2026-12-07T10:00:00Z".to_string()),
                message_type: Some("TEXT".to_string()),
                content: Some(
                    "Coach note\n\n[Blood Lactate]\n- 09:03 (+23:00): 1.85 mmol/L\n[/Blood Lactate]"
                        .to_string(),
                ),
                activity_id: Some("act-1".to_string()),
                start_index: None,
                end_index: None,
                attachment_url: None,
                attachment_mime_type: None,
                deleted: None,
            }],
            ..Default::default()
        });
        let comment_text = rendered_all_content(&render_single(comment_report));
        assert!(
            comment_text.contains(
                "Blood Lactate (1 sample(s), 1.85–1.85 mmol/L | Source: Activity Comment)"
            ),
            "{comment_text}"
        );
        assert!(comment_text.contains("Coach note"), "{comment_text}");
        assert!(!comment_text.contains("[/Blood Lactate]"), "{comment_text}");
    }

    #[test]
    fn non_structured_or_trainer_local_detection_also_renders_intervals_icu_laps_reference() {
        // Reproduces real-world treadmill VirtualRun (3x10min) where local stream detection
        // returns non-structured/fartlek while Intervals.icu holds the recorded watch laps.
        let detail = serde_json::json!({
            "type": "VirtualRun",
            "trainer": true,
            "moving_time": 3595,
            "distance": 8890.0
        });
        let upstream_laps = serde_json::json!([
            {
                "type": "RECOVERY",
                "label": "Warmup",
                "start_time": 0,
                "moving_time": 600,
                "average_heartrate": 131.0,
                "average_speed": 2.4
            },
            {
                "type": "WORK",
                "label": "Rep 1",
                "start_time": 600,
                "moving_time": 600,
                "average_heartrate": 165.0,
                "average_speed": 3.57
            },
            {
                "type": "WORK",
                "label": "Rep 2",
                "start_time": 1380,
                "moving_time": 600,
                "average_heartrate": 170.0,
                "average_speed": 3.45
            }
        ]);
        let mut report = report_with(FetchedAnalysisData {
            workout_detail: Some(detail),
            streams: Some(serde_json::json!({
                "time": (0..60).collect::<Vec<_>>(),
                "velocity_smooth": vec![3.0; 60],
            })),
            streams_state: SourceFetchState::Available,
            intervals: Some(upstream_laps),
            intervals_state: SourceFetchState::Available,
            ..Default::default()
        });
        report.mode = SingleAnalysisMode::Intervals;

        let full = rendered_all_content(&render_single(report));
        assert!(
            full.contains("Intervals.icu Recorded Laps (Reference)"),
            "expected upstream laps reference table alongside non-structured/trainer local detection:\n{full}"
        );
        assert!(full.contains("WORK (Rep 1)"), "{full}");
        assert!(full.contains("WORK (Rep 2)"), "{full}");
        assert!(full.contains("10:00"), "{full}");
        assert!(full.contains("165 bpm"), "{full}");
    }

    #[test]
    fn running_metrics_normalize_cadence_intensity_pct_and_hide_cycling_power_anchors() {
        let mut report = report_with(FetchedAnalysisData {
            workout_detail: Some(serde_json::json!({
                "type": "VirtualRun",
                "trainer": true,
                "moving_time": 3595,
                "distance": 8890.0,
                "average_speed": 2.42,
                "average_cadence": 72.0,
                "icu_intensity": 80.86,
                "max_heartrate": 176
            })),
            ..Default::default()
        });
        report.mode = SingleAnalysisMode::Detailed;
        report.context.metrics.espe_anchors = Some(EspePowerAnchors {
            eftp: Some(384.0),
            w_prime: Some(32_815.0),
            p_max: Some(1606.0),
            source: "profile_cycling".into(),
            supported: true,
        });

        let full = rendered_all_content(&render_single(report));
        assert!(
            full.contains("144 spm"),
            "running cadence 72 cycles/min should normalize to 144 spm:\n{full}"
        );
        assert!(
            full.contains("0.81 (80.9%)"),
            "percentage icu_intensity 80.86 should format as 0.81 (80.9%):\n{full}"
        );
        assert!(
            !full.contains("Power-Duration Anchors"),
            "cycling eFTP/W'/pMax must not clutter a non-power VirtualRun:\n{full}"
        );

        // Cycling activity still uses rpm for cadence and shows Power-Duration Anchors.
        let mut ride_report = report_with(FetchedAnalysisData {
            workout_detail: Some(serde_json::json!({
                "type": "Ride",
                "moving_time": 3600,
                "distance": 32000.0,
                "average_cadence": 88.0,
                "icu_weighted_avg_watts": 240.0,
                "icu_intensity": 78.5
            })),
            ..Default::default()
        });
        ride_report.mode = SingleAnalysisMode::Detailed;
        ride_report.context.metrics.espe_anchors = Some(EspePowerAnchors {
            eftp: Some(300.0),
            w_prime: Some(20_000.0),
            p_max: None,
            source: "profile_cycling".into(),
            supported: true,
        });
        let ride_full = rendered_all_content(&render_single(ride_report));
        assert!(ride_full.contains("88 rpm"), "{ride_full}");
        assert!(
            ride_full.contains("0.79 (78.5%)") || ride_full.contains("0.78 (78.5%)"),
            "{ride_full}"
        );
        assert!(ride_full.contains("Power-Duration Anchors"), "{ride_full}");
    }
}
