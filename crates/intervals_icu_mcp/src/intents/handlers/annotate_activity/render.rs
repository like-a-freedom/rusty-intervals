//! Presentation seam for `annotate_activity` previews, confirmations, and disambiguation.

use serde_json::{Map, Value};

use crate::domains::lactate::{
    AlignedLactateSample, format_mmol_l, format_sample_timing, sanitize_device,
};
use crate::engines::analyze_training::AnalyzeReport;
use crate::intents::handlers::render::presentation::{
    single_multiple_activities_blocks, single_no_activities_blocks,
};
use crate::intents::{ContentBlock, IntentOutput, OutputMetadata};

use super::AnnotationTarget;

/// Shared presentation view model for preview and post-write rendering.
pub(super) struct AnnotationView<'a> {
    pub activity_name: &'a str,
    pub activity_id: &'a str,
    pub date: &'a str,
    pub source: &'a str,
    pub target: AnnotationTarget,
    pub device: Option<&'a str>,
    pub aligned_samples: Option<&'a [AlignedLactateSample]>,
    pub lactate_block: Option<&'a str>,
    pub updated_description: Option<&'a str>,
    pub comment_content: Option<&'a str>,
    pub custom_fields: Option<&'a Map<String, Value>>,
    pub warnings: &'a [String],
}

pub(super) fn render_unresolved_activity(report: AnalyzeReport) -> IntentOutput {
    match report {
        AnalyzeReport::SingleEmpty { date, filter } => {
            IntentOutput::new(single_no_activities_blocks(&date, filter.as_deref()))
                .with_next_actions(vec![
                    "Verify the local workout date or pass `activity_id` directly.".to_string(),
                ])
        }
        AnalyzeReport::SingleMultiple {
            date,
            filter,
            activities,
        } => {
            let summaries: Vec<_> = activities.iter().map(|c| &c.summary).collect();
            IntentOutput::new(single_multiple_activities_blocks(
                &date,
                filter.as_deref(),
                &summaries,
            ))
            .with_next_actions(vec![
                "Re-run `annotate_activity` with the exact `activity_id` from the list above."
                    .to_string(),
            ])
        }
        _ => IntentOutput::markdown("Could not resolve a unique recorded activity."),
    }
}

pub(super) fn render_preview(view: &AnnotationView<'_>) -> IntentOutput {
    let mut content = vec![ContentBlock::markdown(format!(
        "# Activity Annotation Preview (dry_run)\n\n\
         **Activity:** {} (`{}`)\n\
         **Date:** {} | **Source:** {} | **Target:** `{}`",
        view.activity_name,
        view.activity_id,
        view.date,
        view.source,
        view.target.as_str()
    ))];

    if let Some(dev) = sanitize_device(view.device) {
        content.push(ContentBlock::markdown(format!("**Device:** {dev}")));
    }

    append_samples_and_warnings(
        &mut content,
        "## Blood Lactate Alignment Preview",
        view.aligned_samples,
        view.warnings,
    );

    if let Some(block) = view.lactate_block {
        content.push(ContentBlock::markdown(format!(
            "## Structured Block Preview\n```text\n{block}\n```"
        )));
    } else if let Some(desc) = view.updated_description {
        content.push(ContentBlock::markdown(format!(
            "## Updated Description Preview\n```text\n{desc}\n```"
        )));
    }

    if let Some(comment) = view.comment_content
        && view.lactate_block != Some(comment)
    {
        content.push(ContentBlock::markdown(format!(
            "## Comment Preview\n```text\n{comment}\n```"
        )));
    }

    if let Some(fields) = view.custom_fields
        && !fields.is_empty()
    {
        let rows = fields
            .iter()
            .map(|(k, v)| vec![k.clone(), v.to_string()])
            .collect();
        content.push(ContentBlock::markdown("## Custom Fields Preview"));
        content.push(ContentBlock::table(
            vec!["Field".to_string(), "Value".to_string()],
            rows,
        ));
    }

    let mut next_actions = vec![format!(
        "Apply by re-running `annotate_activity` for activity_id `{}` with `dry_run: false` and a fresh `idempotency_token`.",
        view.activity_id
    )];
    if !view.warnings.is_empty() {
        next_actions.push(
            "Adjust `clock_offset_s` or verify the workout date before applying.".to_string(),
        );
    }

    build_output(content, next_actions, view.aligned_samples)
}

pub(super) fn render_applied(
    view: &AnnotationView<'_>,
    written_targets: &[String],
) -> IntentOutput {
    let mut content = vec![ContentBlock::markdown(format!(
        "# Activity Annotated\n\n\
         **Activity:** {} (`{}`)\n\
         **Date:** {} | **Source:** {}\n\
         **Updated:** {}",
        view.activity_name,
        view.activity_id,
        view.date,
        view.source,
        written_targets.join(", ")
    ))];

    append_samples_and_warnings(
        &mut content,
        "## Recorded Blood Lactate",
        view.aligned_samples,
        view.warnings,
    );

    if let Some(block) = view.lactate_block {
        content.push(ContentBlock::markdown(format!(
            "## Stored Block\n```text\n{block}\n```"
        )));
    }

    let next_actions = vec![format!(
        "Inspect the updated workout with `analyze_training` (`target_type: \"single\"`, `activity_id: \"{}\"`, `analysis_type: \"detailed\"`).",
        view.activity_id
    )];
    build_output(content, next_actions, view.aligned_samples)
}

fn append_samples_and_warnings(
    content: &mut Vec<ContentBlock>,
    heading: &str,
    samples: Option<&[AlignedLactateSample]>,
    warnings: &[String],
) {
    if let Some(samples) = samples {
        content.push(ContentBlock::markdown(heading));
        content.push(build_alignment_table(samples));
    }
    if !warnings.is_empty() {
        let warning_lines = warnings
            .iter()
            .map(|w| format!("- {w}"))
            .collect::<Vec<_>>()
            .join("\n");
        content.push(ContentBlock::markdown(format!(
            "## Alignment Warnings\n{warning_lines}"
        )));
    }
}

fn build_output(
    content: Vec<ContentBlock>,
    next_actions: Vec<String>,
    aligned_samples: Option<&[AlignedLactateSample]>,
) -> IntentOutput {
    IntentOutput::new(content)
        .with_next_actions(next_actions)
        .with_metadata(OutputMetadata {
            total_count: aligned_samples.and_then(|s| u32::try_from(s.len()).ok()),
            ..Default::default()
        })
}

fn build_alignment_table(samples: &[AlignedLactateSample]) -> ContentBlock {
    let headers = vec![
        "#".to_string(),
        "Timing".to_string(),
        "Interval".to_string(),
        "HR".to_string(),
        "Pace / Power".to_string(),
        "Lactate".to_string(),
        "Note".to_string(),
    ];
    let rows: Vec<Vec<String>> = samples
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let interval = match (
                s.interval_index,
                s.interval_label.as_deref(),
                s.post_rep_offset_s,
            ) {
                (Some(idx), Some(label), Some(off)) if off > 0 => {
                    format!("#{idx} {label} (+{off}s)")
                }
                (Some(idx), Some(label), _) => format!("#{idx} {label}"),
                (Some(idx), None, Some(off)) if off > 0 => format!("#{idx} (+{off}s)"),
                (Some(idx), None, _) => format!("#{idx}"),
                _ => "—".to_string(),
            };
            let hr = s
                .hr_bpm
                .map(|v| format!("{v} bpm"))
                .unwrap_or_else(|| "—".to_string());
            let out = s.pace_or_power.clone().unwrap_or_else(|| "—".to_string());
            let note = s.note.clone().unwrap_or_else(|| "—".to_string());
            vec![
                (i + 1).to_string(),
                format_sample_timing(s),
                interval,
                hr,
                out,
                format!("{} mmol/L", format_mmol_l(s.mmol_l)),
                note,
            ]
        })
        .collect();
    ContentBlock::table(headers, rows)
}
