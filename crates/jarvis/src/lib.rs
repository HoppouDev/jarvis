//! Jarvis: a spoken assistant on any OpenAI-compatible chat API, through rig.
//! A finished sentence that starts with "Jarvis" is a question for it.

use std::sync::{Arc, mpsc};

use std::time::Duration;

use anyhow::Context;

#[cfg(target_os = "linux")]
mod desktop;
#[cfg(windows)]
#[path = "desktop_windows.rs"]
mod desktop;
mod fetch;
mod memory;
#[cfg(any(target_os = "linux", windows))]
mod steamvr;
pub mod vrchat;
pub mod vrcx;
use futures_util::StreamExt as _;
mod speech;
use rig_core::completion::message::{AssistantContent, ToolCall, ToolName, ToolResultContent};
use rig_core::completion::{CompletionRequest, Message, ToolDefinition};
use rig_core::providers::openai::{OpenAI, OpenAIConfig};
use rig_core::streaming::{Item, StreamEvent};

/// The VR layer that lets Jarvis see (Linux and Windows); the host app installs it.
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
	or questions back. Use plain spoken words: no lists, markdown, emoji or URLs. \
	Deliver the final answer through final_answer, one short sentence per array item.";

/// Where to reach the model; snapshot by each question. [`Settings::load`] and
/// [`Settings::save`] keep it in `<config dir>/poibox/jarvis.toml`, without the key.
#[derive(Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default = "Settings::saved_defaults")]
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
	/// Offer the screenshot tool (Linux and Windows): the user's left eye in VR,
	/// through the `jarvis_vr_capture` OpenXR layer (installed, and VRChat restarted
	/// since, running through OpenXR); otherwise VRChat's window.
	pub screenshot: bool,
	/// Reasoning effort: empty for the model's default, `"off"` to turn reasoning off
	/// (refused by models whose [`Reasoning::mandatory`] is set), or one of the
	/// model's [`Reasoning::efforts`].
	pub reasoning: String,
	/// Offer the VRChat web API tools (search, describe, call), once logged in with
	/// [`vrchat::login`].
	pub vrchat_api: bool,
	/// Let the VRChat tools unfriend, block, delete, spend and the like; off, those
	/// operations are refused. Account-security ones are refused either way.
	pub vrchat_allow_unsafe: bool,
	/// The contact VRChat asks every app to put in its User-Agent (an email).
	pub vrchat_contact: String,
	/// Offer a read-only query of VRCX's local database (friends, bios, locations,
	/// history), which answers much without VRChat API requests.
	pub vrcx: bool,
	/// Never written to the config file: [`load_key`] and [`save_key`] keep it apart.
	#[serde(skip)]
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

/// A model the API lists, with the limits and parameters it reports.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelInfo {
	pub id: String,
	/// A display name, where the API gives one.
	pub name: Option<String>,
	pub context: Option<u32>,
	pub max_output: Option<u32>,
	/// Request parameters the model accepts (OpenRouter's `supported_parameters`,
	/// such as `tools` or `reasoning`); empty when the API doesn't say.
	pub parameters: Vec<String>,
	/// How the model reasons, where the API says (OpenRouter does).
	pub reasoning: Option<Reasoning>,
}

/// A model's reasoning options, for [`Settings::reasoning`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reasoning {
	/// Reasoning can't be turned off.
	pub mandatory: bool,
	/// The model reasons when the request doesn't say.
	pub default_enabled: bool,
	/// Accepted efforts, as the API lists them (such as `high`, `low`).
	pub efforts: Vec<String>,
	pub default_effort: Option<String>,
}

/// The credit left on the account, for OpenRouter (`/credits`: bought less used,
/// in US dollars); `None` for other APIs, which have no such endpoint. Blocks.
pub fn balance(settings: &Settings) -> anyhow::Result<Option<f64>> {
	if !is_openrouter(&settings.base_url) {
		return Ok(None);
	}
	let url = format!("{}/credits", settings.base_url.trim_end_matches('/'));
	runtime()?
		.block_on(fetch_balance(&url, &settings.key))
		.map(Some)
}

async fn fetch_balance(url: &str, key: &str) -> anyhow::Result<f64> {
	anyhow::ensure!(!key.is_empty(), "Add an API key to see the balance");
	let credits: serde_json::Value = reqwest::Client::new()
		.get(url)
		.bearer_auth(key)
		.timeout(Duration::from_secs(20))
		.send()
		.await
		.and_then(reqwest::Response::error_for_status)
		.context("Could not read the balance")?
		.json()
		.await
		.context("The balance isn't JSON")?;
	let number = |name: &str| credits["data"][name].as_f64();
	match (number("total_credits"), number("total_usage")) {
		(Some(bought), Some(used)) => Ok(bought - used),
		_ => anyhow::bail!("The balance has no credits"),
	}
}

#[test]
fn reads_the_balance_left() {
	let (url, server) = vrchat::fake_vrchat(vec![(
		200,
		"",
		serde_json::json!({"data": {"total_credits": 10.0, "total_usage": 2.5}}),
	)]);
	let left = runtime()
		.unwrap()
		.block_on(fetch_balance(&format!("{url}/credits"), "test-key"))
		.unwrap();
	assert!((left - 7.5).abs() < 1e-9, "{left}");
	assert!(server.join().unwrap()[0].contains("authorization: Bearer test-key"));
}

/// The models served at the configured base URL; blocks, so call off the UI thread.
pub fn models(settings: &Settings) -> anyhow::Result<Vec<ModelInfo>> {
	runtime()?.block_on(fetch_models(settings))
}

/// Read directly rather than through rig, whose listing drops the parameters
/// and reasoning options.
async fn fetch_models(settings: &Settings) -> anyhow::Result<Vec<ModelInfo>> {
	let url = format!("{}/models", settings.base_url.trim_end_matches('/'));
	let mut request = reqwest::Client::new()
		.get(url)
		.timeout(Duration::from_secs(20));
	if !settings.key.is_empty() {
		request = request.bearer_auth(&settings.key);
	}
	let body = request
		.send()
		.await
		.and_then(reqwest::Response::error_for_status)
		.context("Could not list models")?
		.bytes()
		.await
		.context("Could not list models")?;
	let listing = serde_json::from_slice(&body).context("The model list is not JSON")?;
	Ok(parse_models(&listing))
}

/// The `{"data": [...]}` model listing, sorted by id. Context and output limits
/// are read as rig reads them, so `ask`'s `max_tokens` doesn't change.
fn parse_models(listing: &serde_json::Value) -> Vec<ModelInfo> {
	let number = |value: &serde_json::Value| value.as_u64().and_then(|n| u32::try_from(n).ok());
	let strings = |value: &serde_json::Value| -> Vec<String> {
		value
			.as_array()
			.into_iter()
			.flatten()
			.filter_map(|s| s.as_str().map(str::to_owned))
			.collect()
	};
	let mut models: Vec<_> = listing["data"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(|model| {
			Some(ModelInfo {
				id: model["id"].as_str()?.to_owned(),
				name: model["name"].as_str().map(str::to_owned),
				context: number(&model["context_window"])
					.or_else(|| number(&model["context_length"]))
					.or_else(|| number(&model["max_context_length"])),
				max_output: number(&model["max_completion_tokens"])
					.or_else(|| number(&model["top_provider"]["max_completion_tokens"])),
				parameters: strings(&model["supported_parameters"]),
				reasoning: model["reasoning"].as_object().map(|r| Reasoning {
					mandatory: r.get("mandatory").and_then(|v| v.as_bool()) == Some(true),
					default_enabled: r.get("default_enabled").and_then(|v| v.as_bool())
						== Some(true),
					efforts: r.get("supported_efforts").map(strings).unwrap_or_default(),
					default_effort: r
						.get("default_effort")
						.and_then(|v| v.as_str())
						.map(str::to_owned),
				}),
			})
		})
		.collect();
	models.sort_by(|a, b| a.id.cmp(&b.id));
	models
}

#[test]
fn reads_reasoning_options_and_parameters_from_the_model_list() {
	let listing = serde_json::json!({"data": [
		{"id": "z/b", "name": "B", "context_length": 1000,
		 "top_provider": {"max_completion_tokens": 200},
		 "supported_parameters": ["tools", "reasoning"],
		 "reasoning": {"mandatory": true, "default_enabled": true,
			"supported_efforts": ["max", "high", "low"], "default_effort": "max"}},
		{"id": "a/a", "max_completion_tokens": 50, "context_window": 9},
		{"name": "no id"}
	]});
	let models = parse_models(&listing);
	assert_eq!(
		models,
		vec![
			ModelInfo {
				id: "a/a".into(),
				context: Some(9),
				max_output: Some(50),
				..ModelInfo::default()
			},
			ModelInfo {
				id: "z/b".into(),
				name: Some("B".into()),
				context: Some(1000),
				max_output: Some(200),
				parameters: vec!["tools".into(), "reasoning".into()],
				reasoning: Some(Reasoning {
					mandatory: true,
					default_enabled: true,
					efforts: vec!["max".into(), "high".into(), "low".into()],
					default_effort: Some("max".into()),
				}),
			},
		]
	);
}

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
	tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
}

/// The question in a finished sentence that starts with the wake word ("Jarvis"
/// or "Hey Jarvis"), without it, if any.
pub fn question(text: &str) -> Option<&str> {
	let text = text.trim_start_matches(|c: char| !c.is_alphanumeric());
	let text = after_word(text, "hey").unwrap_or(text);
	after_word(text, "jarvis").filter(|rest| !rest.is_empty())
}

/// `text` after its first word when that is `word` (ASCII case-insensitive, not
/// the start of a longer word such as "Jarvisfoo"), and the punctuation after it.
fn after_word<'a>(text: &'a str, word: &str) -> Option<&'a str> {
	let head = text
		.get(..word.len())
		.filter(|head| head.eq_ignore_ascii_case(word))?;
	let rest = &text[head.len()..];
	if rest.chars().next().is_some_and(char::is_alphanumeric) {
		return None;
	}
	Some(rest.trim_start_matches(|c: char| !c.is_alphanumeric()))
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

/// What Jarvis reports while answering, for a host that shows it.
#[derive(Clone, Debug, PartialEq)]
pub enum Progress {
	/// One action: a tool call, an OpenRouter web search or a size change.
	Action(Action),
	/// The answer so far as it streams in, as plain as the final one. Empty when
	/// what streamed turned into tool calls instead, so a host clears it.
	Text(String),
	/// A committed final-answer sentence, ready for speech before later ones arrive.
	Sentence(String),
	/// What one model request cost, in credits (US dollars on OpenRouter), as the
	/// API reported it; APIs that don't report costs send none.
	Cost(f64),
}

/// Something Jarvis did while answering.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(from = "SavedAction")]
pub struct Action {
	/// One line: `name key=value…: outcome` for a tool call.
	pub summary: String,
	/// The whole of it, for a host that shows more on request: a call's arguments
	/// and result, a web search's sources.
	pub detail: String,
	/// The JPEG the model was sent (screenshots); base64 when saved.
	#[serde(with = "base64_image", skip_serializing_if = "Option::is_none")]
	pub image: Option<Vec<u8>>,
}

impl Action {
	fn new(summary: String, detail: String) -> Self {
		Self {
			summary,
			detail,
			image: None,
		}
	}
}

/// An action as saved: a summary line alone before details were kept.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum SavedAction {
	Line(String),
	Full {
		summary: String,
		#[serde(default)]
		detail: String,
		#[serde(default, with = "base64_image")]
		image: Option<Vec<u8>>,
	},
}

impl From<SavedAction> for Action {
	fn from(saved: SavedAction) -> Self {
		match saved {
			SavedAction::Line(summary) => Self::new(summary, String::new()),
			SavedAction::Full {
				summary,
				detail,
				image,
			} => Self {
				summary,
				detail,
				image,
			},
		}
	}
}

/// An optional image as a base64 string, far smaller in JSON than a list of bytes.
mod base64_image {
	use base64::Engine as _;
	use base64::engine::general_purpose::STANDARD;

	pub fn serialize<S: serde::Serializer>(
		image: &Option<Vec<u8>>,
		serializer: S,
	) -> Result<S::Ok, S::Error> {
		match image {
			Some(bytes) => serializer.serialize_str(&STANDARD.encode(bytes)),
			None => serializer.serialize_none(),
		}
	}

	pub fn deserialize<'de, D: serde::Deserializer<'de>>(
		deserializer: D,
	) -> Result<Option<Vec<u8>>, D::Error> {
		let text: Option<String> = serde::Deserialize::deserialize(deserializer)?;
		text.map(|text| STANDARD.decode(text).map_err(serde::de::Error::custom))
			.transpose()
	}
}

#[test]
fn actions_save_with_their_image_and_old_lines_still_load() {
	let action = Action {
		summary: "screenshot: The user's left eye in VR".into(),
		detail: "The user's left eye in VR, now:".into(),
		image: Some(vec![0xff, 0xd8, 0xff]),
	};
	let text = serde_json::to_string(&action).unwrap();
	assert!(text.contains(r#""image":"/9j/""#), "{text}");
	assert_eq!(serde_json::from_str::<Action>(&text).unwrap(), action);
	let old: Action = serde_json::from_str(r#""current_time: ok""#).unwrap();
	assert_eq!(old, Action::new("current_time: ok".into(), String::new()));
}

/// Called on Jarvis's thread with each [`Progress`] while answering.
pub type Activity = Box<dyn Fn(Progress) + Send>;

/// The conversation so far, for a host to show after a restart.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct History {
	/// Older exchanges were folded into a summary the model sees but no host shows.
	pub summarized: bool,
	/// The questions and answers kept word for word, oldest first.
	pub exchanges: Vec<Exchange>,
}

/// A question, its answer, and the actions taken for it (as [`Activity`] reported
/// them; kept beside memory for showing again, never sent to the model).
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Exchange {
	pub question: String,
	pub answer: String,
	pub actions: Vec<Action>,
}

enum Job {
	Ask(Settings, String, Activity, Reply),
	Forget,
	Clear,
	History(bool, Box<dyn FnOnce(History) + Send>),
}

/// Answers questions one at a time on its own thread, remembering the conversation.
/// Cloning gives another handle on the same worker, conversation and memory.
#[derive(Clone)]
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
			// The last model's entry in the API's list (limits, reasoning options), so it
			// isn't refetched; `None` inside when the list failed or lacks the model.
			let mut listed: Option<(String, String, Option<ModelInfo>)> = None;
			// The API and model the conversation so far was had with.
			let mut talked_with = None;
			for job in rx {
				let (mut settings, question, activity, reply) = match job {
					Job::Ask(settings, question, activity, reply) => {
						(settings, question, activity, reply)
					}
					Job::Forget => {
						if let Err(error) = memory.forget() {
							tracing::warn!("Jarvis could not forget: {error}");
						}
						continue;
					}
					Job::Clear => {
						memory.clear();
						continue;
					}
					Job::History(saved, reply) => {
						if saved && let Err(error) = memory.load() {
							tracing::warn!("Jarvis's memory could not load: {error:#}");
						}
						reply(memory.history());
						continue;
					}
				};
				if let Some(delta) = size_command(&question) {
					reply(match osc.as_deref() {
						Some(osc) => runtime.block_on(resize(osc, delta, &activity)),
						None => Err(anyhow::anyhow!("OSC is not running")),
					});
					continue;
				}
				if switched_model(&mut talked_with, &settings) {
					// A new model starts clean: no history, so no stale prompt-cache prefix,
					// and its own limits. The saved session goes only when memory is on,
					// or it would come back on the next start; off, it isn't this host's.
					if !settings.memory {
						memory.clear();
					} else if let Err(error) = memory.forget() {
						tracing::warn!("Jarvis could not forget: {error}");
					}
					listed = None;
				}
				if settings.memory
					&& let Err(error) = memory.load()
				{
					tracing::warn!("Jarvis's memory could not load: {error:#}");
				}
				let history = memory.messages();
				// The host hears each action as it happens; memory keeps them with the answer.
				let actions = std::cell::RefCell::new(Vec::new());
				let record = |progress: Progress| {
					if let Progress::Action(action) = &progress {
						actions.borrow_mut().push(action.clone());
					}
					activity(progress);
				};
				let answer = runtime.block_on(async {
					let key = (settings.base_url.clone(), settings.model.clone());
					if listed
						.as_ref()
						.is_none_or(|(url, model, _)| (url, model) != (&key.0, &key.1))
					{
						let model = fetch_models(&settings)
							.await
							.ok()
							.and_then(|models| models.into_iter().find(|m| m.id == settings.model));
						listed = Some((key.0, key.1, model));
					}
					let model = listed.as_ref().and_then(|(_, _, model)| model.as_ref());
					settings.reasoning = supported_reasoning(&settings.reasoning, model);
					let max_output = model.and_then(|model| model.max_output);
					ask(
						&settings,
						osc.as_deref(),
						&history,
						&question,
						max_output,
						&record,
					)
					.await
				});
				let answered = answer.is_ok();
				if let Ok(text) = &answer {
					memory.push(&question, text, actions.take());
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
	/// A different base URL or model than the last question's first forgets the
	/// conversation: as [`Jarvis::forget`] does with memory on, and only this
	/// run's with it off.
	pub fn ask(&self, settings: Settings, question: &str, reply: Reply) {
		self.ask_with_activity(settings, question, Box::new(|_| {}), reply);
	}

	/// [`Jarvis::ask`], with `activity` told about each action taken while answering.
	pub fn ask_with_activity(
		&self,
		settings: Settings,
		question: &str,
		activity: Activity,
		reply: Reply,
	) {
		let _ = self
			.tx
			.send(Job::Ask(settings, question.to_owned(), activity, reply));
	}

	/// Sends `reply` the conversation so far. With `saved` (memory on) that includes
	/// the one kept from earlier runs, loaded as the next question would load it.
	pub fn history(&self, saved: bool, reply: Box<dyn FnOnce(History) + Send>) {
		let _ = self.tx.send(Job::History(saved, reply));
	}

	/// Forgets this run's conversation but keeps the one saved between runs.
	pub fn clear(&self) {
		let _ = self.tx.send(Job::Clear);
	}

	/// Forgets the conversation, including the one saved between runs.
	pub fn forget(&self) {
		let _ = self.tx.send(Job::Forget);
	}
}

/// Whether `settings` names a different API or model than the last question, which
/// it then records. The first question is no switch, so saved memory survives a
/// restart.
fn switched_model(last: &mut Option<(String, String)>, settings: &Settings) -> bool {
	let current = (settings.base_url.clone(), settings.model.clone());
	let switched = last.as_ref().is_some_and(|last| *last != current);
	*last = Some(current);
	switched
}

#[test]
fn only_a_different_api_or_model_counts_as_a_switch() {
	let settings = |base_url: &str, model: &str, nitro: bool| Settings {
		base_url: base_url.into(),
		model: model.into(),
		nitro,
		..Settings::default()
	};
	let mut last = None;
	assert!(!switched_model(&mut last, &settings("a", "m", false)));
	assert!(
		!switched_model(&mut last, &settings("a", "m", true)),
		"routing isn't a model"
	);
	assert!(switched_model(&mut last, &settings("a", "n", false)));
	assert!(switched_model(&mut last, &settings("b", "n", false)));
	assert!(!switched_model(&mut last, &settings("b", "n", false)));
}

/// The same tool call (name and arguments) this many times in one question ends it.
const REPEATS: usize = 3;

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
const SCREENSHOT_TOOL: &str = "screenshot";

fn screenshot_tool() -> ToolDefinition {
	ToolDefinition::new(
		ToolName::new(SCREENSHOT_TOOL).expect("non-empty tool name"),
		"See what the user sees in VRChat right now: their left eye's view in VR, or the \
		 game window in desktop mode. Use it when a question is about what they are \
		 looking at, such as what something is or what a sign says.",
		serde_json::json!({"type": "object", "properties": {}, "additionalProperties": false}),
	)
}

/// The longest side sent to the model: enough to read signs, and few image tokens.
const VIEW_SIZE: u32 = 1024;

/// What the user sees, with a caption for the model: the left eye while a VR app
/// draws through the capture layer, else SteamVR's view when it shows VRChat (on
/// the host's SteamVR connection), else VRChat's desktop window. Blocks.
fn screenshot() -> Result<(&'static str, image::RgbaImage), String> {
	if jarvis_vr_capture::vr_active() {
		let frame = jarvis_vr_capture::request(Duration::from_secs(3))?;
		let (width, height) = (frame.width, frame.height);
		let image = image::RgbaImage::from_raw(width, height, frame.into_rgba()?)
			.ok_or("The eye image is damaged.")?;
		return Ok(("The user's left eye in VR, now:", image));
	}
	// VRChat on SteamVR's OpenVR never loads the OpenXR layer; SteamVR's own
	// screenshot shows the view, through the host's SteamVR connection.
	#[cfg(any(target_os = "linux", windows))]
	match steamvr::screenshot() {
		Ok(image) => return Ok(("The user's view in VR through SteamVR, now:", image)),
		Err(why) => tracing::debug!("No SteamVR screenshot: {why}"),
	}
	#[cfg(any(target_os = "linux", windows))]
	return Ok(("VRChat's window on the desktop, now:", desktop::capture()?));
	#[cfg(not(any(target_os = "linux", windows)))]
	Err("Screenshots work only on Linux and Windows.".to_owned())
}

/// 32-bit little-endian pixels (blue, green, red, unused), as X11 and Windows
/// bitmaps give them, as opaque RGBA.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
fn bgrx_to_rgba(data: &[u8]) -> Vec<u8> {
	let (pixels, _) = data.as_chunks::<4>();
	pixels
		.iter()
		.flat_map(|[b, g, r, _]| [*r, *g, *b, 255])
		.collect()
}

#[test]
fn converts_desktop_pixels_to_opaque_rgba() {
	assert_eq!(
		bgrx_to_rgba(&[1, 2, 3, 0, 4, 5, 6, 9]),
		[3, 2, 1, 255, 6, 5, 4, 255]
	);
}

/// The screenshot as a JPEG for the model, with its caption, or why there is none.
fn screenshot_jpeg() -> Result<(&'static str, Vec<u8>), String> {
	let (caption, image) = screenshot()?;
	let small = image::DynamicImage::ImageRgba8(image)
		.thumbnail(VIEW_SIZE, VIEW_SIZE)
		.to_rgb8();
	let mut jpeg = Vec::new();
	image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80)
		.encode_image(&small)
		.map_err(|e| e.to_string())?;
	Ok((caption, jpeg))
}

/// The screenshot tool's result: the image, or the reason as text, with the JPEG
/// for the host's activity.
async fn screenshot_result() -> (Vec<ToolResultContent>, Option<Vec<u8>>) {
	use base64::Engine as _;
	use rig_core::completion::message::{DocumentSourceKind, Image, ImageMediaType};
	match tokio::task::spawn_blocking(screenshot_jpeg).await {
		Ok(Ok((caption, jpeg))) => (
			vec![
				ToolResultContent::text(caption),
				ToolResultContent::Image(Image {
					data: DocumentSourceKind::base64(
						base64::engine::general_purpose::STANDARD.encode(&jpeg),
					),
					media_type: Some(ImageMediaType::JPEG),
					detail: None,
					native: None,
				}),
			],
			Some(jpeg),
		),
		Ok(Err(why)) => (
			vec![ToolResultContent::text(format!("Could not see: {why}"))],
			None,
		),
		Err(_) => (
			vec![ToolResultContent::text(
				"Could not see: the capture stopped.",
			)],
			None,
		),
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
const SET_HEIGHT_TOOL: &str = "set_height";

fn osc_tools() -> [ToolDefinition; 3] {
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
	clamped_height(listing, |current| current + delta)
}

/// The height `target` picks from the current one, within the world's limits, or
/// why the avatar can't change size.
fn clamped_height(listing: &str, target: impl Fn(f32) -> f32) -> Result<f32, String> {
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

async fn resize(osc: &dyn Osc, delta: f32, activity: &dyn Fn(Progress)) -> anyhow::Result<String> {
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

/// Runs one tool call; every outcome, errors included, is text for the model.
async fn run_tool(call: &ToolCall, osc: Option<&dyn Osc>, settings: &Settings) -> String {
	let arguments = &call.function.arguments;
	let text = |key: &str| arguments.get(key).and_then(serde_json::Value::as_str);
	match (call.function.name.as_str(), osc) {
		(TIME_TOOL, _) => time_report(chrono::Utc::now(), text("utc_offset")),
		(
			name @ (vrchat::SEARCH_TOOL
			| vrchat::DESCRIBE_TOOL
			| vrchat::CALL_TOOL
			| vrchat::FRIEND_TOOL),
			_,
		) => vrchat::run(name, arguments, settings).await,
		(vrcx::QUERY_TOOL, _) => {
			let sql = text("sql").unwrap_or_default().to_owned();
			// SQLite blocks; it runs off the async thread.
			tokio::task::spawn_blocking(move || vrcx::run(&sql))
				.await
				.unwrap_or_else(|_| "The query stopped.".to_owned())
		}
		(FETCH_TOOL, _) => match text("url") {
			Some(url) => {
				tracing::info!(url = %url, "Jarvis is reading a page");
				fetch::page_text(url)
					.await
					.unwrap_or_else(|error| format!("Could not read the page: {error:#}"))
			}
			None => "Missing url.".to_owned(),
		},
		(SET_HEIGHT_TOOL, Some(osc)) => {
			let Some(height) = arguments.get("height").and_then(serde_json::Value::as_f64) else {
				return "Missing height.".to_owned();
			};
			let listing = match osc.query("/avatar").await {
				Ok(listing) => listing,
				Err(error) => return format!("Could not read: {error}"),
			};
			match clamped_height(&listing, |_| height as f32) {
				Ok(target) => match osc.send("/avatar/eyeheight", OscValue::Float(target)).await {
					Ok(()) => format!("Set the eye height to {target:.2} m."),
					Err(error) => format!("Could not send: {error}"),
				},
				Err(why) => why,
			}
		}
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
	activity: &dyn Fn(Progress),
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
	// No limit on rounds: the model calls tools until it answers. Only a call it
	// keeps repeating word for word ends the question, as it would never stop.
	let mut repeats: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
	for round in 1.. {
		let (prompt, earlier) = turns.split_last().expect("the question is always there");
		let mut request = CompletionRequest::new(prompt.clone())
			.messages(history.iter().chain(earlier).cloned())
			.preamble(PREAMBLE)
			.max_tokens(u64::from(max_tokens));
		request = request.tool(time_tool());
		request = request.tool(speech::tool());
		if settings.screenshot && cfg!(any(target_os = "linux", windows)) {
			request = request.tool(screenshot_tool());
		}
		if settings.fetch_pages {
			request = request.tool(fetch_tool());
		}
		if settings.osc_tools && osc.is_some() {
			request = request.tools(osc_tools());
		}
		// Without a contact every call would be refused, so the tools aren't offered.
		if settings.vrchat_api
			&& !settings.vrchat_contact.trim().is_empty()
			&& vrchat::has_session()
		{
			request = request.tools(vrchat::tools());
		}
		if settings.vrcx && vrcx::database().is_some() {
			request = request.tool(vrcx::tool());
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
		match settings.reasoning.as_str() {
			"" => {}
			// OpenRouter's unified `reasoning` object; other APIs take OpenAI's field.
			"off" if is_openrouter(&settings.base_url) => {
				extra.insert("reasoning".into(), serde_json::json!({"enabled": false}));
			}
			effort if is_openrouter(&settings.base_url) => {
				extra.insert("reasoning".into(), serde_json::json!({"effort": effort}));
			}
			"off" => {
				extra.insert("reasoning_effort".into(), "none".into());
			}
			effort => {
				extra.insert("reasoning_effort".into(), effort.into());
			}
		}
		if is_openrouter(&settings.base_url) {
			// OpenRouter's usage accounting: the reply's usage says what it cost.
			extra.insert("usage".into(), serde_json::json!({"include": true}));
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
		// Streamed, so the host can show the answer as it arrives; `finish` then
		// gives the same response a plain call would.
		let mut stream = model.stream(request)?;
		let mut streamed = String::new();
		let mut speech = speech::Speech::default();
		let read = async {
			while let Some(item) = stream.next().await {
				let item = item?;
				if let Item::Event(event) = &item {
					speech.event(event, activity);
				}
				if let Item::Event(StreamEvent::Text { text, .. }) = item
					&& !speech.started()
				{
					streamed.push_str(&text);
					activity(Progress::Text(plain(&streamed)));
				}
			}
			anyhow::Ok(())
		};
		tokio::time::timeout(Duration::from_secs(60), read)
			.await
			.context("Jarvis timed out")??;
		let response = stream.finish().await?;
		if let Some(cost) = response.raw["usage"]["cost"].as_f64() {
			activity(Progress::Cost(cost));
		}
		if let Some(searches) = web_searches(&response.raw) {
			activity(Progress::Action(searches));
		}
		let calls: Vec<_> = response
			.choice
			.iter()
			.filter_map(|content| match content {
				AssistantContent::ToolCall(call) => Some(call.clone()),
				_ => None,
			})
			.collect();
		if let Some(answer) = calls
			.iter()
			.find(|call| call.function.name.as_str() == speech::TOOL)
		{
			return speech.finish(&answer.function.arguments, activity);
		}
		if !calls.is_empty() && !streamed.is_empty() {
			// What streamed was a preface to tool calls, not the answer.
			activity(Progress::Text(String::new()));
		}
		if calls.is_empty() {
			let text = plain(&response.text());
			anyhow::ensure!(
				!text.is_empty(),
				"{}",
				last_failure.as_deref().unwrap_or(if round > 1 {
					"Jarvis used its tools but gave no answer"
				} else {
					"Jarvis returned no answer"
				})
			);
			return Ok(text);
		}
		for call in &calls {
			let signature = format!(
				"{} {}",
				call.function.name,
				serde_json::Value::Object(call.function.arguments.clone())
			);
			let count = repeats.entry(signature).or_default();
			*count += 1;
			anyhow::ensure!(
				*count < REPEATS,
				"{}",
				last_failure.as_deref().unwrap_or(&format!(
					"Jarvis kept repeating the same {} call without answering",
					call.function.name
				))
			);
		}
		let mut results = Vec::new();
		for call in &calls {
			let described = describe_call(&call.function.name, &call.function.arguments);
			if call.function.name == SCREENSHOT_TOOL {
				let (content, jpeg) = screenshot_result().await;
				let text = content.iter().find_map(|part| part.as_text()).unwrap_or("");
				let failed = text.starts_with("Could not");
				if failed {
					last_failure = Some(text.to_owned());
				}
				// The caption names what was seen ("The user's left eye in VR, now:").
				activity(Progress::Action(Action {
					summary: format!("{described}: {}", text.trim_end_matches(", now:")),
					detail: screenshot_detail(text, jpeg.as_deref()),
					image: jpeg,
				}));
				results.push(call.result(content));
				continue;
			}
			// Failures go back to the model as text, so it can answer without them.
			let text = tokio::time::timeout(Duration::from_secs(20), run_tool(call, osc, settings))
				.await
				.unwrap_or_else(|_| "The tool took too long and was stopped.".to_owned());
			let failed = ["Could not", "Missing", "The tool took too long"]
				.iter()
				.any(|start| text.starts_with(start));
			if failed {
				last_failure = Some(text.clone());
			}
			activity(Progress::Action(Action::new(
				format!("{described}: {}", if failed { text.as_str() } else { "ok" }),
				call_detail(&call.function.arguments, &text),
			)));
			results.push(call.result(vec![ToolResultContent::text(text)]));
		}
		turns.push(Message::from(response.choice.clone()));
		turns.push(Message::tool_results(results));
	}
	unreachable!("the rounds only end with an answer or an error")
}

/// A tool call for the activity: its name, then each argument as `key=value`.
fn describe_call(name: &str, arguments: &serde_json::Map<String, serde_json::Value>) -> String {
	let mut line = name.to_owned();
	for (key, value) in arguments {
		match value {
			serde_json::Value::String(text) => line.push_str(&format!(" {key}={text}")),
			other => line.push_str(&format!(" {key}={other}")),
		}
	}
	line
}

/// A tool call's arguments and result, for [`Action::detail`].
/// Calls without arguments show only their result.
fn call_detail(arguments: &serde_json::Map<String, serde_json::Value>, result: &str) -> String {
	if arguments.is_empty() {
		return result.to_owned();
	}
	let arguments = serde_json::to_string_pretty(arguments).unwrap_or_default();
	format!("Arguments:\n{arguments}\n\nResult:\n{result}")
}

/// What a screenshot saw and what the model got, for [`Action::detail`]; the
/// failure as it is when there is no image.
fn screenshot_detail(result: &str, jpeg: Option<&[u8]>) -> String {
	let Some(jpeg) = jpeg else {
		return result.to_owned();
	};
	let seen = result.trim_end_matches(", now:");
	// The header alone gives the size; nothing is decoded.
	let size =
		image::ImageReader::with_format(std::io::Cursor::new(jpeg), image::ImageFormat::Jpeg)
			.into_dimensions()
			.map_or(String::new(), |(width, height)| {
				format!("{width}×{height} ")
			});
	format!(
		"{seen}, sent to the model as a {size}JPEG of {} KB.",
		jpeg.len().div_ceil(1024)
	)
}

#[test]
fn details_skip_empty_arguments_and_size_screenshots() {
	assert_eq!(call_detail(&serde_json::Map::new(), "noon"), "noon");
	let arguments = serde_json::json!({"url": "https://a.com"});
	assert!(call_detail(arguments.as_object().unwrap(), "text").starts_with("Arguments:\n{"));
	let mut jpeg = Vec::new();
	image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
		.encode_image(&image::RgbImage::new(4, 2))
		.unwrap();
	assert_eq!(
		screenshot_detail("VRChat's window on the desktop, now:", Some(&jpeg)),
		"VRChat's window on the desktop, sent to the model as a 4×2 JPEG of 1 KB."
	);
	assert_eq!(
		screenshot_detail("Could not see: no window", None),
		"Could not see: no window"
	);
}

/// OpenRouter's web searches in one response, for the activity: the sites its
/// citations name (the summary) and their addresses and titles (the detail), or
/// `None` when it didn't search. The query isn't reported.
fn web_searches(raw: &serde_json::Value) -> Option<Action> {
	let count = raw["usage"]["server_tool_use"]["web_search_requests"]
		.as_u64()
		.unwrap_or(0);
	let mut sites: Vec<&str> = Vec::new();
	let mut sources = Vec::new();
	for citation in raw["choices"][0]["message"]["annotations"]
		.as_array()
		.into_iter()
		.flatten()
	{
		let Some(url) = citation["url_citation"]["url"].as_str() else {
			continue;
		};
		let title = citation["url_citation"]["title"].as_str().unwrap_or("");
		sources.push(if title.is_empty() {
			url.to_owned()
		} else {
			format!("{title}\n{url}")
		});
		let host = url
			.split("://")
			.nth(1)
			.and_then(|rest| rest.split('/').next())
			.filter(|host| !host.is_empty());
		if let Some(host) = host.filter(|host| !sites.contains(host)) {
			sites.push(host);
		}
	}
	if count == 0 && sites.is_empty() {
		return None;
	}
	let times = if count > 1 {
		format!(" x{count}")
	} else {
		String::new()
	};
	let found = if sites.is_empty() {
		"no sources cited".to_owned()
	} else {
		sites.join(", ")
	};
	let detail = match sources.is_empty() {
		true => format!("{} searches, no sources cited.", count.max(1)),
		false => format!("Sources cited:\n\n{}", sources.join("\n\n")),
	};
	Some(Action::new(format!("web_search{times}: {found}"), detail))
}

#[test]
fn describes_tool_calls_and_web_searches_for_the_activity() {
	let arguments = serde_json::json!({"address": "/input/Jump", "value": true});
	assert_eq!(
		describe_call("osc_send", arguments.as_object().unwrap()),
		"osc_send address=/input/Jump value=true"
	);
	assert_eq!(
		describe_call("current_time", &serde_json::Map::new()),
		"current_time"
	);
	let raw = serde_json::json!({
		"usage": {"server_tool_use": {"web_search_requests": 2}},
		"choices": [{"message": {"annotations": [
			{"type": "url_citation", "url_citation": {"url": "https://a.com/x"}},
			{"type": "url_citation", "url_citation": {"url": "https://b.org"}},
			{"type": "url_citation", "url_citation": {"url": "https://a.com/y"}}
		]}}]
	});
	assert_eq!(
		web_searches(&raw)
			.map(|searches| searches.summary)
			.as_deref(),
		Some("web_search x2: a.com, b.org")
	);
	assert!(
		web_searches(&raw)
			.unwrap()
			.detail
			.contains("https://a.com/y")
	);
	assert_eq!(
		web_searches(&serde_json::json!({"choices": [{"message": {}}]})),
		None
	);
}

/// The reasoning effort to send: `wanted` when the model's listing allows it, else
/// empty (the model's default), so a choice left over from another model can't
/// make every request fail. Models the list lacks, and lists that say nothing about
/// parameters (most non-OpenRouter APIs), get `wanted` as it is.
fn supported_reasoning(wanted: &str, model: Option<&ModelInfo>) -> String {
	let allowed = match (wanted, model) {
		("", _) | (_, None) => true,
		("off", Some(model)) => model.reasoning.as_ref().map_or_else(
			|| model.parameters.is_empty() || model.parameters.iter().any(|p| p == "reasoning"),
			|reasoning| !reasoning.mandatory,
		),
		(effort, Some(model)) => model.reasoning.as_ref().map_or_else(
			|| {
				model.parameters.is_empty()
					|| model.parameters.iter().any(|p| p.starts_with("reasoning"))
			},
			|reasoning| reasoning.efforts.iter().any(|e| e == effort),
		),
	};
	if !allowed {
		tracing::info!(
			"{} doesn't take reasoning \"{wanted}\"; using its default",
			model.map_or("", |m| &m.id)
		);
		return String::new();
	}
	wanted.to_owned()
}

#[test]
fn drops_reasoning_the_model_does_not_list() {
	let glm = ModelInfo {
		id: "glm".into(),
		parameters: vec!["reasoning".into()],
		reasoning: Some(Reasoning {
			mandatory: true,
			efforts: vec!["max".into(), "low".into()],
			..Reasoning::default()
		}),
		..ModelInfo::default()
	};
	assert_eq!(supported_reasoning("low", Some(&glm)), "low");
	assert_eq!(supported_reasoning("high", Some(&glm)), "");
	assert_eq!(supported_reasoning("off", Some(&glm)), "", "mandatory");
	let plain = ModelInfo {
		parameters: vec!["tools".into()],
		..ModelInfo::default()
	};
	assert_eq!(supported_reasoning("low", Some(&plain)), "");
	// Lists that say nothing, and models they lack, are trusted.
	assert_eq!(
		supported_reasoning("low", Some(&ModelInfo::default())),
		"low"
	);
	assert_eq!(supported_reasoning("low", None), "low");
	assert_eq!(supported_reasoning("", Some(&plain)), "");
}

impl Settings {
	/// What a new install starts with, and what a saved file's missing entries
	/// become. Memory starts off: it keeps spoken questions on disk.
	pub fn saved_defaults() -> Self {
		Self {
			base_url: DEFAULT_BASE_URL.into(),
			model: DEFAULT_MODEL.into(),
			nitro: true,
			web_search: true,
			fetch_pages: true,
			osc_tools: true,
			..Self::default()
		}
	}

	/// The saved settings with the saved key, or `None` when nothing is saved yet
	/// or the file doesn't parse (logged, and moved to `jarvis.toml.bad`).
	pub fn load() -> Option<Self> {
		let path = config_path()?;
		let text = std::fs::read_to_string(&path).ok()?;
		match Self::from_toml(&text) {
			Ok(settings) => Some(Self {
				key: load_key(),
				..settings
			}),
			Err(error) => {
				// Kept aside, so saving the defaults later doesn't lose what was in it.
				let backup = path.with_extension("toml.bad");
				tracing::warn!(
					"Ignoring unreadable {} (moved to {}): {error}",
					path.display(),
					backup.display()
				);
				let _ = std::fs::rename(&path, &backup);
				None
			}
		}
	}

	/// Saves everything but the key, which [`save_key`] stores.
	pub fn save(&self) -> anyhow::Result<()> {
		let path = config_path().context("No configuration folder available")?;
		std::fs::create_dir_all(path.parent().unwrap_or(&path))?;
		// Renamed into place, so a crash mid-write never leaves half a file.
		let partial = path.with_extension("toml.part");
		std::fs::write(&partial, toml::to_string(self)?)?;
		std::fs::rename(&partial, &path)?;
		Ok(())
	}

	fn from_toml(text: &str) -> Result<Self, toml::de::Error> {
		toml::from_str(text)
	}
}

/// Beside the key, in the folder poibox (the first host) named.
fn config_path() -> Option<std::path::PathBuf> {
	Some(dirs::config_dir()?.join("poibox").join("jarvis.toml"))
}

#[test]
fn saved_settings_round_trip_without_the_key() {
	let settings = Settings {
		model: "z/m".into(),
		reasoning: "low".into(),
		screenshot: true,
		key: "secret".into(),
		..Settings::saved_defaults()
	};
	let text = toml::to_string(&settings).unwrap();
	assert!(!text.contains("secret") && !text.contains("key"), "{text}");
	// No `assert_eq!`: `Settings` has no `Debug`, so the key can't be printed.
	assert!(
		Settings::from_toml(&text).unwrap()
			== Settings {
				key: String::new(),
				..settings
			}
	);
	// Entries a file doesn't have, such as ones added later, get the defaults.
	let partial = Settings::from_toml("model = 'z/m'").unwrap();
	assert!(
		partial
			== Settings {
				model: "z/m".into(),
				..Settings::saved_defaults()
			}
	);
	assert!(Settings::from_toml("nitro = 'yes'").is_err());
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
	assert_eq!(question("Hey Jarvis, hello"), Some("hello"));
	assert_eq!(question("hey, jarvis: what's up?"), Some("what's up?"));
	for text in [
		"Jarvis.",
		"Jarvis",
		"Hey Jarvis.",
		"Hey there Jarvis, hello",
		"Heyjarvis hello",
		"Hey",
		"Jarvisfoo bar",
		"",
		"Jar",
		"héllo jarvis",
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
		.block_on(ask(&settings, None, &[], "hello", None, &|_| {}))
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
			let streaming = serde_json::from_slice::<serde_json::Value>(&body)
				.is_ok_and(|request| request["stream"] == true);
			if streaming {
				write!(
					reader.get_mut(),
					"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{}",
					sse_chunks(&message, finish)
				)
				.unwrap();
				bodies.push(String::from_utf8(body).unwrap());
				continue;
			}
			let reply = serde_json::json!({
				"id": "test", "object": "chat.completion", "created": 0, "model": "test",
				"choices": [{"index": 0, "finish_reason": finish, "message": message}],
				"usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2, "cost": 0.0015}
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

/// `message` as a streamed reply: text in two pieces (so streaming shows), tool
/// calls whole, then the finish with usage and `[DONE]`.
#[cfg(test)]
fn sse_chunks(message: &serde_json::Value, finish: &str) -> String {
	let chunk = |delta: serde_json::Value, finish: Option<&str>| {
		let mut chunk = serde_json::json!({
			"id": "test", "object": "chat.completion.chunk", "created": 0, "model": "test",
			"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]
		});
		if finish.is_some() {
			chunk["usage"] = serde_json::json!({"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2, "cost": 0.0015});
		}
		format!("data: {chunk}\n\n")
	};
	let mut out = String::new();
	if let Some(text) = message["content"].as_str() {
		let half = text
			.char_indices()
			.nth(text.chars().count() / 2)
			.map_or(0, |(at, _)| at);
		for piece in [&text[..half], &text[half..]] {
			out += &chunk(
				serde_json::json!({"role": "assistant", "content": piece}),
				None,
			);
		}
	}
	if let Some(calls) = message["tool_calls"].as_array() {
		let calls: Vec<_> = calls
			.iter()
			.enumerate()
			.map(|(index, call)| {
				let mut call = call.clone();
				call["index"] = index.into();
				call
			})
			.collect();
		out += &chunk(
			serde_json::json!({"role": "assistant", "tool_calls": calls}),
			None,
		);
	}
	out += &chunk(serde_json::json!({}), Some(finish));
	out + "data: [DONE]\n\n"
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
		.block_on(ask(
			&settings,
			None,
			&[],
			"What's on my router page?",
			None,
			&|_| {},
		))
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
			screenshot: false,
			vrchat_api: false,
			vrchat_allow_unsafe: false,
			vrchat_contact: String::new(),
			vrcx: false,
			reasoning: "low".into(),
			key: "test-key".into(),
		};
		let answer = runtime()
			.unwrap()
			.block_on(ask(
				&settings,
				None,
				&[],
				"Capital of France?",
				Some(4096),
				&|_| {},
			))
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
		if openrouter {
			assert_eq!(body["reasoning"]["effort"], "low", "{body}");
		} else {
			assert_eq!(body["reasoning_effort"], "low", "{body}");
		}
		// OpenRouter is asked to say what each request cost.
		assert_eq!(body["usage"]["include"] == true, openrouter, "{body}");
		// Anthropic through OpenRouter caches only when asked.
		assert_eq!(body.get("cache_control").is_some(), openrouter, "{body}");
	}
}

#[test]
fn speaks_first_sentence_before_the_server_sends_the_next_one() {
	use std::io::{BufRead, Read, Write};
	let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
	let url = format!("http://{}/v1", listener.local_addr().unwrap());
	let (sent, received) = mpsc::channel();
	let server = std::thread::spawn(move || {
		let (socket, _) = listener.accept().unwrap();
		let mut socket = std::io::BufReader::new(socket);
		let mut length = 0;
		loop {
			let mut line = String::new();
			socket.read_line(&mut line).unwrap();
			if line == "\r\n" {
				break;
			}
			if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
				length = value.trim().parse().unwrap();
			}
		}
		let mut body = vec![0; length];
		socket.read_exact(&mut body).unwrap();
		let chunk = |delta, finish| {
			format!(
				"data: {}\n\n",
				serde_json::json!({"id":"test","object":"chat.completion.chunk","created":0,"model":"test","choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
			)
		};
		let first = chunk(
			serde_json::json!({"role":"assistant","tool_calls":[{"index":0,"id":"answer","type":"function","function":{"name":speech::TOOL,"arguments":r#"{"sentences":["First.","#}}]}),
			None::<&str>,
		);
		write!(
			socket.get_mut(),
			"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{first}"
		)
		.unwrap();
		socket.get_mut().flush().unwrap();
		assert_eq!(
			received.recv_timeout(Duration::from_secs(5)).unwrap(),
			"First."
		);
		let rest = chunk(
			serde_json::json!({"tool_calls":[{"index":0,"function":{"arguments":r#""Second."]}"#}}]}),
			None,
		);
		let done = chunk(serde_json::json!({}), Some("tool_calls"));
		write!(socket.get_mut(), "{rest}{done}data: [DONE]\n\n").unwrap();
	});
	let settings = Settings {
		base_url: url,
		model: "local".into(),
		key: "test-key".into(),
		..Settings::default()
	};
	let spoken = std::cell::RefCell::new(Vec::new());
	let answer = runtime()
		.unwrap()
		.block_on(ask(&settings, None, &[], "Question", None, &|event| {
			if let Progress::Sentence(text) = event {
				let _ = sent.send(text.clone());
				spoken.borrow_mut().push(text);
			}
		}))
		.unwrap();
	server.join().unwrap();
	assert_eq!(answer, "First. Second.");
	assert_eq!(spoken.into_inner(), ["First.", "Second."]);
}

#[test]
fn final_answer_streams_committed_sentences_and_never_speaks_tool_prefaces() {
	let preface = serde_json::json!({"role":"assistant", "content":"Let me check.", "tool_calls":[{"id":"time", "type":"function", "function":{"name":TIME_TOOL, "arguments":"{}"}}]});
	let mut final_answer = serde_json::json!({"role":"assistant", "content":"Discard this preface.", "tool_calls":[{"id":"answer", "type":"function", "function":{"name":speech::TOOL,"arguments":r#"{"sentences":["First answer.","Another sentence."]}"#}}]});
	final_answer["tool_calls"].as_array_mut().unwrap().push(serde_json::json!({"id":"ignored-after-answer","type":"function","function":{"name":TIME_TOOL,"arguments":"{}"}}));
	let (url, server) = fake_chat_server(vec![preface, final_answer]);
	let settings = Settings {
		base_url: url,
		model: "local".into(),
		key: "test-key".into(),
		..Settings::default()
	};
	let progress = std::cell::RefCell::new(Vec::new());
	let answer = runtime()
		.unwrap()
		.block_on(ask(&settings, None, &[], "Question", None, &|event| {
			progress.borrow_mut().push(event)
		}))
		.unwrap();
	assert_eq!(answer, "First answer. Another sentence.");
	server.join().unwrap();
	let spoken: Vec<_> = progress
		.into_inner()
		.into_iter()
		.filter_map(|p| {
			if let Progress::Sentence(text) = p {
				Some(text)
			} else {
				None
			}
		})
		.collect();
	assert_eq!(spoken, ["First answer.", "Another sentence."]);
}

#[test]
fn streams_the_answer_and_clears_a_preface_to_tool_calls() {
	let preface = serde_json::json!({"role": "assistant", "content": "Let me check.", "tool_calls": [{
		"id": "call", "type": "function", "function": {"name": TIME_TOOL, "arguments": "{}"}
	}]});
	let (url, server) = fake_chat_server(vec![preface, answer("It is noon.")]);
	let settings = Settings {
		base_url: url,
		model: "local".into(),
		key: "test-key".into(),
		..Settings::default()
	};
	let progress = std::cell::RefCell::new(Vec::new());
	let reply = runtime()
		.unwrap()
		.block_on(ask(&settings, None, &[], "Time?", None, &|p| {
			progress.borrow_mut().push(p)
		}))
		.unwrap();
	assert_eq!(reply, "It is noon.");
	server.join().unwrap();
	let progress = progress.into_inner();
	let text = |s: &str| Progress::Text(s.into());
	let texts: Vec<_> = progress
		.iter()
		.filter(|p| matches!(p, Progress::Text(_)))
		.cloned()
		.collect();
	// Each piece grows the text; the preface is cleared once it turns into a call.
	assert_eq!(
		texts,
		[
			text("Let me"),
			text("Let me check."),
			text(""),
			text("It is"),
			text("It is noon.")
		]
	);
	let time = progress
		.iter()
		.position(|p| matches!(p, Progress::Action(a) if a.summary.starts_with("current_time")));
	assert!(
		time.is_some_and(|at| progress[at - 1] == text("")),
		"{progress:?}"
	);
	// Each round's reported cost reaches the host.
	let costs = progress
		.iter()
		.filter(|p| **p == Progress::Cost(0.0015))
		.count();
	assert_eq!(costs, 2, "{progress:?}");
}

#[test]
fn stops_a_call_repeated_word_for_word() {
	let call = serde_json::json!({"role": "assistant", "content": null, "tool_calls": [{
		"id": "call", "type": "function",
		"function": {"name": TIME_TOOL, "arguments": "{}"}
	}]});
	let (url, server) = fake_chat_server(vec![call; REPEATS]);
	let settings = Settings {
		base_url: url,
		model: "local".into(),
		key: "test-key".into(),
		..Settings::default()
	};
	let error = runtime()
		.unwrap()
		.block_on(ask(&settings, None, &[], "Time?", None, &|_| {}))
		.unwrap_err();
	assert!(
		error
			.to_string()
			.contains("kept repeating the same current_time call"),
		"{error}"
	);
	assert_eq!(server.join().unwrap().len(), REPEATS);
}

#[test]
fn keeps_calling_tools_until_the_model_answers() {
	// More rounds than the old limit of 10, each a different call (a call repeated
	// word for word would be stopped).
	let mut replies: Vec<_> = (0..12)
		.map(|n| {
			let arguments = format!("{{\"url\":\"http://127.0.0.1/{n}\"}}");
			serde_json::json!({"role": "assistant", "content": null, "tool_calls": [{
				"id": "call", "type": "function",
				"function": {"name": FETCH_TOOL, "arguments": arguments}
			}]})
		})
		.collect();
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
		.block_on(ask(&settings, None, &[], "Go.", None, &|_| {}))
		.unwrap();
	assert_eq!(reply, "Done.");
	let bodies = server.join().unwrap();
	assert_eq!(bodies.len(), 13);
	// Every round may use tools.
	for body in &bodies {
		let body: serde_json::Value = serde_json::from_str(body).unwrap();
		assert!(
			body["tool_choice"].is_null() || body["tool_choice"] == "auto",
			"{body}"
		);
	}
}
