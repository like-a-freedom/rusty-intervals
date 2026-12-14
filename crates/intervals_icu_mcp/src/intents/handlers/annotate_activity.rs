//! Annotate Activity Intent Handler.
//!
//! Records structured capillary blood lactate measurements, workout notes, and
//! optional custom activity fields onto a completed Intervals.icu activity
//! (without requiring Intervals.icu Supporter). Supports deterministic timeline
//! and interval alignment, `dry_run` preview, Strava preflight checks, and
//! `OperationJournal` idempotency protection.

use async_trait::async_trait;
use intervals_icu_client::IntervalsClient;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::sync::Arc;

use crate::content::ExecutionContext;
use crate::content::date::parse_date;
use crate::domains::lactate::{
    AlignedLactateSample, LactateSampleInput, MAX_CLOCK_OFFSET_SECS, MAX_LACTATE_SAMPLES,
    align_lactate_samples, build_timeline_context, format_lactate_block, format_sample_timing,
    merge_lactate_blocks, parse_sample_timestamp, sanitize_device, upsert_lactate_block,
    validate_lactate_mmol,
};
use crate::engines::analysis_fetch::fetch_activity_streams;
use crate::engines::analyze_training::AnalyzeReport;
use crate::engines::analyze_training::single::{SingleActivityResolution, resolve_single_activity};
use crate::intents::handlers::render::presentation::{
    single_multiple_activities_blocks, single_no_activities_blocks,
};
use crate::intents::{
    ContentBlock, IdempotencyCache, IntentError, IntentHandler, IntentOutput, OutputMetadata,
};

/// Protected Intervals.icu core activity fields that must never be overwritten via `custom_fields`.
const PROTECTED_ACTIVITY_FIELDS: &[&str] = &[
    "id",
    "icu_athlete_id",
    "source",
    "strava_id",
    "external_id",
    "start_date",
    "start_date_local",
    "type",
    "description",
    "elapsed_time",
    "moving_time",
    "icu_recording_time",
    "distance",
    "icu_distance",
    "icu_training_load",
    "icu_intervals",
    "icu_groups",
    "stream_types",
    "created",
    "analyzed",
];

/// Maximum character length for a general workout note passed to `annotate_activity`.
const MAX_GENERAL_NOTE_CHARS: usize = 2000;

/// Target surface on the recorded Intervals.icu activity.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum AnnotationTarget {
    #[default]
    Description,
    Comment,
    Both,
}

impl AnnotationTarget {
    const fn writes_activity(self) -> bool {
        matches!(self, Self::Description | Self::Both)
    }

    const fn writes_comment(self) -> bool {
        matches!(self, Self::Comment | Self::Both)
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Description => "description",
            Self::Comment => "comment",
            Self::Both => "both",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
struct LactateSampleDto {
    /// mmol/L (0.1..=30.0).
    #[schemars(range(min = 0.1, max = 30.0))]
    mmol_l: f64,
    /// Local time (ISO, MM/DD/YYYY HH:MM, or HH:MM).
    #[serde(skip_serializing_if = "Option::is_none")]
    timestamp: Option<String>,
    /// Elapsed seconds from start.
    #[serde(skip_serializing_if = "Option::is_none")]
    elapsed_s: Option<i64>,
    /// 1-based interval index.
    #[schemars(range(min = 1))]
    #[serde(skip_serializing_if = "Option::is_none")]
    interval_index: Option<usize>,
    /// Sample note.
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
struct AnnotateActivityInput {
    /// Activity ID (or use `date`).
    #[serde(skip_serializing_if = "Option::is_none")]
    activity_id: Option<String>,
    /// Local date (YYYY-MM-DD).
    #[serde(skip_serializing_if = "Option::is_none")]
    date: Option<String>,
    /// Filter with `date`.
    #[serde(skip_serializing_if = "Option::is_none")]
    description_contains: Option<String>,
    /// Blood lactate samples (1..=50).
    #[serde(skip_serializing_if = "Option::is_none")]
    lactate_samples: Option<Vec<LactateSampleDto>>,
    /// Clock offset (s) for `timestamp`.
    #[serde(default)]
    #[schemars(range(min = -43200, max = 43200))]
    clock_offset_s: i64,
    /// Meter/device ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    device: Option<String>,
    /// Workout note.
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    /// Target: description, comment, or both.
    #[serde(default)]
    target: AnnotationTarget,
    /// Merge with existing lactate block.
    #[serde(default)]
    merge_existing: bool,
    /// Custom activity fields (scalars).
    #[serde(skip_serializing_if = "Option::is_none")]
    custom_fields: Option<Map<String, Value>>,
    /// Preview only.
    #[serde(default)]
    dry_run: bool,
    /// Idempotency token.
    #[serde(default)]
    #[schemars(required)]
    idempotency_token: String,
}

/// Curated intent handler for annotating completed Intervals.icu activities.
pub struct AnnotateActivityHandler;

impl AnnotateActivityHandler {
    pub fn new() -> Self {
        Self
    }

    pub(crate) fn validate_before_write(input: &Value) -> Result<(), IntentError> {
        let parsed = decode_and_validate_input(input)?;
        let _ = parsed;
        Ok(())
    }
}

impl Default for AnnotateActivityHandler {
    fn default() -> Self {
        Self::new()
    }
}

fn decode_and_validate_input(input: &Value) -> Result<AnnotateActivityInput, IntentError> {
    let normalized = crate::intents::schema::decode_input::<AnnotateActivityInput>(input.clone())
        .map_err(|error| {
        IntentError::validation(format!("Invalid annotate_activity input: {error}"))
    })?;
    let parsed: AnnotateActivityInput = serde_json::from_value(normalized).map_err(|error| {
        IntentError::validation(format!("Invalid annotate_activity input: {error}"))
    })?;

    // Target resolution validation: activity_id alone OR date (+ optional description_contains).
    match (parsed.activity_id.as_deref(), parsed.date.as_deref()) {
        (Some(id), None) => {
            if parsed.description_contains.is_some() {
                return Err(IntentError::validation(
                    "Use activity_id alone, or date with an optional description_contains filter.",
                ));
            }
            if id.trim().is_empty()
                || intervals_icu_client::utils::validate_single_activity_id(id).is_err()
            {
                return Err(IntentError::validation(
                    "Supply one recorded activity ID from this athlete's activity list.",
                ));
            }
        }
        (None, Some(date)) => {
            parse_date(date, "date")?;
        }
        (Some(_), Some(_)) => {
            return Err(IntentError::validation(
                "Use activity_id alone, or date with an optional description_contains filter.",
            ));
        }
        (None, None) => {
            return Err(IntentError::validation(
                "Provide either activity_id or date to identify the recorded activity.",
            ));
        }
    }

    let has_lactate = parsed
        .lactate_samples
        .as_ref()
        .is_some_and(|samples| !samples.is_empty());
    let has_note = parsed
        .note
        .as_deref()
        .is_some_and(|note| !note.trim().is_empty());
    let has_custom = parsed
        .custom_fields
        .as_ref()
        .is_some_and(|fields| !fields.is_empty());

    if !has_lactate && !has_note && !has_custom {
        return Err(IntentError::validation(
            "Provide at least one of: lactate_samples, note, or custom_fields.",
        ));
    }

    if let Some(note) = parsed.note.as_deref()
        && note.chars().count() > MAX_GENERAL_NOTE_CHARS
    {
        return Err(IntentError::validation(format!(
            "note exceeds maximum length of {MAX_GENERAL_NOTE_CHARS} characters."
        )));
    }

    if parsed.clock_offset_s.abs() > MAX_CLOCK_OFFSET_SECS {
        return Err(IntentError::validation(format!(
            "clock_offset_s must be within ±{MAX_CLOCK_OFFSET_SECS} seconds."
        )));
    }

    if let Some(samples) = parsed.lactate_samples.as_ref() {
        if samples.is_empty() {
            return Err(IntentError::validation(
                "lactate_samples must not be empty when provided.",
            ));
        }
        if samples.len() > MAX_LACTATE_SAMPLES {
            return Err(IntentError::validation(format!(
                "Too many lactate_samples ({}). Maximum per call is {MAX_LACTATE_SAMPLES}.",
                samples.len()
            )));
        }
        let dummy_date = chrono::NaiveDate::from_ymd_opt(2026, 1, 1);
        for (idx, sample) in samples.iter().enumerate() {
            validate_lactate_mmol(sample.mmol_l)
                .map_err(|msg| IntentError::validation(format!("lactate_samples[{idx}]: {msg}")))?;
            if let Some(iv) = sample.interval_index
                && iv == 0
            {
                return Err(IntentError::validation(format!(
                    "lactate_samples[{idx}].interval_index must be 1-based (>= 1)."
                )));
            }
            if let Some(ts) = sample.timestamp.as_deref() {
                parse_sample_timestamp(ts, dummy_date).map_err(|msg| {
                    IntentError::validation(format!("lactate_samples[{idx}]: {msg}"))
                })?;
            }
        }
    }

    if let Some(fields) = parsed.custom_fields.as_ref() {
        if !parsed.target.writes_activity() && !fields.is_empty() {
            return Err(IntentError::validation(
                "custom_fields require target 'description' or 'both' (comments cannot set custom activity fields).",
            ));
        }
        validate_custom_fields(fields)?;
    }

    Ok(parsed)
}

fn validate_custom_fields(fields: &Map<String, Value>) -> Result<(), IntentError> {
    for (key, value) in fields {
        let trimmed = key.trim();
        if trimmed.is_empty()
            || !trimmed
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(IntentError::validation(format!(
                "Invalid custom_fields key '{key}'. Use ASCII letters, digits, or underscores."
            )));
        }
        if PROTECTED_ACTIVITY_FIELDS
            .iter()
            .any(|protected| protected.eq_ignore_ascii_case(trimmed))
        {
            return Err(IntentError::validation(format!(
                "custom_fields cannot overwrite protected core activity field '{key}'."
            )));
        }
        if value.is_object() || value.is_array() {
            return Err(IntentError::validation(format!(
                "custom_fields['{key}'] must be a scalar value (number, string, boolean, or null)."
            )));
        }
    }
    Ok(())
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
                format!("{:.1} mmol/L", s.mmol_l),
                note,
            ]
        })
        .collect();
    ContentBlock::table(headers, rows)
}

#[async_trait]
impl IntentHandler for AnnotateActivityHandler {
    fn name(&self) -> &'static str {
        "annotate_activity"
    }

    fn title(&self) -> &'static str {
        "Annotate Recorded Activity"
    }

    fn annotations(&self) -> crate::intents::ToolAnnotationsSpec {
        crate::intents::ToolAnnotationsSpec::destructive_open_world()
    }

    fn description(&self) -> &'static str {
        "Annotates a completed activity with blood lactate (mmol/L), notes, or scalar custom fields \
         (not planned calendar events: use `modify_training`). Aligns timestamps to intervals/streams \
         (mapping draws <=90s after a work rep back to that rep) and upserts `[Blood Lactate]` in \
         `description` (default, free, readable by all agents) and/or comments. Preview with `dry_run: true`; \
         requires `idempotency_token`. Strava activities are read-only."
    }

    fn input_schema(&self) -> Value {
        crate::intents::schema::journaled_input_schema::<AnnotateActivityInput>()
    }

    async fn execute(
        &self,
        input: Value,
        client: Arc<dyn IntervalsClient>,
        cache: Option<&IdempotencyCache>,
    ) -> Result<IntentOutput, IntentError> {
        self.execute_with_context(input, client, cache, &ExecutionContext::noop())
            .await
    }

    async fn execute_with_context(
        &self,
        input: Value,
        client: Arc<dyn IntervalsClient>,
        _cache: Option<&IdempotencyCache>,
        ctx: &ExecutionContext,
    ) -> Result<IntentOutput, IntentError> {
        let parsed = decode_and_validate_input(&input)?;

        let resolve_input = match (parsed.activity_id.as_deref(), parsed.date.as_deref()) {
            (Some(id), _) => json!({ "activity_id": id }),
            (None, Some(date)) => {
                let mut map = Map::new();
                map.insert("date".to_string(), Value::String(date.to_string()));
                if let Some(filter) = parsed.description_contains.as_deref() {
                    map.insert(
                        "description_contains".to_string(),
                        Value::String(filter.to_string()),
                    );
                }
                Value::Object(map)
            }
            (None, None) => unreachable!("validated above"),
        };

        let (date, activity, prefetched_detail) =
            match resolve_single_activity(&resolve_input, client.as_ref()).await? {
                SingleActivityResolution::Selected {
                    date,
                    activity,
                    prefetched_detail,
                    ..
                } => (date, activity, prefetched_detail),
                SingleActivityResolution::Unresolved(report) => {
                    return Ok(render_unresolved_activity(*report));
                }
            };

        if ctx.is_cancelled() {
            return Err(IntentError::cancelled(
                "annotate_activity cancelled before fetching activity detail",
            ));
        }

        let workout_detail = match prefetched_detail {
            Some(detail) => detail,
            None => client
                .get_activity_details(&activity.id)
                .await
                .map_err(|e| IntentError::api(format!("Failed to fetch activity details: {e}")))?,
        };

        let source = workout_detail
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("UNKNOWN");
        if source.eq_ignore_ascii_case("STRAVA") {
            return Err(IntentError::validation(format!(
                "Activity '{}' ({date}) comes from STRAVA, which Intervals.icu marks read-only via the API. \
                 Sync workouts directly from Suunto/Garmin/Coros/Wahoo or upload the FIT file to annotate them.",
                activity.id
            )));
        }

        let existing_description = workout_detail.get("description").and_then(Value::as_str);

        let aligned_samples = if let Some(raw_samples) = parsed.lactate_samples.as_ref() {
            let intervals_payload = client.get_activity_intervals(&activity.id).await.ok();
            let streams_payload = fetch_activity_streams(client.as_ref(), &activity.id)
                .await
                .ok();
            let timeline_ctx =
                build_timeline_context(Some(&workout_detail), intervals_payload.as_ref());

            let domain_inputs: Vec<LactateSampleInput> = raw_samples
                .iter()
                .map(|s| LactateSampleInput {
                    mmol_l: s.mmol_l,
                    timestamp: s.timestamp.clone(),
                    elapsed_s: s.elapsed_s,
                    interval_index: s.interval_index,
                    note: s.note.clone(),
                })
                .collect();

            let aligned = align_lactate_samples(
                &domain_inputs,
                &timeline_ctx,
                streams_payload.as_ref(),
                parsed.clock_offset_s,
            )
            .map_err(IntentError::validation)?;
            Some(aligned)
        } else {
            None
        };

        let raw_lactate_block = aligned_samples
            .as_deref()
            .map(|samples| format_lactate_block(parsed.device.as_deref(), samples));

        let final_lactate_block = raw_lactate_block.as_deref().map(|block| {
            if parsed.merge_existing {
                merge_lactate_blocks(existing_description, block)
            } else {
                block.to_string()
            }
        });

        let updated_description = if parsed.target.writes_activity()
            && (final_lactate_block.is_some() || parsed.note.is_some())
        {
            Some(upsert_lactate_block(
                existing_description,
                final_lactate_block.as_deref(),
                parsed.note.as_deref(),
            ))
        } else {
            None
        };

        let comment_content = if parsed.target.writes_comment() {
            let mut parts = Vec::new();
            if let Some(note) = parsed
                .note
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                parts.push(note.to_string());
            }
            if let Some(block) = raw_lactate_block.as_deref() {
                parts.push(block.to_string());
            }
            (!parts.is_empty()).then(|| parts.join("\n\n"))
        } else {
            None
        };

        let mut activity_update_payload = Map::new();
        if let Some(desc) = updated_description.as_ref() {
            activity_update_payload.insert("description".to_string(), Value::String(desc.clone()));
        }
        if let Some(custom) = parsed.custom_fields.as_ref() {
            for (k, v) in custom {
                activity_update_payload.insert(k.clone(), v.clone());
            }
        }

        let activity_name = activity
            .name
            .as_deref()
            .or_else(|| workout_detail.get("name").and_then(Value::as_str))
            .unwrap_or("Activity");

        let warnings: Vec<String> = aligned_samples
            .as_deref()
            .into_iter()
            .flatten()
            .flat_map(|s| s.warnings.iter().cloned())
            .collect();

        if parsed.dry_run {
            return Ok(render_preview(
                activity_name,
                &activity.id,
                &date,
                source,
                parsed.target,
                parsed.device.as_deref(),
                aligned_samples.as_deref(),
                final_lactate_block.as_deref(),
                updated_description.as_deref(),
                parsed.custom_fields.as_ref(),
                &warnings,
            ));
        }

        // Apply mutations.
        let mut written_targets = Vec::new();
        if !activity_update_payload.is_empty() {
            client
                .update_activity(&activity.id, &Value::Object(activity_update_payload))
                .await
                .map_err(|e| IntentError::api(format!("Failed to update activity: {e}")))?;
            if updated_description.is_some() {
                written_targets.push("activity description".to_string());
            }
            if let Some(custom) = parsed.custom_fields.as_ref()
                && !custom.is_empty()
            {
                written_targets.push(format!("{} custom field(s)", custom.len()));
            }
        }
        if let Some(comment) = comment_content.as_deref() {
            client
                .send_activity_message(&activity.id, comment)
                .await
                .map_err(|e| IntentError::api(format!("Failed to post activity comment: {e}")))?;
            written_targets.push("activity comment".to_string());
        }

        Ok(render_applied(
            activity_name,
            &activity.id,
            &date,
            source,
            &written_targets,
            aligned_samples.as_deref(),
            final_lactate_block.as_deref(),
            &warnings,
        ))
    }

    fn requires_idempotency_token(&self) -> bool {
        true
    }

    fn is_preview(&self, input: &Value) -> bool {
        input.get("dry_run").and_then(Value::as_bool) == Some(true)
    }

    fn validate_before_write(&self, input: &Value) -> Result<(), IntentError> {
        Self::validate_before_write(input)
    }
}

fn render_unresolved_activity(report: AnalyzeReport) -> IntentOutput {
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

#[allow(clippy::too_many_arguments)]
fn render_preview(
    activity_name: &str,
    activity_id: &str,
    date: &str,
    source: &str,
    target: AnnotationTarget,
    device: Option<&str>,
    aligned_samples: Option<&[AlignedLactateSample]>,
    lactate_block: Option<&str>,
    updated_description: Option<&str>,
    custom_fields: Option<&Map<String, Value>>,
    warnings: &[String],
) -> IntentOutput {
    let mut content = vec![ContentBlock::markdown(format!(
        "# Activity Annotation Preview (dry_run)\n\n\
             **Activity:** {activity_name} (`{activity_id}`)\n\
             **Date:** {date} | **Source:** {source} | **Target:** `{}`",
        target.as_str()
    ))];

    if let Some(dev) = sanitize_device(device) {
        content.push(ContentBlock::markdown(format!("**Device:** {dev}")));
    }

    if let Some(samples) = aligned_samples {
        content.push(ContentBlock::markdown("## Blood Lactate Alignment Preview"));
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

    if let Some(block) = lactate_block {
        content.push(ContentBlock::markdown(format!(
            "## Structured Block Preview\n```text\n{block}\n```"
        )));
    } else if let Some(desc) = updated_description {
        content.push(ContentBlock::markdown(format!(
            "## Updated Description Preview\n```text\n{desc}\n```"
        )));
    }

    if let Some(fields) = custom_fields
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
        "Apply by re-running `annotate_activity` for activity_id `{activity_id}` with `dry_run: false` and a fresh `idempotency_token`."
    )];
    if !warnings.is_empty() {
        next_actions.push(
            "Adjust `clock_offset_s` or verify the workout date before applying.".to_string(),
        );
    }

    IntentOutput::new(content)
        .with_next_actions(next_actions)
        .with_metadata(OutputMetadata {
            total_count: aligned_samples.and_then(|s| u32::try_from(s.len()).ok()),
            ..Default::default()
        })
}

#[allow(clippy::too_many_arguments)]
fn render_applied(
    activity_name: &str,
    activity_id: &str,
    date: &str,
    source: &str,
    written_targets: &[String],
    aligned_samples: Option<&[AlignedLactateSample]>,
    lactate_block: Option<&str>,
    warnings: &[String],
) -> IntentOutput {
    let mut content = vec![ContentBlock::markdown(format!(
        "# Activity Annotated\n\n\
         **Activity:** {activity_name} (`{activity_id}`)\n\
         **Date:** {date} | **Source:** {source}\n\
         **Updated:** {}",
        written_targets.join(", ")
    ))];

    if let Some(samples) = aligned_samples {
        content.push(ContentBlock::markdown("## Recorded Blood Lactate"));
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

    if let Some(block) = lactate_block {
        content.push(ContentBlock::markdown(format!(
            "## Stored Block\n```text\n{block}\n```"
        )));
    }

    IntentOutput::new(content)
        .with_next_actions(vec![format!(
            "Inspect the updated workout with `analyze_training` (`target_type: \"single\"`, `activity_id: \"{activity_id}\"`, `analysis_type: \"detailed\"`)."
        )])
        .with_metadata(OutputMetadata {
            total_count: aligned_samples.and_then(|s| u32::try_from(s.len()).ok()),
            ..Default::default()
        })
}

#[cfg(test)]
#[path = "annotate_activity/tests.rs"]
mod tests;
