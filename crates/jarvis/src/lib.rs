//! Jarvis: a spoken assistant on any OpenAI-compatible chat API, through rig.
//! A finished sentence that starts with "Jarvis" is a question for it.

use std::sync::mpsc;
use std::time::Duration;

use anyhow::Context;
use rig_core::completion::{CompletionRequest, Message};
use rig_core::providers::openai::{OpenAI, OpenAIConfig};

pub const DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";
pub const DEFAULT_MODEL: &str = "anthropic/claude-haiku-5.5";

/// Replies are spoken aloud and shown in a 144-character chatbox, so they must be tiny.
const PREAMBLE: &str = "You are Jarvis, a voice assistant inside a VRChat speech app. \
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

	fn client(&self) -> OpenAI {
		OpenAIConfig::new(self.key.clone())
			.with_base_url(self.base_url.trim_end_matches('/'))
			.client()
	}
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

async fn ask(
	settings: &Settings,
	history: &[Message],
	question: &str,
	max_output: Option<u32>,
) -> anyhow::Result<String> {
	anyhow::ensure!(
		!settings.key.is_empty(),
		"Add an API key in Output → Jarvis"
	);
	// Room for any reasoning before the short reply, within what the model allows.
	// No sampling parameters: some models (Claude Haiku 5.5) reject non-default values.
	let max_tokens = max_output.map_or(8192, |max| max.min(8192));
	let request = CompletionRequest::new(question)
		.messages(history.iter().cloned())
		.preamble(PREAMBLE)
		.max_tokens(u64::from(max_tokens));
	let response = tokio::time::timeout(
		Duration::from_secs(60),
		settings.client().chat(settings.model_id()).call(request),
	)
	.await
	.context("Jarvis timed out")??;
	let text = response.text().trim().to_owned();
	anyhow::ensure!(!text.is_empty(), "Jarvis returned no answer");
	Ok(text)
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
