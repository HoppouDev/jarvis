//! What Jarvis reports while answering, and the conversation a host shows.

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
	pub(crate) fn new(summary: String, detail: String) -> Self {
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

/// A tool call for the activity: its name, then each argument as `key=value`.
pub(crate) fn describe_call(
	name: &str,
	arguments: &serde_json::Map<String, serde_json::Value>,
) -> String {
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
pub(crate) fn call_detail(
	arguments: &serde_json::Map<String, serde_json::Value>,
	result: &str,
) -> String {
	if arguments.is_empty() {
		return result.to_owned();
	}
	let arguments = serde_json::to_string_pretty(arguments).unwrap_or_default();
	format!("Arguments:\n{arguments}\n\nResult:\n{result}")
}

/// What a screenshot saw and what the model got, for [`Action::detail`]; the
/// failure as it is when there is no image.
pub(crate) fn screenshot_detail(result: &str, jpeg: Option<&[u8]>) -> String {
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
pub(crate) fn web_searches(raw: &serde_json::Value) -> Option<Action> {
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
