//! Table row builders: raw JSON payloads turned into `Vec<Vec<String>>` rows
//! ready for a `ContentBlock::table`.

use super::*;

pub fn build_calendar_event_rows(events: &[&intervals_icu_client::Event]) -> Vec<Vec<String>> {
    events
        .iter()
        .map(|event| {
            vec![
                event
                    .start_date_local
                    .split('T')
                    .next()
                    .unwrap_or(&event.start_date_local)
                    .to_string(),
                format!("{:?}", event.category),
                event.name.clone(),
                event
                    .description
                    .clone()
                    .unwrap_or_else(|| String::from(NA)),
            ]
        })
        .collect()
}

pub fn build_basic_workout_metric_rows(workout_detail: Option<&Value>) -> Vec<Vec<String>> {
    let Some(obj) = workout_detail.and_then(Value::as_object) else {
        return Vec::new();
    };

    let mut rows = Vec::new();

    if let Some(v) = obj.get("distance").and_then(Value::as_f64) {
        rows.push(vec!["Distance".into(), format!("{:.2} km", v / 1000.0)]);
    }
    if let Some(v) = obj.get("moving_time").and_then(Value::as_i64) {
        rows.push(vec!["Duration".into(), format_duration_hhmm(v)]);
    }
    if let Some(v) = obj.get("average_heartrate").and_then(Value::as_f64) {
        rows.push(vec!["Avg HR".into(), format!("{} bpm", v as u32)]);
    }
    if let Some(v) = obj.get("average_watts").and_then(Value::as_f64) {
        rows.push(vec!["Avg Power".into(), format!("{v:.0} W")]);
    }
    if let Some(v) = obj.get("total_elevation_gain").and_then(Value::as_f64) {
        rows.push(vec!["Elevation".into(), format!("{v:.0} m")]);
    }

    rows
}

fn is_running_or_walking_type(activity_type: &str) -> bool {
    matches!(
        activity_type,
        "Run" | "TrailRun" | "VirtualRun" | "TrackRun" | "Walk" | "Hike"
    )
}

fn is_cycling_type(activity_type: &str) -> bool {
    matches!(
        activity_type,
        "Ride"
            | "VirtualRide"
            | "MountainBikeRide"
            | "GravelRide"
            | "EBikeRide"
            | "EMountainBikeRide"
            | "Handcycle"
            | "Velomobile"
    )
}

fn format_activity_cadence(cadence: f64, activity_type: Option<&str>) -> String {
    match activity_type {
        Some(t) if is_running_or_walking_type(t) => {
            // Intervals.icu stores running cadence in strides/cycles per minute (~65-105);
            // normalize to total steps per minute (spm) when in the single-leg range.
            let spm = if cadence <= 120.0 {
                cadence * 2.0
            } else {
                cadence
            };
            format!("{spm:.0} spm")
        }
        Some(t) if is_cycling_type(t) => format!("{cadence:.0} rpm"),
        _ => format!("{cadence:.0} spm"),
    }
}

fn format_intensity_factor(intensity: f64) -> String {
    // Intervals.icu returns `icu_intensity` as a percentage (e.g. 80.86 => IF 0.81 / 80.9%),
    // while some callers/fixtures supply decimal IF (e.g. 0.91).
    if intensity > 2.5 {
        format!("{:.2} ({:.1}%)", intensity / 100.0, intensity)
    } else {
        format!("{intensity:.2}")
    }
}

pub fn build_detailed_workout_rows(workout_detail: Option<&Value>) -> Vec<Vec<String>> {
    let Some(obj) = workout_detail.and_then(Value::as_object) else {
        return Vec::new();
    };

    let mut rows = Vec::new();
    let activity_type = obj
        .get("type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let moving_time = obj.get("moving_time").and_then(Value::as_i64).unwrap_or(0);
    let distance = obj.get("distance").and_then(Value::as_f64).unwrap_or(0.0);
    if let Some(pace) = format_pace_per_km(moving_time, distance) {
        rows.push(vec!["Avg Pace".into(), pace]);
    }

    if let Some(speed) = numeric_value(obj, "average_speed") {
        rows.push(vec!["Avg Speed".into(), format!("{:.1} km/h", speed * 3.6)]);
    }

    if let Some(cadence) = numeric_value(obj, "average_cadence") {
        rows.push(vec![
            "Cadence".into(),
            format_activity_cadence(cadence, activity_type),
        ]);
    }

    if let Some(load) = extract_activity_load(workout_detail).map(|obs| obs.value) {
        rows.push(vec!["Training Load".into(), format!("{load:.1}")]);
    }

    if let Some(tss) = extract_exact_tss(obj) {
        rows.push(vec!["TSS".into(), format!("{tss:.1}")]);
    }

    if let Some(temp) = numeric_value(obj, "average_temp") {
        rows.push(vec!["Temperature".into(), format!("{temp:.1} °C")]);
    }

    if let Some(activity_type) = obj
        .get("type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let sub_type = obj
            .get("sub_type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "NONE");
        let label = match sub_type {
            Some(sub) => format!("{activity_type} ({sub})"),
            None => activity_type.to_string(),
        };
        rows.push(vec!["Activity Type".into(), label]);
    } else if let Some(sub) = obj
        .get("sub_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "NONE")
    {
        rows.push(vec!["Sub Type".into(), sub.to_string()]);
    }

    let mut flags = Vec::new();
    if obj.get("trainer").and_then(Value::as_bool) == Some(true) {
        flags.push("Trainer");
    }
    if obj.get("race").and_then(Value::as_bool) == Some(true) {
        flags.push("Race");
    }
    if !flags.is_empty() {
        rows.push(vec!["Flags".into(), flags.join(", ")]);
    }

    if let Some(max_hr) = numeric_value(obj, "max_heartrate") {
        rows.push(vec!["Max HR".into(), format!("{max_hr:.0} bpm")]);
    }

    if let Some(np) = numeric_value(obj, "icu_weighted_avg_watts") {
        rows.push(vec!["Normalized Power".into(), format!("{np:.0} W")]);
    }

    if let Some(intensity) = numeric_value(obj, "icu_intensity") {
        rows.push(vec![
            "Intensity (IF)".into(),
            format_intensity_factor(intensity),
        ]);
    }

    if let Some(vi) = numeric_value(obj, "icu_variability_index") {
        rows.push(vec!["Variability Index".into(), format!("{vi:.2}")]);
    }

    if let Some(gap_mps) = numeric_value(obj, "gap").filter(|v| *v > 0.0)
        && let Some(gap_pace) = format_pace_from_speed(gap_mps)
    {
        rows.push(vec!["GAP".into(), gap_pace]);
    }

    if let Some(feel) = numeric_value(obj, "feel") {
        rows.push(vec!["Feel".into(), format!("{feel:.0}/5")]);
    }

    if let Some(rpe) = numeric_value(obj, "icu_rpe") {
        rows.push(vec!["RPE".into(), format!("{rpe:.0}")]);
    }

    if let Some(pe) = numeric_value(obj, "perceived_exertion") {
        rows.push(vec!["Perceived Exertion".into(), format!("{pe:.1}")]);
    }

    if let Some(srpe) = numeric_value(obj, "session_rpe") {
        rows.push(vec!["Session RPE".into(), format!("{srpe:.0}")]);
    }

    if let Some(tags) = obj.get("tags").and_then(Value::as_array) {
        let joined = tags
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(", ");
        if !joined.is_empty() {
            rows.push(vec!["Tags".into(), joined]);
        }
    }

    if let Some(paired_id) = obj.get("paired_event_id").and_then(|v| {
        v.as_i64()
            .map(|n| n.to_string())
            .or_else(|| v.as_str().map(str::to_owned))
    }) {
        rows.push(vec!["Paired Event".into(), paired_id]);
    }

    rows
}

const MAX_WORKOUT_DESCRIPTION_CHARS: usize = 500;

pub fn build_blood_lactate_blocks(
    summary: &crate::domains::lactate::LactateSummary,
) -> Vec<ContentBlock> {
    let mut header = format!(
        "Blood Lactate ({} sample(s), {}–{} mmol/L | Source: {})",
        summary.samples.len(),
        crate::domains::lactate::format_mmol_l(summary.min_mmol_l),
        crate::domains::lactate::format_mmol_l(summary.max_mmol_l),
        summary.source.label()
    );
    if let Some(device) = summary.device.as_deref() {
        header.push_str(&format!(" | Device: {device}"));
    }
    let rows = summary
        .samples
        .iter()
        .map(|sample| {
            vec![
                sample.timing.clone(),
                sample.context.clone().unwrap_or_else(|| "—".to_string()),
                format!(
                    "{} mmol/L",
                    crate::domains::lactate::format_mmol_l(sample.mmol_l)
                ),
                sample.note.clone().unwrap_or_else(|| "—".to_string()),
            ]
        })
        .collect();
    vec![
        ContentBlock::markdown(header),
        ContentBlock::table(
            vec![
                "Timing".to_string(),
                "Context".to_string(),
                "Lactate".to_string(),
                "Note".to_string(),
            ],
            rows,
        ),
    ]
}

pub fn build_workout_notes_block(workout_detail: Option<&Value>) -> Option<ContentBlock> {
    let raw_description = workout_detail?
        .as_object()?
        .get("description")
        .and_then(Value::as_str)?;
    let description = crate::domains::lactate::strip_lactate_block(raw_description)?;

    let truncated = if description.chars().count() > MAX_WORKOUT_DESCRIPTION_CHARS {
        let prefix: String = description
            .chars()
            .take(MAX_WORKOUT_DESCRIPTION_CHARS)
            .collect();
        format!("{prefix}...")
    } else {
        description
    };

    Some(ContentBlock::markdown(format!(
        "Workout Notes\n  {truncated}"
    )))
}

pub fn build_hr_zone_times_rows(workout_detail: Option<&Value>) -> Vec<Vec<String>> {
    let Some(arr) = workout_detail
        .and_then(Value::as_object)
        .and_then(|obj| obj.get("icu_hr_zone_times"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };

    let secs_list: Vec<i64> = arr
        .iter()
        .map(|v| {
            v.as_i64()
                .or_else(|| v.as_f64().map(|n| n.round() as i64))
                .unwrap_or(0)
                .max(0)
        })
        .collect();
    let total: i64 = secs_list.iter().sum();
    if total <= 0 {
        return Vec::new();
    }

    secs_list
        .into_iter()
        .enumerate()
        .filter(|(_, secs)| *secs > 0)
        .map(|(idx, secs)| {
            let pct = secs as f64 / total as f64 * 100.0;
            vec![
                format!("Z{}", idx + 1),
                format_duration_compact(secs),
                format!("{pct:.0}%"),
            ]
        })
        .collect()
}

pub fn build_activity_message_rows(
    messages: &[intervals_icu_client::ActivityMessage],
) -> Vec<Vec<String>> {
    messages
        .iter()
        .filter(|message| message.deleted.is_none())
        .filter_map(|message| {
            let content = message
                .content
                .as_deref()
                .and_then(crate::domains::lactate::strip_lactate_block)?;

            let when = message
                .created
                .as_deref()
                .map(|created| created.replace('T', " ").replace('Z', ""))
                .unwrap_or_else(|| String::from(NA));
            let author = message
                .name
                .clone()
                .or_else(|| message.athlete_id.clone())
                .unwrap_or_else(|| String::from("Unknown"));
            let kind = message
                .message_type
                .clone()
                .unwrap_or_else(|| String::from("TEXT"));

            Some(vec![when, author, kind, content.to_string()])
        })
        .collect()
}

const MAX_RECORDED_LAP_REFERENCE_ROWS: usize = 25;

pub fn build_recorded_laps_reference_rows(
    intervals: &[Value],
    streams: Option<&Value>,
    output_kind: IntervalOutputKind,
) -> Vec<Vec<String>> {
    intervals
        .iter()
        .take(MAX_RECORDED_LAP_REFERENCE_ROWS)
        .enumerate()
        .filter_map(|(i, interval)| {
            let obj = interval.as_object()?;
            let kind = obj
                .get("type")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("INTERVAL");
            let label = obj
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let type_col = match label {
                Some(lbl) => format!("{kind} ({lbl})"),
                None => kind.to_string(),
            };
            let start = ["start_time", "start_index"]
                .into_iter()
                .filter_map(|key| obj.get(key).and_then(Value::as_f64))
                .find(|v| v.is_finite() && *v >= 0.0)
                .map(|v| crate::domains::lactate::format_mm_ss(v.round() as i64))
                .unwrap_or_else(|| NA.to_string());
            let duration = ["moving_time", "elapsed_time"]
                .into_iter()
                .filter_map(|key| obj.get(key).and_then(Value::as_f64))
                .find(|value| *value > 0.0)
                .map(|value| crate::domains::lactate::format_mm_ss(value.round() as i64))
                .unwrap_or_else(|| NA.to_string());
            let avg_hr = interval_number(obj, "average_heartrate")
                .map(|value| format!("{value:.0} bpm"))
                .unwrap_or_else(|| NA.to_string());
            let avg_output = derive_interval_output(obj, streams, output_kind)
                .map(|value| value.format())
                .unwrap_or_else(|| NA.to_string());

            Some(vec![
                (i + 1).to_string(),
                type_col,
                start,
                duration,
                avg_hr,
                avg_output,
            ])
        })
        .collect()
}

pub fn build_interval_analysis_rows(
    intervals: &[Value],
    streams: Option<&Value>,
    output_kind: IntervalOutputKind,
) -> Vec<Vec<String>> {
    intervals
        .iter()
        .enumerate()
        .filter_map(|(i, interval)| {
            let obj = interval.as_object()?;
            let duration = ["moving_time", "elapsed_time"]
                .into_iter()
                .filter_map(|key| obj.get(key).and_then(Value::as_f64))
                .find(|value| *value > 0.0)
                .map(|value| {
                    let seconds = value.round() as i64;
                    format!("{}:{:02}", seconds / 60, seconds % 60)
                })
                .unwrap_or_else(|| NA.to_string());
            let avg_hr = interval_number(obj, "average_heartrate")
                .map(|value| format!("{value:.0} bpm"))
                .unwrap_or_else(|| NA.to_string());
            let avg_output = derive_interval_output(obj, streams, output_kind)
                .map(|value| value.format())
                .unwrap_or_else(|| NA.to_string());

            Some(vec![(i + 1).to_string(), duration, avg_hr, avg_output])
        })
        .collect()
}

pub fn build_period_summary_rows(
    _activity_count: usize,
    period_snapshot: &crate::engines::coach_metrics::TrendSnapshot,
    weekly_hrs: f64,
) -> Vec<Vec<String>> {
    vec![
        vec![
            "Total Time".into(),
            format_duration_hhmm(period_snapshot.total_time_secs),
        ],
        vec![
            "Distance".into(),
            format!("{:.1} km", period_snapshot.total_distance_m / 1000.0),
        ],
        vec![
            "Elevation".into(),
            format!("{:.0} m", period_snapshot.total_elevation_m),
        ],
        vec!["Weekly Avg".into(), format!("{weekly_hrs:.1} hrs")],
    ]
}

pub fn build_requested_single_metric_rows(
    workout_detail: Option<&serde_json::Map<String, Value>>,
    requested: &[String],
    etvs: Option<&EtvsMetrics>,
) -> Vec<Vec<String>> {
    let mut rows = Vec::new();

    for metric in requested {
        let (value, status) = match (metric.as_str(), workout_detail) {
            ("etvs", _) => etvs
                .map(|metrics| {
                    (
                        format!("{:.1} weighted min", metrics.score_weighted_minutes),
                        "available".to_string(),
                    )
                })
                .unwrap_or_else(|| (NA.into(), "unavailable".into())),
            ("time", Some(detail)) => detail
                .get("moving_time")
                .and_then(Value::as_i64)
                .map(|seconds| (format_duration_hhmm(seconds), "available".to_string()))
                .unwrap_or_else(|| (NA.to_string(), "unavailable".to_string())),
            ("distance", Some(detail)) => detail
                .get("distance")
                .and_then(Value::as_f64)
                .map(|distance| {
                    (
                        format!("{:.2} km", distance / 1000.0),
                        "available".to_string(),
                    )
                })
                .unwrap_or_else(|| (NA.to_string(), "unavailable".to_string())),
            ("vertical", Some(detail)) => detail
                .get("total_elevation_gain")
                .and_then(Value::as_f64)
                .map(|elevation| (format!("{:.0} m", elevation), "available".to_string()))
                .unwrap_or_else(|| (NA.to_string(), "unavailable".to_string())),
            ("hr", Some(detail)) => detail
                .get("average_heartrate")
                .and_then(Value::as_f64)
                .map(|hr| (format!("{:.0} bpm", hr), "available".to_string()))
                .unwrap_or_else(|| (NA.to_string(), "unavailable".to_string())),
            ("pace", Some(detail)) => {
                let seconds = detail
                    .get("moving_time")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let distance = detail
                    .get("distance")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                format_pace_per_km(seconds, distance)
                    .map(|pace| (pace, "available".to_string()))
                    .unwrap_or_else(|| (NA.to_string(), "unavailable".to_string()))
            }
            ("tss", Some(detail)) => extract_exact_tss(detail)
                .map(|tss| (format!("{:.1}", tss), "available".to_string()))
                .unwrap_or_else(|| (NA.to_string(), "unavailable".to_string())),
            (_, Some(_)) => (NA.to_string(), "unsupported".to_string()),
            (_, None) => (NA.to_string(), "unavailable".to_string()),
        };

        rows.push(vec![metric.to_uppercase(), value, status]);
    }

    rows
}

pub fn build_requested_period_metric_rows(
    requested: &[String],
    period: &[&intervals_icu_client::ActivitySummary],
    period_snapshot: &crate::engines::coach_metrics::TrendSnapshot,
    details: &std::collections::HashMap<String, Value>,
    etvs: Option<&EtvsMetrics>,
) -> Vec<Vec<String>> {
    let weighted_avg_hr = || {
        let mut weighted_total = 0.0;
        let mut total_seconds = 0.0;

        for activity in period {
            let Some(detail) = details.get(&activity.id).and_then(Value::as_object) else {
                continue;
            };
            let Some(seconds) = detail.get("moving_time").and_then(Value::as_i64) else {
                continue;
            };
            let Some(hr) = detail.get("average_heartrate").and_then(Value::as_f64) else {
                continue;
            };

            weighted_total += hr * seconds as f64;
            total_seconds += seconds as f64;
        }

        if total_seconds > 0.0 {
            Some(weighted_total / total_seconds)
        } else {
            None
        }
    };

    let exact_period_tss = || {
        let mut total_tss = 0.0;

        for activity in period {
            let detail = details.get(&activity.id).and_then(Value::as_object)?;
            total_tss += extract_exact_tss(detail)?;
        }

        Some(total_tss)
    };

    let mut rows = Vec::new();
    for metric in requested {
        let (value, status) = match metric.as_str() {
            "time" => (
                format_duration_hhmm(period_snapshot.total_time_secs),
                "available".to_string(),
            ),
            "distance" => (
                format!("{:.1} km", period_snapshot.total_distance_m / 1000.0),
                "available".to_string(),
            ),
            "vertical" => (
                format!("{:.0} m", period_snapshot.total_elevation_m),
                "available".to_string(),
            ),
            "hr" => weighted_avg_hr()
                .map(|hr| (format!("{:.0} bpm", hr), "available".to_string()))
                .unwrap_or_else(|| (NA.to_string(), "unavailable".to_string())),
            "pace" => format_pace_per_km(
                period_snapshot.total_time_secs,
                period_snapshot.total_distance_m,
            )
            .map(|pace| (pace, "available".to_string()))
            .unwrap_or_else(|| (NA.to_string(), "unavailable".to_string())),
            "tss" => exact_period_tss()
                .map(|tss| (format!("{:.1}", tss), "available".to_string()))
                .unwrap_or_else(|| (NA.to_string(), "unavailable".to_string())),
            "etvs" => etvs
                .map(|metrics| {
                    (
                        format!("{:.1} weighted min", metrics.score_weighted_minutes),
                        "available".to_string(),
                    )
                })
                .unwrap_or_else(|| (NA.into(), "unavailable".into())),
            _ => (NA.to_string(), "unsupported".to_string()),
        };

        rows.push(vec![metric.to_uppercase(), value, status]);
    }

    rows
}

pub fn build_zone_distribution_rows(zones: &serde_json::Map<String, Value>) -> Vec<Vec<String>> {
    let total_time: i64 = zones.values().filter_map(Value::as_i64).sum();

    zones
        .iter()
        .filter_map(|(zone, time)| {
            let time_val = time.as_i64()?;
            let pct = if total_time > 0 {
                time_val as f64 / total_time as f64 * 100.0
            } else {
                0.0
            };

            Some(vec![
                format!("Z{}", zone.replace("z", "")),
                format!("{}:{:02}", time_val / 60, time_val % 60),
                format!("{pct:.0}%"),
            ])
        })
        .collect()
}

pub fn build_range_histogram_rows(buckets: &[Value], unit: &str) -> Vec<Vec<String>> {
    buckets
        .iter()
        .filter_map(Value::as_object)
        .filter_map(|bucket| {
            let min = numeric_value(bucket, "min")?;
            let max = numeric_value(bucket, "max")?;
            let secs = bucket
                .get("secs")
                .and_then(Value::as_i64)
                .unwrap_or_default();

            Some(vec![
                format!(
                    "{}-{} {unit}",
                    format_histogram_number(min),
                    format_histogram_number(max)
                ),
                format_duration_compact(secs),
            ])
        })
        .collect()
}

pub fn build_bucket_histogram_rows(
    buckets: &[Value],
    average_key: Option<&str>,
    start_suffix: &str,
) -> Vec<Vec<String>> {
    buckets
        .iter()
        .filter_map(Value::as_object)
        .map(|bucket| {
            let start = bucket
                .get("start")
                .and_then(Value::as_i64)
                .unwrap_or_default();
            let secs = bucket
                .get("secs")
                .and_then(Value::as_i64)
                .unwrap_or_default();
            let moving_secs = bucket
                .get("movingSecs")
                .and_then(Value::as_i64)
                .unwrap_or(secs);
            let avg = average_key
                .and_then(|key| {
                    bucket.get(key).and_then(|value| {
                        value.as_f64().or_else(|| value.as_i64().map(|n| n as f64))
                    })
                })
                .map(|value| format!("{value:.0}"))
                .unwrap_or_else(|| NA.to_string());

            let bucket_label = if start_suffix.is_empty() {
                start.to_string()
            } else {
                format!("{start} {start_suffix}")
            };

            vec![
                bucket_label,
                format_duration_compact(secs),
                format_duration_compact(moving_secs),
                avg,
            ]
        })
        .collect()
}

/// Build repeat-consistency summary rows.
pub fn build_consistency_rows(
    consistency: &SeriesConsistency,
    _presentation: SportPresentation,
) -> Vec<Vec<String>> {
    let mut rows = Vec::new();

    if let Some(pc) = consistency.pace_cv_pct {
        rows.push(vec!["Pace CV".to_string(), format!("{pc:.1}%")]);
    }
    if let Some(sc) = consistency.speed_cv_pct {
        rows.push(vec!["Speed CV".to_string(), format!("{sc:.1}%")]);
    }
    if let Some(pc) = consistency.power_cv_pct {
        rows.push(vec!["Power CV".to_string(), format!("{pc:.1}%")]);
    }

    if let Some(delta) = consistency.first_to_last_pace_change_pct {
        let dir = if delta > 0.0 { "slower" } else { "faster" };
        rows.push(vec![
            "First → last pace".to_string(),
            format!("{:+.1}% ({dir})", delta),
        ]);
    }
    if let Some(delta) = consistency.first_to_last_speed_change_pct {
        let dir = if delta > 0.0 { "higher" } else { "lower" };
        rows.push(vec![
            "First → last speed".to_string(),
            format!("{:+.1}% ({dir})", delta),
        ]);
    }
    if let Some(delta) = consistency.first_to_last_power_change_pct {
        let dir = if delta > 0.0 { "higher" } else { "lower" };
        rows.push(vec![
            "First → last power".to_string(),
            format!("{:+.1}% ({dir})", delta),
        ]);
    }

    rows
}
