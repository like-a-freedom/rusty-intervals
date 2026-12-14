//! Deterministic timestamp parsing and timeline/interval/stream alignment for blood lactate samples.

use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, NaiveTime};
use serde_json::Value;

use super::{
    ActivityIntervalSpan, ActivityTimelineContext, AlignedLactateSample, LactatePhase,
    LactateSampleInput, extract_raw_interval_slice, format_mm_ss, format_output_metric,
    sanitize_interval_label, sanitize_sample_note, validate_lactate_mmol,
    validate_lactate_sample_batch, value_as_i64,
};

/// Maximum seconds after a WORK interval end during which a sample in recovery or
/// immediately post-workout is attributed back to that WORK interval.
const POST_REP_ATTRIBUTION_WINDOW_SECS: i64 = 90;
/// Threshold in seconds outside the workout window that triggers a clock/date warning.
const OUT_OF_WINDOW_WARNING_SECS: i64 = 3_600;
/// Lookback window in seconds for stream-based HR/pace/power context when no interval matches.
const STREAM_CONTEXT_LOOKBACK_SECS: i64 = 30;
/// Disagreement threshold (seconds) when both `elapsed_s` and `timestamp` are supplied.
const TIMING_CONFLICT_WARNING_SECS: i64 = 120;

/// Parse an activity `start_date_local` value into a local `NaiveDateTime`.
#[must_use]
pub fn parse_activity_start_local(raw: &str) -> Option<NaiveDateTime> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.naive_local());
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Some(dt);
        }
    }
    NaiveDate::parse_from_str(trimmed, "%Y-%m-%d")
        .ok()
        .and_then(|date| date.and_hms_opt(0, 0, 0))
}

/// Parse a lactate sample timestamp into a local `NaiveDateTime`.
///
/// Accepts ISO-8601 (`2026-12-07T09:43`, `2026-12-07 09:43:00`, RFC3339),
/// US meter CSV format (`12/07/2026 09:43`), European dot format (`07.12.2026 09:43`),
/// and clock-only (`09:43`, `09:43:15`) anchored to `activity_date`.
pub fn parse_sample_timestamp(
    raw: &str,
    activity_date: Option<NaiveDate>,
) -> Result<NaiveDateTime, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Sample timestamp must not be empty.".to_string());
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(dt.naive_local());
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%m/%d/%Y %H:%M:%S",
        "%m/%d/%Y %H:%M",
        "%d.%m.%Y %H:%M:%S",
        "%d.%m.%Y %H:%M",
    ] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Ok(dt);
        }
    }
    for fmt in ["%H:%M:%S", "%H:%M"] {
        if let Ok(time) = NaiveTime::parse_from_str(trimmed, fmt) {
            let date = activity_date.ok_or_else(|| {
                format!(
                    "Clock-only timestamp '{trimmed}' requires an activity with a known local date."
                )
            })?;
            return Ok(date.and_time(time));
        }
    }
    Err(format!(
        "Unrecognized sample timestamp '{trimmed}'. Use YYYY-MM-DDTHH:MM, MM/DD/YYYY HH:MM, or HH:MM."
    ))
}

/// Build an [`ActivityTimelineContext`] from raw Intervals.icu activity detail and intervals JSON.
#[must_use]
pub fn build_timeline_context(
    workout_detail: Option<&Value>,
    intervals_payload: Option<&Value>,
) -> ActivityTimelineContext {
    let start_local = workout_detail
        .and_then(|d| d.get("start_date_local"))
        .and_then(Value::as_str)
        .and_then(parse_activity_start_local);

    let duration_s = workout_detail
        .and_then(|d| {
            d.get("elapsed_time")
                .or_else(|| d.get("icu_recording_time"))
                .or_else(|| d.get("moving_time"))
                .and_then(value_as_i64)
        })
        .filter(|d| *d >= 0);

    let activity_type = workout_detail
        .and_then(|d| d.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let is_running = matches!(
        activity_type,
        "Run" | "TrailRun" | "VirtualRun" | "TrackRun" | "Walk" | "Hike"
    );

    let intervals = extract_interval_spans(intervals_payload);

    ActivityTimelineContext {
        start_local,
        duration_s,
        is_running,
        intervals,
    }
}

/// Extract normalized interval spans from Intervals.icu interval JSON (`{ icu_intervals: [...] }` or `[...]`).
#[must_use]
pub fn extract_interval_spans(intervals_payload: Option<&Value>) -> Vec<ActivityIntervalSpan> {
    let Some(list) = extract_raw_interval_slice(intervals_payload) else {
        return Vec::new();
    };

    list.iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            let obj = item.as_object()?;
            let start_s = obj
                .get("start_time")
                .or_else(|| obj.get("start_index"))
                .and_then(value_as_i64)?;
            let end_s = obj
                .get("end_time")
                .or_else(|| obj.get("end_index"))
                .and_then(value_as_i64)?;
            if end_s < start_s {
                return None;
            }
            let kind = obj
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("WORK")
                .to_uppercase();
            let is_work = kind != "RECOVERY" && kind != "REST";
            let label = sanitize_interval_label(obj.get("label").and_then(Value::as_str));
            let avg_hr_bpm = obj
                .get("average_heartrate")
                .or_else(|| obj.get("max_heartrate"))
                .and_then(Value::as_f64)
                .filter(|v| *v > 0.0 && v.is_finite())
                .map(|v| v.round() as u32);
            let avg_speed_mps = obj
                .get("average_speed")
                .and_then(Value::as_f64)
                .filter(|v| *v > 0.0 && v.is_finite());
            let avg_watts = obj
                .get("average_watts")
                .or_else(|| obj.get("weighted_average_watts"))
                .and_then(Value::as_f64)
                .filter(|v| *v > 0.0 && v.is_finite());

            Some(ActivityIntervalSpan {
                index: idx + 1,
                start_s,
                end_s,
                is_work,
                label,
                avg_hr_bpm,
                avg_speed_mps,
                avg_watts,
            })
        })
        .collect()
}

/// Align raw lactate samples to an activity timeline, intervals, and streams.
pub fn align_lactate_samples(
    samples: &[LactateSampleInput],
    ctx: &ActivityTimelineContext,
    streams: Option<&Value>,
    clock_offset_s: i64,
) -> Result<Vec<AlignedLactateSample>, String> {
    validate_lactate_sample_batch(samples, clock_offset_s)?;

    let activity_date = ctx.start_local.map(|dt| dt.date());
    let mut aligned: Vec<(usize, Option<i64>, AlignedLactateSample)> =
        Vec::with_capacity(samples.len());

    for (orig_idx, sample) in samples.iter().enumerate() {
        let mmol_l = validate_lactate_mmol(sample.mmol_l)?;
        let note = sanitize_sample_note(sample.note.as_deref());
        let mut warnings = Vec::new();

        let (local_time_hhmm, elapsed_s) = resolve_sample_timing(
            sample,
            ctx.start_local,
            activity_date,
            clock_offset_s,
            &mut warnings,
        )?;

        let phase = classify_phase(elapsed_s, ctx.duration_s, &mut warnings);

        let (matched_interval, post_rep_offset_s) = match_interval(
            sample.interval_index,
            elapsed_s,
            &ctx.intervals,
            &mut warnings,
        );

        let mut hr_bpm = matched_interval.and_then(|iv| iv.avg_hr_bpm);
        let mut pace_or_power = matched_interval
            .and_then(|iv| format_output_metric(iv.avg_speed_mps, iv.avg_watts, ctx.is_running));

        if (hr_bpm.is_none() || pace_or_power.is_none())
            && let Some(e) = elapsed_s
            && e >= 0
            && ctx.duration_s.is_none_or(|d| e <= d + 30)
            && let Some(streams) = streams
        {
            let upper = ctx.duration_s.map_or(e, |d| e.min(d));
            let lower = (upper - STREAM_CONTEXT_LOOKBACK_SECS).max(0);
            let (s_hr, s_out) = sample_stream_window(streams, lower, upper, ctx.is_running);
            if hr_bpm.is_none() {
                hr_bpm = s_hr;
            }
            if pace_or_power.is_none() {
                pace_or_power = s_out;
            }
        }

        aligned.push((
            orig_idx,
            elapsed_s,
            AlignedLactateSample {
                mmol_l,
                local_time_hhmm,
                phase,
                interval_index: matched_interval
                    .map(|iv| iv.index)
                    .or(sample.interval_index),
                interval_label: matched_interval.and_then(|iv| iv.label.clone()),
                post_rep_offset_s,
                hr_bpm,
                pace_or_power,
                note,
                warnings,
            },
        ));
    }

    aligned.sort_by(|a, b| match (a.1, b.1) {
        (Some(ea), Some(eb)) => ea.cmp(&eb).then_with(|| a.0.cmp(&b.0)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => {
            a.2.interval_index
                .cmp(&b.2.interval_index)
                .then_with(|| a.0.cmp(&b.0))
        }
    });

    Ok(aligned.into_iter().map(|(_, _, s)| s).collect())
}

fn classify_phase(
    elapsed_s: Option<i64>,
    duration_s: Option<i64>,
    warnings: &mut Vec<String>,
) -> LactatePhase {
    match elapsed_s {
        None => LactatePhase::Unaligned,
        Some(e) if e < 0 => {
            let before = -e;
            if before > OUT_OF_WINDOW_WARNING_SECS {
                warnings.push(format!(
                    "Timestamp is {} before workout start; verify date, timezone, or clock_offset_s.",
                    format_mm_ss(before)
                ));
            }
            LactatePhase::PreWorkout {
                seconds_before: before,
            }
        }
        Some(e) => match duration_s {
            Some(dur) if e > dur => {
                let after = e - dur;
                if after > OUT_OF_WINDOW_WARNING_SECS {
                    warnings.push(format!(
                        "Timestamp is {} after workout end; verify date, timezone, or clock_offset_s.",
                        format_mm_ss(after)
                    ));
                }
                LactatePhase::PostWorkout {
                    seconds_after: after,
                }
            }
            _ => LactatePhase::InWorkout { elapsed_s: e },
        },
    }
}

fn resolve_sample_timing(
    sample: &LactateSampleInput,
    start_local: Option<NaiveDateTime>,
    activity_date: Option<NaiveDate>,
    clock_offset_s: i64,
    warnings: &mut Vec<String>,
) -> Result<(Option<String>, Option<i64>), String> {
    if let Some(elapsed) = sample.elapsed_s {
        let hhmm = start_local.map(|start| {
            let dt = start + Duration::seconds(elapsed);
            dt.format("%H:%M").to_string()
        });
        if let Some(raw_ts) = sample.timestamp.as_deref()
            && let Some(start) = start_local
        {
            let parsed = parse_sample_timestamp(raw_ts, activity_date)?;
            let adjusted = parsed + Duration::seconds(clock_offset_s);
            let ts_elapsed = (adjusted - start).num_seconds();
            let diff = (ts_elapsed - elapsed).abs();
            if diff > TIMING_CONFLICT_WARNING_SECS {
                warnings.push(format!(
                    "Both elapsed_s ({elapsed}s) and timestamp ('{raw_ts}', {ts_elapsed}s) were supplied and disagree by {diff}s; used elapsed_s."
                ));
            }
        }
        return Ok((hhmm, Some(elapsed)));
    }
    if let Some(raw_ts) = sample.timestamp.as_deref() {
        let parsed = parse_sample_timestamp(raw_ts, activity_date)?;
        let adjusted = parsed + Duration::seconds(clock_offset_s);
        let hhmm = Some(adjusted.format("%H:%M").to_string());
        let elapsed = start_local.map(|start| (adjusted - start).num_seconds());
        return Ok((hhmm, elapsed));
    }
    Ok((None, None))
}

fn match_interval<'a>(
    explicit_index: Option<usize>,
    elapsed_s: Option<i64>,
    intervals: &'a [ActivityIntervalSpan],
    warnings: &mut Vec<String>,
) -> (Option<&'a ActivityIntervalSpan>, Option<i64>) {
    if let Some(idx) = explicit_index {
        if idx == 0 {
            warnings.push("interval_index must be 1-based; ignored 0.".to_string());
            return (None, None);
        }
        if let Some(iv) = intervals.get(idx - 1) {
            return (Some(iv), None);
        }
        if !intervals.is_empty() {
            warnings.push(format!(
                "interval_index #{idx} exceeds activity interval count ({}).",
                intervals.len()
            ));
        }
        return (None, None);
    }

    let Some(e) = elapsed_s else {
        return (None, None);
    };
    if intervals.is_empty() {
        return (None, None);
    }

    // Prefer a containing WORK interval when a sample sits exactly on a shared boundary
    // (e.g., warmup RECOVERY ends at 900s and Rep 1 WORK begins at 900s).
    let containing_work = intervals
        .iter()
        .find(|iv| iv.is_work && e >= iv.start_s && e <= iv.end_s);
    if let Some(iv) = containing_work {
        return (Some(iv), None);
    }

    // Capillary blood is frequently drawn 15-90s into recovery (or right after workout end).
    // Attribute to the immediately preceding WORK interval when within the post-rep window.
    let preceding_work = intervals
        .iter()
        .filter(|iv| {
            iv.is_work && iv.end_s <= e && (e - iv.end_s) <= POST_REP_ATTRIBUTION_WINDOW_SECS
        })
        .max_by_key(|iv| iv.end_s);
    if let Some(work_iv) = preceding_work {
        return (Some(work_iv), Some(e - work_iv.end_s));
    }

    let containing_other = intervals.iter().find(|iv| e >= iv.start_s && e <= iv.end_s);
    (containing_other, None)
}

fn sample_stream_window(
    streams: &Value,
    lower_s: i64,
    upper_s: i64,
    is_running: bool,
) -> (Option<u32>, Option<String>) {
    let Some(obj) = streams.as_object() else {
        return (None, None);
    };
    let Some(times) = obj.get("time").and_then(Value::as_array) else {
        return (None, None);
    };

    let indices: Vec<usize> = times
        .iter()
        .enumerate()
        .filter_map(|(i, v)| {
            let t = v.as_f64()?;
            let ts = t.round() as i64;
            (ts >= lower_s && ts <= upper_s).then_some(i)
        })
        .collect();
    if indices.is_empty() {
        return (None, None);
    }

    let mean_for = |key: &str| -> Option<f64> {
        let arr = obj.get(key)?.as_array()?;
        let mut sum = 0.0;
        let mut count = 0usize;
        for &i in &indices {
            if let Some(val) = arr.get(i).and_then(Value::as_f64)
                && val.is_finite()
                && val > 0.0
            {
                sum += val;
                count += 1;
            }
        }
        (count > 0).then(|| sum / count as f64)
    };

    let hr_bpm = mean_for("heartrate").map(|v| v.round() as u32);
    let output = format_output_metric(mean_for("velocity_smooth"), mean_for("watts"), is_running);
    (hr_bpm, output)
}
