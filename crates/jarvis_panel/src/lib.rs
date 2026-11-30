//! Jarvis as an embeddable egui widget: a chat with Jarvis's actions, a message
//! box with the model and thinking pickers, and a settings page (connection,
//! tools, memory, VRChat). Create a [`JarvisPanel`] with the host's VRChat OSC
//! connection and call [`JarvisPanel::ui`] each frame.
//!
//! The host installs egui's image loaders (`egui_extras::install_image_loaders`,
//! with egui_extras's `svg` and `image` features and the `image` crate's JPEG
//! decoder): the icons are SVGs and screenshots JPEGs. [`theme::apply`] gives the
//! poibox look the panel's colours are chosen for.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui::{Color32, RichText};
use egui_lucide::Lucide;
use jarvis::vrchat::CodeKind;
use jarvis::{Action, History, Jarvis, ModelInfo, Osc, Progress, Settings};
// Colour roles, kept the same everywhere: TEXT for main text, SUBTEXT for
// secondary text and every control's icons, OVERLAY0 for hints and disabled
// things, MAUVE as the one accent (selected, on, focused, send), RED for errors.
// Surfaces: BASE for pages, MANTLE for cards and chips, SURFACE0 for the message
// box, your messages and outlines.
use theme::{BASE, CRUST, MANTLE, MAUVE, OVERLAY0, RED, SUBTEXT, SURFACE0, TEXT};

pub mod theme;

/// Jarvis's answer, or the error it gave.
/// Tagged with the chat it was asked in (see `JarvisPanel::chat_id`).
type Answer = (u64, Result<String, String>);

/// Where the VRChat login stands.
#[derive(Default)]
enum VrchatLogin {
	#[default]
	LoggedOut,
	NeedsCode(Vec<CodeKind>),
	LoggedIn(String),
}

/// The VRChat card's state. The password is kept only until the login step that
/// uses it finishes.
struct VrchatUi {
	login: VrchatLogin,
	username: String,
	password: String,
	code: String,
	/// The code source picked, when VRChat offers more than one.
	kind: Option<CodeKind>,
	busy: bool,
	error: Option<String>,
	rx: Receiver<Result<VrchatLogin, String>>,
}

impl Default for VrchatUi {
	fn default() -> Self {
		Self {
			login: VrchatLogin::default(),
			username: String::new(),
			password: String::new(),
			code: String::new(),
			kind: None,
			busy: false,
			error: None,
			rx: channel().1,
		}
	}
}

/// Where a code of `kind` comes from, for the card's choice.
fn code_source(kind: CodeKind) -> &'static str {
	match kind {
		CodeKind::Totp => "Authenticator app",
		CodeKind::Email => "Email",
		CodeKind::Recovery => "Recovery code",
	}
}

/// Jarvis's progress (actions, streamed text), tagged with its chat like an answer.
type Reported = (u64, Progress);
/// A spoken question, tagged with its chat.
type Spoken = (u64, String);

/// The saved conversation, tagged with the chat it was asked for.
type Resumed = (u64, History);

/// The model list, or why it couldn't be read; empty while loading.
type Models = Result<Vec<ModelInfo>, String>;

/// Space between the message box's edge and everything in it.
const COMPOSER_GAP: i8 = 10;

/// Padding inside the message box's menu buttons, and around its text.
const CHIP_PADDING: i8 = 7;

/// Text size in the message box's menu buttons, a step below body text.
const CHIP_TEXT: f32 = 13.0;

/// Widest the conversation and composer grow, so lines stay readable.
const COLUMN: f32 = 760.0;

#[derive(PartialEq)]
enum Page {
	Chat,
	Settings,
}

/// One item in the conversation.
enum Entry {
	You(String),
	Jarvis(String),
	Error(String),
	/// Something the tester says, such as that older messages were summarized.
	Note(String),
	/// An action Jarvis took while answering (`jarvis::Activity`): a tool call, a
	/// web search.
	/// Its screenshot moves to a shared buffer, which egui is handed every frame
	/// without a copy.
	Tool(Action, Option<Arc<[u8]>>),
}

/// An action as a chat entry.
fn tool_entry(mut action: Action) -> Entry {
	let image = action.image.take().map(Arc::from);
	Entry::Tool(action, image)
}

/// Asks spoken questions through a panel's Jarvis, from any thread. They show in
/// its chat like typed ones, and are answered whether or not the panel is drawn
/// (the host's window may be minimized while its user is in VR).
#[derive(Clone)]
pub struct Asker {
	jarvis: Jarvis,
	settings: Arc<Mutex<Settings>>,
	chat: Arc<AtomicU64>,
	spoken: Sender<Spoken>,
	replies: Sender<Answer>,
	actions: Sender<Reported>,
	ctx: egui::Context,
}

impl Asker {
	/// Asks `question` (the host strips the wake word) with the panel's current
	/// settings. `on_answer` also gets the answer, on Jarvis's thread, for the host
	/// to speak or show.
	pub fn ask(&self, question: &str, on_answer: Box<dyn FnOnce(Result<String, String>) + Send>) {
		self.ask_with_speech(question, Box::new(|_| {}), on_answer);
	}

	/// Reports committed sentences as they arrive; provisional tool prefaces stay silent.
	pub fn ask_with_speech(
		&self,
		question: &str,
		on_sentence: Box<dyn Fn(&str) + Send>,
		on_answer: Box<dyn FnOnce(Result<String, String>) + Send>,
	) {
		let chat = self.chat.load(Ordering::Relaxed);
		let _ = self.spoken.send((chat, question.to_owned()));
		let (actions, replies) = (self.actions.clone(), self.replies.clone());
		let (repaint, ctx) = (self.ctx.clone(), self.ctx.clone());
		self.jarvis.ask_with_activity(
			self.settings(),
			question,
			Box::new(move |progress| {
				if let Progress::Sentence(text) = &progress {
					on_sentence(text);
				}
				let _ = actions.send((chat, progress));
				repaint.request_repaint();
			}),
			Box::new(move |answer| {
				let answer = answer.map_err(|error| format!("{error:#}"));
				let _ = replies.send((chat, answer.clone()));
				ctx.request_repaint();
				on_answer(answer);
			}),
		);
		self.ctx.request_repaint();
	}

	/// The question for Jarvis in a finished sentence: after the wake word, or the
	/// whole sentence as the reply when Jarvis just asked the user something
	/// ([`Jarvis::question`]). Use it instead of `jarvis::question`.
	pub fn question<'a>(&self, text: &'a str) -> Option<&'a str> {
		self.jarvis.question(text)
	}

	/// The panel's settings as last drawn, such as whether screenshots are on.
	pub fn settings(&self) -> Settings {
		self.settings
			.lock()
			.unwrap_or_else(|poisoned| poisoned.into_inner())
			.clone()
	}
}

/// The Jarvis widget: one conversation, its settings and Jarvis itself.
pub struct JarvisPanel {
	jarvis: Jarvis,
	settings: Settings,
	page: Page,
	input: String,
	/// Newest last.
	chat: Vec<Entry>,
	replies: (Sender<Answer>, Receiver<Answer>),
	/// Jarvis's actions, tagged with their chat like answers.
	actions: (Sender<Reported>, Receiver<Reported>),
	waiting: usize,
	/// Which chat this is: bumped when the chat is cleared, so answers to questions
	/// from before are dropped instead of opening the new one.
	chat_id: u64,
	/// `chat_id` and the settings, for [`Asker`]s on other threads.
	shared_chat: Arc<AtomicU64>,
	shared_settings: Arc<Mutex<Settings>>,
	/// Spoken questions an [`Asker`] sent, tagged with their chat.
	spoken: (Sender<Spoken>, Receiver<Spoken>),
	models: Models,
	models_rx: Receiver<Models>,
	/// The saved conversation, asked for on start and when memory is turned on.
	history: (Sender<Resumed>, Receiver<Resumed>),
	model_filter: String,
	/// Show the API key in plain text on the settings page.
	show_key: bool,
	/// The message box panel's height last frame.
	composer_height: f32,
	/// The settings as last saved, to save again only when they change.
	saved: Settings,
	/// Why the settings couldn't be saved, shown on the settings page.
	save_error: Option<String>,
	/// Why the API key couldn't be saved, shown with a retry on the settings page.
	key_error: Option<String>,
	/// The answer as it streams in, shown in place of "Thinking…".
	streaming: String,
	/// Entries, streamed text and questions waiting, when the conversation last
	/// scrolled to its end; it scrolls again when any of them change.
	seen: (usize, usize, usize),
	/// The conversation was scrolled to its end last frame.
	at_end: bool,
	vrchat: VrchatUi,
	/// What this run's model requests cost, as the API reported it.
	session_cost: f64,
	/// The account's credit left (OpenRouter), its error, or `None` before it's known
	/// or for APIs without one.
	balance: Option<Result<f64, String>>,
	balance_rx: Receiver<Option<Result<f64, String>>>,
	/// When the key or base URL last changed, so the balance is read again once
	/// typing pauses rather than on every keystroke.
	balance_stale: Option<Instant>,
	/// The chat entries (actions) whose details are open.
	expanded: std::collections::HashSet<usize>,
}

impl JarvisPanel {
	/// Loads the saved settings and conversation. `osc` is the host's VRChat OSC
	/// connection, for the avatar tools.
	pub fn new(ctx: &egui::Context, osc: Option<Arc<dyn Osc>>) -> Self {
		// The saved settings; on first run the library's defaults, with GLM Flash and
		// memory on, so a conversation resumes in the next run.
		let settings = Settings::load().unwrap_or_else(|| Settings {
			model: "~z-ai/glm-flash-latest".into(),
			memory: true,
			key: jarvis::load_key(),
			..Settings::saved_defaults()
		});
		let mut app = Self {
			jarvis: Jarvis::new(osc),
			shared_chat: Arc::default(),
			shared_settings: Arc::new(Mutex::new(settings.clone())),
			spoken: channel(),
			settings: settings.clone(),
			saved: settings,
			save_error: None,
			key_error: None,
			streaming: String::new(),
			expanded: Default::default(),
			seen: (0, 0, 0),
			at_end: true,
			vrchat: VrchatUi::default(),
			session_cost: 0.0,
			balance: None,
			balance_rx: channel().1,
			balance_stale: None,
			page: Page::Chat,
			input: String::new(),
			chat: Vec::new(),
			replies: channel(),
			actions: channel(),
			waiting: 0,
			chat_id: 0,
			models: Ok(Vec::new()),
			models_rx: channel().1,
			history: channel(),
			model_filter: String::new(),
			show_key: false,
			composer_height: 0.0,
		};
		app.load_models(ctx);
		app.refresh_balance(ctx);
		app.resume(ctx);
		if !app.settings.vrchat_contact.trim().is_empty() {
			app.vrchat_task(ctx, |settings| {
				Ok(match jarvis::vrchat::status(settings)? {
					Some(name) => VrchatLogin::LoggedIn(name),
					None => VrchatLogin::LoggedOut,
				})
			});
		}
		app
	}

	/// A handle for asking spoken questions through this panel's Jarvis.
	pub fn asker(&self, ctx: &egui::Context) -> Asker {
		Asker {
			jarvis: self.jarvis.clone(),
			settings: self.shared_settings.clone(),
			chat: self.shared_chat.clone(),
			spoken: self.spoken.0.clone(),
			replies: self.replies.0.clone(),
			actions: self.actions.0.clone(),
			ctx: ctx.clone(),
		}
	}

	/// Shows the conversation Jarvis kept from earlier runs, when memory is on.
	fn resume(&self, ctx: &egui::Context) {
		if !self.settings.memory {
			return;
		}
		let (tx, ctx, chat) = (self.history.0.clone(), ctx.clone(), self.chat_id);
		self.jarvis.history(
			true,
			Box::new(move |history| {
				let _ = tx.send((chat, history));
				ctx.request_repaint();
			}),
		);
	}

	/// This session's cost and the credit left, quietly, beside the model. Nothing
	/// for APIs that report neither, rather than a cost of $0 that isn't known.
	fn spending(&self, ui: &mut egui::Ui) {
		let spent = (self.session_cost > 0.0 || matches!(self.balance, Some(Ok(_))))
			.then(|| format!("${:.4}", self.session_cost));
		let (text, hover) = match (&self.balance, spent) {
			(Some(Ok(left)), Some(spent)) => (
				format!("{spent} · ${left:.2} left"),
				"Spent this session · credit left on the account".to_owned(),
			),
			(Some(Err(error)), spent) => (
				spent.map_or("Balance unknown".to_owned(), |spent| {
					format!("{spent} · balance unknown")
				}),
				format!("Balance unknown: {error}"),
			),
			(_, Some(spent)) => (spent, "Spent this session".to_owned()),
			(_, None) => return,
		};
		ui.label(RichText::new(text).size(CHIP_TEXT).color(OVERLAY0))
			.on_hover_text(hover);
	}

	/// Reads the credit left on another thread, as the call blocks.
	fn refresh_balance(&mut self, ctx: &egui::Context) {
		let (tx, rx) = channel();
		self.balance_rx = rx;
		let (settings, ctx) = (self.settings.clone(), ctx.clone());
		std::thread::spawn(move || {
			let balance = jarvis::balance(&settings).map_err(|error| format!("{error:#}"));
			let _ = tx.send(balance.transpose());
			ctx.request_repaint();
		});
	}

	/// Lists the base URL's models on another thread, as the call blocks.
	fn load_models(&mut self, ctx: &egui::Context) {
		let (tx, rx) = channel();
		(self.models_rx, self.models) = (rx, Ok(Vec::new()));
		let (settings, ctx) = (self.settings.clone(), ctx.clone());
		std::thread::spawn(move || {
			let _ = tx.send(jarvis::models(&settings).map_err(|error| format!("{error:#}")));
			ctx.request_repaint();
		});
	}

	fn model(&self) -> Option<&ModelInfo> {
		self.models
			.as_ref()
			.ok()?
			.iter()
			.find(|model| model.id == self.settings.model)
	}

	/// Asks the input as it is: the host (poibox) finds the wake word and corrects
	/// misheard commands, so typed questions skip both.
	fn submit(&mut self, ctx: &egui::Context) {
		let text = std::mem::take(&mut self.input).trim().to_owned();
		if text.is_empty() {
			return;
		}
		self.chat.push(Entry::You(text.clone()));
		self.streaming.clear();
		let (tx, ctx, chat) = (self.replies.0.clone(), ctx.clone(), self.chat_id);
		let (actions, repaint) = (self.actions.0.clone(), ctx.clone());
		self.waiting += 1;
		self.jarvis.ask_with_activity(
			self.settings.clone(),
			&text,
			Box::new(move |action| {
				let _ = actions.send((chat, action));
				repaint.request_repaint();
			}),
			Box::new(move |answer| {
				let _ = tx.send((chat, answer.map_err(|error| format!("{error:#}"))));
				ctx.request_repaint();
			}),
		);
	}

	fn clear_chat(&mut self) {
		self.chat.clear();
		self.expanded.clear();
		self.chat_id += 1;
		self.shared_chat.store(self.chat_id, Ordering::Relaxed);
	}

	fn new_chat(&mut self) {
		self.jarvis.forget();
		self.clear_chat();
		self.page = Page::Chat;
	}

	fn model_picker(&mut self, ui: &mut egui::Ui) {
		let name = self
			.model()
			.and_then(|model| model.name.clone())
			.unwrap_or_else(|| self.settings.model.clone());
		let button = chip(ui, None, &name, true);
		let opened = button.clicked();
		let frame = egui::Frame::popup(ui.style()).inner_margin(8);
		egui::Popup::from_toggle_button_response(&button)
			// Clicking the search box would otherwise close it.
			.close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
			// Above the button, right edges lined up, as the button sits at the right.
			.align(egui::RectAlign::TOP_END)
			.gap(6.0)
			.frame(frame)
			.width(440.0)
			.show(|ui| {
				ui.set_width(440.0);
				let row = egui::vec2(ui.available_width(), ui.spacing().interact_size.y);
				ui.allocate_ui_with_layout(
					row,
					egui::Layout::left_to_right(egui::Align::Center),
					|ui| {
						// Lined up with the model names, which have the buttons' padding.
						ui.add_space(ui.spacing().button_padding.x);
						ui.add(Lucide::Search.size(14.0).color(SUBTEXT));
						let search = ui.add(
							egui::TextEdit::singleline(&mut self.model_filter)
								.hint_text("Search models")
								.frame(
									egui::Frame::NONE.inner_margin(egui::Margin::symmetric(4, 0)),
								)
								.min_size(egui::vec2(0.0, row.y))
								.align(egui::Align2::LEFT_CENTER)
								.clip_text(true)
								.desired_width(ui.available_width()),
						);
						if opened {
							search.request_focus();
						}
					},
				);
				ui.separator();
				egui::ScrollArea::vertical()
					.max_height(420.0)
					// Always the full height, so the menu doesn't shrink as a search narrows.
					.auto_shrink([false, false])
					.show(ui, |ui| match &self.models {
						Ok(models) if models.is_empty() => {
							ui.horizontal(|ui| {
								ui.spinner();
								ui.label(RichText::new("Loading models…").color(SUBTEXT));
							});
						}
						Ok(models) => {
							let filter = self.model_filter.to_lowercase();
							let mut shown = false;
							for model in models.iter().filter(|model| {
								model.id.to_lowercase().contains(&filter)
									|| model
										.name
										.as_ref()
										.is_some_and(|name| name.to_lowercase().contains(&filter))
							}) {
								shown = true;
								if model_row(ui, model, model.id == self.settings.model).clicked() {
									if model.id != self.settings.model {
										// A new model starts a new conversation, now rather than at
										// the next question, so switching back can't bring the old
										// one back. Saved memory goes only when it is on, as in
										// Jarvis's own switch.
										if self.settings.memory {
											self.jarvis.forget();
										} else {
											self.jarvis.clear();
										}
										// `clear_chat`, spelled out: `self.models` is borrowed here.
										self.chat.clear();
										self.expanded.clear();
										self.chat_id += 1;
										self.shared_chat.store(self.chat_id, Ordering::Relaxed);
										self.settings.model.clone_from(&model.id);
									}
									ui.close();
								}
							}
							if !shown {
								ui.horizontal(|ui| {
									ui.add_space(ui.spacing().button_padding.x);
									ui.label(RichText::new("No matching models").color(SUBTEXT));
								});
							}
						}
						Err(error) => status(ui, Lucide::CircleAlert, error, RED),
					});
			});
	}

	/// Reasoning choices from the model list: the model's default, its efforts, and
	/// off where it allows. Only the default when the API says nothing.
	fn thinking_options(&self) -> Vec<(String, String)> {
		let reasoning = self.model().and_then(|model| model.reasoning.as_ref());
		let default = match reasoning.and_then(|r| r.default_effort.as_deref()) {
			Some(effort) => format!("Default ({})", title(effort)),
			None => "Default".to_owned(),
		};
		let mut options = vec![(String::new(), default)];
		if let Some(reasoning) = reasoning {
			options.extend(reasoning.efforts.iter().map(|e| (e.clone(), title(e))));
			if !reasoning.mandatory {
				options.push(("off".into(), "Off".into()));
			}
		}
		options
	}

	fn thinking_picker(&mut self, ui: &mut egui::Ui) {
		let options = self.thinking_options();
		// A choice the newly picked model doesn't offer falls back to its default.
		if self.models.as_ref().is_ok_and(|m| !m.is_empty())
			&& !options
				.iter()
				.any(|(value, _)| *value == self.settings.reasoning)
		{
			self.settings.reasoning.clear();
		}
		// Just the level: the model's default effort when left at default.
		let level = match self.settings.reasoning.as_str() {
			"" => self
				.model()
				.and_then(|model| model.reasoning.as_ref()?.default_effort.as_deref())
				.map_or_else(|| "Default".to_owned(), title),
			"off" => "Off".to_owned(),
			effort => title(effort),
		};
		let button = chip(ui, Some(Lucide::Lightbulb), &level, options.len() > 1)
			.on_hover_text("Thinking")
			.on_disabled_hover_text("The API lists no reasoning options for this model");
		egui::Popup::menu(&button).show(|ui| {
			ui.set_min_width(180.0);
			for (value, label) in &options {
				let selected = *value == self.settings.reasoning;
				let mut row = egui::Button::selectable(selected, label.as_str());
				if selected {
					row = row.right_text(Lucide::Check.size(14.0).color(MAUVE).image());
				}
				if ui.add(row).clicked() {
					self.settings.reasoning.clone_from(value);
				}
			}
		});
	}

	fn composer(&mut self, ui: &mut egui::Ui) {
		let ctx = ui.ctx().clone();
		ui.add_space(4.0);
		column(ui, |ui| {
			egui::Frame::new()
				.fill(SURFACE0)
				// Concentric with the round send button and pill-shaped menu buttons in its
				// bottom corners, so the gap stays even around the curve.
				.corner_radius(f32::from(COMPOSER_GAP) + ui.spacing().interact_size.y / 2.0)
				// One gap all round; the text gets the chips' padding, so it lines up with
				// their contents.
				.inner_margin(COMPOSER_GAP)
				.show(ui, |ui| {
					let field = ui.add(
						egui::TextEdit::multiline(&mut self.input)
							.hint_text("Ask Jarvis a question.")
							.desired_rows(1)
							.desired_width(f32::INFINITY)
							// The margin goes on the frame: with a frame given, `margin` is ignored.
							.frame(egui::Frame::NONE.inner_margin(CHIP_PADDING))
							// Enter sends; Shift+Enter starts a new line.
							.return_key(egui::KeyboardShortcut::new(
								egui::Modifiers::SHIFT,
								egui::Key::Enter,
							)),
					);
					// Ready to type on opening and after menus close.
					if ui.memory(|m| m.focused().is_none()) {
						field.request_focus();
					}
					let entered = field.has_focus()
						&& ui.input(|i| i.key_pressed(egui::Key::Enter) && !i.modifiers.shift);
					let mut sent = false;
					ui.horizontal(|ui| {
						ui.spacing_mut().item_spacing.x = 4.0;
						if icon_button(ui, Lucide::Settings, "Settings").clicked() {
							self.page = Page::Settings;
						}
						if icon_button(
							ui,
							Lucide::Trash,
							"Forget the conversation, saved memory included",
						)
						.clicked()
						{
							self.new_chat();
						}
						self.thinking_picker(ui);
						ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
							sent = send_button(ui, !self.input.trim().is_empty()).clicked();
							ui.add_space(4.0);
							self.model_picker(ui);
							self.spending(ui);
						});
					});
					if entered || sent {
						self.submit(&ctx);
						field.request_focus();
					}
				});
		});
		ui.add_space(12.0);
	}

	fn conversation(&mut self, ui: &mut egui::Ui) {
		// No `stick_to_bottom`: it would also follow the content opening details
		// adds, jumping the row just clicked away. New content scrolls into view below.
		let output = egui::ScrollArea::vertical()
			.auto_shrink([false, false])
			.show(ui, |ui| {
				column(ui, |ui| {
					ui.add_space(20.0);
					let mut at = 0;
					while at < self.chat.len() {
						match &self.chat[at] {
							Entry::You(text) => user_bubble(ui, text),
							Entry::Jarvis(text) => answer(ui, text),
							Entry::Error(text) => error_box(ui, text),
							Entry::Note(text) => note(ui, text),
							Entry::Tool(..) => {
								// Back-to-back actions show as one box.
								let end = (at..self.chat.len())
									.find(|&i| !matches!(self.chat[i], Entry::Tool(..)))
									.unwrap_or(self.chat.len());
								let run = &self.chat[at..end];
								tool_calls(ui, run, at, self.chat_id, &mut self.expanded);
								at = end;
								continue;
							}
						}
						at += 1;
					}
					if self.waiting > 0 && !self.streaming.is_empty() {
						answer(ui, &self.streaming);
					} else if self.waiting > 0 {
						ui.horizontal(|ui| {
							ui.add(egui::Spinner::new().size(14.0).color(SUBTEXT));
							ui.label(RichText::new("Thinking…").color(SUBTEXT));
						});
					}
					ui.add_space(20.0);
					// Follows new content when the view was at the end, as
					// `stick_to_bottom` would, and always after a question is sent.
					let seen = (self.chat.len(), self.streaming.len(), self.waiting);
					if seen != self.seen && (self.at_end || seen.2 > self.seen.2) {
						ui.scroll_to_cursor(Some(egui::Align::BOTTOM));
					}
					self.seen = seen;
				});
			});
		// A little slack, so being a few pixels short of the end still counts.
		self.at_end = output.state.clamped_offset().y + output.inner_rect.height()
			>= output.content_size.y - 24.0;
	}

	/// Runs a VRChat login step off the UI thread (they block on the network), with
	/// the result picked up in `ui`.
	fn vrchat_task(
		&mut self,
		ctx: &egui::Context,
		task: impl FnOnce(&Settings) -> anyhow::Result<VrchatLogin> + Send + 'static,
	) {
		let (tx, rx) = channel();
		self.vrchat.rx = rx;
		self.vrchat.busy = true;
		self.vrchat.error = None;
		let (settings, ctx) = (self.settings.clone(), ctx.clone());
		std::thread::spawn(move || {
			let _ = tx.send(task(&settings).map_err(|error| format!("{error:#}")));
			ctx.request_repaint();
		});
	}

	/// The VRChat card: a contact, then logging in (with a code when VRChat asks)
	/// or who is logged in, and the tool's switches.
	fn vrchat_card(&mut self, ui: &mut egui::Ui) {
		enum Step {
			Login(String, String),
			Verify(CodeKind, String),
			Logout,
		}
		let mut step = None;
		let ui_state = &mut self.vrchat;
		let s = &mut self.settings;
		card(ui, Lucide::Users, "VRChat", |ui| {
			field_label(ui, "Contact email");
			text_field(ui, &mut s.vrchat_contact, false, "you@example.com", None);
			ui.label(
				RichText::new(
					"VRChat asks every app to name a contact; it goes with each request.",
				)
				.small()
				.color(OVERLAY0),
			);
			ui.add_space(6.0);
			let ready = !s.vrchat_contact.trim().is_empty() && !ui_state.busy;
			match &ui_state.login {
				VrchatLogin::LoggedIn(name) => {
					ui.horizontal(|ui| {
						ui.add(Lucide::Check.size(14.0).color(MAUVE));
						ui.label(RichText::new(format!("Logged in as {name}")).color(SUBTEXT));
						ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
							let button = egui::Button::image_and_text(
								Lucide::LogOut.size(14.0).color(SUBTEXT).image(),
								"Log out",
							);
							if ui.add_enabled(!ui_state.busy, button).clicked() {
								step = Some(Step::Logout);
							}
						});
					});
				}
				VrchatLogin::NeedsCode(kinds) => {
					let kind = ui_state
						.kind
						.filter(|kind| kinds.contains(kind))
						.or_else(|| kinds.first().copied())
						.unwrap_or(CodeKind::Totp);
					field_label(ui, "VRChat wants a code from");
					ui.horizontal(|ui| {
						for &option in kinds {
							if ui
								.selectable_label(option == kind, code_source(option))
								.clicked()
							{
								ui_state.kind = Some(option);
							}
						}
					});
					text_field(ui, &mut ui_state.code, false, "Code", None);
					let button = egui::Button::new("Verify");
					if ui
						.add_enabled(ready && !ui_state.code.trim().is_empty(), button)
						.clicked()
					{
						step = Some(Step::Verify(kind, ui_state.code.clone()));
					}
				}
				_ => {
					field_label(ui, "Username or email");
					text_field(ui, &mut ui_state.username, false, "", None);
					field_label(ui, "Password");
					text_field(ui, &mut ui_state.password, true, "", None);
					ui.label(
						RichText::new("Used once to log in, never saved; the session is.")
							.small()
							.color(OVERLAY0),
					);
					let button = egui::Button::image_and_text(
						Lucide::LogIn.size(14.0).color(SUBTEXT).image(),
						"Log in",
					);
					let filled =
						!ui_state.username.trim().is_empty() && !ui_state.password.is_empty();
					if ui.add_enabled(ready && filled, button).clicked() {
						step = Some(Step::Login(
							ui_state.username.clone(),
							ui_state.password.clone(),
						));
					}
				}
			}
			if ui_state.busy {
				ui.add(egui::Spinner::new().size(14.0).color(SUBTEXT));
			}
			if let Some(error) = &ui_state.error {
				status(ui, Lucide::CircleAlert, error, RED);
			}
			ui.add_space(6.0);
			toggle(
				ui,
				&mut s.vrchat_api,
				"VRChat API",
				"Look things up and act on your VRChat account",
			);
			// Answers from VRCX's local record cost VRChat no requests.
			let found = jarvis::vrcx::database();
			toggle(
				ui,
				&mut s.vrcx,
				"Use VRCX",
				match &found {
					Some(_) => "Look friends, bios and history up in VRCX's database first",
					None => "VRCX's database wasn't found",
				},
			);
			if let Some(path) = found {
				ui.label(
					RichText::new(path.display().to_string())
						.small()
						.monospace()
						.color(OVERLAY0),
				);
			}
			let mut block = !s.vrchat_allow_unsafe;
			toggle(
				ui,
				&mut block,
				"Block unsafe actions",
				"Refuse unfriending, blocking, deleting, spending and the like",
			);
			s.vrchat_allow_unsafe = !block;
		});
		let ctx = ui.ctx().clone();
		match step {
			Some(Step::Login(username, password)) => self.vrchat_task(&ctx, move |settings| {
				Ok(
					match jarvis::vrchat::login(settings, &username, &password)? {
						jarvis::vrchat::Login::LoggedIn(name) => VrchatLogin::LoggedIn(name),
						jarvis::vrchat::Login::NeedsCode(kinds) => VrchatLogin::NeedsCode(kinds),
					},
				)
			}),
			Some(Step::Verify(kind, code)) => self.vrchat_task(&ctx, move |settings| {
				jarvis::vrchat::verify(settings, kind, &code).map(VrchatLogin::LoggedIn)
			}),
			Some(Step::Logout) => self.vrchat_task(&ctx, |settings| {
				jarvis::vrchat::logout(settings).map(|()| VrchatLogin::LoggedOut)
			}),
			None => {}
		}
	}

	/// The settings page's title and back button, outside its scrolling area.
	fn settings_header(&mut self, ui: &mut egui::Ui) {
		column(ui, |ui| {
			ui.horizontal(|ui| {
				if icon_button(ui, Lucide::ArrowLeft, "Back to the chat").clicked()
					|| ui.input(|i| i.key_pressed(egui::Key::Escape))
				{
					self.page = Page::Chat;
				}
				ui.label(RichText::new("Settings").size(22.0).strong());
			});
		});
	}

	fn settings_page(&mut self, ui: &mut egui::Ui) {
		egui::ScrollArea::vertical()
			.auto_shrink([false, false])
			.show(ui, |ui| {
				column(ui, |ui| {
					ui.add_space(4.0);
					ui.visuals_mut().extreme_bg_color = BASE;
					if let Some(error) = &self.save_error {
						error_box(ui, &format!("Settings couldn't be saved: {error}"));
					}
					if let Some(error) = &self.key_error {
						error_box(ui, &format!("The API key couldn't be saved: {error}"));
						if ui.small_button("Retry saving the API key").clicked() {
							self.save_key();
						}
					}

					let mut reload = false;
					card(ui, Lucide::Plug, "Connection", |ui| {
						let s = &mut self.settings;
						field_label(ui, "Base URL");
						let reset = (s.base_url != jarvis::DEFAULT_BASE_URL)
							.then_some((Lucide::RotateCcw, "Back to OpenRouter"));
						if text_field(ui, &mut s.base_url, false, "", reset) {
							s.base_url = jarvis::DEFAULT_BASE_URL.into();
						}
						ui.add_space(4.0);
						field_label(ui, "API key");
						let eye = if self.show_key {
							(Lucide::EyeOff, "Hide the key")
						} else {
							(Lucide::Eye, "Show the key")
						};
						if text_field(ui, &mut s.key, !self.show_key, "No key", Some(eye)) {
							self.show_key = !self.show_key;
						}
						ui.label(
							RichText::new(
								"Saved as you type, readable only by you, apart from jarvis.toml.",
							)
							.small()
							.color(OVERLAY0),
						);
						ui.add_space(6.0);
						ui.horizontal(|ui| {
							reload = ui
								.add(egui::Button::image_and_text(
									Lucide::RefreshCw.size(14.0).image(),
									"Reload models",
								))
								.on_hover_text("Lists the models again, from the base URL above")
								.clicked();
							match &self.models {
								Ok(models) if models.is_empty() => {
									ui.add(egui::Spinner::new().size(14.0).color(SUBTEXT));
								}
								Ok(models) => {
									ui.add(Lucide::Check.size(14.0).color(MAUVE));
									ui.label(
										RichText::new(format!("{} models", models.len()))
											.color(SUBTEXT),
									);
								}
								Err(error) => status(ui, Lucide::CircleAlert, error, RED),
							}
						});
					});
					if reload {
						self.load_models(ui.ctx());
					}

					let s = &mut self.settings;
					card(ui, Lucide::Wrench, "Tools", |ui| {
						toggle(
							ui,
							&mut s.web_search,
							"Web search",
							"Look up current facts (OpenRouter only)",
						);
						toggle(
							ui,
							&mut s.fetch_pages,
							"Fetch pages",
							"Read public web pages",
						);
						toggle(
							ui,
							&mut s.osc_tools,
							"OSC tools",
							"Read and set avatar parameters in VRChat",
						);
						toggle(
							ui,
							&mut s.screenshot,
							"Screenshot",
							"See your view in VR, or VRChat's window",
						);
					});
					card(ui, Lucide::GraphHub, "Routing", |ui| {
						toggle(
							ui,
							&mut s.nitro,
							"Nitro",
							"Prefer OpenRouter's fastest providers",
						);
					});
					card(ui, Lucide::Brain, "Memory", |ui| {
						toggle(
							ui,
							&mut s.memory,
							"Use poibox's saved memory",
							"Reads and writes the conversation poibox keeps",
						);
					});
					self.vrchat_card(ui);
					ui.add_space(12.0);
				});
			});
	}
}

impl JarvisPanel {
	fn save_key(&mut self) {
		self.key_error = jarvis::save_key(&self.settings.key)
			.err()
			.map(|error| format!("{error:#}"));
		self.saved.key.clone_from(&self.settings.key);
	}

	/// Draws the panel into `ui`, filling it: the chat or the settings page.
	pub fn ui(&mut self, ui: &mut egui::Ui) {
		// A new key or API means another account's balance; read once typing pauses.
		if self.settings.key != self.saved.key || self.settings.base_url != self.saved.base_url {
			self.balance_stale = Some(Instant::now());
		}
		if self
			.balance_stale
			.is_some_and(|at| at.elapsed() > Duration::from_secs(1))
		{
			self.balance_stale = None;
			self.refresh_balance(&ui.ctx().clone());
		} else if self.balance_stale.is_some() {
			ui.ctx().request_repaint_after(Duration::from_secs(1));
		}
		// The key has its own file (`Settings::save` skips it).
		if self.settings.key != self.saved.key {
			self.save_key();
		}
		if self.settings.memory && !self.saved.memory {
			self.resume(ui.ctx());
		}
		if self.settings != self.saved {
			self.save_error = self.settings.save().err().map(|error| format!("{error:#}"));
			self.saved.clone_from(&self.settings);
		}
		if let Ok((chat, history)) = self.history.1.try_recv()
			// Only into an untouched chat: one already going is what Jarvis has too.
			&& chat == self.chat_id
			&& self.chat.is_empty()
		{
			if history.summarized {
				self.chat
					.push(Entry::Note("Earlier messages were summarized.".into()));
			}
			for exchange in history.exchanges {
				self.chat.push(Entry::You(exchange.question));
				self.chat
					.extend(exchange.actions.into_iter().map(tool_entry));
				self.chat.push(Entry::Jarvis(exchange.answer));
			}
		}
		{
			let mut shared = self
				.shared_settings
				.lock()
				.unwrap_or_else(|poisoned| poisoned.into_inner());
			if *shared != self.settings {
				shared.clone_from(&self.settings);
			}
		}
		// Before their actions and answers, which are sent after them.
		for (chat, question) in self.spoken.1.try_iter() {
			self.waiting += 1;
			if chat == self.chat_id {
				self.streaming.clear();
				self.chat.push(Entry::You(question));
			}
		}
		// Before the answers: the last streamed text arrives before its answer.
		for (chat, progress) in self.actions.1.try_iter() {
			match progress {
				// Spent whatever chat it was for.
				Progress::Cost(cost) => self.session_cost += cost,
				_ if chat != self.chat_id => {}
				Progress::Action(action) => self.chat.push(tool_entry(action)),
				Progress::Text(text) => self.streaming = text,
				Progress::Sentence(_) => {}
			}
		}
		if let Ok(balance) = self.balance_rx.try_recv() {
			self.balance = balance;
		}
		let mut answered = false;
		while let Ok((chat, reply)) = self.replies.1.try_recv() {
			self.waiting -= 1;
			answered = true;
			if chat != self.chat_id {
				continue;
			}
			self.streaming.clear();
			self.chat
				.push(reply.map_or_else(Entry::Error, Entry::Jarvis));
		}
		if answered {
			// What the answer cost has been charged by now.
			self.refresh_balance(&ui.ctx().clone());
		}
		if let Ok(result) = self.vrchat.rx.try_recv() {
			self.vrchat.busy = false;
			match result {
				Ok(login) => {
					self.vrchat.login = login;
					self.vrchat.password.clear();
					self.vrchat.code.clear();
				}
				Err(error) => self.vrchat.error = Some(error),
			}
		}
		if let Ok(models) = self.models_rx.try_recv() {
			self.models = models;
		}

		let page = egui::Frame::new().fill(BASE);
		match self.page {
			Page::Chat => {
				let composer = egui::Panel::bottom("composer")
					.show_separator_line(false)
					.frame(page.inner_margin(egui::Margin::symmetric(16, 4)))
					.show(ui, |ui| self.composer(ui));
				// The panel lays out at last frame's height, so a line wrapping in or out
				// would show one frame overflowing; redo the pass at the new height.
				let height = composer.response.rect.height();
				if (height - self.composer_height).abs() > 0.5 {
					self.composer_height = height;
					ui.ctx().request_discard("the message box changed height");
				}
				egui::CentralPanel::default()
					.frame(page.inner_margin(egui::Margin::symmetric(16, 0)))
					.show(ui, |ui| self.conversation(ui));
			}
			Page::Settings => {
				egui::Panel::top("settings header")
					.show_separator_line(false)
					.frame(page.inner_margin(egui::Margin {
						left: 16,
						right: 16,
						top: 16,
						bottom: 12,
					}))
					.show(ui, |ui| self.settings_header(ui));
				egui::CentralPanel::default()
					.frame(page.inner_margin(egui::Margin::symmetric(16, 0)))
					.show(ui, |ui| self.settings_page(ui));
			}
		}
	}
}

/// Lays `add` out in a column at most [`COLUMN`] wide, centred in the space given.
fn column<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
	let width = ui.available_width().min(COLUMN);
	let pad = (ui.available_width() - width) / 2.0;
	let spacing = ui.spacing().item_spacing.x;
	ui.horizontal_top(|ui| {
		// No gap after the padding, or the column would overflow what it was given.
		ui.spacing_mut().item_spacing.x = 0.0;
		ui.add_space(pad);
		ui.vertical(|ui| {
			ui.spacing_mut().item_spacing.x = spacing;
			ui.set_width(width);
			add(ui)
		})
		.inner
	})
	.inner
}

/// A square button holding only an icon, as tall as other controls.
fn icon_button(ui: &mut egui::Ui, icon: Lucide, tooltip: &str) -> egui::Response {
	let size = ui.spacing().interact_size.y;
	ui.scope(|ui| {
		// The theme's padding would make it wider than it is tall.
		ui.spacing_mut().button_padding = egui::Vec2::splat((size - 16.0) / 2.0);
		ui.add(
			egui::Button::image(icon.size(16.0).color(SUBTEXT).image())
				.frame_when_inactive(false)
				// Round, like the send button and the pill-shaped menu buttons.
				.corner_radius(size / 2.0),
		)
	})
	.inner
	.on_hover_text(tooltip)
}

/// The round send button, mauve when there's something to send.
fn send_button(ui: &mut egui::Ui, enabled: bool) -> egui::Response {
	let sense = if enabled {
		egui::Sense::click()
	} else {
		egui::Sense::hover()
	};
	// As tall as the menu buttons beside it.
	let size = ui.spacing().interact_size.y;
	let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), sense);
	response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, "Send"));
	let (fill, icon) = if enabled {
		(MAUVE, CRUST)
	} else {
		(OVERLAY0, SURFACE0)
	};
	ui.painter().circle_filled(rect.center(), size / 2.0, fill);
	Lucide::ArrowUp.size(16.0).color(icon).image().paint_at(
		ui,
		egui::Rect::from_center_size(rect.center(), egui::vec2(16.0, 16.0)),
	);
	if enabled {
		response.on_hover_cursor(egui::CursorIcon::PointingHand)
	} else {
		response
	}
}

fn user_bubble(ui: &mut egui::Ui, text: &str) {
	ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
		egui::Frame::new()
			.fill(SURFACE0)
			.corner_radius(18)
			.inner_margin(egui::Margin::symmetric(14, 9))
			.show(ui, |ui| {
				ui.set_max_width(ui.available_width() * 0.75);
				ui.add(egui::Label::new(text).wrap().selectable(true));
			});
	});
	ui.add_space(14.0);
}

/// Jarvis's answer: plain selectable text.
fn answer(ui: &mut egui::Ui, text: &str) {
	ui.add(egui::Label::new(text).wrap().selectable(true));
	ui.add_space(14.0);
}

/// Something the tester says, centred and quiet.
fn note(ui: &mut egui::Ui, text: &str) {
	ui.vertical_centered(|ui| {
		ui.label(RichText::new(text).small().color(OVERLAY0));
	});
	ui.add_space(14.0);
}

fn error_box(ui: &mut egui::Ui, text: &str) {
	egui::Frame::new()
		.fill(RED.gamma_multiply(0.08))
		.stroke(egui::Stroke::new(1.0, RED.gamma_multiply(0.4)))
		.corner_radius(10)
		.inner_margin(egui::Margin::symmetric(12, 8))
		.show(ui, |ui| {
			ui.set_width(ui.available_width());
			status(ui, Lucide::CircleAlert, text, RED);
		});
	ui.add_space(14.0);
}

/// A run of Jarvis's actions, one line each in a single box above the answer.
/// A line with more to show opens with its chevron. `first` is the run's place in
/// the chat, which keys what is open.
fn tool_calls(
	ui: &mut egui::Ui,
	run: &[Entry],
	first: usize,
	chat_id: u64,
	expanded: &mut std::collections::HashSet<usize>,
) {
	egui::Frame::new()
		.fill(MANTLE)
		.corner_radius(ACTIONS_RADIUS)
		.inner_margin(egui::Margin::same(ACTIONS_MARGIN as i8))
		.show(ui, |ui| {
			// The column's full width, whatever the lines' length.
			ui.set_width(ui.available_width());
			ui.spacing_mut().item_spacing.y = 4.0;
			for (offset, entry) in run.iter().enumerate() {
				let Entry::Tool(action, image) = entry else {
					continue;
				};
				let index = first + offset;
				let open = expanded.contains(&index);
				let more = !action.detail.is_empty() || image.is_some();
				if tool_line(ui, &action.summary, more.then_some(open)).clicked()
					&& !expanded.remove(&index)
				{
					expanded.insert(index);
				}
				if open && more {
					// Unique per chat and entry, as egui caches images by name.
					let name = format!("bytes://action-{chat_id}-{index}.jpg");
					tool_details(ui, action, image.as_ref(), &name);
				}
			}
		});
	ui.add_space(8.0);
}

/// What an action sent and got: the image the model was sent, then the text in
/// headed sections.
fn tool_details(ui: &mut egui::Ui, action: &Action, image: Option<&Arc<[u8]>>, image_name: &str) {
	egui::Frame::new()
		.fill(BASE)
		.corner_radius(ACTIONS_RADIUS - ACTIONS_MARGIN)
		.inner_margin(egui::Margin::same(ACTIONS_MARGIN as i8))
		.show(ui, |ui| {
			ui.set_width(ui.available_width());
			ui.spacing_mut().item_spacing.y = 2.0;
			if let Some(image) = image {
				// Centred and scaled to fit, whole: never wider than the panel, never
				// so tall that it pushes the conversation away.
				ui.vertical_centered(|ui| {
					ui.add(
						egui::Image::from_bytes(
							image_name.to_owned(),
							egui::load::Bytes::Shared(image.clone()),
						)
						.fit_to_exact_size(egui::vec2(ui.available_width(), DETAIL_IMAGE_HEIGHT))
						.max_size(egui::vec2(ui.available_width(), DETAIL_IMAGE_HEIGHT))
						.maintain_aspect_ratio(true)
						// Nested in the panel's corners, with no margin left over.
						.corner_radius(ACTIONS_RADIUS - 2 * ACTIONS_MARGIN),
					);
				});
			}
			let sections = detail_sections(&action.detail);
			if sections.is_empty() {
				return;
			}
			if image.is_some() {
				ui.add_space(f32::from(ACTIONS_MARGIN));
			}
			let output = egui::ScrollArea::vertical()
				.id_salt(image_name)
				.max_height(240.0)
				// The panel's full width, so the scrollbar sits at its edge.
				.auto_shrink([false, true])
				.show(ui, |ui| {
					for (at, (heading, body)) in sections.into_iter().enumerate() {
						if at > 0 {
							ui.add_space(f32::from(ACTIONS_MARGIN));
						}
						if let Some(heading) = heading {
							ui.label(RichText::new(heading).small().strong().color(TEXT));
						}
						ui.add(
							egui::Label::new(
								RichText::new(body).monospace().small().color(SUBTEXT),
							)
							.wrap()
							.selectable(true),
						);
					}
				});
			// egui hands the wheel to the conversation once this reaches an end;
			// over details that scroll, it stays theirs. Short ones pass it on.
			if output.content_size.y > output.inner_rect.height()
				&& ui.rect_contains_pointer(output.inner_rect)
			{
				ui.input_mut(|input| input.smooth_scroll_delta.y = 0.0);
			}
		});
}

/// Corner radius of an action box; the details panel and its image nest inside
/// it, each smaller by the margin around it, so the gaps stay even round corners.
const ACTIONS_RADIUS: u8 = 14;
/// The one margin inside an action box and its details panel, on every side.
const ACTIONS_MARGIN: u8 = 6;

/// `detail` split at its headings (`Arguments:`, `Result:`, `Sources cited:`) into
/// (heading, text) pairs; text before any heading has none. Empty sections, and
/// the `{}` of a call without arguments in details saved before they were left
/// out, are dropped.
fn detail_sections(detail: &str) -> Vec<(Option<&str>, &str)> {
	const HEADINGS: [&str; 3] = ["Arguments:", "Result:", "Sources cited:"];
	let mut sections = Vec::new();
	let mut heading = None;
	let mut start = 0;
	let mut offset = 0;
	for line in detail.split_inclusive('\n') {
		let trimmed = line.trim_end();
		if HEADINGS.contains(&trimmed) {
			sections.push((heading, &detail[start..offset]));
			heading = Some(trimmed.trim_end_matches(':'));
			start = offset + line.len();
		}
		offset += line.len();
	}
	sections.push((heading, &detail[start..]));
	sections
		.into_iter()
		.map(|(heading, body)| (heading, body.trim()))
		.filter(|(_, body)| !body.is_empty() && *body != "{}")
		.collect()
}

#[test]
fn splits_details_into_headed_sections() {
	assert_eq!(
		detail_sections("Arguments:\n{\n  \"url\": \"a\"\n}\n\nResult:\nok"),
		[
			(Some("Arguments"), "{\n  \"url\": \"a\"\n}"),
			(Some("Result"), "ok")
		]
	);
	assert_eq!(
		detail_sections("Arguments:\n{}\n\nResult:\nVRChat's window"),
		[(Some("Result"), "VRChat's window")]
	);
	assert_eq!(detail_sections("noon"), [(None, "noon")]);
	assert!(detail_sections("").is_empty());
}

/// Tallest a screenshot shows in an action's details.
const DETAIL_IMAGE_HEIGHT: f32 = 360.0;

/// One action, with an icon for its kind, painted so the icon centres on the
/// letters rather than on the text's box, which also holds room for descenders.
/// With `open` (`Some` when there are details) the row is a button with a chevron
/// on the right: pointing right when closed, down when open.
fn tool_line(ui: &mut egui::Ui, text: &str, open: Option<bool>) -> egui::Response {
	const ICON: f32 = 12.0;
	const GAP: f32 = 6.0;
	let size = egui::TextStyle::Small.resolve(ui.style()).size;
	let chevron = if open.is_some() { ICON + GAP } else { 0.0 };
	let mut job = egui::text::LayoutJob::simple_singleline(
		text.to_owned(),
		egui::FontId::proportional(size),
		SUBTEXT,
	);
	job.wrap =
		egui::text::TextWrapping::truncate_at_width(ui.available_width() - ICON - GAP - chevron);
	let galley = ui.painter().layout_job(job);
	let sense = if open.is_some() {
		egui::Sense::click()
	} else {
		egui::Sense::hover()
	};
	let (rect, response) =
		ui.allocate_exact_size(egui::vec2(ui.available_width(), galley.size().y), sense);
	let baseline = galley.rows.first().map_or(rect.bottom(), |row| {
		rect.top()
			+ row.pos.y
			+ row
				.glyphs
				.first()
				.map_or(galley.size().y * 0.8, |g| g.pos.y)
	});
	// Mostly lowercase with some capitals: their middle is about 0.3 em up.
	let middle = baseline - 0.3 * size;
	// The line starts with the tool's name.
	let icon = match text.split([' ', ':']).next().unwrap_or("") {
		"web_search" => Lucide::Globe,
		"fetch_page" => Lucide::FileText,
		"current_time" => Lucide::Clock,
		"screenshot" => Lucide::ScanEye,
		// "resize" lines are saved size commands from before the skill.
		"get_height" | "set_height" | "resize" => Lucide::MoveVertical,
		"press" | "gogoloco_flight" => Lucide::Gamepad2,
		name if name.starts_with("osc_") => Lucide::Radio,
		name if name.starts_with("vrchat_") => Lucide::Users,
		"friend_request" | "invite" | "request_invite" | "join" | "create_instance"
		| "notifications" | "respond" | "change_avatar" | "boop" | "world_instances" => Lucide::Users,
		"vrcx_query" => Lucide::Database,
		_ => Lucide::Wrench,
	};
	let at = |x: f32| egui::Rect::from_center_size(egui::pos2(x, middle), egui::vec2(ICON, ICON));
	icon.size(ICON)
		.color(SUBTEXT)
		.image()
		.paint_at(ui, at(rect.left() + ICON / 2.0));
	if let Some(open) = open {
		let chevron = if open {
			Lucide::ChevronDown
		} else {
			Lucide::ChevronRight
		};
		chevron
			.size(ICON)
			.color(SUBTEXT)
			.image()
			.paint_at(ui, at(rect.right() - ICON / 2.0));
	}
	ui.painter().galley(
		egui::pos2(rect.left() + ICON + GAP, rect.top()),
		galley,
		SUBTEXT,
	);
	response.widget_info(|| match open {
		Some(open) => egui::WidgetInfo::selected(egui::Role::Button, true, open, text),
		None => egui::WidgetInfo::labeled(egui::Role::Label, true, text),
	});
	if open.is_some() {
		response.on_hover_cursor(egui::CursorIcon::PointingHand)
	} else {
		response.on_hover_text(text)
	}
}

/// A frameless menu button in the message box: an optional icon, label, chevron.
fn chip(ui: &mut egui::Ui, icon: Option<Lucide>, text: &str, enabled: bool) -> egui::Response {
	let label = RichText::new(text).size(CHIP_TEXT).color(SUBTEXT);
	let chevron = Lucide::ChevronDown.size(12.0).color(SUBTEXT).image();
	let button = match icon {
		Some(icon) => egui::Button::new((icon.size(14.0).color(SUBTEXT).image(), label, chevron)),
		None => egui::Button::new((label, chevron)),
	};
	let height = ui.spacing().interact_size.y;
	ui.scope(|ui| {
		// The same side padding as the text above; the height centres the label.
		ui.spacing_mut().button_padding = egui::vec2(f32::from(CHIP_PADDING), 0.0);
		ui.add_enabled(
			enabled,
			button
				.min_size(egui::vec2(0.0, height))
				.frame_when_inactive(false)
				// A pill, like the round send button beside it.
				.corner_radius(height / 2.0),
		)
	})
	.inner
}

/// A model in the picker, dimmed when the API says it can't call tools (Jarvis
/// always offers some).
fn model_row(ui: &mut egui::Ui, model: &ModelInfo, selected: bool) -> egui::Response {
	let no_tools = !model.parameters.is_empty() && !model.parameters.iter().any(|p| p == "tools");
	let name = model.name.as_deref().unwrap_or(&model.id);
	let row = egui::Button::selectable(
		selected,
		RichText::new(name).color(if no_tools { OVERLAY0 } else { TEXT }),
	)
	.right_text(RichText::new(&model.id).small().color(OVERLAY0));
	let response = ui.add(row);
	if no_tools {
		response.on_hover_text("This model can't call tools, which Jarvis needs.")
	} else {
		response
	}
}

fn card(ui: &mut egui::Ui, icon: Lucide, title: &str, add: impl FnOnce(&mut egui::Ui)) {
	egui::Frame::new()
		.fill(MANTLE)
		.stroke(egui::Stroke::new(1.0, SURFACE0))
		.corner_radius(14)
		.inner_margin(18)
		.show(ui, |ui| {
			ui.set_width(ui.available_width());
			// Painted, so the icon centres on the title rather than on the text box.
			let (rect, response) = ui
				.allocate_exact_size(egui::vec2(ui.available_width(), 24.0), egui::Sense::hover());
			response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, title));
			let middle = rect.center().y;
			icon.size(18.0).color(MAUVE).image().paint_at(
				ui,
				egui::Rect::from_center_size(
					egui::pos2(rect.left() + 9.0, middle),
					egui::vec2(18.0, 18.0),
				),
			);
			ui.painter().text(
				egui::pos2(rect.left() + 28.0, middle),
				egui::Align2::LEFT_CENTER,
				title,
				egui::FontId::proportional(16.0),
				TEXT,
			);
			ui.add_space(6.0);
			add(ui);
		});
	ui.add_space(14.0);
}

/// A full-width text box with an optional icon button inside its right end.
/// Returns whether the button was clicked.
fn text_field(
	ui: &mut egui::Ui,
	text: &mut String,
	password: bool,
	hint: &str,
	button: Option<(Lucide, &str)>,
) -> bool {
	let mut clicked = false;
	let mut focused = false;
	let frame = egui::Frame::new()
		.fill(BASE)
		.corner_radius(8)
		.inner_margin(egui::Margin {
			left: 10,
			right: 4,
			top: 2,
			bottom: 2,
		})
		.show(ui, |ui| {
			let size = egui::vec2(ui.available_width(), ui.spacing().interact_size.y);
			ui.allocate_ui_with_layout(
				size,
				egui::Layout::right_to_left(egui::Align::Center),
				|ui| {
					if let Some((icon, tip)) = button {
						clicked = icon_button(ui, icon, tip).clicked();
					}
					focused = ui
						.add(
							egui::TextEdit::singleline(text)
								.password(password)
								.hint_text(hint)
								.frame(egui::Frame::NONE)
								// As tall as the row, with the text in the middle.
								.min_size(egui::vec2(0.0, ui.spacing().interact_size.y))
								.align(egui::Align2::LEFT_CENTER)
								.desired_width(f32::INFINITY),
						)
						.has_focus();
				},
			);
		});
	// The text box has no frame of its own, so the outline shows focus instead.
	let outline = if focused { MAUVE } else { SURFACE0 };
	ui.painter().rect_stroke(
		frame.response.rect,
		8.0,
		egui::Stroke::new(1.0, outline),
		egui::StrokeKind::Inside,
	);
	clicked
}

fn field_label(ui: &mut egui::Ui, text: &str) {
	ui.label(RichText::new(text).color(SUBTEXT));
}

/// A settings row: name with a one-line explanation, and a switch on the right.
fn toggle(ui: &mut egui::Ui, value: &mut bool, text: &str, detail: &str) {
	ui.horizontal(|ui| {
		ui.vertical(|ui| {
			ui.spacing_mut().item_spacing.y = 1.0;
			ui.label(text);
			ui.label(RichText::new(detail).small().color(OVERLAY0));
		});
		ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
			switch(ui, value, text);
		});
	});
	ui.add_space(4.0);
}

/// An on/off switch: a mauve track with the knob on the right when on.
fn switch(ui: &mut egui::Ui, on: &mut bool, label: &str) -> egui::Response {
	let (rect, mut response) = ui.allocate_exact_size(egui::vec2(38.0, 22.0), egui::Sense::click());
	if response.clicked() {
		*on = !*on;
		response.mark_changed();
	}
	response.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, *on, label));
	let t = ui.ctx().animate_bool_responsive(response.id, *on);
	let radius = rect.height() / 2.0;
	let track = if *on { MAUVE } else { OVERLAY0 };
	ui.painter().rect_filled(rect, radius, track);
	let x = egui::lerp((rect.left() + radius)..=(rect.right() - radius), t);
	let knob = if *on { CRUST } else { TEXT };
	ui.painter()
		.circle_filled(egui::pos2(x, rect.center().y), radius - 4.0, knob);
	response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn status(ui: &mut egui::Ui, icon: Lucide, text: &str, color: Color32) {
	ui.horizontal_top(|ui| {
		ui.add(icon.size(14.0).color(color));
		ui.add(egui::Label::new(RichText::new(text).color(color)).wrap());
	});
}

/// `high` as `High`.
fn title(word: &str) -> String {
	let mut chars = word.chars();
	chars
		.next()
		.map(|first| first.to_uppercase().chain(chars).collect())
		.unwrap_or_default()
}

#[test]
fn titles_reasoning_efforts() {
	assert_eq!(title("high"), "High");
	assert_eq!(title(""), "");
}
