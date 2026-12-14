//! Multi-source blood lactate readback from activity descriptions, comments, intervals, and streams.

use intervals_icu_client::ActivityMessage;
use serde_json::Value;

use super::{
    LactateSource, LactateSummary, MAX_LACTATE_SAMPLES, RecordedLactateSample, build_summary,
    extract_raw_interval_slice, format_mm_ss, parse_lactate_block, validate_lactate_mmol,
    value_as_i64,
};

/// Extract blood lactate readings from an activity using all available sources:
/// 1. `[Blood Lactate]` block in `workout_detail["description"]`
/// 2. `[Blood Lactate]` block in activity comments (`messages`, latest non-deleted first)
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

fn extract_native_interval_lactate(intervals_payload: Option<&Value>) -> Option<LactateSummary> {
    let list = extract_raw_interval_slice(intervals_payload)?;
    let mut samples = Vec::new();
    for (idx, item) in list.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(mmol_l) = obj
            .get("average_lactate")
            .or_else(|| obj.get("max_lactate"))
            .and_then(Value::as_f64)
            .and_then(|v| validate_lactate_mmol(v).ok())
        else {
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
            .filter(|v| *v > 0.0 && v.is_finite())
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
        let Some(mmol_l) = val.as_f64().and_then(|v| validate_lactate_mmol(v).ok()) else {
            continue;
        };
        let timing = times
            .and_then(|t| t.get(i))
            .and_then(Value::as_f64)
            .filter(|s| s.is_finite())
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
