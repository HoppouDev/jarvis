//! The API's model listing, the account balance, and which reasoning a model takes.

use std::time::Duration;

use anyhow::Context as _;

#[cfg(test)]
use crate::{DEFAULT_BASE_URL, DEFAULT_MODEL};
use crate::{Settings, is_openrouter, runtime};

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
	let (url, server) = crate::vrchat::fake_vrchat(vec![(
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
pub(crate) async fn fetch_models(settings: &Settings) -> anyhow::Result<Vec<ModelInfo>> {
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

/// The reasoning effort to send: `wanted` when the model's listing allows it, else
/// empty (the model's default), so a choice left over from another model can't
/// make every request fail. Models the list lacks, and lists that say nothing about
/// parameters (most non-OpenRouter APIs), get `wanted` as it is.
pub(crate) fn supported_reasoning(wanted: &str, model: Option<&ModelInfo>) -> String {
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
