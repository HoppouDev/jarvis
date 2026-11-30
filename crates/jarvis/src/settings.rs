//! Where to reach the model, and saving the settings and the API key.

use anyhow::Context as _;
use rig_core::providers::openai::{OpenAI, OpenAIConfig};

use crate::{DEFAULT_BASE_URL, DEFAULT_MODEL};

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
	/// Never written to the config file: [`load_key`] and [`Settings::save`] keep it apart.
	#[serde(skip)]
	pub key: String,
}

impl Settings {
	pub(crate) fn model_id(&self) -> String {
		if self.nitro && !self.model.ends_with(":nitro") {
			format!("{}:nitro", self.model)
		} else {
			self.model.clone()
		}
	}

	/// Whether requests ask OpenRouter to cache the prompt. Its OpenAI, DeepSeek, xAI
	/// and Groq upstreams cache on their own (as do OpenAI-compatible APIs generally);
	/// others, such as Anthropic, cache only when asked.
	pub(crate) fn marks_cache(&self) -> bool {
		is_openrouter(&self.base_url)
			&& !["openai/", "deepseek/", "x-ai/", "groq/"]
				.iter()
				.any(|vendor| self.model.starts_with(vendor))
	}

	/// Whether requests offer OpenRouter's web search tool.
	pub fn searches_web(&self) -> bool {
		self.web_search && is_openrouter(&self.base_url)
	}

	pub(crate) fn client(&self) -> OpenAI {
		OpenAIConfig::new(self.key.clone())
			.with_base_url(self.base_url.trim_end_matches('/'))
			.client()
	}
}

/// Whether `base_url` is OpenRouter, whose extensions other APIs don't accept.
pub fn is_openrouter(base_url: &str) -> bool {
	base_url.contains("openrouter.ai")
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

	/// Saves the settings to `jarvis.toml` and the key to its own file.
	pub fn save(&self) -> anyhow::Result<()> {
		let path = config_path().context("No configuration folder available")?;
		std::fs::create_dir_all(path.parent().unwrap_or(&path))?;
		// Renamed into place, so a crash mid-write never leaves half a file.
		let partial = path.with_extension("toml.part");
		std::fs::write(&partial, toml::to_string(self)?)?;
		std::fs::rename(&partial, &path)?;
		save_key(&self.key).context("The API key couldn't be saved")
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
fn save_key(key: &str) -> anyhow::Result<()> {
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
