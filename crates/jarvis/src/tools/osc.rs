//! `osc_query`, `osc_send`, `get_height`, `set_height`, `press` and
//! `gogoloco_flight`: VRChat over the host's OSC connection.

use std::time::Duration;

use rig_core::completion::ToolDefinition;
use rig_core::completion::message::ToolName;
use serde_json::{Map, Value};

use crate::{Osc, OscValue};

pub(super) const OSC_QUERY_TOOL: &str = "osc_query";
pub(super) const OSC_SEND_TOOL: &str = "osc_send";
pub(super) const SET_HEIGHT_TOOL: &str = "set_height";
pub(super) const GET_HEIGHT_TOOL: &str = "get_height";
pub(super) const PRESS_TOOL: &str = "press";
pub(super) const FLIGHT_TOOL: &str = "gogoloco_flight";

/// GoGoLoco's flight: 1 flies, 0 lands.
const FLIGHT: &str = "/avatar/parameters/Go/Float";

/// VRChat's OSC input buttons Jarvis may press (`/input/<name>`, 1 to press, 0 to
/// release). Not the panic button (Safe Mode) or the hand actions.
const BUTTONS: [&str; 12] = [
	"Jump",
	"Voice",
	"Run",
	"MoveForward",
	"MoveBackward",
	"MoveLeft",
	"MoveRight",
	"LookLeft",
	"LookRight",
	"ComfortLeft",
	"ComfortRight",
	"QuickMenuToggleLeft",
];

/// The longest hold, within the tool's 20 s timeout.
const MOST_SECONDS: f64 = 5.0;

pub(super) fn osc_tools() -> [ToolDefinition; 6] {
	let name = |name| ToolName::new(name).expect("non-empty tool name");
	[
		ToolDefinition::new(
			name(OSC_QUERY_TOOL),
			"Read values from VRChat over OSCQuery as `path type = value` lines, such as \
			 the user's avatar parameters (path /avatar/parameters). Use it to learn a \
			 parameter's exact name, type and current value before changing it.",
			serde_json::json!({
				"type": "object",
				"properties": {"path": {"type": "string", "description": "OSCQuery path, such as /avatar/parameters"}},
				"required": ["path"],
				"additionalProperties": false
			}),
		),
		ToolDefinition::new(
			name(OSC_SEND_TOOL),
			"Send one OSC message to VRChat, such as setting an avatar parameter at \
			 /avatar/parameters/<Name>. The value is converted to the parameter's declared \
			 type. The result reports the value VRChat holds afterwards, so there is no need \
			 to check again. Only change what the user asked for. An accepted value does not \
			 prove the avatar visibly changed, so say which parameter you set, never that the \
			 effect happened.",
			serde_json::json!({
				"type": "object",
				"properties": {
					"address": {"type": "string", "description": "OSC address starting with /"},
					"value": {"type": ["boolean", "number", "string"]}
				},
				"required": ["address", "value"],
				"additionalProperties": false
			}),
		),
		ToolDefinition::new(
			name(SET_HEIGHT_TOOL),
			"Set the user's avatar eye height in metres, within the world's limits.",
			serde_json::json!({
				"type": "object",
				"properties": {"height": {"type": "number", "description": "Eye height in metres"}},
				"required": ["height"],
				"additionalProperties": false
			}),
		),
		ToolDefinition::new(
			name(PRESS_TOOL),
			"Press one of VRChat's input buttons, holding it for `seconds` (0.1 by \
			 default, at most 5): Jump jumps; Voice toggles the user's mute (with \
			 toggle voice on); Move*/Look* walk or turn while held; Run runs while held \
			 with a move; ComfortLeft/ComfortRight snap-turn once; \
			 QuickMenuToggleLeft opens or closes the quick menu.",
			serde_json::json!({
				"type": "object",
				"properties": {
					"button": {"type": "string", "enum": BUTTONS},
					"seconds": {"type": "number"}
				},
				"required": ["button"],
				"additionalProperties": false
			}),
		),
		ToolDefinition::new(
			name(FLIGHT_TOOL),
			"Turn GoGoLoco flight on or off on the user's avatar. It only works while \
			 the user has VRChat's face mirror or personal mirror open, which Jarvis \
			 can't see: first ask_user whether one is open (or to open one), and pass \
			 mirror_open true only after they say yes in this conversation.",
			serde_json::json!({
				"type": "object",
				"properties": {
					"on": {"type": "boolean"},
					"mirror_open": {"type": "boolean", "description": "The user said their face or personal mirror is open"}
				},
				"required": ["on", "mirror_open"],
				"additionalProperties": false
			}),
		),
		ToolDefinition::new(
			name(GET_HEIGHT_TOOL),
			"The user's avatar eye height in metres, and the heights this world allows.",
			serde_json::json!({"type": "object", "properties": {}, "additionalProperties": false}),
		),
	]
}

/// `osc_query`: the node at `path` (avatar parameters by default), without VRCFury
/// internals.
pub(super) async fn query(osc: &dyn Osc, path: Option<&str>) -> String {
	osc.query(path.unwrap_or("/avatar/parameters"))
		.await
		.map(|listing| {
			// Internals stay out of sight, so vague requests never reach them.
			let lines: Vec<_> = listing
				.lines()
				.filter(|line| !vrcfury_internal(line.split(' ').next().unwrap_or(line)))
				.collect();
			lines.join("\n")
		})
		.unwrap_or_else(|error| format!("Could not read: {error}"))
}

/// `osc_send`: one value, then what VRChat reports holding.
pub(super) async fn send(osc: &dyn Osc, arguments: &Map<String, Value>) -> String {
	let value = match arguments.get("value") {
		Some(Value::Bool(b)) => OscValue::Bool(*b),
		Some(Value::Number(n)) => match n.as_i64() {
			Some(i) => OscValue::Int(i32::try_from(i).unwrap_or(i32::MAX)),
			None => OscValue::Float(n.as_f64().unwrap_or_default() as f32),
		},
		Some(Value::String(s)) => OscValue::Text(s.clone()),
		_ => return "Missing or unsupported value.".to_owned(),
	};
	let Some(address) = arguments.get("address").and_then(Value::as_str) else {
		return "Missing address.".to_owned();
	};
	if vrcfury_internal(address) {
		return "Could not send: that is a VRCFury internal parameter and must not be changed."
			.to_owned();
	}
	tracing::info!(address, ?value, "Jarvis is sending OSC");
	match osc.send(address, value).await {
		Ok(()) => {
			// VRChat updates OSCQuery a moment later; reporting the new value saves
			// the model a check that could still show the old one.
			tokio::time::sleep(Duration::from_millis(800)).await;
			match osc.query(address).await {
				Ok(now) => format!("Sent. VRChat now reports: {now}"),
				Err(_) => format!("Sent to {address}."),
			}
		}
		Err(error) => format!("Could not send: {error}"),
	}
}

/// `press`: one input button, pressed for `seconds`, then released.
pub(super) async fn press(osc: &dyn Osc, arguments: &Map<String, Value>) -> String {
	let Some(button) = arguments
		.get("button")
		.and_then(Value::as_str)
		.filter(|button| BUTTONS.contains(button))
	else {
		return format!("Missing button: one of {}.", BUTTONS.join(", "));
	};
	let seconds = arguments
		.get("seconds")
		.and_then(Value::as_f64)
		.unwrap_or(0.1)
		.clamp(0.05, MOST_SECONDS);
	let address = format!("/input/{button}");
	if let Err(error) = osc.send(&address, OscValue::Int(1)).await {
		return format!("Could not send: {error}");
	}
	tokio::time::sleep(Duration::from_secs_f64(seconds)).await;
	// Released whatever happens: a held move keeps walking, and an unreleased
	// button ignores its next press.
	match osc.send(&address, OscValue::Int(0)).await {
		Ok(()) => format!("Pressed {button} for {seconds:.1} s."),
		Err(error) => format!("Could not release {button}: {error}"),
	}
}

/// `gogoloco_flight`: `Go/Float` 1 or 0, once the user said a mirror is open.
pub(super) async fn flight(osc: &dyn Osc, arguments: &Map<String, Value>) -> String {
	let Some(on) = arguments.get("on").and_then(Value::as_bool) else {
		return "Missing on.".to_owned();
	};
	if arguments.get("mirror_open").and_then(Value::as_bool) != Some(true) {
		return "Not toggled: GoGoLoco flight needs VRChat's face or personal mirror \
		        open. Ask the user with ask_user to open one, then call again with \
		        mirror_open true."
			.to_owned();
	}
	let listing = match osc.query("/avatar/parameters").await {
		Ok(listing) => listing,
		Err(error) => return format!("Could not read: {error}"),
	};
	if listed(&listing, FLIGHT).is_none() {
		return "Could not toggle: this avatar has no GoGoLoco flight (Go/Float).".to_owned();
	}
	let value = if on { 1.0 } else { 0.0 };
	if let Err(error) = osc.send(FLIGHT, OscValue::Float(value)).await {
		return format!("Could not send: {error}");
	}
	// As `send`: VRChat updates OSCQuery a moment later.
	tokio::time::sleep(Duration::from_millis(800)).await;
	let now = osc.query(FLIGHT).await.unwrap_or_default();
	format!(
		"Set Go/Float to {value} (flight {}). VRChat now reports: {now}",
		if on { "on" } else { "off" }
	)
}

/// `get_height`: the avatar's eye height and the world's limits.
pub(super) async fn get_height(osc: &dyn Osc) -> String {
	match osc.query("/avatar").await {
		Ok(listing) => height_report(&listing),
		Err(error) => format!("Could not read: {error}"),
	}
}

fn height_report(listing: &str) -> String {
	let number = |path| -> Option<f32> { listed(listing, path)?.parse().ok() };
	let Some(height) = number("/avatar/eyeheight") else {
		return "Could not read: VRChat didn't report the height.".to_owned();
	};
	let (min, max) = (
		number("/avatar/eyeheightmin").unwrap_or(0.2),
		number("/avatar/eyeheightmax").unwrap_or(5.0),
	);
	let scaling = if listed(listing, "/avatar/eyeheightscalingallowed") == Some("false") {
		"; this world doesn't allow scaling"
	} else {
		""
	};
	format!("Eye height {height:.2} m (this world allows {min:.2} to {max:.2} m{scaling}).")
}

#[test]
fn reports_height_and_limits() {
	let listing = "/avatar/eyeheight f = [0.735]\n/avatar/eyeheightmax f = [5.0]\n\
		/avatar/eyeheightmin f = [0.2]\n/avatar/eyeheightscalingallowed T = [false]";
	assert_eq!(
		height_report(listing),
		"Eye height 0.74 m (this world allows 0.20 to 5.00 m; this world doesn't allow scaling)."
	);
	assert!(height_report("").starts_with("Could not read"));
}

/// `set_height`: the avatar's eye height, within the world's limits.
pub(super) async fn set_height(osc: &dyn Osc, arguments: &Map<String, Value>) -> String {
	let Some(height) = arguments.get("height").and_then(Value::as_f64) else {
		return "Missing height.".to_owned();
	};
	let listing = match osc.query("/avatar").await {
		Ok(listing) => listing,
		Err(error) => return format!("Could not read: {error}"),
	};
	match clamped_height(&listing, height as f32) {
		Ok(target) => match osc.send("/avatar/eyeheight", OscValue::Float(target)).await {
			Ok(()) => format!("Set the eye height to {target:.2} m."),
			Err(error) => format!("Could not send: {error}"),
		},
		Err(why) => why,
	}
}

/// VRCFury's own bookkeeping, not avatar features: tracking control (`VF<n>_TC_…`)
/// and version markers (`VF_…`, or `VF<n>_` with no name). Changing tracking control
/// can switch off head, hand or foot tracking. Features such as
/// `VF107_Accessories/Pentagram/Enabled` stay usable.
fn vrcfury_internal(address: &str) -> bool {
	let name = address
		.strip_prefix("/avatar/parameters/")
		.unwrap_or(address);
	let Some(rest) = name.strip_prefix("VF") else {
		return false;
	};
	let digits = rest.chars().take_while(char::is_ascii_digit).count();
	let after = &rest[digits..];
	after.starts_with("_TC_") || after == "_" || (digits == 0 && after.starts_with('_'))
}

#[test]
fn only_vrcfury_internals_are_off_limits() {
	for internal in [
		"/avatar/parameters/VF14_TC_current_trackingHead",
		"/avatar/parameters/VF14_TC_VRC_Avatar_Descriptor_trackingHip",
		"/avatar/parameters/VF_1.1336.0",
		"/avatar/parameters/VF_N",
		"/avatar/parameters/VF114_",
	] {
		assert!(vrcfury_internal(internal), "{internal}");
	}
	for feature in [
		"/avatar/parameters/VF107_Accessories/Pentagram/Enabled",
		"/avatar/parameters/Coat",
		"/avatar/parameters/Go/Float",
		"/avatar/parameters/VFX",
	] {
		assert!(!vrcfury_internal(feature), "{feature}");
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

/// `wanted` within the world's limits, or why the avatar can't change size.
fn clamped_height(listing: &str, wanted: f32) -> Result<f32, String> {
	let number = |path| -> Option<f32> { listed(listing, path)?.parse().ok() };
	if listed(listing, "/avatar/eyeheightscalingallowed") == Some("false") {
		return Err("This world doesn't allow avatar scaling.".to_owned());
	}
	let current = number("/avatar/eyeheight").ok_or("VRChat didn't report your height.")?;
	let (min, max) = (
		number("/avatar/eyeheightmin").unwrap_or(0.2),
		number("/avatar/eyeheightmax").unwrap_or(5.0),
	);
	let clamped = wanted.clamp(min, max);
	if (clamped - current).abs() < 0.01 && (wanted - current).abs() >= 0.01 {
		return Err(format!(
			"You're already as {} as this world allows.",
			if wanted > current { "big" } else { "small" }
		));
	}
	Ok(clamped)
}

#[test]
fn heights_stay_within_the_world_limits() {
	let listing = |height: f32, allowed: bool| {
		format!(
			"/avatar/change s = [\"avtr_x\"]\n/avatar/eyeheight f = [{height}]\n\
			 /avatar/eyeheightmax f = [5.0]\n/avatar/eyeheightmin f = [0.2]\n\
			 /avatar/eyeheightscalingallowed T = [{allowed}]"
		)
	};
	assert_eq!(clamped_height(&listing(0.735, true), 1.735), Ok(1.735));
	assert_eq!(clamped_height(&listing(4.5, true), 5.5), Ok(5.0));
	assert_eq!(clamped_height(&listing(0.735, true), -0.265), Ok(0.2));
	assert!(
		clamped_height(&listing(5.0, true), 6.0)
			.unwrap_err()
			.contains("big")
	);
	assert!(
		clamped_height(&listing(0.2, true), -0.8)
			.unwrap_err()
			.contains("small")
	);
	assert!(
		clamped_height(&listing(1.0, false), 2.0)
			.unwrap_err()
			.contains("scaling")
	);
}

/// Records what is sent, for tests; never a live VRChat.
#[cfg(test)]
#[derive(Default)]
struct FakeOsc(std::sync::Mutex<Vec<(String, OscValue)>>, String);

#[cfg(test)]
impl Osc for FakeOsc {
	fn query<'a>(&'a self, _: &'a str) -> crate::BoxFuture<'a, Result<String, String>> {
		Box::pin(async { Ok(self.1.clone()) })
	}

	fn send<'a>(
		&'a self,
		address: &'a str,
		value: OscValue,
	) -> crate::BoxFuture<'a, Result<(), String>> {
		self.0.lock().unwrap().push((address.to_owned(), value));
		Box::pin(async { Ok(()) })
	}
}

#[test]
fn presses_and_releases_only_listed_buttons() {
	let osc = FakeOsc::default();
	let runtime = crate::runtime().unwrap();
	let press = |arguments: Value| runtime.block_on(press(&osc, arguments.as_object().unwrap()));
	assert_eq!(
		press(serde_json::json!({"button": "Jump"})),
		"Pressed Jump for 0.1 s."
	);
	assert!(press(serde_json::json!({"button": "PanicButton"})).starts_with("Missing button"));
	assert_eq!(
		*osc.0.lock().unwrap(),
		[
			("/input/Jump".to_owned(), OscValue::Int(1)),
			("/input/Jump".to_owned(), OscValue::Int(0)),
		]
	);
}

#[test]
fn flies_only_once_the_mirror_is_open() {
	let osc = FakeOsc(
		Default::default(),
		"/avatar/parameters/Go/Float f = [0]".to_owned(),
	);
	let runtime = crate::runtime().unwrap();
	let fly = |arguments: Value| runtime.block_on(flight(&osc, arguments.as_object().unwrap()));
	assert!(fly(serde_json::json!({"on": true, "mirror_open": false})).starts_with("Not toggled"));
	assert!(osc.0.lock().unwrap().is_empty());
	assert!(
		fly(serde_json::json!({"on": true, "mirror_open": true})).starts_with("Set Go/Float to 1")
	);
	assert_eq!(
		*osc.0.lock().unwrap(),
		[(FLIGHT.to_owned(), OscValue::Float(1.0))]
	);
	let without = FakeOsc::default();
	let arguments = serde_json::json!({"on": true, "mirror_open": true});
	assert!(
		runtime
			.block_on(flight(&without, arguments.as_object().unwrap()))
			.contains("no GoGoLoco flight")
	);
}
