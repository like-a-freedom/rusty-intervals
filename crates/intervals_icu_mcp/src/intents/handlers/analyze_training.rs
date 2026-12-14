use async_trait::async_trait;
use intervals_icu_client::IntervalsClient;
use serde_json::{Value, json};
use std::sync::Arc;

use crate::content::ExecutionContext;
use crate::engines::analysis_fetch::{fetch_activity_streams, fetch_plan_assignment};
use crate::engines::analyze_training::single::{SingleActivityResolution, resolve_single_activity};
use crate::engines::analyze_training::stream_window::StreamWindow;
use crate::engines::analyze_training::{analyze_period_with_context, analyze_single};
use crate::intents::{IdempotencyCache, IntentError, IntentHandler, IntentOutput};

pub struct AnalyzeTrainingHandler;

impl AnalyzeTrainingHandler {
    pub fn new() -> Self {
        Self
    }
}

impl Default for AnalyzeTrainingHandler {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl IntentHandler for AnalyzeTrainingHandler {
    fn name(&self) -> &'static str {
        "analyze_training"
    }

    fn title(&self) -> &'static str {
        "Analyze Training"
    }

    fn annotations(&self) -> crate::intents::ToolAnnotationsSpec {
        crate::intents::ToolAnnotationsSpec::read_only_open_world()
    }

    fn description(&self) -> &'static str {
        "Analyzes training for a single workout or a period: power anchors (eFTP, W', pMax), ESPE, WDRM, \
         decoupling (ISDM), Z2 HR stability, terrain, nutrition, blood lactate readback, calendar events, \
         and Fitness Snapshot (CTL/ATL/TSB/ramp). Period adds TID, NDLI, heat, power-curve deltas, \
         ACWR/monotony/strain, and `include_sessions`.\n\n\
         Not for planning (`plan_training`), readiness (`assess_recovery`), race debrief (`analyze_race`), \
         or activity annotations (`annotate_activity`). Raw endpoints: `discover_raw_data`.\n\n\
         Single: `target_type=\"single\"` + `date` or `activity_id` (`compare_with_plan`, `stream_start_s`/\
         `stream_end_s`). Period: `target_type=\"period\"` + `period_start=\"2025-04-01\"`, \
         `period_end=\"2025-06-30\"` (Do not use start_date/end_date; `include_plan_context`, \
         `library_folder_id`). `analysis_type`: `summary`, `detailed`, `intervals`, `streams`."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "target_type": {
                    "type": "string",
                    "enum": ["single", "period"],
                    "description": "Analysis type: single workout or period"
                },
                "date": {
                    "type": "string",
                    "description": "Workout date (YYYY-MM-DD, 'today', 'tomorrow', or 'yesterday') for single analysis"
                },
                "activity_id": {
                    "type": "string",
                    "minLength": 1,
                    "pattern": "^[A-Za-z0-9._~-]+$",
                    "not": {"enum": [".", ".."]},
                    "description": "Exact recorded activity ID returned by analysis. Use instead of date for a single workout or stream window."
                },
                "compare_with_plan": {
                    "type": "boolean",
                    "default": false,
                    "description": "Compare the recorded workout with its calendar event. Available in single detailed and intervals modes."
                },
                "planned_event_id": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 2147483647,
                    "description": "Explicit calendar event confirmed by the athlete. Use with compare_with_plan for a workout on the same local day."
                },
                "period_start": {
                    "type": "string",
                    "description": "Period start (YYYY-MM-DD, 'today', 'tomorrow', or 'yesterday') for period analysis and calendar-event context"
                },
                "period_end": {
                    "type": "string",
                    "description": "Period end (YYYY-MM-DD, 'today', 'tomorrow', or 'yesterday') for period analysis and calendar-event context"
                },
                "include_plan_context": {
                    "type": "boolean",
                    "description": "Current assignment, not a dated workout. Only for period analysis. Returns assigned, not_assigned (confirmed), or unavailable (unknown)."
                },
                "library_folder_id": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 2147483647,
                    "description": "Preview one library folder in period analysis. Available can mean empty. Unavailable means contents could not be verified."
                },
                "description_contains": {
                    "type": "string",
                    "description": "Filter activities by name/description (case-insensitive substring match). Works with target_type: single only. Examples: 'long run', 'tempo', 'intervals', 'threshold'"
                },
                "analysis_type": {
                    "type": "string",
                    "enum": ["summary", "detailed", "intervals", "streams"],
                    "default": "summary",
                    "description": "Analysis depth for single workouts: summary (basic metrics), detailed (+execution, quality findings, recorded strength and submaximal test evidence if present), intervals (+structured interval breakdown with HR/power/pace per rep), streams (+raw stream min/max/points insights). For period analysis: always returns trend, load management, NDLI. Add streams for daily load series or intervals for interval session listing."
                },
                "stream_start_s": {
                    "type": "number",
                    "minimum": 0,
                    "description": "Inclusive start in elapsed seconds from activity start. Only for single streams analysis, with stream_end_s."
                },
                "stream_end_s": {
                    "type": "number",
                    "exclusiveMinimum": 0,
                    "description": "Exclusive end in elapsed seconds from activity start. Must be greater than stream_start_s. Returns up to 200 aligned rows."
                },
                "include_best_efforts": {
                    "type": "boolean",
                    "default": false,
                    "description": "Include best efforts comparison"
                },
                "include_histograms": {
                    "type": "boolean",
                    "default": false,
                    "description": "Include power/HR/pace histograms. Only valid when target_type is 'single'."
                },
                "include_sessions": {
                    "type": "boolean",
                    "description": "Include a compact table of activities in the period (date, id, name, type, duration, distance, load, avg HR). Capped at 60 rows; defaults to true when analysis_type is 'detailed', false for 'summary'."
                },
                "metrics": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Requested metrics: time, distance, vertical, tss, pace, hr, etvs. ETVS is returned in weighted minutes with model and coverage context in the analysis body. Unavailable exact metrics are marked unavailable instead of being silently ignored."
                }
            },
            "required": ["target_type"],
            "allOf": [
                {
                    "if": {
                        "properties": {
                            "target_type": { "const": "single" }
                        }
                    },
                    "then": {
                        "properties": {"include_plan_context": false, "library_folder_id": false},
                        "oneOf": [
                            { "required": ["date"], "properties": {"activity_id": false} },
                            { "required": ["activity_id"], "properties": {"date": false, "description_contains": false} }
                        ]
                    },
                    "else": {
                        "required": ["period_start", "period_end"]
                    }
                },
                {
                    "if": {
                        "properties": {
                            "target_type": { "const": "period" }
                        }
                    },
                    "then": {
                        "properties": {
                            "include_histograms": { "const": false },
                            "description_contains": false,
                            "activity_id": false,
                            "compare_with_plan": { "const": false }
                        }
                    }
                },
                {
                    "if": { "anyOf": [
                        { "required": ["stream_start_s"] },
                        { "required": ["stream_end_s"] }
                    ] },
                    "then": {
                        "required": ["stream_start_s", "stream_end_s", "analysis_type"],
                        "properties": {
                            "target_type": { "const": "single" },
                            "analysis_type": { "const": "streams" }
                        }
                    }
                },
                {
                    "if": { "required": ["compare_with_plan"], "properties": {"compare_with_plan": {"const": true}} },
                    "then": { "required": ["analysis_type"], "properties": {
                        "target_type": { "const": "single" },
                        "analysis_type": { "enum": ["detailed", "intervals"] }
                    } }
                },
                {
                    "if": { "required": ["planned_event_id"] },
                    "then": { "required": ["compare_with_plan"], "properties": {"compare_with_plan": {"const": true}} }
                }
            ]
        })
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
        let target_type = input
            .get("target_type")
            .and_then(Value::as_str)
            .ok_or_else(|| IntentError::validation("Missing required field: target_type"))?;
        let include_plan_context = match input.get("include_plan_context") {
            None => false,
            Some(Value::Bool(include)) if target_type == "period" => *include,
            _ => {
                return Err(IntentError::validation(
                    "Use include_plan_context as a boolean only for period analysis.",
                ));
            }
        };
        let folder_id = input
            .get("library_folder_id")
            .map(|value| {
                value
                    .as_i64()
                    .and_then(|id| i32::try_from(id).ok())
                    .filter(|&id| id > 0 && target_type == "period")
                    .ok_or_else(|| {
                        IntentError::validation(
                            "Use a positive library_folder_id only for period analysis.",
                        )
                    })
            })
            .transpose()?;

        if target_type != "single" && input.get("activity_id").is_some() {
            return Err(IntentError::validation(
                "Use activity_id only for a single workout.",
            ));
        }
        if let Some(compare) = input.get("compare_with_plan") {
            match compare.as_bool() {
                Some(false) => {}
                Some(true)
                    if target_type == "single"
                        && matches!(
                            input.get("analysis_type").and_then(Value::as_str),
                            Some("detailed" | "intervals")
                        ) => {}
                _ => {
                    return Err(IntentError::validation(
                        "Use compare_with_plan true only for single detailed or intervals analysis.",
                    ));
                }
            }
        }

        if let Some(id) = input.get("planned_event_id")
            && (input.get("compare_with_plan").and_then(Value::as_bool) != Some(true)
                || !id
                    .as_i64()
                    .is_some_and(|id| (1..=i64::from(i32::MAX)).contains(&id)))
        {
            return Err(IntentError::validation(
                "Use a positive calendar event ID with compare_with_plan true.",
            ));
        }

        if let Some(window) = stream_window_from_input(&input, target_type)? {
            return match resolve_single_activity(&input, client.as_ref()).await? {
                SingleActivityResolution::Selected {
                    activity,
                    target_date,
                    ..
                } => {
                    let streams = fetch_activity_streams(client.as_ref(), &activity.id).await;
                    let result = window.inspect(streams.as_ref().ok());
                    Ok(super::render::stream_window::render(
                        &activity,
                        target_date,
                        window,
                        result,
                    ))
                }
                SingleActivityResolution::Unresolved(report) => {
                    Ok(super::render::analyze_report(*report))
                }
            };
        }

        match target_type {
            "single" => analyze_single(&input, client.as_ref())
                .await
                .map(super::render::analyze_report),
            "period" => {
                let report = analyze_period_with_context(&input, client.as_ref(), ctx).await?;
                let mut output = super::render::analyze_report(report);
                let (assignment, folder) = tokio::join!(
                    async {
                        if include_plan_context {
                            Some(fetch_plan_assignment(client.as_ref()).await)
                        } else {
                            None
                        }
                    },
                    async {
                        if let Some(id) = folder_id {
                            Some((id, client.get_folder_workout_listing(id).await.ok()))
                        } else {
                            None
                        }
                    },
                );
                if let Some(assignment) = assignment {
                    super::render::plan_context::append_assignment(&mut output, &assignment);
                }
                if let Some((id, listing)) = folder {
                    super::render::plan_context::append_folder(&mut output, id, listing.as_ref());
                }
                Ok(output)
            }
            _ => Err(IntentError::validation(format!(
                "Invalid target_type: {}. Must be 'single' or 'period'",
                target_type
            ))),
        }
    }

    fn requires_idempotency_token(&self) -> bool {
        false
    }
}

fn stream_window_from_input(
    input: &Value,
    target_type: &str,
) -> Result<Option<StreamWindow>, IntentError> {
    let start = input.get("stream_start_s");
    let end = input.get("stream_end_s");
    if start.is_none() && end.is_none() {
        return Ok(None);
    }
    if target_type != "single"
        || input.get("analysis_type").and_then(Value::as_str) != Some("streams")
    {
        return Err(IntentError::validation(
            "Use stream_start_s and stream_end_s only with target_type 'single' and analysis_type 'streams', or omit both window bounds.",
        ));
    }
    let bound = |value: Option<&Value>, name: &str| {
        value
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite() && *value >= 0.0)
                .ok_or_else(|| {
                    IntentError::validation(format!(
                        "Set {name} to nonnegative elapsed seconds from activity start. Supply both stream_start_s and stream_end_s."
                    ))
                })
    };
    let start_s = bound(start, "stream_start_s")?;
    let end_s = bound(end, "stream_end_s")?;
    if end_s <= start_s {
        return Err(IntentError::validation(
            "Set stream_end_s (exclusive) greater than stream_start_s (inclusive).",
        ));
    }
    Ok(Some(StreamWindow { start_s, end_s }))
}

#[cfg(test)]
#[path = "analyze_training/tests.rs"]
mod tests;
