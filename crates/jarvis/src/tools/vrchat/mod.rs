//! VRChat's web API for Jarvis: logging in as the user (through the `vrchatapi`
//! crate's client and 2FA calls), and three tools that find, describe and call any
//! operation of the bundled OpenAPI spec, so the model learns the API as it needs it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use reqwest::cookie::{CookieStore as _, Jar};
use rig_core::completion::ToolDefinition;
use rig_core::completion::message::ToolName;
use serde_json::{Map, Value};
use vrchatapi::apis::authentication_api;
use vrchatapi::apis::configuration::Configuration;
use vrchatapi::models::{TwoFactorAuthCode, TwoFactorEmailCode};

use crate::Settings;

mod social;

pub(crate) const SEARCH_TOOL: &str = "vrchat_api_search";
pub(crate) const DESCRIBE_TOOL: &str = "vrchat_api_describe";
pub(crate) const CALL_TOOL: &str = "vrchat_api_call";
pub(crate) const FRIEND_TOOL: &str = "friend_request";

const BASE_URL: &str = "https://api.vrchat.cloud/api/1";
/// VRChat's API spec v1.23.0 (MIT, github.com/vrchatapi/specification), the
/// version the `vrchatapi` crate is generated from.
const SPEC: &str = include_str!("../../../assets/vrchat-openapi-3.0.json");
/// Most of a reply sent to the model; the rest is cut.
const REPLY_CHARS: usize = 8000;

/// Account-security operations the tool never calls, whatever the settings: the
/// `authentication` ones apart from these reads.
const AUTH_READS: [&str; 5] = [
	"getCurrentUser",
	"getAccountStanding",
	"getGlobalAvatarModerations",
	"getInterestsAndPreferences",
	"getModerationReports",
];

/// Operations that remove, block, spend or delete, refused unless
/// [`Settings::vrchat_allow_unsafe`] is on.
const UNSAFE: [&str; 47] = [
	"unfriend",
	"deleteFriendRequest",
	"moderateUser",
	"unmoderateUser",
	"clearAllPlayerModerations",
	"blockGroup",
	"leaveGroup",
	"deleteGroup",
	"banGroupMember",
	"unbanGroupMember",
	"kickGroupMember",
	"removeGroupMemberRole",
	"deleteGroupRole",
	"deleteGroupAnnouncement",
	"deleteGroupGallery",
	"deleteGroupGalleryImage",
	"deleteGroupPost",
	"deleteGroupInvite",
	"deleteGroupCalendarEvent",
	"initiateOrAcceptGroupTransfer",
	"cancelGroupTransfer",
	"deleteAvatar",
	"deleteImpostor",
	"deleteWorld",
	"unpublishWorld",
	"deleteWorldPlatform",
	"deleteFile",
	"deleteFileVersion",
	"deletePrint",
	"deleteProp",
	"deleteProduct",
	"deleteProductListingDirect",
	"deleteJamSubmission",
	"deleteOwnInventoryItem",
	"consumeOwnInventoryItem",
	"shareInventoryItemDirect",
	"purchaseProductListing",
	"redeemReward",
	"clearFavoriteGroup",
	"removeFavorite",
	"closeInstance",
	"clearNotifications",
	"deleteAllNotificationV2s",
	"deleteAllUserPersistenceData",
	"deleteUserPersistence",
	"clearUserTutorials",
	"resetInviteMessage",
];

/// How a login goes on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Login {
	/// Logged in, as this display name.
	LoggedIn(String),
	/// VRChat wants one of these codes; send it with [`verify`].
	NeedsCode(Vec<CodeKind>),
}

/// A second-factor code VRChat asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeKind {
	/// From an authenticator app.
	Totp,
	/// Mailed by VRChat.
	Email,
	/// One of the account's recovery codes.
	Recovery,
}

/// Logs in with a username and password, which are used for this request only and
/// never stored; the session cookies are, beside Jarvis's key. Blocks.
pub fn login(settings: &Settings, username: &str, password: &str) -> anyhow::Result<Login> {
	crate::runtime()?.block_on(Account::default().login(settings, username, password))
}

/// Sends the second-factor code a [`Login::NeedsCode`] asked for, and returns the
/// display name. Blocks.
pub fn verify(settings: &Settings, kind: CodeKind, code: &str) -> anyhow::Result<String> {
	crate::runtime()?.block_on(Account::default().verify(settings, kind, code))
}

/// Who the saved session is logged in as, or `None` without one (or once VRChat
/// ended it). Blocks.
pub fn status(settings: &Settings) -> anyhow::Result<Option<String>> {
	crate::runtime()?.block_on(Account::default().status(settings))
}

/// Ends the session with VRChat and forgets it. Blocks.
pub fn logout(settings: &Settings) -> anyhow::Result<()> {
	crate::runtime()?.block_on(Account::default().logout(settings))
}

/// Whether a session is saved, which the VRChat tools need.
pub(crate) fn has_session() -> bool {
	session_path().is_some_and(|path| path.exists())
}

/// `<config dir>/poibox/vrchat.session`: the cookies that keep the login.
fn session_path() -> Option<PathBuf> {
	Some(dirs::config_dir()?.join("poibox").join("vrchat.session"))
}

/// Where the API is and where its session is kept; tests point both elsewhere.
struct Account {
	base: String,
	session: Option<PathBuf>,
	gate: Arc<Mutex<Gate>>,
	/// VRCX's database, for lookups that save requests (when `Settings::vrcx` is on).
	vrcx: Option<PathBuf>,
}

impl Default for Account {
	fn default() -> Self {
		static GATE: OnceLock<Arc<Mutex<Gate>>> = OnceLock::new();
		Self {
			base: BASE_URL.to_owned(),
			session: session_path(),
			gate: GATE.get_or_init(Arc::default).clone(),
			vrcx: crate::vrcx::database(),
		}
	}
}

/// VRChat's guideline for apps: "Do not make queries to the API more than once per
/// 60 seconds." It is aimed at apps that poll all the time; Jarvis only calls when
/// asked, so it allows a burst of [`BURST`] calls a minute. One past that is
/// refused with the time left rather than waited out (it would outlast the tool's
/// timeout and stall a spoken answer), and a GET repeated inside the minute gets
/// the reply already fetched.
#[derive(Default)]
struct Gate {
	/// When the calls of the last minute were sent.
	sent: Vec<Instant>,
	/// GET replies of the last minute (status and body), by the call's arguments.
	replies: HashMap<String, (Instant, reqwest::StatusCode, String)>,
}

/// What VRChat answered, before it is worded for the model.
struct Fetched {
	status: reqwest::StatusCode,
	body: String,
	/// Seconds since it was fetched, when it is a reply already fetched.
	age: Option<u64>,
}

const GAP: Duration = Duration::from_secs(60);
const BURST: usize = 5;

impl Gate {
	/// The reply already fetched for a repeated GET, `Err` with why nothing may be
	/// sent, or `Ok(None)` having reserved a place in this minute's burst
	/// (`unreserve` gives it back if the request never reaches VRChat).
	fn check(&mut self, key: &str, get: bool) -> Result<Option<Fetched>, String> {
		self.replies.retain(|_, (at, _, _)| at.elapsed() < GAP);
		if let Some((at, status, body)) = self.replies.get(key).filter(|_| get) {
			return Ok(Some(Fetched {
				status: *status,
				body: body.clone(),
				age: Some(at.elapsed().as_secs()),
			}));
		}
		self.sent.retain(|at| at.elapsed() < GAP);
		if self.sent.len() >= BURST {
			let left = GAP.saturating_sub(self.sent[0].elapsed());
			return Err(format!(
				"Not sent: VRChat limits how often apps call its API, and the next call is \
				 allowed in {} s. Answer with what you have, or use another tool that has it.",
				// Rounded up: "0 s" would invite an immediate retry.
				left.as_secs_f32().ceil() as u64
			));
		}
		self.sent.push(Instant::now());
		Ok(None)
	}

	fn unreserve(&mut self) {
		self.sent.pop();
	}
}

/// What `/auth/user` says about the cookies or credentials sent.
enum Me {
	User(String),
	NeedsCode(Vec<CodeKind>),
	LoggedOut,
}

impl Account {
	/// A configuration for the `vrchatapi` calls and our own: its client keeps the
	/// cookies in `jar`, which starts with the saved session.
	fn client(&self, settings: &Settings) -> anyhow::Result<(Configuration, Arc<Jar>)> {
		self.client_keeping(settings, |_| true)
	}

	/// [`Account::client`], with only the saved cookies `keep` accepts.
	fn client_keeping(
		&self,
		settings: &Settings,
		keep: impl Fn(&str) -> bool,
	) -> anyhow::Result<(Configuration, Arc<Jar>)> {
		let contact = settings.vrchat_contact.trim();
		anyhow::ensure!(
			!contact.is_empty(),
			"Add a contact email for VRChat in settings: VRChat asks every app to name one."
		);
		let jar = Arc::new(Jar::default());
		let url = self.url()?;
		if let Some(saved) = self
			.session
			.as_ref()
			.and_then(|path| std::fs::read_to_string(path).ok())
		{
			for cookie in saved
				.split(';')
				.map(str::trim)
				.filter(|c| !c.is_empty() && keep(c))
			{
				jar.add_cookie_str(cookie, &url);
			}
		}
		let mut config = Configuration::new();
		config.base_path.clone_from(&self.base);
		config.user_agent = Some(user_agent(contact));
		config.client = reqwest::Client::builder()
			.cookie_provider(jar.clone())
			.timeout(Duration::from_secs(20))
			.build()?
			.into();
		Ok((config, jar))
	}

	fn url(&self) -> anyhow::Result<reqwest::Url> {
		reqwest::Url::parse(&self.base).context("Bad VRChat API address")
	}

	/// Keeps the jar's cookies for the next run, readable only by this user.
	fn save(&self, jar: &Jar) -> anyhow::Result<()> {
		let Some(path) = &self.session else {
			return Ok(());
		};
		let cookies = jar
			.cookies(&self.url()?)
			.and_then(|header| header.to_str().ok().map(str::to_owned))
			.unwrap_or_default();
		// Without its `auth` cookie there is no session to keep, and none should
		// look like one.
		if !cookies
			.split(';')
			.any(|cookie| cookie.trim().starts_with("auth="))
		{
			return Ok(self.forget()?);
		}
		std::fs::create_dir_all(path.parent().unwrap_or(path))?;
		let mut options = std::fs::OpenOptions::new();
		options.write(true).create(true).truncate(true);
		#[cfg(unix)]
		std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
		std::io::Write::write_all(&mut options.open(path)?, cookies.as_bytes())?;
		Ok(())
	}

	fn forget(&self) -> std::io::Result<()> {
		match self.session.as_ref().map(std::fs::remove_file) {
			Some(Err(e)) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
			_ => Ok(()),
		}
	}

	/// `/auth/user`, read loosely rather than as the crate's full `CurrentUser`,
	/// so a field VRChat adds or drops can't break logging in.
	async fn me(&self, config: &Configuration) -> anyhow::Result<Me> {
		let mut request = config
			.client
			.get(format!("{}/auth/user", config.base_path))
			.header(
				reqwest::header::USER_AGENT,
				config.user_agent.clone().unwrap_or_default(),
			);
		if let Some((user, password)) = &config.basic_auth {
			request = request.basic_auth(user, password.as_ref());
		}
		let response = request.send().await.context("Could not reach VRChat")?;
		if response.status() == reqwest::StatusCode::UNAUTHORIZED {
			return Ok(Me::LoggedOut);
		}
		let status = response.status();
		anyhow::ensure!(status.is_success(), "VRChat answered {status}");
		let body: Value = response
			.json()
			.await
			.context("VRChat's answer isn't JSON")?;
		if let Some(kinds) = body["requiresTwoFactorAuth"].as_array() {
			let kinds = kinds
				.iter()
				.filter_map(|kind| match kind.as_str()? {
					"totp" => Some(CodeKind::Totp),
					"emailOtp" => Some(CodeKind::Email),
					"otp" => Some(CodeKind::Recovery),
					_ => None,
				})
				.collect();
			return Ok(Me::NeedsCode(kinds));
		}
		let name = body["displayName"]
			.as_str()
			.context("VRChat sent no user")?;
		Ok(Me::User(name.to_owned()))
	}

	async fn login(
		&self,
		settings: &Settings,
		username: &str,
		password: &str,
	) -> anyhow::Result<Login> {
		// Without the old `auth` cookie, which VRChat would honour over the
		// credentials typed; the 2FA device cookie stays, so a code may not be asked.
		let (mut config, jar) =
			self.client_keeping(settings, |cookie| !cookie.starts_with("auth="))?;
		// VRChat wants both percent-encoded inside Basic auth.
		config.basic_auth = Some((encode(username), Some(encode(password))));
		let me = self.me(&config).await?;
		self.save(&jar)?;
		match me {
			Me::User(name) => Ok(Login::LoggedIn(name)),
			Me::NeedsCode(kinds) => Ok(Login::NeedsCode(kinds)),
			Me::LoggedOut => anyhow::bail!("VRChat refused the username or password."),
		}
	}

	async fn verify(
		&self,
		settings: &Settings,
		kind: CodeKind,
		code: &str,
	) -> anyhow::Result<String> {
		let (config, jar) = self.client(settings)?;
		let code = code.trim().to_owned();
		let verified = match kind {
			CodeKind::Totp => authentication_api::verify2_fa(&config, TwoFactorAuthCode::new(code))
				.await
				.map(|result| result.verified)
				.map_err(|e| anyhow::anyhow!("{e}"))?,
			CodeKind::Email => {
				authentication_api::verify2_fa_email_code(&config, TwoFactorEmailCode::new(code))
					.await
					.map(|result| result.verified)
					.map_err(|e| anyhow::anyhow!("{e}"))?
			}
			CodeKind::Recovery => {
				authentication_api::verify_recovery_code(&config, TwoFactorAuthCode::new(code))
					.await
					.map(|result| result.verified)
					.map_err(|e| anyhow::anyhow!("{e}"))?
			}
		};
		anyhow::ensure!(verified, "VRChat didn't accept that code.");
		self.save(&jar)?;
		match self.me(&config).await? {
			Me::User(name) => Ok(name),
			Me::NeedsCode(_) => anyhow::bail!("VRChat still wants a code."),
			Me::LoggedOut => anyhow::bail!("VRChat ended the login; log in again."),
		}
	}

	async fn status(&self, settings: &Settings) -> anyhow::Result<Option<String>> {
		if !self.session.as_ref().is_some_and(|path| path.exists()) {
			return Ok(None);
		}
		let (config, jar) = self.client(settings)?;
		let me = self.me(&config).await?;
		if matches!(me, Me::LoggedOut) {
			// VRChat ended the session; the tools stop being offered.
			self.forget()?;
			return Ok(None);
		}
		self.save(&jar)?;
		Ok(match me {
			Me::User(name) => Some(name),
			_ => None,
		})
	}

	async fn logout(&self, settings: &Settings) -> anyhow::Result<()> {
		if let Ok((config, _)) = self.client(settings) {
			// Forgotten here even if VRChat can't be told.
			let _ = authentication_api::logout(&config).await;
		}
		self.forget()?;
		Ok(())
	}

	/// Runs a `vrchat_api_call`: the operation, if it exists and is allowed, with
	/// the arguments filled in, sent as the user. The reply, or why there is none,
	/// as text for the model.
	async fn call(&self, settings: &Settings, arguments: &Map<String, Value>) -> String {
		match self.fetch(settings, arguments).await {
			Ok(fetched) => worded(&fetched, arguments),
			Err(why) => why,
		}
	}

	/// [`Account::call`]'s reply as JSON, whole, for the tools that read it; `Err`
	/// with the text for the model when VRChat refused or failed it.
	async fn json(&self, settings: &Settings, arguments: Value) -> Result<Value, String> {
		let arguments = arguments.as_object().expect("an object");
		let fetched = self.fetch(settings, arguments).await?;
		if !fetched.status.is_success() {
			return Err(worded(&fetched, arguments));
		}
		if fetched.body.trim().is_empty() {
			return Ok(Value::Null);
		}
		serde_json::from_str(&fetched.body)
			.map_err(|error| format!("VRChat's reply wasn't JSON: {error}"))
	}

	/// The request behind [`Account::call`]: VRChat's status and body, or why there
	/// is none (refused, limited, logged out or unreachable).
	async fn fetch(
		&self,
		settings: &Settings,
		arguments: &Map<String, Value>,
	) -> Result<Fetched, String> {
		let Some(id) = arguments.get("operation_id").and_then(Value::as_str) else {
			return Err("Missing operation_id.".to_owned());
		};
		let Some(operation) = operations().iter().find(|op| op.id == id) else {
			return Err(format!(
				"No VRChat API operation is called {id}; search for one first."
			));
		};
		if let Some(why) = refusal(operation, settings) {
			return Err(why);
		}
		let empty = Map::new();
		let object = |key: &str| {
			arguments
				.get(key)
				.and_then(Value::as_object)
				.unwrap_or(&empty)
		};
		let path = match fill_path(&operation.path, object("path")) {
			Ok(path) => path,
			Err(why) => return Err(why),
		};
		let (config, jar) = match self.client(settings) {
			Ok(client) => client,
			Err(error) => return Err(format!("Could not call VRChat: {error:#}")),
		};
		let mut url = match reqwest::Url::parse(&format!("{}{path}", config.base_path)) {
			Ok(url) => url,
			Err(error) => return Err(format!("Could not call VRChat: {error}")),
		};
		for (key, value) in object("query") {
			let value = match value {
				Value::String(text) => text.clone(),
				other => other.to_string(),
			};
			url.query_pairs_mut().append_pair(key, &value);
		}
		let get = operation.method == "get";
		// Sorted keys, so the same call always gives the same key.
		let key = Value::Object(arguments.clone()).to_string();
		let checked = self
			.gate
			.lock()
			.unwrap_or_else(|poisoned| poisoned.into_inner())
			.check(&key, get)?;
		if let Some(already) = checked {
			return Ok(already);
		}
		let method = reqwest::Method::from_bytes(operation.method.to_uppercase().as_bytes())
			.unwrap_or(reqwest::Method::GET);
		let mut request = config.client.request(method, url).header(
			reqwest::header::USER_AGENT,
			config.user_agent.clone().unwrap_or_default(),
		);
		if let Some(body) = arguments.get("body").filter(|body| !body.is_null()) {
			request = request
				.header(reqwest::header::CONTENT_TYPE, "application/json")
				.body(body.to_string());
		}
		let response = match request.send().await {
			Ok(response) => response,
			Err(error) => {
				// Never reached VRChat, so it doesn't use up the minute.
				self.gate
					.lock()
					.unwrap_or_else(|poisoned| poisoned.into_inner())
					.unreserve();
				return Err(format!("Could not reach VRChat: {error}"));
			}
		};
		let _ = self.save(&jar);
		let status = response.status();
		let retry = response
			.headers()
			.get(reqwest::header::RETRY_AFTER)
			.and_then(|value| value.to_str().ok())
			.map(str::to_owned);
		let body = response.text().await.unwrap_or_default();
		match status.as_u16() {
			401 => {
				let _ = self.forget();
				Err(
					"VRChat says the login has ended (401): log in again in Jarvis's settings."
						.to_owned(),
				)
			}
			429 => Err(format!(
				"VRChat is limiting requests (429): wait{} before asking again, and don't repeat calls.",
				retry.map_or(String::new(), |seconds| format!(" {seconds} s"))
			)),
			_ => {
				if get && status.is_success() {
					self.gate
						.lock()
						.unwrap_or_else(|poisoned| poisoned.into_inner())
						.replies
						.insert(key, (Instant::now(), status, body.clone()));
				}
				Ok(Fetched {
					status,
					body,
					age: None,
				})
			}
		}
	}
}

/// A reply as the model gets it: the status and slimmed JSON (`reply_text`, with
/// the call's `fields`), noting when it is one already fetched.
fn worded(fetched: &Fetched, arguments: &Map<String, Value>) -> String {
	let fields: Vec<&str> = arguments
		.get("fields")
		.and_then(Value::as_array)
		.into_iter()
		.flatten()
		.filter_map(Value::as_str)
		.collect();
	let reply = format!(
		"VRChat answered {}: {}",
		fetched.status,
		reply_text(&fetched.body, &fields)
	);
	match fetched.age {
		Some(age) => format!(
			"{reply} (the same reply as {age} s ago: VRChat asks apps not to repeat requests)"
		),
		None => reply,
	}
}

/// VRChat's required `<app>/<version> <contact>`.
fn user_agent(contact: &str) -> String {
	format!("poibox-jarvis/{} {contact}", env!("CARGO_PKG_VERSION"))
}

/// Percent-encodes all but URL-safe characters (RFC 3986 unreserved).
fn encode(text: &str) -> String {
	let mut out = String::with_capacity(text.len());
	for byte in text.bytes() {
		match byte {
			b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
				out.push(byte as char)
			}
			_ => out.push_str(&format!("%{byte:02X}")),
		}
	}
	out
}

/// `template` with each `{name}` replaced by its encoded value from `values`.
fn fill_path(template: &str, values: &Map<String, Value>) -> Result<String, String> {
	let mut path = String::new();
	let mut rest = template;
	while let Some(open) = rest.find('{') {
		let close = rest[open..]
			.find('}')
			.map(|at| open + at)
			.ok_or("Bad path in the spec.")?;
		let name = &rest[open + 1..close];
		let value = match values.get(name) {
			Some(Value::String(text)) => text.clone(),
			Some(value @ Value::Number(_)) => value.to_string(),
			_ => return Err(format!("Missing path parameter {name}.")),
		};
		path.push_str(&rest[..open]);
		path.push_str(&encode(&value));
		rest = &rest[close + 1..];
	}
	path.push_str(rest);
	Ok(path)
}

/// Why `operation` can't be called, if it can't.
fn refusal(operation: &Operation, settings: &Settings) -> Option<String> {
	if operation.tags.iter().any(|tag| tag == "authentication")
		&& !AUTH_READS.contains(&operation.id.as_str())
	{
		return Some(format!(
			"{} isn't allowed: it changes the login or account security.",
			operation.id
		));
	}
	if !settings.vrchat_allow_unsafe && UNSAFE.contains(&operation.id.as_str()) {
		return Some(format!(
			"{} is blocked by the \"Block unsafe actions\" setting; the user can turn it off.",
			operation.id
		));
	}
	None
}

/// A reply for the model: JSON slimmed (`slim`) and, past [`REPLY_CHARS`], cut
/// at whole list items with a note on how many were left out; other text cut.
fn reply_text(text: &str, fields: &[&str]) -> String {
	let Ok(value) = serde_json::from_str::<Value>(text) else {
		return trim(text);
	};
	// Depth 1 is the top: an object reply, or a top-level list's items.
	let value = slim(value, fields, 1);
	let Value::Array(items) = &value else {
		return trim(&value.to_string());
	};
	let mut out = String::from("[");
	for (count, item) in items.iter().enumerate() {
		let item = item.to_string();
		if out.len() + item.len() > REPLY_CHARS && count > 0 {
			return format!(
				"{out}] (showing {count} of {}; ask for fewer with `n`/`offset`, or only some \
				 `fields`)",
				items.len()
			);
		}
		if count > 0 {
			out.push(',');
		}
		out.push_str(&item);
	}
	trim(&(out + "]"))
}

/// `value` without what costs the model words and tells it nothing: image and
/// other URLs, empty values. With `fields`, objects at the top (or in a top-level
/// list) keep only those keys.
fn slim(value: Value, fields: &[&str], depth: usize) -> Value {
	match value {
		Value::Object(object) => Value::Object(
			object
				.into_iter()
				.filter(|(key, value)| {
					let key_lower = key.to_lowercase();
					let wanted = fields.is_empty() || depth > 1 || fields.contains(&key.as_str());
					wanted
						&& !(key_lower.ends_with("url") || key_lower.ends_with("thumbnail"))
						&& !matches!(value, Value::Null)
						&& value != "" && *value != Value::Array(Vec::new())
				})
				.map(|(key, value)| (key, slim(value, fields, depth + 1)))
				.collect(),
		),
		// A top-level list's items count as the top.
		Value::Array(items) => Value::Array(
			items
				.into_iter()
				.map(|item| slim(item, fields, depth))
				.collect(),
		),
		other => other,
	}
}

fn trim(text: &str) -> String {
	match text.char_indices().nth(REPLY_CHARS) {
		Some((at, _)) => format!(
			"{}… (cut; ask for fewer results or only some `fields`)",
			&text[..at]
		),
		None => text.to_owned(),
	}
}

#[test]
fn replies_are_slimmed_filtered_and_cut_at_whole_items() {
	let friend = |i: usize| {
		serde_json::json!({
			"displayName": format!("friend{i}"), "bio": "hi", "imageUrl": "https://x/y.png",
			"currentAvatarThumbnailImageUrl": "https://x", "note": "", "tags": [],
			"location": "offline", "badges": [{"badgeImageUrl": "u", "badgeName": "b"}]
		})
	};
	let one = serde_json::Value::Array(vec![friend(0)]).to_string();
	assert_eq!(
		reply_text(&one, &[]),
		r#"[{"badges":[{"badgeName":"b"}],"bio":"hi","displayName":"friend0","location":"offline"}]"#
	);
	assert_eq!(
		reply_text(&one, &["displayName", "bio"]),
		r#"[{"bio":"hi","displayName":"friend0"}]"#
	);
	let many = serde_json::Value::Array((0..500).map(friend).collect()).to_string();
	let cut = reply_text(&many, &["displayName"]);
	assert!(cut.len() <= REPLY_CHARS + 200, "{}", cut.len());
	assert!(
		cut.contains("of 500;") && cut.contains(r#"{"displayName":"friend0"}"#),
		"{cut}"
	);
}

/// One operation of the spec.
struct Operation {
	id: String,
	method: String,
	path: String,
	tags: Vec<String>,
	summary: String,
	description: String,
	parameters: Vec<Value>,
	body: Option<Value>,
	response: Option<Value>,
}

fn spec() -> &'static Value {
	static SPEC_VALUE: OnceLock<Value> = OnceLock::new();
	SPEC_VALUE.get_or_init(|| serde_json::from_str(SPEC).unwrap_or(Value::Null))
}

/// `value`, or what its `$ref` (`#/components/…`) points at.
fn resolve(value: &Value) -> &Value {
	let Some(reference) = value["$ref"].as_str() else {
		return value;
	};
	reference
		.trim_start_matches("#/")
		.split('/')
		.fold(spec(), |node, key| &node[key])
}

/// The spec's operations, deprecated ones left out.
fn operations() -> &'static [Operation] {
	static OPERATIONS: OnceLock<Vec<Operation>> = OnceLock::new();
	OPERATIONS.get_or_init(|| {
		let mut operations = Vec::new();
		for (path, item) in spec()["paths"].as_object().into_iter().flatten() {
			let shared = item["parameters"].as_array().cloned().unwrap_or_default();
			for method in ["get", "post", "put", "patch", "delete"] {
				let op = &item[method];
				let Some(id) = op["operationId"].as_str() else {
					continue;
				};
				let tags: Vec<String> = op["tags"]
					.as_array()
					.into_iter()
					.flatten()
					.filter_map(|tag| tag.as_str().map(str::to_owned))
					.collect();
				if op["deprecated"] == true || tags.iter().any(|tag| tag == "deprecated") {
					continue;
				}
				let mut parameters = shared.clone();
				parameters.extend(op["parameters"].as_array().cloned().unwrap_or_default());
				let response = ["200", "201", "204"].iter().find_map(|code| {
					let response = resolve(&op["responses"][code]);
					(!response.is_null())
						.then(|| resolve(response)["content"]["application/json"]["schema"].clone())
				});
				operations.push(Operation {
					id: id.to_owned(),
					method: method.to_owned(),
					path: path.clone(),
					tags,
					summary: op["summary"].as_str().unwrap_or("").to_owned(),
					description: op["description"].as_str().unwrap_or("").to_owned(),
					parameters,
					body: op["requestBody"]["content"]["application/json"]["schema"]
						.as_object()
						.map(|schema| Value::Object(schema.clone())),
					response: response.filter(|schema| !schema.is_null()),
				});
			}
		}
		operations
	})
}

/// The best operations for `query`'s words: id, method, path and summary, with
/// blocked ones marked.
fn search(query: &str, settings: &Settings) -> String {
	let words: Vec<String> = query
		.split(|c: char| !c.is_alphanumeric())
		.filter(|word| word.len() > 1)
		.map(str::to_lowercase)
		.collect();
	let mut scored: Vec<(usize, &Operation)> = operations()
		.iter()
		.map(|op| {
			let id = op.id.to_lowercase();
			let summary = op.summary.to_lowercase();
			let rest = format!("{} {}", op.path.to_lowercase(), op.tags.join(" "));
			let score = words
				.iter()
				.map(|word| {
					// Plurals match singulars: "friends" finds getFriend too.
					let stem = word.trim_end_matches('s');
					2 * usize::from(id.contains(stem))
						+ 2 * usize::from(summary.contains(stem))
						+ usize::from(rest.contains(stem))
				})
				.sum();
			(score, op)
		})
		.filter(|(score, _)| *score > 0)
		.collect();
	scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.id.cmp(&b.1.id)));
	if scored.is_empty() {
		return "No VRChat API operation matches; try other words.".to_owned();
	}
	scored
		.iter()
		.take(10)
		.map(|(_, op)| {
			let blocked = if refusal(op, settings).is_some() {
				" (blocked)"
			} else {
				""
			};
			format!(
				"{} {} {} — {}{blocked}",
				op.id,
				op.method.to_uppercase(),
				op.path,
				op.summary
			)
		})
		.collect::<Vec<_>>()
		.join("\n")
}

/// An operation for the model: what it does, its parameters, its body's fields
/// and its reply's.
fn describe(id: &str, settings: &Settings) -> String {
	let Some(op) = operations().iter().find(|op| op.id == id) else {
		return format!("No VRChat API operation is called {id}; search for one first.");
	};
	let mut out = format!(
		"{} {} {} — {}\n",
		op.id,
		op.method.to_uppercase(),
		op.path,
		op.summary
	);
	if !op.description.is_empty() && op.description != op.summary {
		out.push_str(&format!("{}\n", short(&op.description, 400)));
	}
	if let Some(why) = refusal(op, settings) {
		out.push_str(&format!("Blocked: {why}\n"));
	}
	if !op.parameters.is_empty() {
		out.push_str("Parameters (vrchat_api_call's `path` and `query`):\n");
		for parameter in &op.parameters {
			let parameter = resolve(parameter);
			let required = if parameter["required"] == true {
				""
			} else {
				", optional"
			};
			out.push_str(&format!(
				"- {} ({}, {}{required}): {}\n",
				parameter["name"].as_str().unwrap_or("?"),
				parameter["in"].as_str().unwrap_or("?"),
				schema_type(&parameter["schema"]),
				short(parameter["description"].as_str().unwrap_or(""), 200),
			));
		}
	}
	if let Some(body) = &op.body {
		out.push_str(&format!("Body (`body`): {}\n", fields(body)));
	}
	if let Some(response) = &op.response {
		out.push_str(&format!("Reply: {}\n", fields(response)));
	}
	out
}

/// A schema's type in a few words: its name, the type, or its enum values.
fn schema_type(schema: &Value) -> String {
	let name = schema["$ref"]
		.as_str()
		.map(|r| r.rsplit('/').next().unwrap_or(r).to_owned());
	let schema = resolve(schema);
	if let Some(values) = schema["enum"].as_array() {
		let values: Vec<String> = values.iter().take(12).map(Value::to_string).collect();
		return format!("{} one of {}", name.unwrap_or_default(), values.join(", "))
			.trim()
			.to_owned();
	}
	match (schema["type"].as_str(), name) {
		(Some("array"), _) => format!("array of {}", schema_type(&schema["items"])),
		// A named object stays its name; a named string or number says which.
		(Some("object") | None, Some(name)) => name,
		(Some(kind), Some(name)) => format!("{name} {kind}"),
		(Some(kind), None) => kind.to_owned(),
		(None, None) => "object".to_owned(),
	}
}

/// A schema's type, and for objects (or arrays of them) its fields with their
/// types, one level deep.
fn fields(schema: &Value) -> String {
	let kind = schema_type(schema);
	let object = match resolve(schema)["type"].as_str() {
		Some("array") => resolve(&resolve(schema)["items"]),
		_ => resolve(schema),
	};
	let Some(properties) = object["properties"].as_object() else {
		return kind;
	};
	let required: Vec<&str> = object["required"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(Value::as_str)
		.collect();
	let listed: Vec<String> = properties
		.iter()
		.map(|(name, property)| {
			let optional = if required.contains(&name.as_str()) {
				""
			} else {
				"?"
			};
			format!("{name}{optional}: {}", schema_type(property))
		})
		.collect();
	format!("{kind} {{{}}}", listed.join(", "))
}

fn short(text: &str, most: usize) -> String {
	let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
	match text.char_indices().nth(most) {
		Some((at, _)) => format!("{}…", &text[..at]),
		None => text,
	}
}

pub(crate) fn tools() -> Vec<ToolDefinition> {
	let object = |properties: Value, required: &[&str]| {
		serde_json::json!({
			"type": "object",
			"properties": properties,
			"required": required,
			"additionalProperties": false
		})
	};
	let mut tools = vec![
		ToolDefinition::new(
			ToolName::new(SEARCH_TOOL).expect("non-empty tool name"),
			"Find VRChat web API operations for the user's own VRChat account by keywords \
			 (such as \"friends online\", \"world\", \"instance\", \"group members\"). Gives \
			 operation ids; use vrchat_api_describe on one before calling it. To find a \
			 person, searchUsers by display name (its results include their bio); getFriends \
			 lists online friends, or only offline ones with `offline` true.",
			object(serde_json::json!({"query": {"type": "string"}}), &["query"]),
		),
		ToolDefinition::new(
			ToolName::new(DESCRIBE_TOOL).expect("non-empty tool name"),
			"Describe a VRChat web API operation: its parameters, body and reply fields.",
			object(
				serde_json::json!({"operation_id": {"type": "string"}}),
				&["operation_id"],
			),
		),
		ToolDefinition::new(
			ToolName::new(CALL_TOOL).expect("non-empty tool name"),
			"Call a VRChat web API operation as the user, with the parameters \
			 vrchat_api_describe listed: `path` and `query` by name, `body` as JSON, and \
			 `fields` to get only the keys you need. VRChat limits how often apps call it, so \
			 make few calls, try vrcx_query first when \
			 it is offered, and ask for exactly what you need. Report what changed when an \
			 operation acts on the account.",
			object(
				serde_json::json!({
					"operation_id": {"type": "string"},
					"path": {"type": "object"},
					"query": {"type": "object"},
					"body": {"type": "object"},
					"fields": {
						"type": "array",
						"items": {"type": "string"},
						"description": "Only these keys of each object returned, such as [\"displayName\", \"bio\"]"
					}
				}),
				&["operation_id"],
			),
		),
		ToolDefinition::new(
			ToolName::new(FRIEND_TOOL).expect("non-empty tool name"),
			"Send a VRChat friend request to a user, by their user id (usr_…) or exact \
			 display name.",
			object(
				serde_json::json!({"user": {"type": "string", "description": "User id or display name"}}),
				&["user"],
			),
		),
	];
	tools.extend(social::tools());
	tools
}

/// Whether `name` is one of the VRChat tools.
pub(crate) fn is_tool(name: &str) -> bool {
	tools().iter().any(|tool| tool.name.as_str() == name)
}

/// Runs one of the VRChat tools.
pub(crate) async fn run(name: &str, arguments: &Map<String, Value>, settings: &Settings) -> String {
	let text = |key: &str| arguments.get(key).and_then(Value::as_str).unwrap_or("");
	match name {
		SEARCH_TOOL => search(text("query"), settings),
		DESCRIBE_TOOL => describe(text("operation_id"), settings),
		FRIEND_TOOL => {
			Account::default()
				.friend_request(settings, text("user"))
				.await
		}
		CALL_TOOL => Account::default().call(settings, arguments).await,
		social => Account::default().social(social, arguments, settings).await,
	}
}

#[cfg(test)]
fn settings() -> Settings {
	Settings {
		vrchat_contact: "test@example.com".into(),
		..Settings::default()
	}
}

#[test]
fn finds_and_describes_operations_from_the_spec() {
	let settings = settings();
	assert!(operations().len() > 250, "{}", operations().len());
	let found = search("friends online", &settings);
	assert!(
		found
			.lines()
			.any(|line| line.starts_with("getFriends GET /auth/user/friends")),
		"{found}"
	);
	let described = describe("getFriends", &settings);
	assert!(
		described.contains("- offline (query, boolean, optional)"),
		"{described}"
	);
	assert!(
		described.contains("Reply: array of LimitedUserFriend {"),
		"{described}"
	);
	assert!(described.contains("displayName: string"), "{described}");
	// Path parameters declared on the path, not the operation, are found too.
	let instance = describe("getInstance", &settings);
	assert!(
		instance.contains("- worldId (path, WorldID string)"),
		"{instance}"
	);
	assert!(describe("nope", &settings).starts_with("No VRChat API operation"));
}

#[test]
fn every_listed_operation_exists_and_is_refused() {
	let mut settings = settings();
	let find = |id: &str| operations().iter().find(|op| op.id == id);
	for id in AUTH_READS.iter().chain(&UNSAFE) {
		assert!(find(id).is_some(), "{id} isn't in the spec");
	}
	let unfriend = find("unfriend").unwrap();
	assert!(
		refusal(unfriend, &settings)
			.unwrap()
			.contains("Block unsafe actions")
	);
	settings.vrchat_allow_unsafe = true;
	assert!(refusal(unfriend, &settings).is_none());
	// Account security stays refused whatever the setting.
	assert!(refusal(find("disable2FA").unwrap(), &settings).is_some());
	assert!(refusal(find("getCurrentUser").unwrap(), &settings).is_none());
	assert!(search("unfriend", &settings).contains("unfriend DELETE"));
}

#[test]
fn fills_and_encodes_path_parameters() {
	let values = serde_json::json!({"worldId": "wrld_1", "instanceId": "1~private(usr_a)"});
	assert_eq!(
		fill_path(
			"/instances/{worldId}:{instanceId}",
			values.as_object().unwrap()
		)
		.unwrap(),
		"/instances/wrld_1:1~private%28usr_a%29"
	);
	assert!(
		fill_path("/users/{userId}", &Map::new())
			.unwrap_err()
			.contains("userId")
	);
	assert_eq!(encode("a b@c"), "a%20b%40c");
	assert_eq!(
		user_agent("me@x"),
		format!("poibox-jarvis/{} me@x", env!("CARGO_PKG_VERSION"))
	);
}

#[cfg(test)]
fn test_account(name: &str) -> (Account, PathBuf) {
	let dir = std::env::temp_dir().join(format!("jarvis-vrchat-{name}-{}", std::process::id()));
	let _ = std::fs::remove_dir_all(&dir);
	let session = dir.join("vrchat.session");
	(
		Account {
			base: String::new(),
			session: Some(session.clone()),
			gate: Arc::default(),
			vrcx: None,
		},
		session,
	)
}

#[test]
fn logs_in_with_a_code_and_reuses_the_session() {
	let (mut account, session) = test_account("login");
	let user = serde_json::json!({"displayName": "Hoppou", "id": "usr_1"});
	let (url, server) = fake_vrchat(vec![
		// The password, then the code, then who it is, then the session alone.
		(
			200,
			"auth=abc; Path=/",
			serde_json::json!({"requiresTwoFactorAuth": ["totp", "otp"]}),
		),
		(
			200,
			"twoFactorAuth=def; Path=/",
			serde_json::json!({"verified": true}),
		),
		(200, "", user.clone()),
		(200, "", user),
	]);
	account.base = url;
	let settings = settings();
	let runtime = crate::runtime().unwrap();
	let login = runtime
		.block_on(account.login(&settings, "me@x.com", "p w"))
		.unwrap();
	assert_eq!(
		login,
		Login::NeedsCode(vec![CodeKind::Totp, CodeKind::Recovery])
	);
	let name = runtime
		.block_on(account.verify(&settings, CodeKind::Totp, " 123456 "))
		.unwrap();
	assert_eq!(name, "Hoppou");
	let saved = std::fs::read_to_string(&session).unwrap();
	assert!(
		saved.contains("auth=abc") && saved.contains("twoFactorAuth=def"),
		"{saved}"
	);
	assert_eq!(
		runtime
			.block_on(account.status(&settings))
			.unwrap()
			.as_deref(),
		Some("Hoppou")
	);
	let requests = server.join().unwrap();
	// Basic auth carries both percent-encoded; "me%40x.com:p%20w" in base64.
	assert!(
		requests[0].contains("authorization: Basic bWUlNDB4LmNvbTpwJTIwdw=="),
		"{}",
		requests[0]
	);
	assert!(
		requests[0].contains("user-agent: poibox-jarvis/"),
		"{}",
		requests[0]
	);
	assert!(
		requests[1].contains("\"code\":\"123456\""),
		"{}",
		requests[1]
	);
	// The status check sends the cookies and no password.
	assert!(requests[3].contains("auth=abc") && !requests[3].contains("authorization:"));
	let _ = std::fs::remove_dir_all(session.parent().unwrap());
}

#[test]
fn logging_in_again_drops_the_old_session_but_keeps_the_device() {
	let (mut account, session) = test_account("relogin");
	std::fs::create_dir_all(session.parent().unwrap()).unwrap();
	std::fs::write(&session, "auth=old; twoFactorAuth=device").unwrap();
	let (url, server) = fake_vrchat(vec![
		(
			200,
			"auth=new; Path=/",
			serde_json::json!({"displayName": "Other"}),
		),
		// A wrong password: no `auth` cookie, so no session is left behind.
		(401, "", serde_json::json!({"error": "no"})),
	]);
	account.base = url;
	let settings = settings();
	let runtime = crate::runtime().unwrap();
	let login = runtime
		.block_on(account.login(&settings, "other", "pw"))
		.unwrap();
	assert_eq!(login, Login::LoggedIn("Other".into()));
	assert!(
		std::fs::read_to_string(&session)
			.unwrap()
			.contains("auth=new")
	);
	std::fs::write(&session, "twoFactorAuth=device").unwrap();
	assert!(
		runtime
			.block_on(account.login(&settings, "other", "wrong"))
			.is_err()
	);
	assert!(!session.exists());
	let requests = server.join().unwrap();
	assert!(
		requests[0].contains("twoFactorAuth=device"),
		"{}",
		requests[0]
	);
	assert!(!requests[0].contains("auth=old"), "{}", requests[0]);
	let _ = std::fs::remove_dir_all(session.parent().unwrap());
}

#[test]
fn calls_operations_with_the_session_and_reports_limits() {
	let (mut account, session) = test_account("call");
	std::fs::create_dir_all(session.parent().unwrap()).unwrap();
	std::fs::write(&session, "auth=abc").unwrap();
	let (url, server) = fake_vrchat(vec![
		(
			200,
			"",
			serde_json::json!([{"displayName": "Friend", "location": "offline"}]),
		),
		(429, "", serde_json::json!({"error": "slow down"})),
		(401, "", serde_json::json!({"error": "no"})),
	]);
	account.base = url;
	let settings = settings();
	let runtime = crate::runtime().unwrap();
	let call = |arguments: Value| {
		runtime.block_on(account.call(&settings, arguments.as_object().unwrap()))
	};
	let asked =
		serde_json::json!({"operation_id": "getFriends", "query": {"offline": false, "n": 5}});
	let friends = r#"VRChat answered 200 OK: [{"displayName":"Friend","location":"offline"}]"#;
	assert_eq!(call(asked.clone()), friends);
	// Within the minute: the same call gets the same reply, and one past the burst waits.
	assert!(call(asked).starts_with(&format!("{friends} (the same reply as 0 s ago")));
	account
		.gate
		.lock()
		.unwrap()
		.sent
		.extend([Instant::now(); BURST - 1]);
	let other = call(serde_json::json!({"operation_id": "getFriends"}));
	assert!(
		other.starts_with("Not sent:") && other.contains("allowed in 60 s"),
		"{other}"
	);
	// A new minute (a fresh gate) for the next two.
	*account.gate.lock().unwrap() = Gate::default();
	assert!(call(serde_json::json!({"operation_id": "getFriends"})).contains("(429)"));
	assert!(call(serde_json::json!({"operation_id": "getFriends"})).contains("log in again"));
	// A session VRChat ended is forgotten, so the tools stop being offered.
	assert!(!session.exists());
	// Refused before any request.
	assert!(
		call(serde_json::json!({"operation_id": "unfriend", "path": {"userId": "usr_1"}}))
			.contains("blocked")
	);
	let requests = server.join().unwrap();
	assert!(
		// serde_json keeps object keys sorted.
		requests[0].starts_with("GET /auth/user/friends?n=5&offline=false "),
		"{}",
		requests[0]
	);
	assert!(requests[0].contains("cookie: auth=abc"), "{}", requests[0]);
	let _ = std::fs::remove_dir_all(session.parent().unwrap());
}

/// A local stand-in for VRChat's API (and other small JSON APIs): answers each request with the next status,
/// `set-cookie` (if any) and JSON body, and returns the requests it got.
#[cfg(test)]
pub(crate) fn fake_vrchat(
	replies: Vec<(u16, &'static str, Value)>,
) -> (String, std::thread::JoinHandle<Vec<String>>) {
	use std::io::{BufRead, BufReader, Read, Write};
	let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	let server = std::thread::spawn(move || {
		let mut requests = Vec::new();
		for (status, cookie, body) in replies {
			let (stream, _) = listener.accept().unwrap();
			let mut reader = BufReader::new(stream);
			let mut request = String::new();
			let mut length = 0;
			loop {
				let mut line = String::new();
				reader.read_line(&mut line).unwrap();
				let lower = line.to_ascii_lowercase();
				if let Some(value) = lower.strip_prefix("content-length:") {
					length = value.trim().parse().unwrap();
				}
				request.push_str(&lower_header(&line));
				if line == "\r\n" {
					break;
				}
			}
			let mut content = vec![0; length];
			reader.read_exact(&mut content).unwrap();
			request.push_str(&String::from_utf8(content).unwrap());
			let body = body.to_string();
			let cookie = if cookie.is_empty() {
				String::new()
			} else {
				format!("set-cookie: {cookie}\r\n")
			};
			write!(
				reader.get_mut(),
				"HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n{cookie}content-length: {}\r\nconnection: close\r\n\r\n{body}",
				body.len()
			)
			.unwrap();
			requests.push(request);
		}
		requests
	});
	(url, server)
}

/// A request line as it is, header names lowercased, so tests can match either.
#[cfg(test)]
fn lower_header(line: &str) -> String {
	match line.split_once(':') {
		Some((name, value)) if !line.starts_with("GET ") && !line.contains(" HTTP/") => {
			format!("{}:{value}", name.to_ascii_lowercase())
		}
		_ => line.to_owned(),
	}
}
