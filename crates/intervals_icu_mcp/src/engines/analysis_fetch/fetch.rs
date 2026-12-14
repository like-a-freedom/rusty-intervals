use std::collections::HashSet;

use chrono::NaiveDate;
use intervals_icu_client::{ActivitySummary, Event, IntervalsClient};
use serde_json::Value;

use super::decode::{
    normalize_intervals_payload, normalize_streams_payload, normalize_upcoming_events_payload,
    upcoming_rate_limit_warning, value_is_empty,
};
use super::load::{activity_lookback_days, required_activity_window};
use super::{
    ACTIVITY_MESSAGES_UNAVAILABLE_WARNING, FetchedAnalysisData, PeriodFetchRequest,
    RaceFetchRequest, RecoveryFetchRequest, SingleWorkoutFetchRequest, SourceFetchState,
};
use crate::content::ExecutionContext;
use crate::engines::dedupe::dedupe_and_sort_events;
use crate::engines::fetch_error::FetchError;
use crate::engines::shared::parse_activity_date;

pub async fn fetch_calendar_events_between(
    client: &dyn IntervalsClient,
    start_date: &NaiveDate,
    end_date: &NaiveDate,
    limit: u32,
) -> Result<Vec<Event>, FetchError> {
    let today = chrono::Utc::now().date_naive();
    let mut events = Vec::new();

    if *start_date <= today {
        let days_back = (today - *start_date).num_days() as i32;
        let mut historical = client
            .get_events(Some(days_back), Some(limit))
            .await
            .map_err(|e| FetchError::from_intervals("Failed to fetch events", &e))?;
        events.append(&mut historical);
    }

    if *end_date >= today {
        let days_ahead = (*end_date - today).num_days().max(0) as u32;
        let upcoming = client
            .get_upcoming_workouts(Some(days_ahead), Some(limit), None)
            .await
            .map_err(|e| FetchError::from_intervals("Failed to fetch upcoming events", &e))?;

        let normalized_upcoming = normalize_upcoming_events_payload(upcoming);
        let mut parsed: Vec<Event> = serde_json::from_value(normalized_upcoming).map_err(|e| {
            FetchError::ClientError(format!("Failed to decode upcoming events: {}", e))
        })?;
        events.append(&mut parsed);
    }

    Ok(dedupe_and_sort_events(events))
}

pub(crate) fn parse_planned_workout(
    event: &Value,
    known_activity_ids: &HashSet<String>,
) -> Option<(ActivitySummary, Value)> {
    let object = event.as_object()?;

    if object
        .get("paired_activity_id")
        .and_then(Value::as_str)
        .is_some_and(|activity_id| known_activity_ids.contains(activity_id))
    {
        return None;
    }

    let event_id = object.get("id").and_then(|value| {
        value
            .as_i64()
            .map(|id| id.to_string())
            .or_else(|| value.as_str().map(str::to_owned))
    })?;
    let start_date_local = object.get("start_date_local").and_then(Value::as_str)?;
    let name = object
        .get("description")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| object.get("name").and_then(Value::as_str))
        .map(str::to_owned)
        .or_else(|| Some("Planned workout".to_string()));

    Some((
        ActivitySummary {
            id: format!("event:{event_id}"),
            name,
            start_date_local: start_date_local.to_string(),
            ..Default::default()
        },
        event.clone(),
    ))
}

pub async fn fetch_period_data(
    client: &dyn IntervalsClient,
    request: &PeriodFetchRequest,
) -> Result<FetchedAnalysisData, FetchError> {
    fetch_period_data_with_context(client, request, &ExecutionContext::noop()).await
}

pub async fn fetch_period_data_with_context(
    client: &dyn IntervalsClient,
    request: &PeriodFetchRequest,
    ctx: &ExecutionContext,
) -> Result<FetchedAnalysisData, FetchError> {
    if ctx.is_cancelled() {
        return Err(FetchError::Cancelled(
            "period fetch cancelled before start".to_string(),
        ));
    }
    let (required_start, required_end) = required_activity_window(request);
    let today = chrono::Utc::now().date_naive();
    let days_back = activity_lookback_days(required_start, today)?;
    ctx.report_progress(0.0, None, Some("Fetching activities for period"))
        .await;
    let mut activities = client
        .get_recent_activities(None, Some(days_back))
        .await
        .map_err(|error| FetchError::from_intervals("Failed to fetch activities", &error))?;
    if ctx.is_cancelled() {
        return Err(FetchError::Cancelled(
            "period fetch cancelled after listing activities".to_string(),
        ));
    }

    activities.retain(|activity| {
        parse_activity_date(&activity.start_date_local)
            .is_some_and(|date| date >= required_start && date <= required_end)
    });

    let known_activity_ids = activities
        .iter()
        .map(|activity| activity.id.clone())
        .collect::<HashSet<_>>();

    let mut fetched = FetchedAnalysisData {
        activities,
        ..Default::default()
    };

    let today = chrono::Utc::now().date_naive();
    let mut calendar_events = Vec::new();
    let mut upcoming_workouts_payload: Option<Value> = None;

    if request.window.start_date <= today {
        let days_back = (today - request.window.start_date).num_days() as i32;
        let mut historical = client
            .get_events(Some(days_back), Some(500))
            .await
            .map_err(|e| FetchError::from_intervals("Failed to fetch events", &e))?;
        calendar_events.append(&mut historical);
    }

    if request.window.end_date >= today {
        let days_ahead = (request.window.end_date - today).num_days().max(0) as u32;
        match client
            .get_upcoming_workouts(Some(days_ahead), Some(500), None)
            .await
        {
            Ok(upcoming) => {
                let normalized_upcoming = normalize_upcoming_events_payload(upcoming.clone());
                let mut parsed: Vec<Event> =
                    serde_json::from_value(normalized_upcoming).map_err(|e| {
                        FetchError::ClientError(format!("Failed to decode upcoming events: {}", e))
                    })?;
                calendar_events.append(&mut parsed);
                upcoming_workouts_payload = Some(upcoming);
            }
            Err(e) if e.is_rate_limited() => {
                fetched.fetch_warnings.push(upcoming_rate_limit_warning());
            }
            Err(e) => {
                return Err(FetchError::from_intervals(
                    "Failed to fetch upcoming events",
                    &e,
                ));
            }
        }
    }

    fetched.calendar_events = dedupe_and_sort_events(calendar_events);

    if request.include_activity_details {
        let requested_detail_count = fetched.activities.len();
        let total = Some(requested_detail_count as f64);
        let mut failed_detail_count = 0usize;
        let mut rate_limited_short_circuit = false;
        for (idx, activity) in fetched.activities.iter().enumerate() {
            if ctx.is_cancelled() {
                return Err(FetchError::Cancelled(format!(
                    "period fetch cancelled after {idx} of {requested_detail_count} activity details"
                )));
            }
            match client.get_activity_details(&activity.id).await {
                Ok(details) => {
                    fetched
                        .activity_details
                        .insert(activity.id.clone(), details);
                }
                Err(error) if error.is_rate_limited() => {
                    failed_detail_count += requested_detail_count - idx;
                    rate_limited_short_circuit = true;
                    tracing::warn!(
                        fetched_count = idx,
                        total_count = requested_detail_count,
                        "short-circuiting remaining period activity detail fetches after upstream 429"
                    );
                    ctx.report_progress(
                        requested_detail_count as f64,
                        total,
                        Some("Stopped activity detail fetch early due to upstream rate limiting"),
                    )
                    .await;
                    break;
                }
                Err(_) => failed_detail_count += 1,
            }
            ctx.report_progress(
                (idx + 1) as f64,
                total,
                Some(&format!(
                    "Fetched {}/{} activity details",
                    idx + 1,
                    requested_detail_count
                )),
            )
            .await;
        }
        if failed_detail_count > 0 {
            let reason_suffix = if rate_limited_short_circuit {
                " (upstream rate limiting)"
            } else {
                ""
            };
            fetched.fetch_warnings.push(format!(
                "{failed_detail_count} of {requested_detail_count} activity details unavailable{reason_suffix}; period totals remain available, but HR, zones, TSS, and load-derived metrics may be partial"
            ));
        }
    }

    if let Some(upcoming_workouts) = upcoming_workouts_payload.as_ref()
        && let Some(events) = upcoming_workouts.as_array()
    {
        for event in events {
            if event.get("category").and_then(Value::as_str) != Some("WORKOUT") {
                continue;
            }
            if let Some((activity, detail)) = parse_planned_workout(event, &known_activity_ids) {
                if request.include_activity_details {
                    fetched.activity_details.insert(activity.id.clone(), detail);
                }
                fetched.activities.push(activity);
            }
        }
    }

    fetched.activities.sort_by_key(|activity| {
        parse_activity_date(&activity.start_date_local).unwrap_or(request.window.start_date)
    });

    if request.include_comparison_window {
        fetched.comparison_activities = fetched.activities.clone();
    }

    if request.include_power_curves
        && let Some(sport) =
            detect_power_curve_sport(&fetched.activities, &fetched.activity_details)
    {
        let days_back = (today - required_start).num_days().max(1) as i32 + 1;
        match client.get_power_curves(Some(days_back), sport).await {
            Ok(payload) => {
                let has_curves = payload
                    .get("curves")
                    .and_then(Value::as_array)
                    .is_some_and(|curves| !curves.is_empty());
                if has_curves {
                    fetched.power_curves = Some(payload);
                    fetched.power_curves_state = SourceFetchState::Available;
                } else {
                    fetched.power_curves_state = SourceFetchState::Empty;
                }
            }
            Err(error) => {
                tracing::debug!(error = %error, sport, "Activity power curves unavailable");
                fetched.power_curves_state = SourceFetchState::Failed {
                    reason: error.to_string(),
                };
            }
        }
    }

    if request.include_endurance_evidence {
        super::collect_endurance_evidence(client, request, &mut fetched).await;
    }

    Ok(fetched)
}

fn detect_power_curve_sport(
    activities: &[ActivitySummary],
    details: &std::collections::HashMap<String, Value>,
) -> Option<&'static str> {
    let mut has_cycling = false;
    let mut has_running_power = false;

    for activity in activities {
        if crate::engines::interval_analysis::is_planned_workout_id(&activity.id) {
            continue;
        }
        let Some(detail) = details.get(&activity.id).and_then(Value::as_object) else {
            continue;
        };
        let activity_type = detail.get("type").and_then(Value::as_str).unwrap_or("");
        let has_power = detail
            .get("average_watts")
            .and_then(Value::as_f64)
            .is_some()
            || detail
                .get("icu_weighted_avg_watts")
                .and_then(Value::as_f64)
                .is_some()
            || detail.get("device_watts").and_then(Value::as_bool) == Some(true);

        if matches!(
            activity_type,
            "Ride" | "VirtualRide" | "MountainBikeRide" | "GravelRide" | "EBikeRide"
        ) {
            has_cycling = true;
            if has_power {
                return Some("Ride");
            }
        } else if has_power && matches!(activity_type, "Run" | "TrailRun" | "VirtualRun") {
            has_running_power = true;
        } else if has_power {
            has_cycling = true;
        }
    }

    if has_cycling {
        Some("Ride")
    } else if has_running_power {
        Some("Run")
    } else {
        None
    }
}

pub async fn fetch_recovery_data(
    client: &dyn IntervalsClient,
    request: &RecoveryFetchRequest,
) -> Result<FetchedAnalysisData, FetchError> {
    let wellness = if request.include_wellness {
        let wellness_lookback_days = request
            .period_days
            .max(super::PERSONAL_BASELINE_WINDOW_DAYS);
        Some(
            client
                .get_wellness(Some(wellness_lookback_days))
                .await
                .map_err(|e| FetchError::from_intervals("Failed to fetch wellness", &e))?,
        )
    } else {
        None
    };

    let fitness = Some(
        client
            .get_fitness_summary()
            .await
            .map_err(|e| FetchError::from_intervals("Failed to fetch fitness", &e))?,
    );

    let activities = client
        .get_recent_activities(Some(20), Some(request.period_days))
        .await
        .map_err(|e| FetchError::from_intervals("Failed to fetch activities", &e))?;

    Ok(FetchedAnalysisData {
        activities,
        fitness,
        wellness,
        ..Default::default()
    })
}

/// Fetch and normalize just the recorded streams for one activity.
pub(crate) async fn fetch_activity_streams(
    client: &dyn IntervalsClient,
    activity_id: &str,
) -> Result<Value, intervals_icu_client::IntervalsError> {
    client
        .get_activity_streams(activity_id, None)
        .await
        .map(normalize_streams_payload)
        .inspect_err(|error| {
            tracing::debug!(activity_id, %error, "Activity streams unavailable");
        })
}

pub async fn fetch_single_workout_data(
    client: &dyn IntervalsClient,
    request: &SingleWorkoutFetchRequest,
) -> Result<FetchedAnalysisData, FetchError> {
    fetch_single_workout_data_with_detail(client, request, None).await
}

pub async fn fetch_single_workout_data_with_detail(
    client: &dyn IntervalsClient,
    request: &SingleWorkoutFetchRequest,
    prefetched_detail: Option<Value>,
) -> Result<FetchedAnalysisData, FetchError> {
    let workout_detail = match prefetched_detail {
        Some(detail) => Some(detail),
        None => Some(
            client
                .get_activity_details(&request.activity_id)
                .await
                .map_err(|e| FetchError::from_intervals("Failed to fetch activity details", &e))?,
        ),
    };

    let mut intervals_state = SourceFetchState::NotRequested;
    let intervals = if request.include_intervals {
        match client.get_activity_intervals(&request.activity_id).await {
            Ok(value) => {
                let normalized = normalize_intervals_payload(value);
                if value_is_empty(&normalized) {
                    intervals_state = SourceFetchState::Empty;
                } else {
                    intervals_state = SourceFetchState::Available;
                }
                Some(normalized)
            }
            Err(_) => {
                intervals_state = SourceFetchState::Failed {
                    reason: "upstream interval endpoint unavailable".to_string(),
                };
                None
            }
        }
    } else {
        None
    };

    let mut streams_state = SourceFetchState::NotRequested;
    let streams = if request.include_streams {
        match fetch_activity_streams(client, &request.activity_id).await {
            Ok(normalized) => {
                if value_is_empty(&normalized) {
                    streams_state = SourceFetchState::Empty;
                } else {
                    streams_state = SourceFetchState::Available;
                }
                Some(normalized)
            }
            Err(_) => {
                streams_state = SourceFetchState::Failed {
                    reason: "upstream stream endpoint unavailable".to_string(),
                };
                None
            }
        }
    } else {
        None
    };

    let best_efforts = if request.include_best_efforts {
        client
            .get_best_efforts(&request.activity_id, None)
            .await
            .ok()
    } else {
        None
    };

    let hr_histogram = if request.include_hr_histogram {
        match client.get_hr_histogram(&request.activity_id).await {
            Ok(hist) => {
                tracing::debug!(
                    "HR histogram fetched for activity {}: {} buckets",
                    request.activity_id,
                    hist.as_array().map(|a| a.len()).unwrap_or(0)
                );
                Some(hist)
            }
            Err(e) => {
                tracing::debug!(
                    activity_id = %request.activity_id,
                    error = %e,
                    "HR histogram not available"
                );
                None
            }
        }
    } else {
        None
    };

    let power_histogram = if request.include_power_histogram {
        match client.get_power_histogram(&request.activity_id).await {
            Ok(hist) => {
                let bucket_count = hist.as_array().map(|a| a.len()).unwrap_or(0);
                if bucket_count == 0 {
                    tracing::debug!(
                        "Power histogram returned empty array for activity {}",
                        request.activity_id
                    );
                } else {
                    tracing::debug!(
                        "Power histogram fetched for activity {}: {} buckets",
                        request.activity_id,
                        bucket_count
                    );
                }
                Some(hist)
            }
            Err(e) => {
                tracing::debug!(
                    activity_id = %request.activity_id,
                    error = %e,
                    "Power histogram not available"
                );
                None
            }
        }
    } else {
        None
    };

    let pace_histogram = if request.include_pace_histogram {
        match client.get_pace_histogram(&request.activity_id).await {
            Ok(hist) => {
                tracing::debug!(
                    "Pace histogram fetched for activity {}: {} buckets",
                    request.activity_id,
                    hist.as_array().map(|a| a.len()).unwrap_or(0)
                );
                Some(hist)
            }
            Err(e) => {
                tracing::debug!(
                    activity_id = %request.activity_id,
                    error = %e,
                    "Pace histogram not available"
                );
                None
            }
        }
    } else {
        None
    };

    // Activity messages (comments) are optional enrichment: a failure must not
    // fail the whole fetch, but it must not be silent either — surface it as a
    // degradation warning (ADR-0005 follow-up).
    let messages_result = client.get_activity_messages(&request.activity_id).await;
    let mut fetch_warnings = Vec::new();
    let activity_messages = match messages_result {
        Ok(messages) => messages,
        // A NotFound means the comments resource is absent/empty — benign.
        Err(error) if error.is_not_found() => Vec::new(),
        // Any other failure (transport, 5xx, rate limit) hides user-visible
        // comments, so surface it and warn operators.
        Err(error) => {
            tracing::warn!(
                activity_id = %request.activity_id,
                error = %error,
                "Activity messages unavailable"
            );
            fetch_warnings.push(ACTIVITY_MESSAGES_UNAVAILABLE_WARNING.to_string());
            Vec::new()
        }
    };

    Ok(FetchedAnalysisData {
        activity_messages,
        fetch_warnings,
        workout_detail,
        intervals,
        streams,
        best_efforts,
        hr_histogram,
        power_histogram,
        pace_histogram,
        intervals_state,
        streams_state,
        ..Default::default()
    })
}

pub async fn fetch_race_data(
    client: &dyn IntervalsClient,
    request: &RaceFetchRequest,
) -> Result<FetchedAnalysisData, FetchError> {
    let single_request = SingleWorkoutFetchRequest {
        activity_id: request.activity_id.clone(),
        include_intervals: request.include_intervals,
        include_streams: request.include_streams,
        include_best_efforts: false,
        include_hr_histogram: false,
        include_power_histogram: false,
        include_pace_histogram: false,
    };

    fetch_single_workout_data(client, &single_request).await
}
