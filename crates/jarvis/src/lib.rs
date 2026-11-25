//! Jarvis: a spoken assistant on any OpenAI-compatible chat API, through rig.
//! A finished sentence that starts with "Jarvis" is a question for it.

use std::sync::mpsc;
use std::time::Duration;

use anyhow::Context;

mod fetch;
use rig_core::completion::message::{AssistantContent, ToolName, ToolResultContent};
use rig_core::completion::{CompletionRequest, Message, ToolDefinition};
use rig_core::providers::openai::{OpenAI, OpenAIConfig};

pub const DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";
pub const DEFAULT_MODEL: &str = "anthropic/claude-haiku-5.5";

/// Replies are spoken aloud and shown in a 144-character chatbox, so they must be tiny.
const PREAMBLE: &str = "You are Jarvis, a voice assistant inside a VRChat speech app. \
	You can search the web for current facts when a question needs them. \
	Be extremely brief: answer in one short sentence, ideally under 15 words, never more \
	than two. Give only the answer, with no greeting, preamble, caveats, follow-up offers \
	or questions back. Use plain spoken words: no lists, markdown, emoji or URLs.";

/// Earlier exchanges kept as context, so follow-up questions make sense.
const HISTORY_TURNS: usize = 8;

/// Where to reach the model; snapshot by each question.
#[derive(Clone, Default)]
pub struct Settings {
	pub base_url: String,
	pub model: String,
	/// OpenRouter's throughput-first provider routing: the `:nitro` model suffix.
	pub nitro: bool,
	/// OpenRouter's web search plugin; ignored for other base URLs, which may reject it.
	pub web_search: bool,
	/// Offer the page fetch tool, for APIs and models that support tool calls.
	pub fetch_pages: bool,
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

	/// Whether requests carry OpenRouter's web plugin.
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

type Reply = Box<dyn FnOnce(anyhow::Result<String>) + Send>;

/// Answers questions one at a time on its own thread, keeping a short history.
pub struct Jarvis {
	tx: mpsc::Sender<(Settings, String, Reply)>,
}

impl Jarvis {
	pub fn new() -> Self {
		let (tx, rx) = mpsc::channel::<(Settings, String, Reply)>();
		std::thread::spawn(move || {
			let runtime = match runtime() {
				Ok(runtime) => runtime,
				Err(error) => return tracing::error!("Jarvis could not start: {error}"),
			};
			let mut history: Vec<Message> = Vec::new();
			// The output limit the API reported for the last model, so it isn't refetched.
			let mut limits: Option<(String, String, Option<u32>)> = None;
			for (settings, question, reply) in rx {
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
					ask(&settings, &history, &question, max_output).await
				});
				if let Ok(text) = &answer {
					history.push(Message::user(question));
					history.push(Message::assistant(text.clone()));
					let excess = history.len().saturating_sub(HISTORY_TURNS * 2);
					history.drain(..excess);
				}
				reply(answer);
			}
		});
		Self { tx }
	}

	/// Asks `question`; `reply` runs on Jarvis's thread with the answer or error.
	pub fn ask(&self, settings: Settings, question: &str, reply: Reply) {
		let _ = self.tx.send((settings, question.to_owned(), reply));
	}
}

impl Default for Jarvis {
	fn default() -> Self {
		Self::new()
	}
}

/// Model rounds per question: answers, or tool calls followed by an answer.
const MAX_ROUNDS: usize = 4;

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

async fn ask(
	settings: &Settings,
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
	for _ in 0..MAX_ROUNDS {
		let (prompt, earlier) = turns.split_last().expect("the question is always there");
		let mut request = CompletionRequest::new(prompt.clone())
			.messages(history.iter().chain(earlier).cloned())
			.preamble(PREAMBLE)
			.max_tokens(u64::from(max_tokens));
		if settings.fetch_pages {
			request = request.tool(fetch_tool());
		}
		if settings.searches_web() {
			// OpenRouter uses the model's native search where it has one (Claude decides
			// when to search), otherwise its own; a few results keep replies quick.
			request = request.additional_params(serde_json::json!({
				"plugins": [{"id": "web", "max_results": 3}]
			}));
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
			let text = response.text().trim().to_owned();
			anyhow::ensure!(!text.is_empty(), "Jarvis returned no answer");
			return Ok(text);
		}
		let mut results = Vec::new();
		for call in &calls {
			// Failures go back to the model as text, so it can answer without the page.
			let text = match (
				call.function.name.as_str(),
				call.function.arguments.get("url"),
			) {
				(FETCH_TOOL, Some(serde_json::Value::String(url))) => {
					tracing::info!(url = %url, "Jarvis is reading a page");
					fetch::page_text(url)
						.await
						.unwrap_or_else(|error| format!("Could not read the page: {error:#}"))
				}
				_ => "Unknown tool or missing url.".to_owned(),
			};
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
		.block_on(ask(&settings, &[], "hello", None))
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
		.block_on(ask(&settings, &[], "What's on my router page?", None))
		.unwrap();
	assert_eq!(reply, "I can't read that page.");
	let bodies = server.join().unwrap();
	let first: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
	assert_eq!(first["tools"][0]["function"]["name"], FETCH_TOOL, "{first}");
	// The refusal went back as the tool result, after the assistant's call.
	let second = &bodies[1];
	assert!(
		second.contains("call_1") && second.contains("can't be read"),
		"{second}"
	);
}

#[test]
fn sends_the_web_plugin_only_to_openrouter() {
	for (openrouter, expect_plugin) in [(true, true), (false, false)] {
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
			fetch_pages: false,
			key: "test-key".into(),
		};
		let answer = runtime()
			.unwrap()
			.block_on(ask(&settings, &[], "Capital of France?", Some(4096)))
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
		assert_eq!(body.get("plugins").is_some(), expect_plugin, "{body}");
	}
}
