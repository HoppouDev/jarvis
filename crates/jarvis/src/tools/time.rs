//! `current_time`: local time, UTC and any offset.

use rig_core::completion::ToolDefinition;
use rig_core::completion::message::ToolName;

pub(crate) const TIME_TOOL: &str = "current_time";

/// A tool rather than a preamble line: a changing preamble would defeat the prompt cache.
pub(super) fn time_tool() -> ToolDefinition {
	ToolDefinition::new(
		ToolName::new(TIME_TOOL).expect("non-empty tool name"),
		"The current date, time and weekday: the user's local time with its UTC offset, \
		 and UTC. Pass utc_offset (such as +09:00 or -5) for the time at that offset too. \
		 Use it for any question about the date or time instead of guessing.",
		serde_json::json!({
			"type": "object",
			"properties": {"utc_offset": {"type": "string", "description": "Optional offset from UTC, such as +05:30"}},
			"additionalProperties": false
		}),
	)
}

const TIME_FORMAT: &str = "%A %-d %B %Y, %H:%M:%S";

/// Local time and UTC, plus the time at `offset` when one is given.
pub(super) fn time_report(now: chrono::DateTime<chrono::Utc>, offset: Option<&str>) -> String {
	let local = now.with_timezone(&chrono::Local);
	let mut text = format!(
		"Local: {} (UTC{}). UTC: {}.",
		local.format(TIME_FORMAT),
		local.format("%:z"),
		now.format(TIME_FORMAT)
	);
	if let Some(raw) = offset.map(str::trim).filter(|raw| !raw.is_empty()) {
		match parse_offset(raw) {
			Some(offset) => text.push_str(&format!(
				" At UTC{offset}: {}.",
				now.with_timezone(&offset).format(TIME_FORMAT)
			)),
			None => text.push_str(&format!(" {raw:?} is not a UTC offset such as +05:30.")),
		}
	}
	text
}

/// "+5", "-08:00", "UTC+5:30", "GMT-3" or "+0530" as a fixed offset.
fn parse_offset(text: &str) -> Option<chrono::FixedOffset> {
	let upper = text.trim().to_ascii_uppercase();
	let rest = ["UTC", "GMT"]
		.iter()
		.find_map(|prefix| upper.strip_prefix(prefix))
		.unwrap_or(&upper)
		.trim();
	if rest.is_empty() || rest == "Z" {
		return chrono::FixedOffset::east_opt(0);
	}
	let (sign, digits) = match (rest.strip_prefix('+'), rest.strip_prefix('-')) {
		(Some(digits), _) => (1, digits),
		(_, Some(digits)) => (-1, digits),
		_ => (1, rest),
	};
	let (hours, minutes) = match digits.split_once(':') {
		Some(parts) => parts,
		None if digits.len() == 4 && digits.is_ascii() => digits.split_at(2),
		None => (digits, "0"),
	};
	// `parse` alone would accept a second sign, as in "++5".
	let number = |part: &str| -> Option<i32> {
		part.bytes()
			.all(|b| b.is_ascii_digit())
			.then(|| part.parse().ok())?
	};
	let (hours, minutes) = (number(hours)?, number(minutes)?);
	if hours > 14 || minutes >= 60 {
		return None;
	}
	chrono::FixedOffset::east_opt(sign * (hours * 3600 + minutes * 60))
}

#[test]
fn reports_local_utc_and_any_offset() {
	use chrono::TimeZone;
	let now = chrono::Utc
		.with_ymd_and_hms(2026, 11, 25, 20, 30, 0)
		.unwrap();
	let text = time_report(now, Some("+09:00"));
	assert!(
		text.contains("UTC: Wednesday 25 November 2026, 20:30:00."),
		"{text}"
	);
	assert!(
		text.contains("At UTC+09:00: Thursday 26 November 2026, 05:30:00."),
		"{text}"
	);
	assert!(
		text.starts_with("Local: ") && text.contains("(UTC"),
		"{text}"
	);
	for (raw, seconds) in [
		("+5", 5 * 3600),
		("UTC-08:00", -8 * 3600),
		("gmt+5:30", 5 * 3600 + 1800),
		("-0330", -(3 * 3600 + 1800)),
		("UTC", 0),
	] {
		assert_eq!(
			parse_offset(raw).unwrap().local_minus_utc(),
			seconds,
			"{raw}"
		);
	}
	for bad in ["Tokyo", "+15", "+5:75", "++5", "+", "−5"] {
		assert!(parse_offset(bad).is_none(), "{bad}");
	}
	assert!(time_report(now, Some("Tokyo")).contains("is not a UTC offset"));
}
