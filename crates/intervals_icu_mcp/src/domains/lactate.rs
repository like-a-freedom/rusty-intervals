//! Blood lactate measurement validation, timeline alignment, formatting, and readback.
//!
//! Pure domain module (no I/O). Supports capillary blood lactate readings exported
//! from external lactate meters and stored in a human- and agent-readable
//! `[Blood Lactate]` block inside an activity description or comment, as well as
//! readback of native Intervals.icu interval/stream lactate channels when present.

use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, NaiveTime};
use intervals_icu_client::ActivityMessage;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Inclusive lower bound for physiological capillary blood lactate (mmol/L).
pub const MIN_LACTATE_MMOL_L: f64 = 0.1;
/// Inclusive upper bound for physiological capillary blood lactate (mmol/L).
pub const MAX_LACTATE_MMOL_L: f64 = 30.0;
/// Maximum samples accepted in a single annotation call.
pub const MAX_LACTATE_SAMPLES: usize = 50;
/// Maximum absolute meter clock offset in seconds (±12 hours).
pub const MAX_CLOCK_OFFSET_SECS: i64 = 43_200;
/// Maximum seconds after a WORK interval end during which a sample in recovery or
/// immediately post-workout is attributed back to that WORK interval.
const POST_REP_ATTRIBUTION_WINDOW_SECS: i64 = 90;
/// Threshold in seconds outside the workout window that triggers a clock/date warning.
const OUT_OF_WINDOW_WARNING_SECS: i64 = 3_600;
/// Lookback window in seconds for stream-based HR/pace/power context when no interval matches.
const STREAM_CONTEXT_LOOKBACK_SECS: i64 = 30;
/// Maximum character length for a per-sample note.
const MAX_SAMPLE_NOTE_CHARS: usize = 160;
/// Maximum character length for a device identifier.
const MAX_DEVICE_CHARS: usize = 80;

/// Opening delimiter for the structured blood lactate block.
pub const LACTATE_BLOCK_START: &str = "[Blood Lactate]";
/// Closing delimiter for the structured blood lactate block.
pub const LACTATE_BLOCK_END: &str = "[/Blood Lactate]";

/// Raw validated blood lactate measurement input supplied by an agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LactateSampleInput {
    pub mmol_l: f64,
    pub timestamp: Option<String>,
    pub elapsed_s: Option<i64>,
    pub interval_index: Option<usize>,
    pub note: Option<String>,
}

/// Normalized interval descriptor extracted from Intervals.icu interval payloads.
#[derive(Debug, Clone, PartialEq)]
pub struct ActivityIntervalSpan {
    /// 1-based display index in the activity's interval list.
    pub index: usize,
    pub start_s: i64,
    pub end_s: i64,
    pub is_work: bool,
    pub label: Option<String>,
    pub avg_hr_bpm: Option<u32>,
    pub avg_speed_mps: Option<f64>,
    pub avg_watts: Option<f64>,
}

/// Activity timeline context needed for deterministic sample alignment.
#[derive(Debug, Clone, Default)]
pub struct ActivityTimelineContext {
    pub start_local: Option<NaiveDateTime>,
    pub duration_s: Option<i64>,
    pub is_running: bool,
    pub intervals: Vec<ActivityIntervalSpan>,
}

/// Position of a blood lactate reading relative to the recorded activity window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LactatePhase {
    PreWorkout { seconds_before: i64 },
    InWorkout { elapsed_s: i64 },
    PostWorkout { seconds_after: i64 },
    Unaligned,
}

/// Blood lactate sample aligned to an activity's timeline, interval, and physiology.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlignedLactateSample {
    pub mmol_l: f64,
    pub local_time_hhmm: Option<String>,
    pub phase: LactatePhase,
    pub interval_index: Option<usize>,
    pub interval_label: Option<String>,
    pub post_rep_offset_s: Option<i64>,
    pub hr_bpm: Option<u32>,
    pub pace_or_power: Option<String>,
    pub note: Option<String>,
    pub warnings: Vec<String>,
}

/// Where blood lactate readings were read back from during analysis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LactateSource {
    DescriptionBlock,
    CommentBlock,
    NativeIntervals,
    NativeStream,
}

impl LactateSource {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::DescriptionBlock => "Activity Description",
            Self::CommentBlock => "Activity Comment",
            Self::NativeIntervals => "Intervals.icu Interval Lactate",
            Self::NativeStream => "Intervals.icu Lactate Stream",
        }
    }
}

/// A parsed blood lactate reading surfaced in analysis readback.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordedLactateSample {
    pub mmol_l: f64,
    pub timing: String,
    pub context: Option<String>,
    pub note: Option<String>,
}

/// Aggregated blood lactate readback summary for one workout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LactateSummary {
    pub source: LactateSource,
    pub device: Option<String>,
    pub samples: Vec<RecordedLactateSample>,
    pub min_mmol_l: f64,
    pub max_mmol_l: f64,
}

/// Validate a blood lactate concentration in mmol/L.
pub fn validate_lactate_mmol(mmol_l: f64) -> Result<f64, String> {
    if !mmol_l.is_finite() || !(MIN_LACTATE_MMOL_L..=MAX_LACTATE_MMOL_L).contains(&mmol_l) {
        return Err(format!(
            "Blood lactate value {mmol_l} mmol/L is out of range ({MIN_LACTATE_MMOL_L}..={MAX_LACTATE_MMOL_L} mmol/L)."
        ));
    }
    Ok((mmol_l * 100.0).round() / 100.0)
}

/// Sanitize a single-line optional string (note or device name) to a bounded character length.
#[must_use]
pub fn sanitize_inline_text(raw: Option<&str>, max_chars: usize) -> Option<String> {
    let cleaned: String = raw?
        .replace(['\r', '\n'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.is_empty() {
        return None;
    }
    Some(cleaned.chars().take(max_chars).collect())
}

/// Sanitize a meter device identifier.
#[must_use]
pub fn sanitize_device(raw: Option<&str>) -> Option<String> {
    sanitize_inline_text(raw, MAX_DEVICE_CHARS)
}

/// Sanitize a per-sample note.
#[must_use]
pub fn sanitize_sample_note(raw: Option<&str>) -> Option<String> {
    sanitize_inline_text(raw, MAX_SAMPLE_NOTE_CHARS)
}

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

    let duration_s = workout_detail.and_then(|d| {
        d.get("elapsed_time")
            .or_else(|| d.get("icu_recording_time"))
            .or_else(|| d.get("moving_time"))
            .and_then(value_as_i64)
    });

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
            let kind = obj
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("WORK")
                .to_uppercase();
            let is_work = kind != "RECOVERY" && kind != "REST";
            let label = obj
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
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
    if samples.is_empty() {
        return Err("Provide at least one blood lactate sample.".to_string());
    }
    if samples.len() > MAX_LACTATE_SAMPLES {
        return Err(format!(
            "Too many lactate samples ({}). Maximum per call is {MAX_LACTATE_SAMPLES}.",
            samples.len()
        ));
    }
    if clock_offset_s.abs() > MAX_CLOCK_OFFSET_SECS {
        return Err(format!(
            "clock_offset_s ({clock_offset_s}) must be within ±{MAX_CLOCK_OFFSET_SECS} seconds."
        ));
    }

    let activity_date = ctx.start_local.map(|dt| dt.date());
    let mut aligned: Vec<(usize, Option<i64>, AlignedLactateSample)> =
        Vec::with_capacity(samples.len());

    for (orig_idx, sample) in samples.iter().enumerate() {
        let mmol_l = validate_lactate_mmol(sample.mmol_l)?;
        let note = sanitize_sample_note(sample.note.as_deref());
        let mut warnings = Vec::new();

        let (local_time_hhmm, elapsed_s) =
            resolve_sample_timing(sample, ctx.start_local, activity_date, clock_offset_s)?;

        let phase = match elapsed_s {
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
            Some(e) => match ctx.duration_s {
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
        };

        let (matched_interval, post_rep_offset_s) = match_interval(
            sample.interval_index,
            elapsed_s,
            &ctx.intervals,
            &mut warnings,
        );

        let mut hr_bpm = matched_interval.and_then(|iv| iv.avg_hr_bpm);
        let mut pace_or_power =
            matched_interval.and_then(|iv| format_interval_output(iv, ctx.is_running));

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

    // Sort chronologically (samples with elapsed_s first, then by interval_index, then input order).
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

fn resolve_sample_timing(
    sample: &LactateSampleInput,
    start_local: Option<NaiveDateTime>,
    activity_date: Option<NaiveDate>,
    clock_offset_s: i64,
) -> Result<(Option<String>, Option<i64>), String> {
    if let Some(elapsed) = sample.elapsed_s {
        let hhmm = start_local.map(|start| {
            let dt = start + Duration::seconds(elapsed);
            dt.format("%H:%M").to_string()
        });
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

    let containing = intervals.iter().find(|iv| e >= iv.start_s && e <= iv.end_s);
    if let Some(iv) = containing
        && iv.is_work
    {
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

    (containing, None)
}

fn format_interval_output(iv: &ActivityIntervalSpan, is_running: bool) -> Option<String> {
    if is_running {
        if let Some(speed) = iv.avg_speed_mps
            && let Some(pace) = format_pace_per_km(speed)
        {
            return Some(pace);
        }
        iv.avg_watts.map(|w| format!("{} W", w.round() as u32))
    } else {
        if let Some(watts) = iv.avg_watts {
            return Some(format!("{} W", watts.round() as u32));
        }
        iv.avg_speed_mps.and_then(format_pace_per_km)
    }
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
    let output = if is_running {
        mean_for("velocity_smooth")
            .and_then(format_pace_per_km)
            .or_else(|| mean_for("watts").map(|w| format!("{} W", w.round() as u32)))
    } else {
        mean_for("watts")
            .map(|w| format!("{} W", w.round() as u32))
            .or_else(|| mean_for("velocity_smooth").and_then(format_pace_per_km))
    };

    (hr_bpm, output)
}

/// Format speed in m/s as running pace `M:SS/km`.
#[must_use]
pub fn format_pace_per_km(speed_mps: f64) -> Option<String> {
    if !speed_mps.is_finite() || speed_mps <= 0.3 {
        return None;
    }
    let secs_per_km = (1000.0 / speed_mps).round() as i64;
    if !(90..=1800).contains(&secs_per_km) {
        return None;
    }
    let mins = secs_per_km / 60;
    let secs = secs_per_km % 60;
    Some(format!("{mins}:{secs:02}/km"))
}

/// Format elapsed seconds as `MM:SS` or `H:MM:SS`.
#[must_use]
pub fn format_mm_ss(total_secs: i64) -> String {
    let abs = total_secs.unsigned_abs();
    let hours = abs / 3600;
    let mins = (abs % 3600) / 60;
    let secs = abs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins:02}:{secs:02}")
    }
}

/// Format an aligned sample's concise timing label (e.g. `09:03 (+23:00)`, `09:43 (+05:00 post)`).
#[must_use]
pub fn format_sample_timing(sample: &AlignedLactateSample) -> String {
    let phase_part = match sample.phase {
        LactatePhase::PreWorkout { seconds_before } => {
            Some(format!("-{} pre", format_mm_ss(seconds_before)))
        }
        LactatePhase::InWorkout { elapsed_s } => Some(format!("+{}", format_mm_ss(elapsed_s))),
        LactatePhase::PostWorkout { seconds_after } => {
            Some(format!("+{} post", format_mm_ss(seconds_after)))
        }
        LactatePhase::Unaligned => None,
    };

    match (sample.local_time_hhmm.as_deref(), phase_part) {
        (Some(hhmm), Some(phase)) => format!("{hhmm} ({phase})"),
        (Some(hhmm), None) => hhmm.to_string(),
        (None, Some(phase)) => phase,
        (None, None) => "Unaligned".to_string(),
    }
}

/// Format the aligned samples into the canonical human- and agent-readable `[Blood Lactate]` block.
#[must_use]
pub fn format_lactate_block(device: Option<&str>, samples: &[AlignedLactateSample]) -> String {
    let mut lines = Vec::with_capacity(samples.len() + 3);
    lines.push(LACTATE_BLOCK_START.to_string());
    if let Some(dev) = sanitize_device(device) {
        lines.push(format!("device: {dev}"));
    }
    for sample in samples {
        let mut meta = Vec::new();
        if let Some(phase_token) = match sample.phase {
            LactatePhase::PreWorkout { seconds_before } => {
                Some(format!("-{} pre", format_mm_ss(seconds_before)))
            }
            LactatePhase::InWorkout { elapsed_s } => Some(format!("+{}", format_mm_ss(elapsed_s))),
            LactatePhase::PostWorkout { seconds_after } => {
                Some(format!("+{} post", format_mm_ss(seconds_after)))
            }
            LactatePhase::Unaligned => None,
        } {
            meta.push(phase_token);
        }
        if let Some(idx) = sample.interval_index {
            let mut int_part = format!("Int #{idx}");
            if let Some(label) = sample.interval_label.as_deref() {
                int_part.push(' ');
                int_part.push_str(label);
            }
            if let Some(offset) = sample.post_rep_offset_s
                && offset > 0
            {
                int_part.push_str(&format!(" +{offset}s post-rep"));
            }
            meta.push(int_part);
        }
        if let Some(hr) = sample.hr_bpm {
            meta.push(format!("HR {hr} bpm"));
        }
        if let Some(out) = sample.pace_or_power.as_deref() {
            meta.push(out.to_string());
        }

        let prefix = match (sample.local_time_hhmm.as_deref(), meta.is_empty()) {
            (Some(hhmm), false) => format!("{hhmm} ({})", meta.join(" | ")),
            (Some(hhmm), true) => hhmm.to_string(),
            (None, false) => meta.join(" | "),
            (None, true) => "sample".to_string(),
        };

        let mut line = format!("- {prefix}: {:.1} mmol/L", sample.mmol_l);
        if let Some(note) = sample.note.as_deref() {
            line.push_str(&format!(" [{note}]"));
        }
        lines.push(line);
    }
    lines.push(LACTATE_BLOCK_END.to_string());
    lines.join("\n")
}

/// Strip an existing `[Blood Lactate] ... [/Blood Lactate]` block from an activity description,
/// returning the remaining athlete notes (trimmed), or `None` if nothing else remains.
#[must_use]
pub fn strip_lactate_block(description: &str) -> Option<String> {
    let trimmed = description.trim();
    if trimmed.is_empty() {
        return None;
    }
    let Some(start_idx) = trimmed.find(LACTATE_BLOCK_START) else {
        return Some(trimmed.to_string());
    };
    let after_start = start_idx + LACTATE_BLOCK_START.len();
    let end_idx = trimmed[after_start..]
        .find(LACTATE_BLOCK_END)
        .map(|rel| after_start + rel + LACTATE_BLOCK_END.len())
        .unwrap_or(trimmed.len());

    let before = trimmed[..start_idx].trim();
    let after = trimmed[end_idx..].trim();
    match (before.is_empty(), after.is_empty()) {
        (true, true) => None,
        (false, true) => Some(before.to_string()),
        (true, false) => Some(after.to_string()),
        (false, false) => Some(format!("{before}\n\n{after}")),
    }
}

/// Insert or replace the `[Blood Lactate]` block in an activity description while preserving
/// existing athlete notes and optionally appending a new general note.
#[must_use]
pub fn upsert_lactate_block(
    existing_description: Option<&str>,
    lactate_block: Option<&str>,
    extra_note: Option<&str>,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(existing_notes) = existing_description.and_then(strip_lactate_block) {
        parts.push(existing_notes);
    }
    if let Some(note) = extra_note.map(str::trim).filter(|s| !s.is_empty()) {
        // Avoid duplicating identical note text on replay/retry.
        if !parts.iter().any(|existing| existing.contains(note)) {
            parts.push(note.to_string());
        }
    }
    if let Some(block) = lactate_block.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(block.to_string());
    }
    parts.join("\n\n")
}

/// Merge new formatted lactate lines with an existing `[Blood Lactate]` block, avoiding exact duplicates.
#[must_use]
pub fn merge_lactate_blocks(existing_description: Option<&str>, new_block: &str) -> String {
    let Some(existing_raw) = existing_description.and_then(extract_raw_lactate_block) else {
        return new_block.to_string();
    };
    let existing_parsed = parse_lactate_block(existing_raw, LactateSource::DescriptionBlock);
    let new_parsed = parse_lactate_block(new_block, LactateSource::DescriptionBlock);

    let device = new_parsed
        .as_ref()
        .and_then(|s| s.device.clone())
        .or_else(|| existing_parsed.as_ref().and_then(|s| s.device.clone()));

    let mut sample_lines: Vec<String> = Vec::new();
    for raw_block in [existing_raw, new_block] {
        for line in raw_block.lines().map(str::trim) {
            if line.starts_with("- ") && !sample_lines.iter().any(|l| l == line) {
                sample_lines.push(line.to_string());
            }
        }
    }

    let mut out = Vec::with_capacity(sample_lines.len() + 3);
    out.push(LACTATE_BLOCK_START.to_string());
    if let Some(dev) = device {
        out.push(format!("device: {dev}"));
    }
    out.extend(sample_lines);
    out.push(LACTATE_BLOCK_END.to_string());
    out.join("\n")
}

/// Parse a `[Blood Lactate] ... [/Blood Lactate]` block into a [`LactateSummary`].
#[must_use]
pub fn parse_lactate_block(text: &str, source: LactateSource) -> Option<LactateSummary> {
    let block = extract_raw_lactate_block(text)?;
    let mut device: Option<String> = None;
    let mut samples: Vec<RecordedLactateSample> = Vec::new();

    for line in block.lines().map(str::trim) {
        if line == LACTATE_BLOCK_START || line == LACTATE_BLOCK_END || line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("device:") {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                device = Some(trimmed.to_string());
            }
            continue;
        }
        if let Some(parsed) = parse_lactate_sample_line(line) {
            samples.push(parsed);
        }
    }

    build_summary(source, device, samples)
}

/// Extract blood lactate readings from an activity using all available sources:
/// 1. `[Blood Lactate]` block in `workout_detail["description"]`
/// 2. `[Blood Lactate]` block in activity comments (`messages`)
/// 3. Native Intervals.icu interval lactate fields (`average_lactate`, `max_lactate`)
/// 4. Native Intervals.icu `lactate` stream
#[must_use]
pub fn extract_lactate_summary(
    workout_detail: Option<&Value>,
    intervals: Option<&Value>,
    streams: Option<&Value>,
    messages: &[ActivityMessage],
) -> Option<LactateSummary> {
    if let Some(desc) = workout_detail
        .and_then(|d| d.get("description"))
        .and_then(Value::as_str)
        && let Some(summary) = parse_lactate_block(desc, LactateSource::DescriptionBlock)
    {
        return Some(summary);
    }

    for msg in messages.iter().rev().filter(|m| m.deleted.is_none()) {
        if let Some(content) = msg.content.as_deref()
            && let Some(summary) = parse_lactate_block(content, LactateSource::CommentBlock)
        {
            return Some(summary);
        }
    }

    if let Some(summary) = extract_native_interval_lactate(intervals) {
        return Some(summary);
    }

    extract_native_stream_lactate(streams)
}

fn extract_raw_lactate_block(text: &str) -> Option<&str> {
    let start_idx = text.find(LACTATE_BLOCK_START)?;
    let after_start = start_idx + LACTATE_BLOCK_START.len();
    let end_idx = text[after_start..]
        .find(LACTATE_BLOCK_END)
        .map(|rel| after_start + rel + LACTATE_BLOCK_END.len())?;
    Some(&text[start_idx..end_idx])
}

fn parse_lactate_sample_line(line: &str) -> Option<RecordedLactateSample> {
    let body = line.strip_prefix("- ")?.trim();
    let (left, right) = body.rsplit_once(": ")?;
    let (mmol_part, note) = if let Some((before_note, rest)) = right.split_once(" [") {
        let note_text = rest.strip_suffix(']').unwrap_or(rest).trim();
        (
            before_note.trim(),
            (!note_text.is_empty()).then(|| note_text.to_string()),
        )
    } else {
        (right.trim(), None)
    };

    let numeric = mmol_part
        .strip_suffix("mmol/L")
        .or_else(|| mmol_part.strip_suffix("mmol/l"))?
        .trim();
    let mmol_l: f64 = numeric.parse().ok()?;
    if validate_lactate_mmol(mmol_l).is_err() {
        return None;
    }

    let (timing, context) = split_timing_and_context(left.trim());
    Some(RecordedLactateSample {
        mmol_l,
        timing,
        context,
        note,
    })
}

fn split_timing_and_context(left: &str) -> (String, Option<String>) {
    if let Some((hhmm, rest)) = left.split_once(" (") {
        let inside = rest.strip_suffix(')').unwrap_or(rest);
        let parts: Vec<&str> = inside.split(" | ").map(str::trim).collect();
        if let Some((first, tail)) = parts.split_first() {
            let is_phase = first.starts_with('+') || first.starts_with('-');
            if is_phase {
                let timing = format!("{} ({first})", hhmm.trim());
                let ctx = (!tail.is_empty()).then(|| tail.join(" | "));
                return (timing, ctx);
            }
            return (hhmm.trim().to_string(), Some(parts.join(" | ")));
        }
    }
    let parts: Vec<&str> = left.split(" | ").map(str::trim).collect();
    if parts.len() > 1 {
        return (parts[0].to_string(), Some(parts[1..].join(" | ")));
    }
    (left.to_string(), None)
}

fn extract_native_interval_lactate(intervals_payload: Option<&Value>) -> Option<LactateSummary> {
    let list = extract_raw_interval_slice(intervals_payload)?;
    let mut samples = Vec::new();
    for (idx, item) in list.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let mmol = obj
            .get("average_lactate")
            .or_else(|| obj.get("max_lactate"))
            .and_then(Value::as_f64)
            .filter(|v| validate_lactate_mmol(*v).is_ok());
        let Some(mmol_l) = mmol else {
            continue;
        };
        let timing = obj
            .get("start_time")
            .and_then(value_as_i64)
            .map(|s| format!("+{}", format_mm_ss(s)))
            .unwrap_or_else(|| format!("Int #{}", idx + 1));
        let mut ctx_parts = vec![format!("Int #{}", idx + 1)];
        if let Some(label) = obj
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            ctx_parts[0] = format!("Int #{} {label}", idx + 1);
        }
        if let Some(hr) = obj
            .get("average_heartrate")
            .and_then(Value::as_f64)
            .filter(|v| *v > 0.0)
        {
            ctx_parts.push(format!("HR {} bpm", hr.round() as u32));
        }
        samples.push(RecordedLactateSample {
            mmol_l,
            timing,
            context: Some(ctx_parts.join(" | ")),
            note: None,
        });
    }
    build_summary(LactateSource::NativeIntervals, None, samples)
}

fn extract_native_stream_lactate(streams: Option<&Value>) -> Option<LactateSummary> {
    let obj = streams?.as_object()?;
    let lac = obj.get("lactate")?.as_array()?;
    let times = obj.get("time").and_then(Value::as_array);
    let mut samples = Vec::new();
    for (i, val) in lac.iter().enumerate() {
        let Some(mmol_l) = val.as_f64().filter(|v| validate_lactate_mmol(*v).is_ok()) else {
            continue;
        };
        let timing = times
            .and_then(|t| t.get(i))
            .and_then(Value::as_f64)
            .map(|s| format!("+{}", format_mm_ss(s.round() as i64)))
            .unwrap_or_else(|| format!("Sample #{}", samples.len() + 1));
        samples.push(RecordedLactateSample {
            mmol_l,
            timing,
            context: None,
            note: None,
        });
        if samples.len() >= MAX_LACTATE_SAMPLES {
            break;
        }
    }
    build_summary(LactateSource::NativeStream, None, samples)
}

fn build_summary(
    source: LactateSource,
    device: Option<String>,
    samples: Vec<RecordedLactateSample>,
) -> Option<LactateSummary> {
    if samples.is_empty() {
        return None;
    }
    let mut min_mmol = f64::INFINITY;
    let mut max_mmol = f64::NEG_INFINITY;
    for s in &samples {
        if s.mmol_l < min_mmol {
            min_mmol = s.mmol_l;
        }
        if s.mmol_l > max_mmol {
            max_mmol = s.mmol_l;
        }
    }
    Some(LactateSummary {
        source,
        device,
        samples,
        min_mmol_l: min_mmol,
        max_mmol_l: max_mmol,
    })
}

fn extract_raw_interval_slice(intervals_payload: Option<&Value>) -> Option<&[Value]> {
    let value = intervals_payload?;
    if let Some(arr) = value.as_array() {
        return Some(arr.as_slice());
    }
    value
        .as_object()?
        .get("icu_intervals")?
        .as_array()
        .map(Vec::as_slice)
}

fn value_as_i64(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        value
            .as_f64()
            .filter(|v| v.is_finite())
            .map(|v| v.round() as i64)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_lactate_physiological_bounds() {
        assert_eq!(validate_lactate_mmol(0.1).unwrap(), 0.1);
        assert_eq!(validate_lactate_mmol(7.5).unwrap(), 7.5);
        assert_eq!(validate_lactate_mmol(15.3).unwrap(), 15.3);
        assert_eq!(validate_lactate_mmol(30.0).unwrap(), 30.0);
        assert!(validate_lactate_mmol(0.05).is_err());
        assert!(validate_lactate_mmol(30.1).is_err());
        assert!(validate_lactate_mmol(f64::NAN).is_err());
        assert!(validate_lactate_mmol(f64::INFINITY).is_err());
    }

    #[test]
    fn parses_meter_csv_iso_eu_and_clock_timestamps() {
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
        assert!(parse_sample_timestamp("not-a-time", day).is_err());
    }

    #[test]
    fn aligns_real_csv_samples_with_post_rep_attribution_and_post_workout_clearance() {
        // Simulates a 55-minute run starting 08:40 with work reps and a post-workout clearance reading at 09:43.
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

        // Reverse chronological order as exported by the user's meter CSV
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
                timestamp: Some("12/07/2026 09:03".to_string()), // 08:40 + 23:00 = 1380s -> 30s into recovery after Rep 1 (ends 1350s)
                elapsed_s: None,
                interval_index: None,
                note: None,
            },
        ];

        let aligned = align_lactate_samples(&samples, &ctx, None, 0).unwrap();
        assert_eq!(aligned.len(), 3);

        // Sorted chronologically: 09:03, 09:30, 09:43
        assert_eq!(aligned[0].mmol_l, 7.5);
        assert_eq!(
            aligned[0].phase,
            LactatePhase::InWorkout { elapsed_s: 1380 }
        );
        assert_eq!(aligned[0].interval_index, Some(2)); // Attributed back to WORK Rep 1!
        assert_eq!(aligned[0].post_rep_offset_s, Some(30));
        assert_eq!(aligned[0].hr_bpm, Some(171));
        assert_eq!(aligned[0].pace_or_power.as_deref(), Some("4:00/km"));

        assert_eq!(aligned[1].mmol_l, 6.3);
        assert_eq!(
            aligned[1].phase,
            LactatePhase::InWorkout { elapsed_s: 3000 }
        );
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
        let samples = vec![LactateSampleInput {
            mmol_l: 4.1,
            timestamp: None,
            elapsed_s: Some(600),
            interval_index: None,
            note: None,
        }];

        let aligned = align_lactate_samples(&samples, &ctx, Some(&streams), 0).unwrap();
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
        let samples = vec![LactateSampleInput {
            mmol_l: 3.2,
            timestamp: Some("2026-12-07T11:30:00".to_string()),
            elapsed_s: None,
            interval_index: None,
            note: None,
        }];
        let aligned = align_lactate_samples(&samples, &ctx, None, 0).unwrap();
        assert!(!aligned[0].warnings.is_empty());
    }

    #[test]
    fn formats_and_round_trips_lactate_block_while_preserving_athlete_notes() {
        let aligned = vec![
            AlignedLactateSample {
                mmol_l: 7.5,
                local_time_hhmm: Some("09:03".to_string()),
                phase: LactatePhase::InWorkout { elapsed_s: 1380 },
                interval_index: Some(2),
                interval_label: Some("Rep 1".to_string()),
                post_rep_offset_s: Some(30),
                hr_bpm: Some(171),
                pace_or_power: Some("4:00/km".to_string()),
                note: None,
                warnings: vec![],
            },
            AlignedLactateSample {
                mmol_l: 2.5,
                local_time_hhmm: Some("09:43".to_string()),
                phase: LactatePhase::PostWorkout { seconds_after: 480 },
                interval_index: None,
                interval_label: None,
                post_rep_offset_s: None,
                hr_bpm: None,
                pace_or_power: None,
                note: Some("cooldown".to_string()),
                warnings: vec![],
            },
        ];

        let block = format_lactate_block(Some("EN31025110264"), &aligned);
        let updated = upsert_lactate_block(Some("Felt strong on the track."), Some(&block), None);
        assert!(updated.starts_with("Felt strong on the track."));
        assert!(updated.contains("[Blood Lactate]"));

        // Re-running upsert replaces the block cleanly without duplication
        let updated_again = upsert_lactate_block(Some(&updated), Some(&block), None);
        assert_eq!(updated_again.matches("[Blood Lactate]").count(), 1);
        assert_eq!(
            strip_lactate_block(&updated_again).as_deref(),
            Some("Felt strong on the track.")
        );

        let parsed = parse_lactate_block(&updated_again, LactateSource::DescriptionBlock).unwrap();
        assert_eq!(parsed.device.as_deref(), Some("EN31025110264"));
        assert_eq!(parsed.samples.len(), 2);
        assert_eq!(parsed.min_mmol_l, 2.5);
        assert_eq!(parsed.max_mmol_l, 7.5);
        assert_eq!(parsed.samples[0].mmol_l, 7.5);
        assert_eq!(parsed.samples[0].timing, "09:03 (+23:00)");
        assert!(
            parsed.samples[0]
                .context
                .as_deref()
                .unwrap()
                .contains("Int #2 Rep 1 +30s post-rep")
        );
        assert_eq!(parsed.samples[1].note.as_deref(), Some("cooldown"));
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
                { "start_time": 600, "average_lactate": 3.8, "average_heartrate": 162.0, "label": "LT1" }
            ]
        });
        let from_intervals =
            extract_lactate_summary(None, Some(&native_intervals), None, &[]).unwrap();
        assert_eq!(from_intervals.source, LactateSource::NativeIntervals);
        assert_eq!(from_intervals.samples[0].mmol_l, 3.8);

        let native_streams = json!({
            "time": [0, 300, 600],
            "lactate": [null, 2.1, 4.4]
        });
        let from_stream = extract_lactate_summary(None, None, Some(&native_streams), &[]).unwrap();
        assert_eq!(from_stream.source, LactateSource::NativeStream);
        assert_eq!(from_stream.samples.len(), 2);
        assert_eq!(from_stream.max_mmol_l, 4.4);
    }
}
