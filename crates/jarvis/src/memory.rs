//! Jarvis's memory over rig-memory. The conversation only grows (so the API's prompt
//! cache keeps matching its prefix) until it passes `COMPACT_AT` tokens; then all but
//! the newest exchanges become one summary. With memory on it is saved between runs.

use std::path::PathBuf;

use anyhow::Context;
use rig_core::catalog::ModelSpec;
use rig_core::completion::Message;
use rig_core::completion::message::UserContent;
use rig_core::conversation::Conversation;
use rig_core::providers::registry::{Format, ProviderId};
use rig_memory::{DirStore, SummaryState};

use crate::{Action, Exchange, History, Settings};

const LOG: &str = "jarvis";
/// Beside the saved conversation: each answer's actions, which the model never sees.
const ACTIONS: &str = "actions.json";
/// Estimated tokens of history that trigger a compaction. Exchanges are tiny (only
/// final questions and answers are kept), so this is dozens of them.
pub(crate) const COMPACT_AT: u64 = 4000;
/// Newest messages (questions and answers) kept word for word by a compaction.
pub(crate) const KEEP_MESSAGES: usize = 8;
const FOCUS: &str = "This is a voice assistant's chat. Keep only what helps later answers: \
	who the user is, their preferences, facts they shared and topics still open. Under 150 words.";

pub(crate) struct Memory {
	conversation: Conversation,
	/// The saved session, opened when memory is first on.
	store: Option<DirStore>,
	dir: Option<PathBuf>,
	/// What was done for each answer, for hosts to show again (`history`); matched
	/// to the conversation by question and answer, so compaction needs no bookkeeping.
	actions: Vec<Exchange>,
}

impl Memory {
	pub fn new(dir: Option<PathBuf>) -> Self {
		Self {
			conversation: Conversation::new(),
			store: None,
			dir,
			actions: Vec::new(),
		}
	}

	/// `<data dir>/poibox/jarvis-memory`.
	pub fn default_dir() -> Option<PathBuf> {
		Some(dirs::data_dir()?.join("poibox").join("jarvis-memory"))
	}

	pub fn messages(&self) -> Vec<Message> {
		self.conversation
			.messages()
			.iter()
			.map(|message| Message::clone(message))
			.collect()
	}

	/// The conversation for a host to show: summaries at the front are only counted,
	/// then questions and answers alternate, each with the actions taken for it.
	pub fn history(&self) -> History {
		let (summarized, pairs) = self.pairs();
		let exchanges = pairs
			.into_iter()
			.map(|(question, answer)| {
				let actions = self
					.actions
					.iter()
					.rev()
					.find(|done| done.question == question && done.answer == answer)
					.map(|done| done.actions.clone())
					.unwrap_or_default();
				Exchange {
					question,
					answer,
					actions,
				}
			})
			.collect();
		History {
			summarized,
			exchanges,
		}
	}

	/// Whether summaries lead the conversation, and its questions and answers after them.
	fn pairs(&self) -> (bool, Vec<(String, String)>) {
		let summaries = rig_memory::summarized_prefix(&self.conversation);
		let text = |message: &Message| match message {
			Message::User { content } => content
				.iter()
				.filter_map(|part| match part {
					UserContent::Text(text) => Some(text.text.as_str()),
					_ => None,
				})
				.collect::<Vec<_>>()
				.join("\n"),
			Message::Assistant(answer) => answer.text(),
			Message::System { content } => content.clone(),
		};
		let messages = self.conversation.messages();
		let pairs = messages[summaries.min(messages.len())..]
			.chunks(2)
			.filter_map(|pair| match pair {
				[question, answer] => Some((text(question), text(answer))),
				_ => None,
			})
			.collect();
		(summaries > 0, pairs)
	}

	/// Opens and loads the saved conversation the first time memory is on; anything
	/// said meanwhile follows it.
	pub fn load(&mut self) -> anyhow::Result<()> {
		if self.store.is_some() {
			return Ok(());
		}
		let dir = self
			.dir
			.clone()
			.context("No data folder for Jarvis's memory")?;
		// Spoken questions are private: only this user may read them.
		let mut builder = std::fs::DirBuilder::new();
		builder.recursive(true);
		#[cfg(unix)]
		std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
		builder.create(&dir)?;
		let store = DirStore::open(&dir)?;
		let mut saved = rig_memory::load(&store, LOG)?;
		for message in self.conversation.messages() {
			saved.push(Message::clone(message));
		}
		self.conversation = saved;
		// A missing or unreadable file only loses what is shown again, never the answers.
		let mut actions: Vec<Exchange> = std::fs::read(dir.join(ACTIONS))
			.ok()
			.and_then(|bytes| serde_json::from_slice(&bytes).ok())
			.unwrap_or_default();
		actions.append(&mut self.actions);
		self.actions = actions;
		self.store = Some(store);
		Ok(())
	}

	pub fn push(&mut self, question: &str, answer: &str, actions: Vec<Action>) {
		self.conversation.push(Message::user(question));
		self.conversation.push(Message::assistant(answer));
		if !actions.is_empty() {
			self.actions.push(Exchange {
				question: question.to_owned(),
				answer: answer.to_owned(),
				actions,
			});
		}
	}

	/// Saves unsaved changes when memory is on (loaded).
	pub fn save(&mut self) -> anyhow::Result<()> {
		if let Some(store) = &self.store {
			rig_memory::save(store, LOG, &mut self.conversation)?;
			// Only exchanges still in the conversation, so summarized ones drop out.
			let (_, pairs) = self.pairs();
			self.actions.retain(|done| {
				pairs
					.iter()
					.any(|(q, a)| *q == done.question && *a == done.answer)
			});
			if let Some(dir) = &self.dir {
				let partial = dir.join(format!("{ACTIONS}.part"));
				std::fs::write(&partial, serde_json::to_vec(&self.actions)?)?;
				std::fs::rename(&partial, dir.join(ACTIONS))?;
			}
		}
		Ok(())
	}

	/// Forgets this run's conversation, leaving any saved session on disk.
	pub fn clear(&mut self) {
		self.conversation = Conversation::new();
		self.store = None;
		self.actions.clear();
	}

	/// Forgets everything, the saved session included.
	pub fn forget(&mut self) -> std::io::Result<()> {
		self.conversation = Conversation::new();
		self.store = None;
		self.actions.clear();
		match self.dir.as_ref().map(std::fs::remove_dir_all) {
			Some(Err(e)) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
			_ => Ok(()),
		}
	}

	pub fn needs_compaction(&self) -> bool {
		rig_memory::estimate_tokens(self.conversation.messages()) > COMPACT_AT
	}

	/// Replaces all but the newest `KEEP_MESSAGES` with a summary written by the model.
	pub async fn compact(&mut self, settings: &Settings) -> anyhow::Result<()> {
		let messages = self.conversation.messages();
		// Questions and answers alternate, so this cut always starts at a question.
		let summaries = rig_memory::summarized_prefix(&self.conversation);
		let first_kept = messages.len().saturating_sub(KEEP_MESSAGES).max(summaries);
		let first_kept = first_kept - (first_kept - summaries) % 2;
		let Some(preparation) = rig_memory::prepare_compaction_at(&self.conversation, first_kept)
		else {
			return Ok(());
		};
		anyhow::ensure!(
			preparation.turn_prefix.is_empty(),
			"Jarvis's memory would split an exchange"
		);
		let provider = ProviderId::new("openai", Format::OpenAi).context("No OpenAI provider")?;
		let spec = ModelSpec::new(provider, settings.model_id());
		let request = rig_memory::summary_request(
			&preparation.to_summarize,
			(preparation.previous.as_ref(), FOCUS),
			&spec,
			None,
		)?
		// Room for reasoning before a short summary.
		.max_tokens(4096);
		let model = settings.client().chat(settings.model_id());
		let response =
			tokio::time::timeout(std::time::Duration::from_secs(60), model.call(request))
				.await
				.context("Summarizing Jarvis's memory timed out")??;
		let summary = rig_memory::summary_text(&response, "Jarvis's memory")?;
		let state = SummaryState {
			summary,
			..SummaryState::default()
		};
		rig_memory::apply_summary(&mut self.conversation, &preparation.replaces, &state)
			.context("Jarvis's memory changed while it was summarized")?;
		self.save()
	}
}

#[test]
fn remembers_between_runs_and_summarizes_old_exchanges() {
	let dir = std::env::temp_dir().join(format!("jarvis-memory-test-{}", std::process::id()));
	let _ = std::fs::remove_dir_all(&dir);
	let mut memory = Memory::new(Some(dir.clone()));
	memory.load().unwrap();
	let long = "word ".repeat(400);
	for i in 0..10 {
		memory.push(
			&format!("question {i} {long}"),
			&format!("answer {i}"),
			vec![Action {
				summary: format!("current_time: ok {i}"),
				detail: "Result:\nnoon".into(),
				image: Some(vec![i as u8]),
			}],
		);
		memory.save().unwrap();
	}
	assert!(memory.needs_compaction());

	let mut resumed = Memory::new(Some(dir.clone()));
	resumed.load().unwrap();
	assert_eq!(resumed.messages(), memory.messages());
	let (url, server) =
		crate::ask::fake_chat_server(vec![crate::ask::answer("The user is Hoppou.")]);
	let settings = Settings {
		base_url: url,
		model: "local".into(),
		key: "test-key".into(),
		..Settings::default()
	};
	crate::runtime()
		.unwrap()
		.block_on(resumed.compact(&settings))
		.unwrap();
	let messages = resumed.messages();
	assert_eq!(messages.len(), 1 + KEEP_MESSAGES);
	let history = resumed.history();
	assert!(history.summarized);
	assert_eq!(history.exchanges.len(), KEEP_MESSAGES / 2);
	assert!(history.exchanges[0].question.starts_with("question 6"));
	assert_eq!(history.exchanges[0].answer, "answer 6");
	assert_eq!(
		history.exchanges[0].actions[0].summary,
		"current_time: ok 6"
	);
	assert_eq!(history.exchanges[0].actions[0].image, Some(vec![6]));
	// Actions come back from disk too, and summarized exchanges' are dropped.
	let mut again = Memory::new(Some(dir.clone()));
	again.load().unwrap();
	assert_eq!(again.history(), history);
	assert_eq!(again.actions.len(), KEEP_MESSAGES / 2);
	assert!(format!("{:?}", messages[0]).contains("The user is Hoppou."));
	assert!(format!("{:?}", messages[1]).contains("question 6"));
	assert!(!resumed.needs_compaction());
	assert!(server.join().unwrap()[0].contains("question 0"));

	let mut again = Memory::new(Some(dir.clone()));
	again.load().unwrap();
	assert_eq!(again.messages(), messages);
	again.forget().unwrap();
	assert!(again.messages().is_empty() && !dir.exists());
}
