use serde_json::Value;

use super::super::presentation::*;
use crate::content::ContentBlock;
use crate::domains::coach::{CoachContext, CoachGuidance};
use crate::domains::nutrition::{compute_carb_demand, compute_protein_demand};
use crate::engines::adaptation::classify_curve_profile;
use crate::engines::analysis::WorkoutMetrics;
use crate::engines::analysis_fetch::FetchedAnalysisData;
use crate::engines::analyze_training::shared::SingleAnalysisMode;
use crate::engines::interval_analysis::quality_output_finding;
use crate::engines::trail_execution::compute_terrain_context;

/// Execution-review section: notes with efficiency factor and aerobic
/// decoupling, followed by stream metrics (HR drift, pace variance).
/// Both parts are gated on execution-context modes.
pub(super) fn append_execution_sections(
    content: &mut Vec<ContentBlock>,
    mode: SingleAnalysisMode,
    analysis_metrics: &WorkoutMetrics,
    workout_context: &CoachContext,
) {
    if mode.show_execution_context()
        && let Some(workout) = &workout_context.metrics.workout
        && (!workout.execution_notes.is_empty()
            || workout.efficiency_factor.is_some()
            || workout.aerobic_decoupling.is_some())
    {
        let mut lines = workout.execution_notes.clone();
        if let Some(efficiency_factor) = workout.efficiency_factor {
            lines.push(format!(
                "Efficiency Factor: {:.2} (power/HR, higher = fresher)",
                efficiency_factor
            ));
        }
        if let Some(decoupling) = &workout.aerobic_decoupling {
            lines.push(format!(
                "Aerobic Decoupling: {:.1}% ({})",
                decoupling.decoupling_pct, decoupling.state
            ));
        }
        content.push(execution_context_block(&lines));
    }

    if mode.show_execution_context() {
        let mut stream_metrics = Vec::new();
        if let Some(drift) = analysis_metrics.hr_drift_percent {
            stream_metrics.push(format!("HR Drift: {:.1}%", drift));
        }
        if let Some(variance) = analysis_metrics.pace_variance_percent {
            stream_metrics.push(format!("Pace Variance: {:.1}%", variance));
        }
        if let Some(block) = stream_metrics_block(&stream_metrics) {
            content.push(block);
        }
    }
}

/// Derived coach-metric sections: power-duration anchors (gated for power-relevant
/// sports), W′ depletion, aerobic decoupling (ISDM) and the fitness snapshot.
pub(super) fn append_derived_metric_sections(
    content: &mut Vec<ContentBlock>,
    workout_context: &CoachContext,
    workout_detail: Option<&Value>,
    streams: Option<&Value>,
) {
    if should_render_power_anchors(workout_detail, streams)
        && let Some(block) = render_espe_section(
            &workout_context.metrics.espe_anchors,
            &workout_context.metrics.espe_derived,
        )
    {
        content.push(block);
    }
    if let Some(block) = render_wdrm_section(&workout_context.metrics.wdrm) {
        content.push(block);
    }
    if let Some(workout) = &workout_context.metrics.workout
        && let Some(block) = render_isdm_section(&workout.aerobic_decoupling)
    {
        content.push(block);
    }

    if let Some(block) = render_fitness_snapshot(&workout_context.metrics.fitness) {
        content.push(block);
    }
}

/// Suppress cycling power-duration anchors (eFTP / W' / pMax) on running, walking,
/// or swimming workouts that do not record power data.
fn should_render_power_anchors(workout_detail: Option<&Value>, streams: Option<&Value>) -> bool {
    let Some(obj) = workout_detail.and_then(Value::as_object) else {
        return true;
    };
    let is_non_power_sport = obj.get("type").and_then(Value::as_str).is_some_and(|t| {
        matches!(
            t,
            "Run"
                | "TrailRun"
                | "VirtualRun"
                | "TrackRun"
                | "Walk"
                | "Hike"
                | "Swim"
                | "OpenWaterSwim"
        )
    });
    if !is_non_power_sport {
        return true;
    }

    let detail_has_power = [
        "average_watts",
        "icu_weighted_avg_watts",
        "weighted_average_watts",
    ]
    .into_iter()
    .any(|key| {
        obj.get(key)
            .and_then(Value::as_f64)
            .is_some_and(|w| w > 0.0)
    });
    if detail_has_power {
        return true;
    }

    streams
        .and_then(Value::as_object)
        .and_then(|s| s.get("watts"))
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| v.as_f64().is_some_and(|w| w > 0.0)))
}

/// Histogram sections for the fetched payloads: HR (always), power
/// (unavailable notice when requested but absent) and pace.
pub(super) fn append_histogram_sections(
    content: &mut Vec<ContentBlock>,
    fetched: &FetchedAnalysisData,
    include_hist: bool,
) {
    append_histogram_section(
        content,
        "HR Histogram",
        fetched.hr_histogram.as_ref(),
        Some("hr"),
        "bpm",
        "bpm",
    );

    if include_hist && fetched.power_histogram.is_none() {
        content.push(power_histogram_unavailable_block());
    } else {
        append_histogram_section(
            content,
            "Power Histogram",
            fetched.power_histogram.as_ref(),
            Some("watts"),
            "W",
            "W",
        );
    }

    append_histogram_section(
        content,
        "Pace Histogram",
        fetched.pace_histogram.as_ref(),
        None,
        "s/km",
        "m/s",
    );
}

/// Quality-review findings: interval count, average HR and the output
/// (power/pace) finding, gated on quality-findings modes.
pub(super) fn append_quality_findings(
    content: &mut Vec<ContentBlock>,
    mode: SingleAnalysisMode,
    workout_context: &CoachContext,
    workout_detail: Option<&Value>,
    streams: Option<&Value>,
) {
    if mode.show_quality_findings()
        && let Some(workout) = &workout_context.metrics.workout
    {
        let mut findings = Vec::new();
        if let Some(count) = workout.interval_count {
            findings.push(format!("Detected {} intervals for quality review.", count));
        }
        if let Some(hr) = workout.avg_hr {
            findings.push(format!("Average heart rate held at {:.0} bpm.", hr));
        }
        if let Some(output_finding) = quality_output_finding(workout_detail, streams) {
            findings.push(output_finding);
        }
        if let Some(block) = quality_findings_block(&findings) {
            content.push(block);
        }
    }
}

/// Z2 HR stability: derives zone bounds from the workout detail, computes
/// HR variance inside the Z2 range, records it on the decoupling metrics
/// and renders the stability assessment.
pub(super) fn append_z2_stability_section(
    content: &mut Vec<ContentBlock>,
    mode: SingleAnalysisMode,
    workout_context: &mut CoachContext,
    workout_detail: Option<&Value>,
    streams: Option<&Value>,
) {
    if (mode.include_streams() || mode.show_detailed_breakdown())
        && let Some(hr_vec) = streams
            .and_then(|s| s.get("heartrate"))
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(|v| v.as_f64()).collect::<Vec<_>>())
        && !hr_vec.is_empty()
    {
        let z2_bounds = workout_detail
            .and_then(Value::as_object)
            .and_then(|obj| {
                let z2_lo = obj.get("hr_zone_2_lower").and_then(Value::as_f64);
                let z2_hi = obj.get("hr_zone_2_upper").and_then(Value::as_f64);
                z2_lo.zip(z2_hi)
            })
            .or_else(|| {
                workout_detail.and_then(Value::as_object).and_then(|obj| {
                    obj.get("average_heartrate")
                        .and_then(Value::as_f64)
                        .map(|avg_hr| (avg_hr * 0.85, avg_hr * 1.05))
                })
            });
        if let Some((lower, upper)) = z2_bounds
            && lower > 0.0
            && upper > 0.0
        {
            let z2_hr_variance =
                crate::engines::coach_metrics::compute_z2_hr_variance(&hr_vec, lower, upper);
            if let Some(ref mut workout) = workout_context.metrics.workout
                && let Some(ref mut decoupling) = workout.aerobic_decoupling
            {
                decoupling.z2_hr_variance = z2_hr_variance;
            }
            if let Some(block) = render_z2_stability_section(lower, upper, z2_hr_variance) {
                content.push(block);
            }
        }
    }
}

/// Supplementary context blocks derived from the workout detail and the
/// power-duration anchors: terrain, nutrition demand and the
/// power/running curve profile.
pub(super) fn append_context_sections(
    content: &mut Vec<ContentBlock>,
    workout_detail: Option<&Value>,
    workout_context: &CoachContext,
) {
    if let Some(detail_obj) = workout_detail.and_then(Value::as_object) {
        let elevation = detail_obj
            .get("total_elevation_gain")
            .or_else(|| detail_obj.get("elevation_gain"))
            .and_then(Value::as_f64);
        let distance = detail_obj.get("distance").and_then(Value::as_f64);
        let moving_time = detail_obj.get("moving_time").and_then(Value::as_i64);
        if let (Some(elev), Some(dist), Some(mtime)) = (elevation, distance, moving_time)
            && dist > 0.0
        {
            let terrain = compute_terrain_context(elev, dist, mtime, None);
            if let Some(block) = terrain_context_block(&terrain) {
                content.push(block);
            }
        }
    }

    if let Some(detail_obj) = workout_detail.and_then(Value::as_object) {
        let moving_secs = detail_obj.get("moving_time").and_then(Value::as_i64);
        let if_val = detail_obj
            .get("icu_intensity_factor")
            .and_then(Value::as_f64);
        if let Some(secs) = moving_secs
            && secs > 0
        {
            let hours = secs as f64 / 3600.0;
            let carb = compute_carb_demand(hours, if_val);
            let protein = compute_protein_demand(false);
            content.push(nutrition_context_block(carb, protein));
        }
    }

    if let Some(espe) = &workout_context.metrics.espe_derived {
        let is_running = workout_detail
            .and_then(Value::as_object)
            .and_then(|obj| obj.get("weighted_average_pace"))
            .or_else(|| {
                workout_detail
                    .and_then(Value::as_object)
                    .and_then(|obj| obj.get("average_speed"))
            })
            .and_then(Value::as_f64)
            .is_some();
        let profile =
            classify_curve_profile(None, espe.p1m, espe.p5m, espe.p20m, espe.p60m, is_running);
        content.push(curve_profile_block(&profile));
    }
}

/// Wraps the rendered blocks with guidance: suggestions plus the default
/// next actions, deduplicating guidance-provided actions.
pub(super) fn build_output_with_guidance(
    content: Vec<ContentBlock>,
    guidance: &CoachGuidance,
) -> crate::intents::IntentOutput {
    let suggestions = guidance.suggestions.clone();

    let mut next_actions = vec![
        "To compare with similar workouts: compare_periods".into(),
        "To analyze training load: assess_recovery".into(),
        "To view period summary: analyze_training with target_type: period".into(),
    ];
    for action in &guidance.next_actions {
        if !next_actions.contains(action) {
            next_actions.push(action.clone());
        }
    }

    crate::intents::IntentOutput::new(content)
        .with_suggestions(suggestions)
        .with_next_actions(next_actions)
}
