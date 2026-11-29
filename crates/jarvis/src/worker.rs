//! Jarvis's worker thread: one question at a time, with its memory.

use std::sync::{Arc, mpsc};

use crate::models::{fetch_models, supported_reasoning};
use crate::{Activity, History, ModelInfo, Osc, Progress, Settings, ask, memory, runtime, size};

pub(crate) type Reply = Box<dyn FnOnce(anyhow::Result<String>) + Send>;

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
				if let Some(delta) = size::size_command(&question) {
					reply(match osc.as_deref() {
						Some(osc) => runtime.block_on(size::resize(osc, delta, &activity)),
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
					ask::ask(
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
