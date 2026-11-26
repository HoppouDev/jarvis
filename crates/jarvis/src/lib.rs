//! Jarvis: a spoken assistant on any OpenAI-compatible chat API, through rig.
//! A finished sentence that starts with "Jarvis" is a question for it.

use std::sync::{Arc, mpsc};

use std::time::Duration;

use anyhow::Context;

mod fetch;
mod memory;
use rig_core::completion::message::{
	AssistantContent, ToolCall, ToolChoice, ToolName, ToolResultContent,
};
use rig_core::completion::{CompletionRequest, Message, ToolDefinition};
use rig_core::providers::openai::{OpenAI, OpenAIConfig};

/// The VR layer that lets Jarvis see (Linux); the host app installs it.
pub use jarvis_vr_capture as vr_capture;

/// A future the host's [`Osc`] returns.
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// The VRChat OSC connection behind the avatar tools and size commands, supplied
/// by the host app so Jarvis shares its one connection.
pub trait Osc: Send + Sync {
	/// The OSCQuery node at `path` (such as `/avatar/parameters`): one
	/// `path type = value` line per endpoint below it.
	fn query<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<String, String>>;
	/// Sends `value` to an OSC address, typed as its OSCQuery entry declares.
	fn send<'a>(&'a self, address: &'a str, value: OscValue) -> BoxFuture<'a, Result<(), String>>;
}

/// A value for [`Osc::send`].
#[derive(Clone, Debug, PartialEq)]
pub enum OscValue {
	Bool(bool),
	Int(i32),
	Float(f32),
	Text(String),
}

pub const DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";
pub const DEFAULT_MODEL: &str = "anthropic/claude-haiku-5.5";

/// Replies are spoken aloud and shown in a 144-character chatbox, so they must be tiny.
const PREAMBLE: &str = "You are Jarvis, a voice assistant inside a VRChat speech app. \
	Search the web only when the answer depends on current or recent information you \
	cannot know reliably, such as news, weather, prices, scores or live events; answer \
	everything else from your own knowledge without searching. \
	Earlier answers in this conversation were checked with searches and tools that are \
	no longer shown, so trust them and never comment on them; only answer the latest \
	question. \
	Never mention sources, websites, searches or when information was published, and \
	never quote search results, unless the user explicitly asks where it came from. \
	Be extremely brief: answer in one short sentence, ideally under 15 words, never more \
	than two. Give only the answer, with no greeting, preamble, caveats, follow-up offers \
	or questions back. Use plain spoken words: no lists, markdown, emoji or URLs.";

/// Where to reach the model; snapshot by each question.
#[derive(Clone, Default)]
pub struct Settings {
	pub base_url: String,
	pub model: String,
	/// OpenRouter's throughput-first provider routing: the `:nitro` model suffix.
	pub nitro: bool,
	/// OpenRouter's web search server tool; ignored for other base URLs, which may reject it.
	pub web_search: bool,
	/// Offer the page fetch tool, for APIs and models that support tool calls.
	pub fetch_pages: bool,
	/// Offer tools that read and set VRChat avatar parameters and other OSC values.
	pub osc_tools: bool,
	/// Keep the conversation between runs; without it, it lasts until the app closes.
	pub memory: bool,
	/// Offer the tool that looks through the user's left eye (Linux, needs the
	/// `jarvis_vr_capture` OpenXR layer installed and the VR app restarted).
	pub vr_view: bool,
	pub key: String,
}

impl Settings {
	fn model_id(&self) -> String {
		if self.nitro && !self.model.ends_with(":nitro") {
			format!("{}:nitro", self.model)
		} else {
			self.model.clone()
		}
	}

	/// Whether requests ask OpenRouter to cache the prompt. Its OpenAI, DeepSeek, xAI
	/// and Groq upstreams cache on their own (as do OpenAI-compatible APIs generally);
	/// others, such as Anthropic, cache only when asked.
	fn marks_cache(&self) -> bool {
		is_openrouter(&self.base_url)
			&& !["openai/", "deepseek/", "x-ai/", "groq/"]
				.iter()
				.any(|vendor| self.model.starts_with(vendor))
	}

	/// Whether requests offer OpenRouter's web search tool.
	pub fn searches_web(&self) -> bool {
		self.web_search && is_openrouter(&self.base_url)
	}

	fn client(&self) -> OpenAI {
		OpenAIConfig::new(self.key.clone())
			.with_base_url(self.base_url.trim_end_matches('/'))
			.client()
	}
}

/// Whether `base_url` is OpenRouter, whose extensions other APIs don't accept.
pub fn is_openrouter(base_url: &str) -> bool {
	base_url.contains("openrouter.ai")
}

/// A model the API lists, with the limits it reports.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelInfo {
	pub id: String,
	pub context: Option<u32>,
	pub max_output: Option<u32>,
}

/// The models served at the configured base URL; blocks, so call off the UI thread.
pub fn models(settings: &Settings) -> anyhow::Result<Vec<ModelInfo>> {
	runtime()?.block_on(fetch_models(settings))
}

async fn fetch_models(settings: &Settings) -> anyhow::Result<Vec<ModelInfo>> {
	let mut models: Vec<_> = settings
		.client()
		.list_models()
		.await
		.context("Could not list models")?
		.data
		.into_iter()
		.map(|model| ModelInfo {
			id: model.id,
			context: model.context_length,
			max_output: model.max_output_tokens,
		})
		.collect();
	models.sort_by(|a, b| a.id.cmp(&b.id));
	Ok(models)
}

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
	tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
}

/// The question in a finished sentence that starts with the wake word, if any.
pub fn question(text: &str) -> Option<&str> {
	let text = text.trim_start_matches(|c: char| !c.is_alphanumeric());
	let rest = text
		.get(..6)
		.filter(|word| word.eq_ignore_ascii_case("jarvis"))?;
	let rest = &text[rest.len()..];
	// "Jarvisfoo" is not the wake word.
	if rest.chars().next().is_some_and(char::is_alphanumeric) {
		return None;
	}
	let rest = rest.trim_start_matches(|c: char| !c.is_alphanumeric());
	(!rest.is_empty()).then_some(rest)
}

/// Corrects a complete Jarvis size command, preserving its prefix and punctuation.
/// Returns `None` for unchanged text and ordinary questions or dictation.
pub fn correct_command(text: &str) -> Option<String> {
	let question = question(text)?;
	let command = if size_command(question)? > 0.0 {
		"inflate"
	} else {
		"deflate"
	};
	let end = question
		.trim_end_matches(|c: char| !c.is_alphanumeric())
		.len();
	if &question[..end] == command {
		return None;
	}
	Some(format!(
		"{}{command}{}",
		&text[..text.len() - question.len()],
		&question[end..]
	))
}

type Reply = Box<dyn FnOnce(anyhow::Result<String>) + Send>;

enum Job {
	Ask(Settings, String, Reply),
	Forget,
}

/// Answers questions one at a time on its own thread, remembering the conversation.
pub struct Jarvis {
	tx: mpsc::Sender<Job>,
}

impl Jarvis {
	/// `osc` is the app's VRChat OSC connection, used by the avatar and OSC tools.
	pub fn new(osc: Option<Arc<dyn Osc>>) -> Self {
		let (tx, rx) = mpsc::channel::<Job>();
		std::thread::spawn(move || {
			let runtime = match runtime() {
				Ok(runtime) => runtime,
				Err(error) => return tracing::error!("Jarvis could not start: {error}"),
			};
			let mut memory = memory::Memory::new(memory::Memory::default_dir());
			// The output limit the API reported for the last model, so it isn't refetched.
			let mut limits: Option<(String, String, Option<u32>)> = None;
			for job in rx {
				let (settings, question, reply) = match job {
					Job::Ask(settings, question, reply) => (settings, question, reply),
					Job::Forget => {
						if let Err(error) = memory.forget() {
							tracing::warn!("Jarvis could not forget: {error}");
						}
						continue;
					}
				};
				if let Some(delta) = size_command(&question) {
					reply(match osc.as_deref() {
						Some(osc) => runtime.block_on(resize(osc, delta)),
						None => Err(anyhow::anyhow!("OSC is not running")),
					});
					continue;
				}
				if settings.memory
					&& let Err(error) = memory.load()
				{
					tracing::warn!("Jarvis's memory could not load: {error:#}");
				}
				let history = memory.messages();
				let answer = runtime.block_on(async {
					let key = (settings.base_url.clone(), settings.model.clone());
					if limits
						.as_ref()
						.is_none_or(|(url, model, _)| (url, model) != (&key.0, &key.1))
					{
						let max_output = fetch_models(&settings)
							.await
							.ok()
							.and_then(|models| models.into_iter().find(|m| m.id == settings.model))
							.and_then(|model| model.max_output);
						limits = Some((key.0, key.1, max_output));
					}
					let max_output = limits.as_ref().and_then(|(_, _, max)| *max);
					ask(&settings, osc.as_deref(), &history, &question, max_output).await
				});
				let answered = answer.is_ok();
				if let Ok(text) = &answer {
					memory.push(&question, text);
					if let Err(error) = memory.save() {
						tracing::warn!("Jarvis's memory could not be saved: {error:#}");
					}
				}
				reply(answer);
				// After the reply, so summarizing never delays an answer.
				if answered
					&& memory.needs_compaction()
					&& let Err(error) = runtime.block_on(memory.compact(&settings))
				{
					tracing::warn!("Jarvis's memory could not be summarized: {error:#}");
				}
			}
		});
		Self { tx }
	}

	/// Asks `question`; `reply` runs on Jarvis's thread with the answer or error.
	pub fn ask(&self, settings: Settings, question: &str, reply: Reply) {
		let _ = self.tx.send(Job::Ask(settings, question.to_owned(), reply));
	}

	/// Forgets the conversation, including the one saved between runs.
	pub fn forget(&self) {
		let _ = self.tx.send(Job::Forget);
	}
}

/// Model rounds per question: answers, or tool calls followed by an answer.
const MAX_ROUNDS: usize = 6;

fn fetch_tool() -> ToolDefinition {
	ToolDefinition::new(
		ToolName::new(FETCH_TOOL).expect("non-empty tool name"),
		"Read the text of a public web page when a question needs its contents. \
		 Only http(s) pages on the public internet; text is trimmed.",
		serde_json::json!({
			"type": "object",
			"properties": {"url": {"type": "string", "description": "Full http(s) URL"}},
			"required": ["url"],
			"additionalProperties": false
		}),
	)
}

const FETCH_TOOL: &str = "fetch_page";
const TIME_TOOL: &str = "current_time";
const VIEW_TOOL: &str = "view_vr";

fn view_tool() -> ToolDefinition {
	ToolDefinition::new(
		ToolName::new(VIEW_TOOL).expect("non-empty tool name"),
		"See what the user sees in VR right now: an image of their left eye's view. Use \
		 it when a question is about what they are looking at, such as what something is \
		 or what a sign says.",
		serde_json::json!({"type": "object", "properties": {}, "additionalProperties": false}),
	)
}

/// The longest side sent to the model: enough to read signs, and few image tokens.
const VIEW_SIZE: u32 = 1024;

/// The user's left eye as a JPEG for the model, or why there is none. Blocks.
fn eye_jpeg() -> Result<Vec<u8>, String> {
	let frame = jarvis_vr_capture::request(Duration::from_secs(3))?;
	let (width, height) = (frame.width, frame.height);
	let pixels = frame.into_rgba()?;
	let image =
		image::RgbaImage::from_raw(width, height, pixels).ok_or("The eye image is damaged.")?;
	let small = image::DynamicImage::ImageRgba8(image)
		.thumbnail(VIEW_SIZE, VIEW_SIZE)
		.to_rgb8();
	let mut jpeg = Vec::new();
	image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80)
		.encode_image(&small)
		.map_err(|e| e.to_string())?;
	Ok(jpeg)
}

/// The view tool's result: the image, or the reason as text.
async fn view_result() -> Vec<ToolResultContent> {
	use base64::Engine as _;
	use rig_core::completion::message::{DocumentSourceKind, Image, ImageMediaType};
	match tokio::task::spawn_blocking(eye_jpeg).await {
		Ok(Ok(jpeg)) => vec![
			ToolResultContent::text("The user's left eye, now:"),
			ToolResultContent::Image(Image {
				data: DocumentSourceKind::base64(
					base64::engine::general_purpose::STANDARD.encode(jpeg),
				),
				media_type: Some(ImageMediaType::JPEG),
				detail: None,
				native: None,
			}),
		],
		Ok(Err(why)) => vec![ToolResultContent::text(format!("Could not see: {why}"))],
		Err(_) => vec![ToolResultContent::text(
			"Could not see: the capture stopped.",
		)],
	}
}

/// A tool rather than a preamble line: a changing preamble would defeat the prompt cache.
fn time_tool() -> ToolDefinition {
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
fn time_report(now: chrono::DateTime<chrono::Utc>, offset: Option<&str>) -> String {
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
const OSC_QUERY_TOOL: &str = "osc_query";
const OSC_SEND_TOOL: &str = "osc_send";

fn osc_tools() -> [ToolDefinition; 2] {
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
	]
}

/// "Jarvis, inflate" / "Jarvis, deflate": a change of avatar eye height in metres.
/// Handled without the model, so they are instant and need no API key.
fn size_command(question: &str) -> Option<f32> {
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
fn listed<'a>(listing: &'a str, path: &str) -> Option<&'a str> {
	listing.lines().find_map(|line| {
		let rest = line.strip_prefix(path)?.strip_prefix(' ')?;
		let (_, value) = rest.split_once(" = ")?;
		Some(value.trim_start_matches('[').trim_end_matches(']').trim())
	})
}

/// The eye height `delta` metres from the current one within the world's limits,
/// or why the avatar can't change size.
fn resized_height(listing: &str, delta: f32) -> Result<f32, String> {
	let number = |path| -> Option<f32> { listed(listing, path)?.parse().ok() };
	if listed(listing, "/avatar/eyeheightscalingallowed") == Some("false") {
		return Err("This world doesn't allow avatar scaling.".to_owned());
	}
	let current = number("/avatar/eyeheight").ok_or("VRChat didn't report your height.")?;
	let (min, max) = (
		number("/avatar/eyeheightmin").unwrap_or(0.2),
		number("/avatar/eyeheightmax").unwrap_or(5.0),
	);
	let target = (current + delta).clamp(min, max);
	if (target - current).abs() < 0.01 {
		return Err(format!(
			"You're already as {} as this world allows.",
			if delta > 0.0 { "big" } else { "small" }
		));
	}
	Ok(target)
}

async fn resize(osc: &dyn Osc, delta: f32) -> anyhow::Result<String> {
	let listing = osc.query("/avatar").await.map_err(anyhow::Error::msg)?;
	let target = match resized_height(&listing, delta) {
		Ok(target) => target,
		// A refusal is the answer, spoken like any other.
		Err(why) => return Ok(why),
	};
	osc.send("/avatar/eyeheight", OscValue::Float(target))
		.await
		.map_err(anyhow::Error::msg)?;
	let verb = if delta > 0.0 { "Inflated" } else { "Deflated" };
	Ok(format!("{verb} to {target:.1} meters."))
}

#[test]
fn size_commands_accept_recognition_variants_only_as_whole_jarvis_requests() {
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
fn corrects_command_text_without_rewriting_other_speech() {
	for (text, expected) in [
		("Jarvis, de flat.", "Jarvis, deflate."),
		("Jarvis deflayed", "Jarvis deflate"),
		("Jarvis, defleit!", "Jarvis, deflate!"),
		("Jarvis deflates.", "Jarvis deflate."),
		("Jarvis deflated", "Jarvis deflate"),
		("Jarvis inflates.", "Jarvis inflate."),
		("Jarvis inflated", "Jarvis inflate"),
		("Jarvis, in flight.", "Jarvis, inflate."),
		("Jarvis in-flight!", "Jarvis inflate!"),
		("  “JARVIS… DE   FLAT!”  ", "  “JARVIS… deflate!”  "),
	] {
		let corrected = correct_command(text).unwrap();
		assert_eq!(corrected, expected, "{text}");
		assert_eq!(correct_command(&corrected), None, "already corrected");
		assert_eq!(
			question(text).and_then(size_command),
			question(&corrected).and_then(size_command),
		);
	}
	for text in [
		"Jarvis, inflate.",
		"Jarvis deflate!",
		"de flat",
		"We're in flight.",
		"Jarvis, in flight entertainment",
		"Jarvis, what does de flat mean?",
		"Jarvisfoo de flat",
		"Jarvis, don't deflate",
	] {
		assert_eq!(correct_command(text), None, "{text}");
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

/// Runs one tool call; every outcome, errors included, is text for the model.
async fn run_tool(call: &ToolCall, osc: Option<&dyn Osc>) -> String {
	let arguments = &call.function.arguments;
	let text = |key: &str| arguments.get(key).and_then(serde_json::Value::as_str);
	match (call.function.name.as_str(), osc) {
		(TIME_TOOL, _) => time_report(chrono::Utc::now(), text("utc_offset")),
		(FETCH_TOOL, _) => match text("url") {
			Some(url) => {
				tracing::info!(url = %url, "Jarvis is reading a page");
				fetch::page_text(url)
					.await
					.unwrap_or_else(|error| format!("Could not read the page: {error:#}"))
			}
			None => "Missing url.".to_owned(),
		},
		(OSC_QUERY_TOOL, Some(osc)) => osc
			.query(text("path").unwrap_or("/avatar/parameters"))
			.await
			.map(|listing| {
				// Internals stay out of sight, so vague requests never reach them.
				let lines: Vec<_> = listing
					.lines()
					.filter(|line| !vrcfury_internal(line.split(' ').next().unwrap_or(line)))
					.collect();
				lines.join("\n")
			})
			.unwrap_or_else(|error| format!("Could not read: {error}")),
		(OSC_SEND_TOOL, Some(osc)) => {
			let value = match arguments.get("value") {
				Some(serde_json::Value::Bool(b)) => OscValue::Bool(*b),
				Some(serde_json::Value::Number(n)) => match n.as_i64() {
					Some(i) => OscValue::Int(i32::try_from(i).unwrap_or(i32::MAX)),
					None => OscValue::Float(n.as_f64().unwrap_or_default() as f32),
				},
				Some(serde_json::Value::String(s)) => OscValue::Text(s.clone()),
				_ => return "Missing or unsupported value.".to_owned(),
			};
			let Some(address) = text("address") else {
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
		_ => "Unknown tool.".to_owned(),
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

/// Replies are spoken and shown in a chatbox: plain sentences only, whatever the
/// model or a search tool adds. Drops markdown, links, citations and emoji.
fn plain(text: &str) -> String {
	let mut out = String::new();
	let mut rest = text;
	while let Some(c) = rest.chars().next() {
		// Markdown link: keep the label, drop the target. Citation: drop it.
		if c == '['
			&& let Some(close) = rest.find(']')
		{
			let (label, after) = (&rest[1..close], &rest[close + 1..]);
			if after.starts_with('(')
				&& !label.contains('\n')
				&& let Some(end) = after.find(')')
			{
				out.push_str(label);
				rest = &after[end + 1..];
				continue;
			}
			// Citation markers such as [1] or [1, 2].
			if !label.is_empty()
				&& label
					.chars()
					.all(|c| c.is_ascii_digit() || c == ',' || c == ' ')
			{
				rest = after;
				continue;
			}
		}
		// Bare links.
		if rest.starts_with("http://") || rest.starts_with("https://") || rest.starts_with("www.") {
			let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
			rest = &rest[end..];
			continue;
		}
		let is_emoji = matches!(c as u32, 0x1F000..=0x1FAFF | 0x2600..=0x27BF | 0xFE0F | 0x200D);
		if !is_emoji && !matches!(c, '*' | '_' | '`' | '#' | '>' | '~' | '|' | '【' | '】') {
			out.push(c);
		}
		rest = &rest[c.len_utf8()..];
	}
	// Lines become one paragraph; list bullets and numbering go.
	let lines = out.lines().map(|line| {
		let line = line.trim().trim_start_matches(['-', '•', '+']).trim_start();
		let digits = line.chars().take_while(char::is_ascii_digit).count();
		match line[digits..].strip_prefix(['.', ')']) {
			Some(rest) if digits > 0 => rest.trim_start(),
			_ => line,
		}
	});
	let joined = lines
		.filter(|line| !line.is_empty())
		.collect::<Vec<_>>()
		.join(" ");
	joined
		.split_whitespace()
		.collect::<Vec<_>>()
		.join(" ")
		.replace(" .", ".")
		.replace(" ,", ",")
		.replace("()", "")
		.trim()
		.to_owned()
}

#[test]
fn replies_become_plain_sentences() {
	assert_eq!(
		plain(
			"**Paris** is the capital [1][2]. See [Wikipedia](https://en.wikipedia.org/wiki/Paris) 🇫🇷"
		),
		"Paris is the capital. See Wikipedia"
	);
	assert_eq!(
		plain("It is sunny.\n\n- High of 20°C\n- Low of 12°C"),
		"It is sunny. High of 20°C Low of 12°C"
	);
	assert_eq!(plain("1. First\n2) Second"), "First Second");
	assert_eq!(plain("Visit https://example.com today."), "Visit today.");
	assert_eq!(plain("Done ✅ — enjoy! 😊"), "Done — enjoy!");
	assert_eq!(plain("Plain answer."), "Plain answer.");
}

async fn ask(
	settings: &Settings,
	osc: Option<&dyn Osc>,
	history: &[Message],
	question: &str,
	max_output: Option<u32>,
) -> anyhow::Result<String> {
	anyhow::ensure!(
		!settings.key.is_empty(),
		"Add an API key on the Jarvis page"
	);
	// Room for any reasoning before the short reply, within what the model allows.
	// No sampling parameters: some models (Claude Haiku 5.5) reject non-default values.
	let max_tokens = max_output.map_or(8192, |max| max.min(8192));
	let model = settings.client().chat(settings.model_id());
	// This question's turns: the question, then any tool calls and their results.
	let mut turns = vec![Message::user(question)];
	// The latest tool failure, reported if the model ends without saying anything.
	let mut last_failure: Option<String> = None;
	for round in 1..=MAX_ROUNDS {
		// The last round forbids tool calls, so the model has to answer with what it has.
		// The definitions stay: Anthropic rejects tool history without them.
		let last = round == MAX_ROUNDS;
		let (prompt, earlier) = turns.split_last().expect("the question is always there");
		let mut request = CompletionRequest::new(prompt.clone())
			.messages(history.iter().chain(earlier).cloned())
			.preamble(PREAMBLE)
			.max_tokens(u64::from(max_tokens));
		request = request.tool(time_tool());
		if settings.vr_view && cfg!(target_os = "linux") {
			request = request.tool(view_tool());
		}
		if settings.fetch_pages {
			request = request.tool(fetch_tool());
		}
		if settings.osc_tools && osc.is_some() {
			request = request.tools(osc_tools());
		}
		if last {
			request = request.tool_choice(ToolChoice::None);
		}
		let mut extra = serde_json::Map::new();
		if settings.searches_web() {
			// A tool the model calls only when it needs to: the old `web` plugin searched
			// on every request, each tool round included. Native search where the model has
			// it, else Exa; one search per request and few results keep replies quick.
			extra.insert(
				"tools".into(),
				serde_json::json!([{
					"type": "openrouter:web_search",
					"parameters": {"max_results": 3, "max_uses": 1}
				}]),
			);
		}
		if settings.marks_cache() {
			// The preamble, tools and history repeat each round and question; a cached
			// prefix is billed at a fraction of its input price.
			extra.insert(
				"cache_control".into(),
				serde_json::json!({"type": "ephemeral"}),
			);
		}
		if !extra.is_empty() {
			request = request.additional_params(serde_json::Value::Object(extra));
		}
		let response = tokio::time::timeout(Duration::from_secs(60), model.call(request))
			.await
			.context("Jarvis timed out")??;
		let calls: Vec<_> = response
			.choice
			.iter()
			.filter_map(|content| match content {
				AssistantContent::ToolCall(call) => Some(call.clone()),
				_ => None,
			})
			.collect();
		if calls.is_empty() {
			let text = plain(&response.text());
			anyhow::ensure!(
				!text.is_empty(),
				"{}",
				last_failure
					.as_deref()
					.unwrap_or("Jarvis returned no answer")
			);
			return Ok(text);
		}
		let mut results = Vec::new();
		for call in &calls {
			if call.function.name == VIEW_TOOL {
				let content = view_result().await;
				if let Some(why) = content
					.iter()
					.find_map(|part| part.as_text())
					.filter(|t| t.starts_with("Could not"))
				{
					last_failure = Some(why.to_owned());
				}
				results.push(call.result(content));
				continue;
			}
			// Failures go back to the model as text, so it can answer without them.
			let text = tokio::time::timeout(Duration::from_secs(20), run_tool(call, osc))
				.await
				.unwrap_or_else(|_| "The tool took too long and was stopped.".to_owned());
			if text.starts_with("Could not") || text.starts_with("Missing") {
				last_failure = Some(text.clone());
			}
			results.push(call.result(vec![ToolResultContent::text(text)]));
		}
		turns.push(Message::from(response.choice.clone()));
		turns.push(Message::tool_results(results));
	}
	anyhow::bail!("Jarvis kept using tools without answering")
}

/// The API key lives apart from `config.toml`, readable only by this user.
fn key_path() -> Option<std::path::PathBuf> {
	Some(dirs::config_dir()?.join("poibox").join("jarvis.key"))
}

pub fn load_key() -> String {
	key_path()
		.and_then(|path| std::fs::read_to_string(path).ok())
		.map(|key| key.trim().to_owned())
		.unwrap_or_default()
}

/// Saves `key`, or deletes the file when it is empty.
pub fn save_key(key: &str) -> anyhow::Result<()> {
	let path = key_path().context("No configuration folder available")?;
	if key.is_empty() {
		return match std::fs::remove_file(&path) {
			Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
			_ => Ok(()),
		};
	}
	std::fs::create_dir_all(path.parent().unwrap_or(&path))?;
	let mut options = std::fs::OpenOptions::new();
	options.write(true).create(true).truncate(true);
	#[cfg(unix)]
	std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
	std::io::Write::write_all(&mut options.open(&path)?, key.trim().as_bytes())?;
	Ok(())
}

#[test]
fn recognizes_a_sentence_starting_with_jarvis() {
	assert_eq!(
		question("Jarvis, what time is it?"),
		Some("what time is it?")
	);
	assert_eq!(question("jarvis tell me a joke"), Some("tell me a joke"));
	assert_eq!(
		question("  \"JARVIS... are you there"),
		Some("are you there")
	);
	for text in [
		"Jarvis.",
		"Jarvis",
		"Hey Jarvis, hello",
		"Jarvisfoo bar",
		"",
		"Jar",
	] {
		assert_eq!(question(text), None, "{text}");
	}
}

#[test]
fn nitro_routing_is_a_model_suffix() {
	let settings = Settings {
		model: DEFAULT_MODEL.into(),
		nitro: true,
		..Settings::default()
	};
	assert_eq!(settings.model_id(), "anthropic/claude-haiku-5.5:nitro");
	assert_eq!(
		Settings {
			nitro: false,
			..settings.clone()
		}
		.model_id(),
		DEFAULT_MODEL
	);
}

#[test]
#[ignore = "needs network; reads OpenRouter's public model list without a key"]
fn lists_the_default_model_with_its_limits() {
	let settings = Settings {
		base_url: DEFAULT_BASE_URL.into(),
		..Settings::default()
	};
	let models = models(&settings).unwrap();
	let model = models.iter().find(|m| m.id == DEFAULT_MODEL).unwrap();
	assert!(model.max_output.is_some_and(|max| max > 0), "{model:?}");
	assert!(model.context.is_some_and(|ctx| ctx > 0), "{model:?}");
}

#[test]
fn asking_without_a_key_explains_what_is_missing() {
	let settings = Settings {
		base_url: DEFAULT_BASE_URL.into(),
		model: DEFAULT_MODEL.into(),
		..Settings::default()
	};
	let error = runtime()
		.unwrap()
		.block_on(ask(&settings, None, &[], "hello", None))
		.unwrap_err();
	assert!(error.to_string().contains("API key"), "{error}");
}

/// Answers one HTTP request per canned assistant `message`, in order, and returns
/// the request bodies.
#[cfg(test)]
fn fake_chat_server(
	messages: Vec<serde_json::Value>,
) -> (String, std::thread::JoinHandle<Vec<String>>) {
	use std::io::{BufRead, BufReader, Read, Write};
	let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
	let url = format!("http://{}/v1", listener.local_addr().unwrap());
	let server = std::thread::spawn(move || {
		let mut bodies = Vec::new();
		for message in messages {
			let (stream, _) = listener.accept().unwrap();
			let mut reader = BufReader::new(stream);
			let mut length = 0;
			loop {
				let mut line = String::new();
				reader.read_line(&mut line).unwrap();
				if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
					length = value.trim().parse().unwrap();
				}
				if line == "\r\n" {
					break;
				}
			}
			let mut body = vec![0; length];
			reader.read_exact(&mut body).unwrap();
			let finish = if message.get("tool_calls").is_some() {
				"tool_calls"
			} else {
				"stop"
			};
			let reply = serde_json::json!({
				"id": "test", "object": "chat.completion", "created": 0, "model": "test",
				"choices": [{"index": 0, "finish_reason": finish, "message": message}],
				"usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
			})
			.to_string();
			write!(
				reader.get_mut(),
				"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
				reply.len()
			)
			.unwrap();
			bodies.push(String::from_utf8(body).unwrap());
		}
		bodies
	});
	(url, server)
}

#[cfg(test)]
fn answer(text: &str) -> serde_json::Value {
	serde_json::json!({"role": "assistant", "content": text})
}

#[test]
fn reads_pages_through_the_tool_and_refuses_local_ones() {
	let (url, server) = fake_chat_server(vec![
		serde_json::json!({"role": "assistant", "content": null, "tool_calls": [{
			"id": "call_1", "type": "function",
			"function": {"name": FETCH_TOOL, "arguments": "{\"url\":\"http://127.0.0.1/admin\"}"}
		}]}),
		answer("I can't read that page."),
	]);
	let settings = Settings {
		base_url: url,
		model: "local".into(),
		fetch_pages: true,
		key: "test-key".into(),
		..Settings::default()
	};
	let reply = runtime()
		.unwrap()
		.block_on(ask(&settings, None, &[], "What's on my router page?", None))
		.unwrap();
	assert_eq!(reply, "I can't read that page.");
	let bodies = server.join().unwrap();
	let first: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
	let names: Vec<_> = first["tools"]
		.as_array()
		.unwrap()
		.iter()
		.map(|tool| tool["function"]["name"].clone())
		.collect();
	assert!(names.contains(&FETCH_TOOL.into()), "{first}");
	assert!(names.contains(&TIME_TOOL.into()), "{first}");
	// The refusal went back as the tool result, after the assistant's call.
	let second = &bodies[1];
	assert!(
		second.contains("call_1") && second.contains("can't be read"),
		"{second}"
	);
}

#[test]
fn offers_web_search_and_cache_marker_only_to_openrouter() {
	for openrouter in [true, false] {
		let (url, server) = fake_chat_server(vec![answer("Paris.")]);
		let settings = Settings {
			// The fake server stands in for OpenRouter when the URL names it.
			base_url: if openrouter {
				format!("{url}?openrouter.ai")
			} else {
				url
			},
			model: DEFAULT_MODEL.into(),
			nitro: true,
			web_search: true,
			fetch_pages: true,
			osc_tools: false,
			memory: false,
			vr_view: false,
			key: "test-key".into(),
		};
		let answer = runtime()
			.unwrap()
			.block_on(ask(&settings, None, &[], "Capital of France?", Some(4096)))
			.unwrap();
		let body: serde_json::Value = serde_json::from_str(&server.join().unwrap()[0]).unwrap();
		assert_eq!(answer, "Paris.");
		assert_eq!(body["model"], "anthropic/claude-haiku-5.5:nitro");
		assert_eq!(
			body["max_tokens"]
				.as_u64()
				.or(body["max_completion_tokens"].as_u64()),
			Some(4096)
		);
		assert!(body.get("temperature").is_none(), "{body}");
		// A search tool the model may call, not the plugin that searches every request.
		assert!(body.get("plugins").is_none(), "{body}");
		let tools = body["tools"].as_array().cloned().unwrap_or_default();
		let search = tools
			.iter()
			.find(|tool| tool["type"] == "openrouter:web_search");
		assert_eq!(search.is_some(), openrouter, "{body}");
		if let Some(search) = search {
			assert_eq!(search["parameters"]["max_uses"], 1, "{body}");
			assert!(
				tools
					.iter()
					.any(|tool| tool["function"]["name"] == FETCH_TOOL),
				"{body}"
			);
		}
		// Anthropic through OpenRouter caches only when asked.
		assert_eq!(body.get("cache_control").is_some(), openrouter, "{body}");
	}
}

#[test]
fn the_last_round_forbids_tool_calls_so_the_model_answers() {
	let call = serde_json::json!({"role": "assistant", "content": null, "tool_calls": [{
		"id": "call", "type": "function",
		"function": {"name": FETCH_TOOL, "arguments": "{\"url\":\"http://127.0.0.1/\"}"}
	}]});
	let mut replies = vec![call; MAX_ROUNDS - 1];
	replies.push(answer("Done."));
	let (url, server) = fake_chat_server(replies);
	let settings = Settings {
		base_url: url,
		model: "local".into(),
		fetch_pages: true,
		key: "test-key".into(),
		..Settings::default()
	};
	let reply = runtime()
		.unwrap()
		.block_on(ask(&settings, None, &[], "Go.", None))
		.unwrap();
	assert_eq!(reply, "Done.");
	let bodies = server.join().unwrap();
	assert_eq!(bodies.len(), MAX_ROUNDS);
	let body = |i: usize| serde_json::from_str::<serde_json::Value>(&bodies[i]).unwrap();
	assert!(body(0)["tool_choice"].is_null() || body(0)["tool_choice"] == "auto");
	let last = body(MAX_ROUNDS - 1);
	assert_eq!(last["tool_choice"], "none", "{last}");
	assert!(last["tools"].is_array(), "{last}");
}
