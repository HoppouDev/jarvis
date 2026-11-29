//! Jarvis: a spoken assistant on any OpenAI-compatible chat API, through rig.
//! A finished sentence that starts with "Jarvis" is a question for it.

mod activity;
mod ask;
mod memory;
mod models;
mod settings;
mod size;
mod speech;
mod tools;
mod wake;
mod worker;

pub use activity::{Action, Activity, Exchange, History, Progress};
pub use models::{ModelInfo, Reasoning, balance, models};
pub use settings::{Settings, is_openrouter, load_key, save_key};
pub use tools::{vrchat, vrcx};
pub use wake::{correct_command, question};
pub use worker::Jarvis;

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

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
	tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
}
