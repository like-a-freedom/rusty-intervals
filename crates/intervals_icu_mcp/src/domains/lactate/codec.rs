//! Formatting, parsing, stripping, upsert, and merge codec for `[Blood Lactate]` blocks.

use super::{
    AlignedLactateSample, LACTATE_BLOCK_END, LACTATE_BLOCK_START, LactateSource, LactateSummary,
    RecordedLactateSample, build_summary, format_mmol_l, sanitize_device, validate_lactate_mmol,
};

/// Format an aligned sample's concise timing label (e.g., `09:03 (+23:00)`, `09:43 (+05:00 post)`).
#[must_use]
pub fn format_sample_timing(sample: &AlignedLactateSample) -> String {
    match (
        sample.local_time_hhmm.as_deref(),
        sample.phase.format_token(),
    ) {
        (Some(hhmm), Some(phase)) => format!("{hhmm} ({phase})"),
        (Some(hhmm), None) => hhmm.to_string(),
        (None, Some(phase)) => phase,
        (None, None) => "Unaligned".to_string(),
    }
}

/// Format aligned samples into the canonical human- and agent-readable `[Blood Lactate]` block.
#[must_use]
pub fn format_lactate_block(device: Option<&str>, samples: &[AlignedLactateSample]) -> String {
    let mut lines = Vec::with_capacity(samples.len() + 3);
    lines.push(LACTATE_BLOCK_START.to_string());
    if let Some(dev) = sanitize_device(device) {
        lines.push(format!("device: {dev}"));
    }
    for sample in samples {
        let mut meta = Vec::new();
        if let Some(phase_token) = sample.phase.format_token() {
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

        let mut line = format!("- {prefix}: {} mmol/L", format_mmol_l(sample.mmol_l));
        if let Some(note) = sample.note.as_deref() {
            line.push_str(&format!(" [{note}]"));
        }
        lines.push(line);
    }
    lines.push(LACTATE_BLOCK_END.to_string());
    lines.join("\n")
}

/// Strip all complete `[Blood Lactate] ... [/Blood Lactate]` blocks from an activity description,
/// returning the remaining athlete notes (trimmed), or `None` if nothing else remains.
///
/// Unclosed `[Blood Lactate]` markers without a matching `[/Blood Lactate]` are left untouched
/// so manual athlete prose is never accidentally truncated.
#[must_use]
pub fn strip_lactate_block(description: &str) -> Option<String> {
    let mut current = description.trim().to_string();
    let mut search_from = 0usize;
    while let Some(rel_start) = current[search_from..].find(LACTATE_BLOCK_START) {
        let start_idx = search_from + rel_start;
        let after_start = start_idx + LACTATE_BLOCK_START.len();
        let Some(rel_end) = current[after_start..].find(LACTATE_BLOCK_END) else {
            break;
        };
        let end_idx = after_start + rel_end + LACTATE_BLOCK_END.len();

        let before = current[..start_idx].trim();
        let after = current[end_idx..].trim();
        current = match (before.is_empty(), after.is_empty()) {
            (true, true) => String::new(),
            (false, true) => before.to_string(),
            (true, false) => after.to_string(),
            (false, false) => format!("{before}\n\n{after}"),
        };
        search_from = 0;
    }
    (!current.is_empty()).then_some(current)
}

/// Insert or replace the `[Blood Lactate]` block in an activity description while preserving
/// existing athlete notes and optionally appending a new general note (deduped by exact paragraph).
///
/// When `lactate_block` is `None`, any existing `[Blood Lactate]` block in `existing_description`
/// is preserved untouched so note-only updates never erase previously recorded lactate samples.
#[must_use]
pub fn upsert_lactate_block(
    existing_description: Option<&str>,
    lactate_block: Option<&str>,
    extra_note: Option<&str>,
) -> String {
    let preserved_block = if lactate_block.is_none() {
        existing_description.and_then(extract_raw_lactate_block)
    } else {
        None
    };

    let mut parts: Vec<String> = Vec::new();
    if let Some(existing_notes) = existing_description.and_then(strip_lactate_block) {
        parts.push(existing_notes);
    }
    if let Some(note) = extra_note.map(str::trim).filter(|s| !s.is_empty()) {
        let already_present = parts
            .iter()
            .flat_map(|section| section.split("\n\n"))
            .any(|paragraph| paragraph.trim() == note);
        if !already_present {
            parts.push(note.to_string());
        }
    }
    let effective_block = lactate_block
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(preserved_block);
    if let Some(block) = effective_block {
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

pub(crate) fn extract_raw_lactate_block(text: &str) -> Option<&str> {
    let start_idx = text.find(LACTATE_BLOCK_START)?;
    let after_start = start_idx + LACTATE_BLOCK_START.len();
    let end_idx = text[after_start..]
        .find(LACTATE_BLOCK_END)
        .map(|rel| after_start + rel + LACTATE_BLOCK_END.len())?;
    Some(&text[start_idx..end_idx])
}

/// Parse one formatted bullet line: `- <timing & context>: <value> mmol/L [<note>]`.
///
/// Strips the optional trailing `[<note>]` *before* splitting on `: ` so notes containing
/// colons (e.g., `[effort: hard, ratio: 1:1]`) round-trip cleanly.
fn parse_lactate_sample_line(line: &str) -> Option<RecordedLactateSample> {
    let body = line.strip_prefix("- ")?.trim();

    let (without_note, note) = if let Some(stripped_end) = body.strip_suffix(']')
        && let Some((prefix, note_body)) = stripped_end.rsplit_once(" [")
    {
        let trimmed_note = note_body.trim();
        (
            prefix.trim(),
            (!trimmed_note.is_empty()).then(|| trimmed_note.to_string()),
        )
    } else {
        (body, None)
    };

    let (left, mmol_part) = without_note.rsplit_once(": ")?;
    let numeric = mmol_part
        .trim()
        .strip_suffix("mmol/L")
        .or_else(|| mmol_part.trim().strip_suffix("mmol/l"))?
        .trim();
    let raw_mmol: f64 = numeric.parse().ok()?;
    let mmol_l = validate_lactate_mmol(raw_mmol).ok()?;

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
