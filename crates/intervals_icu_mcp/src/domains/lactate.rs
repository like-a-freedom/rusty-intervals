//! Blood lactate measurement domain model, invariants, alignment, codec, and readback.
//!
//! Pure domain module (no I/O) following the pathless submodule layout:
//! - `lactate.rs` — value objects, domain invariants, and shared formatting helpers
//! - `lactate/align.rs` — timestamp parsing, interval/post-rep attribution, stream fallback
//! - `lactate/codec.rs` — `[Blood Lactate]` block serialization, parsing, stripping, upsert, merge
//! - `lactate/readback.rs` — multi-source extraction (description, comments, native intervals/streams)

use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

mod align;
mod codec;
mod readback;

pub use align::{
    align_lactate_samples, build_timeline_context, extract_interval_spans,
    parse_activity_start_local, parse_sample_timestamp,
};
pub use codec::{
    format_lactate_block, format_sample_timing, merge_lactate_blocks, parse_lactate_block,
    strip_lactate_block, upsert_lactate_block,
};
pub use readback::extract_lactate_summary;

/// Inclusive lower bound for physiological capillary blood lactate (mmol/L).
pub const MIN_LACTATE_MMOL_L: f64 = 0.1;
/// Inclusive upper bound for physiological capillary blood lactate (mmol/L).
pub const MAX_LACTATE_MMOL_L: f64 = 30.0;
/// Maximum samples accepted in a single annotation call.
pub const MAX_LACTATE_SAMPLES: usize = 50;
/// Maximum absolute meter clock offset in seconds (±12 hours).
pub const MAX_CLOCK_OFFSET_SECS: i64 = 43_200;
/// Maximum character length for a general workout note.
pub const MAX_GENERAL_NOTE_CHARS: usize = 2_000;
/// Maximum character length for a per-sample note.
const MAX_SAMPLE_NOTE_CHARS: usize = 160;
/// Maximum character length for a device identifier.
const MAX_DEVICE_CHARS: usize = 80;
/// Maximum character length for an interval label embedded in a lactate line.
const MAX_INTERVAL_LABEL_CHARS: usize = 64;

/// Opening delimiter for the structured blood lactate block.
pub const LACTATE_BLOCK_START: &str = "[Blood Lactate]";
/// Closing delimiter for the structured blood lactate block.
pub const LACTATE_BLOCK_END: &str = "[/Blood Lactate]";

/// Protected Intervals.icu core activity fields that must never be overwritten via `custom_fields`.
pub const PROTECTED_ACTIVITY_FIELDS: &[&str] = &[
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

/// Raw blood lactate measurement input supplied by an agent.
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

impl LactatePhase {
    /// Canonical signed offset token (e.g., `-05:00 pre`, `+23:00`, `+08:00 post`).
    #[must_use]
    pub fn format_token(self) -> Option<String> {
        match self {
            Self::PreWorkout { seconds_before } => {
                Some(format!("-{} pre", format_mm_ss(seconds_before)))
            }
            Self::InWorkout { elapsed_s } => Some(format!("+{}", format_mm_ss(elapsed_s))),
            Self::PostWorkout { seconds_after } => {
                Some(format!("+{} post", format_mm_ss(seconds_after)))
            }
            Self::Unaligned => None,
        }
    }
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

/// Validate a blood lactate concentration in mmol/L, rounded to 0.01 mmol/L precision.
pub fn validate_lactate_mmol(mmol_l: f64) -> Result<f64, String> {
    if !mmol_l.is_finite() || !(MIN_LACTATE_MMOL_L..=MAX_LACTATE_MMOL_L).contains(&mmol_l) {
        return Err(format!(
            "Blood lactate value {mmol_l} mmol/L is out of range ({MIN_LACTATE_MMOL_L}..={MAX_LACTATE_MMOL_L} mmol/L)."
        ));
    }
    Ok((mmol_l * 100.0).round() / 100.0)
}

/// Validate a batch of raw lactate sample inputs and meter clock offset before I/O.
pub fn validate_lactate_sample_batch(
    samples: &[LactateSampleInput],
    clock_offset_s: i64,
) -> Result<(), String> {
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
    let sentinel_date = chrono::NaiveDate::from_ymd_opt(2026, 1, 1);
    for (idx, sample) in samples.iter().enumerate() {
        validate_lactate_mmol(sample.mmol_l)
            .map_err(|msg| format!("lactate_samples[{idx}]: {msg}"))?;
        if let Some(iv) = sample.interval_index
            && iv == 0
        {
            return Err(format!(
                "lactate_samples[{idx}].interval_index must be 1-based (>= 1)."
            ));
        }
        if let Some(ts) = sample.timestamp.as_deref() {
            parse_sample_timestamp(ts, sentinel_date)
                .map_err(|msg| format!("lactate_samples[{idx}]: {msg}"))?;
        }
    }
    Ok(())
}

/// Validate a general workout note so it respects length bounds and cannot inject block delimiters.
pub fn validate_general_note(note: &str) -> Result<(), String> {
    if note.chars().count() > MAX_GENERAL_NOTE_CHARS {
        return Err(format!(
            "note exceeds maximum length of {MAX_GENERAL_NOTE_CHARS} characters."
        ));
    }
    if note.contains(LACTATE_BLOCK_START) || note.contains(LACTATE_BLOCK_END) {
        return Err(format!(
            "note cannot contain reserved delimiters '{LACTATE_BLOCK_START}' or '{LACTATE_BLOCK_END}'."
        ));
    }
    Ok(())
}

/// Validate Intervals.icu custom activity fields: clean ASCII keys, no protected system fields, scalar values only.
pub fn validate_custom_activity_fields(fields: &Map<String, Value>) -> Result<(), String> {
    for (key, value) in fields {
        if key.is_empty()
            || key != key.trim()
            || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(format!(
                "Invalid custom_fields key '{key}'. Use untrimmed-free ASCII letters, digits, or underscores."
            ));
        }
        if PROTECTED_ACTIVITY_FIELDS
            .iter()
            .any(|protected| protected.eq_ignore_ascii_case(key))
        {
            return Err(format!(
                "custom_fields cannot overwrite protected core activity field '{key}'."
            ));
        }
        if value.is_object() || value.is_array() {
            return Err(format!(
                "custom_fields['{key}'] must be a scalar value (number, string, boolean, or null)."
            ));
        }
    }
    Ok(())
}

/// Return `true` when an activity detail JSON indicates a Strava-sourced (API read-only) workout.
#[must_use]
pub fn is_strava_source(source: &str) -> bool {
    source.trim().eq_ignore_ascii_case("STRAVA")
}

/// Format a blood lactate concentration preserving hundredths when non-zero (`7.5` -> `"7.5"`, `1.85` -> `"1.85"`).
#[must_use]
pub fn format_mmol_l(mmol_l: f64) -> String {
    let hundredths = (mmol_l * 100.0).round() as i64;
    if hundredths % 10 == 0 {
        format!("{:.1}", hundredths as f64 / 100.0)
    } else {
        format!("{:.2}", hundredths as f64 / 100.0)
    }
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

/// Format sport-appropriate intensity output (pace for running/walking, watts for cycling/other).
#[must_use]
pub(crate) fn format_output_metric(
    speed_mps: Option<f64>,
    watts: Option<f64>,
    is_running: bool,
) -> Option<String> {
    let pace = || speed_mps.and_then(format_pace_per_km);
    let power = || watts.map(|w| format!("{} W", w.round() as u32));
    if is_running {
        pace().or_else(power)
    } else {
        power().or_else(pace)
    }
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

/// Sanitize a single-line optional string to a bounded character length.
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

/// Sanitize a meter device identifier (strips reserved block delimiters).
#[must_use]
pub fn sanitize_device(raw: Option<&str>) -> Option<String> {
    let text = sanitize_inline_text(raw, MAX_DEVICE_CHARS)?;
    let safe = text.replace(['[', ']'], "");
    let trimmed = safe.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Sanitize a per-sample note so square brackets never collide with `[note]` or block delimiters.
#[must_use]
pub fn sanitize_sample_note(raw: Option<&str>) -> Option<String> {
    let text = sanitize_inline_text(raw, MAX_SAMPLE_NOTE_CHARS)?;
    let safe = text.replace('[', "(").replace(']', ")");
    let trimmed = safe.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Sanitize an interval label embedded inside `(timing | Int #N <label> | ...)` metadata.
#[must_use]
pub(crate) fn sanitize_interval_label(raw: Option<&str>) -> Option<String> {
    let text = sanitize_inline_text(raw, MAX_INTERVAL_LABEL_CHARS)?;
    let safe = text
        .replace(" | ", " / ")
        .replace(['|', '(', ')', '[', ']'], " ");
    sanitize_inline_text(Some(&safe), MAX_INTERVAL_LABEL_CHARS)
}

pub(crate) fn extract_raw_interval_slice(intervals_payload: Option<&Value>) -> Option<&[Value]> {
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

pub(crate) fn value_as_i64(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        value
            .as_f64()
            .filter(|v| v.is_finite())
            .map(|v| v.round() as i64)
    })
}

pub(crate) fn build_summary(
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

#[cfg(test)]
#[path = "lactate/tests.rs"]
mod tests;
