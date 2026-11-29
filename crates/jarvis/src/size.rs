//! "Jarvis, inflate" / "Jarvis, deflate", and avatar eye heights within the world's limits.

#[cfg(test)]
use crate::question;
use crate::{Action, Osc, OscValue, Progress};

/// "Jarvis, inflate" / "Jarvis, deflate": a change of avatar eye height in metres.
/// Handled without the model, so they are instant and need no API key.
pub(crate) fn size_command(question: &str) -> Option<f32> {
	let word = question
		.trim()
		.trim_end_matches(|c: char| !c.is_alphanumeric())
		.split_whitespace()
		.collect::<Vec<_>>()
		.join(" ")
		.to_ascii_lowercase();
	match word.as_str() {
		// Whole-command aliases keep Parakeet mishearings out of ordinary dictation.
		"inflate" | "inflates" | "inflated" | "in flight" | "in-flight" => Some(1.0),
		"deflate" | "deflates" | "deflated" | "deflayed" | "defleit" | "de flat" => Some(-1.0),
		_ => None,
	}
}

/// The value of `path` in an `Osc::query` listing (`path type = [value]`).
pub(crate) fn listed<'a>(listing: &'a str, path: &str) -> Option<&'a str> {
	listing.lines().find_map(|line| {
		let rest = line.strip_prefix(path)?.strip_prefix(' ')?;
		let (_, value) = rest.split_once(" = ")?;
		Some(value.trim_start_matches('[').trim_end_matches(']').trim())
	})
}

/// The eye height `delta` metres from the current one within the world's limits,
/// or why the avatar can't change size.
fn resized_height(listing: &str, delta: f32) -> Result<f32, String> {
	clamped_height(listing, |current| current + delta)
}

/// The height `target` picks from the current one, within the world's limits, or
/// why the avatar can't change size.
pub(crate) fn clamped_height(listing: &str, target: impl Fn(f32) -> f32) -> Result<f32, String> {
	let number = |path| -> Option<f32> { listed(listing, path)?.parse().ok() };
	if listed(listing, "/avatar/eyeheightscalingallowed") == Some("false") {
		return Err("This world doesn't allow avatar scaling.".to_owned());
	}
	let current = number("/avatar/eyeheight").ok_or("VRChat didn't report your height.")?;
	let (min, max) = (
		number("/avatar/eyeheightmin").unwrap_or(0.2),
		number("/avatar/eyeheightmax").unwrap_or(5.0),
	);
	let wanted = target(current);
	let clamped = wanted.clamp(min, max);
	if (clamped - current).abs() < 0.01 && (wanted - current).abs() >= 0.01 {
		return Err(format!(
			"You're already as {} as this world allows.",
			if wanted > current { "big" } else { "small" }
		));
	}
	Ok(clamped)
}

pub(crate) async fn resize(
	osc: &dyn Osc,
	delta: f32,
	activity: &dyn Fn(Progress),
) -> anyhow::Result<String> {
	let listing = osc.query("/avatar").await.map_err(anyhow::Error::msg)?;
	let target = match resized_height(&listing, delta) {
		Ok(target) => target,
		// A refusal is the answer, spoken like any other.
		Err(why) => return Ok(why),
	};
	let sent = osc.send("/avatar/eyeheight", OscValue::Float(target)).await;
	let outcome = sent.as_ref().err().map_or("ok", String::as_str);
	activity(Progress::Action(Action::new(
		format!("resize /avatar/eyeheight={target:.2}: {outcome}"),
		format!(
			"Set /avatar/eyeheight to {target:.2} m (a size command, not a model call): {outcome}"
		),
	)));
	sent.map_err(anyhow::Error::msg)?;
	let verb = if delta > 0.0 { "Inflated" } else { "Deflated" };
	Ok(format!("{verb} to {target:.1} meters."))
}

#[test]
pub(crate) fn size_commands_accept_recognition_variants_only_as_whole_jarvis_requests() {
	for (text, delta) in [
		("Jarvis, inflate.", 1.0),
		("Jarvis, inflates.", 1.0),
		("Jarvis inflated!", 1.0),
		("JARVIS, IN FLIGHT?", 1.0),
		("Jarvis, in-flight.", 1.0),
		("Jarvis, in   flight.", 1.0),
		("Jarvis, deflate.", -1.0),
		("Jarvis, deflates.", -1.0),
		("Jarvis, deflated!", -1.0),
		("Jarvis deflayed", -1.0),
		("Jarvis, defleit.", -1.0),
		("Jarvis, de flat.", -1.0),
	] {
		assert_eq!(question(text).and_then(size_command), Some(delta), "{text}");
	}
	for text in [
		"inflate",
		"in flight",
		"deflayed",
		"Jarvisfoo defleit",
		"I told Jarvis to deflate",
		"Jarvis, inflate my balloon",
		"Jarvis, what does defleit mean?",
		"Jarvis, in flight entertainment",
		"Jarvis, don't deflate",
		"Jarvis, inflate or deflate",
	] {
		assert_eq!(question(text).and_then(size_command), None, "{text}");
	}
}

#[test]
fn inflate_and_deflate_change_eye_height_within_limits() {
	assert_eq!(size_command("inflate."), Some(1.0));
	assert_eq!(size_command(" Deflate!"), Some(-1.0));
	assert_eq!(size_command("inflate my balloon"), None);
	let listing = |height: f32, allowed: bool| {
		format!(
			"/avatar/change s = [\"avtr_x\"]\n/avatar/eyeheight f = [{height}]\n\
			 /avatar/eyeheightmax f = [5.0]\n/avatar/eyeheightmin f = [0.2]\n\
			 /avatar/eyeheightscalingallowed T = [{allowed}]"
		)
	};
	assert_eq!(resized_height(&listing(0.735, true), 1.0), Ok(1.735));
	assert_eq!(resized_height(&listing(4.5, true), 1.0), Ok(5.0));
	assert_eq!(resized_height(&listing(0.735, true), -1.0), Ok(0.2));
	assert_eq!(clamped_height(&listing(0.735, true), |_| 10.0), Ok(5.0));
	assert_eq!(clamped_height(&listing(0.735, true), |_| 1.5), Ok(1.5));
	assert!(
		resized_height(&listing(5.0, true), 1.0)
			.unwrap_err()
			.contains("big")
	);
	assert!(
		resized_height(&listing(0.2, true), -1.0)
			.unwrap_err()
			.contains("small")
	);
	assert!(
		resized_height(&listing(1.0, false), 1.0)
			.unwrap_err()
			.contains("scaling")
	);
}
